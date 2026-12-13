//! Daemon steps: a script's calls of its bot's own tools, which the daemon
//! decides, runs and records for the client answering the script's call
//! (`run_step`). A step is decided exactly as the same call from the model
//! would be ([`Bot::plan`]), against what its call captured at its first
//! step, and runs in the bot's sandbox and folder with what the turn's
//! commands get in their environment.
//!
//! The coordinator here owns every step from its asking to its reply. It
//! holds no active slot. A step waiting for a place is an entry in a line,
//! with no task and no timer; a task exists only while its tool runs.
//!
//! A parent captures once. Its children have their own identities and
//! may share a resource only after their actual plan permits it. An
//! exclusive at the head of a lane fences later work in that lane. A
//! process still takes its slot from the same fair pool as a model call;
//! one waiter stands for the line. No process is held awaiting approval.
use super::{
    Service, Stepping,
    handles::{Completion, Handle, Waiter},
    schedule::{Class, Credit, STEP_BYTES as MAX_STEP_BYTES},
    turn,
};
use agent_runtime::{
    Error, Result,
    codec::Part,
    fail_with,
    output::{self, Output},
    store::{
        ArtifactLines, Capture, ProcessKind, Resumed, Retained, StepAsk, StepOpened, Stepped, Store,
    },
    tools::{Outcome, POLL_YIELD_MS, Prepared, ReadSource, Slot},
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::Arc,
};
use tokio::{sync::oneshot, task::JoinSet};

/// Steps asked and not yet answered, daemon-wide.
const MAX_STEPS: usize = 65_536;
/// What a step holds besides its own words: its place in the maps.
const STEP_OVERHEAD: usize = 256;
/// Store jobs for steps (decisions and ends) at once, so a fleet's steps
/// share the store with every other bot's turns rather than fill its
/// queue: a few group commits' worth.
const STORE_WINDOW: usize = 64;
/// How long the line waits for the load gate before it looks again.
const LOAD_RETRY: std::time::Duration = std::time::Duration::from_millis(250);

type Parent = (i64, Arc<str>);
/// The generation is checked separately on every asynchronous callback.
pub(super) type Key = (i64, Arc<str>, Arc<str>);
fn parent(key: &Key) -> Parent {
    (key.0, key.1.clone())
}

#[derive(Default)]
struct Family {
    children: HashSet<Arc<str>>,
    lanes: [Wave; 3],
}

/// A capacity wait is polled by the run loop, without a task or timer.
type Waiting = futures_util::future::BoxFuture<'static, Option<(Key, u64, bool, Credit)>>;

/// Commands get one outstanding decision per lane. Reads of the same
/// class share decision commits after the first ungated verdict; every
/// child still requires its own allowance. The queue stops exactly
/// at a writer; a stream of later readers cannot push one back.
#[derive(Default)]
struct Wave {
    waiting: VecDeque<(Key, u64)>,
    active: usize,
    /// None while deciding, gated, or exclusive.
    shared: Option<Class>,
    /// A non-sharing verdict waits for earlier reads/commands to drain.
    fence: Option<(Key, u64, bool)>,
}

/// A line of steps, first come first served. A step stopped while in it
/// leaves its entry where it stands, passed over when the line reaches it,
/// so a stop costs nothing however long the line; once the passed-over
/// entries outnumber the live ones, the line is tidied in one sweep.
#[derive(Default)]
struct Queue {
    entries: VecDeque<(Key, u64)>,
    live: usize,
}

impl Queue {
    fn push(&mut self, key: Key, serial: u64) {
        self.entries.push_back((key, serial));
        self.live += 1;
    }

    /// One of its entries was stopped where it stands.
    fn left(&mut self, live: impl Fn(&(Key, u64)) -> bool) {
        self.live -= 1;
        if self.entries.len() > 2 * self.live + 64 {
            self.entries.retain(live);
        }
    }
}

/// The step coordinator's state, kept by the service.
#[derive(Default)]
pub(super) struct Steps {
    /// Every step asked and not yet answered, by its full ID.
    flights: HashMap<Key, Flight>,
    /// What each call captured at its first step, kept while it may ask
    /// for more: until it ends.
    captured: HashMap<Parent, Arc<Capture>>,
    /// Untimed reservations on the same resource lines direct rounds use.
    pub(super) admissions: futures_util::stream::FuturesUnordered<Waiting>,
    /// The live children of each call. No scan of other turns at stop.
    families: HashMap<Parent, Family>,
    waiting: usize,
    /// Nonsharing steps that can now run, after an earlier sibling.
    unblocked: VecDeque<(Key, u64, bool)>,
    /// The calls each session has a step in flight for, so its closing
    /// visits only its own.
    by_session: HashMap<u64, HashSet<Key>>,
    /// Steps waiting for their decision's store job.
    asking: Queue,
    /// Steps' store jobs under way, at most [`STORE_WINDOW`] decisions.
    storing: usize,
    /// Allowed steps waiting for a place.
    line: Queue,
    /// Bytes the steps in flight and their unsent replies hold.
    bytes: usize,
    /// Commands started and not ended.
    commands: usize,
    /// A process slot the line's waiter got, for the step at its front.
    spare: Option<Slot>,
    /// The line's waiter, while it stands in the semaphore's line.
    waiter: Option<tokio::task::AbortHandle>,
    /// The semaphore closed: no waiter stands again.
    slots_closed: bool,
    /// Each flight's number, so a job's result finds the flight it was for.
    serial: u64,
    /// The store jobs and tool runs under way.
    pub(super) jobs: JoinSet<(Key, u64, Done)>,
    /// Replies waiting for room in their session's queue.
    pub(super) sending: JoinSet<usize>,
    /// When to look at the line again, the load gate having held it.
    pub(super) retry_at: Option<tokio::time::Instant>,
    /// Steps counted since start, for `stats`.
    pub(super) ran: u64,
    pub(super) refused: u64,
    /// Steps whose terminal polls are parked, by their waiters.
    parked: HashMap<Waiter, (Key, u64)>,
}

/// One step, from its asking to its reply.
struct Flight {
    serial: u64,
    class: Class,
    width: usize,
    /// Admitted into a wave; a rejoin lookup has no effect and never is.
    admitted: bool,
    credit: Option<Credit>,
    session: u64,
    output: Output,
    request: Value,
    ask: StepAsk,
    /// Its tool and arguments read when it was asked, until it runs.
    prepared: Option<Prepared>,
    bytes: usize,
    state: State,
    /// Why it was stopped, once it was.
    stopped: Option<&'static str>,
    /// Its asker left: it runs on for as long as its call waits, told to
    /// no one until a client rejoins it (`rejoin_step`).
    orphaned: bool,
    /// Rejoined while its end was being kept, its reply perhaps framed for
    /// the asker before: told its end as the store keeps it instead.
    retold: bool,
}

impl Flight {
    fn new(
        session: u64,
        output: &Output,
        request: Value,
        ask: StepAsk,
        prepared: Option<Prepared>,
        state: State,
    ) -> Flight {
        let bytes = ask.arguments.len()
            + ask.call_id.len()
            + ask.step.len()
            + ask.bot.len()
            + STEP_OVERHEAD;
        Flight {
            serial: 0,
            class: prepared.as_ref().map_or(Class::Exclusive, Class::of),
            width: 1,
            admitted: false,
            credit: None,
            session,
            output: output.clone(),
            request,
            ask,
            prepared,
            bytes,
            state,
            stopped: None,
            orphaned: false,
            retold: false,
        }
    }
}

enum State {
    /// Waiting behind a conflicting sibling or for the parent capture.
    Waiting,
    /// Decided but unable to overlap the preceding wave.
    Fenced,
    Capacity(futures_util::future::AbortHandle),
    /// A completed rejoin lookup waits for room in the store window.
    Lookup,
    /// Waiting for room for its decision's store job.
    Asked,
    /// Its store job decides it.
    Deciding,
    /// On a gate, to run confined when `confined` once allowed.
    Gated {
        confined: bool,
    },
    /// Allowed and waiting for a place: a command when `command`, and
    /// one that runs with a process slot when `slot`.
    Lined {
        capture: Arc<Capture>,
        confined: bool,
        command: bool,
        slot: bool,
    },
    /// Running; the sender stops it.
    Running {
        stop: Option<oneshot::Sender<&'static str>>,
        command: bool,
    },
    /// A poll of a terminal past its hold, or a wait, parked as a turn's
    /// is: no task, no timer of its own, its deadline and its handles'
    /// ends on the handles' schedule under `waiter`.
    Parked {
        waiter: Waiter,
        parks: Parks,
    },
    /// Its end is with the store.
    Ending,
}

/// What a job brings back to the run loop.
pub(super) enum Done {
    Opened(Result<StepOpened>),
    Ran(Result<Outcome>),
    /// A poll or a wait to park until `deadline_ms`, if any, or its
    /// handles' ends.
    Parks {
        parks: Parks,
        deadline_ms: Option<u64>,
    },
    /// A parked poll's waiter registered; let go if its step went meanwhile.
    Attached(Waiter),
    /// Its end recorded, with its call's time running again when it was
    /// the last step that stopped it.
    Closed(Result<Answer>, Option<Resumed>),
    /// The line's waiter got a process slot, or none, the semaphore closed.
    Slot(Option<Slot>),
}

/// A step's reply: a value the session encodes, or a line already
/// encoded off the runtime thread.
pub(super) enum Answer {
    Value(Value),
    Line(output::Frame),
}

/// The key the line's waiter brings its slot back under: no call's.
fn waiter_key() -> Key {
    (i64::MIN, "".into(), "".into())
}

/// What a step's tool runs with: its sandbox, folder and environment.
struct Running {
    capture: Arc<Capture>,
    confined: bool,
    prepared: Prepared,
    slot: Option<Slot>,
    /// The pull cord as it was when the step was let start: a pause
    /// between then and its task's first poll still stops it.
    cord: agent_runtime::tools::Cord,
    turn: i64,
    id: String,
    /// Where a read of the bot's kept output pages it from.
    store: Store,
    /// What starts a background command and records its end, as a turn's.
    lifts: turn::Lifts,
    /// What an agent tool's step makes a new agent on, as its turn would.
    providers: Arc<HashMap<String, agent_runtime::provider::Provider>>,
}

impl Steps {
    /// Steps in flight, in line, and commands running, for `stats`.
    pub(super) fn counts(&self) -> Value {
        json!({"in_flight":self.flights.len(),"asked":self.asking.live + self.waiting,"in_line":self.line.live,
            "commands":self.commands,"bytes":self.bytes,"ran":self.ran,"refused":self.refused})
    }

    /// Make one candidate per lane eligible. The very first decision
    /// installs the parent's capture before any other decision uses it.
    fn release(&mut self, id: &Parent) {
        let Some(family) = self.families.get_mut(id) else {
            return;
        };
        let cold = !self.captured.contains_key(id);
        if cold && family.lanes.iter().any(|lane| lane.active > 0) {
            return;
        }
        for lane in &mut family.lanes {
            if lane.active == 1
                && let Some(ready) = lane.fence.take()
            {
                self.unblocked.push_back(ready);
                continue;
            }
            while let Some((key, serial)) = lane.waiting.front() {
                let Some(flight) = self.flights.get_mut(key).filter(|f| f.serial == *serial) else {
                    lane.waiting.pop_front();
                    continue;
                };
                if lane.active != 0
                    && (lane.shared != Some(flight.class) || lane.active >= flight.width)
                {
                    break;
                }
                let (key, serial) = lane.waiting.pop_front().expect("front");
                let read = matches!(lane.shared, Some(Class::History | Class::Read));
                lane.active += 1;
                // Consecutive reads of the same kind with the same
                // captured authority can submit decisions together.
                // Commands are ruled individually before inviting more.
                if !read {
                    lane.shared = None;
                }
                flight.admitted = true;
                flight.state = State::Asked;
                self.waiting -= 1;
                self.asking.push(key, serial);
                if cold {
                    return;
                }
                if !read {
                    break;
                }
            }
        }
    }

    /// A completed decision, verdict or close can be the last blocker
    /// even when stopped: other children could have arrived since then.
    fn take(&mut self, key: &Key) -> Option<Flight> {
        let flight = self.remove(key)?;
        if flight.admitted {
            self.release(&parent(key));
        }
        Some(flight)
    }

    /// During a bulk stop, remove queued children without inviting any
    /// more in the middle of the sweep. A selective stop releases after it.
    fn remove(&mut self, key: &Key) -> Option<Flight> {
        let flight = self.flights.remove(key)?;
        let id = parent(key);
        let family = self.families.get_mut(&id).expect("indexed flight");
        family.children.remove(&key.2);
        if flight.admitted {
            let lane = &mut family.lanes[flight.class.lane()];
            lane.active -= 1;
            if lane.active == 0 {
                lane.shared = None;
                lane.fence = None;
            }
        }
        if matches!(flight.state, State::Waiting) {
            self.waiting -= 1;
        }
        if family.children.is_empty() {
            self.families.remove(&id);
        }
        if let Some(keys) = self.by_session.get_mut(&flight.session) {
            keys.remove(key);
            if keys.is_empty() {
                self.by_session.remove(&flight.session);
            }
        }
        self.bytes -= flight.bytes;
        Some(flight)
    }

