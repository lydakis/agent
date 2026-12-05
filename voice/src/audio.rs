//! What the session and the audio half say to each other, whichever
//! machine the audio half runs on: echo-cancelled mic frames up (16 kHz,
//! 512 samples, 32 ms), speech down (24 kHz), and a few words of control.
use tokio::sync::mpsc;

/// Mic audio's rate and frame, as Sonic takes it.
pub const MIC_RATE: u32 = 16_000;
pub const MIC_FRAME: usize = 512;
/// Speech's rate, as Sonic sends it.
pub const SPEAK_RATE: u32 = 24_000;

/// How a spawned audio half is told the window's name.
pub const NAME_VAR: &str = "SONNY_VOICE_NAME";
/// How it is told the mic and speaker to open, by name.
pub const MICROPHONE_VAR: &str = "SONNY_VOICE_MICROPHONE";
pub const SPEAKER_VAR: &str = "SONNY_VOICE_SPEAKER";

/// What an audio half opens with: the agent the window shows, for the mic
/// lock, and the mic and speaker by the names the system gives them, the
/// system's own when unnamed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Opening {
    pub name: Option<String>,
    pub microphone: Option<String>,
    pub speaker: Option<String>,
}

impl Opening {
    /// As a spawned audio half is told it.
    pub fn from_env() -> Opening {
        let var = |key| std::env::var(key).ok().filter(|value| !value.is_empty());
        Opening {
            name: var(NAME_VAR),
            microphone: var(MICROPHONE_VAR),
            speaker: var(SPEAKER_VAR),
        }
    }

    /// The environment a spawned audio half is told it in, each variable
    /// set or taken away.
    pub fn vars(&self) -> [(&'static str, Option<&str>); 3] {
        [
            (NAME_VAR, self.name.as_deref()),
            (MICROPHONE_VAR, self.microphone.as_deref()),
            (SPEAKER_VAR, self.speaker.as_deref()),
        ]
    }
}

#[derive(Debug, PartialEq)]
pub enum FromAudio {
    Mic(Vec<i16>),
    /// The devices failed: `no_mic`, `no_speaker`, `mic_denied`,
    /// `no_device` (one named that isn't there) or `device_lost`, or the
    /// machine lending them (`link`), and what the system said.
    DeviceError(&'static str, String),
    /// A newer `/voice` on this machine took the mic: the name its window
    /// gave, if known.
    Moved(Option<String>),
    /// The system is asking the person whether this helper may use the
    /// mic, and opening it waits on their answer.
    Asking,
    /// They answered: the mic is open, or a device error follows.
    Answered,
}

#[derive(Debug, PartialEq)]
pub enum ToAudio {
    Speak(Vec<i16>),
    /// Drop speech not yet played: the person spoke over it.
    Flush,
    Mute(bool),
}

/// The session's end of an audio half.
pub struct AudioLink {
    pub from: mpsc::Receiver<FromAudio>,
    pub to: mpsc::UnboundedSender<ToAudio>,
}

impl AudioLink {
    /// Both ends of a link, for an audio half in this process.
    pub fn pair(depth: usize) -> (AudioLink, AudioEnd) {
        let (from_tx, from_rx) = mpsc::channel(depth);
        let (to_tx, to_rx) = mpsc::unbounded_channel();
        (
            AudioLink {
                from: from_rx,
                to: to_tx,
            },
            AudioEnd {
                to: from_tx,
                from: to_rx,
            },
        )
    }
}

/// The audio half's end.
pub struct AudioEnd {
    pub to: mpsc::Sender<FromAudio>,
    pub from: mpsc::UnboundedReceiver<ToAudio>,
}

pub fn to_bytes(samples: &[i16]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}

pub fn from_bytes(bytes: &[u8]) -> Vec<i16> {
    let (pairs, _) = bytes.as_chunks::<2>();
    pairs.iter().map(|pair| i16::from_le_bytes(*pair)).collect()
}

/// The audio pipe's frames, when the audio half is a process of its own
/// (`sonny-voice audio`, here or on a linked machine): a big-endian u32
/// length, a kind byte, then the body: 0 for one JSON object tagged by
/// `"type"` (`flush`, `mute`, `device_error`, `moved`), 1 for PCM, s16le
/// mono (the mic's up, speech down).
pub mod pipe {
    use super::{FromAudio, ToAudio, from_bytes, to_bytes};
    use serde_json::{Value, json};
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

    const JSON: u8 = 0;
    const PCM: u8 = 1;
    /// The longest frame: a second of speech is 48 KB.
    const MOST: usize = 1 << 20;

