//! The frames the window and the helper trade over the helper's stdin and
//! stdout, as Codex's voice host frames its control messages: a big-endian
//! u32 length, then one JSON object tagged by `"type"`.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The protocol `start` names: one other than this is refused.
pub const PROTOCOL: u64 = 2;
/// The longest frame either side takes.
pub const MAX_FRAME: usize = 1 << 20;

/// Remember a call for the entire /voice, including replacement streams.
/// Without a provider replay watermark eviction could reauthorize a send.
/// Charge one helper frame's worth of IDs and their handles, excluding
/// allocator and table overhead; check duplicates even when full.
#[derive(Default)]
pub struct CallIds {
    ids: std::collections::HashSet<Box<str>>,
    bytes: usize,
}

#[derive(Debug, PartialEq)]
pub enum Admission {
    New,
    Ignore,
    Full,
}

impl CallIds {
    pub const FULL: &'static str =
        "voice call history is full; check the conversation before restarting /voice";

    pub fn admit(&mut self, id: &str) -> Admission {
        if id.is_empty() || self.ids.contains(id) {
            return Admission::Ignore;
        }
        let charge = size_of::<Box<str>>() + id.len();
        if charge > MAX_FRAME - self.bytes {
            return Admission::Full;
        }
        self.ids.insert(id.into());
        self.bytes += charge;
        Admission::New
    }
}

/// What the voice model is told when the window goes to another agent,
/// voice still on: who it talks with from then on.
pub fn window_line(name: &str) -> String {
    format!("[window] {name}")
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// What the window sends. A frame type this helper doesn't know reads as
/// `Unknown` and is ignored, as are fields it doesn't know.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromWindow {
    Start(Box<Start>),
    Inject {
        text: String,
        /// A turn's reply: one still waiting to be told when the person
        /// types becomes background instead of a request for speech.
        #[serde(default)]
        reply: bool,
    },
    /// The person typed to the agent: the voice stops talking at once and
    /// says nothing more until it hears the person, as Codex's typing
    /// silences its voice.
    Typed {
        /// The same conversation will supply a screen update. Seal
        /// Sonic on this frame, not a later receipt.
        screen: bool,
    },
    /// Context for later questions, never a request to speak or act.
    /// While a submission is pending Sonic holds new mic input, not
    /// the person's draft. Only committed text follows.
    Screen {
        text: String,
        pending: bool,
        serial: u64,
    },
    ScreenOverflow,
    /// The window won't accept input from before a destination or mic
    /// change. Reply in the same FIFO as transcripts and tool calls.
    Fence {
        serial: u64,
    },
    ToolResult {
        id: String,
        content: String,
    },
    Mute {
        on: bool,
    },
    /// The window went to another agent, voice still on: who, and that
    /// agent's conversation as background, in place of the one before.
    Name {
        name: String,
        #[serde(default)]
        context: String,
    },
    /// The window's agent's conversation as it stands, asked for with
    /// [`ToWindow::Background`].
    Background {
        context: String,
    },
    Stop,
    /// The local reader lost the frame boundary; close the session and report it.
    #[serde(skip)]
    InputError(String),
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Start {
    pub protocol: u64,
    pub model: String,
    /// `None`: the AWS chain's region.
    pub region: Option<String>,
    pub voice: String,
    #[serde(default)]
    pub silence: Silence,
    /// The agent the window shows: a window this one's mic moves away
    /// from is told it.
    #[serde(default)]
    pub name: Option<String>,
    /// The mic and speaker to open, by the names the system gives them,
    /// wherever the audio is; unset, the system's own.
    #[serde(default)]
    pub microphone: Option<String>,
    #[serde(default)]
    pub speaker: Option<String>,
    pub instructions: String,
    pub tools: Vec<Tool>,
    /// Where the mic and speaker are: `"local"` on this machine.
    pub audio: Value,
    /// The window's agent's recent conversation as background, Codex's
    /// startup context: GPT-Live is told it after the instructions, as
    /// Codex tells it, and Sonic as history; empty when there is none.
    #[serde(default)]
    pub context: String,
}

impl Start {
    /// GPT-Live's instructions: the instructions, then the background, as
    /// Codex joins them.
    pub fn told(&self) -> String {
        match self.context.is_empty() {
            true => self.instructions.clone(),
            false => format!("{}\n\n{}", self.instructions, self.context),
        }
    }
}

/// How long a pause ends what the person says: Sonic's endpointing
/// sensitivity, HIGH, MEDIUM or LOW (1.5, 1.75 and about 2 s).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Silence {
    Short,
    #[default]
    Medium,
    Long,
}