    /// Both a completed rejoin and a takeover of an already framed
    /// reply must read the answer under the shared decision window.
    fn lookup(&mut self, flight: Flight) -> Result<()> {
        let (key, serial) = self.fly(flight, 1)?;
        self.asking.push(key, serial);
        Ok(())
    }

    /// Admission bounds queued bytes and descriptors, not just the
    /// number currently executing. A busy sibling queues rather than fails.
    fn fly(&mut self, mut flight: Flight, wide: usize) -> Result<(Key, u64)> {
        let ask = &flight.ask;
        let key: Key = (
            ask.turn,
            ask.call_id.as_str().into(),
            ask.step.as_str().into(),
        );
        if let Some(flying) = self.flights.get(&key) {
            self.refused += 1;
            return Err(Error::with(
                "step_in_flight",
                format!("step {} of {} has not ended", flying.ask.step, ask.call_id),
            ));
        }
        if self.flights.len() >= MAX_STEPS || self.bytes + flight.bytes > MAX_STEP_BYTES {
            self.refused += 1;
            return Err(Error::with(
                "step_line_full",
                "the daemon holds as many daemon steps as it may; ask again once some end",
            )
            .facts(json!({"in_flight":self.flights.len(),"bytes":self.bytes})));
        }
        self.serial += 1;
        flight.serial = self.serial;
        self.bytes += flight.bytes;
        self.by_session
            .entry(flight.session)
            .or_default()
            .insert(key.clone());
        flight.width = wide;
        let id = parent(&key);
        let family = self.families.entry(id.clone()).or_default();
        family.children.insert(key.2.clone());
        if matches!(flight.state, State::Waiting) {
            self.waiting += 1;
            family.lanes[flight.class.lane()]
                .waiting
                .push_back((key.clone(), self.serial));
        }
        self.flights.insert(key.clone(), flight);
        self.release(&id);
        Ok((key, self.serial))
    }

    /// Whether `key`'s job result is for the flight there now.
    fn current(&self, key: &Key, serial: u64) -> bool {
        self.flights.get(key).is_some_and(|f| f.serial == serial)
    }

    /// Whether a line's entry is the flight there now, still `Asked`.
    fn asked(flights: &HashMap<Key, Flight>, (key, serial): &(Key, u64)) -> bool {
        flights
            .get(key)
            .is_some_and(|f| f.serial == *serial && matches!(f.state, State::Asked | State::Lookup))
    }

    /// Whether a line's entry is the flight there now, still `Lined`.
    fn lined(flights: &HashMap<Key, Flight>, (key, serial): &(Key, u64)) -> bool {
        flights
            .get(key)
            .is_some_and(|f| f.serial == *serial && matches!(f.state, State::Lined { .. }))
    }
}

/// A step's reply, sent now when its session has room, else from a task
/// that waits for room, its bytes counted until it is sent.
fn reply(steps: &mut Steps, flight: &Flight, result: Result<Value>) {
    if flight.orphaned {
        return;
    }
    respond(steps, flight.output.clone(), flight.request.clone(), result);
}

/// Answer `request` on `output`: at once, later within the daemon's bound
/// when the session lags, or past it by closing the session.
fn respond(steps: &mut Steps, output: Output, request: Value, result: Result<Value>) {
    match output.try_respond(request.clone(), result.clone()) {
        Err(error) if error.code == "output_lagged" => {
            let bytes = match &result {
                Ok(value) => agent_runtime::output::encoded_len(value).unwrap_or(0),
                Err(_) => 0,
            } + STEP_OVERHEAD;
            // Past the daemon's bound, a session that stopped reading is
            // closed, as a lagging follower is: EOF is the overload signal,
            // and each step's end is in the store already.
            if steps.bytes + bytes > MAX_STEP_BYTES {
                output.close();
                return;
            }
            steps.bytes += bytes;
            steps.sending.spawn(async move {
                let _ = output.respond(request, result).await;
                bytes
            });
        }
        _ => {}
    }
}

/// A step's reply already encoded as its line, sent as `reply` sends one.
fn send_line(steps: &mut Steps, flight: &Flight, frame: output::Frame) {
    if flight.orphaned {
        return;
    }
    let output = flight.output.clone();
    match output.try_send_frame(&frame) {
        Err(error) if error.code == "output_lagged" => {
            let bytes = frame.len() + STEP_OVERHEAD;
            if steps.bytes + bytes > MAX_STEP_BYTES {
                output.close();
                return;
            }
            steps.bytes += bytes;
            steps.sending.spawn(async move {
                let _ = output.send_frame(&frame).await;
                bytes
            });
        }
        _ => {}
    }
}

impl Service {
    /// Take a `run_step`: refused at once while the daemon is held, for
    /// a duplicate child or while the line is full; otherwise decided in a store job
    /// the run loop does not wait on, and answered once it ends.
    pub(super) fn run_step(
        &mut self,
        session: u64,
        output: &Output,
        request: Value,
        ask: StepAsk,
        prepared: Prepared,
    ) -> Result<Value> {
        if let Some(held) = self.held() {
            return fail_with(
                held,
                "no step runs while the daemon is held; ask again after resume",
            );
        }
        let wide = Class::of(&prepared).width(&self.store, &self.registry);
        self.steps.fly(
            Flight::new(
                session,
                output,
                request,
                ask,
                Some(prepared),
                State::Waiting,
            ),
            wide,
        )?;
        self.ask_steps();
        Err(Error::new("deferred"))
    }

    /// Take a `rejoin_step`: step `step` of `bot`'s call, which a client
    /// asked for and left, as a script run again after its tool host
    /// restarted asks for its step again. Still running, or waiting on its
    /// gate or for a place, it is this client's now, answered once it ends,
    /// and a client still waiting on it is told `step_rejoined`; ended, it
    /// is answered with how it ended, as its call keeps it.
    pub(super) fn rejoin_step(
        &mut self,
        session: u64,
        output: &Output,
        request: Value,
        ask: StepAsk,
    ) -> Result<Value> {
        let key: Key = (
            ask.turn,
            ask.call_id.as_str().into(),
            ask.step.as_str().into(),
        );
        let steps = &mut self.steps;
        if let Some(flight) = steps.flights.get_mut(&key)
            && flight.ask.bot == ask.bot
        {
            // Taken from whoever asked for it last, as one owner at a time
            // waits on a step: an asker still there is told so.
            let asker = std::mem::replace(&mut flight.output, output.clone());
            let asked = std::mem::replace(&mut flight.request, request);
            let left = std::mem::replace(&mut flight.session, session);
            let waiting = !std::mem::replace(&mut flight.orphaned, false);
            flight.retold = matches!(flight.state, State::Ending);
            if waiting {
                if let Some(keys) = steps.by_session.get_mut(&left) {
                    keys.remove(&key);
                    if keys.is_empty() {
                        steps.by_session.remove(&left);
                    }
                }
                let taken = Error::with("step_rejoined", "another request took up this step");
                respond(steps, asker, asked, Err(taken));
            }
            steps.by_session.entry(session).or_default().insert(key);
            return Err(Error::new("deferred"));
        }
        // Looking up a completed sibling takes no execution share, but it
        // does take a store seat. A wave of reconnects cannot spawn more
        // work than the normal shared decision window.
        steps.lookup(Flight::new(
            session,
            output,
            request,
            ask,
            None,
            State::Lookup,
        ))?;
        self.ask_steps();
        Err(Error::new("deferred"))
    }

    /// Start the decisions of asked steps while the store window has room.
    fn ask_steps(&mut self) {
        let steps = &mut self.steps;
        while steps.storing < STORE_WINDOW {
            let Some(entry) = steps.asking.entries.pop_front() else {
                return;
            };
            if !Steps::asked(&steps.flights, &entry) {
                continue;
            }
            steps.asking.live -= 1;
            let key = entry.0;
            let flight = steps.flights.get_mut(&key).expect("a flight");
            steps.storing += 1;
            if matches!(flight.state, State::Lookup) {
                flight.state = State::Ending;
                let (bot, turn, id, serial) = (
                    flight.ask.bot.clone(),
                    key.0,
                    flight.ask.id(),
                    flight.serial,
                );
                let store = self.store.clone();
                steps.jobs.spawn(async move {
                    let ended = store
                        .op("step_end", move |db| db.step_end(&bot, turn, &id))
                        .await
                        .map(Answer::Value);
                    (key, serial, Done::Closed(ended, None))
                });
                continue;
            }
            flight.state = State::Deciding;
            let (asked, serial) = (flight.ask.clone(), flight.serial);
            let captured = steps.captured.get(&parent(&key)).cloned();
            let store = self.store.clone();
            steps.jobs.spawn(async move {
                let mut asked = asked;
                // A later step of a call reads its links before it is
                // asked; the first, once its call is captured.
                if let Some(capture) = &captured {
                    learn_links(capture, &mut asked).await;
                }
                let open = |asked: StepAsk, captured| {
                    store.op("step_open", move |db| {
                        db.step_open(&asked, captured, handles_now())
                    })
                };
                let opened = match open(asked.clone(), captured).await {
                    Ok(StepOpened::Learn { capture }) => {
                        learn_links(&capture, &mut asked).await;
                        match open(asked, Some(capture)).await {
                            Ok(StepOpened::Learn { .. }) => Err(Error::with(
                                "invalid_step",
                                "the step's links could not be read",
                            )),
                            opened => opened,
                        }
                    }
                    opened => opened,
                };
                (key, serial, Done::Opened(opened))
            });
        }
    }

    /// What a step's job brought back.
    pub(super) fn step_done(&mut self, key: Key, serial: u64, done: Done) {
        if let Done::Attached(waiter) = done {
            if !self.steps.parked.contains_key(&waiter) {
                self.handles.forget(waiter);
            }
            return;
        }
        if let Done::Slot(slot) = done {
            self.steps.waiter = None;
            // A closed semaphore starts nothing more: no waiter again.
            self.steps.slots_closed = slot.is_none();
            self.steps.spare = slot;
            self.pump_steps();
            return;
        }
        if matches!(done, Done::Opened(_) | Done::Closed(..)) {
            self.steps.storing -= 1;
            self.ask_steps();
        }
        if !self.steps.current(&key, serial) {
            return;
        }
        match done {
            Done::Opened(opened) => self.step_opened(key, opened),
            Done::Ran(ran) => self.step_ran(key, ran),
            Done::Parks { parks, deadline_ms } => self.step_parks(key, parks, deadline_ms),
            Done::Closed(closed, resumed) => {
                if let Some(resumed) = resumed {
                    self.call_resumed(key.0, resumed);
                }
                let flight = self.steps.take(&key).expect("a flight");
                let closed = match flight.stopped {
                    Some(why) if closed.is_ok() => Err(stopped(why)),
                    _ => closed,
                };
                if flight.retold && !flight.orphaned && matches!(closed, Ok(Answer::Line(_))) {
                    // The encoded ID belongs to the previous session.
                    // Replace the flight just taken, with the same byte
                    // charge but no execution share. Count the answer once
                    // when the lookup returns, using the latest recipient.
                    let mut lookup = flight;
                    lookup.admitted = false;
                    lookup.retold = false;
                    lookup.state = State::Lookup;
                    self.steps
                        .lookup(lookup)
                        .expect("replacing a charged flight");
                } else {
                    self.steps.ran += 1;
                    match closed {
                        Ok(Answer::Line(frame)) => send_line(&mut self.steps, &flight, frame),
                        Ok(Answer::Value(value)) => reply(&mut self.steps, &flight, Ok(value)),
                        Err(error) => reply(&mut self.steps, &flight, Err(error)),
                    }
                }
                self.pump_steps();
            }
            // Taken up above, under no call's key.
            Done::Slot(_) | Done::Attached(_) => {}
        }
        self.ready_steps();
    }

    /// Call `turn`'s time runs again, its last running step ended: whoever
    /// waits on it is told, so its deadline is armed again.
    fn call_resumed(&mut self, turn: i64, resumed: Resumed) {
        if let Some(notify) = resumed.notify {
            notify.notify_one();
        }
        if let Some(bot) = resumed.wake {
            self.handles.wake(bot, turn);
        }
        if let Some(process) = resumed.lifted {
            self.check_lifted(vec![process]);
        }
    }

