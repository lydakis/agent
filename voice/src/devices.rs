//! The audio half on this machine: the default mic and speaker through
//! cpal (CoreAudio on macOS, ALSA on Linux), echo cancellation, noise
//! suppression and gain through Sonora (WebRTC's audio processing in pure
//! Rust), and resampling through Rubato, as Codex's voice host has them.
//! Echo cancellation runs here, beside the devices' clocks: it is given
//! what the speaker played, so the voice's own speech never reaches Sonic
//! as the person's and never cuts the voice off.
//!
//! The devices' callbacks only copy samples; one thread of its own does
//! the processing, so nothing here runs on the session's runtime.
use crate::audio::{AudioLink, FromAudio, MIC_FRAME, MIC_RATE, Opening, SPEAK_RATE, ToAudio};
use crate::lock;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler};
use sonora::config::{EchoCanceller, GainController2, NoiseSuppression};
use sonora::{AudioProcessing, Config, StreamConfig};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Sonora works in 10 ms frames.
const APM_FRAME: usize = MIC_RATE as usize / 100;

/// Defensive park timeout when completely idle; normal wakeups are immediate
/// via [`Wake::notify`].
const IDLE_PARK: Duration = Duration::from_millis(50);

/// Opens the mic and speaker `opening` names, else the system's own, and
/// starts the audio half, holding the machine's mic lock, which its `name`
/// (the agent the window shows) is left with for a helper it takes the mic
/// from. Fails with a code the window knows.
pub fn open(opening: &Opening) -> Result<AudioLink, (&'static str, String)> {
    let (link, end) = AudioLink::pair(256);
    let moved = lock::moved().map_err(|e| ("device_lost", e.to_string()))?;
    let path = std::env::var_os("HOME")
        .map(|home| std::path::PathBuf::from(home).join(".agent/sonny/voice.lock"))
        .ok_or(("device_lost", "HOME is not set".to_owned()))?;
    let held = lock::take(&path, opening.name.as_deref()).map_err(|why| ("device_lost", why))?;
    let opening = opening.clone();
    let to_session = end.to.clone();
    tokio::spawn(async move {
        moved.await;
        let _ = to_session.send(FromAudio::Moved(lock::taker(&path))).await;
    });
    let inbox = Arc::new(CommandInbox::new());
    let (wake_tx, wake_rx) = std::sync::mpsc::channel::<Arc<Wake>>();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let thread_inbox = Arc::clone(&inbox);
    let thread_to = end.to;
    std::thread::Builder::new()
        .name("sonny-voice-audio".into())
        .spawn(move || {
            let _held = held;
            let wake = Arc::new(Wake::current());
            let _ = wake_tx.send(Arc::clone(&wake));
            run(thread_to, thread_inbox, wake, ready_tx, &opening)
        })
        .map_err(|e| ("device_lost", e.to_string()))?;
    let wake = wake_rx
        .recv()
        .map_err(|_| ("device_lost", "the audio thread ended".to_owned()))?;
    let mut from_session = end.from;
    tokio::spawn(async move {
        while let Some(cmd) = from_session.recv().await {
            inbox.push(cmd);
            while let Ok(more) = from_session.try_recv() {
                inbox.push(more);
            }
            wake.notify();
        }
        inbox.close();
        wake.notify();
    });
    match ready_rx.recv() {
        Ok(Ok(())) => Ok(link),
        Ok(Err(failed)) => Err(failed),
        Err(_) => Err(("device_lost", "the audio thread ended".to_owned())),
    }
}

type Failed = (&'static str, String);

fn failed(code: &'static str) -> impl Fn(cpal::Error) -> Failed {
    move |e| {
        let code = match e.kind() {
            cpal::ErrorKind::PermissionDenied => "mic_denied",
            _ => code,
        };
        (code, e.to_string())
    }
}

/// Event-driven wakeup for the processing thread, callable from audio
/// callbacks and Tokio tasks without waiting on a fixed sleep interval.
struct Wake {
    thread: std::thread::Thread,
    notified: AtomicBool,
}

impl Wake {
    fn current() -> Self {
        Wake {
            thread: std::thread::current(),
            notified: AtomicBool::new(false),
        }
    }

    fn notify(&self) {
        if !self.notified.swap(true, Ordering::SeqCst) {
            self.thread.unpark();
        }
    }

    fn clear(&self) {
        self.notified.store(false, Ordering::SeqCst);
    }

    fn park_if_idle(&self, timeout: Duration) {
        if !self.notified.load(Ordering::SeqCst) {
            std::thread::park_timeout(timeout);
        }
    }
}

/// Session-to-audio command inbox. `Flush` immediately drops queued `Speak`
/// chunks ahead of it and raises `flush_pending` so an in-progress batch stops
/// resampling stale speech.
struct CommandInbox {
    flush_pending: AtomicBool,
    inner: Mutex<PendingCommands>,
}

#[derive(Default)]
struct PendingCommands {
    flushed: bool,
    speaks: VecDeque<Vec<i16>>,
    muted: Option<bool>,
    cut: Option<u64>,
    closed: bool,
}

impl CommandInbox {
    fn new() -> Self {
        CommandInbox {
            flush_pending: AtomicBool::new(false),
            inner: Mutex::new(PendingCommands::default()),
        }
    }

    fn push(&self, cmd: ToAudio) {
        if matches!(cmd, ToAudio::Flush) {
            self.flush_pending.store(true, Ordering::Release);
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match cmd {
            ToAudio::Speak(samples) => guard.speaks.push_back(samples),
            ToAudio::Flush => {
                guard.speaks.clear();
                guard.flushed = true;
            }
            ToAudio::Mute(on) => guard.muted = Some(on),
            ToAudio::Cut(serial) => guard.cut = Some(serial),
        }
    }

    fn close(&self) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).closed = true;
    }

    fn has_pending_flush(&self) -> bool {
        self.flush_pending.load(Ordering::Acquire)
    }

    fn drain(&self, speaks: &mut VecDeque<Vec<i16>>) -> (bool, Option<bool>, Option<u64>, bool) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let flushed = std::mem::take(&mut guard.flushed);
        if flushed {
            self.flush_pending.store(false, Ordering::Release);
        }
        let muted = guard.muted.take();
        let closed = guard.closed;
        speaks.append(&mut guard.speaks);
        (flushed, muted, guard.cut.take(), closed)
    }
}

