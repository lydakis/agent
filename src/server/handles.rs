//! Things a waiter can wait on without holding execution capacity: peer
//! turns, resolved from the daemon's own completions, and background commands
//! recorded in the store. A waiter is either a parked turn (a store row plus a
//! registry entry, no task) or a client request awaiting its response.
//!
//! What waits here has no task or timer of its own: every deadline, a
//! wait's and a waiting step's, is one entry in this registry's schedule,
//! which the service's run loop sleeps on.
mod preflight;

use agent_runtime::{
    Result, fail_with,
    output::Output,
    store::{Reader, Store},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::mpsc;

/// The handles a wait reads in one reader job: a quarter of the 64 one
/// wait may name, so a full one gives its seat back between batches and
/// checks it is still wanted.
pub const LOOKUP_BATCH: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Handle {
    /// A message, `BOT/N`: what it asked for, as the turn it opened or
    /// the one that took it in answers it.
    Message {
        bot: String,
        message: i64,
    },
    Process(i64),
}

impl Handle {
    pub fn parse(text: &str) -> Result<Handle> {
        if let Some(rest) = text.strip_prefix("proc:") {
            if let Ok(id) = rest.parse::<i64>()
                && id > 0
                && rest == id.to_string()
            {
                return Ok(Handle::Process(id));
            }
            return fail_with("invalid_handle", text);
        }
        if let Some((bot, message)) = text.rsplit_once('/')
            && let Ok(message) = message.parse::<i64>()
            && !bot.is_empty()
            && !bot.contains(':')
            && message > 0
            && text == format!("{bot}/{message}")
        {
            return Ok(Handle::Message {
                bot: bot.into(),
                message,
            });
        }
        fail_with("invalid_handle", text)
    }
}
impl std::fmt::Display for Handle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Handle::Message { bot, message } => write!(f, "{bot}/{message}"),
            Handle::Process(id) => write!(f, "proc:{id}"),
        }
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Why a parked turn may go on. The same turn can park again before
/// the run loop has a slot for a second wake-up from its earlier park.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeFor {
    Time,
    Signal,
    Steer,
    Wait(u64),
}

/// What to do once every handle has resolved.
#[derive(Clone)]
pub enum Completion {
    /// Spawn a task that continues the parked turn.
    Resume { bot: String, turn: i64 },
    /// Answer a client's `wait` request on its session. A turn still
    /// pending is shown as it stands, read through `reader`, which keeps
    /// no writer open past shutdown.
    Respond {
        session: u64,
        output: Output,
        request: Value,
        reader: Reader,
    },
    /// Hand a daemon step's terminal poll, parked as a turn's is, back to
    /// the run loop with what came of it.
    Step,
}

/// The waiters on one handle, or of one session: in the order they were
/// made (turns by id, then requests by counter), each found in a log of
/// how many there are, so however many wait on one handle, each leaves
/// at the same cost.
type Waiters = BTreeSet<Waiter>;

/// Who is waiting: parked turns are keyed by turn id, requests by a counter.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum Waiter {
    Turn(i64),
    Request(u64),
}

struct Waiting {
    generation: u64,
    /// Complete on the first resolved handle; the rest are reported pending
    /// and stay valid for a later wait.
    any: bool,
    remaining: BTreeSet<String>,
    results: BTreeMap<String, Arc<Value>>,
    completion: Completion,
    /// When the wait gives up on what is still pending, as scheduled.
    deadline: Option<u64>,
}
/// What comes due on the schedule: a wait's deadline, by its generation, a
/// waiting step's lapse, by its approval, or when a call a message lifted
/// stops waiting for its verdict or answer, by its command.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Due {
    Wait(Waiter, u64),
    Step(i64),
    Lifted(i64),
    Disk,
    DiskExpiry,
    Capture(Waiter),
    Command(u64),
}
struct Retained {
    value: Arc<Value>,
    waiters: usize,
}
#[derive(Default)]
struct Inner {
    next_generation: u64,
    next_request: u64,
    waiters: HashMap<Waiter, Waiting>,
    /// Who waits on each handle. A waiter is listed under its own handles
    /// only, so leaving touches those and no one else's.
    by_turn: HashMap<(String, i64), Waiters>,
    by_process: HashMap<i64, Waiters>,
    /// Each session's request waiters, so a session closing finds its own.
    by_session: HashMap<u64, Waiters>,
    // Only immutable, durable outcomes, retained while a waiter needs them.
    retained: HashMap<String, Retained>,
    // Answers still reading their pending turns, each holding its session's
    // output; shutdown ends them before the outputs close.
    reads: tokio::task::JoinSet<()>,
    schedule: BTreeSet<(u64, Due)>,
    /// Each waiting step's lapse on the schedule.
    lapses: HashMap<i64, u64>,
    /// Steps an answer or their turn's end may have decided, by approval,
    /// for the run loop to check.
    stepped: Vec<i64>,
    /// Each lifted call's time on the schedule, by its command.
    lifted: HashMap<i64, u64>,
    /// Lifted calls whose time came, by command, for the run loop to check.
    lifted_due: Vec<i64>,
    /// One sweep wake for the entire queue, never one per command.
    disk_at: Option<u64>,
    disk_due: bool,
    disk_running: bool,
    disk_again: bool,
    // Devices still being serviced and the first device that had no
    // worker. Keep the cursor, never a task or permit waiting for room.
    disk_devices: BTreeSet<i64>,
    disk_cursor: Option<(i64, i64)>,
    captures: preflight::Captures,
    // The earliest expiry is independent of a slow or paused sweep.
    disk_deadline: Option<u64>,
    disk_expired: bool,
    disk_expiring: bool,
    /// Each command's own call's time on the schedule, by its number.
    commands: HashMap<u64, u64>,
    /// Commands' calls whose time came, for the run loop to check.
    commands_due: Vec<u64>,
    /// Answered calls that ended, by turn and id, for the run loop to stop
    /// their daemon steps.
    ended: Vec<(i64, String)>,
    /// Steps' parked polls that ended, each with its results, for the run
    /// loop to answer.
    polled: Vec<(Waiter, BTreeMap<String, Arc<Value>>)>,
    /// The run loop's sleep, told when a parked poll ends.
    sooner: Arc<tokio::sync::Notify>,
}

#[derive(Clone)]
pub struct Handles {
    inner: Arc<Mutex<Inner>>,
    disk_width: usize,
    resume: mpsc::UnboundedSender<(String, i64, WakeFor)>,
    /// Told when the schedule's first entry comes sooner, or a step is
    /// stepped: the run loop's sleep is out of date.
    sooner: Arc<tokio::sync::Notify>,
    /// Told when a turn became ready away from the run loop, as one that
    /// tells a bot its background command ended does.
    ready: Arc<tokio::sync::Notify>,
}

#[derive(Debug)]
pub(super) struct ProbeFull;

/// A running probe keeps its device even across pause and expiry, until
/// the blocking work really returns. It owns no process or store permit.
pub(super) struct Probe {
    // A fresh zero-wait grant can remain in the completion queue until
    // the next poll. Never pin the entire registry through its lane.
    handles: std::sync::Weak<Mutex<Inner>>,
    device: i64,
    capture: Option<Waiter>,
}

impl Drop for Probe {
    fn drop(&mut self) {
        if let Some(handles) = self.handles.upgrade() {
            let mut inner = handles.lock().unwrap();
            inner.release_device(self.device, self.capture);
            if inner.disk_cursor.is_some() {
                Handles::disk_changed_locked(&mut inner);
            }
        }
    }
}