impl Silence {
    pub fn sensitivity(self) -> &'static str {
        match self {
            Silence::Short => "HIGH",
            Silence::Medium => "MEDIUM",
            Silence::Long => "LOW",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Connecting,
    /// The system is asking the person for the mic, and the voice waits
    /// on their answer.
    Asking,
    Listening,
    Speaking,
    Muted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Ended {
    Stopped,
    Moved,
    Error,
}

/// What the helper sends.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToWindow {
    State {
        state: State,
    },
    Heard {
        text: String,
    },
    Said {
        text: String,
    },
    /// The meter's two levels, each a height from 0 (no sound) to 7: what
    /// the mic heard and the voice's speech as played, in the last tenth
    /// of a second. Sent only while the mic is open, and only when they
    /// change.
    Levels {
        mic: u8,
        voice: u8,
    },
    Tool {
        id: String,
        name: String,
        input: Value,
    },
    /// The next connection is opening to continue the talk: the window
    /// sends its agent's conversation as it stands.
    Background,
    /// The helper has taken this screen generation, past any outstanding
    /// mic cut. On Sonic the stream has switched too. Not a provider ACK.
    ScreenReady {
        serial: u64,
    },
    Error {
        code: String,
        detail: String,
    },
    Ended {
        reason: Ended,
        /// With `moved`: the `name` the newer window gave, if known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<String>,
    },
}

impl ToWindow {
    pub fn error(code: &str, detail: impl Into<String>) -> Self {
        ToWindow::Error {
            code: code.to_owned(),
            detail: detail.into(),
        }
    }
}

/// Why a frame could not be read.
#[derive(Debug)]
pub enum ReadError {
    /// The other side closed the pipe between frames.
    Closed,
    Io(std::io::Error),
    TooLong(usize),
    Json(serde_json::Error),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadError::Closed => f.write_str("the pipe closed"),
            ReadError::Io(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                f.write_str("the window closed in the middle of a voice frame")
            }
            ReadError::Io(e) => write!(f, "reading a frame: {e}"),
            ReadError::TooLong(len) => write!(
                f,
                "the window sent a {len}-byte voice frame (limit {MAX_FRAME})"
            ),
            ReadError::Json(e) => write!(f, "a frame that is not one we know: {e}"),
        }
    }
}

/// The next frame's JSON, unread as any type.
pub async fn read_raw<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Vec<u8>, ReadError> {
    let mut len = [0u8; 4];
    let got = reader.read(&mut len).await.map_err(ReadError::Io)?;
    if got == 0 {
        return Err(ReadError::Closed);
    }
    reader
        .read_exact(&mut len[got..])
        .await
        .map_err(ReadError::Io)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(ReadError::TooLong(len));
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).await.map_err(ReadError::Io)?;
    Ok(body)
}

pub async fn read<R: AsyncRead + Unpin, T: for<'a> Deserialize<'a>>(
    reader: &mut R,
) -> Result<T, ReadError> {
    serde_json::from_slice(&read_raw(reader).await?).map_err(ReadError::Json)
}

pub fn encode<T: Serialize>(frame: &T) -> Vec<u8> {
    let body = serde_json::to_vec(frame).unwrap_or_default();
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    out
}