/// What the device callbacks share with the processing thread.
struct Shared {
    /// Captured mic samples, mono, at the mic's rate.
    captured: VecDeque<f32>,
    /// A device callback may already be waiting on this lock when the
    /// audio thread marks capture. Its samples predate the marker too.
    captured_after: Option<Instant>,
    /// Speech to play, mono, at the speaker's rate.
    playing: VecDeque<f32>,
    /// What the speaker played, mono, at its rate: the echo to cancel.
    played: VecDeque<f32>,
    /// When the speaker last took samples, or the streams opened.
    pulled: Instant,
}

impl Shared {
    fn new() -> Shared {
        Shared {
            captured: VecDeque::new(),
            captured_after: None,
            playing: VecDeque::new(),
            played: VecDeque::new(),
            pulled: Instant::now(),
        }
    }
}

/// The most the mic's and the echo's queues hold before the oldest is
/// dropped: two seconds at 48 kHz, so a stalled thread never grows memory.
/// Speech to play has no such cap: Sonic sends it faster than it plays.
const QUEUE_MOST: usize = 96_000;

/// How long the speaker may go without taking a sample before speech sent
/// to it is dropped instead of queued: Codex's voice host waits as long
/// for its speaker to make room before dropping a chunk. Speech only ahead
/// of a speaker that plays is all kept, however far ahead. The speaker's
/// callback stamps each time it takes samples, so a slow pass here is never
/// taken for a stuck speaker.
const SPEAKER_STUCK: Duration = Duration::from_millis(100);

/// Whether macOS has yet to ask the person whether this program may use
/// the mic: opening it then waits, however long, on their answer to the
/// prompt it puts up.
#[cfg(target_os = "macos")]
fn unasked() -> bool {
    use objc2_av_foundation::{AVAuthorizationStatus, AVCaptureDevice, AVMediaTypeAudio};
    // SAFETY: a constant AVFoundation exports, read once it is loaded.
    let Some(audio) = (unsafe { AVMediaTypeAudio }) else {
        return false;
    };
    // SAFETY: AVMediaTypeAudio is a media type this call takes.
    let status = unsafe { AVCaptureDevice::authorizationStatusForMediaType(audio) };
    status == AVAuthorizationStatus::NotDetermined
}

/// Elsewhere nothing asks the person.
#[cfg(not(target_os = "macos"))]
fn unasked() -> bool {
    false
}

/// The mic (`input`) or speaker named, else the system's own. A name not
/// there fails, saying the names that are.
fn device(host: &cpal::Host, input: bool, named: Option<&str>) -> Result<cpal::Device, Failed> {
    let (what, none) = match input {
        true => ("microphone", "no_mic"),
        false => ("speaker", "no_speaker"),
    };
    let Some(named) = named else {
        let device = match input {
            true => host.default_input_device(),
            false => host.default_output_device(),
        };
        return device.ok_or((none, format!("this machine has no {what}")));
    };
    let found: Vec<cpal::Device> = match input {
        true => host.input_devices().map(Iterator::collect),
        false => host.output_devices().map(Iterator::collect),
    }
    .map_err(failed(none))?;
    let names: Vec<String> = (found.iter())
        .map(|device| {
            (device.description()).map_or_else(|_| String::new(), |d| d.name().to_owned())
        })
        .collect();
    match names.iter().position(|name| name == named) {
        Some(at) => Ok(found.into_iter().nth(at).expect("a device of those found")),
        None => Err(("no_device", missing(what, named, &names))),
    }
}

/// Why a `what` named `named` can't be opened, with the names of those
/// found, as the window says it after `voice stopped:`.
fn missing(what: &str, named: &str, found: &[String]) -> String {
    let found: Vec<String> = (found.iter())
        .filter(|name| !name.is_empty())
        .map(|name| format!("\"{name}\""))
        .collect();
    match found.is_empty() {
        true => format!("no {what} named \"{named}\" here, and no other either"),
        false => format!(
            "no {what} named \"{named}\" here; found {}",
            found.join(", ")
        ),
    }
}

