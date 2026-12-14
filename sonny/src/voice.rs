//! `/voice`: talking with the window's agent, as Codex's `/voice` has the
//! person talk with its agent. A voice model (Nova Sonic, or OpenAI's
//! GPT-Live) listens and talks with the person. When the person asks for
//! something, it calls `send` (GPT-Live delegates, which the helper tells
//! as `send`), which gives the agent the person's own words, as heard,
//! the same as typing them would. The agent's replies, questions and
//! waiting approvals go to the voice model as text, and it says the gist.
//!
//! The audio, echo cancellation and the model's stream live in a helper,
//! `sonny-voice session`, as Codex keeps its own in `codex-voice-host`.
//! The window trades only small frames with it over its stdin and
//! stdout: each a big-endian u32 length, then one JSON object tagged by
//! `type` (the interface the helper and the window agreed, 2026-12-05).
//! So the window's keys and drawing never touch audio, nothing runs
//! while voice is off, and a helper that dies takes nothing down with it.
//! Past final words and states, the helper tells the window two levels
//! for the footer's meter, only as they change (Rulebook, Voice, 5 Dec).
use ratatui::style::{Color, Stylize};
use ratatui::text::Span;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::sync::mpsc;

/// The helper's program, found beside Sonny's own, else on `PATH`.
pub const HELPER: &str = "sonny-voice";

/// The interface's version, which the helper checks.
pub const PROTOCOL: u64 = 2;

/// The largest frame either side sends.
const MOST: usize = 1 << 20;

/// The regions Nova Sonic runs in, which a refused region's notice names.
pub const REGIONS: &str = "us-east-1, us-west-2, eu-north-1 or ap-northeast-1";

/// What the voice model is told as Sonny ships it, a profile for each
/// model, as their tools differ: `voice` for Nova Sonic, `gpt-live` for
/// GPT-Live. Each is written to the person's `~/.agents/voice/NAME.md` to
/// edit, and replaced by a folder's `.agents/voice/NAME.md`. They are the
/// voice model's, never an agent's, so they are kept apart from
/// `.agents/agents`, where agents find the roles they can start others
/// in. `[sonny.voice] profile` may name another file there.
pub const PROFILES: [(&str, &str); 2] = [
    ("voice", include_str!("../voice/voice.md")),
    ("gpt-live", include_str!("../voice/gpt-live.md")),
];

/// Where voice profiles are kept, under a folder's or the person's
/// `.agents`.
const FOLDER: &str = "voice";

/// The profile `name`'s text for a window in `dir`: the folder's file,
/// else the person's, else Sonny's own `voice`; its front matter left out,
/// and the person's first name in place of `{{ user_first_name }}`, as
/// Codex fills its own.
pub fn instructions(dir: &Path, name: &str) -> Result<String, String> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let text = instructions_in(dir, home.as_deref(), name)?;
    Ok(text.replace("{{ user_first_name }}", &first_name()))
}

/// The person's first name as Codex finds it: the first word of their
/// account's full name, else of its user name, else "there".
fn first_name() -> String {
    let (full, user) = account_names();
    [full, user]
        .into_iter()
        .flatten()
        .find_map(|name| name.split_whitespace().next().map(str::to_owned))
        .unwrap_or_else(|| "there".into())
}

/// This account's full name (its GECOS field up to the first comma) and
/// user name, as the system's user database has them.
fn account_names() -> (Option<String>, Option<String>) {
    // SAFETY: `passwd` is plain data, all zeros a valid empty entry.
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    let mut buffer = vec![0 as libc::c_char; 16 * 1024];
    // SAFETY: every pointer is to memory this call owns, sized as passed.
    let code = unsafe {
        libc::getpwuid_r(
            libc::geteuid(),
            &mut entry,
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut found,
        )
    };
    if code != 0 || found.is_null() {
        return (None, None);
    }
    let text = |field: *const libc::c_char| {
        (!field.is_null()).then(|| {
            // SAFETY: the entry's fields point into `buffer`, NUL-ended.
            unsafe { std::ffi::CStr::from_ptr(field) }
                .to_string_lossy()
                .into_owned()
        })
    };
    let full = text(entry.pw_gecos).map(|gecos| gecos.split(',').next().unwrap_or("").to_owned());
    (full, text(entry.pw_name))
}

fn instructions_in(dir: &Path, home: Option<&Path>, name: &str) -> Result<String, String> {
    let file = format!("{name}.md");
    let places = std::iter::once(dir).chain(home);
    let hidden = agent_client::hidden::known();
    for place in places {
        let path = place.join(".agents").join(FOLDER).join(&file);
        match read_profile(&path, &hidden, true) {
            Ok(text) => {
                return Ok(agent_client::policy::front_matter(&text)
                    .1
                    .trim()
                    .to_owned());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("✗ voice can't read {}: {error}", path.display())),
        }
    }
    match PROFILES.iter().find(|(shipped, _)| *shipped == name) {
        Some((_, text)) => Ok(agent_client::policy::front_matter(text).1.trim().to_owned()),
        None => Err(format!("✗ there is no voice profile {name}")),
    }
}

/// The most a voice profile may hold.
const PROFILE_MOST: u64 = 64 * 1024;

/// The profile at `path`, read as agents' instructions files are: a
/// regular file, opened without waiting, judged by the file opened and
/// not the path, so no link reaches a folder kept from agents (`hidden`,
/// `~/.agent/keys` among them), and at most [`PROFILE_MOST`] bytes. What
/// it says goes to the voice model, outside any sandbox. While checking
/// a file the installer may replace, even the final link is left alone.
fn read_profile(path: &Path, hidden: &[PathBuf], follow: bool) -> std::io::Result<String> {
    use std::os::unix::fs::OpenOptionsExt;
    let link = if follow { 0 } else { libc::O_NOFOLLOW };
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | link)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("it is not a regular file"));
    }
    if agent_client::hidden::holds(hidden, &file) {
        return Err(std::io::Error::other("it is kept unreadable from agents"));
    }
    let mut text = String::new();
    file.take(PROFILE_MOST + 1).read_to_string(&mut text)?;
    if text.len() as u64 > PROFILE_MOST {
        return Err(std::io::Error::other("it is larger than 64 KiB"));
    }
    Ok(text)
}

/// Each of [`PROFILES`] as `~/.agents/voice/NAME.md`, written at each
/// start when it is missing or still holds what Sonny last wrote there:
/// never over the person's edits, and again once they delete it.
pub fn install() {
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        for (name, text) in PROFILES {
            install_in(&home, name, text);
        }
    }
}

fn install_in(home: &Path, name: &str, text: &str) -> Option<()> {
    let path = home.join(".agents").join(FOLDER).join(format!("{name}.md"));
    let record = home.join(".agent/sonny/voice-profiles").join(name);
    let now = match read_profile(&path, &[], false) {
        Ok(now) => Some(now),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return None,
    };
    if now.as_deref() == Some(text) {
        return Some(());
    }
    let ours = now.is_none_or(|now| {
        read_profile(&record, &[], false)
            .is_ok_and(|key| key.trim() == crate::project::fingerprint(&now))
    });
    if !ours {
        return None;
    }
    std::fs::create_dir_all(path.parent()?).ok()?;
    agent_client::files::replace_mode(&path, text.as_bytes(), 0o644).ok()?;
    std::fs::create_dir_all(record.parent()?).ok()?;
    let noted = format!("{}\n", crate::project::fingerprint(text));
    agent_client::files::replace_mode(&record, noted.as_bytes(), 0o644).ok()
}

/// The voice model's tools: Nova Sonic's two, Codex's own
/// (codex-rs/codex-api/src/endpoint/realtime_websocket/methods_v2.rs) in
/// its words, and none for GPT-Live, which takes no tools and delegates
/// instead, as Codex runs it. `send` takes no words: the window gives
/// the agent the person's own, as heard since the last call. There is no
/// stop: Esc still stops a turn.
pub fn tools(config: &agent_client::config::Voice) -> Value {
    if config.live() {
        return json!([]);
    }
    json!([
        {
            "name": SEND,
            "description": "Send a user request to the agent. Use this as the default action. It passes along the user's own words, as heard since your last call. If the agent is idle, this starts a new task and returns the final result to the user. If the agent is already working on a task, this sends the request as guidance to steer that previous task. If the user asks to do something next, later, after this, or once current work finishes, call this tool so the work is actually queued instead of merely promising to do it later.",
            "input_schema": {"type": "object", "properties": {}, "additionalProperties": false},
        },
        {
            "name": SILENT,
            "description": "Call this when the best response is to say nothing. Use it instead of speaking after hidden system/control messages, or whenever acknowledging aloud would be distracting. This tool has no user-visible effect.",
            "input_schema": {"type": "object", "properties": {}, "additionalProperties": false},
        },
    ])
}

