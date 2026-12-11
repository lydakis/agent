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
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Sonora works in 10 ms frames.
const APM_FRAME: usize = MIC_RATE as usize / 100;

/// Capacity of the lock-free mic capture and speaker echo rings: 2^17 samples
/// (~2.73 s at 48 kHz), bounding memory if the processing thread ever stalls.
const CAPTURE_RING_CAPACITY: usize = 1 << 17;
const PLAYED_RING_CAPACITY: usize = 1 << 17;
/// Capacity of the lock-free speaker playback ring (2^15 = ~682 ms at 48 kHz)
/// and how far ahead we pre-fill it from the processing thread's private
/// backlog (2^14 = ~341 ms), keeping half the ring free so post-flush speech
/// lands immediately without waiting for the next hardware callback.
const PLAYING_RING_CAPACITY: usize = 1 << 15;
const PLAYING_FILL_TARGET: usize = 1 << 14;
/// Defensive park timeout when completely idle; normal wakeups are immediate
/// via [`Wake::notify`].
const IDLE_PARK: Duration = Duration::from_millis(50);
/// Maximum 10 ms render frames kept ahead of capture before catching up
/// clock drift in [`Processor::captured_into`].
const MAX_ECHO_LEAD: usize = 4;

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

/// Cache-line padded atomic `u64` to avoid false sharing between the
/// real-time audio callbacks and the processing thread.
#[repr(align(64))]
struct PaddedU64(AtomicU64);

/// Lock-free bounded single-producer single-consumer ring buffer of `f32`
/// samples with O(1) producer-side flush (`drop_until`). Uses `AtomicU32`
/// bit storage so it requires zero `unsafe` code.
struct SampleRing {
    slots: Box<[AtomicU32]>,
    mask: usize,
    write: PaddedU64,
    read: PaddedU64,
    drop_until: PaddedU64,
}

impl SampleRing {
    fn new(min_capacity: usize) -> Self {
        let cap = min_capacity.max(2).next_power_of_two();
        let slots = (0..cap)
            .map(|_| AtomicU32::new(0))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        SampleRing {
            slots,
            mask: cap - 1,
            write: PaddedU64(AtomicU64::new(0)),
            read: PaddedU64(AtomicU64::new(0)),
            drop_until: PaddedU64(AtomicU64::new(0)),
        }
    }

    #[cfg(test)]
    fn push_slice(&self, samples: &[f32]) -> usize {
        let w = self.write.0.load(Ordering::Relaxed);
        let r = self.read.0.load(Ordering::Acquire);
        let avail = self
            .slots
            .len()
            .saturating_sub(w.saturating_sub(r) as usize);
        let n = samples.len().min(avail);
        for (i, &sample) in samples[..n].iter().enumerate() {
            let idx = ((w + i as u64) as usize) & self.mask;
            self.slots[idx].store(sample.to_bits(), Ordering::Relaxed);
        }
        if n > 0 {
            self.write.0.store(w + n as u64, Ordering::Release);
        }
        n
    }

    /// Producer: pushes samples from `iter` up to available capacity, dropping
    /// excess if the consumer has stalled.
    fn push_iter(&self, iter: &mut dyn Iterator<Item = f32>) -> usize {
        let w = self.write.0.load(Ordering::Relaxed);
        let r = self.read.0.load(Ordering::Acquire);
        let avail = self
            .slots
            .len()
            .saturating_sub(w.saturating_sub(r) as usize);
        let mut written = 0usize;
        for sample in iter {
            if written < avail {
                let idx = ((w + written as u64) as usize) & self.mask;
                self.slots[idx].store(sample.to_bits(), Ordering::Relaxed);
                written += 1;
            }
        }
        if written > 0 {
            self.write.0.store(w + written as u64, Ordering::Release);
        }
        written
    }

    /// Producer: moves samples from `backlog` into the ring up to
    /// `max_buffered` live samples (never exceeding physical free space).
    fn push_deque(&self, backlog: &mut VecDeque<f32>, max_buffered: usize) -> usize {
        if backlog.is_empty() {
            return 0;
        }
        let w = self.write.0.load(Ordering::Relaxed);
        let r = self.read.0.load(Ordering::Acquire);
        let d = self.drop_until.0.load(Ordering::Relaxed);
        let physical_free = self
            .slots
            .len()
            .saturating_sub(w.saturating_sub(r) as usize);
        let live = w.saturating_sub(r.max(d)) as usize;
        let budget = physical_free.min(max_buffered.saturating_sub(live));
        if budget == 0 {
            return 0;
        }
        let mut written = 0usize;
        while written < budget {
            let Some(sample) = backlog.pop_front() else {
                break;
            };
            let idx = ((w + written as u64) as usize) & self.mask;
            self.slots[idx].store(sample.to_bits(), Ordering::Relaxed);
            written += 1;
        }
        if written > 0 {
            self.write.0.store(w + written as u64, Ordering::Release);
        }
        written
    }