fn run(
    to_session: tokio::sync::mpsc::Sender<FromAudio>,
    inbox: Arc<CommandInbox>,
    wake: Arc<Wake>,
    ready: std::sync::mpsc::Sender<Result<(), Failed>>,
    opening: &Opening,
) {
    // While the person is asked, the session runs on and the window says
    // the voice waits for them; what opening comes to follows as a frame.
    let asking = unasked();
    if asking {
        let _ = to_session.try_send(FromAudio::Asking);
        let _ = ready.send(Ok(()));
    }
    let host = cpal::default_host();
    let shared = Arc::new(Mutex::new(Shared::new()));
    let lost = to_session.clone();
    let on_error = move |e: cpal::Error| {
        let code = match e.kind() {
            cpal::ErrorKind::PermissionDenied => "mic_denied",
            _ => "device_lost",
        };
        let _ = lost.try_send(FromAudio::DeviceError(code, e.to_string()));
    };
    let streams = (|| -> Result<_, Failed> {
        let mic = device(&host, true, opening.microphone.as_deref())?;
        let speaker = device(&host, false, opening.speaker.as_deref())?;
        let mic_config = mic.default_input_config().map_err(failed("no_mic"))?;
        let speaker_config = speaker
            .default_output_config()
            .map_err(failed("no_speaker"))?;
        let input = input_stream(
            &mic,
            &mic_config,
            Arc::clone(&shared),
            Arc::clone(&wake),
            on_error.clone(),
        )?;
        let output = output_stream(
            &speaker,
            &speaker_config,
            Arc::clone(&shared),
            Arc::clone(&wake),
            on_error,
        )?;
        input.play().map_err(failed("no_mic"))?;
        output.play().map_err(failed("no_speaker"))?;
        Ok((
            input,
            output,
            mic_config.sample_rate(),
            speaker_config.sample_rate(),
        ))
    })();
    let (_input, _output, mic_rate, speaker_rate) = match streams {
        Ok(streams) => streams,
        Err((code, detail)) if asking => {
            let _ = to_session.try_send(FromAudio::Answered);
            let _ = to_session.try_send(FromAudio::DeviceError(code, detail));
            return;
        }
        Err(failed) => {
            let _ = ready.send(Err(failed));
            return;
        }
    };
    if asking {
        let _ = to_session.try_send(FromAudio::Answered);
    } else {
        let _ = ready.send(Ok(()));
    }
    // Opening can wait on the person's answer to the mic prompt.
    shared.lock().unwrap_or_else(|e| e.into_inner()).pulled = Instant::now();
    process_loop(to_session, inbox, wake, shared, mic_rate, speaker_rate);
}

fn process_loop(
    to_session: tokio::sync::mpsc::Sender<FromAudio>,
    inbox: Arc<CommandInbox>,
    wake: Arc<Wake>,
    shared: Arc<Mutex<Shared>>,
    mic_rate: u32,
    speaker_rate: u32,
) {
    let mut processor = Processor::new(mic_rate, speaker_rate);
    let mut local_speaks: VecDeque<Vec<i16>> = VecDeque::new();
    let mut captured = Vec::new();
    let mut played = Vec::new();
    let mut cutting = None;
    // Bound each pass to ~40 ms of samples so a startup burst or fast virtual
    // device (e.g. ALSA null) never stalls the first mic frame or Flush behind
    // seconds of queued audio.
    let mic_batch = (mic_rate as usize / 25).max(APM_FRAME);
    let speaker_batch = (speaker_rate as usize / 25).max(APM_FRAME);
    loop {
        wake.clear();
        let mut did_work = false;
        let (flushed, muted, cut, closed) = inbox.drain(&mut local_speaks);
        if let Some(serial) = cut {
            cutting = Some(serial);
            processor.reset_capture();
        }
        if flushed {
            did_work = true;
            shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .playing
                .clear();
            processor.flush();
        }
        if let Some(on) = muted {
            did_work = true;
            processor.muted = on;
        }
        if !local_speaks.is_empty() {
            did_work = true;
            while let Some(samples) = local_speaks.pop_front() {
                if inbox.has_pending_flush() {
                    local_speaks.clear();
                    break;
                }
                let out = processor.speak(&samples);
                let mut shared = shared.lock().unwrap_or_else(|e| e.into_inner());
                let since_pulled = shared.pulled.elapsed();
                queue_speech(&mut shared.playing, out, since_pulled);
            }
        }
        {
            let mut shared = shared.lock().unwrap_or_else(|e| e.into_inner());
            if cutting.is_some() {
                shared.captured.clear();
                shared.captured_after = Some(Instant::now());
                acknowledge(&mut cutting, &to_session);
            }
            let cap_n = shared.captured.len().min(mic_batch);
            captured.extend(shared.captured.drain(..cap_n));
            let play_n = shared.played.len().min(speaker_batch);
            played.extend(shared.played.drain(..play_n));
        }
        if !played.is_empty() {
            did_work = true;
            processor.played(&played);
            played.clear();
        }
        if !captured.is_empty() {
            did_work = true;
            for frame in processor.captured(&captured) {
                // A session that falls behind loses mic frames, never blocks
                // the devices.
                let _ = to_session.try_send(FromAudio::Mic(frame));
            }
            captured.clear();
        }
        if closed {
            return;
        }
        if !did_work {
            wake.park_if_idle(IDLE_PARK);
        }
    }
}