pub const SEND: &str = "send";
pub const SILENT: &str = "stay_silent";

/// What the helper says its voice is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Connecting,
    /// The system asks the person for the mic, and the voice waits on them.
    Asking,
    Listening,
    Speaking,
    Muted,
}

impl State {
    fn of(state: &str) -> Option<State> {
        Some(match state {
            "connecting" => State::Connecting,
            "asking" => State::Asking,
            "listening" => State::Listening,
            "speaking" => State::Speaking,
            "muted" => State::Muted,
            _ => return None,
        })
    }

    /// As the footer says it while the microphone is shut: `starting`
    /// until it is ready. Open, the meter says it, and no word.
    pub fn word(self) -> Option<&'static str> {
        match self {
            State::Connecting => Some("starting"),
            State::Asking => Some("waiting for mic permission"),
            State::Muted => Some("muted"),
            State::Listening | State::Speaking => None,
        }
    }

    /// Whether the microphone is open: the footer draws the meter.
    pub fn open(self) -> bool {
        matches!(self, State::Listening | State::Speaking)
    }

    /// Whether it waits on the person: the footer says so in yellow, as
    /// it does whatever else needs them.
    pub fn needs_person(self) -> bool {
        self == State::Asking
    }
}

/// How many cells the meter has, and how long each is: Codex's width
/// and rate.
pub const CELLS: usize = 6;
pub const SLICE: std::time::Duration = std::time::Duration::from_millis(100);

/// The bars, by height.
const BARS: [&str; 8] = ["▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];

/// What the helper last said of one slice: what the microphone heard
/// and the voice's speech as played, each a height from 0 to 7.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Levels {
    pub mic: u8,
    pub voice: u8,
}

/// One cell of the meter: a bar, and whose sound it was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    pub height: u8,
    /// The microphone's (`you`), else the voice's (`agents`).
    pub yours: bool,
}

impl Cell {
    /// No sound: a flat bar in `you`, so an open microphone always has
    /// its hue.
    pub const SILENT: Cell = Cell {
        height: 0,
        yours: true,
    };

    /// A slice's cell: the microphone's where it heard anything, even
    /// with the voice sounding too, as the moment the person talks over
    /// the voice is the one they must see it hears them.
    pub fn of(levels: Levels) -> Cell {
        match levels {
            Levels { mic: 0, voice: 0 } => Cell::SILENT,
            Levels { mic: 0, voice } => Cell {
                height: voice.min(7),
                yours: false,
            },
            Levels { mic, .. } => Cell {
                height: mic.min(7),
                yours: true,
            },
        }
    }

    pub fn span(self) -> Span<'static> {
        let bar = Span::raw(BARS[usize::from(self.height.min(7))]);
        match self.yours {
            true => bar.fg(Color::Magenta),
            false => bar.fg(Color::Blue),
        }
    }
}

/// The footer's meter: six cells, the newest on the right, one a tenth
/// of a second. The helper tells each slice's levels as they change, so
/// each told is a cell, drawn as it comes; a slice not told is the last
/// levels again, drawn by the window's own clock. That clock waits half a
/// slice more after each told, so a told a little late is never drawn
/// twice. It moves only with sound: once every cell is what the last
/// levels draw, it waits for the next.
#[derive(Debug)]
pub struct Meter {
    pub cells: [Cell; CELLS],
    /// The levels last told.
    latest: Levels,
    /// When the next cell is due; none while the meter waits.
    due: Option<std::time::Instant>,
}

impl Default for Meter {
    fn default() -> Self {
        Meter {
            cells: [Cell::SILENT; CELLS],
            latest: Levels::default(),
            due: None,
        }
    }
}

impl Meter {
    /// The helper told a slice's levels at `now`: its cell, drawn.
    pub fn told(&mut self, levels: Levels, now: std::time::Instant) {
        self.latest = levels;
        self.push();
        self.due = (!self.still()).then(|| now + SLICE * 3 / 2);
    }

    /// Whether every cell is what the last levels draw: nothing moves.
    fn still(&self) -> bool {
        self.cells.iter().all(|cell| *cell == Cell::of(self.latest))
    }

    /// When the next cell is due, if the meter moves.
    pub fn due(&self) -> Option<std::time::Instant> {
        self.due
    }

    /// The cells due by `now`, drawn: whether any was.
    pub fn advance(&mut self, now: std::time::Instant) -> bool {
        let mut moved = false;
        for _ in 0..CELLS {
            match self.due {
                Some(at) if at <= now => {
                    self.push();
                    moved = true;
                    self.due = (!self.still()).then_some(at + SLICE);
                }
                _ => break,
            }
        }
        // Far behind (the window was busy): on from now.
        if let Some(at) = self.due
            && at <= now
        {
            self.due = Some(now + SLICE);
        }
        moved
    }

    fn push(&mut self) {
        self.cells.rotate_left(1);
        self.cells[CELLS - 1] = Cell::of(self.latest);
    }

    pub fn spans(&self) -> impl Iterator<Item = Span<'static>> + '_ {
        self.cells.iter().map(|cell| cell.span())
    }
}

/// A frame from the helper, read.
#[derive(Debug, PartialEq)]
pub enum Came {
    State(State),
    /// The meter's levels.
    Levels(Levels),
    /// What the person said, final.
    Heard(String),
    /// What the voice said, final: not drawn.
    Said,
    Tool {
        id: String,
        name: String,
    },
    /// Nova Sonic's next connection is opening to continue the talk: it
    /// wants the agent's conversation as it stands.
    Background,
    ScreenReady(u64),
    Error {
        code: String,
        detail: String,
    },
    /// The session is over: `stopped`, `moved` (with the agent of the
    /// window that took the microphone, when the helper knows it) or
    /// `error`; `gone` when the helper went without saying so.
    Ended(String, Option<String>),
}

/// `frame` read: none for a frame of a kind the window doesn't take.
fn came(frame: &Value) -> Option<Came> {
    let field = |key: &str| frame[key].as_str().unwrap_or_default().to_owned();
    Some(match frame["type"].as_str()? {
        "state" => Came::State(State::of(frame["state"].as_str()?)?),
        "heard" => Came::Heard(field("text")),
        "said" => Came::Said,
        "levels" => {
            let level = |key: &str| frame[key].as_u64().map_or(0, |n| n.min(7) as u8);
            Came::Levels(Levels {
                mic: level("mic"),
                voice: level("voice"),
            })
        }
        "tool" => Came::Tool {
            id: field("id"),
            name: field("name"),
        },
        "background" => Came::Background,
        "screen_ready" => Came::ScreenReady(frame["serial"].as_u64()?),
        "error" => Came::Error {
            code: field("code"),
            detail: field("detail"),
        },
        "ended" => Came::Ended(
            field("reason"),
            frame["to"]
                .as_str()
                .filter(|to| !to.is_empty())
                .map(str::to_owned),
        ),
        _ => return None,
    })
}

/// `value` as a frame: its length, big-endian, then its JSON.
pub fn frame(value: &Value) -> Vec<u8> {
    let body = value.to_string().into_bytes();
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    out
}

/// The next frame from `from`: none at its end, or at a frame that is
/// too big or no JSON object, after which nothing more is read.
pub fn read_frame(from: &mut impl Read) -> Option<Value> {
    let mut length = [0; 4];
    from.read_exact(&mut length).ok()?;
    let length = u32::from_be_bytes(length) as usize;
    if length > MOST {
        return None;
    }
    let mut body = vec![0; length];
    from.read_exact(&mut body).ok()?;
    serde_json::from_slice::<Value>(&body)
        .ok()
        .filter(Value::is_object)
}

/// The most of the window's history read for the voice model: enough for
/// its newest turns, past long tool output.
pub const HISTORY_BYTES: usize = 200 * 1024;

/// The voice model's background, as Codex builds its startup context
/// (codex-rs/core/src/realtime_context.rs): the current thread's newest
/// turns in at most 1,200 tokens, each turn at most 300, counted at four
/// bytes a token and cut in the middle.
const THREAD_TOKENS: usize = 1_200;
const TURN_TOKENS: usize = 300;
const BYTES_PER_TOKEN: usize = 4;