    fn step_opened(&mut self, key: Key, opened: Result<StepOpened>) {
        let capture = match &opened {
            Ok(
                StepOpened::Run { capture, .. }
                | StepOpened::Refused { capture, .. }
                | StepOpened::Pending { capture, .. },
            ) => Some(capture.clone()),
            // Taken up in the job that asked, never brought back here.
            Ok(StepOpened::Learn { .. }) | Err(_) => None,
        };
        // Kept for the call's next steps, unless this one was stopped
        // while it was decided: a call that ended meanwhile asks no more,
        // and nothing would let its capture go.
        let stopped = (self.steps.flights.get(&key)).is_some_and(|flight| flight.stopped.is_some());
        if let Some(capture) = capture
            && !stopped
        {
            self.steps.captured.entry(parent(&key)).or_insert(capture);
            self.steps.release(&parent(&key));
        }
        match opened {
            Ok(StepOpened::Run {
                capture,
                confined,
                may_overlap,
            }) => self.admit_step(key, capture, confined, may_overlap),
            Ok(StepOpened::Learn { .. }) => unreachable!("links are read in the job that asked"),
            Ok(StepOpened::Refused { reply: refused, .. }) => {
                let flight = self.steps.take(&key).expect("a flight");
                self.steps.ran += 1;
                reply(&mut self.steps, &flight, Ok(refused));
                self.pump_steps();
            }
            Ok(StepOpened::Pending {
                confined, stepped, ..
            }) => {
                let Stepped {
                    step:
                        agent_runtime::store::Step::Pending {
                            approval,
                            expires_ms,
                        },
                    notify,
                    wake,
                    ..
                } = stepped
                else {
                    unreachable!("a step put to a gate waits")
                };
                let flight = self.steps.flights.get_mut(&key).expect("a flight");
                flight.state = State::Gated { confined };
                self.handles.step_lapses(approval, expires_ms);
                if let Some(notify) = notify {
                    notify.notify_one();
                }
                if wake {
                    self.handles.wake(flight.ask.bot.clone(), key.0);
                }
                self.stepping.insert(
                    approval,
                    Stepping {
                        session: flight.session,
                        output: flight.output.clone(),
                        request: flight.request.clone(),
                        bot: flight.ask.bot.clone(),
                        turn: key.0,
                        id: flight.ask.id(),
                        gone: false,
                        checking: false,
                        again: false,
                        daemon: Some((key, flight.serial)),
                    },
                );
                // Its verdict may have come before it was registered here,
                // its notice then passed over: one look at what is stored.
                self.check_steps(vec![approval], false);
            }
            Err(error) => {
                // A call no longer waiting takes no more steps.
                // Another bot's asking of it, refused, leaves it be.
                let flight = self.steps.take(&key).expect("a flight");
                let owner = (self.steps.captured.get(&parent(&key)))
                    .is_none_or(|capture| capture.bot.name == flight.ask.bot);
                if owner
                    && matches!(
                        error.code.as_str(),
                        "no_pending_call"
                            | "call_already_answered"
                            | "stale_turn"
                            | "turn_not_found"
                    )
                {
                    self.steps.captured.remove(&parent(&key));
                }
                self.steps.refused += 1;
                reply(&mut self.steps, &flight, Err(error));
                self.pump_steps();
            }
        }
    }

    /// A gated daemon step decided: run once allowed, else answered with
    /// what its gates or its call's end made of it.
    pub(super) fn step_gated(&mut self, key: Key, serial: u64, decided: Result<Value>) {
        if !self.steps.current(&key, serial) {
            return;
        }
        let Some(flight) = self.steps.flights.get_mut(&key) else {
            return;
        };
        let State::Gated { confined, .. } = flight.state else {
            return;
        };
        let allowed = decided
            .as_ref()
            .is_ok_and(|decided| decided["decision"] == "allow");
        if allowed {
            let capture = self.steps.captured.get(&parent(&key)).cloned();
            match capture {
                Some(capture) => self.admit_step(key, capture, confined, false),
                None => {
                    flight.state = State::Ending;
                    self.close_step(key, Err(stopped("its call ended")));
                }
            }
            return;
        }
        let flight = self.steps.take(&key).expect("a flight");
        let result = decided.map(|mut decided| {
            let reason = decided["reason"].clone();
            decided["output"] =
                json!(json!({"error":"approval_denied","detail":reason}).to_string());
            decided["failed"] = json!(true);
            decided
        });
        let result = match flight.stopped {
            Some(why) => Err(stopped(why)),
            None => result,
        };
        self.steps.ran += 1;
        reply(&mut self.steps, &flight, result);
        self.pump_steps();
        self.ready_steps();
    }

    /// Only the daemon's plan and a prepared tool can open the wave.
    /// A later, gated command waits even if it got an early verdict.
    fn admit_step(&mut self, key: Key, capture: Arc<Capture>, confined: bool, may_overlap: bool) {
        let id = parent(&key);
        let flight = self.steps.flights.get_mut(&key).expect("a flight");
        let lane =
            &mut self.steps.families.get_mut(&id).expect("a family").lanes[flight.class.lane()];
        if flight.stopped.is_none() && may_overlap && flight.class.shared() {
            lane.shared = Some(flight.class);
            self.steps.release(&id);
        } else if flight.stopped.is_none() && lane.active > 1 {
            flight.state = State::Fenced;
            lane.fence = Some((key, flight.serial, confined));
            return;
        }
        self.share_step(key, capture, confined);
    }

    fn share_step(&mut self, key: Key, capture: Arc<Capture>, confined: bool) {
        let flight = self.steps.flights.get_mut(&key).expect("a flight");
        if flight.stopped.is_none() && flight.class.shared() {
            let mut request =
                self.handles
                    .admission
                    .request(flight.class, &flight.ask.bot, flight.width);
            match request.immediate() {
                Some(credit) => flight.credit = Some(credit),
                None => {
                    let (abort, registration) = futures_util::future::AbortHandle::new_pair();
                    flight.state = State::Capacity(abort);
                    let serial = flight.serial;
                    self.steps.admissions.push(Box::pin(async move {
                        let credit = futures_util::future::Abortable::new(request, registration)
                            .await
                            .ok()?;
                        Some((key, serial, confined, credit))
                    }));
                    return;
                }
            }
        }
        self.line_step(key, capture, confined);
    }

    pub(super) fn step_admitted(&mut self, ready: Option<(Key, u64, bool, Credit)>) {
        let Some((key, serial, confined, credit)) = ready else {
            return;
        };
        let Some(flight) = self.steps.flights.get_mut(&key) else {
            return;
        };
        if flight.serial != serial || !matches!(flight.state, State::Capacity(_)) {
            return;
        }
        let Some(capture) = self.steps.captured.get(&parent(&key)).cloned() else {
            self.stop_step(&key, "its call ended");
            return;
        };
        flight.credit = Some(credit);
        self.line_step(key, capture, confined);
    }

    fn ready_steps(&mut self) {
        while let Some((key, serial, confined)) = self.steps.unblocked.pop_front() {
            if self.steps.current(&key, serial)
                && matches!(self.steps.flights[&key].state, State::Fenced)
                && let Some(capture) = self.steps.captured.get(&parent(&key)).cloned()
            {
                self.share_step(key, capture, confined);
            }
        }
        self.ask_steps();
    }

    /// An allowed step, marked started, goes in line; one stopped while
    /// it was decided is closed so.
    fn line_step(&mut self, key: Key, capture: Arc<Capture>, confined: bool) {
        self.calls_ended();
        let held = self.held().map(|_| "the daemon was held before it started");
        let flight = self.steps.flights.get_mut(&key).expect("a flight");
        // An end delivered during a handoff closes a Capacity or Fenced
        // flight itself. Do not queue another store job for the same end.
        if matches!(flight.state, State::Ending) {
            return;
        }
        // Held, it is stopped as any stop does, and answers so.
        if flight.stopped.is_none() {
            flight.stopped = held;
        }
        if let Some(why) = flight.stopped {
            flight.state = State::Ending;
            self.close_step(key, Err(stopped(why)));
            return;
        }
        // A background command takes its place in the registry's own line
        // as it starts, as a turn's does, and holds nothing of the step's.
        let command = matches!(
            flight.prepared,
            Some(Prepared::Shell {
                background: false,
                ..
            })
        );
        // A confined change to files runs its sandbox's helper as a process.
        let writes = matches!(
            flight.prepared,
            Some(Prepared::Write { .. } | Prepared::Edit { .. } | Prepared::ApplyPatch(_))
        );
        let slot = command || (confined && writes);
        flight.state = State::Lined {
            capture,
            confined,
            command,
            slot,
        };
        // One that needs no process slot needs no place: it starts now,
        // never behind a command waiting for one.
        if !slot {
            self.start_step(key, None);
            return;
        }
        let serial = flight.serial;
        self.steps.line.push(key, serial);
        self.pump_steps();
    }

    /// Start steps from the line while places are free: first come, first
    /// served; one that runs with a process slot only once it has one in
    /// hand, and a command only while the load gate lets one start.
    pub(super) fn pump_steps(&mut self) {
        // A slot the waiter brought back and nothing takes goes back.
        let mut spare = self.steps.spare.take();
        if self.held().is_some() {
            return;
        }
        loop {
            // A call's end told by now stops its step before it can start.
            self.calls_ended();
            let Some(entry) = self.steps.line.entries.front() else {
                return;
            };
            if !Steps::lined(&self.steps.flights, entry) {
                self.steps.line.entries.pop_front();
                continue;
            }
            let flight = &self.steps.flights[&entry.0];
            let State::Lined { command, slot, .. } = flight.state else {
                unreachable!("a lined flight");
            };
            let slot = match slot {
                false => None,
                true => {
                    if command && !self.registry.admits() {
                        self.steps.retry_at = Some(tokio::time::Instant::now() + LOAD_RETRY);
                        return;
                    }
                    match spare.take().or_else(|| self.registry.try_slot()) {
                        Some(slot) => Some(slot),
                        None => {
                            self.await_slot();
                            return;
                        }
                    }
                }
            };
            let (key, _) = self.steps.line.entries.pop_front().expect("an entry");
            self.steps.line.live -= 1;
            self.start_step(key, slot);
        }
    }

    /// Start a lined step, with its process slot when it takes one.
    fn start_step(&mut self, key: Key, slot: Option<Slot>) {
        let flight = self.steps.flights.get_mut(&key).expect("a flight");
        let State::Lined {
            capture,
            confined,
            command,
            ..
        } = std::mem::replace(&mut flight.state, State::Ending)
        else {
            unreachable!("a lined flight");
        };
        let prepared = flight.prepared.take().expect("its tool");
        let (stop, stopping) = oneshot::channel();
        flight.state = State::Running {
            stop: Some(stop),
            command,
        };
        if command {
            self.steps.commands += 1;
        }
        let running = Running {
            capture,
            confined,
            prepared,
            slot,
            cord: self.registry.cord(),
            turn: key.0,
            id: flight.ask.id(),
            store: self.store.clone(),
            lifts: turn::Lifts {
                store: self.store.clone(),
                registry: self.registry.clone(),
                handles: self.handles.clone(),
                failures: self.background_failures.clone(),
            },
            providers: self.providers.clone(),
        };
        let (registry, serial) = (self.registry.clone(), flight.serial);
        self.steps.jobs.spawn(async move {
            let done = match run(registry, running, stopping).await {
                Ok(Ran::Parks { parks, deadline_ms }) => Done::Parks { parks, deadline_ms },
                Ok(Ran::Ended(outcome)) => Done::Ran(Ok(outcome)),
                Err(error) => Done::Ran(Err(error)),
            };
            (key, serial, done)
        });
    }

    /// Stand one waiter for the whole line in the semaphore's fair line,
    /// beside the turns' own commands, unless one stands there already.
    fn await_slot(&mut self) {
        if self.steps.waiter.is_some() || self.steps.slots_closed {
            return;
        }
        let slot = self.registry.slot();
        self.steps.waiter =
            Some((self.steps.jobs).spawn(async move { (waiter_key(), 0, Done::Slot(slot.await)) }));
    }

    /// A step's terminal poll past its hold, or its wait, parks, as a
    /// turn's does: its task gone, until what it waits on ends or its time
    /// runs out. One stopped meanwhile ends so.
    fn step_parks(&mut self, key: Key, parks: Parks, deadline_ms: Option<u64>) {
        let flight = self.steps.flights.get_mut(&key).expect("a flight");
        if let Some(why) = flight.stopped {
            flight.state = State::Ending;
            self.close_step(key, Err(stopped(why)));
            return;
        }
        let waiter = self.handles.request_waiter();
        let (waited, any) = match &parks {
            Parks::Poll { handle, .. } => (vec![format!("proc:{handle}")], true),
            Parks::Wait { handles, any } => (handles.clone(), *any),
        };
        flight.state = State::Parked { waiter, parks };
        let serial = flight.serial;
        self.steps.parked.insert(waiter, (key, serial));
        let (handles, store) = (self.handles.clone(), self.store.clone());
        self.steps.jobs.spawn(async move {
            (handles)
                .attach(&store, waiter, &waited, deadline_ms, any, Completion::Step)
                .await;
            (waiter_key(), 0, Done::Attached(waiter))
        });
    }

