//! `/voice`: talking with the window's agent, as Codex's `/voice` has the
//! person talk with its agent. A voice model (Nova Sonic) listens and
//! talks with the person. When the person asks for something, it calls
//! `send`, which gives the agent the person's own words, as heard, the
//! same as typing them would. The agent's replies, questions and waiting
//! approvals go to the voice model as text, and it says the gist.
//!
//! The audio, echo cancellation and the model's stream live in a helper,
//! `sonny-voice session`, as Codex keeps its own in `codex-voice-host`.
//! The window trades only small frames with it over its stdin and
//! stdout: each a big-endian u32 length, then one JSON object tagged by
//! `type` (the interface the helper and the window agreed, 2026-12-05).
//! So the window's keys and drawing never touch audio, nothing runs
//! while voice is off, and a helper that dies takes nothing down with it.
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

/// The helper's program, found beside Sonny's own, else on `PATH`.
pub const HELPER: &str = "sonny-voice";

/// The interface's version, which the helper checks.
pub const PROTOCOL: u64 = 1;

/// The largest frame either side sends.
const MOST: usize = 1 << 20;

/// The regions Nova Sonic runs in, which a refused region's notice names.
pub const REGIONS: &str = "us-east-1, us-west-2, eu-north-1 or ap-northeast-1";

/// What the voice model is told, line by line, as approved with the
/// build (proposal, "The voice model's instructions").
pub const INSTRUCTIONS: &str = "\
You are the voice of the agent in this window. The agent does the work; you only talk with the person.
When the person asks for anything, call send. It gives the agent the person's own words.
Lines that start with [agent] are the agent's replies. Say the key point in a sentence or two. The full reply is on the person's screen, so don't read out code, tables, diffs or paths unless asked.
Lines that start with [ask] are questions the agent is waiting on, with numbered choices. Read them out, and call answer with the choice the person picks.
Lines that start with [approval] are actions waiting for the person's OK. Tell the person one is waiting; they answer it on screen.
Call stay_silent when the person isn't talking to you.";

/// The voice model's three tools. There is no stop: Esc still stops a
/// turn.
pub fn tools() -> Value {
    json!([
        {
            "name": SEND,
            "description": "Give the agent what the person said since your last call, in their own words.",
            "input_schema": {"type": "object", "properties": {}},
        },
        {
            "name": ANSWER,
            "description": "Answer a question the agent is waiting on, with the person's choice.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "ask": {"type": "integer", "description": "The number after # on the [ask] line."},
                    "choice": {"type": "string", "description": "The number of the choice the person picked, or their answer in their words."},
                },
                "required": ["ask", "choice"],
            },
        },
        {
            "name": SILENT,
            "description": "Say nothing: the person isn't talking to you.",
            "input_schema": {"type": "object", "properties": {}},
        },
    ])
}

pub const SEND: &str = "send";
pub const ANSWER: &str = "answer";
pub const SILENT: &str = "stay_silent";

/// What the helper says its voice is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Connecting,
    Listening,
    Speaking,
    Muted,
}

impl State {
    fn of(state: &str) -> Option<State> {
        Some(match state {
            "connecting" => State::Connecting,
            "listening" => State::Listening,
            "speaking" => State::Speaking,
            "muted" => State::Muted,
            _ => return None,
        })
    }

    /// As the footer says it.
    pub fn word(self) -> &'static str {
        match self {
            State::Connecting => "connecting",
            State::Listening => "listening",
            State::Speaking => "speaking",
            State::Muted => "muted",
        }
    }

    /// Whether the microphone is open: the footer says so in the text's
    /// own weight, as it does full access, since nothing holds it back.
    pub fn open(self) -> bool {
        matches!(self, State::Listening | State::Speaking)
    }
}

/// A frame from the helper, read.
#[derive(Debug, PartialEq)]
pub enum Came {
    State(State),
    /// What the person said, final.
    Heard(String),
    /// What the voice said, final: not drawn.
    Said,
    Tool {
        id: String,
        name: String,
        input: Value,
    },
    Error {
        code: String,
        detail: String,
    },
    /// The session is over: `stopped`, `moved` or `error`; `gone` when
    /// the helper went without saying so.
    Ended(String),
}