/// A full mic channel never blocks a device. Keep just the latest cut,
/// retrying before any more mic may enter that channel.
fn acknowledge(cut: &mut Option<u64>, tx: &tokio::sync::mpsc::Sender<FromAudio>) -> bool {
    if let Some(serial) = *cut
        && tx.try_send(FromAudio::Captured(serial)).is_err()
    {
        return false;
    }
    *cut = None;
    true
}

/// Synthetic local audio device driving the real [`process_loop`] thread
/// without touching OS audio hardware, for end-to-end latency measurements.
#[cfg(test)]
pub(crate) struct SyntheticDevices {
    shared: Arc<Mutex<Shared>>,
    wake: Arc<Wake>,
    relay: tokio::task::JoinHandle<()>,
    thread: Option<std::thread::JoinHandle<()>>,
    inbox: Arc<CommandInbox>,
}

#[cfg(test)]
impl SyntheticDevices {
    pub(crate) fn open(mic_rate: u32, speaker_rate: u32) -> (AudioLink, Self) {
        let (link, end) = AudioLink::pair(256);
        let shared = Arc::new(Mutex::new(Shared::new()));
        let inbox = Arc::new(CommandInbox::new());
        let (wake_tx, wake_rx) = std::sync::mpsc::channel::<Arc<Wake>>();
        let thread_shared = Arc::clone(&shared);
        let thread_inbox = Arc::clone(&inbox);
        let thread_to = end.to;
        let thread = std::thread::Builder::new()
            .name("sonny-voice-synth-audio".into())
            .spawn(move || {
                let wake = Arc::new(Wake::current());
                let _ = wake_tx.send(Arc::clone(&wake));
                process_loop(
                    thread_to,
                    thread_inbox,
                    wake,
                    thread_shared,
                    mic_rate,
                    speaker_rate,
                );
            })
            .expect("spawn synthetic audio thread");
        let wake = wake_rx.recv().expect("wake handle");
        let relay_inbox = Arc::clone(&inbox);
        let relay_wake = Arc::clone(&wake);
        let mut from_session = end.from;
        let relay = tokio::spawn(async move {
            while let Some(cmd) = from_session.recv().await {
                relay_inbox.push(cmd);
                while let Ok(more) = from_session.try_recv() {
                    relay_inbox.push(more);
                }
                relay_wake.notify();
            }
            relay_inbox.close();
            relay_wake.notify();
        });
        (
            link,
            SyntheticDevices {
                shared,
                wake,
                relay,
                thread: Some(thread),
                inbox,
            },
        )
    }

    pub(crate) fn push_mic(&self, samples: &[f32]) {
        {
            let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            shared.captured.extend(samples.iter().copied());
            trim(&mut shared.captured);
        }
        self.wake.notify();
    }

    pub(crate) fn stamp_pulled(&self) {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).pulled = Instant::now();
    }

    pub(crate) fn playing_len(&self) -> usize {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .playing
            .len()
    }

    pub(crate) fn clear_playing(&self) {
        let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        shared.playing.clear();
        shared.pulled = Instant::now();
    }
}