impl Handles {
    pub fn new(resume: mpsc::UnboundedSender<(String, i64, WakeFor)>) -> Self {
        let sooner: Arc<tokio::sync::Notify> = Default::default();
        let inner = Inner {
            sooner: sooner.clone(),
            ..Inner::default()
        };
        Self {
            inner: Arc::new(Mutex::new(inner)),
            // Like store reads, one per available CPU. Leave room for
            // another device on a single CPU; never submit more than a
            // page of workers, even on machines with hundreds of CPUs.
            disk_width: agent_runtime::store::default_readers()
                .clamp(2, agent_runtime::store::PROCESSES_PAGE as usize),
            resume,
            sooner,
            ready: Default::default(),
        }
    }

    /// A turn is ready for a slot: the run loop looks for it.
    pub fn turn_ready(&self) {
        self.ready.notify_one();
    }

    /// Until a turn became ready away from the run loop.
    pub async fn readied(&self) {
        self.ready.notified().await;
    }

    fn schedule_locked(inner: &mut Inner, sooner: &tokio::sync::Notify, at: u64, due: Due) {
        if inner.schedule.first().is_none_or(|&(first, _)| at < first) {
            sooner.notify_one();
        }
        inner.schedule.insert((at, due));
    }

    /// Remove a waiter, its deadline from the schedule, and it from its
    /// session's requests.
    fn remove_locked(inner: &mut Inner, waiter: Waiter) -> Option<Waiting> {
        let waiting = inner.waiters.remove(&waiter)?;
        if let Some(at) = waiting.deadline {
            inner
                .schedule
                .remove(&(at, Due::Wait(waiter, waiting.generation)));
        }
        if let Completion::Respond { session, .. } = waiting.completion {
            unlist(&mut inner.by_session, session, waiter);
        }
        Some(waiting)
    }

    /// Some: a lane, None: this device is already being looked at.
    /// Err: all workers busy; resume a sweep here on the next release.
    /// Zero-wait requests pass no cursor and never join the sweep.
    pub(super) fn probe(
        &self,
        device: i64,
        cursor: Option<(i64, i64)>,
    ) -> std::result::Result<Option<Probe>, ProbeFull> {
        let mut inner = self.inner.lock().unwrap();
        if inner.disk_devices.contains(&device) {
            if cursor.is_some() {
                inner.captures.skipped.insert(device);
            }
            return Ok(None);
        }
        if inner.disk_devices.len() >= self.disk_width
            || (inner.disk_devices.len() + 1 == self.disk_width && inner.capture_turn())
        {
            if let Some(cursor) = cursor {
                inner.disk_cursor = Some(cursor);
            }
            return Err(ProbeFull);
        }
        inner.claim_device(device, false);
        Ok(Some(Probe {
            handles: Arc::downgrade(&self.inner),
            device,
            capture: None,
        }))
    }

    pub(super) fn disk_cursor(&self) -> Option<(i64, i64)> {
        let mut inner = self.inner.lock().unwrap();
        let cursor = inner.disk_cursor.take();
        inner.captures.resuming = cursor.is_some();
        cursor
    }

    /// Insert only an earlier expiry. An old wake after cancellation or
    /// launch costs one indexed look, never one retained item per handle.
    pub fn disk_deadline(&self, at: u64) {
        let mut inner = self.inner.lock().unwrap();
        if inner.disk_deadline.is_some_and(|old| old <= at) {
            return;
        }
        if let Some(old) = inner.disk_deadline.replace(at) {
            inner.schedule.remove(&(old, Due::DiskExpiry));
        }
        if !inner.disk_expiring {
            Self::schedule_locked(&mut inner, &self.sooner, at, Due::DiskExpiry);
        }
    }

    pub fn disk_expiry_checked(&self, next: Option<u64>) {
        let mut inner = self.inner.lock().unwrap();
        inner.disk_expiring = false;
        let at = inner.disk_deadline.into_iter().chain(next).min();
        inner.disk_deadline = at;
        if let Some(at) = at {
            Self::schedule_locked(&mut inner, &self.sooner, at, Due::DiskExpiry);
        }
    }

    /// New work, or the end of a sweep. Coalesce registrations that
    /// race an in-flight read. Only an occupied queue has a clock.
    pub fn disk_changed(&self) {
        Self::disk_changed_locked(&mut self.inner.lock().unwrap());
    }

    fn disk_changed_locked(inner: &mut Inner) {
        if inner.disk_running {
            inner.disk_again = true;
            return;
        }
        if let Some(old) = inner.disk_at.take() {
            inner.schedule.remove(&(old, Due::Disk));
        }
        let at = now_ms();
        inner.disk_at = Some(at);
        let sooner = inner.sooner.clone();
        Self::schedule_locked(inner, &sooner, at, Due::Disk);
    }
    pub fn disk_checked(&self, next: Option<u64>) {
        let mut inner = self.inner.lock().unwrap();
        inner.disk_running = false;
        inner.captures.resuming = false;
        if inner.has_capture(self.disk_width) {
            self.sooner.notify_one();
        }
        let next = if std::mem::take(&mut inner.disk_again) {
            Some(now_ms())
        } else {
            next
        };
        if let Some(at) = next {
            inner.disk_at = Some(at);
            Self::schedule_locked(&mut inner, &self.sooner, at, Due::Disk);
        }
    }