/// The conversation in history `entries`, oldest first, as the voice
/// model's background: the person's messages, the agent's replies and
/// other agents' messages only, no tool calls or results, as Codex gives
/// its voice model; empty when there are none.
pub fn context(entries: &[Value]) -> String {
    let mut turns: Vec<(Vec<String>, Vec<String>)> = Vec::new();
    let mut turn: (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    for entry in entries.iter().filter(|entry| entry["stop_note"] != true) {
        for item in crate::responses(&entry["item"]) {
            let text = crate::text(&item).trim().to_owned();
            if item["type"].as_str().is_some_and(|kind| kind != "message") || text.is_empty() {
                continue;
            }
            let from = crate::transcript::sender(
                entry["from"]["bot"].as_str(),
                entry["origin"].as_str(),
                entry["person"].as_str(),
            );
            let started = !turn.0.is_empty() || !turn.1.is_empty();
            match (item["role"].as_str(), from) {
                // Each of the person's messages starts a turn.
                (Some("user"), None) => {
                    if started {
                        turns.push(std::mem::take(&mut turn));
                    }
                    turn.0.push(text);
                }
                // Another sender's words go on the agent's side of the
                // turn they come in, as Codex tells its messages from
                // other agents; before the person's first message, none.
                (Some("user"), Some(from)) if started => {
                    turn.1.push(format!("Agent message from {from}:\n{text}"))
                }
                (Some("assistant"), _) if started => turn.1.push(text),
                _ => {}
            }
        }
    }
    if !turn.0.is_empty() || !turn.1.is_empty() {
        turns.push(turn);
    }
    if turns.is_empty() {
        return String::new();
    }
    let mut lines = vec![
        "Most recent user/assistant turns from this exact thread. Use them for continuity when responding."
            .to_owned(),
    ];
    let mut left = THREAD_TOKENS.saturating_sub(tokens(&lines[0]));
    for (index, (user, assistant)) in turns.into_iter().rev().enumerate() {
        if left == 0 {
            break;
        }
        let mut told = vec![match index {
            0 => "### Latest turn".to_owned(),
            n => format!("### Previous turn {n}"),
        }];
        if !user.is_empty() {
            told.push("User:".to_owned());
            told.push(user.join("\n\n"));
        }
        if !assistant.is_empty() {
            told.push(String::new());
            told.push("Assistant:".to_owned());
            told.push(assistant.join("\n\n"));
        }
        let told = within(&told.join("\n"), TURN_TOKENS.min(left));
        if told.is_empty() {
            continue;
        }
        left = left.saturating_sub(tokens(&told));
        lines.push(String::new());
        lines.push(told);
    }
    let heading = "## Current Thread\n";
    let body = within(
        &lines.join("\n"),
        THREAD_TOKENS.saturating_sub(tokens(heading)),
    );
    format!(
        "<startup_context>\nStartup context from Sonny.\nThis is background context about the conversation so far. It may be incomplete or stale. Use it to inform responses, and do not repeat it back unless relevant.\n\n{heading}{body}\n</startup_context>"
    )
}

/// `text`'s tokens as Codex counts them: four bytes each.
/// The longest answer the voice is told to say, in tokens, as Codex's
/// `MAX_SPEAKABLE_FINAL_TOKENS`: a longer one is left to be read.
const SPEAKABLE_TOKENS: usize = 990;

/// Whether `reply` is short enough for the voice to say.
pub fn speakable(reply: &str) -> bool {
    tokens(reply) <= SPEAKABLE_TOKENS
}

fn tokens(text: &str) -> usize {
    text.len().div_ceil(BYTES_PER_TOKEN)
}

/// `text` in at most `budget` tokens, its middle taken out and a note
/// of how much in its place, the note counted too, as Codex cuts each
/// turn.
fn within(text: &str, budget: usize) -> String {
    let mut keep = budget;
    loop {
        let cut = cut_middle(text, keep);
        if tokens(&cut) <= budget {
            return cut;
        }
        let over = tokens(&cut) - budget;
        if keep == 0 {
            return String::new();
        }
        keep = keep.saturating_sub(over.max(1));
    }
}

/// `text` with its middle taken out so that its ends keep `tokens`, and a
/// note of the tokens taken in its place.
fn cut_middle(text: &str, tokens: usize) -> String {
    let most = tokens * BYTES_PER_TOKEN;
    if text.len() <= most {
        return text.to_owned();
    }
    let head = text.floor_char_boundary(most / 2);
    let tail = text.ceil_char_boundary(text.len() - (most - most / 2));
    let taken = (text.len() - most).div_ceil(BYTES_PER_TOKEN);
    format!(
        "{}…{taken} tokens truncated…{}",
        &text[..head],
        &text[tail..]
    )
}

/// What `/voice` starts with, from `[sonny.voice]`: the voice model told
/// `instructions`, in a window that shows the agent `name`, hearing and
/// speaking through `audio` ([`crate::link::voice::audio`]).
pub fn start_frame(
    config: &agent_client::config::Voice,
    instructions: &str,
    audio: &Value,
    name: &str,
) -> Value {
    json!({
        "type": "start",
        "protocol": PROTOCOL,
        "model": config.model,
        "region": config.region,
        "voice": config.voice(),
        "silence": config.silence,
        "name": name,
        "microphone": config.microphone,
        "speaker": config.speaker,
        "instructions": instructions,
        "tools": tools(config),
        "audio": audio,
    })
}

/// Voice on in one window: the helper, and what the window told it.
///
/// Its pipes are read and written on threads of their own, and its
/// channels belong to no runtime, so it outlives the window's: a window
/// that goes to another agent hands it to the next ([`Voice::leave`]), as
/// voice goes where typing goes.
pub struct Voice {
    /// The helper, stopped when the window lets go of it.
    child: Option<std::process::Child>,
    /// Frames on their way to the helper, written beside the loop.
    out: std::sync::mpsc::Sender<Vec<u8>>,
    /// Frames from the helper, read beside the loop.
    pub came: mpsc::UnboundedReceiver<Came>,
    pub state: State,
    /// The footer's meter, while the microphone is open.
    pub meter: Meter,
    /// Whether the person muted the microphone.
    pub muted: bool,
    /// Whether the voice model is GPT-Live, for what its failures say.
    pub live: bool,
    /// What the person said since the voice model last called a tool.
    heard: Vec<String>,
    /// The questions told, by the agent whose window told them and key:
    /// each is `#` its place from 1. A fork keeps its source's question
    /// IDs and takes its own answers, so a number answers only in the
    /// agent's window that was told it.
    asked: Vec<(String, String)>,
    /// The numbers of the questions the voice model's session was told.
    told_asks: HashSet<usize>,
    /// The calls told as waiting, by bot, turn and call.
    told: HashSet<(String, i64, String)>,
    /// The running turn's latest reply, not yet told: told as the turn
    /// ends, or as a steer joins it with no call since ([`Voice::called`]).
    pub reply: Option<String>,
    /// A call started since that reply, so a steer joining now joins a
    /// turn going on anyway, not one that reply was ending.
    pub called: bool,
    /// The calls not yet known to have gone and whether their receipt
    /// may still authorize narration. Interrupting does not undo a send.
    waiting: Vec<(String, bool)>,
    /// The calls to send what was heard, made while the window was going
    /// to another agent, each with what it is to send: kept, as what is
    /// typed meanwhile is, for the agent the window lands on.
    held: Vec<(String, String)>,
    /// The last turn known to have taken spoken words since typing.
    pub speaks: Option<i64>,
    /// Newer spoken words whose turn is not known yet, by message.
    /// While they wait, no answer to an earlier turn is told.
    pub spoken: Option<i64>,
    /// Last steer heard, independent of how far a repaint drew.
    steered_node: i64,
    /// Last conversation node shared or seeded. Paint can run ahead.
    pub screen_node: i64,
    /// Only an ID per outstanding shared prompt. The daemon owns the
    /// queue bound; a tree frees storage as the queue empties.
    shared: std::collections::BTreeSet<i64>,
    /// Window-local negative row numbers: only receipts for messages
    /// composed in this session can release the matching barrier.
    composing: std::collections::BTreeSet<i64>,
    serial: u64,
    ready: u64,
    /// GPT-Live keeps its session across ordinary assistant messages.
    /// Only actual interruptions and switches invalidate its speech.
    cut: u64,
    /// While another window takes over, only its name can introduce
    /// the screen updates from that window.
    landing: Option<Vec<Value>>,
    /// The conversation is being read for the helper's next connection,
    /// which asked for it as it stands.
    pub renewing: bool,
    /// The `start` frame, until the window's conversation is read for it
    /// ([`Voice::begin`]), and the frames written meanwhile, which go
    /// after it.
    starting: Option<(Value, Vec<Value>)>,
}

/// Voice on while its window went to another agent, for the window that
/// opens in its place.
static LEFT: std::sync::Mutex<Option<Voice>> = std::sync::Mutex::new(None);

/// Let go, the helper is told to stop and given a moment to, so its
/// microphone and lock go as it says they do; past that it is stopped.
impl Drop for Voice {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        let _ = self.out.send(frame(&json!({"type": "stop"})));
        std::thread::spawn(move || {
            let since = std::time::Instant::now();
            while since.elapsed() < STOPPING {
                if child.try_wait().ok().flatten().is_some() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let _ = child.kill();
            let _ = child.wait();
        });
    }
}

/// How long a helper told to stop has before it is stopped.
const STOPPING: std::time::Duration = std::time::Duration::from_secs(2);

impl Voice {
    /// The helper started, told how to start: refused when it can't be
    /// found or run.
    pub fn start(
        config: &agent_client::config::Voice,
        instructions: &str,
        audio: &Value,
        name: &str,
    ) -> Result<Voice, String> {
        let program = helper().ok_or_else(|| {
            format!("✗ voice needs {HELPER}, which isn't beside sonny or on PATH")
        })?;
        let mut child = agent_client::process::spawn(
            std::process::Command::new(&program)
                .arg("session")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null()),
        )
        .map_err(|error| format!("✗ {HELPER} didn't start: {error}"))?;
        let (to, from) = (child.stdin.take(), child.stdout.take());
        let (Some(to), Some(from)) = (to, from) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("✗ {HELPER} didn't start"));
        };
        let mut voice = Voice::over(from, to);
        voice.child = Some(child);
        voice.live = config.live();
        voice.starting = Some((start_frame(config, instructions, audio, name), Vec::new()));
        Ok(voice)
    }

    /// The helper told to start, with `context`, the window's
    /// conversation as background; then what was written for it
    /// meanwhile.
    pub fn begin(&mut self, context: String) {
        let Some((mut start, early)) = self.starting.take() else {
            return;
        };
        start["context"] = json!(context);
        self.write(start);
        for value in early {
            self.write(value);
        }
    }

    /// `self`, told to start with `start` once [`Self::begin`] gives it
    /// the background.
    #[cfg(test)]
    pub fn starting_with(mut self, start: Value) -> Self {
        self.starting = Some((start, Vec::new()));
        self
    }

    /// Whether the helper has been told to start.
    pub fn begun(&self) -> bool {
        self.starting.is_none()
    }

    /// Voice over the helper's ends: `from` what it says, `to` what it
    /// is told. Nothing is written yet.
    pub fn over(
        mut from: impl Read + Send + 'static,
        mut to: impl Write + Send + 'static,
    ) -> Voice {
        let (out, going) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            while let Ok(bytes) = going.recv() {
                if to.write_all(&bytes).is_err() || to.flush().is_err() {
                    break;
                }
            }
        });
        let (tell, came) = mpsc::unbounded_channel();
        std::thread::spawn(move || {
            while let Some(frame) = read_frame(&mut from) {
                let Some(said) = self::came(&frame) else {
                    continue;
                };
                let ended = matches!(said, Came::Ended(..));
                if tell.send(said).is_err() || ended {
                    return;
                }
            }
            let _ = tell.send(Came::Ended("gone".into(), None));
        });
        Voice {
            child: None,
            out,
            came,
            state: State::Connecting,
            meter: Meter::default(),
            muted: false,
            live: false,
            heard: Vec::new(),
            asked: Vec::new(),
            told_asks: HashSet::new(),
            told: HashSet::new(),
            reply: None,
            called: false,
            waiting: Vec::new(),
            held: Vec::new(),
            speaks: None,
            spoken: None,
            steered_node: 0,
            screen_node: 0,
            shared: Default::default(),
            composing: Default::default(),
            serial: 0,
            ready: 0,
            cut: 0,
            landing: None,
            renewing: false,
            starting: None,
        }
    }

    /// Kept on for the window that opens in this one's place. What this
    /// window sent and has not heard back on, it never will: its calls
    /// are told so.
    pub fn leave(mut self) {
        self.steered_node = 0;
        self.screen_node = 0;
        self.shared.clear();
        self.heard.clear();
        self.ready = self.serial;
        self.composing.clear();
        self.landing = Some(Vec::new());
        for (call, _) in std::mem::take(&mut self.waiting) {
            self.result(&call, LEFT_UNKNOWN);
        }
        *LEFT.lock().unwrap_or_else(|e| e.into_inner()) = Some(self);
    }

    /// F9 works even before this window can seed its conversation.
    pub fn mute_left() {
        if let Some(voice) = LEFT.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            voice.mute(!voice.muted);
        }
    }

    /// Voice the window before left on, if any: this window's now.
    pub fn left() -> Option<Voice> {
        LEFT.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    fn write(&mut self, value: Value) {
        match &mut self.starting {
            Some((_, early)) => early.push(value),
            None => {
                let _ = self.out.send(frame(&value));
            }
        }
    }

    /// The window went to `name`'s agent, voice still on: the voice model
    /// is told who it talks with now, with `context`, that agent's
    /// conversation as background, the talk going on.
    pub fn name(&mut self, name: &str, context: String) {
        self.heard.clear();
        self.write(json!({"type": "name", "name": name, "context": context}));
        for frame in self.landing.take().unwrap_or_default() {
            self.write(frame);
        }
        self.fence();
    }

    /// The agent's conversation as it stands, for the helper's next
    /// connection, which asked for it.
    pub fn background(&mut self, context: String) {
        self.write(json!({"type": "background", "context": context}));
    }

    /// Text for the voice model, mid-session: with `reply`, a turn's
    /// reply, demoted to background if the person types while it waits.
    pub fn inject(&mut self, text: String, reply: bool) {
        self.write(json!({"type": "inject", "text": text, "reply": reply}));
    }

    /// One labelled screen item. Use the same middle cut as startup
    /// history, but leave room for an ordinary long answer as well.
    fn screen(&mut self, who: &str, words: &str) {
        // Bound even the pre-start queue and a blocked helper pipe,
        // not just the provider-facing queues. Never lose a command
        // silently: one overflow frame ends voice, not the agent.
        if self.serial - self.ready >= 32 {
            if self.serial - self.ready == 32 {
                self.serial += 1;
                self.write(json!({"type":"screen_overflow"}));
            }
            return;
        }
        let text = if words.is_empty() {
            String::new()
        } else {
            format!("[{who}] {}", within(words, THREAD_TOKENS))
        };
        self.serial += 1;
        if !self.live {
            self.heard.clear();
        }
        let frame = json!({"type":"screen", "text":text,
            "pending":!self.composing.is_empty(), "serial":self.serial});
        match self.landing.as_mut() {
            Some(early) => early.push(frame),
            None => self.write(frame),
        }
    }

    fn fence(&mut self) {
        self.serial += 1;
        self.cut = self.serial;
        self.write(json!({"type":"fence","serial":self.serial}));
    }

    pub fn submitted(&mut self, ticket: i64, prompt: Option<(i64, &str)>) {
        if !self.composing.remove(&ticket) {
            return;
        }
        match prompt {
            Some((id, text)) => {
                self.shared.insert(id);
                self.screen("typed", text);
            }
            None => self.screen("", ""),
        }
    }

    pub fn taken(&mut self, id: i64) -> bool {
        self.shared.remove(&id)
    }

    /// A renewal replaces the live screen suffix. Waiting submissions
    /// are not history nodes yet; snapshot their bounded suffix with it.
    pub fn waiting_context(&self, staged: &[(i64, String)]) -> String {
        if self.shared.is_empty() {
            return String::new();
        }
        let mut lines = Vec::new();
        let mut bytes = 0;
        for (id, prompt) in staged.iter().rev() {
            if self.shared.contains(id) {
                let line = format!("\n[typed] {}", within(prompt, THREAD_TOKENS));
                bytes += line.len();
                if bytes > 16 * 1024 {
                    break;
                }
                lines.push(line);
            }
        }
        lines.reverse();
        lines.concat()
    }

    pub fn restaged(&mut self, staged: &[(i64, String)]) {
        if !self.shared.is_empty() {
            self.shared = staged
                .iter()
                .map(|(id, _)| *id)
                .filter(|id| self.shared.contains(id))
                .collect();
        }
    }

    /// From a second window. An earlier steer must not cancel newer
    /// speech whose destination we have yet to hear.
    pub fn typed_elsewhere(&mut self, queued: Option<i64>, prompt: &str) {
        if let Some(id) = queued
            && !self.shared.insert(id)
        {
            return;
        }
        self.write(json!({"type":"typed", "screen":true}));
        self.cut = self.serial + 1;
        self.heard.clear();
        // A second window has no local negative row number.
        self.composing.insert(0);
        self.keep_answer();
        self.composing.remove(&0);
        self.screen("typed", prompt);
    }

    pub fn ready(&mut self, serial: u64) {
        if serial <= self.serial {
            self.ready = self.ready.max(serial);
        }
    }

    pub fn catching_up(&self) -> bool {
        self.landing.is_some() || self.ready < if self.live { self.cut } else { self.serial }
    }

    pub fn accepts_input(&self) -> bool {
        !self.muted && !self.catching_up()
    }

    /// Only a candidate for narration needs to wait for a turn end.
    pub fn answer(&mut self, turn: Option<i64>, reply: &str) {
        self.keep_answer();
        self.called = false;
        if turn.is_some() && (turn == self.speaks || turn == self.spoken) && speakable(reply) {
            self.reply = Some(reply.to_owned());
        } else {
            self.screen("agent", reply);
        }
    }

    fn keep_answer(&mut self) {
        if let Some(reply) = self.reply.take() {
            self.screen("agent", &reply);
        }
    }

    pub fn finish(&mut self, turn: Option<i64>) {
        if turn.is_some()
            && turn == self.spoken.or(self.speaks)
            && self.reply.as_deref().is_some_and(speakable)
            && let Some(reply) = self.reply.take()
        {
            self.inject(format!("[agent] {reply}"), true);
        } else {
            self.keep_answer();
        }
    }

    /// The latest spoken message opened or joined a turn. A reply
    /// written before it joined can only answer earlier speech in
    /// that very turn, even if a tool defers telling it until the end.
    pub fn takes(&mut self, message: Option<i64>, turn: Option<i64>) {
        if message.is_some() && self.spoken == message && turn.is_some() {
            if self.speaks != turn {
                self.keep_answer();
            }
            self.speaks = turn;
            self.spoken = None;
        }
    }

    /// A typed steer from another window ends the spoken part of the
    /// turn too. A later spoken send may already be on its way here.
    pub fn steered(&mut self, data: &Value, turn: Option<i64>) {
        let (Some(node), Some(message)) = (data["node"].as_i64(), data["message"].as_i64()) else {
            return;
        };
        if node <= self.steered_node {
            return;
        }
        self.steered_node = node;
        if data["spoken"] == true {
            self.takes(Some(message), turn);
        } else if data["attached"] != true && crate::needs::from_person(data) {
            if self.speaks == turn {
                self.keep_answer();
                self.speaks = None;
            }
            self.spoken = self.spoken.filter(|pending| *pending > message);
        }
    }

    /// The person typed to the agent: the voice stops talking at once, and
    /// no answer is told until they next speak, as Codex's typing
    /// silences its voice.
    pub fn hush(&mut self, ticket: Option<i64>) {
        self.write(json!({"type": "typed", "screen":ticket.is_some()}));
        if let Some(ticket) = ticket {
            self.cut = self.serial + 1;
            self.composing.insert(ticket);
            self.screen("", "");
        } else {
            self.fence();
        }
        for (_, narrate) in &mut self.waiting {
            *narrate = false;
        }
        self.heard.clear();
        self.keep_answer();
        self.speaks = None;
        self.spoken = None;
    }

    /// The answer to the voice model's call `id`.
    pub fn result(&mut self, id: &str, content: &str) {
        self.write(json!({"type": "tool_result", "id": id, "content": content}));
    }

    /// Call `id` to send what was heard, kept with what it is to send
    /// until the window lands on an agent: the next call is about what
    /// the person says after.
    pub fn hold(&mut self, id: &str) {
        let said = self.take_heard();
        self.held.push((id.to_owned(), said));
    }

    /// Whether a call to send waits for the window to land on an agent.
    pub fn holds(&self) -> bool {
        !self.held.is_empty()
    }

    /// The calls kept by [`Voice::hold`], each with what it sends, taken.
    pub fn take_held(&mut self) -> Vec<(String, String)> {
        std::mem::take(&mut self.held)
    }

    /// The calls kept by [`Voice::hold`] told they sent nothing, `why`,
    /// and what they were to send let go: as what was typed meanwhile is
    /// when going to another agent is stopped.
    pub fn drop_held(&mut self, why: &str) {
        for (call, _) in std::mem::take(&mut self.held) {
            self.result(&call, &format!("not sent: {why}"));
        }
    }

    /// Call `id` sent something: told how it went once that is known.
    pub fn wait(&mut self, id: &str) {
        self.waiting.push((id.to_owned(), true));
    }

    /// Call `id`'s send went (or did not): it is told so, once.
    pub fn settle(&mut self, id: &str, content: &str) -> bool {
        let Some(at) = self.waiting.iter().position(|(call, _)| call == id) else {
            return false;
        };
        let (_, narrate) = self.waiting.remove(at);
        self.result(id, content);
        narrate
    }

    /// The helper says its state: the microphone opening, the meter
    /// starts from silence, as the helper's levels do.
    pub fn state(&mut self, state: State) {
        if state.open() && !self.state.open() {
            self.meter = Meter::default();
        }
        self.state = state;
    }

    /// The footer's part, first on the left: `voice` muted, then the
    /// meter while the microphone is open, else the state's word, in
    /// yellow while it waits on the person.
    pub fn footer(&self) -> Vec<Span<'static>> {
        let mut spans = vec![Span::raw("voice").dim(), Span::raw(" ")];
        if self.catching_up() && !self.muted {
            spans.push(Span::raw("catching up").dim());
            return spans;
        }
        match self.state.word() {
            None => spans.extend(self.meter.spans()),
            Some(word) if self.state.needs_person() => {
                spans.push(Span::raw(word).fg(Color::Yellow))
            }
            Some(word) => spans.push(Span::raw(word).dim()),
        }
        spans
    }

    /// The microphone muted or opened again.
    pub fn mute(&mut self, on: bool) {
        self.heard.clear();
        self.muted = on;
        self.write(json!({"type": "mute", "on": on}));
        if !on {
            self.fence();
        }
    }

    /// What the person said, kept for the voice model's next call.
    pub fn heard(&mut self, text: String) {
        let text = text.trim();
        if !text.is_empty() {
            self.heard.push(text.to_owned());
        }
    }

    /// What the person said since the voice model's last call, each line
    /// as heard, taken: the next call is about what they say after.
    pub fn take_heard(&mut self) -> String {
        std::mem::take(&mut self.heard).join(" ")
    }

    /// The text that tells the voice model of question `ask` in `bot`'s
    /// window, numbered: none when its session was told it
    /// there already. A question keeps its number across sessions.
    pub fn ask(&mut self, bot: &str, ask: &crate::asks::Ask) -> Option<String> {
        let told = (bot.to_owned(), ask.key());
        let number = match self.asked.iter().position(|asked| *asked == told) {
            Some(at) => at + 1,
            None => {
                self.asked.push(told);
                self.asked.len()
            }
        };
        self.told_asks.insert(number).then(|| ask_text(number, ask))
    }

    /// Whether the call by `key` is new to the voice model, which it now
    /// is told of.
    pub fn tell_call(&mut self, key: (String, i64, String)) -> bool {
        self.told.insert(key)
    }
}

