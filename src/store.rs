//! One database worker for all agents, plus readers for bulk context
//! reads, opened as reads wait for them. Durable writes never block the I/O runtime, and jobs that queue
//! together commit together: one sync per group, not per job. Retention jobs
//! for the same bot cross a publication boundary before they can prune each other.
use crate::{Error, Result};
use rusqlite::Connection;
use std::{
    fs::{File, OpenOptions},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::Path,
};
use tokio::sync::{mpsc, oneshot};

mod artifact;
pub use artifact::Retained;
pub mod audit;
pub use pack::IDLE_MS as PACK_IDLE_MS;
mod context;
mod db;
pub mod history_index;
mod pack;
pub use context::{
    ContextPrefix, ContextUsage, STOPPED, pinned_item, thinking_bytes, without_thinking,
};
pub use db::{
    Absorbed, AfterTurn, Answered, ApprovalPolicy, ArtifactLines, Binding, Blocked, Bot, CacheTtl,
    CallAnswer, Capture, CatchUp, Charge, Closing, CompactionPlan, CompactionView, CopiedCall,
    Counts, DENIAL_WINDOW, Database, Decision, Delivery, DetachedRow, Durability, ENV_JSON,
    EVENT_PAGE_KINDS, ElisionPlan, FOLDERS_JSON, Flag, Fork, Gate, Gated, HOLD_MAX_MS, Halt,
    Halted, Identity, Joined, Kept, Lapsed, Lifted, LiftedRun, Limit, LostRow, MAX_GATES, Messages,
    NEVER_ASKS, NextReady, PROCESSES_PAGE, Pack, Packing, ParkedFallback, Placed, Plan, Planning,
    ProcessKind, ProcessesPage, Publication, QuoteRef, RESTART_LIMIT, RULES_JSON, Reclaim,
    RelatesTo, Replaced, Resumed, Room, SANDBOX, SETTINGS, Served, Settings, Shared, Shrinkable,
    Spend, Started, Step, StepAsk, StepOpened, Stepped, StepsOf, Strip, Switch, TRAILER,
    TURN_VIEW_ACCOUNTING, Trailer, Translation, TurnBudget, TurnOptions, Unproven, UsageQuery,
    Waiting, Wake, Window, WindowStart, Work, cache_hit, glob, listed_command, share, unserved,
};

/// A read on a reader's connection, given what counts its reader free
/// again: called before the read hands back its answer, a read asked next
/// finds the reader free. The reader counts itself free after a read that
/// does not call it.
type ReadJob = Box<dyn FnOnce(&Database, &mut dyn FnMut()) + Send>;

/// The WAL's checkpoints, off the writer, on the reader pool: once it is
/// open, each of the writer's asks queues one checkpoint as a read, which
/// the next free reader runs on its own connection, so no thread or
/// connection is kept for them. One reader at a time runs them: asks
/// made while one is queued are that one, and an ask while it runs has
/// that reader run one more after it. One that stops short of the log's
/// end, having moved, runs once more at once. Each is counted as the
/// `checkpoint` operation from when it was asked for. With no room in the
/// queue the ask is dropped, and the writer checkpoints itself as the log
/// grows, as SQLite would have. The writer's own checkpoints are counted
/// as `writer_checkpoint`, and what every checkpoint found is kept for
/// `stats`.
fn checkpoints(
    db: &mut Database,
    pool: std::sync::Arc<std::sync::OnceLock<std::sync::Arc<Pool>>>,
    counters: std::sync::Arc<Counters>,
    wal_hook_ns: std::sync::Arc<std::sync::atomic::AtomicU64>,
) -> Result<()> {
    use std::sync::atomic::{AtomicU8, Ordering::SeqCst};
    let running = std::sync::Arc::<std::sync::Mutex<()>>::default();
    let held = running.clone();
    let (own_log, own_counters) = (counters.log.clone(), counters.clone());
    // None queued or running (0), one queued or running (1), and asked
    // for again meanwhile (2): one reader at a time runs checkpoints, and
    // an ask while it does is its next.
    let state = std::sync::Arc::new(AtomicU8::new(0));
    db.checkpoint_aside(
        running,
        own_log,
        wal_hook_ns,
        move || {
            let Some(pool) = pool.get() else {
                return;
            };
            let was = state.try_update(SeqCst, SeqCst, |s| Some(if s == 0 { 1 } else { 2 }));
            if was != Ok(0) {
                return;
            }
            let room = &pool.room[Priority::Bots as usize];
            let Ok(place) = room.clone().try_acquire_owned() else {
                state.store(0, SeqCst);
                return;
            };
            let mut asked = std::time::Instant::now();
            let mut guard = ReaderGuard::enter(counters.clone());
            let (state, running) = (state.clone(), held.clone());
            pool.push(
                Box::new(move |db: &Database, _: &mut dyn FnMut()| {
                    guard.start();
                    // One that stops short of the log's end, having moved,
                    // runs once more at once: a read the writer's last
                    // commit began can hold it for a moment after.
                    let mut again = false;
                    loop {
                        let started = std::time::Instant::now();
                        let found = {
                            let _running = running.lock().unwrap_or_else(|e| e.into_inner());
                            db.checkpoint()
                        };
                        let mut short = false;
                        if let Ok((frames, copied)) = found
                            && frames >= 0
                        {
                            short = guard.counters.log.note(frames, copied) && copied < frames;
                        }
                        guard
                            .counters
                            .record("checkpoint", None, asked, started, found.is_err());
                        if short && !again {
                            again = true;
                            asked = std::time::Instant::now();
                            continue;
                        }
                        if state.compare_exchange(1, 0, SeqCst, SeqCst).is_ok() {
                            break;
                        }
                        state.store(1, SeqCst);
                        asked = std::time::Instant::now();
                    }
                }),
                place,
                Priority::Bots,
            );
        },
        move |started, failed| {
            own_counters.record("writer_checkpoint", None, started, started, failed)
        },
    )
}

/// The store's main file readable and writable by its owner alone, made so
/// when it is new, before SQLite first opens it: SQLite gives the `-wal`
/// and `-shm` it makes beside the main file that file's mode, so one mode
/// set here covers all three. A store or sidecar an earlier daemon left
/// looser is tightened; they hold every conversation in the clear.
fn owner_only(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    for suffix in ["", "-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        match std::fs::metadata(&sidecar) {
            Ok(found) if found.permissions().mode() & 0o077 != 0 => {
                std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(0o600))?
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// Reads queued for the reader connections, at least twice their most.
const READ_JOBS: usize = 32;

/// Most reader connections by default: one per logical CPU.
pub fn default_readers() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get())
}
/// How long a reader past the first waits for a read before it closes: a
/// pool's idle timeout (HikariCP's and Go's `database/sql` keep a floor of
/// connections and close the rest once idle), short enough that a burst's
/// readers are gone soon after it, long enough that a steady trickle of
/// overlapping reads keeps its readers.
const READER_IDLE: std::time::Duration = std::time::Duration::from_secs(30);
/// SQLite page cache for every open reader together, in KiB: what one
/// reader had alone. Each takes an equal share, so a wide pool holds no
/// more than a narrow one: an idle reader takes its new share as soon as a
/// reader opens or closes, a busy one when its read ends, since only the
/// reader's own thread may touch its connection. A write clears a WAL
/// reader's cache anyway, so under load each reader's share outlives little
/// more than one read.
const READER_CACHE_KIB: usize = 2048;