    /// Producer: drops all samples currently buffered in the ring in O(1).
    /// Any samples pushed afterwards remain audible to the consumer.
    fn flush(&self) {
        let w = self.write.0.load(Ordering::Relaxed);
        self.drop_until.0.store(w, Ordering::Release);
    }

    /// Consumer: drains up to `max` available samples into `dst`.
    fn pop_into_max(&self, dst: &mut Vec<f32>, max: usize) -> usize {
        let orig_r = self.read.0.load(Ordering::Relaxed);
        let w = self.write.0.load(Ordering::Acquire);
        let d = self.drop_until.0.load(Ordering::Acquire);
        let r = if d > orig_r { d.min(w) } else { orig_r };
        let avail = (w.saturating_sub(r) as usize).min(max);
        if avail > 0 {
            dst.reserve(avail);
            for i in 0..avail {
                let idx = ((r + i as u64) as usize) & self.mask;
                dst.push(f32::from_bits(self.slots[idx].load(Ordering::Relaxed)));
            }
        }
        let new_r = r + avail as u64;
        if new_r != orig_r {
            self.read.0.store(new_r, Ordering::Release);
        }
        avail
    }

    /// Consumer: drains all available samples into `dst`.
    #[cfg(test)]
    fn pop_into(&self, dst: &mut Vec<f32>) -> usize {
        self.pop_into_max(dst, usize::MAX)
    }

    /// Consumer (RT output callback): pops up to `count` samples (padding
    /// shortfall with `0.0`), passing each to `on_sample` with one acquire
    /// load and one release store per callback.
    fn pop_batch(&self, count: usize, mut on_sample: impl FnMut(f32)) -> usize {
        let orig_r = self.read.0.load(Ordering::Relaxed);
        let w = self.write.0.load(Ordering::Acquire);
        let d = self.drop_until.0.load(Ordering::Acquire);
        let r = if d > orig_r { d.min(w) } else { orig_r };
        let avail = (w.saturating_sub(r) as usize).min(count);
        for i in 0..avail {
            let idx = ((r + i as u64) as usize) & self.mask;
            on_sample(f32::from_bits(self.slots[idx].load(Ordering::Relaxed)));
        }
        for _ in avail..count {
            on_sample(0.0);
        }
        let new_r = r + avail as u64;
        if new_r != orig_r {
            self.read.0.store(new_r, Ordering::Release);
        }
        avail
    }
}

/// Lock-free wakeup for the processing thread, callable from RT callbacks
/// and Tokio tasks without taking any mutex.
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

/// Decoupled lock-free SPSC rings shared between the device RT callbacks and
/// the processing thread (zero mutexes on any RT path).
struct AudioRings {
    /// Captured mic samples, mono, at the mic's rate (mic RT -> processor).
    captured: SampleRing,
    /// Speech to play, mono, at the speaker's rate (processor -> speaker RT).
    playing: SampleRing,
    /// What the speaker played, mono, at its rate (speaker RT -> processor).
    played: SampleRing,
    /// Reference instant for lock-free `pulled_ms` tracking.
    epoch: Instant,
    /// Milliseconds since `epoch` when the speaker RT callback last ran.
    pulled_ms: AtomicU64,
}

impl AudioRings {
    fn new() -> Self {
        AudioRings {
            captured: SampleRing::new(CAPTURE_RING_CAPACITY),
            playing: SampleRing::new(PLAYING_RING_CAPACITY),
            played: SampleRing::new(PLAYED_RING_CAPACITY),
            epoch: Instant::now(),
            pulled_ms: AtomicU64::new(0),
        }
    }