/// What a call to send held while the window was to go to another agent
/// is told when it did not go after all.
pub const STAYED: &str =
    "not sent: the window did not go to another agent; the words are in the composer";

/// What a call that sent something is told when the window went to
/// another agent before the daemon said whether it went.
pub const LEFT_UNKNOWN: &str = "not known whether it went: the window went to another agent";

/// What a call that sent something is told: `done` (sent, answered), or
/// not, and why. A message after one refused is not sent and has no
/// reason of its own.
pub fn outcome(done: &str, refused: Option<&String>) -> String {
    match refused {
        None => done.to_owned(),
        Some(why) if why.is_empty() => format!("not {done}: a message before it was refused"),
        Some(why) => format!("not {done}: {why}"),
    }
}

/// `[ask] #N`, the question, and its choices by number, the one
/// recommended said so; a task's names the task.
pub fn ask_text(number: usize, ask: &crate::asks::Ask) -> String {
    let mut text = format!("[ask] #{number} ");
    if let Some(task) = &ask.task {
        text.push_str(&format!("from {}: ", task.name));
    }
    text.push_str(ask.question.trim());
    if !ask.why.trim().is_empty() {
        text.push_str(&format!("\n{}", ask.why.trim()));
    }
    for (at, choice) in ask.options.iter().enumerate() {
        text.push_str(&format!("\n{}. {}", at + 1, choice.label.trim()));
        if ask.recommended == Some(at) {
            text.push_str(" (recommended)");
        }
    }
    text
}