    /// The parked polls that ended: each answered with what its terminal
    /// wrote meanwhile, or how it ended, as a turn's parked poll is.
    pub(super) fn steps_polled(&mut self) {
        for (waiter, results) in self.handles.take_polled() {
            let Some((key, serial)) = self.steps.parked.remove(&waiter) else {
                continue;
            };
            let Some(flight) = (self.steps.flights.get_mut(&key)).filter(|f| f.serial == serial)
            else {
                continue;
            };
            let State::Parked { parks, .. } = &flight.state else {
                continue;
            };
            let (owner, handle) = match *parks {
                Parks::Poll { owner, handle } => (owner, handle),
                // What each handle came to, as a turn's wait tells it.
                Parks::Wait { .. } => {
                    flight.state = State::Running {
                        stop: None,
                        command: false,
                    };
                    // The background commands it collected, as a turn's
                    // wait collects them: nothing is told of them later.
                    let collected: Vec<i64> = (results.iter())
                        .filter(|(_, result)| result["pending"] != true)
                        .filter_map(|(handle, _)| match Handle::parse(handle) {
                            Ok(Handle::Process(id)) => Some(id),
                            _ => None,
                        })
                        .collect();
                    let store = self.store.clone();
                    self.steps.jobs.spawn(async move {
                        let saw = match collected.is_empty() {
                            true => Ok(()),
                            false => {
                                (store.op("saw_end", move |db| {
                                    collected.iter().try_for_each(|id| db.saw_end(*id))
                                }))
                                .await
                            }
                        };
                        let ran = match saw {
                            Ok(()) => tokio::task::spawn_blocking(move || turn::waited(results))
                                .await
                                .map_err(|_| Error::new("turn_task_failed"))
                                .flatten(),
                            Err(error) => Err(error),
                        };
                        (key, serial, Done::Ran(ran))
                    });
                    continue;
                }
            };
            flight.state = State::Running {
                stop: None,
                command: false,
            };
            let ended = results.values().next().cloned();
            let polled = self.registry.poll_end(owner, handle, ended.as_deref());
            let seen = (polled.as_ref().ok()).and_then(|outcome| turn::Turn::seen(handle, outcome));
            let store = self.store.clone();
            self.steps.jobs.spawn(async move {
                let ran = match seen {
                    Some(seen) => {
                        (store.op("saw_end", move |db| db.saw_end(seen)).await).and(polled)
                    }
                    None => polled,
                };
                (key, serial, Done::Ran(ran))
            });
        }
    }

    fn step_ran(&mut self, key: Key, ran: Result<Outcome>) {
        let flight = self.steps.flights.get_mut(&key).expect("a flight");
        if let State::Running { command: true, .. } = flight.state {
            self.steps.commands -= 1;
        }
        flight.state = State::Ending;
        self.close_step(key, ran);
        self.pump_steps();
    }

    /// End a step that was marked started: its outputs kept, its end
    /// committed, then its reply.
    fn close_step(&mut self, key: Key, ran: Result<Outcome>) {
        let flight = self.steps.flights.get_mut(&key).expect("a flight");
        // A stopped handoff returns its share before the closing commit,
        // just like an ordinary completion.
        flight.credit = None;
        let (turn, id, serial) = (key.0, flight.ask.id(), flight.serial);
        // The reply's id, as encoded, is part of what its pictures share.
        let envelope = ENVELOPE
            + agent_runtime::output::encoded_len(&flight.request).unwrap_or(usize::MAX / 2);
        let shell = flight.ask.tool == "shell";
        let request = flight.request.clone();
        let capture = self.steps.captured.get(&parent(&key)).cloned();
        let outputs = capture.as_ref().and_then(|capture| {
            let root = PathBuf::from(capture.workspace.as_deref().unwrap_or_default());
            turn::Outputs::of(&capture.bot, root, self.registry.daemon())
        });
        let store = self.store.clone();
        self.steps.storing += 1;
        self.steps.jobs.spawn(async move {
            let (outcome, error) = match ran {
                Ok(outcome) => (outcome, None),
                Err(error) => {
                    let code = error.code.clone();
                    (failure(error), Some(code))
                }
            };
            // A picture's base64 is sized, moved and copied off the
            // runtime thread, as a lifted call's pictures are.
            let pictured = outcome.parts.iter().any(|part| part.image().is_some());
            let outcome = if pictured {
                let id = id.clone();
                tokio::task::spawn_blocking(move || parted(outcome, turn, &id, envelope))
                    .await
                    .map_err(|_| Error::new("step_task_failed"))
            } else {
                Ok(outcome)
            };
            let outcome = match outcome {
                Ok(outcome) => outcome,
                Err(error) => return (key, serial, Done::Closed(Err(error), None)),
            };
            // A script reads a command's streams as data, so its reply
            // carries each whole, as Codex's code mode hands a command's
            // raw output to its script: copied before the store and the
            // outputs folder take them, off the runtime thread.
            let kept = shell && !(outcome.artifacts.is_empty() && outcome.files.is_empty());
            let (outcome, whole) = match kept {
                true => match tokio::task::spawn_blocking(move || {
                    let whole = whole_streams(&outcome);
                    (outcome, whole)
                })
                .await
                {
                    Ok(taken) => taken,
                    Err(_) => return (key, serial, Done::Closed(Err(failed_task()), None)),
                },
                false => (outcome, Vec::new()),
            };
            let outcome = match outputs {
                Some(outputs) if !outcome.artifacts.is_empty() => {
                    outputs.keep(outcome, turn, &id).await
                }
                _ => outcome,
            };
            let outcome = turn::packed(turn::annotate(outcome, turn, &id)).await;
            // A command step's reply is written whole as its line here, off
            // the runtime thread: escaped once into the output's text and
            // again into the line, in one pass.
            let (outcome, framed) = match kept {
                true => {
                    let room = output::MAX_EVENT.saturating_sub(envelope);
                    let id = id.clone();
                    match tokio::task::spawn_blocking(move || {
                        let read = scripted(&outcome, whole, turn, &id, room);
                        let framed = framed(&request, &id, outcome.failed, &read).ok();
                        (outcome, framed)
                    })
                    .await
                    {
                        Ok(framed) => framed,
                        Err(_) => return (key, serial, Done::Closed(Err(failed_task()), None)),
                    }
                }
                false => (outcome, None),
            };
            let built = |outcome: Outcome, id: String| {
                if let Some(frame) = framed {
                    return (outcome, id, Answer::Line(frame));
                }
                let mut reply =
                    json!({"call_id":id,"output":outcome.output,"failed":outcome.failed});
                // A picture read goes back as one, in the parts `tool_result`
                // takes, so the script can hand it on to the model.
                if !outcome.parts.is_empty() {
                    reply["parts"] = json!(outcome.parts);
                }
                (outcome, id, Answer::Value(reply))
            };
            let built = if pictured {
                tokio::task::spawn_blocking(move || built(outcome, id))
                    .await
                    .map_err(|_| Error::new("step_task_failed"))
            } else {
                Ok(built(outcome, id))
            };
            let (outcome, id, reply) = match built {
                Ok(built) => built,
                Err(error) => return (key, serial, Done::Closed(Err(error), None)),
            };
            let closed = store
                .op("step_close", move |db| {
                    db.step_close(turn, &id, &outcome, error.as_deref(), handles_now())
                })
                .await;
            let (closed, resumed) = match closed {
                Ok(resumed) => (Ok(reply), resumed),
                Err(error) => (Err(error), None),
            };
            (key, serial, Done::Closed(closed, resumed))
        });
    }

    /// Stop the step of call `key`, for `why`: dropped from the line or
    /// stopped as it runs, its end recorded so.
    pub(super) fn stop_step(&mut self, key: &Key, why: &'static str) {
        let Some(flight) = self.steps.flights.get_mut(key) else {
            return;
        };
        flight.stopped.get_or_insert(why);
        match &mut flight.state {
            State::Waiting => {
                let flight = self.steps.remove(key).expect("waiting flight");
                reply(&mut self.steps, &flight, Err(stopped(why)));
            }
            state @ (State::Fenced | State::Capacity(_)) => {
                if let State::Capacity(wait) = state {
                    wait.abort();
                }
                flight.state = State::Ending;
                self.close_step(key.clone(), Err(stopped(why)));
            }
            // Nothing of it was recorded: dropped, and answered so.
            // Its entry in `asking` is passed over where it stands.
            State::Asked | State::Lookup => {
                let flight = self.steps.remove(key).expect("a flight");
                let flights = &self.steps.flights;
                (self.steps.asking).left(|entry| Steps::asked(flights, entry));
                reply(&mut self.steps, &flight, Err(stopped(why)));
            }
            State::Lined { .. } => {
                flight.state = State::Ending;
                let flights = &self.steps.flights;
                (self.steps.line).left(|entry| Steps::lined(flights, entry));
                self.close_step(key.clone(), Err(stopped(why)));
            }
            State::Running { stop, .. } => {
                if let Some(stop) = stop.take() {
                    let _ = stop.send(why);
                }
            }
            // Parked, it holds nothing but its waiter: let go, and ended.
            State::Parked { waiter, .. } => {
                let waiter = *waiter;
                flight.state = State::Ending;
                self.steps.parked.remove(&waiter);
                self.handles.forget(waiter);
                self.close_step(key.clone(), Err(stopped(why)));
            }
            // Its decision, or its end, comes back and finds it stopped;
            // a gate's step its call's end or its asker's leaving ends.
            State::Deciding | State::Gated { .. } | State::Ending => {}
        }
    }

    /// Bot `bot` answers call `key`: its step stopped first, as
    /// [`call_ended`](Self::call_ended), only when the call is that bot's;
    /// another's answer, which the store refuses, stops nothing.
    pub(super) fn call_answered(&mut self, bot: &str, turn: i64, call_id: &str) {
        let id = (turn, Arc::from(call_id));
        if let Some(capture) = self.steps.captured.get(&id) {
            if capture.bot.name != bot {
                return;
            }
            self.end_children(id, None, "the call was answered");
        } else {
            self.end_children(id, Some(bot), "the call was answered");
        }
    }

    pub(super) fn call_ended(&mut self, turn: i64, call_id: &str, why: &'static str) {
        self.end_children((turn, Arc::from(call_id)), None, why);
    }

    fn end_children(&mut self, id: Parent, bot: Option<&str>, why: &'static str) {
        self.steps.captured.remove(&id);
        let Some(family) = self.steps.families.get(&id) else {
            return;
        };
        let children = family.children.clone();
        let mut changed = false;
        for step in children {
            let key = (id.0, id.1.clone(), step);
            if bot.is_none_or(|name| self.steps.flights[&key].ask.bot == name) {
                self.stop_step(&key, why);
                changed = true;
            }
        }
        // A refused answer for a different bot cannot strand an honest
        // request queued behind that bot's not-yet-decided request.
        if changed && bot.is_some() {
            self.steps.release(&id);
            self.ask_steps();
        }
    }

    /// The answered calls the store ended since the last look: each one's
    /// step stopped, and what it captured let go. Looked at as a step is
    /// let start too, so none starts once its call's end was told.
    pub(super) fn calls_ended(&mut self) {
        for (turn, call_id) in self.handles.take_ended() {
            self.call_ended(turn, &call_id, "its call ended");
        }
    }

    /// The daemon is held or paused: steps asking, in line or running are
    /// stopped, and answer `step_stopped` for `why` as every stop does, a
    /// running one's tool ending as the pull of the cord ends it. One
    /// decided or gated meanwhile is stopped before it can start.
    pub(super) fn steps_held(&mut self, why: &'static str) {
        self.stop_steps(why, true);
    }

    /// [`steps_held`](Self::steps_held), running commands too when
    /// `commands`: as the daemon stops, a command ends itself with what it
    /// wrote, as a direct call's does.
    pub(super) fn stop_steps(&mut self, why: &'static str, commands: bool) {
        let flights = &self.steps.flights;
        let running = flights
            .iter()
            .filter(|(_, flight)| match flight.state {
                State::Running { command, .. } => commands || !command,
                State::Parked { .. } | State::Waiting | State::Fenced | State::Capacity(_) => true,
                _ => false,
            })
            .map(|(key, _)| key.clone());
        let lined: Vec<Key> = (self.steps.asking.entries.iter())
            .filter(|entry| Steps::asked(flights, entry))
            .chain((self.steps.line.entries.iter()).filter(|entry| Steps::lined(flights, entry)))
            .map(|(key, _)| key.clone())
            .chain(running)
            .collect();
        for key in lined {
            self.stop_step(&key, why);
        }
    }

    /// A session closed: its steps run on, each for as long as its call
    /// waits, as an activity outlives the worker that asked for it, told to
    /// no one until a client rejoins it. Its call's end stops it.
    pub(super) fn steps_session_closed(&mut self, session: u64) {
        let Some(keys) = self.steps.by_session.remove(&session) else {
            return;
        };
        for key in keys {
            if let Some(flight) = self.steps.flights.get_mut(&key) {
                flight.orphaned = true;
            }
        }
    }

    /// The daemon stops: the line's waiter goes, and the steps still running
    /// are seen to their ends and recorded, a change to files already begun
    /// finishing, and a command ending with what it wrote, as a direct
    /// call's does; the rest ended by the stop the registry says. Bounded,
    /// as the daemon's other drains are.
    pub(super) async fn steps_stopping(&mut self) {
        self.stop_steps("the daemon is stopping", false);
        if let Some(waiter) = self.steps.waiter.take() {
            waiter.abort();
        }
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(done) = self.steps.jobs.join_next().await {
                if let Ok((key, serial, done)) = done {
                    self.step_done(key, serial, done);
                }
            }
        })
        .await;
    }

    /// A reply that waited for room was sent, or its session closed.
    pub(super) fn step_sent(&mut self, bytes: usize) {
        self.steps.bytes -= bytes;
    }
}

/// How a step the daemon stopped answers.
fn stopped(why: &'static str) -> Error {
    Error::with("step_stopped", why)
}

fn failed_task() -> Error {
    Error::new("step_task_failed")
}

fn failure(error: Error) -> Outcome {
    Outcome {
        output: json!({"error":error.code,"detail":error.detail}).to_string(),
        artifacts: Vec::new(),
        files: Default::default(),
        parts: Vec::new(),
        failed: true,
        dropped: Vec::new(),
        ends_turn: false,
    }
}

