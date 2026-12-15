//! What the session and the audio half say to each other, whichever
//! machine the audio half runs on: echo-cancelled mic frames up (16 kHz,
//! 512 samples, 32 ms), speech down (24 kHz), and a few words of control.
use crate::log::note;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::mpsc;

/// Mic audio's rate and frame, as Sonic takes it.
pub const MIC_RATE: u32 = 16_000;
pub const MIC_FRAME: usize = 512;
/// Speech's rate, as Sonic sends it.
pub const SPEAK_RATE: u32 = 24_000;
/// The same catch-up budget for a new stream, queued mic, and source
/// handoff. A missing capture receipt is not permission to use old sound.
pub const HANDOFF: Duration = Duration::from_secs(3);
pub const UNCONFIRMED: &str =
    "the mic change wasn't confirmed; use matching voice helpers, restart /voice and repeat";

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
    /// Every mic frame before this mark belongs to the previous cut.
    Captured(u64),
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
    /// Discard captured and partially processed input and return a
    /// marker up the same FIFO as the microphone, not a side channel.
    Cut(u64),
}

/// Only a switch or unmute cuts capture. These overlap with stream
/// setup: mic and window admission need both the source and session.
#[derive(Default)]
pub struct Capture {
    serial: u64,
    deadline: Option<tokio::time::Instant>,
    receipt: Option<u64>,
}

impl Capture {
    pub fn cut(&mut self, link: &AudioLink) {
        self.serial += 1;
        self.deadline
            .get_or_insert_with(|| tokio::time::Instant::now() + HANDOFF);
        self.receipt = None;
        let _ = link.to.send(ToAudio::Cut(self.serial));
    }

    pub fn waiting(&self) -> bool {
        self.deadline.is_some()
    }

    pub fn expired(&self) -> bool {
        self.deadline
            .is_some_and(|end| tokio::time::Instant::now() >= end)
    }

    pub fn ready(&mut self, serial: u64) -> Option<u64> {
        if self.waiting() {
            self.receipt = Some(serial);
            None
        } else {
            Some(serial)
        }
    }