/// `frame` read: none for a frame of a kind the window doesn't take.
fn came(frame: &Value) -> Option<Came> {
    let field = |key: &str| frame[key].as_str().unwrap_or_default().to_owned();
    Some(match frame["type"].as_str()? {
        "state" => Came::State(State::of(frame["state"].as_str()?)?),
        "heard" => Came::Heard(field("text")),
        "said" => Came::Said,
        "tool" => Came::Tool {
            id: field("id"),
            name: field("name"),
            input: frame["input"].clone(),
        },
        "error" => Came::Error {
            code: field("code"),
            detail: field("detail"),
        },
        "ended" => Came::Ended(field("reason")),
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
pub async fn read_frame(from: &mut (impl AsyncRead + Unpin)) -> Option<Value> {
    let mut length = [0; 4];
    from.read_exact(&mut length).await.ok()?;
    let length = u32::from_be_bytes(length) as usize;
    if length > MOST {
        return None;
    }
    let mut body = vec![0; length];
    from.read_exact(&mut body).await.ok()?;
    serde_json::from_slice::<Value>(&body)
        .ok()
        .filter(Value::is_object)
}

/// What `/voice` starts with, from `[sonny.voice]`.
pub fn start_frame(config: &agent_client::config::Voice) -> Value {
    json!({
        "type": "start",
        "protocol": PROTOCOL,
        "model": config.model,
        "region": config.region,
        "voice": config.voice,
        "turn": config.turn,
        "instructions": INSTRUCTIONS,
        "tools": tools(),
        "audio": "local",
    })
}

/// Voice on in one window: the helper, and what the window told it.
pub struct Voice {
    /// The helper, stopped when the window lets go of it.
    _child: Option<tokio::process::Child>,
    /// Frames on their way to the helper, written beside the loop.
    out: mpsc::UnboundedSender<Vec<u8>>,
    /// Frames from the helper, read beside the loop.
    pub came: mpsc::UnboundedReceiver<Came>,
    pub state: State,
    /// Whether the person muted the microphone.
    pub muted: bool,
    /// What the person said since the voice model last called a tool.
    heard: Vec<String>,
    /// The questions told, by key: each is `#` its place from 1.
    asked: Vec<String>,
    /// The calls told as waiting, by bot, turn and call.
    told: HashSet<(String, i64, String)>,
    /// The running turn's latest reply, told as the turn ends.
    pub reply: Option<String>,
}

/// Let go, the helper is told to stop and given a moment to, so its
/// microphone and lock go as it says they do; past that it is stopped.
impl Drop for Voice {
    fn drop(&mut self) {
        let Some(mut child) = self._child.take() else {
            return;
        };
        let _ = self.out.send(frame(&json!({"type": "stop"})));
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let ended = tokio::time::timeout(STOPPING, child.wait()).await;
                if ended.is_err() {
                    let _ = child.kill().await;
                }
            });
        }
    }
}

/// How long a helper told to stop has before it is stopped.
const STOPPING: std::time::Duration = std::time::Duration::from_secs(2);