    pub fn encode_to(to: &ToAudio) -> Vec<u8> {
        match to {
            ToAudio::Speak(samples) => frame(PCM, &to_bytes(samples)),
            ToAudio::Flush => frame(JSON, json!({"type": "flush"}).to_string().as_bytes()),
            ToAudio::Mute(on) => frame(
                JSON,
                json!({"type": "mute", "on": on}).to_string().as_bytes(),
            ),
        }
    }

    pub fn encode_from(from: &FromAudio) -> Vec<u8> {
        match from {
            FromAudio::Mic(samples) => frame(PCM, &to_bytes(samples)),
            FromAudio::DeviceError(code, detail) => frame(
                JSON,
                json!({"type": "device_error", "code": code, "detail": detail})
                    .to_string()
                    .as_bytes(),
            ),
            FromAudio::Moved(to) => frame(
                JSON,
                json!({"type": "moved", "to": to}).to_string().as_bytes(),
            ),
            FromAudio::Asking => frame(JSON, br#"{"type":"asking"}"#),
            FromAudio::Answered => frame(JSON, br#"{"type":"answered"}"#),
        }
    }

    fn frame(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(5 + body.len());
        out.extend_from_slice(&(body.len() as u32 + 1).to_be_bytes());
        out.push(kind);
        out.extend_from_slice(body);
        out
    }

    /// The next frame's kind and body; `None` once the pipe closes or
    /// breaks.
    async fn read<R: AsyncRead + Unpin>(reader: &mut R) -> Option<(u8, Vec<u8>)> {
        let mut len = [0u8; 4];
        reader.read_exact(&mut len).await.ok()?;
        let len = u32::from_be_bytes(len) as usize;
        if len == 0 || len > MOST {
            return None;
        }
        let mut body = vec![0u8; len];
        reader.read_exact(&mut body).await.ok()?;
        let kind = body.remove(0);
        Some((kind, body))
    }

    /// The next frame the session sends the audio half.
    pub async fn read_to<R: AsyncRead + Unpin>(reader: &mut R) -> Option<ToAudio> {
        loop {
            let (kind, body) = read(reader).await?;
            if kind == PCM {
                return Some(ToAudio::Speak(from_bytes(&body)));
            }
            let value: Value = serde_json::from_slice(&body).ok()?;
            match value["type"].as_str() {
                Some("flush") => return Some(ToAudio::Flush),
                Some("mute") => return Some(ToAudio::Mute(value["on"].as_bool() == Some(true))),
                // A word from a newer build: passed over.
                _ => continue,
            }
        }
    }

    /// The next frame the audio half sends the session.
    pub async fn read_from<R: AsyncRead + Unpin>(reader: &mut R) -> Option<FromAudio> {
        loop {
            let (kind, body) = read(reader).await?;
            if kind == PCM {
                return Some(FromAudio::Mic(from_bytes(&body)));
            }
            let value: Value = serde_json::from_slice(&body).ok()?;
            match value["type"].as_str() {
                Some("moved") => {
                    let to = value["to"].as_str().map(str::to_owned);
                    return Some(FromAudio::Moved(to));
                }
                Some("asking") => return Some(FromAudio::Asking),
                Some("answered") => return Some(FromAudio::Answered),
                Some("device_error") => {
                    let code = match value["code"].as_str() {
                        Some("no_mic") => "no_mic",
                        Some("no_speaker") => "no_speaker",
                        Some("mic_denied") => "mic_denied",
                        Some("no_device") => "no_device",
                        Some("link") => "link",
                        _ => "device_lost",
                    };
                    let detail = value["detail"].as_str().unwrap_or_default().to_owned();
                    return Some(FromAudio::DeviceError(code, detail));
                }
                _ => continue,
            }
        }
    }

    pub async fn write<W: AsyncWrite + Unpin>(writer: &mut W, bytes: &[u8]) -> std::io::Result<()> {
        writer.write_all(bytes).await?;
        writer.flush().await
    }
}

impl AudioLink {
    /// An audio half that is a process of its own, `argv`, speaking the
    /// audio pipe's frames on its stdin and stdout: `sonny-voice audio`, or
    /// a command that reaches one on another machine. What it opens with
    /// goes to it in its environment ([`Opening::vars`]). Its exit ends the
    /// link; what it said of why comes first.
    pub fn spawn(argv: &[String], opening: &Opening) -> Result<AudioLink, (&'static str, String)> {
        let Some((program, args)) = argv.split_first() else {
            return Err(("protocol", "the audio command is empty".to_owned()));
        };
        let mut command = tokio::process::Command::new(program);
        command.args(args);
        for (key, value) in opening.vars() {
            match value {
                Some(value) => command.env(key, value),
                None => command.env_remove(key),
            };
        }
        let mut child = command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| ("device_lost", format!("{program}: {e}")))?;
        let (Some(mut stdin), Some(mut stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(("device_lost", format!("{program}: no pipes")));
        };
        let (link, mut end) = AudioLink::pair(256);
        let to = end.to.clone();
        tokio::spawn(async move {
            // Held here, so the process is killed once the link is gone.
            let _child = child;
            while let Some(from) = pipe::read_from(&mut stdout).await {
                if to.send(from).await.is_err() {
                    return;
                }
            }
        });
        tokio::spawn(async move {
            while let Some(to) = end.from.recv().await {
                if pipe::write(&mut stdin, &pipe::encode_to(&to))
                    .await
                    .is_err()
                {
                    return;
                }
            }
        });
        Ok(link)
    }
}

/// Serves an audio half over `reader` and `writer` (the audio pipe's
/// frames) until the session's side closes or the audio ends.
pub async fn serve<R, W>(mut link: AudioLink, mut reader: R, mut writer: W)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin,
{
    let to = link.to.clone();
    let mut down = tokio::spawn(async move {
        while let Some(frame) = pipe::read_to(&mut reader).await {
            if to.send(frame).is_err() {
                return;
            }
        }
    });
    loop {
        tokio::select! {
            from = link.from.recv() => {
                let Some(from) = from else { return };
                let last = matches!(from, FromAudio::Moved(_) | FromAudio::DeviceError(..));
                if pipe::write(&mut writer, &pipe::encode_from(&from)).await.is_err() || last {
                    return;
                }
            }
            _ = &mut down => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_audio_pipe_carries_every_word_both_ways() {
        let mut bytes = Vec::new();
        for to in [
            ToAudio::Speak(vec![1, -2, 3]),
            ToAudio::Flush,
            ToAudio::Mute(true),
        ] {
            bytes.extend(pipe::encode_to(&to));
        }
        let mut reader = bytes.as_slice();
        assert_eq!(
            pipe::read_to(&mut reader).await,
            Some(ToAudio::Speak(vec![1, -2, 3]))
        );
        assert_eq!(pipe::read_to(&mut reader).await, Some(ToAudio::Flush));
        assert_eq!(pipe::read_to(&mut reader).await, Some(ToAudio::Mute(true)));
        assert_eq!(pipe::read_to(&mut reader).await, None);
        let mut bytes = Vec::new();
        for from in [
            FromAudio::Mic(vec![5; 4]),
            FromAudio::DeviceError("mic_denied", "no".into()),
            FromAudio::Moved(Some("lead".into())),
            FromAudio::Moved(None),
            FromAudio::Asking,
            FromAudio::Answered,
        ] {
            bytes.extend(pipe::encode_from(&from));
        }
        let mut reader = bytes.as_slice();
        assert_eq!(
            pipe::read_from(&mut reader).await,
            Some(FromAudio::Mic(vec![5; 4]))
        );
        assert_eq!(
            pipe::read_from(&mut reader).await,
            Some(FromAudio::DeviceError("mic_denied", "no".into()))
        );
        assert_eq!(
            pipe::read_from(&mut reader).await,
            Some(FromAudio::Moved(Some("lead".into())))
        );
        assert_eq!(
            pipe::read_from(&mut reader).await,
            Some(FromAudio::Moved(None))
        );
        assert_eq!(pipe::read_from(&mut reader).await, Some(FromAudio::Asking));
        assert_eq!(
            pipe::read_from(&mut reader).await,
            Some(FromAudio::Answered)
        );
    }

    #[tokio::test]
    async fn an_audio_half_served_over_a_pipe_is_the_session_s_as_if_here() {
        // The audio half's end, served over a pipe; the session's end reads
        // that pipe as `spawn` reads a process.
        let (half, mut devices) = AudioLink::pair(8);
        let (session_side, half_side) = tokio::io::duplex(1 << 16);
        let (half_read, half_write) = tokio::io::split(half_side);
        tokio::spawn(serve(half, half_read, half_write));
        let (mut read, mut write) = tokio::io::split(session_side);
        devices.to.send(FromAudio::Mic(vec![9; 512])).await.unwrap();
        assert_eq!(
            pipe::read_from(&mut read).await,
            Some(FromAudio::Mic(vec![9; 512]))
        );
        pipe::write(&mut write, &pipe::encode_to(&ToAudio::Speak(vec![4; 10])))
            .await
            .unwrap();
        assert_eq!(devices.from.recv().await, Some(ToAudio::Speak(vec![4; 10])));
        devices.to.send(FromAudio::Moved(None)).await.unwrap();
        assert_eq!(
            pipe::read_from(&mut read).await,
            Some(FromAudio::Moved(None))
        );
    }
}