/// Read off the runtime thread the links a sandboxed bot's change to files
/// passes, as a direct call's are read before it is judged.
async fn learn_links(capture: &Capture, ask: &mut StepAsk) {
    let folder = PathBuf::from(capture.workspace.as_deref().unwrap_or_default());
    let calls = vec![ask.call()];
    let Some(learn) = capture.bot.links_to_learn(&calls, &folder, false) else {
        return;
    };
    let learned = tokio::task::spawn_blocking(move || {
        let mut calls = calls;
        learn(&mut calls);
        calls
    })
    .await;
    if let Ok(mut calls) = learned
        && let Some(call) = calls.pop()
    {
        ask.links = call.links;
    }
}

/// The name a step's command runs under beside its step's: `CALL:STEP`,
/// so what it keeps outlives the call's answer.
fn step_name(id: &str) -> String {
    match id.split_once('/') {
        Some((call, step)) => format!("{call}:{step}"),
        None => id.to_owned(),
    }
}

fn handles_now() -> u64 {
    super::handles::now_ms()
}

/// Run a step's tool: in the bot's sandbox when confined, in its turn's
/// folder, with what the turn's commands get in their environment, until
/// it ends, is stopped, or the pause or the daemon's stop pulls the cord.
/// How a step's run came out: ended, or a terminal poll or a wait to park.
enum Ran {
    Ended(Outcome),
    Parks {
        parks: Parks,
        deadline_ms: Option<u64>,
    },
}

/// What a parked step waits on: `owner`'s terminal `handle`, polled, or a
/// wait's handles, all of them or `any`.
pub(super) enum Parks {
    Poll { owner: i64, handle: i64 },
    Wait { handles: Vec<String>, any: bool },
}

async fn run(
    registry: agent_runtime::tools::Registry,
    running: Running,
    stopping: oneshot::Receiver<&'static str>,
) -> Result<Ran> {
    let Running {
        capture,
        confined,
        prepared,
        slot,
        cord,
        turn,
        id,
        store,
        lifts,
        providers,
    } = running;
    let mut stopping = futures_util::FutureExt::fuse(stopping);
    let bot = &capture.bot;
    let workspace = PathBuf::from(capture.workspace.as_deref().unwrap_or_default());
    let root = workspace.clone();
    // A change to files runs to its end once begun, a stop or not: cut
    // off, it could be half made. Its end is recorded as it happened.
    // Until its sandbox is ready, nothing of it has begun.
    let lasting = matches!(
        prepared,
        Prepared::Write { .. } | Prepared::Edit { .. } | Prepared::ApplyPatch(_)
    );
    let command = matches!(
        prepared,
        Prepared::Shell {
            background: false,
            ..
        }
    );
    let ready = async {
        Ok::<_, Error>(match confined {
            true => {
                let (settings, daemon, id, root) = (
                    bot.settings.clone(),
                    registry.daemon().clone(),
                    bot.bot_id,
                    root.clone(),
                );
                tokio::task::spawn_blocking(move || {
                    turn::bot_sandbox(&settings, &root, id, &daemon)
                })
                .await
                .map_err(|_| Error::new("sandbox_unavailable"))
                .flatten()?
                .map(Arc::new)
            }
            // A sandboxed bot's read, which the daemon does outside any
            // sandbox, keeps out of the folders no sandboxed bot reads.
            false if bot.sandboxed() && matches!(prepared, Prepared::Read { .. }) => Some(
                Arc::new(agent_runtime::sandbox::Policy::reads(registry.daemon())),
            ),
            false if matches!(prepared, Prepared::WebFetch(_)) => {
                turn::fetch_sandbox(&bot.settings, registry.daemon())
            }
            false => None,
        })
    };
    let sandbox = tokio::select! {
        biased;
        Ok(why) = &mut stopping => return Err(stopped(why)),
        ready = cord.clone().until_pulled(ready) => ready?,
    };
    let environment = turn::commands_environment(
        bot,
        &capture.model,
        (&bot.name, bot.bot_id),
        turn,
        (capture.effort.as_deref(), capture.speed),
        bot.created_by.as_deref().zip(bot.created_by_id),
    );
    let held = cord.clone();
    // A poll past the bot's hold waits only that long here, then parks
    // as a turn's does, holding no task or timer until the terminal ends
    // or the poll's time runs out.
    if let Prepared::WriteStdin {
        handle,
        ref chars,
        yield_ms,
        kill: false,
    } = prepared
        && chars.is_empty()
    {
        let yield_ms = yield_ms.unwrap_or(POLL_YIELD_MS);
        let hold_ms = bot.settings.approval_hold_ms();
        if yield_ms > hold_ms {
            let deadline_ms = handles_now() + yield_ms;
            let held = registry.poll_hold(bot.bot_id, handle, hold_ms, sandbox);
            let held = tokio::select! {
                biased;
                Ok(why) = &mut stopping => return Err(stopped(why)),
                held = cord.until_pulled(held) => held,
            };
            let outcome = match held {
                Ok(Some(outcome)) => outcome,
                Ok(None) => {
                    let owner = bot.bot_id;
                    return Ok(Ran::Parks {
                        parks: Parks::Poll { owner, handle },
                        deadline_ms: Some(deadline_ms),
                    });
                }
                Err(error) if error.code == "terminal_not_running" => {
                    turn::not_a_terminal(
                        &store,
                        &registry,
                        &lifts.handles,
                        &bot.name,
                        handle,
                        false,
                        error,
                    )
                    .await??
                }
                Err(error) => return Err(error),
            };
            if let Some(seen) = turn::Turn::seen(handle, &outcome) {
                store.op("saw_end", move |db| db.saw_end(seen)).await?;
            }
            return Ok(Ran::Ended(outcome));
        }
    }
    // A wait checks its handles as a turn's does, stops those it was told
    // to, then parks: no task or timer until they end or its time runs out.
    if let Prepared::Wait {
        handles,
        timeout_ms,
        any,
        terminate,
    } = prepared
    {
        turn::wait_checked(
            &store,
            &registry,
            &lifts.handles,
            &bot.name,
            turn,
            &handles,
            terminate,
        )
        .await??;
        return Ok(Ran::Parks {
            parks: Parks::Wait { handles, any },
            deadline_ms: timeout_ms.map(|t| handles_now() + t),
        });
    }
    let work = async {
        match prepared {
            Prepared::Shell {
                command,
                timeout_ms,
                background: false,
                workdir,
            } => {
                let spill = turn::Outputs::of(bot, root.clone(), registry.daemon())
                    .map(|outputs| outputs.spill(turn, &id));
                let (started, _running) = oneshot::channel();
                // Its connections into the daemon are bound to this step
                // while it runs: it never moves to the background.
                let (sandbox, _foreground) = agent_runtime::sandbox::Policy::launched(
                    sandbox,
                    registry.daemon(),
                    bot.bot_id,
                    turn,
                    &id,
                );
                registry
                    .foreground_holding(
                        command,
                        Prepared::folder(&workspace, workdir.as_deref()),
                        timeout_ms,
                        environment,
                        sandbox,
                        registry.place(),
                        started,
                        spill,
                        slot,
                    )
                    .await
            }
            // As a turn's background command: the bot's, not the call's, so
            // its handle outlives the script, which hands it on for the
            // model to wait on, and its end is told as any one's. It runs
            // under its own name beside the step's (`CALL:STEP`), so what
            // it keeps outlives the call's answer, which lets the step's go.
            Prepared::Shell {
                command,
                timeout_ms,
                background: true,
                workdir,
            } => {
                let queued = registry.queue()?;
                let named = step_name(&id);
                let listed = command.clone();
                let (owner, started) = (bot.name.clone(), named.clone());
                let outputs = turn::Outputs::of(bot, root.clone(), registry.daemon());
                let folder = Prepared::folder(&workspace, workdir.as_deref());
                let (store, registry, lifts, owner_id, cord) = (
                    store.clone(),
                    registry.clone(),
                    lifts.clone(),
                    bot.bot_id,
                    held.clone(),
                );
                // Its row, its command and its collector are made whole on
                // their own task: a step dropped meanwhile (its session
                // gone, its call answered, the daemon pausing) leaves no
                // row running that nothing collects or stops. The step's
                // cord goes with it, so a pause meanwhile keeps the command
                // from starting and its row ends stopped by it.
                let registered = tokio::spawn(async move {
                    let process = store
                        .op("process_start", move |db| {
                            db.process_start(turn, &started, ProcessKind::Background, &listed)
                        })
                        .await?;
                    let spill = (outputs.clone()).map(|outputs| outputs.spill(turn, &named));
                    let (sender, receiver) = oneshot::channel();
                    registry.background(
                        cord,
                        registry.stopper(process),
                        owner_id,
                        command,
                        folder,
                        timeout_ms,
                        environment,
                        sandbox,
                        queued,
                        sender,
                        spill,
                    );
                    lifts.collect(
                        &owner, turn, process, &named, receiver, outputs, None, false,
                    );
                    Ok::<_, Error>(process)
                });
                let process = registered
                    .await
                    .map_err(|_| Error::new("storage_error"))??;
                Ok(Outcome::text(
                    json!({"handle":format!("proc:{process}"),"background":true}).to_string(),
                ))
            }
            // As a turn's detached command: on a handle of the bot's that
            // outlives the script, its turn and the daemon, started under
            // the step's own name as a background step's is, and made
            // whole on its own task for the same reason.
            Prepared::Detach { command, workdir } => {
                let named = step_name(&id);
                let listed = turn::listed(&command);
                let folder = Prepared::folder(&workspace, workdir.as_deref());
                let (store, registry, lifts, owner, cord) = (
                    store.clone(),
                    registry.clone(),
                    lifts.clone(),
                    bot.name.clone(),
                    held.clone(),
                );
                let started = tokio::spawn(async move {
                    let (started, kind) = (named.clone(), ProcessKind::Detached);
                    let process = store
                        .op("process_start", move |db| {
                            db.process_start(turn, &started, kind, &listed)
                        })
                        .await?;
                    let (sender, receiver) = oneshot::channel();
                    // Its end, a start that failed too, is recorded as it comes.
                    lifts.collect(&owner, turn, process, &named, receiver, None, None, true);
                    let sandboxed = sandbox.is_some();
                    let started = registry
                        .detached(
                            cord,
                            registry.stopper(process),
                            &command,
                            &folder,
                            &environment,
                            sandbox,
                            sender,
                        )
                        .await;
                    let detached = match started {
                        Ok(detached) => detached,
                        Err(error) => {
                            // The step says it failed: nothing tells it again.
                            store.op("saw_end", move |db| db.saw_end(process)).await?;
                            return Err(error);
                        }
                    };
                    store
                        .op("process_detached", move |db| {
                            db.process_detached(process, detached, sandboxed, "")
                        })
                        .await?;
                    Ok(Outcome::text(
                        json!({"handle":format!("proc:{process}"),"detached":true,"pid":detached.pid})
                            .to_string(),
                    ))
                });
                started.await.map_err(|_| Error::new("storage_error"))?
            }
            // As a turn's terminal: the bot's, on a handle that outlives the
            // script, answered with what it wrote within its yield. Its
            // start is made whole on its own task, as a background step's
            // is, and a pull as it starts ends it; the wait for its output
            // is the step's, so a stop leaves what it wrote for a later read.
            Prepared::Terminal {
                command,
                yield_ms,
                workdir,
            } => {
                let named = step_name(&id);
                let listed = command.clone();
                let folder = Prepared::folder(&workspace, workdir.as_deref());
                let outputs = turn::Outputs::of(bot, root.clone(), registry.daemon());
                let (polled, owner_id) = (sandbox.clone(), bot.bot_id);
                let started = {
                    let (store, registry, lifts, owner, cord) = (
                        store.clone(),
                        registry.clone(),
                        lifts.clone(),
                        bot.name.clone(),
                        held.clone(),
                    );
                    tokio::spawn(async move {
                        let (started, kind) = (named.clone(), ProcessKind::Terminal);
                        let process = store
                            .op("process_start", move |db| {
                                db.process_start(turn, &started, kind, &listed)
                            })
                            .await?;
                        let (sender, receiver) = oneshot::channel();
                        let terminal = Some(registry.clone());
                        lifts.collect(
                            &owner, turn, process, &named, receiver, outputs, terminal, false,
                        );
                        let stopper = registry.stopper(process);
                        let started = registry
                            .terminal(
                                owner_id,
                                process,
                                command,
                                folder,
                                None,
                                environment,
                                sandbox,
                                Some((cord.clone(), stopper)),
                                sender,
                            )
                            .await;
                        // A pull after it started, before it was registered,
                        // found no terminal to end.
                        if cord.pulled() {
                            registry.end_terminal(process);
                        }
                        // A start that failed is its end, and the step says so.
                        if let Err(error) = started {
                            store.op("saw_end", move |db| db.saw_end(process)).await?;
                            return Err(error);
                        }
                        Ok(process)
                    })
                };
                let process = started.await.map_err(|_| Error::new("storage_error"))??;
                // What it wrote within its yield; one that ended and was
                // recorded meanwhile answers with how it ended.
                let read = registry
                    .write_stdin(owner_id, process, "", Some(yield_ms), false, polled)
                    .await;
                let outcome = match read {
                    Err(error) if error.code == "terminal_not_running" => {
                        let ended = (store
                            .read("process_result", move |db| db.process_result(process)))
                        .await?
                        .and_then(|(_, result)| result);
                        registry.poll_end(owner_id, process, ended.as_ref())?
                    }
                    read => read?,
                };
                if let Some(seen) = turn::Turn::seen(process, &outcome) {
                    store.op("saw_end", move |db| db.saw_end(seen)).await?;
                }
                Ok(outcome)
            }
            // As a turn's: typed into, polled or killed, the bot's own
            // terminal answers with what it wrote within the write's yield.
            Prepared::WriteStdin {
                handle,
                chars,
                yield_ms,
                kill,
            } => {
                let typed = registry
                    .write_stdin(bot.bot_id, handle, &chars, yield_ms, kill, sandbox)
                    .await;
                let typed = match typed {
                    Err(error) if error.code == "terminal_not_running" => {
                        let handles = &lifts.handles;
                        turn::not_a_terminal(
                            &store, &registry, handles, &bot.name, handle, kill, error,
                        )
                        .await
                        .flatten()
                    }
                    typed => typed,
                };
                if let Some(seen) = typed
                    .as_ref()
                    .ok()
                    .and_then(|o| turn::Turn::seen(handle, o))
                {
                    store.op("saw_end", move |db| db.saw_end(seen)).await?;
                }
                typed
            }
            // A command's output kept past its result, paged as the
            // turn's own read pages it, from any of the bot's turns.
            Prepared::Read {
                source:
                    ReadSource::Artifact {
                        turn: owner,
                        call_id,
                        stream,
                    },
                offset,
                limit,
            } => {
                let name = bot.name.clone();
                let page = match (store.op("artifact_lines", move |db| {
                    db.artifact_lines(&name, owner, &call_id, &stream, offset, limit)
                }))
                .await?
                {
                    ArtifactLines::Page(page) => page,
                    ArtifactLines::File(file) => tokio::task::spawn_blocking(move || {
                        agent_runtime::tools::page_file(&file, offset, limit)
                    })
                    .await
                    .map_err(|_| Error::new("storage_error"))??
                    .ok_or(Error::new("artifact_not_found"))?,
                };
                Ok(Outcome::text(page))
            }
            // As the same call made directly: the bot's request of the
            // daemon, as itself, sent from this turn, keyed by the step.
            Prepared::Agents(asked) => {
                let call = turn::AgentCall {
                    bot: &bot.name,
                    bot_id: bot.bot_id,
                    turn,
                    settings: &bot.settings,
                    store: &store,
                    registry: &registry,
                    providers: &providers,
                    steered: None,
                    captured: Some((&capture.model, capture.effort.as_deref())),
                };
                // Boxed: its future is large, and inline it would grow
                // every step's, an echo's too.
                Box::pin(call.agents(&id, &workspace, asked)).await
            }
            // As the same call made directly reads, as the bot, but whole
            // pages: the script reads them, not the model's context.
            Prepared::History {
                bot: of,
                turn: wanted,
                handle,
                offset,
            } => {
                let read = turn::history_read(
                    &store,
                    &bot.name,
                    of,
                    wanted,
                    handle,
                    offset,
                    agent_runtime::tools::HISTORY_PAGE_BYTES,
                )
                .await?;
                let (turn::HistoryRead::Turns(read) | turn::HistoryRead::Page(read)) = read;
                Ok(Outcome::text(read.to_string()))
            }
            Prepared::HistoryAudit(query) => {
                let page = store.read("audit", move |db| db.audit(&query)).await?;
                Ok(Outcome::text(page.to_string()))
            }
            Prepared::HistorySearch {
                bot: of,
                query,
                before,
            } => {
                let found = turn::history_found(&store, &bot.name, turn, of, query, before).await?;
                Ok(Outcome::text(found.to_string()))
            }
            prepared @ (Prepared::Echo(_)
            | Prepared::Read { .. }
            | Prepared::Write { .. }
            | Prepared::Edit { .. }
            | Prepared::ApplyPatch(_)
            | Prepared::WebFetch(_)) => {
                registry
                    .execute_holding(prepared, &workspace, &environment, sandbox, slot)
                    .await
            }
            _ => Err(Error::with(
                "invalid_step",
                "not one of the tools a daemon step runs",
            )),
        }
    };
    if lasting {
        return work.await.map(Ran::Ended);
    }
    // A command ends itself as the daemon stops, with what it wrote, as a
    // direct call's does.
    let work = async {
        match command {
            true => cord.until_paused(work).await,
            false => cord.until_pulled(work).await,
        }
    };
    tokio::select! {
        biased;
        Ok(why) = &mut stopping => Err(stopped(why)),
        ran = work => ran.map(Ran::Ended),
    }
}