    /// Put a waiting step's lapse on the schedule, in place of any it had:
    /// none when no gate of it lapses, or once it is decided.
    pub fn step_lapses(&self, approval: i64, at: Option<u64>) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(old) = inner.lapses.remove(&approval) {
            inner.schedule.remove(&(old, Due::Step(approval)));
        }
        if let Some(at) = at {
            inner.lapses.insert(approval, at);
            Self::schedule_locked(&mut inner, &self.sooner, at, Due::Step(approval));
        }
    }

    /// Put the time a lifted call stops waiting on the schedule, in place
    /// of any it had: none once it ended, or while nothing runs it out.
    pub fn lifted_lapses(&self, process: i64, at: Option<u64>) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(old) = inner.lifted.remove(&process) {
            inner.schedule.remove(&(old, Due::Lifted(process)));
        }
        if let Some(at) = at {
            inner.lifted.insert(process, at);
            Self::schedule_locked(&mut inner, &self.sooner, at, Due::Lifted(process));
        }
    }

    /// Put the time a command's own call (`serial`) runs out on the
    /// schedule, in place of any it had: none once it ended, or while a
    /// step of it stops its clock.
    pub fn command_lapses(&self, serial: u64, at: Option<u64>) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(old) = inner.commands.remove(&serial) {
            inner.schedule.remove(&(old, Due::Command(serial)));
        }
        if let Some(at) = at {
            inner.commands.insert(serial, at);
            Self::schedule_locked(&mut inner, &self.sooner, at, Due::Command(serial));
        }
    }

    /// The commands' calls whose time came, for the run loop to check.
    pub fn take_commands_due(&self) -> Vec<u64> {
        std::mem::take(&mut self.inner.lock().unwrap().commands_due)
    }

    /// The lifted calls whose time came, for the run loop to check.
    pub fn take_launches(&self) -> (Vec<i64>, bool, bool) {
        let mut inner = self.inner.lock().unwrap();
        let disk = std::mem::take(&mut inner.disk_due);
        inner.disk_running |= disk;
        (
            std::mem::take(&mut inner.lifted_due),
            disk,
            std::mem::take(&mut inner.disk_expired),
        )
    }

    /// A waiting step was answered, or its turn or call ended: the run
    /// loop checks it. Told after the store committed.
    pub fn stepped(&self, approval: i64) {
        self.inner.lock().unwrap().stepped.push(approval);
        self.sooner.notify_one();
    }

    /// An answered call ended: its answer taken or recorded, or the call
    /// gone with its turn or its lifted command. Told by the store as the
    /// group that ended it commits; the run loop stops its daemon steps.
    pub fn call_ended(&self, turn: i64, call_id: String) {
        self.inner.lock().unwrap().ended.push((turn, call_id));
        self.sooner.notify_one();
    }

    /// The answered calls that ended since the last look.
    pub fn take_ended(&self) -> Vec<(i64, String)> {
        std::mem::take(&mut self.inner.lock().unwrap().ended)
    }

    /// The steps' parked polls that ended since the last look, each with
    /// its results.
    pub fn take_polled(&self) -> Vec<(Waiter, BTreeMap<String, Arc<Value>>)> {
        std::mem::take(&mut self.inner.lock().unwrap().polled)
    }

    /// Until something on the schedule comes due, a step was stepped or a
    /// call ended: the run loop's one sleep for every deadline here.
    pub async fn due(&self) {
        loop {
            let next = {
                let inner = self.inner.lock().unwrap();
                if !inner.stepped.is_empty()
                    || !inner.ended.is_empty()
                    || !inner.polled.is_empty()
                    || inner.has_capture(self.disk_width)
                {
                    return;
                }
                inner.schedule.first().map(|&(at, _)| at)
            };
            let sooner = self.sooner.notified();
            match next {
                Some(at) if at <= now_ms() => return,
                Some(at) => {
                    let delay = Duration::from_millis(at - now_ms().min(at));
                    tokio::select! {
                        () = tokio::time::sleep(delay) => {}
                        () = sooner => {}
                    }
                }
                None => sooner.await,
            }
        }
    }

    /// Give up the waits whose deadlines came by `now`, and hand back the
    /// steps to check: those stepped, and those whose lapse came.
    pub fn take_due(&self, now: u64) -> Vec<i64> {
        let mut inner = self.inner.lock().unwrap();
        let mut steps = std::mem::take(&mut inner.stepped);
        let mut captures = 0;
        while let Some(&(at, due)) = inner.schedule.first()
            && at <= now
            && captures < agent_runtime::store::PROCESSES_PAGE
        {
            inner.schedule.pop_first();
            match due {
                Due::Wait(waiter, generation) => {
                    if let Some(waiting) = inner.waiters.get_mut(&waiter)
                        && waiting.generation == generation
                    {
                        waiting.deadline = None;
                        Self::expire_locked(&mut inner, &self.resume, waiter);
                    }
                }
                Due::Step(approval) => {
                    inner.lapses.remove(&approval);
                    steps.push(approval);
                }
                Due::Lifted(process) => {
                    inner.lifted.remove(&process);
                    inner.lifted_due.push(process);
                }
                Due::DiskExpiry => {
                    inner.disk_deadline = None;
                    inner.disk_expired = true;
                    inner.disk_expiring = true;
                }
                Due::Disk => {
                    inner.disk_at = None;
                    inner.disk_due = true;
                }
                Due::Capture(waiter) => {
                    if inner.remove_capture(waiter) {
                        inner.capture_ready(waiter, None);
                    }
                    captures += 1;
                }
                Due::Command(serial) => {
                    inner.commands.remove(&serial);
                    inner.commands_due.push(serial);
                }
            }
        }
        // A sweep may have left its last free lane to a capture that
        // just expired. No worker will be there to wake the saved cursor.
        let resume = captures != 0
            && inner.disk_cursor.is_some()
            && inner.disk_devices.len() < self.disk_width
            && !inner.capture_turn();
        drop(inner);
        if resume {
            self.disk_changed();
        }
        steps.sort_unstable();
        steps.dedup();
        steps
    }

    /// Wake anyone parked on a background command whose result is recorded.
    pub fn process_finished(&self, id: i64, result: Value) {
        let mut inner = self.inner.lock().unwrap();
        let handle = Handle::Process(id).to_string();
        let result = Arc::new(result);
        for waiter in inner.by_process.remove(&id).unwrap_or_default() {
            Self::resolve_locked(
                &mut inner,
                &self.resume,
                waiter,
                &handle,
                result.clone(),
                true,
            );
        }
    }

    /// Wake every waiter parked on a finished peer turn.
    pub fn turn_finished(&self, bot: &str, turn: i64, outcome: Value) {
        let mut inner = self.inner.lock().unwrap();
        let handle = Handle::Message {
            bot: bot.into(),
            message: turn,
        }
        .to_string();
        let outcome = Arc::new(outcome);
        for waiter in inner
            .by_turn
            .remove(&(bot.to_owned(), turn))
            .unwrap_or_default()
        {
            Self::resolve_locked(
                &mut inner,
                &self.resume,
                waiter,
                &handle,
                outcome.clone(),
                true,
            );
        }
    }

    fn resolve_locked(
        inner: &mut Inner,
        resume: &mpsc::UnboundedSender<(String, i64, WakeFor)>,
        waiter: Waiter,
        handle: &str,
        result: Arc<Value>,
        durable: bool,
    ) {
        let Some(waiting) = inner.waiters.get_mut(&waiter) else {
            return;
        };
        if !waiting.remaining.remove(handle) {
            return;
        }
        let result = if durable {
            let retained = inner.retained.entry(handle.to_owned()).or_insert(Retained {
                value: result,
                waiters: 0,
            });
            retained.waiters += 1;
            retained.value.clone()
        } else {
            result
        };
        waiting.results.insert(handle.to_owned(), result);
        if waiting.remaining.is_empty() {
            Self::complete_locked(inner, resume, waiter);
        } else if waiting.any {
            // First one wins; the others are reported pending, exactly as a
            // timeout would report them, and stay valid for a later wait.
            Self::pend_remaining(waiting);
            Self::complete_locked(inner, resume, waiter);
        }
    }

    fn pend_remaining(waiting: &mut Waiting) {
        for handle in std::mem::take(&mut waiting.remaining) {
            waiting
                .results
                .insert(handle, Arc::new(json!({"pending":true})));
        }
    }

    fn complete_locked(
        inner: &mut Inner,
        resume: &mpsc::UnboundedSender<(String, i64, WakeFor)>,
        waiter: Waiter,
    ) {
        let waiting = &inner.waiters[&waiter];
        match waiting.completion.clone() {
            Completion::Resume { bot, turn } => {
                let _ = resume.send((bot, turn, WakeFor::Wait(waiting.generation)));
            }
            // Consumed by its answer, as a request is.
            Completion::Step => {
                Self::detach_locked(inner, waiter);
                let results = Self::remove_locked(inner, waiter)
                    .map(|mut w| std::mem::take(&mut w.results))
                    .unwrap_or_default();
                inner.polled.push((waiter, results));
                inner.sooner.notify_one();
            }
            Completion::Respond {
                output,
                request,
                reader,
                ..
            } => {
                // A request waiter is consumed by its response.
                Self::detach_locked(inner, waiter);
                let results = Self::remove_locked(inner, waiter)
                    .map(|mut w| std::mem::take(&mut w.results))
                    .unwrap_or_default();
                let pending: Vec<(String, String, i64)> = results
                    .iter()
                    .filter(|(_, result)| result["pending"] == true)
                    .filter_map(|(text, _)| match Handle::parse(text) {
                        Ok(Handle::Message { bot, message: turn }) => {
                            Some((text.clone(), bot, turn))
                        }
                        _ => None,
                    })
                    .collect();
                if pending.is_empty() {
                    respond(&output, request, results);
                    return;
                }
                // Pending turns are read in one job on the reader, off the
                // registry lock, as `wait` reports a turn: one that finished
                // meanwhile answers with its outcome, one that vanished stays
                // pending, and a failed read says so for each.
                while inner.reads.try_join_next().is_some() {}
                inner.reads.spawn(async move {
                    let mut results = results;
                    let texts: Vec<String> =
                        pending.iter().map(|(text, ..)| text.clone()).collect();
                    let answers = reader
                        .read("turn_answers", move |db| {
                            Ok(pending
                                .into_iter()
                                .filter_map(|(text, bot, turn)| match db.turn_answer(&bot, turn) {
                                    Ok(answer) => Some((text, answer)),
                                    Err(error) if error.code == "turn_not_found" => None,
                                    Err(error) => Some((text, failed(&error))),
                                })
                                .collect::<Vec<_>>())
                        })
                        .await
                        .unwrap_or_else(|error| {
                            texts
                                .into_iter()
                                .map(|text| (text, failed(&error)))
                                .collect()
                        });
                    for (text, answer) in answers {
                        results.insert(text, Arc::new(answer));
                    }
                    respond(&output, request, results);
                });
            }
        }
    }

    /// Register a waiter, then settle handles that already resolved.
    /// Notifications arriving after registration reach the resolvers; those
    /// before it are found in the store here. Parked turns register only
    /// after their `waiting` row is durable.
    pub async fn attach(
        &self,
        store: &Store,
        waiter: Waiter,
        handles: &[String],
        deadline_ms: Option<u64>,
        any: bool,
        completion: Completion,
    ) {
        let generation = self.register(waiter, handles, any, completion);
        let stored = self.settle_held(waiter, generation, handles);
        (self.settle_stored(&store.reader(), None, waiter, generation, stored)).await;
        self.settle_deadline(waiter, generation, handles, deadline_ms);
    }

    /// The first step of `attach`: `waiter` registered for `handles`, so
    /// any result told from now on reaches it. Answers the registration's
    /// generation, for the steps after.
    pub fn register(
        &self,
        waiter: Waiter,
        handles: &[String],
        any: bool,
        completion: Completion,
    ) -> u64 {
        let parsed: Vec<Result<Handle>> = handles.iter().map(|h| Handle::parse(h)).collect();
        {
            let mut inner = self.inner.lock().unwrap();
            inner.next_generation += 1;
            let generation = inner.next_generation;
            // A waiter attached again lets go of what it held before.
            Self::detach_locked(&mut inner, waiter);
            Self::remove_locked(&mut inner, waiter);
            // Track every input, including an invalid handle restored from
            // storage, so an error resolves it instead of stranding the wait.
            let remaining = handles.iter().cloned().collect();
            if let Completion::Respond { session, .. } = completion {
                inner.by_session.entry(session).or_default().insert(waiter);
            }
            for handle in parsed.iter().flatten() {
                match handle {
                    Handle::Message { bot, message: turn } => {
                        let key = (bot.clone(), *turn);
                        inner.by_turn.entry(key).or_default().insert(waiter);
                    }
                    Handle::Process(id) => {
                        inner.by_process.entry(*id).or_default().insert(waiter);
                    }
                }
            }
            inner.waiters.insert(
                waiter,
                Waiting {
                    generation,
                    any,
                    remaining,
                    results: BTreeMap::new(),
                    completion,
                    deadline: None,
                },
            );
            generation
        }
    }

    /// Whether `waiter` is still registered as `generation`: not answered,
    /// expired, let go with its session, or registered again since.
    pub(super) fn registered(&self, waiter: Waiter, generation: u64) -> bool {
        (self.inner.lock().unwrap().waiters.get(&waiter))
            .is_some_and(|w| w.generation == generation)
    }

    /// Resolve `handle` for `waiter` while it is still registered as
    /// `generation`.
    fn settle_one(
        &self,
        waiter: Waiter,
        generation: u64,
        handle: &str,
        result: Arc<Value>,
        durable: bool,
    ) {
        let mut inner = self.inner.lock().unwrap();
        if inner
            .waiters
            .get(&waiter)
            .is_some_and(|w| w.generation == generation)
        {
            Self::resolve_locked(&mut inner, &self.resume, waiter, handle, result, durable);
        }
    }

    /// The second step of `attach`: what the registry holds for `handles`
    /// settled with no read, a retained result or a handle that does not
    /// parse. Answers the handles left, whose results only the store has.
    pub fn settle_held(&self, waiter: Waiter, generation: u64, handles: &[String]) -> Vec<String> {
        let mut stored = Vec::new();
        for text in handles {
            match self.held(text) {
                Some((result, durable)) => {
                    self.settle_one(waiter, generation, text, result, durable)
                }
                None => stored.push(text.clone()),
            }
        }
        stored
    }

    /// The third step of `attach`: the results the store has for `handles`,
    /// read [`LOOKUP_BATCH`] to a job on `reader`, each job holding one of
    /// `seats` while it reads when they are given. Before each it checks
    /// the waiter is still registered: one answered by another handle, as
    /// `any` is, or let go with its session reads nothing more. Off the run
    /// loop it holds nothing up, however long the reads take, and it holds
    /// no seat once they end.
    pub async fn settle_stored(
        &self,
        reader: &Reader,
        seats: Option<&super::lane::Seats>,
        waiter: Waiter,
        generation: u64,
        handles: Vec<String>,
    ) {
        for batch in handles.chunks(LOOKUP_BATCH) {
            if !self.registered(waiter, generation) {
                return;
            }
            let seat = match seats {
                Some(seats) => Some(seats.take().await),
                None => None,
            };
            for (text, found) in self.stored(reader, batch.to_vec()).await {
                if let Some((result, durable)) = found {
                    self.settle_one(waiter, generation, &text, result, durable);
                }
            }
            drop(seat);
        }
    }

    /// The last step of `attach`: the deadline put on the schedule for the
    /// waiter registered as `generation`, or the wait ended now when it
    /// has passed, or when there are no handles.
    pub fn settle_deadline(
        &self,
        waiter: Waiter,
        generation: u64,
        handles: &[String],
        deadline_ms: Option<u64>,
    ) {
        let mut inner = self.inner.lock().unwrap();
        if handles.is_empty() {
            if inner.waiters.contains_key(&waiter) {
                Self::complete_locked(&mut inner, &self.resume, waiter);
            }
            return;
        }
        let Some(deadline) = deadline_ms else {
            return;
        };
        let Some(waiting) = inner.waiters.get_mut(&waiter) else {
            return;
        };
        if waiting.generation != generation || waiting.remaining.is_empty() {
            return;
        }
        if deadline <= now_ms() {
            // Polls inspect every handle above, then return pending results
            // without waiting for the schedule.
            Self::expire_locked(&mut inner, &self.resume, waiter);
            return;
        }
        waiting.deadline = Some(deadline);
        Self::schedule_locked(
            &mut inner,
            &self.sooner,
            deadline,
            Due::Wait(waiter, generation),
        );
    }

    /// A handle's result if the registry has it with no read: retained
    /// here, or a failure when it does not parse. The flag says whether it
    /// is durable rather than an error.
    fn held(&self, text: &str) -> Option<(Arc<Value>, bool)> {
        let retained = (self.inner.lock().unwrap().retained.get(text)).map(|r| r.value.clone());
        if let Some(retained) = retained {
            return Some((retained, true));
        }
        (Handle::parse(text).err()).map(|error| (Arc::new(failed(&error)), false))
    }

    /// The results the store has for `handles`, in one read on a reader,
    /// which sees every commit made before the read: one told here before
    /// the waiter was registered is in it, and one told after reaches the
    /// waiter, so the writer's queue is never waited on. `None` for one
    /// still pending.
    async fn stored(
        &self,
        reader: &Reader,
        handles: Vec<String>,
    ) -> Vec<(String, Option<(Arc<Value>, bool)>)> {
        let asked = handles.clone();
        let read = reader
            .read("wait_lookup", move |db| {
                Ok(handles
                    .into_iter()
                    .map(|text| {
                        let found = match Handle::parse(&text) {
                            Err(error) => Some((failed(&error), false)),
                            Ok(Handle::Message { bot, message: turn }) => {
                                match db.turn_answer(&bot, turn) {
                                    Ok(answer) if answer["pending"] == true => None,
                                    Ok(answer) => {
                                        let durable = answer["pruned"] != true;
                                        Some((answer, durable))
                                    }
                                    Err(error) => Some((failed(&error), false)),
                                }
                            }
                            Ok(Handle::Process(id)) => match db.process_result(id) {
                                Ok(None) => Some((
                                    json!({"error":"unknown_handle","detail":format!("no command {id}")}),
                                    false,
                                )),
                                Ok(Some((_, Some(result)))) => Some((result, true)),
                                Ok(Some((_, None))) => None,
                                Err(error) => Some((failed(&error), false)),
                            },
                        };
                        (text, found.map(|(value, durable)| (Arc::new(value), durable)))
                    })
                    .collect::<Vec<_>>())
            })
            .await;
        read.unwrap_or_else(|error| {
            let failure = Arc::new(failed(&error));
            asked
                .into_iter()
                .map(|text| (text, Some((failure.clone(), false))))
                .collect()
        })
    }

    /// Consume a parked turn's results when it resumes early, before every
    /// handle resolved: those the registry has not seen yet are read from
    /// the store, and the rest are reported pending.
    pub async fn take_settled(
        &self,
        store: &Store,
        turn: i64,
        handles: &[String],
    ) -> BTreeMap<String, Arc<Value>> {
        let mut results = self.take(turn);
        let mut unseen = Vec::new();
        for handle in handles {
            if !results.contains_key(handle) {
                match self.held(handle) {
                    Some((result, _)) => {
                        results.insert(handle.clone(), result);
                    }
                    None => unseen.push(handle.clone()),
                }
            }
        }
        for batch in unseen.chunks(LOOKUP_BATCH) {
            for (handle, found) in self.stored(&store.reader(), batch.to_vec()).await {
                let result = found.map_or_else(|| Arc::new(json!({"pending":true})), |(r, _)| r);
                results.insert(handle, result);
            }
        }
        results
    }

    /// A request waiter for a client's `wait` op.
    pub fn request_waiter(&self) -> Waiter {
        let mut inner = self.inner.lock().unwrap();
        inner.next_request += 1;
        Waiter::Request(inner.next_request)
    }

    /// Report unresolved handles as pending and complete the waiter.
    fn expire_locked(
        inner: &mut Inner,
        resume: &mpsc::UnboundedSender<(String, i64, WakeFor)>,
        waiter: Waiter,
    ) {
        let Some(waiting) = inner.waiters.get_mut(&waiter) else {
            return;
        };
        if waiting.remaining.is_empty() {
            return;
        }
        Self::pend_remaining(waiting);
        Self::complete_locked(inner, resume, waiter);
    }

    /// Registry size for `stats`: live waiters and retained outcomes.
    pub fn stats(&self) -> (usize, usize) {
        let inner = self.inner.lock().unwrap();
        (inner.waiters.len(), inner.retained.len())
    }

    /// Resume a parked turn whose wake-up is not a handle: a verdict for
    /// the call it parked on. The service checks it is still parked there.
    pub fn wake(&self, bot: String, turn: i64) {
        let _ = self.resume.send((bot, turn, WakeFor::Signal));
    }

    pub fn steer(&self, bot: String, turn: i64) {
        let _ = self.resume.send((bot, turn, WakeFor::Steer));
    }
    /// Consume a parked turn's results when it resumes.
    pub fn take(&self, turn: i64) -> BTreeMap<String, Arc<Value>> {
        let mut inner = self.inner.lock().unwrap();
        Self::detach_locked(&mut inner, Waiter::Turn(turn));
        Self::remove_locked(&mut inner, Waiter::Turn(turn))
            .map(|mut w| std::mem::take(&mut w.results))
            .unwrap_or_default()
    }

    /// Drop a waiter's registration: interrupts, or a session closing.
    pub fn forget(&self, waiter: Waiter) {
        let mut inner = self.inner.lock().unwrap();
        let resume = inner.remove_capture(waiter)
            && inner.disk_cursor.is_some()
            && inner.disk_devices.len() < self.disk_width;
        Self::detach_locked(&mut inner, waiter);
        Self::remove_locked(&mut inner, waiter);
        drop(inner);
        if resume {
            self.disk_changed();
        }
    }

    /// Sessions own only their still-pending requests, not a history of waits.
    pub fn close_session(&self, session: u64) {
        let mut inner = self.inner.lock().unwrap();
        let waiters = inner.by_session.remove(&session).unwrap_or_default();
        for waiter in waiters {
            Self::detach_locked(&mut inner, waiter);
            Self::remove_locked(&mut inner, waiter);
        }
    }

    /// Answer every client's `wait` now, as its deadline would: what is
    /// still pending is reported as it stands, a turn the daemon parked as
    /// it stops included, which goes on only at the next start.
    pub fn expire_requests(&self) {
        let mut inner = self.inner.lock().unwrap();
        let requests: Vec<Waiter> = (inner.waiters.keys())
            .filter(|waiter| matches!(waiter, Waiter::Request(_)))
            .copied()
            .collect();
        for waiter in requests {
            Self::expire_locked(&mut inner, &self.resume, waiter);
        }
    }

    /// Release session outputs and stop deadlines before the stdout worker
    /// is joined. Background completions may retain this registry afterward.
    /// Drop every waiter, and hand back the answers still reading, for the
    /// caller to let finish or end before closing their outputs.
    pub fn shutdown(&self) -> tokio::task::JoinSet<()> {
        let mut inner = self.inner.lock().unwrap();
        inner.waiters.clear();
        inner.schedule.clear();
        inner.lapses.clear();
        inner.stepped.clear();
        inner.polled.clear();
        inner.by_turn.clear();
        inner.by_process.clear();
        inner.by_session.clear();
        inner.retained.clear();
        inner.disk_cursor = None;
        let reads = std::mem::take(&mut inner.reads);
        // Revoke producers while locked, but never close a grant here.
        let captures = std::mem::take(&mut inner.captures);
        drop(inner);
        drop(captures);
        reads
    }

    /// Release what a waiter holds: its share of retained results, and its
    /// place under each of its own handles, resolved or not. Its handles are
    /// those still remaining and those with results, which together are
    /// every one it attached with.
    fn detach_locked(inner: &mut Inner, waiter: Waiter) {
        let Some(waiting) = inner.waiters.get(&waiter) else {
            return;
        };
        for (handle, value) in &waiting.results {
            if let Some(retained) = inner.retained.get_mut(handle)
                && Arc::ptr_eq(&retained.value, value)
            {
                retained.waiters -= 1;
                if retained.waiters == 0 {
                    inner.retained.remove(handle);
                }
            }
        }
        let handles = waiting.remaining.iter().chain(waiting.results.keys());
        for handle in handles.filter_map(|text| Handle::parse(text).ok()) {
            match handle {
                Handle::Message { bot, message: turn } => {
                    unlist(&mut inner.by_turn, (bot, turn), waiter)
                }
                Handle::Process(id) => unlist(&mut inner.by_process, id, waiter),
            }
        }
    }
}