impl Voice {
    /// The helper started, told how to start: refused when it can't be
    /// found or run.
    pub fn start(config: &agent_client::config::Voice) -> Result<Voice, String> {
        let program = helper().ok_or_else(|| {
            format!("voice needs {HELPER}, which isn't beside sonny or on PATH")
        })?;
        let mut child = tokio::process::Command::new(&program)
            .arg("session")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| format!("voice: {HELPER} didn't start: {error}"))?;
        let (to, from) = (child.stdin.take(), child.stdout.take());
        let (Some(to), Some(from)) = (to, from) else {
            return Err(format!("voice: {HELPER} didn't start"));
        };
        let mut voice = Voice::over(from, to);
        voice._child = Some(child);
        voice.write(start_frame(config));
        Ok(voice)
    }

    /// Voice over the helper's ends: `from` what it says, `to` what it
    /// is told. Nothing is written yet.
    pub fn over(
        mut from: impl AsyncRead + Unpin + Send + 'static,
        mut to: impl AsyncWrite + Unpin + Send + 'static,
    ) -> Voice {
        let (out, mut going) = mpsc::unbounded_channel::<Vec<u8>>();
        tokio::spawn(async move {
            while let Some(bytes) = going.recv().await {
                if to.write_all(&bytes).await.is_err() || to.flush().await.is_err() {
                    break;
                }
            }
        });
        let (tell, came) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(frame) = read_frame(&mut from).await {
                let Some(said) = self::came(&frame) else {
                    continue;
                };
                let ended = matches!(said, Came::Ended(_));
                if tell.send(said).is_err() || ended {
                    return;
                }
            }
            let _ = tell.send(Came::Ended("gone".into()));
        });
        Voice {
            _child: None,
            out,
            came,
            state: State::Connecting,
            muted: false,
            heard: Vec::new(),
            asked: Vec::new(),
            told: HashSet::new(),
            reply: None,
        }
    }

    fn write(&self, value: Value) {
        let _ = self.out.send(frame(&value));
    }

    /// Text for the voice model, mid-session.
    pub fn inject(&self, text: String) {
        self.write(json!({"type": "inject", "text": text}));
    }

    /// The answer to the voice model's call `id`.
    pub fn result(&self, id: &str, content: &str) {
        self.write(json!({"type": "tool_result", "id": id, "content": content}));
    }

    /// The microphone muted or opened again.
    pub fn mute(&mut self, on: bool) {
        self.muted = on;
        self.write(json!({"type": "mute", "on": on}));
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

    /// The text that tells the voice model of question `ask`, numbered
    /// for `answer`: none when it was told already.
    pub fn ask(&mut self, ask: &crate::asks::Ask) -> Option<String> {
        let key = ask.key();
        if self.asked.contains(&key) {
            return None;
        }
        self.asked.push(key);
        Some(ask_text(self.asked.len(), ask))
    }

    /// The question the voice model numbered `number`.
    pub fn asked(&self, number: i64) -> Option<&str> {
        let at = usize::try_from(number).ok()?.checked_sub(1)?;
        self.asked.get(at).map(String::as_str)
    }

    /// Whether the call by `key` is new to the voice model, which it now
    /// is told of.
    pub fn tell_call(&mut self, key: (String, i64, String)) -> bool {
        self.told.insert(key)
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

/// What the window says of an error the helper names.
pub fn error_notice(code: &str, detail: &str) -> String {
    let detail = detail.trim();
    match code {
        "no_credentials" => "voice: no AWS credentials; it uses the same ones as Bedrock".into(),
        "region_unsupported" => format!(
            "voice: Nova Sonic doesn't run in {detail}; set [sonny.voice] region to {REGIONS}"
        ),
        "access_denied" => "voice: AWS refused the voice model; check Bedrock model access".into(),
        "model_unavailable" => "voice: the voice model isn't available in this region".into(),
        "throttled" => "voice: too many voice sessions at once; try again shortly".into(),
        "no_mic" => "voice: no microphone found".into(),
        "no_speaker" => "voice: no speaker found".into(),
        "mic_denied" if cfg!(target_os = "macos") => {
            "voice: microphone access denied; allow it in System Settings, Privacy & Security, Microphone".into()
        }
        "mic_denied" => "voice: microphone access denied".into(),
        "device_lost" => "voice: the microphone or speaker went away".into(),
        "network" => "voice: the connection to the voice model dropped".into(),
        "protocol" => format!("voice: this {HELPER} doesn't match this sonny; install both from one release"),
        "link" => "voice: the linked machine stopped lending its microphone".into(),
        _ if detail.is_empty() => format!("voice: {code}"),
        _ => format!("voice: {code}: {detail}"),
    }
}

/// The helper: beside this Sonny's own program, as the release ships it,
/// else on `PATH`.
fn helper() -> Option<PathBuf> {
    let beside = (crate::named::me().ok())
        .and_then(|me| me.parent().map(|dir| dir.join(HELPER)))
        .filter(|path| path.is_file());
    beside.or_else(|| on_path(HELPER))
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
    fn a_frame_is_its_length_then_its_json() {
        let bytes = frame(&json!({"type": "stop"}));
        assert_eq!(&bytes[..4], &15u32.to_be_bytes());
        assert_eq!(&bytes[4..], br#"{"type":"stop"}"#);
    }

    #[tokio::test]
    async fn frames_read_back_and_a_frame_too_big_ends_the_reading() {
        let mut bytes = frame(&json!({"type": "heard", "text": "hi"}));
        bytes.extend_from_slice(&((MOST as u32) + 1).to_be_bytes());
        let mut from = bytes.as_slice();
        assert_eq!(
            read_frame(&mut from).await,
            Some(json!({"type": "heard", "text": "hi"}))
        );
        assert_eq!(read_frame(&mut from).await, None);
    }

    #[test]
    fn the_start_frame_carries_the_config_the_lines_and_the_tools() {
        let config = agent_client::config::Voice::default();
        let start = start_frame(&config);
        assert_eq!(start["type"], "start");
        assert_eq!(start["protocol"], PROTOCOL);
        assert_eq!(start["model"], "amazon.nova-2-5-sonic");
        assert_eq!(start["region"], Value::Null);
        assert_eq!(start["voice"], "matthew");
        assert_eq!(start["turn"], "medium");
        assert_eq!(start["audio"], "local");
        assert_eq!(start["instructions"].as_str().unwrap().lines().count(), 6);
        let names: Vec<&str> = (start["tools"].as_array().unwrap().iter())
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, [SEND, ANSWER, SILENT]);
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
        };
        let (from, to) = (tokio::io::empty(), tokio::io::sink());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let _in = runtime.enter();
        let mut voice = Voice::over(from, to);
        assert_eq!(
            voice.ask(&ask).as_deref(),
            Some(
                "[ask] #1 Which store?\nIt decides the schema.\n1. SQLite (recommended)\n2. Postgres"
            )
        );
        assert_eq!(voice.ask(&ask), None);
        assert_eq!(voice.asked(1), Some("ask:4/c1"));
        assert_eq!(voice.asked(2), None);
        assert_eq!(voice.asked(0), None);
    }

    #[test]
    fn a_region_sonic_lacks_names_the_four_it_has() {
        assert_eq!(
            error_notice("region_unsupported", "eu-west-1"),
            "voice: Nova Sonic doesn't run in eu-west-1; set [sonny.voice] region to us-east-1, us-west-2, eu-north-1 or ap-northeast-1"
        );
        assert_eq!(error_notice("odd", ""), "voice: odd");
    }
}