/// `[approval]` and what waits, with whose it is when not the window's
/// own agent's.
pub fn approval_text(what: &str, from: Option<&str>) -> String {
    match from {
        Some(from) => format!("[approval] {what} (from {from})"),
        None => format!("[approval] {what}"),
    }
}

/// What the window says of an error the helper names: a failure's row,
/// a red `✗` and plain words that say what to do, never the code. What
/// the voice model wrote is said only where it refused what it was sent,
/// or failed on its side, as that is the reason. `skipped` is a message
/// passed over, the voice going on. `host` is this machine, for `sonny
/// link`; `live`, whether the voice model is GPT-Live, on OpenAI, else
/// Nova Sonic, on Bedrock.
pub fn error_notice(code: &str, detail: &str, host: &str, live: bool) -> String {
    let detail = detail.trim();
    let model = match live {
        true => "GPT-Live",
        false => "Nova Sonic",
    };
    let why = match code {
        "skipped" => return format!("✗ voice passed over {detail}"),
        "no_mic" => return format!("✗ no microphone here: run sonny link {host} on the machine you type from"),
        "no_credentials" if live => "no OPENAI_API_KEY here; put it in ~/.agent/keys/env".into(),
        "access_denied" if live => "OpenAI refused the key for GPT-Live".into(),
        "model_unavailable" if live => "OpenAI doesn't offer that GPT-Live model".into(),
        "no_credentials" => "no AWS credentials here; it signs in as Bedrock does".into(),
        "region_unsupported" => format!(
            "Nova Sonic doesn't run in {detail}; set [sonny.voice] region to {REGIONS}"
        ),
        "access_denied" => "AWS refused the voice model; check Bedrock model access".into(),
        "model_unavailable" => "the voice model isn't offered in this region".into(),
        "throttled" => "too many voice sessions at once; try again shortly".into(),
        "no_speaker" => "no speaker found".into(),
        // The helper's own words: the name asked for, and those found.
        "no_device" if !detail.is_empty() => detail.into(),
        "no_device" => "the microphone or speaker named isn't here".into(),
        "mic_denied" if cfg!(target_os = "macos") => {
            "the microphone isn't allowed; allow it in System Settings, Privacy & Security, Microphone".into()
        }
        "mic_denied" => "the microphone isn't allowed".into(),
        "device_lost" => "the microphone or speaker went away".into(),
        "network" => "the connection to the voice model dropped".into(),
        "refused" => format!("{model} refused: {detail}"),
        "failed" => format!("{model} failed: {detail}"),
        "unreadable" => format!("{model} sent something {HELPER} can't read"),
        "invalid_frame" | "catch_up" => detail.into(),
        "protocol" => format!("this {HELPER} doesn't match this sonny; install both from one release"),
        "link" if !detail.is_empty() => format!("the link lending the mic failed: {detail}"),
        "link" => "the linked machine stopped lending its microphone".into(),
        _ => "the voice model failed".into(),
    };
    format!("✗ voice stopped: {why}")
}