/// What a reply carries beside its result and its encoded id: the object
/// around them.
const ENVELOPE: usize = 256;

/// A command's streams, as its step's reply names them.
const STREAMS: [&str; 2] = ["stdout", "stderr"];

/// Copies of a command's streams that its outcome keeps whole past what
/// its output shows: those a script's reply may carry in place of the
/// cut it shows the model. One that was cut, or written to a file as it
/// ran, has no such copy.
fn whole_streams(outcome: &Outcome) -> Vec<(&'static str, String)> {
    let cut = |stream: &str| outcome.dropped.iter().any(|(name, _)| *name == stream);
    (outcome.artifacts.iter())
        .filter(|(stream, data)| {
            STREAMS.contains(stream) && !cut(stream) && data.len() < output::MAX_EVENT
        })
        .filter_map(|(stream, data)| {
            let text = std::str::from_utf8(data.whole()?).ok()?;
            Some((*stream, text.to_owned()))
        })
        .collect()
}

/// A command step's output as its script reads it: each stream whole
/// when its reply has room for it, in order, as the transport bounds a
/// reply. One the reply does not carry is null, never a shortened
/// string a script could take for its content, and names where it is
/// kept: `STREAM_file`, a file holding it, or `STREAM_artifact`, the
/// store's copy, read with `read`'s artifact; `STREAM_dropped` counts
/// its bytes no copy holds. A stream the output shows whole stays.
fn scripted(
    outcome: &Outcome,
    whole: Vec<(&'static str, String)>,
    turn: i64,
    id: &str,
    room: usize,
) -> Value {
    let Ok(mut value) = serde_json::from_str::<Value>(&outcome.output) else {
        return Value::String(outcome.output.clone());
    };
    if !value.is_object() {
        return Value::String(outcome.output.clone());
    }
    let file = |stream: &str| (outcome.files.iter()).find(|(name, _)| *name == stream);
    let stored = |stream: &str| (outcome.artifacts.iter()).any(|(name, _)| *name == stream);
    for stream in STREAMS {
        if file(stream).is_none() && !stored(stream) {
            continue;
        }
        value[stream] = Value::Null;
        match file(stream) {
            Some((_, path)) => value[format!("{stream}_file")] = json!(path),
            None => value[format!("{stream}_artifact")] = json!(format!("{turn}/{id}/{stream}")),
        }
        if let Some((_, dropped)) = (outcome.dropped.iter()).find(|(name, _)| *name == stream) {
            value[format!("{stream}_dropped")] = json!(dropped);
        }
    }
    // What the reply takes, as sent, its streams null: the output's text
    // inside the reply's, so escaped twice. A stream it carries adds its
    // text escaped twice in place of `null`, counted without a copy.
    let size = |value: &Value| {
        let output = value.to_string();
        let reply = json!({"call_id":id,"output":output,"failed":outcome.failed});
        output::encoded_len(&reply).unwrap_or(usize::MAX)
    };
    let mut carried = Vec::new();
    let mut texts = 0;
    for (stream, text) in whole {
        let fields = value.as_object_mut().expect("an object");
        let named: Vec<(String, Value)> = ["file", "artifact"]
            .into_iter()
            .filter_map(|kind| {
                let field = format!("{stream}_{kind}");
                fields.remove(&field).map(|named| (field, named))
            })
            .collect();
        let text_bytes = escaped_twice(&text);
        if size(&value).saturating_add(texts + text_bytes) <= room {
            texts += text_bytes;
            carried.push((stream, text));
            continue;
        }
        let fields = value.as_object_mut().expect("an object");
        fields.extend(named);
    }
    for (stream, text) in carried {
        value[stream] = Value::String(text);
    }
    value
}

/// A step's reply as its line, `{"id":…,"result":{"call_id":…,"failed":…,
/// "output":"…"}}`: `output` written as JSON text and that text as the
/// line's string in one pass, as `Output::respond` would send it.
fn framed(request: &Value, id: &str, failed: bool, output: &Value) -> Result<output::Frame> {
    use std::io::Write;
    /// Escapes what it is written as a JSON string's body: what JSON text
    /// holds of what needs it are quotes and backslashes, and any byte
    /// below 0x20, which JSON text never holds bare, is escaped too.
    struct Body<'a>(&'a mut Vec<u8>);
    impl Write for Body<'_> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let mut from = 0;
            for (at, &byte) in bytes.iter().enumerate() {
                if byte != b'"' && byte != b'\\' && byte >= 0x20 {
                    continue;
                }
                self.0.extend_from_slice(&bytes[from..at]);
                match byte {
                    b'"' => self.0.extend_from_slice(b"\\\""),
                    b'\\' => self.0.extend_from_slice(b"\\\\"),
                    _ => write!(self.0, "\\u{byte:04x}")?,
                }
                from = at + 1;
            }
            self.0.extend_from_slice(&bytes[from..]);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut line = Vec::with_capacity(output::MAX_EVENT / 4);
    line.extend_from_slice(b"{\"id\":");
    serde_json::to_writer(&mut line, request)?;
    line.extend_from_slice(b",\"result\":{\"call_id\":");
    serde_json::to_writer(&mut line, id)?;
    line.extend_from_slice(if failed {
        b",\"failed\":true"
    } else {
        b",\"failed\":false"
    });
    line.extend_from_slice(b",\"output\":\"");
    serde_json::to_writer(Body(&mut line), output)?;
    line.extend_from_slice(b"\"}}\n");
    output::Frame::line(line)
}

/// The bytes `text` takes as a JSON string's body inside another JSON
/// string's: escaped as `serde_json` escapes, then each escape's
/// backslash and quote again.
fn escaped_twice(text: &str) -> usize {
    // By bytes, which escaping never splits: every byte of a character
    // past ASCII is itself once each time. A table, so the sum vectorizes.
    const WIDTH: [u8; 256] = {
        let mut width = [1u8; 256];
        let mut byte = 0;
        while byte < 0x20 {
            width[byte] = 7;
            byte += 1;
        }
        let mut short = 0;
        let shorts = [0x08, 0x0c, b'\n', b'\r', b'\t'];
        while short < shorts.len() {
            width[shorts[short] as usize] = 3;
            short += 1;
        }
        width[b'"' as usize] = 4;
        width[b'\\' as usize] = 4;
        width
    };
    text.bytes().map(|byte| WIDTH[byte as usize] as usize).sum()
}

/// The streams a step's pictures too large for its reply are kept under.
const PICTURES: [&str; 20] = [
    "picture-1",
    "picture-2",
    "picture-3",
    "picture-4",
    "picture-5",
    "picture-6",
    "picture-7",
    "picture-8",
    "picture-9",
    "picture-10",
    "picture-11",
    "picture-12",
    "picture-13",
    "picture-14",
    "picture-15",
    "picture-16",
    "picture-17",
    "picture-18",
    "picture-19",
    "picture-20",
];

/// A step's outcome with what of its pictures fits one reply, which the
/// transport bounds, in the reply, in order; each one past that is kept
/// as its own output, its base64 under `CALL/STEP` as `picture-N`, read
/// with `artifact` as any kept output is, and its output says so. Nothing
/// is decoded or encoded again: a step reads what the direct call does.
fn parted(mut outcome: Outcome, turn: i64, id: &str, envelope: usize) -> Outcome {
    if !outcome.parts.iter().any(|part| part.image().is_some()) {
        return outcome;
    }
    let size = |value: &Value| serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len());
    let bare = size(&json!({"call_id":id,"output":outcome.output,"failed":outcome.failed}));
    let mut room = output::MAX_EVENT.saturating_sub(bare.saturating_add(envelope));
    let (mut kept, mut lines) = (0, Vec::new());
    outcome.parts = (std::mem::take(&mut outcome.parts).into_iter())
        .filter_map(|part| {
            // A picture's base64 is sent as it is, in its own object.
            let bytes = match &part {
                Part::Image(image) => image.data.len() + image.media_type.len() + 64,
                Part::Text { .. } => size(&json!(part)),
            };
            if bytes <= room {
                room -= bytes;
                return Some(part);
            }
            let Part::Image(image) = part else {
                lines.push("words past the reply's room left out".to_owned());
                return None;
            };
            let stream = PICTURES[kept.min(PICTURES.len() - 1)];
            kept += 1;
            lines.push(format!(
                "a {} picture too large for the reply kept as {turn}/{id}/{stream}; read it with artifact",
                image.media_type
            ));
            outcome.artifacts.push((stream, Retained::Whole(image.data.into_bytes())));
            None
        })
        .collect();
    for line in lines {
        outcome.output.push_str("; ");
        outcome.output.push_str(&line);
    }
    outcome
}

