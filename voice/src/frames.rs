//! The frames the window and the helper trade over the helper's stdin and
//! stdout, as Codex's voice host frames its control messages: a big-endian
//! u32 length, then one JSON object tagged by `"type"`.
use agent_client::TRANSCRIPT_BYTES;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The protocol `start` names: one other than this is refused. 5 since a
/// window can have replies read aloud (`start.listen`, `read`,
/// `stop_reading`, `reading`).
pub const PROTOCOL: u64 = 5;
/// The longest frame either side takes.
pub const MAX_FRAME: usize = 1 << 20;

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
        /// types is kept as [`FromWindow::Screen`] instead.
        #[serde(default)]
        reply: bool,
    },
    /// The person typed to the agent: the voice stops talking at once and
    /// says nothing more until it hears the person, as Codex's typing
    /// silences its voice.
    Typed,
    /// What the person typed or the agent wrote, already on screen: for
    /// the voice model to know, never to say.
    Screen {
        text: String,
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
    /// Words to read aloud, word for word, after any reading still playing
    /// or waiting: `id` names the reply they come from.
    Read {
        id: String,
        text: String,
    },
    /// The reading playing ends at once, and those waiting are dropped.
    StopReading,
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
    /// The voice model, PROVIDER/MODEL. Empty: none, only reading aloud,
    /// so no mic is opened and only `listen` and `audio` count.
    pub model: String,
    /// `None`: the AWS chain's region.
    pub region: Option<String>,
    #[serde(default)]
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
    #[serde(default)]
    pub instructions: String,
    #[serde(default)]
    pub tools: Vec<Tool>,
    /// Where the mic and speaker are: `"local"` on this machine.
    pub audio: Value,
    /// The window's agent's recent conversation as background, Codex's
    /// startup context: GPT-Live is told it after the instructions, as
    /// Codex tells it, and Sonic as history; empty when there is none.
    #[serde(default)]
    pub context: String,
    /// Set when the window may send [`FromWindow::Read`].
    #[serde(default)]
    pub listen: Option<Listen>,
}

/// How replies are read aloud: Amazon Polly's generative `voice`, in
/// `region`, else the AWS chain's.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Listen {
    pub voice: String,
    #[serde(default)]
    pub region: Option<String>,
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

/// Where a reading is: its first audio `started` playing, it `ended`
/// played whole, it was `stopped` (by `stop_reading` or the person
/// speaking over it), or it `failed`, an error frame first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reading {
    Started,
    Ended,
    Stopped,
    Failed,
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
    /// the mic heard and the voice's speech as played, a reading's
    /// included, in the last tenth of a second. Sent only while the mic is
    /// open, and only when they change; with no voice model, only while a
    /// reading plays, `mic` always 0.
    Levels {
        mic: u8,
        voice: u8,
    },
    /// A call of the voice model's. A call to send carries the talk that
    /// led to it: what was said on both sides since the last send.
    Tool {
        id: String,
        name: String,
        input: Value,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        talk: String,
    },
    /// The next connection is opening to continue the talk: the window
    /// sends its agent's conversation as it stands.
    Background,
    /// The window's [`FromWindow::Name`] is taken: what was said to the
    /// agent before is let go, and what follows is for the one named.
    Named,
    /// Where the reading `id` names is.
    Reading {
        id: String,
        state: Reading,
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

/// The talk since the last send as Codex writes its `transcript_delta`,
/// one `user: ...` or `assistant: ...` line each: the newest
/// [`TRANSCRIPT_BYTES`] kept, after a `…`, as each line comes.
#[derive(Debug, Default)]
pub struct Talk(String);

impl Talk {
    /// `text`, said by `who` (`user` or `assistant`).
    pub fn push(&mut self, who: &str, text: &str) {
        if !self.0.is_empty() {
            self.0.push('\n');
        }
        self.0.push_str(who);
        self.0.push_str(": ");
        self.0.push_str(text);
        if self.0.len() > TRANSCRIPT_BYTES {
            let mut start = self.0.len() - (TRANSCRIPT_BYTES - '…'.len_utf8());
            while !self.0.is_char_boundary(start) {
                start += 1;
            }
            self.0 = format!("…{}", &self.0[start..]);
        }
    }

    /// What was said since it was last taken.
    pub fn take(&mut self) -> String {
        std::mem::take(&mut self.0)
    }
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
    use serde_json::json;

    #[test]
    fn the_talk_keeps_its_newest_4_kib_as_codex_does() {
        let mut talk = Talk::default();
        talk.push("user", "hi");
        talk.push("assistant", "hello");
        assert_eq!(talk.take(), "user: hi\nassistant: hello");
        assert_eq!(talk.take(), "");
        for _ in 0..100 {
            talk.push("user", &"é".repeat(3000));
            assert!(talk.0.len() <= TRANSCRIPT_BYTES, "{}", talk.0.len());
        }
        talk.push("assistant", "done");
        let kept = talk.take();
        assert!(kept.len() <= TRANSCRIPT_BYTES, "{}", kept.len());
        assert!(kept.starts_with('…') && kept.ends_with("é\nassistant: done"));
    }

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
