//! Reading aloud: the words the window sends with `read`, spoken word for
//! word by Amazon Polly (polly.rs) and played through the speaker the
//! voice uses, here or on the machine lending it. Readings play in turn,
//! never one cutting another off: the next is asked of Polly as soon as the
//! speech for the last has all come, and its speech queues behind. The
//! window is told as each starts and ends playing, by when the speech sent
//! ahead reaches the speaker, as the meter counts it. Stopping drops the
//! speech not yet played and every reading still waiting.
//!
//! A session with a voice model holds a [`Reader`] beside it; one with
//! none runs only this ([`run`]), with the speaker and no mic.
use crate::audio::{AudioLink, FromAudio, SPEAK_RATE, ToAudio};
use crate::devices::Rate;
use crate::frames::{Ended, FromWindow, Reading, ToWindow};
use crate::levels::Meter;
use crate::log::{note, took};
use crate::polly::{self, Down};
use crate::session::Outcome;
use crate::sonic::Failure;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;

/// Silence after a reading's speech, so the resampler gives up its last.
const TAIL: usize = polly::RATE as usize * 30 / 1000;

pub struct Reader {
    endpoint: Arc<polly::Endpoint>,
    voice: String,
    window: mpsc::UnboundedSender<ToWindow>,
    speaker: mpsc::UnboundedSender<ToAudio>,
    /// Readings not yet asked of Polly, oldest first: number and words.
    waiting: VecDeque<(u64, String)>,
    /// The reading whose speech is coming.
    current: Option<Current>,
    /// Every reading the window has not been told the end of, oldest
    /// first.
    open: Vec<Open>,
    /// What the window is to be told, and when the speech reaches it: a
    /// failure's error goes with it.
    marks: VecDeque<Mark>,
    /// When the speech sent so far ends playing.
    playing_until: Instant,
    rate: Rate,
    readings: u64,
}

struct Mark {
    at: Instant,
    number: u64,
    state: Reading,
    failure: Option<Failure>,
}

struct Current {
    number: u64,
    /// The pieces no stream has taken yet.
    pieces: Vec<String>,
    stream: polly::Stream,
    asked: Instant,
    heard: bool,
}

/// A reading as the log tells it: never its words.
struct Open {
    number: u64,
    id: String,
    characters: usize,
    streams: u32,
    first_audio: Option<Duration>,
}

impl Reader {
    pub fn new(
        endpoint: Arc<polly::Endpoint>,
        voice: String,
        window: mpsc::UnboundedSender<ToWindow>,
        speaker: mpsc::UnboundedSender<ToAudio>,
    ) -> Reader {
        Reader {
            endpoint,
            voice,
            window,
            speaker,
            waiting: VecDeque::new(),
            current: None,
            open: Vec::new(),
            marks: VecDeque::new(),
            playing_until: Instant::now(),
            rate: Rate::new(polly::RATE, SPEAK_RATE),
            readings: 0,
        }
    }

    /// Whether a reading is waiting, coming or still playing.
    pub fn reading(&self) -> bool {
        !self.open.is_empty()
    }

    /// Whether speech is coming: [`Reader::down`] has something to wait on.
    pub fn coming(&self) -> bool {
        self.current.is_some()
    }

    /// `text` read after every reading before it.
    pub fn read(&mut self, id: String, text: String) {
        self.readings += 1;
        let number = self.readings;
        self.open.push(Open {
            number,
            id,
            characters: text.chars().count(),
            streams: 0,
            first_audio: None,
        });
        self.waiting.push_back((number, text));
        self.next();
    }

    /// The next waiting reading asked of Polly, unless one is coming.
    fn next(&mut self) {
        while self.current.is_none()
            && let Some((number, text)) = self.waiting.pop_front()
        {
            let pieces = polly::pieces(&text);
            if pieces.is_empty() {
                self.mark(number, Reading::Ended, None);
                continue;
            }
            self.rate.reset();
            self.open_mut(number).streams = 1;
            self.current = Some(Current {
                number,
                stream: self.endpoint.speak(&self.voice, pieces.clone()),
                pieces,
                asked: Instant::now(),
                heard: false,
            });
        }
    }

    fn open_mut(&mut self, number: u64) -> &mut Open {
        (self.open.iter_mut())
            .find(|open| open.number == number)
            .expect("a reading coming is open")
    }