    fn stamp_pulled(&self) {
        self.pulled_ms
            .store(self.epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    fn since_pulled(&self) -> Duration {
        let now_ms = self.epoch.elapsed().as_millis() as u64;
        let last_ms = self.pulled_ms.load(Ordering::Relaxed);
        Duration::from_millis(now_ms.saturating_sub(last_ms))
    }
}

/// Session-to-audio command inbox (never touched by RT callbacks). `Flush`
/// immediately drops queued `Speak` chunks ahead of it and raises
/// `flush_pending` so an in-progress batch stops resampling stale speech.
struct CommandInbox {
    flush_pending: AtomicBool,
    inner: Mutex<PendingCommands>,
}

#[derive(Default)]
struct PendingCommands {
    flushed: bool,
    speaks: VecDeque<Vec<i16>>,
    muted: Option<bool>,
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
        }
    }

    fn close(&self) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).closed = true;
    }

    fn has_pending_flush(&self) -> bool {
        self.flush_pending.load(Ordering::Acquire)
    }

    fn drain(&self, speaks: &mut VecDeque<Vec<i16>>) -> (bool, Option<bool>, bool) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let flushed = std::mem::take(&mut guard.flushed);
        if flushed {
            self.flush_pending.store(false, Ordering::Release);
        }
        let muted = guard.muted.take();
        let closed = guard.closed;
        speaks.append(&mut guard.speaks);
        (flushed, muted, closed)
    }
}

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
    let rings = Arc::new(AudioRings::new());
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
            Arc::clone(&rings),
            Arc::clone(&wake),
            on_error.clone(),
        )?;
        let output = output_stream(
            &speaker,
            &speaker_config,
            Arc::clone(&rings),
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
    rings.stamp_pulled();
    let mut processor = Processor::new(mic_rate, speaker_rate);
    let mut backlog: VecDeque<f32> = VecDeque::new();
    let mut local_speaks: VecDeque<Vec<i16>> = VecDeque::new();
    let mut speak_buf: Vec<f32> = Vec::new();
    let mut captured: Vec<f32> = Vec::new();
    let mut played: Vec<f32> = Vec::new();
    let mut frames: Vec<Vec<i16>> = Vec::new();
    let mic_batch = (mic_rate as usize / 25).max(APM_FRAME);
    let speaker_batch = (speaker_rate as usize / 25).max(APM_FRAME);
    loop {
        wake.clear();
        let mut did_work = false;
        let (flushed, muted, closed) = inbox.drain(&mut local_speaks);
        if flushed {
            did_work = true;
            rings.playing.flush();
            backlog.clear();
            processor.flush();
        }
        if let Some(on) = muted {
            did_work = true;
            processor.muted = on;
        }
        if !local_speaks.is_empty() {
            did_work = true;
            let since_pulled = rings.since_pulled();
            while let Some(samples) = local_speaks.pop_front() {
                if inbox.has_pending_flush() {
                    local_speaks.clear();
                    break;
                }
                speak_buf.clear();
                processor.speak_into(&samples, &mut speak_buf);
                queue_speech(&mut backlog, &speak_buf, since_pulled);
            }
        }
        if !backlog.is_empty() && rings.playing.push_deque(&mut backlog, PLAYING_FILL_TARGET) > 0 {
            did_work = true;
        }
        if rings.played.pop_into_max(&mut played, speaker_batch) > 0 {
            did_work = true;
            processor.played(&played);
            played.clear();
        }
        if rings.captured.pop_into_max(&mut captured, mic_batch) > 0 {
            did_work = true;
            frames.clear();
            processor.captured_into(&captured, &mut frames);
            captured.clear();
            for frame in frames.drain(..) {
                // A session that falls behind loses mic frames, never blocks
                // the devices.
                let _ = to_session.try_send(FromAudio::Mic(frame));
            }
        }
        if closed {
            return;
        }
        if !did_work {
            wake.park_if_idle(IDLE_PARK);
        }
    }
}

/// Queues speech behind what is still to play, all of it, unless the
/// speaker has taken nothing for longer than SPEAKER_STUCK.
fn queue_speech(playing: &mut VecDeque<f32>, speech: &[f32], since_pulled: Duration) {
    if since_pulled <= SPEAKER_STUCK {
        playing.extend(speech.iter().copied());
    }
}