pub async fn write<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    frame: &T,
) -> std::io::Result<()> {
    writer.write_all(&encode(frame)).await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_call_ids_are_not_limited_by_a_call_count() {
        let mut ids = CallIds::default();
        for n in 0..5_000 {
            assert_eq!(ids.admit(&format!("tool-{n}")), Admission::New);
        }
        assert_eq!(ids.admit("tool-0"), Admission::Ignore);
        assert_eq!(ids.admit("tool-4999"), Admission::Ignore);
    }

    #[test]
    fn one_frame_of_id_storage_fits_exactly_and_never_evicts_a_prior_call() {
        let mut ids = CallIds::default();
        let width = MAX_FRAME / 2 - size_of::<Box<str>>();
        let a = "a".repeat(width);
        let b = "b".repeat(width);
        assert_eq!(ids.admit(""), Admission::Ignore);
        assert_eq!(ids.admit(&a), Admission::New);
        assert_eq!(ids.admit(&a), Admission::Ignore);
        assert_eq!(ids.admit(&format!("{b}x")), Admission::Full);
        assert_eq!(ids.admit(&b), Admission::New);
        assert_eq!(ids.admit(&a), Admission::Ignore);
        assert_eq!(ids.admit("c"), Admission::Full);
        assert_eq!(ids.admit(&b), Admission::Ignore);
    }
    use serde_json::json;

    #[tokio::test]
    async fn frames_are_a_length_then_json_tagged_by_type() {
        let mut bytes = encode(&ToWindow::Heard { text: "hi".into() });
        assert_eq!(
            &bytes[..4],
            &(br#"{"type":"heard","text":"hi"}"#.len() as u32).to_be_bytes()
        );
        bytes.extend(encode(&json!({"type": "mute", "on": true})));
        let mut reader = bytes.as_slice();
        let heard: ToWindow = read(&mut reader).await.unwrap();
        assert_eq!(heard, ToWindow::Heard { text: "hi".into() });
        let mute: FromWindow = read(&mut reader).await.unwrap();
        assert_eq!(mute, FromWindow::Mute { on: true });
        assert!(matches!(
            read::<_, FromWindow>(&mut reader).await,
            Err(ReadError::Closed)
        ));
    }

    #[tokio::test]
    async fn the_window_s_start_reads_as_the_interface_writes_it() {
        let start = json!({
            "type": "start", "protocol": PROTOCOL, "model": "amazon.nova-2-5-sonic",
            "region": null, "voice": "matthew", "silence": "short", "name": "lead",
            "instructions": "Be brief.", "audio": "local",
            "tools": [{"name": "send", "description": "d", "input_schema": {"type": "object"}}]
        });
        let bytes = encode(&start);
        let FromWindow::Start(start) = read(&mut bytes.as_slice()).await.unwrap() else {
            panic!("not a start");
        };
        assert_eq!(start.region, None);
        assert_eq!(start.silence.sensitivity(), "HIGH");
        assert_eq!(start.name.as_deref(), Some("lead"));
        assert_eq!(start.tools[0].name, "send");
        assert!(start.context.is_empty());
    }

    #[tokio::test]
    async fn frames_and_fields_this_helper_does_not_know_are_ignored() {
        let mut bytes = encode(&json!({"type": "wave", "hand": "left"}));
        bytes.extend(encode(&json!({"type": "mute", "on": false, "fade": 3})));
        let mut reader = bytes.as_slice();
        let wave: FromWindow = read(&mut reader).await.unwrap();
        assert_eq!(wave, FromWindow::Unknown);
        let mute: FromWindow = read(&mut reader).await.unwrap();
        assert_eq!(mute, FromWindow::Mute { on: false });
    }

    #[test]
    fn levels_are_one_small_frame() {
        assert_eq!(
            serde_json::to_value(ToWindow::Levels { mic: 3, voice: 0 }).unwrap(),
            json!({"type": "levels", "mic": 3, "voice": 0})
        );
    }

    #[test]
    fn moved_names_the_newer_window_only_when_known() {
        let moved = ToWindow::Ended {
            reason: Ended::Moved,
            to: Some("lead".into()),
        };
        assert_eq!(
            serde_json::to_value(moved).unwrap(),
            json!({"type": "ended", "reason": "moved", "to": "lead"})
        );
        let stopped = ToWindow::Ended {
            reason: Ended::Stopped,
            to: None,
        };
        assert_eq!(
            serde_json::to_value(stopped).unwrap(),
            json!({"type": "ended", "reason": "stopped"})
        );
    }

    #[tokio::test]
    async fn a_frame_past_the_limit_is_refused_unread() {
        let mut bytes = ((MAX_FRAME + 1) as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(b"body");
        let mut reader = bytes.as_slice();
        assert!(matches!(
            read::<_, FromWindow>(&mut reader).await,
            Err(ReadError::TooLong(_))
        ));
        assert_eq!(reader, b"body");
    }
}