    /// What the window is told once the speech sent so far has played: at
    /// once when none is playing.
    fn mark(&mut self, number: u64, state: Reading, failure: Option<Failure>) {
        self.marks.push_back(Mark {
            at: self.playing_until.max(Instant::now()),
            number,
            state,
            failure,
        });
        self.tick();
    }

    /// What comes next from the reading whose speech is coming: only while
    /// [`Reader::coming`].
    pub async fn down(&mut self) -> Down {
        let current = self.current.as_mut().expect("speech is coming");
        let closed = || Down::Failed(Failure::new("polly_failed", "the stream ended"));
        current.stream.down.recv().await.unwrap_or_else(closed)
    }

    /// Takes what came down: speech is played and counted on `meter`.
    pub fn take(&mut self, down: Down, meter: &mut Meter) {
        let Some(current) = self.current.as_mut() else {
            return;
        };
        let number = current.number;
        match down {
            Down::Audio(samples) => {
                if !std::mem::replace(&mut current.heard, true) {
                    let after = current.asked.elapsed();
                    self.open_mut(number).first_audio = Some(after);
                    self.mark(number, Reading::Started, None);
                }
                self.play(&samples, meter);
            }
            Down::Closed { sent } => {
                current.pieces.drain(..sent.min(current.pieces.len()));
                if !current.pieces.is_empty() {
                    // Past the time one stream may take: the rest on a new
                    // one.
                    current.stream = self.endpoint.speak(&self.voice, current.pieces.clone());
                    self.open_mut(number).streams += 1;
                    return;
                }
                self.play(&[0; TAIL], meter);
                self.current = None;
                self.mark(number, Reading::Ended, None);
                self.next();
            }
            Down::Failed(failure) => {
                self.current = None;
                self.mark(number, Reading::Failed, Some(failure));
                self.next();
            }
        }
    }

    fn play(&mut self, samples: &[i16], meter: &mut Meter) {
        let floats: Vec<f32> = samples.iter().map(|&s| s as f32 / 32768.0).collect();
        let samples: Vec<i16> = (self.rate.push(&floats).into_iter())
            .map(|s| (s * 32768.0).clamp(-32768.0, 32767.0) as i16)
            .collect();
        if samples.is_empty() {
            return;
        }
        let lasts = Duration::from_secs_f64(samples.len() as f64 / f64::from(SPEAK_RATE));
        self.playing_until = self.playing_until.max(Instant::now()) + lasts;
        meter.speak(&samples);
        let _ = self.speaker.send(ToAudio::Speak(samples));
    }

    /// Tells the window what has played by now.
    pub fn tick(&mut self) {
        let now = Instant::now();
        while let Some(mark) = self.marks.front()
            && mark.at <= now
        {
            let mark = self.marks.pop_front().expect("a mark is due");
            if let Some(failure) = mark.failure {
                let _ = (self.window).send(ToWindow::error(failure.code, failure.detail));
            }
            self.tell(mark.number, mark.state);
        }
    }

    fn tell(&mut self, number: u64, state: Reading) {
        let Some(at) = self.open.iter().position(|open| open.number == number) else {
            return;
        };
        let id = self.open[at].id.clone();
        if state != Reading::Started {
            let open = self.open.remove(at);
            note!(
                "reading {}: {} characters, {} streams, first audio {}, {state:?}",
                open.id,
                open.characters,
                open.streams,
                open.first_audio
                    .map_or("never".to_owned(), |after| format!("after {}", took(after))),
            );
        }
        let _ = self.window.send(ToWindow::Reading { id, state });
    }

    /// Every reading not yet ended stops, the speech not yet played dropped
    /// here or on the machine lending the speaker. Whether one did.
    pub fn stop(&mut self, meter: &mut Meter) -> bool {
        if self.open.is_empty() {
            return false;
        }
        self.current = None;
        self.waiting.clear();
        self.marks.clear();
        self.playing_until = Instant::now();
        let _ = self.speaker.send(ToAudio::Flush);
        meter.flush();
        while let Some(number) = self.open.first().map(|open| open.number) {
            self.tell(number, Reading::Stopped);
        }
        true
    }
}

/// Whether `reader` is reading: one waiting, coming or still playing.
pub fn reading(reader: &Option<Reader>) -> bool {
    reader.as_ref().is_some_and(Reader::reading)
}

/// Whether `reader` has speech coming, for [`down`].
pub fn coming(reader: &Option<Reader>) -> bool {
    reader.as_ref().is_some_and(Reader::coming)
}

