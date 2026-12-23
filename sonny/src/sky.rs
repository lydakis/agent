//! `/sky`: every open agent the daemon keeps, as a sky of stars, lit up
//! live as they talk; a done one leaves, its star setting as it goes.
//! Leads sit on the inner ring and the agents each one made fan out
//! behind it, so a project reads as one arm of the sky; the person is the
//! middle. A message travels as a spark along its curve (the person's
//! from the middle, another agent's across, a lookout's or automation's in
//! from the rim), a commons post ripples out, a tool call twinkles, and
//! whoever is lit fades like a firefly. It is a calm window, kept open to
//! watch: every pair that has talked keeps a faint curve, as in 0.7.0, an
//! agent at rest is a dot, plain the hour after it last did anything,
//! muted that day and faint after, a working star breathes, and only what a glance
//! can act on has a hue, yellow `?` for what needs you and red `✗` for
//! what failed, with cyan for a tool call's moment. Beside it,
//! where there is room, the chat log of who talked to whom, newest at the
//! bottom, fading as it rises. Where the sky has no room, under about 60
//! columns or 24 rows, the same agents are a list, each with a firefly.
//!
//! It reads only what the daemon already tells any client: one page of
//! `bots`, then `follow` of `*`. The follow starts from the first cursor
//! for the senders of past turns alone (who talked to whom, small events),
//! then once live asks again for what animates the sky. Its connection is
//! its own and closes with the view.
use crate::{haiku, project};
use agent_client::{Client, Events};
use ratatui::{
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::f32::consts::{PI, TAU};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use unicode_width::UnicodeWidthStr;

/// Past turns' events read for who talked to whom.
const PAST: &[&str] = &["accepted", "steered", "turn_finished"];

/// Live events: who is made, who talks, works, calls and posts.
const LIVE: &[&str] = &[
    "created",
    "forked",
    "deleted",
    "queued",
    "accepted",
    "steered",
    "tool_started",
    "tool_completed",
    "approval_requested",
    "approval_asked",
    "step_decided",
    "turn_resumed",
    "turn_finished",
    "call_lifted",
    "lifted_ended",
    "configured",
    "closed",
    // An answer waiting in line taken back: its question is open again.
    "message_ended",
    // An answer or close the ask backfill writes apart from any message;
    // goes with `asks::RELATED`.
    "related",
];
/// How long a spark takes to cross.
const FLIGHT: Duration = Duration::from_millis(1100);
/// How long a done agent's star takes to set: it dims through the
/// weights and sinks toward the rim, then is gone.
const SET: Duration = Duration::from_secs(1);
/// How far it sinks, in braille dots.
const SINK: f32 = 5.0;
/// More leaves than this under one agent spread into a cloud.
const CROWD: usize = 12;
/// The most sparks drawn at once.
const SPARKS: usize = 12;
/// How long stars take to glide to new places, when the centre
/// changes.
const GLIDE: Duration = Duration::from_millis(330);
/// How long a commons post's ripple spreads.
const RIPPLE: Duration = Duration::from_millis(1400);
/// How long a tool call twinkles.
const TWINKLE: Duration = Duration::from_millis(350);
/// How fast a lit agent fades: its glow halves this often.
const HALF_LIFE: f32 = 0.9;
/// A landing flash's radius in braille dots, whatever the pane, as the
/// star it rings is: one message bursts as far as it did in 0.7.0, then
/// shrinks into its star.
const FLASH: f32 = 5.0;
/// The ring's area grows as the heat does, as a map's circles grow with
/// what they count: each doubling of messages √2 wider (5, 7, 10, 14 dots
/// for 1, 2, 4, 8 at once).
const FLASH_GROWTH: f32 = std::f32::consts::SQRT_2;
/// The biggest, about two dozen at once, as wide as 0.7.0's commons
/// ripple spread.
const FLASH_MAX: f32 = 24.0;
/// The andon cord, pulled: it drops from the sky's top to whoever pulled
/// it, is tugged, and the stop rings out from them across the whole sky,
/// each star going still as the ring passes, as a line stops station by
/// station. Pulls are rare, so this is the sky's one loud moment.
const CORD_DROP: Duration = Duration::from_millis(450);
const CORD_TUG: Duration = Duration::from_millis(300);
/// How long a stop's or a start's rings take to cross the sky, how many
/// there are, and how far apart they set off.
const CORD_WAVE: Duration = Duration::from_millis(2600);
const CORD_RINGS: usize = 3;
const CORD_RING_GAP: Duration = Duration::from_millis(260);
/// Resumed: the cord drawn back up, and the start rings out from whoever
/// resumed, each star waking as it passes.
const CORD_LIFT: Duration = Duration::from_millis(600);
/// While the cord hangs, its puller pulses this often, slowly.
const CORD_PULSE: Duration = Duration::from_millis(2400);
/// The pairs that talked, newest kept, each a curve: the web of who
/// works with whom, as in 0.7.0.
const TALKS: usize = 96;
/// How long a schedule's tick flashes as it fires.
const TICK_FLASH: Duration = Duration::from_millis(1500);
/// What was said and called, kept an hour for the counts.
const HOUR: Duration = Duration::from_secs(3600);
/// An agent at rest this long is drawn muted, and this long faint.
const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;
/// The haiku's first row under the key hints: twice the blank that keeps
/// its name from its lines, so it reads as a poem of its own, not a
/// line under the hints.
const HAIKU_TOP: usize = 1;
/// A working star's breath, in seconds: about thirteen a minute, the
/// pace of Apple's sleep light, slow enough to stay in the corner of the
/// eye.
const BREATH: f32 = 4.6;
/// A working star whose turn has run this long is the big one: sixteen
/// dots, four by four, two cells side by side, in place of four. One
/// step, nothing in between (George, 11-28: "One step, past an hour").
const LONG_TURN: Duration = Duration::from_secs(3600);
/// Queued prompts remembered so their start does not spark again.
const SENT: usize = 1024;
/// Lines of what happened under the sky.
const TICKER: usize = 5;
/// Lines the chat log keeps.
const LOG: usize = 64;
/// The chat log's column beside the sky, and the gap before it.
const LOG_COLS: usize = 36;
/// The most lines the chat log beside the sky shows: three plain, six
/// muted, three faint, so it ends where its fade does.
const LOG_LINES: usize = 12;
const GAP: usize = 3;
/// How fast a replay plays at first, and the fastest it goes: eight
/// minutes a minute, as fast as the chat log can still be read; an hour
/// in under eight seconds at most.
const REPLAY_SPEED: f32 = 8.0;
const REPLAY_FASTEST: f32 = 512.0;
/// A step of a replay skips what this much watching would show.
const REPLAY_STEP: f64 = 10_000.0;
/// What `r` replays: the last hour, as the talk lens draws.
const REPLAY_BACK: i64 = 3_600_000;
/// The least room the sky is drawn in; with less, a list.
const SKY_COLS: usize = 60;
/// How often a sky reads the haiku rule from the config again.
const RULE_READ: Duration = Duration::from_secs(10);
/// How often a sky reads its daemon's triggers again: soon enough that
/// one made from a shell shows within moments.
const SCHEDULE_READ: Duration = Duration::from_secs(2);
/// How long a schedule a `triggers` call made keeps a read of the
/// triggers from telling of it again.
const TOLD: Duration = Duration::from_secs(60);
const SKY_ROWS: usize = 24;
/// How much longer one way than the other the sky may be.
const STRETCH: f32 = 2.0;
/// A haiku streams in a word each half second, two words a second, with
/// a breath between lines, and the one before fades out first.
const WORD: f32 = 0.5;
const LINE_BREATH: f32 = 1.1;
const FADE: Duration = Duration::from_secs(2);

/// An agent as its making tells of it, as the listing would.
fn made(name: &str, data: &Value) -> Value {
    json!({"name": name, "bot_id": data["bot_id"],
        "workspace": data["workspace"], "profile": data["profile"],
        "created_by": data["created_by"], "created_by_id": data["created_by_id"],
        "running_turn": data["running_turn"], "model": data["model"],
        "expire_ms": data["expire_ms"]})
}

/// The most events a replay keeps to step back through.
const TAPE: usize = 100_000;
/// Who told whom before a replay's tape starts, a message for each pair:
/// as many as the web keeps, and room for copies, which fold into their
/// agents' pairs.
const PRIOR: usize = TALKS * 8;

/// A tool call: code's colour, for its moment.
const TOOL: Color = Color::Cyan;
/// Working: the text's own, as a working star breathes instead. Needs
/// you: the state table's yellow.
const WORKING: Color = Color::Reset;
const NEEDS: Color = Color::Yellow;
/// A failed call.
const FAILED: Color = Color::Red;
/// A message, coloured where 0.7.0 coloured it, in the visual system's
/// hues: blue between agents, magenta to or from the person.
const AGENTS: Color = Color::Blue;
const YOU: Color = Color::Magenta;
/// The models' colours on `m`, an exception to one meaning per hue as the
/// usage chart's are: telling models apart needs a fill each. The six
/// hues first, those the sky's messages and tools don't take leading, and
/// only then the bright twins, which many themes draw as a duller shade of
/// the same hue (Flexoki's bright green is an olive beside its green) or
/// as grays (Solarized), so two models in neighbouring hues stay apart.
const MODEL_HUES: [Color; 8] = [
    Color::Green,
    Color::Yellow,
    Color::Blue,
    Color::Magenta,
    Color::Cyan,
    Color::Red,
    Color::LightBlue,
    Color::LightMagenta,
];

/// An agent whose questions are to be read: the turn that ended unsure
/// of them, and whether its turn ran as it was asked for.
type Scan = (String, Option<i64>, bool);

/// What each agent waiting for its questions to be read was last asked
/// with: an agent asked again before its read begins is read once, as of
/// its newest ask, so what waits is one ask an agent however often its
/// turns end.
type Asks = std::sync::Arc<std::sync::Mutex<HashMap<String, (Option<i64>, bool)>>>;

/// Where the view asks for agents' questions to be read: the agents, each
/// named once while its ask waits, in the order first asked.
#[derive(Clone)]
struct Scans {
    names: mpsc::UnboundedSender<String>,
    asks: Asks,
}

/// Where the reads take the asks from, in order.
struct Asked {
    names: mpsc::UnboundedReceiver<String>,
    asks: Asks,
}

fn scans() -> (Scans, Asked) {
    let (names, named) = mpsc::unbounded_channel();
    let asks = Asks::default();
    let scans = Scans {
        names,
        asks: asks.clone(),
    };
    (scans, Asked { names: named, asks })
}

impl Scans {
    /// Ask for `scan`'s agent to be read, in place of its ask still
    /// waiting; an error once the reads are gone.
    fn send(&self, (bot, turn, ran): Scan) -> Result<(), mpsc::error::SendError<String>> {
        let mut asks = self.asks.lock().unwrap_or_else(|e| e.into_inner());
        if asks.insert(bot.clone(), (turn, ran)).is_none()
            && let Err(gone) = self.names.send(bot)
        {
            asks.remove(&gone.0);
            return Err(gone);
        }
        Ok(())
    }
}

impl Asked {
    async fn recv(&mut self) -> Option<Scan> {
        loop {
            let bot = self.names.recv().await?;
            if let Some(scan) = self.take(bot) {
                return Some(scan);
            }
        }
    }

    fn try_recv(&mut self) -> Result<Scan, mpsc::error::TryRecvError> {
        loop {
            let bot = self.names.try_recv()?;
            if let Some(scan) = self.take(bot) {
                return Ok(scan);
            }
        }
    }

    fn take(&self, bot: String) -> Option<Scan> {
        let mut asks = self.asks.lock().unwrap_or_else(|e| e.into_inner());
        let (turn, ran) = asks.remove(&bot)?;
        Some((bot, turn, ran))
    }
}

/// What the follow brings the view, holding the bytes of the view's room
/// its event came in as, given back once the view takes it.
struct Fed(Feed, Option<tokio::sync::OwnedSemaphorePermit>);

/// Where the follow sends what it brings the view. An event waits for room
/// within the budget the connection's own queue has
/// ([`agent_client::QUEUE_BYTES`], counted as sent): a view that falls
/// behind holds the follow back, so the follow reads no further ahead of
/// it than that. Past it, the connection falls behind too, and the follow
/// reads on from the last event it passed on. What answers the follow's
/// own reads goes at once: one an ask.
#[derive(Clone)]
struct Feeder {
    send: mpsc::UnboundedSender<Fed>,
    room: std::sync::Arc<tokio::sync::Semaphore>,
    wake: Option<std::sync::Arc<tokio::sync::Notify>>,
}

impl Feeder {
    #[cfg(test)]
    fn new() -> (Self, mpsc::UnboundedReceiver<Fed>) {
        Self::with_wake(None)
    }

    fn with_wake(
        wake: Option<std::sync::Arc<tokio::sync::Notify>>,
    ) -> (Self, mpsc::UnboundedReceiver<Fed>) {
        let (send, feed) = mpsc::unbounded_channel();
        let room = tokio::sync::Semaphore::new(agent_client::QUEUE_BYTES);
        let room = std::sync::Arc::new(room);
        (Feeder { send, room, wake }, feed)
    }

    fn wake(&self) {
        if let Some(wake) = &self.wake {
            wake.notify_one();
        }
    }

    /// Send what answers a read of the follow's own.
    fn send(&self, feed: Feed) -> Result<(), mpsc::error::SendError<Fed>> {
        let sent = self.send.send(Fed(feed, None));
        if sent.is_ok() {
            self.wake();
        }
        sent
    }

    /// Send what an event of `bytes`, as it came, brings, once the view
    /// has room for it: false once the view is gone.
    async fn event(&self, feed: Feed, bytes: usize) -> bool {
        // The view gone, its queue goes, and with it the room it held.
        let room = tokio::select! {
            room = self.room.clone().acquire_many_owned(Self::size(bytes)) => room.ok(),
            _ = self.send.closed() => return false,
        };
        let sent = self.send.send(Fed(feed, room)).is_ok();
        if sent {
            self.wake();
        }
        sent
    }

    /// Room for an event of `bytes` the follow holds back a while before
    /// sending, if there is room now.
    fn hold(&self, bytes: usize) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.room
            .clone()
            .try_acquire_many_owned(Self::size(bytes))
            .ok()
    }

    /// Send what an event brings with the room held for it.
    fn held(&self, feed: Feed, room: tokio::sync::OwnedSemaphorePermit) -> bool {
        let sent = self.send.send(Fed(feed, Some(room))).is_ok();
        if sent {
            self.wake();
        }
        sent
    }

    fn size(bytes: usize) -> u32 {
        bytes.clamp(1, agent_client::QUEUE_BYTES) as u32
    }
}

/// An agent as [`Talked`] names it: by name, and by id, as a name used
/// again is someone else.
type Named = (String, Option<i64>);

/// Who told whom in the past a sky read, kept beside the store so the next
/// sky reads only the past since: the pairs [`TALKS`] keeps, newest last,
/// and those of the hour with when the daemon wrote them. Every past turn
/// of every agent the store ever held is otherwise read on each open.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct Talked {
    /// What it means ([`TALKED`]) and the daemon's store it was read from.
    stamp: String,
    /// The last event of the past read, and when, Unix ms.
    cursor: i64,
    #[serde(default)]
    at: i64,
    talks: Vec<(Named, Named)>,
    said: Vec<(i64, Named, Named)>,
}

/// Bumped when what [`Talked`] keeps comes to mean something else.
const TALKED: u32 = 1;

impl Talked {
    fn stamp(identity: Option<&str>) -> String {
        format!("{TALKED} {}", identity.unwrap_or(""))
    }

    /// Its file, beside the reads kept of the store at `store`.
    fn file(store: &std::path::Path) -> PathBuf {
        beside(store, ".sky-talked.json")
    }

    /// What the sky before kept of the daemon `identity` names.
    fn kept(store: &std::path::Path, identity: Option<&str>) -> Option<Talked> {
        let bytes = std::fs::read(Talked::file(store)).ok()?;
        serde_json::from_slice::<Talked>(&bytes)
            .ok()
            .filter(|talked| talked.stamp == Talked::stamp(identity))
    }
}

/// Every agent a sky found in the store, each with who made it, kept
/// beside the store so the next sky asks only for those open or run since:
/// a store keeps every agent it ever made, nearly all of them done, and
/// what the sky shows of one done is its place in the tree and one more in
/// the footer's count.
#[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct Roster {
    /// What it means ([`ROSTER`]) and the daemon's store it was read from.
    stamp: String,
    /// When its listing began, Unix ms.
    at: i64,
    agents: Vec<(Named, Option<Named>)>,
}

/// Bumped when what [`Roster`] keeps comes to mean something else.
const ROSTER: u32 = 1;

impl Roster {
    fn stamp(identity: Option<&str>) -> String {
        format!("{ROSTER} {}", identity.unwrap_or(""))
    }

    /// Its file, beside the reads kept of the store at `store`.
    fn file(store: &std::path::Path) -> PathBuf {
        beside(store, ".sky-roster.json")
    }

    /// What the sky before kept of the daemon `identity` names.
    fn kept(store: &std::path::Path, identity: Option<&str>) -> Option<Roster> {
        let bytes = std::fs::read(Roster::file(store)).ok()?;
        serde_json::from_slice::<Roster>(&bytes)
            .ok()
            .filter(|roster| roster.stamp == Roster::stamp(identity))
    }

    /// Keep it for the next sky.
    fn keep(&self, store: &std::path::Path) {
        if let Ok(bytes) = serde_json::to_vec(self) {
            crate::keep_beside(&Roster::file(store), &bytes);
        }
    }
}

/// The file `name` among the reads kept beside the store at `store`.
fn beside(store: &std::path::Path, name: &str) -> PathBuf {
    let store = agent_client::socket::canonical_store(store).unwrap_or_else(|_| store.into());
    crate::reads_dir(&store).join(name)
}

/// What the follow brings the view.
enum Feed {
    /// Every agent there is now: who is listed is here, who isn't is gone.
    Roll(Vec<Value>),
    /// Every agent the sky before found, each with who made it: done, until
    /// [`Feed::Open`] says who isn't.
    Roster(Vec<(Named, Option<Named>)>),
    /// Every agent open or run since the view last heard who is here: any
    /// other is done.
    Open(Vec<Value>),
    /// Some of every agent there is, read while the sky shows, for those
    /// [`Feed::Open`] left out.
    Found(Vec<Value>),
    /// Every agent was found: who was neither open nor found is gone.
    AllFound,
    Past(Value),
    /// The calls waiting for the person when the past was read, each with
    /// its agent: what is answered after, live events let go.
    Held(Vec<crate::needs::Held>),
    /// Where to ask for an agent's questions to be read, with the turn
    /// that ended unsure of them.
    Scans(Scans),
    /// An agent's questions read, as of the turn it was asked for: none
    /// when they could not be; and whether its turn ran as the read was
    /// asked for.
    Asked(String, Option<i64>, Option<Box<crate::needs::Read>>, bool),
    /// The daemon the sky reads, by its store's identity: who told whom
    /// is kept for it.
    Daemon(Option<String>),
    /// Who told whom in the past the sky before read: only the past since
    /// is read.
    Talked(Talked),
    /// The past is read through this cursor: what it said of who told whom
    /// is kept for the next sky.
    Through(i64),
    Live(Value),
    /// An agent's model, read again after it was configured.
    Model(String, String),
    /// An event a replay plays when its time comes, with when it was
    /// written.
    Tape(Value),
    /// Who told whom before a replay's tape starts.
    Prior(Prior),
    /// The daemon's store, whose triggers the sky shows.
    Store(String),
    /// Caught up: from here on, what happens.
    Ready,
    Down(String),
}

/// Where a spark starts or lands.
#[derive(Clone, Copy, PartialEq, Debug)]
enum End {
    Person,
    Agent(usize),
    /// The rim, at this agent's angle: a lookout, an automation.
    Rim(usize),
    /// Just outside this agent's star, where its schedule's tick is.
    Tick(usize),
}

/// What a tool call does, which its twinkle's shape tells: a shell's
/// streak across, a file's up and down, the web's corners, any other
/// tool's star.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Work {
    Shell,
    Files,
    Web,
    Other,
}

impl Work {
    fn of(tool: &str) -> Work {
        match tool {
            "shell" | "exec" | "write_stdin" => Work::Shell,
            "read" | "write" | "edit" | "apply_patch" => Work::Files,
            "web_search" | "web_fetch" | "fetch" => Work::Web,
            _ => Work::Other,
        }
    }

    /// Dots around the star, in dot steps.
    fn shape(self) -> &'static [(f32, f32)] {
        match self {
            Work::Shell => &[(-3.0, 0.0), (-2.0, 0.0), (2.0, 0.0), (3.0, 0.0)],
            Work::Files => &[(0.0, -3.0), (0.0, -2.0), (0.0, 2.0), (0.0, 3.0)],
            Work::Web => &[(-2.0, -2.0), (2.0, -2.0), (-2.0, 2.0), (2.0, 2.0)],
            Work::Other => &[
                (0.0, -3.0),
                (0.0, 3.0),
                (-3.0, 0.0),
                (3.0, 0.0),
                (-2.0, -2.0),
                (2.0, -2.0),
                (-2.0, 2.0),
                (2.0, 2.0),
            ],
        }
    }
}

/// Where an agent is, in the state table's words.
#[derive(Clone, Copy, PartialEq, Debug)]
enum State {
    NeedsYou,
    Working,
    Failed,
}

impl State {
    /// Its group, whose mark and word every surface draws
    /// ([`crate::status::State`]).
    fn group(self) -> crate::status::Group {
        match self {
            State::NeedsYou => crate::status::Group::NeedsYou,
            State::Working => crate::status::Group::Working,
            State::Failed => crate::status::Group::Failed,
        }
    }

    /// Its mark and word, as every surface draws them, in the sky's own
    /// hue.
    fn mark(self) -> (&'static str, Color, &'static str) {
        let color = match self {
            State::NeedsYou => NEEDS,
            State::Working => WORKING,
            State::Failed => FAILED,
        };
        let group = self.group();
        (group.state().mark, color, group.own())
    }
}

struct Spark {
    from: End,
    to: End,
    born: Instant,
    /// Blue between agents, magenta with the person; from outside, the
    /// text's.
    color: Option<Color>,
}

#[derive(Default)]
struct Agent {
    name: String,
    /// A display hint only; links, the log and centring use the name.
    role: project::LeadLabel,
    /// The daemon's id for it, so a name used again is someone else.
    id: Option<i64>,
    made_by: Option<String>,
    made_by_id: Option<i64>,
    /// The turn it runs, when it runs one.
    running: Option<i64>,
    /// When that turn started, Unix ms: from the listing, else when it
    /// was accepted. A turn that waits (parked, paced, held) still counts
    /// from its start.
    started: Option<i64>,
    /// The last turn it ended.
    ended: Option<i64>,
    /// When it last did anything, in Unix ms: its last turn's end, or its
    /// making if it never ran; none when not known.
    rested: Option<i64>,
    /// Whether the daemon named it since the last [`Feed::Open`]: one that
    /// is not, once every agent is found, is gone.
    listed: bool,
    /// When it was last lit.
    lit: Option<Instant>,
    twinkle: Option<(Instant, Color, Work)>,
    /// When it last came to need the person, live: its name's `?` beats
    /// a few times from then, as the footer's count does.
    asked: Option<Instant>,
    /// A commons post's ripple: when, and how far it spreads.
    ripple: Option<(Instant, f32)>,
    /// When one of its schedules last woke it: its tick flashes.
    fired: Option<Instant>,
    /// How much it has been messaged lately: each message that lands adds
    /// one, and it halves as a glow does.
    heat: f32,
    heated: Option<Instant>,
    /// The burst's colour: the message's.
    flash: Option<Color>,
    /// What of its waits on the person, as every surface reads it: its
    /// calls held for their approval and the question it has open.
    waits: crate::needs::Needs,
    /// Its last turn failed.
    failed: bool,
    /// The last it said or was told, for the list.
    last: Option<(Instant, String)>,
    /// Who sent its running turn's prompt.
    sender: Option<End>,
    /// The model it runs.
    model: String,
    /// Its model as `m` colours it, worked out when the model changes
    /// rather than each frame.
    named: String,
    gone: bool,
    /// Closed, as the daemon lists it: done once no turn of its runs.
    closed: bool,
    /// It became done while the sky was open: its star sets for [`SET`]
    /// (since when, the view's `settings` say), then it is gone from the sky.
    setting: bool,
    // Laid out: where it is drawn now, gliding from where it was to where
    // the layout puts it.
    at: (f32, f32),
    from: (f32, f32),
    goal: Option<(f32, f32)>,
    angle: f32,
    root: bool,
    /// The root whose arm it is on, in the tree.
    arm: usize,
}

impl Agent {
    /// Whether its `?` is on a beat `now`: it needs the person and came
    /// to a moment ago, so the mark beats a few times and then holds.
    fn beats(&self, now: Instant) -> bool {
        self.state() == Some(State::NeedsYou)
            && (self.asked).is_some_and(|at| crate::look::beat(now.saturating_duration_since(at)))
    }

    /// Its model, as `m` colours it: by name and provider, so one
    /// model's ids from one provider, as two Bedrock regions', share a
    /// colour.
    fn model_or_unknown(&self) -> &str {
        match self.model.as_str() {
            "" => "unknown",
            _ => &self.named,
        }
    }

    /// It runs `model` now.
    fn set_model(&mut self, model: &str) {
        if self.model != model {
            self.model = model.to_owned();
            self.named = crate::models::named(model);
        }
    }

    /// Done: closed, and no turn of its runs.
    fn done(&self) -> bool {
        crate::resolved::done(self.closed, self.running.is_some())
    }

    /// Whether it is in the sky: not gone, and not done unless its star
    /// is still setting.
    fn in_sky(&self) -> bool {
        !self.gone && (!self.done() || self.setting)
    }

    /// Whether it has a star the sky ranks, names and picks: in the sky
    /// and not setting.
    fn open(&self) -> bool {
        !self.gone && !self.done()
    }

    /// Its turn has run [`LONG_TURN`] by `clock` (Unix ms).
    fn long(&self, clock: i64) -> bool {
        self.running.is_some()
            && (self.started).is_some_and(|ms| clock - ms >= LONG_TURN.as_millis() as i64)
    }

    /// Where it is, in the state table's words. A done agent has none:
    /// done wins over failed.
    fn state(&self) -> Option<State> {
        if self.done() {
            None
        } else if self.waits.waits(&self.name) {
            Some(State::NeedsYou)
        } else if self.running.is_some() {
            Some(State::Working)
        } else if self.failed {
            Some(State::Failed)
        } else {
            None
        }
    }

    /// How its dot is drawn at rest, by how long since it last did
    /// anything as of `clock` (Unix ms): plain this hour, muted today,
    /// faint, as a dot in a cloud is, longer or when not known. None when
    /// it is not at rest so: a lead, what needs the person, failed or
    /// works, and a star a message has lit while its glow lasts are drawn
    /// as they are.
    fn rest(&self, now: Instant, clock: i64) -> Option<Ink> {
        if self.root || self.state().is_some() || self.glow(now) > 0.08 {
            return None;
        }
        Some(match self.rested.map(|at| clock.saturating_sub(at)) {
            Some(ago) if ago < HOUR_MS => Ink::Plain,
            Some(ago) if ago < DAY_MS => Ink::Muted,
            _ => Ink::Faint,
        })
    }

    /// It did something at `at` (Unix ms), if that is later than it last
    /// did.
    fn did(&mut self, at: Option<i64>) {
        self.rested = self.rested.max(at);
    }

    /// Its heat now.
    fn warmth(&self, now: Instant) -> f32 {
        self.heated.map_or(0.0, |at| {
            self.heat * 0.5f32.powf(now.duration_since(at).as_secs_f32() / HALF_LIFE)
        })
    }

    /// How lit it is, 1 just lit to 0.
    fn glow(&self, now: Instant) -> f32 {
        self.lit.map_or(0.0, |at| {
            0.5f32.powf(now.duration_since(at).as_secs_f32() / HALF_LIFE)
        })
    }

    /// Where its breath is, 0 to 1: each agent on a phase of its own, so
    /// many working shimmer as stars do rather than pulse together.
    fn breath(&self, now: Instant, start: Instant) -> f32 {
        let phase =
            (self.name.bytes()).fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(u32::from(b)));
        let phase = (phase % 1000) as f32 / 1000.0 * TAU;
        let t = now.duration_since(start).as_secs_f32();
        0.5 - 0.5 * (TAU * t / BREATH + phase).cos()
    }
}

pub struct View {
    /// The daemon's socket, to follow it again after a pause.
    socket: PathBuf,
    /// The daemon's store, beside which the sky keeps what it read.
    resolved: PathBuf,
    feed: mpsc::UnboundedReceiver<Fed>,
    task: tokio::task::JoinHandle<()>,
    agents: Vec<Agent>,
    index: HashMap<String, usize>,
    /// Only unpinned leads need folder reads. Each fresh request has
    /// its own allocation, so a late result can't label a new seat.
    inherited: HashMap<String, Arc<str>>,
    pending_roles: HashMap<String, Arc<str>>,
    reading_roles: bool,
    sparks: Vec<Spark>,
    /// Who told whom, and when, agent to agent: an hour of it.
    said: VecDeque<(Instant, usize, usize)>,
    /// How often each pair (the lower index first) told the other in that
    /// hour, kept as `said` changes, so a frame and a new message look a
    /// pair up rather than go through the hour (rolling counters, as a
    /// time-series store keeps them).
    pairs: HashMap<(usize, usize), usize>,
    /// Who has told whom, past turns and live, the last told at the back.
    talks: VecDeque<(usize, usize)>,
    /// When tools were called: an hour of it.
    calls: VecDeque<Instant>,
    /// Turns already sparked, so a queued prompt's start is not a second.
    sent: HashSet<(String, i64)>,
    /// The chat log.
    ticker: VecDeque<Note>,
    /// When the event a replay plays now was written.
    written: Option<i64>,
    /// While a replay plays an event: now, and how long before the
    /// replay's now it was written, not sped up, which the hour's counts
    /// and weights go by while sparks and bursts play faster.
    history: Option<(Instant, Duration)>,
    /// When messages were sent: an hour of it.
    recent: VecDeque<Instant>,
    /// When the view opened: breaths count from it, and the hour's counts
    /// say "so far" until it is an hour old.
    opened: Instant,
    laid: bool,
    /// The agents in the tree's order, each with its depth, for the list.
    order: Vec<(usize, usize)>,
    live: bool,
    /// The follow said it is ready: who is here, what they did and what
    /// they hold are read.
    ready: bool,
    /// Whose questions the opening asked for and has not heard back, read
    /// before: the sky draws once none is left, so nothing pops in after.
    unread: HashSet<String>,
    /// Whose question was read while their turn ran, to be read on once
    /// it ends: an answer the turn took after the read is in none.
    reread: HashSet<String>,
    /// Each agent's [`crate::needs::Needs::stirred`] as the oldest read of
    /// it still to come was asked for: a read older than an event since is
    /// read again.
    asked_stirred: HashMap<String, u64>,
    retry_asks: crate::needs::Retry,
    /// Whose questions the opening asked for that were never read, as on
    /// a store's first sky: the sky does not wait for them, each `?`
    /// showing as its read lands, the footer counting what is left
    /// (George, 11-14).
    filling: HashSet<String>,
    /// Each agent's question as last read, with the turn it had ended
    /// then: one that has run no turn since is not read again.
    kept: HashMap<String, (i64, crate::needs::Seen)>,
    /// The daemon the sky reads, once the follow says.
    kept_from: Option<Option<String>>,
    paused: bool,
    /// Where the follow reads agents' questions, once it says.
    scans: Option<Scans>,
    /// What each mark, colour and shape means, and the counts, in the
    /// chat log's place.
    pub legend: bool,
    /// Only the sky: no chat log, no counts, no names but what needs the
    /// person or failed.
    pub zen: bool,
    /// Each agent in its model's colour, on `m`.
    pub models: bool,
    /// The agent in the middle in the person's place, by name: its own,
    /// or the label or project it was asked for by.
    centre: Option<String>,
    /// The star picked with the arrows, to centre on with Enter.
    pick: Option<String>,
    /// Where the last card drew each agent, and the person: what a click
    /// there centres on.
    hits: Vec<Hit>,
    /// Where the person is: the middle, or a ring of a centred sky.
    person: Glide,
    /// When the stars last set off for new places.
    moved: Option<Instant>,
    /// The pane is too small for the sky, so it shows the list.
    listing: bool,
    down: Option<String>,
    /// Playing the past back instead of watching live.
    replay: Option<Replay>,
    /// Throwaway copies, by name, and the agent each copies (its name,
    /// and its id when known): what one
    /// does is drawn on its agent, as the reviewer's verdicts light it.
    copies: HashMap<String, (String, Option<i64>)>,
    /// Who is busiest, by the rule, and the haiku each holder writes.
    title: haiku::Title,
    /// The haiku shown last, by its writer and when it was written: one
    /// in the file that is not it is new here.
    shown: (String, i64),
    verse: Option<Verse>,
    /// The haiku before, fading out, since when.
    fading: Option<(Verse, Instant)>,
    /// What the haiku's file work, off this thread, sends back: haikus
    /// written, and the file and rule as read.
    heard: (mpsc::UnboundedSender<Heard>, mpsc::UnboundedReceiver<Heard>),
    /// A read of the file under way, not yet heard back.
    reading: bool,
    /// Where the haikus are kept.
    store: haiku::Store,
    /// The holder the kept claim names, given the title once it is here.
    heir: Option<(String, Instant)>,
    /// The claim in the file last heard: one that is not it moves the
    /// title, whether or not its haiku was written.
    claimed: (String, i64),
    /// When the title was last weighed: once a second is enough.
    weighed: Option<Instant>,
    /// When the haiku rule was last read from the config.
    ruled: Option<Instant>,
    /// Where the copies that write haikus run.
    runtime: tokio::runtime::Handle,
    /// The andon cord, while it hangs or its start rings out.
    cord: Option<Cord>,
    /// The daemon's store, whose triggers are this sky's.
    store_id: Option<String>,
    /// Its triggers as last read, soonest first, and which had been read
    /// by then (none before the first read): one new since is a schedule
    /// made.
    schedules: Vec<crate::trigger::Upcoming>,
    seen: Option<HashSet<(String, String)>>,
    /// When the triggers were last read, and a read under way.
    booked: Option<Instant>,
    booking: bool,
    /// Schedules `triggers` calls are making, by call; and those made, by
    /// name, so a read of the triggers tells of them no second time.
    /// `triggers` calls under way, by agent, turn and call: a call id is
    /// unique only within its turn.
    bookings: HashMap<(String, i64, String), Booking>,
    told: HashMap<String, Instant>,
    /// The stars still setting, by agent, and since when: a few at most,
    /// so a frame with none looks at no agent for them.
    settings: Vec<(usize, Instant)>,
    /// Optional notifier woken when feed messages arrive, so Sonny does not
    /// have to poll an idle sky at high frequency.
    wake: Option<std::sync::Arc<tokio::sync::Notify>>,
}

/// What the haiku's file work sends back, none of it on the thread that
/// draws: the file waits on other skies' locks, and on the disk.
enum Heard {
    Roles(Vec<(String, Arc<str>, project::LeadLabel)>),
    /// A haiku its copy wrote, kept for every sky: who wrote it, when it
    /// was kept, in Unix ms, and its lines.
    Poem(String, i64, Vec<String>),
    /// The file as read, and the rule when it was read again too.
    Read(Box<haiku::Kept>, Option<haiku::Rule>),
    /// The haikus of a replay's span, for it to show each when it was up.
    Poems(Vec<haiku::Poem>),
    /// The daemon's triggers as read, soonest first.
    Schedules(Vec<crate::trigger::Upcoming>),
}

/// A schedule a `triggers` call is making: for whom, how it was asked
/// for (`every 30m`, `file`), and its name.
#[derive(Debug, Clone, PartialEq)]
struct Booking {
    bot: String,
    when: String,
    name: String,
}

/// A haiku on the sky: who wrote it, its lines, when it starts to show,
/// when it was written, and since when its writer held the title, until
/// it passed.
struct Verse {
    by: String,
    lines: Vec<String>,
    from: Instant,
    written: Instant,
    since: Instant,
    until: Option<Instant>,
    /// In a replay, when it was written, in Unix ms: it streams in on the
    /// replay's clock, at its speed, and holds still while it is paused.
    story: Option<i64>,
}

/// A replay: the daemon's events from a time on, played as they happened,
/// faster. The sky starts from who is here now, less those made since,
/// all of them idle, and what was said and done then plays over it.
struct Replay {
    /// When it starts, in Unix ms.
    from: i64,
    /// When it has played to, in Unix ms, never past now.
    at: f64,
    /// Story ms a real one plays.
    speed: f32,
    playing: bool,
    /// When `at` last moved.
    tick: Instant,
    /// Who was here when it started, as the listing says.
    cast: Vec<Value>,
    /// Every event from `from` on, in the store's order, and how many
    /// have played.
    tape: Vec<Taped>,
    played: usize,
    /// The tape holds all the past; what comes after is live.
    ready: bool,
    /// Events not played yet went off the tape's start, so where it plays
    /// from is seated again (`drain`).
    cut: bool,
    /// Who the tape's start made, folded into the cast as it went: kept
    /// apart too, so the listing read once the past is in, which names
    /// only who is here now, does not lose one deleted later on the tape.
    folded: Vec<Value>,
    /// Who told whom before the tape starts, so the web of who has
    /// talked is whole from the first frame, as live; what goes off the
    /// tape's start joins it.
    prior: Prior,
    /// The haikus of its span, read as it plays, and when the one shown
    /// was written: the one up at the replay's time shows, as it did then.
    past: std::sync::Arc<std::sync::Mutex<haiku::Past>>,
    poems: Vec<haiku::Poem>,
    poem: Option<i64>,
}

/// An event on a replay's tape, kept as its text: a tenth of what the
/// event takes parsed, a full tape tens of megabytes rather than
/// hundreds. It is read again as it plays. When it was written, and
/// whether it made an agent, which a step back looks for, are kept beside
/// it.
#[derive(Debug)]
struct Taped {
    written: Option<i64>,
    made: bool,
    text: Box<str>,
}

impl Taped {
    fn new(event: &Value) -> Self {
        Taped {
            written: event["written_ms"].as_i64(),
            made: matches!(event["event"].as_str(), Some("created" | "forked")),
            text: event.to_string().into_boxed_str(),
        }
    }

    fn event(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or_default()
    }
}

/// Who told whom, agent to agent: the last message of each pair, oldest
/// first, at most [`PRIOR`].
#[derive(Debug, Default)]
struct Prior {
    next: u64,
    /// Each pair's message, by who was told and who told, as its place.
    pairs: HashMap<(String, String), u64>,
    told: BTreeMap<u64, Value>,
}

impl Prior {
    /// Keeps `event` if it is one agent telling another: only what the
    /// web reads of it, in place of the pair's message before.
    fn keep(&mut self, event: &Value) {
        let data = &event["data"];
        let (Some(to), Some(by)) = (event["bot"].as_str(), data["from"]["bot"].as_str()) else {
            return;
        };
        if !matches!(event["event"].as_str(), Some("accepted" | "steered")) {
            return;
        }
        if let Some(old) = self.pairs.insert((to.to_owned(), by.to_owned()), self.next) {
            self.told.remove(&old);
        }
        let slim = json!({"event": event["event"], "bot": to, "turn": event["turn"],
            "written_ms": event["written_ms"],
            "data": {"from": data["from"], "message": data["message"]}});
        self.told.insert(self.next, slim);
        self.next += 1;
        while self.told.len() > PRIOR {
            let Some((_, oldest)) = self.told.pop_first() else {
                break;
            };
            if let (Some(to), Some(by)) = (
                oldest["bot"].as_str(),
                oldest["data"]["from"]["bot"].as_str(),
            ) {
                self.pairs.remove(&(to.to_owned(), by.to_owned()));
            }
        }
    }
}

impl Replay {
    /// Puts an event on the tape. Past [`TAPE`] events, the oldest tenth
    /// goes and the replay starts where the rest does, as a ring buffer
    /// keeps a recorder's last stretch: a replay left open on a busy
    /// daemon stays bounded, and a step back reaches that far. That holds
    /// while the past loads and while paused too: what had not played
    /// yet goes all the same, and the replay starts again from the start
    /// that is left.
    /// Who was made or removed in what goes is folded into the cast, as a
    /// keyframe takes in the frames before it.
    fn keep(&mut self, event: Value) {
        self.tape.push(Taped::new(&event));
        let gone = TAPE / 10;
        if self.tape.len() <= TAPE {
            return;
        }
        self.cut |= self.played < gone;
        for event in self.tape.drain(..gone).map(|taped| taped.event()) {
            self.prior.keep(&event);
            let Some(name) = event["bot"].as_str() else {
                continue;
            };
            match event["event"].as_str() {
                Some("created" | "forked") => {
                    let bot = made(name, &event["data"]);
                    self.cast.retain(|bot| bot["name"] != name);
                    self.cast.push(bot.clone());
                    self.folded.retain(|bot| bot["name"] != name);
                    self.folded.push(bot);
                }
                Some("deleted") => {
                    self.cast.retain(|bot| bot["name"] != name);
                    self.folded.retain(|bot| bot["name"] != name);
                }
                _ => {}
            }
        }
        self.played = self.played.saturating_sub(gone);
        if let Some(first) = self.tape.first().and_then(|taped| taped.written) {
            self.from = self.from.max(first);
        }
        self.at = self.at.max(self.from as f64);
    }

    /// Gives agents their new models, by name, wherever a step back would
    /// seat them from: one pass over the cast and the tape, however many.
    fn remodel(&mut self, models: &HashMap<&str, &str>) {
        let new = |name: &Value| name.as_str().and_then(|name| models.get(name).copied());
        for bot in self.cast.iter_mut().chain(&mut self.folded) {
            if let Some(model) = new(&bot["name"]) {
                bot["model"] = json!(model);
            }
        }
        for taped in self.tape.iter_mut().filter(|taped| taped.made) {
            let mut event = taped.event();
            if let Some(model) = new(&event["bot"]) {
                event["data"]["model"] = json!(model);
                *taped = Taped::new(&event);
            }
        }
    }

    fn new(from: i64, socket: &std::path::Path) -> Self {
        Replay {
            from,
            at: from as f64,
            speed: REPLAY_SPEED,
            playing: true,
            tick: Instant::now(),
            cast: Vec::new(),
            tape: Vec::new(),
            played: 0,
            ready: false,
            cut: false,
            folded: Vec::new(),
            prior: Prior::default(),
            past: std::sync::Arc::new(std::sync::Mutex::new(haiku::Past::new(socket, from))),
            poems: Vec::new(),
            poem: None,
        }
    }
}

/// Cells of a card a click centres on: a star, its name, its row of the
/// list, or its name in the chat log; `agent` none for the person's.
/// By the agent's place, so a frame clones no names.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Hit {
    row: usize,
    from: usize,
    to: usize,
    agent: Option<usize>,
}

impl Hit {
    fn moved(mut self, rows: usize, cols: usize) -> Self {
        self.row += rows;
        self.from += cols;
        self.to += cols;
        self
    }
}

/// A line of the chat log.
struct Note {
    at: Instant,
    text: String,
    /// The hue of what needs you or failed.
    hue: Option<Color>,
    /// The agents it is about, so a centred sky keeps only its agent's;
    /// in the order its words name them, so a click on a name finds its
    /// own agent where two share a short name.
    about: Vec<String>,
    /// In a replay, when it happened, in Unix ms, which it says for its
    /// time.
    written: Option<i64>,
}

/// The andon cord while it hangs: who pulled it and when; once
/// resumed, who resumed it and when, until the start has rung out.
struct Cord {
    /// The agent that pulled it, by name, or none for the person.
    by: Option<String>,
    /// When it was pulled here: none for a pause already holding when the
    /// view opened, which hangs without its drop.
    pulled: Option<Instant>,
    /// When it was pulled, in Unix ms, for how long the line stood still.
    at_ms: Option<i64>,
    /// Who resumed it (an agent by name, or none for the person), and when.
    lifted: Option<(Option<String>, Instant)>,
}

/// The cord's rope: where it hangs to, the share of the way down, the
/// dots past while tugged, its ink and its gap.
#[derive(Clone, Copy, Debug)]
struct Rope {
    to: (f32, f32),
    share: f32,
    past: f32,
    ink: Ink,
    gap: usize,
}

/// The cord as one frame draws it, in dots.
#[derive(Default)]
struct CordFrame {
    /// The rope down to who pulled it.
    rope: Option<Rope>,
    /// The stop's or the start's rings: where from, how wide, what ink.
    rings: Vec<((f32, f32), f32, Ink)>,
    /// Bursts round who pulled or resumed.
    flares: Vec<((f32, f32), f32, Ink)>,
    /// Where the stop has reached: stars within this many dots of the
    /// point are still while it rings out, or, once resumed, beyond it.
    front: Option<((f32, f32), f32, bool)>,
    /// Who pulled it, drawn in the cord's colour while it hangs.
    puller: Option<End>,
    /// Who resumed it, named while the start rings out.
    resumer: Option<End>,
}

/// A place drawn on the way from one to another.
#[derive(Clone, Copy, Default)]
struct Glide {
    at: (f32, f32),
    from: (f32, f32),
    goal: (f32, f32),
}

impl Drop for View {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl View {
    pub fn open(socket: PathBuf, store: PathBuf) -> Self {
        Self::open_with_wake(socket, store, None)
    }

    pub fn open_waking(
        socket: PathBuf,
        store: PathBuf,
        wake: std::sync::Arc<tokio::sync::Notify>,
    ) -> Self {
        Self::open_with_wake(socket, store, Some(wake))
    }

    fn open_with_wake(
        socket: PathBuf,
        store: PathBuf,
        wake: Option<std::sync::Arc<tokio::sync::Notify>>,
    ) -> Self {
        let (send, feed) = Feeder::with_wake(wake.clone());
        let task = tokio::spawn(follow(socket.clone(), store.clone(), send));
        let mut view = Self::with(socket, feed, task);
        view.resolved = store;
        view.wake = wake;
        view
    }

    fn with(
        socket: PathBuf,
        feed: mpsc::UnboundedReceiver<Fed>,
        task: tokio::task::JoinHandle<()>,
    ) -> Self {
        let now = Instant::now();
        // The haiku every sky of this daemon shows, while it is fresh.
        let store = haiku::Store::new();
        let kept = haiku::Kept::load(&store, &socket);
        let ago = |ms: i64| {
            let ms = (wall_ms() - ms).max(0) as u64;
            now.checked_sub(Duration::from_millis(ms)).unwrap_or(now)
        };
        let fresh = kept.lines.len() == 3 && wall_ms() - kept.at_ms < HOUR.as_millis() as i64;
        let verse = fresh.then(|| Verse {
            by: kept.by.clone(),
            lines: kept.lines.clone(),
            from: ago(kept.at_ms),
            written: ago(kept.at_ms),
            since: ago(kept.since_ms),
            until: None,
            story: None,
        });
        let heir = (kept.holder(wall_ms(), HOUR)).map(|(holder, held)| (holder, ago(held)));
        Self {
            socket,
            resolved: PathBuf::new(),
            feed,
            task,
            agents: Vec::new(),
            index: HashMap::new(),
            inherited: HashMap::new(),
            pending_roles: HashMap::new(),
            reading_roles: false,
            sparks: Vec::new(),
            said: VecDeque::new(),
            pairs: HashMap::new(),
            talks: VecDeque::new(),
            calls: VecDeque::new(),
            sent: HashSet::new(),
            ticker: VecDeque::new(),
            written: None,
            history: None,
            recent: VecDeque::new(),
            opened: Instant::now(),
            laid: false,
            order: Vec::new(),
            live: false,
            ready: false,
            unread: HashSet::new(),
            reread: HashSet::new(),
            asked_stirred: HashMap::new(),
            retry_asks: Default::default(),
            filling: HashSet::new(),
            kept: HashMap::new(),
            kept_from: None,
            paused: false,
            scans: None,
            legend: false,
            zen: false,
            models: false,
            centre: None,
            pick: None,
            hits: Vec::new(),
            person: Glide::default(),
            moved: None,
            listing: false,
            down: None,
            replay: None,
            copies: HashMap::new(),
            title: haiku::Title::new(haiku::Rule::load(), now),
            shown: (kept.by.clone(), kept.at_ms),
            verse,
            fading: None,
            heard: mpsc::unbounded_channel(),
            reading: false,
            store,
            heir,
            claimed: kept.claim.clone(),
            weighed: None,
            ruled: Some(now),
            runtime: tokio::runtime::Handle::current(),
            cord: None,
            store_id: None,
            schedules: Vec::new(),
            seen: None,
            booked: None,
            booking: false,
            bookings: HashMap::new(),
            told: HashMap::new(),
            settings: Vec::new(),
            wake: None,
        }
    }

    /// Stop following while the view is put aside, so nothing piles up
    /// unread.
    pub fn pause(&mut self) {
        self.paused = true;
        self.task.abort();
        self.scans = None;
    }

    /// Follow again after a pause, from a fresh listing; a replay reads
    /// its tape again and goes on from where it was.
    pub fn resume(&mut self) {
        if !self.task.is_finished() && !self.paused {
            return;
        }
        self.paused = false;
        self.restart();
    }

    fn restart(&mut self) {
        self.task.abort();
        self.scans = None;
        let (send, feed) = Feeder::with_wake(self.wake.clone());
        self.feed = feed;
        self.task = match &mut self.replay {
            Some(replay) => {
                replay.cast.clear();
                replay.tape.clear();
                replay.prior = Prior::default();
                replay.played = 0;
                replay.ready = false;
                tokio::spawn(tape(self.socket.clone(), replay.from, send))
            }
            None => tokio::spawn(follow(self.socket.clone(), self.resolved.clone(), send)),
        };
        // Read afresh: agents removed meanwhile go, and who talked to whom
        // is read again from the turns kept.
        self.forget();
        self.live = false;
        self.ready = false;
        self.unread.clear();
        self.reread.clear();
        self.asked_stirred.clear();
        self.retry_asks = Default::default();
        self.filling.clear();
        self.down = None;
        // The new connection's greeting says whether it still hangs.
        self.cord = None;
    }

    /// Let go of every agent and what they did, to draw them again.
    fn forget(&mut self) {
        self.bookings.clear();
        self.inherited.clear();
        self.pending_roles.clear();
        self.agents.clear();
        self.index.clear();
        self.said.clear();
        self.pairs.clear();
        self.talks.clear();
        self.sent.clear();
        self.settings.clear();
        self.laid = false;
        self.sparks.clear();
    }

    /// Play the past back from `from` (Unix ms), or, with none, watch live
    /// again. Either way the sky is read anew, and the chat log with it.
    pub fn replay(&mut self, from: Option<i64>) {
        self.replay = from.map(|from| Replay::new(from, &self.socket));
        self.ticker.clear();
        self.recent.clear();
        self.calls.clear();
        // A replay shows the haikus that were up then; live again, the
        // file's shows anew.
        (self.verse, self.fading) = (None, None);
        self.shown = (String::new(), 0);
        // Read at once, the replay's haikus or the file's.
        self.weighed = None;
        self.restart();
    }

    /// Whether the past is playing back.
    pub fn replaying(&self) -> bool {
        self.replay.is_some()
    }

    /// Whether the follow ended, as when the daemon went: `resume`
    /// follows again.
    pub fn down(&self) -> bool {
        self.down.is_some()
    }

    /// Whether anything in the sky is animating at `now` (glides, sparks,
    /// ripples, twinkles, glows, breathing working stars, pulses, cord,
    /// haiku streaming/fading, setting stars, opening, or an active replay).
    pub fn moving(&self, now: Instant) -> bool {
        if self.opening()
            || !self.feed.is_empty()
            || !self.heard.1.is_empty()
            || self.replay.as_ref().is_some_and(|replay| replay.playing)
            || !self.sparks.is_empty()
            || self
                .moved
                .is_some_and(|at| now.saturating_duration_since(at) < GLIDE)
            || self.cord.is_some()
            || self.fading.is_some()
            || !self.settings.is_empty()
            || self
                .verse
                .as_ref()
                .is_some_and(|verse| self.verse_moving(verse, now))
        {
            return true;
        }
        self.agents.iter().any(|agent| {
            agent.in_sky()
                && (agent.running.is_some()
                    || agent
                        .ripple
                        .is_some_and(|(at, _)| now.saturating_duration_since(at) < RIPPLE)
                    || agent
                        .twinkle
                        .is_some_and(|(at, _, _)| now.saturating_duration_since(at) < TWINKLE)
                    || agent
                        .fired
                        .is_some_and(|at| now.saturating_duration_since(at) < TICK_FLASH)
                    || (agent.state() == Some(State::NeedsYou)
                        && agent.asked.is_some_and(|at| {
                            crate::look::beating(now.saturating_duration_since(at))
                        }))
                    || agent.glow(now) > 0.08
                    || agent.heated.is_some_and(|at| {
                        0.5f32.powf(now.saturating_duration_since(at).as_secs_f32() / HALF_LIFE)
                            > 0.08
                    }))
        })
    }

    fn verse_moving(&self, verse: &Verse, now: Instant) -> bool {
        if now < verse.from {
            return true;
        }
        let t = match (verse.story, &self.replay) {
            (Some(at), Some(replay)) => ((replay.at - at as f64) / 1000.0).max(0.0) as f32,
            _ => now.saturating_duration_since(verse.from).as_secs_f32(),
        };
        let mut word = 0usize;
        let mut last = 0.0f32;
        for (row, line) in verse.lines.iter().enumerate() {
            for _ in line.split_whitespace() {
                last = word as f32 * WORD + row as f32 * LINE_BREATH;
                word += 1;
            }
        }
        t < last + LINE_BREATH
    }

    /// Take what the follow brought, and let what landed light up.
    pub fn drain(&mut self) {
        let now = Instant::now();
        if let Some(scans) = &self.scans {
            for name in self.retry_asks.ready(now) {
                if !self.asked_stirred.contains_key(&name)
                    && let Some(at) = self.agent(&name)
                    && let agent = &self.agents[at]
                    && !agent.gone
                {
                    let ran = agent.running.is_some();
                    if scans
                        .send((name.clone(), agent.ended.filter(|_| !ran), ran))
                        .is_ok()
                    {
                        self.asked_stirred
                            .insert(name.clone(), agent.waits.stirred(&name));
                    }
                }
            }
        }
        // At most half a frame's work: what is left waits for the next
        // frame, so a burst slows the sky's catching up, not its keys.
        // What each event held of the room goes back as it is taken.
        while now.elapsed() < FRAME / 2
            && let Ok(Fed(feed, _room)) = self.feed.try_recv()
        {
            match feed {
                // A replay seats who was here once its tape is in.
                Feed::Roll(bots) if let Some(replay) = &mut self.replay => {
                    // The listing's model is each agent's model now, which
                    // no event says again: an agent made in the replay
                    // takes it too, from the roll read once the tape is in.
                    let models: HashMap<&str, &str> = (bots.iter())
                        .filter_map(|bot| Some((bot["name"].as_str()?, bot["model"].as_str()?)))
                        .collect();
                    replay.remodel(&models);
                    // Who the tape's let-go start made is here then, though
                    // the listing of now may no longer name them. A name
                    // used again is someone else, told apart by id as
                    // `seek` tells them.
                    let mut listed: HashMap<&str, Vec<Option<i64>>> = HashMap::new();
                    for bot in &bots {
                        if let Some(name) = bot["name"].as_str() {
                            listed.entry(name).or_default().push(bot["bot_id"].as_i64());
                        }
                    }
                    let folded: Vec<Value> = (replay.folded.iter())
                        .filter(|bot| {
                            let id = bot["bot_id"].as_i64();
                            !bot["name"]
                                .as_str()
                                .and_then(|name| listed.get(name))
                                .is_some_and(|ids| {
                                    ids.iter().any(|listed| {
                                        id.is_none() || listed.is_none() || *listed == id
                                    })
                                })
                        })
                        .cloned()
                        .collect();
                    replay.cast = bots;
                    replay.cast.extend(folded);
                }
                Feed::Tape(event) => {
                    if let Some(replay) = &mut self.replay {
                        replay.keep(event);
                    }
                }
                Feed::Store(store) => self.store_id = Some(store),
                Feed::Prior(prior) => {
                    if let Some(replay) = &mut self.replay {
                        replay.prior = prior;
                    }
                }
                Feed::Ready if self.replay.as_ref().is_some_and(|r| !r.ready) => {
                    self.live = true;
                    let at = self.replay.as_ref().map_or(0.0, |r| r.at);
                    if let Some(replay) = &mut self.replay {
                        replay.ready = true;
                        replay.cut = false;
                        replay.tick = now;
                    }
                    self.seek(at, now);
                }
                Feed::Roll(bots) => {
                    self.inherited.clear();
                    self.pending_roles.clear();
                    let listed: HashSet<&str> =
                        bots.iter().filter_map(|bot| bot["name"].as_str()).collect();
                    for agent in &mut self.agents {
                        agent.gone = !listed.contains(agent.name.as_str());
                    }
                    for bot in &bots {
                        self.seat_listed(bot);
                    }
                }
                Feed::Roster(agents) => {
                    for ((name, id), by) in agents {
                        let (made_by, made_by_id) = by.unzip();
                        self.index.insert(name.clone(), self.agents.len());
                        self.agents.push(Agent {
                            name,
                            id,
                            made_by,
                            made_by_id: made_by_id.flatten(),
                            closed: true,
                            ..Agent::default()
                        });
                    }
                    self.laid = false;
                }
                Feed::Open(bots) => {
                    self.inherited.clear();
                    self.pending_roles.clear();
                    for agent in &mut self.agents {
                        agent.listed = false;
                    }
                    for bot in &bots {
                        self.seat_listed(bot);
                    }
                    for agent in self.agents.iter_mut().filter(|agent| !agent.listed) {
                        self.laid &= !agent.in_sky();
                        (agent.closed, agent.setting, agent.running) = (true, false, None);
                        let name = agent.name.clone();
                        agent.waits.asked(&name, Vec::new());
                    }
                }
                Feed::Found(bots) => {
                    for bot in &bots {
                        // One listed as open, or made since, has been
                        // followed since: its row says nothing new.
                        let known = bot["name"].as_str().and_then(|name| self.agent(name));
                        if !known.is_some_and(|at| {
                            self.agents[at].listed && self.agents[at].id == bot["bot_id"].as_i64()
                        }) {
                            self.seat_listed(bot);
                        }
                    }
                }
                Feed::AllFound => {
                    for agent in &mut self.agents {
                        agent.gone |= !agent.listed;
                    }
                }
                Feed::Past(event) => self.event(&event, now, false),
                Feed::Talked(talked) => self.talked(talked, now),
                Feed::Through(cursor) => self.keep_talked(cursor, now),
                // What the daemon lists, in place of what each agent held;
                // and each agent has its questions read, as asked before
                // the sky opened.
                Feed::Held(calls) => {
                    let mut by: HashMap<String, Vec<crate::needs::Held>> = HashMap::new();
                    for held in calls {
                        by.entry(held.bot.clone()).or_default().push(held);
                    }
                    let mut known = Vec::new();
                    // What was read before, and agents at work, are read
                    // first, and the sky waits for them; idle agents never
                    // read, after, while the sky shows.
                    let mut never = Vec::new();
                    for agent in &mut self.agents {
                        let held = by.remove(&agent.name).unwrap_or_default();
                        let name = agent.name.clone();
                        agent.waits.held(held, |bot| bot == name);
                        if agent.gone {
                            continue;
                        }
                        // A lead can withdraw a question, or an answer
                        // wait in line, without advancing the task's turn.
                        // Only a negative read is reusable at that turn.
                        let kept = (self.kept.get(&name)).filter(|(turn, seen)| {
                            agent.running.is_none() && agent.ended == Some(*turn) && seen.is_empty()
                        });
                        if let Some((_, seen)) = kept {
                            known.push((name, seen.clone()));
                        } else if crate::resolved::done(agent.closed, agent.running.is_some()) {
                            // Closed since its last turn, by itself or its
                            // lead: done, no question of its is open,
                            // whatever its history holds, so it is not read.
                            known.push((name, crate::needs::Seen::default()));
                        } else if let Some(scans) = &self.scans {
                            // At rest, read as of the turn it ended.
                            let (ran, turn) = match agent.running {
                                Some(_) => (true, None),
                                None => (false, agent.ended),
                            };
                            (self.asked_stirred.entry(name.clone()))
                                .or_insert(agent.waits.stirred(&name));
                            match self.kept.contains_key(&name) || ran {
                                // Idle and never read, as every agent as
                                // the sky opens: the sky shows without it.
                                // One at work is waited for.
                                false => never.push((name, turn)),
                                true => {
                                    if scans.send((name.clone(), turn, ran)).is_ok() {
                                        self.unread.insert(name);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(scans) = &self.scans {
                        for (name, turn) in never {
                            if scans.send((name.clone(), turn, false)).is_ok() {
                                self.filling.insert(name);
                            }
                        }
                    }
                    for (name, seen) in known {
                        self.answered(&name, seen.into());
                    }
                }
                Feed::Scans(scans) => self.scans = Some(scans),
                // One read outstanding per agent: the generation it
                // started at still belongs to this result.
                Feed::Asked(name, turn, seen, ran) => {
                    // An answer came or went in its line since the read was
                    // asked for: what was read is older, and read again.
                    let asked = self.asked_stirred.remove(&name);
                    if let Some(at) = self.agent(&name)
                        && let agent = &self.agents[at]
                        && let stirred = agent.waits.stirred(&name)
                        && asked.is_some_and(|was| was != stirred)
                        && let Some(scans) = &self.scans
                    {
                        let ran = agent.running.is_some();
                        let turn = agent.ended.filter(|_| !ran);
                        if scans.send((name.clone(), turn, ran)).is_ok() {
                            self.asked_stirred.insert(name, stirred);
                            continue;
                        }
                    }
                    let Some(seen) = seen else {
                        self.retry_asks.failed(&name);
                        self.unread.remove(&name);
                        self.filling.remove(&name);
                        continue;
                    };
                    self.retry_asks.clear(&name);
                    // Read while its turn ran, it holds that turn only so
                    // far: what came after, an answer taken in, is unread.
                    // Ended since, it is read on from there now, and shown
                    // then; running still, once its turn ends.
                    if ran && let Some(at) = self.agent(&name) {
                        let agent = &self.agents[at];
                        if agent.running.is_some() {
                            self.reread.insert(name.clone());
                        } else if let Some(scans) = &self.scans
                            && scans.send((name.clone(), agent.ended, false)).is_ok()
                        {
                            let stirred = agent.waits.stirred(&name);
                            self.asked_stirred.insert(name, stirred);
                            continue;
                        }
                    }
                    self.unread.remove(&name);
                    self.filling.remove(&name);
                    // Kept as the turn it ended, read at rest after it.
                    if !ran
                        && let Some(at) = self.agent(&name)
                        && let agent = &self.agents[at]
                        && agent.running.is_none()
                        && let Some(turn) = turn.filter(|turn| agent.ended == Some(*turn))
                    {
                        self.kept.insert(name.clone(), (turn, seen.seen.clone()));
                    }
                    self.answered(&name, *seen);
                }
                Feed::Daemon(from) => {
                    // Another daemon's store numbers its agents' turns
                    // anew: what was read from the one before is no use.
                    if self.kept_from.as_ref().is_some_and(|was| *was != from) {
                        self.kept.clear();
                    }
                    self.kept_from = Some(from);
                }
                Feed::Live(event) => {
                    self.live = true;
                    self.event(&event, now, true);
                    // A turn that ended unsure of its questions is read,
                    // and one whose question was read while it ran.
                    if let Some(at) = event["bot"].as_str().and_then(|bot| self.agent(bot)) {
                        let mut due = self.agents[at].waits.due();
                        let name = &self.agents[at].name;
                        if event["event"] == "turn_finished"
                            && self.agents[at].running.is_none()
                            && self.reread.remove(name)
                            && !due.iter().any(|(due, _)| due == name)
                        {
                            due.push((name.clone(), self.agents[at].ended));
                        }
                        let ran = self.agents[at].running.is_some();
                        for (name, turn) in due {
                            let stirred = self.agents[at].waits.stirred(&name);
                            // A newer event makes the in-flight read
                            // retry. Don't let a second queued result
                            // consume that retry's generation.
                            if let Some(scans) = &self.scans
                                && !self.asked_stirred.contains_key(&name)
                                && scans.send((name.clone(), turn, ran)).is_ok()
                            {
                                self.asked_stirred.insert(name, stirred);
                            }
                        }
                    }
                }
                Feed::Model(name, model) => {
                    // A replay seats agents again on a step back, from its
                    // cast and its tape: they take the new model too, as
                    // the listing gives every agent its model of now.
                    if let Some(replay) = &mut self.replay {
                        replay.remodel(&HashMap::from([(name.as_str(), model.as_str())]));
                    }
                    if let Some(at) = self.agent(&name) {
                        self.agents[at].set_model(&model);
                    }
                }
                Feed::Ready => (self.live, self.ready) = (true, true),
                Feed::Down(why) => self.down = Some(why),
            }
        }
        // The tape let go of what had not played: the replay starts again
        // from what is left, seated as it was then.
        if let Some(replay) = self.replay.as_mut().filter(|r| r.ready && r.cut) {
            replay.cut = false;
            let from = replay.from as f64;
            self.seek(from, now);
        }
        self.play(now);
        self.sweep();
        self.sweep_cord(now);
        self.land(now);
        self.settle(now);
        self.reign(now);
        self.read_roles();
    }

    /// Coalesce live changes behind at most one batch. The feed doesn't
    /// wait on a slow folder, and a still sky has no roles to poll.
    fn read_roles(&mut self) {
        if self.reading_roles || self.pending_roles.is_empty() {
            return;
        }
        self.reading_roles = true;
        let pending = std::mem::take(&mut self.pending_roles);
        let (send, wake) = (self.heard.0.clone(), self.wake.clone());
        self.runtime.spawn_blocking(move || {
            let mut labels = project::LeadLabels::default();
            let found = pending
                .into_iter()
                .map(|(name, folder)| {
                    let role = labels.folder(&folder).1;
                    (name, folder, role)
                })
                .collect();
            if send.send(Heard::Roles(found)).is_ok()
                && let Some(wake) = wake
            {
                wake.notify_one();
            }
        });
    }

    fn refresh_role(&mut self, name: &str) {
        if let Some(folder) = self.inherited.get_mut(name)
            && let Some(&at) = self.index.get(name)
        {
            self.agents[at].role = Default::default();
            *folder = Arc::from(folder.as_ref());
            self.pending_roles.insert(name.to_owned(), folder.clone());
        }
    }

    /// Take the haikus written and let an hour-old one go; then, live,
    /// pass the busiest title by its rule, and have a new holder write.
    fn reign(&mut self, now: Instant) {
        while let Ok(heard) = self.heard.1.try_recv() {
            match heard {
                Heard::Roles(found) => {
                    self.reading_roles = false;
                    for (name, folder, role) in found {
                        if self
                            .inherited
                            .get(&name)
                            .is_some_and(|now| Arc::ptr_eq(now, &folder))
                            && let Some(at) = self.agent(&name)
                        {
                            self.agents[at].role = role;
                        }
                    }
                }
                // A replay shows the past's; live again, the file has it.
                Heard::Poem(..) if self.replay.is_some() => {}
                Heard::Poem(by, at, lines) => {
                    self.shown = (by.clone(), at);
                    self.recite(by, lines, at, now);
                }
                Heard::Schedules(found) => {
                    self.booking = false;
                    self.timetable(found, now);
                }
                Heard::Poems(poems) => {
                    self.reading = false;
                    if let Some(replay) = &mut self.replay {
                        replay.poems = poems;
                    }
                }
                Heard::Read(kept, rule) => {
                    self.reading = false;
                    if let Some(rule) = rule {
                        self.title.rule = rule;
                    }
                    self.heed(*kept, now);
                }
            }
        }
        if self.replay.is_some() {
            self.replayed_verse(now);
        } else if (self.verse.as_ref())
            .is_some_and(|verse| now.saturating_duration_since(verse.written) > HOUR)
        {
            self.fading = self.verse.take().map(|verse| (verse, now));
        }
        if (self.fading.as_ref()).is_some_and(|(_, at)| now.duration_since(*at) > FADE) {
            self.fading = None;
        }
        if !self.live {
            return;
        }
        if self
            .weighed
            .is_some_and(|at| now.duration_since(at) < Duration::from_secs(1))
        {
            return;
        }
        self.weighed = Some(now);
        // The file read again, for what other skies wrote, and the rule as
        // /config says now and then: haikus turned on or off, or the cap
        // moved, since the sky opened.
        if !self.reading && self.replay.is_some() {
            // A replay reads the haikus written since it last read as it
            // goes: one another sky writes while it plays shows when the
            // replay reaches it.
            self.reading = true;
            let store = self.store.clone();
            let past = (self.replay.as_ref()).map(|replay| replay.past.clone());
            let send = self.heard.0.clone();
            self.runtime.spawn_blocking(move || {
                let Some(past) = past else {
                    return;
                };
                let Ok(mut past) = past.lock() else {
                    return;
                };
                past.read(&store);
                let _ = send.send(Heard::Poems(past.poems.clone()));
            });
        } else if !self.reading {
            self.reading = true;
            let rule = self
                .ruled
                .is_none_or(|at| now.duration_since(at) >= RULE_READ);
            if rule {
                self.ruled = Some(now);
            }
            let (store, socket) = (self.store.clone(), self.socket.clone());
            let send = self.heard.0.clone();
            self.runtime.spawn_blocking(move || {
                let rule = rule.then(haiku::Rule::load);
                let _ = send.send(Heard::Read(
                    Box::new(haiku::Kept::load(&store, &socket)),
                    rule,
                ));
            });
        }
        // The triggers read again: each tick's next time, and a schedule
        // made outside a `triggers` call, as from a shell. A replay draws
        // no ticks: they are now's.
        if self.replay.is_none()
            && !self.booking
            && let Some(store) = self.store_id.clone()
            && self
                .booked
                .is_none_or(|at| now.duration_since(at) >= SCHEDULE_READ)
        {
            (self.booking, self.booked) = (true, Some(now));
            let send = self.heard.0.clone();
            self.runtime.spawn_blocking(move || {
                let found = crate::trigger::Places::home()
                    .map(|places| crate::trigger::upcoming(&places, &store, wall_ms() / 1000))
                    .unwrap_or_default();
                let _ = send.send(Heard::Schedules(found));
            });
        }
        if self.replay.is_some() || !self.title.rule.on {
            return;
        }
        if let Some((name, since)) = self.heir.take()
            && self.agent(&name).is_some()
        {
            self.title.holder = Some((name, since));
        }
        let (index, agents) = (&self.index, &self.agents);
        let gone = |name: &str| index.get(name).is_none_or(|&at| agents[at].gone);
        let Some(name) = self.title.crown(now, gone) else {
            return;
        };
        if let Some(verse) = &mut self.verse
            && verse.by != name
        {
            verse.until.get_or_insert(now);
        }
        let since = wall_ms();
        let (store, socket) = (self.store.clone(), self.socket.clone());
        let send = self.heard.0.clone();
        // Counted in the file before it is spent, by the rule as /config
        // says then, or not written at all; kept for every sky as it comes,
        // this one closed or not, and only for its claim, should a newer
        // one have taken over meanwhile.
        self.runtime.spawn(async move {
            let (claim, claim_socket, claim_name) = (store.clone(), socket.clone(), name.clone());
            let claimed = tokio::task::spawn_blocking(move || {
                let rule = haiku::Rule::load();
                haiku::Kept::update(&claim, &claim_socket, |kept| {
                    kept.claim(&rule, &claim_name, since, since)
                })
                .is_some_and(|(claimed, _)| claimed)
                .then_some(rule.keep)
            });
            let Ok(Some(keep)) = claimed.await else {
                return;
            };
            // One that writes none leaves the haiku before showing, here
            // and in every sky, and says why in the file.
            let written = haiku::write(socket.clone(), name.clone()).await;
            let kept = tokio::task::spawn_blocking(move || {
                let at = wall_ms();
                match written {
                    Ok(lines) => {
                        haiku::Kept::publish(&store, &socket, &name, since, &lines, at, keep)
                            .then(|| Heard::Poem(name, at, lines.to_vec()))
                    }
                    Err(why) => {
                        haiku::Kept::unwritten(&store, &socket, &name, since, why, at);
                        None
                    }
                }
            });
            if let Ok(Some(poem)) = kept.await {
                let _ = send.send(poem);
            }
        });
    }

    /// The file as read: a haiku another sky wrote shows here too, and its
    /// writer holds the title here as there.
    fn heed(&mut self, kept: haiku::Kept, now: Instant) {
        if !self.live || self.replay.is_some() {
            return;
        }
        // The title follows the claim, not the haiku shown: a claim that
        // wrote nothing still holds it.
        if kept.claim != self.claimed {
            self.claimed = kept.claim.clone();
            if let Some((holder, held_ms)) = kept.holder(wall_ms(), HOUR) {
                let held = (wall_ms() - held_ms).max(0) as u64;
                let since = now.checked_sub(Duration::from_millis(held)).unwrap_or(now);
                match self.agent(&holder) {
                    Some(_) => self.title.holder = Some((holder, since)),
                    None => self.heir = Some((holder, since)),
                }
            }
        }
        let new = (kept.by != self.shown.0 || kept.at_ms != self.shown.1) && kept.lines.len() == 3;
        if !new {
            return;
        }
        self.shown = (kept.by.clone(), kept.at_ms);
        self.recite(kept.by, kept.lines, kept.at_ms, now);
    }

    /// The triggers as read: a new one no `triggers` call told of is told
    /// now, for whom and how often, though not who made it.
    fn timetable(&mut self, found: Vec<crate::trigger::Upcoming>, now: Instant) {
        let ids: HashSet<(String, String)> = (found.iter())
            .map(|u| (u.name.clone(), u.generation.clone()))
            .collect();
        self.told.retain(|_, at| now.duration_since(*at) < TOLD);
        if let Some(seen) = &self.seen {
            let new: Vec<(String, String)> = (found.iter())
                .filter(|u| !seen.contains(&(u.name.clone(), u.generation.clone())))
                .filter(|u| !self.told.contains_key(&u.name))
                .map(|u| (u.bot.clone(), u.when.clone()))
                .collect();
            for (bot, when) in new {
                let at = self.agent(&bot);
                let whom = at.map_or(bot, |at| self.short(at));
                let said = format!("{whom} {}, new", said_when(&when));
                self.say(now, said, None, &Vec::from_iter(at));
            }
        }
        (self.seen, self.schedules) = (Some(ids), found);
    }

    /// A `triggers` call made a schedule: a spark from who made it to its
    /// agent's tick, and a line in the log.
    fn booked(&mut self, by: usize, booking: Booking, now: Instant) {
        self.told.insert(booking.name, now);
        let to = self.agent(&booking.bot);
        let whom = to.map_or_else(|| short(&booking.bot), |to| self.short(to));
        let maker = match to == Some(by) {
            true => "itself".to_owned(),
            false => self.short(by),
        };
        // What the schedule is first, as the log is narrow.
        let said = format!("{whom} {}, by {maker}", said_when(&booking.when));
        // In the order the line names them: whom, then its maker.
        let about: Vec<usize> = to.into_iter().chain(std::iter::once(by)).collect();
        self.say(now, said, None, &about);
        if let Some(to) = to {
            // A spark of its own: no message, so no count of them.
            let agent = &mut self.agents[by];
            (agent.lit, agent.heated, agent.flash) = (Some(now), Some(now), None);
            agent.heat = agent.warmth(now) + 1.0;
            self.sparks.push(Spark {
                from: End::Agent(by),
                to: End::Tick(to),
                born: now,
                color: None,
            });
        }
    }

    /// In a replay, the haiku up at its time, as it was then: written
    /// within the hour before, the last of them; none, and the one shown
    /// fades.
    fn replayed_verse(&mut self, now: Instant) {
        let Some(replay) = self.replay.as_mut().filter(|replay| replay.ready) else {
            return;
        };
        let at = replay.at as i64;
        let hour = HOUR.as_millis() as i64;
        let up = (replay.poems.iter().rev())
            .find(|poem| poem.at_ms <= at && at - poem.at_ms < hour)
            .cloned();
        let poem = up.as_ref().map(|poem| poem.at_ms);
        if poem == replay.poem {
            return;
        }
        replay.poem = poem;
        let old = self.verse.take();
        let Some(up) = up else {
            self.fading = old.map(|old| (old, now));
            return;
        };
        // Its time is the replay's: it takes over from the one before at
        // once, hours apart as they were written.
        self.fading = old.map(|old| (old, now));
        // Signed for as long as its writer had held the title then.
        let held = Duration::from_millis((up.at_ms - up.since_ms).max(0) as u64);
        self.verse = Some(Verse {
            by: up.by,
            lines: up.lines,
            from: now,
            written: now,
            since: now.checked_sub(held).unwrap_or(now),
            until: Some(now),
            story: Some(up.at_ms),
        });
    }

    /// Show `lines` by `by`, written at `at_ms`, once the haiku before has
    /// faded: an hour from when it was written, however late it came.
    fn recite(&mut self, by: String, lines: Vec<String>, at_ms: i64, now: Instant) {
        let age = Duration::from_millis((wall_ms() - at_ms).max(0) as u64);
        if age > HOUR {
            return;
        }
        let written = now.checked_sub(age).unwrap_or(now);
        let since = (self.title.holder.as_ref())
            .filter(|(name, _)| *name == by)
            .map_or(now, |(_, since)| *since);
        let from = match self.verse.take() {
            Some(old) => {
                self.fading = Some((old, now));
                now + FADE
            }
            None => now,
        };
        self.verse = Some(Verse {
            by,
            lines,
            from,
            written,
            since,
            until: None,
            story: None,
        });
    }

    /// The haiku's rows: its three lines streaming in a word at a time,
    /// in the text's own weight, each word up from faint through muted,
    /// then its writer signed muted; the one before all faint as it fades;
    /// in a replay, the one up then.
    fn haiku(&self, now: Instant) -> Vec<Line<'static>> {
        let showing = self.verse.as_ref().filter(|verse| now >= verse.from);
        let (verse, faded) = match (showing, &self.fading) {
            (Some(verse), _) => (verse, false),
            (None, Some((old, _))) => (old, true),
            (None, None) => return Vec::new(),
        };
        let t = match (verse.story, &self.replay) {
            (Some(at), Some(replay)) => ((replay.at - at as f64) / 1000.0).max(0.0) as f32,
            _ => now.saturating_duration_since(verse.from).as_secs_f32(),
        };
        let mut lines = Vec::new();
        let mut word = 0;
        let mut last = 0.0;
        for (row, line) in verse.lines.iter().enumerate() {
            let mut spans = Vec::new();
            for text in line.split_whitespace() {
                let shows = word as f32 * WORD + row as f32 * LINE_BREATH;
                (word, last) = (word + 1, shows);
                if !faded && t < shows {
                    continue;
                }
                let ink = match () {
                    _ if faded || t < shows + WORD / 2.0 => Ink::Faint,
                    _ if t < shows + WORD => Ink::Muted,
                    _ => Ink::Plain,
                };
                if !spans.is_empty() {
                    spans.push(Span::raw(" "));
                }
                spans.push(Span::styled(text.to_owned(), ink.style()));
            }
            lines.push(Line::from(spans));
        }
        if faded || t >= last + LINE_BREATH {
            let name = self
                .agent(&verse.by)
                .map_or(verse.by.clone(), |at| self.short(at));
            let held = verse
                .until
                .unwrap_or(now)
                .saturating_duration_since(verse.since);
            let minutes = (held.as_secs() / 60).max(1);
            lines.push(Line::default());
            let ink = if faded { Ink::Faint } else { Ink::Muted };
            for signed in signature(&name, minutes, haiku::WIDTH) {
                lines.push(Line::from(Span::styled(signed, ink.style())));
            }
        }
        lines
    }

    /// Move a replay on by the time since the last frame, at its speed,
    /// and play what was written up to there.
    fn play(&mut self, now: Instant) {
        let Some(replay) = &mut self.replay else {
            return;
        };
        if !replay.ready {
            return;
        }
        if replay.playing {
            let ran = now.duration_since(replay.tick).as_secs_f64() * 1000.0;
            replay.at = (replay.at + ran * f64::from(replay.speed)).min(wall_ms() as f64);
        }
        replay.tick = now;
        self.played_to(now);
    }

    /// Play every event written by the replay's `at`, each stamped as
    /// long ago as it would have been, at this speed, had it played: so
    /// a jump leaves trails and counts as playing would, its sparks long
    /// landed.
    fn played_to(&mut self, now: Instant) {
        loop {
            let Some(replay) = &mut self.replay else {
                return;
            };
            let Some(taped) = replay.tape.get(replay.played) else {
                return;
            };
            let written = taped.written.unwrap_or(replay.from) as f64;
            if written > replay.at {
                return;
            }
            let ago = (replay.at - written) / f64::from(replay.speed) / 1000.0;
            let stamp = now
                .checked_sub(Duration::from_secs_f64(ago))
                .unwrap_or(self.opened.min(now));
            let age = Duration::from_secs_f64((replay.at - written).max(0.0) / 1000.0);
            let event = taped.event();
            replay.played += 1;
            self.written = Some(written as i64);
            self.history = Some((now, age));
            self.event(&event, stamp, true);
            (self.written, self.history) = (None, None);
        }
    }

    /// Go to `at` (Unix ms) in a replay: back means from the start again,
    /// who was here seated anew.
    fn seek(&mut self, at: f64, now: Instant) {
        let Some(replay) = &mut self.replay else {
            return;
        };
        let at = at.clamp(replay.from as f64, wall_ms() as f64);
        if !replay.ready {
            replay.at = at;
            return;
        }
        if at < replay.at || replay.played == 0 {
            replay.played = 0;
            // Who the tape makes waits for its making; a name used again
            // is someone else, told apart by id as `seat` tells them.
            let mut made: HashMap<String, Vec<Option<i64>>> = HashMap::new();
            for event in (replay.tape.iter().filter(|taped| taped.made)).map(Taped::event) {
                if let Some(name) = event["bot"].as_str() {
                    made.entry(name.to_owned())
                        .or_default()
                        .push(event["data"]["bot_id"].as_i64());
                }
            }
            let cast: Vec<Value> = (replay.cast.iter())
                .filter(|bot| {
                    let Some(name) = bot["name"].as_str() else {
                        return false;
                    };
                    let id = bot["bot_id"].as_i64();
                    !made.get(name).is_some_and(|ids| {
                        id.is_none() || ids.iter().any(|made| made.is_none() || *made == id)
                    })
                })
                .cloned()
                .collect();
            replay.at = at;
            let from = replay.from;
            let prior: Vec<Value> = replay.prior.told.values().cloned().collect();
            self.forget();
            self.ticker.clear();
            self.recent.clear();
            self.calls.clear();
            for bot in &cast {
                // All idle: what they did then plays from the tape, and
                // what the listing says they did after its start is not
                // known yet. Done then only if closed before the tape
                // starts, as no turn has started since: one closed on the
                // tape is in the sky until its close plays.
                if let Some(at) = self.seat(bot) {
                    let agent = &mut self.agents[at];
                    agent.running = None;
                    agent.rested = agent.rested.filter(|&rested| rested <= from);
                    agent.closed = bot["closed_ms"].as_i64().is_some_and(|ms| ms < from);
                }
            }
            // Who had talked before, as live reads past turns: the whole
            // web from the first frame, not only the window's.
            for event in &prior {
                self.event(event, now, false);
            }
        }
        if let Some(replay) = &mut self.replay {
            replay.at = at;
        }
        self.played_to(now);
        // A step or a jump sets no star: who closed on the way is gone.
        if !self.settings.is_empty() {
            self.settings.clear();
            self.laid = false;
        }
        for agent in &mut self.agents {
            agent.setting = false;
        }
    }

    /// Let removed agents go for good, and whatever pointed at them.
    fn sweep(&mut self) {
        if !self.agents.iter().any(|agent| agent.gone) {
            return;
        }
        let mut moved = vec![None; self.agents.len()];
        let mut kept = 0;
        for (at, agent) in self.agents.iter().enumerate() {
            if !agent.gone {
                moved[at] = Some(kept);
                kept += 1;
            }
        }
        let end = |end: End| match end {
            End::Person => Some(End::Person),
            End::Agent(at) => moved[at].map(End::Agent),
            End::Rim(at) => moved[at].map(End::Rim),
            End::Tick(at) => moved[at].map(End::Tick),
        };
        self.agents.retain(|agent| !agent.gone);
        for agent in &mut self.agents {
            agent.sender = agent.sender.and_then(end);
        }
        self.sparks
            .retain_mut(|spark| match (end(spark.from), end(spark.to)) {
                (Some(from), Some(to)) => {
                    (spark.from, spark.to) = (from, to);
                    true
                }
                _ => false,
            });
        self.said = (self.said.iter())
            .filter_map(|&(when, a, b)| Some((when, moved[a]?, moved[b]?)))
            .collect();
        self.pairs = HashMap::new();
        for &(_, a, b) in &self.said {
            *self.pairs.entry(pair(a, b)).or_default() += 1;
        }
        self.talks = (self.talks.iter())
            .filter_map(|&(a, b)| Some((moved[a]?, moved[b]?)))
            .collect();
        self.settings = (self.settings.iter())
            .filter_map(|&(at, since)| Some((moved[at]?, since)))
            .collect();
        self.index = (self.agents.iter().enumerate())
            .map(|(at, agent)| (agent.name.clone(), at))
            .collect();
        self.laid = false;
    }

    fn land(&mut self, now: Instant) {
        // Each lands when its flight ends, in that order: a replay's jump
        // lands many at once, long ago.
        let mut landed = Vec::new();
        self.sparks.retain(|spark| {
            let done = now.duration_since(spark.born) >= FLIGHT;
            if done {
                landed.push((spark.born + FLIGHT, spark.to, spark.color));
            }
            !done
        });
        landed.sort_by_key(|&(at, ..)| at);
        for (when, to, color) in landed {
            if let End::Agent(at) = to {
                let agent = &mut self.agents[at];
                // A replay's jump can land an older message after the agent
                // sent a newer one: it adds its heat, decayed to the newer
                // time, and leaves that glow as it is.
                if let Some(later) = agent.heated.filter(|&heated| heated > when) {
                    let ago = later.duration_since(when).as_secs_f32();
                    agent.heat += 0.5f32.powf(ago / HALF_LIFE);
                    continue;
                }
                agent.lit = Some(when);
                agent.heat = agent.warmth(when) + 1.0;
                agent.heated = Some(when);
                agent.flash = color;
            }
        }
        let old = |at: &Instant| now.duration_since(*at) > HOUR;
        while self.recent.front().is_some_and(old) {
            self.recent.pop_front();
        }
        while self.calls.front().is_some_and(old) {
            self.calls.pop_front();
        }
        while self.said.front().is_some_and(|(at, ..)| old(at)) {
            let Some((_, a, b)) = self.said.pop_front() else {
                break;
            };
            let quiet = match self.pairs.get_mut(&pair(a, b)) {
                Some(told) if *told > 1 => {
                    *told -= 1;
                    false
                }
                _ => self.pairs.remove(&pair(a, b)).is_some(),
            };
            if quiet && self.centre.is_some() {
                // A pair gone quiet moves the rings of a centred sky.
                self.laid = false;
            }
        }
    }

    /// Seat an agent as the daemon lists it. Its last turn's end says
    /// whether it failed, as that turn's event would: the past kept is not
    /// read again.
    fn seat_listed(&mut self, bot: &Value) {
        if let Some(at) = self.seat(bot)
            && bot["running_turn"].is_null()
            && let last = &bot["last"]
            && last.is_object()
        {
            self.agents[at].failed =
                last["status"] == "failed" && last["error"] != "empty_completion";
        }
    }

    fn seat(&mut self, bot: &Value) -> Option<usize> {
        let name = bot["name"].as_str()?;
        if !starred(name) {
            return None;
        }
        // A copy the daemon throws away once idle is no star of its own:
        // what one an agent made does is drawn on that agent; Sonny's own,
        // a guess at the next message or a haiku, made by no agent, are
        // not drawn at all.
        if !bot["expire_ms"].is_null() {
            if let Some(by) = bot["created_by"].as_str().filter(|by| !by.is_empty()) {
                let id = bot["created_by_id"].as_i64();
                self.copies.insert(name.to_owned(), (by.to_owned(), id));
            }
            return None;
        }
        // A removed agent's name, or one now someone else's: let the old
        // one go with what pointed at it, and seat this one afresh.
        if let Some(&at) = self.index.get(name) {
            let (was, now) = (self.agents[at].id, bot["bot_id"].as_i64());
            if self.agents[at].gone || was.is_some() && now.is_some() && was != now {
                self.agents[at].gone = true;
                self.sweep();
            }
        }
        let at = match self.index.get(name) {
            Some(&at) => at,
            None => {
                self.agents.push(Agent {
                    name: name.to_owned(),
                    ..Agent::default()
                });
                self.index.insert(name.to_owned(), self.agents.len() - 1);
                self.laid = false;
                self.agents.len() - 1
            }
        };
        let was = self.agents[at].in_sky();
        let agent = &mut self.agents[at];
        (agent.gone, agent.listed) = (false, true);
        agent.id = bot["bot_id"].as_i64();
        agent.made_by = (bot["created_by"].as_str())
            .filter(|by| !by.is_empty())
            .map(str::to_owned);
        agent.made_by_id = bot["created_by_id"].as_i64();
        agent.running = bot["running_turn"].as_i64();
        agent.started = (agent.running).and(bot["started_ms"].as_i64());
        agent.ended = bot["last"]["turn"].as_i64();
        agent.did(bot["last"]["finished_ms"].as_i64());
        agent.closed = crate::resolved::closed(bot);
        agent.set_model(bot["model"].as_str().unwrap_or_default());
        agent.role = Default::default();
        if self.replay.is_none() && project::is_lead(name) {
            self.inherited.remove(name);
            self.pending_roles.remove(name);
            if project::is_lead_record(bot) {
                if let Some(profile) = bot["profile"].as_str() {
                    agent.role = project::LeadLabel::named(profile);
                } else if let Some(folder) = bot["workspace"].as_str().filter(|f| !f.is_empty()) {
                    let folder = Arc::<str>::from(folder);
                    self.inherited.insert(name.to_owned(), folder.clone());
                    if agent.open() {
                        self.pending_roles.insert(name.to_owned(), folder);
                    }
                }
            }
        }
        // Done or open again on a fresh listing: no star sets, the sky
        // lays out anew.
        if agent.in_sky() != was {
            self.laid = false;
        }
        Some(at)
    }

    /// Who made the agent at `at`, when that one is still here: by name,
    /// and by id when both are known, as a name used again is a stranger.
    fn maker(&self, at: usize) -> Option<usize> {
        let agent = &self.agents[at];
        let by = self.agent(agent.made_by.as_deref()?)?;
        match (agent.made_by_id, self.agents[by].id) {
            (Some(made_by), Some(id)) if made_by != id => None,
            _ => Some(by),
        }
    }

    fn agent(&self, name: &str) -> Option<usize> {
        self.index
            .get(name)
            .copied()
            .filter(|&at| !self.agents[at].gone)
    }

    /// The agent a throwaway copy is drawn on: the one that made it, or
    /// that one's, should it be a copy too; by name, and by id when both
    /// are known, as a name used again is a stranger.
    fn copied(&self, name: &str) -> Option<usize> {
        let maker = |name: &str| {
            let (by, id) = self.copies.get(name)?;
            Some((by.as_str(), *id))
        };
        let same = |at: usize, id: Option<i64>| match (id, self.agents[at].id) {
            (Some(made_by), Some(id)) => made_by == id,
            _ => true,
        };
        let (by, id) = maker(name)?;
        match self.agent(by) {
            Some(at) => same(at, id).then_some(at),
            None => {
                let (by, id) = maker(by)?;
                self.agent(by).filter(|&at| same(at, id))
            }
        }
    }

    fn agent_or_copied(&self, name: &str) -> Option<usize> {
        self.agent(name).or_else(|| self.copied(name))
    }

    /// One of the daemon's events: `{cursor, bot, turn, event, data}`,
    /// what is particular to its kind in `data`.
    fn event(&mut self, event: &Value, now: Instant, live: bool) {
        // The cord is the daemon's, no one agent's: its notices name no bot.
        match event["event"].as_str() {
            Some("paused") => return self.pulled(&event["pause"], now, live),
            Some("resumed") => return self.lifted(event, now, live),
            _ => {}
        }
        let Some(name) = event["bot"].as_str() else {
            return;
        };
        let data = &event["data"];
        match event["event"].as_str().unwrap_or("") {
            "created" | "forked" => {
                let when = event["written_ms"]
                    .as_i64()
                    .unwrap_or_else(|| self.clock(now));
                if let Some(at) = self.seat(&made(name, data)) {
                    // Made, it has done something: it rests from then
                    // until it runs.
                    self.agents[at].did(Some(when));
                    self.agents[at].lit = Some(now);
                }
                return;
            }
            "deleted" => {
                self.copies.remove(name);
                self.inherited.remove(name);
                self.pending_roles.remove(name);
                if let Some(at) = self.agent(name) {
                    self.agents[at].gone = true;
                    self.laid = false;
                }
                return;
            }
            "configured" => {
                let Some(at) = self.agent(name) else {
                    return;
                };
                if let (Some(id), Some(now)) = (event["bot_id"].as_i64(), self.agents[at].id)
                    && id != now
                {
                    return;
                }
                // A changed pin outranks the folder, but its new value
                // isn't in this notice. Wait for the next listing rather
                // than inspect the whole agent just to label it.
                if event["changed"]
                    .as_array()
                    .is_some_and(|keys| keys.iter().any(|key| key == "profile"))
                {
                    self.agents[at].role = Default::default();
                    self.inherited.remove(name);
                    self.pending_roles.remove(name);
                } else {
                    self.refresh_role(name);
                }
                return;
            }
            // Done: by itself, its maker or the person.
            "closed" => {
                if let Some(at) = self.agent(name) {
                    let was = self.agents[at].done();
                    self.agents[at].closed = true;
                    self.sets(at, was, now);
                    // At rest, it is done: no question of its is open.
                    if self.agents[at].running.is_none() {
                        self.agents[at].waits.asked(name, Vec::new());
                    }
                }
                return;
            }
            _ => {}
        }
        let Some(at) = self.agent_or_copied(name) else {
            return;
        };
        // A copy lends its agent what it is told and the tools it calls,
        // not its turns' states: its agent works, waits or fails on its
        // own.
        let kind = event["event"].as_str().unwrap_or("");
        let lent = matches!(kind, "queued" | "accepted" | "steered" | "tool_started");
        let own = self.agent(name).is_some();
        if !own && !lent {
            return;
        }
        let turn = event["turn"].as_i64().unwrap_or(-1);
        // What waits on the person, as every surface reads it: a copy's
        // asks and approvals are its own.
        let waiting = self.agents[at].state() == Some(State::NeedsYou);
        if own && live {
            self.agents[at].waits.event(event);
            if !waiting && self.agents[at].state() == Some(State::NeedsYou) {
                self.agents[at].asked = Some(now);
            }
        }
        match event["event"].as_str().unwrap_or("") {
            kind @ ("queued" | "accepted" | "steered") => {
                // The message each names: in line, opening a turn, or
                // taken into one.
                let sent_turn = event["message"].as_i64().unwrap_or(turn);
                let from = self.sender(data, at);
                // Past turns say who talked to whom; whether an agent works
                // now is the listing's, and live events' after it.
                // A copy's turn is its own: its agent's state stays its.
                if kind == "accepted" && live && own {
                    // A turn of its own opens it again: a done agent's star
                    // appears in its place, as a newly made one's does.
                    if self.agents[at].done() {
                        self.laid = false;
                        self.refresh_role(name);
                    }
                    // When it was written: the tape's time in a replay.
                    let started = (self.written)
                        .or(event["written_ms"].as_i64())
                        .unwrap_or_else(|| self.clock(now));
                    let agent = &mut self.agents[at];
                    agent.running = Some(turn);
                    agent.started = Some(started);
                    agent.closed = false;
                    agent.setting = false;
                    agent.sender = Some(from);
                    // A new turn tries again what failed.
                    agent.failed = false;
                    self.settings.retain(|&(setting, _)| setting != at);
                }
                // A queued prompt sparks when sent; its start, or the steer
                // taking it, is the same message and ends the watch for it.
                let key = (name.to_owned(), sent_turn);
                if live {
                    let again = match kind {
                        "queued" => !self.sent.insert(key),
                        _ => self.sent.remove(&key),
                    };
                    if again {
                        return;
                    }
                    // Prompts queued and dropped unstarted are let go.
                    if self.sent.len() > SENT {
                        self.sent.clear();
                    }
                }
                if let End::Agent(by) = from
                    && by != at
                {
                    self.talks.retain(|pair| *pair != (by, at));
                    self.talks.push_back((by, at));
                    if self.talks.len() > TALKS {
                        self.talks.pop_front();
                    }
                    // A past turn of the last hour counts toward its pair's
                    // weight, at the time the daemon wrote it.
                    // In a replay, the hour before the replay's time.
                    let clock = self.replay.as_ref().map_or(wall_ms(), |r| r.at as i64);
                    if !live
                        && let Some(written) = event["written_ms"].as_i64()
                        && let Some(ago) = clock.checked_sub(written)
                        && let Some(when) =
                            now.checked_sub(Duration::from_millis(ago.max(0) as u64))
                        && now.duration_since(when) <= HOUR
                    {
                        self.hear(when, by, at);
                    }
                }
                let origin = data["origin"].as_str().unwrap_or("");
                // A schedule woke it: in from the edge, its tick flashing.
                if live && crate::trigger::sent_it(origin) {
                    self.agents[at].fired = Some(now);
                }
                if live {
                    if let End::Agent(by) = from
                        && by != at
                        && let Some(then) = self.then(now)
                    {
                        self.hear(then, by, at);
                    }
                    self.send(from, End::Agent(at), now);
                    if self.replay.is_none() {
                        if let End::Agent(by) = from {
                            let by = self.agents[by].name.clone();
                            self.title.note(now, &by);
                        }
                        // A copy's word counts for its agent.
                        let to = self.agents[at].name.clone();
                        self.title.note(now, &to);
                    }
                    let by = match from {
                        End::Person => "you".to_owned(),
                        End::Agent(by) => self.short(by),
                        End::Rim(_) | End::Tick(_) => match data["person"].as_str() {
                            Some(person) => person.to_owned(),
                            None => {
                                crate::transcript::from_outside(data["origin"].as_str()).to_owned()
                            }
                        },
                    };
                    let to = self.short(at);
                    self.agents[at].last = Some((now, format!("from {by}")));
                    if let End::Agent(by) = from {
                        self.agents[by].last = Some((now, format!("to {to}")));
                    }
                    let about = match from {
                        End::Agent(by) => vec![by, at],
                        _ => vec![at],
                    };
                    self.say(now, format!("{by} → {to}"), None, &about);
                }
            }
            "tool_started" if live => {
                let tool = data["name"].as_str().unwrap_or("");
                // A call approved starts; a copy's calls are lent as a
                // twinkle, its asks and approvals staying its own.
                self.agents[at].twinkle = Some((now, TOOL, Work::of(tool)));
                if let Some(then) = self.then(now) {
                    self.calls.push_back(then);
                }
                if self.replay.is_none() {
                    let by = self.agents[at].name.clone();
                    self.title.note(now, &by);
                }
                // A schedule asked for is told once the call is done.
                if tool == crate::served::AUTOMATIONS
                    && own
                    && let Some(call) = data["call_id"].as_str()
                    && let Some(booking) = booking(&data["arguments"], name)
                {
                    let key = (name.to_owned(), turn, call.to_owned());
                    self.bookings.insert(key, booking);
                }
                if tool == crate::asks::TOOL && own && !waiting && !crate::asks::lists_started(data)
                {
                    let said = format!("? {} asks you", self.short(at));
                    self.say(now, said, Some(NEEDS), &[at]);
                }
                if tool == "commons" && posted(&data["arguments"]) {
                    // As far as the post reaches: who has read the thread
                    // or posted in it. A post to an empty board stays small.
                    let audience = (thread(&data["arguments"]))
                        .zip(std::env::var_os("HOME"))
                        .map_or(0, |(thread, home)| {
                            crate::commons::audience(
                                std::path::Path::new(&home),
                                &thread,
                                &self.agents[at].name,
                            )
                        });
                    let reach = (0.08 + 0.04 * (1.0 + audience as f32).ln()).min(0.22);
                    self.agents[at].ripple = Some((now, reach));
                    self.agents[at].last = Some((now, "posted to the commons".into()));
                    let said = format!("{} posted to the commons", self.short(at));
                    self.say(now, said, None, &[at]);
                }
            }
            // A call waits for the person: one gated for them, or one the
            // reviewer handed them.
            "approval_requested" if live => self.waits(at, waiting, now),
            "approval_asked" if live => {
                // A reviewer's gate handed the call to the person.
                if data["call_id"].is_string()
                    && data["tag"].as_str().is_some_and(|t| t != "manual")
                {
                    self.verdict(at, NEEDS, now);
                }
                self.waits(at, waiting, now);
            }
            // A step of a call, such as an MCP call inside `exec`, its
            // reviewer refused.
            "step_decided" if live && data["call_id"].is_string() => self.denied(at, data, now),
            "tool_completed" if live => {
                if let Some(id) = data["call_id"].as_str() {
                    self.denied(at, data, now);
                    let key = (name.to_owned(), turn, id.to_owned());
                    if let Some(booking) = self.bookings.remove(&key)
                        && data["failed"] != true
                        && data["denied"] != true
                    {
                        self.booked(at, booking, now);
                    }
                }
                if data["failed"] == true || data["denied"] == true {
                    let work = Work::of(data["name"].as_str().unwrap_or(""));
                    self.agents[at].twinkle = Some((now, FAILED, work));
                }
            }
            // Only the running turn's end means the agent stopped.
            "turn_finished"
                if self.agents[at]
                    .running
                    .is_none_or(|running| running == turn) =>
            {
                let was = self.agents[at].done();
                // It rests from when the turn ended: as the daemon wrote it,
                // or, live, now.
                let when = (event["written_ms"].as_i64()).or_else(|| live.then(|| self.clock(now)));
                let agent = &mut self.agents[at];
                agent.running = None;
                agent.ended = Some(turn);
                agent.did(when);
                // Its last turn's end, past or live, says whether it failed;
                // one that ended with nothing to say ended as it should.
                agent.failed = data["status"] == "failed" && data["error"] != "empty_completion";
                if live && agent.failed {
                    agent.last = Some((now, crate::status::FAILED.into()));
                    let said = format!("✗ {} failed", self.short(at));
                    self.say(now, said, Some(FAILED), &[at]);
                }
                // The answer to the person flies back to the middle.
                let agent = &mut self.agents[at];
                if live && agent.sender == Some(End::Person) && data["status"] == "completed" {
                    agent.lit = Some(now);
                    self.sparks.push(Spark {
                        from: End::Agent(at),
                        to: End::Person,
                        born: now,
                        color: Some(YOU),
                    });
                }
                self.agents[at].sender = None;
                // The turn that closed it has ended: it is done now.
                if live {
                    self.sets(at, was, now);
                }
            }
            _ => {}
        }
    }

    /// The agent at `at` became done while the sky is open, from not done
    /// (`was`): its star sets. Not while the sky opens, nor on a fresh
    /// listing, which seats who is done with no setting.
    fn sets(&mut self, at: usize, was: bool, now: Instant) {
        if !was && self.agents[at].done() && !self.opening() {
            self.agents[at].setting = true;
            self.settings.retain(|&(setting, _)| setting != at);
            self.settings.push((at, now));
        }
    }

    /// Set stars that have set are gone from the sky, which lays out again.
    fn settle(&mut self, now: Instant) {
        let agents = &mut self.agents;
        let before = self.settings.len();
        self.settings.retain(|&(at, since)| {
            let set = now.saturating_duration_since(since) >= SET;
            if set {
                agents[at].setting = false;
            }
            !set
        });
        if self.settings.len() < before {
            self.laid = false;
        }
    }

    /// Where a setting star is drawn now and in what weight: plain, then
    /// muted, then faint, sinking [`SINK`] dots toward the rim along its
    /// own radius; none once set, or for one not setting.
    fn set_at(&self, at: usize, now: Instant) -> Option<(f32, Ink)> {
        let &(_, since) = self.settings.iter().find(|&&(setting, _)| setting == at)?;
        let t = now.saturating_duration_since(since).as_secs_f32() / SET.as_secs_f32();
        let ink = match t {
            t if t >= 1.0 => return None,
            t if t < 1.0 / 3.0 => Ink::Plain,
            t if t < 2.0 / 3.0 => Ink::Muted,
            _ => Ink::Faint,
        };
        Some((SINK * t, ink))
    }

    /// The nearest open agent above the agent at `at`: its maker, or,
    /// with that one done, its maker's, walked up; none with none.
    fn above(&self, at: usize) -> Option<usize> {
        let mut by = self.maker(at)?;
        for _ in 0..self.agents.len() {
            if by == at {
                return None;
            }
            if self.agents[by].open() {
                return Some(by);
            }
            by = self.maker(by)?;
        }
        None
    }

    /// The cord pulled: live, it drops and the stop rings out; a pause
    /// already holding when the view opened just hangs there.
    fn pulled(&mut self, pause: &Value, now: Instant, live: bool) {
        let by = pause["by"].as_str().map(str::to_owned);
        let reason = pause["reason"].as_str().unwrap_or("").to_owned();
        if live {
            let who = self.called(&by);
            let about: Vec<usize> = by
                .as_deref()
                .and_then(|name| self.agent(name))
                .into_iter()
                .collect();
            let said = match reason.as_str() {
                "" => format!("■ {who} pulled the cord"),
                why => format!("■ {who} pulled the cord: {why}"),
            };
            self.say(now, said, Some(NEEDS), &about);
        }
        self.cord = Some(Cord {
            by,
            pulled: live.then_some(now),
            at_ms: pause["at_ms"].as_i64(),
            lifted: None,
        });
    }

    /// The cord let go: drawn back up, and the start rings out from
    /// whoever resumed. A resume read from the past just clears it.
    fn lifted(&mut self, event: &Value, now: Instant, live: bool) {
        if !live {
            self.cord = None;
            return;
        }
        let by = event["by"].as_str().map(str::to_owned);
        let who = self.called(&by);
        let stood = (event["pause"]["at_ms"].as_i64())
            .or(self.cord.as_ref().and_then(|cord| cord.at_ms))
            .map(|at| Duration::from_millis((wall_ms() - at).max(0) as u64));
        let said = match stood {
            Some(stood) => format!("▶ {who} resumed, after {}", span(stood)),
            None => format!("▶ {who} resumed"),
        };
        let about: Vec<usize> = by
            .as_deref()
            .and_then(|name| self.agent(name))
            .into_iter()
            .collect();
        self.say(now, said, None, &about);
        // One the view never saw pulled still lifts, from the middle.
        let cord = self.cord.get_or_insert(Cord {
            by: None,
            pulled: None,
            at_ms: None,
            lifted: None,
        });
        cord.lifted = Some((by, now));
    }

    /// The cord this frame: dropping, tugged and ringing the stop out,
    /// hanging, or drawn up again with the start ringing out.
    fn cord_frame(&self, sky: &Sky, now: Instant) -> Option<CordFrame> {
        let cord = self.cord.as_ref()?;
        let since = |at: Instant| now.duration_since(at).as_secs_f32();
        let pulled_by = self.cord_end(&cord.by);
        let puller = self.end(pulled_by);
        let wave = CORD_WAVE.as_secs_f32();
        let gap = CORD_RING_GAP.as_secs_f32();
        // A ring's width, `t` into its crossing: fast, then slowing as it
        // reaches the sky's far edge, fading as it goes.
        let ring = |from: (f32, f32), t: f32, strong: Ink, weak: Ink| {
            let p = t / wave;
            let ink = match p {
                ..0.45 => strong,
                ..0.75 => weak,
                _ => Ink::Faint,
            };
            (from, sky.reach(from) * (1.0 - (1.0 - p).powi(2)), ink)
        };
        let rope = |share, past, ink, gap| Rope {
            to: puller,
            share,
            past,
            ink,
            gap,
        };
        let mut frame = CordFrame::default();
        match &cord.lifted {
            None => {
                frame.puller = Some(pulled_by);
                let (drop, tug) = (CORD_DROP.as_secs_f32(), CORD_TUG.as_secs_f32());
                // A pause the view opened on has long rung out.
                let t = cord.pulled.map_or(f32::MAX, since);
                let start = drop + tug * 0.3;
                frame.rope = Some(if t < drop {
                    rope(ease(t / drop), 0.0, Ink::Color(NEEDS, true), 1)
                } else if t < drop + tug {
                    let tugged = (std::f32::consts::PI * (t - drop) / tug).sin() * 4.0;
                    rope(1.0, tugged, Ink::Color(NEEDS, true), 1)
                } else if t < start + wave {
                    rope(1.0, 0.0, Ink::Color(NEEDS, true), 1)
                } else {
                    // Hanging: the system's middle weight, not a siren.
                    rope(1.0, 0.0, Ink::Color(NEEDS, false), 2)
                });
                // The tug bursts round the one who pulled.
                let burst = t - drop;
                if (0.0..tug + 0.5).contains(&burst) {
                    let q = burst / (tug + 0.5);
                    let ink = Ink::Color(NEEDS, q < 0.5);
                    frame.flares.push((puller, 2.0 + 9.0 * ease(q), ink));
                    frame.flares.push((puller, 1.0 + 4.5 * ease(q), ink));
                }
                for i in 0..CORD_RINGS {
                    let t = t - start - i as f32 * gap;
                    if (0.0..wave).contains(&t) {
                        let strong = match i {
                            0 => Ink::Color(NEEDS, true),
                            _ => Ink::Color(NEEDS, false),
                        };
                        frame.rings.push(ring(puller, t, strong, Ink::Muted));
                    }
                }
                frame.front = Some(match t - start {
                    t if t < 0.0 => (puller, 0.0, true),
                    t if t < wave => (puller, ring(puller, t, Ink::Faint, Ink::Faint).1, true),
                    _ => (puller, f32::MAX, true),
                });
                // Then it hangs, its puller pulsing slowly: the line is
                // still stopped, and by whom.
                let held = cord.pulled.map_or(self.opened, |at| {
                    at + CORD_DROP + CORD_TUG + CORD_WAVE + CORD_RING_GAP * CORD_RINGS as u32
                });
                if now >= held {
                    let pulse = CORD_PULSE.as_secs_f32();
                    let phase = (since(held) % pulse) / pulse;
                    if phase < 0.5 {
                        let ink = match phase < 0.25 {
                            true => Ink::Color(NEEDS, false),
                            false => Ink::Muted,
                        };
                        frame.flares.push((puller, 2.0 + 16.0 * phase, ink));
                    }
                }
            }
            Some((by, at)) => {
                let resumed_by = self.cord_end(by);
                let resumer = self.end(resumed_by);
                frame.resumer = Some(resumed_by);
                let u = since(*at);
                let lift = CORD_LIFT.as_secs_f32();
                if u < lift {
                    let share = 1.0 - ease(u / lift);
                    frame.rope = Some(rope(share, 0.0, Ink::Color(NEEDS, false), 2));
                }
                if u < 0.5 {
                    frame
                        .flares
                        .push((resumer, 2.0 + 8.0 * ease(u / 0.5), Ink::Bright));
                }
                let start = 0.15;
                for i in 0..2 {
                    let t = u - start - i as f32 * gap;
                    if (0.0..wave).contains(&t) {
                        let strong = match i {
                            0 => Ink::Bright,
                            _ => Ink::Plain,
                        };
                        frame.rings.push(ring(resumer, t, strong, Ink::Muted));
                    }
                }
                let t = u - start;
                if t < wave {
                    let front = ring(resumer, t.max(0.0), Ink::Faint, Ink::Faint).1;
                    frame.front = Some((resumer, front, false));
                }
            }
        }
        Some(frame)
    }

    /// Whether the cord's stop holds a star still this frame.
    fn stilled(frame: Option<&CordFrame>, sky: &Sky, at: (f32, f32)) -> bool {
        frame
            .and_then(|frame| frame.front)
            .is_some_and(|(from, front, inside)| (sky.apart(from, at) <= front) == inside)
    }

    /// Lets go of a start that has rung out.
    fn sweep_cord(&mut self, now: Instant) {
        let done = CORD_WAVE + CORD_RING_GAP * 2;
        if let Some((_, at)) = self.cord.as_ref().and_then(|cord| cord.lifted.as_ref())
            && now.duration_since(*at) > done
        {
            self.cord = None;
        }
    }

    /// Who pulled or resumed, as the sky says it: an agent by its short
    /// name, or the person.
    fn called(&self, by: &Option<String>) -> String {
        match by {
            Some(name) => short(name),
            None => "you".into(),
        }
    }

    /// The agents who pulled and resumed the cord, while it is drawn.
    fn cord_ends(&self) -> [Option<usize>; 2] {
        let end = |by: &Option<String>| match self.cord_end(by) {
            End::Agent(at) => Some(at),
            _ => None,
        };
        match &self.cord {
            None => [None, None],
            Some(cord) => [
                end(&cord.by),
                cord.lifted.as_ref().and_then(|(by, _)| end(by)),
            ],
        }
    }

    /// Where one who pulled or resumed is: their star, or the person's
    /// place for the person or an agent not on the sky.
    fn cord_end(&self, by: &Option<String>) -> End {
        // A throwaway copy pulls it as the agent it is drawn on.
        (by.as_deref())
            .and_then(|name| self.agent(name).or_else(|| self.copied(name)))
            .filter(|&at| self.agents[at].open())
            .map_or(End::Person, End::Agent)
    }

    /// Who sent a prompt: another agent, a client named by its origin or
    /// another person a client named (in from the rim), or the person.
    fn sender(&self, data: &Value, at: usize) -> End {
        if let Some(by) = data["from"]["bot"].as_str() {
            // A name used again is someone else: from outside, then.
            let id = data["from"]["bot_id"].as_i64();
            if let Some(by) = self.copied(by) {
                return End::Agent(by);
            }
            return (self.agent(by))
                .filter(|&by| {
                    id.is_none() || self.agents[by].id.is_none_or(|known| Some(known) == id)
                })
                .map_or(End::Rim(at), End::Agent);
        }
        let origin = data["origin"].as_str().unwrap_or("");
        // A margin note closed is the person's click.
        if origin == "margin" {
            return End::Person;
        }
        // The commons invites to a thread on its starter's post: from
        // them. A reply's note names no one the thread can't later
        // rename, so it comes from the edge.
        if origin == "commons"
            && let Some(thread) = commons_invite(data["request_id"].as_str().unwrap_or(""))
            && let Some(home) = std::env::var_os("HOME")
            && let Some((by, id)) = crate::commons::starter(std::path::Path::new(&home), thread)
            && let Some(by) = (self.agent(&by)).filter(|&by| {
                by != at
                    && (id.is_none() || self.agents[by].id.is_none_or(|known| Some(known) == id))
            })
        {
            return End::Agent(by);
        }
        match data["origin"].is_string() || data["person"].is_string() {
            true => End::Rim(at),
            false => End::Person,
        }
    }

    /// The agent `named`, when it is still here.
    fn named(&self, (name, id): &Named) -> Option<usize> {
        (self.agent(name))
            .filter(|&at| id.is_none() || self.agents[at].id.is_none_or(|known| Some(known) == *id))
    }

    fn naming(&self, at: usize) -> Named {
        (self.agents[at].name.clone(), self.agents[at].id)
    }

    /// Who told whom in the past the sky before read, as reading it again
    /// would say: the past since goes on from it.
    fn talked(&mut self, talked: Talked, now: Instant) {
        for (by, at) in &talked.talks {
            if let (Some(by), Some(at)) = (self.named(by), self.named(at)) {
                self.talks.retain(|pair| *pair != (by, at));
                self.talks.push_back((by, at));
            }
        }
        while self.talks.len() > TALKS {
            self.talks.pop_front();
        }
        let clock = wall_ms();
        for (written, by, at) in &talked.said {
            if let (Some(by), Some(at)) = (self.named(by), self.named(at))
                && let Some(when) = now.checked_sub(Duration::from_millis(
                    clock.saturating_sub(*written).max(0) as u64,
                ))
                && now.duration_since(when) <= HOUR
            {
                self.hear(when, by, at);
            }
        }
    }

    /// Keep who told whom in the past, read through `cursor`, for the next
    /// sky of the same daemon.
    fn keep_talked(&self, cursor: i64, now: Instant) {
        let Some(identity) = &self.kept_from else {
            return;
        };
        let clock = wall_ms();
        let talked = Talked {
            stamp: Talked::stamp(identity.as_deref()),
            cursor,
            at: clock,
            talks: (self.talks.iter())
                .map(|&(by, at)| (self.naming(by), self.naming(at)))
                .collect(),
            said: (self.said.iter())
                .map(|&(when, by, at)| {
                    let ago = now.duration_since(when).as_millis() as i64;
                    (clock - ago, self.naming(by), self.naming(at))
                })
                .collect(),
        };
        if let Ok(bytes) = serde_json::to_vec(&talked) {
            crate::keep_beside(&Talked::file(&self.resolved), &bytes);
        }
    }

    /// Remembers that `by` talked to `at` for the hour's weights. A pair new
    /// to the hour moves the rings of a centred sky, past turns as live ones.
    fn hear(&mut self, when: Instant, by: usize, at: usize) {
        let told = self.pairs.entry(pair(by, at)).or_default();
        let new = *told == 0;
        *told += 1;
        self.laid = self.laid && !(new && self.centre.is_some());
        self.said.push_back((when, by, at));
    }

    /// A spark takes the hue of who is talking (see [`hue`]); where it starts
    /// and lands says who.
    fn send(&mut self, from: End, to: End, now: Instant) {
        // The sender bursts as the receiver will, in the message's colour.
        let color = hue(from, to);
        if let End::Agent(at) = from {
            let agent = &mut self.agents[at];
            agent.lit = Some(now);
            agent.heat = agent.warmth(now) + 1.0;
            agent.heated = Some(now);
            agent.flash = color;
        }
        self.sparks.push(Spark {
            from,
            to,
            born: now,
            color,
        });
        if let Some(then) = self.then(now) {
            self.recent.push_back(then);
        }
    }

    /// A reviewer's verdict on an agent's call: a streak from the edge onto
    /// it, red for a call denied, yellow for one handed to the person. An
    /// allowed call says so itself, as it runs.
    fn verdict(&mut self, at: usize, color: Color, now: Instant) {
        self.sparks.push(Spark {
            from: End::Rim(at),
            to: End::Agent(at),
            born: now,
            color: Some(color),
        });
    }

    /// A reviewer refused an agent's call: its streak, and a line. The
    /// call's recorded verdicts name who refused it; the person's own no,
    /// even on a call a reviewer also gates, draws nothing.
    fn denied(&mut self, at: usize, data: &Value, now: Instant) {
        if data["denied"] != true {
            return;
        }
        let Some(reviewer) = (data["approvals"].as_array().into_iter().flatten())
            .filter(|verdict| verdict["allow"] == false)
            .filter_map(|verdict| verdict["tag"].as_str())
            .find(|&tag| tag != "manual")
        else {
            return;
        };
        self.verdict(at, FAILED, now);
        let tool = data["name"].as_str().unwrap_or("call");
        let said = format!("✗ {reviewer} denied {}'s {tool}", self.short(at));
        self.say(now, said, Some(FAILED), &[at]);
    }

    /// The time at `now`, Unix ms: the wall's, as far from it as `now` is
    /// from this moment; in a replay, the tape's.
    fn clock(&self, now: Instant) -> i64 {
        if let Some(replay) = &self.replay {
            return replay.at as i64;
        }
        let real = Instant::now();
        let ahead = now.saturating_duration_since(real).as_millis() as i64;
        let behind = real.saturating_duration_since(now).as_millis() as i64;
        wall_ms() + ahead - behind
    }

    /// When what happens at `now` happened, for the hour's counts: `now`
    /// live; in a replay, as long before now as it was before the
    /// replay's now, or nothing once more than the hour back.
    fn then(&self, now: Instant) -> Option<Instant> {
        match self.history {
            None => Some(now),
            Some((real, age)) => (age <= HOUR).then(|| real.checked_sub(age)).flatten(),
        }
    }

    /// Told once when an agent comes to wait on the person's approval.
    fn waits(&mut self, at: usize, waiting: bool, now: Instant) {
        if !waiting && self.agents[at].state() == Some(State::NeedsYou) {
            let said = format!("? {} waits for you", self.short(at));
            self.say(now, said, Some(NEEDS), &[at]);
        }
    }

    fn say(&mut self, now: Instant, text: String, hue: Option<Color>, about: &[usize]) {
        let about = about
            .iter()
            .map(|&at| self.agents[at].name.clone())
            .collect();
        self.ticker.push_back(Note {
            at: now,
            text,
            hue,
            about,
            written: self.written,
        });
        if self.ticker.len() > LOG {
            self.ticker.pop_front();
        }
    }

    /// Messages sent in the last minute.
    fn minute(&self, now: Instant) -> usize {
        let minute = Duration::from_secs(60);
        (self.recent.iter().rev())
            .take_while(|at| now.duration_since(**at) <= minute)
            .count()
    }

    /// An agent's name as the sky labels it: a lead by its project, an
    /// agent of a project without the project's prefix.
    fn short(&self, at: usize) -> String {
        short(&self.agents[at].name)
    }

    /// Lay the agents out. The list always follows the tree of who made
    /// whom; the sky follows it too, or rings by hops round a centred
    /// agent. Stars already placed glide to their new places, so the eye
    /// keeps its bearings (Yee et al. 2001).
    fn lay(&mut self, now: Instant) {
        if self.laid {
            return;
        }
        self.laid = true;
        let count = self.agents.len();
        let (roots, children) = self.tree();
        // Every agent a project ever made widens its arm; only those in
        // the sky take a place in it.
        let here: Vec<bool> = self.agents.iter().map(Agent::in_sky).collect();
        let (mut tree, order) = radial(&roots, &children, count, &here);
        // A crowd of leaves under one agent spreads inward, each by its
        // own name, so it reads as a cloud whose density says its size
        // rather than a hard ring; the spread is the same every time.
        for kids in children.iter().filter(|kids| kids.len() > CROWD) {
            for &kid in kids.iter().filter(|&&kid| children[kid].is_empty()) {
                if let Some(((x, y), _)) = &mut tree[kid] {
                    let pull = 1.0 - 0.32 * hashed(&self.agents[kid].name);
                    (*x, *y) = (*x * pull, *y * pull);
                }
            }
        }
        let mut arm = 0;
        for &(at, depth) in &order {
            if depth == 0 {
                arm = at;
            }
            self.agents[at].arm = arm;
        }
        self.order = order;
        for agent in &mut self.agents {
            agent.root = false;
        }
        for &root in &roots {
            self.agents[root].root = true;
        }
        let mut person = (0.0, 0.0);
        let places = match self.centred() {
            Some(centre) => {
                // The person is a node too, next to the leads they made.
                let you = count;
                let mut near: Vec<Vec<usize>> = vec![Vec::new(); count + 1];
                // Each link both ways, twice over if named twice: the
                // lists are sorted and their repeats let go after, not
                // searched at each link, which a lead with thousands of
                // agents made thousands of times thousands.
                let mut link = |a: usize, b: usize| {
                    if a != b {
                        near[a].push(b);
                        near[b].push(a);
                    }
                };
                // Each agent in the sky hangs from the nearest above it in
                // the sky, or from the person, as a lead does.
                for at in (0..count).filter(|&at| here[at]) {
                    let above = (self.above(at)).filter(|_| !self.agents[at].root);
                    link(above.unwrap_or(you), at);
                }
                for &(a, b) in self.pairs.keys().filter(|&&(a, b)| here[a] && here[b]) {
                    link(a, b);
                }
                let name = |at: &usize| match self.agents.get(*at) {
                    Some(agent) => (agent.name.clone(), 0),
                    None => (String::new(), 1),
                };
                for list in &mut near {
                    list.sort_by_cached_key(|at| (name(at), *at));
                    list.dedup();
                }
                // Breadth first from the centre: each ring one hop further.
                let mut kids: Vec<Vec<usize>> = vec![Vec::new(); count + 1];
                let mut seen = vec![false; count + 1];
                seen[centre] = true;
                let mut queue = VecDeque::from([centre]);
                while let Some(at) = queue.pop_front() {
                    for &next in &near[at] {
                        if !seen[next] && (next >= count || here[next]) {
                            seen[next] = true;
                            kids[at].push(next);
                            queue.push_back(next);
                        }
                    }
                }
                let (mut places, _) =
                    radial(&kids[centre], &kids, count + 1, &vec![true; count + 1]);
                places[centre] = Some(((0.0, 0.0), 0.0));
                if let Some((at, _)) = places[you] {
                    person = at;
                }
                places
            }
            None => tree,
        };
        let first = self.moved.is_none() && self.agents.iter().all(|a| a.goal.is_none());
        for (at, agent) in self.agents.iter_mut().enumerate() {
            // Out of the sky, it has no place: back, it appears in its
            // new one rather than glide from where it was.
            if !here[at] {
                agent.goal = None;
                continue;
            }
            let Some(Some((goal, angle))) = places.get(at).copied() else {
                continue;
            };
            agent.from = match agent.goal {
                Some(_) => agent.at,
                None => goal,
            };
            agent.goal = Some(goal);
            agent.angle = angle;
            if agent.from == goal {
                agent.at = goal;
            }
        }
        self.person.from = self.person.at;
        self.person.goal = person;
        if !first {
            self.moved = Some(now);
        } else {
            self.person = Glide {
                at: person,
                from: person,
                goal: person,
            };
        }
        self.glide(now);
    }

    /// Who made whom: the roots (leads first, then by name) and each
    /// agent's children. A cycle of makers has no root: its agents are
    /// roots then.
    fn tree(&self) -> (Vec<usize>, Vec<Vec<usize>>) {
        let count = self.agents.len();
        let mut children: Vec<Vec<usize>> = vec![Vec::new(); count];
        let mut roots = Vec::new();
        for at in 0..count {
            if self.agents[at].gone {
                continue;
            }
            let parent =
                (self.maker(at)).filter(|&by| by != at && !project::is_lead(&self.agents[at].name));
            match parent {
                Some(by) => children[by].push(at),
                None => roots.push(at),
            }
        }
        // In the order they started, by the daemon's ids, so a new agent
        // takes the next place rather than reshuffling the rest (Misue et
        // al. 1995: keep the mental map). Roots go by when their project
        // started, its lead first.
        let project = |at: usize| {
            let name = &self.agents[at].name;
            name.split('.').next().unwrap_or(name).to_owned()
        };
        let started = |at: usize| {
            (
                self.agents[at].id.unwrap_or(i64::MAX),
                self.agents[at].name.clone(),
            )
        };
        let mut first: HashMap<String, (i64, String)> = HashMap::new();
        for at in (0..count).filter(|&at| !self.agents[at].gone) {
            let when = started(at);
            first
                .entry(project(at))
                .and_modify(|was| *was = (*was).clone().min(when.clone()))
                .or_insert(when);
        }
        roots.sort_by_key(|&at| {
            (
                first[&project(at)].clone(),
                !project::is_lead(&self.agents[at].name),
                started(at),
            )
        });
        for kids in &mut children {
            kids.sort_by_key(|&at| started(at));
        }
        let mut seen = vec![false; count];
        let mut stack = roots.clone();
        while let Some(at) = stack.pop() {
            if !std::mem::replace(&mut seen[at], true) {
                stack.extend(&children[at]);
            }
        }
        for (at, agent) in self.agents.iter().enumerate() {
            if !seen[at] && !agent.gone {
                roots.push(at);
                let mut stack = vec![at];
                while let Some(at) = stack.pop() {
                    if !std::mem::replace(&mut seen[at], true) {
                        stack.extend(&children[at]);
                    }
                }
            }
        }
        (roots, children)
    }

    /// Move each star along its way to its new place, easing in and out.
    fn glide(&mut self, now: Instant) {
        let t = self.moved.map_or(1.0, |at| {
            (now.duration_since(at).as_secs_f32() / GLIDE.as_secs_f32()).min(1.0)
        });
        let e = ease(t);
        let mix = |from: (f32, f32), goal: (f32, f32)| {
            (
                from.0 + (goal.0 - from.0) * e,
                from.1 + (goal.1 - from.1) * e,
            )
        };
        for agent in &mut self.agents {
            if let Some(goal) = agent.goal {
                agent.at = mix(agent.from, goal);
            }
        }
        self.person.at = mix(self.person.from, self.person.goal);
    }

    /// The agent in the middle: the one asked for by its name, else by
    /// its label, else the lead of the project named.
    fn centred(&self) -> Option<usize> {
        let want = self.centre.as_deref()?;
        let lead = format!("{want}.lead");
        self.star(want)
            .or_else(|| {
                (0..self.agents.len())
                    .find(|&at| self.agents[at].open() && short(&self.agents[at].name) == want)
            })
            .or_else(|| self.star(&lead))
    }

    /// The agent `name` when it has a star: in the sky and not setting.
    /// A done one is as a name that is not there.
    fn star(&self, name: &str) -> Option<usize> {
        self.agent(name).filter(|&at| self.agents[at].open())
    }

    /// Which agents draw as stars: all when they fit in `room`, else the
    /// most interesting first. Interest is what a glance can act on, then
    /// what happens, then place: needs you 1000, failed 500, working 40,
    /// 30 for a glow just lit, 60 for a lead. What needs the person or
    /// failed, and `always`, draw whatever the room.
    fn shown(&self, now: Instant, room: usize, always: &[Option<usize>]) -> Vec<bool> {
        let count = self.agents.len();
        let open: Vec<bool> = self.agents.iter().map(Agent::open).collect();
        let live = open.iter().filter(|&&open| open).count();
        if live <= room {
            return open;
        }
        let interest = |at: usize| {
            let agent = &self.agents[at];
            let state = match agent.state() {
                Some(State::NeedsYou) => 1000.0,
                Some(State::Failed) => 500.0,
                Some(State::Working) => 40.0,
                None => 0.0,
            };
            state
                + 30.0 * agent.glow(now).max(agent.warmth(now).min(1.0))
                + if agent.root { 60.0 } else { 0.0 }
        };
        let mut ranked: Vec<(f32, usize)> = (0..count)
            .filter(|&at| open[at])
            .map(|at| (interest(at), at))
            .collect();
        // The `room` most interesting, picked rather than all sorted:
        // which they are, not their order, is what is drawn.
        let order = |a: &(f32, usize), b: &(f32, usize)| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1));
        if room > 0 && room < ranked.len() {
            ranked.select_nth_unstable_by(room - 1, order);
        }
        let mut shown = vec![false; count];
        for (n, (score, at)) in ranked.into_iter().enumerate() {
            shown[at] = n < room || score >= 500.0;
        }
        for &at in always.iter().flatten().filter(|&&at| open[at]) {
            shown[at] = true;
        }
        shown
    }

    /// The agent whose star is picked, which Enter goes to.
    pub fn picked(&self) -> Option<&str> {
        self.pick.as_deref()
    }

    /// Put the agent asked for in the middle, or the person again.
    pub fn centre_on(&mut self, name: Option<String>) {
        if self.centre != name {
            self.centre = name;
            self.laid = false;
        }
    }

    /// A click on the card's `row` at `col`: on a star or an agent's name,
    /// centred on it, as the arrows and Enter centre on a pick; on `you`,
    /// the person back in the middle. False when nothing there is one.
    pub fn click(&mut self, row: usize, col: usize) -> bool {
        // The last drawn is on top: a name over a star's edge.
        let Some(hit) = (self.hits.iter().rev())
            .find(|hit| hit.row == row && (hit.from..hit.to).contains(&col))
        else {
            return false;
        };
        let name = hit.agent.map(|at| self.agents[at].name.clone());
        self.centre_clicked(name);
        true
    }

    /// Centred on `name`, or the person, as a click on it does: what was
    /// picked with the arrows is let go.
    pub fn centre_clicked(&mut self, name: Option<String>) {
        self.pick = None;
        self.centre_on(name);
    }

    /// A key the sky takes: the arrows pick a star, `c` centers on it,
    /// `?` the legend, `z` zen, `m` the models' colors. Esc lets go of the
    /// pick, then of the centre; false when there was nothing to let go
    /// of, or the key isn't the sky's.
    pub fn press(&mut self, code: ratatui::crossterm::event::KeyCode) -> bool {
        use ratatui::crossterm::event::KeyCode;
        let now = Instant::now();
        if let Some(replay) = &mut self.replay {
            match code {
                KeyCode::Char(' ') => {
                    replay.playing = !replay.playing;
                    replay.tick = now;
                    return true;
                }
                KeyCode::Char('[') => {
                    replay.speed = (replay.speed / 2.0).max(1.0);
                    return true;
                }
                KeyCode::Char(']') => {
                    replay.speed = (replay.speed * 2.0).min(REPLAY_FASTEST);
                    return true;
                }
                KeyCode::Left | KeyCode::Right => {
                    let step = REPLAY_STEP * f64::from(replay.speed);
                    let at = match code {
                        KeyCode::Left => replay.at - step,
                        _ => replay.at + step,
                    };
                    self.seek(at, now);
                    return true;
                }
                KeyCode::Esc if self.pick.is_none() && self.centre.is_none() => {
                    self.replay(None);
                    return true;
                }
                _ => {}
            }
        }
        match code {
            KeyCode::Char('r') if self.replay.is_none() => {
                self.replay(Some(wall_ms() - REPLAY_BACK))
            }
            KeyCode::Char('?') => self.legend = !self.legend,
            KeyCode::Char('z') => self.zen = !self.zen,
            KeyCode::Char('m') => self.models = !self.models,
            KeyCode::Up if self.listing => self.step_list(false),
            KeyCode::Down if self.listing => self.step_list(true),
            KeyCode::Left | KeyCode::Right if self.listing => {}
            KeyCode::Up => self.step((0.0, -1.0)),
            KeyCode::Down => self.step((0.0, 1.0)),
            KeyCode::Left => self.step((-1.0, 0.0)),
            KeyCode::Right => self.step((1.0, 0.0)),
            // `c` centers on the star picked; Enter is the window's, which
            // goes to its agent.
            KeyCode::Char('c') => match self.pick.take() {
                Some(pick) => self.centre_on(Some(pick)),
                None => return false,
            },
            KeyCode::Esc if self.pick.is_some() => self.pick = None,
            KeyCode::Esc if self.centre.is_some() => self.centre_on(None),
            _ => return false,
        }
        true
    }

    /// Pick the next agent down the list, or up it.
    fn step_list(&mut self, down: bool) {
        let listed: Vec<usize> = (self.order.iter())
            .map(|&(at, _)| at)
            .filter(|&at| self.agents[at].open())
            .collect();
        let here = (self.pick.as_deref())
            .and_then(|name| self.star(name))
            .and_then(|at| listed.iter().position(|&listed| listed == at));
        let next = match (here, down) {
            (None, true) => 0,
            (None, false) => listed.len().saturating_sub(1),
            (Some(here), true) => (here + 1).min(listed.len().saturating_sub(1)),
            (Some(here), false) => here.saturating_sub(1),
        };
        if let Some(&at) = listed.get(next) {
            self.pick = Some(self.agents[at].name.clone());
        }
    }

    /// Pick the star nearest the picked one, or the middle, that way.
    fn step(&mut self, way: (f32, f32)) {
        let from = (self.pick.as_deref())
            .and_then(|name| self.star(name))
            .map_or((0.0, 0.0), |at| self.agents[at].at);
        let picked = self.pick.as_deref().and_then(|name| self.star(name));
        let best = (0..self.agents.len())
            .filter(|&at| self.agents[at].open() && Some(at) != picked)
            .filter_map(|at| {
                let to = self.agents[at].at;
                let (dx, dy) = (to.0 - from.0, to.1 - from.1);
                let along = dx * way.0 + dy * way.1;
                let across = (dx * way.1 - dy * way.0).abs();
                (along > 0.01).then_some((along + 2.0 * across, at))
            })
            .min_by(|a, b| a.0.total_cmp(&b.0));
        if let Some((_, at)) = best {
            self.pick = Some(self.agents[at].name.clone());
        }
    }

    /// Still reading who is here, what they did, what they hold and what
    /// they ask: the follow has not said it is ready, or a question asked
    /// for at the start is unread. A replay and a lost follow show what
    /// they have.
    fn opening(&self) -> bool {
        self.replay.is_none() && self.down.is_none() && (!self.ready || !self.unread.is_empty())
    }

    /// The generation check in `drain` already rejected stale results.
    /// A fresh read resolves uncertainty, even while the turn runs.
    fn answered(&mut self, name: &str, seen: crate::needs::Read) {
        if let Some(at) = self.agent(name) {
            let running = self.agents[at].running.is_some();
            let closed = self.agents[at].closed;
            self.agents[at].waits.seen(name, seen, closed, running);
        }
    }

    /// The sky `cols` wide and `rows` high, what happened under it.
    pub fn card(&mut self, cols: usize, rows: usize) -> Vec<Line<'static>> {
        self.card_at(Instant::now(), cols, rows)
    }

    /// The card as it is at `now`.
    fn card_at(&mut self, now: Instant, cols: usize, rows: usize) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        self.hits.clear();
        // The sky opens whole: until who is here, what they did, what they
        // hold and what they ask are all read, one quiet line, and laid out
        // once, so no star moves for what was only late. A follow lost on
        // the way shows what it read, and says so.
        if self.opening() {
            lines.push(Line::from("Catching up with who is here…"));
            return lines;
        }
        self.lay(now);
        self.glide(now);
        if self.agents.iter().all(|a| a.gone) {
            lines.push(Line::from(match (&self.down, self.live) {
                (Some(why), _) => format!("Couldn't follow the agents: {why}"),
                (None, false) if self.replay.is_some() => "Reading what happened…".into(),
                _ => "No agents yet.".into(),
            }));
            return lines;
        }
        // The list's rows say what the ticker would, agent by agent.
        self.listing = cols < SKY_COLS || rows < SKY_ROWS;
        if self.listing {
            let under = match (self.zen, self.legend) {
                (true, _) => 0,
                (false, true) => LEGEND,
                (false, false) => 2,
            };
            let (list, hits) = self.list(now, cols, rows.saturating_sub(under).max(3));
            lines.extend(list);
            self.hits = hits;
            // The list takes the rows; the log, its newest line, the one
            // kept for it under the list's blank.
            if !self.zen {
                let (log, hits) = match self.legend {
                    true => (legend(true), Vec::new()),
                    false => self.ticked(now, cols.max(20), under - 1, false),
                };
                let at = lines.len();
                self.hits
                    .extend(hits.into_iter().map(|hit| hit.moved(at, 0)));
                lines.extend(log);
            }
            return lines;
        }
        // The chat log beside the sky where the sky has width to spare,
        // else under it; in zen, neither.
        let beside =
            !self.zen && cols >= SKY_COLS + LOG_COLS + GAP && cols >= 2 * rows + LOG_COLS + GAP;
        let (sky_cols, sky_rows) = match (self.zen, beside) {
            (true, _) => (cols, rows),
            (false, true) => (cols - LOG_COLS - GAP, rows),
            (false, false) => (cols, rows.saturating_sub(TICKER + 3).clamp(8, cols / 2 + 1)),
        };
        let mut sky = Sky::new(sky_cols, sky_rows);
        let centre = self.centred();
        let picked = self.pick.as_deref().and_then(|name| self.star(name));
        // At scale, the sky draws its most interesting agents as stars,
        // as many as the pane has room for, and folds the rest into a
        // faint cloud on their arm (Furnas' degree of interest). What
        // needs the person or failed always draws.
        let room = (sky_cols * sky_rows / 24).max(8);
        // Who pulled or resumed the cord keeps a star, for it to hang from
        // and ring out of.
        let ends = self.cord_ends();
        let shown = self.shown(now, room, &[picked, centre, ends[0], ends[1]]);
        let cord = self.cord_frame(&sky, now);
        let puller = cord.as_ref().and_then(|cord| cord.puller);
        let resumer = cord.as_ref().and_then(|cord| cord.resumer);
        // The person: the place and the word say who. In the middle, or
        // on a ring when an agent is centred; in the cord's colour while
        // the cord they pulled hangs.
        let you = match puller {
            Some(End::Person) => Style::default().fg(NEEDS).bold(),
            _ => Style::default().bold(),
        };
        let mut hits = Vec::new();
        if let Some((row, from, to)) = sky.text_at(self.person.at, "you", you) {
            hits.push(Hit {
                row,
                from,
                to,
                agent: None,
            });
        }
        // Who made whom: dotted lines, dim, as all that says how things
        // stand rather than what happens. One whose maker is done hangs
        // from the nearest open agent above it.
        for (at, agent) in self.agents.iter().enumerate().filter(|(_, a)| !a.gone) {
            if shown[at]
                && !agent.root
                && let Some(by) = self.above(at)
            {
                sky.line(self.agents[by].at, agent.at, Ink::Muted, 3);
            }
        }
        // Who talked: a curve for each pair that has, past turns and live,
        // as in 0.7.0; told both ways, two, as each bends its own way. The
        // more a pair talked this hour the heavier its curve: denser, and
        // plain for the busiest, so where the work is shows. None to a
        // done agent, which has no star; its pair stays, for its return.
        let hour = &self.pairs;
        let busiest = hour.values().copied().max().unwrap_or(1);
        for &(by, to) in &self.talks {
            if !(shown[by] && shown[to]) || self.agents[by].gone || self.agents[to].gone {
                continue;
            }
            let n = hour.get(&(by.min(to), by.max(to))).copied().unwrap_or(0);
            let share = n as f32 / busiest as f32;
            // Every 4th dot for a pair quiet this hour, down to every 2nd.
            let gap = 4 - (2.0 * share.sqrt()).round() as usize;
            let ink = if share > 0.6 && n >= 4 {
                Ink::Plain
            } else {
                Ink::Muted
            };
            let (a, b) = (self.agents[by].at, self.agents[to].at);
            sky.curve(a, bend(a, b), b, ink, gap);
        }
        // Each schedule a tick just outside its agent's star, out from the
        // middle, as on a clock's face: muted, and plain in the last tenth
        // of its wait. Now's, so not in a replay.
        if self.replay.is_none() {
            let wall = wall_ms() / 1000;
            for upcoming in self.schedules.iter().filter(|u| keeps_time(u)) {
                let Some(at) = self.agent(&upcoming.bot).filter(|&at| shown[at]) else {
                    continue;
                };
                let near = upcoming.next.is_some_and(|next| {
                    let wait = upcoming.then.map_or(600, |then| then - next).max(60);
                    next - wall <= wait / 10
                });
                // Just fired: plain, and half again as long, for a moment.
                let fired = (self.agents[at].fired)
                    .is_some_and(|when| now.duration_since(when) < TICK_FLASH);
                let ink = if near || fired {
                    Ink::Plain
                } else {
                    Ink::Muted
                };
                let pasts: &[f32] = match fired {
                    true => &[0.05, 0.07, 0.09, 0.11, 0.13],
                    false => &[0.05, 0.07, 0.09],
                };
                for &past in pasts {
                    sky.dot(self.tick_on(&sky, at, past), ink);
                }
            }
        }
        // Ripples and flashes, then sparks, then the stars over them.
        for (_, agent) in (self.agents.iter().enumerate()).filter(|(at, a)| !a.gone && shown[*at]) {
            if let Some((at, reach)) = agent.ripple {
                let t = now.duration_since(at).as_secs_f32() / RIPPLE.as_secs_f32();
                if t < 1.0 {
                    // A commons post is the quietest event: nobody need act.
                    let ink = if t < 0.5 { Ink::Muted } else { Ink::Faint };
                    sky.ring(agent.at, 0.03 + (reach - 0.03) * t, ink);
                }
            }
            // A message landing bursts round its star, then shrinks into it
            // as it fades, as in 0.7.0; how big it bursts is how hot the
            // agent is.
            let glow = agent.heated.map_or(0.0, |at| {
                0.5f32.powf(now.duration_since(at).as_secs_f32() / HALF_LIFE)
            });
            if glow > 0.08 {
                let ink = match agent.flash {
                    Some(color) => Ink::Color(color, glow > 0.4),
                    None if glow > 0.4 => Ink::Bright,
                    None => Ink::Plain,
                };
                let doublings = agent.heat.max(1.0).log2();
                let burst = (FLASH * FLASH_GROWTH.powf(doublings)).min(FLASH_MAX);
                sky.circle(agent.at, burst * (0.25 + 0.75 * glow), ink);
            }
        }
        // The newest dozen in flight: more is a blur, not news.
        for spark in self.sparks.iter().rev().take(SPARKS) {
            let t = (now.duration_since(spark.born).as_secs_f32() / FLIGHT.as_secs_f32()).min(1.0);
            let end = |end: End| match end {
                End::Tick(at) => self.tick_on(&sky, at, 0.07),
                end => self.end(end),
            };
            let (a, b) = (end(spark.from), end(spark.to));
            let control = match (spark.from, spark.to) {
                (End::Agent(_), End::Agent(_)) => bend(a, b),
                _ => ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0),
            };
            for step in 0..6 {
                let back = t - step as f32 * 0.035;
                if back < 0.0 {
                    break;
                }
                let at = bezier(a, control, b, ease(back));
                let ink = match spark.color {
                    Some(color) => Ink::Color(color, step < 3),
                    None if step < 3 => Ink::Bright,
                    None => Ink::Plain,
                };
                match step {
                    0 => sky.blob(at, ink),
                    _ => sky.dot(at, ink),
                }
            }
        }
        // The cord and its rings, over the web and under the stars.
        if let Some(cord) = &cord {
            for &(at, radius, ink) in &cord.rings {
                sky.wave(at, radius, ink);
            }
            if let Some(rope) = cord.rope {
                sky.rope(rope);
            }
        }
        let shade = Shade::now();
        let clock = self.clock(now);
        // Only on `m` are stars in their models' colours.
        let hues: HashMap<String, Color> = match self.models {
            true => self.hues().into_iter().collect(),
            false => HashMap::new(),
        };
        // An agent at rest is drawn by how long since it last did
        // anything, on the sky's clock (`clock`): the tape's in a replay.
        // The folded: a dot each, so a cloud's density says its size, and
        // a count on each arm. One at rest takes its weight from how long
        // it has rested, so what worked this hour stands out in its cloud;
        // the rest are faint.
        let mut folded: HashMap<usize, (usize, (f32, f32))> = HashMap::new();
        for (at, agent) in self.agents.iter().enumerate() {
            if !agent.open() || shown[at] {
                continue;
            }
            sky.dot(agent.at, agent.rest(now, clock).unwrap_or(Ink::Faint));
            let cloud = folded.entry(agent.arm).or_insert((0, (0.0, 0.0)));
            cloud.0 += 1;
            cloud.1 = (cloud.1.0 + agent.at.0, cloud.1.1 + agent.at.1);
        }
        // A done agent's star sets: one dot, dimming as it sinks toward
        // the rim along its own radius. Nothing names or picks it.
        for &(at, _) in &self.settings {
            if let Some((sunk, ink)) = self.set_at(at, now) {
                sky.sink(self.agents[at].at, sunk, ink);
            }
        }
        // How big each star is drawn, which its name keeps clear of.
        let mut drawn = vec![Size::Dot; self.agents.len()];
        for (index, agent) in
            (self.agents.iter().enumerate()).filter(|(at, a)| !a.gone && shown[*at])
        {
            if let Some((at, color, work)) = agent.twinkle
                && now.duration_since(at) < TWINKLE
            {
                sky.twinkle(agent.at, work, Ink::Color(color, true));
            }
            // What needs the person or failed, still in its colour; a
            // working star breathes. As in 0.7.0, those are blobs, and so
            // is one a message lights; one at rest is a single dot.
            // On `m`, each a blob in its model's colour instead, bold, so a
            // hue reads on a star at rest too.
            // A working star whose turn has run an hour is the big one.
            let hue = (self.models)
                .then(|| hues.get(agent.model_or_unknown()).copied())
                .flatten();
            let stilled = Self::stilled(cord.as_ref(), &sky, agent.at);
            // At rest, its dot weighs as long as it has rested.
            let rest = agent.rest(now, clock);
            let working = match agent.state() == Some(State::Working) && agent.long(clock) {
                true => Size::Long,
                false => Size::Blob,
            };
            let (ink, size) = match (hue, agent.state()) {
                // Who pulled the cord, in its colour while it hangs.
                _ if puller == Some(End::Agent(index)) => (Ink::Color(NEEDS, true), Size::Blob),
                // The stop holds the rest still, as it reaches them, none
                // stronger than it was; what needs the person or failed
                // keeps its colour.
                (_, None | Some(State::Working)) if stilled => match rest {
                    Some(Ink::Faint) => (Ink::Faint, Size::Dot),
                    _ => (Ink::Muted, Size::Dot),
                },
                (Some(hue), _) => (Ink::Color(hue, true), working),
                (None, Some(State::Working)) => {
                    (shade.breathe(agent.breath(now, self.opened)), working)
                }
                (None, _) => match rest {
                    Some(ink) => (ink, Size::Dot),
                    None if agent.glow(now) > 0.4 => (Ink::Plain, Size::Blob),
                    None => (Ink::Plain, Size::Dot),
                },
            };
            drawn[index] = size;
            sky.star(agent.at, ink, size);
            // Every row it paints: a blob across a row's edge takes two.
            let (_, cols) = sky.covers(agent.at, size);
            let (from, to) = (*cols.start(), cols.end() + 1);
            for row in sky.painted(agent.at, size).filter(|&row| row < sky_rows) {
                let agent = Some(index);
                hits.push(Hit {
                    row,
                    from,
                    to,
                    agent,
                });
            }
        }
        for &(at, radius, ink) in cord.iter().flat_map(|cord| &cord.flares) {
            sky.circle(at, radius, ink);
        }
        // Names: every star's that has room, leads and what works or was
        // just lit before the quiet, nearest the middle first, never over
        // each other, so no line runs to a star no one can name. In zen,
        // only what needs the person or failed.
        let active = |agent: &Agent| {
            agent.root
                || agent.state().is_some()
                || (agent.lit).is_some_and(|lit| now.duration_since(lit) < Duration::from_secs(4))
        };
        let mut named: Vec<usize> = (0..self.agents.len())
            .filter(|&at| {
                let agent = &self.agents[at];
                if agent.gone || !shown[at] {
                    return false;
                }
                if self.zen {
                    return matches!(agent.state(), Some(State::NeedsYou | State::Failed));
                }
                true
            })
            .collect();
        let cord_names: Vec<usize> = [puller, resumer]
            .into_iter()
            .filter_map(|end| match end {
                Some(End::Agent(at)) if self.agents[at].open() => Some(at),
                _ => None,
            })
            .collect();
        for &at in picked.iter().chain(&centre).chain(&cord_names) {
            if !named.contains(&at) {
                named.push(at);
            }
        }
        // The pick, the centre, then what needs the person, so none is
        // ever crowded out; leads of the biggest projects before the rest.
        let mut sizes: HashMap<usize, usize> = HashMap::new();
        for agent in self.agents.iter().filter(|agent| agent.open()) {
            *sizes.entry(agent.arm).or_default() += 1;
        }
        named.sort_by_key(|&at| {
            let agent = &self.agents[at];
            (
                !cord_names.contains(&at),
                Some(at) != picked,
                Some(at) != centre,
                agent.state() != Some(State::NeedsYou),
                !active(agent),
                !agent.root,
                std::cmp::Reverse(agent.root.then(|| sizes.get(&agent.arm).copied())),
                (agent.at.0.hypot(agent.at.1) * 100.0) as i32,
            )
        });
        // Every star named that has room, in this order, a row clear of
        // the next name: what needs the person and finds none is counted
        // on its arm instead.
        let mut unnamed: BTreeMap<usize, usize> = BTreeMap::new();
        for at in named {
            let agent = &self.agents[at];
            // The mark says what the colour does: `? ` for an agent that
            // needs you, `✗ ` for one that failed. Bold while it works.
            // A `?` new since a moment ago beats, reversed, then holds.
            let mark = match agent.state() {
                Some(state @ (State::NeedsYou | State::Failed)) => {
                    let (mark, color, _) = state.mark();
                    let style = Style::default().fg(color).bold();
                    let style = match agent.beats(now) {
                        true => style.reversed(),
                        false => style,
                    };
                    Some((mark, style))
                }
                _ => None,
            };
            let style = match (Some(at) == picked, Some(at) == centre) {
                // Who pulled the cord, in its colour; who resumed it, bold.
                _ if puller == Some(End::Agent(at)) => Style::default().fg(NEEDS).bold(),
                _ if resumer == Some(End::Agent(at)) => Style::default().bold(),
                // The pick reversed, as a picker's selection is.
                (true, _) => Style::default().reversed(),
                (_, true) => Style::default().bold(),
                // On `m`, the name in its star's colour too: a star's mark
                // is a few dots, its name the most of it there is.
                _ => match hues.get(agent.model_or_unknown()) {
                    Some(&hue) => name_style(agent.state(), 1.0).fg(hue),
                    None => name_style(agent.state(), agent.glow(now)),
                },
            };
            let place =
                |sky: &mut Sky, words: &str| sky.label(agent.at, drawn[at], mark, words, style);
            match place(&mut sky, &short(&agent.name)) {
                Some((row, from, to)) => hits.push(Hit {
                    row,
                    from,
                    to,
                    agent: Some(at),
                }),
                None if agent.state() == Some(State::NeedsYou) => {
                    *unnamed.entry(agent.arm).or_default() += 1;
                }
                None => {}
            }
        }
        for (arm, n) in unnamed {
            let mark = Some(("?", Style::default().fg(NEEDS).bold()));
            sky.label(
                self.agents[arm].at,
                drawn[arm],
                mark,
                &n.to_string(),
                Style::default().bold(),
            );
        }
        // The biggest clouds are counted, as many as a sixth of the rows.
        if !self.zen {
            let mut clouds: Vec<_> = folded.into_iter().collect();
            clouds.sort_by_key(|&(arm, (n, _))| (std::cmp::Reverse(n), arm));
            for (_, (n, (x, y))) in clouds.into_iter().take((sky_rows / 6).max(2)) {
                let middle = (x / n as f32, y / n as f32);
                sky.label(
                    middle,
                    Size::Dot,
                    None,
                    &format!("+{n}"),
                    Ink::Muted.style(),
                );
            }
        }
        // Zen keeps the haiku at the sky's top right, as does a sky over
        // its log, whose log has no blank to spare.
        if self.zen || !beside {
            for (row, line) in self.haiku(now).iter().enumerate() {
                let start = sky_cols.saturating_sub(haiku::WIDTH + 1);
                sky.inscribe(HAIKU_TOP + row, start, line);
            }
        }
        let drawn = sky.lines();
        self.hits = hits;
        if beside {
            let column = match self.legend {
                true => self.key(now, rows),
                false => {
                    // The haiku at the top, in the blank the log leaves.
                    // A blank under its newest line, as over the haiku: two
                    // from the footer, as two from the key hints.
                    // As wide as the haiku over it, so both keep the same
                    // margin from the pane's edge.
                    let room = rows.saturating_sub(1);
                    let (mut column, hits) = self.ticked(now, haiku::WIDTH, room, true);
                    let side = sky_cols + GAP;
                    self.hits
                        .extend(hits.into_iter().map(|hit| hit.moved(0, side)));
                    column.push(Line::default());
                    for (row, line) in self.haiku(now).into_iter().enumerate() {
                        let row = HAIKU_TOP + row;
                        if column.get(row).is_some_and(|blank| blank.spans.is_empty()) {
                            column[row] = line;
                        }
                    }
                    column
                }
            };
            for (row, mut line) in drawn.into_iter().enumerate() {
                line.spans.push(Span::raw(" ".repeat(GAP)));
                if let Some(side) = column.get(row) {
                    line.spans.extend(side.spans.iter().cloned());
                }
                lines.push(line);
            }
            return lines;
        }
        lines.extend(drawn);
        if !self.zen {
            lines.push(Line::default());
            let (log, hits) = match self.legend {
                true => (self.legend_under(cols), Vec::new()),
                false => self.ticked(now, cols, TICKER, false),
            };
            let at = lines.len();
            self.hits
                .extend(hits.into_iter().map(|hit| hit.moved(at, 0)));
            lines.extend(log);
        }
        lines
    }

    /// The chat log's lines, `room` of them at most and `cols` wide: who
    /// told whom and how long ago, what needs the person or failed in its
    /// hue. In a column of its own, `tall`, it fills the column with the
    /// newest at the bottom, the newest few plain, older ones muted, the
    /// oldest faint, and a line just come in fades up from faint. Or that
    /// the follow is lost, or nothing has happened yet. With the names in
    /// it a click centres on, by the lines' rows and columns.
    fn ticked(
        &self,
        now: Instant,
        cols: usize,
        room: usize,
        tall: bool,
    ) -> (Vec<Line<'static>>, Vec<Hit>) {
        let mut lines = Vec::new();
        let mut hits = Vec::new();
        // Centred, only what the agent in the middle said or was told.
        let centre = self.centred().map(|at| &self.agents[at].name);
        let kept: Vec<_> = (self.ticker.iter())
            .filter(|note| centre.is_none_or(|name| note.about.contains(name)))
            .collect();
        // Beside the sky, as many lines as its fade carries, at the foot.
        let lines_kept = if tall { room.min(LOG_LINES) } else { room };
        let shown = kept
            .len()
            .min(lines_kept.saturating_sub(usize::from(self.down.is_some())));
        let entries = &kept[kept.len() - shown..];
        for (
            n,
            Note {
                at,
                text,
                hue,
                about,
                written,
            },
        ) in entries.iter().copied().enumerate()
        {
            let old = shown - 1 - n;
            let fresh = now.duration_since(*at).as_secs_f32();
            let weight = match (tall, old) {
                _ if fresh < 0.3 => Ink::Faint,
                _ if fresh < 0.6 => Ink::Muted,
                (false, _) | (true, 0..=2) => Ink::Plain,
                (true, 3..=8) => Ink::Muted,
                (true, _) => Ink::Faint,
            };
            let words = match (hue, weight) {
                (Some(hue), Ink::Plain | Ink::Muted) => Style::default().fg(*hue),
                _ => weight.style(),
            };
            let words = if tall && old == 0 && fresh >= 0.6 {
                words.bold()
            } else {
                words
            };
            let age = match weight {
                Ink::Faint => Ink::Faint.style(),
                _ => Ink::Muted.style(),
            };
            // A replay says when it happened, as a chat log's time does.
            // Its time starts where the haiku does, two cells from its words.
            let when = match written {
                Some(written) => format!("{} ", clock(*written)),
                None => format!("{:>3}  ", ago(now, *at)),
            };
            let room = cols.saturating_sub(when.width());
            let said = cut(text, room);
            for (from, to, name) in named(&said, about) {
                hits.push(Hit {
                    row: lines.len(),
                    from: when.width() + from,
                    to: when.width() + to,
                    agent: self.star(name),
                });
            }
            lines.push(Line::from(vec![
                Span::styled(when, age),
                Span::styled(said, words),
            ]));
        }
        if let Some(why) = &self.down {
            lines.push(Line::from(cut(
                &format!("Couldn't follow the agents: {why}"),
                cols,
            )));
        } else if kept.is_empty() {
            let quiet = if self.replay.is_some() && self.live {
                "Quiet then. What was said plays here."
            } else if self.live {
                "Quiet. Messages light up here as they go."
            } else {
                "Catching up with who is here…"
            };
            // A narrow column wraps the words, as a hint read whole; dim on
            // the words, as the column keeps a span's style, not a line's.
            lines.extend(
                wrapped(quiet, cols)
                    .into_iter()
                    .map(|line| Line::from(Span::from(line).dim())),
            );
        }
        if tall {
            let blank = room.saturating_sub(lines.len());
            lines.splice(0..0, std::iter::repeat_n(Line::default(), blank));
            hits = hits.into_iter().map(|hit| hit.moved(blank, 0)).collect();
        }
        (lines, hits)
    }

    /// The legend and the counts, in the chat log's column: what each mark
    /// means, drawn as the sky draws it, then how many projects, leads and
    /// agents there are, how much was said and called, and the busiest
    /// pair.
    fn key(&self, now: Instant, rows: usize) -> Vec<Line<'static>> {
        let says = |text: &str| Span::raw(text.to_owned()).dim();
        let mut lines = vec![Line::from(says("legend")), Line::default()];
        let row = |mark: Span<'static>, words: Vec<Span<'static>>| {
            let mut spans = vec![Span::raw(" "), mark];
            spans.extend(words);
            Line::from(spans)
        };
        lines.extend([
            row(Span::raw("⠂"), vec![says("   an agent, at rest")]),
            row(Span::raw("⠛").bold(), vec![says("   working: it breathes")]),
            row(
                Span::raw("?").fg(NEEDS),
                vec![says("   by a name: it needs you")],
            ),
            row(
                Span::raw("✗").fg(FAILED),
                vec![says("   by a name: it failed")],
            ),
            row(
                Span::raw("⠶").fg(AGENTS).bold(),
                vec![says("   a message between agents")],
            ),
            row(
                Span::raw("⠶").fg(YOU).bold(),
                vec![says("   to or from you")],
            ),
            row(
                Span::raw("○").fg(AGENTS),
                vec![says("   a burst: the busier, the bigger")],
            ),
            row(
                Span::raw("⠤⠤").fg(TOOL),
                vec![
                    says("  shell  "),
                    Span::raw("⡇").fg(TOOL),
                    says(" files  "),
                    Span::raw("⡁⢈").fg(TOOL),
                    says(" web"),
                ],
            ),
            row(
                Span::raw("✳").fg(TOOL),
                vec![
                    says("   another tool  "),
                    Span::raw("✳").fg(FAILED),
                    says(" it failed"),
                ],
            ),
            row(
                Span::styled("◯", Ink::Muted.style()),
                vec![says("   a commons post, by its reach")],
            ),
            row(
                Span::styled("⠁⠈", Ink::Muted.style()),
                vec![says("  who made whom, who talked")],
            ),
            row(
                Span::raw("⡇").fg(NEEDS),
                vec![says("   the cord, down to who pulled it")],
            ),
            row(
                Span::styled("⠒", Ink::Muted.style()),
                vec![says("   a schedule, lit as it nears")],
            ),
            Line::default(),
            Line::from(says("now")),
            Line::default(),
        ]);
        // The legend's marks, between its title and what is now.
        let marks = lines.len() - 5;
        let shown: Vec<&Agent> = self.agents.iter().filter(|a| !a.gone).collect();
        let leads = shown.iter().filter(|a| project::is_lead(&a.name)).count();
        let projects: HashSet<&str> = (shown.iter())
            .filter_map(|a| a.name.split_once('.').map(|(project, _)| project))
            .collect();
        let in_sky = shown.iter().filter(|a| a.in_sky()).count();
        let hour = if now.duration_since(self.opened) >= HOUR {
            "this hour"
        } else {
            "so far"
        };
        let minute = Duration::from_secs(60);
        // Newest last, as `minute` reads the messages: only the last
        // minute's are walked, not the hour's.
        let calls = (self.calls.iter().rev())
            .take_while(|at| now.duration_since(**at) <= minute)
            .count();
        let busiest = (self.pairs.iter())
            .map(|(&pair, &n)| (pair, n))
            .filter(|((a, b), _)| !self.agents[*a].gone && !self.agents[*b].gone)
            .max_by_key(|&((a, b), n)| (n, std::cmp::Reverse((a, b))))
            .map(|((a, b), _)| format!("{} ⇄ {}", self.short(a), self.short(b)));
        let mut stat = |what: &str, value: String| {
            lines.push(Line::from(vec![
                Span::raw(" "),
                says(&format!("{what:<14}")),
                Span::raw(cut(&value, LOG_COLS - 15)),
            ]));
        };
        stat("projects", projects.len().to_string());
        stat("leads", leads.to_string());
        stat("agents", in_sky.to_string());
        stat("messages", format!("{} a minute", self.minute(now)));
        stat("", format!("{} {hour}", self.recent.len()));
        stat("tool calls", format!("{calls} a minute"));
        stat("", format!("{} {hour}", self.calls.len()));
        if let Some(busiest) = busiest {
            stat("busiest pair", busiest);
        }
        for (n, next) in self.next_up().into_iter().enumerate() {
            stat(if n == 0 { "next up" } else { "" }, next);
        }
        // Short of rows, the legend's last rows give way, not what is now.
        if let Some(over) = lines.len().checked_sub(rows).filter(|&over| over > 0) {
            let over = over.min(marks);
            lines.drain(2 + marks - over..2 + marks);
        }
        lines.truncate(rows);
        lines
    }

    /// The next three schedules to fire, soonest first, then those that
    /// watch a file or a repository.
    fn next_up(&self) -> Vec<String> {
        let wall = wall_ms() / 1000;
        (self.schedules.iter().filter(|u| keeps_time(u)).take(3))
            .map(|upcoming| {
                let who = self
                    .agent(&upcoming.bot)
                    .map_or(short(&upcoming.bot), |at| self.short(at));
                match upcoming.next {
                    Some(next) => format!("{who} {}", until(next - wall)),
                    // A watch: a file's or a repository's change.
                    None => format!("{who} on change"),
                }
            })
            .collect()
    }

    /// The legend under the sky, with a row for schedules and what is next
    /// up.
    fn legend_under(&self, cols: usize) -> Vec<Line<'static>> {
        let says = |text: &str| Span::raw(text.to_owned()).dim();
        let mut lines = legend(false);
        let mut row = vec![
            Span::styled("⠒", Ink::Muted.style()),
            says(" a schedule, lit as it nears"),
        ];
        let next = self.next_up();
        if !next.is_empty() {
            row.extend([says("   next up "), Span::raw(next.join(" · "))]);
        }
        let mut width = 0;
        let row: Vec<Span<'static>> = (row.into_iter())
            .map_while(|span| {
                let room = cols.saturating_sub(width);
                (room > 0).then(|| {
                    let text = cut(&span.content, room);
                    width += text.width();
                    Span::styled(text, span.style)
                })
            })
            .collect();
        lines.push(Line::from(row));
        lines.truncate(LEGEND);
        lines
    }

    /// Each model's colour on `m`: the most agents' first, then by name,
    /// a hue each while they last; the rest share the text's.
    fn hues(&self) -> Vec<(String, Color)> {
        let mut models: HashMap<&str, usize> = HashMap::new();
        for agent in self.agents.iter().filter(|a| a.in_sky()) {
            *models.entry(agent.model_or_unknown()).or_default() += 1;
        }
        let mut models: Vec<(String, usize)> = (models.into_iter())
            .map(|(model, n)| (model.to_owned(), n))
            .collect();
        models.sort_by(|(a, n), (b, m)| m.cmp(n).then_with(|| a.cmp(b)));
        (models.into_iter())
            .map(|(model, _)| model)
            .zip(
                MODEL_HUES
                    .iter()
                    .copied()
                    .chain(std::iter::repeat(Color::Reset)),
            )
            .collect()
    }

    fn end(&self, end: End) -> (f32, f32) {
        match end {
            End::Person => self.person.at,
            End::Agent(at) => self.agents[at].at,
            End::Rim(at) => {
                let angle = self.agents[at].angle;
                (1.05 * angle.cos(), 1.05 * angle.sin())
            }
            End::Tick(at) => self.tick(at, 0.07),
        }
    }

    /// Where an agent's tick is on this canvas: outward, or, where the
    /// canvas's edge would cut it off, the same way inward.
    fn tick_on(&self, sky: &Sky, at: usize, past: f32) -> (f32, f32) {
        match sky.holds(self.tick(at, 0.09)) {
            true => self.tick(at, past),
            false => self.tick(at, -past),
        }
    }

    /// A point on the line out from the middle through an agent, this far
    /// past its star: where its schedule's tick is drawn.
    fn tick(&self, at: usize, past: f32) -> (f32, f32) {
        let (x, y) = self.agents[at].at;
        let r = x.hypot(y);
        if r < 1e-3 {
            let angle = self.agents[at].angle;
            return (past * angle.cos(), past * angle.sin());
        }
        (x + past * x / r, y + past * y / r)
    }

    /// The agents as a list where the sky has no room: the tree's order,
    /// each row a firefly that lights as its agent talks and fades, its
    /// state's mark, and the last it said or was told. When they don't all
    /// fit, what needs the person, what failed, works or is lit come
    /// first, the leads after them.
    fn list(&self, now: Instant, cols: usize, rows: usize) -> (Vec<Line<'static>>, Vec<Hit>) {
        let picked = self.pick.as_deref().and_then(|name| self.star(name));
        // Keep only the first screenful of each rank, then restore tree
        // order for the selected rows. A closed agent leaves the list.
        let mut ranks: [Vec<usize>; 7] = Default::default();
        let mut listed = 0;
        for (pos, &(at, _)) in self.order.iter().enumerate() {
            let agent = &self.agents[at];
            if !agent.open() {
                continue;
            }
            listed += 1;
            let rank = match agent.state() {
                _ if Some(at) == picked => 0,
                Some(State::NeedsYou) => 1,
                Some(State::Failed) => 2,
                Some(State::Working) => 3,
                None if agent.glow(now) > 0.08 => 4,
                None if agent.root => 5,
                None => 6,
            };
            if ranks[rank].len() < rows {
                ranks[rank].push(pos);
            }
        }
        let take = if listed > rows {
            rows.saturating_sub(1)
        } else {
            listed
        };
        let mut kept: Vec<_> = ranks.into_iter().flatten().take(take).collect();
        kept.sort_unstable();
        let mut lines = Vec::new();
        let mut hits = Vec::new();
        for pos in kept {
            let (at, depth) = self.order[pos];
            let agent = &self.agents[at];
            let glow = agent.glow(now);
            let firefly = match glow {
                g if g > 0.4 => Span::raw("✦").bold(),
                g if g > 0.08 => Span::raw("•"),
                _ => Span::raw("·").dim(),
            };
            // The same beat as in the sky for a `?` just raised.
            let mark = match agent.state() {
                Some(state) => {
                    let (mark, color, _) = state.mark();
                    match agent.beats(now) {
                        true => Span::raw(mark).fg(color).reversed(),
                        false => Span::raw(mark).fg(color),
                    }
                }
                None => Span::raw(" "),
            };
            let style = match Some(at) == picked {
                // The pick reversed, as in the sky.
                true => Style::default().reversed(),
                false => name_style(agent.state(), glow),
            };
            let indent = "  ".repeat(depth.min(4));
            let name = Span::styled(short(&agent.name), style);
            let mut used = 4 + indent.width() + name.content.width();
            let mut spans = vec![
                mark,
                Span::raw(" "),
                Span::raw(indent),
                firefly,
                Span::raw(" "),
                name,
            ];
            // Its role, muted, two spaces after the name where it fits.
            if let Some(role) = agent.role.word(&agent.name)
                && used + 2 + role.width() <= cols
            {
                spans.push(Span::raw(format!("  {role}")).dim());
                used += 2 + role.width();
            }
            if let Some((when, said)) = &agent.last
                && cols > used + 12
            {
                let said = format!("{said} · {}", ago(now, *when));
                spans.push(Span::raw(format!("  {}", cut(&said, cols - used - 2))).dim());
            }
            // Its whole row, as a list's row is picked.
            let line = Line::from(spans);
            hits.push(Hit {
                row: lines.len(),
                from: 0,
                to: line.width(),
                agent: Some(at),
            });
            lines.push(line);
        }
        if listed > take {
            let hidden = listed - take;
            lines.push(Line::from(format!("  … {hidden} more")).dim());
        }
        lines.push(Line::default());
        (lines, hits)
    }

    /// Counts as the footer gives them, each mark with its word: everyone,
    /// what needs the person, who works, what failed, and how many
    /// messages a minute.
    pub fn footer(&self, width: usize) -> Line<'static> {
        if let Some(replay) = &self.replay {
            return replay_line(replay, width);
        }
        // The counts come with the sky, whole.
        if self.opening() {
            return Line::default();
        }
        let shown: Vec<&Agent> = self.agents.iter().filter(|a| a.in_sky()).collect();
        let count = shown.len();
        let mut spans = vec![
            Span::raw(format!(
                "  {count} {}",
                if count == 1 { "agent" } else { "agents" }
            ))
            .dim(),
        ];
        // The cord, while it hangs: by whom and how long, before anything
        // else is counted. Why is whole above the composer.
        let hanging = self.cord.as_ref().filter(|cord| cord.lifted.is_none());
        if let Some(cord) = hanging {
            let mut said = format!(" paused by {}", self.called(&cord.by));
            if let Some(at) = cord.at_ms {
                let stood = Duration::from_millis((wall_ms() - at).max(0) as u64);
                said.push_str(&format!(", {}", span(stood)));
            }
            spans.push(Span::raw(" · ").dim());
            spans.push(Span::raw("■").fg(NEEDS));
            spans.push(Span::raw(said).fg(NEEDS));
        }
        // On `m`, which colour is which model, as many as fit: by name
        // alone, as the footer names it, and with its provider where two
        // providers serve one model.
        if self.models {
            let hues = self.hues();
            // Each model's id once, then its name: a few models, however
            // many agents.
            let mut ids: HashMap<&str, &str> = HashMap::new();
            for agent in self.agents.iter().filter(|a| !a.model.is_empty()) {
                ids.entry(agent.model_or_unknown()).or_insert(&agent.model);
            }
            let names: HashMap<&str, String> = (ids.into_iter())
                .map(|(key, id)| (key, crate::models::label(id)))
                .collect();
            let named: Vec<String> = (hues.iter())
                .map(|(key, _)| names.get(key.as_str()).unwrap_or(key).clone())
                .collect();
            for ((key, hue), short) in hues.iter().zip(&named) {
                let model = match named.iter().filter(|n| *n == short).count() {
                    1 => short,
                    _ => key,
                };
                let hue = *hue;
                let key = format!(" ⠛ {model}");
                let used: usize = spans.iter().map(|span| span.content.width()).sum();
                if used + 3 + key.width() > width {
                    break;
                }
                spans.push(Span::raw(" ·").dim());
                spans.push(Span::raw(" ⠛").fg(hue));
                spans.push(Span::raw(format!(" {model}")).fg(hue));
            }
        }
        let states = match self.models {
            true => &[][..],
            false => &[State::NeedsYou, State::Working, State::Failed][..],
        };
        for &state in states {
            let agents = shown.iter().filter(|a| a.state() == Some(state));
            // What needs the person counts every question open, as every
            // surface counts it ([`crate::status::needing`]).
            let n: usize = match state {
                State::NeedsYou => agents
                    .map(|a| crate::status::needing(a.waits.asks().count()))
                    .sum(),
                _ => agents.count(),
            };
            // A state with none in it is not counted, as `/status` draws
            // no empty group.
            if n > 0 {
                let (mark, color, _) = state.mark();
                let word = state.group().counted(n);
                spans.push(Span::raw(" · ").dim());
                spans.push(Span::raw(mark).fg(color));
                spans.push(Span::raw(format!(" {n} {word}")).dim());
            }
        }
        // Who is done, out of the sky, muted after the other counts, with
        // the mark every surface gives done; not drawn at none.
        let done = (self.agents.iter())
            .filter(|a| !a.gone && !a.in_sky())
            .count();
        if done > 0 {
            spans.push(Span::raw(" · ").dim());
            spans.push(crate::status::sign(crate::status::DONE));
            let n = crate::background::thousands(done as u64);
            spans.push(Span::raw(format!(" {n} done")).dim());
        }
        // A first sky shows before every question is read: how many are
        // left, until none is.
        if !self.filling.is_empty() {
            let n = self.filling.len();
            spans.push(Span::raw(" · ").dim());
            spans.push(
                Span::raw(format!(
                    "reading what {n} {}",
                    if n == 1 { "agent asks" } else { "agents ask" }
                ))
                .dim(),
            );
        }
        // Who is in the middle.
        let mut seen = String::new();
        if let Some(at) = self.centred() {
            seen.push_str(&format!(" · around {}", self.short(at)));
        }
        let used: usize = spans.iter().map(|span| span.content.width()).sum();
        if !seen.is_empty() && used + seen.width() <= width {
            spans.push(Span::raw(seen).dim());
        }
        let sent = self.minute(Instant::now());
        let sent = format!(
            " · {sent} {} in the last minute",
            if sent == 1 { "message" } else { "messages" }
        );
        // The states first: the messages' count goes where it won't fit.
        let used: usize = spans.iter().map(|span| span.content.width()).sum();
        if used + sent.width() <= width && hanging.is_none() {
            spans.push(Span::raw(sent).dim());
        }
        Line::from(spans)
    }
}

/// A replay's footer: playing or paused, its speed, the time it has
/// reached, and a bar from where it started to now.
fn replay_line(replay: &Replay, width: usize) -> Line<'static> {
    let mut spans = vec![Span::raw("  replay").dim()];
    if !replay.ready {
        spans.push(Span::raw(format!(" · reading from {}…", clock(replay.from))).dim());
        return Line::from(spans);
    }
    let mark = if replay.playing { "▶" } else { "‖" };
    spans.push(Span::raw(format!("  {mark} {}×  ", replay.speed)));
    let now = wall_ms() as f64;
    let caught_up = replay.at >= now - 1000.0;
    spans.push(Span::raw(if caught_up {
        "now".to_owned()
    } else {
        clock(replay.at as i64)
    }));
    let used: usize = spans.iter().map(|span| span.content.width()).sum();
    let room = width.saturating_sub(used + 2 + 5);
    if room >= 8 {
        let span = (now - replay.from as f64).max(1.0);
        let done = (((replay.at - replay.from as f64) / span) * (room - 1) as f64).round() as usize;
        let done = done.min(room - 1);
        spans.push(Span::raw("  "));
        spans.push(Span::styled("━".repeat(done), Ink::Muted.style()));
        spans.push(Span::styled("●", Ink::Plain.style()));
        spans.push(Span::styled(
            "─".repeat(room - 1 - done),
            Ink::Faint.style(),
        ));
        spans.push(Span::raw("  now").dim());
    }
    Line::from(spans)
}

/// The legend's rows, the ticker's room.
const LEGEND: usize = TICKER;

/// What the sky's marks mean, each drawn as the sky draws it: the states,
/// the sparks, a tool's twinkle by kind, a commons post and the lines; in
/// the list, the firefly in the sparks' place.
fn legend(list: bool) -> Vec<Line<'static>> {
    let mark = |text: &str, color: Color| Span::raw(text.to_owned()).fg(color);
    let says = |text: &str| Span::raw(text.to_owned()).dim();
    let mut lines = vec![Line::from(vec![
        Span::raw("⠛").bold(),
        says(" working breathes  "),
        mark("?", NEEDS),
        says(" needs you  "),
        mark("✗", FAILED),
        says(" failed  "),
        Span::raw("name").bold(),
        says(" works, "),
        says("name"),
        says(" idle"),
    ])];
    if list {
        lines.push(Line::from(vec![
            Span::raw("✦").bold(),
            says(" just talked  "),
            Span::raw("•"),
            says(" a while ago  "),
            says("· quiet"),
        ]));
        return lines;
    }
    lines.extend([
        Line::from(vec![
            mark("⠶", AGENTS),
            says(" between agents  "),
            mark("⠶", YOU),
            says(" with you  "),
            Span::styled("◯", Ink::Muted.style()),
            says(" a commons post  "),
            Span::styled("⠁⠈⠁", Ink::Muted.style()),
            says(" who made whom, who talked"),
        ]),
        Line::from(vec![
            mark("⠤⠤", TOOL),
            says(" shell  "),
            mark("⡇", TOOL),
            says(" files  "),
            mark("⡁⢈", TOOL),
            says(" web  "),
            mark("✳", TOOL),
            says(" another tool  "),
            mark("✳", FAILED),
            says(" a call failed"),
        ]),
        Line::from(says("A star glows as its agent talks, then fades.")),
    ]);
    lines
}

/// A name: bold while it works or needs the person, muted while it is
/// quiet. In the text's own colour: here every label is an agent's name,
/// so agents' blue would say nothing a name doesn't, and the sky's hues
/// are kept for what needs the person or failed.
fn name_style(state: Option<State>, glow: f32) -> Style {
    match state {
        Some(State::Working | State::NeedsYou) => Style::default().bold(),
        Some(State::Failed) => Style::default(),
        None if glow > 0.08 => Style::default(),
        None => Style::default().add_modifier(Modifier::DIM),
    }
}

/// A message's colour: magenta to or from the person, blue between agents,
/// none from outside (a lookout's or an automation's).
fn hue(from: End, to: End) -> Option<Color> {
    match (from, to) {
        (End::Person, _) | (_, End::Person) => Some(YOU),
        (End::Agent(_), End::Agent(_)) => Some(AGENTS),
        _ => None,
    }
}

/// The thread a commons invite's request names (`commons.invite.THREAD`).
fn commons_invite(request: &str) -> Option<&str> {
    let thread = request.strip_prefix("commons.invite.")?;
    (!thread.is_empty() && !thread.contains('.')).then_some(thread)
}

/// A time of day, as a replay's chat log and footer say it: `02:10`.
fn clock(ms: i64) -> String {
    let local = crate::trigger::local(ms.div_euclid(1000));
    format!("{:02}:{:02}", local.hour, local.minute)
}

/// Now, in Unix ms.
fn wall_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// When `--replay` starts, in Unix ms: `2h`, `30m` or `1d` ago, or the
/// last time it was `02:10`.
pub fn replay_from(when: &str, now: i64) -> Option<i64> {
    if let Some((hour, minute)) = when.split_once(':') {
        let (hour, minute): (u8, u8) = (hour.parse().ok()?, minute.parse().ok()?);
        if hour > 23 || minute > 59 {
            return None;
        }
        let today = crate::trigger::local(now.div_euclid(1000));
        let on = |day: crate::trigger::Local| {
            crate::trigger::epoch_of(crate::trigger::Local {
                hour,
                minute,
                ..day
            })
        };
        let at = on(today)? * 1000;
        if at <= now {
            return Some(at);
        }
        // Later today is yesterday's, by the calendar: a day back from
        // noon is yesterday whatever the clocks did overnight.
        let noon = crate::trigger::epoch_of(crate::trigger::Local {
            hour: 12,
            minute: 0,
            ..today
        })?;
        return Some(on(crate::trigger::local(noon - 86_400))? * 1000);
    }
    let unit = when.find(|c: char| !c.is_ascii_digit())?;
    let scale = match &when[unit..] {
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return None,
    };
    let n: i64 = when[..unit].parse().ok()?;
    Some(now - n.checked_mul(scale)?)
}

/// How long ago, as the ticker says it.
fn ago(now: Instant, at: Instant) -> String {
    let s = now.duration_since(at).as_secs();
    match s {
        0..=59 => format!("{s}s"),
        _ => format!("{}m", s / 60),
    }
}

/// Words wrapped to lines of `room` columns, a word too long for one cut.
fn wrapped(text: &str, room: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        match lines.last_mut() {
            Some(line) if line.width() + 1 + word.width() <= room => {
                line.push(' ');
                line.push_str(word);
            }
            _ => lines.push(cut(word, room)),
        }
    }
    lines
}

/// How long something lasted, as the chat log says it: `40s`, `12m`,
/// `2h 5m`.
fn span(lasted: Duration) -> String {
    let s = lasted.as_secs();
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m", s / 60),
        _ if s % 3600 < 60 => format!("{}h", s / 3600),
        _ => format!("{}h {}m", s / 3600, s % 3600 / 60),
    }
}

/// A haiku's signature, `room` columns wide: on one line when it fits,
/// else broken after the name, the time under it where the name starts,
/// so only a name longer than the whole width is cut.
fn signature(name: &str, minutes: u64, room: usize) -> Vec<String> {
    let whole = format!("— {name}, busiest for {minutes}m");
    if whole.width() <= room {
        return vec![whole];
    }
    let named = format!("{},", cut(name, room.saturating_sub(3)));
    vec![format!("— {named}"), format!("  busiest for {minutes}m")]
}

/// Where in `said` each of the agents `about` is named, by its short
/// name as the log writes it: the columns it takes. `about` is in the
/// order the line names them, so each is looked for after the last one
/// found: two of one short name each find their own place.
fn named<'a>(said: &str, about: &'a [String]) -> Vec<(usize, usize, &'a str)> {
    let edge = |c: Option<char>| c.is_none_or(|c| !(c.is_alphanumeric() || "._-".contains(c)));
    let mut after = 0;
    let mut found = Vec::new();
    for name in about {
        let short = short(name);
        let place = (said[after..].match_indices(short.as_str()))
            .map(|(at, _)| after + at)
            .find(|&at| {
                edge(said[..at].chars().next_back())
                    && edge(said[at + short.len()..].chars().next())
            });
        if let Some(at) = place {
            after = at + short.len();
            let from = said[..at].width();
            found.push((from, from + short.width(), name.as_str()));
        }
    }
    found
}

/// Words cut to `room` columns, an ellipsis saying so.
fn cut(text: &str, room: usize) -> String {
    if text.width() <= room {
        return text.to_owned();
    }
    let mut out = String::new();
    for ch in text.chars() {
        if out.width() + ch.to_string().width() + 1 > room {
            break;
        }
        out.push(ch);
    }
    out + "…"
}

/// Whether the agent `name` is a star. The sky holds what the person made:
/// Sonny's own bots, by their mark, are no stars, and what they do is no
/// one's. The reviewer's verdicts streak from the edge onto the agent whose
/// call it was. Nor are a workflow's workers: the agent that runs it shines.
fn starred(name: &str) -> bool {
    !crate::project::is_internal(name) && !crate::workflow::is_worker(name)
}

/// A radial tree of `nodes` nodes: each root's arm as wide as the leaves
/// under it, the roots on the inner ring, each generation a ring further
/// out, the outermost reaching the rim. Only the nodes `here` take places
/// among the leaves: the rest still widen their root's arm, and keep the
/// rings where they are, but leave no gap. Each node placed gets its
/// place and its angle; the order is the tree's, each node with its depth.
#[allow(clippy::type_complexity)]
fn radial(
    roots: &[usize],
    children: &[Vec<usize>],
    nodes: usize,
    here: &[bool],
) -> (Vec<Option<((f32, f32), f32)>>, Vec<(usize, usize)>) {
    let mut places = vec![None; nodes];
    let mut order = Vec::new();
    // The leaves under each node, every one and those here, and how many
    // generations below the leads the deepest line goes, in one pass from
    // the roots: each node is visited once, children summed before their
    // parent. A node met again (a tree has none) adds what it had when
    // first met.
    let mut weights = vec![0usize; nodes];
    let mut placed = vec![0usize; nodes];
    let mut depths = vec![None; nodes];
    let mut deepest = 0;
    let mut stack: Vec<(usize, usize, bool)> =
        (roots.iter().rev()).map(|&root| (root, 0, false)).collect();
    while let Some((at, depth, summed)) = stack.pop() {
        if summed {
            let kids = children[at].iter();
            weights[at] = kids.clone().map(|&kid| weights[kid]).sum::<usize>().max(1);
            placed[at] = match kids.map(|&kid| placed[kid]).sum::<usize>() {
                0 => usize::from(here[at]),
                below => below,
            };
            continue;
        }
        if depths[at].is_some() {
            continue;
        }
        depths[at] = Some(depth);
        deepest = deepest.max(depth);
        stack.push((at, depth, true));
        stack.extend(children[at].iter().map(|&kid| (kid, depth + 1, false)));
    }
    let ring = |at: usize, depth: usize| match (deepest, depth) {
        (0, _) => 0.62,
        (_, 0) => 0.45,
        _ if children[at].is_empty() => 1.0,
        (deepest, depth) => 0.45 + 0.55 * depth as f32 / deepest as f32,
    };
    // Each arm as wide as the square root of what is under it, so one
    // big project can't squeeze the rest to nothing.
    let root_weights: Vec<f32> = (roots.iter())
        .map(|&root| (weights[root] as f32).sqrt())
        .collect();
    let total: f32 = root_weights.iter().sum::<f32>().max(1.0);
    // Each node then its children, depth first in the tree's order: a node,
    // the arc it spans from where, and its generation.
    let mut arcs: Vec<(usize, f32, f32, usize)> = Vec::with_capacity(roots.len());
    let mut from = -PI / 2.0;
    for (&root, weight) in roots.iter().zip(root_weights) {
        let span = TAU * weight / total;
        arcs.push((root, from, span, 0));
        from += span;
    }
    arcs.reverse();
    while let Some((at, from, span, depth)) = arcs.pop() {
        if places[at].is_some() {
            continue;
        }
        // Leads on the inner ring and every agent that made none on the
        // outer, as a cluster dendrogram puts its leaves (d3.cluster), so
        // the stars fill the disc rather than huddle where the deepest
        // line leaves them; the agents between by their generation.
        let radius = ring(at, depth);
        let angle = from + span / 2.0;
        places[at] = Some(((radius * angle.cos(), radius * angle.sin()), angle));
        order.push((at, depth));
        // The arm's span goes to the leaves here: a child with none here
        // takes no place.
        let kids = &children[at];
        let total: f32 = kids.iter().map(|&kid| placed[kid] as f32).sum();
        let mut start = from;
        let first = arcs.len();
        for &kid in kids.iter().filter(|&&kid| placed[kid] > 0) {
            let part = span * placed[kid] as f32 / total;
            arcs.push((kid, start, part, depth + 1));
            start += part;
        }
        arcs[first..].reverse();
    }
    // The rings as every node would draw them, placed or not, so the rings
    // stay where they are as nodes leave.
    let far = (places.iter().flatten())
        .map(|((x, y), _)| x.hypot(*y))
        .chain((depths.iter().enumerate()).filter_map(|(at, depth)| {
            let depth = (*depth)?;
            places[at].is_none().then(|| ring(at, depth))
        }))
        .fold(0.0f32, f32::max);
    if far > 0.0 {
        let grow = 0.9 / far;
        for ((x, y), _) in places.iter_mut().flatten() {
            (*x, *y) = (*x * grow, *y * grow);
        }
    }
    (places, order)
}

/// A name's own number in 0..1, the same every time.
fn hashed(name: &str) -> f32 {
    let hash = (name.bytes()).fold(2166136261u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(16777619)
    });
    (hash % 10_000) as f32 / 10_000.0
}

/// Whether a `commons` call's arguments, a JSON preview that may be cut
/// short, post or reply.
fn posted(arguments: &Value) -> bool {
    let text = arguments.as_str().unwrap_or("");
    match serde_json::from_str::<Value>(text) {
        Ok(call) => call.get("post").is_some() || call.get("reply").is_some(),
        Err(_) => ["\"post\":", "\"reply\":"]
            .iter()
            .any(|key| text.contains(key)),
    }
}

/// The thread a `commons` call posts to or replies in, from its
/// arguments, a JSON preview that may be cut short.
fn thread(arguments: &Value) -> Option<String> {
    let text = arguments.as_str().unwrap_or("");
    if let Ok(call) = serde_json::from_str::<Value>(text) {
        let name = call["reply"]["thread"]
            .as_str()
            .or(call["post"]["name"].as_str());
        return name.map(str::to_owned);
    }
    let key = ["\"thread\":\"", "\"name\":\""]
        .iter()
        .find_map(|key| text.find(key).map(|at| at + key.len()))?;
    let rest = &text[key..];
    rest.find('"').map(|end| rest[..end].to_owned())
}

/// An agent's label: `shop lead`, `shop lead billing`, or the name after
/// its project's prefix.
pub fn short(name: &str) -> String {
    if let Some(project) = project::lead_project(name) {
        return match name.strip_suffix(".lead") {
            Some(_) => format!("{project} lead"),
            None => format!("{project} lead {}", name.rsplit('.').next().unwrap_or(name)),
        };
    }
    match name.split_once('.') {
        Some((_, rest)) if !rest.is_empty() => rest.to_owned(),
        _ => name.to_owned(),
    }
}

/// The control point of a curve between two agents: pulled toward the
/// middle, as hierarchical edge bundling bends links through the tree.
fn bend(a: (f32, f32), b: (f32, f32)) -> (f32, f32) {
    ((a.0 + b.0) * 0.2, (a.1 + b.1) * 0.2)
}

fn bezier(a: (f32, f32), c: (f32, f32), b: (f32, f32), t: f32) -> (f32, f32) {
    let u = 1.0 - t;
    (
        u * u * a.0 + 2.0 * u * t * c.0 + t * t * b.0,
        u * u * a.1 + 2.0 * u * t * c.1 + t * t * b.1,
    )
}

fn ease(t: f32) -> f32 {
    t * t * (3.0 - 2.0 * t)
}

/// What a dot is drawn with, weakest first: a later dot in the same cell
/// takes the cell's colour only when it is at least as strong.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Ink {
    /// Structure: the system's faint weight.
    Faint,
    /// At rest: muted, as quiet text.
    Muted,
    Plain,
    /// A working star's breath: a shade of the text's colour.
    Shade(Color),
    Bright,
    Color(Color, bool),
}

impl Ink {
    fn rank(self) -> u8 {
        match self {
            Ink::Faint => 0,
            Ink::Muted => 1,
            Ink::Plain => 2,
            Ink::Color(_, false) => 3,
            Ink::Shade(_) | Ink::Bright => 4,
            Ink::Color(_, true) => 5,
        }
    }
    fn style(self) -> Style {
        match self {
            Ink::Faint => match crate::look::faint() {
                Some(color) => Style::default().fg(color),
                None => Style::default().add_modifier(Modifier::DIM),
            },
            Ink::Muted => Style::default().add_modifier(Modifier::DIM),
            Ink::Plain => Style::default(),
            Ink::Shade(color) => Style::default().fg(color).bold(),
            Ink::Bright => Style::default().bold(),
            Ink::Color(color, true) => Style::default().fg(color).bold(),
            Ink::Color(color, false) => Style::default().fg(color),
        }
    }
}

/// The two ends a working star breathes between: muted text, as the theme
/// draws it, and the text taken further from the background, toward white
/// on a dark theme and black on a light one; wide enough apart to see from
/// the corner of the eye (F12), smooth and slow, so it never blinks. Where the theme's colours are not known, or
/// with `NO_COLOR`, the star holds still in bold: a breath stepped through
/// bold and plain would blink, the most distracting motion there is.
struct Shade(Option<(crate::term::Rgb, crate::term::Rgb)>);

impl Shade {
    fn now() -> Shade {
        let theme = crate::term::theme();
        Shade(
            match (crate::look::no_color(), theme.foreground, theme.background) {
                (false, Some(foreground), Some(background)) => {
                    let far = if crate::term::light() {
                        (0, 0, 0)
                    } else {
                        (255, 255, 255)
                    };
                    Some((
                        crate::look::muted(foreground, background),
                        crate::look::blend(far, foreground, 0.6),
                    ))
                }
                _ => None,
            },
        )
    }

    fn breathe(&self, level: f32) -> Ink {
        match self.0 {
            Some((rest, full)) => {
                let (r, g, b) = crate::look::blend(full, rest, level);
                Ink::Shade(Color::Rgb(r, g, b))
            }
            None => Ink::Bright,
        }
    }
}

/// How big a star is drawn: a dot at rest, a blob of four dots working
/// or lit, sixteen once its turn has run an hour.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Size {
    Dot,
    Blob,
    Long,
}

/// A braille canvas: each cell two dots wide and four high, so its dots
/// are square in a cell twice as high as wide.
struct Sky {
    cols: usize,
    rows: usize,
    dots: Vec<u8>,
    inks: Vec<Option<Ink>>,
    text: Vec<Option<(char, Style)>>,
    /// The cells an agent's star covers, which no name runs into.
    stars: Vec<bool>,
}

impl Sky {
    fn new(cols: usize, rows: usize) -> Self {
        Self {
            cols,
            rows,
            dots: vec![0; cols * rows],
            inks: vec![None; cols * rows],
            text: vec![None; cols * rows],
            stars: vec![false; cols * rows],
        }
    }

    /// The dot a point of the unit disc falls on.
    fn spot(&self, (x, y): (f32, f32)) -> (f32, f32) {
        let (w, h) = (self.cols as f32 * 2.0, self.rows as f32 * 4.0);
        let (across, down) = self.scale();
        (w / 2.0 + x * across, h / 2.0 + y * down)
    }

    /// How many dots the unit disc's radius takes across and down, two
    /// dots in from the canvas's edges: round, as in 0.7.0, stretched
    /// toward the pane's longer side by at most [`STRETCH`], so a wide pane
    /// uses its width and the sky still reads as round.
    fn scale(&self) -> (f32, f32) {
        let (w, h) = (self.cols as f32 * 2.0, self.rows as f32 * 4.0);
        let (across, down) = ((w / 2.0 - 2.0).max(1.0), (h / 2.0 - 2.0).max(1.0));
        (across.min(down * STRETCH), down.min(across * STRETCH))
    }

    fn plot(&mut self, x: f32, y: f32, ink: Ink) {
        if x < 0.0 || y < 0.0 {
            return;
        }
        let (x, y) = (x as usize, y as usize);
        let (col, row) = (x / 2, y / 4);
        if col >= self.cols || row >= self.rows {
            return;
        }
        let bit = match (x % 2, y % 4) {
            (0, 0) => 0x01,
            (0, 1) => 0x02,
            (0, 2) => 0x04,
            (1, 0) => 0x08,
            (1, 1) => 0x10,
            (1, 2) => 0x20,
            (0, _) => 0x40,
            _ => 0x80,
        };
        let cell = row * self.cols + col;
        self.dots[cell] |= bit;
        if self.inks[cell].is_none_or(|was| ink.rank() >= was.rank()) {
            self.inks[cell] = Some(ink);
        }
    }

    /// Whether a point falls on the canvas.
    fn holds(&self, at: (f32, f32)) -> bool {
        let (x, y) = self.spot(at);
        let (w, h) = (self.cols as f32 * 2.0, self.rows as f32 * 4.0);
        (0.0..w).contains(&x) && (0.0..h).contains(&y)
    }

    fn dot(&mut self, at: (f32, f32), ink: Ink) {
        let (x, y) = self.spot(at);
        self.plot(x, y, ink);
    }

    /// A dot `sunk` dots further from the middle than a point, along the
    /// line out through it: a setting star.
    fn sink(&mut self, at: (f32, f32), sunk: f32, ink: Ink) {
        let (x, y) = self.spot(at);
        let (cx, cy) = self.spot((0.0, 0.0));
        let (dx, dy) = (x - cx, y - cy);
        let far = dx.hypot(dy);
        let (ux, uy) = match far > 1e-3 {
            true => (dx / far, dy / far),
            false => (0.0, 1.0),
        };
        self.plot(x + ux * sunk, y + uy * sunk, ink);
    }

    fn blob(&mut self, at: (f32, f32), ink: Ink) {
        let (x, y) = self.spot(at);
        for (dx, dy) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
            self.plot(x + dx - 0.5, y + dy - 0.5, ink);
        }
    }

    /// An agent: a blob, the big square, or at rest a dot; names keep
    /// off each.
    fn star(&mut self, at: (f32, f32), ink: Ink, size: Size) {
        match size {
            Size::Dot => self.dot(at, ink),
            Size::Blob => self.blob(at, ink),
            Size::Long => self.square(at, ink),
        }
        let (row, cols) = self.covers(at, size);
        for col in cols.filter(|_| row < self.rows) {
            self.stars[row * self.cols + col] = true;
        }
    }

    /// The big star: both cells either side of the cell edge nearest a
    /// point, every dot of each, so it is two whole cells, `⣿⣿`, on the
    /// point's row: four dots by four, square as dots are.
    fn square(&mut self, at: (f32, f32), ink: Ink) {
        if !self.holds(at) {
            return;
        }
        let (row, cols) = self.covers(at, Size::Long);
        for col in cols {
            for (dx, dy) in (0..2).flat_map(|dx| (0..4).map(move |dy| (dx, dy))) {
                self.plot((col * 2 + dx) as f32, (row * 4 + dy) as f32, ink);
            }
        }
    }

    /// The rows a star at a point paints: a blob's dots, half a dot above
    /// and below it, may fall in the rows either side of its own; the big
    /// one takes its row alone.
    fn painted(&self, at: (f32, f32), size: Size) -> std::ops::RangeInclusive<usize> {
        let (_, y) = self.spot(at);
        let reach = if size == Size::Blob { 0.5 } else { 0.0 };
        let row = |y: f32| y.max(0.0) as usize / 4;
        row(y - reach)..=row(y + reach)
    }

    /// The row and columns a star at a point covers.
    fn covers(&self, at: (f32, f32), size: Size) -> (usize, std::ops::RangeInclusive<usize>) {
        let (x, y) = self.spot(at);
        let row = (y / 4.0) as usize;
        if size == Size::Long {
            // The two cells either side of the nearest cell edge, kept on
            // the canvas.
            let left = ((x.max(0.0) / 2.0).round() as usize)
                .saturating_sub(1)
                .min(self.cols.saturating_sub(2));
            return (row, left..=(left + 1).min(self.cols.saturating_sub(1)));
        }
        let col = |x: f32| ((x.max(0.0) / 2.0) as usize).min(self.cols.saturating_sub(1));
        (row, col(x - 0.5)..=col(x + 0.5))
    }

    fn twinkle(&mut self, at: (f32, f32), work: Work, ink: Ink) {
        let (x, y) = self.spot(at);
        for (dx, dy) in work.shape() {
            self.plot(x + dx, y + dy, ink);
        }
    }

    fn ring(&mut self, at: (f32, f32), radius: f32, ink: Ink) {
        // Round, whatever the ellipse: a ring is a mark, not a place.
        let (across, down) = self.scale();
        self.circle(at, radius * across.min(down), ink);
    }

    /// A ring of `r` braille dots round a point.
    fn circle(&mut self, at: (f32, f32), r: f32, ink: Ink) {
        let (x, y) = self.spot(at);
        let steps = (r * 6.0).clamp(8.0, 160.0) as usize;
        for step in 0..steps {
            let a = TAU * step as f32 / steps as f32;
            self.plot(x + r * a.cos(), y + r * a.sin(), ink);
        }
    }

    /// A ring of `r` braille dots as wide as the sky: a dot every dot and a
    /// half of its length however wide, where a mark's ring thins out.
    fn wave(&mut self, at: (f32, f32), r: f32, ink: Ink) {
        let (x, y) = self.spot(at);
        let steps = (TAU * r / 1.5).clamp(8.0, 4096.0) as usize;
        for step in 0..steps {
            let a = TAU * step as f32 / steps as f32;
            self.plot(x + r * a.cos(), y + r * a.sin(), ink);
        }
    }

    /// Dots from a point to the canvas's farthest corner: how far a ring
    /// from it goes to cross the whole sky.
    fn reach(&self, at: (f32, f32)) -> f32 {
        let (x, y) = self.spot(at);
        let (w, h) = (self.cols as f32 * 2.0, self.rows as f32 * 4.0);
        (x.max(w - x)).hypot(y.max(h - y))
    }

    /// Dots between two points.
    fn apart(&self, a: (f32, f32), b: (f32, f32)) -> f32 {
        let ((ax, ay), (bx, by)) = (self.spot(a), self.spot(b));
        (ax - bx).hypot(ay - by)
    }

    /// The cord: every `gap`th dot straight down from the canvas's top,
    /// `share` of the way to a point and `past` dots beyond.
    fn rope(&mut self, rope: Rope) {
        let (x, y) = self.spot(rope.to);
        let end = y * rope.share.clamp(0.0, 1.0) + rope.past;
        let mut down = 0.0;
        while down <= end {
            self.plot(x, down, rope.ink);
            down += rope.gap.max(1) as f32;
        }
    }

    /// Every `gap`th dot of a straight line.
    fn line(&mut self, a: (f32, f32), b: (f32, f32), ink: Ink, gap: usize) {
        let (ax, ay) = self.spot(a);
        let (bx, by) = self.spot(b);
        let steps = (bx - ax).abs().max((by - ay).abs()).ceil() as usize;
        for step in (0..=steps).step_by(gap.max(1)) {
            let t = step as f32 / steps.max(1) as f32;
            self.plot(ax + (bx - ax) * t, ay + (by - ay) * t, ink);
        }
    }

    fn curve(&mut self, a: (f32, f32), c: (f32, f32), b: (f32, f32), ink: Ink, gap: usize) {
        let (ax, ay) = self.spot(a);
        let (bx, by) = self.spot(b);
        let steps = ((bx - ax).abs() + (by - ay).abs()).ceil() as usize;
        for step in (0..=steps).step_by(gap.max(1)) {
            let t = step as f32 / steps.max(1) as f32;
            let p = self.spot(bezier(a, c, b, t));
            self.plot(p.0, p.1, ink);
        }
    }

    /// Words beside a point, a mark before them, right of it where they
    /// fit, else left; never over or against other words. False when
    /// there is no room for them.
    fn label(
        &mut self,
        at: (f32, f32),
        size: Size,
        mark: Option<(&str, Style)>,
        words: &str,
        style: Style,
    ) -> Option<(usize, usize, usize)> {
        let (_, y) = self.spot(at);
        let row = (y / 4.0) as usize;
        let marked = match mark {
            Some((mark, _)) => format!("{mark} {words}"),
            None => words.to_owned(),
        };
        let words = marked.as_str();
        let width = words.width();
        if row >= self.rows || width + 2 > self.cols {
            return None;
        }
        // A blank cell between the words and their star, whichever cells
        // the star covers.
        let (_, own) = self.covers(at, size);
        let right = (own.end() + 2 + width <= self.cols).then_some(own.end() + 2);
        let left = own.start().checked_sub(width + 1);
        let sides = match at.0 >= 0.0 {
            true => [right, left],
            false => [left, right],
        };
        // Beside the star on its own row, else centred over it, else under
        // it, as a map places a name where the dots leave room.
        let centred = (own.start() + 1).saturating_sub(width / 2);
        let spots = (sides
            .into_iter()
            .flatten()
            .map(|start| (row, start, Some(own.clone()))))
        .chain((row > 0).then(|| (row - 1, centred, None)))
        .chain((row + 1 < self.rows).then(|| (row + 1, centred, None)));
        let (row, start) = spots.into_iter().find_map(|(row, start, own)| {
            (start + width <= self.cols
                && self.clear_of_stars(row, start, width, own.as_ref())
                && self.put(row, start, words, style))
            .then_some((row, start))
        })?;
        if let Some((mark, mark_style)) = mark {
            for (cell, ch) in (row * self.cols + start..).zip(mark.chars()) {
                self.text[cell] = Some((ch, mark_style));
            }
        }
        Some((row, start, start + words.chars().count()))
    }

    /// No other agent's star in the cells words would take or the blank
    /// either side of them; `own`, the cells of the star they name.
    fn clear_of_stars(
        &self,
        row: usize,
        start: usize,
        width: usize,
        own: Option<&std::ops::RangeInclusive<usize>>,
    ) -> bool {
        (start.saturating_sub(1)..(start + width + 1).min(self.cols)).all(|col| {
            own.is_some_and(|own| own.contains(&col)) || !self.stars[row * self.cols + col]
        })
    }

    /// Words centred on a point, and the row and columns they took.
    fn text_at(
        &mut self,
        at: (f32, f32),
        words: &str,
        style: Style,
    ) -> Option<(usize, usize, usize)> {
        let (x, y) = self.spot(at);
        let (col, row) = ((x / 2.0) as usize, (y / 4.0) as usize);
        let start = col.saturating_sub(words.width() / 2);
        (row < self.rows && self.put(row, start, words, style))
            .then(|| (row, start, start + words.chars().count()))
    }

    /// `line` from `start` on `row`, whatever is near: what the person
    /// reads over the sky, clear of the dots under it and either side.
    fn inscribe(&mut self, row: usize, start: usize, line: &Line) {
        if row >= self.rows {
            return;
        }
        let mut col = start;
        for span in &line.spans {
            let style = line.style.patch(span.style);
            for ch in span.content.chars() {
                if col >= self.cols {
                    return;
                }
                self.text[row * self.cols + col] = (ch != ' ').then_some((ch, style));
                self.dots[row * self.cols + col] = 0;
                col += 1;
            }
        }
        let sides = [start.checked_sub(1), Some(col).filter(|&c| c < self.cols)];
        for col in sides.into_iter().flatten() {
            self.dots[row * self.cols + col] = 0;
        }
    }

    /// Words put at a place in a row, a blank cell kept either side and
    /// a blank row above and below, so names never run together or
    /// stack into a column; false when they don't fit there.
    fn put(&mut self, row: usize, start: usize, words: &str, style: Style) -> bool {
        let count = words.chars().count();
        if start + count > self.cols {
            return false;
        }
        let cells = row * self.cols + start..row * self.cols + start + count;
        // A row clear above and below, and two cells beside on its own row,
        // so neighbouring names never read as one.
        let crowded = (row.saturating_sub(1)..(row + 2).min(self.rows)).any(|near| {
            let gap = if near == row { 2 } else { 1 };
            let span = start.saturating_sub(gap)..(start + count + gap).min(self.cols);
            self.text[near * self.cols + span.start..near * self.cols + span.end]
                .iter()
                .any(Option::is_some)
        });
        if crowded {
            return false;
        }
        for (cell, ch) in cells.zip(words.chars()) {
            self.text[cell] = Some((ch, style));
        }
        // A cell of clear sky either side, as a map's names mask the lines
        // under their edges, so a dense web never runs into the words.
        let sides = [
            start.checked_sub(1),
            Some(start + count).filter(|&c| c < self.cols),
        ];
        for col in sides.into_iter().flatten() {
            self.dots[row * self.cols + col] = 0;
        }
        true
    }

    fn lines(&self) -> Vec<Line<'static>> {
        (0..self.rows)
            .map(|row| {
                let mut spans: Vec<Span<'static>> = Vec::new();
                let mut run = String::new();
                let mut style = Style::default();
                for col in 0..self.cols {
                    let cell = row * self.cols + col;
                    let (ch, cell_style) = match self.text[cell] {
                        Some((ch, style)) => (ch, style),
                        None if self.dots[cell] == 0 => (' ', Style::default()),
                        None => (
                            char::from_u32(0x2800 + self.dots[cell] as u32).unwrap_or(' '),
                            self.inks[cell].map_or(Style::default(), Ink::style),
                        ),
                    };
                    if cell_style != style && !run.is_empty() {
                        spans.push(Span::styled(std::mem::take(&mut run), style));
                    }
                    style = cell_style;
                    run.push(ch);
                }
                if !run.is_empty() {
                    spans.push(Span::styled(run, style));
                }
                Line::from(spans)
            })
            .collect()
    }
}

/// How often `sonny sky` draws: smooth enough for a spark's flight. A
/// frame that shows what the screen shows already is not written.
const FRAME: Duration = Duration::from_millis(60);
/// How often the sky looks for what it read while it opens.
const OPENING: Duration = Duration::from_millis(4);

/// How long `sonny sky` waits before following a daemon that went again.
const RETRY: Duration = Duration::from_secs(3);
/// What the keys do in `sonny sky`.
const KEYS: &str = "↑↓←→ pick · c center · m models · r replay · z zen · ? legend · esc close";
/// A replay's keys, in the title's place.
pub const REPLAY_KEYS: &str = "space pause · ←→ step · [ ] speed · esc back";

/// `sonny sky`: the same sky, the whole terminal, on its own, to keep
/// beside the work as btop is kept: its title and the keys over it, the
/// counts under it. A daemon that goes is followed again once it is back.
/// Its follow runs on `runtime`; the drawing and the keys on this thread.
pub fn watch(
    runtime: &tokio::runtime::Runtime,
    socket: PathBuf,
    store: PathBuf,
    centre: Option<String>,
    replay: Option<i64>,
) -> Result<(), String> {
    use ratatui::crossterm::{
        cursor, event, execute,
        terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
    };
    let _inside = runtime.enter();
    let mut view = View::open(socket, store);
    view.centre_on(centre);
    if replay.is_some() {
        view.replay(replay);
    }
    terminal::enable_raw_mode().map_err(|e| e.to_string())?;
    // The theme's colours, so muted reads as the measured gray it is in
    // the conversation, and `NO_COLOR` is honoured here too; followed as
    // the terminal switches between light and dark, as in the conversation.
    crate::term::detect();
    crate::term::follow(true);
    let _ = execute!(
        std::io::stdout(),
        EnterAlternateScreen,
        cursor::Hide,
        event::EnableMouseCapture
    );
    crate::tab::sky(true);
    let mut backend = crate::frames::Backend::screen();
    let drawn = (|| -> Result<(), String> {
        let mut down_since: Option<Instant> = None;
        let mut shown = Shown::default();
        loop {
            view.drain();
            // Gone: tried again a little later, the sky drawn anew.
            match (view.down(), down_since) {
                (false, _) => down_since = None,
                (true, None) => down_since = Some(Instant::now()),
                (true, Some(at)) if at.elapsed() >= RETRY => {
                    view.resume();
                    down_since = None;
                }
                (true, Some(_)) => {}
            }
            // Written whole in one synchronized update, as every
            // window's frame is ([`crate::frames`]).
            crate::frames::frame(|| shown.draw(&mut backend, &mut view).map(drop))
                .map_err(|e| e.to_string())?;
            // Opening, the reads are taken as they land, not a frame
            // late each: the sky shows the moment they are all in.
            let wait = if view.opening() { OPENING } else { FRAME };
            if !event::poll(wait).map_err(|e| e.to_string())? {
                continue;
            }
            match event::read().map_err(|e| e.to_string())? {
                // The terminal answering: its colors, or its light and
                // dark, drawn with on the next frame.
                event::Event::Reply(reply) => crate::term::heard(&reply),
                event::Event::Key(key) if key.kind != event::KeyEventKind::Release => {
                    // Ctrl+C leaves at once, never taken for `c`; Esc
                    // lets go of the pick and the center before it
                    // leaves. Other keys with Ctrl are the terminal's.
                    let ctrl = key.modifiers.contains(event::KeyModifiers::CONTROL);
                    if (ctrl && quits(&key)) || (!ctrl && !view.press(key.code) && quits(&key)) {
                        return Ok(());
                    }
                }
                // A star or a name centred on: the card is drawn a
                // column in and two rows down, under the title.
                event::Event::Mouse(mouse)
                    if mouse.kind == event::MouseEventKind::Down(event::MouseButton::Left)
                        && mouse.column > 0
                        && mouse.row > 1 =>
                {
                    view.click(usize::from(mouse.row - 2), usize::from(mouse.column - 1));
                }
                _ => {}
            }
        }
    })();
    crate::tab::sky(false);
    crate::term::follow(false);
    let _ = execute!(
        std::io::stdout(),
        event::DisableMouseCapture,
        cursor::Show,
        LeaveAlternateScreen
    );
    crate::term::restore();
    let _ = terminal::disable_raw_mode();
    drawn
}

/// What `sonny sky` shows: the frame on the screen, and the next one drawn
/// beside it. The sky is drawn every frame, as its stars move, breathe and
/// fade by the clock; only the cells that differ from the screen's are
/// written, and a frame that changes none writes nothing at all, so a sky
/// left open where nothing moves gives its terminal no work.
#[derive(Default)]
struct Shown {
    screen: ratatui::buffer::Buffer,
    next: ratatui::buffer::Buffer,
}

impl Shown {
    /// `view` drawn, and the cells that changed written to `backend`:
    /// whether any did.
    fn draw<B: ratatui::backend::Backend>(
        &mut self,
        backend: &mut B,
        view: &mut View,
    ) -> Result<bool, B::Error> {
        use ratatui::widgets::Widget;
        let size = backend.size()?;
        let area = ratatui::layout::Rect::new(0, 0, size.width, size.height);
        // A window resized is cleared, and its frame written whole.
        if self.screen.area != area {
            backend.clear_region(ratatui::backend::ClearType::All)?;
            self.screen = ratatui::buffer::Buffer::empty(area);
        }
        self.next.resize(area);
        self.next.reset();
        view.render(area, &mut self.next);
        crate::look::Look::now().finish(&mut self.next);
        let mut changed = self.screen.diff_iter(&self.next).peekable();
        if changed.peek().is_none() {
            return Ok(false);
        }
        backend.draw(changed)?;
        ratatui::backend::Backend::flush(backend)?;
        std::mem::swap(&mut self.screen, &mut self.next);
        Ok(true)
    }
}

/// Esc and Ctrl+C leave `sonny sky`, Esc once nothing is picked or
/// centered; `q` does nothing, as in every pane.
fn quits(key: &ratatui::crossterm::event::KeyEvent) -> bool {
    use ratatui::crossterm::event::{KeyCode, KeyModifiers};
    match key.code {
        KeyCode::Esc => true,
        KeyCode::Char('c') => key.modifiers.contains(KeyModifiers::CONTROL),
        _ => false,
    }
}

/// The whole of `sonny sky`: a title row as the pane's, the sky a column
/// in from the edge, and the counts on the last row.
impl ratatui::widgets::Widget for &mut View {
    fn render(self, area: ratatui::layout::Rect, buf: &mut ratatui::buffer::Buffer) {
        if area.height < 3 || area.width < 4 {
            return;
        }
        let width = area.width as usize;
        let mut head = vec![Span::raw(" "), Span::raw("sky").bold()];
        let mut keys = match self.replay {
            Some(_) => REPLAY_KEYS.to_owned(),
            None => KEYS.to_owned(),
        };
        // A narrow terminal keeps the last keys, quitting among them.
        while 4 + keys.width() + 1 > width
            && let Some((_, rest)) = keys.split_once(" · ")
        {
            keys = rest.to_owned();
        }
        let used = 4 + keys.width() + 1;
        let keys = crate::hint::spans(&format!("{keys} "));
        head.push(Span::raw(" ".repeat(width.saturating_sub(used))));
        head.extend(keys);
        buf.set_line(area.x, area.y, &Line::from(head), area.width);
        // The rows between the title's and the counts', a row apart from each.
        let rows = area.height.saturating_sub(4) as usize;
        for (at, line) in self
            .card(width.saturating_sub(2), rows)
            .into_iter()
            .take(rows)
            .enumerate()
        {
            buf.set_line(area.x + 1, area.y + 2 + at as u16, &line, area.width - 1);
        }
        // Zen keeps the sky alone.
        if self.zen {
            return;
        }
        // The footer's own margin, one column less, as the title's.
        let mut foot = self.footer(width + 1);
        if let Some(first) = foot.spans.first_mut() {
            first.content = first.content.replacen(' ', "", 1).into();
        }
        buf.set_line(area.x, area.bottom() - 1, &foot, area.width);
    }
}

/// The view's own connection: every agent, then who talked to whom in the
/// turns kept, then live. A daemon gone ends it, saying so.
async fn follow(socket: PathBuf, store: PathBuf, send: Feeder) {
    let (mut client, mut events) = match Client::connect(&socket).await {
        Ok(connected) => connected,
        Err(error) => {
            let _ = send.send(Feed::Down(error.to_string()));
            return;
        }
    };
    // Whose triggers are the sky's: its daemon's store's.
    if let Some(store) = client.store()
        && send.send(Feed::Store(store.to_owned())).is_err()
    {
        return;
    }
    // Who told whom before, so only the past since is read.
    let identity = client.identity().map(str::to_owned);
    let talked = Talked::kept(&store, identity.as_deref());
    let roster = Roster::kept(&store, identity.as_deref());
    if send.send(Feed::Daemon(identity)).is_err() {
        return;
    }
    // Agents' questions are read beside the follow, as the view asks: it
    // ends with the view's asking.
    let (scans, asked) = scans();
    if send.send(Feed::Scans(scans)).is_err() {
        return;
    }
    tokio::spawn(scan_all(socket.clone(), asked, send.clone()));
    // A cord already pulled when the sky opens hangs, without its drop;
    // `paused` and `resumed` notices tell of what comes after.
    if !client.paused().is_null()
        && send
            .send(Feed::Past(
                json!({"event": "paused", "pause": client.paused()}),
            ))
            .is_err()
    {
        return;
    }
    // Every agent, as the sky before found them and who is open or has run
    // since; the first sky of a store lists them all.
    let mut since = wall_ms();
    let told = match roster {
        Some(Roster { at, agents, .. }) => {
            send.send(Feed::Roster(agents)).is_ok() && told(opened(&client, &send, at).await, &send)
        }
        None => told(rolled(&client, &send).await, &send),
    };
    if !told {
        return;
    }
    // Who told whom, from what the sky before kept, once those agents are
    // seated.
    let after = talked.as_ref().map_or(0, |talked| talked.cursor);
    let hour = wall_ms() - HOUR_MS;
    let recent = (talked.as_ref()).is_some_and(|talked| talked.at >= hour);
    if let Some(talked) = talked
        && send.send(Feed::Talked(talked)).is_err()
    {
        return;
    }
    // Of the past before the hour the web shows only who last told whom:
    // the daemon says that by pair, not turn by turn.
    if !recent {
        match prior(&client, hour, after).await {
            Ok(prior) => {
                for event in prior.told.into_values() {
                    if send.send(Feed::Past(event)).is_err() {
                        return;
                    }
                }
            }
            Err(error) => {
                let _ = send.send(Feed::Down(error));
                return;
            }
        }
    }
    // The past may be long: a sky that falls behind reading it reads on,
    // on a new connection, from the last event it took, rather than start
    // over; one that takes nothing new since says so.
    let mut cursor = after;
    let mut resumed = None;
    loop {
        let asked = match recent || cursor > after {
            true => json!({"bot": "*", "after": cursor, "kinds": PAST}),
            false => json!({"bot": "*", "since_ms": hour, "kinds": PAST}),
        };
        if let Err(error) = client.request("follow", asked).await {
            let _ = send.send(Feed::Down(error.to_string()));
            return;
        }
        let mut fell = false;
        let mut live = false;
        while let Some((event, bytes)) = events.recv_sized().await {
            match event["event"].as_str() {
                Some("follow_live") => {
                    cursor = event["cursor"].as_i64().unwrap_or(cursor);
                    live = true;
                    break;
                }
                Some("lagged" | "follow_lagged") => {
                    fell = true;
                    break;
                }
                _ => {}
            }
            if let Some(at) = event["cursor"].as_i64() {
                cursor = cursor.max(at);
            }
            if !send.event(Feed::Past(event), bytes).await {
                return;
            }
        }
        if live {
            break;
        }
        if !fell {
            let _ = send.send(Feed::Down("the daemon closed the connection".into()));
            return;
        }
        if resumed == Some(cursor) {
            let _ = send.send(Feed::Down("fell behind the daemon".into()));
            return;
        }
        resumed = Some(cursor);
        (client, events) = match reconnect(&socket, &send).await {
            Some(connected) => connected,
            None => return,
        };
    }
    if send.send(Feed::Through(cursor)).is_err() {
        return;
    }
    // What waits for the person now; the live replay from the past's end
    // brings what changed since. A connection let go as the past ended,
    // its follow's live events past its room, is asked again on a new
    // one, which follows nothing yet.
    let mut asked_again = false;
    loop {
        match crate::needs::listing(&client, None).await {
            Ok(calls) => {
                if send.send(Feed::Held(calls)).is_err() {
                    return;
                }
                break;
            }
            Err(error) if error.code == "daemon_disconnected" && !asked_again => {
                asked_again = true;
                (client, events) = match reconnect(&socket, &send).await {
                    Some(connected) => connected,
                    None => return,
                };
            }
            Err(error) => {
                let _ = send.send(Feed::Down(error.to_string()));
                return;
            }
        }
    }
    // Live, a sky that falls behind reads on as the past does: from the
    // last event it passed on, on a new connection, whose own replay
    // brings what the old one let go.
    let mut resumed = None;
    loop {
        // Asking again replaces the follow: from where the past ended, what
        // animates the sky. Its own replay repeats nothing already sent.
        if let Err(error) = client
            .request(
                "follow",
                json!({"bot": "*", "after": cursor, "kinds": LIVE}),
            )
            .await
        {
            let _ = send.send(Feed::Down(error.to_string()));
            return;
        }
        // Until the new follow is live, the old one's last events may still
        // be arriving, ahead of the replay that brings them again in order:
        // wait for it, and pass each cursor once, in the store's order. What
        // waits holds its room in the view's budget: past it, the follow
        // reads on as if it fell behind, on a new connection, where no old
        // follow's events arrive.
        let mut handoff = resumed.is_none().then(BTreeMap::new);
        let mut fell = false;
        let mut finding = None::<Finding>;
        loop {
            // Every agent is read a page at a time, whenever no event
            // waits: what came before a page is told first, and what comes
            // after moves the agents it found.
            let next = match &mut finding {
                None => events.recv_sized().await,
                Some(found) => match events.try_recv_sized() {
                    Ok(next) => Some(next),
                    Err(mpsc::error::TryRecvError::Disconnected) => None,
                    Err(mpsc::error::TryRecvError::Empty) => {
                        match told_again(found.page(&client, &send).await, &send) {
                            Some(true) => {}
                            Some(false) => return,
                            None => {
                                fell = true;
                                break;
                            }
                        }
                        if found.after.is_null() {
                            let roster = Roster {
                                stamp: Roster::stamp(client.identity()),
                                at: found.at,
                                agents: std::mem::take(&mut found.agents),
                            };
                            finding = None;
                            if send.send(Feed::AllFound).is_err() {
                                return;
                            }
                            let store = store.clone();
                            tokio::task::spawn_blocking(move || roster.keep(&store));
                        }
                        continue;
                    }
                },
            };
            let Some((event, bytes)) = next else {
                break;
            };
            match event["event"].as_str() {
                Some("follow_live") => {
                    for (at, (event, room)) in handoff.take().into_iter().flatten() {
                        cursor = cursor.max(at);
                        if !send.held(Feed::Live(event), room) {
                            return;
                        }
                    }
                    // Who is here and who works may have changed while the
                    // past was read: who is open or has run since says so,
                    // now that what follows it is kept. The sky shows, and
                    // every agent is read behind it: removals, which no
                    // replay brings, and those done the view never heard of.
                    let at = wall_ms();
                    match told_again(opened(&client, &send, since).await, &send) {
                        Some(true) if send.send(Feed::Ready).is_ok() => {
                            since = at;
                            finding = Some(Finding::default());
                            continue;
                        }
                        Some(_) => return,
                        None => {
                            fell = true;
                            break;
                        }
                    }
                }
                Some("pruned") => continue,
                Some("lagged" | "follow_lagged") => {
                    fell = true;
                    break;
                }
                _ => {}
            }
            // A configured agent is read again: the event says only what
            // changed, and `m` colours by its model.
            if event["event"] == "configured" {
                if let Some(model) = configured(&client, &event).await
                    && send.send(model).is_err()
                {
                    return;
                }
                // An instruction renewal can signal a new folder role.
                // A pin change invalidates even a previously pinned role.
                if !event["changed"].as_array().is_some_and(|keys| {
                    keys.iter()
                        .any(|key| key == "instructions" || key == "profile")
                }) || !event["bot"].as_str().is_some_and(project::is_lead)
                {
                    continue;
                }
            }
            let at = event["cursor"].as_i64();
            // One with no cursor, as a pause notice, passes on at once,
            // within the room the handoff leaves: it waits on none it
            // holds.
            if handoff.is_some() && at.is_none() {
                let Some(room) = send.hold(bytes) else {
                    fell = true;
                    break;
                };
                if !send.held(Feed::Live(event), room) {
                    return;
                }
                continue;
            }
            if let (Some(waiting), Some(at)) = (&mut handoff, at) {
                if waiting.contains_key(&at) {
                    continue;
                }
                let Some(room) = send.hold(bytes) else {
                    fell = true;
                    break;
                };
                waiting.insert(at, (event, room));
                continue;
            }
            if let Some(at) = at {
                cursor = cursor.max(at);
            }
            if !send.event(Feed::Live(event), bytes).await {
                return;
            }
        }
        if !fell {
            let _ = send.send(Feed::Down("the daemon closed the connection".into()));
            return;
        }
        if resumed == Some(cursor) {
            let _ = send.send(Feed::Down("fell behind the daemon".into()));
            return;
        }
        resumed = Some(cursor);
        (client, events) = match reconnect(&socket, &send).await {
            Some(connected) => connected,
            None => return,
        };
    }
}

/// Read the questions of each agent the view asks for, in the order
/// asked, on a connection of the reads' own: the daemon's readers stay
/// with the agents at work, and the follow's past, which fills its
/// connection while it is read, holds up no answer (an answer with no room
/// closes a connection). The agents asked for while one read ran are read
/// together after it ([`crate::needs::scan_all`]), as every agent is when
/// the sky opens. A connection that cannot be made reads nothing: each
/// agent is told unread.
async fn scan_all(socket: PathBuf, mut asked: Asked, told: Feeder) {
    // Its events, unread, kept for as long as the connection is.
    let mut connected: Option<(std::sync::Arc<Client>, agent_client::Events)> = None;
    while let Some(first) = asked.recv().await {
        let mut batch = vec![first];
        while let Ok(next) = asked.try_recv() {
            batch.push(next);
        }
        // The scan connection can die independently of the live follow.
        if connected
            .as_ref()
            .is_none_or(|(client, _)| client.is_closed())
        {
            connected = Client::connect(&socket).await.ok();
        }
        let mut reads = if let Some((client, _)) = &connected
            && batch.len() > 1
        {
            let names: HashSet<&str> = batch.iter().map(|(bot, ..)| bot.as_str()).collect();
            crate::needs::scan_all(client, "*", |bot| names.contains(bot)).await
        } else {
            None
        };
        let single = batch.len() == 1;
        for (bot, turn, ran) in batch {
            let seen = match (&connected, single) {
                (Some((client, _)), true) => crate::needs::scan(client, &bot).await,
                _ => reads.as_mut().and_then(|read| read.take(&bot)),
            };
            if told
                .send(Feed::Asked(bot, turn, seen.map(Box::new), ran))
                .is_err()
            {
                return;
            }
        }
    }
}

/// A configured agent's model, read again when it changed: the event says
/// only what changed, and `m` colours by its model.
async fn configured(client: &Client, event: &Value) -> Option<Feed> {
    let changed = event["changed"].as_array()?;
    if !changed.iter().any(|c| c == "model") {
        return None;
    }
    let name = event["bot"].as_str()?;
    let bot = client.request("inspect", json!({"bot": name})).await.ok()?;
    Some(Feed::Model(
        name.to_owned(),
        bot["model"].as_str()?.to_owned(),
    ))
}

/// An event as a replay's tape keeps it: a tool's arguments only for a
/// commons post, which is all the sky reads of them.
fn slim(mut event: Value) -> Value {
    // What the daemon sends unwritten, such as a deletion, happened when
    // it came: dated so, it plays at its time and not at the start.
    if event["written_ms"].is_null()
        && let Some(fields) = event.as_object_mut()
    {
        fields.insert("written_ms".into(), json!(wall_ms()));
    }
    if event["event"] == "tool_started"
        && event["data"]["name"] != "commons"
        && let Some(data) = event["data"].as_object_mut()
    {
        // A schedule's call keeps what the sky tells of it: for whom, how
        // often, its name; not its message.
        let kept = (data.get("name") == Some(&json!(crate::served::AUTOMATIONS)))
            .then(|| data.get("arguments").and_then(Value::as_str))
            .flatten()
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
            .and_then(|call| {
                let add = call.get("add")?.as_object()?;
                let keys = [
                    "name", "agent", "bot", "every", "in", "at", "cron", "file", "commit",
                ];
                let mut kept: serde_json::Map<String, Value> = (add.iter())
                    .filter(|(key, _)| keys.contains(&key.as_str()))
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect();
                if let Some(start) = add.get("start").and_then(|start| start.get("name")) {
                    kept.insert("start".into(), json!({"name": start}));
                }
                Some(json!({"add": kept}).to_string())
            });
        match kept {
            Some(kept) => data.insert("arguments".into(), json!(kept)),
            None => data.remove("arguments"),
        };
    }
    event
}

/// The schedule a `triggers` call by `by` asks for, from its arguments, a
/// JSON preview: for whom (`by` when no other), how it was asked for, as
/// a trigger's `when` says it, and its name. None for any other call, or
/// one cut too short to read.
fn booking(arguments: &Value, by: &str) -> Option<Booking> {
    let call = serde_json::from_str::<Value>(arguments.as_str()?).ok()?;
    let add = call.get("add")?.as_object()?;
    let text = |key: &str| add.get(key).and_then(Value::as_str);
    // `bot`, as before 0.10.0, in history.
    let bot = (text("agent").or_else(|| text("bot")))
        .or_else(|| add.get("start")?.get("name")?.as_str())
        .unwrap_or(by)
        .to_owned();
    let when = match ["every", "in", "at", "cron"]
        .iter()
        .find_map(|k| Some((k, text(k)?)))
    {
        Some((kind, value)) => format!("{kind} {value}"),
        None if text("file").is_some() => "file".into(),
        None if text("commit").is_some() => "commit".into(),
        None => crate::trigger::ON_DEMAND.into(),
    };
    Some(Booking {
        name: text("name").unwrap_or(&bot).to_owned(),
        bot,
        when,
    })
}

/// How a schedule fires, as the chat log tells it: `every 30m`, `in 2h`,
/// `on a file change`; never the path or the command.
fn said_when(when: &str) -> String {
    let (kind, value) = when.split_once(' ').unwrap_or((when, ""));
    match kind {
        "every" | "in" | "at" => format!("{kind} {value}"),
        "cron" => "on a cron".into(),
        "file" => "on a file change".into(),
        "commit" => "on each commit".into(),
        _ => "to run by hand".into(),
    }
}

/// Whether a schedule has a time to come or a watch kept: not a one-off
/// whose time went, nor one only run by hand.
fn keeps_time(upcoming: &crate::trigger::Upcoming) -> bool {
    upcoming.next.is_some()
        || ["file ", "commit "]
            .iter()
            .any(|kind| upcoming.when.starts_with(kind))
}

/// How long until `secs` from now, as the legend's next up says it.
fn until(secs: i64) -> String {
    match secs.max(0) {
        s if s < 60 => "now".into(),
        s if s < 90 * 60 => format!("in {}m", s.div_euclid(60).max(1)),
        s if s < 36 * 3600 => format!("in {}h", (s + 1800).div_euclid(3600)),
        s => format!("in {}d", (s + 43_200).div_euclid(86_400)),
    }
}

/// A pair of agents as `pairs` keys it: either way round, one key.
fn pair(a: usize, b: usize) -> (usize, usize) {
    (a.min(b), a.max(b))
}

/// What an event of a replay's connection did onto its tape.
enum Onto {
    On,
    /// The connection fell behind: the replay reads on from its cursor.
    Fell,
    /// The sky or the daemon has gone.
    Gone,
}

/// An event of a replay's connection onto its tape, `bytes` as it came.
async fn taped(client: &Client, event: Value, bytes: usize, send: &Feeder) -> Onto {
    let sent = match event["event"].as_str() {
        // A pause's notices tell of now, not of the past a replay plays,
        // and are no events to seek through: a replay leaves the cord out.
        Some("pruned" | "paused" | "resumed") => return Onto::On,
        // As live: a new model is read again, for `m`.
        Some("configured") => match configured(client, &event).await {
            Some(model) => send.send(model).is_ok(),
            None => return Onto::On,
        },
        Some("lagged" | "follow_lagged") => return Onto::Fell,
        // What the sky reads of a tool's arguments is a commons post; the
        // rest stays with the daemon, not in the tape. An unwritten event
        // is dated as it comes.
        _ => send.event(Feed::Tape(slim(event)), bytes).await,
    };
    match sent {
        true => Onto::On,
        false => Onto::Gone,
    }
}

/// A replay's connection: every agent here now, then every event written
/// since `from` (Unix ms), the past as one tape, then what follows live.
/// One that falls behind reads on from the last event it put on the tape,
/// on a new connection.
async fn tape(socket: PathBuf, from: i64, send: Feeder) {
    let mut cursor: Option<i64> = None;
    let mut resumed = None;
    loop {
        let (client, mut events) = match Client::connect(&socket).await {
            Ok(connected) => connected,
            Err(error) => {
                let _ = send.send(Feed::Down(error.to_string()));
                return;
            }
        };
        if cursor.is_none() {
            match prior(&client, from, 0).await {
                Ok(prior) => {
                    if send.send(Feed::Prior(prior)).is_err() {
                        return;
                    }
                }
                Err(error) => {
                    let _ = send.send(Feed::Down(error));
                    return;
                }
            }
        }
        if cursor.is_none() && !told(rolled(&client, &send).await, &send) {
            return;
        }
        let asked = match cursor {
            Some(after) => json!({"bot": "*", "after": after, "kinds": LIVE}),
            None => json!({"bot": "*", "since_ms": from, "kinds": LIVE}),
        };
        if let Err(error) = client.request("follow", asked).await {
            let _ = send.send(Feed::Down(error.to_string()));
            return;
        }
        let mut fell = false;
        'events: while let Some((event, bytes)) = events.recv_sized().await {
            if event["event"] != "follow_live" {
                let at = event["cursor"].as_i64();
                match taped(&client, event, bytes, &send).await {
                    Onto::On => cursor = cursor.max(at),
                    Onto::Fell => {
                        fell = true;
                        break;
                    }
                    Onto::Gone => return,
                }
                continue;
            }
            // Who is here may have changed while the past was read, and a
            // removal then is in neither the tape nor what follows: the cast
            // is read again, as `follow` reads the roll again. What came
            // while it was read goes on the tape before the replay starts,
            // so an agent made then, listed already, waits for its making.
            match told_again(rolled(&client, &send).await, &send) {
                Some(true) => {}
                Some(false) => return,
                None => {
                    fell = true;
                    break;
                }
            }
            while let Ok((event, bytes)) = events.try_recv_sized() {
                let at = event["cursor"].as_i64();
                match taped(&client, event, bytes, &send).await {
                    Onto::On => cursor = cursor.max(at),
                    Onto::Fell => {
                        fell = true;
                        break 'events;
                    }
                    Onto::Gone => return,
                }
            }
            if send.send(Feed::Ready).is_err() {
                return;
            }
        }
        if !fell {
            let _ = send.send(Feed::Down("the daemon closed the connection".into()));
            return;
        }
        // Nothing new since the last time it fell behind: it cannot keep up.
        if cursor.is_none() || resumed == cursor {
            let _ = send.send(Feed::Down("fell behind the daemon".into()));
            return;
        }
        resumed = cursor;
    }
}

/// Walk the retained sends before `from` (Unix ms), newest first, down to
/// the event `after`. Once the web is full, no older message can add a pair
/// or replace the latest send of one already seen.
async fn prior(client: &Client, from: i64, after: i64) -> Result<Prior, String> {
    let mut prior = Prior::default();
    let mut before = None::<i64>;
    loop {
        let mut page = client
            .request(
                "message_pairs",
                json!({"before_ms": from, "before": before, "limit": PRIOR}),
            )
            .await
            .map_err(|e| e.to_string())?;
        let Some(Value::Array(events)) = page.get_mut("events") else {
            return Err("missing message pairs".into());
        };
        for event in events.drain(..) {
            let (Some(to), Some(by), Some(at)) = (
                event["bot"].as_str(),
                event["data"]["from"]["bot"].as_str(),
                event["cursor"].as_u64(),
            ) else {
                return Err("invalid message pair".into());
            };
            if at as i64 <= after {
                return Ok(prior);
            }
            if let std::collections::hash_map::Entry::Vacant(pair) =
                prior.pairs.entry((to.into(), by.into()))
            {
                pair.insert(at);
                prior.told.insert(at, event);
                prior.next = prior.next.max(at + 1);
                if prior.pairs.len() == PRIOR {
                    return Ok(prior);
                }
            }
        }
        before = page["next_before"].as_i64().filter(|&at| at > after);
        if before.is_none() {
            return Ok(prior);
        }
    }
}

/// Whether the view was told who is here; the daemon not saying is told
/// it as [`Feed::Down`].
fn told(told: Result<bool, agent_client::Error>, send: &Feeder) -> bool {
    told.unwrap_or_else(|error| {
        let _ = send.send(Feed::Down(error.to_string()));
        false
    })
}

/// [`told`] once a follow is live: a connection let go for falling behind
/// (none) reads on from its cursor, as the follow does.
fn told_again(again: Result<bool, agent_client::Error>, send: &Feeder) -> Option<bool> {
    match again {
        Err(error) if error.code == "daemon_disconnected" => None,
        again => Some(told(again, send)),
    }
}

/// Every agent the daemon keeps, as one roll: whether the view took it.
async fn rolled(client: &Client, send: &Feeder) -> Result<bool, agent_client::Error> {
    let bots = listed(client, json!({})).await?;
    Ok(send.send(Feed::Roll(bots)).is_ok())
}

/// Every agent open, or whose turn runs or ended at `since` (Unix ms) or
/// after: any other the daemon keeps is done, and was by then. The open
/// are read first: one that opens and ends a turn between the two is found
/// by its turn.
async fn opened(client: &Client, send: &Feeder, since: i64) -> Result<bool, agent_client::Error> {
    let mut bots = listed(client, json!({"open": true})).await?;
    let mut at: HashMap<String, usize> = (bots.iter().enumerate())
        .filter_map(|(at, bot)| Some((bot["name"].as_str()?.to_owned(), at)))
        .collect();
    for bot in listed(client, json!({"turn_since_ms": since})).await? {
        let name = bot["name"].as_str().unwrap_or_default().to_owned();
        match at.entry(name) {
            // Read later, it is newer.
            std::collections::hash_map::Entry::Occupied(at) => bots[*at.get()] = bot,
            std::collections::hash_map::Entry::Vacant(at) => {
                at.insert(bots.len());
                bots.push(bot);
            }
        }
    }
    Ok(send.send(Feed::Open(bots)).is_ok())
}

/// Every agent `filter` names, page after page.
async fn listed(client: &Client, mut filter: Value) -> Result<Vec<Value>, agent_client::Error> {
    let mut bots = Vec::new();
    filter["limit"] = json!(256);
    loop {
        let mut page = client.request("bots", filter.clone()).await?;
        if let Some(Value::Array(page)) = page.get_mut("bots") {
            bots.append(page);
        }
        match page["next_after"].take() {
            Value::Null => return Ok(bots),
            next => filter["after"] = next,
        }
    }
}

/// Every agent the daemon keeps, read a page at a time while the sky shows.
struct Finding {
    /// When it began, Unix ms.
    at: i64,
    after: Value,
    agents: Vec<(Named, Option<Named>)>,
}

impl Default for Finding {
    fn default() -> Finding {
        Finding {
            at: wall_ms(),
            after: Value::Null,
            agents: Vec::new(),
        }
    }
}

impl Finding {
    /// The next page, the last leaving no `after`: whether the view took it.
    async fn page(&mut self, client: &Client, send: &Feeder) -> Result<bool, agent_client::Error> {
        let asked = json!({"after": self.after, "limit": 256});
        let mut page = client.request("bots", asked).await?;
        let bots = match page["bots"].take() {
            Value::Array(bots) => bots,
            _ => Vec::new(),
        };
        self.agents.extend(
            (bots.iter())
                .filter(|bot| bot["expire_ms"].is_null())
                .filter_map(|bot| {
                    let by = bot["created_by"].as_str().filter(|by| !by.is_empty());
                    let name = bot["name"].as_str().filter(|name| starred(name))?;
                    Some((
                        (name.to_owned(), bot["bot_id"].as_i64()),
                        by.map(|by| (by.to_owned(), bot["created_by_id"].as_i64())),
                    ))
                }),
        );
        self.after = page["next_after"].take();
        Ok(send.send(Feed::Found(bots)).is_ok())
    }
}

/// A new connection for a follow that fell behind: the pull cord as it
/// hangs now, which no replay brings, is told as the past is, so a pause
/// or a resume missed meanwhile shows without its ringing.
async fn reconnect(
    socket: &std::path::Path,
    send: &Feeder,
) -> Option<(std::sync::Arc<Client>, Events)> {
    let (client, events) = match Client::connect(socket).await {
        Ok(connected) => connected,
        Err(error) => {
            let _ = send.send(Feed::Down(error.to_string()));
            return None;
        }
    };
    let cord = match client.paused() {
        Value::Null => json!({"event": "resumed"}),
        pause => json!({"event": "paused", "pause": pause}),
    };
    send.send(Feed::Past(cord)).ok()?;
    Some((client, events))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn the_sky_says_a_state_as_every_surface_does() {
        for state in [State::NeedsYou, State::Working, State::Failed] {
            let (mark, _, word) = state.mark();
            let said = crate::status::State::of(word);
            assert_eq!((mark, said.group), (said.mark, state.group()));
        }
    }

    /// The layout as it was drawn before it took one pass: each child's
    /// weight walked again for every node above it.
    #[allow(clippy::type_complexity)]
    fn radial_by_walks(
        roots: &[usize],
        children: &[Vec<usize>],
        nodes: usize,
    ) -> (Vec<Option<((f32, f32), f32)>>, Vec<(usize, usize)>) {
        fn weight(at: usize, children: &[Vec<usize>]) -> usize {
            let below: usize = children[at].iter().map(|&kid| weight(kid, children)).sum();
            below.max(1)
        }
        fn height(at: usize, children: &[Vec<usize>], depth: usize) -> usize {
            (children[at].iter())
                .map(|&kid| height(kid, children, depth + 1))
                .fold(depth, usize::max)
        }
        #[allow(clippy::too_many_arguments)]
        fn place(
            at: usize,
            from: f32,
            span: f32,
            depth: usize,
            deepest: usize,
            children: &[Vec<usize>],
            places: &mut Vec<Option<((f32, f32), f32)>>,
            order: &mut Vec<(usize, usize)>,
        ) {
            let radius = match (deepest, depth) {
                (0, _) => 0.62,
                (_, 0) => 0.45,
                _ if children[at].is_empty() => 1.0,
                (deepest, depth) => 0.45 + 0.55 * depth as f32 / deepest as f32,
            };
            let angle = from + span / 2.0;
            places[at] = Some(((radius * angle.cos(), radius * angle.sin()), angle));
            order.push((at, depth));
            let weights: Vec<f32> = (children[at].iter())
                .map(|&kid| weight(kid, children) as f32)
                .collect();
            let total: f32 = weights.iter().sum();
            let mut start = from;
            for (kid, w) in children[at].iter().zip(weights) {
                let part = span * w / total;
                place(
                    *kid,
                    start,
                    part,
                    depth + 1,
                    deepest,
                    children,
                    places,
                    order,
                );
                start += part;
            }
        }
        let (mut places, mut order) = (vec![None; nodes], Vec::new());
        let deepest = roots
            .iter()
            .map(|&r| height(r, children, 0))
            .max()
            .unwrap_or(0);
        let weights: Vec<f32> = (roots.iter())
            .map(|&root| (weight(root, children) as f32).sqrt())
            .collect();
        let total: f32 = weights.iter().sum::<f32>().max(1.0);
        let mut from = -PI / 2.0;
        for (&root, weight) in roots.iter().zip(weights) {
            let span = TAU * weight / total;
            place(
                root,
                from,
                span,
                0,
                deepest,
                children,
                &mut places,
                &mut order,
            );
            from += span;
        }
        let far = (places.iter().flatten())
            .map(|((x, y), _)| x.hypot(*y))
            .fold(0.0f32, f32::max);
        if far > 0.0 {
            let grow = 0.9 / far;
            for ((x, y), _) in places.iter_mut().flatten() {
                (*x, *y) = (*x * grow, *y * grow);
            }
        }
        (places, order)
    }

    /// A forest of `nodes`: roots, then each node made by one before it,
    /// as `shape` picks its maker.
    fn forest(
        nodes: usize,
        shape: impl Fn(usize) -> Option<usize>,
    ) -> (Vec<usize>, Vec<Vec<usize>>) {
        let (mut roots, mut children) = (Vec::new(), vec![Vec::new(); nodes]);
        for at in 0..nodes {
            match shape(at) {
                Some(by) => children[by].push(at),
                None => roots.push(at),
            }
        }
        (roots, children)
    }

    #[test]
    fn the_radial_layout_places_every_shape_as_before_in_one_pass() {
        let mut seed = 7u64;
        let mut random = move || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize
        };
        let picks: Vec<usize> = (0..400).map(|_| random()).collect();
        type Maker = Box<dyn Fn(usize) -> Option<usize>>;
        let shapes: [(&str, Maker); 5] = [
            ("chain", Box::new(|at| at.checked_sub(1))),
            ("star", Box::new(|at| (at > 0).then_some(0))),
            (
                "projects",
                Box::new(|at| (at % 50 != 0).then(|| at - at % 50)),
            ),
            (
                "random",
                Box::new(move |at| (at % 37 != 0).then(|| picks[at] % at)),
            ),
            ("lone", Box::new(|_| None)),
        ];
        for (name, shape) in shapes {
            let (roots, children) = forest(400, shape);
            assert_eq!(
                radial(&roots, &children, 400, &[true; 400]),
                radial_by_walks(&roots, &children, 400),
                "{name}"
            );
        }
    }

    #[test]
    fn a_long_line_of_agents_is_laid_out_in_one_pass() {
        // Walking each node's weight again for every node above it was
        // quadratic here, and its recursion as deep as the line.
        let (roots, children) = forest(200_000, |at| at.checked_sub(1));
        let (places, order) = radial(&roots, &children, 200_000, &vec![true; 200_000]);
        assert_eq!(order.len(), 200_000);
        assert!(places.iter().all(Option::is_some));
        assert_eq!(order.last(), Some(&(199_999, 199_999)));
    }

    fn view() -> (View, Feeder) {
        let (send, feed) = Feeder::new();
        let task = tokio::spawn(async {});
        (View::with(PathBuf::new(), feed, task), send)
    }

    fn text(lines: &[Line]) -> String {
        (lines.iter())
            .map(|line| {
                line.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tokio::test]
    async fn changing_a_pin_invalidates_the_old_label_and_any_late_folder_read() {
        let (mut view, send) = view();
        let name = "shop.lead";
        let changed = |id, keys: Value| {
            Feed::Live(json!({"event":"configured","bot":name,"bot_id":id,"changed":keys}))
        };
        let label = |view: &View| view.agents[view.index[name]].role.special();
        let pinned = json!({"name":name,"bot_id":2,"profile":"superlead"});
        view.seat(&pinned).unwrap();
        send.send(changed(1, json!(["profile"]))).unwrap();
        send.send(changed(2, json!(["instructions"]))).unwrap();
        view.drain();
        assert_eq!(label(&view), Some("superlead"));
        send.send(changed(2, json!(["profile"]))).unwrap();
        view.drain();
        assert_eq!(label(&view), None);

        view.seat(&json!({"name":name,"bot_id":2,"workspace":"/shop"}))
            .unwrap();
        let folder = view.inherited[name].clone();
        view.heard
            .0
            .send(Heard::Roles(vec![(
                name.to_owned(),
                folder,
                project::LeadLabel::Superfan,
            )]))
            .unwrap();
        send.send(changed(2, json!(["instructions", "profile"])))
            .unwrap();
        view.drain();
        assert_eq!(label(&view), None);
        assert!(!view.inherited.contains_key(name));
        assert!(!view.reading_roles);
        view.seat(&pinned).unwrap();
        assert_eq!(label(&view), Some("superlead"));
    }

    #[tokio::test]
    async fn sky_role_reads_follow_the_current_seat_not_an_old_name() {
        let (mut view, _send) = view();
        let home = std::env::temp_dir().join(format!("sonny-sky-roles-{}", std::process::id()));
        std::fs::create_dir_all(home.join(".agents")).unwrap();
        let file = home.join(".agents/project.toml");
        std::fs::write(&file, "name = \"shop\"\nprofile = \"superfan\"\n").unwrap();
        let name = "shop.lead";
        let bot = json!({"name":name,"bot_id":1,"workspace":home});
        view.seat(&bot).unwrap();
        view.read_roles();
        let read = tokio::time::timeout(Duration::from_secs(5), view.heard.1.recv())
            .await
            .unwrap()
            .unwrap();
        view.heard.0.send(read).unwrap();
        view.drain();
        let label = |view: &View| view.agents[view.index[name]].role.special();
        assert_eq!(label(&view), Some("superfan"));
        std::fs::write(&file, "name = \"shop\"\nprofile = \"superlead\"\n").unwrap();
        view.event(
            &json!({"event":"configured","bot":name,"changed":["instructions"]}),
            Instant::now(),
            true,
        );
        view.read_roles();
        assert_eq!(label(&view), None);
        let stale = tokio::time::timeout(Duration::from_secs(5), view.heard.1.recv())
            .await
            .unwrap()
            .unwrap();
        // A new listing seats a different lead with its own pinned role
        // before the previous snapshot lands.
        view.seat(&json!({"name":name,"bot_id":2,"workspace":home,"profile":"lead"}))
            .unwrap();
        view.heard.0.send(stale).unwrap();
        view.drain();
        assert_eq!(label(&view), None);
        assert!(!view.reading_roles);
        view.seat(&json!({"name":"studio.lead","profile":"superlead"}))
            .unwrap();
        view.ready = true;
        assert!(text(&view.card(30, 12)).contains("studio lead  superlead"));
        assert!(text(&view.card(19, 12)).contains("studio lead"));
        std::fs::remove_dir_all(home).unwrap();
    }

    fn cord_sky() -> (View, Feeder) {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead", "running_turn": 3}),
            json!({"name": "shop.pricing", "created_by": "shop.lead", "running_turn": 4}),
            json!({"name": "shop.search", "created_by": "shop.lead"}),
        ]))
        .unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        (view, send)
    }

    #[tokio::test]
    async fn sonny_sky_drops_the_cord_on_whoever_pulled_it_and_hangs_it_there() {
        let (mut view, send) = cord_sky();
        let pause = json!({"reason": "the deploy is about to touch prod", "by": "shop.pricing",
            "at_ms": wall_ms() - 90_000});
        send.send(Feed::Live(
            json!({"event": "paused", "pause": pause, "durable": false}),
        ))
        .unwrap();
        view.drain();
        // Who pulled it, and why, in the log in the cord's colour.
        let note = view.ticker.back().unwrap();
        assert_eq!(
            note.text,
            "■ pricing pulled the cord: the deploy is about to touch prod"
        );
        assert_eq!(note.hue, Some(NEEDS));
        assert_eq!(note.about, vec!["shop.pricing".to_owned()]);
        // The footer says by whom and how long; why is whole above the
        // composer, not here.
        let footer = text(&[view.footer(120)]);
        assert!(footer.contains("■ paused by pricing, 1m"), "{footer}");
        assert!(!footer.contains("the deploy"), "{footer}");
        // The cord drops on its puller, in its colour, and the stop rings
        // out from there; the puller's name is drawn in it too.
        let sky = Sky::new(60, 30);
        let pricing = view.agent("shop.pricing").unwrap();
        let at = Instant::now() + CORD_DROP + CORD_TUG + Duration::from_millis(400);
        let frame = view.cord_frame(&sky, at).unwrap();
        assert_eq!(frame.puller, Some(End::Agent(pricing)));
        assert_eq!(frame.rope.unwrap().to, view.agents[pricing].at);
        assert!(!frame.rings.is_empty());
        let card = view.card(100, 40);
        let yellow = (card.iter().flat_map(|line| &line.spans))
            .any(|span| span.content.contains("pricing") && span.style.fg == Some(NEEDS));
        assert!(yellow, "{}", text(&card));
        // Once rung out, it hangs, the whole sky still and no rings.
        let later = Instant::now() + Duration::from_secs(10);
        let frame = view.cord_frame(&sky, later).unwrap();
        assert!(frame.rings.is_empty());
        assert_eq!(frame.rope.unwrap().ink, Ink::Color(NEEDS, false));
        let search = view.agents[view.agent("shop.search").unwrap()].at;
        assert!(View::stilled(Some(&frame), &sky, search));
    }

    #[tokio::test]
    async fn sonny_sky_keeps_a_star_for_whoever_pulled_or_resumed_a_crowded_sky() {
        let (mut view, send) = view();
        let mut bots = vec![json!({"name": "shop.lead"})];
        for n in 0..40 {
            bots.push(json!({"name": format!("shop.a{n}"), "created_by": "shop.lead"}));
        }
        send.send(Feed::Roll(bots)).unwrap();
        send.send(Feed::Ready).unwrap();
        let pause = json!({"reason": "look", "by": "shop.a17", "at_ms": wall_ms()});
        send.send(Feed::Live(json!({"event": "paused", "pause": pause})))
            .unwrap();
        send.send(Feed::Live(
            json!({"event": "resumed", "pause": pause, "by": "shop.a29"}),
        ))
        .unwrap();
        view.drain();
        let ends = view.cord_ends();
        let (a17, a29) = (view.agent("shop.a17"), view.agent("shop.a29"));
        assert_eq!(ends, [a17, a29]);
        // Idle, both would fold into the cloud; the cord keeps them stars.
        let shown = view.shown(Instant::now(), 8, &ends);
        assert!(shown[a17.unwrap()] && shown[a29.unwrap()]);
        assert!(shown.iter().filter(|&&star| star).count() <= 10);
    }

    #[tokio::test]
    async fn sonny_sky_shows_the_person_pulling_the_cord_and_one_already_hanging() {
        let (mut view, send) = cord_sky();
        // A pause the sky opened on hangs from the person, with no drop
        // and nothing said: it happened before.
        send.send(Feed::Past(json!({"event": "paused",
            "pause": {"reason": "lunch", "by": null, "at_ms": wall_ms()}})))
            .unwrap();
        view.drain();
        assert!(view.ticker.is_empty());
        let sky = Sky::new(60, 30);
        let frame = view.cord_frame(&sky, Instant::now()).unwrap();
        assert_eq!(frame.puller, Some(End::Person));
        assert!(frame.rings.is_empty());
        assert!(text(&[view.footer(120)]).contains("paused by you"));
        // "you", in the cord's colour.
        let card = view.card(100, 40);
        let you = (card.iter().flat_map(|line| &line.spans))
            .any(|span| span.content.contains("you") && span.style.fg == Some(NEEDS));
        assert!(you, "{}", text(&card));
        // Pulled live by the person: said so.
        send.send(Feed::Live(json!({"event": "paused",
            "pause": {"reason": "", "by": null, "at_ms": wall_ms()}})))
            .unwrap();
        view.drain();
        assert_eq!(view.ticker.back().unwrap().text, "■ you pulled the cord");
    }

    #[tokio::test]
    async fn sonny_sky_draws_the_cord_up_and_wakes_the_sky_from_whoever_resumed() {
        let (mut view, send) = cord_sky();
        let pause = json!({"reason": "look", "by": "shop.pricing", "at_ms": wall_ms() - 252_000});
        send.send(Feed::Live(json!({"event": "paused", "pause": pause})))
            .unwrap();
        view.drain();
        send.send(Feed::Live(
            json!({"event": "resumed", "pause": pause, "by": "shop.lead"}),
        ))
        .unwrap();
        view.drain();
        assert_eq!(
            view.ticker.back().unwrap().text,
            "▶ shop lead resumed, after 4m"
        );
        // The footer lets go of it at once; the start rings out from the
        // one who resumed, waking the sky as it goes.
        assert!(!text(&[view.footer(120)]).contains("paused"));
        let sky = Sky::new(60, 30);
        let lead = view.agent("shop.lead").unwrap();
        let frame = view
            .cord_frame(&sky, Instant::now() + Duration::from_millis(400))
            .unwrap();
        assert_eq!(frame.resumer, Some(End::Agent(lead)));
        assert_eq!(frame.puller, None);
        assert!(!frame.rings.is_empty());
        let (from, front, inside) = frame.front.unwrap();
        assert_eq!((from, inside), (view.agents[lead].at, false));
        assert!(!View::stilled(Some(&frame), &sky, view.agents[lead].at));
        assert!(front < sky.reach(from));
        // Once rung out, the cord is gone.
        view.sweep_cord(Instant::now() + Duration::from_secs(5));
        assert!(view.cord.is_none());
        // A resume by the person, of a pause the sky never saw, still
        // rings out, from the middle.
        send.send(Feed::Live(
            json!({"event": "resumed", "pause": null, "by": null}),
        ))
        .unwrap();
        view.drain();
        assert_eq!(view.ticker.back().unwrap().text, "▶ you resumed");
        let frame = view.cord_frame(&sky, Instant::now()).unwrap();
        assert_eq!(frame.resumer, Some(End::Person));
    }

    #[tokio::test]
    async fn sky_labels_special_leads_only_and_keeps_their_identity() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": "efficiency.lead", "bot_id": 1, "profile": "superfan"}),
            json!({"name": "shop.lead", "profile": "custom"}),
            json!({"name": "shop.worker", "created_by": "shop.lead", "profile": "superfan"}),
            json!({"name": "fake.lead", "created_by": "shop.lead", "profile": "superlead"}),
            json!({"name": "copy.lead", "profile": "superfan", "expire_ms": 99}),
        ]))
        .unwrap();
        send.send(Feed::Ready).unwrap();
        send.send(Feed::Live(json!({"event":"created","bot":"shop.lead.ops",
            "data":{"bot_id":7,"profile":"superlead"}})))
            .unwrap();
        view.drain();
        // The list: the name as the sky writes it, then the role, muted.
        let list = view.card(44, 18);
        let said = text(&list);
        assert!(said.contains("efficiency lead  superfan"), "{said}");
        assert!(said.contains("shop lead ops  superlead"), "{said}");
        assert!(said.contains("shop lead") && said.contains("worker"));
        assert_eq!(said.matches("super").count(), 2);
        assert!(!said.contains("copy"));
        let line = list
            .iter()
            .find(|line| line.to_string().contains("efficiency lead"))
            .unwrap();
        let role = line
            .spans
            .iter()
            .find(|span| span.content == "  superfan")
            .unwrap();
        assert!(role.style.add_modifier.contains(Modifier::DIM));
        // Too narrow for its role, the row keeps the name alone.
        let narrow = text(&view.card(20, 18));
        assert!(narrow.contains("efficiency lead"), "{narrow}");
        assert!(!narrow.contains("super"), "{narrow}");
        // A 29-column window gives the list 28 cells inside its inset:
        // the mark, the dot, the name and the role.
        assert!(!text(&view.card(28, 18)).contains("superfan"));
        assert!(text(&view.card(29, 18)).contains("efficiency lead  superfan"));
        // The stars: the name alone, no role beside it.
        let map = view.card(120, 38);
        let at = view.index["efficiency.lead"];
        let hit = view
            .hits
            .iter()
            .find(|hit| hit.agent == Some(at) && hit.to - hit.from == "efficiency lead".len())
            .unwrap();
        assert!(map[hit.row].to_string().contains("efficiency lead"));
        assert!(!text(&map).contains("super"));
        assert!(view.click(hit.row, hit.to - 1));
        assert_eq!(view.centred(), Some(at));
        assert_eq!(view.short(at), "efficiency lead");
        assert_eq!(view.agents[at].name, "efficiency.lead");
    }

    #[tokio::test]
    async fn sonny_sky_draws_its_title_the_sky_and_the_counts() {
        use ratatui::widgets::Widget;
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead", "running_turn": 3}),
        ]))
        .unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        let area = ratatui::layout::Rect::new(0, 0, 60, 30);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        (&mut view).render(area, &mut buf);
        let row = |y: u16| -> String {
            (0..area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        };
        assert!(row(0).starts_with(" sky") && row(0).ends_with("esc close"));
        assert!((2..29).any(|y| row(y).contains("shop lead")));
        assert_eq!(
            row(29),
            " 1 agent · ● 1 working · 0 messages in the last minute"
        );
        // Esc and Ctrl+C leave it; q and other keys do not.
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let key = |code, mods| quits(&KeyEvent::new(code, mods));
        assert!(!key(KeyCode::Char('q'), KeyModifiers::NONE));
        assert!(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(!key(KeyCode::Char('c'), KeyModifiers::NONE));
    }

    #[tokio::test]
    async fn sonny_sky_writes_a_frame_only_when_it_changed() {
        use ratatui::backend::TestBackend;
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead"}),
            json!({"name": "shop.cart", "created_by": "shop.lead"}),
        ]))
        .unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        let mut screen = TestBackend::new(80, 30);
        let mut shown = Shown::default();
        // The first frame is written; the same sky again is not, however
        // often it is drawn.
        assert_eq!(shown.draw(&mut screen, &mut view), Ok(true));
        for _ in 0..3 {
            view.drain();
            assert_eq!(shown.draw(&mut screen, &mut view), Ok(false));
        }
        // What the terminal shows is the sky drawn whole.
        let whole = |view: &mut View, width, height| {
            use ratatui::widgets::Widget;
            let area = ratatui::layout::Rect::new(0, 0, width, height);
            let mut buf = ratatui::buffer::Buffer::empty(area);
            view.render(area, &mut buf);
            crate::look::Look::now().finish(&mut buf);
            buf
        };
        screen.assert_buffer(&whole(&mut view, 80, 30));
        // A key that changes what shows and a window of another size are
        // each written once, and leave the terminal showing the sky as
        // drawn whole; an event that lands is written too.
        assert!(view.press(ratatui::crossterm::event::KeyCode::Char('z')));
        assert_eq!(shown.draw(&mut screen, &mut view), Ok(true));
        assert_eq!(shown.draw(&mut screen, &mut view), Ok(false));
        screen.assert_buffer(&whole(&mut view, 80, 30));
        screen.resize(100, 24);
        assert_eq!(shown.draw(&mut screen, &mut view), Ok(true));
        assert_eq!(shown.draw(&mut screen, &mut view), Ok(false));
        screen.assert_buffer(&whole(&mut view, 100, 24));
        assert!(view.press(ratatui::crossterm::event::KeyCode::Char('z')));
        let event = json!({"cursor": 1, "event": "deleted", "bot": "shop.cart", "data": {}});
        send.send(Feed::Live(event)).unwrap();
        view.drain();
        assert_eq!(shown.draw(&mut screen, &mut view), Ok(true));
    }

    #[tokio::test]
    async fn a_full_small_pane_keeps_the_newest_log_line_in_its_rows() {
        let (mut view, send) = view();
        let bots: Vec<Value> = (0..31)
            .map(|n| json!({"name": format!("a{n:02}")}))
            .collect();
        send.send(Feed::Roll(bots)).unwrap();
        send.send(Feed::Ready).unwrap();
        for n in 0..5 {
            let event = json!({"cursor": n + 1, "event": "accepted", "bot": format!("a{n:02}"),
                "turn": 1, "data": {}});
            send.send(Feed::Live(event)).unwrap();
        }
        view.drain();
        let card = text(&view.card(50, 20));
        let lines: Vec<&str> = card.lines().collect();
        assert!(lines.len() <= 20, "{card}");
        assert!(
            lines.last().unwrap().trim_end().ends_with("you → a04"),
            "{card}"
        );
    }

    #[tokio::test]
    async fn a_lead_sits_inside_the_agents_it_made() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead"}),
            json!({"name": "shop.login", "created_by": "shop.lead"}),
            json!({"name": "shop.cart", "created_by": "shop.lead"}),
            json!({"name": "lone"}),
        ]))
        .unwrap();
        view.drain();
        view.lay(Instant::now());
        let radius = |name: &str| {
            let at = view.agents[view.index[name]].at;
            at.0.hypot(at.1)
        };
        assert!(radius("shop.lead") < radius("shop.login"));
        assert!(view.agents[view.index["shop.lead"]].root);
        assert!(view.agents[view.index["lone"]].root);
        assert!(!view.agents[view.index["shop.cart"]].root);
    }

    #[test]
    fn a_commons_call_names_its_thread_even_cut_short() {
        let thread = |text: &str| super::thread(&json!(text));
        assert_eq!(
            thread(r#"{"reply":{"thread":"t1","text":"x"}}"#).as_deref(),
            Some("t1")
        );
        assert_eq!(
            thread(r#"{"post":{"name":"n1","title":"x"}}"#).as_deref(),
            Some("n1")
        );
        assert_eq!(
            thread(r#"{"reply":{"thread":"t2","text":"a long te"#).as_deref(),
            Some("t2")
        );
        assert_eq!(thread(r#"{"read":"x"}"#), None);
    }

    #[tokio::test]
    async fn messages_landing_heat_an_agent_and_it_cools() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![json!({"name": "a"})])).unwrap();
        view.drain();
        let now = Instant::now();
        let land = |view: &mut View, at: Instant| {
            view.sparks.push(Spark {
                from: End::Person,
                to: End::Agent(0),
                born: at - FLIGHT,
                color: None,
            });
            view.land(at);
        };
        land(&mut view, now);
        let one = view.agents[0].warmth(now);
        land(&mut view, now);
        land(&mut view, now);
        // Three at once: hotter than one, so the flash is bigger.
        assert!((one - 1.0).abs() < 0.01);
        assert!(view.agents[0].warmth(now) > 2.9);
        let later = now + Duration::from_secs_f32(HALF_LIFE);
        assert!((view.agents[0].warmth(later) - 1.5).abs() < 0.05);
    }

    #[tokio::test]
    async fn a_new_project_takes_the_next_place_and_the_rest_stay() {
        let (mut view, send) = view();
        let roll = |names: &[(&str, i64)]| {
            let bots = names
                .iter()
                .map(|(name, id)| json!({"name": name, "bot_id": id}))
                .collect();
            Feed::Roll(bots)
        };
        send.send(roll(&[("zoo.lead", 1), ("apps.lead", 2)]))
            .unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        view.card(120, 40);
        let angle = |view: &View, name: &str| view.agents[view.index[name]].angle;
        // Started first, so first round from the top, though named later.
        assert!(angle(&view, "zoo.lead") < angle(&view, "apps.lead"));
        let (zoo, apps) = (angle(&view, "zoo.lead"), angle(&view, "apps.lead"));
        send.send(roll(&[("zoo.lead", 1), ("apps.lead", 2), ("mid.lead", 3)]))
            .unwrap();
        view.drain();
        view.card(120, 40);
        // The newcomer goes last; the others keep their order.
        assert!(angle(&view, "apps.lead") < angle(&view, "mid.lead"));
        assert!(angle(&view, "zoo.lead") <= zoo && angle(&view, "apps.lead") <= apps);
    }

    #[tokio::test]
    async fn the_model_key_names_models_and_a_provider_where_two_serve_one() {
        use ratatui::crossterm::event::KeyCode;
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": "a.lead", "model": "bedrock/us.anthropic.claude-opus-5-5-v1:0"}),
            json!({"name": "b.lead", "model": "bedrock/global.anthropic.claude-opus-5-5-v1:0"}),
            json!({"name": "c.lead", "model": "anthropic/claude-opus-5-5"}),
            json!({"name": "d.lead", "model": "chatgpt/gpt-6.1-sol"}),
        ]))
        .unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        view.card(160, 40);
        assert!(view.press(KeyCode::Char('m')));
        // Two Bedrock regions' ids of one model share a colour.
        assert_eq!(view.hues().len(), 3);
        let footer = view.footer(160).to_string();
        assert!(
            footer.contains("⠛ Opus 5.5 · bedrock")
                && footer.contains("⠛ Opus 5.5 · anthropic")
                && footer.contains("⠛ GPT 6.1 Sol")
                && !footer.contains("chatgpt"),
            "{footer}"
        );
    }

    #[tokio::test]
    async fn a_centred_agent_sits_in_the_middle_with_rings_by_hops() {
        use ratatui::crossterm::event::KeyCode;
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead", "model": "m1"}),
            json!({"name": "shop.login", "created_by": "shop.lead", "model": "m2"}),
            json!({"name": "shop.cart", "created_by": "shop.login", "model": "m2"}),
            json!({"name": "notes.lead", "model": "m1"}),
        ]))
        .unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        view.card(120, 40);
        // Asked for by its project, the lead goes to the middle.
        view.centre_on(Some("shop".into()));
        view.card(120, 40);
        view.moved = None;
        view.glide(Instant::now());
        let radius = |view: &View, name: &str| {
            let at = view.agents[view.index[name]].at;
            at.0.hypot(at.1)
        };
        assert!(radius(&view, "shop.lead") < 0.001);
        // Its maker (the person) and what it made one ring out; two hops,
        // the next ring.
        let you = view.person.at.0.hypot(view.person.at.1);
        assert!((you - radius(&view, "shop.login")).abs() < 0.01);
        assert!(radius(&view, "shop.cart") > radius(&view, "shop.login") + 0.1);
        assert!(radius(&view, "notes.lead") > you + 0.1);
        assert!(view.footer(120).to_string().contains("around shop lead"));
        // Esc lets go of the centre, then has nothing left to let go of.
        assert!(view.press(KeyCode::Esc));
        assert!(view.centred().is_none());
        assert!(!view.press(KeyCode::Esc));
        // An arrow picks a star; `c` centers on it. Enter is no key of
        // the sky's: the window goes to the picked star's agent.
        view.card(120, 40);
        assert!(view.press(KeyCode::Right));
        let picked = view.pick.clone().expect("a star picked");
        assert!(!view.press(KeyCode::Enter));
        assert_eq!(view.picked(), Some(picked.as_str()));
        assert!(view.press(KeyCode::Char('c')));
        assert_eq!(view.centre.as_deref(), Some(picked.as_str()));
        assert!(view.pick.is_none());
        // `m` colours each agent by its model where it stands, the
        // footer saying which colour is which.
        view.centre_on(None);
        view.card(120, 40);
        let goal = view.agents[view.index["shop.login"]].goal;
        assert!(view.press(KeyCode::Char('m')));
        assert!(view.models);
        let hues = view.hues();
        assert_eq!(hues.len(), 2);
        let footer = view.footer(120).to_string();
        assert!(
            footer.contains("⠛ m1") && footer.contains("⠛ m2"),
            "{footer}"
        );
        view.card(120, 40);
        assert_eq!(view.agents[view.index["shop.login"]].goal, goal);
        assert!(view.press(KeyCode::Char('m')));
        assert!(!view.models);
    }

    #[tokio::test]
    async fn a_replay_plays_the_past_in_its_time_and_steps_back_to_its_start() {
        use ratatui::crossterm::event::KeyCode;
        let (mut view, send) = view();
        let from = wall_ms() - 3_600_000;
        view.replay = Some(Replay::new(from, &view.socket));
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead", "running_turn": 4}),
            json!({"name": "shop.login", "created_by": "shop.lead"}),
            json!({"name": "shop.cart", "created_by": "shop.lead"}),
        ]))
        .unwrap();
        let said = |cursor: i64, ms: i64, to: &str| {
            json!({"cursor": cursor, "event": "accepted", "bot": to, "turn": cursor,
                "written_ms": from + ms, "data": {"from": {"bot": "shop.lead", "turn": 1}}})
        };
        send.send(Feed::Tape(said(1, 1_000, "shop.login"))).unwrap();
        // Made during the replay: not there until it is.
        send.send(Feed::Tape(
            json!({"cursor": 2, "event": "created", "bot": "shop.cart",
            "written_ms": from + 60_000, "data": {"bot_id": 3, "created_by": "shop.lead"}}),
        ))
        .unwrap();
        send.send(Feed::Tape(said(3, 90_000, "shop.cart"))).unwrap();
        // Before it's all in, only the footer says so.
        view.drain();
        assert!(view.agents.is_empty());
        assert!(text(&[view.footer(80)]).contains("reading from"));
        send.send(Feed::Ready).unwrap();
        view.drain();
        // Who was here, all idle, and nothing yet said.
        assert!(view.agent("shop.lead").is_some() && view.agent("shop.cart").is_none());
        assert_eq!(view.agents[view.index["shop.lead"]].running, None);
        assert!(view.ticker.is_empty());
        // Eight times as fast: a second and a half plays twelve.
        let replay = view.replay.as_mut().unwrap();
        replay.tick -= Duration::from_millis(1500);
        view.drain();
        let logged: Vec<_> = view
            .ticker
            .iter()
            .map(|t| (t.text.clone(), t.written))
            .collect();
        assert_eq!(
            logged,
            [("shop lead → login".to_owned(), Some(from + 1_000))]
        );
        // The hour's weights go by when it was said, not sped up: eleven
        // seconds before the replay's now, not a second and a half.
        let ago = view.said[0].0.elapsed().as_secs_f32();
        assert!((10.0..12.5).contains(&ago), "{ago}");
        assert!(view.agent("shop.cart").is_none());
        // A step on, in the list a small pane shows too: a minute and
        // twenty seconds at 8×, the cart made and messaged, its time in
        // the log.
        view.listing = true;
        assert!(view.press(KeyCode::Right));
        view.listing = false;
        assert!(view.agent("shop.cart").is_some());
        assert_eq!(view.ticker.len(), 2);
        let log = text(&view.ticked(Instant::now(), 40, 12, true).0);
        assert!(log.contains(&clock(from + 90_000)), "{log}");
        // Paused, nothing moves; slower and faster halve and double.
        assert!(view.press(KeyCode::Char(' ')));
        let at = view.replay.as_ref().unwrap().at;
        view.replay.as_mut().unwrap().tick -= Duration::from_secs(5);
        view.drain();
        assert_eq!(view.replay.as_ref().unwrap().at, at);
        assert!(text(&[view.footer(80)]).contains("‖ 8×"));
        view.press(KeyCode::Char(']'));
        view.press(KeyCode::Char('['));
        view.press(KeyCode::Char('['));
        assert_eq!(view.replay.as_ref().unwrap().speed, 4.0);
        // Back past the start: from the start again, who came later gone.
        for _ in 0..8 {
            view.press(KeyCode::Left);
        }
        assert_eq!(view.replay.as_ref().unwrap().at, from as f64);
        assert!(view.agent("shop.cart").is_none());
        assert!(view.ticker.is_empty());
        // Esc watches live again.
        assert!(view.press(KeyCode::Esc));
        assert!(!view.replaying());
    }

    #[tokio::test]
    async fn reverse_pages_keep_the_latest_send_then_the_tape_can_advance() {
        let send = |cursor, bot| {
            json!({"cursor":cursor, "bot":bot, "event":"steered",
            "data":{"from":{"bot":"lead"}, "message":cursor}})
        };
        let client = crate::tests::daemon_answering(move |q| match q["before"].as_i64() {
            None => json!({"events":[send(6,"a")],"next_before":6}),
            Some(6) => json!({"events":[],"next_before":4}),
            Some(4) => json!({"events":[send(3,"b"),send(2,"a")],"next_before":null}),
            _ => unreachable!(),
        })
        .await;
        let mut prior = prior(&client, 100, 0).await.unwrap();
        let messages = |p: &Prior| {
            p.told
                .values()
                .map(|e| e["data"]["message"].as_i64().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(messages(&prior), [3, 6]);
        prior.keep(&send(8, "b"));
        assert_eq!(messages(&prior), [6, 8]);
    }

    #[tokio::test]
    async fn a_replay_draws_who_had_talked_before_it_and_the_haiku_up_then() {
        let (mut view, send) = view();
        let from = wall_ms() - 2 * 3_600_000;
        view.replay = Some(Replay::new(from, &view.socket));
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead"}),
            json!({"name": "shop.login", "created_by": "shop.lead"}),
            json!({"name": "shop.cart", "created_by": "shop.lead"}),
        ]))
        .unwrap();
        let said = |ago: i64, to: &str| {
            json!({"event": "accepted", "bot": to, "turn": 1, "written_ms": from - ago,
                "data": {"from": {"bot": "shop.lead", "turn": 1}, "prompt": "go"}})
        };
        let mut prior = Prior::default();
        prior.keep(&said(3 * 3_600_000, "shop.cart"));
        prior.keep(&said(2 * 3_600_000, "shop.login"));
        // The person's own prompt draws no pair; the cart's later word is
        // its pair's one message, and within the hour before, it weighs.
        prior.keep(
            &json!({"event": "accepted", "bot": "shop.login", "written_ms": from,
            "data": {}}),
        );
        prior.keep(&said(600_000, "shop.cart"));
        assert_eq!(prior.told.len(), 2);
        assert!(prior.told.values().all(|e| e["data"]["prompt"].is_null()));
        send.send(Feed::Prior(prior)).unwrap();
        // Haikus as the past file keeps them.
        let lines = |first: &str| vec![first.to_owned(), "b".into(), "c".into()];
        let poem = |by: &str, at: i64, first: &str| haiku::Poem {
            by: by.into(),
            lines: lines(first),
            at_ms: at,
            since_ms: at - 300_000,
        };
        let socket = view.socket.display().to_string();
        for poem in [
            poem("shop.cart", from - 2 * 3_600_000, "old"),
            poem("shop.lead", from + 1_800_000, "dawn"),
        ] {
            view.store.remember(&socket, &poem, None).unwrap();
        }
        send.send(Feed::Ready).unwrap();
        view.drain();
        // The web of who had talked is there from the first frame, as live.
        let (lead, login, cart) = (
            view.index["shop.lead"],
            view.index["shop.login"],
            view.index["shop.cart"],
        );
        assert_eq!(view.talks, [(lead, login), (lead, cart)]);
        assert_eq!(view.pairs, HashMap::from([(pair(lead, cart), 1)]));
        assert!(view.ticker.is_empty());
        // The haiku up at the replay's time shows, as it did then; none
        // before it was written, nor an hour after. Read off the drawing
        // thread, and heard back.
        while view.reading {
            tokio::time::sleep(Duration::from_millis(5)).await;
            view.drain();
        }
        // Its span's, and the hour before it: not the one written before.
        assert_eq!(view.replay.as_ref().unwrap().poems.len(), 1);
        assert!(view.verse.is_none());
        view.seek(from as f64 + 1_860_000.0, Instant::now());
        view.drain();
        let verse = view.verse.as_mut().expect("the haiku up then");
        assert_eq!(
            (verse.by.as_str(), &verse.lines),
            ("shop.lead", &lines("dawn"))
        );
        let shown = text(&view.haiku(Instant::now()));
        assert!(shown.contains("busiest for 5m"), "{shown}");
        view.seek(from as f64 + 5_500_000.0, Instant::now());
        view.drain();
        assert!(view.verse.is_none() && view.fading.is_some());
        // Back to before it: it shows again when its time comes.
        view.seek(from as f64 + 1_900_000.0, Instant::now());
        view.drain();
        assert_eq!(view.verse.as_ref().unwrap().lines, lines("dawn"));
        // It streams in on the replay's clock: just begun as the replay
        // reaches it, held still while paused, signed seconds of the
        // replay's time on, however fast it plays.
        view.seek(from as f64 + 1_800_001.0, Instant::now());
        view.drain();
        let begun = text(&view.haiku(Instant::now()));
        assert!(
            begun.contains("dawn") && !begun.contains("busiest"),
            "{begun}"
        );
        view.replay.as_mut().unwrap().playing = false;
        tokio::time::sleep(Duration::from_millis(50)).await;
        view.drain();
        assert_eq!(text(&view.haiku(Instant::now())), begun);
        view.seek(from as f64 + 1_815_000.0, Instant::now());
        view.drain();
        assert!(text(&view.haiku(Instant::now())).contains("busiest for 5m"));
        // One another sky writes while the replay plays is read as it goes,
        // and shows when the replay reaches it.
        let late = poem("shop.cart", from + 5_700_000, "late");
        view.store.remember(&socket, &late, None).unwrap();
        view.weighed = None;
        view.drain();
        while view.reading {
            tokio::time::sleep(Duration::from_millis(5)).await;
            view.drain();
        }
        view.seek(from as f64 + 5_800_000.0, Instant::now());
        view.drain();
        assert_eq!(view.verse.as_ref().unwrap().lines, lines("late"));
    }

    #[test]
    fn a_replay_keeps_a_message_for_each_pair_before_it_and_no_more_than_its_bound() {
        let mut prior = Prior::default();
        for n in 0..PRIOR + 5 {
            prior.keep(&json!({"event": "steered", "bot": format!("a{n}"),
                "written_ms": n, "data": {"from": {"bot": "lead"}}}));
        }
        assert_eq!((prior.told.len(), prior.pairs.len()), (PRIOR, PRIOR));
        assert_eq!(prior.told.values().next().unwrap()["bot"], "a5");
        // What goes off the tape's start joins it.
        let mut replay = Replay::new(0, std::path::Path::new("/tmp/agent.sock"));
        replay.keep(json!({"event": "accepted", "bot": "b", "written_ms": 0,
            "data": {"from": {"bot": "lead"}}}));
        for at in 1..=TAPE as i64 {
            replay.keep(json!({"event": "queued", "written_ms": at}));
        }
        assert_eq!(replay.prior.told.len(), 1);
    }

    #[tokio::test]
    async fn a_schedule_made_sparks_to_its_tick_and_the_legend_says_what_is_next() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead"}),
            json!({"name": "shop.login", "created_by": "shop.lead"}),
        ]))
        .unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        view.heard.0.send(Heard::Schedules(Vec::new())).unwrap();
        let live = |kind: &str, data: Value| {
            Feed::Live(json!({"event": kind, "bot": "shop.lead", "turn": 1, "data": data}))
        };
        let add = |call: &str, add: Value| {
            let arguments = json!({"add": add}).to_string();
            live(
                "tool_started",
                json!({"name": "automations", "call_id": call, "arguments": arguments}),
            )
        };
        send.send(add(
            "c1",
            json!({"agent": "shop.login", "every": "30m", "name": "login-ci", "message": "check CI"}),
        ))
        .unwrap();
        // One the tool refuses is told of not at all.
        send.send(add("c2", json!({"in": "5m", "message": "x"})))
            .unwrap();
        view.drain();
        assert!(view.ticker.is_empty());
        send.send(live(
            "tool_completed",
            json!({"call_id": "c2", "failed": true}),
        ))
        .unwrap();
        // A call id is unique only within its turn: another agent's call
        // of the same id, or this agent's in another turn, is not this one.
        send.send(Feed::Live(
            json!({"event": "tool_completed", "bot": "shop.login",
            "turn": 1, "data": {"call_id": "c1"}}),
        ))
        .unwrap();
        send.send(Feed::Live(
            json!({"event": "tool_completed", "bot": "shop.lead",
            "turn": 2, "data": {"call_id": "c1"}}),
        ))
        .unwrap();
        view.drain();
        assert!(view.ticker.is_empty());
        send.send(live("tool_completed", json!({"call_id": "c1"})))
            .unwrap();
        view.drain();
        let logged: Vec<&str> = view.ticker.iter().map(|n| n.text.as_str()).collect();
        assert_eq!(logged, ["login every 30m, by shop lead"]);
        let (lead, login) = (view.index["shop.lead"], view.index["shop.login"]);
        let spark = view.sparks.last().unwrap();
        assert_eq!((spark.from, spark.to), (End::Agent(lead), End::Tick(login)));
        // A spark of its own, not a message.
        assert!(view.recent.is_empty());
        // Read from the triggers: the one the call made is not told again;
        // ones made from a shell are, for whom and how, not who made them.
        let wall = wall_ms() / 1000;
        let upcoming =
            |name: &str, bot: &str, when: &str, next: Option<i64>| crate::trigger::Upcoming {
                name: name.into(),
                generation: "g1".into(),
                bot: bot.into(),
                when: when.into(),
                next,
                then: next.map(|next| next + 1800),
            };
        let found = vec![
            upcoming("login-ci", "shop.login", "every 30m", Some(wall + 750)),
            upcoming(
                "nightly",
                "shop.lead",
                "cron 0 3 * * *",
                Some(wall + 30_000),
            ),
            upcoming("docs", "shop.login", "file /home/a/docs", None),
            upcoming("gone", "shop.lead", "in 2h", None),
        ];
        view.heard.0.send(Heard::Schedules(found)).unwrap();
        view.drain();
        let logged: Vec<&str> = view.ticker.iter().map(|n| n.text.as_str()).collect();
        assert_eq!(
            logged,
            [
                "login every 30m, by shop lead",
                "shop lead on a cron, new",
                "login on a file change, new",
                "shop lead in 2h, new",
            ]
        );
        // What comes next, soonest first; a one-off whose time went, not.
        let key = text(&view.key(Instant::now(), 60));
        assert!(key.contains("a schedule, lit as it nears"), "{key}");
        assert!(key.contains("next up       login in 12m"), "{key}");
        assert!(key.contains("shop lead in 8h"), "{key}");
        assert!(key.contains("login on change"), "{key}");
        assert!(!key.contains("in 2h"), "{key}");
        // A pane 24 rows tall keeps what is next up; the legend gives way.
        let short = view.key(Instant::now(), 24);
        assert_eq!(short.len(), 24);
        let short = text(&short);
        assert!(short.contains("next up       login in 12m"), "{short}");
        assert!(short.starts_with("legend"), "{short}");
        // Under a narrow sky, the legend's last row says it too.
        let under = text(&view.legend_under(100));
        assert!(
            under.contains("a schedule, lit as it nears   next up login in 12m"),
            "{under}"
        );
        assert!(view.legend_under(100).len() <= LEGEND);
    }

    #[tokio::test]
    async fn a_tick_the_canvas_edge_would_cut_points_inward() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead"}),
            json!({"name": "shop.login", "created_by": "shop.lead"}),
        ]))
        .unwrap();
        view.drain();
        let sky = Sky::new(80, 24);
        let login = view.index["shop.login"];
        // At the bottom of the rim: outward is off the canvas.
        view.agents[login].at = (0.0, 1.0);
        for past in [0.05, 0.07, 0.09] {
            let (x, y) = view.tick_on(&sky, login, past);
            assert!(sky.holds((x, y)), "{past}");
            assert!(x.abs() < 1e-3 && y < 1.0, "{y}");
        }
        // Well inside: outward, as on a clock's face.
        view.agents[login].at = (0.3, 0.0);
        assert!(view.tick_on(&sky, login, 0.05).0 > 0.3);
    }

    #[test]
    fn a_schedule_s_call_keeps_whom_and_how_often_on_the_tape_not_its_message() {
        let arguments = json!({"add": {"agent": "b", "every": "1h", "message": "secret",
            "if": "test -f x", "start": {"name": "n", "model": "m"}}})
        .to_string();
        let call = json!({"event": "tool_started", "bot": "a", "written_ms": 1,
            "data": {"name": "automations", "arguments": arguments}});
        let kept = slim(call)["data"]["arguments"].as_str().unwrap().to_owned();
        let kept: Value = serde_json::from_str(&kept).unwrap();
        assert_eq!(
            kept,
            json!({"add": {"agent": "b", "every": "1h", "start": {"name": "n"}}})
        );
        let booked = booking(&json!(kept.to_string()), "a").unwrap();
        assert_eq!(
            (
                booked.bot.as_str(),
                booked.when.as_str(),
                booked.name.as_str()
            ),
            ("b", "every 1h", "b")
        );
        // `bot`, as a call before 0.10.0 named it, in history.
        let old = booking(&json!(r#"{"add":{"bot":"b","every":"1h"}}"#), "a").unwrap();
        assert_eq!(old.bot, "b");
        // For itself when it names no other; cut short, nothing.
        let own = booking(&json!(r#"{"add":{"file":"/x","message":"m"}}"#), "a").unwrap();
        assert_eq!((own.bot.as_str(), own.when.as_str()), ("a", "file"));
        assert!(booking(&json!(r#"{"add":{"every":"1h","mess"#), "a").is_none());
        assert_eq!(said_when("commit /repo"), "on each commit");
        assert_eq!(
            (until(30), until(750), until(30_000), until(200_000)),
            (
                "now".into(),
                "in 12m".into(),
                "in 8h".into(),
                "in 2d".into()
            )
        );
    }

    #[test]
    fn a_replay_s_tape_keeps_tool_arguments_only_for_a_commons_post_and_dates_the_unwritten() {
        let call = |name: &str| json!({"event": "tool_started", "bot": "a", "data": {"name": name, "arguments": "{}"}});
        assert!(slim(call("shell"))["data"]["arguments"].is_null());
        assert_eq!(slim(call("commons"))["data"]["arguments"], "{}");
        assert_eq!(slim(call("shell"))["data"]["name"], "shell");
        // A deletion comes unwritten: it is dated as it comes, and what is
        // written keeps its date.
        let before = wall_ms();
        let gone = slim(json!({"event": "deleted", "bot": "a"}))["written_ms"].as_i64();
        assert!(gone.is_some_and(|at| at >= before));
        let said = json!({"event": "queued", "bot": "a", "written_ms": 5});
        assert_eq!(slim(said)["written_ms"], 5);
    }

    #[test]
    fn a_replay_s_tape_lets_its_oldest_tenth_go_past_its_bound() {
        let mut replay = Replay::new(0, std::path::Path::new("/tmp/agent.sock"));
        for at in 0..TAPE as i64 {
            replay.keep(json!({"event": "queued", "written_ms": at}));
        }
        replay.played = TAPE;
        replay.keep(json!({"event": "queued", "written_ms": TAPE}));
        assert_eq!(replay.tape.len(), TAPE + 1 - TAPE / 10);
        assert_eq!(replay.played, TAPE - TAPE / 10);
        assert_eq!(replay.from, (TAPE / 10) as i64);
        assert!(!replay.cut);
        // Loading the past, nothing played: twice the bound is kept to it,
        // the newest of it, and the replay starts where that does.
        let mut replay = Replay::new(0, std::path::Path::new("/tmp/agent.sock"));
        for at in 0..2 * TAPE as i64 {
            replay.keep(json!({"event": "queued", "written_ms": at}));
        }
        assert!(replay.tape.len() <= TAPE);
        assert_eq!(replay.played, 0);
        assert!(replay.cut);
        assert!(replay.at >= replay.from as f64);
        assert_eq!(
            replay.tape.last().unwrap().event()["written_ms"],
            2 * TAPE as i64 - 1
        );
        // Paused with a fifth played, twice the bound more stays bound too.
        let mut replay = Replay::new(0, std::path::Path::new("/tmp/agent.sock"));
        for at in 0..TAPE as i64 {
            replay.keep(json!({"event": "queued", "written_ms": at}));
        }
        replay.played = TAPE / 5;
        for at in TAPE as i64..3 * TAPE as i64 {
            replay.keep(json!({"event": "queued", "written_ms": at}));
        }
        assert!(replay.tape.len() <= TAPE);
        // Who was made, or removed, in what went is in the cast now.
        let mut replay = Replay::new(0, std::path::Path::new("/tmp/agent.sock"));
        replay.cast = vec![json!({"name": "old"})];
        replay.keep(json!({"event": "created", "bot": "new", "data": {"bot_id": 9}}));
        replay.keep(json!({"event": "deleted", "bot": "old"}));
        for at in 0..TAPE as i64 {
            replay.keep(json!({"event": "queued", "written_ms": at}));
        }
        replay.played = TAPE;
        replay.keep(json!({"event": "queued", "written_ms": TAPE}));
        let cast: Vec<_> = replay
            .cast
            .iter()
            .map(|bot| (bot["name"].clone(), bot["bot_id"].clone()))
            .collect();
        assert_eq!(cast, [(json!("new"), json!(9))]);
    }

    #[tokio::test]
    async fn the_hour_s_pair_counts_follow_what_was_said() {
        let (mut view, _send) = view();
        let now = Instant::now();
        let long_ago = now - HOUR - Duration::from_secs(1);
        view.hear(long_ago, 0, 1);
        view.hear(now, 1, 0);
        view.hear(now, 2, 1);
        assert_eq!(view.pairs, HashMap::from([((0, 1), 2), ((1, 2), 1)]));
        // The hour lets the oldest go: its pair counts one less.
        view.land(now);
        assert_eq!(view.pairs, HashMap::from([((0, 1), 1), ((1, 2), 1)]));
        let counted = |view: &View| {
            let mut pairs = HashMap::new();
            for &(_, a, b) in &view.said {
                *pairs.entry(pair(a, b)).or_default() += 1;
            }
            pairs
        };
        assert_eq!(view.pairs, counted(&view));
    }

    #[tokio::test]
    async fn who_the_tape_let_go_of_stays_in_the_cast_past_the_last_listing() {
        let (mut view, send) = view();
        let mut replay = Replay::new(0, std::path::Path::new("/tmp/agent.sock"));
        // Made at the tape's start, deleted after it: the listing of now
        // no longer names it.
        replay.keep(json!({"event": "created", "bot": "shop.x", "data": {"bot_id": 4}}));
        for at in 0..TAPE as i64 {
            replay.keep(json!({"event": "queued", "bot": "shop.y", "written_ms": at}));
        }
        replay.keep(json!({"event": "deleted", "bot": "shop.x", "written_ms": TAPE}));
        assert!(replay.folded.iter().any(|bot| bot["name"] == "shop.x"));
        view.replay = Some(replay);
        send.send(Feed::Roll(vec![json!({"name": "shop.y", "bot_id": 5})]))
            .unwrap();
        view.drain();
        let cast: Vec<_> = (view.replay.as_ref().unwrap().cast.iter())
            .map(|bot| bot["name"].clone())
            .collect();
        assert_eq!(cast, [json!("shop.y"), json!("shop.x")]);
    }

    #[tokio::test]
    async fn who_the_tape_let_go_of_stays_though_its_name_is_used_again() {
        let (mut view, send) = view();
        let mut replay = Replay::new(0, std::path::Path::new("/tmp/agent.sock"));
        // Made at the tape's start; deleted, and its name used again, after.
        replay.keep(json!({"event": "created", "bot": "shop.x", "data": {"bot_id": 4}}));
        for at in 0..TAPE as i64 {
            replay.keep(json!({"event": "queued", "bot": "shop.y", "written_ms": at}));
        }
        replay.keep(json!({"event": "deleted", "bot": "shop.x", "written_ms": TAPE}));
        replay.keep(
            json!({"event": "created", "bot": "shop.x", "written_ms": TAPE + 1,
            "data": {"bot_id": 9}}),
        );
        view.replay = Some(replay);
        send.send(Feed::Roll(vec![json!({"name": "shop.x", "bot_id": 9})]))
            .unwrap();
        view.drain();
        let cast: Vec<_> = (view.replay.as_ref().unwrap().cast.iter())
            .map(|bot| bot["bot_id"].clone())
            .collect();
        assert_eq!(cast, [json!(9), json!(4)]);
    }

    #[test]
    fn a_replay_seats_an_agent_with_its_new_model_after_a_step_back() {
        let mut replay = Replay::new(0, std::path::Path::new("/tmp/agent.sock"));
        replay.cast = vec![json!({"name": "a", "model": "m1"})];
        replay.keep(json!({"event": "created", "bot": "b", "data": {"model": "m1"}}));
        replay.remodel(&HashMap::from([("a", "m2"), ("b", "m3")]));
        assert_eq!(replay.cast[0]["model"], "m2");
        assert_eq!(replay.tape[0].event()["data"]["model"], "m3");
    }

    #[tokio::test]
    async fn a_replay_keeps_who_had_a_name_before_it_was_used_again() {
        let (mut view, send) = view();
        let from = wall_ms() - 3_600_000;
        view.replay = Some(Replay::new(from, &view.socket));
        send.send(Feed::Roll(vec![json!({"name": "shop.a", "bot_id": 1})]))
            .unwrap();
        send.send(Feed::Tape(json!({"event": "deleted", "bot": "shop.a",
            "written_ms": from + 60_000})))
            .unwrap();
        send.send(Feed::Tape(json!({"event": "created", "bot": "shop.a",
            "written_ms": from + 90_000, "data": {"bot_id": 2}})))
            .unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        // At the start, the first one, not waiting on the second's making.
        assert_eq!(view.agents[view.index["shop.a"]].id, Some(1));
    }

    #[tokio::test]
    async fn a_replay_takes_the_listing_s_model_for_an_agent_it_saw_made() {
        let (mut view, send) = view();
        view.replay = Some(Replay::new(0, &view.socket));
        send.send(Feed::Tape(
            json!({"event": "created", "bot": "b", "written_ms": 1, "data": {"model": "m1"}}),
        ))
        .unwrap();
        send.send(Feed::Roll(vec![json!({"name": "b", "model": "m2"})]))
            .unwrap();
        view.drain();
        let replay = view.replay.as_ref().unwrap();
        assert_eq!(replay.tape[0].event()["data"]["model"], "m2");
    }

    #[tokio::test]
    async fn an_older_spark_landing_after_a_newer_send_keeps_the_newer_glow() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![json!({"name": "a"}), json!({"name": "b"})]))
            .unwrap();
        view.drain();
        let (a, b) = (view.index["a"], view.index["b"]);
        let now = Instant::now();
        // A jump plays a message to `a` a moment back, then `a` sending now.
        view.sparks.push(Spark {
            from: End::Agent(b),
            to: End::Agent(a),
            born: now - FLIGHT - Duration::from_millis(200),
            color: Some(Color::Blue),
        });
        view.send(End::Agent(a), End::Agent(b), now);
        let heat = view.agents[a].heat;
        view.land(now);
        let agent = &view.agents[a];
        assert_eq!((agent.lit, agent.heated), (Some(now), Some(now)));
        assert!(agent.heat > heat);
    }

    #[test]
    fn a_replay_starts_some_time_ago_or_at_a_time_of_day() {
        let now = wall_ms();
        assert_eq!(replay_from("2h", now), Some(now - 7_200_000));
        assert_eq!(replay_from("30m", now), Some(now - 1_800_000));
        assert_eq!(replay_from("1d", now), Some(now - 86_400_000));
        let at = replay_from("02:10", now).unwrap();
        assert!(at <= now && now - at < 86_400_000 + 3_600_000);
        assert_eq!(clock(at), "02:10");
        for wrong in ["2", "2x", "25:00", "1:61", "", "h"] {
            assert_eq!(replay_from(wrong, now), None, "{wrong}");
        }
    }

    #[tokio::test]
    async fn a_click_on_a_star_or_a_name_centres_on_it_and_on_you_lets_go() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead"}),
            json!({"name": "shop.login", "created_by": "shop.lead"}),
            json!({"name": "shop.cart", "created_by": "shop.login"}),
        ]))
        .unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        let from = json!({"bot": "shop.cart", "turn": 1});
        send.send(Feed::Live(
            json!({"cursor": 1, "event": "accepted", "bot": "shop.login", "turn": 2, "data": {"from": from}}),
        ))
        .unwrap();
        view.drain();
        // What a hit's cells hold, as the card drew them.
        let under = |lines: &[Line], hit: &Hit| -> String {
            let row: String = lines[hit.row]
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect();
            row.chars().skip(hit.from).take(hit.to - hit.from).collect()
        };
        for (cols, rows) in [(120, 40), (70, 40)] {
            view.centre_on(None);
            let lines = view.card(cols, rows);
            let hits = view.hits.clone();
            // Each name a click finds is the name drawn there, in the sky
            // and in the log; a star's cells are its dots.
            let words: Vec<(String, Option<String>)> = (hits.iter())
                .map(|hit| {
                    (
                        under(&lines, hit),
                        hit.agent.map(|at| view.agents[at].name.clone()),
                    )
                })
                .filter(|(text, _)| text.chars().any(|c| c.is_alphabetic()))
                .collect();
            assert!(words.contains(&("you".into(), None)), "{cols}: {words:?}");
            for name in ["cart", "login"] {
                let full = Some(format!("shop.{name}"));
                let named = words
                    .iter()
                    .filter(|(text, of)| text == name && *of == full);
                // Its label beside its star, and the log's "cart → login".
                assert_eq!(named.count(), 2, "{cols}: {name} in {words:?}");
            }
            for hit in hits.iter().filter(|hit| under(&lines, hit) == "cart") {
                view.centre_on(None);
                assert!(view.click(hit.row, hit.from));
                assert_eq!(view.centre.as_deref(), Some("shop.cart"));
            }
            let star = hits.iter().find(|hit| {
                hit.agent == Some(view.index["shop.login"]) && under(&lines, hit) != "login"
            });
            let star = star.expect("login's star");
            assert!(view.click(star.row, star.to - 1));
            assert_eq!(view.centre.as_deref(), Some("shop.login"));
            let you = hits.iter().find(|hit| hit.agent.is_none()).unwrap();
            assert!(view.click(you.row, you.from));
            assert_eq!(view.centre, None);
        }
        // Off every star and name, a click does nothing.
        let lines = view.card(120, 40);
        let blank = (0..lines.len()).find(|&row| view.hits.iter().all(|hit| hit.row != row));
        assert!(!view.click(blank.unwrap(), 0));
        // A list's row centres on its agent, the pick let go.
        view.card(40, 12);
        view.pick = Some("shop.lead".into());
        let cart = Some(view.index["shop.cart"]);
        let row = view.hits.iter().find(|hit| hit.agent == cart);
        let row = row.unwrap().row;
        assert!(view.click(row, 3));
        assert_eq!(
            (view.centre.as_deref(), view.pick.as_deref()),
            (Some("shop.cart"), None)
        );
    }

    /// The dots drawn in the cells the last card says `name`'s star takes.
    fn star_dots(view: &View, lines: &[Line], name: &str) -> u32 {
        let at = Some(view.index[name]);
        let rows: Vec<Vec<char>> = (lines.iter())
            .map(|line| line.spans.iter().flat_map(|s| s.content.chars()).collect())
            .collect();
        let cells: HashSet<(usize, usize)> = (view.hits.iter())
            .filter(|hit| hit.agent == at)
            .flat_map(|hit| (hit.from..hit.to).map(move |col| (hit.row, col)))
            .collect();
        (cells.into_iter())
            .filter_map(|(row, col)| rows.get(row)?.get(col).copied())
            .filter(|ch| ('\u{2800}'..='\u{28ff}').contains(ch))
            .map(|ch| (ch as u32 - 0x2800).count_ones())
            .sum()
    }

    /// Leads of their own, so no line runs through a star, each working a
    /// turn started this many minutes ago.
    fn working_for(minutes: &[(&str, i64)]) -> (View, Feeder) {
        let (mut view, send) = view();
        let bots = (minutes.iter())
            .enumerate()
            .map(|(n, (name, ago))| {
                json!({"name": name, "running_turn": n + 1,
                    "started_ms": wall_ms() - ago * 60_000})
            })
            .collect();
        send.send(Feed::Roll(bots)).unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        (view, send)
    }

    #[tokio::test]
    async fn a_working_star_doubles_its_side_once_its_turn_has_run_an_hour() {
        let (mut view, send) = working_for(&[("a.lead", 59), ("b.lead", 61), ("c.lead", 120)]);
        // Waiting on the person, a long turn is no working star.
        send.send(Feed::Live(
            json!({"cursor": 1, "event": "tool_started", "bot": "c.lead",
            "turn": 3, "data": {"name": "ask"}}),
        ))
        .unwrap();
        view.drain();
        let now = Instant::now();
        let lines = view.card_at(now, 80, 30);
        assert_eq!(star_dots(&view, &lines, "a.lead"), 4);
        assert_eq!(star_dots(&view, &lines, "b.lead"), 16);
        assert!(star_dots(&view, &lines, "c.lead") <= 4);
        // The clock moves it, with no event: two minutes on, both are big.
        let lines = view.card_at(now + Duration::from_secs(120), 80, 30);
        assert_eq!(star_dots(&view, &lines, "a.lead"), 16);
        // Its turn ends: a dot at rest again.
        send.send(Feed::Live(
            json!({"cursor": 2, "event": "turn_finished", "bot": "b.lead",
            "turn": 2, "data": {"status": "completed"}}),
        ))
        .unwrap();
        view.drain();
        let lines = view.card_at(now, 80, 30);
        assert_eq!(star_dots(&view, &lines, "b.lead"), 1);
        // A new turn counts from when it was accepted.
        send.send(Feed::Live(
            json!({"cursor": 3, "event": "accepted", "bot": "b.lead",
            "turn": 4, "data": {}}),
        ))
        .unwrap();
        view.drain();
        // Its spark landed long before.
        view.sparks.clear();
        let lines = view.card_at(now + Duration::from_secs(59 * 60), 80, 30);
        assert_eq!(star_dots(&view, &lines, "b.lead"), 4);
        let lines = view.card_at(now + Duration::from_secs(61 * 60), 80, 30);
        assert_eq!(star_dots(&view, &lines, "b.lead"), 16);
    }

    #[tokio::test]
    async fn a_big_star_is_two_whole_cells_no_name_covers_and_a_click_on_either_centres() {
        // A crowd of long turns under one lead, so names jostle for room.
        let (mut view, send) = view();
        let mut bots = vec![json!({"name": "shop.lead"})];
        for n in 0..40 {
            bots.push(
                json!({"name": format!("shop.t{n}"), "created_by": "shop.lead",
                "running_turn": 1, "started_ms": wall_ms() - 2 * 3_600_000}),
            );
        }
        send.send(Feed::Roll(bots)).unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        let lines = view.card(80, 30);
        let rows: Vec<Vec<char>> = (lines.iter())
            .map(|line| line.spans.iter().flat_map(|s| s.content.chars()).collect())
            .collect();
        let mut seen = 0;
        for n in 0..40 {
            let at = Some(view.index[format!("shop.t{n}").as_str()]);
            // Its star's cells: the first of its hits, the star's own.
            let Some(hit) = view.hits.iter().find(|hit| hit.agent == at) else {
                continue;
            };
            let (row, from, to) = (hit.row, hit.from, hit.to);
            assert_eq!(to - from, 2);
            // Every dot of both, so nothing else, a name least of all, is
            // over them.
            assert_eq!(rows[row][from..to], ['⣿', '⣿'], "{}", text(&lines));
            for col in from..to {
                view.pick = Some("shop.lead".into());
                assert!(view.click(row, col));
                assert_eq!(view.centre.as_deref(), Some(format!("shop.t{n}").as_str()));
                view.centre = None;
            }
            seen += 1;
        }
        assert!(seen >= 10, "{seen} of 40 drawn");
    }

    #[tokio::test]
    async fn a_replay_times_a_long_turn_by_the_tape() {
        let (mut view, send) = view();
        let from = wall_ms() - 3 * 3_600_000;
        view.replay = Some(Replay::new(from, &view.socket));
        send.send(Feed::Roll(vec![json!({"name": "shop.lead"})]))
            .unwrap();
        send.send(Feed::Tape(
            json!({"cursor": 1, "event": "accepted", "bot": "shop.lead",
            "turn": 1, "written_ms": from + 1_000, "data": {}}),
        ))
        .unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        let now = Instant::now();
        let long = |view: &View| view.agents[view.index["shop.lead"]].long(view.clock(now));
        view.seek((from + 1_000 + 59 * 60_000) as f64, now);
        assert!(view.agents[view.index["shop.lead"]].running.is_some());
        assert!(!long(&view));
        view.seek((from + 1_000 + 61 * 60_000) as f64, now);
        assert!(long(&view));
        // Back before the hour, small again.
        view.seek((from + 1_000 + 30 * 60_000) as f64, now);
        assert!(!long(&view));
    }

    #[test]
    fn a_big_star_across_a_row_s_edge_is_clicked_in_both_rows_it_paints() {
        let mut sky = Sky::new(40, 5);
        let (_, down) = sky.scale();
        // Its centre a fifth of a dot above the middle row's bottom edge.
        let at = (0.0, 1.8 / down);
        assert_eq!(sky.painted(at, Size::Blob), 2..=3);
        assert_eq!(sky.painted(at, Size::Dot), 2..=2);
        sky.star(at, Ink::Plain, Size::Blob);
        let inked = |row: usize| (0..40).any(|col| sky.dots[row * 40 + col] != 0);
        assert!(inked(2) && inked(3));
    }

    #[test]
    fn a_name_in_the_log_is_found_for_its_own_agent_in_the_order_it_is_named() {
        // Two agents of one short name: each takes its own place.
        let about = ["shop.cart".to_owned(), "other.cart".to_owned()];
        let said = "cart at 9:00, by cart";
        assert_eq!(
            named(said, &about),
            vec![(0, 4, "shop.cart"), (17, 21, "other.cart")]
        );
        // A name inside a longer word is not it; one not written is skipped.
        let about = ["shop.cart".to_owned(), "shop.login".to_owned()];
        assert_eq!(named("carts → cart", &about), vec![(8, 12, "shop.cart")]);
    }

    #[tokio::test]
    async fn a_centred_sky_follows_who_talks_and_a_small_pane_picks_in_its_list() {
        use ratatui::crossterm::event::KeyCode;
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead"}),
            json!({"name": "shop.login", "created_by": "shop.lead"}),
            json!({"name": "shop.cart", "created_by": "shop.login"}),
        ]))
        .unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        view.centre_on(Some("shop.lead".into()));
        view.card(120, 40);
        let radius = |view: &View, name: &str| {
            let at = view.agents[view.index[name]].at;
            at.0.hypot(at.1)
        };
        view.moved = None;
        view.glide(Instant::now());
        assert!(radius(&view, "shop.cart") > radius(&view, "shop.login") + 0.1);
        // Two hops out until it talks to the centre: then one.
        let from = json!({"bot": "shop.cart", "turn": 1});
        send.send(Feed::Live(
            json!({"cursor": 1, "event": "accepted", "bot": "shop.lead", "turn": 2, "data": {"from": from}}),
        ))
        .unwrap();
        view.drain();
        view.card(120, 40);
        view.moved = None;
        view.glide(Instant::now());
        assert!((radius(&view, "shop.cart") - radius(&view, "shop.login")).abs() < 0.01);
        // One made while the sky is open comes with its model.
        send.send(Feed::Live(
            json!({"cursor": 2, "event": "created", "bot": "shop.new",
            "data": {"bot_id": 9, "created_by": "shop.lead", "model": "m3"}}),
        ))
        .unwrap();
        view.drain();
        assert_eq!(view.agents[view.index["shop.new"]].model, "m3");
        // One configured to another model moves to its group.
        send.send(Feed::Model("shop.new".into(), "m4".into()))
            .unwrap();
        view.drain();
        assert_eq!(view.agents[view.index["shop.new"]].model, "m4");
        // Too small for the sky, the arrows walk the list, which keeps
        // the pick in view.
        view.centre_on(None);
        view.card(40, 12);
        assert!(view.press(KeyCode::Down));
        let first = view.pick.clone().expect("a row picked");
        assert!(view.press(KeyCode::Down));
        assert_ne!(view.pick.as_ref(), Some(&first));
        assert!(view.press(KeyCode::Up));
        assert_eq!(view.pick.as_ref(), Some(&first));
        let listed = text(&view.card(40, 12));
        assert!(listed.contains(&short(&first)), "{listed}");
    }

    #[tokio::test]
    async fn a_crowd_folds_to_clouds_and_keeps_who_needs_you() {
        let (mut view, send) = view();
        let mut bots = vec![json!({"name": "shop.lead"}), json!({"name": "notes.lead"})];
        for n in 0..2000 {
            let lead = if n % 4 == 0 {
                "notes.lead"
            } else {
                "shop.lead"
            };
            bots.push(
                json!({"name": format!("{}.t{n}", &lead[..lead.len() - 5]), "created_by": lead}),
            );
        }
        send.send(Feed::Roll(bots)).unwrap();
        send.send(Feed::Ready).unwrap();
        send.send(Feed::Live(
            json!({"cursor": 1, "event": "tool_started", "bot": "shop.t7",
            "turn": 1, "data": {"name": "ask"}}),
        ))
        .unwrap();
        // A drain does half a frame's work, which seating two thousand
        // agents can take on a slow machine: drained until all is in.
        while !view.feed.is_empty() {
            view.drain();
        }
        let (cols, rows) = (150 - LOG_COLS - GAP, 46);
        let sky = text(&view.card(150, 46));
        // Who needs the person is always a star and named; the leads too.
        let room = (cols * (rows - 3) / 24).max(8);
        let shown = view.shown(Instant::now(), room, &[]);
        assert!(shown[view.index["shop.t7"]]);
        assert!(shown.iter().filter(|&&shown| shown).count() <= room + 3);
        assert!(sky.contains("? t7"), "{sky}");
        assert!(
            sky.contains("shop lead") && sky.contains("notes lead"),
            "{sky}"
        );
        // The rest are counted as clouds, the biggest first, never more
        // counts than half the names.
        let counts = sky
            .split_whitespace()
            .filter(|word| word.starts_with('+'))
            .count();
        assert!((1..=rows / 3 / 2).contains(&counts), "{sky}");
        // No two names on rows next to each other overlap.
        let lines: Vec<&str> = sky.lines().collect();
        for pair in lines.windows(2) {
            let words = |line: &str| -> Vec<(usize, usize)> {
                let line: Vec<char> = line.chars().take(cols).collect();
                let mut spans = Vec::new();
                let mut at = 0;
                while at < line.len() {
                    if line[at].is_alphanumeric() {
                        let start = at;
                        while at < line.len()
                            && line[at] != ' '
                            && !('\u{2800}'..='\u{28ff}').contains(&line[at])
                        {
                            at += 1;
                        }
                        spans.push((start, at));
                    }
                    at += 1;
                }
                spans
            };
            for (a, b) in words(pair[0]) {
                for (c, d) in words(pair[1]) {
                    assert!(b <= c || d <= a, "names stacked:\n{}\n{}", pair[0], pair[1]);
                }
            }
        }
    }

    /// The style of the cell `name`'s dot is drawn in on `lines`, a zen
    /// card `cols` by `rows`, whose sky is the whole card.
    fn dot_style(view: &View, lines: &[Line], name: &str, (cols, rows): (usize, usize)) -> Style {
        let (x, y) = Sky::new(cols, rows).spot(view.agents[view.index[name]].at);
        let (row, col) = (y as usize / 4, x as usize / 2);
        let mut from = 0;
        for span in &lines[row].spans {
            let to = from + span.content.chars().count();
            if (from..to).contains(&col) {
                return span.style;
            }
            from = to;
        }
        panic!("{name} is drawn nowhere")
    }

    /// When a turn ended `minutes` ago, as the listing says it.
    fn ended_ago(minutes: i64) -> Value {
        json!({"turn": 1, "status": "completed", "finished_ms": wall_ms() - minutes * 60_000})
    }

    #[tokio::test]
    async fn an_agent_at_rest_dims_with_how_long_since_it_last_did_anything() {
        let rested = [("hour", 10), ("today", 5 * 60), ("long", 3 * 24 * 60)];
        // Seated first, each has a star; after a crowd, each is folded.
        for crowd in [0, 400] {
            let (mut view, send) = view();
            let mut bots = vec![json!({"name": "shop.lead"})];
            for n in 0..crowd {
                bots.push(json!({"name": format!("shop.t{n}"), "created_by": "shop.lead"}));
            }
            for (name, minutes) in rested {
                bots.push(
                    json!({"name": format!("shop.{name}"), "created_by": "shop.lead",
                    "last": ended_ago(minutes)}),
                );
            }
            bots.push(json!({"name": "shop.never", "created_by": "shop.lead"}));
            send.send(Feed::Roll(bots)).unwrap();
            send.send(Feed::Ready).unwrap();
            while !view.feed.is_empty() {
                view.drain();
            }
            view.zen = true;
            let size = (80, 40);
            let lines = view.card(size.0, size.1);
            let shown = view.shown(Instant::now(), size.0 * size.1 / 24, &[]);
            assert_eq!(shown[view.index["shop.hour"]], crowd == 0);
            // This hour plain, today muted, longer or never faint, as a
            // dot in a cloud is.
            let (now, clock) = (Instant::now(), wall_ms());
            let rest = |name: &str| view.agents[view.index[name]].rest(now, clock);
            assert_eq!(rest("shop.hour"), Some(Ink::Plain));
            assert_eq!(rest("shop.today"), Some(Ink::Muted));
            assert_eq!(rest("shop.long"), Some(Ink::Faint));
            assert_eq!(rest("shop.never"), Some(Ink::Faint));
            assert_eq!(
                dot_style(&view, &lines, "shop.hour", size),
                Style::default()
            );
            for name in ["shop.today", "shop.long", "shop.never"] {
                let style = dot_style(&view, &lines, name, size);
                assert!(
                    style.add_modifier.contains(Modifier::DIM),
                    "{name}: {style:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_lead_what_needs_you_and_what_failed_keep_their_look_however_long_ago() {
        let (mut view, send) = view();
        let long = 3 * 24 * 60;
        let mut broke = ended_ago(long);
        (broke["status"], broke["error"]) = (json!("failed"), json!("provider"));
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead", "last": ended_ago(long)}),
            json!({"name": "shop.asks", "created_by": "shop.lead", "last": ended_ago(long)}),
            json!({"name": "shop.broke", "created_by": "shop.lead", "last": broke}),
        ]))
        .unwrap();
        send.send(Feed::Ready).unwrap();
        send.send(Feed::Live(
            json!({"cursor": 1, "event": "tool_started", "bot": "shop.asks",
            "turn": 1, "data": {"name": "ask"}}),
        ))
        .unwrap();
        view.drain();
        view.zen = true;
        let lines = view.card(80, 40);
        let (now, clock) = (Instant::now(), wall_ms());
        for name in ["shop.lead", "shop.asks", "shop.broke"] {
            assert_eq!(
                view.agents[view.index[name]].rest(now, clock),
                None,
                "{name}"
            );
            // Not dimmed: the asker still twinkles for its `ask`.
            let style = dot_style(&view, &lines, name, (80, 40));
            assert!(
                !style.add_modifier.contains(Modifier::DIM),
                "{name}: {style:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_turn_s_end_or_a_making_brightens_an_agent_and_the_clock_dims_it() {
        // Live, its turn's end, or its making, is this hour's.
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead"}),
            json!({"name": "shop.cart", "created_by": "shop.lead", "running_turn": 2,
                "last": ended_ago(3 * 24 * 60)}),
        ]))
        .unwrap();
        send.send(Feed::Ready).unwrap();
        send.send(Feed::Live(
            json!({"cursor": 1, "event": "turn_finished", "bot": "shop.cart", "turn": 2,
            "written_ms": wall_ms(), "data": {"status": "completed"}}),
        ))
        .unwrap();
        send.send(Feed::Live(
            json!({"cursor": 2, "event": "created", "bot": "shop.new", "written_ms": wall_ms(),
            "data": {"bot_id": 3, "created_by": "shop.lead"}}),
        ))
        .unwrap();
        view.drain();
        let (now, clock) = (Instant::now() + Duration::from_secs(60), wall_ms());
        for name in ["shop.cart", "shop.new"] {
            assert_eq!(
                view.agents[view.index[name]].rest(now, clock),
                Some(Ink::Plain)
            );
        }
        // With no event, the clock takes it to muted an hour on and to
        // faint a day on: in a replay, the tape's clock, not now's, and
        // what the listing says came after the tape's start is not known
        // at its start.
        let (mut view, send) = self::view();
        let from = wall_ms() - 2 * DAY_MS;
        view.replay = Some(Replay::new(from, &view.socket));
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead"}),
            json!({"name": "shop.cart", "created_by": "shop.lead", "last": ended_ago(1)}),
        ]))
        .unwrap();
        send.send(Feed::Tape(
            json!({"cursor": 1, "event": "turn_finished", "bot": "shop.cart", "turn": 1,
            "written_ms": from + 60_000, "data": {"status": "completed"}}),
        ))
        .unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        let mut at = |minutes: i64| {
            let now = Instant::now() + Duration::from_secs(60);
            view.seek((from + minutes * 60_000) as f64, now);
            view.agents[view.index["shop.cart"]].rest(now, view.clock(now))
        };
        assert_eq!(at(0), Some(Ink::Faint));
        assert_eq!(at(30), Some(Ink::Plain));
        assert_eq!(at(2 * 60), Some(Ink::Muted));
        assert_eq!(at(25 * 60), Some(Ink::Faint));
        // A step back plays it again.
        assert_eq!(at(30), Some(Ink::Plain));
    }

    /// How many braille dots a card draws.
    fn dots(lines: &[Line]) -> u32 {
        (lines.iter().flat_map(|line| &line.spans))
            .flat_map(|span| span.content.chars())
            .filter(|c| ('\u{2800}'..='\u{28ff}').contains(c))
            .map(|c| (c as u32 - 0x2800).count_ones())
            .sum()
    }

    /// A lead and its agents, `closed` of them done, drained in.
    fn closing_sky(agents: &[(&str, bool)]) -> (View, Feeder) {
        let (mut view, send) = view();
        let mut bots = vec![json!({"name": "shop.lead", "bot_id": 1})];
        for (n, &(name, closed)) in agents.iter().enumerate() {
            bots.push(
                json!({"name": name, "bot_id": n + 2, "created_by": "shop.lead",
                "created_by_id": 1, "closed_ms": closed.then_some(1_000)}),
            );
        }
        send.send(Feed::Roll(bots)).unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        (view, send)
    }

    #[tokio::test]
    async fn a_done_agent_has_no_star_and_no_name_and_the_footer_counts_it() {
        let (mut view, send) = view();
        let mut bots = vec![json!({"name": "shop.lead"})];
        // Six in ten done, one of them failed as it ended.
        for n in 0..2000 {
            bots.push(
                json!({"name": format!("shop.t{n}"), "created_by": "shop.lead",
                "closed_ms": (n % 10 < 6).then_some(1_000),
                "last": {"turn": 1, "status": if n == 0 { "failed" } else { "completed" }}}),
            );
        }
        send.send(Feed::Roll(bots)).unwrap();
        send.send(Feed::Ready).unwrap();
        while !view.feed.is_empty() {
            view.drain();
        }
        let sky = text(&view.card(150, 46));
        let shown = view.shown(Instant::now(), usize::MAX, &[]);
        assert_eq!(shown.iter().filter(|&&shown| shown).count(), 801);
        assert!(!shown[view.index["shop.t0"]] && !shown[view.index["shop.t1"]]);
        // Done wins over failed: no red mark, no failed count.
        assert!(!sky.contains('✗'), "{sky}");
        let footer = text(&[view.footer(200)]);
        assert!(
            footer.starts_with("  801 agents · ✓ 1,200 done"),
            "{footer}"
        );
        assert!(!footer.contains("failed"), "{footer}");
        // Few enough to name every one: no done one is named.
        let (mut view, _send) = closing_sky(&[("shop.cart", true), ("shop.login", false)]);
        let sky = text(&view.card(150, 46));
        assert!(sky.contains("login") && !sky.contains("cart"), "{sky}");
        assert!(text(&[view.footer(200)]).contains("2 agents · ✓ 1 done"));
        // With none done, none is counted.
        let (view, _send) = closing_sky(&[("shop.login", false)]);
        assert!(!text(&[view.footer(200)]).contains("done"));
    }

    #[tokio::test]
    async fn a_closing_star_sets_for_a_second_then_is_gone_and_a_new_turn_brings_it_back() {
        let (mut view, send) = closing_sky(&[("shop.cart", false), ("shop.login", false)]);
        view.card(150, 46);
        let cart = view.index["shop.cart"];
        let place = view.agents[cart].at;
        send.send(Feed::Live(
            json!({"cursor": 1, "event": "closed", "bot": "shop.cart", "data": {}}),
        ))
        .unwrap();
        view.drain();
        // Half a second on: one dot, sunk off its place toward the rim and
        // weaker, no name, already counted out of the agents.
        assert!(view.agents[cart].setting);
        let start = view.settings[0].1;
        let half = start + SET / 2;
        let (sunk, ink) = view.set_at(cart, half).unwrap();
        assert!(
            sunk > 1.0 && ink.rank() < Ink::Plain.rank(),
            "{sunk} {ink:?}"
        );
        assert!(!view.shown(half, usize::MAX, &[])[cart]);
        assert!(!text(&view.card(150, 46)).contains("cart"));
        assert_eq!(view.agents[cart].at, place);
        // After the second it is gone, and the sky lays out again.
        view.settings = vec![(cart, start - SET)];
        view.drain();
        assert!(!view.agents[cart].in_sky() && !view.laid);
        assert!(text(&[view.footer(200)]).contains("2 agents · ✓ 1 done"));
        assert!(view.set_at(cart, Instant::now()).is_none());
        // A new turn of its own seats it again, named as before.
        send.send(Feed::Live(
            json!({"cursor": 2, "event": "accepted", "bot": "shop.cart", "turn": 2, "data": {}}),
        ))
        .unwrap();
        view.drain();
        assert!(view.agents[cart].in_sky());
        assert!(text(&view.card(150, 46)).contains("cart"));
        assert!(!text(&[view.footer(200)]).contains("done"));
        // Closed while its turn runs, its star sets as that turn ends.
        send.send(Feed::Live(
            json!({"cursor": 3, "event": "closed", "bot": "shop.cart", "data": {}}),
        ))
        .unwrap();
        view.drain();
        assert!(!view.agents[cart].setting && view.agents[cart].in_sky());
        send.send(Feed::Live(json!({"cursor": 4, "event": "turn_finished",
            "bot": "shop.cart", "turn": 2, "data": {"status": "completed"}})))
            .unwrap();
        view.drain();
        assert!(view.agents[cart].setting);
        // Done on a fresh listing: gone at once, no setting.
        let login = view.index["shop.login"];
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead", "bot_id": 1}),
            json!({"name": "shop.cart", "bot_id": 2, "created_by": "shop.lead", "closed_ms": 2}),
            json!({"name": "shop.login", "bot_id": 3, "created_by": "shop.lead", "closed_ms": 2}),
        ]))
        .unwrap();
        view.drain();
        assert!(!view.agents[login].in_sky() && !view.agents[login].setting);
    }

    #[tokio::test]
    async fn agents_closing_move_no_arm_and_only_their_own_cloud_closes_up() {
        let (mut view, send) = view();
        let mut bots = Vec::new();
        for (p, project) in ["shop", "notes", "docs"].iter().enumerate() {
            bots.push(json!({"name": format!("{project}.lead"), "bot_id": p * 100 + 1}));
            for n in 0..40 {
                bots.push(
                    json!({"name": format!("{project}.t{n}"), "bot_id": p * 100 + 2 + n,
                    "created_by": format!("{project}.lead")}),
                );
            }
        }
        send.send(Feed::Roll(bots.clone())).unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        view.lay(Instant::now());
        let places = |view: &View| -> Vec<(String, (f32, f32))> {
            (view.agents.iter())
                .filter(|agent| agent.in_sky())
                .map(|agent| (agent.name.clone(), agent.goal.unwrap()))
                .collect()
        };
        let before = places(&view);
        // Every notes agent but its lead done, on a fresh listing.
        for bot in bots
            .iter_mut()
            .filter(|bot| bot["name"].as_str().unwrap().starts_with("notes.t"))
        {
            bot["closed_ms"] = json!(1_000);
        }
        send.send(Feed::Roll(bots)).unwrap();
        view.drain();
        view.lay(Instant::now());
        let after = places(&view);
        // The other projects and every lead stay where they were: no arm's
        // edges moved. The notes arm keeps its width, dark but for its lead.
        let kept: Vec<_> = (before.iter())
            .filter(|(name, _)| !name.starts_with("notes.t"))
            .cloned()
            .collect();
        assert_eq!(after, kept);
        // Half the shop's cloud done: its open leaves spread over the arm
        // the forty had, wider apart.
        let names: Vec<String> = (0..40).map(|n| format!("shop.t{n}")).collect();
        let shop = |closed: bool| -> Vec<(&str, bool)> {
            (names.iter().enumerate())
                .map(|(n, name)| (name.as_str(), closed && n % 2 == 0))
                .collect()
        };
        let (mut open, _send) = closing_sky(&shop(true));
        let (mut all, _send) = closing_sky(&shop(false));
        open.lay(Instant::now());
        all.lay(Instant::now());
        let lead = |view: &View| view.agents[view.index["shop.lead"]].goal;
        assert_eq!(lead(&open), lead(&all));
        let angles = |view: &View| -> Vec<f32> {
            let mut angles: Vec<f32> = (view.agents.iter())
                .filter(|agent| agent.in_sky() && !agent.root)
                .map(|agent| agent.angle)
                .collect();
            angles.sort_by(f32::total_cmp);
            angles
        };
        let (open, all) = (angles(&open), angles(&all));
        assert_eq!(open.len(), 20);
        let span = |angles: &[f32]| angles[angles.len() - 1] - angles[0];
        assert!(span(&open) > 0.9 * span(&all), "{open:?} {all:?}");
    }

    #[tokio::test]
    async fn a_curve_to_a_done_agent_is_not_drawn_and_returns_with_it() {
        let (mut view, send) = closing_sky(&[("shop.cart", false), ("shop.login", false)]);
        let (cart, login) = (view.index["shop.cart"], view.index["shop.login"]);
        view.talks.push_back((cart, login));
        // Drawn while both are open.
        let with = dots(&view.card(150, 46));
        let talks = std::mem::take(&mut view.talks);
        assert!(with > dots(&view.card(150, 46)));
        view.talks = talks;
        // Not while one is done, its pair still kept.
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead", "bot_id": 1}),
            json!({"name": "shop.cart", "bot_id": 2, "created_by": "shop.lead", "closed_ms": 2}),
            json!({"name": "shop.login", "bot_id": 3, "created_by": "shop.lead"}),
        ]))
        .unwrap();
        view.drain();
        let without = dots(&view.card(150, 46));
        let talks = std::mem::take(&mut view.talks);
        assert_eq!(without, dots(&view.card(150, 46)));
        view.talks = talks;
        assert_eq!(view.talks, [(cart, login)]);
        // Back with a turn of its own, so is its curve.
        send.send(Feed::Live(
            json!({"cursor": 1, "event": "accepted", "bot": "shop.cart", "turn": 2, "data": {}}),
        ))
        .unwrap();
        view.drain();
        view.sparks.clear();
        let back = dots(&view.card(150, 46));
        let talks = std::mem::take(&mut view.talks);
        assert!(back > dots(&view.card(150, 46)));
        view.talks = talks;
    }

    #[tokio::test]
    async fn an_open_helper_of_a_done_task_hangs_from_the_nearest_open_agent_above() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead", "bot_id": 1}),
            json!({"name": "shop.task", "bot_id": 2, "created_by": "shop.lead",
                "closed_ms": 1_000}),
            json!({"name": "shop.helper", "bot_id": 3, "created_by": "shop.task"}),
            json!({"name": "notes.lead", "bot_id": 4, "closed_ms": 1_000}),
            json!({"name": "notes.helper", "bot_id": 5, "created_by": "notes.lead"}),
        ]))
        .unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        let at = |name: &str| view.index[name];
        assert_eq!(view.above(at("shop.helper")), Some(at("shop.lead")));
        // With none open above it, it draws no line.
        assert_eq!(view.above(at("notes.helper")), None);
        let sky = text(&view.card(150, 46));
        assert!(sky.contains("helper") && !sky.contains("task"), "{sky}");
        // The list leaves the done ones out the same way.
        let list = text(&view.list(Instant::now(), 50, 20).0);
        assert!(list.contains("helper") && !list.contains("task"), "{list}");
        assert!(!list.contains("notes lead"), "{list}");
        // Asked for by name, a done agent is as a name that is not there.
        view.centre_on(Some("shop.task".into()));
        assert_eq!(view.centred(), None);
    }

    #[tokio::test]
    async fn a_replay_seats_who_was_open_until_the_tape_closes_it_and_again_on_a_step_back() {
        use ratatui::crossterm::event::KeyCode;
        let (mut view, send) = view();
        let from = wall_ms() - 3_600_000;
        view.replay = Some(Replay::new(from, &view.socket));
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead"}),
            json!({"name": "shop.cart", "created_by": "shop.lead", "closed_ms": from + 60_000}),
            json!({"name": "shop.old", "created_by": "shop.lead", "closed_ms": from - 60_000}),
        ]))
        .unwrap();
        send.send(Feed::Tape(
            json!({"cursor": 1, "event": "closed", "bot": "shop.cart",
            "written_ms": from + 60_000, "data": {"closed_ms": from + 60_000}}),
        ))
        .unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        let here = |view: &View, name: &str| view.agents[view.index[name]].in_sky();
        // Open at the tape's start, it is in the sky; done before, never.
        assert!(here(&view, "shop.cart") && !here(&view, "shop.old"));
        // A step past its close: gone, with no setting.
        assert!(view.press(KeyCode::Right));
        assert!(!here(&view, "shop.cart"));
        // A step back past it seats it again.
        for _ in 0..2 {
            view.press(KeyCode::Left);
        }
        assert!(here(&view, "shop.cart") && !here(&view, "shop.old"));
    }

    #[tokio::test]
    async fn a_message_between_agents_sparks_once_and_is_told() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead"}),
            json!({"name": "shop.login", "created_by": "shop.lead"}),
        ]))
        .unwrap();
        send.send(Feed::Ready).unwrap();
        let from = json!({"bot": "shop.lead", "turn": 3});
        for kind in ["queued", "accepted"] {
            send.send(Feed::Live(
                json!({"cursor": 1, "event": kind, "bot": "shop.login", "turn": 2, "data": {"from": from}}),
            ))
            .unwrap();
        }
        send.send(Feed::Live(
            json!({"cursor": 3, "event": "accepted", "bot": "shop.lead", "turn": 4, "data": {}}),
        ))
        .unwrap();
        view.drain();
        assert_eq!(view.sparks.len(), 2);
        assert_eq!(view.sparks[0].from, End::Agent(view.index["shop.lead"]));
        assert_eq!(view.sparks[1].from, End::Person);
        // Only agent to agent is kept for the trails and the counts.
        assert_eq!(view.said.len(), 1);
        let shown = text(&view.card(60, 40));
        assert!(shown.contains("shop lead → login"), "{shown}");
        assert!(shown.contains("you → shop lead"), "{shown}");
        assert_eq!(
            text(&[view.footer(100)]),
            "  2 agents · ● 2 working · 2 messages in the last minute"
        );
    }

    #[tokio::test]
    async fn past_turns_spark_nothing_but_keep_who_talked() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![json!({"name": "a"}), json!({"name": "b"})]))
            .unwrap();
        send.send(Feed::Past(
            json!({"event": "accepted", "bot": "b", "turn": 1, "data": {"from": {"bot": "a"}}}),
        ))
        .unwrap();
        view.drain();
        // The past sparks nothing and counts nothing, but who talked to
        // whom keeps its curve, as in 0.7.0.
        assert!(view.sparks.is_empty());
        assert!(view.said.is_empty());
        assert_eq!(view.talks, [(view.index["a"], view.index["b"])]);
        assert!(view.ticker.is_empty());
        assert!(view.agents.iter().all(|a| a.running.is_none()));
    }

    #[tokio::test]
    async fn the_legend_beside_the_sky_fits_its_column() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![json!({"name": "a"})])).unwrap();
        view.drain();
        for line in view.key(Instant::now(), 40) {
            let width: usize = line.spans.iter().map(|span| span.content.width()).sum();
            assert!(width <= LOG_COLS, "{line}");
        }
    }

    #[tokio::test]
    async fn a_past_turn_of_the_last_hour_weighs_on_its_pair() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": "a"}),
            json!({"name": "b"}),
            json!({"name": "c"}),
        ]))
        .unwrap();
        let minutes = |n: i64| wall_ms() - n * 60_000;
        send.send(Feed::Past(
            json!({"event": "accepted", "bot": "b", "turn": 1,
            "written_ms": minutes(10), "data": {"from": {"bot": "a"}}}),
        ))
        .unwrap();
        send.send(Feed::Past(
            json!({"event": "accepted", "bot": "c", "turn": 1,
            "written_ms": minutes(90), "data": {"from": {"bot": "a"}}}),
        ))
        .unwrap();
        view.drain();
        // Both keep their curve; only the one this hour counts.
        let (a, b, c) = (view.index["a"], view.index["b"], view.index["c"]);
        assert_eq!(view.talks, [(a, b), (a, c)]);
        assert_eq!(
            view.said
                .iter()
                .map(|&(_, by, to)| (by, to))
                .collect::<Vec<_>>(),
            [(a, b)]
        );
        let ago = view.said[0].0.elapsed().as_secs();
        assert!((595..=605).contains(&ago), "{ago}");
        // On a centred sky, a past pair new to the hour lays the rings again.
        view.centre = Some("a".to_owned());
        view.laid = true;
        send.send(Feed::Past(
            json!({"event": "accepted", "bot": "c", "turn": 2,
            "written_ms": minutes(5), "data": {"from": {"bot": "a"}}}),
        ))
        .unwrap();
        view.drain();
        assert!(!view.laid);
    }

    #[tokio::test]
    async fn what_comes_in_comes_from_who_sent_it() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead"}),
            json!({"name": "shop.login", "created_by": "shop.lead"}),
        ]))
        .unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        let lead = view.index["shop.lead"];
        // A margin note closed: the person's.
        assert_eq!(view.sender(&json!({"origin": "margin"}), lead), End::Person);
        // A lookout note names no task: what it quotes is the person's
        // words, so it comes from the edge.
        let lookout = crate::lookout::ORIGIN;
        let quoting = json!({"origin": lookout, "quotes": [{"bot": "shop.login", "message": 3}]});
        assert_eq!(view.sender(&quoting, lead), End::Rim(lead));
        // Follows and other people stay outside.
        assert_eq!(
            view.sender(&json!({"origin": "lookout.github"}), lead),
            End::Rim(lead)
        );
        assert_eq!(view.sender(&json!({"person": "Ana"}), lead), End::Rim(lead));
        // A commons invite names its thread; a reply's note is not one.
        assert_eq!(
            commons_invite("commons.invite.release-notes"),
            Some("release-notes")
        );
        assert_eq!(commons_invite("commons.release-notes.4.woken"), None);
        assert_eq!(commons_invite("lookout-abc"), None);
        // A schedule: in from the edge, its tick flashing.
        send.send(Feed::Live(
            json!({"event": "accepted", "bot": "shop.lead", "turn": 1,
            "data": {"origin": "automation"}}),
        ))
        .unwrap();
        view.drain();
        let froms: Vec<End> = view.sparks.iter().map(|s| s.from).collect();
        assert_eq!(froms, [End::Rim(lead)]);
        assert!(view.agents[lead].fired.is_some());
        let logged: Vec<&str> = view.ticker.iter().map(|n| n.text.as_str()).collect();
        assert_eq!(logged, ["an automation → shop lead"]);
    }

    #[tokio::test]
    async fn a_reviewer_s_no_streaks_red_onto_the_agent_and_a_hand_off_yellow() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": ".reviewer.auto"}),
            json!({"name": "shop.lead"}),
        ]))
        .unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        let lead = view.index["shop.lead"];
        let live = |kind: &str, turn: i64, data: Value| {
            Feed::Live(json!({"event": kind, "bot": "shop.lead", "turn": turn, "data": data}))
        };
        let asked = |turn: i64, call: &str, gates: Value| {
            live(
                "approval_requested",
                turn,
                json!({"calls": [{"call_id": call, "gates": gates}]}),
            )
        };
        send.send(asked(1, "c1", json!(["auto"]))).unwrap();
        send.send(asked(1, "c2", json!(["auto"]))).unwrap();
        send.send(asked(1, "c3", json!(["auto"]))).unwrap();
        send.send(asked(1, "c4", json!(["manual"]))).unwrap();
        send.send(asked(1, "c5", json!(["auto", "manual"])))
            .unwrap();
        view.drain();
        // Asking is not drawn: everyone asks the reviewer all the time.
        assert!(view.sparks.is_empty());
        // Allowed: the call runs, no streak.
        send.send(live(
            "tool_completed",
            1,
            json!({"call_id": "c1", "name": "shell"}),
        ))
        .unwrap();
        // The person's own no is the person's, not the reviewer's, even on
        // a call the reviewer allowed first.
        send.send(live(
            "tool_completed",
            1,
            json!({"call_id": "c4", "name": "edit", "denied": true,
                "approvals": [{"tag": "manual", "allow": false}]}),
        ))
        .unwrap();
        send.send(live(
            "tool_completed",
            1,
            json!({"call_id": "c5", "name": "edit", "denied": true,
                "approvals": [{"tag": "auto", "allow": true}, {"tag": "manual", "allow": false}]}),
        ))
        .unwrap();
        view.drain();
        assert!(view.sparks.is_empty());
        send.send(live(
            "tool_completed",
            1,
            json!({"call_id": "c2", "name": "shell", "denied": true,
                "approvals": [{"tag": "auto", "allow": false}]}),
        ))
        .unwrap();
        // A step of a call, an MCP call inside `exec`, refused.
        send.send(asked(1, "s1", json!(["auto"]))).unwrap();
        send.send(live(
            "step_decided",
            1,
            json!({"call_id": "s1", "name": "github.search", "decision": "deny", "denied": true,
                "approvals": [{"tag": "auto", "allow": false}]}),
        ))
        .unwrap();
        // One asked before the sky opened: its verdicts still name who.
        send.send(live(
            "tool_completed",
            1,
            json!({"call_id": "c6", "name": "web", "denied": true,
                "approvals": [{"tag": "auto", "allow": false}]}),
        ))
        .unwrap();
        send.send(live(
            "approval_asked",
            1,
            json!({"call_id": "c3", "tag": "auto"}),
        ))
        .unwrap();
        view.drain();
        let streaks: Vec<(End, End, Option<Color>)> = view
            .sparks
            .iter()
            .map(|s| (s.from, s.to, s.color))
            .collect();
        assert_eq!(
            streaks,
            [
                (End::Rim(lead), End::Agent(lead), Some(FAILED)),
                (End::Rim(lead), End::Agent(lead), Some(FAILED)),
                (End::Rim(lead), End::Agent(lead), Some(FAILED)),
                (End::Rim(lead), End::Agent(lead), Some(NEEDS)),
            ]
        );
        let logged: Vec<&str> = view.ticker.iter().map(|n| n.text.as_str()).collect();
        assert_eq!(
            logged,
            [
                // The manual call waits on the person from the start.
                "? shop lead waits for you",
                "✗ auto denied shop lead's shell",
                "✗ auto denied shop lead's github.search",
                "✗ auto denied shop lead's web",
                "? shop lead waits for you",
            ]
        );
        assert_eq!(view.ticker[1].hue, Some(FAILED));
        // Not counted as messages.
        assert!(view.recent.is_empty());
    }

    #[test]
    fn a_long_signature_breaks_after_the_name_instead_of_cutting_the_time() {
        assert_eq!(
            signature("shop lead", 5, 34),
            ["— shop lead, busiest for 5m"]
        );
        assert_eq!(
            signature("desktop-permissions", 12, 34),
            ["— desktop-permissions,", "  busiest for 12m"]
        );
        let long = signature(&"n".repeat(60), 12, 34);
        assert_eq!(long[1], "  busiest for 12m");
        assert!(long[0].starts_with("— nnn") && long[0].ends_with("…,"));
        assert!(long.iter().all(|line| line.width() <= 34), "{long:?}");
    }

    #[tokio::test]
    async fn a_throwaway_copy_lends_its_agent_what_it_is_told_and_no_star_of_its_own() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead", "bot_id": 2}),
            json!({"name": "shop.lead.suggest-1", "bot_id": 3, "expire_ms": 60_000}),
        ]))
        .unwrap();
        send.send(Feed::Ready).unwrap();
        send.send(Feed::Live(
            json!({"event": "forked", "bot": "shop.lead.side-1",
            "data": {"bot_id": 4, "created_by": "shop.lead", "expire_ms": 120_000}}),
        ))
        .unwrap();
        view.drain();
        assert!(view.agent("shop.lead.side-1").is_none());
        assert!(view.agent("shop.lead.suggest-1").is_none());
        let lead = view.index["shop.lead"];
        // Its turn's end is the copy's, not its agent's.
        send.send(Feed::Live(
            json!({"event": "turn_finished", "bot": "shop.lead.side-1",
            "turn": 1, "data": {"status": "failed", "error": "x"}}),
        ))
        .unwrap();
        // Sonny's own guess, made by no agent, is not drawn at all.
        send.send(Feed::Live(
            json!({"event": "accepted", "bot": "shop.lead.suggest-1",
            "turn": 1, "data": {}}),
        ))
        .unwrap();
        view.drain();
        assert!(view.sparks.is_empty());
        assert_eq!(view.agents[lead].state(), None);
        send.send(Feed::Live(
            json!({"event": "deleted", "bot": "shop.lead.side-1"}),
        ))
        .unwrap();
        view.drain();
        assert!(view.copies.is_empty());
    }

    #[tokio::test]
    async fn sonny_s_own_bots_are_no_stars_and_draw_nothing() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": ".reviewer.auto", "bot_id": 1}),
            json!({"name": "shop.lead", "bot_id": 2}),
        ]))
        .unwrap();
        send.send(Feed::Ready).unwrap();
        // The reviewer's base made after the sky opened, and a fork of it
        // for one round.
        send.send(Feed::Live(
            json!({"event": "created", "bot": ".reviewer.other",
            "data": {"bot_id": 3}}),
        ))
        .unwrap();
        send.send(Feed::Live(
            json!({"event": "forked", "bot": ".reviewer.auto.1.9.0",
            "data": {"bot_id": 4, "created_by": ".reviewer.auto", "expire_ms": 120_000}}),
        ))
        .unwrap();
        for (kind, data) in [
            ("accepted", json!({"origin": "reviewer"})),
            ("tool_started", json!({"call_id": "c1", "tool": "read"})),
            ("turn_finished", json!({"status": "failed", "error": "x"})),
        ] {
            send.send(Feed::Live(
                json!({"event": kind, "bot": ".reviewer.auto.1.9.0", "turn": 1, "data": data}),
            ))
            .unwrap();
        }
        view.drain();
        let names: Vec<&str> = view.agents.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["shop.lead"]);
        assert!(view.copies.is_empty());
        assert!(view.sparks.is_empty());
        assert_eq!(view.agents[view.index["shop.lead"]].state(), None);
        let drawn = text(&view.ticked(Instant::now(), 40, 12, true).0);
        assert!(!drawn.contains("reviewer"), "{drawn}");
    }

    #[tokio::test]
    async fn the_busiest_agent_s_haiku_streams_in_atop_the_log_and_copies_stay_off_the_sky() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead"}),
            json!({"name": "shop.lead.suggest-1", "expire_ms": 60_000}),
        ]))
        .unwrap();
        send.send(Feed::Ready).unwrap();
        send.send(Feed::Live(
            json!({"event": "forked", "bot": "shop.lead.haiku-1",
            "data": {"bot_id": 7, "source": "shop.lead", "expire_ms": 120_000}}),
        ))
        .unwrap();
        view.drain();
        // Throwaway copies are no members of the sky.
        assert!(view.agent("shop.lead.suggest-1").is_none());
        assert!(view.agent("shop.lead.haiku-1").is_none());
        let lines = [
            "tests fail then pass",
            "the pull request waits for me",
            "morning merges in",
        ];
        let poem = (
            "shop.lead".to_owned(),
            wall_ms(),
            lines.map(str::to_owned).to_vec(),
        );
        view.heard
            .0
            .send(Heard::Poem(poem.0, poem.1, poem.2))
            .unwrap();
        view.drain();
        // Just in: its first word, faint, and nothing signed yet.
        let shown = text(&view.card(150, 40));
        assert!(
            shown.contains("tests") && !shown.contains("fail"),
            "{shown}"
        );
        assert!(!shown.contains("busiest"));
        // A few seconds on, all of it, signed.
        view.verse.as_mut().unwrap().from -= Duration::from_secs(10);
        let card = view.card(150, 40);
        let shown = text(&card);
        for line in lines {
            assert!(shown.contains(line), "{shown}");
        }
        assert!(shown.contains("— shop lead, busiest for 1m"), "{shown}");
        // A sky stacked over its log keeps it at its top right, as zen.
        let stacked = text(&view.card(80, 40));
        assert!(stacked.contains("morning merges in"), "{stacked}");
        // The next fades the last out first.
        let poem = (
            "shop.lead".to_owned(),
            wall_ms() + 1,
            vec!["a".into(), "b".into(), "c".into()],
        );
        view.heard
            .0
            .send(Heard::Poem(poem.0, poem.1, poem.2))
            .unwrap();
        view.drain();
        assert!(text(&view.card(150, 40)).contains("morning merges in"));
        assert!(view.fading.is_some());
        // Zen keeps it, over the sky.
        view.verse.as_mut().unwrap().from -= Duration::from_secs(10);
        view.zen = true;
        assert!(text(&view.card(150, 40)).contains("— shop lead"));
    }

    #[tokio::test]
    async fn a_haiku_another_sky_wrote_shows_here_and_its_writer_holds_the_title() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![json!({"name": "shop.lead"})]))
            .unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        // The read that started then lands first, so the one below reads
        // the file as written, not as it was.
        while view.reading {
            tokio::time::sleep(Duration::from_millis(5)).await;
            view.drain();
        }
        assert!(view.verse.is_none());
        let lines = [
            "frost on the window",
            "a build turns green at dawn",
            "nobody saw it",
        ];
        haiku::Kept::update(&view.store, &view.socket, |kept| {
            (kept.by, kept.lines) = ("shop.lead".into(), lines.map(str::to_owned).to_vec());
            kept.at_ms = wall_ms();
            kept.since_ms = wall_ms() - 60_000;
            kept.claim = ("shop.lead".into(), kept.since_ms);
        });
        // Read off the drawing thread, and heard back.
        view.weighed = None;
        view.drain();
        while view.reading {
            tokio::time::sleep(Duration::from_millis(5)).await;
            view.drain();
        }
        let verse = view.verse.as_ref().expect("the other sky's haiku");
        assert_eq!(verse.lines, lines);
        assert_eq!(view.title.holder.as_ref().unwrap().0, "shop.lead");
        // Read once: weighing again shows it no second time.
        view.weighed = None;
        view.drain();
        while view.reading {
            tokio::time::sleep(Duration::from_millis(5)).await;
            view.drain();
        }
        assert!(view.fading.is_none());
        // Another claims the title and writes nothing: it holds the title
        // with the lead's haiku still up, and back from a replay too.
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead"}),
            json!({"name": "shop.b"}),
        ]))
        .unwrap();
        view.drain();
        haiku::Kept::update(&view.store, &view.socket, |kept| {
            kept.claim = ("shop.b".into(), wall_ms() - 1_000);
        });
        for back_from_replay in [false, true] {
            if back_from_replay {
                view.shown = (String::new(), 0);
            }
            view.weighed = None;
            view.drain();
            while view.reading {
                tokio::time::sleep(Duration::from_millis(5)).await;
                view.drain();
            }
            assert_eq!(view.title.holder.as_ref().unwrap().0, "shop.b");
            assert_eq!(view.verse.as_ref().unwrap().lines, lines);
        }
        // One written over an hour ago, however late it comes, shows not.
        let old = wall_ms() - 2 * HOUR.as_millis() as i64;
        let late = Heard::Poem(
            "shop.lead".into(),
            old,
            vec!["x".into(), "y".into(), "z".into()],
        );
        view.heard.0.send(late).unwrap();
        view.drain();
        assert_eq!(view.verse.as_ref().unwrap().lines, lines);
    }

    #[tokio::test]
    async fn a_copy_leaves_its_agents_asks_alone_and_no_stranger_takes_its_work() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![json!({"name": "shop.lead", "bot_id": 2})]))
            .unwrap();
        send.send(Feed::Ready).unwrap();
        send.send(Feed::Live(
            json!({"event": "forked", "bot": "shop.lead.side",
            "data": {"bot_id": 3, "created_by": "shop.lead", "created_by_id": 2, "expire_ms": 60_000}}),
        ))
        .unwrap();
        // The lead asks; its copy is told something and asks too.
        send.send(Feed::Live(
            json!({"event": "tool_started", "bot": "shop.lead",
            "turn": 1, "data": {"name": crate::asks::TOOL, "call_id": "c1"}}),
        ))
        .unwrap();
        view.drain();
        let lead = view.index["shop.lead"];
        let asking = |view: &View| view.agents[lead].state() == Some(State::NeedsYou);
        assert!(asking(&view));
        send.send(Feed::Live(
            json!({"event": "accepted", "bot": "shop.lead.side",
            "turn": 1, "data": {}}),
        ))
        .unwrap();
        view.drain();
        assert!(asking(&view), "a copy's prompt answers nothing");
        view.agents[lead].waits.asked("shop.lead", Vec::new());
        send.send(Feed::Live(
            json!({"event": "tool_started", "bot": "shop.lead.side",
            "turn": 1, "data": {"name": crate::asks::TOOL, "call_id": "c2"}}),
        ))
        .unwrap();
        view.drain();
        assert!(!asking(&view), "a copy's ask is its own");
        assert!(view.agents[lead].twinkle.is_some());
        // The lead is removed and its name taken by someone else.
        send.send(Feed::Live(json!({"event": "deleted", "bot": "shop.lead"})))
            .unwrap();
        send.send(Feed::Live(json!({"event": "created", "bot": "shop.lead",
            "data": {"bot_id": 9}})))
            .unwrap();
        view.drain();
        assert!(view.copied("shop.lead.side").is_none());
    }

    #[tokio::test]
    async fn the_haiku_reads_as_text_the_log_keeps_its_margin_and_models_colour_names() {
        let (mut view, send) = view();
        let long = "shop.a-long-task-name-for-the-log";
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead", "model": "openai/m1"}),
            json!({"name": long, "created_by": "shop.lead", "model": "anthropic/m2"}),
        ]))
        .unwrap();
        send.send(Feed::Ready).unwrap();
        send.send(Feed::Live(
            json!({"event": "accepted", "bot": long, "turn": 1,
            "data": {"from": {"bot": "shop.lead"}}}),
        ))
        .unwrap();
        view.drain();
        let now = Instant::now();
        view.verse = Some(Verse {
            by: "shop.lead".into(),
            lines: vec!["stars wake one by one".into(), "b".into(), "c".into()],
            from: now - Duration::from_secs(60),
            written: now - Duration::from_secs(60),
            since: now - Duration::from_secs(600),
            until: None,
            story: None,
        });
        for note in view.ticker.iter_mut() {
            note.at = now - Duration::from_secs(20);
        }
        // Once in, the haiku's words are in the text's own weight.
        let haiku = view.haiku(now);
        assert!(
            (haiku[0].spans.iter())
                .filter(|span| !span.content.trim().is_empty())
                .all(|span| span.style == Style::default()),
            "{:?}",
            haiku[0]
        );
        // The log's time starts where the haiku does, and its words end
        // within the haiku's width: the same margin from the edge.
        let card = text(&view.card(140, 40));
        let rows: Vec<&str> = card.lines().collect();
        let col = |row: &str, at: usize| row[..at].width();
        let poem = rows
            .iter()
            .find_map(|row| Some(col(row, row.find("stars wake")?)));
        let start = poem.expect("the haiku beside the sky");
        let logged = (rows.iter())
            .find(|row| row.contains("20s  shop lead → "))
            .expect("the log line");
        let time = logged.find("20s").unwrap();
        assert_eq!(col(logged, time), start, "{logged}");
        assert!(
            logged.trim_end().width() <= start + haiku::WIDTH,
            "{logged}"
        );
        // On `m`, a name takes its star's colour.
        assert!(view.press(ratatui::crossterm::event::KeyCode::Char('m')));
        let hues: HashMap<String, Color> = view.hues().into_iter().collect();
        let lines = view.card(140, 40);
        let named = (lines.iter().flat_map(|line| &line.spans))
            .find(|span| span.content.contains("lead"))
            .expect("the lead's name");
        assert_eq!(named.style.fg, hues.get("m1").copied(), "{named:?}");
    }

    #[tokio::test]
    async fn a_commons_post_ripples_and_an_origin_comes_from_the_rim() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![json!({"name": "a"})])).unwrap();
        send.send(Feed::Ready).unwrap();
        send.send(Feed::Live(
            json!({"event": "tool_started", "bot": "a", "turn": 1, "data": {
            "name": "commons", "arguments": r#"{"post":{"name":"flaky-tests","title":"Flaky tests","text":"Seen twice"}}"#}}),
        ))
        .unwrap();
        send.send(Feed::Live(
            json!({"event": "accepted", "bot": "a", "turn": 2, "data": {"origin": "lookout"}}),
        ))
        .unwrap();
        view.drain();
        assert!(view.agents[0].ripple.is_some());
        assert_eq!(view.sparks[0].from, End::Rim(0));
        let shown = text(&view.card(60, 30));
        assert!(shown.contains("a posted to the commons"), "{shown}");
        // Named for what it brings, not the lookout's word for asking.
        assert!(shown.contains("the lookout → a"), "{shown}");
    }

    #[tokio::test]
    async fn an_absorbed_steer_finishing_leaves_the_agent_working() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![json!({"name": "a", "running_turn": 5})]))
            .unwrap();
        // A message taken into the running turn ends no turn.
        send.send(Feed::Live(
            json!({"event": "steered", "bot": "a", "turn": 5, "message": 6,
            "data": {"message": 6, "node": 9}}),
        ))
        .unwrap();
        view.drain();
        assert_eq!(view.agents[0].running, Some(5));
        send.send(Feed::Live(
            json!({"event": "turn_finished", "bot": "a", "turn": 5,
            "data": {"status": "completed"}}),
        ))
        .unwrap();
        view.drain();
        assert_eq!(view.agents[0].running, None);
    }

    #[tokio::test]
    async fn a_made_agent_is_seated_from_its_event_and_answers_fly_home() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![json!({"name": "shop.lead"})]))
            .unwrap();
        send.send(Feed::Live(
            json!({"event": "created", "bot": "shop.cart", "turn": null,
            "data": {"id": 9, "created_by": "shop.lead", "running_turn": null}}),
        ))
        .unwrap();
        send.send(Feed::Live(
            json!({"event": "accepted", "bot": "shop.lead", "turn": 1, "data": {}}),
        ))
        .unwrap();
        send.send(Feed::Live(
            json!({"event": "turn_finished", "bot": "shop.lead", "turn": 1,
            "data": {"status": "completed"}}),
        ))
        .unwrap();
        view.drain();
        let cart = view.index["shop.cart"];
        assert_eq!(view.agents[cart].made_by.as_deref(), Some("shop.lead"));
        assert_eq!(view.sparks.last().map(|s| s.to), Some(End::Person));
    }

    #[tokio::test]
    async fn a_view_put_aside_reads_its_agents_afresh_when_back() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![json!({"name": "gone"})]))
            .unwrap();
        send.send(Feed::Past(
            json!({"event": "accepted", "bot": "gone", "turn": 1, "data": {}}),
        ))
        .unwrap();
        view.drain();
        view.pause();
        view.resume();
        view.drain();
        assert!(view.agents.is_empty() && view.sent.is_empty());
    }

    #[test]
    fn a_cut_commons_preview_still_reads_as_a_post() {
        assert!(posted(&json!(r#"{"reply":{"thread":"x","text":"lo"#)));
        assert!(!posted(&json!(r#"{"read":"x","from":40}"#)));
        assert!(!posted(&json!("{}")));
    }

    #[tokio::test]
    async fn a_second_roll_settles_who_is_here_and_who_works() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![json!({"name": "a"}), json!({"name": "b"})]))
            .unwrap();
        send.send(Feed::Roll(vec![
            json!({"name": "a", "running_turn": 3}),
            json!({"name": "c"}),
        ]))
        .unwrap();
        view.drain();
        let at = |name: &str| &view.agents[view.index[name]];
        assert_eq!(at("a").running, Some(3));
        assert!(!view.index.contains_key("b") && !at("c").gone);
    }

    #[tokio::test]
    async fn a_sky_from_what_the_one_before_found_is_the_sky_that_lists_every_agent() {
        let row = |id: i64, name: &str, by: Option<(&str, i64)>, closed: bool| {
            json!({"name": name, "bot_id": id, "created_by": by.map(|by| by.0),
                "created_by_id": by.map(|by| by.1), "closed_ms": closed.then_some(1_000),
                "last": {"turn": 1, "status": "completed"}})
        };
        let lead = Some(("shop.lead", 1));
        let mut every = vec![row(1, "shop.lead", None, false)];
        // An arm nearly all done, a task whose maker is done, and one done
        // but at work still.
        every.extend((2..60).map(|n| row(n, &format!("shop.t{n}"), lead, n % 10 != 0)));
        every.push(row(60, "shop.sub", Some(("shop.t3", 3)), false));
        every[8]["running_turn"] = json!(2);
        let (mut whole, send) = view();
        send.send(Feed::Roll(every.clone())).unwrap();
        send.send(Feed::Ready).unwrap();
        whole.drain();
        let named = |bot: &Value, name: &str, id: &str| {
            Some((bot[name].as_str()?.to_owned(), bot[id].as_i64()))
        };
        let mut roster: Vec<_> = (every.iter())
            .map(|bot| {
                let made_by = named(bot, "created_by", "created_by_id");
                (named(bot, "name", "bot_id").unwrap(), made_by)
            })
            .collect();
        // One removed since, which only every agent read again tells.
        roster.push((("shop.old".into(), Some(61)), None));
        let open = (every.iter())
            .filter(|bot| bot["closed_ms"].is_null() || !bot["running_turn"].is_null());
        let (mut view, send) = view();
        send.send(Feed::Roster(roster)).unwrap();
        send.send(Feed::Open(open.cloned().collect())).unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        assert!(!view.opening());
        let footer = text(&[view.footer(200)]);
        assert!(
            footer.contains("8 agents") && footer.contains("53 done"),
            "{footer}"
        );
        send.send(Feed::Found(every)).unwrap();
        send.send(Feed::AllFound).unwrap();
        view.drain();
        assert_eq!(text(&[view.footer(200)]), text(&[whole.footer(200)]));
        assert_eq!(text(&view.card(150, 46)), text(&whole.card(150, 46)));
    }

    #[tokio::test]
    async fn an_agent_no_longer_open_is_done_and_one_never_found_is_gone() {
        let (mut view, send) = view();
        let (a, b) = (
            json!({"name": "a", "bot_id": 1}),
            json!({"name": "b", "bot_id": 2}),
        );
        let bots = vec![a.clone(), b, json!({"name": "c", "bot_id": 3})];
        send.send(Feed::Roll(bots)).unwrap();
        send.send(Feed::Open(vec![a.clone()])).unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        assert!(text(&[view.footer(200)]).contains("1 agent · ✓ 2 done"));
        // Made, and at work again, while every agent is read; what a page
        // says of one followed since is older than what the sky holds.
        send.send(Feed::Live(
            json!({"event": "created", "bot": "d", "data": {"bot_id": 4}}),
        ))
        .unwrap();
        send.send(Feed::Live(
            json!({"event": "accepted", "bot": "a", "turn": 5, "data": {}}),
        ))
        .unwrap();
        send.send(Feed::Found(vec![
            a,
            json!({"name": "b", "bot_id": 2, "closed_ms": 9}),
        ]))
        .unwrap();
        send.send(Feed::AllFound).unwrap();
        view.drain();
        let mut names: Vec<_> = view.agents.iter().map(|a| a.name.as_str()).collect();
        names.sort();
        assert_eq!(names, ["a", "b", "d"]);
        assert_eq!(view.agents[view.index["a"]].running, Some(5));
        assert!(view.agents[view.index["b"]].done());
    }

    #[tokio::test]
    async fn a_removed_agent_leaves_nothing_behind() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": "a"}),
            json!({"name": "b"}),
            json!({"name": "c"}),
        ]))
        .unwrap();
        send.send(Feed::Live(
            json!({"event": "accepted", "bot": "c", "turn": 1,
            "data": {"from": {"bot": "b", "turn": 1}}}),
        ))
        .unwrap();
        send.send(Feed::Live(
            json!({"event": "deleted", "bot": "a", "data": {}}),
        ))
        .unwrap();
        view.drain();
        assert_eq!(view.agents.len(), 2);
        let (b, c) = (view.index["b"], view.index["c"]);
        assert_eq!(view.said.back().map(|&(_, by, to)| (by, to)), Some((b, c)));
        assert_eq!(view.agents[c].sender, Some(End::Agent(b)));
        assert!(view.sparks.iter().all(|spark| spark.to == End::Agent(c)));
    }

    #[tokio::test]
    async fn events_across_the_handoff_come_once_and_in_order() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let dir = std::env::temp_dir().join(format!("sky-handoff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("agent.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut out = vec![json!({"event": "ready", "protocol": agent_client::PROTOCOL})];
            let mut lines = BufReader::new(read).lines();
            let (mut rolls, mut follows) = (0, 0);
            let made = json!({"cursor": 11, "bot": "c", "event": "created",
                "data": {"created_by": "a"}});
            let started = json!({"cursor": 12, "bot": "c", "turn": 2, "event": "accepted",
                "data": {"from": {"bot": "a", "turn": 1}}});
            loop {
                for line in out.drain(..) {
                    write
                        .write_all(format!("{line}\n").as_bytes())
                        .await
                        .unwrap();
                }
                let Ok(Some(line)) = lines.next_line().await else {
                    return;
                };
                let asked: Value = serde_json::from_str(&line).unwrap();
                let id = asked["id"].clone();
                if asked["op"] == "bots" {
                    rolls += 1;
                    out.push(
                        json!({"id": id, "result": {"bots": [{"name": "a", "bot_id": 1},
                        {"name": "b", "bot_id": 2, "created_by": "a", "created_by_id": 1},
                        {"name": "c", "bot_id": 3}]}}),
                    );
                    // Who is open, then who ran since the sky before, and
                    // both again once live; then every agent.
                    let ran = asked["turn_since_ms"].as_i64();
                    match rolls {
                        2 => assert_eq!(ran, Some(77)),
                        4 => assert!(ran.is_some_and(|ran| ran > 77)),
                        _ => assert_eq!(ran, None),
                    }
                    assert_eq!(asked["open"] == true, rolls == 1 || rolls == 3);
                    if rolls == 5 {
                        for line in out.drain(..) {
                            write
                                .write_all(format!("{line}\n").as_bytes())
                                .await
                                .unwrap();
                        }
                        return;
                    }
                } else if asked["op"] == "approvals" {
                    out.push(json!({"id": id, "result": {"approvals": []}}));
                } else {
                    follows += 1;
                    // The past since the sky before read it, from where
                    // that one ended.
                    if follows == 1 {
                        assert_eq!(asked["after"], 5);
                    }
                    if follows == 2 {
                        // The old follow, still live until it is replaced.
                        out.push(started.clone());
                    }
                    out.push(json!({"id": id, "result": {}}));
                    if follows == 1 {
                        out.push(json!({"event": "follow_live", "cursor": 10}));
                    } else {
                        out.push(made.clone());
                        out.push(started.clone());
                        out.push(json!({"event": "follow_live", "cursor": 12}));
                    }
                }
            }
        });
        let store = dir.join("state.sqlite");
        let kept = Talked {
            stamp: Talked::stamp(None),
            cursor: 5,
            at: wall_ms(),
            ..Talked::default()
        };
        crate::keep_beside(&Talked::file(&store), &serde_json::to_vec(&kept).unwrap());
        let found = Roster {
            stamp: Roster::stamp(None),
            at: 77,
            agents: vec![(("a".into(), Some(1)), None)],
        };
        found.keep(&store);
        let (send, mut feed) = Feeder::new();
        tokio::spawn(follow(socket, store.clone(), send));
        let mut seen = Vec::new();
        while let Some(item) = feed.recv().await {
            seen.push(match item.0 {
                Feed::Live(event) => event["cursor"].to_string(),
                Feed::Roll(_) => "roll".into(),
                Feed::Roster(agents) => format!("roster {}", agents.len()),
                Feed::Open(bots) => format!("open {}", bots.len()),
                Feed::Found(bots) => format!("found {}", bots.len()),
                Feed::AllFound => "all found".into(),
                Feed::Ready => "ready".into(),
                Feed::Talked(talked) => format!("talked {}", talked.cursor),
                Feed::Through(cursor) => format!("through {cursor}"),
                Feed::Past(_)
                | Feed::Held(_)
                | Feed::Scans(_)
                | Feed::Asked(..)
                | Feed::Daemon(_)
                | Feed::Down(_)
                | Feed::Model(..)
                | Feed::Tape(_)
                | Feed::Prior(_)
                | Feed::Store(_) => {
                    continue;
                }
            });
        }
        // Who told whom as the sky before kept it, and the past read since
        // through where it ends; then made, then started, once each in the
        // store's order; then who is open again, then caught up; then every
        // agent, kept for the next sky.
        assert_eq!(
            seen,
            [
                "roster 1",
                "open 3",
                "talked 5",
                "through 10",
                "11",
                "12",
                "open 3",
                "ready",
                "found 3",
                "all found"
            ]
        );
        let kept = async {
            loop {
                let kept = Roster::kept(&store, None).unwrap();
                if kept.at > 77 {
                    return kept.agents;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let kept = tokio::time::timeout(Duration::from_secs(10), kept).await;
        let named = |name: &str, id| (name.to_owned(), Some(id));
        assert_eq!(
            kept.unwrap(),
            [
                (named("a", 1), None),
                (named("b", 2), Some(named("a", 1))),
                (named("c", 3), None)
            ]
        );
        assert!(Roster::kept(&store, Some("another store")).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_sky_behind_on_the_past_reads_on_from_the_last_event_it_took() {
        in_a_folder(a_sky_behind_on_the_past_reads_on);
    }

    async fn a_sky_behind_on_the_past_reads_on(dir: PathBuf) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let socket = dir.join("agent.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            let mut pasts = 0;
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let (read, mut write) = stream.into_split();
                let mut out = vec![json!({"event": "ready", "protocol": agent_client::PROTOCOL})];
                let mut lines = BufReader::new(read).lines();
                let mut rolls = 0;
                loop {
                    for line in out.drain(..) {
                        write
                            .write_all(format!("{line}\n").as_bytes())
                            .await
                            .unwrap();
                    }
                    let Ok(Some(line)) = lines.next_line().await else {
                        break;
                    };
                    let asked: Value = serde_json::from_str(&line).unwrap();
                    let id = asked["id"].clone();
                    if asked["op"] == "bots" {
                        rolls += 1;
                        out.push(json!({"id": id, "result": {"bots": [{"name": "a"}]}}));
                    } else if asked["op"] == "approvals" {
                        out.push(json!({"id": id, "result": {"approvals": []}}));
                    } else if asked["op"] == "message_pairs" {
                        // Who last told whom before the hour.
                        out.push(json!({"id": id, "result": {"next_before": null, "events": [
                            {"cursor": 5, "bot": "a", "turn": 1, "event": "accepted",
                                "data": {"from": {"bot": "b"}}}]}}));
                    } else if asked["kinds"] == json!(PAST) {
                        pasts += 1;
                        out.push(json!({"id": id, "result": {}}));
                        if pasts == 1 {
                            // Two events taken, then the sky falls behind
                            // and this connection is let go.
                            let hour = wall_ms() - asked["since_ms"].as_i64().unwrap();
                            assert!((HOUR_MS..HOUR_MS + 60_000).contains(&hour));
                            out.push(json!({"cursor": 6, "bot": "a", "turn": 1, "event": "accepted", "data": {}}));
                            out.push(json!({"cursor": 7, "bot": "a", "turn": 1, "event": "turn_finished", "data": {}}));
                            out.push(json!({"event": "follow_lagged", "durable": false}));
                            for line in out.drain(..) {
                                write
                                    .write_all(format!("{line}\n").as_bytes())
                                    .await
                                    .unwrap();
                            }
                            break;
                        }
                        // Read on from the last event taken, not from the
                        // start.
                        assert_eq!(asked["after"], 7);
                        out.push(json!({"cursor": 9, "bot": "a", "turn": 2, "event": "accepted", "data": {}}));
                        out.push(json!({"event": "follow_live", "cursor": 9}));
                    } else {
                        out.push(json!({"id": id, "result": {}}));
                        out.push(json!({"event": "follow_live", "cursor": 9}));
                    }
                    if rolls == 3 {
                        for line in out.drain(..) {
                            write
                                .write_all(format!("{line}\n").as_bytes())
                                .await
                                .unwrap();
                        }
                        return;
                    }
                }
            }
        });
        let (send, mut feed) = Feeder::new();
        tokio::spawn(follow(socket, dir.join("state.sqlite"), send));
        let mut seen = Vec::new();
        while let Some(item) = feed.recv().await {
            match item.0 {
                // The cord as the new connection finds it is no event.
                Feed::Past(event) if event["cursor"].is_null() => {}
                Feed::Past(event) => seen.push(event["cursor"].to_string()),
                Feed::Through(cursor) => seen.push(format!("through {cursor}")),
                Feed::Down(why) => seen.push(format!("down {why}")),
                Feed::Ready => {
                    seen.push("ready".into());
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(seen, ["5", "6", "7", "9", "through 9", "ready"]);
    }

    /// Runs `test` in a folder of its own. A follow keeps what it found on
    /// a blocking thread, which outlives it: the folder goes once the
    /// runtime has ended and waited for that.
    fn in_a_folder<T: Future<Output = ()>>(test: impl FnOnce(PathBuf) -> T) {
        let scratch = agent_client::test_home::Scratch::new().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(test(scratch.path().to_owned()));
        drop(runtime);
    }

    /// Where a daemon's burst comes.
    #[derive(Clone, Copy, PartialEq)]
    enum Burst {
        /// As the past.
        Past,
        /// As the live follow's replay, before it is live.
        Replay,
        /// Once the first live follow is live, ahead of the roll's answer,
        /// which comes only once the burst is through.
        Live,
    }

    /// A daemon that sends a burst of `count` events of a few KiB each,
    /// faster than the sky takes them, from any cursor a follow asks for.
    /// Every connection greets with the cord pulled. How many lines it
    /// wrote is counted.
    fn burst(socket: &std::path::Path, count: i64, at: Burst) -> Arc<AtomicUsize> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        let written = Arc::new(AtomicUsize::new(0));
        let lives = Arc::new(AtomicUsize::new(0));
        let counted = written.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let (written, lives) = (counted.clone(), lives.clone());
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut lines = BufReader::new(read).lines();
                    let mut ready = json!({"event": "ready", "protocol": agent_client::PROTOCOL});
                    ready["paused"] = json!({"by": "shop.a1", "reason": "hold on"});
                    let mut out = vec![ready];
                    let pad = "x".repeat(2048);
                    let notice = "x".repeat(64 * 1024);
                    loop {
                        for line in out.drain(..) {
                            // A connection let go for falling behind is
                            // closed under the writes.
                            if write
                                .write_all(format!("{line}\n").as_bytes())
                                .await
                                .is_err()
                            {
                                return;
                            }
                            written.fetch_add(1, Ordering::SeqCst);
                        }
                        let Ok(Some(line)) = lines.next_line().await else {
                            return;
                        };
                        let asked: Value = serde_json::from_str(&line).unwrap();
                        let id = asked["id"].clone();
                        match asked["op"].as_str() {
                            Some("bots") => {
                                out.push(json!({"id": id, "result": {"bots": [{"name": "a"}]}}))
                            }
                            Some("approvals") => {
                                out.push(json!({"id": id, "result": {"approvals": []}}))
                            }
                            Some("message_pairs") => out.push(json!({"id": id,
                                "result": {"events": [], "next_before": null}})),
                            _ => {
                                out.push(json!({"id": id, "result": {}}));
                                let after = asked["after"].as_i64().unwrap_or(0);
                                let past = asked["kinds"] == json!(PAST);
                                let events = (after + 1..=count).map(|cursor| {
                                    json!({"cursor": cursor, "bot": "a", "turn": cursor,
                                        "event": "accepted", "data": {"pad": pad}})
                                });
                                // Live, the burst comes once the first
                                // live follow is live; a later one finds
                                // it kept, and replays it.
                                let first = !past && lives.fetch_add(1, Ordering::SeqCst) == 0;
                                let at = if at == Burst::Live && !first {
                                    Burst::Replay
                                } else {
                                    at
                                };
                                match (at, past) {
                                    (Burst::Past, true) => {
                                        out.extend(events);
                                        out.push(json!({"event": "follow_live", "cursor": count.max(after)}));
                                    }
                                    // A live replay, with the pause notices
                                    // every session hears among it.
                                    (Burst::Replay, false) => {
                                        for event in events {
                                            // Larger than an event: one may
                                            // need more room than is left.
                                            if event["cursor"].as_i64().unwrap_or(0) % 25 == 0 {
                                                out.push(
                                                    json!({"event": "paused", "durable": false,
                                                    "pause": {"by": "shop.a1", "reason": notice}}),
                                                );
                                            }
                                            out.push(event);
                                        }
                                        out.push(json!({"event": "follow_live", "cursor": count.max(after)}));
                                    }
                                    (Burst::Live, false) => {
                                        out.push(json!({"event": "follow_live", "cursor": after}));
                                        out.extend(events);
                                    }
                                    _ => out.push(json!({"event": "follow_live", "cursor": after})),
                                }
                            }
                        }
                    }
                });
            }
        });
        written
    }

    /// A sky slower than its daemon: what waits for it stays within the
    /// connection's budget, and it reads on from where it fell behind
    /// until every event came, once each and in order, with the cord as
    /// the last connection found it.
    async fn a_slow_sky_holds_its_budget_and_loses_nothing(dir: PathBuf, at: Burst) {
        let socket = dir.join("agent.sock");
        // Some 50 MiB, past the budget of both the connection and the view.
        let count = 24_000;
        let written = burst(&socket, count, at);
        let (send, mut feed) = Feeder::new();
        let room = send.room.clone();
        tokio::spawn(follow(socket, dir.join("state.sqlite"), send));
        let (mut next, mut most, mut ready, mut cord) = (1, 0, false, None);
        while next <= count || !ready {
            let Some(Fed(item, held)) = feed.recv().await else {
                panic!("the follow ended at {next}");
            };
            most = most.max(agent_client::QUEUE_BYTES - room.available_permits());
            let event = match item {
                // The cord as each new connection finds it.
                Feed::Past(event) if event["cursor"].is_null() => {
                    cord = event["event"].as_str().map(str::to_owned);
                    continue;
                }
                // A notice heard live, among the replay.
                Feed::Live(event) if event["cursor"].is_null() => continue,
                Feed::Past(event) | Feed::Live(event) => event,
                Feed::Ready => {
                    ready = true;
                    continue;
                }
                Feed::Down(why) => panic!("down: {why}"),
                _ => continue,
            };
            assert_eq!(event["cursor"], next);
            next += 1;
            // The sky stalls, as on a long frame, until its connection,
            // which reads whatever comes until it falls behind, stops
            // reading; then it takes its time.
            if next == 2 {
                let mut was = written.load(Ordering::SeqCst);
                loop {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    let now = written.load(Ordering::SeqCst);
                    if now == was {
                        break;
                    }
                    was = now;
                }
            } else if next % 32 == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            drop(held);
        }
        assert!(most <= agent_client::QUEUE_BYTES);
        assert!(
            most > agent_client::QUEUE_BYTES / 2,
            "the sky was never behind: {most}"
        );
        // Pulled while it was behind, which no replay brings.
        assert_eq!(cord.as_deref(), Some("paused"));
    }

    #[test]
    fn a_slow_sky_reading_the_past_holds_its_budget_and_loses_nothing() {
        in_a_folder(|dir| a_slow_sky_holds_its_budget_and_loses_nothing(dir, Burst::Past));
    }

    #[test]
    fn a_slow_sky_live_holds_its_budget_and_loses_nothing() {
        in_a_folder(|dir| a_slow_sky_holds_its_budget_and_loses_nothing(dir, Burst::Replay));
    }

    #[test]
    fn a_slow_sky_whose_roll_finds_the_connection_gone_reads_on() {
        in_a_folder(|dir| a_slow_sky_holds_its_budget_and_loses_nothing(dir, Burst::Live));
    }

    #[tokio::test]
    async fn who_told_whom_is_kept_for_the_next_sky_which_reads_only_the_past_since() {
        let dir = std::env::temp_dir().join(format!("sky-talked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("state.sqlite");
        let roll = |b: i64| {
            Feed::Roll(vec![
                json!({"name": "a", "bot_id": 1}),
                json!({"name": "b", "bot_id": b}),
                json!({"name": "c", "bot_id": 3}),
            ])
        };
        let told = |cursor: i64, by: &str, to: &str, ago: i64| {
            Feed::Past(
                json!({"cursor": cursor, "bot": to, "turn": cursor, "event": "accepted",
                "written_ms": wall_ms() - ago, "data": {"from": {"bot": by}}}),
            )
        };
        let (mut first, send) = view();
        first.resolved = store.clone();
        send.send(Feed::Daemon(None)).unwrap();
        send.send(roll(2)).unwrap();
        // One of the hour, one long before.
        send.send(told(7, "a", "b", 60_000)).unwrap();
        send.send(told(8, "b", "c", 86_400_000)).unwrap();
        send.send(Feed::Through(8)).unwrap();
        first.drain();
        let kept = Talked::kept(&store, None).unwrap();
        assert_eq!(kept.cursor, 8);
        assert_eq!(kept.talks.len(), 2);
        assert_eq!(kept.said.len(), 1);
        // The next sky takes them as reading the past again would have.
        let (mut next, send) = view();
        next.resolved = store.clone();
        send.send(Feed::Daemon(None)).unwrap();
        send.send(roll(2)).unwrap();
        send.send(Feed::Talked(kept.clone())).unwrap();
        next.drain();
        assert_eq!(next.talks, first.talks);
        assert_eq!(next.pairs, first.pairs);
        assert_eq!(next.said.len(), 1);
        // Another daemon's store keeps none of it.
        assert!(Talked::kept(&store, Some("another store")).is_none());
        // A name used again is someone else: no pair names it.
        let (mut renamed, send) = view();
        send.send(roll(9)).unwrap();
        send.send(Feed::Talked(kept)).unwrap();
        renamed.drain();
        assert!(renamed.talks.is_empty());
        assert!(renamed.said.is_empty());
        // Only the person reads it.
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(Talked::file(&store))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn an_agent_closed_since_its_last_turn_is_not_read_for_its_question() {
        let (mut view, send) = view();
        let (scans, mut asked) = scans();
        send.send(Feed::Scans(scans)).unwrap();
        send.send(Feed::Roll(vec![
            json!({"name": "done", "closed_ms": 1, "last": {"turn": 5}}),
            // Closing itself beside other calls, its turn runs on to its end.
            json!({"name": "busy", "closed_ms": 1, "running_turn": 6, "last": {"turn": 5}}),
            json!({"name": "open", "last": {"turn": 5}}),
        ]))
        .unwrap();
        send.send(Feed::Held(Vec::new())).unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        let mut sent = Vec::new();
        while let Ok((name, ..)) = asked.try_recv() {
            sent.push(name);
        }
        sent.sort();
        // Only what runs, and what is open.
        assert_eq!(sent, ["busy", "open"]);
    }

    #[tokio::test]
    async fn the_listing_says_whether_an_agent_failed_as_its_last_turn_ended() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": "failed", "last": {"turn": 3, "status": "failed", "error": "provider"}}),
            json!({"name": "said_nothing",
                "last": {"turn": 3, "status": "failed", "error": "empty_completion"}}),
            json!({"name": "done", "last": {"turn": 3, "status": "completed"}}),
            json!({"name": "again", "running_turn": 4,
                "last": {"turn": 3, "status": "failed", "error": "provider"}}),
        ]))
        .unwrap();
        view.drain();
        let failed: Vec<&str> = (view.agents.iter())
            .filter(|agent| agent.failed)
            .map(|agent| agent.name.as_str())
            .collect();
        assert_eq!(failed, ["failed"]);
    }

    #[tokio::test]
    async fn a_name_used_again_is_not_the_maker() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": "a", "bot_id": 7}),
            json!({"name": "b", "bot_id": 2, "created_by": "a", "created_by_id": 1}),
            json!({"name": "c", "bot_id": 3, "created_by": "a", "created_by_id": 7}),
        ]))
        .unwrap();
        view.drain();
        assert_eq!(view.maker(view.index["b"]), None);
        assert_eq!(view.maker(view.index["c"]), Some(view.index["a"]));
    }

    #[tokio::test]
    async fn a_sender_whose_name_was_used_again_comes_from_outside() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": "a", "bot_id": 7}),
            json!({"name": "b", "bot_id": 2}),
        ]))
        .unwrap();
        view.drain();
        let (a, b) = (view.index["a"], view.index["b"]);
        let from = |id: i64| json!({"from": {"bot": "a", "bot_id": id, "turn": 1}});
        assert_eq!(view.sender(&from(1), b), End::Rim(b));
        assert_eq!(view.sender(&from(7), b), End::Agent(a));
    }

    #[tokio::test]
    async fn a_name_taken_again_starts_afresh() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": "a", "bot_id": 1}),
            json!({"name": "b", "bot_id": 2}),
        ]))
        .unwrap();
        send.send(Feed::Live(
            json!({"event": "accepted", "bot": "b", "turn": 1,
            "data": {"from": {"bot": "a", "bot_id": 1, "turn": 1}}}),
        ))
        .unwrap();
        send.send(Feed::Roll(vec![
            json!({"name": "a", "bot_id": 9}),
            json!({"name": "b", "bot_id": 2}),
        ]))
        .unwrap();
        view.drain();
        let b = view.index["b"];
        assert!(view.said.is_empty());
        assert_eq!(view.agents[b].sender, None);
        assert!(
            view.sparks
                .iter()
                .all(|spark| spark.from != End::Agent(view.index["a"]))
        );
    }

    #[tokio::test]
    async fn a_quiet_fleet_once_caught_up_says_so() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![json!({"name": "a"})])).unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        let text: Vec<String> = (view.card(60, 30).iter())
            .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(text.iter().any(|line| line.starts_with("Quiet.")));
    }

    #[tokio::test]
    async fn the_sky_opens_whole_once_who_is_here_and_what_was_read_before_is_read_again() {
        let (mut view, send) = view();
        let (scans, mut asked) = scans();
        send.send(Feed::Scans(scans)).unwrap();
        // `a` and `b` rest, `c` works.
        send.send(Feed::Roll(vec![
            json!({"name": "a", "last": {"turn": 1}}),
            json!({"name": "b", "last": {"turn": 1}}),
            json!({"name": "c", "running_turn": 2, "last": {"turn": 1}}),
        ]))
        .unwrap();
        send.send(Feed::Past(
            json!({"event": "accepted", "bot": "a", "turn": 1, "data": {}}),
        ))
        .unwrap();
        view.drain();
        let waiting = text(&view.card(80, 30));
        assert_eq!(waiting.trim(), "Catching up with who is here…");
        // What they hold is in and their questions are asked for, the one
        // at work first: still one line, ready or not, until it is read.
        send.send(Feed::Held(Vec::new())).unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        let mut sent = Vec::new();
        while let Ok((name, ..)) = asked.try_recv() {
            sent.push(name);
        }
        assert_eq!(sent, ["c", "a", "b"]);
        assert_eq!(
            text(&view.card(80, 30)).trim(),
            "Catching up with who is here…"
        );
        // The sky shows while what is unread of an idle agent is read, the
        // footer counting it, until it is in.
        send.send(Feed::Asked("c".into(), None, None, true))
            .unwrap();
        view.drain();
        let open = text(&view.card(80, 30));
        assert!(!open.contains("Catching up"), "{open}");
        assert!(
            open.contains("you") && open.contains("Quiet. Messages"),
            "{open}"
        );
        let footer = |view: &View| -> String {
            view.footer(120)
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect()
        };
        send.send(Feed::Asked("a".into(), Some(1), None, false))
            .unwrap();
        view.drain();
        assert!(
            footer(&view).contains("reading what 1 agent asks"),
            "{}",
            footer(&view)
        );
        send.send(Feed::Asked("b".into(), Some(1), None, false))
            .unwrap();
        view.drain();
        assert!(!footer(&view).contains("reading"), "{}", footer(&view));
        // A fresh follow opens whole again.
        view.pause();
        view.resume();
        assert_eq!(
            text(&view.card(80, 30)).trim(),
            "Catching up with who is here…"
        );
    }

    #[tokio::test]
    async fn a_live_question_settles_before_its_turn_ends() {
        let (mut view, send) = view();
        let (scans, mut asked) = scans();
        send.send(Feed::Scans(scans)).unwrap();
        send.send(Feed::Roll(vec![json!({"name":"shop","running_turn":4})]))
            .unwrap();
        send.send(Feed::Ready).unwrap();
        let live = |kind, data: Value| {
            send.send(Feed::Live(
                json!({"bot":"shop","turn":4,"event":kind,"data":data}),
            ))
            .unwrap()
        };
        live("tool_started", json!({"name":"ask","call_id":"q"}));
        live("related", json!({"kind":"opened","node":8,"call_id":"q"}));
        view.drain();
        let at = view.index["shop"];
        let (bot, turn, ran) = asked.try_recv().unwrap();
        assert!(ran);
        assert_eq!(view.agents[at].state(), Some(State::NeedsYou));
        live("tool_completed", json!({"call_id":"q"}));
        let mut question = crate::asks::call("ask:4/q", &json!({"question":"Ship it?"})).unwrap();
        question.node = Some(8);
        let read = crate::needs::Read::from(crate::needs::Seen {
            asks: vec![question],
            ..Default::default()
        });
        send.send(Feed::Asked(bot, turn, Some(Box::new(read)), ran))
            .unwrap();
        view.drain();
        assert_eq!(view.agents[at].waits.asks().count(), 1);
        assert!(asked.try_recv().is_err());
        live(
            "related",
            json!({"kind":"answer","node":8,"call_id":"q","body":{"words":"Yes"}}),
        );
        view.drain();
        assert_eq!(view.agents[at].state(), Some(State::Working));
        assert!(asked.try_recv().is_err(), "settled in place");
    }

    /// A read asked for before an answer came into the agent's line is
    /// older than it: not shown, the agent is read again.
    #[tokio::test]
    async fn a_read_older_than_an_answer_in_line_is_read_again() {
        let (mut view, send) = view();
        let (scans, mut asked) = scans();
        send.send(Feed::Scans(scans)).unwrap();
        send.send(Feed::Roll(vec![
            json!({"name": "busy", "running_turn": 8, "last": {"turn": 7}}),
        ]))
        .unwrap();
        send.send(Feed::Held(Vec::new())).unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        assert_eq!(asked.try_recv().unwrap().0, "busy");
        let mut ask =
            crate::asks::call(&crate::asks::id(8, "q1"), &json!({"question": "Ship it?"})).unwrap();
        ask.node = Some(8);
        let read = crate::needs::Read {
            seen: crate::needs::Seen {
                asks: vec![ask],
                ..Default::default()
            },
            in_line: Some(Vec::new()),
        };
        // The person answers while that read is under way.
        send.send(Feed::Live(
            json!({"event": "queued", "bot": "busy", "message": 30,
            "data": {"status": "queued", "relates_to": {"kind": "answer",
                "target": {"node": 8, "call_id": "q1"}, "body": {"words": "Now"}}}}),
        ))
        .unwrap();
        send.send(Feed::Asked(
            "busy".into(),
            None,
            Some(Box::new(read.clone())),
            true,
        ))
        .unwrap();
        view.drain();
        let at = view.agent("busy").unwrap();
        assert!(!view.agents[at].waits.waits("busy"), "not shown");
        assert_eq!(asked.try_recv().unwrap().0, "busy", "read again");
        // The read after it, with the answer in line, is shown.
        let answered = crate::needs::Read {
            in_line: Some(
                crate::asks::InLine::of(
                    30,
                    &json!({"kind": "answer", "target": {"node": 8, "call_id": "q1"},
                        "body": {"words": "Now"}}),
                )
                .into_iter()
                .collect(),
            ),
            ..read
        };
        send.send(Feed::Asked(
            "busy".into(),
            None,
            Some(Box::new(answered)),
            true,
        ))
        .unwrap();
        view.drain();
        assert!(!view.agents[at].waits.waits("busy"));
        assert!(view.agents[at].waits.answering("busy"));
    }

    #[tokio::test]
    async fn an_agent_that_ran_no_turn_since_its_question_was_read_is_not_read_again() {
        let (mut view, send) = view();
        let (scans, mut asked) = scans();
        send.send(Feed::Scans(scans)).unwrap();
        send.send(Feed::Daemon(None)).unwrap();
        // What an earlier follow of this sky read, as of the turn each ended.
        let read = |turn| (turn, crate::needs::Seen::default());
        view.kept = HashMap::from([
            ("idle".to_owned(), read(5)),
            ("ran".to_owned(), read(3)),
            ("busy".to_owned(), read(7)),
        ]);
        send.send(Feed::Roll(vec![
            json!({"name": "idle", "last": {"turn": 5}}),
            json!({"name": "ran", "last": {"turn": 4}}),
            json!({"name": "busy", "running_turn": 8, "last": {"turn": 7}}),
            json!({"name": "new"}),
        ]))
        .unwrap();
        send.send(Feed::Held(Vec::new())).unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        // Only the agents that ran since, run now, or were never read.
        let mut sent = Vec::new();
        while let Ok((name, ..)) = asked.try_recv() {
            sent.push(name);
        }
        sent.sort();
        assert_eq!(sent, ["busy", "new", "ran"]);
        assert!(view.opening());
        send.send(Feed::Asked(
            "ran".into(),
            Some(4),
            Some(Box::default()),
            false,
        ))
        .unwrap();
        send.send(Feed::Asked("new".into(), None, Some(Box::default()), false))
            .unwrap();
        send.send(Feed::Asked("busy".into(), None, Some(Box::default()), true))
            .unwrap();
        view.drain();
        assert!(!view.opening());
        // Kept as of the turn each ended: not a running turn's read, nor
        // one with no turn.
        let turns: BTreeMap<&str, i64> = (view.kept.iter())
            .map(|(name, (turn, _))| (name.as_str(), *turn))
            .collect();
        assert_eq!(
            turns,
            BTreeMap::from([("busy", 7), ("idle", 5), ("ran", 4)])
        );
        // Followed again on another daemon's store, nothing read from the
        // one before is taken.
        send.send(Feed::Daemon(Some("another store".into())))
            .unwrap();
        view.drain();
        assert!(view.kept.is_empty());
    }

    #[tokio::test]
    async fn a_question_read_while_its_turn_ran_is_read_on_once_the_turn_ends() {
        let (mut view, send) = view();
        let (scans, mut asked) = scans();
        send.send(Feed::Scans(scans)).unwrap();
        send.send(Feed::Daemon(None)).unwrap();
        // Both leads run as the sky opens, each with a question the person
        // answers into that running turn.
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead", "running_turn": 4, "last": {"turn": 3}}),
            json!({"name": "cafe.lead", "running_turn": 7, "last": {"turn": 6}}),
        ]))
        .unwrap();
        send.send(Feed::Held(Vec::new())).unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        let mut sent = Vec::new();
        while let Ok((name, turn, ran)) = asked.try_recv() {
            sent.push((name, turn, ran));
        }
        sent.sort();
        assert_eq!(
            sent,
            [
                ("cafe.lead".into(), None, true),
                ("shop.lead".into(), None, true)
            ]
        );
        let ask = crate::asks::call(
            &crate::asks::id(4, "q1"),
            &json!({"question": "Ship it?", "options": [{"label": "Yes"}]}),
        );
        let read = |ask: &Option<crate::asks::Ask>| {
            Some(Box::new(crate::needs::Read::from(crate::needs::Seen {
                asks: Vec::from_iter(ask.clone()),
                ..Default::default()
            })))
        };
        let finished = |bot: &str, turn: i64| {
            Feed::Live(json!({"event": "turn_finished", "bot": bot, "turn": turn,
                "data": {"status": "completed"}}))
        };
        let state = |view: &View, name: &str| view.agents[view.index[name]].state();
        // The shop lead's turn ends, the answer taken in, before its read,
        // from before the answer, is in: that read is not its turn's.
        send.send(finished("shop.lead", 4)).unwrap();
        send.send(Feed::Asked("shop.lead".into(), None, read(&ask), true))
            .unwrap();
        view.drain();
        assert!(view.kept.is_empty(), "{:?}", view.kept.keys());
        assert_ne!(state(&view, "shop.lead"), Some(State::NeedsYou));
        // It is read on from there, at rest, and the sky waits for it.
        let (name, turn, ran) = asked.try_recv().unwrap();
        assert_eq!((name.as_str(), turn, ran), ("shop.lead", Some(4), false));
        assert!(view.opening());
        send.send(Feed::Asked("shop.lead".into(), Some(4), read(&None), false))
            .unwrap();
        view.drain();
        assert_ne!(state(&view, "shop.lead"), Some(State::NeedsYou));
        assert_eq!(view.kept["shop.lead"].0, 4);
        assert!(view.kept["shop.lead"].1.asks.is_empty());
        // The cafe lead's read lands while its turn runs: shown, kept for
        // none, and read on once the turn ends.
        send.send(Feed::Asked("cafe.lead".into(), None, read(&ask), true))
            .unwrap();
        view.drain();
        assert!(!view.opening());
        assert_eq!(state(&view, "cafe.lead"), Some(State::NeedsYou));
        assert!(asked.try_recv().is_err());
        send.send(finished("cafe.lead", 7)).unwrap();
        view.drain();
        assert!(!view.kept.contains_key("cafe.lead"));
        let (name, turn, ran) = asked.try_recv().unwrap();
        assert_eq!((name.as_str(), turn, ran), ("cafe.lead", Some(7), false));
        send.send(Feed::Asked("cafe.lead".into(), Some(7), read(&None), false))
            .unwrap();
        view.drain();
        assert_ne!(state(&view, "cafe.lead"), Some(State::NeedsYou));
        // What a follow again takes is each turn's read at rest.
        assert_eq!(view.kept["cafe.lead"].0, 7);
        assert!(view.kept.values().all(|(_, seen)| seen.asks.is_empty()));
    }

    #[tokio::test]
    async fn agents_asked_for_together_are_read_in_one_go() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let dir = std::env::temp_dir().join(format!("sky-scans-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("agent.sock");
        // The scan socket alone was down at first. A new batch must be
        // able to connect without dropping or restarting the live follow.
        let (ask, scans) = scans();
        let (told, mut heard) = Feeder::new();
        tokio::spawn(scan_all(socket.clone(), scans, told));
        ask.send(("c".to_owned(), Some(1), false)).unwrap();
        assert!(matches!(
            heard.recv().await.unwrap().0,
            Feed::Asked(_, _, None, _)
        ));
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let heard_ops = asked.clone();
        // `a` asked nothing, the person answered `b`, and `c` asks at node 3.
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let ready = json!({"event": "ready", "protocol": agent_client::PROTOCOL});
            write
                .write_all(format!("{ready}\n").as_bytes())
                .await
                .unwrap();
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let asked: Value = serde_json::from_str(&line).unwrap();
                let (bot, op) = (
                    asked["bot"].as_str().unwrap_or(""),
                    asked["op"].as_str().unwrap_or(""),
                );
                heard_ops.lock().unwrap().push(format!("{op} {bot}"));
                let opened = |id: i64, bot: &str, node: i64| {
                    json!({"id": id, "bot": bot, "kind": "opened", "node": node,
                        "call_id": "a1", "at": node, "by": {"from": {"bot": bot, "turn": 1}}})
                };
                let mut answer = crate::asks::answer_relation("a1", 11, "Yes");
                answer["id"] = json!(3);
                answer["bot"] = json!("b");
                answer["node"] = json!(5);
                let reply = |asked: &Value| match asked["op"].as_str().unwrap_or("") {
                    "relations" => json!({"relations": [answer.clone(), opened(2, "c", 3),
                        opened(1, "b", 5)], "next_before": null}),
                    "history_items" => json!({"items": [{"node": 3, "item": {
                        "type": "function_call", "name": crate::asks::TOOL, "call_id": "a1",
                        "arguments": json!({"question": "Ship it?"}).to_string()}}]}),
                    "history_nodes" => json!({"nodes": [], "next_from": null}),
                    "messages" => json!({"messages": [], "next_after": null}),
                    _ => json!({}),
                };
                let result = crate::needs::flags_of_relations(&asked, &reply);
                let answer = json!({"id": asked["id"], "result": result});
                if write
                    .write_all(format!("{answer}\n").as_bytes())
                    .await
                    .is_err()
                {
                    return;
                }
            }
        });
        for bot in ["a", "b", "c"] {
            ask.send((bot.to_owned(), Some(1), false)).unwrap();
        }
        drop(ask);
        let mut seen = HashMap::new();
        while let Some(feed) = heard.recv().await {
            if let Feed::Asked(bot, turn, Some(read), _) = feed.0 {
                assert_eq!(turn, Some(1));
                seen.insert(bot, *read);
            }
        }
        assert!(seen["a"].asks.is_empty());
        assert!(seen["b"].asks.is_empty());
        let asks: Vec<_> = (seen["c"].asks.iter())
            .map(|ask| (ask.id.as_str(), ask.question.as_str(), ask.node))
            .collect();
        assert_eq!(asks, [("ask:1/a1", "Ship it?", Some(3))]);
        // What is flagged open once, questions and secret requests each,
        // then only the question still open.
        let ops = asked.lock().unwrap();
        assert_eq!(ops[0], "flagged *");
        assert_eq!(ops.iter().filter(|op| op.starts_with("flagged")).count(), 2);
        assert!(
            ops.iter()
                .all(|op| !op.ends_with(" a") && !op.ends_with(" b")),
            "{ops:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_lost_follow_is_told_under_the_messages() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![json!({"name": "a"})])).unwrap();
        send.send(Feed::Live(
            json!({"event": "accepted", "bot": "a", "turn": 1,
            "data": {}}),
        ))
        .unwrap();
        send.send(Feed::Down("fell behind the daemon".into()))
            .unwrap();
        view.drain();
        let text: Vec<String> = (view.card(60, 30).iter())
            .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(text.iter().any(|line| line.contains("you → a")));
        assert!(
            text.iter()
                .any(|line| line.contains("fell behind the daemon"))
        );
    }

    #[tokio::test]
    async fn an_agent_shows_the_state_tables_mark_for_what_it_is_doing() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead"}),
            json!({"name": "shop.login", "created_by": "shop.lead"}),
            json!({"name": "shop.cart", "created_by": "shop.lead"}),
        ]))
        .unwrap();
        send.send(Feed::Ready).unwrap();
        let live = |bot: &str, kind: &str, turn: i64, data: Value| {
            Feed::Live(json!({"event": kind, "bot": bot, "turn": turn, "data": data}))
        };
        for feed in [
            live("shop.lead", "accepted", 1, json!({})),
            live("shop.lead", "tool_started", 1, json!({"name": "ask"})),
            live(
                "shop.lead",
                "turn_finished",
                1,
                json!({"status": "completed"}),
            ),
            live(
                "shop.login",
                "accepted",
                2,
                json!({"from": {"bot": "shop.lead"}}),
            ),
            live(
                "shop.login",
                "approval_requested",
                2,
                json!({"calls": [{"call_id": "c1", "gates": ["manual"]}]}),
            ),
            live(
                "shop.cart",
                "accepted",
                3,
                json!({"from": {"bot": "shop.lead"}}),
            ),
            live(
                "shop.cart",
                "turn_finished",
                3,
                json!({"status": "failed", "error": "provider_error"}),
            ),
        ] {
            send.send(feed).unwrap();
        }
        view.drain();
        let state = |view: &View, name: &str| view.agents[view.index[name]].state();
        assert_eq!(state(&view, "shop.lead"), Some(State::NeedsYou));
        assert_eq!(state(&view, "shop.login"), Some(State::NeedsYou));
        assert_eq!(state(&view, "shop.cart"), Some(State::Failed));
        let shown = text(&view.card(100, 40));
        assert!(shown.contains("? shop lead"), "{shown}");
        assert!(shown.contains("✗ cart"), "{shown}");
        // A `?` just raised beats reversed, then holds still.
        // The compact list a small pane draws beats the same.
        let beating = |view: &mut View, cols: usize, rows: usize| {
            (view
                .card(cols, rows)
                .iter()
                .flat_map(|line| line.spans.iter()))
            .filter(|span| span.content.contains('?'))
            .filter(|span| span.style.add_modifier.contains(Modifier::REVERSED))
            .count()
        };
        assert_eq!(beating(&mut view, 100, 40), 2);
        assert_eq!(beating(&mut view, 50, 20), 2);
        for agent in &mut view.agents {
            agent.asked = agent.asked.map(|at| at - Duration::from_secs(2));
        }
        assert_eq!(beating(&mut view, 100, 40), 0);
        assert_eq!(beating(&mut view, 50, 20), 0);
        assert_eq!(
            text(&[view.footer(100)]),
            "  3 agents · ? 2 need you · ✗ 1 failed · 3 messages in the last minute"
        );

        // The call allowed, the agent works again; a new turn for what
        // failed starts afresh. What asked waits on the person still: the
        // person's words close its question only if its history, read
        // next, says they answered it.
        for feed in [
            live("shop.login", "tool_completed", 2, json!({"call_id": "c1"})),
            live("shop.cart", "accepted", 4, json!({})),
            live("shop.lead", "accepted", 5, json!({})),
            live(
                "shop.lead",
                "turn_finished",
                5,
                json!({"status": "failed", "error": "empty_completion"}),
            ),
        ] {
            send.send(feed).unwrap();
        }
        view.drain();
        assert_eq!(state(&view, "shop.login"), Some(State::Working));
        assert_eq!(state(&view, "shop.cart"), Some(State::Working));
        assert_eq!(state(&view, "shop.lead"), Some(State::NeedsYou));
        let lead = view.index["shop.lead"];
        view.agents[lead].waits.asked("shop.lead", Vec::new());
        assert_eq!(state(&view, "shop.lead"), None);
    }

    #[tokio::test]
    async fn a_question_of_an_agent_closed_does_not_need_the_person() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead"}),
            json!({"name": "shop.cart", "created_by": "shop.lead", "closed_ms": 1}),
            json!({"name": "shop.login", "created_by": "shop.lead"}),
        ]))
        .unwrap();
        let seen = || crate::needs::Seen {
            asks: Vec::from_iter(crate::asks::call(
                &crate::asks::id(2, "q1"),
                &json!({"question": "q1", "options": [{"label": "a"}]}),
            )),
            ..Default::default()
        };
        // Its lead closed the cart past the turn that asked; the login
        // still asks, as does the cart once a later turn opens it again.
        send.send(Feed::Asked(
            "shop.cart".into(),
            Some(4),
            Some(Box::new(seen().into())),
            false,
        ))
        .unwrap();
        send.send(Feed::Asked(
            "shop.login".into(),
            Some(4),
            Some(Box::new(seen().into())),
            false,
        ))
        .unwrap();
        view.drain();
        let state = |view: &View, name: &str| view.agents[view.index[name]].state();
        assert_ne!(state(&view, "shop.cart"), Some(State::NeedsYou));
        assert_eq!(state(&view, "shop.login"), Some(State::NeedsYou));
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead"}),
            json!({"name": "shop.cart", "created_by": "shop.lead", "last": {"turn": 6}}),
            json!({"name": "shop.login", "created_by": "shop.lead"}),
        ]))
        .unwrap();
        send.send(Feed::Asked(
            "shop.cart".into(),
            Some(6),
            Some(Box::new(seen().into())),
            false,
        ))
        .unwrap();
        view.drain();
        assert_eq!(state(&view, "shop.cart"), Some(State::NeedsYou));
        // Its lead closes the login at rest while the sky is open: the
        // live follow hears it, and its question no longer needs the person.
        assert!(LIVE.contains(&"closed"));
        let closed = json!({"event": "closed", "bot": "shop.login", "data": {}});
        send.send(Feed::Live(closed)).unwrap();
        view.drain();
        assert_ne!(state(&view, "shop.login"), Some(State::NeedsYou));
    }

    #[tokio::test]
    async fn what_needs_the_person_stays_until_they_answer_it() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![
            json!({"name": "shop.lead"}),
            json!({"name": "shop.login", "created_by": "shop.lead"}),
            json!({"name": "shop.cart", "created_by": "shop.lead", "running_turn": 7}),
            json!({"name": "shop.ops"}),
        ]))
        .unwrap();
        // Read when the view opened: a failed last turn, and a call that
        // already waited.
        send.send(Feed::Past(
            json!({"event": "turn_finished", "bot": "shop.ops",
            "turn": 1, "data": {"status": "failed", "error": "provider_error"}}),
        ))
        .unwrap();
        send.send(Feed::Held(vec![crate::needs::Held::new(
            "shop.cart",
            7,
            "c0",
        )]))
        .unwrap();
        let live = |bot: &str, kind: &str, turn: i64, data: Value| {
            Feed::Live(json!({"event": kind, "bot": bot, "turn": turn, "data": data}))
        };
        for feed in [
            live(
                "shop.login",
                "accepted",
                2,
                json!({"from": {"bot": "shop.lead"}}),
            ),
            live("shop.login", "tool_started", 2, json!({"name": "ask"})),
            live(
                "shop.login",
                "turn_finished",
                2,
                json!({"status": "completed"}),
            ),
            live(
                "shop.lead",
                "accepted",
                3,
                json!({"from": {"bot": "shop.ops"}}),
            ),
            live(
                "shop.lead",
                "approval_requested",
                3,
                json!({"calls": [{"call_id": "a", "gates": ["manual"]},
                    {"call_id": "b", "gates": ["manual"]}]}),
            ),
            live("shop.lead", "tool_completed", 3, json!({"call_id": "a"})),
            // A message from someone else is no answer to what it asked.
            live(
                "shop.login",
                "accepted",
                4,
                json!({"from": {"bot": "shop.ops"}}),
            ),
        ] {
            send.send(feed).unwrap();
        }
        view.drain();
        let state = |view: &View, name: &str| view.agents[view.index[name]].state();
        assert_eq!(state(&view, "shop.ops"), Some(State::Failed));
        assert_eq!(state(&view, "shop.cart"), Some(State::NeedsYou));
        assert_eq!(state(&view, "shop.lead"), Some(State::NeedsYou));
        assert_eq!(state(&view, "shop.login"), Some(State::NeedsYou));

        // The last call answered, the waiting one started; the lead that
        // made the task passes a word on, which answers nothing, as the
        // task's own window and /status read it: the person's own does.
        for feed in [
            live("shop.lead", "step_decided", 3, json!({"call_id": "b"})),
            live(
                "shop.cart",
                "tool_started",
                7,
                json!({"call_id": "c0", "name": "shell"}),
            ),
            live(
                "shop.login",
                "steered",
                4,
                json!({"from": {"bot": "shop.lead"}}),
            ),
        ] {
            send.send(feed).unwrap();
        }
        view.drain();
        assert_eq!(state(&view, "shop.lead"), Some(State::Working));
        assert_eq!(state(&view, "shop.cart"), Some(State::Working));
        assert_eq!(state(&view, "shop.login"), Some(State::NeedsYou));
        // The person's own words: open still, until its history, read at
        // once, says they answered it.
        send.send(live("shop.login", "steered", 4, json!({})))
            .unwrap();
        view.drain();
        assert_eq!(state(&view, "shop.login"), Some(State::NeedsYou));
        let login = view.index["shop.login"];
        view.agents[login].waits.asked("shop.login", Vec::new());
        assert_eq!(state(&view, "shop.login"), Some(State::Working));
    }

    #[tokio::test]
    async fn the_legend_takes_the_tickers_place() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![json!({"name": "shop.lead"})]))
            .unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        view.legend = true;
        let shown = text(&view.card(80, 30));
        assert!(
            shown.contains("⠛ working breathes  ? needs you  ✗ failed"),
            "{shown}"
        );
        assert!(shown.contains("⠤⠤ shell  ⡇ files  ⡁⢈ web"), "{shown}");
        assert!(!shown.contains("Catching up"), "{shown}");
        let listed = text(&view.card(40, 12));
        assert!(listed.contains("✦ just talked"), "{listed}");
        // Beside a wide sky, the legend and the counts take the chat log's
        // column.
        let wide = text(&view.card(140, 40));
        assert!(wide.contains("   working: it breathes"), "{wide}");
        assert!(wide.contains(" leads         1"), "{wide}");
        view.legend = false;
        assert!(text(&view.card(80, 30)).contains("Quiet. Messages light up here"));
    }

    #[tokio::test]
    async fn a_wide_sky_keeps_its_chat_log_beside_it_newest_last() {
        let (mut view, send) = view();
        send.send(Feed::Roll(vec![json!({"name": "a"}), json!({"name": "b"})]))
            .unwrap();
        send.send(Feed::Ready).unwrap();
        for turn in 1..=3 {
            send.send(Feed::Live(
                json!({"event": "accepted", "bot": "b", "turn": turn,
                "data": {"from": {"bot": "a"}}}),
            ))
            .unwrap();
            send.send(Feed::Live(
                json!({"event": "turn_finished", "bot": "b", "turn": turn,
                "data": {"status": "completed"}}),
            ))
            .unwrap();
        }
        send.send(Feed::Live(
            json!({"event": "accepted", "bot": "a", "turn": 9, "data": {}}),
        ))
        .unwrap();
        send.send(Feed::Live(
            json!({"event": "tool_started", "bot": "a", "turn": 9,
            "data": {"name": "ask"}}),
        ))
        .unwrap();
        view.drain();
        let rows: Vec<String> = view
            .card(140, 40)
            .iter()
            .map(|line| text(std::slice::from_ref(line)))
            .collect();
        assert_eq!(rows.len(), 40);
        // The newest at the bottom of the column, a blank under it, what
        // needs you in its hue.
        assert!(!rows[39].trim_end().ends_with("asks you"), "{:?}", rows[39]);
        assert!(rows[38].ends_with("? a asks you"), "{:?}", rows[38]);
        assert!(rows[37].ends_with("you → a"), "{:?}", rows[37]);
        assert!(rows[36].ends_with("a → b"), "{:?}", rows[36]);
        assert!(rows[0].trim().is_empty() || !rows[0].contains('→'));
        // Zen: the sky alone, and no names but what needs the person.
        view.zen = true;
        let zen = text(&view.card(140, 40));
        assert!(!zen.contains('→'), "{zen}");
        assert!(zen.contains("? a"), "{zen}");
        assert!(
            !zen.lines().any(|row| row.trim_end().ends_with(" b")),
            "{zen}"
        );
    }

    #[tokio::test]
    async fn a_small_pane_lists_the_agents_with_a_firefly_each() {
        let (mut view, send) = view();
        let mut bots = vec![json!({"name": "shop.lead"})];
        for n in 0..30 {
            bots.push(json!({"name": format!("shop.t{n}"), "created_by": "shop.lead"}));
        }
        send.send(Feed::Roll(bots)).unwrap();
        send.send(Feed::Ready).unwrap();
        send.send(Feed::Live(
            json!({"event": "accepted", "bot": "shop.t29", "turn": 1,
            "data": {"from": {"bot": "shop.lead"}}}),
        ))
        .unwrap();
        view.drain();
        let shown = text(&view.card(50, 20));
        let rows: Vec<&str> = shown.lines().collect();
        // No braille: a list, the lead first, its agents under it.
        assert!(
            !shown
                .chars()
                .any(|c| ('\u{2801}'..='\u{28ff}').contains(&c)),
            "{shown}"
        );
        assert!(rows[0].contains("shop lead"), "{shown}");
        // The one at work is kept though it is last, and says who told it.
        assert!(
            rows.iter().any(|row| row.starts_with("●")
                && row.contains("t29")
                && row.contains("from shop lead")),
            "{shown}"
        );
        assert!(
            shown.contains(" more") && !shown.contains("quiet"),
            "{shown}"
        );
        assert!(rows.len() <= 20, "{shown}");
    }

    #[test]
    fn labels_name_leads_by_their_project() {
        assert_eq!(short("shop.lead"), "shop lead");
        assert_eq!(short("shop.lead.billing"), "shop lead billing");
        assert_eq!(short("shop.fix-login"), "fix-login");
        assert_eq!(short("solo"), "solo");
    }

    #[test]
    fn a_hint_wraps_in_a_narrow_column() {
        let lines = wrapped("Quiet. Messages light up here as they go.", 20);
        assert_eq!(lines, ["Quiet. Messages", "light up here as", "they go."]);
        assert_eq!(wrapped("Catching", 5), ["Catc…"]);
    }

    #[test]
    fn braille_dots_land_in_their_cells() {
        let mut sky = Sky::new(2, 1);
        sky.plot(0.0, 0.0, Ink::Plain);
        sky.plot(3.0, 3.0, Ink::Color(NEEDS, true));
        let lines = sky.lines();
        assert_eq!(text(&lines), "⠁⢀");
        assert_eq!(lines[0].spans[1].style.fg, Some(NEEDS));
    }
}

#[cfg(test)]
mod scale {
    use super::*;

    /// Frame times at scale: `cargo test -p sonny --release scale -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore]
    async fn frame_times_at_scale() {
        for count in [30usize, 300, 3_000, 10_000] {
            let (send, feed) = Feeder::new();
            let mut view = View::with(PathBuf::new(), feed, tokio::spawn(async {}));
            let projects = (count / 30).max(1);
            let mut bots = Vec::new();
            for p in 0..projects {
                bots.push(json!({"name": format!("p{p}.lead"), "bot_id": p * 1000 + 1}));
            }
            for n in 0..count - projects {
                let p = n % projects;
                bots.push(
                    json!({"name": format!("p{p}.a{n}"), "created_by": format!("p{p}.lead"),
                    "bot_id": p * 1000 + 2 + n, "running_turn": (n % 4 == 0).then_some(1)}),
                );
            }
            send.send(Feed::Roll(bots)).unwrap();
            send.send(Feed::Ready).unwrap();
            for n in 0..200 {
                let (p, q) = (n % projects, (n * 7) % (count - projects));
                let event = json!({"cursor": n + 1, "event": "accepted", "bot": format!("p{}.a{q}", q % projects),
                    "turn": 2, "data": {"from": {"bot": format!("p{p}.lead")}}});
                send.send(Feed::Live(event)).unwrap();
            }
            view.drain();
            let start = Instant::now();
            view.card(200, 56);
            let first = start.elapsed();
            let start = Instant::now();
            for _ in 0..20 {
                view.drain();
                view.card(200, 56);
            }
            let frame = start.elapsed() / 20;
            let start = Instant::now();
            view.card(50, 20);
            let list = start.elapsed();
            eprintln!(
                "{count:>6} agents: first frame {first:?}, then {frame:?} a frame; list {list:?}"
            );
        }
    }

    /// One lead with thousands of agents, the sky centred on it: `cargo
    /// test -p sonny --release a_crowd_round -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore]
    async fn a_crowd_round_its_lead_lays_out_fast() {
        for count in [1_000usize, 10_000, 30_000] {
            let (send, feed) = Feeder::new();
            let mut view = View::with(PathBuf::new(), feed, tokio::spawn(async {}));
            let mut bots = vec![json!({"name": "p.lead", "bot_id": 1})];
            for n in 0..count {
                bots.push(json!({"name": format!("p.a{n}"), "created_by": "p.lead",
                    "bot_id": 2 + n}));
            }
            send.send(Feed::Roll(bots)).unwrap();
            send.send(Feed::Ready).unwrap();
            view.drain();
            view.centre = Some("p.lead".to_owned());
            let start = Instant::now();
            view.card(200, 56);
            eprintln!(
                "{count:>6} agents round one lead: first frame {:?}",
                start.elapsed()
            );
        }
    }

    /// The sky opened on a running daemon: `SKY_SOCKET=... cargo test -p
    /// sonny --release open_on_a_daemon -- --ignored --nocapture`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn open_on_a_daemon() {
        let socket = PathBuf::from(std::env::var("SKY_SOCKET").unwrap());
        let base = rss_kib();
        let start = Instant::now();
        let mut view = View::open(socket.clone(), PathBuf::new());
        let mut most = 0;
        while view.opening() && start.elapsed() < Duration::from_secs(600) {
            most = most.max(view.feed.len());
            view.drain();
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        eprintln!(
            "open: {} agents drawn at {:?}; feed peak {most}; rss +{} KiB",
            view.agents.len(),
            start.elapsed(),
            rss_kib().saturating_sub(base)
        );
        let start = Instant::now();
        view.replay(Some(wall_ms() - 3_600_000));
        while !view.replay.as_ref().is_some_and(|r| r.ready)
            && start.elapsed() < Duration::from_secs(600)
        {
            view.drain();
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        eprintln!("replay of the last hour ready in {:?}", start.elapsed());
    }

    /// Resident memory now, in KiB, what was freed given back first so
    /// this counts what is held; none where it can't be read.
    #[cfg(target_os = "linux")]
    fn rss_kib() -> usize {
        // SAFETY: malloc_trim only returns free heap pages to the system.
        unsafe { libc::malloc_trim(0) };
        std::fs::read_to_string("/proc/self/statm")
            .ok()
            .and_then(|s| {
                let mut pages = s.split_whitespace().skip(1).map(str::parse::<usize>);
                let resident = pages.next()?.ok()?;
                let file = pages.next()?.ok()?;
                // SKY_ANON: only the heap and stack, not the program's own pages.
                Some(if std::env::var_os("SKY_ANON").is_some() {
                    resident - file
                } else {
                    resident
                })
            })
            .map_or(0, |pages| pages * 4)
    }

    #[cfg(not(target_os = "linux"))]
    fn rss_kib() -> usize {
        0
    }

    /// Tenths of the tasks done, as `SKY_DONE` says: 6 is six in ten,
    /// as a fleet that has run for weeks.
    fn done_tenths() -> usize {
        std::env::var("SKY_DONE")
            .ok()
            .and_then(|n| n.parse().ok())
            .unwrap_or(0)
    }

    /// Whether task `n` is done, closed before the sky opened.
    fn done(n: usize) -> bool {
        n % 10 < done_tenths()
    }

    fn fleet(count: usize) -> (Vec<Value>, usize) {
        let projects = (count / 100).max(1);
        let mut bots = Vec::new();
        for p in 0..projects {
            bots.push(
                json!({"name": format!("p{p}.lead"), "bot_id": p + 1, "model": "gpt-6.1-sol"}),
            );
        }
        for n in 0..count - projects {
            let p = n % projects;
            bots.push(
                json!({"name": format!("p{p}.task-{n}"), "created_by": format!("p{p}.lead"),
                "created_by_id": p + 1, "bot_id": 100_000 + n, "model": "gpt-6.1-sol",
                "running_turn": (n % 4 == 0 && !done(n)).then_some(1),
                "closed_ms": done(n).then_some(1_000)}),
            );
        }
        (bots, projects)
    }

    /// One live event of a busy fleet: a lead tells a task, the task
    /// works (tool calls), its turn ends.
    fn busy(n: usize, count: usize, projects: usize) -> Value {
        // Only open tasks are told and work: the done stay done.
        let tasks = count - projects;
        let open = 10 - done_tenths();
        let k = (n * 7919) % (tasks * open / 10).max(1);
        let task = ((k / open) * 10 + done_tenths() + k % open).min(tasks - 1);
        let p = task % projects;
        let bot = format!("p{p}.task-{task}");
        let turn = 2 + (n / count) as i64;
        let (event, data) = match n % 8 {
            0 => (
                "accepted",
                json!({"from": {"bot": format!("p{p}.lead"), "bot_id": p + 1}}),
            ),
            1 | 3 | 5 => (
                "tool_started",
                json!({"name": "shell", "call_id": format!("c{n}")}),
            ),
            2 | 4 | 6 => (
                "tool_completed",
                json!({"name": "shell", "call_id": format!("c{}", n - 1)}),
            ),
            _ => ("turn_finished", json!({"status": "completed"})),
        };
        json!({"cursor": n + 1, "event": event, "bot": bot, "turn": turn, "data": data,
            "written_ms": wall_ms()})
    }

    fn pct(mut times: Vec<Duration>, p: usize) -> Duration {
        times.sort();
        times[(times.len() * p / 100).min(times.len() - 1)]
    }

    /// The sky at fleet scale, one size a run so memory is its own:
    /// `SKY_AGENTS=10000 cargo test -p sonny --release fleet_profile -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore]
    async fn fleet_profile() {
        let count: usize = std::env::var("SKY_AGENTS")
            .ok()
            .and_then(|n| n.parse().ok())
            .unwrap_or(1_000);
        let events: usize = std::env::var("SKY_EVENTS")
            .ok()
            .and_then(|n| n.parse().ok())
            .unwrap_or(200_000);
        let base = rss_kib();
        let (send, feed) = Feeder::new();
        let mut view = View::with(PathBuf::new(), feed, tokio::spawn(async {}));
        let (bots, projects) = fleet(count);
        // Who told whom before: a past of accepted turns.
        for n in 0..count * 2 {
            let mut event = busy(n * 8, count, projects);
            event["written_ms"] = json!(wall_ms() - 1_000);
            send.send(Feed::Past(event)).unwrap();
        }
        send.send(Feed::Roll(bots)).unwrap();
        send.send(Feed::Ready).unwrap();
        let start = Instant::now();
        while !view.feed.is_empty() {
            view.drain();
        }
        let seated = start.elapsed();
        let start = Instant::now();
        view.card(200, 56);
        let first = start.elapsed();
        let after_open = rss_kib();
        // Live: as many events as the follow can bring, drained whole.
        let mut drained = Duration::ZERO;
        for chunk in 0..events / 1000 {
            for n in chunk * 1000..(chunk + 1) * 1000 {
                send.send(Feed::Live(busy(n, count, projects))).unwrap();
            }
            let start = Instant::now();
            while !view.feed.is_empty() {
                view.drain();
            }
            drained += start.elapsed();
        }
        // Steady: each frame some events, then the frame.
        let per_frame = count / 20;
        let (mut drains, mut frames) = (Vec::new(), Vec::new());
        for f in 0..200 {
            for n in 0..per_frame {
                send.send(Feed::Live(busy(
                    events + f * per_frame + n,
                    count,
                    projects,
                )))
                .unwrap();
            }
            let start = Instant::now();
            while !view.feed.is_empty() {
                view.drain();
            }
            drains.push(start.elapsed());
            let start = Instant::now();
            view.card(200, 56);
            frames.push(start.elapsed());
        }
        let start = Instant::now();
        view.card(50, 20);
        let list = start.elapsed();
        let live_rss = rss_kib();
        // A replay's tape, full, with the view let go first.
        drop(view);
        let live_gone = rss_kib();
        let mut replay = Replay::new(
            wall_ms() - 3_600_000,
            std::path::Path::new("/tmp/agent.sock"),
        );
        let start = Instant::now();
        for n in 0..TAPE + TAPE / 20 {
            replay.keep(slim(busy(n, count, projects)));
        }
        let taped = start.elapsed();
        let tape_rss = rss_kib();
        eprintln!("SKY {count} agents ({projects} projects)");
        eprintln!(
            "  open: seat+past {seated:?}, first frame {first:?}, rss +{} KiB",
            after_open.saturating_sub(base)
        );
        eprintln!(
            "  live: {events} events drained in {drained:?} = {:.2} us/event",
            drained.as_secs_f64() * 1e6 / events as f64
        );
        eprintln!(
            "  steady ({per_frame} events/frame): drain p50 {:?} p95 {:?}; card p50 {:?} p95 {:?}; list {list:?}",
            pct(drains.clone(), 50),
            pct(drains, 95),
            pct(frames.clone(), 50),
            pct(frames, 95)
        );
        eprintln!(
            "  rss after live {} KiB (+{} since open)",
            live_rss.saturating_sub(base),
            live_rss.saturating_sub(after_open)
        );
        eprintln!(
            "  tape: {} events kept in {taped:?}, {} on tape, rss +{} KiB",
            TAPE + TAPE / 20,
            replay.tape.len(),
            tape_rss as i64 - live_gone as i64
        );
        drop(replay);
    }

    #[tokio::test]
    async fn sky_moving_is_false_at_rest_and_true_while_animating() {
        let (send, feed) = Feeder::new();
        let mut view = View::with(PathBuf::new(), feed, tokio::spawn(std::future::pending()));
        // Keep the test deterministic: do not depend on any ambient haiku on
        // disk or spawn async background haiku/schedule reads from card().
        view.verse = None;
        view.reading = true;
        view.booking = true;
        let now = Instant::now();
        // Opening until Ready lands.
        assert!(view.moving(now));
        send.send(Feed::Roll(vec![json!({"name": "shop.lead", "model": "m"})]))
            .unwrap();
        send.send(Feed::Ready).unwrap();
        view.drain();
        // Settle initial layout glide by advancing `now` past GLIDE.
        view.card(80, 24);
        let settled = Instant::now() + GLIDE + Duration::from_secs(5);
        assert!(
            !view.moving(settled),
            "idle sky must not claim to be moving"
        );

        // An active glide animates until GLIDE elapses.
        view.moved = Some(settled);
        assert!(view.moving(settled));
        assert!(!view.moving(settled + GLIDE));

        // A running agent breathes continuously.
        view.agents[0].running = Some(1);
        assert!(view.moving(settled + GLIDE));
        view.agents[0].running = None;
        assert!(!view.moving(settled + GLIDE));

        // A commons ripple animates until RIPPLE elapses.
        view.agents[0].ripple = Some((settled, 0.4));
        assert!(view.moving(settled));
        assert!(!view.moving(settled + RIPPLE));
    }
}