#[cfg(test)]
mod tests {
    //! The coordinator over every state a step can be in against every
    //! cause that stops one: what it does at once, and how the step ends.
    use super::super::tests::{bare_service, running};
    use super::*;
    use agent_runtime::store::{Publication, Store};
    use std::os::unix::fs::DirBuilderExt;
    use std::time::Duration;

    #[derive(Clone, Copy, Debug)]
    enum Cause {
        /// Its own bot answers the call.
        Answered,
        /// Another bot's answer, which the store refuses.
        Others,
        /// The store told of the call's end: taken, out of time, or gone
        /// with its turn or its lifted command.
        Ended,
        /// The daemon was paused.
        Paused,
        /// The session that asked closed, and another rejoined the step.
        Rejoined,
        /// The session that asked closed, and none rejoined the step.
        Left,
        /// The session that asked closed, then its bot answered the call.
        LeftAnswered,
    }

    #[derive(Clone, Copy, Debug)]
    enum Phase {
        Asked,
        Deciding,
        Gated,
        Lined,
        Running,
        Ending,
    }

    /// How a step came out.
    #[derive(Debug, PartialEq)]
    enum End {
        /// Answered `step_stopped`, for this reason.
        Stopped(&'static str),
        /// Answered as it ran: nothing stopped it.
        Ran,
        /// Let start: nothing stopped it.
        Started,
        /// Still waiting for its decision: nothing stopped it.
        Asking,
        /// Told nothing: its asker left.
        Silent,
    }

    struct Bench {
        service: Service,
        publications: tokio::sync::mpsc::Receiver<Publication>,
        lines: output::Lines,
        key: Key,
        serial: u64,
        capture: Arc<Capture>,
        stop: Option<oneshot::Receiver<&'static str>>,
    }

    impl Bench {
        async fn close(self) {
            let store = self.service.store.clone();
            drop(self.service);
            super::super::tests::close(store, self.publications).await;
        }
    }

    fn sibling_dir(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "agent-{tag}-{}-{}",
            std::process::id(),
            handles_now()
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        root
    }