/// What comes next from `reader`'s speech: only while [`coming`].
pub async fn down(reader: &mut Option<Reader>) -> Down {
    reader.as_mut().expect("speech is coming").down().await
}

/// A `read` in a session whose start had no `listen`: passed over.
pub fn unasked(window: &mpsc::UnboundedSender<ToWindow>) {
    note!("the window sent read with no listen in its start");
    let _ = window.send(ToWindow::error(
        "skipped",
        "a read from a window that set no listen",
    ));
}

/// A session that only reads aloud, with no voice model: the speaker
/// alone, until the window stops it.
pub async fn run(
    mut reader: Reader,
    mut audio: AudioLink,
    window: mpsc::UnboundedSender<ToWindow>,
    mut from_window: mpsc::UnboundedReceiver<FromWindow>,
) -> Outcome {
    let outcome = serve(&mut reader, &mut audio, &window, &mut from_window).await;
    let (reason, to) = match &outcome {
        Outcome::Stopped => (Ended::Stopped, None),
        Outcome::Moved(to) => (Ended::Moved, to.clone()),
        Outcome::Failed(_) => (Ended::Error, None),
    };
    let _ = window.send(ToWindow::Ended { reason, to });
    outcome
}

async fn serve(
    reader: &mut Reader,
    audio: &mut AudioLink,
    window: &mpsc::UnboundedSender<ToWindow>,
    from_window: &mut mpsc::UnboundedReceiver<FromWindow>,
) -> Outcome {
    let failed = |code: &str, detail: String| {
        let _ = window.send(ToWindow::error(code, detail));
        Outcome::Failed(code.to_owned())
    };
    let mut meter = Meter::default();
    // The meter's voice level was last told above silence.
    let mut loud = false;
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    loop {
        tokio::select! {
            Some(frame) = from_window.recv() => match frame {
                FromWindow::Stop => return Outcome::Stopped,
                FromWindow::InputError(detail) => return failed("invalid_frame", detail),
                FromWindow::Read { id, text } => reader.read(id, text),
                FromWindow::StopReading => {
                    reader.stop(&mut meter);
                }
                FromWindow::Start(_) => {
                    note!("the window sent start again");
                    let _ = window.send(ToWindow::error("skipped", "a second start from this window"));
                }
                // With no voice model, nothing else means anything.
                _ => {}
            },
            down = reader.down(), if reader.coming() => reader.take(down, &mut meter),
            heard = audio.from.recv() => match heard {
                Some(FromAudio::DeviceError(code, detail)) => return failed(code, detail),
                Some(FromAudio::Moved(to)) => return Outcome::Moved(to),
                Some(_) => {}
                None => return failed("device_lost", "the audio ended".to_owned()),
            },
            _ = tick.tick() => {
                reader.tick();
                if (reader.reading() || loud)
                    && let Some(levels) = meter.passed()
                {
                    loud = levels.voice > 0;
                    let _ = window.send(ToWindow::Levels { mic: 0, voice: levels.voice });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a minute of reading costs here: Polly's speech, 100 ms at a
    /// time, resampled to 24 kHz, metered and sent to the speaker. `cargo
    /// test --release -p sonny-voice -- --ignored --nocapture read_cost`
    #[tokio::test]
    #[ignore]
    async fn read_cost() {
        let aws = agent_client::aws::Aws::fixed(
            "us-east-1",
            "polly",
            agent_client::aws::Keys::new("a".into(), "b".into(), None),
        );
        let endpoint = polly::Endpoint::new("us-east-1", Arc::new(aws)).unwrap();
        let (window, _seen) = mpsc::unbounded_channel();
        let (speaker, mut played) = mpsc::unbounded_channel();
        let mut reader = Reader::new(Arc::new(endpoint), "Matthew".into(), window, speaker);
        let mut meter = Meter::default();
        let speech: Vec<i16> = (0..1_600).map(|n| (n % 200 * 100) as i16).collect();
        let started = std::time::Instant::now();
        for _ in 0..600 {
            reader.play(&speech, &mut meter);
        }
        let spent = started.elapsed().as_secs_f64();
        let mut samples = 0;
        while let Ok(ToAudio::Speak(chunk)) = played.try_recv() {
            samples += chunk.len();
        }
        println!(
            "read: {spent:.4} s of one core for 60 s of speech ({:.2}%), {samples} samples at 24 kHz",
            spent / 60.0 * 100.0
        );
    }
}