/// The reader connections, on threads of their own: the first opens with
/// the store and stays; another opens when a read is queued with no reader
/// free for it, up to `most`, and closes after `idle` without a read.
struct Pool {
    path: std::path::PathBuf,
    /// What the worker shares with every reader.
    shared: std::sync::Arc<Shared>,
    most: usize,
    idle: std::time::Duration,
    state: std::sync::Mutex<Readers>,
    wake: std::sync::Condvar,
    /// Room for each priority level's queued reads; a read holds its place
    /// until a reader takes it, so bots' reads never crowd a person's out
    /// of the queue.
    room: [std::sync::Arc<tokio::sync::Semaphore>; 2],
}
struct Readers {
    jobs: std::collections::VecDeque<(ReadJob, tokio::sync::OwnedSemaphorePermit, Priority)>,
    /// Bots' reads running: at most `most`, so a person's read always
    /// finds a reader.
    bots: usize,
    /// A person's reads queued or running, which have one reader past
    /// bots' most.
    people: usize,
    /// Readers open, and of them those free for a read: not running one,
    /// including any still opening, which comes to take the read that
    /// opened it.
    open: usize,
    free: usize,
    /// Changes whenever `open` does, so each reader resizes its cache share.
    generation: u64,
    /// The cache shares the open readers hold, together.
    cache_kib: usize,
    closed: bool,
}
impl Readers {
    /// Whether a queued read needs a reader opened: none is free for it,
    /// and the pool holds fewer than bots' `most`, or one more while a
    /// person's read is queued or running.
    fn opens(&self, most: usize) -> bool {
        self.jobs.len() > self.free && self.open < most + (self.people > 0) as usize
    }
}
impl Pool {
    fn state(&self) -> std::sync::MutexGuard<'_, Readers> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// Queue a read; open a reader for it if none is free for it.
    fn push(
        self: &std::sync::Arc<Self>,
        job: ReadJob,
        place: tokio::sync::OwnedSemaphorePermit,
        priority: Priority,
    ) {
        let mut state = self.state();
        state.jobs.push_back((job, place, priority));
        state.people += (priority == Priority::Person) as usize;
        if state.opens(self.most) {
            state.open += 1;
            state.free += 1;
            state.generation += 1;
            drop(state);
            // The idle readers give up part of their share now.
            self.wake.notify_all();
            let pool = self.clone();
            let spawned = std::thread::Builder::new()
                .name("agent-storage-reader".into())
                .spawn(move || {
                    match Connection::open(&pool.path)
                        .map_err(Error::from)
                        .and_then(|conn| Database::reader(conn, pool.shared.clone()))
                    {
                        Ok(db) => pool.serve(db, false),
                        // The read stays queued for the readers already open.
                        Err(_) => pool.gone(),
                    }
                });
            if spawned.is_err() {
                self.gone();
            }
        } else {
            drop(state);
            self.wake.notify_one();
        }
    }
    fn gone(&self) {
        let mut state = self.state();
        state.open -= 1;
        state.free -= 1;
        state.generation += 1;
        drop(state);
        self.wake.notify_all();
    }
    /// Size this reader's cache to `kib`, its share of the budget, and count
    /// it in the pool's. A failed resize keeps the share it had.
    fn resize(&self, db: &Database, state: &mut Readers, mine: &mut usize, kib: usize) {
        if db.cache_kib(kib).is_ok() {
            state.cache_kib = state.cache_kib - *mine + kib;
            *mine = kib;
        }
    }
    /// Run queued reads until the store closes, or, for a reader past the
    /// first, until it has waited `idle` for one.
    fn serve(&self, db: Database, first: bool) {
        // The generation this reader's share was last sized for, the share,
        // and when it closes if no read comes first.
        let mut sized = None;
        let mut mine = 0;
        let mut idle_until = None;
        loop {
            let (job, priority, generation, kib) = {
                let mut state = self.state();
                loop {
                    let kib = READER_CACHE_KIB / state.open.max(1);
                    // The first read with a reader to spare: a person's,
                    // or a bot's while bots hold fewer than their most.
                    let spare = state.bots < self.most;
                    let next = (state.jobs.iter())
                        .position(|(_, _, priority)| spare || *priority == Priority::Person)
                        .and_then(|at| state.jobs.remove(at));
                    if let Some((job, place, priority)) = next {
                        drop(place);
                        state.free -= 1;
                        state.bots += (priority == Priority::Bots) as usize;
                        idle_until = None;
                        break (job, priority, state.generation, kib);
                    }
                    if state.closed
                        || (!first
                            && idle_until.is_some_and(|until| std::time::Instant::now() >= until))
                    {
                        if !first {
                            state.open -= 1;
                            state.free -= 1;
                            state.generation += 1;
                            state.cache_kib -= mine;
                            drop(state);
                            self.wake.notify_all();
                        }
                        return;
                    }
                    if sized != Some(state.generation) {
                        // Idle, the reader takes its new share at once, not at
                        // its next read: the pool's budget holds while it waits.
                        self.resize(&db, &mut state, &mut mine, kib);
                        sized = Some(state.generation);
                    }
                    state = if first {
                        self.wake.wait(state).unwrap_or_else(|e| e.into_inner())
                    } else {
                        let until = *idle_until
                            .get_or_insert_with(|| std::time::Instant::now() + self.idle);
                        let left = until.saturating_duration_since(std::time::Instant::now());
                        self.wake
                            .wait_timeout(state, left)
                            .unwrap_or_else(|e| e.into_inner())
                            .0
                    };
                }
            };
            if sized != Some(generation) {
                // Sized outside the lock, so the read starts while others queue.
                if db.cache_kib(kib).is_ok() {
                    let mut state = self.state();
                    state.cache_kib = state.cache_kib - mine + kib;
                    mine = kib;
                }
                sized = Some(generation);
            }
            let mut freed = false;
            job(&db, &mut || {
                if !std::mem::replace(&mut freed, true) {
                    self.free(priority);
                }
            });
            if !freed {
                self.free(priority);
            }
        }
    }
    /// Count a reader that ran a read at `priority` free again.
    fn free(&self, priority: Priority) {
        let mut state = self.state();
        state.free += 1;
        match priority {
            Priority::Person => state.people -= 1,
            Priority::Bots => {
                state.bots -= 1;
                // A bot's read held back may run now, on another reader
                // if this one takes a person's.
                if state.jobs.iter().any(|(_, _, queued)| *queued == priority) {
                    self.wake.notify_one();
                }
            }
        }
    }
    fn close(&self) {
        self.state().closed = true;
        self.wake.notify_all();
    }
}
/// The store's hold on its readers: when the last `Store` and `Reader` go,
/// the readers finish what is queued and close.
struct ReadQueue(std::sync::Arc<Pool>);
#[cfg(test)]
impl ReadQueue {
    /// A queue no reader serves, for a store whose reads a test never runs.
    fn unread() -> Self {
        Self(std::sync::Arc::new(Pool {
            path: std::path::PathBuf::new(),
            shared: std::sync::Arc::default(),
            most: 1,
            idle: READER_IDLE,
            state: std::sync::Mutex::new(Readers {
                jobs: std::collections::VecDeque::new(),
                bots: 0,
                people: 0,
                open: 1,
                free: 0,
                generation: 0,
                cache_kib: 0,
                closed: false,
            }),
            wake: std::sync::Condvar::new(),
            room: [(); 2].map(|_| std::sync::Arc::new(tokio::sync::Semaphore::new(1))),
        }))
    }
}
impl Drop for ReadQueue {
    fn drop(&mut self) {
        self.0.close();
    }
}
/// Most jobs one commit carries: one full queue. Under load the worker runs
/// everything already queued, up to this many, inside one transaction and
/// syncs once for all of them; idle, a group is one job and nothing waits
/// for company. The bound caps how long the group's first job waits on the
/// ones behind it.
const GROUP_JOBS: usize = 32;
/// A storage job: run inside its group's transaction, then answered once
/// that group's commit is known, so no caller hears of a write before it
/// is durable.
trait Job: Send {
    fn run(&mut self, db: &mut Database);
    fn pruning_bot(&self) -> Option<&str>;
    fn error(&self) -> Option<&Error>;
    fn timing(&self) -> Timing;
    fn who(&self) -> Option<&Who>;
    fn answer(self: Box<Self>, failure: Option<&Error>);
}
/// A job's clock readings, counted once its group is answered: when it was
/// queued, how long it waited for the worker, and how long it ran. A job
/// that never ran (its group could not begin) waited until its answer.
#[derive(Clone, Copy)]
struct Timing {
    label: &'static str,
    queued: std::time::Instant,
    waited_ns: u64,
    ran_ns: Option<u64>,
    /// Answered `storage_error`: its own SQLite failure, or its group's.
    storage_error: bool,
}
struct Queued<F, T> {
    operation: Option<F>,
    pruning_bot: Option<String>,
    outcome: Option<Result<T>>,
    reply: oneshot::Sender<Result<T>>,
    timing: Timing,
    who: Option<std::sync::Arc<Who>>,
}
impl<F, T> Job for Queued<F, T>
where
    F: FnOnce(&mut Database) -> Result<T> + Send,
    T: Send,
{
    fn run(&mut self, db: &mut Database) {
        let started = std::time::Instant::now();
        if let Some(operation) = self.operation.take() {
            let mark = db.job_mark();
            let outcome = operation(db);
            if outcome.is_err() {
                db.job_failed(mark);
            }
            self.outcome = Some(outcome);
        }
        self.timing.waited_ns = (started - self.timing.queued).as_nanos() as u64;
        self.timing.ran_ns = Some(started.elapsed().as_nanos() as u64);
    }
    fn pruning_bot(&self) -> Option<&str> {
        self.pruning_bot.as_deref()
    }
    fn error(&self) -> Option<&Error> {
        self.outcome
            .as_ref()
            .and_then(|outcome| outcome.as_ref().err())
    }
    fn timing(&self) -> Timing {
        self.timing
    }
    fn who(&self) -> Option<&Who> {
        self.who.as_deref()
    }
    fn answer(self: Box<Self>, failure: Option<&Error>) {
        // A job's own error was decided against writes that the failed
        // commit took back, so it no longer describes the store.
        let outcome = match (failure, self.outcome) {
            (Some(error), _) => Err(error.clone()),
            (None, Some(outcome)) => outcome,
            _ => Err(Error::new("storage_error")),
        };
        let _ = self.reply.send(outcome);
    }
}
/// Storage worker counters: how long jobs queued for the worker, how long
/// they ran on it, and how long until their callers were answered, in total
/// and per operation. Queued versus ran says whether the worker or the disk
/// is the bottleneck; answered adds the wait for the rest of the group and
/// its commit, which a cheap job pays when it shares a group with costly
/// ones. The per-operation histograms say which jobs make the tail, and the
/// group record says how large groups get and how long each one's oldest job
/// waited for its answer. One short lock per group, and per read; no
/// allocation once an operation has been seen.
#[derive(Default)]
pub struct Counters {
    inner: std::sync::Mutex<Inner>,
    /// How the history index's thread fares, apart from the store's jobs:
    /// its work comes in the background, as much as the store has new.
    pub(super) index: history_index::Health,
    /// What the WAL's checkpoints found.
    log: std::sync::Arc<db::LogState>,
    writer_queued: std::sync::atomic::AtomicUsize,
    writer_queued_peak: std::sync::atomic::AtomicUsize,
    readers_queued: std::sync::atomic::AtomicUsize,
    readers_queued_peak: std::sync::atomic::AtomicUsize,
    commit_fsync: AtomicHistogram,
    wal_hook_checkpoint: AtomicHistogram,
}
#[derive(Default, Clone)]
struct Inner {
    operations: std::collections::HashMap<&'static str, Operation>,
    groups: Groups,
    /// The last [`SLOW_KEPT`] store jobs and commits that took
    /// [`SLOW_NS`] or more, oldest first.
    slow: std::collections::VecDeque<Slow>,
    /// The same for the service loop's holds, kept apart so a stalled
    /// store's slow jobs never push out the holds that explain a freeze.
    held: std::collections::VecDeque<Slow>,
}
/// An operation slow enough to name, for `stats`: what it was, where it
/// ran (a store job, a commit, or the service loop's hold on a request or
/// a chore of its own), the bot a store job's request named and the
/// program whose request it was, when it ended and how long it took.
#[derive(Clone)]
struct Slow {
    at_ms: u64,
    op: &'static str,
    kind: &'static str,
    bot: Option<String>,
    program: Option<String>,
    label: Option<String>,
    ns: u64,
}
/// Who asked for a store job: the bot its request names, when it names
/// one, the program of the session that sent it, and whose reads that
/// session's are. The bot and program are read only when the job is slow,
/// for its entry in `stats`.
#[derive(Debug, Default)]
pub struct Who {
    pub bot: Option<Box<str>>,
    pub program: Option<std::sync::Arc<str>>,
    pub priority: Priority,
}
/// Whose reads the reader pool runs, as Kubernetes' API Priority and
/// Fairness keeps a priority level for each kind of work: a person's, such
/// as a window's, or bots', which are every other read, a turn's own
/// among them. Bots' reads hold at most the pool's readers, and a
/// person's may open one more, so a person's read never waits for bots'
/// reads to end, and bots keep every reader they had.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    #[default]
    Person,
    Bots,
}
impl Priority {
    /// The level of the reads queued now: the session's that asked, or
    /// bots' when no session did.
    pub fn current() -> Self {
        asking().map_or(Priority::Bots, |who| who.priority)
    }
}
tokio::task_local! {
    /// Who asked for the jobs queued in this scope: a request, around its
    /// dispatch and the tasks that answer it.
    static ASKED: Option<std::sync::Arc<Who>>;
}
/// Run `work` as asked by `who`: the store jobs it queues carry `who`.
pub async fn asked_by<F: std::future::Future>(who: Who, work: F) -> F::Output {
    ASKED.scope(Some(std::sync::Arc::new(who)), work).await
}
/// `work`, to run in a task of its own, its store jobs carrying who asked
/// for this scope's.
pub fn carry<F: std::future::Future>(work: F) -> impl std::future::Future<Output = F::Output> {
    ASKED.scope(asking(), work)
}
/// Who asked for the jobs queued now, if a request did. Not inlined: each
/// of the many kinds of job queued would carry its own copy.
#[inline(never)]
fn asking() -> Option<std::sync::Arc<Who>> {
    ASKED.try_with(Clone::clone).ok().flatten()
}
/// What counts as slow: a second.
pub const SLOW_NS: u64 = 1_000_000_000;
/// How many slow operations are kept.
const SLOW_KEPT: usize = 100;
impl Inner {
    /// A store job that ran `ns`, asked for by `who`: kept when it is slow.
    fn job(&mut self, op: &'static str, who: Option<&Who>, ns: u64) {
        let bot = who.and_then(|who| who.bot.as_deref());
        let program = who.and_then(|who| who.program.as_deref());
        self.slow(op, "store", bot, program, None, ns);
    }
    fn slow(
        &mut self,
        op: &'static str,
        kind: &'static str,
        bot: Option<&str>,
        program: Option<&str>,
        label: Option<&str>,
        ns: u64,
    ) {
        if ns < SLOW_NS {
            return;
        }
        let kept = match kind {
            "loop" => &mut self.held,
            _ => &mut self.slow,
        };
        if kept.len() == SLOW_KEPT {
            kept.pop_front();
        }
        let at_ms = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH))
            .map_or(0, |since| since.as_millis() as u64);
        kept.push_back(Slow {
            at_ms,
            op,
            kind,
            bot: bot.map(str::to_owned),
            program: program.map(str::to_owned),
            label: label.map(str::to_owned),
            ns,
        });
    }
}
/// Upper bounds of the latency buckets, in microseconds; the last bucket is
/// everything above the last bound. Log-spaced, so a histogram of fourteen
/// counters covers a microsecond read and a second-long retention pass.
pub const BUCKETS_US: [u64; 13] = [
    100, 250, 500, 1_000, 2_500, 5_000, 10_000, 25_000, 50_000, 100_000, 250_000, 500_000,
    1_000_000,
];
/// Upper bounds of the group-size buckets, in jobs; the last is the cap.
const GROUP_SIZES: [usize; 6] = [1, 2, 4, 8, 16, GROUP_JOBS];
#[derive(Default, Clone)]
struct Operation {
    count: u64,
    queued_ns: u64,
    ran_ns: u64,
    answered_ns: u64,
    slowest_ns: u64,
    slowest_answered_ns: u64,
    storage_errors: u64,
    ran: [u64; BUCKETS_US.len() + 1],
    queued: [u64; BUCKETS_US.len() + 1],
    answered: [u64; BUCKETS_US.len() + 1],
}
impl Operation {
    fn add(&mut self, queued_ns: u64, ran_ns: u64, answered_ns: u64, storage_error: bool) {
        self.count += 1;
        self.storage_errors += u64::from(storage_error);
        self.queued_ns += queued_ns;
        self.ran_ns += ran_ns;
        self.answered_ns += answered_ns;
        self.slowest_ns = self.slowest_ns.max(ran_ns);
        self.slowest_answered_ns = self.slowest_answered_ns.max(answered_ns);
        self.ran[bucket(ran_ns)] += 1;
        self.queued[bucket(queued_ns)] += 1;
        self.answered[bucket(answered_ns)] += 1;
    }
}
/// Answered groups: how many jobs each carried, and how long each group's
/// oldest job waited from queueing to its answer.
#[derive(Default, Clone)]
struct Groups {
    count: u64,
    jobs: u64,
    sizes: [u64; GROUP_SIZES.len()],
    oldest: [u64; BUCKETS_US.len() + 1],
    slowest_oldest_ns: u64,
}
/// The latency bucket of `ns`, among [`BUCKETS_US`].
pub fn bucket(ns: u64) -> usize {
    let us = ns / 1_000;
    BUCKETS_US
        .iter()
        .position(|bound| us < *bound)
        .unwrap_or(BUCKETS_US.len())
}
/// Fixed-size 14-bucket latency histogram over [`BUCKETS_US`] for
/// single-threaded callers (136 bytes, zero allocations).
#[derive(Default, Clone, Copy)]
pub struct Histogram {
    count: u64,
    total_ns: u64,
    slowest_ns: u64,
    buckets: [u64; BUCKETS_US.len() + 1],
}
impl Histogram {
    #[inline]
    pub fn record_ns(&mut self, ns: u64) {
        self.count += 1;
        self.total_ns = self.total_ns.saturating_add(ns);
        self.slowest_ns = self.slowest_ns.max(ns);
        self.buckets[bucket(ns)] += 1;
    }
    #[inline]
    pub fn record(&mut self, elapsed: std::time::Duration) {
        self.record_ns(elapsed.as_nanos().min(u64::MAX as u128) as u64);
    }
    pub fn snapshot(&self) -> serde_json::Value {
        serde_json::json!({
            "count": self.count,
            "total_ms": self.total_ns / 1_000_000,
            "slowest_ms": self.slowest_ns / 1_000_000,
            "buckets": self.buckets,
        })
    }
    pub fn snapshot_with_bounds(&self) -> serde_json::Value {
        let mut value = self.snapshot();
        value["buckets_us"] = serde_json::json!(BUCKETS_US);
        value
    }
}
/// Lock-free fixed-size 14-bucket latency histogram over [`BUCKETS_US`]
/// (136 bytes, zero allocations on hot paths).
#[derive(Default)]
pub struct AtomicHistogram {
    count: std::sync::atomic::AtomicU64,
    total_ns: std::sync::atomic::AtomicU64,
    slowest_ns: std::sync::atomic::AtomicU64,
    buckets: [std::sync::atomic::AtomicU64; BUCKETS_US.len() + 1],
}
impl AtomicHistogram {
    #[inline]
    pub fn record_ns(&self, ns: u64) {
        use std::sync::atomic::Ordering::Relaxed;
        self.count.fetch_add(1, Relaxed);
        self.total_ns.fetch_add(ns, Relaxed);
        self.slowest_ns.fetch_max(ns, Relaxed);
        self.buckets[bucket(ns)].fetch_add(1, Relaxed);
    }
    #[inline]
    pub fn record(&self, elapsed: std::time::Duration) {
        self.record_ns(elapsed.as_nanos().min(u64::MAX as u128) as u64);
    }
    pub fn snapshot(&self) -> serde_json::Value {
        use std::sync::atomic::Ordering::Relaxed;
        let count = self.count.load(Relaxed);
        let total_ns = self.total_ns.load(Relaxed);
        let slowest_ns = self.slowest_ns.load(Relaxed);
        let buckets = self.buckets.each_ref().map(|b| b.load(Relaxed));
        serde_json::json!({
            "count": count,
            "total_ms": total_ns / 1_000_000,
            "slowest_ms": slowest_ns / 1_000_000,
            "buckets": buckets,
        })
    }
    pub fn snapshot_with_bounds(&self) -> serde_json::Value {
        let mut value = self.snapshot();
        value["buckets_us"] = serde_json::json!(BUCKETS_US);
        value
    }
}
/// Tracks a reader job from queueing until a reader thread starts running it,
/// decrementing even if the caller is cancelled before dispatch.
struct ReaderGuard {
    counters: std::sync::Arc<Counters>,
    queued: bool,
}
impl ReaderGuard {
    fn enter(counters: std::sync::Arc<Counters>) -> Self {
        use std::sync::atomic::Ordering::Relaxed;
        let depth = counters.readers_queued.fetch_add(1, Relaxed) + 1;
        counters.readers_queued_peak.fetch_max(depth, Relaxed);
        Self {
            counters,
            queued: true,
        }
    }
    fn start(&mut self) {
        if self.queued {
            self.queued = false;
            self.counters
                .readers_queued
                .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}
impl Drop for ReaderGuard {
    fn drop(&mut self) {
        self.start();
    }
}
impl Counters {
    /// A job answered as soon as it ran: reads, which join no group. The
    /// answer leaves once this lock is released, so waiting for it counts.
    fn record(
        &self,
        label: &'static str,
        who: Option<&Who>,
        queued: std::time::Instant,
        started: std::time::Instant,
        storage_error: bool,
    ) {
        let ran_ns = started.elapsed().as_nanos() as u64;
        let mut inner = self.inner.lock().unwrap();
        inner.operations.entry(label).or_default().add(
            started.saturating_duration_since(queued).as_nanos() as u64,
            ran_ns,
            queued.elapsed().as_nanos() as u64,
            storage_error,
        );
        inner.job(label, who, ran_ns);
    }
    /// A hold of the service loop, by a request from a session of
    /// `program` with `label`, or by the loop's own chore: kept when it is
    /// slow.
    pub fn held(&self, op: &'static str, program: Option<&str>, label: Option<&str>, ns: u64) {
        if ns >= SLOW_NS {
            (self.inner.lock().unwrap()).slow(op, "loop", None, program, label, ns);
        }
    }
    /// The slow operations kept, the store's and the loop's together,
    /// newest first.
    pub fn slow(&self) -> serde_json::Value {
        let mut slow: Vec<Slow> = {
            let inner = self.inner.lock().unwrap();
            (inner.slow.iter().rev())
                .chain(inner.held.iter().rev())
                .cloned()
                .collect()
        };
        // Each list newest first, so a stable sort keeps their order.
        slow.sort_by_key(|slow| std::cmp::Reverse(slow.at_ms));
        (slow.iter())
            .map(|slow| {
                let mut row = serde_json::json!({"at_ms": slow.at_ms, "op": slow.op,
                    "kind": slow.kind, "ms": slow.ns / 1_000_000});
                if let Some(bot) = &slow.bot {
                    row["bot"] = bot.as_str().into();
                }
                if let Some(program) = &slow.program {
                    row["program"] = program.as_str().into();
                }
                if let Some(label) = &slow.label {
                    row["label"] = label.as_str().into();
                }
                row
            })
            .collect()
    }
    /// A group whose callers are answered once this lock is released, with
    /// its COMMIT time when it began.
    fn group<'a>(
        &self,
        jobs: impl Iterator<Item = (Timing, Option<&'a Who>)>,
        commit_ns: Option<u64>,
    ) {
        let mut inner = self.inner.lock().unwrap();
        // A `stats` snapshot holding the lock delays every answer.
        let answered = std::time::Instant::now();
        let (mut oldest, mut size) = (0, 0);
        for (job, who) in jobs {
            size += 1;
            let residence = answered.saturating_duration_since(job.queued).as_nanos() as u64;
            oldest = oldest.max(residence);
            let (queued_ns, ran_ns) = match job.ran_ns {
                Some(ran_ns) => (job.waited_ns, ran_ns),
                None => (residence, 0),
            };
            inner.operations.entry(job.label).or_default().add(
                queued_ns,
                ran_ns,
                residence,
                job.storage_error,
            );
            inner.job(job.label, who, ran_ns);
        }
        if let Some(commit_ns) = commit_ns {
            inner
                .operations
                .entry("commit")
                .or_default()
                .add(0, commit_ns, commit_ns, false);
            inner.slow("commit", "store", None, None, None, commit_ns);
        }
        let groups = &mut inner.groups;
        groups.count += 1;
        groups.jobs += size as u64;
        groups.sizes[GROUP_SIZES
            .iter()
            .position(|bound| size <= *bound)
            .unwrap_or(GROUP_SIZES.len() - 1)] += 1;
        groups.oldest[bucket(oldest)] += 1;
        groups.slowest_oldest_ns = groups.slowest_oldest_ns.max(oldest);
    }
    fn snapshot(&self) -> serde_json::Value {
        // Copy the small fixed-size records while locked; JSON construction
        // and aggregate sums cannot stall the worker or observe later writes.
        let inner = self.inner.lock().unwrap().clone();
        let (mut jobs, mut queued_ns, mut ran_ns, mut answered_ns) = (0u64, 0u64, 0u64, 0u64);
        let mut storage_errors = 0u64;
        let mut out = serde_json::Map::new();
        for (label, o) in inner.operations.iter() {
            jobs += o.count;
            queued_ns += o.queued_ns;
            ran_ns += o.ran_ns;
            answered_ns += o.answered_ns;
            storage_errors += o.storage_errors;
            out.insert(
                (*label).to_owned(),
                serde_json::json!({"count": o.count, "queued_ms": o.queued_ns / 1_000_000,
                    "ran_ms": o.ran_ns / 1_000_000, "answered_ms": o.answered_ns / 1_000_000,
                    "slowest_ms": o.slowest_ns / 1_000_000,
                    "slowest_answered_ms": o.slowest_answered_ns / 1_000_000,
                    "storage_errors": o.storage_errors,
                    "ran": o.ran, "queued": o.queued, "answered": o.answered}),
            );
        }
        let g = &inner.groups;
        serde_json::json!({
            "jobs": jobs,
            "queued_ms": queued_ns / 1_000_000,
            "ran_ms": ran_ns / 1_000_000,
            "answered_ms": answered_ns / 1_000_000,
            "storage_errors": storage_errors,
            "buckets_us": BUCKETS_US,
            "operations": out,
            "history_index": self.index.json(),
            "groups": {"count": g.count, "jobs": g.jobs, "size_bounds": GROUP_SIZES,
                "sizes": g.sizes, "oldest": g.oldest,
                "slowest_oldest_ms": g.slowest_oldest_ns / 1_000_000},
        })
    }
}
/// A queued job's answer, ready once its group's commit is known.
pub struct Answer<T>(oneshot::Receiver<Result<T>>);
impl<T> std::future::Future for Answer<T> {
    type Output = Result<T>;
    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<T>> {
        std::pin::Pin::new(&mut self.0)
            .poll(context)
            .map(|answer| answer.unwrap_or_else(|_| Err(Error::new("storage_worker_failed"))))
    }
}
/// Room on the storage worker's queue: a job sent through it is queued at
/// once, with nothing left to wait for before the worker holds it, and is
/// timed from when the room was asked for.
pub struct Slot<'a>(
    mpsc::Permit<'a, Box<dyn Job>>,
    std::time::Instant,
    &'a Counters,
);
impl Slot<'_> {
    /// Queue a job, counted under `label` as `Store::op` counts it.
    pub fn op<T: Send + 'static>(
        self,
        label: &'static str,
        operation: impl FnOnce(&mut Database) -> Result<T> + Send + 'static,
    ) -> Answer<T> {
        self.send(label, None, operation)
    }
    fn send<T: Send + 'static>(
        self,
        label: &'static str,
        pruning_bot: Option<String>,
        operation: impl FnOnce(&mut Database) -> Result<T> + Send + 'static,
    ) -> Answer<T> {
        use std::sync::atomic::Ordering::Relaxed;
        let (reply, receiver) = oneshot::channel();
        let depth = self.2.writer_queued.fetch_add(1, Relaxed) + 1;
        self.2.writer_queued_peak.fetch_max(depth, Relaxed);
        self.0.send(Box::new(Queued {
            operation: Some(operation),
            pruning_bot,
            outcome: None,
            reply,
            timing: Timing {
                label,
                queued: self.1,
                waited_ns: 0,
                ran_ns: None,
                storage_error: false,
            },
            who: asking(),
        }));
        Answer(receiver)
    }
}
#[derive(Clone)]
pub struct Store {
    sender: mpsc::Sender<Box<dyn Job>>,
    reader: std::sync::Arc<ReadQueue>,
    shared: std::sync::Arc<Shared>,
    path: std::sync::Arc<std::path::PathBuf>,
    counters: std::sync::Arc<Counters>,
    /// Whether a shrink runs ([`Store::shrink`]): one at a time.
    shrinking: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        // SQLite's message and other rusqlite variants can contain SQL,
        // paths or caller data. Numeric engine codes are safe diagnostics.
        match error {
            rusqlite::Error::SqliteFailure(code, _)
            | rusqlite::Error::SqlInputError { error: code, .. } => Self::with(
                "storage_error",
                format!(
                    "sqlite_primary={} sqlite_extended={}",
                    code.extended_code.get() & 255,
                    code.extended_code.get()
                ),
            ),
            _ => Self::new("storage_error"),
        }
    }
}