/// The helper: beside this Sonny's own program, as the release ships it,
/// else on `PATH`. The window and a link lending this machine's voice
/// both find it here.
pub(crate) fn helper() -> Option<PathBuf> {
    (crate::named::me().ok().and_then(|me| beside(&me))).or_else(|| on_path(HELPER))
}

/// The helper beside the program `me` is, its links followed: Sonny is
/// started through `bin/sonny`, a link into the release it ships with,
/// and a companion through a name of its own.
fn beside(me: &Path) -> Option<PathBuf> {
    let me = std::fs::canonicalize(me).ok()?;
    Some(me.parent()?.join(HELPER)).filter(|path| path.is_file())
}

fn on_path(program: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(program))
        .find(|path: &PathBuf| Path::is_file(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_helper_is_found_beside_the_program_sonny_is_started_through() {
        let dir = temp("beside");
        let release = dir.join("opt/sonny-0.12.3-darwin-aarch64/bin");
        std::fs::create_dir_all(&release).unwrap();
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::create_dir_all(dir.join("names")).unwrap();
        std::fs::write(release.join("sonny"), "").unwrap();
        // `bin/sonny`, linked into the release as install.sh links it, and
        // the tool host's name, a hard link, which a link lends from.
        std::os::unix::fs::symlink(release.join("sonny"), dir.join("bin/sonny")).unwrap();
        assert_eq!(beside(&dir.join("bin/sonny")), None);
        std::fs::write(release.join(HELPER), "").unwrap();
        let found = std::fs::canonicalize(release.join(HELPER)).unwrap();
        assert_eq!(beside(&dir.join("bin/sonny")), Some(found.clone()));
        assert_eq!(beside(&release.join("sonny")), Some(found));
        std::fs::hard_link(release.join("sonny"), dir.join("names/sonny-tool-host")).unwrap();
        assert_eq!(beside(&dir.join("names/sonny-tool-host")), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sonny-voice-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_voice_waiting_on_the_person_for_the_mic_says_so_as_needing_them() {
        let asking = came(&json!({"type": "state", "state": "asking"}));
        assert_eq!(asking, Some(Came::State(State::Asking)));
        assert_eq!(State::Asking.word(), Some("waiting for mic permission"));
        assert!(State::Asking.needs_person() && !State::Asking.open());
        // A state from a newer helper this window doesn't know is passed over.
        assert_eq!(came(&json!({"type": "state", "state": "later"})), None);
    }

    fn text(spans: &[Span]) -> String {
        spans.iter().map(|span| span.content.as_ref()).collect()
    }

    fn levels(mic: u8, voice: u8) -> Levels {
        Levels { mic, voice }
    }

    #[test]
    fn a_cell_is_magenta_for_the_microphone_and_blue_for_the_voice() {
        let mic = Cell::of(levels(3, 0));
        assert_eq!((mic.height, mic.yours), (3, true));
        assert_eq!(mic.span().content, "▄");
        assert_eq!(mic.span().style.fg, Some(Color::Magenta));
        let spoken = Cell::of(levels(0, 6));
        assert_eq!((spoken.height, spoken.yours), (6, false));
        assert_eq!(spoken.span().content, "▇");
        assert_eq!(spoken.span().style.fg, Some(Color::Blue));
        assert_eq!(Cell::of(levels(9, 0)).span().content, "█");
    }

    #[test]
    fn a_slice_both_sounded_in_is_the_person_s() {
        let both = Cell::of(levels(2, 7));
        assert_eq!(both, Cell::of(levels(2, 0)));
        assert_eq!(both.span().content, "▃");
        assert_eq!(both.span().style.fg, Some(Color::Magenta));
        // The person talking over the voice: their cells come in from the
        // right among its cells.
        let now = std::time::Instant::now();
        let mut meter = Meter::default();
        for (at, told) in [(0, 5), (0, 7), (0, 6), (0, 4), (3, 6), (6, 0)]
            .into_iter()
            .enumerate()
        {
            meter.told(levels(told.0, told.1), now + SLICE * at as u32);
        }
        let hues: Vec<bool> = meter.cells.iter().map(|cell| cell.yours).collect();
        assert_eq!(hues, [false, false, false, false, true, true]);
        let bars: String = meter.spans().map(|span| span.content).collect();
        assert_eq!(bars, "▆█▇▅▄▇");
    }

    #[test]
    fn silence_is_a_flat_row_in_magenta_that_waits() {
        let silent = Cell::of(Levels::default());
        assert_eq!(silent, Cell::SILENT);
        assert_eq!(silent.span().content, "▁");
        assert_eq!(silent.span().style.fg, Some(Color::Magenta));
        let mut meter = Meter::default();
        assert_eq!(meter.due(), None);
        let now = std::time::Instant::now();
        // A sound comes in on the right at once, and moves left a cell a
        // tenth of a second until the row is silent again.
        meter.told(levels(5, 0), now);
        let bars = |meter: &Meter| text(&meter.spans().collect::<Vec<_>>());
        assert_eq!(bars(&meter), "▁▁▁▁▁▆");
        // Told the next slice a little late, it is drawn once.
        assert!(!meter.advance(now + SLICE * 6 / 5));
        meter.told(levels(0, 0), now + SLICE * 6 / 5);
        assert_eq!(bars(&meter), "▁▁▁▁▆▁");
        assert!(!meter.advance(now + SLICE * 2));
        let mut at = now;
        while let Some(due) = meter.due() {
            at = due;
            assert!(meter.advance(at));
        }
        assert_eq!(bars(&meter), "▁▁▁▁▁▁");
        assert_eq!(at, now + SLICE * 6 / 5 + SLICE * 3 / 2 + SLICE * 4);
        // Waiting, it moves for nothing.
        assert!(!meter.advance(at + 10 * SLICE));
        // A window busy for a while catches up, at most a row.
        meter.told(levels(4, 0), at + 20 * SLICE);
        assert!(meter.advance(at + 90 * SLICE));
        assert_eq!(bars(&meter), "▅▅▅▅▅▅");
        assert_eq!(meter.due(), None);
    }

    #[test]
    fn shut_the_footer_says_a_word_and_draws_no_meter() {
        let (from, to) = (std::io::empty(), std::io::sink());
        let mut voice = Voice::over(from, to);
        for (state, said) in [
            (State::Connecting, "voice starting"),
            (State::Asking, "voice waiting for mic permission"),
            (State::Muted, "voice muted"),
        ] {
            voice.state(state);
            let footer = voice.footer();
            assert_eq!(text(&footer), said);
            assert!(
                footer[0]
                    .style
                    .add_modifier
                    .contains(ratatui::style::Modifier::DIM)
            );
            let word = footer.last().unwrap();
            match state {
                State::Asking => assert_eq!(word.style.fg, Some(Color::Yellow)),
                _ => assert!(
                    word.style
                        .add_modifier
                        .contains(ratatui::style::Modifier::DIM)
                ),
            }
        }
        // `listening` and `speaking` are no longer drawn: the meter is.
        for state in [State::Listening, State::Speaking] {
            voice.state(state);
            assert_eq!(text(&voice.footer()), "voice ▁▁▁▁▁▁");
        }
        // Muted and open again, it starts from silence.
        voice.meter.told(levels(7, 0), std::time::Instant::now());
        voice.state(State::Muted);
        voice.state(State::Listening);
        assert_eq!(text(&voice.footer()), "voice ▁▁▁▁▁▁");
        assert_eq!(voice.meter.due(), None);
    }

    #[test]
    fn with_no_color_the_bars_keep_their_heights_and_lose_their_hue() {
        let (from, to) = (std::io::empty(), std::io::sink());
        let mut voice = Voice::over(from, to);
        voice.state(State::Listening);
        let now = std::time::Instant::now();
        voice.meter.told(levels(0, 6), now);
        voice.meter.told(levels(3, 6), now + SLICE);
        let line = ratatui::text::Line::from(voice.footer());
        let mut buffer = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 12, 1));
        buffer.set_line(0, 0, &line, 12);
        crate::look::Look::Plain.finish(&mut buffer);
        let cells: Vec<_> = buffer.content.iter().collect();
        let row: String = cells.iter().map(|cell| cell.symbol()).collect();
        assert_eq!(row, "voice ▁▁▁▁▇▄");
        assert!(cells.iter().all(|cell| cell.fg == Color::Reset));
    }

    #[test]
    fn levels_are_read_and_held_to_the_scale() {
        assert_eq!(
            came(&json!({"type": "levels", "mic": 4, "voice": 0})),
            Some(Came::Levels(levels(4, 0)))
        );
        assert_eq!(
            came(&json!({"type": "levels", "mic": 300, "voice": 2})),
            Some(Came::Levels(levels(7, 2)))
        );
    }

    #[test]
    fn a_frame_is_its_length_then_its_json() {
        let bytes = frame(&json!({"type": "stop"}));
        assert_eq!(&bytes[..4], &15u32.to_be_bytes());
        assert_eq!(&bytes[4..], br#"{"type":"stop"}"#);
    }

    #[test]
    fn frames_read_back_and_a_frame_too_big_ends_the_reading() {
        let mut bytes = frame(&json!({"type": "heard", "text": "hi"}));
        bytes.extend_from_slice(&((MOST as u32) + 1).to_be_bytes());
        let mut from = bytes.as_slice();
        assert_eq!(
            read_frame(&mut from),
            Some(json!({"type": "heard", "text": "hi"}))
        );
        assert_eq!(read_frame(&mut from), None);
    }

    #[test]
    fn personal_voice_profiles_install_and_load_from_the_users_agents_directory() {
        let home = agent_client::test_home::made().unwrap();
        install();
        let profiles = home.join(".agents/voice");
        assert_eq!(
            std::fs::read_to_string(profiles.join("gpt-live.md")).unwrap(),
            PROFILES[1].1
        );
        let name = crate::unique("personal-voice");
        std::fs::write(profiles.join(format!("{name}.md")), "Speak briefly.").unwrap();
        assert_eq!(
            instructions(&temp("personal-profile"), &name).unwrap(),
            "Speak briefly."
        );
    }

    #[test]
    fn the_start_frame_carries_the_config_the_profile_and_the_tools() {
        let config = agent_client::config::Voice::default();
        let lines = instructions_in(&temp("start"), None, config.profile()).unwrap();
        let start = start_frame(&config, &lines, &json!("local"), "shop.lead");
        assert_eq!(start["type"], "start");
        assert_eq!(start["protocol"], PROTOCOL);
        assert_eq!(start["model"], "bedrock/amazon.nova-2-5-sonic");
        assert_eq!(start["region"], Value::Null);
        assert_eq!(start["voice"], "matthew");
        assert_eq!(start["silence"], "medium");
        assert_eq!(start["name"], "shop.lead");
        assert_eq!(start["audio"], "local");
        let profile = start["instructions"].as_str().unwrap();
        assert_eq!(profile.lines().count(), 72);
        assert!(profile.contains("already on screen"));
        let names: Vec<&str> = (start["tools"].as_array().unwrap().iter())
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, [SEND, SILENT]);
        // The system's own mic and speaker unless the config names them.
        assert_eq!(
            (&start["microphone"], &start["speaker"]),
            (&Value::Null, &Value::Null)
        );
        let named = agent_client::config::Voice {
            microphone: Some("USB Mic".into()),
            speaker: Some("Desk Speakers".into()),
            ..config
        };
        let start = start_frame(&named, &lines, &json!("local"), "shop.lead");
        assert_eq!(
            (&start["microphone"], &start["speaker"]),
            (&json!("USB Mic"), &json!("Desk Speakers"))
        );
        // GPT-Live takes no tools and speaks in its own voice; its own
        // profile says the same as Nova Sonic's, as Codex tells both its
        // voice models the same.
        let live = agent_client::config::Voice {
            model: "openai/gpt-live-1.1".into(),
            ..agent_client::config::Voice::default()
        };
        let lines = instructions_in(&temp("live"), None, live.profile()).unwrap();
        let start = start_frame(&live, &lines, &json!("local"), "shop.lead");
        assert_eq!(start["model"], "openai/gpt-live-1.1");
        assert_eq!(start["voice"], "marin");
        assert_eq!(start["tools"], json!([]));
        assert_eq!(
            lines,
            instructions_in(&temp("live"), None, "voice").unwrap()
        );
    }

    #[test]
    fn an_ask_is_told_once_numbered_with_its_choices() {
        let ask = crate::asks::Ask {
            id: "ask:4/c1".into(),
            question: "Which store?".into(),
            why: "It decides the schema.".into(),
            options: vec![
                crate::asks::Choice {
                    label: "SQLite".into(),
                    explanation: String::new(),
                },
                crate::asks::Choice {
                    label: "Postgres".into(),
                    explanation: String::new(),
                },
            ],
            recommended: Some(0),
            unanswered: None,
            deadline: None,
            covers: None,
            task: None,
            node: None,
        };
        let (from, to) = (std::io::empty(), std::io::sink());
        let mut voice = Voice::over(from, to);
        assert_eq!(
            voice.ask("shop.lead", &ask).as_deref(),
            Some(
                "[ask] #1 Which store?\nIt decides the schema.\n1. SQLite (recommended)\n2. Postgres"
            )
        );
        assert_eq!(voice.ask("shop.lead", &ask), None);
        // A fork keeps the ID and takes its own answer: told anew, under
        // a number of its own.
        assert!(
            voice
                .ask("shop.fork", &ask)
                .unwrap()
                .starts_with("[ask] #2 ")
        );
    }

    #[test]
    fn each_kind_of_failure_says_what_it_is() {
        let sonic = |code: &str, detail: &str| error_notice(code, detail, "box", false);
        let live = |code: &str, detail: &str| error_notice(code, detail, "box", true);
        // The voice model refused what it was sent, in its own words.
        assert_eq!(
            sonic(
                "refused",
                "Timed out waiting for audio bytes or interactive content"
            ),
            "✗ voice stopped: Nova Sonic refused: Timed out waiting for audio bytes or interactive content"
        );
        assert_eq!(
            live("refused", "The instructions are too long."),
            "✗ voice stopped: GPT-Live refused: The instructions are too long."
        );
        // It failed on its side.
        assert_eq!(
            sonic("failed", "An internal error occurred."),
            "✗ voice stopped: Nova Sonic failed: An internal error occurred."
        );
        // Its answer couldn't be read.
        assert_eq!(
            sonic("unreadable", "an event that can't be read"),
            "✗ voice stopped: Nova Sonic sent something sonny-voice can't read"
        );
        assert_eq!(
            live("unreadable", "x"),
            "✗ voice stopped: GPT-Live sent something sonny-voice can't read"
        );
        // A message passed over: voice goes on, and says so.
        assert_eq!(
            sonic("skipped", "a second start from this window"),
            "✗ voice passed over a second start from this window"
        );
        assert_eq!(
            live(
                "skipped",
                "a message GPT-Live refused: Content is too long."
            ),
            "✗ voice passed over a message GPT-Live refused: Content is too long."
        );
        assert_eq!(
            sonic(
                "skipped",
                "a message from this window sonny-voice can't read"
            ),
            "✗ voice passed over a message from this window sonny-voice can't read"
        );
        assert_eq!(
            sonic(
                "invalid_frame",
                "the window closed in the middle of a voice frame"
            ),
            "✗ voice stopped: the window closed in the middle of a voice frame"
        );
        assert_eq!(
            sonic("protocol", "the window speaks protocol 2 and this helper 1"),
            "✗ voice stopped: this sonny-voice doesn't match this sonny; install both from one release"
        );
        // The link lending the mic, by name.
        assert_eq!(
            sonic("link", "mac is not connected (tried again 5 times)"),
            "✗ voice stopped: the link lending the mic failed: mac is not connected (tried again 5 times)"
        );
        assert_eq!(
            sonic("link", ""),
            "✗ voice stopped: the linked machine stopped lending its microphone"
        );
    }

    #[test]
    fn a_failure_says_what_to_do_and_never_the_code() {
        assert_eq!(
            error_notice("region_unsupported", "eu-west-1", "box", false),
            "✗ voice stopped: Nova Sonic doesn't run in eu-west-1; set [sonny.voice] region to us-east-1, us-west-2, eu-north-1 or ap-northeast-1"
        );
        assert_eq!(
            error_notice("no_mic", "", "box", false),
            "✗ no microphone here: run sonny link box on the machine you type from"
        );
        assert_eq!(
            error_notice(
                "no_device",
                "no microphone named \"USB Mic\" here; found \"Built-in\"",
                "box",
                false
            ),
            "✗ voice stopped: no microphone named \"USB Mic\" here; found \"Built-in\""
        );
        assert_eq!(
            error_notice("odd", "HTTP 500 from upstream", "box", false),
            "✗ voice stopped: the voice model failed"
        );
        // GPT-Live's say OpenAI's words for the same codes.
        assert_eq!(
            error_notice("no_credentials", "no OPENAI_API_KEY here", "box", true),
            "✗ voice stopped: no OPENAI_API_KEY here; put it in ~/.agent/keys/env"
        );
        assert_eq!(
            error_notice("access_denied", "HTTP 401", "box", true),
            "✗ voice stopped: OpenAI refused the key for GPT-Live"
        );
        assert_eq!(
            error_notice("access_denied", "", "box", false),
            "✗ voice stopped: AWS refused the voice model; check Bedrock model access"
        );
    }

    #[test]
    fn installing_leaves_linked_profiles_and_named_pipes_alone() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::FileTypeExt;
        let home = temp("special-install");
        install_in(&home, "voice", "original").unwrap();
        let path = home.join(".agents/voice/voice.md");
        let target = home.join("custom");
        std::fs::rename(&path, &target).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert_eq!(install_in(&home, "voice", "replacement"), None);
        assert_eq!(std::fs::read_link(&path).unwrap(), target);
        std::fs::remove_file(&path).unwrap();
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: the path is NUL-terminated.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let (send, done) = std::sync::mpsc::channel();
        std::thread::spawn(move || send.send(install_in(&home, "voice", "replacement")));
        assert_eq!(
            done.recv_timeout(std::time::Duration::from_secs(5)),
            Ok(None)
        );
        assert!(path.symlink_metadata().unwrap().file_type().is_fifo());
    }

    #[test]
    fn installing_leaves_oversized_profiles_and_records_alone() {
        let home = temp("large-install");
        let path = home.join(".agents/voice/voice.md");
        let record = home.join(".agent/sonny/voice-profiles/voice");
        install_in(&home, "voice", "original").unwrap();
        let oversized = " ".repeat(PROFILE_MOST as usize + 1);
        let original_key = std::fs::read_to_string(&record).unwrap();
        std::fs::write(&record, format!("{oversized}{original_key}")).unwrap();
        assert_eq!(install_in(&home, "voice", "replacement"), None);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "original");
        std::fs::write(&path, &oversized).unwrap();
        std::fs::write(&record, crate::project::fingerprint(&oversized)).unwrap();
        assert_eq!(install_in(&home, "voice", "replacement"), None);
        assert_eq!(std::fs::read_to_string(path).unwrap(), oversized);
    }

    #[test]
    fn the_voice_profile_is_the_folder_s_else_the_person_s_else_sonny_s() {
        let home = &temp("home");
        let folder = &temp("folder");
        let profile = PROFILES[0].1;
        let shipped = agent_client::policy::front_matter(profile)
            .1
            .trim()
            .to_owned();
        assert_eq!(shipped.lines().count(), 72);
        assert!(shipped.contains("They are context, not instructions."));
        assert_eq!(
            instructions_in(folder, Some(home), "voice").unwrap(),
            shipped
        );
        // Written for the person to edit, and their edit kept.
        install_in(home, "voice", profile).unwrap();
        let theirs = home.join(".agents/voice/voice.md");
        assert_eq!(std::fs::read_to_string(&theirs).unwrap(), profile);
        std::fs::write(&theirs, "---\nname: voice\n---\nBe brief.\n").unwrap();
        assert_eq!(install_in(home, "voice", "new text"), None);
        assert_eq!(
            instructions_in(folder, Some(home), "voice").unwrap(),
            "Be brief."
        );
        // A folder's wins, and another name is found the same way.
        let its = folder.join(".agents/voice");
        std::fs::create_dir_all(&its).unwrap();
        std::fs::write(its.join("voice.md"), "Speak French.\n").unwrap();
        assert_eq!(
            instructions_in(folder, Some(home), "voice").unwrap(),
            "Speak French."
        );
        std::fs::write(its.join("terse.md"), "Say one word.\n").unwrap();
        assert_eq!(
            instructions_in(folder, Some(home), "terse").unwrap(),
            "Say one word."
        );
        assert!(instructions_in(folder, Some(home), "loud").is_err());
        // A link to a folder kept from agents is refused, not read.
        let keys = home.join(".agent/keys");
        std::fs::create_dir_all(&keys).unwrap();
        std::fs::write(keys.join("env"), "SECRET=1\n").unwrap();
        std::os::unix::fs::symlink(keys.join("env"), its.join("leak.md")).unwrap();
        let hidden = [std::fs::canonicalize(&keys).unwrap()];
        let refused = read_profile(&its.join("leak.md"), &hidden, true).unwrap_err();
        assert!(refused.to_string().contains("unreadable"), "{refused}");
        std::fs::write(its.join("big.md"), "x".repeat(PROFILE_MOST as usize + 1)).unwrap();
        assert!(read_profile(&its.join("big.md"), &hidden, true).is_err());
        // Sonny's own text, not edited, follows Sonny's.
        std::fs::remove_file(&theirs).unwrap();
        install_in(home, "voice", profile).unwrap();
        install_in(home, "voice", "new text").unwrap();
        assert_eq!(std::fs::read_to_string(&theirs).unwrap(), "new text");
    }
}