#[cfg(test)]
impl Drop for SyntheticDevices {
    fn drop(&mut self) {
        self.relay.abort();
        self.inbox.close();
        self.wake.notify();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Queues speech behind what is still to play, all of it, unless the
/// speaker has taken nothing for longer than SPEAKER_STUCK.
fn queue_speech(playing: &mut VecDeque<f32>, speech: Vec<f32>, since_pulled: Duration) {
    if since_pulled <= SPEAKER_STUCK {
        playing.extend(speech);
    }
}

fn trim(queue: &mut VecDeque<f32>) {
    let over = queue.len().saturating_sub(QUEUE_MOST);
    queue.drain(..over);
}

fn input_stream(
    device: &cpal::Device,
    config: &cpal::SupportedStreamConfig,
    shared: Arc<Mutex<Shared>>,
    wake: Arc<Wake>,
    on_error: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<cpal::Stream, Failed> {
    let channels = config.channels() as usize;
    let push = move |mono: &mut dyn Iterator<Item = f32>| {
        let arrived = Instant::now();
        let mut pushed = false;
        {
            let mut shared = shared.lock().unwrap_or_else(|e| e.into_inner());
            if shared.captured_after.is_some_and(|cut| arrived <= cut) {
                return;
            }
            for sample in mono {
                shared.captured.push_back(sample);
                pushed = true;
            }
            trim(&mut shared.captured);
        }
        if pushed {
            wake.notify();
        }
    };
    macro_rules! build {
        ($t:ty, $to_f32:expr) => {{
            let push = push;
            device.build_input_stream::<$t, _, _>(
                config.config(),
                move |data: &[$t], _| {
                    let mut mono = data.chunks(channels).map(|frame| {
                        frame.iter().map(|s| $to_f32(*s)).sum::<f32>() / channels as f32
                    });
                    push(&mut mono)
                },
                on_error,
                None,
            )
        }};
    }
    let stream = match config.sample_format() {
        cpal::SampleFormat::F32 => build!(f32, |s: f32| s),
        cpal::SampleFormat::I16 => build!(i16, |s: i16| s as f32 / 32768.0),
        cpal::SampleFormat::I32 => build!(i32, |s: i32| s as f32 / 2_147_483_648.0),
        cpal::SampleFormat::U16 => build!(u16, |s: u16| (s as f32 - 32768.0) / 32768.0),
        other => {
            return Err((
                "no_mic",
                format!("the mic's sample format {other} is not one we read"),
            ));
        }
    };
    stream.map_err(failed("no_mic"))
}

fn output_stream(
    device: &cpal::Device,
    config: &cpal::SupportedStreamConfig,
    shared: Arc<Mutex<Shared>>,
    wake: Arc<Wake>,
    on_error: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<cpal::Stream, Failed> {
    let channels = config.channels() as usize;
    macro_rules! build {
        ($t:ty, $from_f32:expr) => {{
            let shared = Arc::clone(&shared);
            let wake = Arc::clone(&wake);
            device.build_output_stream::<$t, _, _>(
                config.config(),
                move |data: &mut [$t], _| {
                    {
                        let mut shared = shared.lock().unwrap_or_else(|e| e.into_inner());
                        shared.pulled = Instant::now();
                        for frame in data.chunks_mut(channels) {
                            let sample = shared.playing.pop_front().unwrap_or(0.0);
                            shared.played.push_back(sample);
                            for out in frame {
                                *out = $from_f32(sample);
                            }
                        }
                        trim(&mut shared.played);
                    }
                    wake.notify();
                },
                on_error,
                None,
            )
        }};
    }
    let stream = match config.sample_format() {
        cpal::SampleFormat::F32 => build!(f32, |s: f32| s),
        cpal::SampleFormat::I16 => build!(i16, |s: f32| (s.clamp(-1.0, 1.0) * 32767.0) as i16),
        cpal::SampleFormat::I32 => build!(i32, |s: f32| (s.clamp(-1.0, 1.0) as f64
            * 2_147_483_647.0) as i32),
        cpal::SampleFormat::U16 => build!(u16, |s: f32| (s.clamp(-1.0, 1.0) * 32767.0 + 32768.0)
            as u16),
        other => {
            return Err((
                "no_speaker",
                format!("the speaker's sample format {other} is not one we write"),
            ));
        }
    };
    stream.map_err(failed("no_speaker"))
}

/// Resamples a stream that comes in pieces, mono.
pub struct Rate {
    resampler: Option<Fft<f32>>,
    held: Vec<f32>,
    out: Vec<f32>,
}

impl Rate {
    pub fn new(from: u32, to: u32) -> Rate {
        let resampler = (from != to).then(|| {
            Fft::<f32>::new(
                from as usize,
                to as usize,
                from as usize / 100,
                1,
                FixedSync::Input,
            )
        });
        let resampler = resampler.and_then(Result::ok);
        let out = vec![0.0; resampler.as_ref().map_or(0, |r| r.output_frames_max())];
        Rate {
            resampler,
            held: Vec::new(),
            out,
        }
    }

    pub fn push_into(&mut self, samples: &[f32], dst: &mut Vec<f32>) {
        let Some(resampler) = &mut self.resampler else {
            dst.extend_from_slice(samples);
            return;
        };
        self.held.extend_from_slice(samples);
        let mut consumed = 0usize;
        loop {
            let need = resampler.input_frames_next();
            if self.held.len() - consumed < need {
                break;
            }
            let Ok(input) = InterleavedSlice::new(&self.held[consumed..consumed + need], 1, need)
            else {
                break;
            };
            let capacity = self.out.len();
            let Ok(mut output) = InterleavedSlice::new_mut(&mut self.out, 1, capacity) else {
                break;
            };
            match resampler.process_into_buffer(&input, &mut output, None) {
                Ok((_, written)) => dst.extend_from_slice(&self.out[..written]),
                Err(_) => break,
            }
            consumed += need;
        }
        if consumed > 0 {
            self.held.drain(..consumed);
        }
    }

    pub fn push(&mut self, samples: &[f32]) -> Vec<f32> {
        let mut out = Vec::new();
        self.push_into(samples, &mut out);
        out
    }

    pub fn reset(&mut self) {
        self.held.clear();
        if let Some(resampler) = &mut self.resampler {
            resampler.reset();
        }
    }
}

/// The audio processing between the devices and the session.
pub struct Processor {
    apm: AudioProcessing,
    mic_in: Rate,
    echo_in: Rate,
    speak_out: Rate,
    /// 16 kHz mic and echo waiting for a whole 10 ms frame.
    mic: Vec<f32>,
    echo: VecDeque<f32>,
    /// Processed mic waiting for a whole 32 ms frame.
    frame: Vec<i16>,
    pub muted: bool,
}

impl Processor {
    fn processing() -> AudioProcessing {
        let config = Config {
            echo_canceller: Some(EchoCanceller::default()),
            noise_suppression: Some(NoiseSuppression::default()),
            gain_controller2: Some(GainController2::default()),
            ..Default::default()
        };
        AudioProcessing::builder()
            .config(config)
            .capture_config(StreamConfig::new(MIC_RATE, 1))
            .render_config(StreamConfig::new(MIC_RATE, 1))
            .build()
    }

    fn reset_capture(&mut self) {
        self.mic.clear();
        self.frame.clear();
        self.mic_in.reset();
        self.apm = Self::processing();
    }

    pub fn new(mic_rate: u32, speaker_rate: u32) -> Processor {
        Processor {
            apm: Self::processing(),
            mic_in: Rate::new(mic_rate, MIC_RATE),
            echo_in: Rate::new(speaker_rate, MIC_RATE),
            speak_out: Rate::new(SPEAK_RATE, speaker_rate),
            mic: Vec::new(),
            echo: VecDeque::new(),
            frame: Vec::with_capacity(MIC_FRAME),
            muted: false,
        }
    }

    /// Speech from Sonic, at the speaker's rate.
    pub fn speak(&mut self, samples: &[i16]) -> Vec<f32> {
        let samples: Vec<f32> = samples.iter().map(|s| *s as f32 / 32768.0).collect();
        self.speak_out.push(&samples)
    }

    pub fn flush(&mut self) {
        self.speak_out.reset();
    }

    /// What the speaker played, at its rate.
    pub fn played(&mut self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        let echo = self.echo_in.push(samples);
        self.echo.extend(echo);
    }

    /// What the mic heard, at its rate: whole echo-cancelled mic frames.
    pub fn captured(&mut self, samples: &[f32]) -> Vec<Vec<i16>> {
        let mut frames = Vec::new();
        if samples.is_empty() {
            return frames;
        }
        let resampled = self.mic_in.push(samples);
        self.mic.extend(resampled);
        let mut out = [0.0f32; APM_FRAME];
        let mut render = [0.0f32; APM_FRAME];
        let mut render_out = [0.0f32; APM_FRAME];
        while self.mic.len() >= APM_FRAME {
            // The echo the speaker played meanwhile goes first, so the
            // canceller knows it before it hears it.
            while self.echo.len() >= APM_FRAME {
                for sample in render.iter_mut() {
                    *sample = self.echo.pop_front().unwrap_or(0.0);
                }
                let _ = self
                    .apm
                    .process_render_f32(&[&render], &mut [&mut render_out]);
            }
            let input: Vec<f32> = self.mic.drain(..APM_FRAME).collect();
            if self
                .apm
                .process_capture_f32(&[&input], &mut [&mut out])
                .is_err()
            {
                out.copy_from_slice(&input);
            }
            for sample in out {
                let sample = match self.muted {
                    // Muted: the room never leaves this machine.
                    true => 0,
                    false => (sample.clamp(-1.0, 1.0) * 32767.0) as i16,
                };
                self.frame.push(sample);
                if self.frame.len() == MIC_FRAME {
                    frames.push(std::mem::replace(
                        &mut self.frame,
                        Vec::with_capacity(MIC_FRAME),
                    ));
                }
            }
        }
        frames
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_named_that_isn_t_there_says_the_names_that_are() {
        let found = [
            "MacBook Pro Microphone".to_owned(),
            String::new(),
            "AirPods".to_owned(),
        ];
        assert_eq!(
            missing("microphone", "USB Mic", &found),
            "no microphone named \"USB Mic\" here; found \"MacBook Pro Microphone\", \"AirPods\""
        );
        assert_eq!(
            missing("speaker", "Desk", &[]),
            "no speaker named \"Desk\" here, and no other either"
        );
    }

    fn tone(rate: u32, hz: f32, secs: f32, gain: f32) -> Vec<f32> {
        (0..(rate as f32 * secs) as usize)
            .map(|n| gain * (2.0 * std::f32::consts::PI * hz * n as f32 / rate as f32).sin())
            .collect()
    }

    fn energy(frames: &[Vec<i16>]) -> f64 {
        let samples: Vec<f64> = frames.iter().flatten().map(|s| *s as f64).collect();
        samples.iter().map(|s| s * s).sum::<f64>() / samples.len().max(1) as f64
    }

    #[test]
    fn speech_sent_faster_than_it_plays_is_all_kept_unless_the_speaker_is_stuck() {
        // Sonic sends a reply faster than it plays: ten seconds at once,
        // then more, all queued from the first sample.
        let mut playing = VecDeque::new();
        let reply = tone(48_000, 440.0, 10.0, 0.5);
        queue_speech(&mut playing, reply.clone(), Duration::from_millis(10));
        queue_speech(&mut playing, vec![0.25; 4_800], Duration::ZERO);
        assert_eq!(playing.len(), 480_000 + 4_800);
        assert_eq!(playing.front(), reply.first());
        // A speaker that has taken nothing past SPEAKER_STUCK gets no more.
        queue_speech(
            &mut playing,
            vec![0.25; 4_800],
            SPEAKER_STUCK + Duration::from_millis(1),
        );
        assert_eq!(playing.len(), 480_000 + 4_800);
    }

    #[test]
    fn resampling_keeps_the_length_of_a_stream_whatever_its_pieces() {
        let mut rate = Rate::new(48_000, 16_000);
        let input = tone(48_000, 440.0, 1.0, 0.5);
        let mut out = Vec::new();
        for piece in input.chunks(333) {
            out.extend(rate.push(piece));
        }
        // All but the last partial chunk: within 10 ms of a third.
        assert!((16_000 - out.len() as i64).abs() <= 160, "{}", out.len());
        let mut same = Rate::new(16_000, 16_000);
        assert_eq!(same.push(&[0.25, 0.5]), vec![0.25, 0.5]);
    }

    #[test]
    fn mic_frames_are_32_ms_at_16_khz() {
        let mut processor = Processor::new(48_000, 48_000);
        let frames = processor.captured(&tone(48_000, 300.0, 1.0, 0.3));
        assert!(frames.len() >= 29, "{}", frames.len());
        assert!(frames.iter().all(|frame| frame.len() == MIC_FRAME));
    }

    #[test]
    fn muted_the_mic_sends_only_silence() {
        let mut processor = Processor::new(16_000, 16_000);
        processor.muted = true;
        let frames = processor.captured(&tone(16_000, 300.0, 0.5, 0.5));
        assert!(!frames.is_empty());
        assert!(frames.iter().flatten().all(|s| *s == 0));
    }

    #[test]
    fn the_voice_s_own_speech_heard_back_by_the_mic_is_cancelled() {
        // Speech plays at 48 kHz and reaches the mic a little quieter. With
        // what was played given as the echo, the mic sends far less of it
        // than without.
        let speech = tone(48_000, 500.0, 4.0, 0.4);
        let echo: Vec<f32> = speech.iter().map(|s| s * 0.6).collect();
        let run = |cancel: bool| {
            let mut processor = Processor::new(48_000, 48_000);
            let mut frames = Vec::new();
            for (played, heard) in speech.chunks(480).zip(echo.chunks(480)) {
                if cancel {
                    processor.played(played);
                }
                frames.extend(processor.captured(heard));
            }
            // The canceller converges over the first seconds: the last one.
            energy(&frames[frames.len() - 31..])
        };
        let (with, without) = (run(true), run(false));
        assert!(
            with * 10.0 < without,
            "echo energy {with} with the reference, {without} without"
        );
    }

    #[test]
    fn speech_is_resampled_to_the_speaker_s_rate() {
        let mut processor = Processor::new(48_000, 48_000);
        let speech = vec![1000i16; 24_000];
        let out = processor.speak(&speech);
        assert!((48_000 - out.len() as i64).abs() <= 480, "{}", out.len());
    }

    #[test]
    fn a_full_mic_fifo_cannot_lose_a_coalesced_capture_boundary() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(FromAudio::Mic(vec![1400; MIC_FRAME])).unwrap();
        let mut cut = Some(8);
        assert!(!acknowledge(&mut cut, &tx));
        assert_eq!(rx.try_recv(), Ok(FromAudio::Mic(vec![1400; MIC_FRAME])));
        assert!(acknowledge(&mut cut, &tx));
        assert_eq!(rx.try_recv(), Ok(FromAudio::Captured(8)));
        assert_eq!(cut, None);
    }

    #[tokio::test]
    async fn a_device_cut_discards_both_the_backlog_and_partial_mic() {
        let (mut link, devices) = SyntheticDevices::open(MIC_RATE, SPEAK_RATE);
        devices.push_mic(&[0.8; 3 * APM_FRAME]);
        link.to.send(ToAudio::Cut(9)).unwrap();
        let marker = tokio::time::timeout(Duration::from_secs(5), link.from.recv())
            .await
            .unwrap();
        assert_eq!(marker, Some(FromAudio::Captured(9)));
        devices.push_mic(&[0.0; 3 * APM_FRAME]);
        link.to.send(ToAudio::Cut(10)).unwrap();
        // Each batch alone is less than a 512-sample frame. Combining
        // them across the cut would have yielded a spurious mic frame.
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), link.from.recv())
                .await
                .unwrap(),
            Some(FromAudio::Captured(10))
        );
        devices.push_mic(&[0.0; 5 * APM_FRAME]);
        assert!(
            matches!(tokio::time::timeout(Duration::from_secs(5),link.from.recv()).await.unwrap(),Some(FromAudio::Mic(samples)) if samples.iter().all(|s| *s == 0))
        );
    }

    #[test]
    fn command_inbox_flush_preempts_queued_speech_and_wakes_immediately() {
        let inbox = Arc::new(CommandInbox::new());
        inbox.push(ToAudio::Speak(vec![1; 240]));
        inbox.push(ToAudio::Mute(true));
        inbox.push(ToAudio::Cut(7));
        inbox.push(ToAudio::Mute(false));
        inbox.push(ToAudio::Cut(8));
        inbox.push(ToAudio::Speak(vec![2; 240]));
        inbox.push(ToAudio::Flush);
        inbox.push(ToAudio::Speak(vec![3; 240]));
        assert!(inbox.has_pending_flush());

        let mut speaks = VecDeque::new();
        let (flushed, muted, cut, closed) = inbox.drain(&mut speaks);
        assert!(flushed);
        assert!(!inbox.has_pending_flush());
        assert_eq!(muted, Some(false));
        assert_eq!(cut, Some(8));
        assert!(!closed);
        assert_eq!(speaks.into_iter().collect::<Vec<_>>(), vec![vec![3; 240]]);

        // Event-driven wakeup: a parked audio thread wakes promptly on Flush
        // instead of waiting for a fixed 10 ms sleep.
        let (wake_tx, wake_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let inbox_bg = Arc::clone(&inbox);
        let thread = std::thread::spawn(move || {
            let wake = Arc::new(Wake::current());
            wake_tx.send(Arc::clone(&wake)).unwrap();
            let mut buf = VecDeque::new();
            loop {
                wake.clear();
                let (flushed, _, _, closed) = inbox_bg.drain(&mut buf);
                if flushed {
                    done_tx.send(Instant::now()).unwrap();
                    return;
                }
                if closed {
                    return;
                }
                wake.park_if_idle(Duration::from_secs(5));
            }
        });
        let wake = wake_rx.recv().unwrap();
        // Give the thread a brief moment to park.
        std::thread::sleep(Duration::from_millis(5));
        let sent = Instant::now();
        inbox.push(ToAudio::Flush);
        wake.notify();
        let woke = done_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        thread.join().unwrap();
        assert!(
            woke.saturating_duration_since(sent) < Duration::from_millis(20),
            "wakeup took {:?}",
            woke.saturating_duration_since(sent)
        );
    }

    /// What a minute of talk costs the audio thread: echo cancellation,
    /// noise suppression, gain and resampling at 48 kHz both ways, as one
    /// core's share of real time. `cargo test --release -p sonny-voice --
    /// --ignored --nocapture audio_cost`
    #[test]
    #[ignore]
    fn audio_cost() {
        let speech = tone(48_000, 500.0, 60.0, 0.4);
        let echo: Vec<f32> = speech.iter().map(|s| s * 0.6).collect();
        let said = vec![1000i16; 24_000 * 60];
        let mut processor = Processor::new(48_000, 48_000);
        let started = std::time::Instant::now();
        for (n, (played, heard)) in speech.chunks(480).zip(echo.chunks(480)).enumerate() {
            if n % 4 == 0 {
                let at = n / 4 * 960;
                processor.speak(&said[at..(at + 960).min(said.len())]);
            }
            processor.played(played);
            processor.captured(heard);
        }
        let spent = started.elapsed().as_secs_f64();
        println!(
            "audio: {spent:.3} s of one core for 60 s of talk ({:.2}%)",
            spent / 60.0 * 100.0
        );
    }

    /// Barge-in wakeup latency from `ToAudio::Flush` enqueue to audio-thread
    /// `playing.clear()` completion across 100 parked wakeups.
    /// `cargo test --release -p sonny-voice -- --ignored --nocapture barge_in_wake_cost`
    #[test]
    #[ignore]
    fn barge_in_wake_cost() {
        let inbox = Arc::new(CommandInbox::new());
        let shared = Arc::new(Mutex::new(Shared::new()));
        let (wake_tx, wake_rx) = std::sync::mpsc::channel();
        let (ack_tx, ack_rx) = std::sync::mpsc::channel();
        let inbox_bg = Arc::clone(&inbox);
        let shared_bg = Arc::clone(&shared);
        let thread = std::thread::spawn(move || {
            let wake = Arc::new(Wake::current());
            wake_tx.send(Arc::clone(&wake)).unwrap();
            let mut buf = VecDeque::new();
            loop {
                wake.clear();
                let (flushed, _, _, closed) = inbox_bg.drain(&mut buf);
                if flushed {
                    shared_bg
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .playing
                        .clear();
                    let _ = ack_tx.send(Instant::now());
                }
                if closed {
                    return;
                }
                wake.park_if_idle(IDLE_PARK);
            }
        });
        let wake = wake_rx.recv().unwrap();
        let mut latencies = Vec::with_capacity(100);
        for _ in 0..100 {
            std::thread::sleep(Duration::from_millis(1));
            let t0 = Instant::now();
            inbox.push(ToAudio::Flush);
            wake.notify();
            let t1 = ack_rx.recv_timeout(Duration::from_secs(1)).unwrap();
            latencies.push(t1.saturating_duration_since(t0));
        }
        inbox.close();
        wake.notify();
        thread.join().unwrap();
        latencies.sort();
        let p50 = latencies[latencies.len() / 2];
        let p99 = latencies[latencies.len() * 99 / 100];
        println!(
            "barge_in_wake: p50={:.1} us, p99={:.1} us (vs 5,000 us median / 10,000 us max fixed sleep)",
            p50.as_secs_f64() * 1e6,
            p99.as_secs_f64() * 1e6
        );
    }
}