fn input_stream(
    device: &cpal::Device,
    config: &cpal::SupportedStreamConfig,
    rings: Arc<AudioRings>,
    wake: Arc<Wake>,
    on_error: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<cpal::Stream, Failed> {
    let channels = config.channels() as usize;
    let push = move |mono: &mut dyn Iterator<Item = f32>| {
        if rings.captured.push_iter(mono) > 0 {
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
    rings: Arc<AudioRings>,
    wake: Arc<Wake>,
    on_error: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<cpal::Stream, Failed> {
    let channels = config.channels() as usize;
    macro_rules! build {
        ($t:ty, $from_f32:expr) => {{
            let rings = Arc::clone(&rings);
            let wake = Arc::clone(&wake);
            device.build_output_stream::<$t, _, _>(
                config.config(),
                move |data: &mut [$t], _| {
                    rings.stamp_pulled();
                    let frames = data.len() / channels;
                    let mut out_frames = data.chunks_mut(channels);
                    // Pop from `playing` and record into `played` in one
                    // lock-free batch each, with zero heap allocations.
                    let played_w = rings.played.write.0.load(Ordering::Relaxed);
                    let played_r = rings.played.read.0.load(Ordering::Acquire);
                    let played_avail = rings
                        .played
                        .slots
                        .len()
                        .saturating_sub(played_w.saturating_sub(played_r) as usize);
                    let mut played_written = 0usize;
                    rings.playing.pop_batch(frames, |sample| {
                        if played_written < played_avail {
                            let idx =
                                ((played_w + played_written as u64) as usize) & rings.played.mask;
                            rings.played.slots[idx].store(sample.to_bits(), Ordering::Relaxed);
                            played_written += 1;
                        }
                        if let Some(frame) = out_frames.next() {
                            let out_sample = $from_f32(sample);
                            for out in frame {
                                *out = out_sample;
                            }
                        }
                    });
                    if played_written > 0 {
                        rings
                            .played
                            .write
                            .0
                            .store(played_w + played_written as u64, Ordering::Release);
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

    #[cfg(test)]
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
    /// Reusable scratch buffers to avoid per-frame allocations.
    speak_in: Vec<f32>,
    echo_scratch: Vec<f32>,
    /// Processed mic waiting for a whole 32 ms frame.
    frame: Vec<i16>,
    pub muted: bool,
}

impl Processor {
    pub fn new(mic_rate: u32, speaker_rate: u32) -> Processor {
        let config = Config {
            echo_canceller: Some(EchoCanceller::default()),
            noise_suppression: Some(NoiseSuppression::default()),
            gain_controller2: Some(GainController2::default()),
            ..Default::default()
        };
        let apm = AudioProcessing::builder()
            .config(config)
            .capture_config(StreamConfig::new(MIC_RATE, 1))
            .render_config(StreamConfig::new(MIC_RATE, 1))
            .build();
        Processor {
            apm,
            mic_in: Rate::new(mic_rate, MIC_RATE),
            echo_in: Rate::new(speaker_rate, MIC_RATE),
            speak_out: Rate::new(SPEAK_RATE, speaker_rate),
            mic: Vec::new(),
            echo: VecDeque::new(),
            speak_in: Vec::new(),
            echo_scratch: Vec::new(),
            frame: Vec::with_capacity(MIC_FRAME),
            muted: false,
        }
    }

    /// Speech from Sonic, resampled to the speaker's rate into `dst`.
    pub fn speak_into(&mut self, samples: &[i16], dst: &mut Vec<f32>) {
        self.speak_in.clear();
        self.speak_in.reserve(samples.len());
        self.speak_in
            .extend(samples.iter().map(|s| *s as f32 / 32768.0));
        self.speak_out.push_into(&self.speak_in, dst);
    }

    /// Speech from Sonic, at the speaker's rate.
    #[cfg(test)]
    pub fn speak(&mut self, samples: &[i16]) -> Vec<f32> {
        let mut out = Vec::new();
        self.speak_into(samples, &mut out);
        out
    }

    pub fn flush(&mut self) {
        self.speak_out.reset();
    }

    /// What the speaker played, at its rate.
    pub fn played(&mut self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        self.echo_scratch.clear();
        self.echo_in.push_into(samples, &mut self.echo_scratch);
        self.echo.extend(self.echo_scratch.iter().copied());
    }

    /// What the mic heard, at its rate: appends whole echo-cancelled mic
    /// frames into `frames`, interleaving 1 render frame : 1 capture frame
    /// in Sonora AEC.
    pub fn captured_into(&mut self, samples: &[f32], frames: &mut Vec<Vec<i16>>) {
        if samples.is_empty() {
            return;
        }
        self.mic_in.push_into(samples, &mut self.mic);
        let mut out = [0.0f32; APM_FRAME];
        let mut render = [0.0f32; APM_FRAME];
        let mut render_out = [0.0f32; APM_FRAME];
        let capture_frames = self.mic.len() / APM_FRAME;
        // If speaker callbacks ran well ahead of mic callbacks (e.g. startup
        // skew or long-term clock drift), catch up the oldest surplus first so
        // render and capture stay aligned, then interleave 1:1 below.
        let max_echo = (capture_frames + MAX_ECHO_LEAD) * APM_FRAME;
        while self.echo.len() > max_echo {
            for sample in render.iter_mut() {
                *sample = self.echo.pop_front().unwrap_or(0.0);
            }
            let _ = self
                .apm
                .process_render_f32(&[&render], &mut [&mut render_out]);
        }
        let mut mic_at = 0usize;
        while self.mic.len() - mic_at >= APM_FRAME {
            // Interleave 1 render frame : 1 capture frame so Sonora's echo
            // canceller sees matched 10 ms render/capture steps.
            if self.echo.len() >= APM_FRAME {
                for sample in render.iter_mut() {
                    *sample = self.echo.pop_front().unwrap_or(0.0);
                }
                let _ = self
                    .apm
                    .process_render_f32(&[&render], &mut [&mut render_out]);
            }
            let input = &self.mic[mic_at..mic_at + APM_FRAME];
            mic_at += APM_FRAME;
            if self
                .apm
                .process_capture_f32(&[input], &mut [&mut out])
                .is_err()
            {
                out.copy_from_slice(input);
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
        if mic_at > 0 {
            self.mic.drain(..mic_at);
        }
    }

    /// What the mic heard, at its rate: whole echo-cancelled mic frames.
    #[cfg(test)]
    pub fn captured(&mut self, samples: &[f32]) -> Vec<Vec<i16>> {
        let mut frames = Vec::new();
        self.captured_into(samples, &mut frames);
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
        queue_speech(&mut playing, &reply, Duration::from_millis(10));
        queue_speech(&mut playing, &vec![0.25; 4_800], Duration::ZERO);
        assert_eq!(playing.len(), 480_000 + 4_800);
        assert_eq!(playing.front(), reply.first());
        // A speaker that has taken nothing past SPEAKER_STUCK gets no more.
        queue_speech(
            &mut playing,
            &vec![0.25; 4_800],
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
    fn sample_ring_is_fifo_bounded_and_flushes_without_losing_post_flush_samples() {
        let ring = SampleRing::new(8);
        assert_eq!(ring.push_slice(&[1.0, 2.0, 3.0, 4.0, 5.0]), 5);
        // Flush drops the 5 queued samples in O(1); samples pushed afterwards remain.
        ring.flush();
        assert_eq!(ring.push_slice(&[10.0, 20.0, 30.0]), 3);
        let mut out = Vec::new();
        assert_eq!(ring.pop_batch(5, |s| out.push(s)), 3);
        assert_eq!(out, vec![10.0, 20.0, 30.0, 0.0, 0.0]);

        // Capacity bound and wrap-around via push_deque + pop_into.
        let mut backlog: VecDeque<f32> = (0..12).map(|i| i as f32).collect();
        // Max buffered = 4 keeps half the 8-slot ring free for post-flush headroom.
        assert_eq!(ring.push_deque(&mut backlog, 4), 4);
        assert_eq!(backlog.len(), 8);
        let mut drained = Vec::new();
        assert_eq!(ring.pop_into(&mut drained), 4);
        assert_eq!(drained, vec![0.0, 1.0, 2.0, 3.0]);

        // Concurrent SPSC producer/consumer integrity across many wrap-arounds.
        let ring = Arc::new(SampleRing::new(64));
        let prod = Arc::clone(&ring);
        let total = 20_000usize;
        let handle = std::thread::spawn(move || {
            let mut next = 0usize;
            while next < total {
                let batch: Vec<f32> = (next..(next + 17).min(total)).map(|i| i as f32).collect();
                let pushed = prod.push_slice(&batch);
                next += pushed;
                if pushed == 0 {
                    std::thread::yield_now();
                }
            }
        });
        let mut received = Vec::with_capacity(total);
        while received.len() < total {
            if ring.pop_into(&mut received) == 0 {
                std::thread::yield_now();
            }
        }
        handle.join().unwrap();
        assert_eq!(received.len(), total);
        for (i, &sample) in received.iter().enumerate() {
            assert_eq!(sample, i as f32, "mismatch at {i}");
        }
    }

    #[test]
    fn command_inbox_flush_preempts_queued_speech_and_wakes_immediately() {
        let inbox = Arc::new(CommandInbox::new());
        inbox.push(ToAudio::Speak(vec![1; 240]));
        inbox.push(ToAudio::Mute(true));
        inbox.push(ToAudio::Speak(vec![2; 240]));
        inbox.push(ToAudio::Flush);
        inbox.push(ToAudio::Speak(vec![3; 240]));
        assert!(inbox.has_pending_flush());

        let mut speaks = VecDeque::new();
        let (flushed, muted, closed) = inbox.drain(&mut speaks);
        assert!(flushed);
        assert!(!inbox.has_pending_flush());
        assert_eq!(muted, Some(true));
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
                let (flushed, _, closed) = inbox_bg.drain(&mut buf);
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

    #[test]
    fn echo_canceller_interleaves_render_and_capture_one_to_one_in_multi_frame_batches() {
        // Multi-frame bursts (40 ms = 4× 10 ms frames per wakeup) must still
        // interleave 1 render : 1 capture rather than draining all render
        // frames ahead of capture frames.
        let mut probe = Processor::new(16_000, 16_000);
        // Feed 3 render frames (30 ms) and 1 capture frame (10 ms): only 1
        // render frame should be consumed (2 left for the next capture frames).
        probe.played(&vec![0.1f32; APM_FRAME * 3]);
        probe.captured(&vec![0.1f32; APM_FRAME]);
        assert_eq!(probe.echo.len(), APM_FRAME * 2);

        // And full echo cancellation converges with 40 ms multi-frame batches.
        let speech = tone(48_000, 500.0, 4.0, 0.4);
        let echo: Vec<f32> = speech.iter().map(|s| s * 0.6).collect();
        let run = |cancel: bool| {
            let mut processor = Processor::new(48_000, 48_000);
            let mut frames = Vec::new();
            for (played, heard) in speech.chunks(480 * 4).zip(echo.chunks(480 * 4)) {
                if cancel {
                    processor.played(played);
                }
                processor.captured_into(heard, &mut frames);
            }
            energy(&frames[frames.len() - 31..])
        };
        let (with, without) = (run(true), run(false));
        assert!(
            with * 10.0 < without,
            "multi-frame echo energy {with} with reference, {without} without"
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
        let mut speak_buf = Vec::new();
        let mut frames = Vec::new();
        let started = std::time::Instant::now();
        for (n, (played, heard)) in speech.chunks(480).zip(echo.chunks(480)).enumerate() {
            if n % 4 == 0 {
                let at = n / 4 * 960;
                speak_buf.clear();
                processor.speak_into(&said[at..(at + 960).min(said.len())], &mut speak_buf);
            }
            processor.played(played);
            frames.clear();
            processor.captured_into(heard, &mut frames);
        }
        let spent = started.elapsed().as_secs_f64();
        println!(
            "audio: {spent:.3} s of one core for 60 s of talk ({:.2}%)",
            spent / 60.0 * 100.0
        );
    }

    /// Barge-in wakeup latency from `ToAudio::Flush` enqueue to audio-thread
    /// `playing.flush()` completion across 100 parked wakeups.
    /// `cargo test --release -p sonny-voice -- --ignored --nocapture barge_in_wake_cost`
    #[test]
    #[ignore]
    fn barge_in_wake_cost() {
        let inbox = Arc::new(CommandInbox::new());
        let rings = Arc::new(AudioRings::new());
        let (wake_tx, wake_rx) = std::sync::mpsc::channel();
        let (ack_tx, ack_rx) = std::sync::mpsc::channel();
        let inbox_bg = Arc::clone(&inbox);
        let rings_bg = Arc::clone(&rings);
        let thread = std::thread::spawn(move || {
            let wake = Arc::new(Wake::current());
            wake_tx.send(Arc::clone(&wake)).unwrap();
            let mut buf = VecDeque::new();
            loop {
                wake.clear();
                let (flushed, _, closed) = inbox_bg.drain(&mut buf);
                if flushed {
                    rings_bg.playing.flush();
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