    async fn bench(dir: &std::path::Path, phase: Phase) -> Bench {
        let (store, publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let turn = running(&store, &["Bob".into()]).await[0].1;
        let bot = store.call(|db| db.inspect("Bob")).await.unwrap();
        let capture = Arc::new(Capture {
            bot,
            rules: Default::default(),
            workspace: None,
            model: "synthetic".into(),
            effort: None,
            speed: None,
        });
        let mut service = bare_service(&store);
        let (output, lines) = Output::in_process();
        let key: Key = (turn, "c".into(), "s".into());
        let (state, prepared, stop) = match phase {
            Phase::Asked => (State::Asked, Prepared::Echo("hi".into()), None),
            Phase::Deciding => (State::Deciding, Prepared::Echo("hi".into()), None),
            Phase::Gated => (
                State::Gated { confined: false },
                Prepared::Echo("hi".into()),
                None,
            ),
            // A command waits in line for a process slot.
            Phase::Lined => (
                State::Lined {
                    capture: capture.clone(),
                    confined: false,
                    command: true,
                    slot: true,
                },
                Prepared::Shell {
                    command: "true".into(),
                    timeout_ms: None,
                    background: false,
                    workdir: None,
                },
                None,
            ),
            Phase::Running => {
                let (stop, stopping) = oneshot::channel();
                (
                    State::Running {
                        stop: Some(stop),
                        command: false,
                    },
                    Prepared::Echo("hi".into()),
                    Some(stopping),
                )
            }
            Phase::Ending => (State::Ending, Prepared::Echo("hi".into()), None),
        };
        let steps = &mut service.steps;
        steps.serial += 1;
        let serial = steps.serial;
        steps.flights.insert(
            key.clone(),
            Flight {
                serial,
                class: Class::Exclusive,
                width: 1,
                admitted: true,
                credit: None,
                session: 1,
                output,
                request: json!(7),
                ask: StepAsk {
                    bot: "Bob".into(),
                    turn,
                    call_id: "c".into(),
                    step: "s".into(),
                    tool: "echo".into(),
                    arguments: "{}".into(),
                    links: Default::default(),
                },
                prepared: Some(prepared),
                bytes: 0,
                state,
                stopped: None,
                orphaned: false,
                retold: false,
            },
        );
        let family = steps.families.entry(parent(&key)).or_default();
        family.children.insert(key.2.clone());
        family.lanes[0].active = 1;
        (steps.by_session.entry(1).or_default()).insert(key.clone());

        match phase {
            Phase::Asked => steps.asking.push(key.clone(), serial),
            Phase::Lined => steps.line.push(key.clone(), serial),
            // Its decision's store job, or its end's, is under way.
            Phase::Deciding | Phase::Ending => steps.storing += 1,
            Phase::Gated | Phase::Running => {}
        }
        // Decided, it has captured its call.
        if !matches!(phase, Phase::Asked | Phase::Deciding) {
            steps.captured.insert(parent(&key), capture.clone());
        }
        Bench {
            service,
            publications,
            lines,
            key,
            serial,
            capture,
            stop,
        }
    }

    fn stop(bench: &mut Bench, cause: Cause) {
        let (turn, call) = (bench.key.0, bench.key.1.to_string());
        let service = &mut bench.service;
        match cause {
            Cause::Answered => service.call_answered("Bob", turn, &call),
            Cause::Others => service.call_answered("Eve", turn, &call),
            Cause::Ended => {
                service.handles.call_ended(turn, call);
                service.calls_ended();
            }
            Cause::Paused => {
                service.paused = Some(json!({}));
                service.steps_held("the pause stopped it");
            }
            Cause::Rejoined => {
                service.steps_session_closed(1);
                let (output, lines) = Output::in_process();
                bench.lines = lines;
                let ask = service.steps.flights[&bench.key].ask.clone();
                let rejoined = service.rejoin_step(2, &output, json!(7), ask);
                assert_eq!(rejoined.unwrap_err().code, "deferred");
            }
            Cause::Left => service.steps_session_closed(1),
            Cause::LeftAnswered => {
                service.steps_session_closed(1);
                service.call_answered("Bob", turn, &call);
            }
        }
    }

    #[tokio::test]
    async fn a_stopped_first_decision_cannot_strand_another_bots_step() {
        let root = sibling_dir("cold-stop");
        for late in [false, true] {
            let dir = root.join(late.to_string());
            std::fs::create_dir(&dir).unwrap();
            let mut bench = bench(&dir, Phase::Deciding).await;
            let service = &mut bench.service;
            let first = service.steps.flights.get_mut(&bench.key).unwrap();
            let mut ask = first.ask.clone();
            first.ask.bot = "Eve".into();
            ask.step = "second".into();
            let (to, _lines) = Output::in_process();
            let key: Key = (ask.turn, bench.key.1.clone(), Arc::from("second"));
            // An answer stops that bot's steps before the store can
            // refuse it. Bob can arrive on either side of that stop.
            if late {
                service.call_answered("Eve", key.0, "c");
            }
            let asked = service.run_step(2, &to, json!(8), ask, Prepared::Echo("hi".into()));
            assert_eq!(asked.unwrap_err().code, "deferred");
            if !late {
                service.call_answered("Eve", key.0, "c");
            }
            assert!(matches!(service.steps.flights[&key].state, State::Waiting));
            assert_eq!(
                service.steps.flights[&bench.key].stopped,
                Some("the call was answered")
            );
            assert!(service.steps.flights[&key].stopped.is_none());
            service.step_done(
                bench.key.clone(),
                bench.serial,
                Done::Opened(Err(Error::new("turn_not_found"))),
            );
            assert!(matches!(service.steps.flights[&key].state, State::Deciding));
            assert_eq!(service.steps.waiting, 0);
            assert_eq!(service.steps.storing, 1);
            assert_eq!(service.steps.jobs.len(), 1);
            let (child, serial, done) = service.steps.jobs.join_next().await.unwrap().unwrap();
            assert_eq!(child, key);
            service.step_done(child, serial, done);
            assert!(service.steps.flights.is_empty());
            assert!(service.steps.families.is_empty());
            assert_eq!(service.steps.storing, 0);
            bench.close().await;
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_rejoined_frame_uses_the_lookup_window_and_charges_a_lagged_recipient() {
        let root = sibling_dir("retold");
        let mut bench = bench(&root, Phase::Ending).await;
        let service = &mut bench.service;
        let key = &bench.key;
        let flight = service.steps.flights.get_mut(key).unwrap();
        let ask = flight.ask.clone();
        flight.bytes = STEP_OVERHEAD + 42;
        service.steps.bytes = flight.bytes;
        let (to, mut second) = Output::in_process();
        let taken = service.rejoin_step(2, &to, json!(8), ask.clone());
        assert_eq!(taken.unwrap_err().code, "deferred");
        // The first recipient's line was already framed. Other jobs
        // occupy every decision slot even after this commit returns.
        service.steps.storing += STORE_WINDOW;
        let old = output::Frame::encode(&json!({"id":7,"result":"obsolete"})).unwrap();
        service.step_done(
            key.clone(),
            bench.serial,
            Done::Closed(Ok(Answer::Line(old)), None),
        );
        assert_eq!(service.steps.storing, STORE_WINDOW);
        assert_eq!(service.steps.asking.live, 1);
        assert!(service.steps.jobs.is_empty());
        assert!(matches!(service.steps.flights[key].state, State::Lookup));
        assert!(!service.steps.flights[key].admitted);
        assert_eq!(service.steps.families[&parent(key)].lanes[0].active, 0);
        assert_eq!(service.steps.bytes, STEP_OVERHEAD + 42);
        assert!(service.steps.by_session[&2].contains(key));

        // A third recipient, already full, takes the queued lookup.
        let (latest, mut lines) = Output::in_process();
        let mut pads = 0;
        for pad in [json!({"pad": "x".repeat(64 << 10)}), json!({})] {
            while latest.try_send(pad.clone()).is_ok() {
                pads += 1;
            }
        }
        let taken = service.rejoin_step(3, &latest, json!(9), ask);
        assert_eq!(taken.unwrap_err().code, "deferred");
        let replaced = tokio::time::timeout(Duration::from_secs(5), second.next())
            .await
            .unwrap()
            .unwrap();
        let replaced: Value = serde_json::from_slice(&replaced).unwrap();
        assert_eq!(replaced["id"], 8);
        assert_eq!(replaced["error"], "step_rejoined");
        service.steps.storing -= 1;
        service.ask_steps();
        assert_eq!(service.steps.storing, STORE_WINDOW);
        assert_eq!(service.steps.jobs.len(), 1);
        let (child, serial, done) = service.steps.jobs.join_next().await.unwrap().unwrap();
        assert_eq!(&child, key);
        service.step_done(child, serial, done);
        assert_eq!(service.steps.storing, STORE_WINDOW - 1);
        assert_eq!(service.steps.asking.live, 0);
        assert!(service.steps.flights.is_empty());
        assert!(service.steps.by_session.is_empty());
        assert_eq!(service.steps.sending.len(), 1);
        assert!(service.steps.bytes >= STEP_OVERHEAD);
        for _ in 0..pads {
            lines.next().await.unwrap();
        }
        // The fixture has no durable parent. Only the new recipient
        // gets the store's answer, never the obsolete id or output.
        let line = tokio::time::timeout(Duration::from_secs(5), lines.next())
            .await
            .unwrap()
            .unwrap();
        let reply: Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(reply["id"], 9);
        assert_eq!(reply["error"], "no_pending_call");
        let charged = service.steps.sending.join_next().await.unwrap().unwrap();
        service.step_sent(charged);
        assert_eq!(service.steps.bytes, 0);
        assert_eq!(service.steps.ran, 1);
        bench.close().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_parent_end_at_handoff_returns_the_share_and_closes_once() {
        use futures_util::StreamExt;
        let root = sibling_dir("step-handoff");
        for busy in [false, true] {
            let dir = root.join(busy.to_string());
            std::fs::create_dir(&dir).unwrap();
            let mut bench = bench(&dir, Phase::Gated).await;
            let service = &mut bench.service;
            let key = bench.key.clone();
            let flight = service.steps.flights.get_mut(&key).unwrap();
            flight.class = Class::Read;
            flight.state = State::Fenced;
            let other = busy.then(|| {
                service
                    .handles
                    .admission
                    .request(Class::Read, "Ann", 1)
                    .immediate()
                    .unwrap()
            });
            // The store's end is noticed just as the fenced step gets
            // its share, either immediately or from the waiting line.
            service.handles.call_ended(key.0, key.1.to_string());
            service.share_step(key.clone(), bench.capture.clone(), false);
            if busy {
                assert!(matches!(
                    service.steps.flights[&key].state,
                    State::Capacity(_)
                ));
                drop(other);
                let ready =
                    tokio::time::timeout(Duration::from_secs(5), service.steps.admissions.next())
                        .await
                        .expect("the returned share")
                        .expect("a waiting step");
                service.step_admitted(ready);
            }
            assert_eq!(service.steps.storing, 1);
            assert_eq!(service.steps.jobs.len(), 1);
            assert_eq!(service.handles.admission.counts(), [[0, 0]; 3]);
            assert_eq!(end(&mut bench).await, End::Stopped("its call ended"));
            assert!(bench.service.steps.flights.is_empty());
            assert!(bench.service.steps.jobs.is_empty());
            bench.close().await;
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Taking one live sibling must not remove the receiving session's
    /// index for another, even when the previous session becomes empty.
    #[tokio::test]
    async fn taking_a_sibling_preserves_the_receivers_other_requests() {
        let root = sibling_dir("sibling-take");
        let mut bench = bench(&root, Phase::Ending).await;
        let service = &mut bench.service;
        let (to, mut receiver) = Output::in_process();
        let ask = service.steps.flights[&bench.key].ask.clone();
        let mut other = ask.clone();
        other.step = "second".into();
        let (key, serial) = service
            .steps
            .fly(Flight::new(2, &to, json!(8), other, None, State::Ending), 1)
            .unwrap();
        service.steps.storing += 1;
        assert_eq!(
            service.rejoin_step(2, &to, json!(9), ask).unwrap_err().code,
            "deferred"
        );
        assert!(!service.steps.by_session.contains_key(&1));
        assert_eq!(
            service.steps.by_session[&2],
            HashSet::from([bench.key.clone(), key.clone()])
        );
        let old = tokio::time::timeout(Duration::from_secs(5), bench.lines.next())
            .await
            .unwrap()
            .unwrap();
        let old: Value = serde_json::from_slice(&old).unwrap();
        assert_eq!(old["id"], 7);
        assert_eq!(old["error"], "step_rejoined");
        for (child, generation, expected) in
            [(key, serial, 8), (bench.key.clone(), bench.serial, 9)]
        {
            let id = service.steps.flights[&child].ask.id();
            let result = json!({"call_id":id,"output":"done","failed":false});
            service.step_done(
                child,
                generation,
                Done::Closed(Ok(Answer::Value(result)), None),
            );
            let line = tokio::time::timeout(Duration::from_secs(5), receiver.next())
                .await
                .unwrap()
                .unwrap();
            let line: Value = serde_json::from_slice(&line).unwrap();
            assert_eq!(line["id"], expected);
            assert_eq!(line["result"]["call_id"], id);
        }
        assert!(service.steps.by_session.is_empty());
        assert!(service.steps.families.is_empty());
        assert!(service.steps.flights.is_empty());
        assert_eq!((service.steps.storing, service.steps.bytes), (0, 0));
        bench.close().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    /// What its decision's job, its gate, its run or its end's job brings
    /// back next, as the store and its tool would.
    fn go_on(bench: &mut Bench, phase: Phase) {
        let (key, serial) = (bench.key.clone(), bench.serial);
        let service = &mut bench.service;
        if !service.steps.current(&key, serial) {
            return;
        }
        let ran = || Outcome {
            output: "hi".into(),
            artifacts: Vec::new(),
            files: Default::default(),
            parts: Vec::new(),
            failed: false,
            dropped: Vec::new(),
            ends_turn: false,
        };
        match phase {
            Phase::Asked | Phase::Lined => service.pump_steps(),
            Phase::Deciding => {
                let opened = StepOpened::Run {
                    capture: bench.capture.clone(),
                    confined: false,
                    may_overlap: true,
                };
                service.step_done(key, serial, Done::Opened(Ok(opened)));
            }
            Phase::Gated => service.step_gated(key, serial, Ok(json!({"decision":"allow"}))),
            Phase::Running => service.step_done(key, serial, Done::Ran(Ok(ran()))),
            Phase::Ending => {
                let reply = json!({"call_id":"c/s","output":"hi","failed":false});
                service.step_done(key, serial, Done::Closed(Ok(Answer::Value(reply)), None));
            }
        }
    }

    async fn end(bench: &mut Bench) -> End {
        let key = bench.key.clone();
        // Its end's store job, when one was started, comes back.
        while let Some(flight) = bench.service.steps.flights.get(&key) {
            match flight.state {
                State::Asked => return End::Asking,
                State::Running { .. } => return End::Started,
                State::Ending => {
                    let done = tokio::time::timeout(
                        Duration::from_secs(10),
                        bench.service.steps.jobs.join_next(),
                    )
                    .await
                    .expect("its end's job")
                    .expect("a job")
                    .expect("not panicked");
                    let (key, serial, done) = done;
                    bench.service.step_done(key, serial, done);
                }
                _ => panic!("left mid-way"),
            }
        }
        let line = tokio::time::timeout(Duration::from_millis(100), bench.lines.next()).await;
        let Ok(Some(line)) = line else {
            return End::Silent;
        };
        let reply: Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(reply["id"], 7, "{reply}");
        match reply["error"].as_str() {
            Some("step_stopped") => End::Stopped(match reply["detail"].as_str().unwrap() {
                "the call was answered" => "the call was answered",
                "its call ended" => "its call ended",
                "the pause stopped it" => "the pause stopped it",
                "the daemon was held before it started" => "the daemon was held before it started",
                other => panic!("stopped for {other}"),
            }),
            None => End::Ran,
            Some(other) => panic!("answered {other}: {reply}"),
        }
    }

    /// A step taken from an asker whose session is not reading tells it
    /// so once it reads again, or past the daemon's bound closes it: never
    /// a request left unanswered. The step runs once, for whoever took it.
    #[tokio::test]
    async fn an_asker_that_lags_is_told_its_step_was_taken_or_closed() {
        let root = std::env::temp_dir().join(format!("agent-step-taken-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for overloaded in [false, true] {
            let dir = root.join(overloaded.to_string());
            std::fs::create_dir_all(&dir).unwrap();
            let mut bench = bench(&dir, Phase::Running).await;
            let asker = bench.service.steps.flights[&bench.key].output.clone();
            // Its budget taken to the last byte any line could use.
            let mut pads = 0;
            for pad in [json!({"pad": "x".repeat(64 << 10)}), json!({})] {
                while asker.try_send(pad.clone()).is_ok() {
                    pads += 1;
                }
            }
            if overloaded {
                bench.service.steps.bytes = MAX_STEP_BYTES;
            }
            let (output, lines) = Output::in_process();
            let ask = bench.service.steps.flights[&bench.key].ask.clone();
            let rejoined = bench.service.rejoin_step(2, &output, json!(7), ask);
            assert_eq!(rejoined.unwrap_err().code, "deferred");
            let mut left = std::mem::replace(&mut bench.lines, lines);
            go_on(&mut bench, Phase::Running);
            assert_eq!(end(&mut bench).await, End::Ran);
            let more = tokio::time::timeout(Duration::from_millis(100), bench.lines.next()).await;
            assert!(more.is_err(), "answered once");
            if overloaded {
                assert!(*asker.subscribe_closed().borrow(), "closed past the bound");
                continue;
            }
            for _ in 0..pads {
                left.next().await.unwrap();
            }
            let told = tokio::time::timeout(Duration::from_secs(5), left.next()).await;
            let told: Value = serde_json::from_slice(&told.unwrap().unwrap()).unwrap();
            assert_eq!(
                (told["id"].clone(), told["error"].clone()),
                (json!(7), json!("step_rejoined"))
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn every_state_against_every_cause_that_stops_a_step() {
        use Cause::*;
        use End::*;
        const ANSWERED: End = Stopped("the call was answered");
        const ENDED: End = Stopped("its call ended");
        const PAUSED: End = Stopped("the pause stopped it");
        const HELD: End = Stopped("the daemon was held before it started");
        // Each state's row: Answered, Others, Ended, Paused, Rejoined,
        // Left, LeftAnswered. One paused while decided or gated is stopped
        // before it can start; one ending has its end with the store
        // already. One whose asker left runs on, told to whoever rejoins
        // it, until its call ends.
        let table: [(Phase, [End; 7]); 6] = [
            (
                Phase::Asked,
                [ANSWERED, Asking, ENDED, PAUSED, Asking, Asking, Silent],
            ),
            (
                Phase::Deciding,
                [ANSWERED, Started, ENDED, HELD, Started, Started, Silent],
            ),
            (
                Phase::Gated,
                [ANSWERED, Started, ENDED, HELD, Started, Started, Silent],
            ),
            (
                Phase::Lined,
                [ANSWERED, Started, ENDED, PAUSED, Started, Started, Silent],
            ),
            (
                Phase::Running,
                [ANSWERED, Ran, ENDED, PAUSED, Ran, Silent, Silent],
            ),
            (
                Phase::Ending,
                [ANSWERED, Ran, ENDED, Ran, Ran, Silent, Silent],
            ),
        ];
        let root = std::env::temp_dir().join(format!("agent-step-stops-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (phase, row) in table {
            let causes = [
                Answered,
                Others,
                Ended,
                Paused,
                Rejoined,
                Left,
                LeftAnswered,
            ];
            for (cause, want) in causes.into_iter().zip(row) {
                let dir = root.join(format!("{phase:?}-{cause:?}"));
                std::fs::create_dir_all(&dir).unwrap();
                let mut bench = bench(&dir, phase).await;
                stop(&mut bench, cause);
                // A running step is sent its stop at once, when stopped.
                if let Some(stopping) = &mut bench.stop {
                    let sent = stopping.try_recv().ok();
                    let stopped = !matches!(cause, Others | Rejoined | Left);
                    assert_eq!(sent.is_some(), stopped, "{phase:?} {cause:?}: {sent:?}");
                }
                go_on(&mut bench, phase);
                let got = end(&mut bench).await;
                assert_eq!(got, want, "{phase:?} stopped by {cause:?}");
                // Stopped by its call's end, its capture went with it.
                if matches!(cause, Answered | Ended | LeftAnswered) {
                    assert!(
                        !bench
                            .service
                            .steps
                            .captured
                            .contains_key(&parent(&bench.key))
                    );
                }
                // An ended step holds nothing.
                if !matches!(got, Asking | Started) {
                    let steps = &bench.service.steps;
                    assert!(steps.flights.is_empty(), "{phase:?} {cause:?}");
                    assert!(steps.families.is_empty() && steps.by_session.is_empty());
                    assert!(steps.admissions.is_empty());
                    assert_eq!(bench.service.handles.admission.counts(), [[0, 0]; 3]);
                    assert_eq!((steps.asking.live, steps.line.live), (0, 0));
                }
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A command's outcome as `shell_outcome` leaves one past the preview:
    /// its stdout's whole text kept, the output showing a cut of it.
    fn long(stdout: &str, dropped: Option<u64>) -> Outcome {
        Outcome {
            artifacts: vec![("stdout", Retained::Whole(stdout.as_bytes().to_vec()))],
            dropped: dropped.map(|n| ("stdout", n)).into_iter().collect(),
            ..Outcome::text(json!({"stdout":"[cut]","stderr":"","exit_code":0}).to_string())
        }
    }

    #[test]
    fn a_script_reads_a_stream_whole_or_null_and_named_never_cut() {
        let room = output::MAX_EVENT - ENVELOPE;
        let read = |outcome: &Outcome| -> Value {
            let whole = whole_streams(outcome);
            let output = scripted(outcome, whole, 7, "c/1", room);
            let reply = json!({"call_id":"c/1","output":output.to_string(),"failed":false});
            assert!(output::encoded_len(&reply).unwrap() <= room);
            // Its line is the one the session would encode.
            let request = json!(12);
            let line = framed(&request, "c/1", false, &output).unwrap();
            let sent: Value = serde_json::from_slice(line.bytes()).unwrap();
            assert_eq!(sent, json!({"id":12,"result":reply}));
            assert!(line.len() <= room + ENVELOPE);
            output
        };
        // Counted as `serde_json` escapes it, twice.
        let tricky = "a\"\\\n\r\t\u{8}\u{c}\u{1}\u{1f}\u{7f}é🙂";
        let once = serde_json::to_string(tricky).unwrap();
        let twice = serde_json::to_string(&once).unwrap();
        assert_eq!(escaped_twice(tricky), twice.len() - 6);
        assert_eq!(read(&long(tricky, None))["stdout"], tricky);
        let text = "a".repeat(400_000);
        let output = read(&long(&text, None));
        assert_eq!(output["stdout"], text);
        assert!(
            output.get("stdout_artifact").is_none(),
            "{}",
            output["stdout_artifact"]
        );
        assert_eq!(
            (output["stderr"].as_str(), &output["exit_code"]),
            (Some(""), &json!(0))
        );
        // As sent, each quote takes four bytes: 400 KB of them fit no reply.
        let quoted = read(&long(&"\"".repeat(400_000), None));
        assert_eq!(quoted["stdout"], Value::Null);
        assert_eq!(quoted["stdout_artifact"], "7/c/1/stdout");
        assert!(quoted.get("stdout_dropped").is_none());
        // A copy that is not whole is never handed on, whatever its size.
        let cut = read(&long("head\n[... 9 bytes dropped ...]\ntail", Some(9)));
        assert_eq!(cut["stdout"], Value::Null);
        assert_eq!(
            (&cut["stdout_artifact"], &cut["stdout_dropped"]),
            (&json!("7/c/1/stdout"), &json!(9))
        );
        // Kept in a file, it is named by its path.
        let mut filed = long("x", None);
        filed.artifacts.clear();
        filed.files = agent_runtime::tools::Files::new(vec![("stdout", "/o/7-c_1-stdout".into())]);
        filed.dropped = vec![("stdout", 3)];
        let filed = read(&filed);
        assert_eq!(
            (&filed["stdout"], &filed["stdout_file"]),
            (&Value::Null, &json!("/o/7-c_1-stdout"))
        );
        assert_eq!(filed["stdout_dropped"], 3);
    }
}