impl Store {
    /// Cache namespace for this physical store file. The persisted lineage
    /// survives a copy; the file identity keeps live copies from sharing a
    /// provider cache lane while preserving affinity across daemon restarts.
    pub fn instance_identity(&self, lineage: i64) -> Result<u128> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = std::fs::metadata(self.path.as_path())?;
            let mut input = [0u8; 24];
            input[..8].copy_from_slice(&lineage.to_be_bytes());
            input[8..16].copy_from_slice(&metadata.dev().to_be_bytes());
            input[16..].copy_from_slice(&metadata.ino().to_be_bytes());
            let hash = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &input);
            Ok(u128::from_be_bytes(hash.as_ref()[..16].try_into().unwrap()))
        }
        #[cfg(not(unix))]
        {
            let _ = lineage;
            crate::fail("store_platform_unsupported")
        }
    }

    /// Open the store and its publication stream. The worker publishes
    /// what each group of jobs committed, in commit order, before taking
    /// the next group; the stream is bounded, so a publisher that stops
    /// reading eventually holds the worker, never memory.
    pub async fn open(path: &Path) -> Result<(Self, mpsc::Receiver<Publication>)> {
        Self::open_with(path, default_readers()).await
    }
    /// `open` with at most `readers` reader connections (at least one).
    pub async fn open_with(
        path: &Path,
        readers: usize,
    ) -> Result<(Self, mpsc::Receiver<Publication>)> {
        Self::open_pooled(path, readers, READER_IDLE, Durability::Full, None, None).await
    }
    /// `open_with`, waiting up to `wait` for the process that owns the
    /// store to let it go rather than refusing at once: a daemon started
    /// to replace an older one while it drains. The wait is the kernel's
    /// (a blocking `flock`), so the moment the owner exits this one holds
    /// the store, before any other start that only tries can take it.
    pub async fn open_awaiting(
        path: &Path,
        readers: usize,
        wait: std::time::Duration,
    ) -> Result<(Self, mpsc::Receiver<Publication>)> {
        Self::open_pooled(
            path,
            readers,
            READER_IDLE,
            Durability::Full,
            Some(wait),
            None,
        )
        .await
    }
    /// `open_with`, or `open_awaiting` with a `wait`, telling `owned` the
    /// moment the store is this process's, before its own opening (an
    /// upgrade perhaps) begins: a daemon answers on its socket from then.
    /// Commits sync as `durability` asks.
    pub async fn open_owning(
        path: &Path,
        readers: usize,
        durability: Durability,
        wait: Option<std::time::Duration>,
        owned: oneshot::Sender<()>,
    ) -> Result<(Self, mpsc::Receiver<Publication>)> {
        Self::open_pooled(path, readers, READER_IDLE, durability, wait, Some(owned)).await
    }
    async fn open_pooled(
        path: &Path,
        readers: usize,
        idle: std::time::Duration,
        durability: Durability,
        wait: Option<std::time::Duration>,
        owned: Option<oneshot::Sender<()>>,
    ) -> Result<(Self, mpsc::Receiver<Publication>)> {
        let path = path.to_path_buf();
        let (sender, mut receiver) = mpsc::channel::<Box<dyn Job>>(GROUP_JOBS);
        let counters = std::sync::Arc::<Counters>::default();
        let worker_counters = counters.clone();
        let (publisher, publications) = mpsc::channel::<Publication>(1024);
        let (ready, opened) = oneshot::channel();
        // Said once the owner lock is held, so a wait for it is bounded
        // here while the store's own opening, a migration perhaps, is not.
        let (locked, held) = oneshot::channel::<()>();
        // The reader pool, once open, where the writer's checkpoints go.
        let checkpoint_pool =
            std::sync::Arc::<std::sync::OnceLock<std::sync::Arc<Pool>>>::default();
        let worker_pool = checkpoint_pool.clone();
        std::thread::Builder::new()
            .name("agent-storage".into())
            .spawn(move || {
                #[allow(clippy::type_complexity)]
                let opened: Result<(
                    Database,
                    File,
                    std::path::PathBuf,
                    history_index::Running,
                    std::sync::Arc<std::sync::atomic::AtomicU64>,
                )> = (|| {
                    if let Some(parent) = path.parent() {
                        // A folder made here is the daemon's user's alone;
                        // one that exists keeps the mode its maker gave it.
                        std::fs::DirBuilder::new()
                            .recursive(true)
                            .mode(0o700)
                            .create(parent)?;
                    }
                    // Resolve existing files and parent-directory aliases without
                    // opening an extra handle to SQLite's own lock target.
                    let path = match std::fs::canonicalize(&path) {
                        Ok(path) => path,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            if std::fs::symlink_metadata(&path).is_ok() {
                                return crate::fail("store_path_unresolved");
                            }
                            let parent = path
                                .parent()
                                .filter(|p| !p.as_os_str().is_empty())
                                .unwrap_or(Path::new("."));
                            std::fs::canonicalize(parent)?
                                .join(path.file_name().ok_or(Error::new("invalid_store_path"))?)
                        }
                        Err(error) => return Err(error.into()),
                    };
                    let mut lock_path = path.as_os_str().to_os_string();
                    lock_path.push(".owner-lock");
                    // Append rather than replace the suffix, so distinct files
                    // sharing a stem still have distinct ownership locks.
                    let lock = OpenOptions::new()
                        .create(true)
                        .truncate(false)
                        .read(true)
                        .write(true)
                        .mode(0o600)
                        .open(lock_path)?;
                    match lock.try_lock() {
                        Ok(()) => {}
                        Err(_) if wait.is_none() => return crate::fail("store_already_owned"),
                        Err(_) => loop {
                            match lock.lock() {
                                Ok(()) => break,
                                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                                Err(error) => return Err(error.into()),
                            }
                        },
                    }
                    // A waiter that gave up lets the store go at once.
                    if locked.send(()).is_err() {
                        return crate::fail("store_already_owned");
                    }
                    if let Some(owned) = owned {
                        let _ = owned.send(());
                    }
                    // SQLite WAL sidecars cannot safely follow hard-link aliases.
                    #[cfg(unix)]
                    match std::fs::metadata(&path) {
                        Ok(metadata) => {
                            use std::os::unix::fs::MetadataExt;
                            if metadata.nlink() != 1 {
                                return crate::fail("store_hard_links_unsupported");
                            }
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error.into()),
                    }
                    owner_only(&path)?;
                    let mut db = Database::initialize(Connection::open(&path)?)?;
                    db.durability(durability)?;
                    // The history index is kept beside the store by a
                    // thread of its own; its file is made here, the
                    // store's user's alone, before any reader attaches it.
                    // One SQLite can't read is kept aside and built anew.
                    history_index::set_aside_if_damaged(&path);
                    owner_only(&history_index::path(&path))?;
                    let indexing =
                        history_index::Running::start(path.clone(), worker_counters.clone())?;
                    let wal_hook_ns = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
                    checkpoints(
                        &mut db,
                        worker_pool,
                        worker_counters.clone(),
                        wal_hook_ns.clone(),
                    )?;
                    Ok((db, lock, path, indexing, wal_hook_ns))
                })();
                match opened {
                    Ok((mut db, _lock, path, indexing, wal_hook_ns)) => {
                        let mut watermark = match db.last_event_id() {
                            Ok(id) => id,
                            Err(error) => {
                                let _ = ready.send(Err(error));
                                return;
                            }
                        };
                        db.shared().set_watermark(watermark);
                        let _ = ready.send(Ok((path, db.shared())));
                        let mut group: Vec<Box<dyn Job>> = Vec::with_capacity(GROUP_JOBS);
                        let mut deferred = None;
                        while let Some(job) = deferred.take().or_else(|| receiver.blocking_recv()) {
                            worker_counters
                                .writer_queued
                                .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                            group.push(job);
                            let begun = db.begin_group();
                            if begun.is_ok() {
                                let mut ran = 0;
                                // Whatever queued while the last group
                                // synced shares this one's sync.
                                loop {
                                    group[ran].run(&mut db);
                                    ran += 1;
                                    if !db.in_group() || group.len() == GROUP_JOBS {
                                        break;
                                    }
                                    match receiver.try_recv() {
                                        Ok(job) => {
                                            // Retention must see prior same-bot completions
                                            // only after their events have been published.
                                            // The group is bounded; no map or SQL lookup is
                                            // needed, and independent bots still batch.
                                            if job.pruning_bot().is_some_and(|bot| {
                                                group
                                                    .iter()
                                                    .any(|prior| prior.pruning_bot() == Some(bot))
                                            }) {
                                                deferred = Some(job);
                                                break;
                                            }
                                            worker_counters
                                                .writer_queued
                                                .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                                            group.push(job);
                                        }
                                        Err(_) => break,
                                    }
                                }
                            }
                            let mut commit_ns = None;
                            let committed = begun.and_then(|()| {
                                wal_hook_ns.store(0, std::sync::atomic::Ordering::Relaxed);
                                let started = std::time::Instant::now();
                                let committed = db.commit_group();
                                let total_ns =
                                    started.elapsed().as_nanos().min(u64::MAX as u128) as u64;
                                let hook_ns =
                                    wal_hook_ns.swap(0, std::sync::atomic::Ordering::Relaxed);
                                worker_counters
                                    .commit_fsync
                                    .record_ns(total_ns.saturating_sub(hook_ns));
                                if hook_ns > 0 {
                                    worker_counters.wal_hook_checkpoint.record_ns(hook_ns);
                                }
                                commit_ns = Some(total_ns);
                                committed
                            });
                            let failure = committed.err().map(|error| {
                                // A statement can make SQLite roll back the entire
                                // transaction. Preserve that statement's error,
                                // not just the subsequent missing-transaction check.
                                let error = if error.code == "storage_group_rolled_back" {
                                    group
                                        .last()
                                        .and_then(|job| job.error())
                                        .cloned()
                                        .unwrap_or(error)
                                } else {
                                    error
                                };
                                if error.code == "storage_error" {
                                    error
                                } else {
                                    Error::new("storage_error")
                                }
                            });
                            // A group that did not commit leaves nothing
                            // durable; its bookkeeping goes with it. If the
                            // recount fails too, the next group retries it
                            // before running anything.
                            if failure.is_some() {
                                let _ = db.abandon_group();
                            }
                            // Counted before answering, so a caller's own job is
                            // in any stats it reads next; about a microsecond.
                            worker_counters.group(
                                group.iter().map(|job| {
                                    let timing = Timing {
                                        storage_error: failure.is_some()
                                            || job
                                                .error()
                                                .is_some_and(|e| e.code == "storage_error"),
                                        ..job.timing()
                                    };
                                    (timing, job.who())
                                }),
                                commit_ns,
                            );
                            // The calls it ended are told before anyone
                            // hears of their ends; a group that did not
                            // commit ended none.
                            db.tell_calls_ended();
                            for job in group.drain(..) {
                                job.answer(failure.as_ref());
                            }
                            let _ = db.publish_since(&mut watermark, |publication| {
                                publisher.blocking_send(publication).is_ok()
                            });
                            indexing.wake();
                        }
                        // What it holds for calls still running is kept,
                        // and it and its index close, before the owner lock
                        // is let go.
                        let _ = db.keep_held_steps();
                        drop(indexing);
                        drop(db);
                    }
                    Err(error) => {
                        let _ = ready.send(Err(error));
                    }
                }
            })?;
        // A sender dropped unsent is a failure before the lock, which the
        // worker reports as it opens.
        if let Some(wait) = wait
            && tokio::time::timeout(wait, held).await.is_err()
        {
            return crate::fail_with(
                "store_already_owned",
                format!("its owner did not let it go within {}s", wait.as_secs()),
            );
        }
        let (store_path, shared) = opened
            .await
            .map_err(|_| Error::new("storage_worker_failed"))??;
        // Reader connections, each on its own thread, for reads that carry
        // bytes rather than decide anything: streaming a context window out
        // of the store must not hold every other bot's commit behind it, and
        // one deep history read must not hold the others. WAL readers do not
        // block each other or the writer. They open after the worker, so the
        // file, its WAL, and the current schema exist, and each sees a job's
        // writes once that job is answered. They share one queue, each taking
        // the next job when it is free. The first opens here, so a store that
        // cannot be read fails to open; the rest open as reads wait.
        let most = readers.max(1);
        let pool = std::sync::Arc::new(Pool {
            path: store_path.clone(),
            shared: shared.clone(),
            most,
            idle,
            state: std::sync::Mutex::new(Readers {
                jobs: std::collections::VecDeque::new(),
                bots: 0,
                people: 0,
                open: 1,
                free: 1,
                generation: 0,
                cache_kib: 0,
                closed: false,
            }),
            wake: std::sync::Condvar::new(),
            room: [(); 2]
                .map(|_| std::sync::Arc::new(tokio::sync::Semaphore::new(READ_JOBS.max(2 * most)))),
        });
        let (ready, opened) = oneshot::channel();
        let serving = pool.clone();
        std::thread::Builder::new()
            .name("agent-storage-reader".into())
            .spawn(move || {
                match Connection::open(&serving.path)
                    .map_err(Error::from)
                    .and_then(|conn| Database::reader(conn, serving.shared.clone()))
                {
                    Ok(db) => {
                        let _ = ready.send(Ok(()));
                        serving.serve(db, true);
                    }
                    Err(error) => {
                        let _ = ready.send(Err(error));
                    }
                }
            })?;
        opened
            .await
            .map_err(|_| Error::new("storage_worker_failed"))??;
        // From here the writer's checkpoints go to the readers.
        let _ = checkpoint_pool.set(pool.clone());
        let reader = std::sync::Arc::new(ReadQueue(pool));
        Ok((
            Self {
                sender,
                reader,
                shared,
                path: std::sync::Arc::new(store_path),
                counters,
                shrinking: Default::default(),
            },
            publications,
        ))
    }

    /// The store's own counters, which the service loop adds its slow
    /// holds to.
    pub fn counters(&self) -> std::sync::Arc<Counters> {
        self.counters.clone()
    }
    /// Worker counters and on-disk size, for `stats`.
    pub fn stats(&self) -> serde_json::Value {
        use std::sync::atomic::Ordering::Relaxed;
        let size = |suffix: &str| {
            let mut name = self.path.as_os_str().to_owned();
            name.push(suffix);
            std::fs::metadata(name).map(|m| m.len()).unwrap_or(0)
        };
        let mut stats = self.counters.snapshot();
        let readers = self.reader.0.state();
        stats["readers"] = serde_json::json!({
            "open": readers.open,
            "most": self.reader.0.most,
            "cache_kib": readers.cache_kib,
        });
        drop(readers);
        stats["writer_queued"] = self.counters.writer_queued.load(Relaxed).into();
        stats["writer_queued_peak"] = self.counters.writer_queued_peak.load(Relaxed).into();
        stats["readers_queued"] = self.counters.readers_queued.load(Relaxed).into();
        stats["readers_queued_peak"] = self.counters.readers_queued_peak.load(Relaxed).into();
        stats["commit_fsync"] = self.counters.commit_fsync.snapshot();
        stats["wal_hook_checkpoint"] = self.counters.wal_hook_checkpoint.snapshot();
        stats["checkpoints"] = self.counters.log.json();
        stats["bytes"] = size("").into();
        stats["wal_bytes"] = size("-wal").into();
        stats
    }

    /// Latest committed event cursor seen by the storage worker, for `hub.publisher_lag`.
    pub fn watermark(&self) -> i64 {
        self.shared.watermark()
    }

    /// Run a job on the storage worker, counted under `label`: the store
    /// method it performs, as `stats` reports it.
    pub async fn op<T: Send + 'static>(
        &self,
        label: &'static str,
        operation: impl FnOnce(&mut Database) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.enqueue(label, None, operation).await
    }
    /// Run a job that is queued even if its caller stops waiting for it,
    /// as a pause stops a summary: a charge for what a provider already
    /// billed, which must reach the store whatever happens to the caller.
    pub async fn op_kept<T: Send + 'static>(
        &self,
        label: &'static str,
        operation: impl FnOnce(&mut Database) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let store = self.clone();
        tokio::spawn(carry(async move { store.op(label, operation).await }))
            .await
            .map_err(|_| Error::new("storage_worker_failed"))?
    }
    /// Run a job that can prune a bot's events. Jobs for different bots may
    /// share a commit; another pruning job for this bot must follow publication
    /// of the first, so it cannot erase a terminal event before live delivery.
    /// Completion jobs use this even without automatic retention: a later
    /// explicit prune or deletion must preserve their publication too.
    pub async fn op_pruning<T: Send + 'static>(
        &self,
        label: &'static str,
        bot: String,
        operation: impl FnOnce(&mut Database) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.enqueue(label, Some(bot), operation).await
    }
    /// Queue a job without waiting for its answer: returns once the worker's
    /// queue holds it, so a caller can queue more before any of them commits.
    /// Jobs run in the order they are queued.
    pub async fn queue<T: Send + 'static>(
        &self,
        label: &'static str,
        operation: impl FnOnce(&mut Database) -> Result<T> + Send + 'static,
    ) -> Result<Answer<T>> {
        self.send(label, None, operation).await
    }
    async fn enqueue<T: Send + 'static>(
        &self,
        label: &'static str,
        pruning_bot: Option<String>,
        operation: impl FnOnce(&mut Database) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.send(label, pruning_bot, operation).await?.await
    }
    async fn send<T: Send + 'static>(
        &self,
        label: &'static str,
        pruning_bot: Option<String>,
        operation: impl FnOnce(&mut Database) -> Result<T> + Send + 'static,
    ) -> Result<Answer<T>> {
        Ok(self.slot().await?.send(label, pruning_bot, operation))
    }
    /// Wait for room on the worker's queue without giving it a job yet, so
    /// a caller can keep what the job will own until it is surely queued.
    /// Its wait counts as the job's time queued.
    pub async fn slot(&self) -> Result<Slot<'_>> {
        let queued = std::time::Instant::now();
        self.sender
            .reserve()
            .await
            .map(|permit| Slot(permit, queued, &self.counters))
            .map_err(|_| Error::new("storage_worker_failed"))
    }
    /// Run a read on a reader connection, counted like any job. Only for
    /// reads whose result is bytes for a caller, never for decisions that
    /// must see the write the caller is about to make.
    pub async fn read<T: Send + 'static>(
        &self,
        label: &'static str,
        operation: impl FnOnce(&Database) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.reader().read(label, operation).await
    }
    /// The reader pool alone, for a holder that must not keep the
    /// writer, and so the publication stream, open: a waiter in the
    /// registry outlives the service at shutdown.
    pub fn reader(&self) -> Reader {
        Reader {
            reader: self.reader.clone(),
            counters: self.counters.clone(),
        }
    }
    /// Until a turn of a bot with packed items ends: packing unpacks them.
    pub async fn woken(&self) {
        self.shared.woken().await
    }
    /// The tool sets as of the last commit.
    pub fn sets(&self) -> std::sync::Arc<crate::tools::Sets> {
        self.shared.sets()
    }
    /// What `choice` over `own` resolves to with the tool sets as of the
    /// last commit.
    pub fn resolve(
        &self,
        choice: &crate::tools::Choice,
        own: &crate::tools::ToolList,
    ) -> Result<crate::tools::ToolList> {
        self.shared.resolve(choice, own)
    }
    /// Bot `id`'s identity, as its own requests are held to it: kept in
    /// memory once read, until a commit changes it or deletes the bot.
    pub async fn identity(&self, id: i64) -> Result<std::sync::Arc<Identity>> {
        let generation = match self.shared.identity(id) {
            Ok(known) => return Ok(known),
            Err(generation) => generation,
        };
        let identity = std::sync::Arc::new(
            self.read("identity", move |db| Ok(Identity::from(db.inspect_id(id)?)))
                .await?,
        );
        self.shared.know(generation, identity.clone());
        Ok(identity)
    }
    /// A job without a named operation, counted as `other`.
    pub async fn call<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Database) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.op("other", operation).await
    }

    /// What shrinking the store would do now and what it needs: the bots
    /// it would pack, the disk its `VACUUM` writes beside the store and in
    /// SQLite's temporary folder, what each has free (`free` reads a
    /// folder's file system), and about how long it takes. Read on a
    /// reader and off the runtime thread; nothing changes.
    pub async fn shrink_plan(&self, now_ms: i64, free: Free) -> Result<ShrinkPlan> {
        let found = self
            .read("shrinkable", move |db| db.shrinkable(now_ms))
            .await?;
        let store = self.path.as_ref().clone();
        tokio::task::spawn_blocking(move || ShrinkPlan::of(found, &store, free))
            .await
            .map_err(|_| Error::new("storage_worker_failed"))?
    }

    /// Shrink the store, losslessly: pack every bot due now, as packing
    /// does when no turn runs, whether or not turns run, in its batches on
    /// the store's threads; then, when the disk has room, rewrite the
    /// file without the room left inside its pages (`VACUUM`), every
    /// write waiting meanwhile. Refused (`store_shrink_no_room`) before it
    /// changes anything when a file system it writes has less free than
    /// it needs, and before the `VACUUM` when packing left less;
    /// `store_shrink_running` while another runs. Today's packing, while
    /// no turn runs, goes on as it does.
    pub async fn shrink(&self, now_ms: i64, free: Free) -> Result<Shrunk> {
        use std::sync::atomic::Ordering;
        if self.shrinking.swap(true, Ordering::AcqRel) {
            return crate::fail_with("store_shrink_running", "another shrink of this store runs");
        }
        struct Done(std::sync::Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Done {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _done = Done(self.shrinking.clone());
        let started = std::time::Instant::now();
        let before = self.shrink_plan(now_ms, free).await?;
        before.room()?;
        let (bytes_before, wal_bytes_before) = self.sizes().await?;
        let mut shrunk = Shrunk {
            bytes_before,
            wal_bytes_before,
            ..Shrunk::default()
        };
        // A pass from the first bot on, each batch one read and one job,
        // as packing's own pass goes (`Database::to_pack`).
        let mut from = 0;
        let mut packed = std::collections::BTreeSet::new();
        loop {
            let read = self
                .read("to_pack", move |db| db.to_pack(now_ms, from, true))
                .await?;
            let Pack::Batch(batch) = read else { break };
            from = batch.bot_id();
            shrunk.batches += 1;
            match batch.unpacks() {
                true => shrunk.unpacked_items += batch.items(),
                false => {
                    shrunk.packed_items += batch.items();
                    packed.insert(from);
                }
            }
            self.op("packed", move |db| db.packed(batch)).await?;
        }
        shrunk.packed_bots = packed.len();
        shrunk.pack_ms = started.elapsed().as_millis() as u64;
        let vacuum = std::time::Instant::now();
        self.shrink_plan(now_ms, free).await?.room()?;
        self.op("vacuum", |db| db.vacuum()).await?;
        shrunk.vacuum_ms = vacuum.elapsed().as_millis() as u64;
        (shrunk.bytes_after, shrunk.wal_bytes_after) = self.sizes().await?;
        Ok(shrunk)
    }

    /// The store file's bytes and its WAL's, as `stats` reads them, off
    /// the runtime's thread.
    async fn sizes(&self) -> Result<(u64, u64)> {
        let path = self.path.as_ref().clone();
        tokio::task::spawn_blocking(move || {
            let size = |suffix: &str| {
                let mut name = path.as_os_str().to_owned();
                name.push(suffix);
                std::fs::metadata(name).map(|m| m.len()).unwrap_or(0)
            };
            (size(""), size("-wal"))
        })
        .await
        .map_err(|_| Error::new("storage_worker_failed"))
    }
}

/// A file system's free bytes, as a folder on it reads (`statvfs`), or
/// `None` when it cannot be read.
pub type Free = fn(&Path) -> Option<u64>;

/// About how many bytes of plain items packing packs a second, and how
/// many bytes of a store's used pages a `VACUUM` rewrites a second (its
/// copy, then the WAL copied back): a 20.6 GB synthetic store packed 10.7
/// GB of items in 494 s and rewrote its pages in 279 s, on a Linux
/// container with 4 cores; smaller stores, whose pages the page cache
/// holds, go faster (docs/DAEMON_MEASUREMENTS.md, "Shrinking the store by
/// hand"). A shrink's estimate, never a limit.
const PACK_BYTES_PER_SECOND: i64 = 20_000_000;
const VACUUM_BYTES_PER_SECOND: i64 = 70_000_000;

/// What a shrink would do and need (see [`Store::shrink_plan`]).
#[derive(Clone, Debug)]
pub struct ShrinkPlan {
    pub found: Shrinkable,
    /// Each file system the `VACUUM` writes: a folder on it, the bytes it
    /// writes there at most, and the bytes free there now. Its temporary
    /// copy goes to SQLite's temporary folder, and as much again goes
    /// through the store's WAL beside it; both at most the bytes of the
    /// pages that hold anything. One entry when they share a file system.
    pub needs: Vec<Need>,
    /// About how long packing and the `VACUUM` take, in milliseconds.
    pub estimate_ms: i64,
}
#[derive(Clone, Debug)]
pub struct Need {
    pub folder: std::path::PathBuf,
    pub bytes: u64,
    pub free: Option<u64>,
}
impl ShrinkPlan {
    fn of(found: Shrinkable, store: &Path, free: Free) -> Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let used = found.used_bytes().max(0) as u64;
        let beside = store.parent().unwrap_or(Path::new(".")).to_owned();
        let temp = sqlite_temp_folder();
        let device = |folder: &Path| std::fs::metadata(folder).map(|m| m.dev()).ok();
        let needs = match device(&beside).is_some() && device(&beside) == device(&temp) {
            true => vec![(beside, 2 * used)],
            false => vec![(beside, used), (temp, used)],
        };
        let needs = (needs.into_iter())
            .map(|(folder, bytes)| Need {
                free: free(&folder),
                folder,
                bytes,
            })
            .collect();
        let estimate_ms = found.due_bytes * 1000 / PACK_BYTES_PER_SECOND
            + found.used_bytes() * 1000 / VACUUM_BYTES_PER_SECOND;
        Ok(Self {
            found,
            needs,
            estimate_ms,
        })
    }
    /// Refused when a file system the `VACUUM` writes has less free than
    /// it may write there, or its free room cannot be read.
    pub fn room(&self) -> Result<()> {
        for need in &self.needs {
            if need.free.is_none_or(|free| free < need.bytes) {
                return crate::fail_with(
                    "store_shrink_no_room",
                    format!(
                        "shrinking needs up to {} bytes free on the file system of {}; it has {}",
                        need.bytes,
                        need.folder.display(),
                        need.free
                            .map_or("an unknown number".into(), |free| free.to_string()),
                    ),
                );
            }
        }
        Ok(())
    }
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "bytes": self.found.pages * self.found.page_size,
            "used_bytes": self.found.used_bytes(),
            "free_page_bytes": self.found.free_pages * self.found.page_size,
            "due_bots": self.found.due_bots,
            "due_bytes": self.found.due_bytes,
            "needs": self.needs.iter().map(|need| serde_json::json!({
                "folder": need.folder.to_string_lossy(),
                "bytes": need.bytes,
                "free": need.free,
            })).collect::<Vec<_>>(),
            "room": self.room().is_ok(),
            "estimate_ms": self.estimate_ms,
        })
    }
}

