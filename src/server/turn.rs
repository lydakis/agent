//! One turn: model rounds, committed tool plans, tool execution, and the
//! terminal event. Tool failures are results the model sees; only the runtime
//! failing ends a turn early. A `wait` parks the turn: the task ends, the
//! store holds the state (including any calls still to run), and a resumed
//! task records the results and carries on.
//!
//! No transcript lives in memory. Each model call streams the bot's bounded
//! context window from the store in batches; items appended during the turn
//! are committed before the next call and read back like any other.
use super::{
    handles::{Completion, Handle, Handles, Waiter, now_ms, wait_result},
    hub::Hub,
};
use agent_runtime::{
    Error, Result,
    codec::split_model,
    fail,
    provider::{
        Asker, Chain, Delta, Items, PERSISTENT, Progress, Provider, Report,
        Request as ModelRequest, ToolCall, persistent,
    },
    rules::Ruling,
    sandbox::Policy,
    store::{
        AfterTurn, Answer, ArtifactLines, Bot, CallAnswer, Charge, ContextPrefix, ContextUsage,
        Database, DetachedRow, ElisionPlan, Gated, Halt, Halted, Joined, Lifted, LiftedRun, Limit,
        LostRow, ProcessKind, Retained, Settings, Slot, Spend, Store, Strip, TURN_VIEW_ACCOUNTING,
        WaitEnd, Waiting, Window, listed_command, unserved,
    },
    tools::{
        Agents, Cord, Files, HISTORY_PAGE_BYTES, MAX_FOREGROUND_MS, Metrics, Outcome,
        POLL_YIELD_MS, Place, Prepared, ReadSource, Registry, Spill, Stopper,
    },
};
use bytes::Bytes;
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    ops::ControlFlow,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};
use tokio::sync::{Notify, mpsc, oneshot, watch};

/// The error a cancelled turn ends with, sent on its cancel channel: a
/// client's interrupt, or the daemon shutting down around it.
pub const INTERRUPTED: &str = "cancelled";
/// The daemon stopping around a running turn, which parks it for the next
/// start rather than ending it.
pub const SHUTDOWN: &str = "daemon_shutdown";
/// A running turn's end when the daemon is paused.
pub const PAUSED: &str = "daemon_paused";
/// Attempts per model call before its failure is the turn's failure, and the
/// wall-clock budget those attempts may span. A model call has no side
/// effects, so retrying one is always safe; a tool is never rerun.
const MAX_ATTEMPTS: u32 = 8;
/// How long a command the load gate holds back waits live, a reading or
/// two of the gate, before its turn parks.
const LOAD_HOLD: std::time::Duration = std::time::Duration::from_millis(1500);
/// Refusals for pace are spaced by the pool and are not the request's fault,
/// so they get many more attempts inside the same time budget.
const MAX_PACED_ATTEMPTS: u32 = 64;
/// Bytes of streamed text one live event carries. A provider's delta is a
/// few words; one far longer goes out in pieces, each fitting an event even
/// with every byte escaped six times over.
const DELTA_PIECE: usize = 128 * 1024;
use agent_runtime::provider::pace::MIN_PARK;
const RETRY_BUDGET: std::time::Duration = std::time::Duration::from_secs(300);
/// Nodes per piece of a compaction catch-up walk: a few milliseconds of
/// metadata reads, after which other bots' reads may run.
const CATCH_UP_PIECE_NODES: i64 = 1024;
/// A window budget no view reaches, for reading one whole from its saved
/// start.
const UNBOUNDED: i64 = i64::MAX / 4;
/// How long a `wait` only on calls that yielded waits when given no
/// `timeout_ms`, as Codex's `wait` on a running cell takes
/// `DEFAULT_WAIT_YIELD_TIME_MS` (`code-mode-protocol/src/runtime.rs`): the
/// model then sees what queued meanwhile, and waits again to keep waiting.
const SCRIPT_WAIT_MS: u64 = 10_000;
/// Read-ahead while a body streams: a batch stops at either bound, so the
/// memory held per in-flight request is a number, not a function of item
/// sizes. An item larger than the byte bound travels alone.
const WINDOW_BATCH: usize = 64;
const WINDOW_BATCH_BYTES: u64 = 256 * 1024;

/// Stored items to stream: ids with their weights as sent, the bytes each
/// loses without thinking, what each one's pictures add beyond their
/// weight, and the elision floor the sizes count stubs to.
#[derive(Clone, Copy)]
struct Span<'a> {
    ids: &'a [i64],
    sizes: &'a [u32],
    thinking: &'a [u32],
    pictured: &'a [i32],
    elided: i64,
    /// Whether a Responses reasoning item the strip names goes whole, as
    /// `thinking` then counts it ([`Turn::reasoning`]).
    reasoning: bool,
    /// Effort changes, each an item sent ahead of the item whose id it
    /// names ([`effort_marks`]); those for items outside `ids` are unsent.
    marks: &'a [(i64, Bytes)],
    /// The item that takes a cache breakpoint, with the breakpoint's bytes
    /// ([`Provider::cache_mark`]); `None` when no item does.
    anchor: Option<&'a (i64, Bytes)>,
}
impl Span<'_> {
    const EMPTY: Span<'static> = Span {
        ids: &[],
        sizes: &[],
        thinking: &[],
        pictured: &[],
        elided: 0,
        reasoning: false,
        marks: &[],
        anchor: None,
    };
}

/// A stable fingerprint of what a window's thinking is bound to: the
/// encoded prefix in front of it, the tools sent with it, its first item,
/// and the endpoint and model that read it back. A signature is only valid
/// for the model that wrote it, on the endpoint that holds its key, behind
/// the same tools and instructions. FNV-1a, so it survives restarts and
/// upgrades.
fn fingerprint(prefix: &[u8], tools: &[u8], first: i64, url: &str, model: &str) -> i64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let reader = [url, model].map(|part| (part.len() as u64).to_le_bytes());
    for byte in prefix
        .iter()
        .chain(&(tools.len() as u64).to_le_bytes())
        .chain(tools)
        .chain(&first.to_le_bytes())
        .chain(&reader[0])
        .chain(url.as_bytes())
        .chain(&reader[1])
        .chain(model.as_bytes())
    {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash as i64
}

/// What goes ahead of a window's prompts on the turn's model: its changes of
/// effort, where the model takes them as marks, persistent mode's steps,
/// where it serves that mode, and its bot's permissions on any model.
pub struct Marking {
    own: Option<Box<str>>,
    levels: &'static [&'static str],
    efforts: bool,
    persistent: bool,
}

/// Where a window's turns change effort, and to what: each turn's prompt
/// (by its index in the window) whose effort differs from the one before
/// it, the first against the bot's own. A turn that asked for none, or for
/// a level the model does not take (one from before a switch of model),
/// runs at the bot's own.
fn mark_levels<'a>(
    window: &'a agent_runtime::store::Window,
    own: &'a str,
    levels: &[&str],
) -> Vec<(usize, &'a str)> {
    let mut changes = Vec::new();
    let mut effective = own;
    for (index, effort, _) in &window.efforts {
        let effort = (effort.as_deref())
            .filter(|level| levels.contains(level))
            .unwrap_or(own);
        if effort != effective {
            changes.push((*index, effort));
            effective = effort;
        }
    }
    changes
}

/// Persistent mode's steps over a window's turns, by each prompt's index:
/// where it starts, each turn in it, and where it stops, each turn's effort
/// taken as for [`mark_levels`]. A window opens with the mode off, as a
/// conversation does, so one that starts inside it says it again.
fn persistent_steps(
    window: &agent_runtime::store::Window,
    own: Option<&str>,
    levels: &[&str],
) -> Vec<(usize, persistent::Step)> {
    let mut steps = Vec::new();
    let mut on = false;
    for (index, effort, at) in &window.efforts {
        let effort = (effort.as_deref()).filter(|level| levels.contains(level));
        let now = effort.or(own) == Some(PERSISTENT);
        match (on, now) {
            (false, true) => steps.push((*index, persistent::Step::Start(*at))),
            (true, true) => steps.push((*index, persistent::Step::Turn(*at))),
            (true, false) => steps.push((*index, persistent::Step::Stop)),
            (false, false) => {}
        }
        on = now;
    }
    steps
}

/// What says a change of effort as an item, on the turn's model.
type MarkFn<'a> = dyn Fn(&str) -> agent_runtime::Result<Bytes> + 'a;

/// The items that go ahead of a window's prompts, by index, with how many
/// there are: each change of effort among `levels`, the model's, where
/// `mark` says them, then persistent mode's step, where `persistent`.
/// Indexes ascend.
fn window_marks(
    window: &agent_runtime::store::Window,
    own: Option<&str>,
    levels: &[&str],
    mark: Option<&MarkFn<'_>>,
    persistent: bool,
) -> agent_runtime::Result<Vec<(usize, Bytes, usize)>> {
    let mut marks: Vec<(usize, Vec<u8>, usize)> = match (mark, own) {
        (Some(mark), Some(own)) => mark_levels(window, own, levels)
            .into_iter()
            .map(|(index, level)| Ok((index, mark(level)?.to_vec(), 1)))
            .collect::<agent_runtime::Result<_>>()?,
        _ => Vec::new(),
    };
    if persistent {
        for (index, step) in persistent_steps(window, own, levels) {
            let items = persistent::items(step);
            if items.is_empty() {
                continue;
            }
            match marks.binary_search_by_key(&index, |(at, ..)| *at) {
                Ok(at) => {
                    marks[at].1.push(b',');
                    marks[at].1.extend_from_slice(&items);
                    marks[at].2 += step.count();
                }
                Err(at) => marks.insert(at, (index, items, step.count())),
            }
        }
    }
    Ok(marks
        .into_iter()
        .map(|(index, mark, count)| (index, mark.into(), count))
        .collect())
}

/// `marks` with what the window says of its bot's permissions ahead of each
/// prompt that carries any, before the marks already there
/// ([`agent_runtime::permissions`]). They go on every model.
fn with_permissions(
    window: &agent_runtime::store::Window,
    marks: Vec<(usize, Bytes, usize)>,
) -> agent_runtime::Result<Vec<(usize, Bytes, usize)>> {
    if window.permissions.is_empty() {
        return Ok(marks);
    }
    let mut merged: Vec<(usize, Vec<u8>, usize)> = marks
        .into_iter()
        .map(|(at, mark, count)| (at, mark.to_vec(), count))
        .collect();
    for (index, text) in &window.permissions {
        let mut item = agent_runtime::permissions::item(window.family, text)?;
        match merged.binary_search_by_key(index, |(at, ..)| *at) {
            Ok(at) => {
                item.push(b',');
                item.append(&mut merged[at].1);
                merged[at].1 = item;
                merged[at].2 += 1;
            }
            Err(at) => merged.insert(at, (*index, item, 1)),
        }
    }
    Ok(merged
        .into_iter()
        .map(|(index, mark, count)| (index, mark.into(), count))
        .collect())
}

/// The start of a window's last turn, when it runs in persistent mode, for
/// the items a call of it sends after the window ([`persistent::tail`]):
/// `Some(None)` when its start is not known.
fn persistent_turn(
    window: &agent_runtime::store::Window,
    own: Option<&str>,
    levels: &[&str],
) -> Option<Option<i64>> {
    let (_, effort, at) = window.efforts.last()?;
    let effort = (effort.as_deref()).filter(|level| levels.contains(level));
    (effort.or(own) == Some(PERSISTENT)).then_some(*at)
}

/// Split window items into read-ahead batches by count and by bytes.
fn batches(ids: &[i64], sizes: &[u32], pictured: &[i32]) -> Vec<Vec<i64>> {
    let mut out: Vec<Vec<i64>> = Vec::with_capacity(ids.len().div_ceil(WINDOW_BATCH));
    let mut bytes = 0u64;
    for (index, id) in ids.iter().enumerate() {
        // Read as stored: with its pictures' bytes.
        let size = (i64::from(sizes.get(index).copied().unwrap_or(0))
            + i64::from(pictured.get(index).copied().unwrap_or(0)))
        .max(0) as u64;
        let full = out
            .last()
            .is_some_and(|b| b.len() >= WINDOW_BATCH || bytes + size > WINDOW_BATCH_BYTES);
        if out.is_empty() || full {
            out.push(Vec::new());
            bytes = 0;
        }
        out.last_mut().unwrap().push(*id);
        bytes += size;
    }
    out
}

/// Stored items read batch by batch and joined by commas, each batch after
/// the items the ones before it held. A batch can come back empty when
/// every item in it held only replayed thinking.
#[allow(clippy::too_many_arguments)]
fn item_chunks(
    store: Store,
    chunks: Arc<[Vec<i64>]>,
    strip: Strip,
    reasoning: bool,
    elided: i64,
    marks: Arc<[(i64, Bytes)]>,
    replaced: Arc<[(i64, Bytes)]>,
    anchor: Option<(i64, Bytes)>,
) -> impl futures_util::Stream<Item = std::io::Result<Bytes>> + Send + 'static {
    stream::unfold((0, Joined::default()), move |(index, joined)| {
        let (store, chunks, marks, replaced) = (
            store.clone(),
            chunks.clone(),
            marks.clone(),
            replaced.clone(),
        );
        let anchor = anchor.clone();
        async move {
            let count = chunks.len();
            if index == count {
                return None;
            }
            let read = store
                .read("items_by_ids", move |db| {
                    let mut joined = joined;
                    let bytes = db.items_sent(
                        &chunks[index],
                        strip,
                        reasoning,
                        elided,
                        &marks,
                        &replaced,
                        anchor.as_ref().map(|(id, mark)| (*id, &mark[..])),
                        &mut joined,
                    )?;
                    Ok((bytes, joined))
                })
                .await;
            Some(match read {
                Ok((bytes, joined)) => (Ok(Bytes::from(bytes)), (index + 1, joined)),
                Err(error) => (Err(std::io::Error::other(error.code)), (count, joined)),
            })
        }
    })
}

/// The Responses prompt-cache key for a bot's calls: the store id of the bot
/// whose cache it shares (its own, or a fork's source) under the store's
/// identity, so bots of different stores (every Harbor container's first
/// bot is id 1) never share a key, and a daemon restart keeps every bot's
/// cache affinity. A summary sent as a request of its own has its own
/// prefix, so its own key; one sent as a copy of the bot's call shares the
/// bot's.
fn cache_key(identity: u128, bot: i64, summary: bool) -> String {
    let suffix = if summary { "-summary" } else { "" };
    format!("{identity:032x}-{bot}{suffix}")
}

pub struct Turn {
    pub bot: String,
    pub turn: i64,
    pub store: Store,
    /// The store's identity, for provider cache keys.
    pub identity: u128,
    pub providers: Arc<HashMap<String, Provider>>,
    /// The person's fallbacks by model, for a bot that names none.
    pub fallbacks: Arc<agent_runtime::provider::Fallbacks>,
    pub registry: Registry,
    pub hub: Hub,
    pub handles: Handles,
    pub background_failures: mpsc::UnboundedSender<Error>,
    /// The bot's context, compaction and approval settings, read with its
    /// record when the turn's rounds begin.
    pub settings: std::sync::OnceLock<Settings>,
    /// The bot's command rules, read with its record as the turn's rounds
    /// begin and taken again from `given_rules` at the top of each round:
    /// a round rules its calls by one set, so one that announces a call and
    /// the run that starts it agree.
    pub rules: std::sync::Mutex<Option<Arc<agent_runtime::rules::Rules>>>,
    /// Rules a `configure` gave the bot while this turn runs, which its
    /// next round takes.
    pub given_rules: Arc<std::sync::Mutex<Option<Arc<agent_runtime::rules::Rules>>>>,
    /// Folders read again a `configure` gave the bot while this turn runs,
    /// which its next round takes.
    pub given_readable: Arc<std::sync::Mutex<Option<Vec<String>>>>,
    /// While a resumed park's calls run, what the rules made of them as
    /// their round was announced; otherwise the turn's own `rules`.
    pub ruled: std::sync::Mutex<Option<Arc<agent_runtime::rules::Rules>>>,
    /// The turn's model's context window, as the turn starts.
    pub window: std::sync::OnceLock<u64>,
    /// The bot's last call's bytes and the input tokens the provider
    /// counted for them, and the bytes of the instructions and of the
    /// tools sent beside the view, as the turn last read them: what puts
    /// the model's window in view bytes ([`Turn::input_limit`]). `None`
    /// before a first call.
    pub estimate: std::sync::Mutex<Option<(u64, u64, usize, usize)>>,
    /// The bot's own effort and the levels its model's family takes, and
    /// whether the turn's model takes a change of effort inside the
    /// conversation: what its windows keep room for ([`Turn::marks_room`]).
    pub marking: std::sync::OnceLock<Marking>,
    /// The park this task continues, already claimed by the service: record
    /// its wait results, then keep going.
    pub resumed: Option<Waiting>,
    /// A steer for this bot may be queued. Set by the service, cleared by
    /// the boundary before it reads, so unrelated bots never pay for one
    /// bot's pending steer.
    pub steers: Arc<AtomicBool>,
    /// Set by the service when a client asks for a summary; the next round
    /// boundary takes it. The bot's record holds the request too, so a
    /// turn that parks or a daemon that restarts still takes it.
    pub compact: Arc<AtomicBool>,
    /// A `steer` for this turn, which ends what waits on someone rather
    /// than on work: a `wait`, a call waiting on its verdict.
    pub lift: Arc<Lift>,
    pub tokens: Arc<TokenTotals>,
    /// Results this turn's `read` found on the bot's lineage.
    pub read_results: std::sync::Mutex<Vec<i64>>,
    /// What summaries held and spent beside the turn's own accounting.
    pub side: SideCounts,
    /// Set by the service when the daemon stops taking work: the turn
    /// starts no model call or tool call after it and parks at its next
    /// boundary, for the next start to continue.
    pub stopping: Arc<AtomicBool>,
    /// Every bot's summary started as one of its turns ended.
    pub aheads: Aheads,
    /// This bot's, as this task started: installed at a boundary once it
    /// lands, waited for only when the view no longer fits.
    pub ahead: Option<Arc<Ahead>>,
    /// The summary this turn starts as it ends, for the service to run.
    pub after: std::sync::Mutex<Option<After>>,
    /// Set while this turn's summary runs after it ended, which bills it.
    pub tailing: AtomicBool,
    /// Terminal failures reported during planning or a summary call,
    /// so a tail knows whether its end was told. Install refusals are
    /// terminal in the install job itself.
    pub failed: AtomicU32,
    /// Per-turn timing state for daemon-wide `begin_to_call` and
    /// `reply_to_finished` histograms.
    pub trace: TurnTrace,
}

/// A steer waiting for the running turn's next boundary. Armed by `steer`
/// delivery alone and cleared where the boundary reads steers.
///
/// Only a person's steer cuts a running script short: its client is asked,
/// once, to yield the call, as only Codex's user input makes a running
/// `exec` yield. Another agent's message or a client's note lets the
/// script run on. No steer moves any other running call: a command or a
/// client's call runs until it ends or yields on its own time, as Codex's
/// do, and the steer joins at the next model request.
///
/// What waits on someone rather than on work goes at once: a `wait` ends
/// with what resolved, and a call waiting on its verdict, or one whose
/// step does, moves to the background. A `wait` on yielded scripts alone
/// ends only for a person's steer, as Codex's `wait` on a running cell
/// yields only to user input.
#[derive(Default)]
pub struct Lift {
    /// 0 for no steer, else the highest [`Steerer`] among those that wait.
    armed: AtomicU8,
    notify: Notify,
}
/// Who wrote the steers that wait for the turn's next boundary, which
/// says what they cut short ([`Lift`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Steerer {
    /// Anyone: another agent, a client's note, or a person.
    Anyone = 1,
    /// A person, among them ([`agent_runtime::store::Database::person_steer`]).
    Person = 2,
}
impl Steerer {
    /// `Person` when a person's steer is among those that wait.
    pub fn by(person: bool) -> Self {
        match person {
            true => Steerer::Person,
            false => Steerer::Anyone,
        }
    }
}
impl Lift {
    pub fn arm(&self, by: Steerer) {
        self.armed.fetch_max(by as u8, Relaxed);
        self.notify.notify_waiters();
    }
    fn clear(&self) {
        self.armed.store(0, Relaxed);
    }
    /// Whether the steers that wait include `by`'s: any steer for
    /// `Anyone`, a person's for `Person`.
    fn is_armed(&self, by: Steerer) -> bool {
        self.armed.load(Relaxed) >= by as u8
    }
    /// Once [`Lift::is_armed`] for `by`.
    async fn armed(&self, by: Steerer) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_armed(by) {
                break;
            }
            notified.await;
        }
    }
}

/// What a message that joins the turn did to a call waiting on someone.
enum Lifting {
    /// Moved to background command `proc:N`, with when its wait lapses.
    Lifted(i64, Option<u64>),
    /// Its client is asked to yield it ([`agent_runtime::store::Database::ask_yield`]).
    YieldAsked,
    /// Its client yields it, to a person's message only: it runs on.
    Yields,
    /// Neither: it is decided or answered by now, and the next check takes
    /// it.
    Taken,
}

/// A running foreground command's time to yield, when its call names one,
/// at most [`MAX_FOREGROUND_MS`] however long it asked, as Codex clamps
/// `exec_command`'s yield time: it moves to the background then and is
/// never killed. With none it runs until it ends.
async fn yields(yield_ms: Option<u64>) {
    match yield_ms {
        Some(ms) => tokio::time::sleep(Duration::from_millis(ms.min(MAX_FOREGROUND_MS))).await,
        None => std::future::pending().await,
    }
}
/// Each folder's holds and its read.
type FolderReads = HashMap<String, (usize, Arc<FolderRead>)>;
/// The folders a turn reads for an agent it makes, each read by one at a
/// time ([`Turn::on_folder`]), with the path its reader waits on. A folder
/// is held while a call waits on it or a read of it runs, counted under
/// the lock, and forgotten when the last hold ends.
static FOLDER_READS: std::sync::LazyLock<std::sync::Mutex<FolderReads>> =
    std::sync::LazyLock::new(Default::default);

fn folder_reads() -> std::sync::MutexGuard<'static, FolderReads> {
    FOLDER_READS.lock().unwrap_or_else(|e| e.into_inner())
}

/// One hold on a folder in [`FOLDER_READS`]: the last to end forgets it.
struct FolderHold {
    folder: String,
    entry: Arc<FolderRead>,
}
impl FolderHold {
    fn new(folder: &str) -> Self {
        let mut reads = folder_reads();
        let (holds, entry) = reads.entry(folder.to_owned()).or_default();
        *holds += 1;
        FolderHold {
            folder: folder.to_owned(),
            entry: entry.clone(),
        }
    }
    fn again(&self) -> Self {
        FolderHold::new(&self.folder)
    }
}
impl Drop for FolderHold {
    fn drop(&mut self) {
        let mut reads = folder_reads();
        if let Some((holds, _)) = reads.get_mut(&self.folder) {
            *holds -= 1;
            if *holds == 0 {
                reads.remove(&self.folder);
            }
        }
    }
}

struct FolderRead {
    one: Arc<tokio::sync::Semaphore>,
    waiting: agent_client::policy::Waiting,
}
impl Default for FolderRead {
    fn default() -> Self {
        FolderRead {
            one: Arc::new(tokio::sync::Semaphore::new(1)),
            waiting: Default::default(),
        }
    }
}

/// The last lines of output a command that yields reports, as Codex hands
/// back what a yielded command wrote so far.
const YIELD_LINES: usize = 20;
/// The most of one round's calls a bot runs at once. Each command also
/// waits for the daemon's process budget, so this is a bot's share of it.
pub(super) const PARALLEL_CALLS: usize = 4;

/// A tool's result, or the command, which ran past its call's
/// timeout_ms, moved to the background.
enum Ran<F, T = Outcome> {
    Done(Result<T>),
    Yielded(std::pin::Pin<Box<F>>),
}

/// Provider-reported tokens across every turn since the daemon started,
/// and what the timed calls took: relaxed atomics, no lock, no storage
/// read for `stats`.
#[derive(Default)]
pub struct TokenTotals {
    input: std::sync::atomic::AtomicU64,
    cached_input: std::sync::atomic::AtomicU64,
    output: std::sync::atomic::AtomicU64,
    /// Timed calls, their output, and their model, first-output and
    /// daemon time, as `usage` sums them.
    timed: [std::sync::atomic::AtomicU64; 5],
}
impl TokenTotals {
    pub fn add(&self, usage: &agent_runtime::provider::Usage) {
        self.input.fetch_add(usage.input_tokens, Relaxed);
        self.cached_input
            .fetch_add(usage.cached_input_tokens, Relaxed);
        self.output.fetch_add(usage.output_tokens, Relaxed);
        if usage.model_ms > 0 {
            let times = [
                1,
                usage.timed_output_tokens(),
                usage.model_ms,
                usage.first_token_ms,
                usage.daemon_ms,
            ];
            for (total, time) in self.timed.iter().zip(times) {
                total.fetch_add(time, Relaxed);
            }
        }
    }
    pub fn snapshot(&self) -> serde_json::Value {
        let (input, cached, output) = (
            self.input.load(Relaxed),
            self.cached_input.load(Relaxed),
            self.output.load(Relaxed),
        );
        let [rounds, timed_output, model_ms, first_token_ms, daemon_ms] =
            self.timed.each_ref().map(|total| total.load(Relaxed));
        json!({"input_tokens":input,"cached_input_tokens":cached,"output_tokens":output,
            "cache_hit":agent_runtime::store::cache_hit(cached as i64, input as i64),
            "timed_rounds":rounds,"timed_output_tokens":timed_output,"model_ms":model_ms,
            "first_token_ms":first_token_ms,"daemon_ms":daemon_ms})
    }
}

/// Daemon-wide turn phase histograms, for `stats`: `begin_to_call` (turn
/// spawn/begin -> provider request sent) and `reply_to_finished` (provider
/// stream end -> terminal event published).
#[derive(Default)]
pub struct TurnTimings {
    pub begin_to_call: agent_runtime::store::Histogram,
    pub reply_to_finished: agent_runtime::store::Histogram,
    /// Turns currently between provider stream end and terminal publication,
    /// bounded by active turns.
    finishing: std::sync::Mutex<HashMap<i64, std::time::Instant>>,
}
impl TurnTimings {
    /// Register when `turn`'s provider stream ended before its terminal commit
    /// is queued, so `publish` can record `reply_to_finished` once published.
    pub fn expect_finish(&self, turn: i64, reply_at: std::time::Instant) {
        self.finishing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(turn, reply_at);
    }
    /// Clean up a turn whose finish commit did not land (e.g., shutdown).
    pub fn cancel_finish(&self, turn: i64) {
        self.finishing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&turn);
    }
    /// Record `reply_to_finished` once the publisher delivers `turn`'s
    /// terminal event and resolves waiters.
    pub fn note_finished(&self, turn: i64) {
        let reply_at = self
            .finishing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&turn);
        if let Some(reply_at) = reply_at {
            self.reply_to_finished.record(reply_at.elapsed());
        }
    }
    pub fn snapshot(&self) -> Value {
        json!({
            "buckets_us": agent_runtime::store::BUCKETS_US,
            "begin_to_call": self.begin_to_call.snapshot(),
            "reply_to_finished": self.reply_to_finished.snapshot(),
        })
    }
}

/// Per-turn timing state (lock-free, fixed size).
pub struct TurnTrace {
    timings: Arc<TurnTimings>,
    spawned_at: tokio::time::Instant,
    called: AtomicBool,
    /// Monotonic nanoseconds since `spawned_at` (+1, 0 = none) when the last
    /// non-summary provider stream ended.
    last_reply_ns: AtomicU64,
    /// The model call the turn waits on. Shared with the turn's active
    /// entry, which `bots` reads.
    pub progress: Arc<Progress>,
}
impl Default for TurnTrace {
    fn default() -> Self {
        Self::new(Arc::default())
    }
}
impl TurnTrace {
    pub fn new(timings: Arc<TurnTimings>) -> Self {
        Self {
            timings,
            spawned_at: tokio::time::Instant::now(),
            called: AtomicBool::new(false),
            last_reply_ns: AtomicU64::new(0),
            progress: Arc::default(),
        }
    }
    pub fn note_sent(&self, sent_at: tokio::time::Instant) {
        if !self.called.swap(true, Relaxed) {
            self.timings
                .begin_to_call
                .record(sent_at.saturating_duration_since(self.spawned_at));
        }
    }
    pub fn note_reply_end(&self) {
        let ns = self
            .spawned_at
            .elapsed()
            .as_nanos()
            .min(u64::MAX as u128 - 1) as u64;
        self.last_reply_ns.store(ns + 1, Relaxed);
    }
    pub fn last_reply_at(&self) -> Option<std::time::Instant> {
        let ns = self.last_reply_ns.load(Relaxed);
        (ns != 0).then(|| self.spawned_at.into_std() + Duration::from_nanos(ns - 1))
    }
    pub fn timings(&self) -> &Arc<TurnTimings> {
        &self.timings
    }
}

/// The model a refused request is sent to next: the bot's fallback.
struct Fallback {
    provider: Arc<Provider>,
    /// Its provider binding and model, which its usage is priced at.
    name: String,
    model: String,
    /// The refusal's credit, when the retry stays on the same provider.
    credit: Option<String>,
    /// Chosen, and not yet sent.
    pending: bool,
}

impl Fallback {
    /// As a call parked on its pool keeps it.
    fn parked(&self) -> agent_runtime::store::ParkedFallback {
        agent_runtime::store::ParkedFallback {
            model: format!("{}/{}", self.name, self.model),
            credit: self.credit.clone(),
        }
    }
}

/// Lives outside the cancellable rounds future. No allocation or per-attempt
/// storage write: each execution segment flushes once, including when parked.
#[derive(Default)]
struct Accounting {
    retries: u64,
    paced_ms: u64,
    retrying: bool,
    report: Report,
    /// Attempts and non-pacing time spent by the unfinished model call.
    call_attempts: u32,
    call_spent_ms: u64,
    /// The fallback the unfinished call went to.
    call_fallback: Option<agent_runtime::store::ParkedFallback>,
    /// The unfinished call fell back to standard speed.
    call_standard: bool,
    /// A call the provider refused as past the model's window, and whether
    /// a summary installed since made room: the next boundary summarizes,
    /// and the call goes once more only if it made room. Kept in the park
    /// record until it does.
    full: Option<(Error, bool)>,
    /// The unfinished call went once more after such a refusal, kept in
    /// the park record: a second refusal ends the turn.
    refilled: bool,
    /// The turn's call ended on a 400 it had nothing left to resend
    /// without: no replayed thinking, or none left to withhold. No error
    /// type says a view is past the model's window for every provider
    /// (Anthropic's and Bedrock's say it in words alone), so the turn
    /// takes the view as one the model cannot take, as a refusal of a
    /// full window: summarized and sent once more.
    unaccepted: bool,
    /// The estimate such a 400 took from the refused view, as the whole
    /// window, and what the bot knew before: put back if the view sent once
    /// more is refused too, as then its size was not the cause. A call
    /// accepted after it records what it measured, as any. Kept in the
    /// park record until then.
    unproven: Option<agent_runtime::store::Unproven>,
    /// Set when a call parked the turn on a closed pool.
    parked_until: u64,
    /// Persist the call's phase with its existing park transaction.
    compaction: bool,
    /// What the summary call copies, kept in the park record so its retry
    /// copies that call again, cut where the sizes it then sees choose.
    copied: Option<agent_runtime::store::CopiedCall>,
    /// The provider's sticky-routing token for this turn's model calls,
    /// kept in the park record while the turn waits.
    route: std::sync::OnceLock<String>,
    /// A summary's own, running beside the turn's call.
    beside: bool,
    /// The tokens a summary beside the turn's call holds of its budget.
    summary_held: Spend,
    /// Until when a summary that parked on its pool is not tried again
    /// while the view fits, kept in the park record.
    summary_retry_at: u64,
    /// The model has replied in this turn, also before a park it resumed
    /// from, so a reply with nothing in it, as after a reaction with nothing
    /// to add, ends the turn rather than failing it. An empty reply to a
    /// prompt fails; an empty summary is the summary's own failure.
    answered: bool,
    /// The cause a person can fix that parks the turn, when one does; and
    /// when the run of holds it belongs to began, kept across tries.
    blocked: Option<agent_runtime::store::Blocked>,
    held_since: Option<u64>,
    /// The error a failed call parked on while it backs off, when it
    /// parked so rather than on a closed pool or a hold.
    backing_off: Option<String>,
    /// The limit the call goes to without tool calls, if one does.
    limit: Option<Limit>,
    /// The daemon's own clock toward the next call: since when it runs
    /// (the segment's start, or the model's last answer), how long of
    /// that went to the calls it ran, and what summaries had held the turn
    /// when it began. A summary's own accounting keeps none.
    since: Option<(tokio::time::Instant, std::time::Duration, u64)>,
    /// When the calls since the model's last answer ended, their last
    /// result landed, and what summaries had held the turn by then.
    calls_ended: Option<(tokio::time::Instant, u64)>,
}
impl Accounting {
    /// Where a refusal's recovery was as the turn parked: a refusal still
    /// waiting on its summary, and whether the call already went once more.
    fn resume_refusal(&mut self, waiting: &agent_runtime::store::Waiting) {
        self.refilled = waiting.refilled;
        self.unproven = waiting.unproven;
        let code = match waiting.unproven {
            Some(_) => "provider_http_400",
            None => agent_runtime::provider::CONTEXT_FULL,
        };
        self.full = waiting.refused.clone().map(|detail| {
            let mut error = Error::new(code);
            error.detail = Some(detail).filter(|detail| !detail.is_empty());
            (error, false)
        });
    }
    /// Park on a cause a person can fix: the call is tried again after the
    /// hold's wait, no later than the bot's `hold_ms` allows, with a fresh
    /// retry budget. That try counts as a retry. Returns when.
    fn hold(&mut self, error: &Error, hold_ms: u64) -> u64 {
        let now = now_ms();
        let blocked = agent_runtime::store::Blocked {
            code: error.code.clone(),
            detail: error.detail.clone(),
            since_ms: *self.held_since.get_or_insert(now),
        };
        self.call_attempts = 1;
        self.call_spent_ms = 0;
        self.parked_until = now + blocked.wait_ms(now, hold_ms);
        self.blocked = Some(blocked);
        self.backing_off = None;
        self.parked_until
    }
    fn totals(&self) -> (u64, u64) {
        (
            self.retries + u64::from(self.retrying && self.report.dispatched),
            self.paced_ms + self.report.paced_ms,
        )
    }
    /// Until when a summary is not tried again, if later than now.
    fn summary_retry(&self) -> Option<u64> {
        Some(self.summary_retry_at).filter(|at| now_ms() < *at)
    }
    /// The daemon's clock runs again from now.
    fn restart(&mut self, held_ms: u64) {
        self.since = Some((
            tokio::time::Instant::now(),
            std::time::Duration::ZERO,
            held_ms,
        ));
        self.calls_ended = None;
    }
    /// Time from `started` went to calls the daemon ran, not to itself;
    /// they ended now, with summaries having held the turn `held_ms`.
    fn ran_calls(&mut self, started: tokio::time::Instant, held_ms: u64) {
        if let Some((_, aside, _)) = &mut self.since {
            *aside += started.elapsed();
        }
        self.calls_ended = Some((tokio::time::Instant::now(), held_ms));
    }
    fn begin(&mut self, retrying: bool) {
        (self.retries, self.paced_ms) = self.totals();
        self.report = Report::default();
        self.retrying = retrying;
    }
}

/// What the round that just ran does to its turn, by its results' end mark.
enum RoundEnd {
    /// It goes on: some result did not carry the mark.
    On,
    /// It ends here.
    Ends,
    /// It ends unless the steer that joined meanwhile goes in.
    UnlessSteered,
}

enum Round {
    Finished,
    /// The turn is parked or was ended elsewhere; nothing to finish here.
    Parked,
    /// Parked on a closed pool until the given time.
    Paced(u64),
    /// Parked on a verdict whose gate lapses at the given time.
    Lapses(u64),
    /// The daemon is stopping: park here, with nothing in flight.
    Drained,
}
/// How long an answered call holds its turn's slot for the answer before
/// it parks, at most: the bot's approval hold, when that is shorter.
const ANSWER_HOLD_MS: u64 = 250;
/// How many turns `history` lists of another agent.
const HISTORY_TURNS: usize = 20;
/// Why a round's calls stopped before the last one ran: the turn parked,
/// on handles or a verdict, and is resumed by the service.
enum Stop {
    Parked,
    /// Parked on a verdict or a wait; the service wakes it when a gate lapses.
    Lapses(u64),
    /// The daemon is stopping: the calls left in the round do not start.
    Drained,
}
impl Stop {
    fn round(self) -> Round {
        match self {
            Stop::Parked => Round::Parked,
            Stop::Lapses(at) => Round::Lapses(at),
            Stop::Drained => Round::Drained,
        }
    }
}
/// A gated call's fate once its verdict is in.
enum Approval {
    Run,
    Denied,
    /// A message lifted it to the background: its call is answered with
    /// the handle, recorded already.
    Lifted,
    Stop(Stop),
}

pub enum Exit {
    Finished(Option<Error>),
    Parked,
    /// Parked on a rate-limited pool, or on a verdict whose gate lapses;
    /// the service resumes it at this time unless something resumes it first.
    Paced(u64),
}

/// Completion as one storage job: the terminal event, the outcome its
/// waiters get, and retention, all or nothing, so a failed completion can
/// be submitted again. The worker publishes all of it after the job commits.
/// It says whether the bot's next message is ready to start, which only an
/// end can make so: the service looks for ready work only then.
pub struct Finished;

impl Finished {
    pub fn record(
        db: &mut agent_runtime::store::Database,
        bot: &str,
        turn: i64,
        error: Option<&Error>,
        summary_after: bool,
    ) -> Result<bool> {
        let (outcome, next) = db.atomic(|db| {
            db.finish_noting(turn, error, summary_after)?;
            let outcome = db
                .turn_outcome(bot, turn)?
                .ok_or_else(|| Error::new("stale_turn"))?;
            // A later steer may already be terminal, placing this completion
            // outside retention: the outcome is captured above, and the
            // turn's own records are kept so its terminal event is published.
            db.retain(bot, Some(turn))?;
            Ok((outcome, db.has_ready_turn(bot)?))
        })?;
        db.announce(bot, turn, outcome);
        Ok(next)
    }
}

/// The provider as a bot's settings shape its calls: its output bound,
/// cache lifetime, speed and the tiers its `speeds` say models serve. The
/// bot's defaults borrow it unchanged.
pub fn shaped<'p>(
    provider: &'p Provider,
    settings: &Settings,
) -> Result<std::borrow::Cow<'p, Provider>> {
    provider.shaped(
        settings.max_output_tokens,
        settings.cache_hour(),
        settings.cache_half_day(),
        settings.speed(),
        &settings.speeds,
    )
}

/// The provider as the bot's settings shape a call on another model than
/// its own, a summarizer or a fallback: at standard speed, which every
/// model takes.
fn shaped_other<'p>(
    provider: &'p Provider,
    settings: &Settings,
) -> Result<std::borrow::Cow<'p, Provider>> {
    provider.shaped(
        settings.max_output_tokens,
        settings.cache_hour(),
        settings.cache_half_day(),
        None,
        &agent_runtime::provider::Speeds::default(),
    )
}

/// Of `asked`, the tools an agent `me` makes is given: those `me` has, and
/// of them, those it may call.
fn kept_tools(asked: &Value, me: &Value) -> Vec<Value> {
    let own = me["tools"].as_array();
    let allowed = me["allowed"].as_array();
    (asked.as_array().into_iter().flatten())
        .filter(|tool| own.is_some_and(|own| own.contains(tool)))
        .filter(|tool| allowed.is_none_or(|allowed| allowed.contains(tool)))
        .cloned()
        .collect()
}

impl Turn {
    pub async fn execute(&self, mut cancelled: watch::Receiver<Option<&'static str>>) -> Exit {
        // Only an explicit interrupt or shutdown cancels, naming its error. A
        // dropped sender (the service replacing this task's slot) must not
        // end the turn.
        let interrupt = async {
            // Release the channel's read guard before any await.
            let code = cancelled
                .wait_for(Option::is_some)
                .await
                .map(|code| code.unwrap_or(INTERRUPTED));
            match code {
                Ok(code) => code,
                Err(_) => std::future::pending().await,
            }
        };
        let mut accounting = Accounting::default();
        let mut landed = None;
        // Cancelling mid-job loses nothing: a job the worker has taken runs
        // to its commit, and the worker publishes whatever committed.
        // The pull cord parks the turn rather than ending it, and so does
        // the daemon stopping: the next start continues it.
        let mut stopped = None;
        let mut result = tokio::select! {
            biased;
            code = interrupt => {
                stopped = match code {
                    PAUSED => Some(Halt::Pause),
                    SHUTDOWN => Some(Halt::Shutdown),
                    _ => None,
                };
                fail(code)
            }
            result = self.rounds(&mut accounting, &mut landed) => result,
        };
        // A call still in flight was cancelled with the rounds: the error
        // says how far it was.
        if let Some(wrote) = self.trace.progress.end() {
            result = result.map_err(|error| noting(error, wrote));
        }
        // Drained at a boundary, or before a model call's retry: parked as
        // a stop parks it, with nothing left uncertain.
        if matches!(&result, Ok(Round::Drained))
            || matches!(&result, Err(error) if error.code == SHUTDOWN)
        {
            (stopped, result) = (Some(Halt::Shutdown), fail(SHUTDOWN));
        }
        // The rounds future is gone, so cancellation cannot discard this flush.
        // A summary that landed beside a call the rounds ended in, and
        // it is installed as a summary before that call would have been; one
        // still running was cancelled with them, as a call is.
        if let Err(error) = self
            .join_summary(None, &mut landed, None, &mut 0, &mut accounting)
            .await
        {
            result = Err(error);
        }
        accounting.retries += self.side.retries.swap(0, Relaxed);
        accounting.paced_ms += self.side.paced_ms.swap(0, Relaxed);
        let summary_retry_ms = accounting.summary_retry();
        let (retries, paced_ms) = accounting.totals();
        let summary_ms = self.side.summary_ms.swap(0, Relaxed);
        let turn = self.turn;
        let flushed = if let Ok(Round::Paced(at)) = &result {
            let (at, attempts, spent) = (*at, accounting.call_attempts, accounting.call_spent_ms);
            let fallback = accounting.call_fallback.take();
            let standard = std::mem::take(&mut accounting.call_standard);
            let compaction = accounting.compaction;
            let copied = accounting.copied.take().filter(|_| compaction);
            let route = accounting.route.get().cloned();
            let blocked = accounting.blocked.take();
            let retrying = accounting.backing_off.take();
            let held_since = accounting.held_since;
            let (refilled, unproven) = (accounting.refilled, accounting.unproven);
            // A refusal whose summary has not yet made room.
            let refused = accounting
                .full
                .as_ref()
                .map(|(error, _)| error.detail.clone().unwrap_or_default());
            // Commit the park and its accounting together, outside cancellation.
            self.store
                .op("suspend_paced", move |db| {
                    db.suspend_paced(
                        turn,
                        at,
                        attempts,
                        spent,
                        retries,
                        paced_ms,
                        summary_ms,
                        compaction,
                        copied,
                        route.as_deref(),
                        summary_retry_ms,
                        fallback,
                        blocked,
                        retrying,
                        held_since,
                        (refilled, refused, unproven),
                        standard,
                    )
                    .map(|_| ())
                })
                .await
        } else if let Some(stop) = stopped {
            let route = accounting.route.get().cloned();
            // A refusal's recovery goes on from where the halt found it.
            let full = (
                accounting.refilled,
                accounting
                    .full
                    .as_ref()
                    .map(|(error, _)| error.detail.clone().unwrap_or_default()),
                accounting.unproven,
            );
            let parked = self
                .store
                .op("suspend_halted", move |db| {
                    db.suspend_halted(
                        turn,
                        stop,
                        (retries, paced_ms, summary_ms),
                        route.as_deref(),
                        full,
                    )
                })
                .await;
            // Parked: nothing more to commit, and the service keeps a
            // wake-up that holds until `resume`, or the next start finds it.
            // A park of the turn's own that committed as the pull cancelled
            // it keeps its wake-ups, registered here as the rounds would
            // have. A park that could not be written ends the turn as the
            // pull or the stop used to.
            match parked {
                Ok(Halted::Parked(_)) => result = Ok(Round::Paced(0)),
                Ok(Halted::Already(waiting, lapse) | Halted::Kept(waiting, lapse)) => {
                    result = Ok(self.rejoin(*waiting, lapse).await);
                }
                Err(_) => {}
            }
            Ok(())
        } else if retries > 0 || paced_ms > 0 || summary_ms > 0 {
            self.store
                .op("note_pacing", move |db| {
                    db.note_pacing(turn, retries, paced_ms, summary_ms)
                })
                .await
        } else {
            Ok(())
        };
        if let Err(error) = flushed {
            result = Err(error);
        }
        // An interrupt may arrive while the non-cancellable flush is pending.
        // Honor it before retiring a parked task whose receiver is still live.
        // A pull or a stop leaves a park as it is: the pause holds its
        // wake-up, and the next start finds it.
        if result.is_ok()
            && let Some(code) = *cancelled.borrow()
            && code != PAUSED
            && code != SHUTDOWN
        {
            result = fail(code);
        }
        let error = match result {
            Ok(Round::Parked) => return Exit::Parked,
            Ok(Round::Paced(resume_at_ms)) => return Exit::Paced(resume_at_ms),
            // The park is committed; the service only keeps its wake-up.
            Ok(Round::Lapses(at)) => return Exit::Paced(at),
            Ok(Round::Finished) => None,
            // Drained became a stop's park above; this is never reached.
            Ok(Round::Drained) => Some(Error::new(SHUTDOWN)),
            Err(error) => {
                self.handles.forget(Waiter::Turn(self.turn));
                Some(error)
            }
        };
        // The task wrapper commits completion before releasing the active slot.
        // Until then, the store keeps the bot durably busy.
        Exit::Finished(error)
    }

    /// Register the wake-ups of a park that committed as its task was
    /// cancelled, as a restart registers a parked turn's: a pool's time, a
    /// verdict or answer looked at again, or a wait's handles and its round's
    /// next lapse.
    async fn rejoin(&self, waiting: Waiting, lapse: Option<u64>) -> Round {
        if waiting.paced_since_ms.is_some() {
            return Round::Lapses(waiting.deadline_ms.unwrap_or(0));
        }
        if waiting.approval || waiting.load || waiting.answer.is_some() {
            self.handles.wake(self.bot.clone(), self.turn);
            return match waiting.deadline_ms.filter(|&at| at > now_ms()) {
                Some(at) => Round::Lapses(at),
                None => Round::Parked,
            };
        }
        self.handles
            .attach(
                &self.store,
                Waiter::Turn(self.turn),
                &waiting.handles,
                waiting.deadline_ms,
                waiting.any,
                Completion::Resume {
                    bot: self.bot.clone(),
                    turn: self.turn,
                },
            )
            .await;
        lapse.map_or(Round::Parked, Round::Lapses)
    }

    /// Prepare metadata and the encoded prefix once per model round. Retries
    /// stream the same immutable nodes without rebuilding the context view.
    async fn context(&self, bytes: usize, count: usize, prefix_budget: usize) -> Result<Context> {
        self.context_under(bytes, count, prefix_budget, None).await
    }

    /// `context`, under an earlier elision floor when one is given.
    async fn context_under(
        &self,
        bytes: usize,
        count: usize,
        prefix_budget: usize,
        floor: Option<i64>,
    ) -> Result<Context> {
        let bot = self.bot.clone();
        let Some((window, next_start)) = self
            .store
            .read("window", move |db| {
                db.window_read(&bot, bytes as i64, count as i64, floor)
            })
            .await?
        else {
            return Ok(Context::empty());
        };
        if let Some(next_start) = next_start {
            let bot = self.bot.clone();
            self.store
                .op("set_context_start", move |db| {
                    db.set_context_start(&bot, next_start)
                })
                .await?;
        }
        let prefix = self.prefix(&window, prefix_budget).await?;
        Ok(Context {
            marks: self.marks_room(&window),
            window: Some(window),
            prefix,
            thinking: Strip::default(),
        })
    }

    /// The bytes and items of each of the window's marks on the turn's
    /// model, by index, an effort mark at the longest one's size.
    fn mark_sizes(&self, window: &agent_runtime::store::Window) -> Vec<(usize, usize, usize)> {
        let Some(marking) = self.marking.get() else {
            return Vec::new();
        };
        let most: &MarkFn<'_> = &|_| Ok(Bytes::from(vec![b' '; Provider::EFFORT_MARK_MOST]));
        (window_marks(
            window,
            marking.own.as_deref(),
            marking.levels,
            marking.efforts.then_some(most),
            marking.persistent,
        ))
        .and_then(|marks| with_permissions(window, marks))
        .map(|marks| {
            marks
                .into_iter()
                .map(|(at, mark, count)| (at, mark.len(), count))
                .collect()
        })
        .unwrap_or_default()
    }

    /// Room for the window's marks on the turn's model, and for what a
    /// persistent turn's call sends after the window; none on a model that
    /// takes neither.
    fn marks_room(&self, window: &agent_runtime::store::Window) -> ContextUsage {
        let sizes = self.mark_sizes(window);
        let mut room = ContextUsage {
            bytes: sizes.iter().map(|(_, bytes, _)| bytes).sum(),
            items: sizes.iter().map(|(.., count)| count).sum(),
        };
        if let Some(marking) = self.marking.get()
            && marking.persistent
            && persistent_turn(window, marking.own.as_deref(), marking.levels).is_some()
        {
            room.bytes += persistent::TAIL_MOST;
            room.items += 2;
        }
        room
    }

    async fn prefix(
        &self,
        window: &agent_runtime::store::Window,
        budget: usize,
    ) -> Result<ContextPrefix> {
        let listed = if window.omitted_items > 0 && self.settings().note_turns() > 0 {
            let (start, limit) = (window.ids[0], self.settings().note_turns());
            self.store
                .read("omitted_turns", move |db| db.omitted_turns(start, limit))
                .await?
        } else {
            Vec::new()
        };
        window.prefix(&listed, budget, self.settings().cache_hour())
    }

    /// The bot's settings, with one cache lifetime for every request that
    /// carries its pinned summary: the turn's model's, the
    /// summarizer's, which copies the turn's calls, and the fallback's,
    /// which answers them.
    fn with_one_lifetime(&self, record: &agent_runtime::store::Bot, model: &str) -> Settings {
        let summarizer = summarizer(record);
        one_lifetime(
            &self.providers,
            record.family().ok(),
            &record.settings,
            [
                Some(model),
                Some(summarizer.as_str()),
                record.fallback.as_deref(),
            ]
            .into_iter()
            .flatten(),
        )
    }

    /// The bot's settings. Every use is inside `rounds`, which reads them
    /// with the bot's record before anything else.
    fn settings(&self) -> &Settings {
        self.settings
            .get()
            .expect("rounds read the bot's settings first")
    }
    fn rules(&self) -> Arc<agent_runtime::rules::Rules> {
        let rules = self.rules.lock().unwrap_or_else(|e| e.into_inner());
        rules.clone().expect("rounds read the rules first")
    }
    /// Take the rules a `configure` gave since the last round, if any.
    fn take_given_rules(&self) {
        let given = self
            .given_rules
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(given) = given {
            *self.rules.lock().unwrap_or_else(|e| e.into_inner()) = Some(given);
        }
    }
    /// The rulings of the calls being run ([`Turn::ruled`]).
    fn ruled(&self) -> Arc<agent_runtime::rules::Rules> {
        let ruled = self.ruled.lock().unwrap_or_else(|e| e.into_inner()).clone();
        ruled.unwrap_or_else(|| self.rules())
    }
    fn set_ruled(&self, ruled: Option<Arc<agent_runtime::rules::Rules>>) {
        *self.ruled.lock().unwrap_or_else(|e| e.into_inner()) = ruled;
    }
    /// The input limit: the configured envelope, or less once the model's
    /// usable window comes first: `usable_window_percent` of it (95 unless
    /// set, Codex's `effective_context_window_percent`), the rest headroom,
    /// put in view bytes from the bot's last call ([`Turn::estimate`]):
    /// the bytes it sent against the tokens the provider counted, less the
    /// instructions and tools sent beside the view. Before a first call
    /// there is no estimate and bytes alone apply. Completion headroom is a
    /// soft compaction trigger, not a tax on every request's usable
    /// history.
    fn input_limit(&self) -> ContextUsage {
        self.limit_beside(self.window.get().copied(), |instructions, tools| {
            instructions + tools
        })
    }

    /// The input limit of a summary's request of its own to `summarizer`
    /// (provider/model), which sends the summarizer's `instructions` and,
    /// in `family`, its own tools rather than the bot's: its spans fit what
    /// that request leaves of the summarizer's window. A copy of the bot's
    /// call sends the bot's, as the view does.
    fn summary_limit(
        &self,
        family: agent_runtime::codec::Family,
        instructions: &str,
        summarizer: &str,
    ) -> Result<ContextUsage> {
        let own = match family {
            agent_runtime::codec::Family::Anthropic => None,
            agent_runtime::codec::Family::Responses => Some(self.no_tools(family)?),
        };
        let window = self.summarizer_window(summarizer)?;
        Ok(self.limit_beside(window, |_, tools| instructions.len() + own.unwrap_or(tools)))
    }

    /// The context window of `summarizer` (provider/model), or the bot's
    /// model's while its provider is not bound: such a summarizer is
    /// refused when the summary is asked for.
    fn summarizer_window(&self, summarizer: &str) -> Result<Option<u64>> {
        let (name, model) = split_model(summarizer)?;
        Ok(match self.providers.get(name) {
            Some(provider) => Some(agent_runtime::provider::context_window(
                provider,
                &self.settings().context_windows,
                model,
            )),
            None => self.window.get().copied(),
        })
    }

    /// The configured envelope, or less once `window`'s usable share comes
    /// first, beside what `overhead` makes of the estimate's instructions
    /// and tools.
    fn limit_beside(
        &self,
        window: Option<u64>,
        overhead: impl FnOnce(usize, usize) -> usize,
    ) -> ContextUsage {
        let bytes = self.settings().context_bytes();
        ContextUsage {
            bytes: self
                .window_bytes(window, overhead)
                .map_or(bytes, |window| window.min(bytes)),
            items: self.settings().context_items(),
        }
    }

    /// The bytes that, beside what `overhead` makes of the instructions
    /// and tools, send `window`'s usable share, by the turn's estimate of
    /// bytes a token. `None` without both.
    fn window_bytes(
        &self,
        window: Option<u64>,
        overhead: impl FnOnce(usize, usize) -> usize,
    ) -> Option<usize> {
        let window = u128::from(window?);
        let estimate = *self.estimate.lock().unwrap_or_else(|e| e.into_inner());
        let (bytes, counted, instructions, tools) = estimate?;
        let percent = u128::from(self.settings().usable_window_percent());
        let usable = window * percent / 100 * u128::from(bytes) / u128::from(counted);
        Some(
            (usable.min(usize::MAX as u128) as usize).saturating_sub(overhead(instructions, tools)),
        )
    }

    /// Take the bot's estimate as it is now, with the `tools` its next
    /// call sends beside the view and its instructions.
    fn estimate_from(&self, record: &agent_runtime::store::Bot, tools: usize) {
        let estimate = record
            .sent
            .filter(|(_, counted)| *counted > 0)
            .map(|(bytes, counted)| (bytes, counted, record.instructions.len(), tools));
        *self.estimate.lock().unwrap_or_else(|e| e.into_inner()) = estimate;
    }

    /// A view that cannot be sent after every step to make it room: when
    /// it would fit the configured envelope, so the model's usable window
    /// is what it is past, it ends the turn as a provider's refusal of a
    /// full window does (`provider_context_full`), with no call made;
    /// otherwise as it failed, on the configured limit it is past.
    async fn unsent(&self, error: Error) -> Result<Error> {
        let configured = ContextUsage {
            bytes: self.settings().context_bytes(),
            items: self.settings().context_items(),
        };
        if self.input_limit().bytes >= configured.bytes {
            return Ok(error);
        }
        let fits = match self
            .context(configured.bytes, configured.items, configured.bytes * 2 / 3)
            .await
        {
            Ok(context) => self.fit_context(context, configured).await,
            Err(error) => Err(error),
        };
        match fits {
            Ok(_) => Ok(Error::with(
                agent_runtime::provider::CONTEXT_FULL,
                "the view is past the model's usable window and no summary made it room",
            )),
            Err(past) if past.code == "context_limit" => Ok(error),
            Err(other) => Err(other),
        }
    }

    /// The view at the configured budget, fitted to the input limit.
    async fn fitted_context(&self) -> Result<Context> {
        let context = self
            .context(
                self.settings().context_bytes(),
                self.settings().context_items(),
                self.settings().context_bytes() * 2 / 3,
            )
            .await?;
        self.fit_context(context, self.input_limit()).await
    }

    async fn fit_context(&self, mut context: Context, limit: ContextUsage) -> Result<Context> {
        let mut raw = ContextUsage {
            bytes: self.settings().context_bytes(),
            items: self.settings().context_items(),
        };
        let mut prefix_budget = limit.bytes * 2 / 3;
        while !context.usage().fits(limit) {
            // The window's effort marks shrink with it: room for the ones
            // it has now is room enough for the ones a smaller one has.
            let marks = context.marks;
            let next = ContextUsage {
                bytes: raw.bytes.min(
                    limit
                        .bytes
                        .saturating_sub(context.prefix.bytes.len() + marks.bytes + marks.items),
                ),
                items: raw.items.min(
                    limit
                        .items
                        .saturating_sub(context.prefix.items + marks.items),
                ),
            };
            if next.bytes == 0 || next.items == 0 {
                return agent_runtime::fail_with(
                    "context_limit",
                    "pinned context and the current turn exceed the input budget",
                );
            }
            match self.context(next.bytes, next.items, prefix_budget).await {
                Ok(resized) => {
                    raw = next;
                    context = resized;
                }
                Err(error) if error.code == "context_limit" && self.settings().note_turns() > 0 => {
                    // Normal trimming needs no extra lookup. Only a current
                    // turn that cannot fit beside the previews needs its
                    // indexed minimum and a smaller optional listing.
                    let (bot, turn) = (self.bot.clone(), self.turn);
                    let (_, bytes, items) = self
                        .store
                        .read("turn_usage", move |db| db.turn_usage(&bot, turn))
                        .await?;
                    let smaller = prefix_budget
                        .min(limit.bytes.saturating_sub(bytes + items.saturating_sub(1)));
                    if smaller == prefix_budget {
                        return Err(error);
                    }
                    prefix_budget = smaller;
                    if let Some(window) = &context.window {
                        context.prefix = self.prefix(window, prefix_budget).await?;
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Ok(context)
    }

    /// The window's items, those `strip` names without thinking: what
    /// each loses is `reasoning` when given, as [`Self::reasoning`] reads
    /// it, or else the window's own count.
    fn items(
        &self,
        context: &Context,
        strip: Strip,
        reasoning: Option<&[u32]>,
        marks: &[(i64, Bytes)],
        anchor: Option<&(i64, Bytes)>,
        tail: &Bytes,
    ) -> Items {
        match &context.window {
            Some(w) => self.window_items(
                context.prefix.bytes.clone(),
                Span {
                    ids: &w.ids,
                    sizes: &w.sizes,
                    thinking: reasoning.unwrap_or(&w.thinking),
                    pictured: &w.pictured,
                    elided: w.elided,
                    reasoning: reasoning.is_some(),
                    marks,
                    anchor,
                },
                strip,
                tail.clone(),
            ),
            None => self.window_items(
                context.prefix.bytes.clone(),
                Span::EMPTY,
                Strip::default(),
                tail.clone(),
            ),
        }
    }

    /// What each of a Responses window's items loses when `strip` leaves
    /// its reasoning out: a reasoning item goes whole, and which items are
    /// reasoning is read from the store, since the window counts only
    /// Anthropic thinking. Read only for a bot whose reasoning a provider
    /// refused; `None` otherwise.
    async fn reasoning(&self, window: Option<&Window>, strip: Strip) -> Result<Option<Vec<u32>>> {
        let Some(window) = window.filter(|w| {
            w.family == agent_runtime::codec::Family::Responses && strip != Strip::default()
        }) else {
            return Ok(None);
        };
        let ids = window.ids.clone();
        let sizes = self
            .store
            .read("reasoning_of", move |db| db.reasoning_of(&ids, strip))
            .await?;
        Ok(Some(sizes))
    }

    /// Anthropic thinking replay. Each thinking block is bound to the exact
    /// context before it and to the model and endpoint that wrote it. Once
    /// the context in front of the window changes (the window slides, a
    /// compaction or note lands, or a fork starts from other instructions),
    /// or the request goes to another model or endpoint (a turn's own model,
    /// a fork on another model, a provider name bound elsewhere), every
    /// block written under the old one is sent without thinking. When the elision floor moves, only the blocks after
    /// the first newly stubbed result are: those before it still follow what
    /// they were written after, and the provider's cache still holds them.
    /// Blocks written after a change keep theirs. Other families send items
    /// unchanged.
    async fn bind_thinking(
        &self,
        record: &mut agent_runtime::store::Bot,
        context: &mut Context,
        tools: &serde_json::value::RawValue,
        (provider, model): (&Provider, &str),
    ) -> Result<()> {
        if let Some(window) = &context.window {
            context.thinking = self
                .bound(
                    record,
                    &context.prefix.bytes,
                    tools,
                    window,
                    (provider, model),
                )
                .await?;
        }
        Ok(())
    }

    /// The strip for `window` sent behind `prefix` and `tools` to `model`
    /// on `provider`, recorded on the bot as what its next request sends.
    async fn bound(
        &self,
        record: &mut agent_runtime::store::Bot,
        prefix: &[u8],
        tools: &serde_json::value::RawValue,
        window: &Window,
        (provider, model): (&Provider, &str),
    ) -> Result<Strip> {
        if window.ids.is_empty() {
            return Ok(Strip::default());
        }
        if window.family == agent_runtime::codec::Family::Responses {
            // Reasoning goes as it was given until the provider refuses it
            // ([`withhold_thinking`]); what it refused stays out. Its state
            // is bound to no context, so nothing is hashed or written here
            // per call.
            return Ok(record.thinking);
        }
        let prefix = fingerprint(
            prefix,
            tools.get().as_bytes(),
            window.ids[0],
            provider.url().as_str(),
            model,
        );
        let (next, elided) = (window.ids[window.ids.len() - 1] + 1, window.elided);
        let mut strip = record.thinking;
        if record.thinking_prefix != Some(prefix) || elided < record.thinking_elided {
            strip = Strip::from(next);
        } else if elided > record.thinking_elided {
            // Ids grow along a lineage, so the window's are ascending.
            let start = window
                .ids
                .partition_point(|id| *id <= record.thinking_elided);
            let end = window.ids.partition_point(|id| *id <= elided);
            let moved = window.ids[start..end].to_vec();
            let first = self
                .store
                .read("first_stub", move |db| db.first_stub(&moved))
                .await?;
            if let Some(first) = first {
                strip = strip.and(first, next);
            }
        }
        if (
            record.thinking_prefix,
            record.thinking,
            record.thinking_elided,
        ) != (Some(prefix), strip, elided)
        {
            let bot = self.bot.clone();
            self.store
                .op("set_thinking", move |db| {
                    db.set_thinking(&bot, prefix, strip, elided)
                })
                .await?;
            record.thinking_prefix = Some(prefix);
            record.thinking = strip;
            record.thinking_elided = elided;
        }
        Ok(strip)
    }

    /// The context prefix, then the items of `ids` read from the store in
    /// batches as the request streams; those `strip` names without thinking.
    /// Window items between `prefix` and `tail`, items sent after them.
    fn window_items(&self, prefix: Bytes, span: Span<'_>, strip: Strip, tail: Bytes) -> Items {
        let tail = match tail.is_empty() || (prefix.is_empty() && span.ids.is_empty()) {
            true => tail,
            false => [&b","[..], &tail].concat().into(),
        };
        self.framed_items(prefix, span, strip, tail)
    }

    /// A copy of the bot's call with the compaction request after it;
    /// `reasoning` as for [`Self::items`].
    fn copied_items(
        &self,
        copy: Copied<'_>,
        reasoning: Option<&[u32]>,
        marks: &[(i64, Bytes)],
    ) -> Items {
        let (window, len) = (copy.window, copy.len);
        let span = Span {
            ids: &window.ids[..len],
            sizes: &window.sizes[..len],
            thinking: &reasoning.unwrap_or(&window.thinking)[..len],
            pictured: &window.pictured[..len],
            elided: window.elided,
            reasoning: reasoning.is_some(),
            marks,
            anchor: None,
        };
        self.framed_items(
            copy.prefix.clone(),
            span,
            copy.thinking,
            copy.request.clone(),
        )
    }

    /// Window items between `prefix` and `tail`, a trailing item with its
    /// leading comma, or nothing.
    fn framed_items(&self, prefix: Bytes, span: Span<'_>, strip: Strip, tail: Bytes) -> Items {
        let Span {
            ids,
            sizes,
            thinking,
            pictured,
            elided,
            reasoning,
            marks,
            anchor,
        } = span;
        let stripped: usize = ids
            .iter()
            .zip(thinking)
            .filter(|(id, _)| strip.strips(**id))
            .map(|(_, &bytes)| bytes as usize)
            .sum();
        // Each sent mark is one more item, with its comma.
        let marks: Arc<[(i64, Bytes)]> = marks
            .iter()
            .filter(|(id, _)| ids.contains(id))
            .cloned()
            .collect();
        let marked: usize = marks.iter().map(|(_, mark)| mark.len() + 1).sum();
        // The anchor's mark goes into its item, which counts it.
        let anchor = anchor
            .filter(|(id, _)| ids.binary_search(id).is_ok())
            .cloned();
        let marked = marked + anchor.as_ref().map_or(0, |(_, mark)| mark.len());
        let weight = (prefix.len()
            + sizes.iter().map(|&size| size as usize).sum::<usize>()
            + ids.len().saturating_sub(1)
            + marked
            + tail.len())
        .saturating_sub(stripped);
        let pictures: i64 = pictured.iter().map(|&bytes| i64::from(bytes)).sum();
        let (store, chunks): (_, Arc<[_]>) =
            (self.store.clone(), batches(ids, sizes, pictured).into());
        Items::weighing((weight as i64 + pictures) as usize, weight, move || {
            let items = stream::iter([Ok(prefix.clone())]).chain(item_chunks(
                store.clone(),
                chunks.clone(),
                strip,
                reasoning,
                elided,
                marks.clone(),
                Arc::from([]),
                anchor.clone(),
            ));
            if tail.is_empty() {
                items.boxed()
            } else {
                items.chain(stream::iter([Ok(tail.clone())])).boxed()
            }
        })
    }

    /// The bytes `compact_at` and `compact_keep` are shares of: the
    /// configured budget, or less once the bot's token threshold comes
    /// first. The view's tokens are estimated from the bot's last call, the
    /// bytes it sent against the input tokens the provider counted, so the
    /// threshold falls where `compact_at` of this budget is the view that
    /// sends `compact_tokens`, `overhead` (instructions and tools) included.
    /// Before a first call there is no estimate and only bytes apply.
    fn soft_bytes(&self, record: &agent_runtime::store::Bot, overhead: usize) -> usize {
        let budget = self.settings().context_bytes();
        let window = self.window.get().copied().unwrap_or(200_000);
        let (Some(tokens), Some((bytes, counted))) =
            (self.settings().compact_tokens(window), record.sent)
        else {
            return budget;
        };
        let at = (u128::from(tokens) * u128::from(bytes) / u128::from(counted)).min(budget as u128)
            as usize;
        // Instructions and tools alone past the threshold: no summary
        // brings the view under it.
        match at.checked_sub(overhead) {
            Some(view) if view > 0 => (view * 100 / self.settings().compact_at()).min(budget),
            _ => budget,
        }
    }

    /// The soft limit in view bytes: the view that, with `overhead`
    /// (instructions and tools), sends the bot's `post_turn_compact_tokens`,
    /// estimated from its last call as `soft_bytes` estimates the hard
    /// one. Checked only as a turn ends on its reply. `None` before a
    /// first call, for a bot on bytes alone or with the soft limit off.
    fn post_turn_bytes(
        &self,
        record: &agent_runtime::store::Bot,
        overhead: usize,
    ) -> Option<usize> {
        let window = self.window.get().copied().unwrap_or(200_000);
        let tokens = self.settings().post_turn_compact_tokens(window)?;
        let (bytes, counted) = record.sent.filter(|(_, counted)| *counted > 0)?;
        let at = (u128::from(tokens) * u128::from(bytes) / u128::from(counted))
            .min(self.settings().context_bytes() as u128) as usize;
        at.checked_sub(overhead).filter(|view| *view > 0)
    }

    /// What started a compaction, for its `compacted` event: the `reason`
    /// (`bytes` or `items` past the threshold, `requested` by a client, or
    /// `overflow`, a view that could not be sent), the model's context
    /// window and the token threshold it gives, the last call's bytes and
    /// the tokens the provider counted for them, the view's threshold in
    /// bytes (`at_bytes`), the instructions and tools sent beside it
    /// (`overhead_bytes`), the room kept for the reply (`reserve_bytes`)
    /// and the newest bytes the summary leaves whole (`keep_bytes`). The
    /// store adds `room_bytes`, what is left under `at_bytes` after it.
    fn trigger(
        &self,
        record: &agent_runtime::store::Bot,
        reason: &str,
        at: Option<usize>,
        overhead: usize,
        reserve: usize,
        keep: i64,
    ) -> Value {
        let window = self.window.get().copied();
        json!({"reason": reason, "window": window,
            "compact_tokens": window.and_then(|window| self.settings().compact_tokens(window)),
            "sent": record.sent.map(|(bytes, tokens)| json!({"bytes": bytes, "tokens": tokens})),
            "at_bytes": at, "overhead_bytes": overhead, "reserve_bytes": reserve, "keep_bytes": keep})
    }

    /// Whether the window has reached the compaction threshold, the point
    /// where answered tool results start going as stubs.
    fn elision_due(&self, context: &Context, output_bytes: Option<usize>, budget: usize) -> bool {
        let limit = self.input_limit();
        let reserve = output_bytes.unwrap_or(0).min(limit.bytes / 4);
        context.usage().bytes
            >= (budget / 100 * self.settings().compact_at()).min(limit.bytes - reserve)
    }

    /// Elision at a round boundary: tool results the model has answered,
    /// older than the newest `compact_keep` percent of the `budget`, go to it
    /// as stubs from this request on. No model call; each result stays whole
    /// in the store and the read tool returns it. A move must save a
    /// sixteenth of the budget, so a context of mostly other text does not
    /// rewrite its cached prefix each round for a little room. When the
    /// window cannot fit without it (`forced`), every answered result goes,
    /// whatever the keep target, and any saving counts. Returns whether the
    /// floor moved.
    async fn elide(&self, prefix: usize, forced: bool, budget: usize) -> Result<bool> {
        let limit = self.input_limit();
        let (keep, min_saving) = if forced {
            (0, 1)
        } else {
            let keep = (budget / 100 * self.settings().compact_keep())
                .min(
                    limit.bytes.saturating_sub(prefix) * self.settings().compact_keep()
                        / self.settings().compact_at(),
                )
                .max(1);
            (keep as i64, (budget / 16) as i64)
        };
        let bot = self.bot.clone();
        self.elide_as(move |db| db.elision_plan(&bot, keep, min_saving))
            .await
    }

    /// Elision for the pictures a request may take: past `MOST_PICTURES`
    /// or `MOST_PICTURE_BYTES`, the oldest go as their stubs until half of
    /// either remains, so the floor moves seldom. Like any elision, only
    /// what the model has answered goes. Returns whether the floor moved.
    async fn elide_pictures(&self) -> Result<bool> {
        let bot = self.bot.clone();
        self.elide_as(move |db| {
            db.picture_elision_plan(&bot, MOST_PICTURES / 2, MOST_PICTURE_BYTES / 2)
        })
        .await
    }

    /// Move the elision floor as `plan` says, if it says to.
    async fn elide_as(
        &self,
        plan: impl FnOnce(&Database) -> Result<Option<ElisionPlan>> + Send + 'static,
    ) -> Result<bool> {
        let Some(plan) = self.store.read("elision_plan", plan).await? else {
            return Ok(false);
        };
        let bot = self.bot.clone();
        match self
            .store
            .op("elide", move |db| db.elide(&bot, &plan))
            .await
        {
            Ok(_) => Ok(true),
            Err(error)
                if matches!(
                    error.code.as_str(),
                    "elision_not_forward" | "elision_version_shared"
                ) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    /// Compaction at a round boundary: once the turns since the last summary
    /// hold `compact_at` percent of the budget (see `soft_bytes`), or a
    /// client `requested` one, summarize everything older than the newest
    /// `compact_keep` percent, or than the newest boundary when requested, with the client's instructions
    /// and summarizer, and record the result as the new context start. The
    /// summary request copies `last`, the view this task's last call sent
    /// on the turn's `model`, when that is estimated cheaper; before this
    /// task's first call, the view itself when it is `inherited` from an
    /// earlier task's, as that call sent it through its newest boundary. A
    /// backlog larger than the budget is summarized oldest first, one bounded
    /// span per round boundary, until it fits. A failed summary
    /// leaves the context view unchanged and is reported live; the turn goes on
    /// with the window as it is. Returns a park time if the summarizer's
    /// call parked the turn.
    ///
    /// While the view and the reply still fit the input limit, with room in
    /// the round limit and the budget for both calls, the summary goes in
    /// `beside`, to run beside this boundary's call, which sends the view
    /// as it is; the round installs it once the call is recorded, before
    /// its tools run. Its plan and the view it copies are read here, as a
    /// summary before the call reads them. The time either way holds the
    /// turn counts toward its `summary_ms`. After the provider refused the
    /// view as past the model's window (`full`), it summarizes before the
    /// call whatever the view measures.
    #[allow(clippy::too_many_arguments)]
    async fn compact_if_due<'a>(
        &'a self,
        record: &mut agent_runtime::store::Bot,
        model_rounds: &mut usize,
        turn: i64,
        accounting: &mut Accounting,
        tools: &Arc<serde_json::value::RawValue>,
        context: &mut Context,
        (last, inherited, model): (Option<&LastCall>, bool, &str),
        output_bytes: Option<usize>,
        beside: Option<&mut Option<Beside<'a>>>,
        (requested, full): (bool, bool),
    ) -> Result<Compaction> {
        let Some(Due {
            keeps: (keep, keep_items),
            at,
            reason,
            reserve,
            fits,
        }) = self.due(
            record,
            tools,
            (context.pressure(), context.prefix_usage()),
            output_bytes,
            (requested, false, full),
        )
        else {
            return Ok(Compaction::Skipped);
        };
        let ahead = Some(context.prefix.bytes.clone());
        let sent = match last {
            Some(last) => Some(Sent {
                view: SentView::Call(last),
                model,
                ahead,
            }),
            None if inherited => Some(Sent {
                view: SentView::Current(&*context),
                model,
                ahead,
            }),
            None => None,
        };
        // One that parked on its pool is not tried again before the pool
        // reopens, while the view and the reply still fit; one that
        // outgrows the limit summarizes first, and so does one a client
        // asked for, which parks on the pool rather than wait unasked.
        if fits && !requested && now_ms() < accounting.summary_retry_at {
            return Ok(Compaction::Skipped);
        }
        // Nor is one the summarizer refused on the summary the bot has now,
        // and the fallback it has now, while the view fits: each would be
        // billed and refused again. A client's request, a view that no
        // longer fits, a new summary, summarizer or fallback tries again;
        // a view that no longer fits does not after a refusal as too long,
        // which would only be the same again.
        if !requested && self.refused_before(record, fits).await? {
            return Ok(Compaction::Skipped);
        }
        let _held = Held::from_now(&self.side.summary_ms);
        // Beside the call, a summary holds a copy's call and a request of
        // its own against the round limit. One a client asked for goes
        // before the call, as asked, and stays asked until it ends.
        let beside = beside
            .filter(|_| !requested && fits && *model_rounds + 2 < self.settings().max_rounds());
        let mut spent = Accounting {
            route: accounting.route.clone(),
            ..Accounting::default()
        };
        let trigger = self.trigger(
            record,
            reason,
            Some(at),
            record.instructions.len() + tools.get().len(),
            reserve,
            keep,
        );
        let planned = self
            .plan(
                record,
                turn,
                &mut spent,
                tools,
                (keep, keep_items),
                (false, requested),
                sent,
            )
            .await?;
        let compaction = match planned {
            None => Compaction::Skipped,
            Some(mut planned) => {
                planned.choice.trigger = trigger;
                // Under a budget it holds the most its calls may spend,
                // read from the larger of the view and the view it copies.
                let copied = planned
                    .copy
                    .as_ref()
                    .map_or(0, |(view, ..)| view.usage().bytes);
                let held = beside.as_ref().and_then(|_| {
                    self.summary_bound(record, context.usage().bytes.max(copied), tools)
                        .filter(|share| record.left().holds(*share))
                });
                match (beside, held) {
                    (Some(slot), Some(share)) => {
                        // It spends only what it holds: its calls and their
                        // retries count from the rounds left after its
                        // share, and the bot's and turn's caps end at its share.
                        let (mut record, tools) = (record.clone(), tools.clone());
                        record.cap_at(share);
                        spent.beside = true;
                        accounting.summary_held = share;
                        *slot = Some(Box::pin(async move {
                            let (before, start) =
                                (record.spent(), self.settings().max_rounds() - 2);
                            let mut rounds = start;
                            let mut spent = Counted {
                                spent,
                                into: &self.side,
                            };
                            let result = self
                                .summarize(
                                    planned,
                                    &mut record,
                                    &mut rounds,
                                    turn,
                                    &mut spent.spent,
                                    &tools,
                                )
                                .await;
                            Landed {
                                result,
                                spent: Spent {
                                    spend: record.spent().minus(before),
                                    rounds: rounds - start,
                                },
                            }
                        }));
                        Compaction::Skipped
                    }
                    // Otherwise, or with no bound known, it goes before the
                    // call, its copy kept for a park record.
                    _ => {
                        accounting.copied = spent.copied.take();
                        self.summarize_now(planned, record, model_rounds, turn, accounting, tools)
                            .await?
                    }
                }
            }
        };
        if let Compaction::Done = compaction {
            *context = self
                .context(
                    self.settings().context_bytes(),
                    self.settings().context_items(),
                    self.settings().context_bytes() * 2 / 3,
                )
                .await?;
        }
        Ok(compaction)
    }

    /// Whether `context` is past the compaction threshold, or a summary
    /// was `requested`: the bytes and items the summary keeps, the
    /// threshold in bytes and why it was passed, the room kept for the
    /// reply, and whether the view and the reply still fit the input limit.
    /// `None` without compaction instructions, or below the threshold.
    /// As a turn ends on its reply (`post_turn`), the threshold is the soft
    /// limit where there is one; elsewhere it is the hard one. The summary
    /// keeps the same share of whichever was used, so one written at the
    /// soft limit leaves the view as far under it as one at the hard limit
    /// leaves it under that. A view the provider refused as past the
    /// model's window (`full`) is past the threshold whatever it measures,
    /// and does not fit.
    fn due(
        &self,
        record: &agent_runtime::store::Bot,
        tools: &serde_json::value::RawValue,
        (pressure, ahead): (ContextUsage, ContextUsage),
        output_bytes: Option<usize>,
        (requested, post_turn, full): (bool, bool, bool),
    ) -> Option<Due> {
        record.compaction_instructions.as_ref()?;
        let limit = self.input_limit();
        let reserve = output_bytes.unwrap_or(0).min(limit.bytes / 4);
        let overhead = record.instructions.len() + tools.get().len();
        let budget = self.soft_bytes(record, overhead);
        let hard = budget / 100 * self.settings().compact_at();
        // The limit this check uses, the soft one as a turn ends.
        let limit_at = match post_turn {
            true => self
                .post_turn_bytes(record, overhead)
                .map_or(hard, |soft| soft.min(hard)),
            false => hard,
        };
        // A refused view filled the model's window: its summary keeps
        // shares of that view, also for a bot whose token threshold is off.
        let window = u128::from(self.window.get().copied().unwrap_or(200_000));
        let limit_at = match (full, record.sent) {
            (true, Some((bytes, counted))) if counted > 0 => limit_at.min(
                ((window * u128::from(bytes) / u128::from(counted)) as usize)
                    .saturating_sub(overhead)
                    .max(1),
            ),
            _ => limit_at,
        };
        let at = limit_at.min(limit.bytes - reserve);
        if !requested
            && !full
            && pressure.bytes < at
            && pressure.items
                < (self.settings().context_items() * self.settings().compact_at() / 100)
                    .min(limit.items)
        {
            return None;
        }
        let keeps = if requested {
            (1, 1)
        } else {
            (
                (limit_at * self.settings().compact_keep() / self.settings().compact_at())
                    .min(
                        limit.bytes.saturating_sub(ahead.bytes) * self.settings().compact_keep()
                            / self.settings().compact_at(),
                    )
                    .max(1) as i64,
                (self.settings().context_items() * self.settings().compact_keep() / 100)
                    .min(
                        limit.items.saturating_sub(ahead.items) * self.settings().compact_keep()
                            / self.settings().compact_at(),
                    )
                    .max(1) as i64,
            )
        };
        let reason = match () {
            _ if requested => "requested",
            _ if full => "context_full",
            _ if pressure.bytes >= at => "bytes",
            _ => "items",
        };
        // A view the bot's last call puts at the model's window or past
        // it cannot go beside its summary: as Codex compacts before such a
        // call, it is summarized first. A refusal records its view as the
        // whole window, so the next view that size is one.
        let past_window =
            record
                .sent
                .filter(|(_, counted)| *counted > 0)
                .is_some_and(|(bytes, counted)| {
                    (pressure.bytes + overhead) as u128 * u128::from(counted)
                        >= window * u128::from(bytes)
                });
        Some(Due {
            keeps,
            at,
            reason,
            reserve,
            fits: !full
                && !past_window
                && pressure.bytes + reserve < limit.bytes
                && pressure.items < limit.items,
        })
    }

    /// As the turn ends on its reply: when the view, with that reply, is
    /// past the compaction threshold, plan to summarize it now, while the
    /// last call's cache is warm, rather than before the bot's next call.
    /// The turn ends as it would; the service starts the summary once the
    /// end is committed (see [`Ahead`]). `sent` is the view the last call
    /// sent, on `model`; the reply added `reply` to it. None while
    /// another such summary runs for the bot, while the summarizer's pool
    /// is closed, or under a budget its calls might pass: the next turn's
    /// first boundary summarizes then, as before.
    #[allow(clippy::too_many_arguments)]
    async fn plan_after(
        &self,
        record: &agent_runtime::store::Bot,
        tools: &Arc<serde_json::value::RawValue>,
        sent: &Context,
        model: &str,
        output_bytes: Option<usize>,
        reply: ContextUsage,
        (retry_at, route): (u64, &std::sync::OnceLock<String>),
    ) -> Result<()> {
        // Its copy's call and its summary's call take two rounds of their
        // own; a bot allowed fewer summarizes at its next boundary.
        if record.compaction_instructions.is_none()
            || self.stopping.load(Relaxed)
            || now_ms() < retry_at
            || self.settings().max_rounds() <= 2
        {
            return Ok(());
        }
        // Below the threshold with the reply added, the view is not read
        // again: the turn ends on one comparison.
        let grown = ContextUsage {
            bytes: sent.pressure().bytes + reply.bytes,
            items: sent.pressure().items + reply.items,
        };
        let ahead = sent.prefix_usage();
        if self
            .due(
                record,
                tools,
                (grown, ahead),
                output_bytes,
                (false, true, false),
            )
            .is_none()
        {
            return Ok(());
        }
        let now = match self
            .context(
                self.settings().context_bytes(),
                self.settings().context_items(),
                self.settings().context_bytes() * 2 / 3,
            )
            .await
        {
            Ok(now) => now,
            // The next turn makes room as one does.
            Err(error) if error.code == "context_limit" => return Ok(()),
            Err(error) => return Err(error),
        };
        let Some(Due {
            keeps,
            at,
            reason,
            reserve,
            ..
        }) = self.due(
            record,
            tools,
            (now.pressure(), now.prefix_usage()),
            output_bytes,
            (false, true, false),
        )
        else {
            return Ok(());
        };
        let Some(last) = LastCall::of(sent, true) else {
            return Ok(());
        };
        if self.refused_before(record, true).await? {
            return Ok(());
        }
        let Some(share) = self
            .summary_bound(record, now.usage().bytes.max(sent.usage().bytes), tools)
            .filter(|share| record.left().holds(*share))
        else {
            return Ok(());
        };
        let handle = {
            let mut aheads = self.aheads.lock().unwrap_or_else(|e| e.into_inner());
            if aheads.contains_key(&self.bot) {
                return Ok(());
            }
            let handle = Ahead::new(share);
            aheads.insert(self.bot.clone(), handle.clone());
            handle
        };
        let trigger = self.trigger(
            record,
            reason,
            Some(at),
            record.instructions.len() + tools.get().len(),
            reserve,
            keeps.0,
        );
        let mut record = record.clone();
        record.cap_at(share);
        *self.after.lock().unwrap_or_else(|e| e.into_inner()) = Some(After {
            record,
            keeps,
            trigger,
            last,
            ahead: now.prefix.bytes.clone(),
            model: model.to_owned(),
            tools: tools.clone(),
            route: route.clone(),
            handle,
        });
        Ok(())
    }

    /// The summary planned as this turn ended, run once the end is
    /// committed: billed to this turn, its calls bounded as one beside a
    /// call is, and kept off the bot's connection, which the bot's next
    /// turn may hold. It lands in its [`Ahead`].
    pub fn tail(self: &Arc<Self>, after: After) -> Tail {
        // Dropped before it lands, even unstarted, it comes to nothing.
        let unlanded = Unlanded(Some((self.clone(), after.handle.clone())));
        let turn = self.clone();
        Box::pin(async move { turn.run_tail(after, unlanded).await })
    }

    async fn run_tail(&self, after: After, unlanded: Unlanded) {
        self.tailing.store(true, Relaxed);
        let After {
            mut record,
            keeps,
            trigger,
            last,
            ahead,
            model,
            tools,
            route,
            handle,
        } = after;
        let (bot, bot_id) = (self.bot.clone(), record.bot_id);
        let base = self
            .store
            .read("inspect", move |db| {
                let owner = db.inspect(&bot)?;
                if owner.bot_id != bot_id || owner.status == "deleting" {
                    return Err(Error::new("compaction_stale"));
                }
                Ok(owner.compaction)
            })
            .await;
        // What the summary is written under: the turn's record, which a
        // change made since does not reach.
        let setup = record.summary_setup();
        // Its copy goes on the turn's route, to the server holding the
        // call's cache.
        let mut accounting = Accounting {
            beside: true,
            route,
            ..Accounting::default()
        };
        let (before, start) = (record.spent(), self.settings().max_rounds() - 2);
        let mut rounds = start;
        let failed = self.failed.load(Relaxed);
        let mut planned = true;
        let (base, result) = match base {
            Err(error) => (None, Err(error)),
            Ok(base) => (
                Some(AfterTurn {
                    bot_id,
                    turn: self.turn,
                    base,
                    setup,
                }),
                {
                    let sent = Sent {
                        view: SentView::Call(&last),
                        model: &model,
                        ahead: Some(ahead),
                    };
                    let work = async {
                        match self
                            .plan(
                                &mut record,
                                self.turn,
                                &mut accounting,
                                &tools,
                                keeps,
                                (false, false),
                                Some(sent),
                            )
                            .await
                        {
                            Ok(Some(mut planned)) => {
                                planned.choice.trigger = trigger;
                                self.summarize(
                                    planned,
                                    &mut record,
                                    &mut rounds,
                                    self.turn,
                                    &mut accounting,
                                    &tools,
                                )
                                .await
                            }
                            Ok(None) => {
                                planned = false;
                                Ok(Summary::Skipped)
                            }
                            Err(error) => Err(error),
                        }
                    };
                    // A pause or the bot's deletion stops its call; the
                    // calls it finished were billed as they finished.
                    tokio::select! {
                        result = work => result,
                        () = handle.halted() => Err(Error::new(PAUSED)),
                    }
                },
            ),
        };
        let result = result.map(|summary| match summary {
            Summary::Written(mut written) => {
                written.request["beside"] = false.into();
                written.request["after_turn"] = true.into();
                Summary::Written(written)
            }
            other => other,
        });
        let landed = Landed {
            result,
            spent: Spent {
                spend: record.spent().minus(before),
                rounds: rounds - start,
            },
        };
        // Its retries and waits on its pool count toward the turn it is
        // billed to, which flushed its own as it ended. They are kept
        // before it lands, so whoever reads its `compacted` event reads
        // the turn with them in.
        let (retries, paced_ms) = accounting.totals();
        if retries > 0 || paced_ms > 0 {
            let turn = self.turn;
            let _ = self
                .store
                .op("note_pacing", move |db| {
                    db.note_pacing(turn, retries, paced_ms, 0)
                })
                .await;
        }
        // Every summary started after a turn ends in an event of that
        // turn, which its `turn_finished` said would follow: one written
        // is installed or refused as it goes in; one that failed was kept
        // as failed; the rest say why they came to nothing.
        if self.failed.load(Relaxed) == failed {
            let skipped = match &landed.result {
                Ok(Summary::Written(_)) => None,
                Ok(Summary::Skipped) if !planned => Some(json!({"reason": "nothing_to_summarize"})),
                Ok(Summary::Skipped) => Some(json!({"reason": "shutdown"})),
                Ok(Summary::Parked(until)) => Some(json!({"reason": "parked", "until": until})),
                Err(error) if error.code == PAUSED => Some(json!({"reason": "paused"})),
                // The next prompt won the race with the last planning
                // read. No provider call or install started. The next
                // boundary can plan on its own head when it needs to.
                Err(error) if error.code == "compaction_history_advanced" => {
                    Some(json!({"reason": "history_advanced"}))
                }
                Err(error) => {
                    let _ = self.compaction_failed(self.turn, error).await;
                    None
                }
            };
            if let Some(data) = skipped {
                let (bot, turn) = (self.bot.clone(), self.turn);
                let _ = self
                    .store
                    .op("compaction_skipped", move |db| {
                        db.compaction_skipped(&bot, turn, data)
                    })
                    .await;
            }
        }
        self.land(&handle, landed, base, unlanded).await;
    }

    /// A summary started after this turn lands: held for the bot's turn
    /// task running now, or installed at once with none running. Its own
    /// failure was reported live as it failed; an install that fails is
    /// too, and leaves the view as it was.
    /// `unlanded` stays armed until the result is handed on, so a tail
    /// stopped while it waits here still comes to nothing.
    async fn land(
        &self,
        ahead: &Arc<Ahead>,
        landed: Landed,
        ended: Option<AfterTurn>,
        mut unlanded: Unlanded,
    ) {
        let mut state = ahead.state.lock().await;
        if state.tasks > 0 {
            ahead
                .landed
                .store(true, std::sync::atomic::Ordering::Release);
            state.result = Some((landed, ended));
            unlanded.0 = None;
            drop(state);
            ahead.told.notify_waiters();
            return;
        }
        // Installed while no task of the bot can start reading its view, so
        // the next one reads the committed view even on a reader connection.
        let queued = match (landed.result, ended) {
            (Ok(Summary::Written(written)), Some(ended)) => match self.store.slot().await {
                Ok(slot) => Some(self.queue_install(slot, *written, Some(ended))),
                Err(_) => None,
            },
            _ => None,
        };
        if let Some(queued) = queued {
            let _ = queued.await;
        }
        ahead
            .landed
            .store(true, std::sync::atomic::Ordering::Release);
        self.forget(ahead);
        unlanded.0 = None;
        drop(state);
        ahead.told.notify_waiters();
    }

    /// Count this task among the bot's running ones for the summary its
    /// last turn started, so one landing while it runs waits for it.
    pub async fn enter_ahead(&self) {
        if let Some(ahead) = &self.ahead {
            ahead.state.lock().await.tasks += 1;
        }
    }

    /// As this task ends: a summary that landed while it ran and was not
    /// installed yet is installed now, while the turn still holds the bot.
    pub async fn leave_ahead(&self) {
        let Some(ahead) = &self.ahead else {
            return;
        };
        let mut state = ahead.state.lock().await;
        state.tasks -= 1;
        if state.tasks > 0 {
            return;
        }
        let Some((landed, ended)) = state.result.take() else {
            return;
        };
        let queued = match (landed.result, ended) {
            (Ok(Summary::Written(written)), Some(ended)) => match self.store.slot().await {
                Ok(slot) => Some(self.queue_install(slot, *written, Some(ended))),
                Err(_) => None,
            },
            _ => None,
        };
        if let Some(queued) = queued {
            let _ = queued.await;
        }
        self.forget(ahead);
        drop(state);
    }

    /// At a boundary: the summary the bot's last turn started, installed
    /// once it has landed, and waited for first when `wait`. Whether one
    /// was installed.
    async fn settle_ahead(
        &self,
        record: &mut agent_runtime::store::Bot,
        wait: bool,
    ) -> Result<bool> {
        let Some(ahead) = &self.ahead else {
            return Ok(false);
        };
        if wait && ahead.pending() {
            let _held = Held::from_now(&self.side.summary_ms);
            ahead.wait().await;
        }
        if ahead.state.lock().await.result.is_none() {
            return Ok(false);
        }
        // Taken once its install can be queued at once, so a turn
        // cancelled meanwhile leaves it for the task's end.
        let slot = self.store.slot().await?;
        let queued = {
            let mut state = ahead.state.lock().await;
            let Some((landed, ended)) = state.result.take() else {
                return Ok(false);
            };
            self.forget(ahead);
            match (landed.result, ended) {
                (Ok(Summary::Written(written)), Some(ended)) => {
                    Some(self.queue_install(slot, *written, Some(ended)))
                }
                _ => None,
            }
        };
        // Installed first: the install job is what bills a summary that
        // was written, so its spend is in the store once it is answered.
        let installed = match queued {
            Some(queued) => matches!(queued.await?, Compaction::Done),
            None => false,
        };
        // What it spent is on the bot as the store keeps it, and on this
        // turn's record unless the record was read before it was spent:
        // that part counts now, toward the bot's caps and not this turn's.
        let bot = self.bot.clone();
        let unseen = self
            .store
            .op("inspect", move |db| db.inspect(&bot))
            .await?
            .spent()
            .minus(record.spent());
        record.add(unseen);
        if let Some(cap) = &mut record.turn_budget {
            cap.until = cap.until.saturating_add(unseen.of(cap.counts));
        }
        Ok(installed)
    }

    /// Whether this turn planned a summary as it ended.
    pub fn has_after(&self) -> bool {
        self.after
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// The summary this turn planned as it ended, started once its end is
    /// committed.
    pub fn take_after(&self) -> Option<After> {
        self.after.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// An end that did not commit starts no summary: the next turn of the
    /// bot plans its own.
    pub fn drop_after(&self) {
        if let Some(after) = self.take_after() {
            self.abandon(&after.handle);
        }
    }

    /// `ahead` comes to nothing: whoever waits for it goes on without it.
    fn abandon(&self, ahead: &Arc<Ahead>) {
        ahead
            .landed
            .store(true, std::sync::atomic::Ordering::Release);
        self.forget(ahead);
        ahead.told.notify_waiters();
    }

    /// A client's request for a summary, answered by one that landed.
    async fn take_request(&self, record: &mut agent_runtime::store::Bot) -> Result<()> {
        record.compaction_requested = false;
        self.compact.store(false, Relaxed);
        let bot = self.bot.clone();
        self.store
            .op("request_compaction", move |db| {
                db.request_compaction(&bot, None, false)
            })
            .await
            .map(drop)
    }

    /// Whether the summary the bot's last turn started still runs: this
    /// task starts none of its own meanwhile.
    fn ahead_pending(&self) -> bool {
        self.ahead.as_ref().is_some_and(|ahead| ahead.pending())
    }

    /// The share of the bot's budget the summary its last turn started may
    /// spend, until it is installed or comes to nothing: held against the
    /// bot's caps, not this turn's, so the two cannot spend the same room.
    fn ahead_share(&self) -> Option<Spend> {
        let ahead = self.ahead.as_ref()?;
        let aheads = self.aheads.lock().unwrap_or_else(|e| e.into_inner());
        aheads
            .get(&self.bot)
            .filter(|held| Arc::ptr_eq(held, ahead))
            .map(|_| ahead.share)
    }

    /// Done with `ahead`: the bot's next turn may start another.
    fn forget(&self, ahead: &Arc<Ahead>) {
        let mut aheads = self.aheads.lock().unwrap_or_else(|e| e.into_inner());
        if aheads
            .get(&self.bot)
            .is_some_and(|held| Arc::ptr_eq(held, ahead))
        {
            aheads.remove(&self.bot);
        }
    }

    /// The most a summary's two calls may add to a bot's or turn's work:
    /// each re-reads the history and is charged its output, at most the
    /// summarizer's output bound. Nothing without a budget; `None` when that
    /// bound is unknown, and then the summary goes before the call.
    fn summary_bound(
        &self,
        record: &agent_runtime::store::Bot,
        view: usize,
        tools: &serde_json::value::RawValue,
    ) -> Option<Spend> {
        if !record.capped() {
            return Some(Spend::default());
        }
        let reference = summarizer(record);
        let (name, model) = split_model(&reference).ok()?;
        let provider = match record.compaction_model {
            None => shaped(self.providers.get(name)?, self.settings()).ok()?,
            Some(_) => shaped_other(self.providers.get(name)?, self.settings()).ok()?,
        };
        let output = provider.output_byte_estimate(model)? / 4;
        let input = view
            + tools.get().len()
            + record.instructions.len()
            + record
                .compaction_instructions
                .as_deref()
                .map_or(0, str::len)
            + SUMMARY_REQUEST_BYTES;
        // It re-reads the history: its work is its output.
        Some(Spend {
            tokens: 2 * (input + output) as u64,
            work: 2 * output as u64,
        })
    }

    /// The current turn cannot fit the budget, alone or beside what goes
    /// ahead of it. Elide what the model has answered and look again; if it
    /// still cannot fit, summarize all but the newest boundary, a round
    /// inside the turn or its prompt, and look again. Each look fits the
    /// view to the input limit, prefix included, so `Fits` is a view that
    /// can be sent. Stuck when neither applies or the view still cannot fit.
    /// The first summary may copy `last`, the view the task's last call sent
    /// on `model`; one installed replaces that view, so `last` clears.
    #[allow(clippy::too_many_arguments)]
    async fn overflow(
        &self,
        record: &mut agent_runtime::store::Bot,
        model_rounds: &mut usize,
        turn: i64,
        accounting: &mut Accounting,
        tools: &serde_json::value::RawValue,
        elides: bool,
        (last, model): (&mut Option<LastCall>, &str),
    ) -> Result<Overflow> {
        let fits = |context: Result<Context>| match context {
            Ok(context) => Ok(Some(context)),
            Err(error) if error.code == "context_limit" => Ok(None),
            Err(error) => Err(error),
        };
        if elides
            && self.elide(0, true, 0).await?
            && let Some(context) = fits(self.fitted_context().await)?
        {
            return Ok(Overflow::Fits(Box::new(context)));
        }
        if record.compaction_instructions.is_none() {
            return Ok(Overflow::Stuck);
        }
        // A backlog larger than the summarizer's budget takes several
        // catch-up steps at this head; each must shrink the view, and each
        // counts as a model round, so the steps end.
        loop {
            let sent = last.as_ref().map(|last| Sent {
                view: SentView::Call(last),
                model,
                ahead: None,
            });
            let trigger = self.trigger(
                record,
                "overflow",
                None,
                record.instructions.len() + tools.get().len(),
                0,
                1,
            );
            match self
                .compact(
                    record,
                    model_rounds,
                    turn,
                    accounting,
                    tools,
                    (1, 1),
                    true,
                    sent,
                    trigger,
                )
                .await?
            {
                Compaction::Parked(until) => return Ok(Overflow::Parked(until)),
                Compaction::Skipped => return Ok(Overflow::Stuck),
                Compaction::Done => {
                    *last = None;
                    if let Some(context) = fits(self.fitted_context().await)? {
                        return Ok(Overflow::Fits(Box::new(context)));
                    }
                    if *model_rounds >= self.settings().max_rounds() {
                        return Ok(Overflow::Stuck);
                    }
                }
            }
        }
    }

    /// One summary: plan the span older than the newest boundary whose tail
    /// reaches the keep targets, summarize it with the client's
    /// instructions and summarizer, and record it as the new context start.
    /// When the summarizer is the model that made the bot's last call and
    /// `sent`, the view that call sent, holds the whole span, the request
    /// may copy that call with the instructions in a request after it, so
    /// the provider reads it from cache; it does when that is estimated
    /// cheaper than a request of its own: the instructions, then the span.
    /// `again` when the view cannot fit (overflow): a summary already made
    /// at this head may take another step. A failed summary leaves the view
    /// unchanged and is reported live.
    #[allow(clippy::too_many_arguments)]
    async fn compact(
        &self,
        record: &mut agent_runtime::store::Bot,
        model_rounds: &mut usize,
        turn: i64,
        accounting: &mut Accounting,
        tools: &serde_json::value::RawValue,
        keeps: (i64, i64),
        again: bool,
        sent: Option<Sent<'_>>,
        trigger: Value,
    ) -> Result<Compaction> {
        let _held = Held::from_now(&self.side.summary_ms);
        match self
            .plan(record, turn, accounting, tools, keeps, (again, false), sent)
            .await?
        {
            Some(mut planned) => {
                planned.choice.trigger = trigger;
                self.summarize_now(planned, record, model_rounds, turn, accounting, tools)
                    .await
            }
            None => Ok(Compaction::Skipped),
        }
    }

    /// A planned summary's call, then its install, before the turn's call.
    async fn summarize_now(
        &self,
        planned: Planned<'_>,
        record: &mut agent_runtime::store::Bot,
        model_rounds: &mut usize,
        turn: i64,
        accounting: &mut Accounting,
        tools: &serde_json::value::RawValue,
    ) -> Result<Compaction> {
        match self
            .summarize(planned, record, model_rounds, turn, accounting, tools)
            .await?
        {
            Summary::Written(written) => {
                self.queue_install(self.store.slot().await?, *written, None)
                    .await
            }
            Summary::Parked(until) => Ok(Compaction::Parked(until)),
            Summary::Skipped => Ok(Compaction::Skipped),
        }
    }

    /// Everything a summary does before its call, at the boundary: plan
    /// the span, pick the summarizer, and choose between a copy of the
    /// view a call sent and a request of its own. `None` when there is
    /// nothing to summarize or the summarizer is not served, reported live.
    #[allow(clippy::too_many_arguments)]
    async fn plan(
        &self,
        record: &mut agent_runtime::store::Bot,
        turn: i64,
        accounting: &mut Accounting,
        tools: &serde_json::value::RawValue,
        (keep, keep_items): (i64, i64),
        (again, asked): (bool, bool),
        sent: Option<Sent<'_>>,
    ) -> Result<Option<Planned<'_>>> {
        // Sized for a request of its own, which a copy is chosen over only
        // where it fits the bot's limit too.
        let limit = self.summary_limit(
            record.family()?,
            record
                .compaction_instructions
                .as_deref()
                .unwrap_or_default(),
            &summarizer(record),
        )?;
        let (max_bytes, max_items) = (limit.bytes as i64, limit.items as i64);
        // Nodes are immutable. A catch-up walk yields between pieces so
        // other bots' commits and reads do not wait behind all of it.
        // After a turn ends only, its successor can move the head during
        // the walk: run_tail reports that as a skip, not a failed summary.
        let plan = match self
            .plan_compaction(keep, keep_items, max_bytes, max_items, again)
            .await
        {
            Ok(Some(plan)) => plan,
            // A summary a client asked for, with nothing new since the
            // last one, did not apply either.
            Ok(None) if asked => {
                let error = Error::with(
                    "compaction_nothing_new",
                    "the history holds nothing since the last summary to summarize",
                );
                self.compaction_failed(turn, &error).await?;
                return Ok(None);
            }
            Ok(None) => return Ok(None),
            Err(error) if error.code == "compaction_span_limit" => {
                self.compaction_failed(turn, &error).await?;
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let reference = summarizer(record);
        let (name, _) = split_model(&reference)?;
        // The span goes to the summarizer as stored, so it must speak the
        // bot's family, as creation checked; a provider name can be bound to
        // another since.
        let summarizer = match self.providers.get(name) {
            Some(provider) if provider.family() == record.family()? => {
                match record.compaction_model {
                    // The bot's own model, whose cache a summary reads.
                    None => shaped(provider, self.settings())?,
                    Some(_) => shaped_other(provider, self.settings())?,
                }
            }
            found => {
                let error = match found {
                    None => Error::with("provider_unavailable", name),
                    Some(_) => Error::with("provider_family_mismatch", reference.as_str()),
                };
                self.compaction_failed(turn, &error).await?;
                return Ok(None);
            }
        };
        // A turn may run on another model than the bot's, and then the
        // bot's summarizer can neither read that call's cache nor take its
        // routing token or thinking. A copy whose reply is no summary, a
        // tool call or no text, is asked again as a request of its own.
        let sent = sent.filter(|sent| sent.model == reference);
        // A call's view is read again only now that a summary may copy it.
        let sent = match sent {
            Some(Sent {
                view: SentView::Call(call),
                ahead,
                ..
            }) => self
                .view_of(call)
                .await?
                .map(|(view, whole)| (view, whole, ahead)),
            Some(Sent {
                view: SentView::Current(view),
                ahead,
                ..
            }) => Some((view.clone(), false, ahead)),
            None => None,
        };
        let mut choice = Choice::default();
        accounting.copied = None;
        let mut copy = None;
        if let Some((view, whole, ahead)) = sent {
            let instructions = record.compaction_instructions.clone().unwrap();
            let (made, made_copy) = self
                .summary_copy(
                    record,
                    (&view, whole),
                    ahead.as_ref(),
                    &plan,
                    (&summarizer, split_model(&reference)?.1),
                    &instructions,
                    tools,
                    accounting,
                )
                .await?;
            choice = made;
            let made_copy = made_copy.map(|(_, len, thinking, request)| (len, thinking, request));
            copy = made_copy.map(|(len, thinking, request)| (view, len, thinking, request));
        }
        Ok(Some(Planned {
            plan,
            reference,
            summarizer,
            copy,
            choice,
        }))
    }

    /// The summary's call, asked again as a request of its own when a
    /// copy's reply is no summary; `queue_install` records what it wrote. A
    /// failed summary leaves the view unchanged and is reported live.
    async fn summarize(
        &self,
        planned: Planned<'_>,
        record: &mut agent_runtime::store::Bot,
        model_rounds: &mut usize,
        turn: i64,
        accounting: &mut Accounting,
        tools: &serde_json::value::RawValue,
    ) -> Result<Summary> {
        let Planned {
            mut plan,
            reference,
            summarizer,
            copy: mut made,
            mut choice,
        } = planned;
        let (name, model) = split_model(&reference)?;
        // What the request sends in place of the tool results it digests
        // once the provider refused it whole, and the room they were made
        // to fit.
        let (mut digests, mut digested): (Arc<[(i64, Bytes)]>, _) = (Arc::from([]), None);
        // The most a summary may take, whatever a retry asks for, and the
        // shortest one refused as longer.
        let (limit, mut shortest) = (plan.summary_bytes, usize::MAX);
        let (summary, usage) = loop {
            let mut instructions = record.compaction_instructions.clone().unwrap();
            // Only the first attempt copies; what a park record keeps of
            // the copy goes with it.
            let current = made.take();
            if current.is_none() {
                accounting.copied = None;
            }
            let copy = current.as_ref().map(|(view, len, thinking, request)| {
                let window = view.window.as_ref().expect("a copy reads a window");
                (&view.prefix.bytes, window, *len, *thinking, request.clone())
            });
            let copied = copy.is_some();
            if !copied {
                choice.copy = None;
            }
            // The summarizer's instructions differ from the bot's, so no
            // thinking block in the span is bound to a request of its own,
            // which leaves them out: summed once, for its estimate and each
            // attempt's body.
            let family = summarizer.family();
            let stripped = match family {
                agent_runtime::codec::Family::Anthropic if !copied => {
                    self.span_thinking(&plan).await?
                }
                _ => 0,
            };
            if choice.own_cost.is_none() {
                choice.own_cost = Some(
                    self.own_fixed(family, &instructions, tools)?
                        + own_items(family, &plan)?.saturating_sub(stripped),
                );
            }
            // Messages requires definitions for historical tool blocks. Reuse the
            // already encoded bot selection; tool_choice disables new calls.
            // Responses accepts historical calls without definitions. A copy
            // keeps the call's tools and tool choice, which the cache covers.
            let empty;
            let (body, summary_tools) = match &copy {
                Some((prefix, window, len, thinking, request)) => {
                    instructions = record.instructions.clone();
                    let copied = Copied {
                        prefix,
                        window,
                        len: *len,
                        thinking: *thinking,
                        request,
                    };
                    (Body::Copied(copied), tools)
                }
                None => match summarizer.family() {
                    agent_runtime::codec::Family::Anthropic => {
                        (Body::Span(&plan, stripped, &digests), tools)
                    }
                    agent_runtime::codec::Family::Responses => {
                        empty = self.registry.encoded(
                            summarizer.family(),
                            false,
                            &[],
                            &Default::default(),
                            &[],
                            false,
                        )?;
                        (Body::Span(&plan, stripped, &digests), &*empty)
                    }
                },
            };
            let completion = match self
                .call_with(
                    &summarizer,
                    model,
                    &instructions,
                    summary_tools,
                    body,
                    true,
                    record,
                    model_rounds,
                    turn,
                    accounting,
                )
                .await
            {
                Ok(Some(completion)) => {
                    accounting.copied = None;
                    completion
                }
                Ok(None) => return Ok(Summary::Parked(accounting.parked_until)),
                // A stopping daemon sent no request: a summary at the
                // boundary parks the turn, planned again when it continues;
                // one beside the turn's call is left for a later boundary.
                Err(error) if error.code == SHUTDOWN => {
                    accounting.copied = None;
                    return match accounting.beside {
                        true => Ok(Summary::Skipped),
                        false => Err(error),
                    };
                }
                // Too long for the summarizer, the provider says: a copy
                // goes again as a request of its own, and that with its
                // largest tool results as digests, each a smaller request.
                // Refused as past the window as well, it is not asked for
                // again until the summary it extends, the summarizer or its
                // window changes ([`Turn::refused_before`]). An untyped 400
                // is asked for again, as it may not be about length.
                Err(error) if too_long(&error.code) && copied && record.exhausted().is_none() => {
                    accounting.copied = None;
                    let error = noting(error, json!({"fallback":true}));
                    self.compaction_failed(turn, &error).await?;
                    continue;
                }
                Err(error) if too_long(&error.code) && !copied => {
                    accounting.copied = None;
                    // The refused request counts as filling the window, as
                    // a turn's own refused view does: the items have the
                    // usable share of it, less instructions and tools, or
                    // less still by the estimate.
                    let fixed = self.own_fixed(family, &instructions, tools)?;
                    let sent = choice.own_cost.unwrap_or(fixed);
                    let percent = self.settings().usable_window_percent() as usize;
                    let estimate = self.summary_limit(family, &instructions, &reference)?.bytes;
                    let room = estimate.min((sent * percent / 100).saturating_sub(fixed));
                    let ids = plan.ids.clone();
                    let kinds = self.store.read("kinds", move |db| db.kinds(&ids)).await?;
                    if digested.is_none()
                        && record.exhausted().is_none()
                        && plan.digest(&kinds, (sent - fixed).saturating_sub(room))
                    {
                        let error = noting(error, json!({"fallback":true}));
                        self.compaction_failed(turn, &error).await?;
                        digests = match self
                            .digests(
                                &mut plan,
                                room,
                                (&summarizer, model),
                                record,
                                model_rounds,
                                turn,
                                accounting,
                                tools,
                            )
                            .await?
                        {
                            Ok(digests) => digests,
                            Err(ended) => return Ok(ended),
                        };
                        digested = Some((room, sent - fixed));
                        choice.own_cost = None;
                        continue;
                    }
                    let largest = (0..kinds.len()).max_by_key(|&i| plan.sizes[i]);
                    let (room, step) = digested.unwrap_or((room, sent - fixed));
                    let mut error = noting(
                        error,
                        json!({
                            "step_bytes": step,
                            "sent_bytes": sent - fixed,
                            "estimate_bytes": estimate,
                            "rate": record.sent,
                            "previous_summary_bytes": plan.previous_summary.as_ref().map_or(0, String::len),
                            "largest": largest.map(|i| json!({"kind":kinds[i],"bytes":plan.sizes[i]})),
                            "digests": plan.digests.len(),
                        }),
                    );
                    if error.code == agent_runtime::provider::CONTEXT_FULL {
                        self.refused(&mut error, record, Some(room))?;
                    }
                    self.compaction_failed(turn, &error).await?;
                    return Ok(Summary::Skipped);
                }
                Err(mut error) => {
                    accounting.copied = None;
                    if error.code == "provider_refusal" {
                        self.refused(&mut error, record, None)?;
                    }
                    self.compaction_failed(turn, &error).await?;
                    return Ok(Summary::Skipped);
                }
            };
            // Success is billable even if its text is empty or too large to use.
            *model_rounds += 1;
            if let Some(usage) = &completion.usage {
                record.charge(usage, Charge::Aside);
            }
            let usage = completion.usage.map(|usage| priced_at(usage, name, model));
            let summary = completion_text(&completion.items);
            // A copy offers the bot's tools; a call there is not a summary.
            let invalid = if !completion.calls.is_empty() {
                Error::new("compaction_tool_call")
            } else if summary.len() > limit {
                Error::with(
                    "compaction_summary_limit",
                    format!(
                        "{} bytes, asked for {} characters ({} bytes)",
                        summary.len(),
                        agent_runtime::store::CompactionPlan::characters(plan.summary_bytes),
                        plan.summary_bytes
                    ),
                )
            } else if summary.trim().is_empty() {
                Error::new("empty_summary")
            } else {
                break (summary, usage);
            };
            self.summary_usage(turn, usage).await?;
            // A summary longer than the limit is asked for again, in a
            // request of its own, at half the size it was asked for, as
            // long as each comes back shorter than the one before: a model
            // that overshoots a target usually lands under a smaller one,
            // and the turn is not left uncompacted for one long answer.
            let smaller = invalid.code == "compaction_summary_limit" && summary.len() < shortest;
            if invalid.code == "compaction_summary_limit" {
                shortest = summary.len();
            }
            // The request of its own is another call, checked as each is.
            if !(copied || smaller)
                || (invalid.code == "compaction_summary_limit" && !smaller)
                || record.exhausted().is_some()
                || *model_rounds >= self.settings().max_rounds()
            {
                self.compaction_failed(turn, &invalid).await?;
                return Ok(Summary::Skipped);
            }
            if smaller {
                plan.summary_bytes = (plan.summary_bytes / 2).max(1);
            }
            // Kept as any failure is, saying a request of its own follows.
            let invalid =
                invalid.facts(json!({"fallback":true,"summary_bytes":plan.summary_bytes}));
            self.compaction_failed(turn, &invalid).await?;
        };
        let mut request = choice.event();
        request["beside"] = accounting.beside.into();
        Ok(Summary::Written(Box::new(Written {
            plan,
            summary,
            usage,
            request,
        })))
    }

    /// Write the digests `plan` sends that the summarizer has not written
    /// already ([`agent_runtime::store::CompactionPlan::digests`]): a
    /// request for each piece of each result, its items no larger than
    /// `room`, which each digest's share is split between.
    /// Gives the results as the summary request sends them, `plan` sized
    /// to them, or how the summary ended when a digest was not written,
    /// reported live as a summary's failure is.
    #[allow(clippy::too_many_arguments)]
    async fn digests(
        &self,
        plan: &mut agent_runtime::store::CompactionPlan,
        room: usize,
        (provider, model): (&Provider, &str),
        record: &mut agent_runtime::store::Bot,
        model_rounds: &mut usize,
        turn: i64,
        accounting: &mut Accounting,
        tools: &serde_json::value::RawValue,
    ) -> Result<std::result::Result<Arc<[(i64, Bytes)]>, Summary>> {
        let family = provider.family();
        let instructions = record.compaction_instructions.clone().unwrap_or_default();
        let empty = self
            .registry
            .encoded(family, false, &[], &Default::default(), &[], false)?;
        let tools = match family {
            agent_runtime::codec::Family::Anthropic => tools,
            agent_runtime::codec::Family::Responses => &*empty,
        };
        let setup = record.summary_setup();
        let reference = summarizer(record);
        let name = split_model(&reference)?.0.to_owned();
        for (node, bytes) in plan.digests.clone() {
            // The result is read, and its pieces cut, once on the storage
            // thread, and each request written off the runtime thread just
            // before it is sent: they grow with the result, and only the
            // request being sent is held beside it.
            let prompts: Arc<[(i64, String)]> = plan.prompts.clone().into();
            let shared = prompts.clone();
            let work = self
                .store
                .read("digest_source", move |db| {
                    digest_work(
                        db.digest_source(node, setup, bytes)?,
                        family,
                        &shared,
                        room,
                        bytes,
                    )
                })
                .await?;
            let Some(DigestWork {
                source,
                len,
                mut done,
                share,
                pieces,
            }) = work
            else {
                continue;
            };
            if pieces.is_empty() {
                let error = Error::with(
                    "compaction_span_limit",
                    "a tool result's digest has no room in its request or in the summary request",
                )
                .facts(json!({"result_bytes":len,"request_bytes":room,"digest_bytes":bytes}));
                self.compaction_failed(turn, &error).await?;
                return Ok(Err(Summary::Skipped));
            }
            for (from, to) in pieces {
                // Each is a call, checked against the budgets as each is. It
                // takes no round of the bot's: a plan's pieces are few and
                // known, and the summary it serves takes its round.
                if let Some(error) = record.exhausted() {
                    self.compaction_failed(turn, &error).await?;
                    return Ok(Err(Summary::Skipped));
                }
                let (source, prompts) = (source.clone(), prompts.clone());
                let items = tokio::task::spawn_blocking(move || {
                    digest_piece(&source, family, &prompts, (from, to), share)
                })
                .await
                .map_err(|_| Error::new("turn_task_failed"))??;
                let completion = match self
                    .call_with(
                        provider,
                        model,
                        &instructions,
                        tools,
                        Body::Digest(&items),
                        true,
                        record,
                        model_rounds,
                        turn,
                        accounting,
                    )
                    .await
                {
                    Ok(Some(completion)) => completion,
                    Ok(None) => return Ok(Err(Summary::Parked(accounting.parked_until))),
                    Err(error) if error.code == SHUTDOWN => {
                        return match accounting.beside {
                            true => Ok(Err(Summary::Skipped)),
                            false => Err(error),
                        };
                    }
                    Err(mut error) => {
                        // A piece past the window in a request of `room`
                        // is past it in the next one made so.
                        let full = error.code == agent_runtime::provider::CONTEXT_FULL;
                        if error.code == "provider_refusal" || full {
                            self.refused(&mut error, record, full.then_some(room))?;
                        }
                        self.compaction_failed(turn, &error).await?;
                        return Ok(Err(Summary::Skipped));
                    }
                };
                if let Some(usage) = &completion.usage {
                    record.charge(usage, Charge::Aside);
                }
                let usage = completion.usage.map(|usage| priced_at(usage, &name, model));
                let text = completion_text(&completion.items);
                let invalid = if !completion.calls.is_empty() {
                    Error::new("compaction_tool_call")
                } else if text.len() > share {
                    Error::with(
                        "compaction_digest_limit",
                        format!(
                            "{} bytes, asked for {} characters ({share} bytes)",
                            text.len(),
                            agent_runtime::store::CompactionPlan::characters(share)
                        ),
                    )
                } else if text.trim().is_empty() {
                    Error::new("empty_summary")
                } else {
                    // Kept as each piece is written, so a turn parked or
                    // stopped before the last goes on from the next.
                    if !done.is_empty() {
                        done.push('\n');
                    }
                    done.push_str(&text);
                    let (text, until) = match to < len {
                        true => (done.clone(), Some(to)),
                        false => (
                            agent_runtime::store::CompactionPlan::digest_text(
                                len,
                                std::slice::from_ref(&done),
                            ),
                            None,
                        ),
                    };
                    // Its usage and the piece commit together.
                    let kept = self.store.op("put_digest", move |db| {
                        db.put_digest(node, setup, &text, until)
                    });
                    let (counted, kept) = tokio::join!(self.summary_usage(turn, usage), kept);
                    counted?;
                    kept?;
                    continue;
                };
                self.summary_usage(turn, usage).await?;
                self.compaction_failed(turn, &invalid).await?;
                return Ok(Err(Summary::Skipped));
            }
        }
        let nodes: Vec<i64> = plan.digests.iter().map(|&(node, _)| node).collect();
        let items = self
            .store
            .read("digest_items", move |db| db.digest_items(&nodes, setup))
            .await?;
        for ((node, item), &(_, bytes)) in items.iter().zip(&plan.digests) {
            // A digest that keeps to its share fits it, but for the
            // escapes its text may take.
            if item.len() > bytes {
                let error = Error::with(
                    "compaction_digest_limit",
                    format!("{} bytes sent for a share of {bytes}", item.len()),
                );
                self.compaction_failed(turn, &error).await?;
                return Ok(Err(Summary::Skipped));
            }
            let index = plan
                .ids
                .binary_search(node)
                .map_err(|_| Error::new("storage_error"))?;
            plan.sizes[index] = item.len() as u32;
            plan.pictured[index] = 0;
        }
        Ok(Ok(items.into()))
    }

    /// The summary that ran beside the call, once the call is recorded:
    /// the round waits for it, counts what it spent toward the turn, and
    /// installs what it wrote before the round's tools run; whether it was
    /// installed. One that parked on its pool parks nothing, and is not
    /// tried again before the pool reopens.
    async fn join_summary(
        &self,
        running: Option<Beside<'_>>,
        landed: &mut Option<Landed>,
        record: Option<&mut agent_runtime::store::Bot>,
        model_rounds: &mut usize,
        accounting: &mut Accounting,
    ) -> Result<bool> {
        let _held = Held::from_now(&self.side.summary_ms);
        if let Some(running) = running {
            *landed = Some(running.await);
        }
        // A written summary leaves the slot only once its install has room
        // on the store's queue: a cancellation before then leaves it to
        // `execute`, which installs and bills it.
        let slot = match landed {
            Some(Landed {
                result: Ok(Summary::Written(_)),
                ..
            }) => Some(self.store.slot().await?),
            Some(_) => None,
            None => return Ok(false),
        };
        let Some(Landed { result, spent }) = landed.take() else {
            return Ok(false);
        };
        spent.count(record, model_rounds);
        let installed = match (result, slot) {
            (Ok(Summary::Written(written)), Some(slot)) => {
                self.queue_install(slot, *written, None).await
            }
            (Ok(Summary::Written(_)), None) => unreachable!("a written summary reserves a slot"),
            (Ok(Summary::Parked(until)), _) => {
                accounting.summary_retry_at = until;
                Ok(Compaction::Skipped)
            }
            (Ok(Summary::Skipped), _) => Ok(Compaction::Skipped),
            (Err(error), _) => Err(error),
        };
        Ok(matches!(installed?, Compaction::Done))
    }

    /// At a boundary, queue the install, its bill and any refusal in
    /// one job for the turn that started it. The task queuing it may be
    /// a different turn and can be cancelled before it hears the result.
    fn queue_install(
        &self,
        slot: Slot<'_>,
        written: Written,
        after: Option<AfterTurn>,
    ) -> Answer<Compaction> {
        let Written {
            plan,
            summary,
            usage,
            request,
        } = written;
        let (bot, turn) = (self.bot.clone(), self.turn);
        let note_turns = self.settings().note_turns();
        let input_limit = self.input_limit();
        slot.op("compact", move |db| {
            let installed = match after {
                None => db.compact(
                    &bot,
                    &plan,
                    &summary,
                    usage.as_ref(),
                    note_turns,
                    input_limit,
                    request,
                ),
                Some(after) => db.compact_after(
                    &bot,
                    &plan,
                    &summary,
                    usage.as_ref(),
                    note_turns,
                    input_limit,
                    request,
                    after,
                ),
            };
            let Err(error) = installed else {
                return Ok(Compaction::Done);
            };
            let owner = match after {
                None => {
                    db.compaction_usage(turn, usage.as_ref())?;
                    turn
                }
                Some(after) => {
                    db.compaction_usage_after(after.turn, usage.as_ref())?;
                    after.turn
                }
            };
            if matches!(
                error.code.as_str(),
                "compaction_not_smaller"
                    | "compaction_context_limit"
                    | "compaction_version_shared"
                    | "compaction_stale"
            ) {
                db.compaction_failed(&bot, owner, Self::failure_data(&error))?;
                return Ok(Compaction::Skipped);
            }
            Err(error)
        })
    }

    /// A copy of a call's view for a summary, `whole` when the view is
    /// exactly what the call sent, else known sent through the span. Made
    /// when the view holds the whole span and a copy is estimated cheaper
    /// than a request of its own; returned with the choice and its
    /// estimates. What a park record keeps of the copy goes in
    /// `accounting`: the window's floor, start, and end when `whole`, and
    /// what went ahead of it when the view now (`ahead`) no longer sends
    /// that.
    #[allow(clippy::too_many_arguments)]
    async fn summary_copy<'a>(
        &self,
        record: &mut agent_runtime::store::Bot,
        (view, whole): (&'a Context, bool),
        ahead: Option<&Bytes>,
        plan: &agent_runtime::store::CompactionPlan,
        (summarizer, model): (&Provider, &str),
        instructions: &str,
        tools: &serde_json::value::RawValue,
        accounting: &mut Accounting,
    ) -> Result<(Choice, Option<(&'a Window, usize, Strip, Bytes)>)> {
        let family = summarizer.family();
        let span = view.window.as_ref().and_then(|window| {
            let at = window.ids.binary_search(plan.ids.first()?).ok()?;
            let span = at..at + plan.ids.len();
            (window.ids.get(span.end - 1) == plan.ids.last()).then_some((window, span))
        });
        let Some((window, span)) = span else {
            return Ok((Choice::default(), None));
        };
        let request = Bytes::from(agent_runtime::store::CompactionPlan::request(
            family,
            instructions,
            plan.summary_bytes,
        )?);
        let thinking = self
            .bound(
                record,
                &view.prefix.bytes,
                tools,
                window,
                (summarizer, model),
            )
            .await?;
        let sent = if whole { window.ids.len() } else { span.end };
        let marks = self.mark_sizes(window);
        let choice = choose(&Shape {
            family,
            marks: &marks,
            ids: &window.ids,
            sizes: &window.sizes,
            thinking: &window.thinking,
            strip: thinking,
            span,
            sent,
            past: !plan.catch_up,
            fixed: record.instructions.len() + tools.get().len(),
            ahead: ContextUsage {
                bytes: view.prefix.bytes.len(),
                items: view.prefix.items,
            },
            request: request.len(),
            own_fixed: self.own_fixed(family, instructions, tools)?,
            own_items: own_items(family, plan)?,
            limit: self.input_limit(),
        });
        let Some(len) = choice.copy else {
            return Ok((choice, None));
        };
        let prefix = if ahead == Some(&view.prefix.bytes) {
            None
        } else {
            let text =
                std::str::from_utf8(&view.prefix.bytes).map_err(|_| Error::new("storage_error"))?;
            Some((text.to_owned(), view.prefix.items))
        };
        accounting.copied = Some(agent_runtime::store::CopiedCall {
            floor: window.elided,
            first: window.ids[0],
            last: whole.then(|| window.ids[window.ids.len() - 1]),
            prefix,
        });
        Ok((choice, Some((window, len, thinking, request))))
    }

    /// The view `call` sent, read again for a summary to copy, and whether
    /// the copy may take its window whole: under the floor the call's
    /// window was read under, through the node it ended at when known,
    /// behind what went ahead of it. A view that outgrew the budget since
    /// is read only back to the saved start, where the call's window was
    /// read from: the call fit the budget, and the view since holds one
    /// round more. `None` when the window no longer starts, or ends, where
    /// the call's did.
    async fn view_of(&self, call: &LastCall) -> Result<Option<(Context, bool)>> {
        let (bot, floor) = (self.bot.clone(), call.floor);
        let (bytes, items) = (
            self.settings().context_bytes() as i64,
            self.settings().context_items() as i64,
        );
        let window = self
            .store
            .read("window", move |db| {
                match db.window_read(&bot, bytes, items, Some(floor)) {
                    Err(error) if error.code == "context_limit" => {
                        if db.context_start(&bot)?.is_none() {
                            return Ok(None);
                        }
                        Ok(db
                            .window_read(&bot, UNBOUNDED, UNBOUNDED, Some(floor))?
                            .map(|(window, _)| window))
                    }
                    read => Ok(read?.map(|(window, _)| window)),
                }
            })
            .await?;
        let Some(mut window) = window else {
            return Ok(None);
        };
        if window.ids.first() != Some(&call.first) {
            return Ok(None);
        }
        if let Some(last) = call.last {
            let Ok(at) = window.ids.binary_search(&last) else {
                return Ok(None);
            };
            window.truncate(at + 1);
        }
        let prefix = match &call.ahead {
            // A copy reads only the bytes and items of what went ahead.
            Some((bytes, items)) => ContextPrefix {
                bytes: bytes.clone(),
                items: *items,
                required: ContextUsage::default(),
            },
            None => {
                self.prefix(&window, self.settings().context_bytes() * 2 / 3)
                    .await?
            }
        };
        let view = Context {
            marks: self.marks_room(&window),
            window: Some(window),
            prefix,
            thinking: Strip::default(),
        };
        Ok(Some((view, call.last.is_some())))
    }

    async fn plan_compaction(
        &self,
        keep: i64,
        keep_items: i64,
        max_bytes: i64,
        max_items: i64,
        again: bool,
    ) -> Result<Option<agent_runtime::store::CompactionPlan>> {
        use agent_runtime::store::Planning;
        let bot = self.bot.clone();
        let planning = self
            .store
            .read("compaction_plan", move |db| {
                db.compaction_plan(&bot, keep, keep_items, max_bytes, max_items, again)
            })
            .await?;
        let mut walk = match planning {
            None => return Ok(None),
            Some(Planning::Plan(plan)) => return Ok(Some(plan)),
            Some(Planning::CatchUp(walk)) => walk,
        };
        while !walk.done() {
            walk = self
                .store
                .read("catch_up_piece", move |db| {
                    db.catch_up_piece(&mut walk, CATCH_UP_PIECE_NODES)?;
                    Ok(walk)
                })
                .await?;
        }
        let bot = self.bot.clone();
        self.store
            .read("catch_up_plan", move |db| db.catch_up_plan(&bot, walk))
            .await
    }

    /// Whether the bot's newest failed summary was refused on the summary
    /// it has now, by the summarizer it has now (model and instructions)
    /// and with the fallback it has now, and, refused as past the window,
    /// with the summarizer's window it has now: a summary is then not
    /// asked for unless it must be. A refusal of what the summary says
    /// counts only while the view `fits`; one as past the window, whatever
    /// the view, as the same request is as long. The estimate's room is
    /// not among them: it moves with every call, and a little less of it
    /// would only make the same digests again, each a call.
    async fn refused_before(&self, record: &agent_runtime::store::Bot, fits: bool) -> Result<bool> {
        let bot = self.bot.clone();
        let Some(failed) = self
            .store
            .read("compaction_refused", move |db| db.refused_summary(&bot))
            .await?
        else {
            return Ok(false);
        };
        let same = failed["base"] == json!(record.compaction)
            && failed["setup"] == json!(record.summary_setup())
            && failed["fallback_model"] == json!(record.fallback);
        Ok(same
            && match failed.get("room") {
                None => fits,
                Some(_) => failed["window"] == json!(self.summarizer_window(&summarizer(record))?),
            })
    }

    /// Name on a refused summary what it was asked for under, so the next
    /// is asked for only once one changes ([`Turn::refused_before`]): the
    /// summary it would have extended, the summarizer's setup, the
    /// fallback it went to, if any, and, refused as past the window, the
    /// summarizer's window and the `room` the request was made to fit.
    fn refused(
        &self,
        error: &mut Error,
        record: &agent_runtime::store::Bot,
        room: Option<usize>,
    ) -> Result<()> {
        let window = match room {
            Some(_) => self.summarizer_window(&summarizer(record))?,
            None => None,
        };
        let facts = error.facts.get_or_insert_default();
        facts.insert("base".into(), json!(record.compaction));
        facts.insert("setup".into(), json!(record.summary_setup()));
        facts.insert("fallback_model".into(), json!(record.fallback));
        if let Some(room) = room {
            facts.insert("room".into(), json!(room));
            facts.insert("window".into(), json!(window));
        }
        Ok(())
    }

    /// A summary that did not apply, kept as `turn`'s event, with the
    /// error's facts: the turn's `turn_finished` says so when it was the
    /// turn's last summary.
    async fn compaction_failed(&self, turn: i64, error: &Error) -> Result<()> {
        // One a request of its own follows does not end the summary.
        let follows = error
            .facts
            .as_deref()
            .is_some_and(|facts| facts.get("fallback") == Some(&Value::Bool(true)));
        if !follows {
            self.failed.fetch_add(1, Relaxed);
        }
        let (bot, data) = (self.bot.clone(), Self::failure_data(error));
        self.store
            .op("compaction_failed", move |db| {
                db.compaction_failed(&bot, turn, data)
            })
            .await
    }

    fn failure_data(error: &Error) -> Value {
        let mut data = json!({"error":error.code,"detail":error.detail});
        if let (Some(data), Some(facts)) = (data.as_object_mut(), error.facts.as_deref()) {
            for (key, value) in facts {
                data.entry(key.clone()).or_insert_with(|| value.clone());
            }
        }
        data
    }

    /// What a request of its own sends besides its items: the summarizer's
    /// instructions and tools, none on Responses.
    fn own_fixed(
        &self,
        family: agent_runtime::codec::Family,
        instructions: &str,
        tools: &serde_json::value::RawValue,
    ) -> Result<usize> {
        Ok(instructions.len()
            + match family {
                agent_runtime::codec::Family::Anthropic => tools.get().len(),
                agent_runtime::codec::Family::Responses => self.no_tools(family)?,
            })
    }

    /// The bytes of the empty tools a Responses summary sends.
    fn no_tools(&self, family: agent_runtime::codec::Family) -> Result<usize> {
        Ok(self
            .registry
            .encoded(family, false, &[], &Default::default(), &[], false)?
            .get()
            .len())
    }

    /// The thinking bytes a request of its own leaves out of the span.
    async fn span_thinking(&self, plan: &agent_runtime::store::CompactionPlan) -> Result<usize> {
        let ids = plan.ids.clone();
        Ok(self
            .store
            .read("thinking_of", move |db| db.thinking_of(&ids))
            .await?
            .iter()
            .map(|&bytes| bytes as usize)
            .sum())
    }

    /// The summarizer's request body: the previous summary, if any, then
    /// the span's items in store-read batches, with `digests` in place of
    /// their results, then the request to write. `stripped` is the span's
    /// thinking, which the body leaves out.
    async fn span_items(
        &self,
        plan: &agent_runtime::store::CompactionPlan,
        stripped: usize,
        digests: &Arc<[(i64, Bytes)]>,
    ) -> Result<Items> {
        let bot = self.bot.clone();
        let (family, refused) = self
            .store
            .op("inspect", move |db| {
                let record = db.inspect(&bot)?;
                Ok((record.family()?, record.thinking))
            })
            .await?;
        // A Responses bot's reasoning a provider refused stays out of its
        // summary too, each item counted whole: read only for such a bot.
        let (strip, reasoning) = match family {
            agent_runtime::codec::Family::Responses if refused != Strip::default() => {
                let ids = plan.ids.clone();
                let sizes = self
                    .store
                    .read("reasoning_of", move |db| db.reasoning_of(&ids, refused))
                    .await?;
                let bytes: usize = sizes.iter().map(|&bytes| bytes as usize).sum();
                (refused, Some(bytes))
            }
            _ => (Strip::from(i64::MAX), None),
        };
        let stripped = stripped + reasoning.unwrap_or(0);
        let (head, tail) = agent_runtime::store::CompactionPlan::frame(
            family,
            plan.previous_summary.as_deref(),
            plan.summary_bytes,
        )?;
        // Its bytes are the provider's to judge; its items are bounded.
        let total = own_items(family, plan)?.saturating_sub(stripped);
        if plan.ids.len() + 1 + usize::from(plan.previous_summary.is_some())
            > self.settings().context_items()
        {
            return fail("compaction_input_limit");
        }
        let (head, tail) = (Bytes::from(head), Bytes::from(tail));
        let (store, chunks): (_, Arc<[_]>) = (
            self.store.clone(),
            batches(&plan.ids, &plan.sizes, &plan.pictured).into(),
        );
        let pictures: i64 = plan.pictured.iter().map(|&bytes| i64::from(bytes)).sum();
        // Elided results go as the stubs the model last saw.
        let elided = plan.elided;
        let digests = digests.clone();
        Ok(Items::weighing(
            (total as i64 + pictures) as usize,
            total,
            move || {
                stream::iter([Ok(head.clone())])
                    .chain(item_chunks(
                        store.clone(),
                        chunks.clone(),
                        strip,
                        reasoning.is_some(),
                        elided,
                        Arc::from([]),
                        digests.clone(),
                        None,
                    ))
                    .chain(stream::iter([Ok(tail.clone())]))
                    .boxed()
            },
        ))
    }

    async fn rounds(
        &self,
        accounting: &mut Accounting,
        landed: &mut Option<Landed>,
    ) -> Result<Round> {
        accounting.restart(self.side.summary_ms.load(Relaxed));
        let (bot, turn) = (self.bot.clone(), self.turn);
        let (mut record, context) = self
            .store
            .read("context", move |db| db.running_context(&bot, turn))
            .await?;
        // A bot that names no fallback takes the person's for this turn's
        // model, as the daemon held them when the turn started.
        if record.fallback.is_none() {
            record.fallback = self.fallbacks.get(&context.model).map(str::to_owned);
        }
        self.settings.get_or_init(|| {
            let mut settings = self.with_one_lifetime(&record, &context.model);
            // A turn may run at its own speed, as at its own effort; what
            // it makes or runs takes this turn's too.
            if let Some(speed) = context.speed {
                settings.speed = Some(speed);
            }
            settings
        });
        {
            let mut rules = self.rules.lock().unwrap_or_else(|e| e.into_inner());
            if rules.is_none() {
                let policy = record.settings.rules.clone().unwrap_or_default();
                *rules = Some(Arc::new(agent_runtime::rules::Rules::new(policy)));
            }
        }
        // A turn may run at its own effort; everything after reads the record.
        record.own_effort = std::mem::replace(&mut record.effort, context.effort.clone());
        record.turn_budget = context.budget;
        record.output_schema = (context.output_schema.clone())
            .map(serde_json::value::RawValue::from_string)
            .transpose()
            .map_err(|_| Error::new("store_corrupt"))?;
        let (provider, model) = split_model(&context.model)?;
        let Some(provider) = self.providers.get(provider) else {
            let error = Error::with("provider_unavailable", provider);
            // A turn this daemon resumed at a model call without its
            // provider, set up again only by a restart, which tries it at
            // once: held there, keeping what its park kept. A park on a
            // call the model made has that call's continuation to keep,
            // which a park at a model call cannot, and a turn that starts
            // here was let in by a start that found the provider: those
            // end, as before.
            let Some(waiting) = (self.resumed.as_ref()).filter(|w| {
                w.paced_since_ms.is_some() && record.settings.holds(w.held_since_ms, now_ms())
            }) else {
                return Err(error);
            };
            if let Some(route) = &waiting.route {
                let _ = accounting.route.set(route.clone());
            }
            accounting.summary_retry_at = waiting.summary_retry_ms.unwrap_or(0);
            accounting.held_since = waiting.held_since_ms;
            accounting.call_fallback = waiting.fallback.clone();
            accounting.call_standard = waiting.standard;
            accounting.compaction = waiting.compaction;
            accounting.copied = waiting.copied.clone().filter(|_| waiting.compaction);
            accounting.resume_refusal(waiting);
            accounting.hold(&error, record.settings.hold_ms());
            return Ok(Round::Paced(accounting.parked_until));
        };
        // The daemon runs whatever provider set started it; the one thing a
        // conversation needs is that its provider speaks the bot's encoding.
        if provider.family() != record.family()? {
            return Err(Error::with(
                "provider_family_mismatch",
                context.model.as_str(),
            ));
        }
        // Persistent mode runs only on a model that serves it, as `create`
        // refuses it elsewhere, never quietly at the bot's own effort.
        if record.effort.as_deref() == Some(PERSISTENT) {
            provider.check_effort(model, PERSISTENT)?;
        }
        let shaped = shaped(provider, self.settings())?;
        let provider: &Provider = &shaped;
        self.window.get_or_init(|| {
            agent_runtime::provider::context_window(
                provider,
                &self.settings().context_windows,
                model,
            )
        });
        let workspace = PathBuf::from(&context.workspace);
        // What this turn's commands and children get.
        let environment = commands_environment(
            &record,
            &context.model,
            (&context.bot, context.bot_id),
            turn,
            (record.effort.as_deref(), self.settings().speed()),
            context.created_by.as_deref().zip(context.created_by_id),
        );
        let mut resume_window = false;
        // What a summary that parked had copied, for its retry to copy.
        let mut copied = None;
        if let Some(waiting) = &self.resumed {
            // The park did not end the turn, so neither does its route, nor
            // the wait for a summary's pool to reopen.
            if let Some(route) = &waiting.route {
                let _ = accounting.route.set(route.clone());
            }
            accounting.summary_retry_at = waiting.summary_retry_ms.unwrap_or(0);
            // A turn parked on a call the model made had replied; one parked
            // on its pool may have, before the call it parked at.
            accounting.answered = waiting.paced_since_ms.is_none() || {
                self.store
                    .read("turn_called", move |db| db.turn_called(turn))
                    .await?
            };
            // Only a pool park continues the same model call's retry budget.
            // A held turn's run of holds goes on until a call is answered.
            accounting.held_since = waiting.held_since_ms;
            if waiting.paced_since_ms.is_some() {
                accounting.call_attempts = waiting.call_attempts;
                accounting.call_spent_ms = waiting.call_spent_ms;
                accounting.call_fallback = waiting.fallback.clone();
                accounting.call_standard = waiting.standard;
                accounting.resume_refusal(waiting);
                // A 400's view counts as the window again, as before the park.
                if let Some(unproven) = &accounting.unproven {
                    record.sent = Some(unproven.sent);
                }
                resume_window = !waiting.compaction;
                copied = waiting.copied.clone().filter(|_| waiting.compaction);
                // A stop or a cut-off kept the calls that had not started:
                // they run first, as their round was announced.
                if !waiting.pending.is_empty() {
                    self.set_ruled(Some(Arc::new(waiting.rules())));
                    let ran = tokio::time::Instant::now();
                    let stop = self
                        .execute_calls(
                            waiting.pending.clone(),
                            (provider, model),
                            None,
                            &workspace,
                            &environment,
                            &record,
                            accounting.route.get().map(String::as_str),
                            accounting.summary_retry(),
                        )
                        .await;
                    accounting.ran_calls(ran, self.side.summary_ms.load(Relaxed));
                    self.set_ruled(None);
                    if let Some(stop) = stop? {
                        return Ok(stop.round());
                    }
                }
            } else {
                // A verdict park resumes at its gated call, which has not
                // started; an answer park first records the answer, and a
                // wait park the wait's result.
                if waiting.answer.is_some() {
                    if !waiting.answer_done {
                        let take = || {
                            let id = waiting.call_id.clone();
                            self.store
                                .op("answer_take", move |db| db.answer_take(turn, &id, now_ms()))
                        };
                        let outcome = match take().await? {
                            CallAnswer::Given(outcome) => Some(outcome),
                            // Woken by its client's yield or direct tool_finish in answer_call.
                            CallAnswer::Yielded | CallAnswer::Finished => None,
                            // Woken by a message for the turn while a step of
                            // the call waits on a gate: the call is lifted to
                            // the background, unless its answer came or its
                            // time ran out meanwhile, or its client is asked to
                            // yield it, which the wait below takes.
                            CallAnswer::Pending { gated: true, .. }
                                if self.lift.is_armed(Steerer::Anyone)
                                    && matches!(
                                        self.lift_call(&waiting.call_id, None, Vec::new()).await?,
                                        Lifting::Lifted(..)
                                    ) =>
                            {
                                None
                            }
                            // A message for the turn with no later gated call
                            // lapsed: the wait below has the call's client asked
                            // to yield it, or the call runs, its step past its
                            // gate by now, so the turn waits on for its answer
                            // and takes the message after.
                            CallAnswer::Pending { .. }
                                if self.lift.is_armed(Steerer::Anyone)
                                    && !self.lapsed().await? =>
                            {
                                let mut rest = waiting.pending.clone().into_iter();
                                let (route, retry) =
                                    (accounting.route.get(), accounting.summary_retry());
                                match self
                                    .await_answer(
                                        &waiting.call_id,
                                        &mut rest,
                                        route.map(String::as_str),
                                        retry,
                                        None,
                                    )
                                    .await?
                                {
                                    ControlFlow::Continue(outcome) => outcome,
                                    ControlFlow::Break(stop) => return Ok(stop.round()),
                                }
                            }
                            // Woken by a later gated call's lapse, which ends
                            // the turn: the call ends unanswered, unless its
                            // answer came meanwhile.
                            CallAnswer::Pending { .. } => match take().await? {
                                CallAnswer::Given(outcome) => Some(outcome),
                                CallAnswer::Yielded | CallAnswer::Finished => None,
                                CallAnswer::Pending { .. } => Some(unserved(
                                    "a later call's gate lapsed before the answer".into(),
                                )),
                            },
                        };
                        if let Some(outcome) = outcome {
                            let id = waiting.call_id.clone();
                            self.store
                                .op("tool_finish", move |db| db.tool_finish(turn, &id, &outcome))
                                .await?;
                        }
                    }
                } else if waiting.poll {
                    // A terminal poll reads what the terminal wrote while
                    // the turn was parked, or how it ended; a restart ended
                    // it, so it no longer runs.
                    let results = self
                        .handles
                        .take_settled(&self.store, turn, &waiting.handles)
                        .await;
                    let ended = results.values().next().cloned();
                    let handle = match waiting.handles.first().map(|h| Handle::parse(h)) {
                        Some(Ok(Handle::Process(id))) => id,
                        _ => return fail("invalid_handle"),
                    };
                    let outcome =
                        match self
                            .registry
                            .poll_end(record.bot_id, handle, ended.as_deref())
                        {
                            Ok(outcome) => outcome,
                            Err(error) => failure(error),
                        };
                    let seen = Self::seen(handle, &outcome);
                    let id = waiting.call_id.clone();
                    self.store
                        .op("tool_finish", move |db| {
                            let finished = db.tool_finish(turn, &id, &outcome)?;
                            if let Some(seen) = seen {
                                db.saw_end(seen)?;
                            }
                            Ok(finished)
                        })
                        .await?;
                } else if !waiting.approval && !waiting.load {
                    // A later call's lapse can wake the wait before its
                    // handles resolve: those are reported pending, as the
                    // wait's own timeout reports them.
                    let results = self
                        .handles
                        .take_settled(&self.store, turn, &waiting.handles)
                        .await;
                    // Background commands whose results this wait hands over.
                    let delivered: Vec<i64> = results
                        .iter()
                        .filter(|(_, result)| result["pending"] != true)
                        .filter_map(|(handle, _)| match Handle::parse(handle) {
                            Ok(Handle::Process(id)) => Some(id),
                            _ => None,
                        })
                        .collect();
                    // Ended early by a steer: the steer comes next, and
                    // the pending handles stay valid for another wait.
                    let steered = results.values().any(|result| result["pending"] == true) && {
                        let bot = self.bot.clone();
                        self.store
                            .read("joining_steer", move |db| db.joining_steer(&bot))
                            .await
                            .unwrap_or(false)
                    };
                    let metrics = waited_metrics(
                        &waiting.handles,
                        &results,
                        waiting.any,
                        steered,
                        waiting.ends,
                    );
                    let mut results = for_model(results);
                    // Pictures run to megabytes, and a result another
                    // waiter shares is copied to take them: off the
                    // runtime thread.
                    let parts = match results.values().any(|r| r.get("parts").is_some()) {
                        false => Vec::new(),
                        true => {
                            let (taken, parts) = tokio::task::spawn_blocking(move || {
                                let parts = pictures_of(&mut results);
                                (results, parts)
                            })
                            .await
                            .map_err(|_| Error::new("turn_task_failed"))?;
                            results = taken;
                            parts?
                        }
                    };
                    let mut result = wait_result(results);
                    if steered {
                        result["steered"] = json!(true);
                    }
                    let mut outcome = Outcome::text(result.to_string());
                    outcome.parts = parts;
                    outcome.metrics = Some(metrics);
                    let id = waiting.call_id.clone();
                    self.store
                        .op("tool_finish", move |db| {
                            let (item, entry) = db.tool_finish(turn, &id, &outcome)?;
                            if let Some(node) = entry["data"]["node"].as_i64()
                                && !delivered.is_empty()
                            {
                                db.delivered(node, &delivered)?;
                            }
                            Ok((item, entry))
                        })
                        .await?;
                }
                // Calls that followed in the same model response, run as
                // their round was announced, whatever the rules say now.
                self.set_ruled(Some(Arc::new(waiting.rules())));
                let ran = tokio::time::Instant::now();
                let stop = self
                    .execute_calls(
                        waiting.pending.clone(),
                        (provider, model),
                        None,
                        &workspace,
                        &environment,
                        &record,
                        accounting.route.get().map(String::as_str),
                        accounting.summary_retry(),
                    )
                    .await;
                accounting.ran_calls(ran, self.side.summary_ms.load(Relaxed));
                self.set_ruled(None);
                if let Some(stop) = stop? {
                    return Ok(stop.round());
                }
            }
        }
        let mut model_rounds = context.model_rounds;
        let called = context.model.as_str();
        // The model a summary written as the turn ends finds the cache on.
        let on_model = called;
        // This bot's tools, encoded once per distinct selection and shared.
        let tools = self.registry.encoded(
            provider.family(),
            provider.grammars(),
            &record.offered(),
            &record.declared,
            &record.declared_hidden(),
            record.sandboxed(),
        )?;
        // A stub names the `read` call that returns its result, so only a
        // bot whose model can make that call elides.
        let elides = record.follows_stubs();
        // How a steer stayed queued for lack of room, while one still is.
        let mut capped = None;
        // Whether a call went without tool calls for a budget: the next
        // that finds it spent ends the turn.
        let mut wrapped = false;
        // A steer let in against the whole budget goes to the model before
        // any summary, so no summary spends the round or the budget it went
        // in for; the boundary after that call summarizes as usual.
        let mut steer_first = false;
        // The view this task's last call sent, for a summary to copy.
        let mut last: Option<LastCall> = None;
        // Replies in a row the model's own output cap cut short, kept on
        // the turn so a park or a restart counts on.
        let mut drops = context.drops;
        // A restart after the commit that kept the `max_drops`th in a row,
        // before the turn ended on it, ends it now, as it would have.
        if drops >= self.settings().max_drops() {
            let detail = match provider.family() {
                agent_runtime::codec::Family::Anthropic => "max_tokens",
                agent_runtime::codec::Family::Responses => "max_output_tokens",
            };
            return Err(
                Error::with("provider_incomplete", detail).facts(json!({"limit":"max_tokens"}))
            );
        }
        // Whether this task has made a call, whose cache a summary beside
        // the next one reads.
        let mut sent_here = false;
        // A summary planned at this boundary to run beside its call.
        let mut beside: Option<Beside<'_>>;
        // Until this task calls or changes the view, the view is taken as
        // the bot's call before a new prompt or a wait sent it, through
        // its newest boundary, and its cache as still held, when that call
        // was on this turn's model: this turn's own before a wait, unless
        // a summary or elision rewrote the view after it, else the
        // previous turn's. Claude also keeps a history's cache only at
        // the effort that wrote it, unless the model takes a change of
        // effort inside the conversation: then every call keeps the bot's.
        let marked = record.own_effort.is_some() && provider.takes_effort_marks(model);
        let persistent = provider.takes_persistent(model);
        self.marking.get_or_init(|| Marking {
            own: record.own_effort.as_deref().map(Box::from),
            levels: provider.efforts(model),
            efforts: marked,
            persistent,
        });
        let mut inherited = context.view_sent.unwrap_or_else(|| {
            context
                .previous_call
                .as_ref()
                .is_some_and(|(model, effort)| {
                    model == called
                        && (provider.family() != agent_runtime::codec::Family::Anthropic
                            || marked
                            || *effort == record.effort)
                })
        });
        // Whether the round that just ran may have ended the turn: one with
        // a call whose result can carry the end mark, or one a resumed turn
        // finished, which the store says.
        let mut check_end = self.resumed.is_some();
        // The round ended the turn but for a steer that joined meanwhile:
        // it ends still unless that steer goes in before the next call.
        let mut ends_unless_steered = false;
        loop {
            // A round whose every result carried the end mark ends the turn
            // here, as a reply that called nothing does, with no other model
            // call, as Pi's `terminate` does; a steer that joined meanwhile
            // still gets its round.
            if std::mem::take(&mut check_end) {
                match self.ended_by_calls(&record, model_rounds).await? {
                    RoundEnd::On => {}
                    RoundEnd::Ends => return Ok(Round::Finished),
                    RoundEnd::UnlessSteered => ends_unless_steered = true,
                }
            }
            if model_rounds >= self.settings().max_rounds() {
                break;
            }
            // A stopping daemon starts no call: the turn parks here, every
            // result so far committed, and the next start continues it.
            if self.stopping.load(Relaxed) {
                return Ok(Round::Drained);
            }
            // Rules given while the turn runs rule this round's calls on,
            // and the folders given are read again from it.
            self.take_given_rules();
            let given = self
                .given_readable
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(readable) = given {
                record.settings.readable = readable;
            }
            // One planned at a boundary that started over has not run.
            beside = None;
            // The budget is checked before each call. One the turn has
            // called under ends on a call without tool calls, so it reports
            // what it did: that call may overshoot.
            if let Some(error) = record
                .exhausted()
                .filter(|_| !wraps_up(model_rounds, wrapped))
            {
                return Err(error);
            }
            // Past the threshold, the older turns are summarized before this
            // call, with the summarizer's own call paced and billed like any.
            // Resume the parked call, not the whole boundary. In particular,
            // an exhausted summary must not start over when the ordinary call
            // parks on the same pool. A later model round may compact again.
            let resuming = std::mem::take(&mut resume_window);
            // A summary that parked copies again what it copied.
            if let Some(call) = copied.take() {
                last = Some(call.into());
            }
            let output_bytes = provider.output_byte_estimate(model);
            let budget = self.soft_bytes(&record, record.instructions.len() + tools.get().len());
            self.estimate_from(&record, tools.get().len());
            let mut made_room = false;
            let mut context = match self
                .context(
                    self.settings().context_bytes(),
                    self.settings().context_items(),
                    self.settings().context_bytes() * 2 / 3,
                )
                .await
            {
                Ok(context) => context,
                // A summary on its way is what makes room.
                Err(error)
                    if error.code == "context_limit"
                        && self.settle_ahead(&mut record, true).await? =>
                {
                    (last, inherited, resume_window) = (None, false, resuming);
                    continue;
                }
                Err(error) if error.code == "context_limit" => match self
                    .overflow(
                        &mut record,
                        &mut model_rounds,
                        turn,
                        accounting,
                        &tools,
                        elides,
                        (&mut last, called),
                    )
                    .await?
                {
                    Overflow::Fits(context) => {
                        (made_room, inherited) = (true, false);
                        *context
                    }
                    Overflow::Parked(until) => return Ok(Round::Paced(until)),
                    Overflow::Stuck => return Err(self.unsent(error).await?),
                },
                Err(error) => return Err(error),
            };
            // The view usually sends what the last call sent ahead of its
            // window; while it does, the two share those bytes.
            if let Some((ahead, _)) = last.as_ref().and_then(|last| last.ahead.as_ref())
                && *ahead == context.prefix.bytes
            {
                context.prefix.bytes = ahead.clone();
            }
            // The summary the bot's last turn started as it ended goes in
            // once it lands. This boundary waits for it only when the view
            // cannot go on without one, or a client asked for one; while it
            // runs, this task starts no summary of its own.
            if !resuming && self.ahead.is_some() {
                let requested = record.compaction_requested || self.compact.load(Relaxed);
                let pending = accounting.full.as_ref().is_some_and(|(_, room)| !room);
                let wait = self.ahead_pending()
                    && (requested
                        || self
                            .due(
                                &record,
                                &tools,
                                (context.pressure(), context.prefix_usage()),
                                output_bytes,
                                (false, false, pending),
                            )
                            .is_some_and(|due| !due.fits));
                if self.settle_ahead(&mut record, wait).await? {
                    if let Some((_, room)) = &mut accounting.full {
                        *room = true;
                    }
                    if requested {
                        self.take_request(&mut record).await?;
                    }
                    if capped.is_some() {
                        self.steers.store(true, Relaxed);
                    }
                    (last, inherited, resume_window) = (None, false, resuming);
                    continue;
                }
            }
            // Steers go in before this call, measured against what this
            // view must send ahead of the turn: its summary, pinned context,
            // and notes, a note a tool wrote this round included, but not
            // the previews of omitted turns, which yield. One that goes in
            // sends the view back through the overflow, elision, and
            // compaction steps. It is measured against three quarters of
            // the budget, so those steps can make it room first.
            if self
                .absorb(&context.prefix, &mut capped, false, true)
                .await?
            {
                (resume_window, ends_unless_steered) = (resuming, false);
                continue;
            }
            // A summary copies the view a call sent, from before this
            // boundary's stubs.
            if elides
                && !resuming
                && self.elision_due(&context, output_bytes, budget)
                && self
                    .elide(context.prefix.bytes.len(), false, budget)
                    .await?
            {
                made_room = true;
                let elided = self
                    .context(
                        self.settings().context_bytes(),
                        self.settings().context_items(),
                        self.settings().context_bytes() * 2 / 3,
                    )
                    .await?;
                let sent = std::mem::replace(&mut context, elided);
                if std::mem::take(&mut inherited) && last.is_none() {
                    last = LastCall::of(&sent, false);
                }
            }
            // So do pictures past what a request takes, for any bot: their
            // stubs name no tool.
            if !resuming && context.overpictured() && self.elide_pictures().await? {
                made_room = true;
                let elided = self
                    .context(
                        self.settings().context_bytes(),
                        self.settings().context_items(),
                        self.settings().context_bytes() * 2 / 3,
                    )
                    .await?;
                let sent = std::mem::replace(&mut context, elided);
                if std::mem::take(&mut inherited) && last.is_none() {
                    last = LastCall::of(&sent, false);
                }
            }
            if !resuming && !std::mem::take(&mut steer_first) && !self.ahead_pending() {
                // A client's request stays recorded until its summary ends:
                // one that parks finds it again as the turn resumes.
                let requested = std::mem::take(&mut record.compaction_requested)
                    | self.compact.swap(false, Relaxed);
                let pending = accounting.full.as_ref().is_some_and(|(_, room)| !room);
                // Only behind a call this task made, whose cache the next
                // call reads: at a turn's start, or as a turn resumes, the
                // cache may have lapsed, and a summary first keeps that call
                // small.
                match self
                    .compact_if_due(
                        &mut record,
                        &mut model_rounds,
                        turn,
                        accounting,
                        &tools,
                        &mut context,
                        (last.as_ref(), inherited, called),
                        output_bytes,
                        sent_here.then_some(&mut beside),
                        (requested, pending),
                    )
                    .await?
                {
                    Compaction::Parked(parked) => return Ok(Round::Paced(parked)),
                    compaction => {
                        if requested {
                            let bot = self.bot.clone();
                            self.store
                                .op("request_compaction", move |db| {
                                    db.request_compaction(&bot, None, false)
                                })
                                .await?;
                        }
                        if let Compaction::Done = compaction {
                            made_room = true;
                            (last, inherited) = (None, false);
                        }
                    }
                }
            }
            // A view the provider refused as past the window goes once more
            // only when this boundary made it room; with none to make, the
            // turn ends on the refusal.
            if let Some((error, room)) = accounting.full.take() {
                if !(room || made_room) {
                    return Err(error);
                }
                accounting.refilled = true;
            }
            // A steer the turn had no room for is tried again once elision
            // or a summary makes some, and so is one that arrived while this
            // boundary summarized. Past those steps a bot with a summarizer
            // measures it against the whole budget: when the turn's newest
            // round fills it, as one large result can, no summary makes
            // room, and the next round's summary can then take that round
            // behind the steer. Such a steer goes to the model next, before
            // this boundary's steps run again.
            if capped.is_some() && made_room {
                self.steers.store(true, Relaxed);
            }
            // A summary may have spent the last round or the budget; a steer
            // then stays queued rather than joining a turn that cannot call.
            let whole = self.summarizes(&record);
            if calls_left(&record, model_rounds)
                && self
                    .absorb(&context.prefix, &mut capped, whole, true)
                    .await?
            {
                (resume_window, steer_first, ends_unless_steered) = (resuming, whole, false);
                continue;
            }
            // A steer that stays queued gives the round that ended the turn
            // nothing to answer: the turn ends there, as a final reply's
            // does when its steer cannot join.
            if ends_unless_steered {
                return Ok(Round::Finished);
            }
            if let Some(error) = record
                .exhausted()
                .filter(|_| !wraps_up(model_rounds, wrapped))
            {
                return Err(error);
            }
            if model_rounds >= self.settings().max_rounds() {
                return fail("tool_round_limit");
            }
            // The view fits the budget alone but not beside what goes ahead
            // of it: the same forced recovery, then the steps again.
            let mut context = match self.fit_context(context, self.input_limit()).await {
                Ok(context) => context,
                Err(error)
                    if error.code == "context_limit"
                        && self.settle_ahead(&mut record, true).await? =>
                {
                    if capped.is_some() {
                        self.steers.store(true, Relaxed);
                    }
                    (last, inherited, resume_window) = (None, false, resuming);
                    continue;
                }
                Err(error) if error.code == "context_limit" => match self
                    .overflow(
                        &mut record,
                        &mut model_rounds,
                        turn,
                        accounting,
                        &tools,
                        elides,
                        (&mut last, called),
                    )
                    .await?
                {
                    Overflow::Fits(_) => {
                        inherited = false;
                        if capped.is_some() {
                            self.steers.store(true, Relaxed);
                        }
                        resume_window = resuming;
                        continue;
                    }
                    Overflow::Parked(until) => return Ok(Round::Paced(until)),
                    Overflow::Stuck => return Err(self.unsent(error).await?),
                },
                Err(error) => return Err(error),
            };
            // Nor after this boundary's own steps: a summary that ran
            // while the stop began is kept, and its call does not start.
            if self.stopping.load(Relaxed) {
                return Ok(Round::Drained);
            }
            self.bind_thinking(&mut record, &mut context, &tools, (provider, model))
                .await?;
            // This call's view replaces the last one's, which goes before
            // the call streams.
            drop(last.take());
            inherited = false;
            // A summary planned at this boundary runs beside the call.
            let running = beside.take();
            // The call and its retries count from what is left after the
            // summary's share: its two rounds and the tokens it holds.
            let held = running
                .as_ref()
                .map(|_| (2, std::mem::take(&mut accounting.summary_held)));
            if let Some((rounds, share)) = held {
                model_rounds += rounds;
                record.add(share);
            }
            // So does the share of a summary the bot's last turn started
            // and this turn has not installed, against the bot's caps.
            let behind = self.ahead_share();
            if let Some(share) = behind {
                hold_for_bot(&mut record, share, true);
            }
            // The round limit's last call goes with the tools shown but no
            // call allowed, so the turn ends on a reply rather than failing
            // with its work done and unreported; so does the call after one
            // that spent a budget.
            accounting.limit = match model_rounds + 1 < self.settings().max_rounds() {
                false => Some(Limit::Rounds),
                true => budget_reached(&record),
            };
            if let Some(limit) = accounting.limit {
                wrapped |= limit != Limit::Rounds;
                self.withheld(turn, limit).await?;
            }
            let tool_calls = accounting.limit.is_none();
            let called = {
                let call = self.call(
                    provider,
                    model,
                    &tools,
                    &context,
                    tool_calls,
                    &mut record,
                    &mut model_rounds,
                    turn,
                    accounting,
                );
                match running {
                    None => (call.await, None),
                    Some(mut summary) => {
                        tokio::pin!(call);
                        tokio::select! {
                            biased;
                            called = &mut call => (called, Some(summary)),
                            // It waits outside the rounds once landed, so
                            // an interrupt still installs it.
                            done = summary.as_mut() => {
                                *landed = Some(done);
                                (call.await, None)
                            }
                        }
                    }
                }
            };
            let (called, running) = called;
            if let Some((rounds, share)) = held {
                model_rounds -= rounds;
                record.take_back(share);
            }
            if let Some(share) = behind {
                hold_for_bot(&mut record, share, false);
            }
            // A call that withheld its replayed thinking recorded that on
            // the bot; the context keeps what it sent.
            if context.window.as_ref().is_some_and(|w| !w.ids.is_empty()) {
                context.thinking = record.thinking;
            }
            // A view the provider refused as past the model's window counts
            // as one that fills it, as Codex marks the window full: the
            // bot's token estimate takes this view's bytes for the whole
            // window, so this turn's next boundary and the bot's next
            // turn summarize before calling. A view refused with a 400
            // alone (`unaccepted`) counts so for this turn only, until a
            // call after it is accepted; refused once more, its size was
            // not the cause, and the bot keeps what it knew before.
            let unaccepted = std::mem::take(&mut accounting.unaccepted);
            if unaccepted && accounting.refilled {
                if let Some(unproven) = accounting.unproven.take() {
                    record.sent = unproven.before;
                    self.estimate_from(&record, tools.get().len());
                }
            } else if let Err(error) = &called
                && (error.code == agent_runtime::provider::CONTEXT_FULL || unaccepted)
            {
                let bytes = context.usage().bytes + record.instructions.len() + tools.get().len();
                let window = self.window.get().copied().unwrap_or(200_000);
                if unaccepted {
                    accounting.unproven = Some(agent_runtime::store::Unproven {
                        sent: (bytes as u64, window),
                        before: record.sent,
                    });
                }
                record.sent = Some((bytes as u64, window));
                self.estimate_from(&record, tools.get().len());
                // Said as a retry when the turn goes on to make room.
                let retry = (!accounting.refilled).then(|| {
                    json!({"attempt":1,"error":error.code,"detail":error.detail,
                        "delay_ms":0,"parked":false,"compact":true})
                });
                let name = self.bot.clone();
                self.store
                    .op("context_full", move |db| {
                        if !unaccepted {
                            db.record_sent(&name, bytes as u64, window)?;
                        }
                        match retry {
                            Some(retry) => db.retried(turn, retry),
                            None => Ok(()),
                        }
                    })
                    .await?;
            }
            let mut response = match called {
                Ok(Some(response)) => {
                    // Replies the output cap cut in a row, which the commit
                    // below keeps on the turn too.
                    drops = match response.cut {
                        Some(_) => drops + 1,
                        None => 0,
                    };
                    // Each call may go once more after a refusal.
                    accounting.refilled = false;
                    accounting.unproven = None;
                    response
                }
                // The view did not fit the model's window: summarized at the
                // next boundary, as Pi Durable compacts and asks once more.
                Err(error)
                    if (error.code == agent_runtime::provider::CONTEXT_FULL || unaccepted)
                        && !accounting.refilled =>
                {
                    let installed = self
                        .join_summary(
                            running,
                            landed,
                            Some(&mut record),
                            &mut model_rounds,
                            accounting,
                        )
                        .await?;
                    accounting.full = Some((error, installed));
                    continue;
                }
                // It lands before the turn parks or fails.
                called => {
                    let joined = self
                        .join_summary(
                            running,
                            landed,
                            Some(&mut record),
                            &mut model_rounds,
                            accounting,
                        )
                        .await;
                    called?;
                    joined?;
                    return Ok(Round::Paced(accounting.parked_until));
                }
            };
            sent_here = true;
            accounting.answered = true;
            model_rounds += 1;
            let (added, read_through) = response.usage.as_ref().map_or((0, None), |usage| {
                let (added, through) = added_input(&record, &context, &tools, usage);
                record.charge(usage, Charge::Round { added });
                (added, through)
            });
            let items = response.items;
            let reply = ContextUsage {
                bytes: items.iter().map(Bytes::len).sum(),
                items: items.len(),
            };
            // Read for each round that announces calls, so a link changed
            // since an earlier round is seen; the calls carry it from here.
            learn_links(&record, &mut response.calls, &workspace, true).await;
            let calls: Vec<ToolCall> = response.calls.clone();
            let usage = response.usage.clone();
            // What the view cost in tokens, for the token threshold. One
            // fallback's attempts each counted the input.
            let sent = usage
                .as_ref()
                .filter(|usage| usage.input_tokens > 0 && usage.models.len() <= 1)
                .map(|usage| {
                    let bytes =
                        context.usage().bytes + record.instructions.len() + tools.get().len();
                    (bytes as u64, usage.input_tokens)
                });
            record.sent = sent.or(record.sent);
            self.estimate_from(&record, tools.get().len());
            let name = self.bot.clone();
            let rules = self.rules();
            // A reply the output cap cut is kept, marked, and its calls
            // answered unrun (see `append_under`), as Pi keeps it.
            let cut = response.cut.take();
            let facts = (cut.as_ref())
                .map(|cut| Value::Object(cut.facts.as_deref().cloned().unwrap_or_default()));
            let gated = cut.is_none()
                && calls
                    .iter()
                    .any(|call| record.gated(call, &workspace, &rules));
            // Taken before the commit that stamps the gates' announcement,
            // so a gate's first lapse is never counted late.
            let planned = tokio::time::Instant::now();
            let limit = accounting.limit.take();
            wrapped |= limit.is_some_and(|limit| limit != Limit::Rounds);
            let appended_facts = facts.clone();
            // A cut reply that called nothing and does not end the turn is
            // told to the model in a note committed with it, so a restart
            // between the two never keeps the reply without the note. What
            // was kept beside the reply stays there: it can be as long as
            // the reply.
            let note = (facts.as_ref())
                .filter(|_| calls.is_empty() && drops < self.settings().max_drops())
                .map(|facts| {
                    let mut note = facts.clone();
                    if let Some(note) = note.as_object_mut() {
                        note.remove("arguments");
                        note.remove("thinking");
                    }
                    note
                });
            let noted = note.is_some();
            let append = self.store.op("append", move |db| {
                let append = |db: &mut Database| {
                    db.append_under(
                        turn,
                        items,
                        &calls,
                        usage.as_ref(),
                        &rules,
                        limit,
                        added,
                        appended_facts.as_ref(),
                    )
                };
                let entries = match &note {
                    None => append(db)?,
                    Some(note) => db.atomic(|db| {
                        let entries = append(db)?;
                        db.cut_note(turn, note)?;
                        Ok(entries)
                    })?,
                };
                if let Some((bytes, tokens)) = sent {
                    db.record_sent(&name, bytes, tokens)?;
                }
                Ok((entries, gated.then(|| (db.verdicts_for(turn), planned))))
            });
            // A summary still running keeps streaming while the call's
            // items commit; one that lands waits outside the rounds.
            let (appended, running) = match running {
                None => (append.await, None),
                Some(mut summary) => {
                    tokio::pin!(append);
                    tokio::select! {
                        biased;
                        appended = &mut append => (appended, Some(summary)),
                        done = summary.as_mut() => {
                            *landed = Some(done);
                            (append.await, None)
                        }
                    }
                }
            };
            let announced = match appended {
                Ok((entries, verdicts)) => {
                    let nodes: Vec<i64> = entries
                        .iter()
                        .filter(|entry| entry["event"] == "message")
                        .filter_map(|entry| entry["data"]["node"].as_i64())
                        .collect();
                    // Its history is read through its own items, or with
                    // none through what it sent, the head then: as the store
                    // recorded with its usage.
                    if response.usage.is_some() {
                        record.work.read = nodes
                            .iter()
                            .copied()
                            .max()
                            .or(read_through)
                            .or(record.work.read);
                    }
                    provider.recorded(&self.bot, &nodes);
                    verdicts
                }
                Err(error) => {
                    let charge = response.usage.as_ref().map_or(Charge::Aside, |usage| {
                        let (added, read) = added_input(&record, &context, &tools, usage);
                        Charge::Failed { added, read }
                    });
                    self.failed_usage(response.usage.clone(), charge).await?;
                    return Err(error);
                }
            };
            // The summary beside the call is installed after the call's
            // items and before its tools run. Its view replaces the one the
            // call sent, which a later summary no longer copies, and may
            // make a capped steer room.
            let installed = self
                .join_summary(
                    running,
                    landed,
                    Some(&mut record),
                    &mut model_rounds,
                    accounting,
                )
                .await?;
            if installed && capped.is_some() {
                self.steers.store(true, Relaxed);
            }
            // A cut reply: its calls were answered unrun as it was kept.
            // The cap cutting `max_drops` replies in a row ends the turn on
            // the last, each costing a whole reply's output; before then
            // one that called nothing was told to the model in the note
            // committed with it, which the next boundary takes, and the
            // turn goes on as after calls.
            if let Some(mut cut) = cut {
                // What was kept beside the reply stays there: it can be as
                // long as the reply.
                if let Some(facts) = cut.facts.as_deref_mut() {
                    facts.remove("arguments");
                    facts.remove("thinking");
                }
                if drops >= self.settings().max_drops() {
                    return Err(cut);
                }
                if noted {
                    self.steers.store(true, Relaxed);
                }
                last = if installed {
                    None
                } else {
                    LastCall::of(&context, true)
                };
                continue;
            }
            if installed && response.calls.is_empty() {
                // A steer that came during the call is weighed against the
                // view the summary left.
                context = match self
                    .context(
                        self.settings().context_bytes(),
                        self.settings().context_items(),
                        self.settings().context_bytes() * 2 / 3,
                    )
                    .await
                {
                    Ok(context) => context,
                    Err(error) if error.code == "context_limit" => return Ok(Round::Finished),
                    Err(error) => return Err(error),
                };
            }
            // A reply the provider paused partway through its own tools is
            // sent back as it is, and the provider resumes it.
            if response.calls.is_empty() && !response.paused {
                // A steer that arrived during the final call keeps the turn
                // going for one more round rather than ending it unheard,
                // when the budget and round limit allow one.
                let whole = self.summarizes(&record);
                if calls_left(&record, model_rounds)
                    && self
                        .absorb(&context.prefix, &mut capped, whole, false)
                        .await?
                {
                    last = if installed {
                        None
                    } else {
                        LastCall::of(&context, true)
                    };
                    steer_first = whole;
                    continue;
                }
                // Past the threshold with this reply, the next turn's
                // summary is written now, while this call's cache is warm,
                // and lands before that turn needs it. One that cannot be
                // planned leaves it to that turn, as before.
                if !installed {
                    let _ = self
                        .plan_after(
                            &record,
                            &tools,
                            &context,
                            on_model,
                            output_bytes,
                            reply,
                            (accounting.summary_retry_at, &accounting.route),
                        )
                        .await;
                }
                return Ok(Round::Finished);
            }
            let summary_retry = accounting.summary_retry();
            check_end = response
                .calls
                .iter()
                .any(|call| record.may_end_turn(&call.name));
            let ran = tokio::time::Instant::now();
            let stop = self
                .execute_calls(
                    response.calls,
                    (provider, model),
                    announced,
                    &workspace,
                    &environment,
                    &record,
                    accounting.route.get().map(String::as_str),
                    summary_retry,
                )
                .await;
            accounting.ran_calls(ran, self.side.summary_ms.load(Relaxed));
            if let Some(stop) = stop? {
                return Ok(stop.round());
            }
            // A summary installed after the call replaced the view it sent.
            last = if installed {
                None
            } else {
                LastCall::of(&context, true)
            };
        }
        fail("tool_round_limit")
    }

    /// Whether the round that just ran ends the turn: every result in it
    /// carried the end mark, as the store counted them, unless a steer
    /// joins that the turn has a call left for, which is let in at the
    /// boundary.
    async fn ended_by_calls(
        &self,
        record: &agent_runtime::store::Bot,
        model_rounds: usize,
    ) -> Result<RoundEnd> {
        let bot = self.bot.clone();
        let ended = self
            .store
            .read("round_ended", move |db| db.round_ended(&bot))
            .await?;
        Ok(match ended {
            None => RoundEnd::On,
            Some(true) if calls_left(record, model_rounds) => {
                self.steers.store(true, Relaxed);
                RoundEnd::UnlessSteered
            }
            Some(_) => RoundEnd::Ends,
        })
    }

    /// Whether a summary could take the rounds behind a steer admitted
    /// against the whole budget: the bot has compaction instructions and
    /// its summarizer is served here in the bot's family.
    fn summarizes(&self, record: &agent_runtime::store::Bot) -> bool {
        record.compaction_instructions.is_some()
            && split_model(&summarizer(record)).is_ok_and(|(name, _)| {
                self.providers
                    .get(name)
                    .is_some_and(|provider| record.family().is_ok_and(|f| provider.family() == f))
            })
    }

    /// The round boundary: queued steers become user items after everything
    /// recorded so far, while they fit beside what the view must send
    /// `ahead` of the turn; optional previews of omitted turns yield. The
    /// worker publishes each batch and answers the steers' waiters. One
    /// atomic read when nothing is waiting; the flag clears before the
    /// read, so a steer landing during it is seen next. A steer that stayed
    /// queued for lack of room is tried again once less goes ahead, a note
    /// cleared or shrunk, and once more against the `whole` budget when it
    /// stayed against three quarters. Returns whether any went in; `capped`
    /// holds how one stayed queued, and is left alone when nothing was
    /// tried.
    /// `attached` takes attached messages along with steers; a reply that
    /// called no tool takes steers alone, which an attached message must not
    /// turn into another round.
    async fn absorb(
        &self,
        ahead: &ContextPrefix,
        capped: &mut Option<Capped>,
        whole: bool,
        attached: bool,
    ) -> Result<bool> {
        let reserved = ahead.required;
        let retry = capped.is_some_and(|at| {
            reserved.bytes < at.ahead.bytes || reserved.items < at.ahead.items || whole && !at.whole
        });
        self.lift.clear();
        if !self.steers.swap(false, Relaxed) && !retry {
            return Ok(false);
        }
        let (mut steered, mut stayed) = (false, false);
        let (turn, bytes, items) = (
            self.turn,
            self.settings().context_bytes(),
            self.settings().context_items(),
        );
        let mut through = None;
        loop {
            let absorbed = self
                .store
                .op("absorb", move |db| {
                    db.absorb(turn, through, bytes, items, reserved, whole, attached)
                })
                .await?;
            through = absorbed.next_through;
            steered |= !absorbed.outcomes.is_empty();
            stayed |= absorbed.capped;
            // Attached messages this pass left out join the boundary after.
            if absorbed.attached_left {
                self.steers.store(true, Relaxed);
            }
            // Release the batch before loading another; new arrivals beyond
            // the initial snapshot wait for the next model-round boundary.
            if through.is_none() {
                break;
            }
        }
        *capped = stayed.then_some(Capped {
            ahead: reserved,
            whole,
        });
        Ok(steered)
    }

    /// The bot's fallback `reference` names, unsent and with no credit, when
    /// its provider is known and still speaks the bot's encoding.
    fn fallback(
        &self,
        record: &agent_runtime::store::Bot,
        reference: &str,
    ) -> Result<Option<Fallback>> {
        let (name, model) = split_model(reference)?;
        let Some(known) = self.providers.get(name) else {
            return Ok(None);
        };
        if known.family() != record.family()? {
            return Ok(None);
        }
        Ok(Some(Fallback {
            provider: Arc::new(shaped_other(known, self.settings())?.into_owned()),
            name: name.to_owned(),
            model: model.to_owned(),
            credit: None,
            pending: false,
        }))
    }

    /// One model call with retries. Each attempt streams the same immutable
    /// nodes and shares its prepared prefix; a
    /// refusal for pace holds the provider's pool rather than this turn.
    #[allow(clippy::too_many_arguments)]
    async fn call(
        &self,
        provider: &Provider,
        model: &str,
        tools: &serde_json::value::RawValue,
        context: &Context,
        tool_calls: bool,
        record: &mut agent_runtime::store::Bot,
        model_rounds: &mut usize,
        turn: i64,
        accounting: &mut Accounting,
    ) -> Result<Option<agent_runtime::provider::Completion>> {
        let instructions = record.instructions.clone();
        self.call_with(
            provider,
            model,
            &instructions,
            tools,
            Body::Window(context),
            tool_calls,
            record,
            model_rounds,
            turn,
            accounting,
        )
        .await
    }

    /// One model call with retries, pacing, and accounting: the turn's own
    /// request, or a compaction's request over a span of history. Without
    /// `tool_calls` the tools are shown but none may be called, which a
    /// span's request never allows.
    #[allow(clippy::too_many_arguments)]
    async fn call_with(
        &self,
        provider: &Provider,
        model: &str,
        instructions: &str,
        tools: &serde_json::value::RawValue,
        body: Body<'_>,
        tool_calls: bool,
        record: &mut agent_runtime::store::Bot,
        model_rounds: &mut usize,
        turn: i64,
        accounting: &mut Accounting,
    ) -> Result<Option<agent_runtime::provider::Completion>> {
        let summary = !matches!(body, Body::Window(_));
        accounting.compaction = summary;
        let started = std::time::Instant::now();
        // The daemon's own time before the turn's call: since its clock
        // began, less the calls it ran and the summaries that held the
        // turn. A summary's call counts its own preparing alone: the
        // turn's next call counts the time around it.
        let held_ms = self.side.summary_ms.load(Relaxed);
        let since = |(at, held): (tokio::time::Instant, u64)| {
            let held = std::time::Duration::from_millis(held_ms.saturating_sub(held));
            at.elapsed().saturating_sub(held)
        };
        let before = (accounting.since)
            .filter(|_| !summary)
            .map_or(std::time::Duration::ZERO, |(at, aside, held)| {
                since((at, held)).saturating_sub(aside)
            });
        let after_calls = (accounting.calls_ended)
            .filter(|_| !summary)
            .map_or(std::time::Duration::ZERO, since)
            .min(before);
        let mut attempt = std::mem::take(&mut accounting.call_attempts);
        let prior_spent =
            std::time::Duration::from_millis(std::mem::take(&mut accounting.call_spent_ms));
        let paced_before = accounting.totals().1;
        let cache_key = cache_key(self.identity, record.cache_bot(), body.own());
        // What ranks the provider's instances for this bot: its own cache's
        // key, so its summaries go where its calls do.
        let home = match body.own() {
            true => self::cache_key(self.identity, record.cache_bot(), false),
            false => cache_key.clone(),
        };
        // Replayed thinking a 400 may have come from, withheld from this
        // call's later attempts.
        let mut withheld = None;
        // The bot's fallback model, once a classifier declined this request:
        // it answers this request alone, and the next goes to the bot's model.
        // A call parked on the fallback's pool resumes there.
        let mut fallback = match std::mem::take(&mut accounting.call_fallback) {
            Some(parked) => self.fallback(record, &parked.model)?.map(|to| Fallback {
                credit: parked.credit,
                ..to
            }),
            None => None,
        };
        // A fallback the declined request could not go to, and why.
        let mut unusable = None;
        let mut tool_calls = tool_calls;
        // A budget a failed attempt spent, said once its retry goes.
        let mut announce = None;
        // Whether this call fell back to standard speed once a faster tier
        // it asked for cooled down, which its later attempts keep, a park's
        // resume among them.
        let mut slowed = std::mem::take(&mut accounting.call_standard);
        // What tries that ended on a bound for the provider's silence
        // waited from their send: their bound limits them, not the budget.
        let mut silent = std::time::Duration::ZERO;
        loop {
            // This attempt's own time runs from here: its notices, its
            // items (a summary's read the store) and its send.
            let prepared = tokio::time::Instant::now();
            // A stopping daemon sends no request, first or retry, and the
            // turn parks as at a boundary.
            if self.stopping.load(Relaxed) {
                return Err(Error::new(SHUTDOWN));
            }
            if let Some(limit) = announce.take() {
                self.withheld(turn, limit).await?;
            }
            // A billed attempt that failed counts as a round: the retry that
            // is the turn's last allowed call goes without calls, as that
            // call would have.
            if tool_calls
                && matches!(body, Body::Window(_))
                && *model_rounds + 1 >= self.settings().max_rounds()
            {
                tool_calls = false;
                accounting.limit = Some(Limit::Rounds);
                self.withheld(turn, Limit::Rounds).await?;
            }
            // What a refused Responses bot's reasoning takes, read once
            // for the body and its chained tail alike.
            let (strip, reasoning) = match body {
                Body::Window(context) => {
                    let strip = withheld.unwrap_or(context.thinking);
                    (strip, self.reasoning(context.window.as_ref(), strip).await?)
                }
                Body::Copied(copy) => {
                    let reasoning = self.reasoning(Some(copy.window), copy.thinking).await?;
                    (copy.thinking, reasoning)
                }
                Body::Span(..) | Body::Digest(_) => (Strip::default(), None),
            };
            // The call's own provider and model, and where this attempt goes.
            let (own_provider, own_model) = (provider, model);
            let target = (fallback.as_ref()).map(|to| (to.provider.clone(), to.model.clone()));
            let (provider, model) = match &target {
                Some((to, model)) => (to.as_ref(), model.as_str()),
                None => (provider, model),
            };
            // A call that fell back to standard picks its instance by the
            // standard pools, where it goes.
            let standard_head;
            let provider = match slowed && provider.speed_for(model).is_some() {
                true => {
                    standard_head = provider.at_standard();
                    &standard_head
                }
                false => provider,
            };
            // The provider's instance the bot's calls go to now, which
            // clients hear of when it is not the one its last call went to.
            let (picked, moved) = provider.instance(&self.bot, &home, model);
            let provider = &*picked;
            if let Some(moved) = moved {
                self.hub
                    .live(
                        &self.bot,
                        json!({"event":"instance_changed","bot":self.bot,"turn":turn,
                            "durable":false,"from":moved.from,"to":moved.to,"error":moved.error}),
                    )
                    .await?;
            }
            // A faster tier capacity refused lately is left alone until it
            // cools down, and a call that fell back stays at standard: it
            // goes at standard, the bot's speed kept.
            let cooled = (slowed && provider.speed_for(model).is_some())
                || provider.cooling(model).is_some();
            let standard;
            let provider = match cooled {
                true => {
                    standard = provider.at_standard();
                    &standard
                }
                false => provider,
            };
            // The faster tier this attempt asks for, if any.
            let faster = provider.speed_for(model);
            // A model that takes a change of effort inside the conversation
            // keeps the bot's own on the request, and its cache with it;
            // each turn at another effort says so where it starts.
            let window = match body {
                Body::Window(context) => context.window.as_ref(),
                Body::Copied(copy) => Some(copy.window),
                Body::Span(..) | Body::Digest(_) => None,
            };
            // Only where the window kept room for them: on the turn's own
            // model, and on a fallback when the turn's model takes them too.
            let marking = self.marking.get();
            let (marked, persistent) = marking.map_or((false, false), |marking| {
                (
                    marking.efforts && provider.takes_effort_marks(model),
                    marking.persistent && provider.takes_persistent(model),
                )
            });
            // A turn in persistent mode stays in it: a fallback that does
            // not serve the mode refuses the call rather than run it at
            // another effort. A summary is no turn: on a model that does
            // not serve the mode, it asks at that model's default.
            let effort = (record.effort.as_deref()).filter(|effort| {
                !summary || *effort != PERSISTENT || provider.takes_persistent(model)
            });
            if effort == Some(PERSISTENT) {
                provider.check_effort(model, PERSISTENT)?;
            }
            // Each level as this call's model takes it, a fallback's
            // included: one that does not take the bot's own effort runs
            // the turn at the turn's, with no marks over it.
            let levels = provider.efforts(model);
            let marked =
                marked && (record.own_effort.as_deref()).is_some_and(|own| levels.contains(&own));
            let own = (record.own_effort.as_deref()).filter(|_| marked && window.is_some());
            let mark = |level: &str| provider.effort_mark(level);
            // Whether the items hold marks of effort or persistent mode,
            // which a Claude request opts into; permissions need no opt-in.
            let mut effort_marked = false;
            let marks = match (window, marking) {
                (Some(window), Some(marking)) => {
                    let own = marking.own.as_deref();
                    let marks =
                        window_marks(window, own, levels, marked.then_some(&mark), persistent)?;
                    effort_marked = !marks.is_empty();
                    let mut marks: Vec<(i64, Bytes)> = with_permissions(window, marks)?
                        .into_iter()
                        .map(|(index, mark, _)| (window.ids[index], mark))
                        .collect();
                    marks.sort_unstable_by_key(|(id, _)| *id);
                    marks
                }
                _ => Vec::new(),
            };
            // A persistent turn's own call sends the time after the window,
            // and a fresh budget once one is due, as Codex records them
            // before each of its calls.
            let tail = match (body, marking) {
                (
                    Body::Window(Context {
                        window: Some(window),
                        ..
                    }),
                    Some(marking),
                ) if persistent => persistent_turn(window, marking.own.as_deref(), marking.levels)
                    .map(|started| persistent::tail(started, now_ms() as i64).into()),
                _ => None,
            }
            .unwrap_or_default();
            // On Claude, a breakpoint where the last call ended: the
            // window item before the newest the model wrote. The API looks
            // back only about 20 blocks from a breakpoint for a cached
            // prefix, so a round of many parallel calls would otherwise
            // leave the last call's cache out of reach and write it all
            // again (Anthropic's prompt-caching guide, read 2026-12-17).
            let anchor = match body {
                Body::Window(Context {
                    window: Some(window),
                    ..
                }) => provider.cache_mark(model).and_then(|mark| {
                    let newest = window.ids.binary_search(&record.work.read?).ok()?;
                    Some((window.ids[newest.checked_sub(1)?], mark))
                }),
                _ => None,
            };
            let items = match body {
                Body::Window(context) => self.items(
                    context,
                    strip,
                    reasoning.as_deref(),
                    &marks,
                    anchor.as_ref(),
                    &tail,
                ),
                Body::Copied(copy) => self.copied_items(copy, reasoning.as_deref(), &marks),
                Body::Span(plan, stripped, digests) => {
                    self.span_items(plan, stripped, digests).await?
                }
                Body::Digest(items) => {
                    let items = items.clone();
                    Items::new(items.len(), move || {
                        stream::iter([Ok(items.clone())]).boxed()
                    })
                }
            };
            accounting.begin(attempt > 0);
            // Deltas name their item past the last node the call sends, so
            // the numbers grow through the turn, and a call retried or
            // resumed streams its items again under the same ones.
            let after = match body {
                Body::Window(context) => (context.window.as_ref())
                    .and_then(|window| window.ids.last())
                    .map_or(0, |&node| node as u64),
                _ => 0,
            };
            // The turn's own calls, a summary before its call among them,
            // show how far the model is; one beside it does not.
            let sent = match accounting.beside {
                true => agent_runtime::provider::Sent::default(),
                false => agent_runtime::provider::Sent::watched(self.trace.progress.clone()),
            };
            let built = tokio::time::Instant::now();
            let call = provider.complete_accounted(
                    ModelRequest {
                        model,
                        instructions,
                        reasoning: own.or(effort),
                        tools,
                        allow_tool_calls: tool_calls && !body.own(),
                        // The turn's own reply; a summary is free text.
                        output_schema: record.output_schema.as_deref().filter(|_| !summary),
                        // A summary offers it too, so its request reads
                        // the cache the bot's calls write.
                        web_search: searches(record),
                        fallback_credit: fallback.as_ref().and_then(|to| to.credit.as_deref()),
                        effort_marks: own.is_some() && effort_marked,
                        // The turn's own call parks it on a full ramp, to
                        // be woken when a place frees; one beside it waits.
                        asker: match accounting.beside {
                            true => Asker::Beside,
                            false => Asker::Turn(self.bot.as_str(), self.turn, attempt),
                        },
                        cache_key: Some(&cache_key),
                        items,
                        // A summary beside the turn's call keeps off the
                        // bot's connection, which that call holds.
                        // A call with a tail (persistent mode's time) goes
                        // whole: continued, the server would keep each
                        // call's tail, which the window never holds.
                        chain: (!accounting.beside && tail.is_empty())
                            .then(|| self.chain(body, strip, reasoning.as_deref(), &marks)),
                        // A summary of its own goes off the turn's route; a
                        // copy follows it to the server that holds its cache.
                        route: (!body.own()).then_some(&accounting.route),
                        sent: Some(&sent),
                    },
                    |delta| {
                        let (kind, index, text) = match delta {
                            Delta::Text(index, text) => (if summary { "compaction_text_delta" } else { "text_delta" }, index, text),
                            Delta::Thinking(index, text) => (if summary { "compaction_thinking_delta" } else { "thinking_delta" }, index, text),
                        };
                        let item = after + index as u64 + 1;
                        async move {
                            for text in pieces(&text, DELTA_PIECE) {
                                self.hub
                                    .live(
                                        &self.bot,
                                        json!({"event":kind,"bot":self.bot,"turn":turn,"durable":false,"item":item,"text":text}),
                                    )
                                    .await?;
                            }
                            Ok(())
                        }
                    },
                    &mut accounting.report,
                );
            // A summary the output cap cut is no summary: it fails as
            // before, its usage spent as a failed call's.
            let result = call
                .await
                .and_then(|mut completion| match completion.cut.take() {
                    Some(cut) if summary => Err(cut),
                    cut => Ok(agent_runtime::provider::Completion { cut, ..completion }),
                });
            let wrote = sent.progress.end();
            // The daemon's clock runs again from the answer to the turn's
            // own call, whatever it was.
            if accounting.since.is_some() && !summary {
                accounting.restart(self.side.summary_ms.load(Relaxed));
            }
            if !summary && let Some(sent_at) = sent.get() {
                self.trace.note_sent(sent_at);
                self.trace.note_reply_end();
            }
            let sent_ms = sent.get().map_or(0, epoch_ms);
            // This attempt's own time up to its send, less its pacing.
            let preparing = (sent.get())
                .map(|at| at.saturating_duration_since(prepared))
                .unwrap_or_default()
                .saturating_sub(std::time::Duration::from_millis(accounting.report.paced_ms));
            let error = match result {
                Ok(mut completion) => {
                    if faster.is_some() {
                        provider.served_at_speed(model);
                    }
                    if let Some(to) = &fallback {
                        completion.usage = (completion.usage.take())
                            .map(|usage| priced_at(usage, &to.name, &to.model));
                        completion
                            .fallbacks
                            .push((Some(own_model.to_owned()), to.model.clone()));
                    }
                    if let Some(usage) = &mut completion.usage {
                        usage.sent_ms = sent_ms;
                        usage.context_window = self.window.get().copied().unwrap_or(0);
                        usage.instance = provider.instance_name().map(Into::into);
                        if let Some((took, began)) = sent.timing() {
                            let build = built.saturating_duration_since(prepared).min(preparing);
                            usage.model_ms = took.as_millis() as u64;
                            usage.first_token_ms = began.map_or(0, |b| b.as_millis() as u64);
                            usage.daemon_ms = (before + preparing).as_millis() as u64;
                            usage.after_calls_ms = after_calls.as_millis() as u64;
                            usage.build_ms = build.as_millis() as u64;
                            usage.send_ms = (preparing - build).as_millis() as u64;
                        }
                        self.tokens.add(usage);
                    }
                    for (from, to) in &completion.fallbacks {
                        // A classifier declined and the provider continued
                        // on another model; the usage event prices each.
                        self.hub
                            .live(
                                &self.bot,
                                json!({"event":"model_fallback","bot":self.bot,"turn":turn,
                                    "durable":false,"from":from,"to":to}),
                            )
                            .await?;
                    }
                    // The same body without the thinking was accepted, so
                    // later requests leave it out too.
                    if let (Body::Window(_), Some(strip)) = (body, withheld) {
                        // A Responses bot keeps no prefix: its reasoning is
                        // bound to none.
                        let prefix = record.thinking_prefix.unwrap_or_default();
                        let bot = self.bot.clone();
                        let elided = record.thinking_elided;
                        self.store
                            .op("set_thinking", move |db| {
                                db.set_thinking(&bot, prefix, strip, elided)
                            })
                            .await?;
                        record.thinking = strip;
                    }
                    if completion.thinking_dropped > 0 {
                        // The provider found history edited under replayed
                        // thinking; the runtime should never cause this.
                        self.hub
                            .live(
                                &self.bot,
                                json!({"event":"thinking_dropped","bot":self.bot,"turn":turn,
                                    "durable":false,"count":completion.thinking_dropped}),
                            )
                            .await?;
                    }
                    // An answer ends a run of holds.
                    accounting.held_since = None;
                    return Ok(Some(completion));
                }
                Err(mut error) => {
                    if let Some(wrote) = wrote.clone() {
                        error = noting(error, wrote);
                    }
                    // A refusal's credit is for the retry below, not the record.
                    let credit = error
                        .facts
                        .as_mut()
                        .and_then(|facts| facts.remove("fallback_credit_token"));
                    if error.facts.as_ref().is_some_and(|facts| facts.is_empty()) {
                        error.facts = None;
                    }
                    let credit = credit.and_then(|token| token.as_str().map(str::to_owned));
                    // A classifier declined: the bot's fallback model answers
                    // this request, on the same body, a summary's as a
                    // turn's, since a summary restates the work the
                    // classifier read. The refusal's credit
                    // prices the retry as if it had run there all along,
                    // when it goes to the endpoint that declined it.
                    if fallback.is_none()
                        && error.code == "provider_refusal"
                        && let Some(reference) = &record.fallback
                    {
                        let reference = reference.clone();
                        fallback = self.fallback(record, &reference)?.map(|to| Fallback {
                            credit: credit.filter(|_| to.provider.url() == own_provider.url()),
                            pending: true,
                            ..to
                        });
                        if fallback.is_none() {
                            let code = match self.providers.get(split_model(&reference)?.0) {
                                None => "provider_unavailable",
                                Some(_) => "provider_family_mismatch",
                            };
                            unusable = Some(json!({"model": reference, "error": code}));
                        }
                    }
                    error
                }
            };
            // What the fallback's own attempt billed is priced at its model.
            if let Some(to) = fallback.as_ref().filter(|to| !to.pending)
                && let Some(usage) = accounting.report.usage.take()
            {
                accounting.report.usage = Some(priced_at(usage, &to.name, &to.model));
            }
            let paced_ms = accounting.totals().1 - paced_before;
            if error.code == "provider_stream_stalled" {
                provider.stalled(model);
            }
            if silence(&error.code)
                && let Some(sent_at) = sent.get()
            {
                silent += sent_at.elapsed();
            }
            let spent = prior_spent
                + started
                    .elapsed()
                    .saturating_sub(std::time::Duration::from_millis(paced_ms) + silent);
            if let Some(block) = accounting.report.park_for {
                // No HTTP call took place. Keep its retry state without
                // incrementing attempts or cumulative dispatched retries.
                accounting.call_attempts = attempt;
                accounting.call_fallback = fallback.as_ref().map(Fallback::parked);
                accounting.call_standard = slowed;
                accounting.call_spent_ms = spent.as_millis() as u64;
                accounting.parked_until = now_ms() + block.as_millis() as u64;
                accounting.blocked = None;
                accounting.backing_off = None;
                return Ok(None);
            }
            // Whatever the provider billed for a failed attempt is still spent.
            let mut failed = Charge::Aside;
            if let Some(usage) = &mut accounting.report.usage {
                usage.sent_ms = sent_ms;
                usage.instance = provider.instance_name().map(Into::into);
                self.tokens.add(usage);
                *model_rounds += 1;
                let charge = match body {
                    Body::Window(context) => {
                        let (added, read) = added_input(record, context, tools, usage);
                        Charge::Failed { added, read }
                    }
                    _ => Charge::Aside,
                };
                record.charge(usage, charge);
                failed = charge;
            }
            let usage = accounting.report.usage.take();
            if summary {
                if let Some(usage) = usage {
                    let reference = summarizer(record);
                    let usage = priced_at(usage, split_model(&reference)?.0, model);
                    self.summary_usage(turn, Some(usage)).await?;
                }
            } else {
                self.failed_usage(usage, failed).await?;
            }
            let mut resend = false;
            let mut retry = json!({"thinking_withheld":true});
            if let Some(to) = fallback.as_mut().filter(|to| to.pending) {
                // Sent next on the fallback model.
                to.pending = false;
                resend = true;
                retry = json!({"fallback":format!("{}/{}", to.name, to.model)});
            } else if let Some(to) = (fallback.as_mut())
                .filter(|to| to.credit.is_some() && error.code == "provider_http_400")
            {
                // A credit the provider would not take: the same retry
                // without it, before anything else the 400 could be.
                to.credit = None;
                resend = true;
                retry = json!({"fallback_credit":false});
            } else if let Some(speed) = faster.filter(|_| capacity(&error.code))
                && let Some(cooldown) = provider.cool(
                    model,
                    (agent_runtime::provider::paced(&error.code))
                        .then(|| provider.blocked_for(model))
                        .flatten()
                        .or_else(|| asked(&error)),
                    |streak| backoff(streak, turn as u64),
                )
            {
                // Capacity refused the faster tier: the call goes again at
                // standard at once, and the tier cools down for the
                // provider's delay, else the ladder's.
                resend = true;
                slowed = true;
                retry = json!({"speed":"standard","cooled":speed.name(),
                    "cooldown_ms":cooldown.as_millis() as u64});
            } else if agent_runtime::provider::closes(&error.code)
                && let Some(to) = provider.elsewhere(&home, model)
            {
                // The refusal closed this instance and another is open:
                // the call goes there at once.
                resend = true;
                retry = json!({"instance": to});
            } else if let Body::Window(context) = body
                && withheld.is_none()
                && !(accounting.refilled && accounting.unproven.is_some())
                && let Some(strip) = withhold_thinking(context, &error)
            {
                withheld = Some(strip);
                resend = true;
            }
            // A retry is another billable call: none once failed usage has
            // spent the bot's or turn's budget, or the rounds are used up.
            // The turn's own call goes once more without tool calls, as at a
            // boundary, so the turn reports what it did; one that went so
            // already is retried as it went.
            let window = matches!(body, Body::Window(_));
            let capped = match record.exhausted() {
                Some(_) if window && tool_calls => {
                    let limit = record.room().map_or(Limit::Budget, |(_, limit)| limit);
                    tool_calls = false;
                    accounting.limit = Some(limit);
                    announce = Some(limit);
                    None
                }
                Some(_) if window => None,
                exhausted => exhausted,
            };
            let capped = capped.or_else(|| {
                (*model_rounds >= self.settings().max_rounds())
                    .then(|| Error::new("tool_round_limit"))
            });
            attempt += 1;
            let paced = agent_runtime::provider::paced(&error.code);
            let cap = if paced {
                MAX_PACED_ATTEMPTS
            } else {
                MAX_ATTEMPTS
            };
            // Sent again at once, without the thinking or on the fallback
            // model, within the same attempt and time limits as any retry.
            if resend && capped.is_none() && attempt < cap && spent < RETRY_BUDGET {
                let mut data = json!({"attempt":attempt,"error":error.code,"detail":error.detail,
                    "delay_ms":0,"parked":false});
                if let (Some(data), Value::Object(retry)) = (data.as_object_mut(), retry) {
                    data.extend(retry);
                }
                self.retried(data, wrote).await?;
                continue;
            }
            // Final provider errors are kept.
            let error = match capped {
                Some(capped) if retryable(&error.code) || resend => capped,
                _ => error,
            };
            // Time spent waiting fairly in the pool is the fleet's, not this
            // call's; the budget counts only the attempts and their backoff.
            if !retryable(&error.code) || attempt >= cap || spent >= RETRY_BUDGET {
                // A cause a person can fix, or an outage that outlasted its
                // retries, holds the turn rather than ending it. A summary
                // fails as before: the turn's own call goes on, and holds
                // there if the cause outlasts it.
                if !summary
                    && record.settings.holds(accounting.held_since, now_ms())
                    && (held(&error.code) || retryable(&error.code))
                {
                    accounting.call_fallback = fallback.as_ref().map(Fallback::parked);
                    accounting.call_standard = slowed;
                    let at = accounting.hold(&error, record.settings.hold_ms());
                    self.retried(
                        json!({"attempt":attempt,"error":error.code,
                        "detail":error.detail,"delay_ms":at.saturating_sub(now_ms()),
                        "parked":true,"held":true}),
                        wrote,
                    )
                    .await?;
                    return Ok(None);
                }
                // A refusal says the model it was sent to again, or none.
                let mut error = error;
                if error.code == "provider_refusal" {
                    let tried = fallback
                        .as_ref()
                        .map(|to| format!("{}/{}", to.name, to.model));
                    let facts = error.facts.get_or_insert_default();
                    facts.insert("fallback".into(), json!(tried));
                    // One it could not go to says so, not nothing.
                    if let Some(unusable) = unusable.take() {
                        facts.insert("unused_fallback".into(), unusable);
                    }
                }
                // A 400 from the bot's own model with nothing left to send
                // without: the turn takes its view as one the model cannot
                // take.
                accounting.unaccepted = matches!(body, Body::Window(_))
                    && !resend
                    && fallback.is_none()
                    && error.code == "provider_http_400";
                return Err(error);
            }
            // A pool closed by a rate limit for a while, on every instance
            // of the provider, is not this turn's to wait out with a live
            // task and an active slot: park durably and let the service
            // retry when the first block lifts. The retry is
            // announced now and counted only when dispatched. Its call-local
            // budget survives the park independently of cumulative totals.
            let pool = paced
                .then(|| provider.closed_for(model))
                .flatten()
                .filter(|block| *block >= MIN_PARK);
            // A rate limit holds the pool, as do clustered overloads; a lone
            // overload backs off from half a second as the providers' SDKs
            // do, and other transient failures from a quarter, with a little
            // spread.
            let delay = match pool {
                Some(block) => block,
                None if paced && agent_runtime::provider::overload(&error.code) => {
                    backoff(attempt + 1, turn as u64)
                }
                None if paced => std::time::Duration::ZERO,
                None if matches!(
                    error.code.as_str(),
                    "provider_login_refreshed" | "provider_signature_expired"
                ) =>
                {
                    std::time::Duration::ZERO
                }
                None if error.code == "provider_stream_stalled" => {
                    backoff(attempt + STALL_START, turn as u64)
                }
                None => asked(&error).unwrap_or_else(|| backoff(attempt, turn as u64)),
            };
            // A backoff of a second or more parks too: an outage's retries
            // are not this turn's to sleep through with a live task and an
            // active slot. The backoff still counts toward the call's budget.
            let park = pool.or((delay >= BACKOFF_PARK).then_some(delay));
            self.retried(
                json!({"attempt":attempt,"error":error.code,"detail":error.detail,
                "delay_ms":delay.as_millis() as u64,"parked":park.is_some()}),
                wrote,
            )
            .await?;
            if let Some(block) = park {
                let backoff = if pool.is_some() {
                    std::time::Duration::ZERO
                } else {
                    block
                };
                accounting.call_attempts = attempt;
                accounting.call_spent_ms = (spent + backoff).as_millis() as u64;
                accounting.call_fallback = fallback.as_ref().map(Fallback::parked);
                accounting.call_standard = slowed;
                accounting.parked_until = now_ms() + block.as_millis() as u64;
                accounting.blocked = None;
                // A backoff's park says what it backs off from: a dropped
                // connection is not a rate limit.
                accounting.backing_off = pool.is_none().then(|| error.code.clone());
                return Ok(None);
            }
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
        }
    }

    /// Where this request sits in the bot's history, for a provider that can
    /// continue from the bot's previous response. A span has no window.
    /// Its tail strips as the body does: `strip`, and `reasoning` as for
    /// [`Self::items`].
    fn chain<'a>(
        &'a self,
        body: Body<'a>,
        strip: Strip,
        reasoning: Option<&'a [u32]>,
        marks: &'a [(i64, Bytes)],
    ) -> Chain<'a> {
        match body {
            Body::Window(Context {
                window: Some(window),
                prefix,
                thinking,
                ..
            }) => Chain {
                bot: &self.bot,
                window: Some((&prefix.bytes[..], window.elided, &window.ids[..])),
                tail: Box::new(move |skip| {
                    let span = Span {
                        ids: &window.ids[skip..],
                        sizes: &window.sizes[skip..],
                        thinking: &reasoning.unwrap_or(&window.thinking)[skip..],
                        pictured: &window.pictured[skip..],
                        elided: window.elided,
                        reasoning: reasoning.is_some(),
                        marks,
                        anchor: None,
                    };
                    let strip = if reasoning.is_some() {
                        strip
                    } else {
                        *thinking
                    };
                    self.window_items(Bytes::new(), span, strip, Bytes::new())
                }),
            },
            _ => Chain {
                bot: &self.bot,
                window: None,
                tail: Box::new(|_| Items::empty()),
            },
        }
    }

    /// Say live that the call goes without tool calls, and the limit why.
    async fn withheld(&self, turn: i64, limit: Limit) -> Result<()> {
        let reason = match limit {
            Limit::Rounds => "tool_round_limit",
            limit => limit.as_str(),
        };
        self.hub
            .live(
                &self.bot,
                json!({"event":"tool_calls_withheld","bot":self.bot,"turn":turn,
                    "durable":false,"reason":reason}),
            )
            .await
    }

    /// Record a retry as the turn's event, so it outlives the live stream,
    /// with what the failed try `wrote` ([`Progress::end`]).
    async fn retried(&self, mut data: Value, wrote: Option<Value>) -> Result<()> {
        if let (Some(data), Some(Value::Object(wrote))) = (data.as_object_mut(), wrote) {
            data.extend(wrote);
        }
        let (turn, ended) = (self.turn, self.tailing.load(Relaxed));
        self.store
            .op("retried", move |db| match ended {
                false => db.retried(turn, data),
                true => db.retried_after(turn, data),
            })
            .await
    }

    /// Charge a summarizer's response, to the turn running it or, for one
    /// started as this turn ended, to this turn after it.
    async fn summary_usage(
        &self,
        turn: i64,
        usage: Option<agent_runtime::provider::Usage>,
    ) -> Result<()> {
        let ended = self.tailing.load(Relaxed);
        // Kept: a summary stopped while this waits for room still bills it.
        self.store
            .op_kept("compaction_usage", move |db| match ended {
                false => db.compaction_usage(turn, usage.as_ref()),
                true => db.compaction_usage_after(turn, usage.as_ref()),
            })
            .await
    }

    async fn failed_usage(
        &self,
        usage: Option<agent_runtime::provider::Usage>,
        charge: Charge,
    ) -> Result<()> {
        let (added, read) = match charge {
            Charge::Failed { added, read } => (added, read),
            _ => (0, None),
        };
        if let Some(usage) = usage {
            let turn = self.turn;
            self.store
                .op_kept("failed_usage", move |db| {
                    db.failed_usage(turn, &usage, added, read)
                })
                .await?;
        }
        Ok(())
    }

    /// Run a prepared tool. The outer error is the runtime's; the inner one
    /// is the tool's result. With `yielding`, its time to yield passing
    /// moves the run to the background instead, handed back unfinished,
    /// once the paired signal says it is running: a command still waiting
    /// for a process slot stays in line in the foreground.
    async fn run_tool<T, F: Future<Output = Result<T>>>(
        &self,
        run: F,
        yielding: Option<(oneshot::Receiver<()>, Option<u64>)>,
    ) -> Result<Ran<F, T>> {
        let mut run = Box::pin(run);
        let yielded = async {
            // A run that ends before it starts wins the race below.
            if let Some((running, yield_ms)) = yielding
                && running.await.is_ok()
            {
                yields(yield_ms).await
            } else {
                std::future::pending().await
            }
        };
        tokio::pin!(yielded);
        Ok(tokio::select! {
            biased;
            result = &mut run => Ran::Done(result),
            () = &mut yielded => Ran::Yielded(run),
        })
    }

    /// Run a round's calls in order. `announced` is set when this round
    /// announced gated calls, with the time its commit began: the first of
    /// them waits for a verdict before its first check, since none can be
    /// older than the announcement.
    #[allow(clippy::too_many_arguments)]
    async fn execute_calls(
        &self,
        calls: Vec<ToolCall>,
        (provider, model): (&Provider, &str),
        mut announced: Option<(Arc<Notify>, tokio::time::Instant)>,
        workspace: &std::path::Path,
        environment: &[(String, String)],
        record: &Bot,
        route: Option<&str>,
        summary_retry_ms: Option<u64>,
    ) -> Result<Option<Stop>> {
        let turn = self.turn;
        // A round resumed after a restart has not read them yet; one just
        // announced keeps what it read, so it runs as it was announced.
        let mut calls = calls;
        learn_links(record, &mut calls, workspace, false).await;
        let mut calls = calls.into_iter();
        while let Some(call) = calls.next() {
            // Nor any tool: the calls not yet started stay open when the
            // turn parks, and run when it goes on.
            if self.stopping.load(Relaxed) {
                return Ok(Some(Stop::Drained));
            }
            // Calls in a row that only read or run commands, none of them
            // gated, run together, as Codex runs them.
            let together = match self.parallel(record, &call, workspace) {
                Some(first)
                    if (calls.as_slice().first())
                        .is_some_and(|next| self.parallel(record, next, workspace).is_some()) =>
                {
                    let mut batch = vec![(call.clone(), first)];
                    for next in calls.as_slice() {
                        let Some(prepared) = self.parallel(record, next, workspace) else {
                            break;
                        };
                        batch.push((next.clone(), prepared));
                    }
                    Some(batch)
                }
                _ => None,
            };
            // A command the machine's load holds back waits for it parked,
            // before it, the calls it starts with, or those after start: a
            // batch is let in or held whole.
            let starting: Vec<&ToolCall> = match &together {
                Some(batch) => batch.iter().map(|(call, _)| call).collect(),
                None => vec![&call],
            };
            if let Some(held) =
                (starting.iter()).find(|call| self.load_holds(record, call, workspace))
                && let Some(stop) = self
                    .await_load(&held.call_id, &call, &calls, route, summary_retry_ms)
                    .await?
            {
                return Ok(Some(stop));
            }
            if let Some(batch) = together {
                // The batch's first is `call`; the rest leave the round now.
                for _ in 1..batch.len() {
                    calls.next();
                }
                self.execute_parallel(batch, record, workspace, environment)
                    .await?;
                continue;
            }
            // A tool failure is a result the model can act on. Only the
            // scheduler closing is a runtime failure. The bot's selection is
            // enforced here, not only by what the model was shown. Its
            // arguments are read first, before any gate, rule or sandbox
            // decides it: one its tool does not take fails at once, and no
            // gate holds it (`Bot::arguments`), so no one is asked about a
            // call that could never run.
            let prepared = if record.steps_only(&call.name) {
                Err(Error::with(
                    "tool_not_available",
                    format!("{}: callable only as a step of a script", call.name),
                ))
            } else if let Some(tool) = record.declared(&call.name) {
                agent_runtime::tools::check_declared(tool, &call.arguments)
                    .map(|()| Prepared::Declared(tool.result.clone()))
            } else if record.calls(&call.name) {
                self.registry.prepare(&call.name, &call.arguments)
            } else {
                Err(Error::with("tool_not_available", call.name.as_str()))
            };
            // One plan decides it, as it decides the same call beside others
            // or as a daemon step. An escape from a sandbox runs unconfined
            // only once a gate allowed it. A call a gate would hold back, of
            // a bot that never asks, is refused with no one asked, as Codex
            // refuses one under `never`; an escape its sandbox holds is
            // refused below, as one no gate holds. A call its sandbox
            // confines runs in it; one that can't be confined fails rather
            // than run unconfined. A command a rule allows runs unconfined,
            // as in Codex; one a rule asked about runs where it asked to,
            // once allowed.
            let mut plan = record.plan(&call, workspace, &self.ruled());
            // A tool kept for steps is no call the model may make: refused
            // below, with no one asked.
            if record.steps_only(&call.name) {
                (plan.gated, plan.unasked) = (false, false);
            }
            let (approved, confined, in_sandbox) = (plan.gated, plan.confined(), plan.in_sandbox());
            if plan.refused_unasked() {
                let refused = call.clone();
                self.store
                    .op("refuse_unasked", move |db| {
                        db.refuse_unasked(turn, &refused)
                    })
                    .await?;
                continue;
            }
            let mut answer_wait = None;
            if approved {
                match self
                    .approve(
                        &call,
                        &mut calls,
                        announced.take(),
                        record,
                        workspace,
                        in_sandbox,
                        route,
                        summary_retry_ms,
                    )
                    .await?
                {
                    Approval::Run => {}
                    Approval::Denied | Approval::Lifted => continue,
                    Approval::Stop(stop) => return Ok(Some(stop)),
                }
            } else {
                let started = call.clone();
                let ruled = plan.ruled();
                answer_wait = self
                    .store
                    .op("tool_start", move |db| {
                        let ev = db.tool_start(turn, &started, in_sandbox, ruled)?;
                        Ok(ev["data"]["expires_ms"]
                            .as_u64()
                            .map(|ms| db.answer_wait(turn, &started.call_id, ms)))
                    })
                    .await?;
            }
            // The command rules come next, as in Codex: a forbidden command
            // is refused, and one a rule asks about with no gate to ask is
            // refused too, as Codex refuses it under a policy that never
            // asks.
            let prepared = prepared.and_then(|prepared| match plan.ruled_out() {
                Some(error) => Err(error),
                None => Ok(prepared),
            });
            let mut sandbox = None;
            let prepared = match prepared {
                Ok(
                    Prepared::Shell { .. } | Prepared::Detach { .. } | Prepared::Terminal { .. },
                ) if plan.escapes() => Err(agent_runtime::tools::escalation_refused()),
                Ok(prepared) if confined => (self.sandbox(record, workspace).await)
                    .and_then(|policy| {
                        let daemon = self.registry.daemon();
                        Policy::for_call(policy, daemon, self.turn, &call.call_id)
                    })
                    .map(|policy| {
                        sandbox = policy;
                        prepared
                    }),
                // A sandboxed bot's read, which the daemon does outside any
                // sandbox, keeps out of the folders no sandboxed bot reads.
                Ok(prepared @ Prepared::Read { .. }) if record.sandboxed() => {
                    sandbox = Some(Arc::new(
                        Policy::reads(self.registry.daemon())
                            .with_readable(&record.settings.readable),
                    ));
                    Ok(prepared)
                }
                Ok(prepared @ Prepared::WebFetch(_)) => {
                    sandbox = fetch_sandbox(&record.settings, self.registry.daemon());
                    Ok(prepared)
                }
                other => other,
            };
            let declared = record.declared(&call.name);
            let answered = declared.is_some_and(|tool| tool.answered_by.is_some());
            // A terminal whose end this result shows its bot.
            let mut seen = None;
            let outcome = match prepared {
                // A declared tool runs nothing: its meaning is its client's,
                // and so is its answer, when its client gives one.
                Ok(Prepared::Declared(_)) if answered => match self
                    .await_answer(
                        &call.call_id,
                        &mut calls,
                        route,
                        summary_retry_ms,
                        answer_wait,
                    )
                    .await?
                {
                    ControlFlow::Continue(Some(outcome)) => outcome,
                    // Lifted, yielded, or already finished by `answer_call`.
                    ControlFlow::Continue(None) => continue,
                    ControlFlow::Break(stop) => return Ok(Some(stop)),
                },
                // Its result carries the end mark when its client declared
                // it so, as the tool reads as the call is answered.
                Ok(Prepared::Declared(result)) => {
                    let mut outcome = Outcome::text(result);
                    outcome.ends_turn = declared.is_some_and(|tool| tool.ends_turn);
                    outcome
                }
                // Codex's `web.run`, answered by the provider that serves
                // the bot, on the instance its calls go to; it keeps the
                // bot's searches under its cache key.
                Ok(Prepared::WebSearch(commands)) => {
                    let session = cache_key(self.identity, record.cache_bot(), false);
                    let search = async {
                        provider
                            .instance_for(&session, model)
                            .run_search(model, &session, &commands)
                            .await
                            .map(Outcome::text)
                    };
                    match self.run_tool(search, None).await? {
                        Ran::Done(Ok(outcome)) => {
                            self.kept(outcome, workspace, &call.call_id).await
                        }
                        Ran::Done(Err(error)) => failure(error),
                        Ran::Yielded(..) => unreachable!("only a command moves to the background"),
                    }
                }
                Ok(Prepared::Wait {
                    handles,
                    timeout_ms,
                    any,
                    terminate,
                }) => {
                    match self
                        .park(
                            &call.call_id,
                            handles,
                            timeout_ms,
                            any,
                            terminate,
                            &mut calls,
                            route,
                            summary_retry_ms,
                        )
                        .await?
                    {
                        ControlFlow::Continue(outcome) => outcome,
                        ControlFlow::Break(stop) => return Ok(Some(stop)),
                    }
                }
                Ok(Prepared::Shell {
                    command,
                    timeout_ms,
                    background: true,
                    workdir,
                }) => {
                    // A full line behind the process bound is a tool result
                    // the model acts on, not a runtime failure.
                    match self
                        .background(
                            &call.call_id,
                            record.bot_id,
                            command,
                            Prepared::folder(workspace, workdir.as_deref()),
                            timeout_ms,
                            environment.to_vec(),
                            sandbox,
                            self.outputs(workspace),
                        )
                        .await
                    {
                        Ok(outcome) => outcome,
                        Err(error) if error.code == "capacity_exhausted" => failure(error),
                        Err(error) => return Err(error),
                    }
                }
                Ok(Prepared::Terminal {
                    command,
                    yield_ms,
                    workdir,
                }) => {
                    let (turn, started, listed) =
                        (self.turn, call.call_id.clone(), command.clone());
                    let id = self
                        .store
                        .op("process_start", move |db| {
                            db.process_start(turn, &started, ProcessKind::Terminal, &listed)
                        })
                        .await?;
                    let (sender, receiver) = oneshot::channel();
                    self.collect(
                        id,
                        &call.call_id,
                        receiver,
                        self.outputs(workspace),
                        Some(self.registry.clone()),
                    );
                    let start = self.registry.terminal(
                        record.bot_id,
                        id,
                        command,
                        Prepared::folder(workspace, workdir.as_deref()),
                        Some(yield_ms),
                        environment.to_vec(),
                        sandbox,
                        None,
                        sender,
                    );
                    match self.run_tool(start, None).await? {
                        Ran::Done(Ok(outcome)) => {
                            seen = Self::seen(id, &outcome);
                            outcome
                        }
                        // A start that failed is its end, and the call says so.
                        Ran::Done(Err(error)) => {
                            seen = Some(id);
                            failure(error)
                        }
                        Ran::Yielded(..) => unreachable!("only a command moves to the background"),
                    }
                }
                // A poll past the bot's hold parks the turn as `wait` does,
                // holding no slot until the terminal ends or the poll's
                // time runs out; a steer waiting for the boundary keeps it
                // live, as it makes a wait a poll.
                Ok(Prepared::WriteStdin {
                    handle,
                    ref chars,
                    yield_ms,
                    kill: false,
                }) if chars.is_empty()
                    && !self.lift.is_armed(Steerer::Anyone)
                    && yield_ms.unwrap_or(POLL_YIELD_MS) > self.settings().approval_hold_ms() =>
                {
                    let yield_ms = yield_ms.unwrap_or(POLL_YIELD_MS);
                    let deadline_ms = now_ms() + yield_ms;
                    let hold = self.registry.poll_hold(
                        record.bot_id,
                        handle,
                        self.settings().approval_hold_ms(),
                        sandbox,
                    );
                    match self.run_tool(hold, None).await? {
                        Ran::Done(Ok(Some(outcome))) => {
                            seen = Self::seen(handle, &outcome);
                            outcome
                        }
                        Ran::Done(Ok(None)) => match self
                            .park_poll(
                                &call.call_id,
                                handle,
                                deadline_ms,
                                &mut calls,
                                route,
                                summary_retry_ms,
                            )
                            .await?
                        {
                            ControlFlow::Continue(outcome) => outcome,
                            ControlFlow::Break(stop) => return Ok(Some(stop)),
                        },
                        Ran::Done(Err(error)) if error.code == "terminal_not_running" => {
                            failure(self.no_terminal(handle, error).await?)
                        }
                        Ran::Done(Err(error)) => failure(error),
                        Ran::Yielded(..) => unreachable!("only a command moves to the background"),
                    }
                }
                Ok(Prepared::WriteStdin {
                    handle,
                    chars,
                    yield_ms,
                    kill,
                }) => {
                    let typed = self.registry.write_stdin(
                        record.bot_id,
                        handle,
                        &chars,
                        yield_ms,
                        kill,
                        sandbox,
                    );
                    match self.run_tool(typed, None).await? {
                        Ran::Done(Ok(outcome)) => {
                            seen = Self::seen(handle, &outcome);
                            outcome
                        }
                        Ran::Done(Err(error)) if error.code == "terminal_not_running" => {
                            let (store, registry, handles) =
                                (&self.store, &self.registry, &self.handles);
                            not_a_terminal(store, registry, handles, &self.bot, handle, kill, error)
                                .await?
                                .unwrap_or_else(failure)
                        }
                        Ran::Done(Err(error)) => failure(error),
                        Ran::Yielded(..) => unreachable!("only a command moves to the background"),
                    }
                }
                Ok(Prepared::Read {
                    source:
                        ReadSource::Artifact {
                            turn: owner,
                            call_id: ref_call,
                            stream,
                        },
                    offset,
                    limit,
                }) => {
                    let bot = self.bot.clone();
                    let text = self
                        .store
                        .op("artifact_lines", move |db| {
                            db.artifact_lines(&bot, owner, &ref_call, &stream, offset, limit)
                        })
                        .await;
                    // A file, up to a gigabyte, is paged on a blocking
                    // worker, read up to the page and counted past it.
                    let text = match text {
                        Ok(ArtifactLines::Page(page)) => Ok(page),
                        Ok(ArtifactLines::File(file)) => tokio::task::spawn_blocking(move || {
                            agent_runtime::tools::page_file(&file, offset, limit)
                        })
                        .await
                        .unwrap_or_else(|_| fail("storage_error"))
                        .and_then(|page| page.ok_or(Error::new("artifact_not_found"))),
                        Err(error) => Err(error),
                    };
                    match text {
                        Ok(page) => Outcome::text(page),
                        Err(error) => failure(error),
                    }
                }
                Ok(Prepared::Read {
                    source: ReadSource::Result { node },
                    offset,
                    limit,
                }) => match self.result_page(&call.call_id, node, offset, limit).await {
                    Ok(outcome) => outcome,
                    Err(error) => failure(error),
                },
                Ok(Prepared::Agents(asked)) => {
                    match (self.agent_call(record.bot_id))
                        .agents(&call.call_id, workspace, asked)
                        .await
                    {
                        Ok(outcome) => outcome,
                        Err(error) => failure(error),
                    }
                }
                Ok(Prepared::History {
                    bot,
                    turn: wanted,
                    handle,
                    offset,
                }) => {
                    match Box::pin(self.history(&call.call_id, bot, wanted, handle, offset)).await {
                        Ok(outcome) => outcome,
                        Err(error) => failure(error),
                    }
                }
                Ok(Prepared::HistoryAudit(query)) => {
                    match self.history_audit(&call.call_id, query).await {
                        Ok(outcome) => outcome,
                        Err(error) => failure(error),
                    }
                }
                Ok(Prepared::HistorySearch { bot, query, before }) => {
                    match self.history_search(&call.call_id, bot, query, before).await {
                        Ok(outcome) => outcome,
                        Err(error) => failure(error),
                    }
                }
                Ok(Prepared::Shell {
                    command,
                    timeout_ms,
                    background: false,
                    workdir,
                }) => {
                    let (started, running) = oneshot::channel();
                    let place = self.registry.place();
                    // Its connections into the daemon are bound to this
                    // call while it holds the foreground.
                    let (sandbox, foreground) = agent_runtime::sandbox::Policy::launched(
                        sandbox,
                        self.registry.daemon(),
                        record.bot_id,
                        self.turn,
                        &call.call_id,
                    );
                    // What lists it, should it move to the background.
                    let listed = listed(&command);
                    let spill = (self.outputs(workspace))
                        .map(|outputs| outputs.spill(self.turn, &call.call_id));
                    // Its timeout yields it, never kills it: no clock of
                    // its own, it runs until it exits or is stopped.
                    let run = self.registry.foreground(
                        command,
                        Prepared::folder(workspace, workdir.as_deref()),
                        None,
                        environment.to_vec(),
                        sandbox,
                        place.clone(),
                        started,
                        spill,
                    );
                    match self.run_tool(run, Some((running, timeout_ms))).await? {
                        Ran::Done(Ok(outcome)) => {
                            self.kept(outcome, workspace, &call.call_id).await
                        }
                        Ran::Done(Err(error)) if error.code == "tool_scheduler_closed" => {
                            return Err(error);
                        }
                        Ran::Done(Err(error)) => failure(error),
                        Ran::Yielded(run) => {
                            drop(foreground);
                            let outputs = self.outputs(workspace);
                            let owner = record.bot_id;
                            self.yield_shell(&call.call_id, listed, owner, run, &place, outputs)
                                .await?
                        }
                    }
                }
                Ok(Prepared::Detach { command, workdir }) => match self
                    .detached(
                        &call.call_id,
                        command,
                        Prepared::folder(workspace, workdir.as_deref()),
                        environment,
                        sandbox,
                    )
                    .await?
                {
                    Ok(outcome) => outcome,
                    Err(error) => failure(error),
                },
                Ok(prepared) => match self
                    .run_tool(
                        self.registry
                            .execute(prepared, workspace, environment, sandbox),
                        None,
                    )
                    .await?
                {
                    Ran::Done(Ok(outcome)) => self.kept(outcome, workspace, &call.call_id).await,
                    Ran::Done(Err(error)) if error.code == "tool_scheduler_closed" => {
                        return Err(error);
                    }
                    Ran::Done(Err(error)) => failure(error),
                    Ran::Yielded(..) => unreachable!("only a command moves to the background"),
                },
                Err(error) => failure(error),
            };
            let id = call.call_id;
            self.store
                .op("tool_finish", move |db| {
                    let finished = db.tool_finish(turn, &id, &outcome)?;
                    if let Some(seen) = seen {
                        db.saw_end(seen)?;
                    }
                    Ok(finished)
                })
                .await?;
        }
        Ok(None)
    }

    /// The call prepared, when it may run beside others: an ungated
    /// command in the foreground or a file read, which the bot may call. Codex
    /// runs these together too; a change to a file runs alone, in order.
    /// A sandboxed bot's command runs beside others only inside its
    /// sandbox; one that asks to leave it goes the lone way, to be refused.
    fn parallel(
        &self,
        record: &Bot,
        call: &ToolCall,
        workspace: &std::path::Path,
    ) -> Option<Prepared> {
        if !matches!(call.name.as_str(), "shell" | "read")
            || record.declared(&call.name).is_some()
            || !record.calls(&call.name)
            || record.steps_only(&call.name)
        {
            return None;
        }
        let plan = record.plan(call, workspace, &self.ruled());
        if !plan.free() || (call.name == "shell" && record.sandboxed() && !plan.confines) {
            return None;
        }
        match self.registry.prepare(&call.name, &call.arguments) {
            // A stored stream or result is paged to fit the context left,
            // which a read beside it would spend too: it runs alone.
            Ok(
                prepared @ (Prepared::Shell {
                    background: false, ..
                }
                | Prepared::Read {
                    source: ReadSource::Path(_),
                    ..
                }),
            ) => Some(prepared),
            _ => None,
        }
    }

    /// Run a batch of calls [`Self::parallel`] admits together, up to
    /// [`PARALLEL_CALLS`] at a time and no more than half the process
    /// budget: all started in one commit, each result recorded in call
    /// order as soon as it and those before it are done. Each command
    /// yields at its own timeout_ms, as a lone one does; a steer moves
    /// none.
    async fn execute_parallel(
        &self,
        batch: Vec<(ToolCall, Prepared)>,
        record: &Bot,
        workspace: &std::path::Path,
        environment: &[(String, String)],
    ) -> Result<()> {
        let turn = self.turn;
        // A sandboxed bot's commands all run in its one sandbox; when it
        // can't be had, each command fails with why. A command a rule
        // allows runs unconfined. A read is within a sandbox, which holds
        // writes only.
        let ruled = self.ruled();
        let allowed = |call: &ToolCall| record.ruling(call, &ruled) == Ok(Ruling::Allow);
        let starting: Vec<(ToolCall, bool, bool)> = batch
            .iter()
            .map(|(call, _)| {
                (
                    call.clone(),
                    record.sandboxed() && !allowed(call),
                    allowed(call),
                )
            })
            .collect();
        self.store
            .op("tool_start", move |db| {
                starting.iter().try_for_each(|(call, confined, ruled)| {
                    db.tool_start(turn, call, *confined, *ruled).map(drop)
                })
            })
            .await?;
        let shells = batch
            .iter()
            .any(|(call, prepared)| matches!(prepared, Prepared::Shell { .. }) && !allowed(call));
        let sandbox = match shells && record.sandboxed() {
            true => self.sandbox(record, workspace).await,
            false => Ok(None),
        };
        // Its reads, done in the daemon, keep out of what no sandboxed bot
        // reads, the batch's command sandbox or none.
        let reads = record.sandboxed().then(|| {
            Arc::new(Policy::reads(self.registry.daemon()).with_readable(&record.settings.readable))
        });
        let runs = batch.into_iter().map(|(call, prepared)| {
            let sandbox = match (&prepared, &sandbox) {
                (Prepared::Read { .. }, _) if reads.is_some() => Ok(reads.clone()),
                _ if allowed(&call) => Ok(None),
                (Prepared::Shell { .. }, Err(error)) => Err(error.clone()),
                (_, sandbox) => Ok(sandbox.clone().unwrap_or_default()),
            };
            self.run_parallel(
                call.call_id,
                prepared,
                record,
                workspace,
                environment,
                sandbox,
            )
        });
        let record = async {
            // Results go to the store in call order as they come, each
            // queued without waiting on the one before, so results done
            // together share a commit. Waiting for room on the store's
            // queue happens beside the calls still running, which go on
            // being polled; meanwhile the channel holds at most one result
            // per call in the batch.
            let (done, mut recorded) = tokio::sync::mpsc::unbounded_channel();
            let run = async move {
                let mut results = stream::iter(runs).buffered(self.registry.wide(PARALLEL_CALLS));
                while let Some((id, outcome)) = results.next().await {
                    let _ = done.send((id, outcome?));
                }
                Ok::<_, Error>(())
            };
            // Each write's acknowledgement carries its result: dropped as
            // it comes, so committed results aren't held for the batch.
            let write = async {
                let mut written = stream::FuturesOrdered::new();
                loop {
                    tokio::select! {
                        Some(answer) = written.next(), if !written.is_empty() => drop(answer?),
                        next = recorded.recv() => match next {
                            Some((id, outcome)) => written.push_back(
                                self.store.slot().await?.op("tool_finish", move |db| {
                                    db.tool_finish(turn, &id, &outcome)
                                }),
                            ),
                            None => break,
                        },
                    }
                }
                while let Some(answer) = written.next().await {
                    answer?;
                }
                Ok::<_, Error>(())
            };
            let (ran, wrote) = tokio::join!(run, write);
            ran.and(wrote)
        };
        match self.run_tool(record, None).await? {
            Ran::Done(result) => result,
            Ran::Yielded(..) => unreachable!("a batch does not yield whole"),
        }
    }

    /// One call of a batch, run to its outcome: an error only when the
    /// scheduler closed.
    async fn run_parallel(
        &self,
        call_id: String,
        prepared: Prepared,
        record: &Bot,
        workspace: &std::path::Path,
        environment: &[(String, String)],
        sandbox: Result<Option<Arc<Policy>>>,
    ) -> (String, Result<Outcome>) {
        // A batch wider than its width starts its later calls as earlier
        // ones finish; once the daemon is stopping, those do not run.
        if self.stopping.load(Relaxed) {
            let stopped = Error::with(
                SHUTDOWN,
                "the daemon stopped before this call ran, so it did not run. The daemon has since started again and this turn goes on",
            );
            return (call_id, Ok(failure(stopped)));
        }
        let daemon = self.registry.daemon();
        let sandbox = match sandbox.and_then(|s| Policy::for_call(s, daemon, self.turn, &call_id)) {
            Ok(sandbox) => sandbox,
            Err(error) => return (call_id, Ok(failure(error))),
        };
        let ran = match prepared {
            Prepared::Shell {
                command,
                timeout_ms,
                background: false,
                workdir,
            } => {
                let (started, running) = oneshot::channel();
                let place = self.registry.place();
                let (sandbox, foreground) = agent_runtime::sandbox::Policy::launched(
                    sandbox,
                    self.registry.daemon(),
                    record.bot_id,
                    self.turn,
                    &call_id,
                );
                let listed = listed(&command);
                let spill =
                    (self.outputs(workspace)).map(|outputs| outputs.spill(self.turn, &call_id));
                // Its timeout yields it, never kills it.
                let mut run = Box::pin(self.registry.foreground(
                    command,
                    Prepared::folder(workspace, workdir.as_deref()),
                    None,
                    environment.to_vec(),
                    sandbox,
                    place.clone(),
                    started,
                    spill,
                ));
                let yielded = async {
                    // A run that ends before it starts wins the race below.
                    match running.await {
                        Ok(()) => yields(timeout_ms).await,
                        Err(_) => std::future::pending().await,
                    }
                };
                let finished = tokio::select! {
                    biased;
                    result = &mut run => Some(result),
                    () = yielded => None,
                };
                match finished {
                    Some(result) => result,
                    None => {
                        drop(foreground);
                        let outputs = self.outputs(workspace);
                        return (
                            call_id.clone(),
                            self.yield_shell(&call_id, listed, record.bot_id, run, &place, outputs)
                                .await,
                        );
                    }
                }
            }
            prepared => {
                self.registry
                    .execute(prepared, workspace, environment, sandbox)
                    .await
            }
        };
        let outcome = match ran {
            Ok(outcome) => Ok(self.kept(outcome, workspace, &call_id).await),
            Err(error) if error.code == "tool_scheduler_closed" => Err(error),
            Err(error) => Ok(failure(error)),
        };
        (call_id, outcome)
    }

    /// Where the bot's cut outputs go whole, when its settings name a
    /// folder.
    fn outputs(&self, workspace: &std::path::Path) -> Option<Outputs> {
        let settings = self.settings();
        Some(Outputs {
            folder: PathBuf::from(settings.outputs.as_ref()?),
            settings: settings.clone(),
            root: workspace.to_owned(),
            daemon: self.registry.daemon().clone(),
        })
    }

    /// A call's outcome as the model and the store take it: its cut
    /// streams in the bot's outputs folder where it has one, then named.
    async fn kept(&self, outcome: Outcome, workspace: &std::path::Path, call_id: &str) -> Outcome {
        let outcome = match outcome.artifacts.is_empty() {
            true => outcome,
            false => match self.outputs(workspace) {
                Some(outputs) => outputs.keep(outcome, self.turn, call_id).await,
                None => outcome,
            },
        };
        packed(annotate(outcome, self.turn, call_id)).await
    }

    /// The bot's sandbox, built from its settings. Reading its roots
    /// touches the filesystem, so it runs off the runtime thread; it fails
    /// rather than leave a call that must be confined unconfined.
    async fn sandbox(
        &self,
        record: &Bot,
        workspace: &std::path::Path,
    ) -> Result<Option<Arc<Policy>>> {
        let (settings, daemon, bot) = (
            record.settings.clone(),
            self.registry.daemon().clone(),
            record.bot_id,
        );
        // The folder its turn runs in: a steer that moved the bot since
        // leaves the turn its own, as it leaves its working directory.
        let root = workspace.to_owned();
        tokio::task::spawn_blocking(move || bot_sandbox(&settings, &root, bot, &daemon))
            .await
            .map_err(|_| Error::new("sandbox_unavailable"))
            .flatten()
            .map(|policy| policy.map(Arc::new))
    }

    /// Wait for a gated call's verdict: live for the hold, then parked like
    /// `wait`, holding no task and no slot. Answers wake the task through
    /// the worker, so each check is one job and no commit.
    #[allow(clippy::too_many_arguments)]
    async fn approve(
        &self,
        call: &ToolCall,
        calls: &mut std::vec::IntoIter<ToolCall>,
        announced: Option<(Arc<Notify>, tokio::time::Instant)>,
        record: &Bot,
        workspace: &std::path::Path,
        confined: bool,
        route: Option<&str>,
        summary_retry_ms: Option<u64>,
    ) -> Result<Approval> {
        let turn = self.turn;
        let hold =
            tokio::time::Instant::now() + Duration::from_millis(self.settings().approval_hold_ms());
        // Announced by this round's own commit, so any verdict comes later
        // and wakes this wait: check after waiting, not before. The gates'
        // expiry counts from that commit, however long the calls before
        // this one ran; the check judges the stored time. A later call's
        // gate lapsing first ends the turn, so it wakes this wait too.
        let mut first = announced.map(|(notify, at)| {
            let round = std::iter::once(call).chain(calls.as_slice());
            let expire_ms = record
                .gates
                .iter()
                .filter(|gate| {
                    round.clone().any(|c| {
                        record.gated(c, workspace, &self.ruled()) && record.holds(gate, &c.name)
                    })
                })
                .filter_map(|gate| gate.expire_ms)
                .min();
            (notify, expire_ms.map(|ms| at + Duration::from_millis(ms)))
        });
        loop {
            let (notify, lapse) = match first.take() {
                Some(first) => first,
                None => {
                    // A drain that began while this waited for its verdict
                    // starts nothing: the call stays open, to run when the
                    // turn goes on.
                    if self.stopping.load(Relaxed) {
                        return Ok(Approval::Stop(Stop::Drained));
                    }
                    // The job reads the clock when it judges, and the lapse
                    // is measured from a fresh read, so time spent queued for
                    // the worker moves neither.
                    let checked = call.clone();
                    match self
                        .store
                        .op("approval_start", move |db| {
                            db.approval_start(turn, &checked, confined, now_ms())
                        })
                        .await?
                    {
                        Gated::Started => return Ok(Approval::Run),
                        Gated::Denied => return Ok(Approval::Denied),
                        Gated::Expired => return fail("approval_expired"),
                        Gated::Lapsed => {
                            return Err(Error::with(
                                "approval_expired",
                                "a later call's gate lapsed first",
                            ));
                        }
                        Gated::Pending { notify, expires_ms } => (
                            notify,
                            expires_ms.map(|at| {
                                tokio::time::Instant::now()
                                    + Duration::from_millis(at.saturating_sub(now_ms()))
                            }),
                        ),
                    }
                }
            };
            // A message for the turn lifts the call to the background, as
            // it ends a `wait`: the call waits on someone, not on work, so
            // the turn takes the message, and the call waits on for its
            // verdict.
            if self.lift.is_armed(Steerer::Anyone) {
                let served = self.hub.serving(
                    (record.gates.iter())
                        .filter(|gate| record.holds(gate, &call.name))
                        .map(|gate| gate.tag.as_str()),
                );
                match self.lift_call(&call.call_id, Some(call), served).await? {
                    Lifting::Lifted(..) => return Ok(Approval::Lifted),
                    _ => continue,
                }
            }
            let wake = lapse.map_or(hold, |lapse| lapse.min(hold));
            if tokio::time::Instant::now() < wake {
                tokio::select! {
                    () = notify.notified() => continue,
                    () = tokio::time::sleep_until(wake) => {}
                    () = self.lift.armed(Steerer::Anyone) => continue,
                }
            }
            // A lapsed gate is judged by the next check.
            if lapse.is_some_and(|lapse| tokio::time::Instant::now() >= lapse) {
                continue;
            }
            let pending: Vec<ToolCall> = std::iter::once(call.clone())
                .chain(calls.as_slice().iter().cloned())
                .collect();
            let route = route.map(str::to_owned);
            // Only this call's own gates: a park never copies the tags
            // other bots' reviewers serve.
            let served = self.hub.serving(
                (record.gates.iter())
                    .filter(|gate| record.holds(gate, &call.name))
                    .map(|gate| gate.tag.as_str()),
            );
            let parked = self
                .store
                .op("suspend_approval", move |db| {
                    db.suspend_approval(
                        turn,
                        &pending,
                        now_ms(),
                        route.as_deref(),
                        summary_retry_ms,
                        &served,
                    )
                })
                .await?;
            match parked {
                // A verdict landed as the hold ran out.
                None => continue,
                Some(Some(at)) => return Ok(Approval::Stop(Stop::Lapses(at))),
                Some(None) => return Ok(Approval::Stop(Stop::Parked)),
            }
        }
    }

    /// Whether the daemon's load gate holds `call` back now: a foreground
    /// command that would start at once, while the machine is over its
    /// load and one of the daemon's commands runs. A call that is refused
    /// (forbidden, asked about with no gate, an escape no gate allows) is
    /// answered at once, and a gated one waits for its verdict instead: a
    /// denial comes back as soon as it is given, and one allowed starts
    /// then, as the person or approver who allowed it meant.
    fn load_holds(&self, record: &Bot, call: &ToolCall, workspace: &std::path::Path) -> bool {
        if self.registry.admits()
            || record.declared(&call.name).is_some()
            || !record.calls(&call.name)
            || record.steps_only(&call.name)
        {
            return false;
        }
        let plan = record.plan(call, workspace, &self.ruled());
        plan.free()
            && !(record.sandboxed() && plan.ruling != Ok(Ruling::Allow) && !plan.confines)
            && matches!(
                self.registry.prepare(&call.name, &call.arguments),
                Ok(Prepared::Shell {
                    background: false,
                    ..
                })
            )
    }

    /// Wait for the load gate to let `held` start, a command among `call`
    /// and those starting with it: live until its next readings (a second
    /// apart) have passed, then parked as a verdict waits, holding no task
    /// and no slot, with `call` and the rest of its round not started. The daemon wakes the turn at the gate's
    /// first reading that lets a command start. None: run it now.
    async fn await_load(
        &self,
        held: &str,
        call: &ToolCall,
        calls: &std::vec::IntoIter<ToolCall>,
        route: Option<&str>,
        summary_retry_ms: Option<u64>,
    ) -> Result<Option<Stop>> {
        let Some(mut open) = self.registry.load_gate() else {
            return Ok(None);
        };
        let hold = tokio::time::Instant::now() + LOAD_HOLD;
        loop {
            if self.registry.admits() {
                return Ok(None);
            }
            if self.stopping.load(Relaxed) {
                return Ok(Some(Stop::Drained));
            }
            tokio::select! {
                changed = open.changed() => if changed.is_err() {
                    return Ok(None);
                },
                () = tokio::time::sleep_until(hold) => break,
            }
        }
        let turn = self.turn;
        let pending: Vec<ToolCall> = std::iter::once(call.clone())
            .chain(calls.as_slice().iter().cloned())
            .collect();
        let (held, route) = (held.to_owned(), route.map(str::to_owned));
        let parked = self
            .store
            .op("suspend_load", move |db| {
                let at = now_ms();
                db.suspend_load(
                    turn,
                    &held,
                    &pending,
                    at,
                    route.as_deref(),
                    summary_retry_ms,
                )
            })
            .await?;
        self.registry.note_load_park();
        Ok(match parked {
            // A later call's gate lapsed: the turn goes on and meets it.
            None => None,
            Some(Some(at)) => Some(Stop::Lapses(at)),
            Some(None) => Some(Stop::Parked),
        })
    }

    /// Whether one of the turn's undecided gated calls has lapsed, which
    /// ends the turn.
    async fn lapsed(&self) -> Result<bool> {
        let turn = self.turn;
        let lapse = (self.store)
            .read("next_lapse", move |db| db.next_lapse(turn))
            .await?;
        Ok(lapse.is_some_and(|at| now_ms() >= at))
    }

    /// Lift `call_id`, waiting on its verdict or its client's answer, to
    /// the background for a message that joins the turn; a client's call
    /// its client yields is asked to yield instead, for a person's message
    /// only ([`agent_runtime::store::Database::ask_yield`]).
    /// `served`: the tags of its gates a reviewer serves, which say who
    /// holds a call waiting on its verdict.
    async fn lift_call(
        &self,
        call_id: &str,
        call: Option<&ToolCall>,
        served: Vec<String>,
    ) -> Result<Lifting> {
        let (turn, id, call) = (self.turn, call_id.to_owned(), call.cloned());
        let person = self.lift.is_armed(Steerer::Person);
        let lifting = self
            .store
            .op("lift", move |db| {
                if call.is_none() {
                    match db.ask_yield(turn, &id, person)? {
                        Some(true) => return Ok(Lifting::YieldAsked),
                        Some(false) => return Ok(Lifting::Yields),
                        None => {}
                    }
                }
                let lifted = db.lift(turn, &id, call.as_ref(), None, &served, now_ms())?;
                Ok(lifted.map_or(Lifting::Taken, |(process, lapse)| {
                    Lifting::Lifted(process, lapse)
                }))
            })
            .await?;
        // Its time goes on the schedule now: the turn's own no longer
        // covers it.
        if let Lifting::Lifted(process, lapse) = lifting {
            self.handles.lifted_lapses(process, lapse);
        }
        Ok(lifting)
    }

    /// Wait for an answered call's answer: live for the hold, then parked
    /// like `wait`, holding no task and no slot, until the answer comes,
    /// its client yields it, or the call's time runs out. Answers wake the
    /// task through the worker, so each check is one job and no commit. A
    /// message for the turn has its client asked to yield the call, as
    /// Codex's `exec` yields a running script once a message comes, and
    /// the turn waits for that as for its answer. A call its client does
    /// not yield is lifted while one of its steps waits on a gate, as a
    /// gated call is, since it then waits on someone, not on work; while
    /// it runs it is answered first, and the turn takes the message at its
    /// next boundary, as Codex takes one once the running tool returns.
    async fn await_answer(
        &self,
        call_id: &str,
        calls: &mut std::vec::IntoIter<ToolCall>,
        route: Option<&str>,
        summary_retry_ms: Option<u64>,
        mut initial: Option<agent_runtime::store::AnswerWait>,
    ) -> Result<ControlFlow<Stop, Option<Outcome>>> {
        let turn = self.turn;
        // A client that answers is a program, near at hand: a short hold
        // takes its answer live, and a slower one parks without the slot.
        let started = tokio::time::Instant::now();
        let hold =
            started + Duration::from_millis(self.settings().approval_hold_ms().min(ANSWER_HOLD_MS));
        // Its client asked to yield it, or found running with a client that
        // does not yield it: a message for the turn does nothing more. One
        // its client yields waits for a person's message.
        let (mut yield_asked, mut runs_on, mut by) = (false, false, Steerer::Anyone);
        loop {
            let (notify, expires_ms, gated) = if let Some(wait) = initial.take() {
                if wait.done.load(std::sync::atomic::Ordering::Acquire) {
                    return Ok(ControlFlow::Continue(None));
                }
                if !self.lift.is_armed(by) {
                    let lapse = tokio::time::Instant::now()
                        + Duration::from_millis(wait.expires_ms.saturating_sub(now_ms()));
                    let wake = lapse.min(hold);
                    if tokio::time::Instant::now() < wake {
                        tokio::select! {
                            () = wait.notify.notified() => {
                                if wait.done.load(std::sync::atomic::Ordering::Acquire) {
                                    return Ok(ControlFlow::Continue(None));
                                }
                                continue;
                            }
                            () = tokio::time::sleep_until(wake) => {}
                            () = self.lift.armed(by) => continue,
                        }
                    }
                    if wait.done.load(std::sync::atomic::Ordering::Acquire) {
                        return Ok(ControlFlow::Continue(None));
                    }
                }
                (wait.notify, Some(wait.expires_ms), false)
            } else {
                let id = call_id.to_owned();
                match self
                    .store
                    .op("answer_take", move |db| db.answer_take(turn, &id, now_ms()))
                    .await?
                {
                    // Answered or out of time: the store told its daemon
                    // steps as it gave the answer.
                    CallAnswer::Given(outcome) => return Ok(ControlFlow::Continue(Some(outcome))),
                    // Its client yielded it, or `answer_call` already committed `tool_finish`.
                    CallAnswer::Yielded | CallAnswer::Finished => {
                        return Ok(ControlFlow::Continue(None));
                    }
                    CallAnswer::Pending {
                        notify,
                        expires_ms,
                        gated,
                    } => (notify, expires_ms, gated),
                }
            };
            // A person's message for the turn has its client asked to
            // yield the call; any message lifts one its client does not
            // yield to the background while a step of it waits on a gate:
            // its answer comes later, as the command's result.
            let movable = !yield_asked && (gated || !runs_on);
            if movable && self.lift.is_armed(by) {
                match self.lift_call(call_id, None, Vec::new()).await? {
                    Lifting::Lifted(..) => return Ok(ControlFlow::Continue(None)),
                    Lifting::YieldAsked => yield_asked = true,
                    Lifting::Yields => by = Steerer::Person,
                    Lifting::Taken if gated => continue,
                    Lifting::Taken => runs_on = true,
                }
            }
            let movable = !yield_asked && (gated || !runs_on);
            let lapse = expires_ms.map(|at| {
                tokio::time::Instant::now() + Duration::from_millis(at.saturating_sub(now_ms()))
            });
            let wake = lapse.map_or(hold, |lapse| lapse.min(hold));
            let lifted = async {
                match movable {
                    true => self.lift.armed(by).await,
                    false => std::future::pending().await,
                }
            };
            if tokio::time::Instant::now() < wake {
                tokio::select! {
                    () = notify.notified() => continue,
                    () = tokio::time::sleep_until(wake) => {}
                    () = lifted => continue,
                }
            }
            // A call out of time is answered by the next check, and one a
            // message came for is moved by it.
            if lapse.is_some_and(|lapse| tokio::time::Instant::now() >= lapse)
                || (movable && self.lift.is_armed(by))
            {
                continue;
            }
            let pending: Vec<ToolCall> = calls.as_slice().to_vec();
            let (id, route) = (call_id.to_owned(), route.map(str::to_owned));
            match self
                .store
                .op("suspend_answer", move |db| {
                    db.suspend_answer(
                        turn,
                        &id,
                        &pending,
                        now_ms(),
                        route.as_deref(),
                        summary_retry_ms,
                    )
                })
                .await?
            {
                // An answer landed as the hold ran out.
                None => continue,
                Some(Some(at)) => return Ok(ControlFlow::Break(Stop::Lapses(at))),
                Some(None) => return Ok(ControlFlow::Break(Stop::Parked)),
            }
        }
    }

    /// Room for a page the model asked for: a share of what the input
    /// limit leaves beside the running turn and what goes ahead of it. Old
    /// turns can leave the window; the current turn and pinned items
    /// cannot. Indexed accounting avoids rebuilding a full window per read.
    async fn page_budget(
        &self,
        share: usize,
        exhausted: &str,
    ) -> Result<(agent_runtime::codec::Family, usize)> {
        let allowance = self.input_limit();
        let (bot, turn) = (self.bot.clone(), self.turn);
        let (family, used) = self
            .store
            .read("history_usage", move |db| db.history_usage(&bot, turn))
            .await?;
        let budget = allowance.bytes.saturating_sub(used.bytes + 1) / share;
        if used.items >= allowance.items || budget < 256 {
            return fail(exhausted);
        }
        Ok((family, budget))
    }

    /// A page of a result that went as its stub. It stays beside its call
    /// until the model answers it, so neither elision nor a cut can make
    /// room for it later: it takes at most the room the turn leaves.
    async fn result_page(
        &self,
        call_id: &str,
        node: i64,
        offset: usize,
        limit: usize,
    ) -> Result<Outcome> {
        let (family, budget) = self.page_budget(1, "read_context_exhausted").await?;
        let mut checked = self.read_results.lock().unwrap().contains(&node);
        let mut bytes = budget;
        loop {
            let bot = self.bot.clone();
            let page = match self
                .store
                .read("result_lines", move |db| {
                    db.result_lines(&bot, node, offset, limit, checked, bytes)
                })
                .await
            {
                Ok(page) => page,
                // No part of a piece fits the room left: not the text's fault.
                Err(error) if error.code == "read_line_too_long" => {
                    return fail("read_context_exhausted");
                }
                Err(error) => return Err(error),
            };
            if !checked {
                self.read_results.lock().unwrap().push(node);
                checked = true;
            }
            // Numbering, JSON escaping, and the result envelope all count:
            // shrink the page by what the item overshoots until the item
            // itself fits.
            let output = page;
            let item = family.tool_result_item(call_id, false, &output)?.len();
            if item <= budget {
                return Ok(Outcome::text(output));
            }
            bytes = (bytes * budget / item).min(bytes.saturating_sub(1));
            if bytes == 0 {
                return fail("read_context_exhausted");
            }
        }
    }

    /// A page of a conversation turn, the bot's own or another's, or with
    /// no turn the other's newest turns.
    async fn history(
        &self,
        call_id: &str,
        bot: Option<String>,
        wanted: Option<i64>,
        handle: Option<String>,
        offset: u64,
    ) -> Result<Outcome> {
        let (family, budget) = self.page_budget(2, "history_context_exhausted").await?;
        let read = history_read(
            &self.store,
            &self.bot,
            bot,
            wanted,
            handle,
            offset,
            HISTORY_PAGE_BYTES.min(budget),
        )
        .await?;
        let mut page = match read {
            HistoryRead::Turns(listed) => {
                let output = listed.to_string();
                if family.tool_result_item(call_id, false, &output)?.len() > budget {
                    return fail("history_context_exhausted");
                }
                return Ok(Outcome::text(output));
            }
            HistoryRead::Page(page) => page,
        };
        loop {
            let output = page.to_string();
            // Page metadata, JSON escaping, and the provider's tool
            // result envelope all count. Shrink in memory, without rereading
            // history, until the actual encoded item fits the reserved budget.
            if family.tool_result_item(call_id, false, &output)?.len() <= budget {
                return Ok(Outcome::text(output));
            }
            let text = page["text"].as_str().unwrap();
            let mut end = text.len() / 2;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            if end == 0 {
                return fail("history_context_exhausted");
            }
            let kept = text[..end].to_owned();
            page["items"] = json!(kept.bytes().filter(|b| *b == b'\n').count());
            page["text"] = json!(kept);
            page["next_offset"] = json!(offset + end as u64);
            page["truncated"] = json!(true);
            page["done"] = json!(false);
        }
    }

    /// This turn's bot, `bot_id`, making an agent tool's call.
    fn agent_call(&self, bot_id: i64) -> AgentCall<'_> {
        AgentCall {
            bot: &self.bot,
            bot_id,
            turn: self.turn,
            settings: self.settings(),
            store: &self.store,
            registry: &self.registry,
            providers: &self.providers,
            steered: Some(&self.lift.notify),
            captured: None,
        }
    }

    /// `read` on the person's file system, ended by a steer for this turn
    /// ([`AgentCall::on_folder`]).
    #[cfg(test)]
    async fn on_folder<T: Send + 'static>(
        &self,
        folder: &str,
        read: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        on_folder(Some(&self.lift.notify), folder, read).await
    }
}

/// An agent tool's call, as the bot that makes it: `bot` in `turn`, with
/// its settings as the call was taken, and the daemon parts it asks. A
/// turn's direct call and a script's step make the same requests.
pub(super) struct AgentCall<'a> {
    pub bot: &'a str,
    pub bot_id: i64,
    pub turn: i64,
    pub settings: &'a Settings,
    pub store: &'a Store,
    pub registry: &'a Registry,
    pub providers: &'a HashMap<String, Provider>,
    /// What ends a wait on a folder that never answers: a turn's steer.
    /// A step has none; its stop ends the wait.
    pub steered: Option<&'a Notify>,
    /// The model and effort a step's call captured at its first step,
    /// which a script yielded past its turn still runs at. A direct call
    /// has none: it reads its running turn's.
    pub captured: Option<(&'a str, Option<&'a str>)>,
}

impl AgentCall<'_> {
    fn settings(&self) -> &Settings {
        self.settings
    }

    /// What the bot asked of the daemon with its own tools, made as the
    /// bot on a session of its own ([`Registry::request`]), so the bot's
    /// own socket's limits hold, and its answer as the call's result.
    pub(super) async fn agents(
        &self,
        call_id: &str,
        workspace: &std::path::Path,
        asked: Agents,
    ) -> Result<Outcome> {
        let bot_id = self.bot_id;
        let request = |request: Value| self.registry.request(bot_id, request);
        // Whether this bot closed itself, which marks the result.
        let mut closed_itself = false;
        let answer = match asked {
            Agents::Send {
                to,
                message,
                quotes,
                replaces,
                schema,
                request_id,
            } => {
                // A message to another bot steers, as Codex's agent mail
                // joins the running turn; only one whose schema shapes the
                // reply of the turn it starts waits, for a turn of its own.
                let delivery = if schema.is_some() { "queue" } else { "steer" };
                let request_id = request_id.unwrap_or_else(|| self.call_request(call_id));
                let sent = request(json!({"op":"submit","bot":to,"request_id":request_id,
                    "prompt":message,"delivery":delivery,
                    "from":{"bot":self.bot,"turn":self.turn},
                    "quotes":(!quotes.is_empty()).then_some(quotes),"replaces":replaces,
                    "output_schema":schema}))
                .await?;
                let mut answer = json!({"status":sent["status"]});
                if let Some(message) = sent["message"].as_i64() {
                    answer["handle"] = json!(format!("{to}/{message}"));
                }
                if sent["duplicate"] == true {
                    answer["duplicate"] = json!(true);
                }
                // What became of the message this one replaces.
                let replaced = &sent["replaced"];
                match replaced["status"].as_str() {
                    None => {}
                    Some("taken") => {
                        answer["taken"] = replaced["handle"].clone();
                        answer["taken_turn"] = replaced["turn"].clone();
                    }
                    // Still in line only for a retry of a send that
                    // replaced nothing.
                    Some("queued" | "ready" | "attached") => {
                        answer["waiting"] = replaced["handle"].clone();
                    }
                    Some(_) => answer["replaced"] = replaced["handle"].clone(),
                }
                answer
            }
            Agents::List {
                name,
                running,
                closed,
                approvals: false,
                record: false,
                usage: None,
                metadata,
                after,
                limit,
            } => {
                let name = name.or_else(|| self.namespace_agents());
                let page = request(json!({"op":"bots","name":name,"active":running,
                    "open":!closed,"limit":limit,"after":after.as_str(),"metadata":metadata}))
                .await?;
                let bots: Vec<Value> = (page["bots"].as_array().into_iter().flatten())
                    .map(agent_row)
                    .collect();
                json!({"bots":bots,"next_after":page["next_after"]})
            }
            Agents::List {
                name,
                running,
                closed,
                record: true,
                metadata,
                after,
                limit,
                ..
            } => {
                let name = name.or_else(|| self.namespace_agents());
                let after = after.as_str().map(str::to_owned);
                let metadata = metadata
                    .map(agent_runtime::store::metadata::wanted)
                    .transpose()?;
                let page = (self.store)
                    .read("list", move |db| {
                        db.records(
                            after.as_deref(),
                            limit,
                            name.as_deref(),
                            running,
                            !closed,
                            metadata.as_ref(),
                        )
                    })
                    .await?;
                let bots: Vec<Value> = (page["bots"].as_array().into_iter().flatten())
                    .map(|bot| {
                        let mut row = agent_row(bot);
                        // What it may do and spend, and how it runs.
                        for field in [
                            "effort",
                            "tools",
                            "allowed",
                            "declared",
                            "sets",
                            "select",
                            "missing_sets",
                            "gates",
                            "fallback",
                            "compaction_model",
                            "budget_tokens",
                            "budget_counts",
                            "tokens_used",
                            "work_tokens",
                            "expire_ms",
                            "expires_at",
                            "settings",
                        ] {
                            if !bot[field].is_null() {
                                row[field] = bot[field].clone();
                            }
                        }
                        row
                    })
                    .collect();
                json!({"bots":bots,"next_after":page["next_after"]})
            }
            Agents::List {
                name,
                usage: Some((since, until)),
                limit,
                ..
            } => {
                let name = name.or_else(|| self.namespace_agents());
                let spent = request(json!({"op":"usage","name":name,"since_ms":since,
                    "until_ms":until,"limit":limit}))
                .await?;
                // Tokens alone: what the turns took is not what they spent.
                let tokens = |row: &Value, keys: &[&str]| {
                    let mut kept = serde_json::Map::new();
                    for key in keys.iter().chain(&SPENT) {
                        if !row[*key].is_null() {
                            kept.insert((*key).to_owned(), row[*key].clone());
                        }
                    }
                    Value::Object(kept)
                };
                let mut answer = tokens(&spent, &["since_ms", "until_ms"]);
                answer["bots"] = (spent["bots"].as_array().into_iter().flatten())
                    .map(|row| tokens(row, &["bot"]))
                    .collect();
                if !spent["other_bots"].is_null() {
                    answer["other_bots"] = tokens(&spent["other_bots"], &["bots"]);
                }
                answer["models"] = (spent["models"].as_array().into_iter().flatten())
                    .map(|row| {
                        tokens(
                            row,
                            &[
                                "model",
                                "speed",
                                "tier",
                                "cache_write_tokens",
                                "cache_write_1h_tokens",
                            ],
                        )
                    })
                    .collect();
                answer
            }
            Agents::List {
                name,
                approvals: true,
                after,
                limit,
                ..
            } => {
                let name = name.or_else(|| self.namespace_agents());
                let page = request(json!({"op":"approvals","after":after.as_i64().unwrap_or(0),
                    "limit":limit}))
                .await?;
                let calls: Vec<Value> = (page["approvals"].as_array().into_iter().flatten())
                    .filter(|call| {
                        name.as_deref().is_none_or(|pattern| {
                            glob(pattern, call["bot"].as_str().unwrap_or_default())
                        })
                    })
                    .map(|call| {
                        let arguments = match &call["arguments"] {
                            Value::String(text) => text.clone(),
                            other => other.to_string(),
                        };
                        let mut start: String = arguments.chars().take(300).collect();
                        if start.len() < arguments.len() {
                            start.push('…');
                        }
                        let mut row = json!({"bot":call["bot"],"turn":call["turn"],
                            "tool":call["name"],"arguments":start,"waiting_on":call["gates"]});
                        // One a message lifted, or its client yielded, waits
                        // on past its turn, under the handle it answers.
                        if call["handle"].is_string() {
                            row["handle"] = call["handle"].clone();
                        }
                        row
                    })
                    .collect();
                json!({"approvals":calls,"next_after":page["next_after"]})
            }
            Agents::Pause { reason } => request(json!({"op":"pause","reason":reason})).await?,
            Agents::Spawn {
                name,
                message,
                instructions,
                profile,
                model,
                effort,
                fork,
                made,
                settings,
                quotes,
                turn_budget_tokens,
                schema,
                request_id,
            } => {
                let name = self.spawned_name(&name);
                // One key for the making and the first message, so the
                // same call made again makes and sends nothing new.
                let request_id = request_id.unwrap_or_else(|| self.call_request(call_id));
                if fork {
                    let mut copy = json!({"op":"fork","source":self.bot,"bot":name,
                        "request_id":request_id});
                    for (key, value) in made {
                        copy[key] = value;
                    }
                    request(copy).await?;
                } else {
                    // Its record, at this turn's own model and effort.
                    let mut me = request(json!({"op":"inspect","bot":self.bot})).await?;
                    let (turn_model, turn_effort) = match self.captured {
                        Some((model, effort)) => (model.to_owned(), effort.map(str::to_owned)),
                        None => {
                            let (bot, turn) = (self.bot.to_owned(), self.turn);
                            let (_, context) = (self.store)
                                .read("context", move |db| db.running_context(&bot, turn))
                                .await?;
                            (context.model, context.effort)
                        }
                    };
                    if let Some((provider, model)) = turn_model.split_once('/') {
                        me["provider"] = json!(provider);
                        me["model"] = json!(model);
                    }
                    me["effort"] = json!(turn_effort);
                    // What the call set itself, which a resend must match;
                    // the rest the daemon derives, from files that may change.
                    let mut asked: Vec<String> = made.keys().cloned().collect();
                    for (field, given) in [
                        ("instructions", instructions.is_some()),
                        ("model", model.is_some()),
                        ("effort", effort.is_some()),
                        ("settings", settings.is_some()),
                        ("profile", profile.is_some()),
                    ] {
                        if given {
                            asked.push(field.to_owned());
                        }
                    }
                    // The folder asked for, else this turn's.
                    let folder = (made.get("workspace"))
                        .and_then(Value::as_str)
                        .map_or_else(|| workspace.to_path_buf(), std::path::PathBuf::from);
                    let (mut create, looser) = self
                        .spawned(
                            &me,
                            &folder,
                            &name,
                            (instructions, profile),
                            model,
                            effort,
                            settings.as_ref().is_some_and(|s| s.contains_key("sandbox")),
                        )
                        .await?;
                    // What it asked for over what it would inherit: the
                    // daemon keeps each no looser than this agent's.
                    for (key, value) in made {
                        create[key.as_str()] = match value {
                            Value::String(text)
                                if key == "compaction_instructions" && text.is_empty() =>
                            {
                                Value::Null
                            }
                            value => value,
                        };
                    }
                    if let (Some(over), Some(own)) = (settings, create["settings"].as_object_mut())
                    {
                        own.extend(over);
                    }
                    // Its tools are this agent's at most, whatever a role
                    // names, so every gate it inherits names them as this
                    // one's do. A caller kept to some of its tools
                    // (a fork's `allow`) makes agents kept to them too:
                    // `create` takes no `allow`, so their tools are those
                    // it may call.
                    create["tools"] = json!(kept_tools(&create["tools"], &me));
                    // Its folder and those it may write, found by their real
                    // paths as `create` finds them on its way in, here where
                    // a steer ends a wait on a file system that never answers.
                    let folder = create["workspace"].as_str().unwrap_or_default().to_owned();
                    let writable = (create["settings"]["writable"].as_array()).map(|folders| {
                        (folders.iter())
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    });
                    self.on_folder(&folder, {
                        let folder = folder.clone();
                        move || {
                            let (folder, writable) = super::resolve((Some(folder), writable));
                            folder.transpose()?;
                            writable.map(|(found, _)| found).transpose()?;
                            Ok(())
                        }
                    })
                    .await?;
                    create["op"] = json!("create");
                    create["request_id"] = json!(request_id);
                    // This call made again, after its folder's files or this
                    // turn changed only what the daemon derives: the agent it
                    // made the first time stands, and its first message is
                    // sent once. A field the call set itself that differs is
                    // another request, refused as one.
                    match request(create).await {
                        Err(error)
                            if error.code == "idempotency_conflict"
                                && (error.facts.as_ref())
                                    .and_then(|facts| facts["field"].as_str())
                                    .is_some_and(|field| {
                                        field != "workspace" && !asked.iter().any(|a| a == field)
                                    }) => {}
                        // Refused for the profile's sandbox, in its words.
                        Err(error)
                            if error.code == "invalid_setting"
                                && (error.detail.as_deref())
                                    .is_some_and(|why| why.starts_with("sandbox:"))
                                && let Some(why) = looser =>
                        {
                            return Err(Error::with("invalid_setting", why));
                        }
                        made => {
                            made?;
                        }
                    }
                }
                let sent = request(json!({"op":"submit","bot":name,"request_id":request_id,
                    "prompt":message,"delivery":"queue",
                    "from":{"bot":self.bot,"turn":self.turn},
                    "quotes":(!quotes.is_empty()).then_some(quotes),
                    "budget_tokens":turn_budget_tokens,"output_schema":schema}))
                .await?;
                let mut answer = json!({"name":name,"status":sent["status"]});
                if let Some(message) = sent["message"].as_i64() {
                    answer["handle"] = json!(format!("{name}/{message}"));
                }
                if sent["duplicate"] == true {
                    answer["duplicate"] = json!(true);
                }
                answer
            }
            Agents::Close {
                name,
                names,
                no_turn_since_ms,
                after,
                limit,
            } => {
                // The daemon closes, as this bot: the bots it made, whose
                // turns stop, and itself, named alone, whose turn asking ends
                // once its round's calls are answered, as Codex's worker
                // stopping itself does: the result carries the end mark. It
                // stays closed after, until a turn of its starts.
                let mut asked = json!({"op":"close"});
                let fields = [
                    ("bot", json!(name)),
                    ("names", json!(names)),
                    ("no_turn_since_ms", json!(no_turn_since_ms)),
                    ("after", json!(after)),
                    ("limit", json!(limit)),
                ];
                for (key, value) in fields {
                    if !value.is_null() {
                        asked[key] = value;
                    }
                }
                let answer = request(asked).await?;
                closed_itself = (answer["closed"].as_array().into_iter().flatten())
                    .any(|closed| closed["bot_id"].as_i64() == Some(bot_id));
                answer
            }
            Agents::Interrupt { name } => {
                // As Codex's interrupt_agent: never the caller, whose turn
                // ends by its own reply, and the status it had before.
                if name == self.bot {
                    return agent_runtime::fail_with(
                        "not_permitted",
                        "an agent cannot interrupt itself; end the turn instead",
                    );
                }
                let before = request(json!({"op":"inspect","bot":name})).await?;
                let stopped = request(json!({"op":"interrupt","bot":name})).await?;
                json!({"name":name,"previous_status":before["status"],
                    "turn":stopped["message"],"interrupted":stopped["interrupt_requested"]})
            }
        };
        let mut outcome = Outcome::text(answer.to_string());
        outcome.ends_turn = closed_itself;
        Ok(outcome)
    }

    /// The id a call's request to the daemon goes with when the bot named
    /// none: the call's own, as a digest of the whole call id, so the same
    /// call made again after a restart does nothing new and two calls never
    /// share one.
    fn call_request(&self, call_id: &str) -> String {
        let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, call_id.as_bytes());
        let call: String = digest.as_ref()[..16]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        format!("tool-{}-{call}", self.turn)
    }

    /// The whole name of an agent this one makes named `name`: a name
    /// with no dot is in this one's namespace, as its client set it; one
    /// with a dot, or made by a bot with no namespace, is whole already.
    fn spawned_name(&self, name: &str) -> String {
        match &self.settings().namespace {
            Some(namespace) if !name.contains('.') => format!("{namespace}.{name}"),
            _ => name.to_owned(),
        }
    }

    /// What `create` makes a fresh agent with, made by this one (`me`, its
    /// record) in `workspace`, the folder this turn works in: its settings
    /// and compaction; the model and effort asked for, the profile's model,
    /// or its own; instructions as given, or else those a client composes
    /// for the folder, in the profile's role; the role's tools or its own,
    /// search kept to a model that has it; its settings, in the role's
    /// sandbox unless the call names one (`sandbox_asked`), with why the
    /// daemon will refuse a new agent in it when it is looser; and the
    /// profile's name, which the agent keeps.
    #[allow(clippy::too_many_arguments)]
    async fn spawned(
        &self,
        me: &Value,
        workspace: &std::path::Path,
        name: &str,
        (given, profile): (Option<String>, Option<String>),
        model: Option<String>,
        effort: Option<String>,
        sandbox_asked: bool,
    ) -> Result<(Value, Option<String>)> {
        // The folder this turn works in, which may be its own for the turn.
        let Some(workspace) = workspace.to_str().map(str::to_owned) else {
            return Err(Error::with(
                "no_workspace",
                "this agent's folder is not a name the daemon can pass on",
            ));
        };
        // The text given, else the folder's, composed in a role or none, as
        // Codex's sub-agents are told their folder's AGENTS.md. Composing
        // reads the folder's files: off the runtime thread.
        let (role, instructions) = match given {
            Some(text) => (None, text),
            None => {
                let folder = workspace.clone();
                // None of the folders kept from its sandbox is read for it,
                // through a link its folder holds.
                let hidden = self.registry.daemon().unreadable.clone();
                self.on_folder(&workspace, move || agent_client::policy::hiding(&hidden, || {
                    let folder = std::path::Path::new(&folder);
                    let failed = |error: agent_client::policy::Failure| {
                        Error::with(error.code(), error.to_string())
                    };
                    let role = match profile.as_deref() {
                        None => None,
                        Some(name) => Some(
                            agent_client::policy::profile(folder, name)
                                .map_err(failed)?
                                .ok_or_else(|| {
                                    Error::with(
                                        "profile_not_found",
                                        format!(
                                            "no .agents/agents/{name}.md in the folder or ~/.agents/agents"
                                        ),
                                    )
                                })?,
                        ),
                    };
                    let memory = agent_client::policy::memory_indexes(folder).map_err(failed)?;
                    let composed =
                        agent_client::policy::instructions(folder, role.as_ref(), &memory)
                            .map_err(failed)?;
                    Ok::<_, Error>((role, composed.text))
                }))
                .await?
            }
        };
        // The profile it is composed from, kept on it by name.
        let profile = role.as_ref().map(|role| role.name.clone());
        let own = format!(
            "{}/{}",
            me["provider"].as_str().unwrap_or_default(),
            me["model"].as_str().unwrap_or_default()
        );
        let chosen = model.or_else(|| role.as_ref().and_then(|role| role.model.clone()));
        // The effort asked for; else, on this one's model, its effort too,
        // and on a model chosen for it, the model's own.
        let effort = match &chosen {
            None => effort.or_else(|| me["effort"].as_str().map(str::to_owned)),
            Some(_) => effort,
        };
        // A summarizer speaks its bot's family: this one's only on its model.
        let compaction_model = match &chosen {
            None => me["compaction_model"].clone(),
            Some(_) => Value::Null,
        };
        let model = chosen.unwrap_or(own);
        let (provider, model_name) = model.split_once('/').unwrap_or((model.as_str(), ""));
        // Its own tools, the very names its gates hold, so every gate it
        // inherits covers them; a grammar tool reaches a family without
        // grammars as a function taking its text. Search goes where the
        // model has none.
        let sandbox = role.as_ref().and_then(|role| {
            let sandbox = role.sandbox.clone()?;
            Some((role.name.clone(), sandbox))
        });
        // None the profile's disallowedTools takes away: of the daemon's,
        // nor of those a client answers that this one passes on.
        let taken = role.as_ref().and_then(|role| role.disallowed_tools.clone());
        // Of those a client answers, it copies its creator's and goes
        // without the ones taken, by name: an entry that is no tool's
        // name, such as a command pattern, takes none away.
        let named: Vec<String> = (taken.iter().flatten())
            .filter(|name| agent_runtime::tools::tool_name(name))
            .cloned()
            .collect();
        let select =
            (!named.is_empty()).then(|| crate::client::going_without(&me["select"], &named));
        let mut tools: Vec<String> = match role.and_then(|role| role.tools) {
            Some(tools) => tools,
            None => {
                let searches = (self.providers.get(provider))
                    .is_some_and(|p| p.search(model_name) != agent_runtime::provider::Search::None);
                (me["tools"].as_array().into_iter().flatten())
                    .filter_map(Value::as_str)
                    .filter(|tool| *tool != "web_search" || searches)
                    .map(str::to_owned)
                    .collect()
            }
        };
        tools.retain(|tool| agent_client::policy::allows(taken.as_deref(), tool));
        let mut settings = serde_json::to_value(self.settings)?;
        // The profile's sandbox over this agent's, never looser. One looser
        // is asked for as it is, so the daemon refuses a new agent and a
        // resend still finds the one it made; why is said in the profile's
        // words.
        let mut looser = None;
        if let (Some((role, sandbox)), false, Some(own)) =
            (sandbox, sandbox_asked, settings.as_object_mut())
            && let Err(why) = agent_client::policy::with_sandbox(own, &sandbox)
        {
            own.insert("sandbox".into(), json!(sandbox));
            // Folders and network go with workspace-write alone.
            if sandbox != "workspace-write" {
                for key in ["writable", "network", "unix_sockets", "domains"] {
                    own.remove(key);
                }
            }
            looser = Some(format!("profile {role}: {why}"));
        }
        let mut create = json!({"bot":name,"workspace":workspace,"model":model,"effort":effort,
            "instructions":instructions,"tools":tools,"settings":settings,
            "compaction_instructions":me["compaction_instructions"],
            "compaction_model":compaction_model,"profile":profile});
        if let Some(select) = select {
            create["select"] = select;
        }
        Ok((create, looser))
    }

    /// `read`, which waits on the person's file system (the folder a new
    /// agent works in and the files composed for it), run off the runtime
    /// thread. That file system is outside the daemon and may never answer,
    /// as a mount whose server is gone does not: no time ends the wait, but
    /// a steer for this turn that comes while it waits does, as a steer
    /// ends whatever waits on someone, with what it waited on, so the turn
    /// takes the steer and nothing is made. A steer already waiting for the
    /// boundary as the read starts leaves it be: a read that answers is
    /// work, as a command is. An interrupt ends it as it ends any call.
    /// A read that never answers keeps its thread, which nothing can take
    /// back, so a folder is read by one at a time: those after it wait for
    /// it, as steerable, rather than each holding another thread.
    async fn on_folder<T: Send + 'static>(
        &self,
        folder: &str,
        read: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        on_folder(self.steered, folder, read).await
    }

    /// The bots in this one's namespace, as a name pattern, or every bot
    /// for one with none.
    fn namespace_agents(&self) -> Option<String> {
        (self.settings().namespace.as_ref()).map(|namespace| format!("{namespace}.*"))
    }
}

/// A bot as `list_agents` lists it, from its row in a `bots` page.
fn agent_row(bot: &Value) -> Value {
    let mut row = json!({"name":bot["name"],"status":bot["status"]});
    for field in [
        "running_turn",
        "waiting_on",
        "silent_ms",
        "writing",
        "written_bytes",
        "last",
        "workspace",
        "created_by",
        "profile",
        "metadata",
        "closed_ms",
    ] {
        if !bot[field].is_null() {
            row[field] = bot[field].clone();
        }
    }
    row["model"] = json!(format!(
        "{}/{}",
        bot["provider"].as_str().unwrap_or_default(),
        bot["model"].as_str().unwrap_or_default()
    ));
    row
}
/// What `list_agents` keeps of each sum `usage` gives: the turns and
/// their tokens.
const SPENT: [&str; 4] = [
    "turns",
    "input_tokens",
    "cached_input_tokens",
    "output_tokens",
];

/// `read` on the person's file system, as [`AgentCall::on_folder`] waits
/// on it: ended by `steered`, a turn's steer, when one is given; a step's,
/// given none, by its stop alone, which drops the wait.
async fn on_folder<T: Send + 'static>(
    steered: Option<&Notify>,
    folder: &str,
    read: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let mut steered = steered.map(|notify| Box::pin(notify.notified()));
    if let Some(steered) = steered.as_mut() {
        steered.as_mut().enable();
    }
    let steered = async move {
        match steered {
            Some(steered) => steered.await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(steered);
    let since = std::time::Instant::now();
    let hold = FolderHold::new(folder);
    let entry = &hold.entry;
    let unanswered = || {
        let at = (entry
            .waiting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone())
        .map_or_else(|| folder.to_owned(), |path| path.display().to_string());
        Err(Error::with(
            "folder_unanswered",
            format!(
                "{at} had not answered after {} ms when a message for this agent ended the wait; nothing was made, and the call can be made again",
                since.elapsed().as_millis()
            ),
        ))
    };
    let turn = tokio::select! {
        biased;
        turn = entry.one.clone().acquire_owned() => turn.expect("a folder's turn is never closed"),
        () = &mut steered => return unanswered(),
    };
    // The read holds the folder until it ends, though this call may
    // stop waiting on it first.
    let reading = hold.again();
    let read = tokio::task::spawn_blocking(move || {
        let noted = reading.entry.waiting.clone();
        let done = agent_client::policy::noting(noted, read);
        // The turn ends before the hold does.
        drop(turn);
        drop(reading);
        done
    });
    tokio::select! {
        biased;
        done = read => done.map_err(|_| Error::new("folder_read_failed"))?,
        () = &mut steered => unanswered(),
    }
}

/// A wait's `handles`, made by bot `bot` in `turn`, checked before it
/// parks, a turn's or a script's step's alike: each one a handle, a
/// message's never its own turn's, a command's one the bot started, and
/// with `terminate` only commands, each stopped as a kill stops it, the
/// wait then collecting how it ended. The inner error is the wait's
/// refusal, its result; the outer, the daemon's own failure.
pub(super) async fn wait_checked(
    store: &Store,
    registry: &Registry,
    handles: &Handles,
    bot: &str,
    turn: i64,
    waited: &[String],
    terminate: bool,
) -> Result<Result<()>> {
    let mut processes = Vec::new();
    for text in waited {
        match Handle::parse(text) {
            Err(refused) => return Ok(Err(refused)),
            // A message's turn is its bot's: wait stops only commands.
            Ok(Handle::Message { .. }) if terminate => {
                return Ok(Err(Error::with(
                    "invalid_handle",
                    format!("{text}: terminate stops only proc:N handles"),
                )));
            }
            Ok(Handle::Message { bot: of, message }) if of == bot && message == turn => {
                return Ok(Err(Error::with(
                    "invalid_handle",
                    "a turn cannot wait on itself",
                )));
            }
            Ok(Handle::Process(id)) => processes.push(id),
            Ok(Handle::Message { .. }) => {}
        }
    }
    // A bot waits only on commands it started; one its history inherited
    // from a fork's source is not its to collect. An owned command stays
    // owned, so checking before the wait parks is enough.
    if !processes.is_empty() {
        let (owner, ids) = (bot.to_owned(), processes.clone());
        let refused = store
            .op("unowned_process", move |db| {
                db.unowned_process(&owner, &ids)
            })
            .await?;
        if let Some(refused) = refused {
            return Ok(Err(refused));
        }
        // Waited on, as Codex counts a poll: the last its bot prunes.
        registry.used(&processes);
    }
    if terminate {
        for &process in &processes {
            stop_handle(store, registry, handles, bot, process).await?;
        }
    }
    Ok(Ok(()))
}

/// What a wait on `handles` measured, given their `results`: what
/// ended it, a steer or `ends` before its results, then them all
/// resolved, or the first with `any`, else its time running out.
pub(super) fn waited_metrics(
    handles: &[String],
    results: &BTreeMap<String, Arc<Value>>,
    any: bool,
    steered: bool,
    ends: Option<WaitEnd>,
) -> Metrics {
    let procs = handles.iter().filter(|h| h.starts_with("proc:")).count();
    let pending = results.values().filter(|r| r["pending"] == true).count();
    let ended = match ends {
        _ if steered => "steer",
        Some(WaitEnd::Terminate) => "terminate",
        _ if pending == 0 => "resolved",
        _ if any && pending < results.len() => "first",
        Some(WaitEnd::Yield) => "yield",
        None => "timeout",
    };
    Metrics::Wait {
        procs,
        messages: handles.len() - procs,
        ended,
    }
}

/// What a script's wait step reads once its handles resolved or its time
/// ran out: each handle's result as a turn's wait tells it, pictures
/// among its parts. Off the runtime thread: pictures run to megabytes.
pub(super) fn waited(results: BTreeMap<String, Arc<Value>>) -> Result<Outcome> {
    let mut results = for_model(results);
    let parts = pictures_of(&mut results)?;
    let mut outcome = Outcome::text(wait_result(results).to_string());
    outcome.parts = parts;
    Ok(outcome)
}

/// What a history read finds: with no turn named, the bot's newest turns;
/// else a page of the turn.
pub(super) enum HistoryRead {
    Turns(Value),
    Page(Value),
}

/// What the history tool reads for bot `own`, a direct call's or a
/// script's step's alike: the turn a handle or `bot` and `wanted` name,
/// from `offset`, in a page of at most `bytes`; with no turn, the bot's
/// newest turns.
pub(super) async fn history_read(
    store: &Store,
    own: &str,
    bot: Option<String>,
    wanted: Option<i64>,
    handle: Option<String>,
    offset: u64,
    bytes: usize,
) -> Result<HistoryRead> {
    // A handle names its bot and the store's number for the turn.
    let (bot, wanted) = match handle.as_deref().map(Handle::parse).transpose()? {
        Some(Handle::Message { bot, message: turn }) => {
            let named = bot.clone();
            let number = store
                .read("history_number", move |db| db.history_number(&named, turn))
                .await?;
            (bot, Some(number))
        }
        Some(Handle::Process(_)) => {
            return Err(Error::with(
                "invalid_handle",
                "history reads turns, not commands",
            ));
        }
        None => (bot.unwrap_or_else(|| own.to_owned()), wanted),
    };
    let Some(wanted) = wanted else {
        let listed = store
            .read("history_turns", move |db| {
                db.history_turns(&bot, HISTORY_TURNS)
            })
            .await?;
        return Ok(HistoryRead::Turns(listed));
    };
    let page = store
        .read("history_read", move |db| {
            db.history_read(&bot, wanted, offset, bytes)
        })
        .await?;
    Ok(HistoryRead::Page(page))
}

/// Matches of literal text in bot `own`'s history or `bot`'s, or with a
/// GLOB pattern every matching bot's, newest first; `own`'s turn `turn`,
/// the one searching, is left out of a search that holds it.
pub(super) async fn history_found(
    store: &Store,
    own: &str,
    turn: i64,
    bot: Option<String>,
    query: String,
    before: Option<i64>,
) -> Result<Value> {
    let mine = bot.is_none() || bot.as_deref() == Some(own);
    let bot = bot.unwrap_or_else(|| own.to_owned());
    // No name holds a GLOB's metacharacters, so one names many bots.
    let many = bot.contains(['*', '?', '[']);
    store
        .read("history_search", move |db| match many {
            true => db.history_search_bots(&bot, &query, before, Some(turn)),
            false => db.history_search(&bot, &query, before, mine),
        })
        .await
}

impl Turn {
    async fn history_audit(
        &self,
        call_id: &str,
        query: agent_runtime::store::audit::Query,
    ) -> Result<Outcome> {
        let (family, budget) = self.page_budget(2, "history_context_exhausted").await?;
        let page = self.store.read("audit", move |db| db.audit(&query)).await?;
        let output = page.to_string();
        if family.tool_result_item(call_id, false, &output)?.len() > budget {
            return fail("history_context_exhausted");
        }
        Ok(Outcome::text(output))
    }

    /// Matches of literal text in a bot's history, or with a GLOB pattern
    /// every matching bot's, newest first; the caller's own turn is left
    /// out of a search that holds it.
    async fn history_search(
        &self,
        call_id: &str,
        bot: Option<String>,
        query: String,
        before: Option<i64>,
    ) -> Result<Outcome> {
        let (family, budget) = self.page_budget(2, "history_context_exhausted").await?;
        let found = history_found(&self.store, &self.bot, self.turn, bot, query, before).await?;
        let output = found.to_string();
        if family.tool_result_item(call_id, false, &output)?.len() > budget {
            return fail("history_context_exhausted");
        }
        Ok(Outcome::text(output))
    }

    /// Make the turn durable as waiting, then register its handles. Returns
    /// an immediate result only for arguments that can never resolve.
    #[allow(clippy::too_many_arguments)]
    async fn park(
        &self,
        call_id: &str,
        handles: Vec<String>,
        timeout_ms: Option<u64>,
        any: bool,
        terminate: bool,
        calls: &mut std::vec::IntoIter<ToolCall>,
        route: Option<&str>,
        summary_retry_ms: Option<u64>,
    ) -> Result<ControlFlow<Stop, Outcome>> {
        if let Err(refused) = wait_checked(
            &self.store,
            &self.registry,
            &self.handles,
            &self.bot,
            self.turn,
            &handles,
            terminate,
        )
        .await?
        {
            return Ok(ControlFlow::Continue(failure(refused)));
        }
        // A steer waiting for the next boundary makes the wait a poll: it
        // reports what resolved, and the rest pending. On scripts that
        // yielded, and nothing else, only a person's does, and with no
        // time given the wait returns after Codex's 10 s.
        let (person, anyone) = (
            self.lift.is_armed(Steerer::Person),
            self.lift.is_armed(Steerer::Anyone),
        );
        // A call that yielded has a proc:N handle, so a wait that names a
        // message needs no read.
        let yielded = !person
            && (timeout_ms.is_none() || anyone)
            && handles.iter().all(|handle| handle.starts_with("proc:"))
            && {
                let handles = handles.clone();
                (self.store)
                    .read("yielded_calls", move |db| db.yielded_calls(&handles))
                    .await?
            };
        let ends = match terminate {
            true => Some(WaitEnd::Terminate),
            false => (yielded && timeout_ms.is_none()).then_some(WaitEnd::Yield),
        };
        let timeout_ms = if person || anyone && !yielded {
            Some(0)
        } else if yielded {
            timeout_ms.or(Some(SCRIPT_WAIT_MS))
        } else {
            timeout_ms
        };
        // Only move the remaining calls once this wait can actually park.
        let pending: Vec<ToolCall> = calls.collect();
        let deadline_ms = timeout_ms.map(|t| now_ms() + t);
        let (turn, id, list) = (self.turn, call_id.to_owned(), handles.clone());
        let route = route.map(str::to_owned);
        // A gated call after the wait still lapses on time: the service
        // wakes the turn then, and the lapse ends it.
        let lapse = self
            .store
            .op("suspend", move |db| {
                db.suspend(
                    turn,
                    &id,
                    &list,
                    deadline_ms,
                    any,
                    &pending,
                    route.as_deref(),
                    summary_retry_ms,
                    ends,
                )?;
                db.next_lapse(turn)
            })
            .await?;
        self.handles
            .attach(
                &self.store,
                Waiter::Turn(self.turn),
                &handles,
                deadline_ms,
                any,
                Completion::Resume {
                    bot: self.bot.clone(),
                    turn: self.turn,
                },
            )
            .await;
        Ok(ControlFlow::Break(lapse.map_or(Stop::Parked, Stop::Lapses)))
    }

    /// Park the turn on a terminal poll, as `park` parks a wait on the
    /// terminal's handle until `deadline_ms`; the poll's result is read
    /// from the terminal when the turn resumes.
    async fn park_poll(
        &self,
        call_id: &str,
        handle: i64,
        deadline_ms: u64,
        calls: &mut std::vec::IntoIter<ToolCall>,
        route: Option<&str>,
        summary_retry_ms: Option<u64>,
    ) -> Result<ControlFlow<Stop, Outcome>> {
        let pending: Vec<ToolCall> = calls.collect();
        let handles = vec![format!("proc:{handle}")];
        let (turn, id, list) = (self.turn, call_id.to_owned(), handles.clone());
        let route = route.map(str::to_owned);
        let lapse = self
            .store
            .op("suspend", move |db| {
                db.suspend_wait(
                    turn,
                    &id,
                    &list,
                    Some(deadline_ms),
                    true,
                    &pending,
                    route.as_deref(),
                    summary_retry_ms,
                    true,
                    None,
                )?;
                db.next_lapse(turn)
            })
            .await?;
        self.handles
            .attach(
                &self.store,
                Waiter::Turn(self.turn),
                &handles,
                Some(deadline_ms),
                true,
                Completion::Resume {
                    bot: self.bot.clone(),
                    turn: self.turn,
                },
            )
            .await;
        Ok(ControlFlow::Break(lapse.map_or(Stop::Parked, Stop::Lapses)))
    }

    /// Terminal `id`, when what its write, poll or start returned says how
    /// it ended: its bot sees that in this result, so nothing tells it
    /// later. Recorded with the result, in its commit.
    pub(super) fn seen(id: i64, outcome: &Outcome) -> Option<i64> {
        serde_json::from_str::<Value>(&outcome.output)
            .is_ok_and(|output| output.get("exit_code").is_some())
            .then_some(id)
    }

    /// Start a command now; its result is retrievable through a proc handle
    /// that the store keeps unique and durable.
    #[allow(clippy::too_many_arguments)]
    async fn background(
        &self,
        call_id: &str,
        owner: i64,
        command: String,
        workspace: PathBuf,
        timeout_ms: Option<u64>,
        environment: Vec<(String, String)>,
        sandbox: Option<Arc<Policy>>,
        outputs: Option<Outputs>,
    ) -> Result<Outcome> {
        // The place in line is taken before anything durable is written.
        let queued = self.registry.queue()?;
        let (turn, started, listed) = (self.turn, call_id.to_owned(), command.clone());
        let id = self
            .store
            .op("process_start", move |db| {
                db.process_start(turn, &started, ProcessKind::Background, &listed)
            })
            .await?;
        let (sender, receiver) = oneshot::channel();
        let spill = (outputs.clone()).map(|outputs| outputs.spill(self.turn, call_id));
        self.registry.background(
            self.registry.cord(),
            self.registry.stopper(id),
            owner,
            command,
            workspace,
            timeout_ms,
            environment,
            sandbox,
            queued,
            sender,
            spill,
        );
        self.collect(id, call_id, receiver, outputs, None);
        Ok(Outcome::text(
            json!({"handle":format!("proc:{id}"),"background":true}).to_string(),
        ))
    }

    /// Start a detached command on a proc handle the store keeps: it
    /// outlives the turn and the daemon, its agent or a person stops it by
    /// its handle, and its end is told as a background command's is. The
    /// outer error is the store's; the inner one, the call's.
    async fn detached(
        &self,
        call_id: &str,
        command: String,
        folder: PathBuf,
        environment: &[(String, String)],
        sandbox: Option<Arc<Policy>>,
    ) -> Result<Result<Outcome>> {
        let (turn, started, listed) = (self.turn, call_id.to_owned(), listed(&command));
        let id = self
            .store
            .op("process_start", move |db| {
                db.process_start(turn, &started, ProcessKind::Detached, &listed)
            })
            .await?;
        let (sender, receiver) = oneshot::channel();
        // Its end, a start that failed too, is recorded as it comes.
        let lifts = Lifts {
            store: self.store.clone(),
            registry: self.registry.clone(),
            handles: self.handles.clone(),
            failures: self.background_failures.clone(),
        };
        lifts.collect(&self.bot, turn, id, call_id, receiver, None, None, true);
        // The start and what records it run apart from the turn, so a turn
        // ended meanwhile never leaves a command running that nothing
        // watches or that the store cannot find again.
        // The cord as it is now: a pause during the setup ends it too.
        let (registry, store, cord) = (
            self.registry.clone(),
            self.store.clone(),
            self.registry.cord(),
        );
        let environment = environment.to_vec();
        let start = tokio::spawn(async move {
            let sandboxed = sandbox.is_some();
            let started = registry
                .detached(
                    cord,
                    registry.stopper(id),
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
                    // This call says it failed: nothing tells it again.
                    store.op("saw_end", move |db| db.saw_end(id)).await?;
                    return Ok(Err(error));
                }
            };
            store
                .op("process_detached", move |db| {
                    db.process_detached(id, detached, sandboxed, "")
                })
                .await?;
            Ok(Ok(Outcome::text(
                json!({"handle":format!("proc:{id}"),"detached":true,"pid":detached.pid})
                    .to_string(),
            )))
        });
        start
            .await
            .unwrap_or_else(|_| Err(Error::new("turn_task_failed")))
    }

    /// Move a foreground command that ran past its timeout_ms to the
    /// background: it keeps its process slot, and its result arrives on a
    /// proc handle as a background command's does. Its call is answered
    /// with the handle, yielded=true and its last lines so far. A failure
    /// to record it drops the command, which kills it.
    async fn yield_shell<F>(
        &self,
        call_id: &str,
        command: String,
        owner: i64,
        run: std::pin::Pin<Box<F>>,
        place: &Place,
        outputs: Option<Outputs>,
    ) -> Result<Outcome>
    where
        F: Future<Output = Result<Outcome>> + Send + 'static,
    {
        let (turn, started) = (self.turn, call_id.to_owned());
        let id = self
            .store
            .op("process_start", move |db| {
                db.process_start(turn, &started, ProcessKind::Background, &command)
            })
            .await?;
        let (sender, receiver) = oneshot::channel();
        // It runs on as a background command, and counts as one.
        let stopper = self.registry.stopper(id);
        self.registry.own(&stopper, owner);
        // What it wrote so far stays there to look at, as it goes on.
        self.registry.watch(id, place.peek());
        let run = (self.registry).until_stopped(stopper, self.registry.until_pulled(run));
        // Counted as the process it is now, not as a foreground command too.
        place.lift();
        tokio::spawn(async move {
            let _ = sender.send(run.await);
        });
        self.collect(id, call_id, receiver, outputs, None);
        let mut said = json!({"handle":format!("proc:{id}"),"background":true,"yielded":true});
        if let Some((_, Some(lines))) = self.registry.output(id, YIELD_LINES) {
            said["tail"] = json!(lines);
        }
        Ok(Outcome::text(said.to_string()))
    }

    /// Record a background command's result when it arrives and wake those
    /// waiting on its handle. A terminal's, `terminal`, stays in the
    /// registry with its end until then, so a poll never finds it gone
    /// with no result.
    fn collect(
        &self,
        id: i64,
        call_id: &str,
        receiver: oneshot::Receiver<Result<Outcome>>,
        outputs: Option<Outputs>,
        terminal: Option<Registry>,
    ) {
        let lifts = Lifts {
            store: self.store.clone(),
            registry: self.registry.clone(),
            handles: self.handles.clone(),
            failures: self.background_failures.clone(),
        };
        lifts.collect(
            &self.bot, self.turn, id, call_id, receiver, outputs, terminal, false,
        );
    }
}

/// What runs the calls a message lifted from their turns, away from any
/// turn: the daemon's parts a call and its command's end need.
#[derive(Clone)]
pub struct Lifts {
    pub store: Store,
    pub registry: Registry,
    pub handles: Handles,
    pub failures: mpsc::UnboundedSender<Error>,
}

impl Lifts {
    /// Check the calls a message lifted, by their commands, off the run
    /// loop, and act on what each comes to: its time on the schedule, its
    /// end recorded and told, or, allowed, its run as its command. While
    /// the daemon is `held` (paused, stopping), an allowed call waits; one
    /// a pause comes to after this does not start.
    pub fn check(&self, processes: Vec<i64>, held: bool) {
        if processes.is_empty() {
            return;
        }
        let (lifts, cord) = (self.clone(), self.registry.cord());
        tokio::spawn(async move {
            for process in processes {
                if let Err(error) = lifts.check_one(process, held, &cord).await {
                    // A closed receiver means the service has already exited.
                    let _ = lifts.failures.send(error);
                }
            }
        });
    }

    async fn check_one(&self, process: i64, held: bool, cord: &Cord) -> Result<()> {
        let registry = self.registry.clone();
        let (found, stopper) = self
            .store
            .op("lifted_check", move |db| {
                let found = db.lifted_check(process, now_ms(), held)?;
                // Its agent can kill one allowed to run by its handle from
                // the job that took its approval: a stop is a later job.
                let stopper = matches!(found, Lifted::Run(_)).then(|| registry.stopper(process));
                Ok((found, stopper))
            })
            .await?;
        match (found, stopper) {
            (Lifted::Waiting(at), _) => self.handles.lifted_lapses(process, at),
            (Lifted::Ended { result, ready }, _) => {
                self.handles.lifted_lapses(process, None);
                self.handles.process_finished(process, result);
                if ready {
                    self.handles.turn_ready();
                }
            }
            (Lifted::Run(run), Some(stopper)) => {
                self.handles.lifted_lapses(process, None);
                self.run(*run, cord.clone(), stopper).await;
            }
            (Lifted::Run(_) | Lifted::Gone, _) => self.handles.lifted_lapses(process, None),
        }
        Ok(())
    }

    /// Run a lifted call its gates allowed, as its command: the bot as it
    /// is now, in its turn's folder, with what the turn's commands get in
    /// their environment. A command runs in the background, its end told
    /// as any background command's is; any other call's result is the
    /// command's. A call that reads or changes its turn's own state has no
    /// turn to run in, and says so. Its agent kills it by its handle
    /// through `stopper` until its command can be killed another way.
    async fn run(&self, run: LiftedRun, cord: Cord, stopper: Stopper) {
        let mut stopper = stopper;
        let LiftedRun {
            process,
            turn,
            call,
            bot,
            workspace,
            model,
            effort,
            speed,
            ruling,
            confined,
        } = run;
        let (sender, receiver) = oneshot::channel();
        let Some(workspace) = workspace.map(PathBuf::from) else {
            self.collect(
                &bot.name,
                turn,
                process,
                &call.call_id,
                receiver,
                None,
                None,
                false,
            );
            let _ = sender.send(Err(Error::new("workspace_required")));
            return;
        };
        let environment = commands_environment(
            &bot,
            &model,
            (&bot.name, bot.bot_id),
            turn,
            (effort.as_deref(), speed),
            bot.created_by.as_deref().zip(bot.created_by_id),
        );
        let root = workspace.clone();
        let outputs = Outputs::of(&bot, root.clone(), self.registry.daemon());
        // As its turn would prepare it, its gates having allowed it: the
        // command rules as its round was announced still refuse a
        // forbidden command.
        let prepared = if let Some(tool) = bot.declared(&call.name) {
            agent_runtime::tools::check_declared(tool, &call.arguments)
                .map(|()| Prepared::Declared(tool.result.clone()))
        } else if bot.calls(&call.name) {
            self.registry.prepare(&call.name, &call.arguments)
        } else {
            Err(Error::with("tool_not_available", call.name.as_str()))
        };
        let prepared = prepared.and_then(|prepared| match ruling.as_deref().map(Ruling::read) {
            Some(Ok(Ruling::Forbidden(why))) => Err(Error::with("command_forbidden", why.as_str())),
            Some(Err(error)) => Err(error),
            _ => Ok(prepared),
        });
        let sandbox = match (&prepared, confined) {
            // A sandboxed bot's read, which the daemon does outside any
            // sandbox, keeps out of the folders no sandboxed bot reads.
            (Ok(Prepared::Read { .. }), _) if bot.sandboxed() => Some(Arc::new(
                Policy::reads(self.registry.daemon()).with_readable(&bot.settings.readable),
            )),
            (Ok(Prepared::WebFetch(_)), _) => fetch_sandbox(&bot.settings, self.registry.daemon()),
            (Ok(_), true) => {
                let (settings, daemon, id, root) = (
                    bot.settings.clone(),
                    self.registry.daemon().clone(),
                    bot.bot_id,
                    root.clone(),
                );
                match tokio::task::spawn_blocking(move || {
                    bot_sandbox(&settings, &root, id, &daemon)
                })
                .await
                .map_err(|_| Error::new("sandbox_unavailable"))
                .flatten()
                .and_then(|policy| {
                    let daemon = self.registry.daemon();
                    Policy::for_call(policy.map(Arc::new), daemon, turn, &call.call_id)
                }) {
                    Ok(policy) => policy,
                    Err(error) => {
                        self.collect(
                            &bot.name,
                            turn,
                            process,
                            &call.call_id,
                            receiver,
                            None,
                            None,
                            false,
                        );
                        let _ = sender.send(Err(error));
                        return;
                    }
                }
            }
            _ => None,
        };
        // A pause or a kill that came while it was readied stops it before
        // it starts.
        let prepared = prepared.and_then(|prepared| {
            cord.check()?;
            stopper.check()?;
            Ok(prepared)
        });
        let terminal = matches!(prepared, Ok(Prepared::Terminal { .. }));
        let detached = matches!(prepared, Ok(Prepared::Detach { .. }));
        let spill = (outputs.clone()).map(|outputs| outputs.spill(turn, &call.call_id));
        self.collect(
            &bot.name,
            turn,
            process,
            &call.call_id,
            receiver,
            outputs,
            terminal.then(|| self.registry.clone()),
            detached,
        );
        match prepared {
            Ok(Prepared::Shell {
                command,
                timeout_ms,
                workdir,
                ..
            }) => match self.registry.queue() {
                Ok(queued) => {
                    self.running_as(process, ProcessKind::Background, &command);
                    self.registry.background(
                        self.registry.cord(),
                        stopper,
                        bot.bot_id,
                        command,
                        Prepared::folder(&workspace, workdir.as_deref()),
                        timeout_ms,
                        environment,
                        sandbox,
                        queued,
                        sender,
                        spill,
                    )
                }
                Err(error) => {
                    let _ = sender.send(Err(error));
                }
            },
            // Started as its handle, its first output left unread for a
            // write or its end, which is told as a background command's.
            Ok(Prepared::Terminal {
                command, workdir, ..
            }) => {
                self.running_as(process, ProcessKind::Terminal, &command);
                let registry = self.registry.clone();
                let folder = Prepared::folder(&workspace, workdir.as_deref());
                tokio::spawn(async move {
                    let _ = registry
                        .terminal(
                            bot.bot_id,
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
                });
            }
            Ok(Prepared::WriteStdin {
                handle,
                chars,
                yield_ms,
                kill,
            }) => {
                let (registry, store, handles) = (
                    self.registry.clone(),
                    self.store.clone(),
                    self.handles.clone(),
                );
                tokio::spawn(async move {
                    let typed = cord.until_pulled(registry.until_stopped(
                        stopper,
                        registry.write_stdin(bot.bot_id, handle, &chars, yield_ms, kill, sandbox),
                    ));
                    let typed = match typed.await {
                        Err(error) if error.code == "terminal_not_running" => not_a_terminal(
                            &store, &registry, &handles, &bot.name, handle, kill, error,
                        )
                        .await
                        .flatten(),
                        typed => typed,
                    };
                    let _ = sender.send(typed);
                });
            }
            // Its handle is the call's, which runs on past the daemon as any
            // detached command does, found again by what its start records.
            Ok(Prepared::Detach { command, workdir }) => {
                let (registry, store) = (self.registry.clone(), self.store.clone());
                let folder = Prepared::folder(&workspace, workdir.as_deref());
                tokio::spawn(async move {
                    let sandboxed = sandbox.is_some();
                    let started = registry
                        .detached(
                            cord,
                            stopper,
                            &command,
                            &folder,
                            &environment,
                            sandbox,
                            sender,
                        )
                        .await;
                    if let Ok(detached) = started {
                        let _ = store
                            .op("process_detached", move |db| {
                                db.process_detached(process, detached, sandboxed, &command)
                            })
                            .await;
                    }
                });
            }
            Ok(Prepared::Declared(result)) => {
                let _ = sender.send(Ok(Outcome::text(result)));
            }
            Ok(
                Prepared::Wait { .. }
                | Prepared::Agents(_)
                | Prepared::History { .. }
                | Prepared::HistoryAudit(_)
                | Prepared::HistorySearch { .. }
                | Prepared::WebSearch(_)
                | Prepared::Read {
                    source: ReadSource::Result { .. } | ReadSource::Artifact { .. },
                    ..
                },
            ) => {
                let _ = sender.send(Err(Error::with(
                    "turn_ended",
                    format!(
                        "{} reads or changes its turn, which ended before its approval came",
                        call.name
                    ),
                )));
            }
            // Its agent may kill it by its handle, as a background command.
            Ok(prepared) => {
                let registry = self.registry.clone();
                tokio::spawn(async move {
                    let ran = cord
                        .until_pulled(registry.until_stopped(
                            stopper,
                            registry.execute(prepared, &workspace, &environment, sandbox),
                        ))
                        .await;
                    let _ = sender.send(ran);
                });
            }
            Err(error) => {
                let _ = sender.send(Err(error));
            }
        }
    }

    /// Record that lifted call `process` now runs as a command of `kind`,
    /// beside its start: its row lists it so from here.
    fn running_as(&self, process: i64, kind: ProcessKind, command: &str) {
        let (store, listed) = (self.store.clone(), listed(command));
        tokio::spawn(async move {
            let _ = store
                .op("process_running_as", move |db| {
                    db.process_running_as(process, kind, &listed)
                })
                .await;
        });
    }

    /// Watch again each detached command in `rows`, which an earlier
    /// daemon started: one that still runs is stopped by its handle and its
    /// end told as it comes; one that ended, or whose leader did, while no
    /// daemon watched is recorded ended now, with the exit code its shell
    /// recorded, if any, and told.
    pub async fn adopt(&self, rows: Vec<DetachedRow>) {
        for row in rows {
            let (sender, receiver) = oneshot::channel();
            let elapsed = Duration::from_millis(now_ms().saturating_sub(row.started_ms as u64));
            let stopper = self.registry.stopper(row.id);
            (self.registry)
                .adopt(stopper, row.detached, row.sandboxed, elapsed, sender)
                .await;
            self.collect(
                &row.bot,
                row.turn,
                row.id,
                &row.call_id,
                receiver,
                None,
                None,
                true,
            );
        }
    }

    /// Record a background command's result when it arrives and wake those
    /// waiting on its handle. A terminal's, `terminal`, stays in the
    /// registry with its end until then, so a poll never finds it gone
    /// with no result. A detached command, `outlives`, runs on when the
    /// daemon stops: no result then is no end, and the daemon that opens
    /// the store next looks for it again.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn collect(
        &self,
        bot: &str,
        turn: i64,
        id: i64,
        call_id: &str,
        receiver: oneshot::Receiver<Result<Outcome>>,
        outputs: Option<Outputs>,
        terminal: Option<Registry>,
        outlives: bool,
    ) {
        let (store, handles, failures, call_id_for_refs, bot) = (
            self.store.clone(),
            self.handles.clone(),
            self.failures.clone(),
            call_id.to_owned(),
            bot.to_owned(),
        );
        // A detached command runs on past the daemon: its collector lets
        // the store go as the daemon stops, recording no end. Any other's
        // end the daemon's stop waits for, as the stop ends it.
        let stopping = outlives.then(|| self.registry.until_stopping());
        let recorded = (!outlives).then(|| self.registry.recording());
        // The file its shell recorded how it exited in, for a daemon that
        // is not its parent, goes once its end is recorded.
        let exit = outlives.then(|| self.registry.exit_file(id)).flatten();
        tokio::spawn(async move {
            let _recorded = recorded;
            let received = match stopping {
                Some(stopping) => tokio::select! {
                    received = receiver => received,
                    () = stopping => return,
                },
                None => receiver.await,
            };
            let result = match received {
                Ok(result) => result,
                Err(_) if outlives => return,
                Err(_) => fail("process_lost"),
            };
            // Whether it failed, as whoever ran it said.
            let (value, failed, artifacts, files) = match result {
                Ok(outcome) => {
                    let failed = outcome.failed;
                    let outcome = match outputs {
                        Some(outputs) if !outcome.artifacts.is_empty() => {
                            outputs.keep(outcome, turn, &call_id_for_refs).await
                        }
                        _ => outcome,
                    };
                    let mut outcome = packed(annotate(outcome, turn, &call_id_for_refs)).await;
                    let artifacts = std::mem::take(&mut outcome.artifacts);
                    let files = std::mem::take(&mut outcome.files);
                    // Pictures run to megabytes: copied into the result
                    // off the runtime thread.
                    let value = match outcome.parts.is_empty() {
                        true => lifted_result(&outcome),
                        false => tokio::task::spawn_blocking(move || lifted_result(&outcome))
                            .await
                            .unwrap_or_else(|_| json!({"error":"process_lost"})),
                    };
                    (value, failed, artifacts, files)
                }
                Err(error) => (
                    json!({"error":error.code,"detail":error.detail}),
                    true,
                    Vec::new(),
                    Files::default(),
                ),
            };
            // Commit the result and overflow together before waking waiters.
            // Report storage failures to the service instead of stranding waiters.
            // A bot at rest is told it ended in the same job; one with a
            // turn running hears at that turn's end, unless a wait takes it.
            match store
                .op("process_finish", move |db| {
                    db.process_finish(id, &value, failed, &artifacts, &files)?;
                    files.recorded();
                    Ok((value, db.tell_finished(&bot)?))
                })
                .await
            {
                Ok((value, ready)) => {
                    handles.process_finished(id, value);
                    if ready {
                        handles.turn_ready();
                    }
                    if let Some(exit) = exit {
                        tokio::task::spawn_blocking(move || std::fs::remove_file(exit));
                    }
                }
                Err(error) => {
                    // A closed receiver means the service has already exited.
                    let _ = failures.send(error);
                }
            }
            if let Some(registry) = terminal {
                registry.forget_terminal(id);
            }
        });
    }
}

/// The start of `command` its process row lists it by, copied.
pub(super) fn listed(command: &str) -> String {
    listed_command(command).to_owned()
}

/// Stop `handle`, a command of `bot`'s with no terminal: a call a message
/// lifted, still waiting for its verdict or answer, is withdrawn, never
/// run; a background command is killed. Its end is this result, so nothing
/// tells it later. `None` when it is neither.
pub(super) async fn stop_handle(
    store: &Store,
    registry: &Registry,
    handles: &Handles,
    bot: &str,
    handle: i64,
) -> Result<Option<Outcome>> {
    let (bot, registry) = (bot.to_owned(), registry.clone());
    let stopped = store
        .op("stop_handle", move |db| {
            if let Some(ended) = db.lifted_stop(&bot, handle)? {
                db.saw_end(handle)?;
                return Ok(Some(Some(ended)));
            }
            // Marked seen first: once killed, its end is recorded as it
            // comes, untold. A lifted terminal that started since the kill
            // looked for it has given up its place for its own: ended so.
            if db.runs_for(&bot, handle)?
                && (registry.stop(handle) || registry.end_terminal(handle))
            {
                db.saw_end(handle)?;
                return Ok(Some(None));
            }
            Ok(None)
        })
        .await?;
    let name = format!("proc:{handle}");
    Ok(match stopped {
        Some(Some(Lifted::Ended { result, ready })) => {
            handles.lifted_lapses(handle, None);
            handles.process_finished(handle, result.clone());
            if ready {
                handles.turn_ready();
            }
            Some(Outcome::text(
                json!({"handle":name,"stopped":true,"ran":result["ran"],"detail":result["detail"]})
                    .to_string(),
            ))
        }
        Some(_) => Some(Outcome::text(
            json!({"handle":name,"stopped":true,"ran":true}).to_string(),
        )),
        None => None,
    })
}

/// Why `write_stdin` found no terminal `handle`: `error`, unless the
/// handle is a command of `bot`'s that runs without a terminal.
async fn no_terminal(store: &Store, bot: &str, handle: i64, error: Error) -> Result<Error> {
    let bot = bot.to_owned();
    let runs = store
        .op("runs_for", move |db| db.runs_for(&bot, handle))
        .await?;
    Ok(match runs {
        true => Error::with(
            "not_a_terminal",
            format!(
                "proc:{handle} is a background command, not a terminal: write_stdin types only into commands started with tty=true; kill=true ends it, and wait on it reports how it ended"
            ),
        ),
        false => error,
    })
}

/// What a `write_stdin` of `bot`'s that found no terminal `handle` comes
/// to: with `kill`, a command of the bot's without one is stopped all the
/// same; otherwise why there was none.
pub(super) async fn not_a_terminal(
    store: &Store,
    registry: &Registry,
    handles: &Handles,
    bot: &str,
    handle: i64,
    kill: bool,
    error: Error,
) -> Result<Result<Outcome>> {
    if kill && let Some(stopped) = stop_handle(store, registry, handles, bot, handle).await? {
        return Ok(Ok(stopped));
    }
    Ok(Err(no_terminal(store, bot, handle, error).await?))
}

/// A lifted call's result as its command's: its output's own fields, but
/// for a `parts` of its own, as that name is the result's, for the pictures
/// that go with it to the wait that collects it.
fn lifted_result(outcome: &Outcome) -> Value {
    let mut value = serde_json::from_str::<Value>(&outcome.output)
        .ok()
        .filter(|value| value.get("parts").is_none())
        .unwrap_or(json!({"output":outcome.output}));
    if !outcome.parts.is_empty() {
        if !value.is_object() {
            value = json!({"output":outcome.output});
        }
        value["parts"] = json!(outcome.parts);
    }
    value
}

/// When `at` was, in milliseconds since the Unix epoch.
fn epoch_ms(at: tokio::time::Instant) -> u64 {
    now_ms().saturating_sub(at.elapsed().as_millis() as u64)
}

/// Read off the runtime thread the links a sandboxed bot's writes pass
/// on their way, into each call, so that judging the calls reads no file
/// ([`agent_runtime::sandbox::learn`]); each again when `fresh`. The calls
/// move to the blocking thread and back, never copied.
async fn learn_links(
    record: &Bot,
    calls: &mut Vec<ToolCall>,
    workspace: &std::path::Path,
    fresh: bool,
) {
    if let Some(learn) = record.links_to_learn(calls, workspace, fresh) {
        let mut taken = std::mem::take(calls);
        *calls = tokio::task::spawn_blocking(move || {
            learn(&mut taken);
            taken
        })
        .await
        .unwrap_or_else(|join| std::panic::resume_unwind(join.into_panic()));
    }
}

/// The strip that withholds every thinking block a failed request replayed,
/// when the failure is a 400. A 400 is final for its body, and a replayed
/// block the provider cannot verify or decrypt is documented to fail with
/// one: no published error type names it, and the message is not matched.
/// The same holds for a Responses reasoning item's encrypted content, and
/// such an item goes whole or not at all: one sent without it names an
/// item the provider never kept. The call sends the body once more without
/// that thinking, and the bot keeps it out only once a request without it
/// is accepted. Server errors are retried with the body unchanged.
fn withhold_thinking(context: &Context, error: &Error) -> Option<Strip> {
    let window = context.window.as_ref()?;
    let replayed = match window.family {
        agent_runtime::codec::Family::Anthropic => window
            .ids
            .iter()
            .zip(&window.thinking)
            .any(|(id, bytes)| *bytes > 0 && !context.thinking.strips(*id)),
        // Which items are reasoning is known only once read.
        agent_runtime::codec::Family::Responses => {
            window.ids.iter().any(|id| !context.thinking.strips(*id))
        }
    };
    (replayed && error.code == "provider_http_400")
        .then(|| Strip::from(window.ids[window.ids.len() - 1] + 1))
}

/// Whether the bot may search the web: its provider declares the search
/// when it offers one, and a fork's allowed list narrows it as any tool.
/// A search its `steps_only` keeps is not declared: a model's own search
/// is no step a script can take.
fn searches(record: &agent_runtime::store::Bot) -> bool {
    record.calls("web_search") && !record.steps_only("web_search")
}

/// Whether a turn whose budget is spent makes one more call, without tool
/// calls: one that has called under it, for an answer, a summary or a failed
/// attempt, answers on it, unless a call for a budget already went.
fn wraps_up(model_rounds: usize, wrapped: bool) -> bool {
    model_rounds > 0 && !wrapped
}

/// The budget a call already spent, whose next call goes without tool
/// calls as the turn's last. No call's work is known before it is made, so
/// none is predicted: that last call may overshoot the cap.
fn budget_reached(record: &agent_runtime::store::Bot) -> Option<Limit> {
    record
        .room()
        .filter(|&(left, _)| left == 0)
        .map(|(_, limit)| limit)
}

/// The input tokens a call's request sent new, as the work measure counts
/// them, and the newest node it sent: of what the answering model read, the
/// share of the request its history items after the newest node the bot's
/// calls have read or written take. One pass over those items alone, from
/// the window the turn holds: no read, whatever the history's length. A bot
/// whose calls have read nothing sends all of it new.
fn added_input(
    record: &agent_runtime::store::Bot,
    context: &Context,
    tools: &serde_json::value::RawValue,
    usage: &agent_runtime::provider::Usage,
) -> (u64, Option<i64>) {
    let input = usage
        .models
        .last()
        .map_or(usage.input_tokens, |m| m.input_tokens);
    let Some(window) = &context.window else {
        return (input, record.work.read);
    };
    let sent = window.ids.last().copied();
    let Some(read) = record.work.read else {
        return (input, sent);
    };
    let new: u64 = (window.ids.iter().rev())
        .zip(window.sizes.iter().rev())
        .take_while(|(id, _)| **id > read)
        .map(|(_, size)| u64::from(*size))
        .sum();
    let whole = context.usage().bytes + record.instructions.len() + tools.get().len();
    (agent_runtime::store::share(input, new, whole as u64), sent)
}

/// Whether the turn may make another model call.
fn calls_left(record: &agent_runtime::store::Bot, model_rounds: usize) -> bool {
    model_rounds < record.settings.max_rounds() && record.exhausted().is_none()
}

/// `text` in pieces of at most `most` bytes, cut at character boundaries:
/// the whole of it, borrowed, for any delta under that, an empty one too.
fn pieces(text: &str, most: usize) -> impl Iterator<Item = &str> {
    let mut rest = Some(text);
    std::iter::from_fn(move || {
        let text = rest.take()?;
        let mut at = text.len().min(most);
        while !text.is_char_boundary(at) {
            at -= 1;
        }
        let (piece, tail) = text.split_at(at);
        rest = (!tail.is_empty()).then_some(tail);
        Some(piece)
    })
}

/// Failures of the provider's pace, capacity, or transport, none of which say
/// anything about the request. Every 5xx is one, as Anthropic's SDK treats it
/// (anthropic-sdk-python 4421d56, `_should_retry`): a CDN's 520 says no more
/// than a 502. A response the provider failed for a cause of its own
/// (`provider_response_failed`) is one, as Codex retries it. Model-level
/// outcomes (`provider_incomplete`) and client errors are final.
fn retryable(code: &str) -> bool {
    matches!(
        code,
        "provider_rate_limited"
            | "provider_overloaded"
            | "provider_server_error"
            | "provider_response_failed"
            | "provider_http_429"
            | "provider_stream_failed"
            | "provider_stream_stalled"
            | "provider_login_refreshed"
            | "provider_signature_expired"
            | "provider_login_throttled"
            | "provider_plan_unavailable"
            | "truncated_sse_frame"
            | "provider_admission_timeout"
            | "provider_socket_expired"
    ) || code.starts_with("provider_connection_")
        || code.starts_with("provider_http_5")
}

/// A try that ended because the provider sent nothing for a bound: none of
/// the model's output for the stall bound, or no answer for the read bound.
/// That bound limits each such try, so its wait does not count against the
/// call's time budget, and the call gets its retries by count, as Codex's
/// stream retries go.
fn silence(code: &str) -> bool {
    matches!(
        code,
        "provider_stream_stalled" | "provider_connection_timeout"
    )
}

/// Failures for the provider's capacity, which a faster tier's call goes
/// again at standard after: refusals for pace or overload, and a response
/// it failed for a cause of its own. Never a refusal of the tier itself
/// (`provider_speed_refused`), nor any other client error.
fn capacity(code: &str) -> bool {
    agent_runtime::provider::paced(code) || code == "provider_response_failed"
}

/// Causes a person can fix that refuse a turn's start, which hold it in
/// line until they are: a provider the config lacks, no folder to work in.
/// A bot's budget is a lifetime cap no request raises, so it ends the turn.
pub fn held_at_start(code: &str) -> bool {
    matches!(code, "provider_unavailable" | "workspace_required")
}

/// Causes a person can fix, which hold the turn until they are: a login
/// refused or expired, AWS keys expired or the AWS CLI unable to give any
/// (an SSO session to sign in again; the next try asks the CLI again), a
/// key the daemon started without, a key or account the provider refuses,
/// a provider quota spent. The bot's and the turn's own token caps are
/// limits their makers set, and end it.
fn held(code: &str) -> bool {
    matches!(
        code,
        "provider_login_rejected"
            | "provider_login_expired"
            | "provider_login_unavailable"
            | "provider_aws_credentials_expired"
            | "provider_aws_credentials_unavailable"
            | "provider_quota_exhausted"
            | "provider_key_unavailable"
            | "provider_http_401"
            | "provider_http_403"
    )
}

/// A stream that stalled on this request stalls again when resent at once
/// with the same context: its retries start at 2 s.
const STALL_START: u32 = 3;

/// The wait a server error's response asked for, when it is one a retry
/// takes: up to a minute, as the OpenAI and Anthropic SDKs take it.
fn asked(error: &Error) -> Option<std::time::Duration> {
    let ms = error.facts.as_ref()?.get("retry_after_ms")?.as_u64()?;
    (ms <= 60_000).then(|| std::time::Duration::from_millis(ms))
}

/// Retry backoffs at least this long park the turn instead of sleeping in it.
const BACKOFF_PARK: std::time::Duration = std::time::Duration::from_secs(1);

/// 250 ms doubling to 30 s, spread by up to a fifth either way so several
/// daemons on one key do not retry in step. Deterministic per turn and
/// attempt, so it costs a few integer operations.
pub(super) fn backoff(attempt: u32, seed: u64) -> std::time::Duration {
    let base = 250u64.saturating_mul(1u64 << (attempt.saturating_sub(1)).min(7));
    let base = base.min(30_000);
    let mut x = seed ^ (u64::from(attempt) << 32) ^ 0x9E37_79B9_7F4A_7C15;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    let spread = (x % 41) as i64 - 20; // -20..=20 percent
    std::time::Duration::from_millis((base as i64 + base as i64 * spread / 100).max(1) as u64)
}

/// Where a bot's cut outputs go whole: the outputs folder its settings
/// name, and what decides whether its sandbox may write there.
#[derive(Clone)]
pub(super) struct Outputs {
    folder: PathBuf,
    settings: Settings,
    root: PathBuf,
    daemon: agent_runtime::sandbox::Daemon,
}

impl Outputs {
    /// The bot's, when its settings name a folder, its sandbox rooted at
    /// `root`.
    pub(super) fn of(
        bot: &Bot,
        root: PathBuf,
        daemon: &agent_runtime::sandbox::Daemon,
    ) -> Option<Self> {
        Some(Outputs {
            folder: PathBuf::from(bot.settings.outputs.as_ref()?),
            settings: bot.settings.clone(),
            root,
            daemon: daemon.clone(),
        })
    }

    /// Write each retained stream of `outcome` whole to a file of its own,
    /// `TURN-CALL_ID-STREAM`, in place of the store's copy, off the runtime
    /// thread. Only while the bot's sandbox cannot write the folder: a
    /// command that could would put a link there for the daemon to follow.
    /// Files are made new, never through a link, readable by their owner
    /// alone. A stream that cannot be written stays in the store.
    pub(super) async fn keep(self, mut outcome: Outcome, turn: i64, call_id: &str) -> Outcome {
        if outcome.artifacts.is_empty() {
            return outcome;
        }
        let name = file_name(call_id);
        let artifacts = std::mem::take(&mut outcome.artifacts);
        // A turn stopped while this runs drops what it returns, and the
        // files with it: no record will name them.
        let kept = tokio::task::spawn_blocking(move || {
            if self.exposed() {
                return Kept {
                    stored: artifacts,
                    files: Files::default(),
                };
            }
            let mut stored = Vec::new();
            let mut written = Vec::new();
            for (stream, data) in artifacts {
                let Some(whole) = data.whole() else {
                    stored.push((stream, data));
                    continue;
                };
                let file = self.folder.join(format!("{turn}-{name}-{stream}"));
                match write_new(&file, whole).ok().and(file.to_str()) {
                    Some(path) => written.push((stream, path.to_owned(), data)),
                    None => stored.push((stream, data)),
                }
            }
            // The store commits only where a file is: its name must last
            // as its bytes do, or the store keeps them after all.
            if !written.is_empty()
                && std::fs::File::open(&self.folder)
                    .and_then(|folder| folder.sync_all())
                    .is_err()
            {
                for (stream, path, data) in written.drain(..) {
                    let _ = std::fs::remove_file(path);
                    stored.push((stream, data));
                }
            }
            let files = written
                .into_iter()
                .map(|(stream, path, _)| (stream, path))
                .collect();
            Kept {
                stored,
                files: Files::new(files),
            }
        })
        .await;
        // A task that failed took the data with it: the cut text stands alone.
        if let Ok(Kept { stored, files }) = kept {
            outcome.artifacts = stored;
            outcome.files = std::mem::take(&mut outcome.files).join(files);
        }
        outcome
    }

    /// Where a command's streams go whole as it runs, past the bound, as
    /// `keep` would name their files: only while the bot's sandbox cannot
    /// write the folder, as `keep` checks, there when one passes it.
    pub(super) fn spill(self, turn: i64, call_id: &str) -> Spill {
        Spill {
            folder: self.folder.clone(),
            name: format!("{turn}-{}", file_name(call_id)),
            usable: Arc::new(move || !self.exposed()),
        }
    }

    /// Whether the bot's commands may write the folder, made first so the
    /// answer is about the folder itself, or it is not a folder. A sandbox
    /// that can't be built counts as one that may.
    fn exposed(&self) -> bool {
        use std::os::unix::fs::DirBuilderExt;
        let found = |path: &std::path::Path| std::fs::symlink_metadata(path).is_ok();
        let existing = self.folder.ancestors().find(|path| found(path));
        if std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.folder)
            .is_err()
            || !std::fs::symlink_metadata(&self.folder).is_ok_and(|found| found.is_dir())
        {
            return true;
        }
        // Folders it made last only once the folders that name them are
        // synced; the folder itself is synced with what is written in it.
        if existing != Some(self.folder.as_path()) {
            for parent in self.folder.ancestors().skip(1) {
                if std::fs::File::open(parent)
                    .and_then(|folder| folder.sync_all())
                    .is_err()
                {
                    return true;
                }
                if Some(parent) == existing {
                    break;
                }
            }
        }
        match Policy::new(
            self.settings.sandbox,
            Some(&self.root),
            &self.settings.writable,
            self.settings.network,
            &self.daemon,
        ) {
            Ok(Some(policy)) => policy.can_write(&self.folder),
            // Unconfined, its commands may write whatever the daemon may.
            Ok(None) => false,
            Err(_) => true,
        }
    }
}

/// Put in the result of each background command an earlier daemon lost
/// while it ran, `lost`, what its streams' files hold: the output it read
/// before it ended, shown as a finished command's is, and the files named
/// where they hold more. Only where its bot's commands may not write the
/// folder, as `keep` writes there: a file one put there is not read.
pub(super) async fn lost_outputs(
    store: &Store,
    registry: &Registry,
    lost: Vec<LostRow>,
) -> Result<()> {
    if lost.is_empty() {
        return Ok(());
    }
    let mut lost_by_bot: HashMap<String, Vec<LostRow>> = HashMap::new();
    for row in lost {
        lost_by_bot.entry(row.bot.clone()).or_default().push(row);
    }
    let names: Vec<String> = lost_by_bot.keys().cloned().collect();
    let bots: Vec<Bot> = store
        .read("lost_bots", move |db| {
            Ok(names
                .iter()
                .filter_map(|name| db.inspect(name).ok())
                .collect())
        })
        .await?;
    let daemon = registry.daemon().clone();
    let found = tokio::task::spawn_blocking(move || {
        let (mut found, mut shown) = (Vec::new(), Vec::new());
        for bot in bots {
            let Some(rows) = lost_by_bot.remove(&bot.name) else {
                continue;
            };
            let root = PathBuf::from(bot.workspace.clone().unwrap_or_default());
            let Some(outputs) = Outputs::of(&bot, root, &daemon) else {
                continue;
            };
            if outputs.exposed() {
                continue;
            }
            for row in rows {
                let name = format!("{}-{}", row.turn, file_name(&row.call_id));
                let streams = ["stdout", "stderr"].map(|stream| {
                    let kept =
                        agent_runtime::tools::retained_stream(&outputs.folder, &name, stream);
                    (stream, kept)
                });
                if streams.iter().all(|(_, kept)| kept.is_none()) {
                    continue;
                }
                let mut result = json!({"error":"process_lost"});
                let mut files = Vec::new();
                for (stream, kept) in streams {
                    let Some((text, file)) = kept else {
                        result[stream] = json!("");
                        continue;
                    };
                    result[stream] = json!(text);
                    match file {
                        Some(file) => files.push((stream, file)),
                        // Shown whole, as a stream within a preview is: its
                        // file goes once the result holds it.
                        None => shown.push(outputs.folder.join(format!("{name}-{stream}"))),
                    }
                }
                // Named as `annotate` names a finished command's files.
                if !files.is_empty() {
                    let refs: Vec<String> = (files.iter())
                        .map(|(stream, _)| format!("{}/{}/{stream}", row.turn, row.call_id))
                        .collect();
                    result["artifacts"] = json!(refs);
                    result["files"] = json!(files.iter().map(|(_, file)| file).collect::<Vec<_>>());
                }
                found.push((row.id, result, files));
            }
        }
        (found, shown)
    })
    .await
    .map_err(|_| Error::new("tool_outcome_failed"))?;
    let (found, shown) = found;
    if found.is_empty() {
        return Ok(());
    }
    store
        .op("lost_output", move |db| {
            for (id, result, files) in found {
                db.lost_output(id, &result, &files)?;
            }
            Ok(())
        })
        .await?;
    let _ = tokio::task::spawn_blocking(move || {
        for path in shown {
            let _ = std::fs::remove_file(path);
        }
    })
    .await;
    Ok(())
}

/// A call's id as part of a file's name: letters, digits, `_` and `-`.
fn file_name(call_id: &str) -> String {
    call_id
        .chars()
        .map(
            |c| match c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                true => c,
                false => '_',
            },
        )
        .collect()
}

/// A call's cut streams once kept: those the store keeps, and the files
/// that hold the others.
struct Kept {
    stored: Vec<(&'static str, Retained)>,
    files: Files,
}

/// `data` to a new file at `path`, never through a link, on disk before
/// it returns, as the store's commit is.
fn write_new(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    if let Err(error) = file.write_all(data).and_then(|()| file.sync_all()) {
        let _ = std::fs::remove_file(path);
        return Err(error);
    }
    Ok(())
}

/// Pack the streams the store will keep, off the runtime thread, so the
/// store's one writer, which every bot's turns share, only inserts them:
/// compressing a mebibyte there held every other bot's writes behind it.
/// An outcome with nothing to pack goes straight on.
pub(super) async fn packed(mut outcome: Outcome) -> Outcome {
    if !outcome.artifacts.iter().any(|(_, data)| data.packs()) {
        return outcome;
    }
    let artifacts = std::mem::take(&mut outcome.artifacts);
    let packed = tokio::task::spawn_blocking(move || {
        (artifacts.into_iter())
            .map(|(stream, data)| (stream, data.packed()))
            .collect()
    })
    .await;
    // A task that failed took the data with it: the cut text stands alone,
    // as when keeping it in a file fails.
    if let Ok(packed) = packed {
        outcome.artifacts = packed;
    }
    outcome
}

/// Name retained streams in the model-facing result so the model can read
/// them back: `TURN/CALL_ID/STREAM`, and the files that hold any of them
/// whole, by path.
pub(super) fn annotate(mut outcome: Outcome, turn: i64, call_id: &str) -> Outcome {
    if outcome.artifacts.is_empty() && outcome.files.is_empty() {
        return outcome;
    }
    let refs: Vec<String> = (outcome.artifacts.iter().map(|(stream, _)| *stream))
        .chain(outcome.files.iter().map(|(stream, _)| *stream))
        .map(|stream| format!("{turn}/{call_id}/{stream}"))
        .collect();
    if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&outcome.output)
        && value.is_object()
    {
        value["artifacts"] = json!(refs);
        if !outcome.files.is_empty() {
            let files: Vec<&str> = outcome
                .files
                .iter()
                .map(|(_, file)| file.as_str())
                .collect();
            value["files"] = json!(files);
        }
        outcome.output = value.to_string();
    }
    outcome
}

/// The pictures a lifted call's client answered with, taken out of the
/// results a wait hands over to follow its words as pictures.
fn pictures_of(
    results: &mut BTreeMap<String, Arc<Value>>,
) -> Result<Vec<agent_runtime::codec::Part>> {
    let mut parts = Vec::new();
    for result in results.values_mut() {
        if result.get("parts").is_none() {
            continue;
        }
        if let Some(taken) = Arc::make_mut(result)
            .as_object_mut()
            .and_then(|r| r.remove("parts"))
        {
            parts.extend(serde_json::from_value::<Vec<agent_runtime::codec::Part>>(
                taken,
            )?);
        }
    }
    Ok(parts)
}

/// A model reads a peer turn's outcome, not its accounting: the turn view's
/// usage, timing and identity stay with clients and out of the context. A
/// pending turn is its status; an ended one is everything its end recorded,
/// facts included.
fn for_model(results: BTreeMap<String, Arc<Value>>) -> BTreeMap<String, Arc<Value>> {
    results
        .into_iter()
        .map(|(handle, result)| match Handle::parse(&handle) {
            Ok(Handle::Message { .. }) => {
                let mut outcome = Arc::unwrap_or_clone(result);
                if let Some(fields) = outcome.as_object_mut() {
                    for key in TURN_VIEW_ACCOUNTING {
                        fields.remove(key);
                    }
                }
                (handle, Arc::new(outcome))
            }
            _ => (handle, result),
        })
        .collect()
}

/// The sandbox a confined bot's commands run in, rooted at `root`, with
/// the bot's own socket open: what its turns give each command and `lend`
/// gives a command run as the bot. Blocking: it may probe and bind.
pub(super) fn bot_sandbox(
    settings: &Settings,
    root: &std::path::Path,
    bot: i64,
    daemon: &agent_runtime::sandbox::Daemon,
) -> Result<Option<Policy>> {
    // The probe for a sandbox runs once, here off the runtime thread, also
    // for a bot from before a restart.
    agent_runtime::sandbox::available()?;
    // The bot's own socket, so its commands may use the daemon as far as a
    // sandboxed bot may; opened first, so its folder is there to be kept
    // read-only.
    let (capability, listening) = daemon.capability(bot)?.unzip();
    let policy = Policy::new(
        settings.sandbox,
        Some(root),
        &settings.writable,
        settings.network,
        daemon,
    )?;
    policy
        .map(|policy| {
            Policy {
                capability,
                listening,
                ..policy
                    .with_readable(&settings.readable)
                    .with_sockets(&settings.unix_sockets)
                    .with_domains(&settings.domains)
            }
            .served()
        })
        .transpose()
}

#[cfg(test)]
use agent_runtime::store::pinned_item;

#[derive(Clone)]
struct Context {
    window: Option<Window>,
    /// Room for the window's effort marks ([`Turn::marks_room`]).
    marks: ContextUsage,
    prefix: ContextPrefix,
    /// The items sent without their thinking blocks.
    thinking: Strip,
}
impl Context {
    fn empty() -> Self {
        Self {
            window: None,
            marks: ContextUsage::default(),
            prefix: ContextPrefix {
                bytes: Bytes::new(),
                items: 0,
                required: ContextUsage::default(),
            },
            thinking: Strip::default(),
        }
    }
    /// What the window sends, with its effort marks.
    fn usage(&self) -> ContextUsage {
        self.window.as_ref().map_or(ContextUsage::default(), |w| {
            ContextUsage {
                bytes: w.item_bytes as usize + self.marks.bytes,
                items: w.ids.len() + self.marks.items,
            }
            .with_prefix(&self.prefix)
        })
    }
    fn pressure(&self) -> ContextUsage {
        self.window.as_ref().map_or(ContextUsage::default(), |w| {
            w.unsummarized.with_prefix(&self.prefix)
        })
    }
    /// What goes ahead of the window.
    fn prefix_usage(&self) -> ContextUsage {
        ContextUsage {
            bytes: self.prefix.bytes.len(),
            items: self.prefix.items,
        }
    }
    /// Whether the window sends more pictures than a request takes.
    fn overpictured(&self) -> bool {
        self.window.as_ref().is_some_and(|w| {
            w.pictures > MOST_PICTURES
                || w.pictured
                    .iter()
                    .map(|&bytes| i64::from(bytes.max(0)))
                    .sum::<i64>()
                    > MOST_PICTURE_BYTES
        })
    }
}

/// The most pictures a request sends, and the most bytes they add beyond
/// their weight, which the context budget does not bound: Anthropic takes
/// 100 pictures and 32 MB in a request.
const MOST_PICTURES: i64 = 100;
const MOST_PICTURE_BYTES: i64 = 20 << 20;

/// A bound on what a summary's request adds to what it summarizes: the
/// request after a copy, or the frame of a request of its own.
const SUMMARY_REQUEST_BYTES: usize = 16 * 1024;

/// A summary planned at a boundary to run beside its call.
type Beside<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = Landed> + Send + 'a>>;

/// What a summary beside the call spent, counted toward the turn.
#[derive(Default)]
struct Spent {
    spend: Spend,
    rounds: usize,
}
impl Spent {
    fn count(self, record: Option<&mut agent_runtime::store::Bot>, model_rounds: &mut usize) {
        if let Some(record) = record {
            record.add(self.spend);
        }
        *model_rounds += self.rounds;
    }
}

/// How long summaries held the turn, and the retries and pacing of those
/// beside its calls, kept outside the rounds so what an interrupt cuts
/// short still counts toward the turn's.
#[derive(Default)]
pub struct SideCounts {
    summary_ms: AtomicU64,
    retries: AtomicU64,
    paced_ms: AtomicU64,
}

/// Time from now until dropped, added to a summary counter.
struct Held<'a> {
    started: std::time::Instant,
    into: &'a AtomicU64,
}
impl<'a> Held<'a> {
    fn from_now(into: &'a AtomicU64) -> Self {
        Held {
            started: std::time::Instant::now(),
            into,
        }
    }
}
impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.into.fetch_add(elapsed_ms(self.started), Relaxed);
    }
}

/// A summary's own accounting, added to its [`SideCounts`] when it ends or
/// is cancelled.
struct Counted<'a> {
    spent: Accounting,
    into: &'a SideCounts,
}
impl Drop for Counted<'_> {
    fn drop(&mut self) {
        let (retries, paced_ms) = self.spent.totals();
        self.into.retries.fetch_add(retries, Relaxed);
        self.into.paced_ms.fetch_add(paced_ms, Relaxed);
    }
}

/// A summary started after its turn ended that stops before it lands.
pub struct Unlanded(Option<(Arc<Turn>, Arc<Ahead>)>);

impl Drop for Unlanded {
    fn drop(&mut self) {
        if let Some((turn, ahead)) = self.0.take() {
            turn.abandon(&ahead);
        }
    }
}

/// A summary started after its turn ended, run beside the run loop.
pub type Tail = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// Every bot's summary started as one of its turns ended, by bot, from
/// when that turn plans it until it is installed or comes to nothing.
pub type Aheads = Arc<std::sync::Mutex<HashMap<String, Arc<Ahead>>>>;

/// The summary `bot`'s last turn started, if one is running, comes to
/// nothing: its call stops, whoever waits for it goes on without it, and
/// a bot made later under the name does not find it.
pub fn drop_ahead(aheads: &Aheads, bot: &str) {
    let dropped = aheads.lock().unwrap_or_else(|e| e.into_inner()).remove(bot);
    if let Some(ahead) = dropped {
        ahead.stop();
        ahead
            .landed
            .store(true, std::sync::atomic::Ordering::Release);
        ahead.told.notify_waiters();
    }
}

/// Every summary started as a turn ended stops its call; each still bills
/// what it spent and lands with nothing written.
pub fn stop_aheads(aheads: &Aheads) {
    for ahead in aheads.lock().unwrap_or_else(|e| e.into_inner()).values() {
        ahead.stop();
    }
}

/// A summary started as one of the bot's turns ended, while that call's
/// cache is warm, for the view the bot's next turn sends. A turn task of
/// the bot running when it lands installs it at its next boundary, or as
/// it leaves; with none running, it installs itself as it lands. A turn
/// waits for it only when its view no longer fits or a client asked for a
/// summary, and starts no summary of its own while it runs.
pub struct Ahead {
    state: tokio::sync::Mutex<AheadState>,
    /// The most it may spend, under the bot's budget.
    share: Spend,
    /// Set when a pause or the bot's deletion stops its call.
    stopped: AtomicBool,
    halt: Notify,
    /// Set once, under `state`, as it lands.
    landed: AtomicBool,
    told: Notify,
}

#[derive(Default)]
struct AheadState {
    /// The bot's turn tasks running now.
    tasks: usize,
    /// What it wrote, landed while a task ran, until one installs it, and
    /// the bot's summary when it was planned.
    result: Option<(Landed, Option<AfterTurn>)>,
}

impl Ahead {
    fn new(share: Spend) -> Arc<Self> {
        Arc::new(Self {
            state: Default::default(),
            share,
            stopped: AtomicBool::new(false),
            halt: Notify::new(),
            landed: AtomicBool::new(false),
            told: Notify::new(),
        })
    }
    fn pending(&self) -> bool {
        !self.landed.load(std::sync::atomic::Ordering::Acquire)
    }
    fn stop(&self) {
        self.stopped
            .store(true, std::sync::atomic::Ordering::Release);
        self.halt.notify_waiters();
    }
    async fn halted(&self) {
        loop {
            let halt = self.halt.notified();
            tokio::pin!(halt);
            halt.as_mut().enable();
            if self.stopped.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            halt.await;
        }
    }
    async fn wait(&self) {
        loop {
            let told = self.told.notified();
            tokio::pin!(told);
            told.as_mut().enable();
            if !self.pending() {
                return;
            }
            told.await;
        }
    }
}

/// What a summary started at a turn's end needs once the turn is gone: the
/// bot's record, under the share of its budget the summary may spend; what
/// it keeps and what started it; the view the turn's last call sent, on
/// `model`, for a copy, and what goes ahead of the view now.
pub struct After {
    record: agent_runtime::store::Bot,
    keeps: (i64, i64),
    trigger: Value,
    last: LastCall,
    ahead: Bytes,
    model: String,
    tools: Arc<serde_json::value::RawValue>,
    /// The turn's sticky route, for the copy.
    route: std::sync::OnceLock<String>,
    handle: Arc<Ahead>,
}

/// A view past the compaction threshold: the bytes and items its summary
/// keeps, the threshold in bytes and why it was passed, the room kept for
/// the reply, and whether the view and the reply still fit the input limit
/// and the view the model's window, as the bot's last call puts it.
struct Due {
    keeps: (i64, i64),
    at: usize,
    reason: &'static str,
    reserve: usize,
    fits: bool,
}

/// How a summary beside the call ended, and what it spent.
struct Landed {
    result: Result<Summary>,
    spent: Spent,
}

/// Hold `share` against the bot's caps in `record`, or give it back: the
/// turn's own cap moves with it, so the turn's room stays as it was.
fn hold_for_bot(record: &mut agent_runtime::store::Bot, share: Spend, hold: bool) {
    let moved = |until: u64, by: u64| match hold {
        true => until.saturating_add(by),
        false => until.saturating_sub(by),
    };
    match hold {
        true => record.add(share),
        false => record.take_back(share),
    }
    if let Some(cap) = &mut record.turn_budget {
        cap.until = moved(cap.until, share.of(cap.counts));
    }
}

/// Milliseconds since `started`.
fn elapsed_ms(started: std::time::Instant) -> u64 {
    started.elapsed().as_millis() as u64
}

/// A summary call's outcome: written, to install; parked on
/// its pool until the time given; or not made, reported live.
enum Summary {
    Written(Box<Written>),
    Parked(u64),
    Skipped,
}

/// A summary written for `plan`, what its call billed, and how it was
/// requested, for the `compacted` event.
struct Written {
    plan: agent_runtime::store::CompactionPlan,
    summary: String,
    usage: Option<agent_runtime::provider::Usage>,
    request: Value,
}

/// How a summary attempt ended: recorded, parked on its pool until the
/// time given, or not made (not due, nothing to cut, or a failure reported
/// live).
enum Compaction {
    Done,
    Parked(u64),
    Skipped,
}

/// A turn over its budget after `overflow`: its view now fits, its summary
/// parked, or nothing more can be reclaimed.
enum Overflow {
    Fits(Box<Context>),
    Parked(u64),
    Stuck,
}

/// What a model call sends: the bot's window, a copy of the bot's call
/// asking for a summary, a summary request of its own over a span, with
/// the bytes of the span's thinking it leaves out and the digests it sends
/// in place of results, or the items of a request for a digest.
#[derive(Clone, Copy)]
enum Body<'a> {
    Window(&'a Context),
    Copied(Copied<'a>),
    Span(
        &'a agent_runtime::store::CompactionPlan,
        usize,
        &'a Arc<[(i64, Bytes)]>,
    ),
    Digest(&'a Bytes),
}
impl Body<'_> {
    /// Whether it is a request of the summarizer's own, off the bot's view.
    fn own(&self) -> bool {
        matches!(self, Body::Span(..) | Body::Digest(_))
    }
}

/// A summary request sent as a copy of the bot's call: what went ahead of
/// the window when it was sent, the window's first `len` items read under
/// the same elision floor and thinking strip, and the compaction request
/// after them. It shares the call's instructions, tools, model, and cache
/// key, so the provider reads what the call sent from cache.
#[derive(Clone, Copy)]
struct Copied<'a> {
    prefix: &'a Bytes,
    window: &'a Window,
    len: usize,
    thinking: Strip,
    request: &'a Bytes,
}

/// A view a summary may copy, the turn's model, which made that call, and
/// what the view sends ahead of its window now, if known.
struct Sent<'a> {
    view: SentView<'a>,
    /// `provider/model`, the bot's or the turn's override.
    model: &'a str,
    ahead: Option<Bytes>,
}

enum SentView<'a> {
    /// The view before this boundary's stubs, taken as sent through the
    /// span by the call before a new prompt or a wait.
    Current(&'a Context),
    /// A call this task made, or a parked summary copied, read again.
    Call(&'a LastCall),
}

/// The view a call sent, kept small between rounds and read again only
/// when a summary may copy it: the elision floor its window was read
/// under, the node that window starts at, the node it ends at when the
/// copy may take it whole (else it is known sent only through a summary's
/// span, as a view an earlier task's call sent is), and what went ahead of
/// it, or `None` for what the view sends there now.
struct LastCall {
    floor: i64,
    first: i64,
    last: Option<i64>,
    ahead: Option<(Bytes, usize)>,
}

impl LastCall {
    /// What a summary needs to copy `view` again, `whole` when it is
    /// exactly what a call sent.
    fn of(view: &Context, whole: bool) -> Option<Self> {
        let window = view.window.as_ref()?;
        Some(Self {
            floor: window.elided,
            first: *window.ids.first()?,
            last: if whole {
                Some(*window.ids.last()?)
            } else {
                None
            },
            ahead: Some((view.prefix.bytes.clone(), view.prefix.items)),
        })
    }
}

impl From<agent_runtime::store::CopiedCall> for LastCall {
    fn from(call: agent_runtime::store::CopiedCall) -> Self {
        Self {
            floor: call.floor,
            first: call.first,
            last: call.last,
            ahead: call
                .prefix
                .map(|(prefix, items)| (Bytes::from(prefix), items)),
        }
    }
}

/// A steer that stayed queued for lack of room: what went ahead of the
/// turn then, and whether it was measured against the whole budget.
#[derive(Clone, Copy)]
struct Capped {
    ahead: ContextUsage,
    whole: bool,
}

/// A cached input byte counts as a tenth of one sent uncached, what
/// Anthropic's cache reads and OpenAI's GPT-5 family bill. Older OpenAI
/// models discount less, so there the estimate favors a copy a little
/// more than their bills do.
const CACHED_SHARE: usize = 10;

/// What is left to write of a tool result's digest: the result, read
/// once, the pieces of its output not digested yet, as byte ranges, each
/// digest's share, and the digests of the pieces written so far. None when
/// the digest is kept; no pieces when a piece or its digest has no room.
struct DigestWork {
    source: Arc<agent_runtime::store::DigestSource>,
    len: usize,
    done: String,
    share: usize,
    pieces: Vec<(usize, usize)>,
}

/// [`DigestWork`] for `source`, in requests of at most `room` bytes,
/// whose digests go in `bytes` with the result.
fn digest_work(
    mut source: agent_runtime::store::DigestSource,
    family: agent_runtime::codec::Family,
    prompts: &[(i64, String)],
    room: usize,
    bytes: usize,
) -> Result<Option<DigestWork>> {
    use agent_runtime::store::CompactionPlan;
    if source.kept.is_some() {
        return Ok(None);
    }
    let output = &source.output;
    let len = output.len();
    // What a request takes beside its piece, the piece's label and the
    // number asked for at their longest.
    let beside = CompactionPlan::digest_request(
        family,
        prompts,
        &source.call,
        "",
        (len, len, len),
        usize::MAX,
    )?
    .len();
    let available = bytes.saturating_sub(source.frame);
    // The pieces written already stand while the rest has room beside them.
    let (start, done) = match source.begun.take() {
        Some((until, done))
            if until < len && output.is_char_boundary(until) && done.len() + 1 < available =>
        {
            (until, done)
        }
        _ => (0, String::new()),
    };
    let left = available - if done.is_empty() { 0 } else { done.len() + 1 };
    let pieces = digest_pieces(&output[start..], room.saturating_sub(beside));
    // Each piece's digest takes an even share of what is left, beside the
    // line break that joins it to the next.
    let share = (left / pieces.len().max(1)).saturating_sub(1);
    let pieces = match share {
        0 => Vec::new(),
        _ => (pieces.into_iter())
            .map(|(from, to)| (start + from, start + to))
            .collect(),
    };
    Ok(Some(DigestWork {
        source: Arc::new(source),
        len,
        done,
        share,
        pieces,
    }))
}

/// The request for the digest of the bytes `from` to `to` of `source`'s
/// output, within `share` bytes.
fn digest_piece(
    source: &agent_runtime::store::DigestSource,
    family: agent_runtime::codec::Family,
    prompts: &[(i64, String)],
    (from, to): (usize, usize),
    share: usize,
) -> Result<Bytes> {
    let output = &source.output;
    let piece = output.get(from..to).ok_or(Error::new("storage_error"))?;
    let request = agent_runtime::store::CompactionPlan::digest_request(
        family,
        prompts,
        &source.call,
        piece,
        (from, to, output.len()),
        share,
    )?;
    Ok(Bytes::from(request))
}

/// The pieces of a tool result's `output` a digest is written from, as
/// byte ranges that take at most `room` in a request, where JSON escapes
/// some characters, each ending at a line break where one falls inside it;
/// none when `room` holds no character.
fn digest_pieces(output: &str, room: usize) -> Vec<(usize, usize)> {
    let escaped = |c: char| match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    };
    let (mut pieces, mut from, mut taken, mut line) = (Vec::new(), 0, 0, None);
    for (at, c) in output.char_indices() {
        if taken + escaped(c) > room {
            let to = line.filter(|&line| line > from).unwrap_or(at);
            if to == from {
                return Vec::new();
            }
            pieces.push((from, to));
            taken = output[to..at].chars().map(escaped).sum();
            (from, line) = (to, None);
        }
        taken += escaped(c);
        if c == '\n' {
            line = Some(at + 1);
        }
    }
    if from < output.len() {
        pieces.push((from, output.len()));
    }
    pieces
}

/// Whether a summary's request may have been refused as too long for the
/// summarizer: past its window, typed so (`provider_context_full`), or an
/// untyped 400, which a turn's own call takes so too
/// ([`Accounting::unaccepted`]), since Anthropic and Bedrock refuse a
/// prompt too long in words alone. Either is asked for again smaller.
fn too_long(code: &str) -> bool {
    code == agent_runtime::provider::CONTEXT_FULL || code == "provider_http_400"
}

/// `error` with `facts` beside those it has, such as the provider's
/// request id.
fn noting(mut error: Error, facts: Value) -> Error {
    if let Value::Object(facts) = facts {
        error.facts.get_or_insert_default().extend(facts);
    }
    error
}

/// The items of a request of its own for the span, framed, with its
/// thinking still in.
fn own_items(
    family: agent_runtime::codec::Family,
    plan: &agent_runtime::store::CompactionPlan,
) -> Result<usize> {
    let (head, tail) = agent_runtime::store::CompactionPlan::frame(
        family,
        plan.previous_summary.as_deref(),
        plan.summary_bytes,
    )?;
    Ok(head.len()
        + plan.sizes.iter().map(|&size| size as usize).sum::<usize>()
        + plan.ids.len().saturating_sub(1)
        + tail.len())
}

/// The estimated cost of `bytes` of input of which `cached` are read from
/// the provider's cache.
fn input_cost(bytes: usize, cached: usize) -> usize {
    bytes - cached + cached / CACHED_SHARE
}

/// A summary planned at a boundary and ready to call: its span, its
/// summarizer, and, when it copies a call, the view that call sent with
/// the items it copies, their thinking strip, and the compaction request.
struct Planned<'p> {
    plan: agent_runtime::store::CompactionPlan,
    reference: String,
    summarizer: std::borrow::Cow<'p, Provider>,
    copy: Option<(Context, usize, Strip, Bytes)>,
    choice: Choice,
}

/// How a summary goes out: a copy of the call's first `copy` window
/// items, or a request of its own (`None`), with the estimate of each
/// option that could be sent.
#[derive(Debug, Default, PartialEq, Eq)]
struct Choice {
    copy: Option<usize>,
    copy_cost: Option<usize>,
    own_cost: Option<usize>,
    /// What started it, from [`Turn::trigger`].
    trigger: Value,
}
impl Choice {
    /// The `request` field of the `compacted` event, with the `trigger`
    /// the store lifts out beside it.
    fn event(&self) -> Value {
        json!({"form": if self.copy.is_some() { "copy" } else { "own" },
            "items": self.copy,
            "estimate": {"copy": self.copy_cost, "own": self.own_cost},
            "trigger": self.trigger})
    }
}

/// What a summary would send each way, from stored sizes: the view a copy
/// takes its window from, how far a call is known to have sent it, what
/// goes ahead of the window and after it, and a request of its own.
struct Shape<'a> {
    family: agent_runtime::codec::Family,
    /// Where the window's marks go, by index, ascending, with their bytes
    /// and items.
    marks: &'a [(usize, usize, usize)],
    ids: &'a [i64],
    sizes: &'a [u32],
    thinking: &'a [u32],
    strip: Strip,
    /// Where the span sits in the window.
    span: std::ops::Range<usize>,
    /// Items the call is known to have sent: the whole window when it is
    /// the call's view, else through the span, the call having ended
    /// somewhere past it in the window.
    sent: usize,
    /// Whether the copy may send the window past the span: not for a
    /// catch-up step, whose summary covers only its span.
    past: bool,
    /// Instructions and tools, then what goes ahead of the window, its
    /// bytes and items, and the request after it.
    fixed: usize,
    ahead: ContextUsage,
    request: usize,
    /// A request of its own: instructions and tools, then its frame and
    /// the span's items as the summarizer reads them.
    own_fixed: usize,
    own_items: usize,
    limit: ContextUsage,
}

/// The cheapest way to send a summary by estimated input cost. A copy
/// sends the window through the span's end, or whole. The Responses
/// cache reads any prefix of a call it holds; Anthropic's reads only at a
/// breakpoint, and the call placed its own where it ended, in the whole
/// window, so a copy through the span reads only the explicit one after
/// tools and instructions. The input limit counts a copy's items as
/// `fits` does, thinking included.
fn choose(shape: &Shape<'_>) -> Choice {
    use agent_runtime::codec::Family;
    let stripped = |range: std::ops::Range<usize>| -> usize {
        range
            .filter(|&n| shape.strip.strips(shape.ids[n]))
            .map(|n| shape.thinking[n] as usize)
            .sum()
    };
    // Marks go with the items they go ahead of.
    let marks = |len: usize| shape.marks.partition_point(|&(index, ..)| index < len);
    let items = |len: usize| -> usize {
        let marks = marks(len);
        shape.sizes[..len]
            .iter()
            .map(|&size| size as usize)
            .sum::<usize>()
            + shape.marks[..marks]
                .iter()
                .map(|(_, bytes, _)| bytes)
                .sum::<usize>()
            + (len + marks).saturating_sub(1)
    };
    let mut lens = vec![shape.span.end];
    if shape.past && shape.ids.len() > shape.span.end {
        lens.push(shape.ids.len());
    }
    let mut copy: Option<(usize, usize)> = None;
    for len in lens {
        let usage = ContextUsage {
            bytes: shape.ahead.bytes + items(len) + shape.request,
            items: shape.ahead.items
                + len
                + (shape.marks[..marks(len)].iter())
                    .map(|(.., count)| count)
                    .sum::<usize>()
                + 1,
        };
        if !usage.fits(shape.limit) {
            continue;
        }
        let bytes = shape.fixed + usage.bytes - stripped(0..len);
        let reads = match shape.family {
            Family::Responses => len.min(shape.sent),
            Family::Anthropic if len == shape.ids.len() => shape.sent,
            Family::Anthropic => 0,
        };
        let cached = match reads {
            0 => shape.fixed,
            reads => shape.fixed + shape.ahead.bytes + items(reads) - stripped(0..reads),
        };
        let cost = input_cost(bytes, cached);
        if copy.is_none_or(|(_, best)| cost < best) {
            copy = Some((len, cost));
        }
    }
    let own_stripped = match shape.family {
        Family::Anthropic => shape.thinking[shape.span.clone()]
            .iter()
            .map(|&bytes| bytes as usize)
            .sum(),
        Family::Responses => 0,
    };
    let own = shape.own_fixed + shape.own_items.saturating_sub(own_stripped);
    Choice {
        copy: copy.filter(|(_, cost)| *cost < own).map(|(len, _)| len),
        copy_cost: copy.map(|(_, cost)| cost),
        own_cost: Some(own),
        trigger: Value::Null,
    }
}

/// The assistant text of a completion's items, in either family encoding.
fn completion_text(items: &[Bytes]) -> String {
    let mut text = String::new();
    for item in items {
        let Ok(value) = serde_json::from_slice::<Value>(item) else {
            continue;
        };
        if let Some(content) = value["content"].as_array() {
            for part in content {
                if let Some(piece) = part["text"].as_str()
                    && matches!(part["type"].as_str(), Some("output_text" | "text"))
                {
                    text.push_str(piece);
                }
            }
        }
    }
    text
}

impl Turn {
    /// Why `write_stdin` found no terminal `handle`: see [`no_terminal`].
    async fn no_terminal(&self, handle: i64, error: Error) -> Result<Error> {
        no_terminal(&self.store, &self.bot, handle, error).await
    }
}

/// What a turn's commands get in their environment: the variables its
/// client gave the bot, its `env` setting, then what its children inherit.
/// The CLI a bot runs to delegate needs a model for the peer (its own by
/// default) and its effort level when it has one, the bot's own name so a
/// created peer records who created it, this turn so a prompt it submits
/// records whose model wrote it, and its creator so a peer can address the
/// bot that spawned it. A lifted call and a daemon step get the same.
pub(super) fn commands_environment(
    record: &Bot,
    model: &str,
    (bot, bot_id): (&str, i64),
    turn: i64,
    (effort, speed): (Option<&str>, Option<agent_runtime::provider::Speed>),
    parent: Option<(&str, i64)>,
) -> Vec<(String, String)> {
    let mut environment: Vec<(String, String)> = (record.settings.env.iter())
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    environment.extend([
        ("AGENT_MODEL".to_owned(), model.to_owned()),
        ("AGENT_BOT".to_owned(), bot.to_owned()),
        ("AGENT_BOT_ID".to_owned(), bot_id.to_string()),
        ("AGENT_TURN".to_owned(), turn.to_string()),
    ]);
    if let Some(level) = effort {
        environment.push(("AGENT_EFFORT".to_owned(), level.to_owned()));
    }
    // Standard is every bot's unless it says otherwise.
    if let Some(speed) = speed.filter(|speed| *speed != agent_runtime::provider::Speed::Standard) {
        environment.push(("AGENT_SPEED".to_owned(), speed.name().to_owned()));
    }
    if let Some((parent, id)) = parent {
        environment.push(("AGENT_PARENT".to_owned(), parent.to_owned()));
        environment.push(("AGENT_PARENT_ID".to_owned(), id.to_string()));
    }
    environment
}

fn failure(error: Error) -> Outcome {
    Outcome {
        failed: true,
        ..Outcome::text(json!({"error":error.code,"detail":error.detail}).to_string())
    }
}

/// Whether `name` matches `pattern`, as the store's bot listing matches
/// names: `*` any run of characters, `?` any one, case kept.
fn glob(pattern: &str, name: &str) -> bool {
    let (pattern, name): (Vec<char>, Vec<char>) =
        (pattern.chars().collect(), name.chars().collect());
    let (mut p, mut n, mut star, mut from) = (0, 0, None, 0);
    while n < name.len() {
        match pattern.get(p) {
            Some('*') => {
                star = Some(p);
                from = n;
                p += 1;
            }
            Some(&c) if c == '?' || c == name[n] => {
                p += 1;
                n += 1;
            }
            _ => match star {
                Some(at) => {
                    p = at + 1;
                    from += 1;
                    n = from;
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

/// `settings` with five minutes for an hour where any of the `models` a
/// request may go to must keep five minutes, as a longer marker may not
/// follow a shorter one. A model on a provider unknown here or of another
/// family is sent nothing.
fn one_lifetime<'a>(
    providers: &HashMap<String, Provider>,
    family: Option<agent_runtime::codec::Family>,
    settings: &Settings,
    models: impl IntoIterator<Item = &'a str>,
) -> Settings {
    let mut settings = settings.clone();
    let takes_hour = (models.into_iter())
        .filter_map(|reference| split_model(reference).ok())
        .filter_map(|(name, model)| Some((providers.get(name)?, model)))
        .filter(|(provider, _)| Some(provider.family()) == family)
        .all(|(provider, model)| provider.takes_cache_hour(model));
    if settings.cache_hour() && !takes_hour {
        settings.cache_ttl = Some(agent_runtime::store::CacheTtl::Minutes);
    }
    settings
}

/// The summarizer: the bot's own model unless the client named one of the
/// same family, checked at creation.
fn summarizer(record: &agent_runtime::store::Bot) -> String {
    record
        .compaction_model
        .clone()
        .unwrap_or_else(|| format!("{}/{}", record.provider, record.model))
}

/// A call another model may have answered on another provider binding: a
/// summary, charged to the turn that needed it, or a refused request's
/// fallback. Name both, as a server-side fallback names its attempts, so
/// the call is priced at that model's rates. An attempt already named,
/// as a fallback's is, keeps its provider.
fn priced_at(
    mut usage: agent_runtime::provider::Usage,
    provider: &str,
    model: &str,
) -> agent_runtime::provider::Usage {
    if usage.models.is_empty() {
        usage.models.push(agent_runtime::provider::ModelTokens {
            model: model.to_owned(),
            provider: None,
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cached_input_tokens: usage.cached_input_tokens,
            cache_write_tokens: usage.cache_write_tokens,
            cache_write_1h_tokens: usage.cache_write_1h_tokens,
            tier: Default::default(),
        });
    }
    for attempt in &mut usage.models {
        attempt.provider.get_or_insert_with(|| provider.to_owned());
    }
    usage
}

/// What a bot's `web_fetch` reaches by: the hosts its commands reach,
/// when its sandbox lets them reach the network and it names domains.
/// `web_fetch` runs in no command sandbox, so this is its own.
pub(super) fn fetch_sandbox(
    settings: &Settings,
    daemon: &agent_runtime::sandbox::Daemon,
) -> Option<Arc<Policy>> {
    let network =
        settings.network && settings.sandbox == Some(agent_runtime::sandbox::Mode::WorkspaceWrite);
    let policy = Policy {
        network,
        ..Policy::reads(daemon)
    }
    .with_domains(&settings.domains);
    (!policy.domains.is_empty()).then(|| Arc::new(policy))
}

#[cfg(test)]
mod tests {
    #[test]
    fn digest_pieces_fit_their_room_as_sent_and_end_at_line_breaks() {
        let output: String = (0..400).map(|n| format!("line \"{n}\" é\n")).collect();
        let pieces = super::digest_pieces(&output, 1000);
        assert!(pieces.len() > 1);
        let mut from = 0;
        for &(start, end) in &pieces {
            assert_eq!(start, from);
            let piece = &output[start..end];
            assert!(serde_json::to_string(piece).unwrap().len() - 2 <= 1000);
            assert!(piece.ends_with('\n'));
            from = end;
        }
        assert_eq!(from, output.len());
        // No line break inside the room: cut at the room, on a character.
        let long = "é".repeat(1000);
        let pieces = super::digest_pieces(&long, 101);
        assert!(pieces.iter().all(|&(start, end)| end - start == 100));
        assert_eq!(pieces.last().unwrap().1, long.len());
        // Room for no character, or nothing to read: no pieces.
        assert!(super::digest_pieces("é", 1).is_empty());
        assert!(super::digest_pieces("", 10).is_empty());
    }

    #[test]
    fn digest_work_goes_on_from_the_pieces_written_and_shares_what_is_left() {
        use agent_runtime::store::DigestSource;
        let family = agent_runtime::codec::Family::Responses;
        let output: String = (0..400).map(|n| format!("line {n}\n")).collect();
        let source = |begun: Option<(usize, String)>| DigestSource {
            call: "shell {}".into(),
            output: output.clone(),
            kept: None,
            begun,
            frame: 100,
        };
        let fresh = super::digest_work(source(None), family, &[], 2000, 4100)
            .unwrap()
            .unwrap();
        assert!(fresh.pieces.len() > 2 && fresh.done.is_empty());
        assert_eq!(fresh.pieces.last().unwrap().1, output.len());
        let first = fresh.pieces[0].1;
        let rest = super::digest_work(
            source(Some((first, "x".repeat(500)))),
            family,
            &[],
            2000,
            4100,
        )
        .unwrap()
        .unwrap();
        assert_eq!(rest.done.len(), 500);
        assert_eq!(rest.pieces.len(), fresh.pieces.len() - 1);
        assert_eq!(rest.pieces[0].0, first);
        let request =
            super::digest_piece(&source(None), family, &[], rest.pieces[0], rest.share).unwrap();
        assert!(
            std::str::from_utf8(&request)
                .unwrap()
                .contains(&format!("bytes {first} to"))
        );
        // Every digest at its share, joined, fits beside what was written.
        let n = rest.pieces.len();
        assert!(500 + 1 + n * rest.share + (n - 1) <= 4000);
        // Written pieces that leave no room are written again.
        let over = super::digest_work(
            source(Some((first, "x".repeat(4000)))),
            family,
            &[],
            2000,
            4100,
        )
        .unwrap()
        .unwrap();
        assert!(over.done.is_empty() && over.pieces.len() == fresh.pieces.len());
        // A kept digest leaves nothing to write.
        let kept = DigestSource {
            kept: Some("kept".into()),
            ..source(None)
        };
        assert!(
            super::digest_work(kept, family, &[], 2000, 4100)
                .unwrap()
                .is_none()
        );
    }

    /// A window of `turns` one-item turns, each with the effort it asked
    /// for and when it started.
    fn turns(turns: &[(Option<&str>, i64)]) -> agent_runtime::store::Window {
        agent_runtime::store::Window {
            family: agent_runtime::codec::Family::Responses,
            ids: (1..=turns.len() as i64).collect(),
            sizes: vec![10; turns.len()],
            thinking: vec![0; turns.len()],
            pictured: vec![0; turns.len()],
            efforts: (turns.iter().enumerate())
                .map(|(index, (effort, at))| (index, effort.map(Box::from), Some(*at)))
                .collect(),
            permissions: Vec::new(),
            item_bytes: 10 * turns.len() as i64,
            unsummarized: Default::default(),
            omitted_items: 0,
            omitted_turns: 0,
            omitted_in_turn: 0,
            history: false,
            compaction: None,
            elided: 0,
            pictures: 0,
        }
    }

    /// Persistent mode says itself where it starts, at each turn in it,
    /// and where it stops, as Codex records it; effort marks go first
    /// ahead of the same prompt, and a turn's own level wins over the
    /// bot's.
    #[test]
    fn persistent_mode_starts_runs_and_stops_ahead_of_its_turns() {
        use super::{
            Marking, PERSISTENT, persistent, persistent_steps, persistent_turn, window_marks,
        };
        use agent_runtime::provider::persistent::Step;
        let levels: &[&str] = &["low", "medium", "high", "xhigh", "max", PERSISTENT];
        let window = turns(&[
            (None, 1),
            (Some(PERSISTENT), 2),
            (None, 3),
            (Some("high"), 4),
            (Some(PERSISTENT), 5),
        ]);
        // The bot's own is high: the second turn starts the mode, the
        // third (at the bot's own) stops it, the fifth starts it again.
        assert_eq!(
            persistent_steps(&window, Some("high"), levels),
            [
                (1, Step::Start(Some(2))),
                (2, Step::Stop),
                (4, Step::Start(Some(5)))
            ]
        );
        // The bot's own is persistent: it runs from the first turn, and
        // stops only where a turn asks for another level.
        assert_eq!(
            persistent_steps(&window, Some(PERSISTENT), levels),
            [
                (0, Step::Start(Some(1))),
                (1, Step::Turn(Some(2))),
                (2, Step::Turn(Some(3))),
                (3, Step::Stop),
                (4, Step::Start(Some(5))),
            ]
        );
        // A level the model does not take runs at the bot's own.
        assert_eq!(persistent_steps(&window, Some("high"), &levels[..5]), []);
        assert_eq!(
            persistent_turn(&window, Some("high"), levels),
            Some(Some(5))
        );
        assert_eq!(persistent_turn(&window, Some("high"), &levels[..5]), None);

        let marking = Marking {
            own: Some("high".into()),
            levels,
            efforts: true,
            persistent: true,
        };
        let mark = |level: &str| Ok(bytes::Bytes::from(format!("<{level}>")));
        let own = marking.own.as_deref();
        let marks = window_marks(&window, own, levels, Some(&mark), true).unwrap();
        let expected = |index: usize, effort: &str, step: Step| {
            (
                index,
                [
                    format!("<{effort}>").into_bytes(),
                    b",".to_vec(),
                    persistent::items(step),
                ]
                .concat(),
                1 + step.count(),
            )
        };
        assert_eq!(
            (marks.iter())
                .map(|(index, mark, count)| (*index, mark.to_vec(), *count))
                .collect::<Vec<_>>(),
            [
                expected(1, PERSISTENT, Step::Start(Some(2))),
                expected(2, "high", Step::Stop),
                expected(4, PERSISTENT, Step::Start(Some(5))),
            ]
        );
        // Without effort marks, the mode's steps alone; without the mode,
        // the effort marks alone.
        let alone = window_marks(&window, own, levels, None, true).unwrap();
        assert_eq!(alone[1], (2, persistent::items(Step::Stop).into(), 2));
        // On a model that does not serve the mode, a turn that ran in it
        // reads as one at the bot's own effort: no mark says `persistent`.
        let fallback = window_marks(&window, own, &levels[..5], Some(&mark), false).unwrap();
        assert!(fallback.is_empty(), "{fallback:?}");
        let efforts = window_marks(&window, own, levels, Some(&mark), false).unwrap();
        assert_eq!(efforts.len(), 3);
        assert_eq!(&efforts[1].1[..], b"<high>");
    }

    /// A window's permissions go ahead of their prompts as developer items
    /// on Responses and user items on Claude, before any other mark there.
    #[test]
    fn permissions_go_ahead_of_their_prompts_before_other_marks() {
        use super::with_permissions;
        use agent_runtime::codec::Family;
        let mut window = turns(&[(None, 1), (None, 2), (None, 3)]);
        window.permissions = vec![(0, "block".into()), (2, "saved".into())];
        let other = vec![
            (1, bytes::Bytes::from_static(b"<e1>"), 1),
            (2, bytes::Bytes::from_static(b"<e2>"), 1),
        ];
        let marks = with_permissions(&window, other).unwrap();
        let developer = |text: &str| {
            format!(r#"{{"content":[{{"text":"{text}","type":"input_text"}}],"role":"developer"}}"#)
        };
        assert_eq!(
            (marks.iter())
                .map(|(at, mark, count)| (*at, String::from_utf8(mark.to_vec()).unwrap(), *count))
                .collect::<Vec<_>>(),
            [
                (0, developer("block"), 1),
                (1, "<e1>".into(), 1),
                (2, format!("{},<e2>", developer("saved")), 2),
            ]
        );
        window.family = Family::Anthropic;
        let marks = with_permissions(&window, Vec::new()).unwrap();
        let user: serde_json::Value = serde_json::from_slice(&marks[0].1).unwrap();
        assert_eq!(user["role"], "user");
        assert!(user.to_string().contains("block"), "{user}");
        // A window with none keeps its marks as they are.
        window.permissions.clear();
        assert!(with_permissions(&window, Vec::new()).unwrap().is_empty());
    }

    #[test]
    fn an_agent_makes_agents_with_at_most_its_own_tools() {
        use super::{json, kept_tools};
        let asked = json!(["read", "shell", "apply_patch"]);
        let me = json!({"tools": ["read", "shell"]});
        assert_eq!(kept_tools(&asked, &me), [json!("read"), json!("shell")]);
        let me = json!({"tools": ["read", "shell"], "allowed": ["read"]});
        assert_eq!(kept_tools(&asked, &me), [json!("read")]);
        assert!(kept_tools(&asked, &json!({})).is_empty());
    }

    /// The streams the store keeps reach its writer packed, so the writer
    /// only inserts them; what is not worth packing goes on whole.
    #[tokio::test]
    async fn retained_streams_reach_the_store_packed() {
        use agent_runtime::{store::Retained, tools::Outcome};
        let long = "a line of a long build log\n".repeat(20_000).into_bytes();
        let mut outcome = Outcome::text("{}".into());
        outcome.artifacts = vec![
            ("stdout", Retained::Whole(long.clone())),
            ("stderr", Retained::Whole(b"short".to_vec())),
        ];
        let outcome = super::packed(outcome).await;
        let [(_, stdout), (_, stderr)] = &outcome.artifacts[..] else {
            panic!("{:?}", outcome.artifacts);
        };
        assert!(
            matches!(stdout, Retained::Packed(data, size) if data.len() < long.len() / 8 && *size == long.len())
        );
        assert_eq!(stderr, &Retained::Whole(b"short".to_vec()));
    }

    #[test]
    fn approvals_match_names_as_the_bot_listing_does() {
        for (pattern, name) in [
            ("shop.*", "shop.fix"),
            ("*.lead", "web.lead"),
            ("s?op.*", "shop.x"),
            ("*", "a"),
        ] {
            assert!(super::glob(pattern, name), "{pattern} {name}");
        }
        for (pattern, name) in [
            ("shop.*", "Shop.fix"),
            ("shop.lead", "Shop.lead"),
            ("*.lead", "web.lead2"),
            ("?", ""),
        ] {
            assert!(!super::glob(pattern, name), "{pattern} {name}");
        }
    }

    #[test]
    fn a_lifted_results_parts_are_only_ever_its_pictures() {
        use agent_runtime::codec::Part;
        use agent_runtime::tools::Outcome;
        use serde_json::json;
        // A tool's own `parts` stays in its output.
        let own = super::lifted_result(&Outcome::text(r#"{"parts":["wheel"]}"#.into()));
        assert_eq!(own, json!({"output": r#"{"parts":["wheel"]}"#}));
        let mut results = std::collections::BTreeMap::from([("proc:1".to_string(), own.into())]);
        assert_eq!(super::pictures_of(&mut results).unwrap(), []);
        // Other fields are the result's, with its pictures beside them.
        let shown = vec![Part::Text {
            text: "seen".into(),
        }];
        let outcome = Outcome {
            parts: shown.clone(),
            ..Outcome::text(r#"{"path":"a.png"}"#.into())
        };
        assert_eq!(
            super::lifted_result(&outcome),
            json!({"path": "a.png", "parts": shown})
        );
    }
    #[test]
    fn a_wait_takes_an_answers_pictures_out_of_its_result() {
        use agent_runtime::codec::Part;
        use serde_json::json;
        use std::{collections::BTreeMap, sync::Arc};
        let shown = vec![Part::Text {
            text: "seen".into(),
        }];
        let mut kept = BTreeMap::from([
            (
                "proc:1".to_string(),
                Arc::new(json!({"answer": "ok", "parts": shown})),
            ),
            ("proc:2".to_string(), Arc::new(json!({"output": "plain"}))),
        ]);
        let parts = super::pictures_of(&mut kept).unwrap();
        assert_eq!(parts, shown);
        assert_eq!(*kept["proc:1"], json!({"answer": "ok"}));
        assert_eq!(*kept["proc:2"], json!({"output": "plain"}));
    }
    #[test]
    fn a_long_delta_goes_live_in_pieces_cut_between_characters() {
        fn pieces(text: &str, most: usize) -> Vec<&str> {
            super::pieces(text, most).collect()
        }
        assert_eq!(pieces("", 4), [""]);
        assert_eq!(pieces("abc", 4), ["abc"]);
        assert_eq!(pieces("abcdefgh", 4), ["abcd", "efgh"]);
        // A character is never split: `é` is two bytes.
        assert_eq!(pieces("abcé", 4), ["abc", "é"]);
        let long = "é".repeat(super::DELTA_PIECE);
        let cut = pieces(&long, super::DELTA_PIECE);
        assert_eq!(cut.concat(), long);
        assert!(cut.iter().all(|piece| piece.len() <= super::DELTA_PIECE));
    }
    #[test]
    fn a_stall_waits_seconds_before_its_retry_and_an_overload_holds_the_pool() {
        for code in [
            "provider_http_529",
            "provider_http_429",
            "provider_rate_limited",
            "provider_overloaded",
        ] {
            assert!(agent_runtime::provider::paced(code), "{code}");
            assert!(super::retryable(code), "{code}");
        }
        assert!(!agent_runtime::provider::paced("provider_stream_stalled"));
        let first = super::backoff(1 + super::STALL_START, 7).as_millis();
        assert!((1600..=2400).contains(&first), "{first}");
        assert!(super::backoff(1, 7).as_millis() < 400);
    }
    #[test]
    fn one_model_that_keeps_five_minutes_keeps_every_request_at_five() {
        use super::{HashMap, Provider, Settings};
        use agent_runtime::{codec::Family, provider::Transport, store::CacheTtl};
        let provider = |url| {
            Provider::new(Transport::new(1, 1).unwrap(), Family::Anthropic, url, None).unwrap()
        };
        let providers = HashMap::from([
            (
                "anthropic".to_owned(),
                provider("https://api.anthropic.com/v1"),
            ),
            (
                "bedrock".to_owned(),
                provider("https://bedrock-runtime.us-east-1.amazonaws.com/anthropic/v1"),
            ),
        ]);
        let hour = Settings {
            cache_ttl: Some(CacheTtl::Hour),
            ..Settings::default()
        };
        let ttl = |models: &[&str]| {
            super::one_lifetime(
                &providers,
                Some(Family::Anthropic),
                &hour,
                models.iter().copied(),
            )
            .cache_ttl
        };
        assert_eq!(
            ttl(&[
                "anthropic/claude-opus-5-5",
                "bedrock/us.anthropic.claude-opus-5-5-v1:0"
            ]),
            Some(CacheTtl::Hour)
        );
        // A summarizer or fallback on older Claude there brings the turn's
        // own calls down too; a provider not here is sent nothing.
        assert_eq!(
            ttl(&[
                "anthropic/claude-opus-5-5",
                "bedrock/anthropic.claude-sonnet-4-20250514-v1:0"
            ]),
            Some(CacheTtl::Minutes)
        );
        assert_eq!(
            ttl(&["anthropic/claude-opus-5-5", "gone/claude-3-7-sonnet"]),
            Some(CacheTtl::Hour)
        );
        // Five minutes stays five minutes.
        assert_eq!(
            super::one_lifetime(
                &providers,
                Some(Family::Anthropic),
                &Settings::default(),
                ["anthropic/claude-opus-5-5"]
            )
            .cache_ttl,
            None
        );
    }

    #[test]
    fn pinned_blocks_cache_only_with_their_provider_format() {
        use agent_runtime::codec::Family;
        for hour in [false, true] {
            let anthropic: serde_json::Value = serde_json::from_slice(
                &super::pinned_item(Family::Anthropic, "stable", hour).unwrap(),
            )
            .unwrap();
            assert_eq!(
                anthropic["content"][0]["cache_control"],
                agent_runtime::codec::cache_control(hour)
            );
            assert_eq!(
                super::pinned_item(Family::Responses, "stable", hour).unwrap(),
                Family::Responses.user_item("stable").unwrap()
            );
        }
    }
    use super::*;
    use serde_json::Value;

    #[test]
    fn a_models_wait_keeps_a_turns_outcome_and_drops_its_accounting() {
        let view = json!({"bot":"Bob","bot_id":2,"turn":3,"handle":"Bob/3",
            "request_id":"r","waiting_on":null,"input_tokens":10,"cached_input_tokens":0,
            "output_tokens":4,"work_tokens":6,"model_rounds":1,"retries":0,"paced_ms":0,
            "started_ms":1,"finished_ms":2});
        let mut failed = view.clone();
        failed.as_object_mut().unwrap().extend(
            json!({"status":"failed","error":"turn_budget_exhausted","detail":"over",
                "turn_budget_tokens":100,"turn_work_tokens":120})
            .as_object()
            .unwrap()
            .clone(),
        );
        let mut pending = view.clone();
        pending["status"] = json!("running");
        pending["pending"] = json!(true);
        let results = BTreeMap::from([
            ("Bob/3".to_string(), Arc::new(failed)),
            ("Bob/4".to_string(), Arc::new(pending)),
        ]);
        let model = for_model(results);
        assert_eq!(
            *model["Bob/3"],
            json!({"turn":3,"status":"failed","error":"turn_budget_exhausted","detail":"over",
                "turn_budget_tokens":100,"turn_work_tokens":120})
        );
        assert_eq!(
            *model["Bob/4"],
            json!({"turn":3,"status":"running","pending":true})
        );
    }

    #[tokio::test]
    async fn interrupt_finishes_a_committed_steer_batch_and_wakes_waiters() {
        use agent_runtime::{
            codec::Family,
            output::Output,
            provider::Transport,
            store::{Binding, Delivery, TurnOptions},
        };
        use tokio::io::AsyncReadExt;
        let dir =
            std::env::temp_dir().join(format!("agent-steer-interrupt-{}", std::process::id()));
        let (store, publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let (turn, steers) =
            store
                .op("create", |db| {
                    db.create(
                        "Bob",
                        Some("/synthetic"),
                        Binding {
                            provider: "openai",
                            family: Family::Responses,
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
                            metadata: None,
                        },
                    )?;
                    let turn = db
                        .begin(
                            "Bob",
                            "first",
                            "work",
                            true,
                            &TurnOptions::default(),
                            |_, _| Ok(()),
                        )?
                        .turn;
                    let options = TurnOptions {
                        delivery: Delivery::Steer,
                        ..TurnOptions::default()
                    };
                    let steers =
                        (0..512)
                            .map(|n| {
                                db.begin("Bob", &n.to_string(), "steer", true, &options, |_, _| {
                                    Ok(())
                                })
                                .map(|s| s.turn)
                            })
                            .collect::<Result<Vec<_>>>()?;
                    Ok((turn, steers))
                })
                .await
                .unwrap();
        // A slow firehose no longer holds the task: publication is the
        // worker's. Cancellation lands between two of the sixteen batches.
        let (writer, mut reader) = tokio::io::duplex(1);
        let output = Output::writer(writer);
        let hub = Hub::default();
        hub.add_firehose(0, output.clone());
        let handles = Handles::new(mpsc::unbounded_channel().0);
        let publisher = tokio::spawn(crate::server::publish(
            publications,
            hub.clone(),
            handles.clone(),
        ));
        let (reply_writer, mut reply_reader) = tokio::io::duplex(65536);
        handles
            .attach(
                &store,
                handles.request_waiter(),
                &steers[..32]
                    .iter()
                    .map(|id| format!("Bob/{id}"))
                    .collect::<Vec<_>>(),
                None,
                false,
                Completion::Respond {
                    session: 1,
                    output: Output::writer(reply_writer),
                    request: json!(1),
                    reader: store.reader(),
                },
            )
            .await;
        let (cancel, cancelled) = watch::channel(None);
        let task = Turn {
            aheads: Default::default(),
            ahead: None,
            after: Default::default(),
            tailing: Default::default(),
            failed: Default::default(),
            estimate: Default::default(),
            trace: Default::default(),
            identity: 0,
            bot: "Bob".into(),
            turn,
            store: store.clone(),
            fallbacks: Default::default(),
            providers: Arc::new(HashMap::from([(
                "openai".into(),
                Provider::new(
                    Transport::new(1, 1).unwrap(),
                    Family::Responses,
                    "http://127.0.0.1:9/v1",
                    None,
                )
                .unwrap(),
            )])),
            registry: Registry::new("echo").unwrap(),
            hub,
            handles: handles.clone(),
            background_failures: mpsc::unbounded_channel().0,
            settings: Default::default(),
            rules: Default::default(),
            given_rules: Default::default(),
            given_readable: Default::default(),
            ruled: Default::default(),
            window: Default::default(),
            marking: Default::default(),
            resumed: None,
            steers: Arc::new(AtomicBool::new(true)),
            compact: Arc::default(),
            lift: Arc::default(),
            tokens: Arc::default(),
            read_results: Default::default(),
            side: Default::default(),
            stopping: Arc::default(),
        };
        let running = tokio::spawn(async move { task.execute(cancelled).await });
        let last = steers[31];
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while store
                .op("turn_status", move |db| db.turn_status("Bob", last))
                .await
                .unwrap()
                != "taken"
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // Cancelled by an interrupt: the turn ends with the error its cause
        // names. (Shutdown parks the turn instead of ending it.)
        cancel.send(Some(INTERRUPTED)).unwrap();
        drop(output);
        let drain = tokio::spawn(async move {
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).await.unwrap();
            bytes
        });
        let exit = tokio::time::timeout(std::time::Duration::from_secs(2), running)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(exit, Exit::Finished(Some(error)) if error.code == INTERRUPTED));
        // The worker publishes every committed batch regardless of the task;
        // ending the store ends the stream once all of it is delivered.
        drop(store);
        tokio::time::timeout(std::time::Duration::from_secs(2), publisher)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            handles.stats(),
            (0, 0),
            "committed steer waiters must resolve although the task was cancelled"
        );
        let mut reply = Vec::new();
        reply_reader.read_to_end(&mut reply).await.unwrap();
        let reply: Value = serde_json::from_slice(&reply).unwrap();
        assert_eq!(reply["result"]["results"].as_object().unwrap().len(), 32);
        for outcome in reply["result"]["results"].as_object().unwrap().values() {
            assert_eq!(outcome["status"], "taken");
            assert_eq!(outcome["turn"], turn);
        }
        let bytes = drain.await.unwrap();
        let events: Vec<Value> = bytes
            .split(|b| *b == b'\n')
            .filter(|s| !s.is_empty())
            .map(|s| serde_json::from_slice(s).unwrap())
            .collect();
        // Exactly what committed was published, no more and no less, and
        // the batches the cancellation stopped stay queued.
        let conn = rusqlite::Connection::open(dir.join("state.sqlite")).unwrap();
        let (steered, queued): (i64, i64) = conn
            .query_row(
                "SELECT SUM(status='taken'),SUM(status='queued') FROM messages WHERE delivery='steer'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(
            steered >= 32 && queued > 0,
            "steered {steered}, queued {queued}"
        );
        assert_eq!(steered + queued, 512);
        // A steer is no turn: only its taking is published.
        assert_eq!(
            events
                .iter()
                .filter(|e| e["event"] == "turn_finished" && e["turn"] != turn)
                .count(),
            0
        );
        assert_eq!(
            events.iter().filter(|e| e["event"] == "steered").count() as i64,
            steered
        );
        let mut cursors: Vec<i64> = events.iter().filter_map(|e| e["cursor"].as_i64()).collect();
        let sorted = {
            let mut s = cursors.clone();
            s.sort_unstable();
            s
        };
        assert_eq!(cursors, sorted, "durable events arrive in commit order");
        cursors.dedup();
        assert_eq!(cursors.len(), events.len(), "and exactly once");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_stopping_daemon_parks_the_turn_before_its_next_call() {
        use agent_runtime::{
            codec::Family,
            provider::Transport,
            store::{Binding, TurnOptions},
        };
        let dir = std::env::temp_dir().join(format!("agent-drain-park-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (store, publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let turn = store
            .op("create", |db| {
                db.create(
                    "Bob",
                    Some("/synthetic"),
                    Binding {
                        provider: "openai",
                        family: Family::Responses,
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
                        metadata: None,
                    },
                )?;
                Ok(db
                    .begin(
                        "Bob",
                        "first",
                        "work",
                        true,
                        &TurnOptions::default(),
                        |_, _| Ok(()),
                    )?
                    .turn)
            })
            .await
            .unwrap();
        let handles = Handles::new(mpsc::unbounded_channel().0);
        let publisher = tokio::spawn(crate::server::publish(
            publications,
            Hub::default(),
            handles.clone(),
        ));
        let (_cancel, cancelled) = watch::channel(None);
        // Nothing listens there: the turn must park before any call.
        let task = Turn {
            aheads: Default::default(),
            ahead: None,
            after: Default::default(),
            tailing: Default::default(),
            failed: Default::default(),
            estimate: Default::default(),
            trace: Default::default(),
            identity: 0,
            bot: "Bob".into(),
            turn,
            store: store.clone(),
            fallbacks: Default::default(),
            providers: Arc::new(HashMap::from([(
                "openai".into(),
                Provider::new(
                    Transport::new(1, 1).unwrap(),
                    Family::Responses,
                    "http://127.0.0.1:9/v1",
                    None,
                )
                .unwrap(),
            )])),
            registry: Registry::new("echo").unwrap(),
            hub: Hub::default(),
            handles,
            background_failures: mpsc::unbounded_channel().0,
            settings: Default::default(),
            rules: Default::default(),
            given_rules: Default::default(),
            given_readable: Default::default(),
            ruled: Default::default(),
            window: Default::default(),
            marking: Default::default(),
            resumed: None,
            steers: Arc::default(),
            compact: Arc::default(),
            lift: Arc::default(),
            tokens: Arc::default(),
            read_results: Default::default(),
            side: Default::default(),
            stopping: Arc::new(AtomicBool::new(true)),
        };
        let exit = tokio::time::timeout(Duration::from_secs(5), task.execute(cancelled))
            .await
            .unwrap();
        assert!(matches!(exit, Exit::Paced(0)));
        let (status, waiting) = store
            .op("parked", move |db| {
                let waiting = db.waiting_turns()?.into_iter().find(|w| w.turn == turn);
                Ok((db.turn_status("Bob", turn)?, waiting.unwrap()))
            })
            .await
            .unwrap();
        assert_eq!(status, "paced");
        assert_eq!(waiting.halt, Some(Halt::Shutdown));
        assert_eq!(waiting.deadline_ms, None);
        let paced = store
            .op("events", move |db| db.events("Bob", 0, 64))
            .await
            .unwrap();
        let paced = paced["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["event"] == "turn_paced")
            .unwrap()
            .clone();
        assert_eq!(paced["data"], json!({"resume_at_ms":null,"stopped":true}));
        drop(store);
        let _ = tokio::time::timeout(Duration::from_secs(2), publisher).await;
        let _ = std::fs::remove_dir_all(dir);
    }

    /// AWS keys that expired, or that the AWS CLI cannot give (no CLI, an
    /// SSO session to sign in again), hold the turn as an expired login
    /// does: it parks with the cause shown and is tried again after the
    /// hold's wait, when the signer asks the CLI again.
    #[tokio::test]
    async fn a_turn_whose_aws_keys_cannot_be_had_is_held_not_failed() {
        use agent_client::aws::{Aws, Keys};
        use agent_runtime::{
            codec::Family,
            provider::Transport,
            store::{Binding, TurnOptions},
        };
        let dir = std::env::temp_dir().join(format!("agent-aws-held-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        let url = "https://bedrock-runtime.us-east-1.amazonaws.com/anthropic/v1";
        let mut expired = Keys::new("SYNTHETIC".into(), "synthetic".into(), Some("t".into()));
        expired.expires = Some(std::time::UNIX_EPOCH);
        // No environment keys and no `aws` on PATH: the CLI cannot be run.
        let without_cli = Aws::new(
            "us-east-1".into(),
            "bedrock",
            None,
            None,
            vec![
                ("AWS_ACCESS_KEY_ID".into(), String::new()),
                ("AWS_SECRET_ACCESS_KEY".into(), String::new()),
                ("PATH".into(), dir.join("bin").display().to_string()),
            ],
        );
        for (name, signer, code) in [
            (
                "Expired",
                Aws::fixed("us-east-1", "bedrock", expired),
                "provider_aws_credentials_expired",
            ),
            (
                "Unresolved",
                without_cli,
                "provider_aws_credentials_unavailable",
            ),
        ] {
            assert!(super::held(code), "{code}");
            let (store, publications) = Store::open(&dir.join(format!("{name}.sqlite")))
                .await
                .unwrap();
            let turn = store
                .op("create", move |db| {
                    db.create(
                        name,
                        Some("/synthetic"),
                        Binding {
                            provider: "bedrock",
                            family: Family::Anthropic,
                            model: "anthropic.claude-sonnet-5",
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
                            metadata: None,
                        },
                    )?;
                    Ok(db
                        .begin(
                            name,
                            "first",
                            "work",
                            true,
                            &TurnOptions::default(),
                            |_, _| Ok(()),
                        )?
                        .turn)
                })
                .await
                .unwrap();
            let handles = Handles::new(mpsc::unbounded_channel().0);
            let publisher = tokio::spawn(crate::server::publish(
                publications,
                Hub::default(),
                handles.clone(),
            ));
            let provider =
                Provider::new(Transport::new(1, 1).unwrap(), Family::Anthropic, url, None)
                    .unwrap()
                    .with_aws(Arc::new(signer))
                    .unwrap();
            let (_cancel, cancelled) = watch::channel(None);
            let task = Turn {
                aheads: Default::default(),
                ahead: None,
                after: Default::default(),
                tailing: Default::default(),
                failed: Default::default(),
                estimate: Default::default(),
                trace: Default::default(),
                identity: 0,
                bot: name.into(),
                turn,
                store: store.clone(),
                fallbacks: Default::default(),
                providers: Arc::new(HashMap::from([("bedrock".into(), provider)])),
                registry: Registry::new("echo").unwrap(),
                hub: Hub::default(),
                handles,
                background_failures: mpsc::unbounded_channel().0,
                settings: Default::default(),
                rules: Default::default(),
                given_rules: Default::default(),
                given_readable: Default::default(),
                ruled: Default::default(),
                window: Default::default(),
                marking: Default::default(),
                resumed: None,
                steers: Arc::default(),
                compact: Arc::default(),
                lift: Arc::default(),
                tokens: Arc::default(),
                read_results: Default::default(),
                side: Default::default(),
                stopping: Arc::new(AtomicBool::new(false)),
            };
            let began = now_ms();
            let exit = tokio::time::timeout(Duration::from_secs(10), task.execute(cancelled))
                .await
                .unwrap();
            // Tried again after the first hold's wait, a minute: by then the
            // signer may ask the CLI again, so a login made meanwhile is used.
            let Exit::Paced(resume_at) = exit else {
                panic!("{name}: the turn did not park on its hold");
            };
            assert!(resume_at >= began + 60_000, "{name}");
            let status = store
                .op("status", move |db| db.turn_status(name, turn))
                .await
                .unwrap();
            assert_eq!(status, "paced", "{name}");
            let events = store
                .op("events", move |db| db.events(name, 0, 64))
                .await
                .unwrap();
            let paced = events["events"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["event"] == "turn_paced")
                .unwrap()
                .clone();
            assert_eq!(paced["data"]["blocked"]["code"], code, "{name}");
            assert_eq!(paced["data"]["resume_at_ms"], resume_at, "{name}");
            drop(store);
            let _ = tokio::time::timeout(Duration::from_secs(2), publisher).await;
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_shut_load_gate_holds_a_batch_whole_when_a_later_call_is_a_command() {
        use agent_runtime::{
            codec::Family,
            provider::Transport,
            store::{Binding, TurnOptions},
        };
        let dir = std::env::temp_dir().join(format!("agent-load-batch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("notes.txt"), "hello").unwrap();
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let tools = ["shell".to_owned(), "read".to_owned()];
        let calls: Vec<ToolCall> = [
            ("read", "read-1", json!({"path": dir.join("notes.txt")})),
            ("shell", "shell-1", json!({"command": "true"})),
        ]
        .into_iter()
        .map(|(name, id, arguments)| ToolCall {
            custom: false,
            name: name.into(),
            call_id: id.into(),
            arguments: arguments.to_string(),
            links: Default::default(),
        })
        .collect();
        let round = calls.clone();
        let workspace = dir.clone();
        let (turn, record) = store
            .op("create", move |db| {
                db.create(
                    "Bob",
                    workspace.to_str(),
                    Binding {
                        provider: "openai",
                        family: Family::Responses,
                        model: "synthetic",
                        instructions: "",
                        effort: None,
                        budget_tokens: None,
                        budget_counts: Default::default(),
                        tools: &tools,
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
                        metadata: None,
                    },
                )?;
                let turn = (db.begin(
                    "Bob",
                    "first",
                    "work",
                    true,
                    &TurnOptions::default(),
                    |_, _| Ok(()),
                )?)
                .turn;
                let items = (round.iter())
                    .map(|call| {
                        serde_json::to_vec(&json!({"type":"function_call","call_id":call.call_id,
                            "name":call.name,"arguments":call.arguments}))
                        .unwrap()
                        .into()
                    })
                    .collect();
                db.append(turn, items, &round, None)?;
                Ok((turn, db.inspect("Bob")?))
            })
            .await
            .unwrap();
        // The machine is loaded and one of the daemon's commands runs.
        let (_gate, readings) = watch::channel(false);
        let registry = (Registry::new("shell,read").unwrap())
            .with_process_budget(4)
            .with_load_readings(readings);
        let (started, running) = tokio::sync::oneshot::channel();
        let busy = tokio::spawn(registry.foreground(
            "sleep 30".into(),
            dir.clone(),
            Some(60_000),
            Vec::new(),
            None,
            registry.place(),
            started,
            None,
        ));
        running.await.unwrap();
        assert!(!registry.admits());
        let provider = Provider::new(
            Transport::new(1, 1).unwrap(),
            Family::Responses,
            "http://127.0.0.1:9/v1",
            None,
        )
        .unwrap();
        let task = Turn {
            aheads: Default::default(),
            ahead: None,
            after: Default::default(),
            tailing: Default::default(),
            failed: Default::default(),
            estimate: Default::default(),
            trace: Default::default(),
            identity: 0,
            bot: "Bob".into(),
            turn,
            store: store.clone(),
            providers: Arc::default(),
            fallbacks: Default::default(),
            registry: registry.clone(),
            hub: Hub::default(),
            handles: Handles::new(mpsc::unbounded_channel().0),
            background_failures: mpsc::unbounded_channel().0,
            settings: Default::default(),
            rules: Default::default(),
            given_rules: Default::default(),
            given_readable: Default::default(),
            ruled: Default::default(),
            window: Default::default(),
            marking: Default::default(),
            resumed: None,
            steers: Arc::default(),
            compact: Arc::default(),
            lift: Arc::default(),
            tokens: Arc::default(),
            read_results: Default::default(),
            side: Default::default(),
            stopping: Arc::new(AtomicBool::new(false)),
        };
        let policy = serde_json::from_value(json!({"prefix_rules": [
            {"pattern": ["rm"], "decision": "forbidden"},
            {"pattern": ["git", "push"], "decision": "prompt"},
        ]}))
        .unwrap();
        *task.rules.lock().unwrap() = Some(Arc::new(agent_runtime::rules::Rules::new(policy)));
        let _ = task.settings.set(record.settings.clone());
        // A forbidden command starts nothing: it is refused at once,
        // however loaded the machine.
        let forbidden = ToolCall {
            custom: false,
            name: "shell".into(),
            call_id: "shell-2".into(),
            arguments: json!({"command": "rm -rf x"}).to_string(),
            links: Default::default(),
        };
        assert!(task.load_holds(&record, &calls[1], &dir));
        assert!(!task.load_holds(&record, &forbidden, &dir));
        // Nor is one a rule asks about with no gate to ask: it is refused.
        let asked = ToolCall {
            call_id: "shell-3".into(),
            arguments: json!({"command": "git push"}).to_string(),
            ..forbidden.clone()
        };
        assert!(!task.load_holds(&record, &asked, &dir));
        // The read first would run with the command beside it: the gate
        // holds both, neither started, and names the command it holds.
        let stop = tokio::time::timeout(
            Duration::from_secs(10),
            task.execute_calls(
                calls.clone(),
                (&provider, "synthetic"),
                None,
                &dir,
                &[],
                &record,
                None,
                None,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(stop, Some(Stop::Parked)));
        let (waiting, started) = store
            .op("parked", move |db| {
                let waiting = db.waiting_turns()?.into_iter().find(|w| w.turn == turn);
                let events = db.events("Bob", 0, 64)?;
                let started = (events["events"].as_array().unwrap().iter())
                    .filter(|e| e["event"] == "tool_started")
                    .count();
                Ok((waiting.unwrap(), started))
            })
            .await
            .unwrap();
        assert!(waiting.load);
        assert_eq!(waiting.call_id, "shell-1");
        assert_eq!(waiting.pending, calls);
        assert_eq!(started, 0);
        busy.abort();
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn read_ahead_batches_stop_at_either_bound() {
        let ids: Vec<i64> = (1..=200).collect();
        let small = vec![10u32; 200];
        let by_count = batches(&ids, &small, &[]);
        assert_eq!(
            by_count.iter().map(Vec::len).collect::<Vec<_>>(),
            [64, 64, 64, 8]
        );
        // Two 100 KiB items fill a batch; a 1 MiB item travels alone.
        let sizes = [100 << 10, 100 << 10, 100 << 10, 1 << 20, 10, 10];
        let by_bytes = batches(&ids[..6], &sizes, &[]);
        assert_eq!(by_bytes, [vec![1, 2], vec![3], vec![4], vec![5, 6]]);
        // A picture's bytes count as read, though it weighs little.
        let pictured = batches(&ids[..3], &[10, 10, 10], &[1 << 20, 0, 0]);
        assert_eq!(pictured, [vec![1], vec![2, 3]]);
        assert!(batches(&[], &[], &[]).is_empty());
    }

    /// A window of four 4000-byte items whose span is the first two, sent
    /// whole by the call; 1000 bytes of instructions and tools, 500 ahead
    /// of the window, a 200-byte request, and a request of its own of
    /// 100 + 8301 bytes.
    fn shape<'a>(family: agent_runtime::codec::Family, sizes: &'a [u32]) -> Shape<'a> {
        const IDS: [i64; 4] = [1, 2, 3, 4];
        const THINKING: [u32; 4] = [0; 4];
        Shape {
            family,
            marks: &[],
            ids: &IDS[..sizes.len()],
            sizes,
            thinking: &THINKING[..sizes.len()],
            strip: Strip::default(),
            span: 0..2,
            sent: sizes.len(),
            past: true,
            fixed: 1000,
            ahead: ContextUsage {
                bytes: 500,
                items: 1,
            },
            request: 200,
            own_fixed: 100,
            own_items: 300 + 8001,
            limit: ContextUsage {
                bytes: 1 << 20,
                items: 1000,
            },
        }
    }

    #[test]
    fn a_summary_copies_what_the_cache_reads_when_that_is_cheaper() {
        use agent_runtime::codec::Family::{Anthropic, Responses};
        let four = [4000; 4];
        let choice = |shape: Shape<'_>| {
            let choice = choose(&shape);
            (choice.copy, choice.copy_cost, choice.own_cost)
        };
        // The Responses cache reads any prefix of the call: through the
        // span, 9501 of 9701 bytes cached, costs 200 + 950.
        assert_eq!(
            choice(shape(Responses, &four)),
            (Some(2), Some(1150), Some(8401))
        );
        // Anthropic's reads where the call ended: the whole window, 200 +
        // 1750. Through the span only the instructions and tools are read.
        assert_eq!(
            choice(shape(Anthropic, &four)),
            (Some(4), Some(1950), Some(8401))
        );
        // A view an earlier call sent through its newest boundary is known
        // sent through the span: a long tail after it is sent uncached,
        // and the request of its own is cheaper; a short one is not.
        let inherited = |sizes| Shape {
            sent: 2,
            ..shape(Anthropic, sizes)
        };
        assert_eq!(choice(inherited(&four)), (None, Some(8801), Some(8401)));
        assert_eq!(
            choice(inherited(&[4000, 4000, 500])),
            (Some(3), Some(1651), Some(8401))
        );
        // A catch-up step's summary covers only its span.
        let step = Shape {
            past: false,
            ..shape(Anthropic, &four)
        };
        assert_eq!(choice(step), (None, Some(8801), Some(8401)));
        // A whole copy over the input limit is trimmed to the span, and
        // with neither fitting the summary is a request of its own.
        let limit = |family, bytes| Shape {
            limit: ContextUsage { bytes, items: 1000 },
            ..shape(family, &four)
        };
        assert_eq!(
            choice(limit(Responses, 10_000)),
            (Some(2), Some(1150), Some(8401))
        );
        assert_eq!(
            choice(limit(Anthropic, 10_000)),
            (None, Some(8801), Some(8401))
        );
        assert_eq!(choice(limit(Responses, 8000)), (None, None, Some(8401)));
        // Thinking a request strips counts out of either estimate: a copy
        // strips what the call did, a request of its own all of it.
        let thinking = [1000, 0, 0, 0];
        let stripped = Shape {
            thinking: &thinking,
            strip: Strip {
                below: 2,
                from: 0,
                to: 0,
            },
            ..shape(Anthropic, &four)
        };
        assert_eq!(choice(stripped), (Some(4), Some(1850), Some(7401)));
    }

    /// A read of the person's folder that never answers (a mount whose
    /// server is gone, as a channel no one sends on stands in for here)
    /// holds a spawn only until a steer comes: no time ends it, the steer
    /// ends it with what it waited on, and one that answers is its answer.
    #[tokio::test]
    async fn a_steer_ends_a_folder_read_that_never_answers() {
        let dir = std::env::temp_dir().join(format!("agent-folder-read-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let task = Turn {
            aheads: Default::default(),
            ahead: None,
            after: Default::default(),
            tailing: Default::default(),
            failed: Default::default(),
            estimate: Default::default(),
            trace: Default::default(),
            identity: 0,
            bot: "Bob".into(),
            turn: 1,
            store,
            fallbacks: Default::default(),
            providers: Arc::default(),
            registry: Registry::new("echo").unwrap(),
            hub: Hub::default(),
            handles: Handles::new(mpsc::unbounded_channel().0),
            background_failures: mpsc::unbounded_channel().0,
            settings: Default::default(),
            rules: Default::default(),
            given_rules: Default::default(),
            given_readable: Default::default(),
            ruled: Default::default(),
            window: Default::default(),
            marking: Default::default(),
            resumed: None,
            steers: Arc::default(),
            compact: Arc::default(),
            lift: Arc::default(),
            tokens: Arc::default(),
            read_results: Default::default(),
            side: Default::default(),
            stopping: Arc::new(AtomicBool::new(false)),
        };
        // One that answers is its answer, though a steer already waits
        // for the boundary.
        task.lift.arm(Steerer::Anyone);
        let read = task.on_folder("/somewhere", || Ok(7)).await.unwrap();
        assert_eq!(read, 7);
        // One that never answers waits, with no time of its own...
        let (answer, stuck) = std::sync::mpsc::channel::<()>();
        let reading = move || {
            let _ = stuck.recv();
            Ok(())
        };
        let waiting = task.on_folder(dir.to_str().unwrap(), reading);
        tokio::pin!(waiting);
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut waiting)
                .await
                .is_err(),
            "a read that has not answered is waited on"
        );
        // ...until a steer for the turn comes, which ends it, naming the
        // folder it read.
        task.lift.arm(Steerer::Anyone);
        let error = tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("a steer ends the wait")
            .unwrap_err();
        assert_eq!(error.code, "folder_unanswered");
        let detail = error.detail.unwrap();
        assert!(detail.starts_with(dir.to_str().unwrap()), "{detail}");
        assert!(detail.contains("nothing was made"), "{detail}");
        // Made again, the call takes no second thread while the first read
        // waits: it waits behind it, and a steer ends that wait too.
        let started = Arc::new(AtomicBool::new(false));
        let again = task.on_folder(dir.to_str().unwrap(), {
            let started = started.clone();
            move || {
                started.store(true, Relaxed);
                Ok(())
            }
        });
        tokio::pin!(again);
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut again)
                .await
                .is_err()
        );
        task.lift.arm(Steerer::Anyone);
        let error = again.await.unwrap_err();
        assert_eq!(error.code, "folder_unanswered");
        assert!(!started.load(Relaxed), "no second read started");
        // Once the file system answers, the first read's thread is let go
        // and the folder forgotten, with no other call to read it...
        let held = || folder_reads().contains_key(dir.to_str().unwrap());
        assert!(held());
        let _ = answer.send(());
        tokio::time::timeout(Duration::from_secs(5), async {
            while held() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the folder is forgotten when its read ends");
        // ...and it is read again.
        task.on_folder(dir.to_str().unwrap(), || Ok(()))
            .await
            .unwrap();
        assert!(!held());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_folder_is_forgotten_when_its_last_hold_ends_at_once() {
        // Holds that end together, as a cut call's and its read's can.
        for round in 0..2000 {
            let folder = format!("/held-together/{round}");
            let first = FolderHold::new(&folder);
            let second = first.again();
            let ends = [first, second].map(|hold| std::thread::spawn(move || drop(hold)));
            ends.into_iter().for_each(|end| end.join().unwrap());
            assert!(!folder_reads().contains_key(&folder), "{folder}");
        }
    }
}