/// Take `waiter` off the list under `key`, and the list once it is empty.
fn unlist<K: std::hash::Hash + Eq>(lists: &mut HashMap<K, Waiters>, key: K, waiter: Waiter) {
    if let std::collections::hash_map::Entry::Occupied(mut list) = lists.entry(key) {
        list.get_mut().remove(&waiter);
        if list.get().is_empty() {
            list.remove();
        }
    }
}

/// A handle's result when reading it failed.
fn failed(error: &agent_runtime::Error) -> Value {
    json!({"error":error.code,"detail":error.detail})
}

fn respond(output: &Output, request: Value, results: BTreeMap<String, Arc<Value>>) {
    if output
        .try_respond(request, Ok(wait_result(results)))
        .is_err()
    {
        output.close();
    }
}

/// The shape a wait produces, for tool results and `wait` responses alike.
pub fn wait_result(results: BTreeMap<String, Arc<Value>>) -> Value {
    let results: BTreeMap<String, Value> = results
        .into_iter()
        .map(|(handle, value)| {
            (
                handle,
                Arc::try_unwrap(value).unwrap_or_else(|v| (*v).clone()),
            )
        })
        .collect();
    let pending: Vec<&String> = results
        .iter()
        .filter(|(_, v)| v["pending"] == true)
        .map(|(h, _)| h)
        .collect();
    json!({"results":results,"pending":pending})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn any_mode_completes_on_the_first_result_and_pends_the_rest() {
        let dir = std::env::temp_dir().join(format!("agent-any-wait-test-{}", std::process::id()));
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let handles = Handles::new(mpsc::unbounded_channel().0);
        let (output, _worker) = Output::stdout();
        {
            let mut inner = handles.inner.lock().unwrap();
            inner.waiters.insert(
                Waiter::Request(1),
                Waiting {
                    generation: 1,
                    any: true,
                    remaining: ["proc:1".into(), "proc:2".into()].into(),
                    results: BTreeMap::new(),
                    completion: Completion::Respond {
                        session: 7,
                        output,
                        request: json!(1),
                        reader: store.reader(),
                    },
                    deadline: None,
                },
            );
            inner.by_process.insert(2, [Waiter::Request(1)].into());
            inner.by_process.insert(1, [Waiter::Request(1)].into());
        }
        handles.process_finished(2, json!({"exit_code":0}));
        {
            let inner = handles.inner.lock().unwrap();
            // Consumed by its response, with nothing left registered.
            assert!(inner.waiters.is_empty());
            assert!(inner.by_process.is_empty());
        }
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn shutdown_ends_an_answer_still_reading() {
        use tokio::io::AsyncReadExt;
        let dir = std::env::temp_dir().join(format!("agent-wait-read-test-{}", std::process::id()));
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let handles = Handles::new(mpsc::unbounded_channel().0);
        let (writer, mut written) = tokio::io::duplex(65536);
        {
            let mut inner = handles.inner.lock().unwrap();
            inner.waiters.insert(
                Waiter::Request(1),
                Waiting {
                    generation: 1,
                    any: true,
                    remaining: ["proc:2".into()].into(),
                    results: BTreeMap::from([(
                        "Bob/1".to_string(),
                        Arc::new(json!({"pending":true})),
                    )]),
                    completion: Completion::Respond {
                        session: 7,
                        output: Output::writer(writer),
                        request: json!(1),
                        reader: store.reader(),
                    },
                    deadline: None,
                },
            );
            inner.by_process.insert(2, [Waiter::Request(1)].into());
        }
        // The reader is busy, so the answer's read of its pending turn waits.
        let (started, busy) = std::sync::mpsc::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let reader = store.reader();
        let holder = tokio::spawn(async move {
            reader
                .read("hold", move |_| {
                    started.send(()).unwrap();
                    let _ = held.recv();
                    Ok(())
                })
                .await
        });
        while busy.try_recv().is_err() {
            tokio::task::yield_now().await;
        }
        handles.process_finished(2, json!({"exit_code":0}));
        let mut reads = handles.shutdown();
        assert_eq!(reads.len(), 1);
        // Ended, it drops the session's output, so the output closes.
        reads.shutdown().await;
        let mut bytes = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            written.read_to_end(&mut bytes),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(bytes.is_empty());
        release.send(()).unwrap();
        holder.await.unwrap().unwrap();
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn disk_expiry_does_not_await_a_blocked_sample_or_a_later_deadline() {
        let handles = Handles::new(mpsc::unbounded_channel().0);
        handles.disk_changed();
        handles.take_due(u64::MAX);
        assert!(handles.take_launches().1);
        handles.disk_deadline(400);
        handles.disk_deadline(200);
        handles.disk_deadline(300);
        handles.take_due(199);
        assert!(!handles.take_launches().2);
        handles.take_due(200);
        let (_, launch, expire) = handles.take_launches();
        assert!(!launch && expire);
        assert!(handles.inner.lock().unwrap().disk_running);
        // Every expired head may signal without spawning another expiry.
        for _ in 0..256 {
            handles.disk_deadline(0);
        }
        assert!(handles.take_due(300).is_empty());
        assert!(!handles.take_launches().2);
        handles.disk_expiry_checked(None);
        assert!(handles.take_due(300).is_empty());
        assert!(handles.take_launches().2);
    }

    #[test]
    fn expiry_does_not_return_a_capture_lane_or_accept_a_late_result() {
        let mut h = Handles::new(mpsc::unbounded_channel().0);
        h.disk_width = 2;
        let w = h.request_waiter();
        h.prepare_disk(w, 1, Some(100), false).unwrap();
        let (first, mut worker) = h.next_capture().unwrap();
        assert_eq!(first, w);
        assert!(worker.pin_path(std::path::Path::new("/one")));
        let bad = h.request_waiter();
        let mut other = h.prepare_disk(bad, 2, None, true).unwrap().unwrap();
        assert!(!other.pin_path(std::path::Path::new("/one/.")));
        assert!(h.prepare_disk(h.request_waiter(), 3, None, true).is_err());
        h.forget(bad);
        drop(other);
        assert!(h.take_due(100).is_empty());
        let mut events = h.take_captures();
        assert_eq!(events.len(), 1);
        assert!(matches!(events.pop(), Some((id, None)) if id == w));
        assert!(h.probe(1, None).unwrap().is_none());
        assert!(h.probe(2, None).unwrap().is_some());
        worker.finish_capture(w, Err(agent_runtime::Error::new("late")));
        assert!(h.take_captures().is_empty());
        assert!(h.probe(1, None).unwrap().is_some());
    }

    #[test]
    fn saturated_capture_fifo_and_sweep_share_the_next_free_lane() {
        let mut h = Handles::new(mpsc::unbounded_channel().0);
        h.disk_width = 2;
        let slow = h.probe(1, None).unwrap().unwrap();
        let busy = h.probe(2, None).unwrap().unwrap();
        for _ in 0..256 {
            h.prepare_disk(h.request_waiter(), 1, Some(1000), false)
                .unwrap();
        }
        let a = h.request_waiter();
        let b = h.request_waiter();
        let c = h.request_waiter();
        for (w, d) in [(a, 2), (b, 2), (c, 3)] {
            h.prepare_disk(w, d, Some(2000), false).unwrap();
        }
        assert!(h.next_capture().is_none());
        assert!(h.probe(4, Some((4, 5))).is_err());
        drop(busy);
        let (id, capture) = h.next_capture().unwrap();
        assert_eq!(id, a);
        assert!(h.prepare_disk(h.request_waiter(), 2, None, true).is_err());
        h.forget(a);
        drop(capture);
        assert!(h.next_capture().is_none());
        assert_eq!(h.disk_cursor(), Some((4, 5)));
        let sweep = h.probe(4, Some((4, 5))).unwrap().unwrap();
        assert!(h.next_capture().is_none());
        drop(sweep);
        for expected in [b, c] {
            let (id, worker) = h.next_capture().unwrap();
            assert_eq!(id, expected);
            h.forget(id);
            drop(worker);
        }
        for _ in 0..2 {
            h.take_due(1000);
            assert_eq!(h.take_captures().len(), 128);
        }
        drop(slow);
        assert!(h.next_capture().is_none());
    }

    #[test]
    fn an_expired_yield_does_not_strand_a_sweep_behind_a_hung_worker() {
        let mut h = Handles::new(mpsc::unbounded_channel().0);
        h.disk_width = 2;
        let slow = h.probe(1, None).unwrap().unwrap();
        let first = h.request_waiter();
        h.prepare_disk(first, 2, Some(20), false).unwrap();
        // A sweep leaves the last free lane for a waiting preparation.
        assert!(h.probe(3, Some((3, 9))).is_err());
        h.disk_checked(None);
        h.take_due(20);
        assert!(h.next_capture().is_none());
        h.take_due(u64::MAX);
        assert!(h.take_launches().1);
        assert_eq!(h.disk_cursor(), Some((3, 9)));
        assert!(h.probe(3, Some((3, 9))).unwrap().is_some());
        drop(slow);
    }

    #[test]
    fn a_sweep_skipped_by_capture_gets_the_next_place_before_its_followers() {
        let h = Handles::new(mpsc::unbounded_channel().0);
        let w = h.request_waiter();
        let lane = h.prepare_disk(w, 1, None, true).unwrap().unwrap();
        let next = h.request_waiter();
        h.prepare_disk(next, 1, Some(900), false).unwrap();
        for _ in 0..3 {
            assert!(h.probe(1, Some((1, 9))).unwrap().is_none());
        }
        h.forget(w);
        drop(lane);
        assert!(h.next_capture().is_none());
        let mut handoffs = h.take_handoffs();
        assert_eq!(handoffs.len(), 1);
        let (d, sweep) = handoffs.pop().unwrap();
        assert_eq!(d, 1);
        assert!(h.next_capture().is_none());
        drop(sweep);
        let (got, lane) = h.next_capture().unwrap();
        assert_eq!(got, next);
        h.forget(got);
        drop(lane);
    }

    #[test]
    fn a_busy_device_cannot_stall_a_later_page_or_admit_a_duplicate() {
        let mut handles = Handles::new(mpsc::unbounded_channel().0);
        handles.disk_width = 2;
        let slow = handles.probe(1, None).unwrap().unwrap();
        // Pause/expiry never releases the worker before its syscall returns.
        assert!(handles.probe(1, None).unwrap().is_none());
        for id in 2..=2 * agent_runtime::store::PROCESSES_PAGE {
            let healthy = handles.probe(id, None).unwrap().unwrap();
            let resume = (id, 400);
            assert!(handles.probe(id + 1, Some(resume)).is_err());
            assert!(handles.take_due(u64::MAX).is_empty());
            assert!(!handles.take_launches().1);
            drop(healthy);
            assert!(handles.take_due(u64::MAX).is_empty());
            assert!(handles.take_launches().1);
            assert_eq!(handles.disk_cursor(), Some(resume));
            handles.disk_checked(None);
        }
        assert!(handles.probe(1, None).unwrap().is_none());
        drop(slow);
        assert!(handles.probe(1, None).unwrap().is_some());
    }

    #[test]
    fn a_close_while_expiry_runs_beats_its_stale_reply() {
        let handles = Handles::new(mpsc::unbounded_channel().0);
        handles.disk_deadline(100);
        assert!(handles.take_due(100).is_empty());
        assert!(handles.take_launches().2);
        // No deadline in memory: the writer has read 900, but its reply
        // hasn't arrived. The close now sees a revoked wait in the store.
        handles.disk_deadline(0);
        handles.disk_expiry_checked(Some(900));
        assert!(handles.take_due(100).is_empty());
        assert!(handles.take_launches().2);
    }

    #[test]
    fn disk_arrivals_coalesce_even_during_the_last_sweep() {
        let handles = Handles::new(mpsc::unbounded_channel().0);
        for _ in 0..256 {
            handles.disk_changed();
        }
        assert_eq!(handles.inner.lock().unwrap().schedule.len(), 1);
        assert!(handles.take_due(u64::MAX).is_empty());
        assert!(handles.take_launches().1);
        for _ in 0..256 {
            handles.disk_changed();
        }
        assert!(handles.inner.lock().unwrap().schedule.is_empty());
        handles.disk_checked(None);
        assert_eq!(handles.inner.lock().unwrap().schedule.len(), 1);
        assert!(handles.take_due(u64::MAX).is_empty());
        assert!(handles.take_launches().1);
        handles.disk_checked(None);
        assert!(handles.inner.lock().unwrap().schedule.is_empty());
    }

    #[tokio::test]
    async fn every_deadline_is_one_entry_on_the_schedule_and_none_outlives_its_waiter() {
        let (resume, mut resumed) = mpsc::unbounded_channel();
        let handles = Handles::new(resume);
        let waiting = |turn: i64, at: u64| Waiting {
            generation: turn as u64,
            any: false,
            remaining: ["proc:1".into()].into(),
            results: BTreeMap::new(),
            completion: Completion::Resume {
                bot: "Bob".into(),
                turn,
            },
            deadline: Some(at),
        };
        {
            let mut inner = handles.inner.lock().unwrap();
            for turn in [1, 2] {
                inner.waiters.insert(Waiter::Turn(turn), waiting(turn, 100));
                let due = Due::Wait(Waiter::Turn(turn), turn as u64);
                Handles::schedule_locked(&mut inner, &handles.sooner, 100, due);
            }
        }
        // A waiter that leaves takes its deadline with it.
        handles.forget(Waiter::Turn(2));
        assert_eq!(handles.inner.lock().unwrap().schedule.len(), 1);
        // A step's lapse moves rather than adds, and goes once it is due.
        handles.step_lapses(5, Some(50));
        handles.step_lapses(5, Some(90));
        handles.step_lapses(6, Some(70));
        handles.step_lapses(6, None);
        handles.stepped(7);
        // Something stepped: the run loop's sleep ends at once.
        handles.due().await;
        assert_eq!(handles.take_due(99), [5, 7]);
        assert_eq!(handles.inner.lock().unwrap().schedule.len(), 1);
        // The wait's deadline gives up on what is pending, and resumes it.
        assert!(handles.take_due(100).is_empty());
        assert_eq!(
            resumed.try_recv().unwrap(),
            ("Bob".into(), 1, WakeFor::Wait(1))
        );
        let inner = handles.inner.lock().unwrap();
        assert!(inner.schedule.is_empty() && inner.lapses.is_empty());
    }

    #[test]
    fn shared_results_are_released_when_waiters_leave() {
        let handles = Handles::new(mpsc::unbounded_channel().0);
        {
            let mut inner = handles.inner.lock().unwrap();
            for turn in [1, 2] {
                let waiter = Waiter::Turn(turn);
                inner.waiters.insert(
                    waiter,
                    Waiting {
                        generation: turn as u64,
                        any: false,
                        remaining: ["proc:1".into(), "proc:2".into()].into(),
                        results: BTreeMap::new(),
                        completion: Completion::Resume {
                            bot: turn.to_string(),
                            turn,
                        },
                        deadline: None,
                    },
                );
                for process in [1, 2] {
                    inner.by_process.entry(process).or_default().insert(waiter);
                }
            }
        }
        handles.process_finished(1, json!({"stdout":"x".repeat(128 * 1024)}));
        let weak = {
            let inner = handles.inner.lock().unwrap();
            let first = &inner.waiters[&Waiter::Turn(1)].results["proc:1"];
            let second = &inner.waiters[&Waiter::Turn(2)].results["proc:1"];
            assert!(Arc::ptr_eq(first, second));
            Arc::downgrade(first)
        };
        handles.forget(Waiter::Turn(1));
        assert!(weak.upgrade().is_some());
        handles.process_finished(2, json!({"stdout":"done"}));
        let result = wait_result(handles.take(2));
        assert_eq!(
            result["results"]["proc:1"]["stdout"]
                .as_str()
                .unwrap()
                .len(),
            128 * 1024
        );
        assert_eq!(result["pending"], json!([]));
        assert!(weak.upgrade().is_none());
        assert!(handles.inner.lock().unwrap().retained.is_empty());
    }

    /// `n` parked turns, each waiting on a command of its own and on a
    /// peer's turn.
    fn parked(n: i64) -> Handles {
        let handles = Handles::new(mpsc::unbounded_channel().0);
        let mut inner = handles.inner.lock().unwrap();
        for turn in 1..=n {
            let waiter = Waiter::Turn(turn);
            inner.waiters.insert(
                waiter,
                Waiting {
                    generation: turn as u64,
                    any: false,
                    remaining: [format!("proc:{turn}"), format!("Peer/{turn}")].into(),
                    results: BTreeMap::new(),
                    completion: Completion::Resume {
                        bot: format!("b{turn}"),
                        turn,
                    },
                    deadline: None,
                },
            );
            inner.by_process.entry(turn).or_default().insert(waiter);
            let peer = ("Peer".to_owned(), turn);
            inner.by_turn.entry(peer).or_default().insert(waiter);
        }
        drop(inner);
        handles
    }

    #[test]
    fn a_waiter_leaving_costs_the_same_however_many_others_wait() {
        // Each parked turn wakes on its command, then leaves, still
        // registered under the peer turn it no longer waits for.
        let wake_all = |n: i64| {
            let handles = parked(n);
            let started = std::time::Instant::now();
            for turn in 1..=n {
                handles.process_finished(turn, json!({"exit_code":0}));
                handles.take(turn);
            }
            let elapsed = started.elapsed();
            let inner = handles.inner.lock().unwrap();
            assert!(inner.waiters.is_empty() && inner.retained.is_empty());
            assert!(inner.by_turn.is_empty() && inner.by_process.is_empty());
            elapsed
        };
        let n = 8_000;
        let grew = crate::doubling::outgrows(|twice| wake_all(if twice { 2 * n } else { n }));
        assert_eq!(grew, None, "{n} waiters, then twice as many");
    }

    #[tokio::test]
    async fn a_closing_session_takes_its_own_waits_and_no_one_elses() {
        let dir =
            std::env::temp_dir().join(format!("agent-close-wait-test-{}", std::process::id()));
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let handles = parked(8_000);
        let (output, _worker) = Output::stdout();
        let request = |session| Completion::Respond {
            session,
            output: output.clone(),
            request: json!(session),
            reader: store.reader(),
        };
        // Two sessions wait on the same command, the first twice over.
        let (first, again, second) = (Waiter::Request(1), Waiter::Request(2), Waiter::Request(3));
        for (waiter, session) in [(first, 7), (again, 7), (second, 8)] {
            let handles_ = ["proc:9001".to_owned()];
            {
                let mut inner = handles.inner.lock().unwrap();
                inner.by_process.entry(9001).or_default().insert(waiter);
                inner.by_session.entry(session).or_default().insert(waiter);
                inner.waiters.insert(
                    waiter,
                    Waiting {
                        generation: 0,
                        any: false,
                        remaining: handles_.into_iter().collect(),
                        results: BTreeMap::new(),
                        completion: request(session),
                        deadline: None,
                    },
                );
            }
        }
        // Closing a session that waits on nothing leaves every waiter.
        handles.close_session(99);
        assert_eq!(handles.stats().0, 8_003);
        handles.close_session(7);
        {
            let inner = handles.inner.lock().unwrap();
            assert_eq!(inner.by_process[&9001], [second].into());
            assert!(!inner.by_session.contains_key(&7));
            assert_eq!(inner.waiters.len(), 8_001);
        }
        // Answered, the other session's request leaves with its listings.
        handles.process_finished(9001, json!({"exit_code":0}));
        {
            let inner = handles.inner.lock().unwrap();
            assert!(!inner.by_process.contains_key(&9001));
            assert!(inner.by_session.is_empty());
            assert_eq!(inner.waiters.len(), 8_000);
        }
        // However many turns are parked, closing sessions costs the same.
        let close_all = |n: i64| {
            let handles = parked(n);
            let started = std::time::Instant::now();
            for session in 0..n as u64 {
                handles.close_session(session);
            }
            started.elapsed()
        };
        let grew = crate::doubling::outgrows(|twice| close_all(if twice { 16_000 } else { 8_000 }));
        assert_eq!(grew, None);
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn many_waits_on_one_handle_each_leave_at_the_same_cost() {
        let dir =
            std::env::temp_dir().join(format!("agent-one-handle-test-{}", std::process::id()));
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        // One session sends `n` waits on one command, as a controller
        // pipelining them might, and as many parked turns wait on it too.
        let finish = |n: u64| {
            let handles = Handles::new(mpsc::unbounded_channel().0);
            let output = Output::writer(tokio::io::sink());
            {
                let mut inner = handles.inner.lock().unwrap();
                for id in 1..=n {
                    for (waiter, completion) in [
                        (
                            Waiter::Request(id),
                            Completion::Respond {
                                session: 7,
                                output: output.clone(),
                                request: json!(id),
                                reader: store.reader(),
                            },
                        ),
                        (
                            Waiter::Turn(id as i64),
                            Completion::Resume {
                                bot: "Bob".into(),
                                turn: id as i64,
                            },
                        ),
                    ] {
                        inner.by_process.entry(1).or_default().insert(waiter);
                        if let Waiter::Request(_) = waiter {
                            inner.by_session.entry(7).or_default().insert(waiter);
                        }
                        let remaining = ["proc:1".to_owned()].into();
                        inner.waiters.insert(
                            waiter,
                            Waiting {
                                generation: 0,
                                any: false,
                                remaining,
                                results: BTreeMap::new(),
                                completion,
                                deadline: None,
                            },
                        );
                    }
                }
            }
            let started = std::time::Instant::now();
            // Half the turns leave before it ends; the rest wake with the
            // requests, and leave.
            for turn in (1..=n as i64).step_by(2) {
                handles.forget(Waiter::Turn(turn));
            }
            handles.process_finished(1, json!({"exit_code":0}));
            for turn in (2..=n as i64).step_by(2) {
                handles.take(turn);
            }
            let elapsed = started.elapsed();
            let inner = handles.inner.lock().unwrap();
            assert!(inner.waiters.is_empty() && inner.by_session.is_empty());
            assert!(inner.by_process.is_empty() && inner.retained.is_empty());
            elapsed
        };
        let n = 8_000;
        let grew = crate::doubling::outgrows(|twice| finish(if twice { 2 * n } else { n }));
        assert_eq!(grew, None, "{n} waits on one handle, then twice as many");
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_waiter_attached_again_lets_go_of_what_it_held() {
        let dir = std::env::temp_dir().join(format!("agent-reattach-test-{}", std::process::id()));
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let handles = Handles::new(mpsc::unbounded_channel().0);
        {
            let mut inner = handles.inner.lock().unwrap();
            let waiter = Waiter::Turn(1);
            inner.waiters.insert(
                waiter,
                Waiting {
                    generation: 1,
                    any: false,
                    remaining: ["proc:1".into(), "proc:2".into()].into(),
                    results: BTreeMap::new(),
                    completion: Completion::Resume {
                        bot: "Bob".into(),
                        turn: 1,
                    },
                    deadline: None,
                },
            );
            for process in [1, 2] {
                inner.by_process.entry(process).or_default().insert(waiter);
            }
        }
        handles.process_finished(1, json!({"exit_code":0}));
        assert_eq!(handles.stats(), (1, 1));
        // Parked again on what it has no result for yet: its first wait's
        // listings and its share of the result it got go.
        let resume = Completion::Resume {
            bot: "Bob".into(),
            turn: 1,
        };
        handles
            .attach(
                &store,
                Waiter::Turn(1),
                &["Ann/5".into()],
                None,
                false,
                resume,
            )
            .await;
        {
            let inner = handles.inner.lock().unwrap();
            assert!(inner.by_process.is_empty() && inner.retained.is_empty());
        }
        handles.forget(Waiter::Turn(1));
        {
            let inner = handles.inner.lock().unwrap();
            assert!(inner.waiters.is_empty() && inner.by_turn.is_empty());
        }
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn handles_parse_and_print_round_trip() {
        assert_eq!(
            Handle::parse("Bob/3").unwrap(),
            Handle::Message {
                bot: "Bob".into(),
                message: 3
            }
        );
        assert_eq!(
            Handle::parse("shop.fix/48213").unwrap().to_string(),
            "shop.fix/48213"
        );
        assert_eq!(Handle::parse("proc:7").unwrap().to_string(), "proc:7");
        for bad in [
            "Bob",
            "/3",
            "Bob/0",
            "Bob/03",
            "turn:Bob/3",
            "proc:x",
            "proc:0",
            "job:1",
        ] {
            assert_eq!(Handle::parse(bad).unwrap_err().code, "invalid_handle");
        }
    }
}