/// What a shrink did.
#[derive(Clone, Debug, Default)]
pub struct Shrunk {
    pub packed_bots: usize,
    pub packed_items: usize,
    /// Items of bots that worked again, unpacked on the way, as packing does.
    pub unpacked_items: usize,
    pub batches: usize,
    pub bytes_before: u64,
    pub wal_bytes_before: u64,
    pub bytes_after: u64,
    pub wal_bytes_after: u64,
    pub pack_ms: u64,
    pub vacuum_ms: u64,
}
impl Shrunk {
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "packed_bots": self.packed_bots,
            "packed_items": self.packed_items,
            "unpacked_items": self.unpacked_items,
            "batches": self.batches,
            "bytes_before": self.bytes_before,
            "wal_bytes_before": self.wal_bytes_before,
            "bytes_after": self.bytes_after,
            "wal_bytes_after": self.wal_bytes_after,
            "pack_ms": self.pack_ms,
            "vacuum_ms": self.vacuum_ms,
        })
    }
}

/// Where SQLite on unix keeps a temporary file, such as a `VACUUM`'s
/// copy: the first of `SQLITE_TMPDIR`, `TMPDIR`, /var/tmp, /usr/tmp and
/// /tmp that is a folder it may write, else the current folder
/// (`unixTempFileDir`; https://www.sqlite.org/tempfiles.html). The daemon
/// sets no temporary folder of its own.
pub fn sqlite_temp_folder() -> std::path::PathBuf {
    use std::os::unix::ffi::OsStrExt;
    let named = ["SQLITE_TMPDIR", "TMPDIR"]
        .into_iter()
        .filter_map(|name| std::env::var_os(name).map(std::path::PathBuf::from));
    let fixed = ["/var/tmp", "/usr/tmp", "/tmp"]
        .into_iter()
        .map(std::path::PathBuf::from);
    named
        .chain(fixed)
        .find(|folder| {
            folder.is_dir()
                && std::ffi::CString::new(folder.as_os_str().as_bytes()).is_ok_and(|name| {
                    // SAFETY: a NUL-terminated path the call only reads.
                    unsafe { libc::access(name.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
                })
        })
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

/// Reads on the reader pool; see `Store::reader`.
#[derive(Clone)]
pub struct Reader {
    reader: std::sync::Arc<ReadQueue>,
    counters: std::sync::Arc<Counters>,
}
impl Reader {
    /// Run a read on a reader connection, counted like any job. Only for
    /// reads whose result is bytes for a caller, never for decisions that
    /// must see the write the caller is about to make.
    pub async fn read<T: Send + 'static>(
        &self,
        label: &'static str,
        operation: impl FnOnce(&Database) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (sender, receiver) = oneshot::channel();
        let mut guard = ReaderGuard::enter(self.counters.clone());
        let who = asking();
        let priority = Priority::current();
        let queued = std::time::Instant::now();
        let pool = &self.reader.0;
        let place = (pool.room[priority as usize].clone().acquire_owned().await)
            .map_err(|_| Error::new("storage_worker_failed"))?;
        pool.push(
            Box::new(move |db, free| {
                guard.start();
                // Whoever asked let go of the read while it waited, as a
                // session that closed does: it is not made.
                if sender.is_closed() {
                    free();
                    return;
                }
                let started = std::time::Instant::now();
                let outcome = operation(db);
                guard.counters.record(
                    label,
                    who.as_deref(),
                    queued,
                    started,
                    outcome.as_ref().is_err_and(|e| e.code == "storage_error"),
                );
                free();
                let _ = sender.send(outcome);
            }),
            place,
            priority,
        );
        receiver
            .await
            .map_err(|_| Error::new("storage_worker_failed"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::sync::{Arc, Barrier};

    #[test]
    fn a_stalled_store_s_slow_jobs_never_push_out_the_loop_s_holds() {
        let counters = Counters::default();
        counters.held("interrupt", Some("sonny"), Some("Ada"), 9_700_000_000);
        // A stall's worth of slow store jobs after it.
        for _ in 0..SLOW_KEPT + 5 {
            (counters.inner.lock().unwrap()).job("resume", None, SLOW_NS);
        }
        let slow = counters.slow();
        let slow = slow.as_array().unwrap();
        assert_eq!(slow.len(), SLOW_KEPT + 1);
        let held: Vec<&Value> = slow.iter().filter(|row| row["kind"] == "loop").collect();
        assert_eq!(held.len(), 1);
        assert_eq!(held[0]["op"], "interrupt");
        assert_eq!(held[0]["ms"], 9_700);
        assert_eq!(held[0]["program"], "sonny");
        assert_eq!(held[0]["label"], "Ada");
        assert!(held[0]["at_ms"].as_u64().unwrap() > 0);
        // Newest first, the store's and the loop's together.
        let at: Vec<u64> = slow
            .iter()
            .map(|row| row["at_ms"].as_u64().unwrap())
            .collect();
        assert!(at.windows(2).all(|pair| pair[0] >= pair[1]));
        // A hold under a second is not kept.
        counters.held("list", None, None, SLOW_NS - 1);
        assert_eq!(counters.slow().as_array().unwrap().len(), SLOW_KEPT + 1);
    }

    fn scratch_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir()
            .join(format!("agent-group-{name}-{}", std::process::id()))
            .join("state.sqlite")
    }
    async fn scratch_store(name: &str) -> Store {
        let path = scratch_path(name);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        let (store, _publications) = Store::open(&path).await.unwrap();
        store
            .call(|db| Ok(db.connection().execute_batch("CREATE TABLE t(x INTEGER)")?))
            .await
            .unwrap();
        store
    }
    /// Hold the worker inside a job until the returned gate is dropped or
    /// fed, so the jobs queued meanwhile run as one group behind it.
    async fn hold(
        store: &Store,
    ) -> (
        tokio::task::JoinHandle<Result<()>>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (gate, wait) = std::sync::mpsc::channel::<()>();
        let (entered, inside) = oneshot::channel();
        let store = store.clone();
        let held = tokio::spawn(async move {
            store
                .call(move |_| {
                    let _ = entered.send(());
                    let _ = wait.recv();
                    Ok(())
                })
                .await
        });
        inside.await.unwrap();
        (held, gate)
    }
    /// Queue a job and return once it waits in the worker's channel.
    async fn queue<T: Send + 'static>(
        store: &Store,
        operation: impl FnOnce(&mut Database) -> Result<T> + Send + 'static,
    ) -> tokio::task::JoinHandle<Result<T>> {
        queue_pruning(store, None, operation).await
    }
    async fn queue_pruning<T: Send + 'static>(
        store: &Store,
        bot: Option<&str>,
        operation: impl FnOnce(&mut Database) -> Result<T> + Send + 'static,
    ) -> tokio::task::JoinHandle<Result<T>> {
        queue_as(store, "test", bot, operation).await
    }
    async fn queue_labelled<T: Send + 'static>(
        store: &Store,
        label: &'static str,
        operation: impl FnOnce(&mut Database) -> Result<T> + Send + 'static,
    ) -> tokio::task::JoinHandle<Result<T>> {
        queue_as(store, label, None, operation).await
    }
    async fn queue_as<T: Send + 'static>(
        store: &Store,
        label: &'static str,
        bot: Option<&str>,
        operation: impl FnOnce(&mut Database) -> Result<T> + Send + 'static,
    ) -> tokio::task::JoinHandle<Result<T>> {
        let bot = bot.map(str::to_owned);
        let queued = store.sender.max_capacity() - store.sender.capacity() + 1;
        let job = tokio::spawn({
            let store = store.clone();
            async move { store.enqueue(label, bot, operation).await }
        });
        while store.sender.max_capacity() - store.sender.capacity() < queued {
            tokio::task::yield_now().await;
        }
        job
    }
    fn insert(x: i64) -> impl FnOnce(&mut Database) -> Result<()> + Send + 'static {
        move |db| {
            db.connection().execute("INSERT INTO t VALUES (?)", [x])?;
            Ok(())
        }
    }
    async fn rows(store: &Store) -> Vec<i64> {
        store
            .call(|db| {
                let mut statement = db.connection().prepare("SELECT x FROM t ORDER BY x")?;
                let rows = statement.query_map([], |r| r.get(0))?;
                Ok(rows.collect::<rusqlite::Result<Vec<i64>>>()?)
            })
            .await
            .unwrap()
    }
    fn commits(store: &Store) -> u64 {
        store.stats()["operations"]["commit"]["count"]
            .as_u64()
            .unwrap()
    }

    #[tokio::test]
    async fn a_kept_job_is_queued_after_its_caller_stops_waiting_for_room() {
        let store = scratch_store("kept").await;
        let (held, gate) = hold(&store).await;
        let mut waiting = Vec::new();
        for x in 0..GROUP_JOBS as i64 {
            waiting.push(queue(&store, insert(x)).await);
        }
        // The queue is full: the caller gives up while its job waits for room.
        let kept = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            store.op_kept("test", insert(100)),
        )
        .await;
        assert!(kept.is_err(), "the full queue held the job back");
        gate.send(()).unwrap();
        held.await.unwrap().unwrap();
        for job in waiting {
            job.await.unwrap().unwrap();
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !rows(&store).await.contains(&100) {
            assert!(
                std::time::Instant::now() < deadline,
                "the kept job never ran"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn jobs_queued_together_share_one_commit_and_fail_alone() {
        let store = scratch_store("share").await;
        let before = commits(&store);
        let (held, gate) = hold(&store).await;
        let one = queue(&store, insert(1)).await;
        // A job whose own transaction fails rolls back alone.
        let failed = queue(&store, |db| {
            let tx = db.connection().savepoint()?;
            tx.execute("INSERT INTO t VALUES (2)", [])?;
            crate::fail::<()>("job_failed")
        })
        .await;
        let three = queue(&store, insert(3)).await;
        gate.send(()).unwrap();
        held.await.unwrap().unwrap();
        one.await.unwrap().unwrap();
        assert_eq!(failed.await.unwrap().unwrap_err().code, "job_failed");
        three.await.unwrap().unwrap();
        assert_eq!(commits(&store), before + 1, "four jobs, one commit");
        assert_eq!(rows(&store).await, [1, 3]);
    }

    #[tokio::test]
    async fn same_bot_retention_publishes_before_pruning_without_serializing_other_bots() {
        let path = scratch_path("retention-publication");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        let (store, mut publications) = Store::open(&path).await.unwrap();
        let (zero, first, queued, other) = store
            .call(|db| {
                for name in ["Bob", "Alice"] {
                    db.create(
                        name,
                        Some("/synthetic"),
                        Binding {
                            provider: "openai",
                            family: crate::codec::Family::Responses,
                            model: "synthetic",
                            instructions: "",
                            effort: None,
                            budget_tokens: None,
                            budget_counts: Default::default(),
                            tools: &[],
                            created_by: None,
                            created_by_id: None,
                            compaction_instructions: None,
                            compaction_model: None,
                            fallback: None,
                            gate: None,
                            settings: Default::default(),
                            declared: None,
                            sets: None,
                            select: None,
                            request_id: None,
                            starts_line: false,
                            profile: None,
                        },
                    )?;
                }
                // An earlier turn, which keeping one turn prunes.
                let zero = db
                    .begin(
                        "Bob",
                        "z",
                        "earlier",
                        true,
                        &TurnOptions::default(),
                        |_, _| Ok(()),
                    )?
                    .turn;
                db.finish(zero, None)?;
                let first = db
                    .begin("Bob", "a", "work", true, &TurnOptions::default(), |_, _| {
                        Ok(())
                    })?
                    .turn;
                let queued = db
                    .begin(
                        "Bob",
                        "b",
                        "next",
                        true,
                        &TurnOptions {
                            delivery: Delivery::Queue,
                            ..TurnOptions::default()
                        },
                        |_, _| Ok(()),
                    )?
                    .turn;
                let other = db
                    .begin(
                        "Alice",
                        "c",
                        "work",
                        true,
                        &TurnOptions::default(),
                        |_, _| Ok(()),
                    )?
                    .turn;
                Ok((zero, first, queued, other))
            })
            .await
            .unwrap();
        let before = commits(&store);
        let (held, gate) = hold(&store).await;
        let finish = queue_pruning(&store, Some("Bob"), move |db| {
            db.finish(first, None)?;
            db.announce("Bob", first, db.turn_outcome("Bob", first)?.unwrap());
            db.prune_except("Bob", 1, Some(first))?;
            Ok(())
        })
        .await;
        let independent = queue_pruning(&store, Some("Alice"), move |db| {
            db.finish(other, None)?;
            db.prune_except("Alice", 1, Some(other))?;
            Ok(())
        })
        .await;
        let cancel = queue_pruning(&store, Some("Bob"), move |db| {
            db.end_queued(queued, &Error::new("cancelled"))?;
            db.prune_except("Bob", 1, Some(queued))?;
            Ok(())
        })
        .await;
        gate.send(()).unwrap();
        for job in [held, finish, independent, cancel] {
            job.await.unwrap().unwrap();
        }
        // This read also waits for the preceding group's publication to drain.
        assert_eq!(
            store
                .call(move |db| db.turn_outcome("Bob", zero))
                .await
                .unwrap_err()
                .code,
            "turn_result_pruned"
        );
        // A client's wait meets the pruned turn as its view, and a kept
        // finished turn as its outcome, neither pending.
        let (pruned, kept) = store
            .read("turn_answers", move |db| {
                Ok((
                    db.turn_answer("Bob", zero)?,
                    db.turn_answer("Alice", other)?,
                ))
            })
            .await
            .unwrap();
        assert_eq!(
            (
                &pruned["turn"],
                &pruned["status"],
                &pruned["error"],
                &pruned["pending"]
            ),
            (
                &json!(zero),
                &json!("completed"),
                &json!("turn_result_pruned"),
                &Value::Null
            )
        );
        assert_eq!(
            (
                &kept["turn"],
                &kept["status"],
                &kept["error"],
                &kept["pending"]
            ),
            (
                &json!(other),
                &json!("completed"),
                &Value::Null,
                &Value::Null
            )
        );
        assert!(kept["text"].is_string());
        let mut terminal = Vec::new();
        while let Ok(publication) = publications.try_recv() {
            // A turn's end, or a message's that ended in line.
            if let Publication::Event(event) = publication {
                match event["event"].as_str() {
                    Some("turn_finished") => terminal.push(event["turn"].as_i64().unwrap()),
                    Some("message_ended") => terminal.push(event["message"].as_i64().unwrap()),
                    _ => {}
                }
            }
        }
        assert_eq!(
            terminal,
            [zero, first, other, queued],
            "pruning must not erase live completion"
        );
        assert_eq!(
            commits(&store),
            before + 3,
            "two mutation groups plus the final read; independent finishes share a commit"
        );
    }

    #[tokio::test]
    async fn a_publication_pass_covers_events_removed_before_it() {
        let path = scratch_path("publish-through");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        let (store, mut publications) = Store::open(&path).await.unwrap();
        // A deletion can share a group with the job whose events it removes.
        let cursor = store
            .call(|db| {
                let (_, event) = db.create(
                    "Bob",
                    Some("/synthetic"),
                    Binding {
                        provider: "openai",
                        family: crate::codec::Family::Responses,
                        model: "synthetic",
                        instructions: "",
                        effort: None,
                        budget_tokens: None,
                        budget_counts: Default::default(),
                        tools: &[],
                        created_by: None,
                        created_by_id: None,
                        compaction_instructions: None,
                        compaction_model: None,
                        fallback: None,
                        gate: None,
                        settings: Default::default(),
                        declared: None,
                        sets: None,
                        select: None,
                        request_id: None,
                        starts_line: false,
                        profile: None,
                    },
                )?;
                db.connection().execute("DELETE FROM events", [])?;
                Ok(event.unwrap()["cursor"].as_i64().unwrap())
            })
            .await
            .unwrap();
        let publication =
            tokio::time::timeout(std::time::Duration::from_secs(1), publications.recv())
                .await
                .expect("the pass says how far it covered")
                .unwrap();
        assert!(
            matches!(publication, Publication::Through(through) if through == cursor),
            "{publication:?}"
        );
    }

    #[tokio::test]
    async fn sqlite_diagnostics_survive_commit_and_transaction_rollback() {
        for (name, setup, write, extended) in [
            (
                "diagnostic-commit",
                "CREATE TABLE parent(x PRIMARY KEY); CREATE TABLE child(x REFERENCES parent(x) DEFERRABLE INITIALLY DEFERRED);",
                "INSERT INTO child VALUES (9)",
                rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY,
            ),
            (
                "diagnostic-rollback",
                "CREATE TRIGGER reject_two BEFORE INSERT ON t WHEN NEW.x=2 BEGIN SELECT RAISE(ROLLBACK,'private SQL message'); END;",
                "INSERT INTO t VALUES (2)",
                rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER,
            ),
        ] {
            let store = scratch_store(name).await;
            store
                .call(move |db| Ok(db.connection().execute_batch(setup)?))
                .await
                .unwrap();
            let (held, gate) = hold(&store).await;
            let one = queue(&store, insert(1)).await;
            let refused = queue(&store, |_| crate::fail::<()>("bot_busy")).await;
            let failed = queue(&store, move |db| {
                Ok(db.connection().execute_batch(write)?)
            })
            .await;
            gate.send(()).unwrap();
            for job in [held, one, refused, failed] {
                let error = job.await.unwrap().unwrap_err();
                assert_eq!(error.code, "storage_error");
                assert_eq!(
                    error.detail,
                    Some(format!("sqlite_primary=19 sqlite_extended={extended}"))
                );
            }
            assert!(rows(&store).await.is_empty());
            store.call(insert(3)).await.unwrap();
            assert_eq!(rows(&store).await, [3]);
        }
    }

    #[test]
    fn sqlite_diagnostics_exclude_messages_and_sql() {
        for code in [
            rusqlite::ffi::SQLITE_FULL,
            rusqlite::ffi::SQLITE_IOERR_FSYNC,
            rusqlite::ffi::SQLITE_BUSY,
        ] {
            let error: Error = rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(code),
                Some("private SQL, path and message".into()),
            )
            .into();
            assert_eq!(error.code, "storage_error");
            assert_eq!(
                error.detail,
                Some(format!(
                    "sqlite_primary={} sqlite_extended={code}",
                    code & 255
                ))
            );
        }
        let error: Error = rusqlite::Error::InvalidParameterName("private parameter".into()).into();
        assert_eq!(error, Error::new("storage_error"));
        let error: Error = rusqlite::Error::SqlInputError {
            error: rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
            msg: "private message".into(),
            sql: "private SQL".into(),
            offset: 1,
        }
        .into();
        assert_eq!(
            error.detail.as_deref(),
            Some("sqlite_primary=1 sqlite_extended=1")
        );
    }

    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::symlink_metadata(path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    }
    fn beside(path: &Path, suffix: &str) -> std::path::PathBuf {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        sidecar.into()
    }

    #[tokio::test]
    async fn a_new_store_and_its_folders_are_their_owner_s_alone() {
        let root = scratch_path("owner-only").parent().unwrap().to_path_buf();
        let _ = std::fs::remove_dir_all(&root);
        let path = root.join("made").join("state.sqlite");
        let (store, _publications) = Store::open(&path).await.unwrap();
        store
            .call(|db| Ok(db.connection().execute_batch("CREATE TABLE t(x INTEGER)")?))
            .await
            .unwrap();
        assert_eq!(mode(&root), 0o700);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        for suffix in ["", "-wal", "-shm", ".owner-lock"] {
            assert_eq!(mode(&beside(&path, suffix)), 0o600, "{suffix}");
        }
        drop(store);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn an_existing_folder_keeps_its_mode_and_a_loose_store_is_tightened() {
        use std::os::unix::fs::PermissionsExt;
        let path = scratch_path("tightened");
        let folder = path.parent().unwrap();
        let _ = std::fs::remove_dir_all(folder);
        std::fs::create_dir_all(folder).unwrap();
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o755)).unwrap();
        // An earlier daemon's store, made with the umask.
        std::fs::File::create(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let (store, _publications) = Store::open(&path).await.unwrap();
        store
            .call(|db| Ok(db.connection().execute_batch("CREATE TABLE t(x INTEGER)")?))
            .await
            .unwrap();
        assert_eq!(mode(folder), 0o755);
        for suffix in ["", "-wal", "-shm"] {
            assert_eq!(mode(&beside(&path, suffix)), 0o600, "{suffix}");
        }
        drop(store);
        let _ = std::fs::remove_dir_all(folder);
    }

    #[tokio::test]
    async fn a_group_rolled_back_under_its_jobs_answers_none_of_them_ok() {
        let store = scratch_store("rollback").await;
        let errors = |store: &Store| store.stats()["storage_errors"].as_u64().unwrap();
        let before = errors(&store);
        let (held, gate) = hold(&store).await;
        let one = queue(&store, insert(1)).await;
        // A refusal decided against writes the group then loses no longer
        // describes the store either.
        let refused = queue(&store, |_| crate::fail::<()>("bot_busy")).await;
        // What SQLite does to the whole transaction on a full disk or an
        // I/O error: nothing the group ran may be reported as written.
        let lost = queue(&store, |db| {
            db.connection().execute_batch("ROLLBACK")?;
            Ok(())
        })
        .await;
        gate.send(()).unwrap();
        for answer in [
            held.await.unwrap(),
            one.await.unwrap(),
            refused.await.unwrap(),
            lost.await.unwrap(),
        ] {
            assert_eq!(answer.unwrap_err().code, "storage_error");
        }
        // Every job the lost group answered is counted as a storage error,
        // so a failure is visible without the daemon's stderr.
        assert_eq!(errors(&store) - before, 4);
        assert!(rows(&store).await.is_empty());
        // The worker recovers: the next group commits normally.
        store.call(insert(4)).await.unwrap();
        assert_eq!(rows(&store).await, [4]);
    }

    #[tokio::test]
    async fn no_job_runs_until_a_failed_recount_succeeds() {
        let store = scratch_store("recount").await;
        let waiting = store
            .call(|db| {
                db.create(
                    "Bob",
                    Some("/synthetic"),
                    Binding {
                        provider: "openai",
                        family: crate::codec::Family::Responses,
                        model: "synthetic-model",
                        instructions: "test",
                        effort: None,
                        budget_tokens: None,
                        budget_counts: Default::default(),
                        tools: &[],
                        created_by: None,
                        created_by_id: None,
                        compaction_instructions: None,
                        compaction_model: None,
                        fallback: None,
                        gate: None,
                        settings: Default::default(),
                        declared: None,
                        sets: None,
                        select: None,
                        request_id: None,
                        starts_line: false,
                        profile: None,
                    },
                )?;
                let options = TurnOptions {
                    delivery: Delivery::Queue,
                    ..TurnOptions::default()
                };
                for (id, prompt) in [("first", "work"), ("second", "more")] {
                    db.begin("Bob", id, prompt, true, &options, |_, _| Ok(()))?;
                }
                db.pending()
            })
            .await
            .unwrap();
        assert_eq!(waiting, (1, 4));
        // The group is lost, and its recount cannot read the turns.
        let lost = store
            .call(|db| {
                db.connection()
                    .execute_batch("ROLLBACK; ALTER TABLE messages RENAME TO messages_away;")?;
                Ok(())
            })
            .await;
        assert_eq!(lost.unwrap_err().code, "storage_error");
        let refused = store.call(|db| db.pending()).await;
        let refused = refused.unwrap_err();
        assert_eq!(refused.code, "storage_error");
        assert_eq!(
            refused.detail.as_deref(),
            Some("sqlite_primary=1 sqlite_extended=1")
        );
        Connection::open(scratch_path("recount"))
            .unwrap()
            .execute_batch("ALTER TABLE messages_away RENAME TO messages;")
            .unwrap();
        assert_eq!(store.call(|db| db.pending()).await.unwrap(), (1, 4));
    }

    #[tokio::test]
    async fn a_store_owned_elsewhere_is_refused_or_waited_for_until_let_go() {
        let path = scratch_path("owned");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        let (owner, _publications) = Store::open(&path).await.unwrap();
        let refused = Store::open(&path).await.err().unwrap();
        assert_eq!(refused.code, "store_already_owned");
        let brief = Store::open_awaiting(&path, 1, std::time::Duration::from_millis(100));
        assert_eq!(brief.await.err().unwrap().code, "store_already_owned");
        // One that waits takes it once the owner closes, and not before.
        let waiting = tokio::spawn({
            let path = path.clone();
            async move { Store::open_awaiting(&path, 1, std::time::Duration::from_secs(20)).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!waiting.is_finished());
        drop(owner);
        let (taken, _publications) = waiting.await.unwrap().unwrap();
        taken.call(|db| db.last_event_id()).await.unwrap();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn commits_sync_plainly_and_checkpoints_flush_the_drive() {
        let store = scratch_store("fullfsync").await;
        let writer = store
            .call(|db| Ok((db.pragma("fullfsync"), db.pragma("checkpoint_fullfsync"))))
            .await
            .unwrap();
        assert_eq!(writer, (0, 1));
        let reader = store
            .read("pragma", |db| Ok(db.pragma("checkpoint_fullfsync")))
            .await
            .unwrap();
        assert_eq!(reader, 1);
    }

    #[tokio::test]
    async fn commits_sync_as_the_durability_asks_full_by_default() {
        let store = scratch_store("durability-full").await;
        let synchronous = store.call(|db| Ok(db.pragma("synchronous"))).await.unwrap();
        assert_eq!(synchronous, 2);
        for (durability, expected) in [(Durability::Full, 2), (Durability::Normal, 1)] {
            let path = scratch_path(&format!("durability-{durability:?}"));
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
            let (owned, _owning) = oneshot::channel();
            let (store, _publications) = Store::open_owning(&path, 1, durability, None, owned)
                .await
                .unwrap();
            let synchronous = store.call(|db| Ok(db.pragma("synchronous"))).await.unwrap();
            assert_eq!(synchronous, expected, "{durability:?}");
        }
    }

    #[tokio::test]
    async fn a_long_log_is_checkpointed_beside_the_writer_and_starts_over() {
        let store = scratch_store("checkpoint").await;
        store
            .call(|db| Ok(db.connection().execute_batch("CREATE TABLE b(x BLOB)")?))
            .await
            .unwrap();
        // About 1,100 pages of WAL in one commit, which asks for a
        // checkpoint with nothing appended after it.
        (store.call(|db| {
            db.connection().execute_batch(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<1100)
                INSERT INTO b SELECT randomblob(4000) FROM n",
            )?;
            Ok(())
        }))
        .await
        .unwrap();
        // Until a checkpoint has copied the whole log back.
        let copied = || {
            let found = &store.stats()["checkpoints"];
            let (log, copied) = (
                found["log_frames"].as_i64(),
                found["copied_frames"].as_i64(),
            );
            log.is_some_and(|log| log > 1000 && copied >= Some(log))
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !copied() {
            assert!(
                std::time::Instant::now() < deadline,
                "no checkpoint copied the log back: {}",
                store.stats()
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        // All of the log is copied back, so the next commit starts it over
        // and the log holds that commit alone.
        (store.call(|db| Ok(db.connection().execute("INSERT INTO t VALUES (1)", [])?)))
            .await
            .unwrap();
        // Its frames in the log, which a checkpoint names first.
        let log: i64 = Connection::open(scratch_path("checkpoint"))
            .unwrap()
            .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| r.get(1))
            .unwrap();
        assert!(log < 10, "the WAL went on from {log} frames");
    }

    #[tokio::test]
    async fn a_log_a_reader_pins_is_checkpointed_ever_less_often_until_it_lets_go() {
        let store = scratch_store("pinned-log").await;
        store
            .call(|db| Ok(db.connection().execute_batch("CREATE TABLE b(x BLOB)")?))
            .await
            .unwrap();
        // The log starts empty, whatever the schema wrote to it, so the
        // pages below are all it holds.
        Connection::open(scratch_path("pinned-log"))
            .unwrap()
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        // A reader in a transaction from the start keeps every frame after
        // its snapshot in the log: no checkpoint copies them back.
        let reader = Connection::open(scratch_path("pinned-log")).unwrap();
        reader
            .execute_batch("BEGIN; SELECT count(*) FROM b;")
            .unwrap();
        let pages = |commits: usize| {
            let store = store.clone();
            async move {
                for _ in 0..commits {
                    (store.call(|db| {
                        db.connection().execute_batch(
                            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<10)
                            INSERT INTO b SELECT randomblob(4000) FROM n",
                        )?;
                        Ok(())
                    }))
                    .await
                    .unwrap();
                }
            }
        };
        let count = |op: &str| {
            store.stats()["operations"][op]["count"]
                .as_u64()
                .unwrap_or(0)
        };
        let settle = || async {
            let mut seen = count("checkpoint");
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                if count("checkpoint") == seen {
                    break;
                }
                seen = count("checkpoint");
            }
        };
        // About 8,800 pages, in commits of 12 or 13 (11 of rows, and the
        // pointer-map pages a store that gives pages back keeps). Asks at about 1,000, 2,000
        // and 3,000 pages; the second copies nothing new, so the next waits
        // for 2,000 more, then 4,000. The writer tries itself at 4,000,
        // finds the log pinned, and tries again at 6,000, then 10,000, not
        // every 1,000.
        pages(700).await;
        settle().await;
        assert_eq!(count("writer_checkpoint"), 2);
        assert!(
            count("checkpoint") <= 5,
            "{} checkpoints",
            count("checkpoint")
        );
        let found = &store.stats()["checkpoints"];
        let (log, copied) = (
            found["log_frames"].as_i64().unwrap(),
            found["copied_frames"].as_i64().unwrap(),
        );
        assert!(log > 8000 && copied < 200, "{found}");
        assert!(found["pinned"].as_u64().unwrap() >= 3, "{found}");
        // Once the reader lets go, the writer's next try copies it all
        // back, and the log starts over.
        reader.execute_batch("COMMIT").unwrap();
        pages(150).await;
        settle().await;
        let frames: i64 = Connection::open(scratch_path("pinned-log"))
            .unwrap()
            .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| r.get(1))
            .unwrap();
        // Some 1,900 pages came after the reader let go, on top of the
        // 8,800 it held.
        assert!(frames < 2000, "the WAL went on from {frames} frames");
    }

    #[tokio::test]
    async fn a_read_let_go_of_while_it_waits_for_a_reader_is_not_made() {
        let path = scratch_path("let-go");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        let idle = std::time::Duration::from_secs(5);
        let (store, _publications) =
            Store::open_pooled(&path, 1, idle, Durability::Full, None, None)
                .await
                .unwrap();
        // The only reader is busy.
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (started, running) = tokio::sync::oneshot::channel::<()>();
        let busy = tokio::spawn({
            let store = store.clone();
            async move {
                store
                    .read("held", move |_| {
                        let _ = started.send(());
                        let _ = held.recv();
                        Ok(())
                    })
                    .await
            }
        });
        running.await.unwrap();
        // A read queues behind it, and whoever asked lets go.
        let made = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let waiting = tokio::spawn({
            let (store, made) = (store.clone(), made.clone());
            async move {
                store
                    .read("let go", move |_| {
                        made.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok(())
                    })
                    .await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!waiting.is_finished());
        waiting.abort();
        let _ = waiting.await;
        release.send(()).unwrap();
        busy.await.unwrap().unwrap();
        // The reader goes on to the next read, past the one let go.
        store.read("after", |_| Ok(())).await.unwrap();
        assert!(
            !made.load(std::sync::atomic::Ordering::SeqCst),
            "a read nobody waits for was made"
        );
        assert_eq!(store.stats()["readers"]["open"], 1);
    }

    #[tokio::test]
    async fn readers_open_while_reads_wait_and_close_once_idle() {
        const READERS: usize = 8;
        let path = scratch_path("readers");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        let idle = std::time::Duration::from_millis(500);
        let (store, _publications) =
            Store::open_pooled(&path, READERS, idle, Durability::Full, None, None)
                .await
                .unwrap();
        let open = |store: &Store| store.stats()["readers"]["open"].as_u64().unwrap();
        // A quiet store holds one reader, with the whole cache budget.
        assert_eq!(open(&store), 1);
        let share = |store: &Store| {
            let store = store.clone();
            async move {
                store
                    .read("pragma", |db| Ok(db.pragma("cache_size")))
                    .await
                    .unwrap()
            }
        };
        assert_eq!(share(&store).await, -(READER_CACHE_KIB as i64));
        // Hold eight reads until they all run at once, so a minimum cache
        // per reader that exceeds the shared budget would show up.
        let together = |store: &Store| {
            let gate = Arc::new(Barrier::new(READERS));
            let reads: Vec<_> = (0..READERS)
                .map(|_| {
                    let (gate, store) = (gate.clone(), store.clone());
                    tokio::spawn(async move {
                        store
                            .read("held", move |db| {
                                gate.wait();
                                Ok(db.pragma("cache_size"))
                            })
                            .await
                            .unwrap()
                    })
                })
                .collect();
            async move {
                let mut shares = Vec::new();
                for read in reads {
                    shares.push(read.await.unwrap());
                }
                shares
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), together(&store))
            .await
            .expect("each waiting read gets a reader");
        assert_eq!(open(&store), READERS as u64);
        let shares = tokio::time::timeout(std::time::Duration::from_secs(10), together(&store))
            .await
            .unwrap();
        let each = (READER_CACHE_KIB / READERS) as i64;
        assert_eq!(shares, vec![-each; READERS]);
        // Idle past the timeout, the readers past the first close, and the
        // first takes the whole budget back.
        tokio::time::sleep(idle * 3).await;
        assert_eq!(open(&store), 1);
        assert_eq!(share(&store).await, -(READER_CACHE_KIB as i64));
    }

    #[tokio::test]
    async fn a_person_s_read_never_waits_for_bots_reads() {
        let path = scratch_path("levels");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        let (store, _publications) = Store::open_with(&path, 2).await.unwrap();
        // Three bots' reads, each held until let go: two take both
        // readers, the third waits for one.
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let gate = Arc::new(std::sync::Mutex::new(gate));
        let held: Vec<_> = (0..3)
            .map(|_| {
                let (store, gate) = (store.clone(), gate.clone());
                tokio::spawn(async move {
                    store
                        .read("held", move |_| {
                            let _ = gate.lock().unwrap().recv();
                            Ok(())
                        })
                        .await
                })
            })
            .collect();
        let bots = || store.reader.0.state().bots;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while bots() < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("bots' reads run");
        // A window's read, queued behind them, opens a reader of its own.
        let window = asked_by(Who::default(), store.read("window", |_| Ok(())));
        tokio::time::timeout(std::time::Duration::from_secs(10), window)
            .await
            .expect("a person's read waited for bots' reads")
            .unwrap();
        assert_eq!(bots(), 2, "the third bot's read took the person's reader");
        for _ in 0..3 {
            release.send(()).unwrap();
        }
        for read in held {
            read.await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn bots_and_a_person_all_start_in_either_order() {
        use Priority::{Bots, Person};
        for (n, order) in [[Bots, Bots, Person], [Person, Bots, Bots]]
            .iter()
            .enumerate()
        {
            let path = scratch_path(&format!("order-{n}"));
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
            let (store, _publications) = Store::open_with(&path, 2).await.unwrap();
            // Each read starts, then holds its reader until let go, and
            // starts only once the one before it has.
            let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let (release, gate) = std::sync::mpsc::channel::<()>();
            let gate = Arc::new(std::sync::Mutex::new(gate));
            let mut held = Vec::new();
            for (i, priority) in order.iter().enumerate() {
                let (store, gate, start) = (store.clone(), gate.clone(), started.clone());
                let read = async move {
                    store
                        .read("held", move |_| {
                            start.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            let _ = gate.lock().unwrap().recv();
                            Ok(())
                        })
                        .await
                };
                held.push(match priority {
                    Person => tokio::spawn(asked_by(Who::default(), read)),
                    Bots => tokio::spawn(read),
                });
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    while started.load(std::sync::atomic::Ordering::SeqCst) <= i {
                        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("{order:?}: read {i} waited for a reader"));
            }
            assert_eq!(store.reader.0.state().bots, 2, "{order:?}");
            for _ in 0..3 {
                release.send(()).unwrap();
            }
            for read in held {
                read.await.unwrap().unwrap();
            }
        }
    }

    #[test]
    fn a_person_s_queued_read_keeps_bots_their_most() {
        use Priority::{Bots, Person};
        let room = Arc::new(tokio::sync::Semaphore::new(4));
        let readers = |queued: &[Priority], open, free, bots, people| Readers {
            jobs: (queued.iter())
                .map(|&priority| {
                    let job: ReadJob = Box::new(|_, _| {});
                    (job, room.clone().try_acquire_owned().unwrap(), priority)
                })
                .collect(),
            bots,
            people,
            open,
            free,
            generation: 0,
            cache_kib: 0,
            closed: false,
        };
        // Two readers: a bot's read on one, the other still opening for a
        // window's read, and a turn's read queued behind it.
        assert!(readers(&[Person, Bots], 2, 1, 1, 1).opens(2));
        // The window's read running instead.
        assert!(readers(&[Bots], 2, 0, 1, 1).opens(2));
        // Bots on both readers, and no person's read: the turn waits.
        assert!(!readers(&[Bots], 2, 0, 2, 0).opens(2));
    }

    /// Until every open reader is back from its last read: a read is
    /// answered just before its reader is free for the next.
    async fn readers_back(store: &Store) {
        let back = || {
            let state = store.reader.0.state();
            state.free == state.open
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !back() {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the readers come back");
    }

    #[tokio::test]
    async fn the_readers_hold_one_cache_budget_once_their_reads_end() {
        let path = scratch_path("reader-shares");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        let idle = std::time::Duration::from_millis(500);
        let (store, _publications) =
            Store::open_pooled(&path, 4, idle, Durability::Full, None, None)
                .await
                .unwrap();
        let held = |store: &Store| store.stats()["readers"]["cache_kib"].as_u64().unwrap();
        let budget = READER_CACHE_KIB as u64;
        store.read("warm", |_| Ok(())).await.unwrap();
        readers_back(&store).await;
        assert_eq!(held(&store), budget);
        // A long read on the first reader, sized while it was alone; a
        // second read opens a second reader with half the budget.
        let (release, hold) = std::sync::mpsc::channel::<()>();
        let (began, started) = tokio::sync::oneshot::channel();
        let long = {
            let store = store.clone();
            tokio::spawn(async move {
                store
                    .read("long", move |_| {
                        let _ = began.send(());
                        let _ = hold.recv();
                        Ok(())
                    })
                    .await
            })
        };
        started.await.unwrap();
        store.read("short", |_| Ok(())).await.unwrap();
        assert_eq!(store.stats()["readers"]["open"], 2);
        // In flight, a read keeps the share it began with.
        assert_eq!(held(&store), budget + budget / 2);
        // Once it ends the first reader, idle, gives up the excess at once.
        release.send(()).unwrap();
        long.await.unwrap().unwrap();
        let settled = |want: u64| {
            let store = store.clone();
            async move {
                tokio::time::timeout(idle / 2, async {
                    while held(&store) != want {
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                })
                .await
            }
        };
        settled(budget)
            .await
            .expect("both readers on half the budget");
        // When the second closes, the first takes the whole budget back
        // without waiting for a read.
        tokio::time::sleep(idle * 2).await;
        assert_eq!(store.stats()["readers"]["open"], 1);
        settled(budget).await.unwrap();
        let share = store
            .read("pragma", |db| Ok(db.pragma("cache_size")))
            .await
            .unwrap();
        assert_eq!(share, -(budget as i64));
    }

    #[tokio::test]
    async fn the_writer_keeps_savepoint_journals_in_memory() {
        // A job's savepoint journal past 64 KiB would otherwise go to a
        // temporary file, created for every admission and refused on a full disk.
        let store = scratch_store("temp-store").await;
        let mode = store.call(|db| Ok(db.pragma("temp_store"))).await.unwrap();
        assert_eq!(mode, 2, "MEMORY");
    }

    #[tokio::test]
    async fn an_answer_held_up_by_a_stats_snapshot_counts_the_wait() {
        let store = scratch_store("counter-lock").await;
        // A snapshot holds the counters while the job commits; the worker
        // cannot answer until it lets go.
        let (locked, inside) = std::sync::mpsc::channel();
        let (inserted, wait) = std::sync::mpsc::channel();
        let counters = store.counters.clone();
        let snapshot = std::thread::spawn(move || {
            let _held = counters.inner.lock().unwrap();
            locked.send(()).unwrap();
            // Start the measured delay after the insert. On a busy runner
            // the caller can take the entire delay just to enqueue the job.
            wait.recv().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(30));
        });
        inside.recv().unwrap();
        store
            .enqueue("held", None, move |db| {
                insert(1)(db)?;
                inserted.send(()).unwrap();
                Ok(())
            })
            .await
            .unwrap();
        snapshot.join().unwrap();
        let held = &store.stats()["operations"]["held"];
        assert!(held["ran_ms"].as_u64().unwrap() < 30);
        assert!(held["answered_ms"].as_u64().unwrap() >= 25);
    }

    #[tokio::test]
    async fn a_cheap_job_answered_with_a_costly_group_reports_the_wait() {
        let store = scratch_store("answered").await;
        let before = store.stats();
        let (held, gate) = hold(&store).await;
        let costly = queue_labelled(&store, "costly", |_| {
            std::thread::sleep(std::time::Duration::from_millis(30));
            Ok(())
        })
        .await;
        let cheap = queue_labelled(&store, "cheap", insert(1)).await;
        gate.send(()).unwrap();
        for job in [held, costly, cheap] {
            job.await.unwrap().unwrap();
        }
        let stats = store.stats();
        let cheap = &stats["operations"]["cheap"];
        let at_least = |histogram: &serde_json::Value, ms: u64| -> u64 {
            BUCKETS_US
                .iter()
                .zip(histogram.as_array().unwrap().iter().skip(1))
                .filter(|(lower, _)| **lower >= ms * 1_000)
                .map(|(_, n)| n.as_u64().unwrap())
                .sum()
        };
        // It ran in well under the costly job's sleep, but was answered
        // only after that job and the shared commit.
        assert_eq!(at_least(&cheap["ran"], 25), 0);
        assert_eq!(at_least(&cheap["answered"], 25), 1);
        assert!(cheap["answered_ms"].as_u64().unwrap() >= 30);
        let (groups, earlier) = (&stats["groups"], &before["groups"]);
        let delta =
            |field: &str| groups[field].as_u64().unwrap() - earlier[field].as_u64().unwrap();
        assert_eq!(delta("count"), 1, "held, costly and cheap share one group");
        assert_eq!(delta("jobs"), 3);
        let sizes = |g: &serde_json::Value| -> Vec<u64> {
            g["sizes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|n| n.as_u64().unwrap())
                .collect()
        };
        let grew: Vec<u64> = sizes(groups)
            .iter()
            .zip(sizes(earlier))
            .map(|(a, b)| a - b)
            .collect();
        assert_eq!(
            grew,
            [0, 0, 1, 0, 0, 0],
            "a group of three is in the up-to-four bucket"
        );
        assert!(groups["slowest_oldest_ms"].as_u64().unwrap() >= 30);
        assert_eq!(
            groups["oldest"]
                .as_array()
                .unwrap()
                .iter()
                .map(|n| n.as_u64().unwrap())
                .sum::<u64>(),
            groups["count"].as_u64().unwrap()
        );
    }

    #[tokio::test]
    async fn a_slot_waits_for_room_before_its_job_owns_anything() {
        let (sender, mut queue) = mpsc::channel(1);
        let store = Store {
            sender,
            reader: Arc::new(ReadQueue::unread()),
            shared: Arc::default(),
            path: Arc::new(std::path::PathBuf::new()),
            counters: Arc::default(),
            shrinking: Arc::default(),
        };
        let _first = store.queue("first", |_| Ok(())).await.unwrap();
        // A full queue: a caller cancelled while waiting still holds what
        // its job would have owned.
        let mut kept = Some(String::from("summary"));
        let waited = tokio::time::timeout(std::time::Duration::from_millis(20), store.slot()).await;
        assert!(waited.is_err());
        assert!(kept.is_some());
        let first = queue.recv().await.unwrap();
        assert_eq!(first.timing().label, "first");
        let slot = store.slot().await.unwrap();
        let owned = kept.take().unwrap();
        let _answer = slot.op("compact", move |_| Ok(owned));
        let queued = queue.try_recv().unwrap();
        assert_eq!(queued.timing().label, "compact");
    }

    #[test]
    fn live_counter_snapshots_reconcile_totals_and_histograms() {
        let (sender, _receiver) = mpsc::channel(1);
        let store = Store {
            sender,
            reader: Arc::new(ReadQueue::unread()),
            shared: Arc::default(),
            path: Arc::new(std::path::PathBuf::new()),
            counters: Arc::default(),
            shrinking: Arc::default(),
        };
        let start = Arc::new(Barrier::new(2));
        std::thread::scope(|scope| {
            let counters = store.counters.clone();
            let ready = start.clone();
            scope.spawn(move || {
                ready.wait();
                for index in 0..100_000 {
                    let now = std::time::Instant::now();
                    counters.record(
                        if index % 2 == 0 { "read" } else { "write" },
                        None,
                        now,
                        now,
                        index % 3 == 0,
                    );
                }
            });
            start.wait();
            for _ in 0..2_000 {
                let stats = store.stats();
                let operations = stats["operations"].as_object().unwrap();
                for (total, field) in [
                    ("jobs", "count"),
                    ("queued_ms", "queued_ms"),
                    ("ran_ms", "ran_ms"),
                    ("answered_ms", "answered_ms"),
                    ("storage_errors", "storage_errors"),
                ] {
                    let sum: u64 = operations
                        .values()
                        .map(|o| o[field].as_u64().unwrap())
                        .sum();
                    // Each part is rounded down to whole milliseconds on its
                    // own, the total once.
                    let total = stats[total].as_u64().unwrap();
                    assert!(
                        (sum..=sum + operations.len() as u64).contains(&total),
                        "{field}: {total} against parts summing to {sum}"
                    );
                }
                for operation in operations.values() {
                    for histogram in ["ran", "queued", "answered"] {
                        let sum: u64 = operation[histogram]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|n| n.as_u64().unwrap())
                            .sum();
                        assert_eq!(sum, operation["count"].as_u64().unwrap());
                    }
                }
            }
        });
        assert_eq!(store.stats()["jobs"], 100_000);
    }
}