    pub fn captured(&mut self, serial: u64) -> Option<u64> {
        if serial == self.serial && !self.expired() {
            self.deadline = None;
            return self.receipt.take();
        }
        None
    }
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
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &sample in samples {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

pub fn from_bytes(bytes: &[u8]) -> Vec<i16> {
    let (pairs, _) = bytes.as_chunks::<2>();
    pairs.iter().map(|pair| i16::from_le_bytes(*pair)).collect()
}

/// The audio pipe's frames, when the audio half is a process of its own
/// (`sonny-voice audio`, here or on a linked machine): a big-endian u32
/// length, a kind byte, then the body: 0 for one JSON object tagged by
/// `"type"` (`flush`, `mute`, `cut`, `captured`, `device_error`, `moved`), 1 for PCM, s16le
/// mono (the mic's up, speech down).
pub mod pipe {
    use super::{FromAudio, ToAudio, from_bytes};
    use serde_json::{Value, json};
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

    const JSON: u8 = 0;
    const PCM: u8 = 1;
    /// The longest frame: a second of speech is 48 KB.
    const MOST: usize = 1 << 20;

    pub fn encode_to(to: &ToAudio) -> Vec<u8> {
        match to {
            ToAudio::Speak(samples) => frame_pcm(samples),
            ToAudio::Flush => frame(JSON, json!({"type": "flush"}).to_string().as_bytes()),
            ToAudio::Cut(serial) => frame(
                JSON,
                json!({"type":"cut","serial":serial}).to_string().as_bytes(),
            ),
            ToAudio::Mute(on) => frame(
                JSON,
                json!({"type": "mute", "on": on}).to_string().as_bytes(),
            ),
        }
    }

    pub fn encode_from(from: &FromAudio) -> Vec<u8> {
        match from {
            FromAudio::Mic(samples) => frame_pcm(samples),
            FromAudio::Captured(serial) => frame(
                JSON,
                json!({"type":"captured","serial":serial})
                    .to_string()
                    .as_bytes(),
            ),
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

    fn frame_pcm(samples: &[i16]) -> Vec<u8> {
        let byte_len = samples.len() * 2;
        let mut out = Vec::with_capacity(5 + byte_len);
        out.extend_from_slice(&(byte_len as u32 + 1).to_be_bytes());
        out.push(PCM);
        for &sample in samples {
            out.extend_from_slice(&sample.to_le_bytes());
        }
        out
    }

    /// The next raw frame (`[kind, body...]`) without shifting the payload;
    /// `None` once the pipe closes or breaks.
    async fn read<R: AsyncRead + Unpin>(reader: &mut R) -> Option<Vec<u8>> {
        let mut len = [0u8; 4];
        reader.read_exact(&mut len).await.ok()?;
        let len = u32::from_be_bytes(len) as usize;
        if len == 0 || len > MOST {
            return None;
        }
        let mut frame = vec![0u8; len];
        reader.read_exact(&mut frame).await.ok()?;
        Some(frame)
    }

    /// The next frame the session sends the audio half.
    pub async fn read_to<R: AsyncRead + Unpin>(reader: &mut R) -> Option<ToAudio> {
        loop {
            let frame = read(reader).await?;
            let (kind, body) = (frame[0], &frame[1..]);
            if kind == PCM {
                return Some(ToAudio::Speak(from_bytes(body)));
            }
            let value: Value = serde_json::from_slice(body).ok()?;
            match value["type"].as_str() {
                Some("flush") => return Some(ToAudio::Flush),
                Some("cut") => return Some(ToAudio::Cut(value["serial"].as_u64()?)),
                Some("mute") => return Some(ToAudio::Mute(value["on"].as_bool() == Some(true))),
                // A word from a newer build: passed over.
                _ => continue,
            }
        }
    }

    /// The next frame the audio half sends the session.
    pub async fn read_from<R: AsyncRead + Unpin>(reader: &mut R) -> Option<FromAudio> {
        loop {
            let frame = read(reader).await?;
            let (kind, body) = (frame[0], &frame[1..]);
            if kind == PCM {
                return Some(FromAudio::Mic(from_bytes(body)));
            }
            let value: Value = serde_json::from_slice(body).ok()?;
            match value["type"].as_str() {
                Some("moved") => {
                    let to = value["to"].as_str().map(str::to_owned);
                    return Some(FromAudio::Moved(to));
                }
                Some("asking") => return Some(FromAudio::Asking),
                Some("captured") => return Some(FromAudio::Captured(value["serial"].as_u64()?)),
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

/// The waits before each opening again of an audio command that ended
/// after it carried the mic, as the link it goes through drops: five,
/// about a minute in all, before the session is told the link failed.
pub const REOPEN: [Duration; 5] = [
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(16),
    Duration::from_secs(30),
];

impl AudioLink {
    /// An audio half that is a process of its own, `argv`, speaking the
    /// audio pipe's frames on its stdin and stdout: `sonny-voice audio`, or
    /// a command that reaches one on another machine. What it opens with
    /// goes to it in its environment ([`Opening::vars`]); what it writes to
    /// stderr goes to the helper's log. Once it has carried the mic, its
    /// end, or a `link` error, opens it again after each of [`REOPEN`]'s
    /// waits, the speech meanwhile dropped; the session's mic goes quiet
    /// till then. What else it says of why it ended ends the link.
    pub fn spawn(argv: &[String], opening: &Opening) -> Result<AudioLink, (&'static str, String)> {
        Self::spawn_with(argv, opening, &REOPEN)
    }

    /// [`Self::spawn`], opening again after each of `waits`.
    fn spawn_with(
        argv: &[String],
        opening: &Opening,
        waits: &'static [Duration],
    ) -> Result<AudioLink, (&'static str, String)> {
        let leg = Leg::open(argv, opening)?;
        let (link, end) = AudioLink::pair(256);
        tokio::spawn(carry(argv.to_vec(), opening.clone(), waits, leg, end));
        Ok(link)
    }
}

/// One run of an audio command: what it says and what it is told, each
/// carried beside, so a full pipe one way never holds up the other.
struct Leg {
    said: mpsc::Receiver<FromAudio>,
    tell: RemoteSender,
}

impl Leg {
    fn open(argv: &[String], opening: &Opening) -> Result<Leg, (&'static str, String)> {
        let Some((program, args)) = argv.split_first() else {
            return Err(("invalid_frame", "the audio command is empty".to_owned()));
        };
        let mut command = tokio::process::Command::new(program);
        command.args(args);
        for (key, value) in opening.vars() {
            match value {
                Some(value) => command.env(key, value),
                None => command.env_remove(key),
            };
        }
        let mut child = agent_client::process::spawn_tokio(
            command
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::inherit())
                .kill_on_drop(true),
        )
        .map_err(|e| ("device_lost", format!("{program}: {e}")))?;
        let (Some(stdin), Some(mut stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(("device_lost", format!("{program}: no pipes")));
        };
        let (tx, said) = mpsc::channel(256);
        tokio::spawn(async move {
            // Held here, so the process is killed once its leg is let go.
            let _child = child;
            while let Some(from) = pipe::read_from(&mut stdout).await {
                if tx.send(from).await.is_err() {
                    return;
                }
            }
        });
        let (tell, writer) = remote_queue();
        tokio::spawn(writer.write_to(stdin));
        Ok(Leg { said, tell })
    }
}

/// One FIFO per leg. The sole sender announces a Flush before queueing it,
/// so the writer knows whether speech at the head has already been cut off
/// without draining or searching the tail. No extra field on each chunk.
struct RemoteSender {
    commands: mpsc::UnboundedSender<ToAudio>,
    flushes: Arc<AtomicUsize>,
}

struct RemoteWriter {
    commands: mpsc::UnboundedReceiver<ToAudio>,
    flushes: Arc<AtomicUsize>,
}

fn remote_queue() -> (RemoteSender, RemoteWriter) {
    let (tx, rx) = mpsc::unbounded_channel();
    let flushes = Arc::new(AtomicUsize::new(0));
    let sender = RemoteSender {
        commands: tx,
        flushes: flushes.clone(),
    };
    let writer = RemoteWriter {
        commands: rx,
        flushes,
    };
    (sender, writer)
}

impl RemoteSender {
    fn send(&mut self, to: ToAudio) {
        if matches!(to, ToAudio::Flush) {
            self.flushes.fetch_add(1, Ordering::Release);
        }
        // No await between announcing a Flush and sending it. A failed
        // send means this leg's only reader (and counter user) is gone.
        let _ = self.commands.send(to);
    }
}

impl RemoteWriter {
    async fn next(&mut self) -> Option<ToAudio> {
        // recv cooperatively yields even while skipping a long stale run.
        while let Some(to) = self.commands.recv().await {
            match to {
                ToAudio::Speak(_) if self.flushes.load(Ordering::Acquire) != 0 => continue,
                ToAudio::Flush => {
                    self.flushes.fetch_sub(1, Ordering::Relaxed);
                }
                _ => {}
            }
            return Some(to);
        }
        None
    }

    async fn write_to(mut self, mut stdin: impl tokio::io::AsyncWrite + Unpin) {
        // Once selected, finish the frame even if a Flush arrives mid-write.
        // A failed write ends this leg; its read says so.
        while let Some(to) = self.next().await {
            if pipe::write(&mut stdin, &pipe::encode_to(&to))
                .await
                .is_err()
            {
                return;
            }
        }
    }
}

/// Carries frames between the session's `end` and the audio command's
/// legs, opening it again as [`AudioLink::spawn`] says.
async fn carry(
    argv: Vec<String>,
    opening: Opening,
    waits: &[Duration],
    leg: Leg,
    mut end: AudioEnd,
) {
    let mut carried = false;
    let mut tries = 0;
    // Whether the mic is muted: a leg opened again is told before it
    // opens the mic, so muted audio never leaves the machine lending it.
    let mut muted = false;
    let mut cutting = None;
    // The leg running, or why it didn't start.
    let mut leg: Result<Leg, String> = Ok(leg);
    loop {
        let lost = match &mut leg {
            Err(why) => std::mem::take(why),
            Ok(leg) => loop {
                tokio::select! {
                    said = leg.said.recv() => match said {
                        Some(FromAudio::DeviceError("link", detail)) => break detail,
                        Some(from) => {
                            if let FromAudio::Captured(serial) = from && cutting == Some(serial) {
                                cutting = None;
                            }
                            let last = matches!(from, FromAudio::DeviceError(..) | FromAudio::Moved(_));
                            if matches!(from, FromAudio::Mic(_)) && tries > 0 {
                                note!("the audio command carries the mic again");
                                tries = 0;
                            }
                            carried |= matches!(from, FromAudio::Mic(_));
                            if end.to.send(from).await.is_err() || last {
                                return;
                            }
                        }
                        None => break "the audio command ended without a word".to_owned(),
                    },
                    to = end.from.recv() => match to {
                        Some(to) => {
                            if let ToAudio::Mute(on) = to {
                                muted = on;
                            }
                            if let ToAudio::Cut(serial) = to {
                                cutting = Some(serial);
                            }
                            leg.tell.send(to);
                        }
                        None => return,
                    }
                }
            },
        };
        note!("the audio command's leg ended: {lost}");
        let Some(wait) = waits.get(tries).filter(|_| carried) else {
            let detail = match tries {
                0 => lost,
                n => format!("{lost} (tried again {n} times)"),
            };
            let _ = end.to.send(FromAudio::DeviceError("link", detail)).await;
            return;
        };
        tries += 1;
        note!(
            "opening it again in {} ({tries} of {})",
            crate::log::took(*wait),
            waits.len()
        );
        let waited = tokio::time::sleep(*wait);
        tokio::pin!(waited);
        loop {
            tokio::select! {
                () = &mut waited => break,
                // Speech meanwhile has nowhere to play.
                to = end.from.recv() => match to {
                    Some(ToAudio::Mute(on)) => muted = on,
                    Some(ToAudio::Cut(serial)) => cutting = Some(serial),
                    Some(_) => {}
                    None => return,
                },
            }
        }
        leg = Leg::open(&argv, &opening).map_err(|(_, why)| format!("it didn't start: {why}"));
        if let Ok(leg) = &mut leg
            && muted
        {
            leg.tell.send(ToAudio::Mute(true));
        }
        if let Ok(leg) = &mut leg
            && let Some(serial) = cutting
        {
            leg.tell.send(ToAudio::Cut(serial));
        }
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

    #[tokio::test(start_paused = true)]
    async fn coalesced_cuts_ignore_old_markers_and_fail_closed_without_an_ack() {
        let (link, mut end) = AudioLink::pair(1);
        let mut capture = Capture::default();
        capture.cut(&link);
        capture.cut(&link);
        assert_eq!(end.from.recv().await, Some(ToAudio::Cut(1)));
        assert_eq!(end.from.recv().await, Some(ToAudio::Cut(2)));
        assert!(capture.ready(8).is_none());
        assert!(capture.captured(1).is_none());
        assert!(capture.waiting());
        assert_eq!(capture.captured(2), Some(8));
        assert!(!capture.waiting());
        capture.cut(&link);
        tokio::time::advance(HANDOFF).await;
        assert!(capture.expired());
        assert!(capture.waiting());
    }

    #[tokio::test]
    async fn the_audio_pipe_carries_every_word_both_ways() {
        let mut bytes = Vec::new();
        for to in [
            ToAudio::Speak(vec![1, -2, 3]),
            ToAudio::Flush,
            ToAudio::Mute(true),
            ToAudio::Cut(27),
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
        assert_eq!(pipe::read_to(&mut reader).await, Some(ToAudio::Cut(27)));
        assert_eq!(pipe::read_to(&mut reader).await, None);
        let mut bytes = Vec::new();
        for from in [
            FromAudio::Mic(vec![5; 4]),
            FromAudio::DeviceError("mic_denied", "no".into()),
            FromAudio::Moved(Some("lead".into())),
            FromAudio::Moved(None),
            FromAudio::Asking,
            FromAudio::Answered,
            FromAudio::Captured(27),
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
        assert_eq!(
            pipe::read_from(&mut reader).await,
            Some(FromAudio::Captured(27))
        );
    }

    /// A command whose runs, counted in `dir`, each write the frames of
    /// `runs` in turn, the run past the last writing nothing; a run
    /// marked `true` stays until its stdin closes.
    fn command(dir: &std::path::Path, runs: &[(Vec<FromAudio>, bool)]) -> Vec<String> {
        std::fs::create_dir_all(dir).unwrap();
        for (at, (said, stays)) in runs.iter().enumerate() {
            let bytes: Vec<u8> = said.iter().flat_map(pipe::encode_from).collect();
            std::fs::write(dir.join(format!("run{}", at + 1)), bytes).unwrap();
            if *stays {
                std::fs::write(dir.join(format!("stays{}", at + 1)), "").unwrap();
            }
        }
        let script = "n=$(($(cat count 2>/dev/null || echo 0) + 1)); echo $n > count; \
            [ -f run$n ] && cat run$n; [ -f stays$n ] && cat > /dev/null; exit 0";
        ["sh", "-c", &format!("cd {} && {script}", dir.display())]
            .map(str::to_owned)
            .to_vec()
    }

    fn dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("sonny-voice-leg-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    async fn next(link: &mut AudioLink) -> FromAudio {
        tokio::time::timeout(std::time::Duration::from_secs(5), link.from.recv())
            .await
            .expect("audio in time")
            .expect("the link still open")
    }

    const WAITS: [Duration; 2] = [Duration::from_millis(10), Duration::from_millis(10)];

    #[tokio::test]
    async fn a_leg_that_ends_after_carrying_the_mic_is_opened_again() {
        let dir = dir("again");
        let argv = command(
            &dir,
            &[
                (vec![FromAudio::Mic(vec![1, 2])], false),
                (
                    vec![FromAudio::DeviceError("link", "mac's link closed".into())],
                    false,
                ),
                (vec![FromAudio::Mic(vec![3, 4])], true),
            ],
        );
        let mut link = AudioLink::spawn_with(&argv, &Opening::default(), &WAITS).unwrap();
        assert_eq!(next(&mut link).await, FromAudio::Mic(vec![1, 2]));
        // Ended without a word, then a link error: opened again each time.
        assert_eq!(next(&mut link).await, FromAudio::Mic(vec![3, 4]));
        drop(link);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_leg_that_reads_nothing_still_carries_the_mic() {
        let dir = dir("full");
        command(
            &dir,
            &[
                (vec![FromAudio::Mic(vec![1])], false),
                (vec![FromAudio::Mic(vec![2])], false),
            ],
        );
        // Never reads what it is told, so its stdin fills.
        let script = "cat run1; sleep 0.3; cat run2; sleep 10";
        let argv = ["sh", "-c", &format!("cd {} && {script}", dir.display())].map(str::to_owned);
        let mut link = AudioLink::spawn_with(&argv, &Opening::default(), &WAITS).unwrap();
        assert_eq!(next(&mut link).await, FromAudio::Mic(vec![1]));
        for _ in 0..64 {
            link.to.send(ToAudio::Speak(vec![0; 16_000])).unwrap();
        }
        assert_eq!(next(&mut link).await, FromAudio::Mic(vec![2]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_leg_opened_again_receives_the_pending_capture_cut() {
        let dir = dir("capture");
        let mut argv = command(
            &dir,
            &[
                (vec![FromAudio::Mic(vec![1])], false),
                (vec![FromAudio::Mic(vec![2])], true),
            ],
        );
        argv[2] = argv[2].replace("cat > /dev/null", "cat > told$n");
        let mut link = AudioLink::spawn_with(&argv, &Opening::default(), &WAITS).unwrap();
        link.to.send(ToAudio::Cut(41)).unwrap();
        assert_eq!(next(&mut link).await, FromAudio::Mic(vec![1]));
        assert_eq!(next(&mut link).await, FromAudio::Mic(vec![2]));
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let bytes = std::fs::read(dir.join("told2")).unwrap_or_default();
                if pipe::read_to(&mut bytes.as_slice()).await == Some(ToAudio::Cut(41)) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the reopened leg never got the fence");
        drop(link);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_leg_opened_again_while_muted_is_told_so_first() {
        let dir = dir("muted");
        let mut argv = command(
            &dir,
            &[
                (vec![FromAudio::Mic(vec![1])], false),
                (vec![FromAudio::Mic(vec![2])], true),
            ],
        );
        // Each run keeps what it was told.
        argv[2] = argv[2].replace("cat > /dev/null", "cat > told$n");
        let mut link = AudioLink::spawn_with(&argv, &Opening::default(), &WAITS).unwrap();
        assert_eq!(next(&mut link).await, FromAudio::Mic(vec![1]));
        link.to.send(ToAudio::Mute(true)).unwrap();
        assert_eq!(next(&mut link).await, FromAudio::Mic(vec![2]));
        drop(link);
        let told = dir.join("told2");
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while std::fs::read(&told).map_or(true, |told| told.is_empty()) {
            assert!(
                std::time::Instant::now() < until,
                "the new leg was told nothing"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let told = std::fs::read(&told).unwrap();
        assert_eq!(
            pipe::read_to(&mut told.as_slice()).await,
            Some(ToAudio::Mute(true))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_leg_that_never_comes_back_fails_the_link_saying_how_often_it_was_tried() {
        let dir = dir("gone");
        let argv = command(&dir, &[(vec![FromAudio::Mic(vec![1])], false)]);
        let mut link = AudioLink::spawn_with(&argv, &Opening::default(), &WAITS).unwrap();
        assert_eq!(next(&mut link).await, FromAudio::Mic(vec![1]));
        assert_eq!(
            next(&mut link).await,
            FromAudio::DeviceError(
                "link",
                "the audio command ended without a word (tried again 2 times)".into()
            )
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_leg_that_fails_before_carrying_the_mic_fails_the_link_at_once() {
        let dir = dir("never");
        let said = FromAudio::DeviceError("link", "mac is not connected".into());
        let argv = command(&dir, &[(vec![said], false)]);
        let mut link = AudioLink::spawn_with(&argv, &Opening::default(), &WAITS).unwrap();
        assert_eq!(
            next(&mut link).await,
            FromAudio::DeviceError("link", "mac is not connected".into())
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("count")).unwrap().trim(),
            "1"
        );
        let _ = std::fs::remove_dir_all(&dir);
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
        pipe::write(&mut write, &pipe::encode_to(&ToAudio::Cut(12)))
            .await
            .unwrap();
        assert_eq!(devices.from.recv().await, Some(ToAudio::Cut(12)));
        for frame in [
            FromAudio::Mic(vec![8; 512]),
            FromAudio::Captured(12),
            FromAudio::Mic(vec![7; 512]),
        ] {
            devices.to.send(frame).await.unwrap();
        }
        assert_eq!(
            pipe::read_from(&mut read).await,
            Some(FromAudio::Mic(vec![8; 512]))
        );
        assert_eq!(
            pipe::read_from(&mut read).await,
            Some(FromAudio::Captured(12))
        );
        assert_eq!(
            pipe::read_from(&mut read).await,
            Some(FromAudio::Mic(vec![7; 512]))
        );
        devices.to.send(FromAudio::Moved(None)).await.unwrap();
        assert_eq!(
            pipe::read_from(&mut read).await,
            Some(FromAudio::Moved(None))
        );
    }

    #[tokio::test]
    async fn pipe_read_parses_large_pcm_and_rejects_invalid_lengths_without_shifting() {
        // 24,000 i16 samples = 48 KiB PCM frame (1 second of speech at 24 kHz).
        let speech: Vec<i16> = (0..24_000).map(|i| (i as i16).wrapping_mul(3)).collect();
        let mut wire = pipe::encode_to(&ToAudio::Speak(speech.clone()));
        wire.extend(pipe::encode_to(&ToAudio::Flush));
        let mut reader = wire.as_slice();
        assert_eq!(
            pipe::read_to(&mut reader).await,
            Some(ToAudio::Speak(speech))
        );
        assert_eq!(pipe::read_to(&mut reader).await, Some(ToAudio::Flush));
        assert_eq!(pipe::read_to(&mut reader).await, None);

        // Zero-length and oversized (> 1 MiB) frames return None cleanly.
        let zero = 0u32.to_be_bytes();
        assert_eq!(pipe::read_to(&mut zero.as_slice()).await, None);
        let huge = ((1u32 << 20) + 1).to_be_bytes();
        assert_eq!(pipe::read_from(&mut huge.as_slice()).await, None);
    }

    #[tokio::test]
    async fn flush_preempts_queued_speak_chunks_while_preserving_mute_and_post_flush_speech() {
        let (mut tell, mut writer) = remote_queue();
        tell.send(ToAudio::Speak(vec![1, 2]));
        tell.send(ToAudio::Mute(true));
        tell.send(ToAudio::Speak(vec![3, 4]));
        tell.send(ToAudio::Flush);
        tell.send(ToAudio::Speak(vec![5, 6]));
        drop(tell);
        assert_eq!(writer.next().await, Some(ToAudio::Mute(true)));
        assert_eq!(writer.next().await, Some(ToAudio::Flush));
        assert_eq!(writer.next().await, Some(ToAudio::Speak(vec![5, 6])));
        assert_eq!(writer.next().await, None);
    }

    #[tokio::test]
    async fn remote_speech_takes_one_command_per_chunk_without_looking_ahead() {
        let (mut tell, mut writer) = remote_queue();
        for sample in 0..1024 {
            tell.send(ToAudio::Speak(vec![sample]));
        }
        // The channel has no peek or scan. Each call must leave the entire
        // tail there, even as more speech keeps coming.
        for sample in 0..1024 {
            tell.send(ToAudio::Speak(vec![1024 + sample]));
            assert_eq!(writer.next().await, Some(ToAudio::Speak(vec![sample])));
            assert_eq!(writer.commands.len(), 1024);
        }
        drop(tell);
        for sample in 1024..2048 {
            assert_eq!(writer.next().await, Some(ToAudio::Speak(vec![sample])));
            assert_eq!(writer.commands.len(), 2047 - sample as usize);
        }
        assert_eq!(writer.next().await, None);
    }

    #[tokio::test]
    async fn remote_flushes_during_a_write_spare_only_the_started_frame_and_new_speech() {
        use tokio::io::AsyncReadExt;

        let (mut tell, writer) = remote_queue();
        let (mut reader, pipe) = tokio::io::duplex(1);
        tell.send(ToAudio::Speak(vec![1]));
        tell.send(ToAudio::Speak(vec![2]));
        let writing = tokio::spawn(writer.write_to(pipe));
        // One byte crossed. The first frame must finish, but its writer
        // cannot take another command until we read the rest.
        let mut bytes = vec![reader.read_u8().await.unwrap()];
        tell.send(ToAudio::Mute(true));
        tell.send(ToAudio::Flush);
        tell.send(ToAudio::Speak(vec![3]));
        tell.send(ToAudio::Mute(false));
        tell.send(ToAudio::Flush);
        tell.send(ToAudio::Speak(vec![4]));
        drop(tell);
        reader.read_to_end(&mut bytes).await.unwrap();
        writing.await.unwrap();
        let expected = [
            ToAudio::Speak(vec![1]),
            ToAudio::Mute(true),
            ToAudio::Flush,
            ToAudio::Mute(false),
            ToAudio::Flush,
            ToAudio::Speak(vec![4]),
        ];
        let wire: Vec<_> = expected.iter().flat_map(pipe::encode_to).collect();
        assert_eq!(bytes, wire);
    }

    /// Cost of reading 1,000 one-second (48 KiB) PCM frames from the audio pipe.
    /// `cargo test --release -p sonny-voice -- --ignored --nocapture pipe_read_cost`
    #[tokio::test]
    #[ignore]
    async fn pipe_read_cost() {
        let speech = vec![1234i16; 24_000];
        let one = pipe::encode_to(&ToAudio::Speak(speech));
        let mut wire = Vec::with_capacity(one.len() * 1000);
        for _ in 0..1000 {
            wire.extend_from_slice(&one);
        }
        let started = std::time::Instant::now();
        let mut reader = wire.as_slice();
        let mut count = 0usize;
        while let Some(ToAudio::Speak(samples)) = pipe::read_to(&mut reader).await {
            count += samples.len();
        }
        let spent = started.elapsed();
        println!(
            "pipe_read: {:.3} ms for 1,000 x 48 KiB frames ({:.1} us/frame, {} samples)",
            spent.as_secs_f64() * 1000.0,
            spent.as_secs_f64() * 1e6 / 1000.0,
            count
        );
    }
}
