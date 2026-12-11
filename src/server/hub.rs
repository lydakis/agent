//! Live event fan-out. The stdio owner receives everything with backpressure;
//! socket followers receive their bots' events and are dropped when they lag.
//! A follower of `*` receives every bot's events on one connection, replayed
//! from a store-wide cursor, so a fleet controller needs one subscription.
//! A session serving a gate tag receives only the calls announced for it.
use agent_runtime::{
    Error, Result, fail,
    output::{Frame, Output},
    store::{Database, EVENT_PAGE_KINDS, Served, Store, glob},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Semaphore, mpsc, watch};

pub struct Subscription {
    session: u64,
    output: Output,
    /// The event kinds it asked for, when it asked for some: others pass
    /// it by. Notices about the stream itself always reach it.
    kinds: Option<Arc<HashSet<String>>>,
    /// The GLOB pattern it follows, when it names bots by one: a replay
    /// reads every bot's events and passes the others by, as the publisher
    /// does.
    pattern: Option<Arc<str>>,
    live: bool,
    cancelled: bool,
    replay: Option<tokio::task::AbortHandle>,
    last_cursor: i64,
}
impl Subscription {
    pub fn set_replay(&mut self, task: tokio::task::AbortHandle) {
        if self.cancelled {
            task.abort();
        }
        self.replay = Some(task);
    }
    fn cancel(&mut self) {
        self.cancelled = true;
        if let Some(task) = self.replay.take() {
            task.abort();
        }
    }
}
pub type Sub = Arc<Mutex<Subscription>>;
/// An event on its way to the sessions that hear it, encoded when the
/// first of them takes it and kept for the rest.
pub struct Encoding<'a> {
    pub event: &'a Value,
    frame: Option<Result<Frame>>,
}
impl<'a> Encoding<'a> {
    pub fn of(event: &'a Value) -> Self {
        Self { event, frame: None }
    }
    /// Its JSON line, encoded on the first call.
    pub fn frame(&mut self) -> Result<&Frame> {
        let event = self.event;
        (self
            .frame
            .get_or_insert_with(|| Frame::encode(event))
            .as_ref())
        .map_err(Clone::clone)
    }
}
/// Whether `event` is one of `kinds`, or any event when none were named,
/// of a bot `pattern` matches when one was.
fn wanted(kinds: Option<&Arc<HashSet<String>>>, pattern: Option<&Arc<str>>, event: &Value) -> bool {
    kinds.is_none_or(|kinds| (event["event"].as_str()).is_some_and(|kind| kinds.contains(kind)))
        && pattern
            .is_none_or(|pattern| (event["bot"].as_str()).is_some_and(|bot| glob(pattern, bot)))
}
/// `event` as a pattern's follow delivers it: naming the pattern as
/// `following`, so a session that follows a pattern beside a bot of it
/// tells which follow brought each event.
fn followed(mut event: Value, pattern: Option<&Arc<str>>) -> Value {
    if let Some(pattern) = pattern {
        event["following"] = Value::from(&**pattern);
    }
    event
}
/// Whether `bot` names bots by a GLOB pattern other than every bot's: no
/// name holds `*`, `?` or `[`.
pub fn is_pattern(bot: &str) -> bool {
    bot != ALL && bot.contains(['*', '?', '['])
}
/// Keep `subs` other than `session`'s, cancelling that session's. The
/// session is read without locking, since a replay's switch to live holds
/// its subscription's lock across a store job.
fn retain_other_session(subs: &mut Vec<(u64, Sub)>, session: u64) {
    subs.retain(|(id, sub)| {
        if *id == session {
            sub.lock().unwrap().cancel();
        }
        *id != session
    });
}
/// The subscription name that means every bot.
pub const ALL: &str = "*";
/// The session serving one gate tag. It receives each call announced for
/// the tag past `cursor`, the point where the listing it was handed ends,
/// and keeps the tag while it renews before `deadline`.
pub struct Approver {
    session: u64,
    output: Output,
    feed: Feed,
    lease: u64,
    lease_ms: u64,
    deadline: Instant,
    /// Its key in the hub's `expiries`: no later than `deadline`, which
    /// only moves later.
    indexed: Instant,
    cursor: i64,
    /// Calls announced past `cursor` are queued for it.
    live: bool,
    /// Its serve reply is queued: the lease runs, and its pushes go out.
    started: bool,
    answering: bool,
}
impl Approver {
    fn expired(&self, now: Instant) -> bool {
        self.started && !self.answering && self.deadline <= now
    }
    /// Queue delivery after the listing the serving job read: only calls
    /// announced past `cursor` are new to the approver. They wait until
    /// the serve reply is queued.
    pub fn go_live(&mut self, cursor: i64) {
        self.cursor = cursor;
        self.live = true;
    }
}
pub type Serving = Arc<Mutex<Approver>>;
/// How many pushes may wait for one holder. A group commit can publish many
/// parts at once, each up to 256 KiB of calls; they wait here for room in
/// the session's output rather than closing it. A holder this far behind
/// has stopped reading.
const FEED_PARTS: usize = 128;
/// Whether a feed's calls still go out.
#[derive(Clone, Copy, PartialEq)]
enum Flow {
    Open,
    /// Calls wait until the serve reply is queued.
    Paused,
    /// The lease ended: calls still waiting are dropped, and only the
    /// notice that says so goes out.
    Ended,
}
/// The pushes to one lease's holder, in order: its calls and the notice
/// that it lost the tag.
struct Feed {
    sender: mpsc::UnboundedSender<(Value, bool)>,
    queued: Arc<AtomicUsize>,
    flow: watch::Sender<Flow>,
}
impl Feed {
    fn new(output: Output, flow: Flow) -> Self {
        let (sender, mut receiver) = mpsc::unbounded_channel::<(Value, bool)>();
        let queued = Arc::new(AtomicUsize::new(0));
        let counted = queued.clone();
        let (flow, mut state) = watch::channel(flow);
        tokio::spawn(async move {
            while let Some((message, notice)) = receiver.recv().await {
                let sent = Self::deliver(&output, &mut state, &message, notice).await;
                counted.fetch_sub(1, Ordering::Relaxed);
                if sent.is_err() {
                    break;
                }
            }
        });
        Self {
            sender,
            queued,
            flow,
        }
    }
    /// Send one push as the flow allows. A pause or an end also stops a
    /// send still waiting for room in the output, so no call goes out
    /// under a lease that ended while it waited.
    async fn deliver(
        output: &Output,
        state: &mut watch::Receiver<Flow>,
        message: &Value,
        notice: bool,
    ) -> Result<()> {
        loop {
            let flow = *state.borrow_and_update();
            if flow == Flow::Ended && !notice {
                return Ok(());
            }
            if flow == Flow::Paused {
                // Gone while paused: nobody holds the lease any more.
                if state.changed().await.is_err() {
                    return Ok(());
                }
                continue;
            }
            let check = state.clone();
            let mut send = std::pin::pin!(output.send_ref(message));
            let mut guarded = std::future::poll_fn(|cx| {
                // Hold the flow through each synchronous send poll, including
                // admission to the output queue. Ending the lease cannot
                // interleave between the check and that admission.
                let flow = check.borrow();
                if *flow == Flow::Ended && !notice {
                    return std::task::Poll::Ready(Ok(()));
                }
                std::future::Future::poll(send.as_mut(), cx)
            });
            tokio::select! {
                biased;
                changed = state.changed() => if changed.is_err() {
                    return guarded.await;
                },
                sent = &mut guarded => return sent,
            }
        }
    }
    /// Queue a call. False when the holder has stopped reading.
    fn push(&self, message: Value) -> bool {
        self.queued.fetch_add(1, Ordering::Relaxed) < FEED_PARTS
            && self.sender.send((message, false)).is_ok()
    }
    fn resume(&self) {
        self.flow.send_if_modified(|flow| {
            let paused = *flow == Flow::Paused;
            if paused {
                *flow = Flow::Open;
            }
            paused
        });
    }
    /// Drop the calls still waiting, and send `notice` after them.
    fn end(&self, notice: Option<Value>) {
        self.flow.send_replace(Flow::Ended);
        if let Some(notice) = notice {
            self.queued.fetch_add(1, Ordering::Relaxed);
            let _ = self.sender.send((notice, true));
        }
    }
}
/// Literal prefix before the first GLOB metacharacter (`*`, `?`, `[`) and
/// whether the rest is only `*` (so matching the prefix is sufficient).
fn split_pattern(pattern: &str) -> (&[u8], bool) {
    let bytes = pattern.as_bytes();
    let Some(at) = bytes.iter().position(|b| matches!(b, b'*' | b'?' | b'[')) else {
        return (bytes, false);
    };
    let pure = bytes[at..].iter().all(|&b| b == b'*');
    (&bytes[..at], pure)
}

/// Compressed byte radix trie for literal-prefix patterns (`shop.*`,
/// `proj-1.worker-*`, `shop.w?`), plus a small fallback list for patterns
/// that begin with a wildcard (`*.lead`, `?a`, `[a-z]*`).
#[derive(Default)]
struct PatternIndex {
    root: PrefixNode,
    fallback: Vec<String>,
}

#[derive(Default)]
struct PrefixNode {
    /// Outgoing edges sorted by their first byte (each edge is non-empty and
    /// sibling edges begin with distinct bytes).
    children: Vec<(Vec<u8>, PrefixNode)>,
    /// Patterns whose literal prefix ends here and whose tail is only `*`.
    pure: Vec<String>,
    /// Patterns whose literal prefix ends here and whose tail still needs `glob`.
    globs: Vec<String>,
}

impl PrefixNode {
    fn is_empty(&self) -> bool {
        self.children.is_empty() && self.pure.is_empty() && self.globs.is_empty()
    }

    fn insert(&mut self, mut rem: &[u8], pattern: &str, pure: bool) {
        let mut node = self;
        loop {
            if rem.is_empty() {
                let list = if pure {
                    &mut node.pure
                } else {
                    &mut node.globs
                };
                if !list.iter().any(|existing| existing == pattern) {
                    list.push(pattern.to_owned());
                }
                return;
            }
            let first = rem[0];
            match node
                .children
                .binary_search_by_key(&first, |(edge, _)| edge[0])
            {
                Err(at) => {
                    let mut child = PrefixNode::default();
                    let list = if pure {
                        &mut child.pure
                    } else {
                        &mut child.globs
                    };
                    list.push(pattern.to_owned());
                    node.children.insert(at, (rem.to_vec(), child));
                    return;
                }
                Ok(at) => {
                    let common = node.children[at]
                        .0
                        .iter()
                        .zip(rem)
                        .take_while(|(a, b)| a == b)
                        .count();
                    let edge_len = node.children[at].0.len();
                    if common == edge_len {
                        rem = &rem[common..];
                        node = &mut node.children[at].1;
                        continue;
                    }
                    // Split existing edge at `common`.
                    let tail = node.children[at].0.split_off(common);
                    let old_child = std::mem::take(&mut node.children[at].1);
                    let mut split = PrefixNode::default();
                    split.children.push((tail, old_child));
                    let rest = &rem[common..];
                    if rest.is_empty() {
                        let list = if pure {
                            &mut split.pure
                        } else {
                            &mut split.globs
                        };
                        list.push(pattern.to_owned());
                    } else {
                        let mut new_child = PrefixNode::default();
                        let list = if pure {
                            &mut new_child.pure
                        } else {
                            &mut new_child.globs
                        };
                        list.push(pattern.to_owned());
                        let pos = split
                            .children
                            .binary_search_by_key(&rest[0], |(edge, _)| edge[0])
                            .unwrap_err();
                        split.children.insert(pos, (rest.to_vec(), new_child));
                    }
                    node.children[at].1 = split;
                    return;
                }
            }
        }
    }

    fn remove(&mut self, rem: &[u8], pattern: &str, pure: bool) {
        if rem.is_empty() {
            let list = if pure {
                &mut self.pure
            } else {
                &mut self.globs
            };
            list.retain(|existing| existing != pattern);
            return;
        }
        let Ok(at) = self
            .children
            .binary_search_by_key(&rem[0], |(edge, _)| edge[0])
        else {
            return;
        };
        if !rem.starts_with(&self.children[at].0) {
            return;
        }
        let edge_len = self.children[at].0.len();
        self.children[at].1.remove(&rem[edge_len..], pattern, pure);
        if self.children[at].1.is_empty() {
            self.children.remove(at);
        } else if self.children[at].1.pure.is_empty()
            && self.children[at].1.globs.is_empty()
            && self.children[at].1.children.len() == 1
        {
            let (child_edge, child_node) = self.children[at].1.children.pop().unwrap();
            self.children[at].0.extend_from_slice(&child_edge);
            self.children[at].1 = child_node;
        }
    }
}

impl PatternIndex {
    fn insert(&mut self, pattern: &str) {
        let (prefix, pure) = split_pattern(pattern);
        if prefix.is_empty() {
            if !self.fallback.iter().any(|existing| existing == pattern) {
                self.fallback.push(pattern.to_owned());
            }
            return;
        }
        self.root.insert(prefix, pattern, pure);
    }

    fn remove(&mut self, pattern: &str) {
        let (prefix, pure) = split_pattern(pattern);
        if prefix.is_empty() {
            self.fallback.retain(|existing| existing != pattern);
            return;
        }
        self.root.remove(prefix, pattern, pure);
    }

    fn is_empty(&self) -> bool {
        self.root.children.is_empty() && self.fallback.is_empty()
    }

    fn any_match<'a>(&'a self, bot: &str, mut f: impl FnMut(&'a str) -> bool) -> bool {
        if self.is_empty() {
            return false;
        }
        let mut rem = bot.as_bytes();
        let mut node = &self.root;
        while !rem.is_empty() {
            let Ok(at) = node
                .children
                .binary_search_by_key(&rem[0], |(edge, _)| edge[0])
            else {
                break;
            };
            let (edge, child) = &node.children[at];
            if !rem.starts_with(edge) {
                break;
            }
            rem = &rem[edge.len()..];
            node = child;
            for pattern in &node.pure {
                if f(pattern) {
                    return true;
                }
            }
            for pattern in &node.globs {
                if glob(pattern, bot) && f(pattern) {
                    return true;
                }
            }
        }
        for pattern in &self.fallback {
            if glob(pattern, bot) && f(pattern) {
                return true;
            }
        }
        false
    }

    fn for_each_match<'a>(&'a self, bot: &str, mut f: impl FnMut(&'a str)) {
        self.any_match(bot, |pattern| {
            f(pattern);
            false
        });
    }
}

#[derive(Clone)]
pub struct Hub {
    inner: Arc<Mutex<HubInner>>,
    /// True whenever at least one subscription or firehose is registered, so
    /// zero-listener live deltas skip event construction and locking entirely.
    has_listeners: Arc<AtomicBool>,
    /// True whenever at least one stdio firehose is registered, so socket mode
    /// avoids a second lock or `Vec<Output>` allocation.
    has_firehose: Arc<AtomicBool>,
    /// The newest durable cursor delivered to every live follower.
    published: Arc<watch::Sender<i64>>,
    /// Seats for replay pages on the reader pool: all readers but one, as
    /// the observation lane takes them, so a turn's own reads always find
    /// a connection however many followers are catching up.
    pages: Arc<Semaphore>,
    counts: Arc<Counts>,
}
/// What the hub carried since the daemon started, for `stats`: events
/// published (durable and live), deliveries to followers' queues, and
/// followers dropped because their queue was full.
#[derive(Default)]
struct Counts {
    durable: AtomicU64,
    live: AtomicU64,
    delivered: AtomicU64,
    dropped: AtomicU64,
    /// Delivered, by the program of the session it went to.
    delivered_to: [AtomicU64; agent_runtime::output::PROGRAMS],
}
impl Counts {
    fn delivered(&self, output: &Output) {
        self.delivered.fetch_add(1, Ordering::Relaxed);
        output.delivered();
        if let Some(count) = self.delivered_to.get(output.program()) {
            count.fetch_add(1, Ordering::Relaxed);
        }
    }
}
impl Default for Hub {
    fn default() -> Self {
        // Leases start from a random point each run, so a number from
        // before a restart matches the lease its tag has after only by a
        // 2^-52 chance, whatever the clock does. Below 2^53, so a client
        // reading JSON numbers as doubles keeps them exact.
        use std::hash::{BuildHasher, Hasher};
        let seed = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish()
            >> 12;
        Self {
            inner: Arc::new(Mutex::new(HubInner {
                next_lease: seed,
                ..HubInner::default()
            })),
            has_listeners: Arc::new(AtomicBool::new(false)),
            has_firehose: Arc::new(AtomicBool::new(false)),
            published: Arc::default(),
            pages: Arc::new(Semaphore::new(1)),
            counts: Arc::default(),
        }
    }
}
#[derive(Default)]
struct HubInner {
    firehose: Vec<(u64, Output)>,
    subs: HashMap<String, Vec<(u64, Sub)>>,
    /// The bots each session follows by name, so a session closing visits
    /// only their followers, however many bots others follow.
    follows: HashMap<u64, HashSet<String>>,
    /// The GLOB patterns some session follows, each a key of `subs`: an
    /// event goes to those it matches besides its bot's and `*`'s.
    patterns: PatternIndex,
    approvers: HashMap<String, Serving>,
    /// Every entry of `approvers` once, by lease and a deadline no later
    /// than its own, so leases that ran out are found without visiting the
    /// rest. Renewals move only the deadline; the key catches up when it
    /// comes due.
    expiries: BTreeMap<(Instant, u64), String>,
    next_lease: u64,
}
impl HubInner {
    fn insert(&mut self, tag: &str, serving: Serving) {
        let key = {
            let mut held = serving.lock().unwrap();
            held.indexed = held.deadline;
            (held.indexed, held.lease)
        };
        self.expiries.insert(key, tag.to_owned());
        self.approvers.insert(tag.to_owned(), serving);
    }
    fn remove(&mut self, tag: &str) -> Option<Serving> {
        let serving = self.approvers.remove(tag)?;
        let key = {
            let held = serving.lock().unwrap();
            (held.indexed, held.lease)
        };
        self.expiries.remove(&key);
        Some(serving)
    }
    /// End the leases that ran out and tell their holders. A lease whose
    /// serve reply is not out yet has not started, so it is kept for
    /// another period.
    fn expire_due(&mut self, now: Instant) {
        while let Some(entry) = self.expiries.first_entry() {
            if entry.key().0 > now {
                break;
            }
            let ((_, lease), tag) = entry.remove_entry();
            let Some(serving) = self.approvers.get(&tag).cloned() else {
                continue;
            };
            let mut held = serving.lock().unwrap();
            if held.expired(now) {
                held.feed.end(Some(lost(&tag, lease)));
                drop(held);
                self.approvers.remove(&tag);
            } else {
                if !held.started || held.answering {
                    held.deadline = now + Duration::from_millis(held.lease_ms);
                }
                held.indexed = held.deadline;
                self.expiries.insert((held.indexed, lease), tag);
            }
        }
    }
}
/// What a serving session is told when its tag passes to another holder,
/// its lease runs out, or it answers with a lease that ended.
fn lost(tag: &str, lease: u64) -> Value {
    json!({"event":"approvals_lost","tag":tag,"lease":lease,"durable":false})
}
impl Hub {
    /// Replay pages take `seats`, shared with the observation lane, so
    /// together they leave a reader for turns' own reads.
    pub fn with_page_seats(mut self, seats: Arc<Semaphore>) -> Self {
        self.pages = seats;
        self
    }
    /// Hand `tag` to `session` under a new lease, not yet live: the job
    /// that lists the tag's waiting calls makes it live. A tag another
    /// session holds is refused until that session closes or lets its
    /// lease run out. Duplicate registration on the same session is also
    /// refused: renew the existing lease instead.
    pub fn serve(
        &self,
        tag: &str,
        session: u64,
        output: Output,
        lease_ms: u64,
    ) -> Result<(u64, Serving)> {
        let mut inner = self.inner.lock().unwrap();
        let now = Instant::now();
        if let Some(held) = inner.approvers.get(tag) {
            let held = held.lock().unwrap();
            if !held.expired(now) {
                // Only a started lease that is not mid-answer runs out.
                let left = (held.started && !held.answering)
                    .then(|| held.deadline.saturating_duration_since(now).as_millis() as u64);
                // A session serving the tag already keeps it by renewing.
                if held.session == session {
                    return Err(Error::with(
                        "approvals_served",
                        format!("this session serves {tag} already; renew its lease"),
                    )
                    .facts(json!({"tag":tag,"lease":held.lease,"lease_left_ms":left})));
                }
                return Err(Error::with(
                    "approvals_served",
                    format!("another session serves {tag} until it lets go or its lease runs out"),
                )
                .facts(json!({"tag":tag,"lease_left_ms":left})));
            }
        }
        // Leases that ran out go now, whichever tag they held, so tags
        // served once and let go do not accumulate.
        inner.expire_due(now);
        inner.next_lease += 1;
        let lease = inner.next_lease;
        let approver = Arc::new(Mutex::new(Approver {
            session,
            feed: Feed::new(output.clone(), Flow::Paused),
            output,
            lease,
            lease_ms,
            deadline: now + Duration::from_millis(lease_ms),
            indexed: now,
            cursor: i64::MAX,
            live: false,
            started: false,
            answering: false,
        }));
        inner.insert(tag, approver.clone());
        Ok((lease, approver))
    }
    /// Start a registration or finish an answer once its reply is queued.
    /// The lease period runs from here. New registrations also release
    /// their waiting pushes after the reply. Invalid requests that never
    /// held the lease cannot renew it through this path.
    pub fn start(&self, tag: &str, session: u64, lease: u64) {
        let inner = self.inner.lock().unwrap();
        if let Some(held) = inner.approvers.get(tag) {
            let mut held = held.lock().unwrap();
            if held.session == session && held.lease == lease && (!held.started || held.answering) {
                held.answering = false;
                held.started = true;
                held.deadline = Instant::now() + Duration::from_millis(held.lease_ms);
                held.feed.resume();
            }
        }
    }
    /// Remove a registration whose initial listing failed.
    pub fn unserve(&self, tag: &str, lease: u64) {
        let mut inner = self.inner.lock().unwrap();
        if inner
            .approvers
            .get(tag)
            .is_some_and(|held| held.lock().unwrap().lease == lease)
            && let Some(failed) = inner.remove(tag)
        {
            failed.lock().unwrap().feed.end(None);
        }
    }
    /// Keep `tag` for `session` under `lease` for another lease period.
    /// A lease that ended, by takeover, by running out, or by the session
    /// closing, is refused with `approvals_lost`; one that ran out is ended
    /// here, and its holder told.
    pub fn renew(&self, tag: &str, session: u64, lease: u64) -> Result<u64> {
        self.keep(tag, session, lease, false)
            .map(|held| held.lock().unwrap().lease_ms)
    }
    /// Keep an accepted answer's lease until its reply is queued. The
    /// dispatcher calls `start` on both successful and failed answers;
    /// closing the session removes it if the reply cannot be queued.
    pub fn hold(&self, tag: &str, session: u64, lease: u64) -> Result<()> {
        self.keep(tag, session, lease, true).map(|_| ())
    }
    fn keep(&self, tag: &str, session: u64, lease: u64, answering: bool) -> Result<Serving> {
        let mut inner = self.inner.lock().unwrap();
        let Some(serving) = inner.approvers.get(tag).cloned() else {
            return fail("approvals_lost");
        };
        let mut held = serving.lock().unwrap();
        if held.session != session || held.lease != lease {
            return fail("approvals_lost");
        }
        let now = Instant::now();
        if held.expired(now) {
            held.feed.end(Some(lost(tag, lease)));
            drop(held);
            inner.remove(tag);
            return fail("approvals_lost");
        }
        held.deadline = now + Duration::from_millis(held.lease_ms);
        held.answering |= answering;
        drop(held);
        Ok(serving)
    }
    /// Which of `tags` sessions serve now, for who holds a parked call:
    /// one lookup per tag, never a scan of every tag served.
    pub fn serving<'a>(&self, tags: impl IntoIterator<Item = &'a str>) -> Vec<String> {
        let now = Instant::now();
        let inner = self.inner.lock().unwrap();
        tags.into_iter()
            .filter(|tag| {
                inner.approvers.get(*tag).is_some_and(|held| {
                    let held = held.lock().unwrap();
                    held.started && !held.expired(now)
                })
            })
            .map(str::to_owned)
            .collect()
    }
    /// The tags served now, for `stats`.
    pub fn served(&self) -> Vec<String> {
        let now = Instant::now();
        let inner = self.inner.lock().unwrap();
        let mut tags: Vec<String> = inner
            .approvers
            .iter()
            .filter(|(_, held)| {
                let held = held.lock().unwrap();
                held.started && !held.expired(now)
            })
            .map(|(tag, _)| tag.clone())
            .collect();
        tags.sort();
        tags
    }
    /// Deliver a committed round to the sessions serving its gate tags,
    /// each only the calls waiting on its tag. A holder whose lease ran out
    /// is told it lost the tag instead; one that has stopped reading is
    /// closed, like a lagging follower.
    pub fn approval(&self, round: &Served) {
        for tag in &round.tags {
            self.deliver(tag, round);
        }
    }
    fn deliver(&self, tag: &str, round: &Served) {
        let (serving, lease) = {
            // Decide expiry and remove under the same lock as renewal.
            let mut inner = self.inner.lock().unwrap();
            let Some(serving) = inner.approvers.get(tag).cloned() else {
                return;
            };
            let held = serving.lock().unwrap();
            if !held.live || round.cursor <= held.cursor {
                return;
            }
            if held.expired(Instant::now()) {
                held.feed.end(Some(lost(tag, held.lease)));
                drop(held);
                inner.remove(tag);
                return;
            }
            let lease = held.lease;
            drop(held);
            (serving, lease)
        };
        // Built outside the lock, and only for a tag someone serves. A
        // lease that ends meanwhile drops what is pushed to it.
        let Ok(messages) = round.messages(tag) else {
            return;
        };
        let held = serving.lock().unwrap();
        for mut message in messages {
            message["lease"] = json!(lease);
            message["durable"] = json!(false);
            if !held.feed.push(message) {
                let (session, output) = (held.session, held.output.clone());
                drop(held);
                self.close_session(session);
                output.close();
                return;
            }
        }
    }
    /// Whether any follower or stdio firehose is currently registered.
    pub fn has_listeners(&self) -> bool {
        self.has_listeners.load(Ordering::Acquire)
    }
    /// Record `count` live events skipped because no listener was registered.
    pub fn note_live(&self, count: u64) {
        self.counts.live.fetch_add(count, Ordering::Relaxed);
    }
    fn sync_flags(&self, inner: &HubInner) {
        let firehose = !inner.firehose.is_empty();
        self.has_firehose.store(firehose, Ordering::Release);
        self.has_listeners
            .store(firehose || !inner.subs.is_empty(), Ordering::Release);
    }
    pub fn add_firehose(&self, session: u64, output: Output) {
        let mut inner = self.inner.lock().unwrap();
        inner.firehose.push((session, output));
        self.sync_flags(&inner);
    }
    pub fn subscribe(
        &self,
        bot: &str,
        session: u64,
        output: Output,
        after: i64,
        kinds: Option<HashSet<String>>,
    ) -> Sub {
        let mut inner = self.inner.lock().unwrap();
        inner
            .follows
            .entry(session)
            .or_default()
            .insert(bot.to_owned());
        if is_pattern(bot) {
            inner.patterns.insert(bot);
        }
        let subs = inner.subs.entry(bot.to_owned()).or_default();
        retain_other_session(subs, session);
        let sub = Arc::new(Mutex::new(Subscription {
            session,
            output,
            kinds: kinds.map(Arc::new),
            pattern: is_pattern(bot).then(|| Arc::from(bot)),
            live: false,
            cancelled: false,
            replay: None,
            last_cursor: after,
        }));
        subs.push((session, sub.clone()));
        self.sync_flags(&inner);
        sub
    }
    pub fn unsubscribe(&self, bot: &str, session: u64) {
        let mut inner = self.inner.lock().unwrap();
        Self::unfollow(&mut inner, bot, session);
        if let Some(bots) = inner.follows.get_mut(&session) {
            bots.remove(bot);
            if bots.is_empty() {
                inner.follows.remove(&session);
            }
        }
        self.sync_flags(&inner);
    }
    /// End `session`'s follow of `bot`.
    fn unfollow(inner: &mut HubInner, bot: &str, session: u64) {
        if let Some(subs) = inner.subs.get_mut(bot) {
            retain_other_session(subs, session);
            if subs.is_empty() {
                inner.subs.remove(bot);
                inner.patterns.remove(bot);
            }
        }
    }
    pub fn close_session(&self, session: u64) {
        let mut inner = self.inner.lock().unwrap();
        inner.firehose.retain(|(id, _)| *id != session);
        for bot in inner.follows.remove(&session).unwrap_or_default() {
            Self::unfollow(&mut inner, &bot, session);
        }
        // A closed session's tags are free at once; nobody is left to tell.
        let HubInner {
            approvers,
            expiries,
            ..
        } = &mut *inner;
        approvers.retain(|_, serving| {
            let held = serving.lock().unwrap();
            if held.session == session {
                expiries.remove(&(held.indexed, held.lease));
                held.feed.end(None);
            }
            held.session != session
        });
        self.sync_flags(&inner);
    }
    /// How many copies of one of `bot`'s events `session` receives: once
    /// for the firehose, once following `*`, and once following the bot.
    pub fn deliveries(&self, bot: &str, session: u64) -> usize {
        if !self.has_listeners() {
            return 0;
        }
        let inner = self.inner.lock().unwrap();
        let follows = |name: &str| {
            inner.subs.get(name).map_or(0, |subs| {
                subs.iter().filter(|(id, _)| *id == session).count()
            })
        };
        let firehose = inner
            .firehose
            .iter()
            .filter(|(id, _)| *id == session)
            .count();
        let mut patterns = 0;
        if bot != ALL {
            inner.patterns.for_each_match(bot, |pattern| {
                patterns += follows(pattern);
            });
        }
        firehose + follows(ALL) + if bot == ALL { 0 } else { follows(bot) } + patterns
    }
    /// Whether one of `session`'s follows that receives `bot`'s events is
    /// still paging history: the publisher passes those follows by, and
    /// their replay delivers the events when it reaches them. A follow busy
    /// with a page counts as replaying, so this never waits on a store job.
    pub fn replaying(&self, bot: &str, session: u64) -> bool {
        if !self.has_listeners() {
            return false;
        }
        let inner = self.inner.lock().unwrap();
        let replaying = |name: &str| {
            inner.subs.get(name).is_some_and(|subs| {
                subs.iter().any(|(id, sub)| {
                    *id == session && sub.try_lock().map_or(true, |s| !s.live && !s.cancelled)
                })
            })
        };
        replaying(ALL)
            || (bot != ALL && (replaying(bot) || inner.patterns.any_match(bot, replaying)))
    }
    /// Snapshot matching followers and any stdio firehose under a single lock.
    /// In socket mode (`has_firehose == false`), firehose never allocates.
    fn targets(&self, bot: &str) -> (Vec<Sub>, Vec<(u64, Output)>) {
        let has_firehose = self.has_firehose.load(Ordering::Acquire);
        let inner = self.inner.lock().unwrap();
        let mut subs = Vec::new();
        let mut extend = |name: &str| {
            if let Some(list) = inner.subs.get(name) {
                subs.extend(list.iter().map(|(_, sub)| sub.clone()));
            }
        };
        extend(bot);
        if bot != ALL {
            extend(ALL);
            inner.patterns.for_each_match(bot, extend);
        }
        let firehose = if has_firehose && !inner.firehose.is_empty() {
            inner.firehose.clone()
        } else {
            Vec::new()
        };
        (subs, firehose)
    }
    /// Deliver to followers; `cursor` orders durable entries after replay.
    /// The event is encoded on its first delivery, and every follower
    /// after queues the same bytes: an event nobody follows is never
    /// encoded, and one many follow is encoded once.
    fn deliver_subs(
        &self,
        subs: Vec<Sub>,
        event: &mut Encoding,
        cursor: Option<i64>,
        track_dropped: bool,
    ) -> Vec<u64> {
        let mut dropped = Vec::new();
        let mut tagged: Vec<(Arc<str>, Result<Frame>)> = Vec::new();
        for sub in subs {
            let (session, output, pattern) = {
                let mut s = sub.lock().unwrap();
                if s.cancelled || !s.live || cursor.is_some_and(|c| c <= s.last_cursor) {
                    continue;
                }
                if let Some(c) = cursor {
                    s.last_cursor = c;
                }
                if !wanted(s.kinds.as_ref(), None, event.event) {
                    continue;
                }
                (s.session, s.output.clone(), s.pattern.clone())
            };
            let sent = match &pattern {
                None => event.frame().and_then(|frame| output.try_send_frame(frame)),
                // A pattern's followers get it naming the pattern: encoded
                // once a pattern, however many follow it.
                Some(pattern) => {
                    let at = match tagged.iter().position(|(was, _)| was == pattern) {
                        Some(at) => at,
                        None => {
                            let line = Frame::encode(&followed(event.event.clone(), Some(pattern)));
                            tagged.push((pattern.clone(), line));
                            tagged.len() - 1
                        }
                    };
                    (tagged[at].1.as_ref().map_err(Clone::clone))
                        .and_then(|frame| output.try_send_frame(frame))
                }
            };
            if sent.is_err() {
                self.counts.dropped.fetch_add(1, Ordering::Relaxed);
                self.close_session(session);
                output.close();
                if track_dropped {
                    dropped.push(session);
                }
            } else {
                self.counts.delivered(&output);
            }
        }
        dropped
    }
    /// Events delivered, by the program of the session each went to.
    pub fn delivered_to(&self, program: usize) -> u64 {
        (self.counts.delivered_to.get(program)).map_or(0, |n| n.load(Ordering::Relaxed))
    }
    /// What the hub carried, for `stats`.
    pub fn stats(&self) -> Value {
        let count = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        json!({
            "durable": count(&self.counts.durable),
            "live": count(&self.counts.live),
            "delivered": count(&self.counts.delivered),
            "dropped": count(&self.counts.dropped),
        })
    }
    pub async fn durable(&self, bot: &str, entry: Value) -> Result<()> {
        let cursor = entry["cursor"].as_i64();
        self.counts.durable.fetch_add(1, Ordering::Relaxed);
        let mut sent = Ok(());
        if self.has_listeners() {
            let mut event = Encoding::of(&entry);
            let (subs, firehose) = self.targets(bot);
            let dropped = self.deliver_subs(subs, &mut event, cursor, !firehose.is_empty());
            for (session, output) in firehose {
                if dropped.contains(&session) {
                    continue;
                }
                sent = match event.frame() {
                    Ok(frame) => output.send_frame(frame).await,
                    Err(error) => Err(error),
                };
                if sent.is_err() {
                    break;
                }
                self.counts.delivered(&output);
            }
        }
        if let Some(cursor) = cursor {
            self.published_to(cursor);
        }
        sent
    }
    /// The newest durable cursor published: every event up to it is in its
    /// live followers' queues, refused and their sessions closed, or was
    /// removed before publication. A follow still replaying gets it from
    /// its replay (see `replaying`).
    pub fn published(&self) -> i64 {
        *self.published.borrow()
    }
    pub fn published_to(&self, cursor: i64) {
        self.published.send_if_modified(|published| {
            let moved = cursor > *published;
            if moved {
                *published = cursor;
            }
            moved
        });
    }
    /// Wait until every event up to `cursor` is published.
    pub async fn published_through(&self, cursor: i64) {
        let mut published = self.published.subscribe();
        let _ = published.wait_for(|published| *published >= cursor).await;
    }
    pub async fn live(&self, bot: &str, event: Value) -> Result<()> {
        self.counts.live.fetch_add(1, Ordering::Relaxed);
        if !self.has_listeners() {
            return Ok(());
        }
        let mut event = Encoding::of(&event);
        let (subs, firehose) = self.targets(bot);
        let dropped = self.deliver_subs(subs, &mut event, None, !firehose.is_empty());
        for (session, output) in firehose {
            if dropped.contains(&session) {
                continue;
            }
            output.send_frame(event.frame()?).await?;
            self.counts.delivered(&output);
        }
        Ok(())
    }
    /// Like [`live`], building `event` only when at least one listener exists.
    pub async fn live_with(&self, bot: &str, event: impl FnOnce() -> Value) -> Result<()> {
        self.counts.live.fetch_add(1, Ordering::Relaxed);
        if !self.has_listeners() {
            return Ok(());
        }
        let event = event();
        let mut event = Encoding::of(&event);
        let (subs, firehose) = self.targets(bot);
        let dropped = self.deliver_subs(subs, &mut event, None, !firehose.is_empty());
        for (session, output) in firehose {
            if dropped.contains(&session) {
                continue;
            }
            output.send_frame(event.frame()?).await?;
            self.counts.delivered(&output);
        }
        Ok(())
    }
}

/// `limit` of `bot`'s durable events after `after`, or every bot's for `*`,
/// or the bots a pattern matches, matched by the store as it reads the
/// cursor's range so a sparse pattern decodes only its own events.
/// A follow that names `kinds`, up to as many as a page
/// takes, gets only those from the store, so a few rare kinds cost the
/// events they are, not every event written since. One bot's events, or
/// every bot's of more kinds, are paged whole and filtered as they are
/// sent: each page costs its limit, so its cursor passes what it skipped
/// and going live looks at no more than one event.
fn event_page(
    db: &Database,
    bot: &str,
    kinds: Option<&Arc<HashSet<String>>>,
    after: i64,
    limit: usize,
) -> Result<Value> {
    let few = kinds.filter(|kinds| (1..=EVENT_PAGE_KINDS).contains(&kinds.len()));
    let few: Option<Vec<&str>> = few.map(|kinds| kinds.iter().map(String::as_str).collect());
    match (bot == ALL, is_pattern(bot), few) {
        (true, _, Some(kinds)) => db.events_of_kinds(&kinds, after, limit),
        (true, _, None) => db.events_after(after, limit),
        (false, true, kinds) => db.events_matching(bot, kinds.as_deref(), after, limit),
        (false, false, _) => db.events(bot, after, limit),
    }
}

/// How a replay's switch to live went.
enum Switch {
    /// Something wanted was committed past the cursor: page on.
    Paging,
    /// The follower is gone.
    Closed,
    /// The marker is queued and live delivery has begun.
    Live,
}

/// Page durable history to a follower, then hand it to live delivery, as a
/// catch-up subscription does. Pages are read on the reader pool without
/// the subscription's lock, so they hold up neither commits nor the
/// publisher. Once a page comes back empty, the switch to live is a store
/// job: under the lock it checks that nothing was committed past the
/// follower's cursor, and goes live only then, so no committed event can
/// fall between the last page and the first live delivery. Otherwise it
/// pages on.
pub async fn replay(store: Store, hub: Hub, bot: String, sub: Sub) -> Result<()> {
    let reader = store.reader();
    loop {
        let (session, output, after, kinds, pattern) = {
            let s = sub.lock().unwrap();
            if s.cancelled {
                return Ok(());
            }
            let pattern = s.pattern.clone();
            (
                s.session,
                s.output.clone(),
                s.last_cursor,
                s.kinds.clone(),
                pattern,
            )
        };
        let (page_bot, page_kinds) = (bot.clone(), kinds.clone());
        // The seat goes with the read itself: a replay cancelled while its
        // page waits or runs on a reader keeps it until the read is done.
        let seat = hub
            .pages
            .clone()
            .acquire_owned()
            .await
            .expect("page seats are never closed");
        let mut page = reader
            .read("events_after", move |db| {
                let _seat = seat;
                event_page(db, &page_bot, page_kinds.as_ref(), after, 256)
            })
            .await?;
        let Value::Array(events) = page["events"].take() else {
            return fail("invalid_event_page");
        };
        // The page's cursor is taken first, empty or not: an empty page of
        // a pattern passed over what it read, so going live reads only
        // what was committed since.
        if let Some(next) = page["next_cursor"].as_i64() {
            let mut s = sub.lock().unwrap();
            if s.cancelled {
                return Ok(());
            }
            s.last_cursor = s.last_cursor.max(next);
        }
        if events.is_empty() {
            // The boundary marker, and a pruned notice ahead of it, go out
            // under the subscription's lock as it goes live, before any live
            // event can. Their room is set aside first, in one acquisition,
            // so neither waits there nor fails for want of it, and no replay
            // holds part of a session's budget while it waits for the rest.
            let widest = i64::MIN;
            let reserved = output
                .reserve(&[
                    json!({"event":"pruned","bot":bot,"before":widest,"durable":false}),
                    json!({"event":"follow_live","bot":bot,"cursor":widest}),
                ])
                .await;
            let Ok(mut room) = reserved else {
                hub.unsubscribe(&bot, session);
                return Ok(());
            };
            let page_pruned = page.get("pruned_before").and_then(Value::as_i64);
            let (switch_sub, switch_bot, switch_hub) = (sub.clone(), bot.clone(), hub.clone());
            let switch_output = output.clone();
            let switched = store
                .op("follow_live", move |db| {
                    let mut s = switch_sub.lock().unwrap();
                    // Only a wanted event behind it keeps the follow paging:
                    // for every bot's, one index probe a kind.
                    let behind = event_page(db, &switch_bot, s.kinds.as_ref(), s.last_cursor, 1)?;
                    if s.cancelled || behind["events"].as_array().is_some_and(|e| !e.is_empty()) {
                        return Ok(Switch::Paging);
                    }
                    // Retention removed events the follower asked for: say
                    // so once, ahead of what is live. A deletion since the
                    // empty page may have removed events past the cursor:
                    // the switch's own check is the one to report.
                    if let Some(before) = behind["pruned_before"].as_i64().or(page_pruned) {
                        let notice_event = json!({"event":"pruned","bot":switch_bot,"before":before,"durable":false});
                        if switch_output.send_in(&mut room, &notice_event).is_err() {
                            return Ok(Switch::Closed);
                        }
                    }
                    // A page of some kinds ends at the last one it found,
                    // which can sit far behind what was committed. Nothing
                    // wanted lies past it, so the follow has seen everything
                    // published: its boundary is the newer of the two, and a
                    // follow resumed from it replays nothing from before.
                    s.last_cursor = s.last_cursor.max(switch_hub.published());
                    let marker_event =
                        json!({"event":"follow_live","bot":switch_bot,"cursor":s.last_cursor});
                    if switch_output.send_in(&mut room, &marker_event).is_err() {
                        return Ok(Switch::Closed);
                    }
                    s.live = true;
                    Ok(Switch::Live)
                })
                .await?;
            match switched {
                Switch::Paging => continue,
                Switch::Closed => hub.unsubscribe(&bot, session),
                Switch::Live => {}
            }
            return Ok(());
        }
        if let Some(before) = page.get("pruned_before").and_then(Value::as_i64) {
            // Retention removed events the follower asked for: say so once,
            // ahead of what remains, rather than replaying a silent gap.
            let notice = json!({"event":"pruned","bot":bot,"before":before,"durable":false});
            if output.send(notice).await.is_err() {
                hub.unsubscribe(&bot, session);
                return Ok(());
            }
        }
        for event in
            (events.into_iter()).filter(|event| wanted(kinds.as_ref(), pattern.as_ref(), event))
        {
            if output
                .send(followed(event, pattern.as_ref()))
                .await
                .is_err()
            {
                hub.unsubscribe(&bot, session);
                return Ok(());
            }
            hub.counts.delivered(&output);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};

    #[tokio::test]
    async fn counting_deliveries_waits_for_no_replay() {
        let hub = Hub::default();
        let sub = hub.subscribe("B", 1, Output::writer(tokio::io::sink()), 0, None);
        // A replay holds its subscription's lock across a store page.
        let (locked, inside) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let replaying = std::thread::spawn(move || {
            let _page = sub.lock().unwrap();
            locked.send(()).unwrap();
            released.recv().ok();
        });
        inside.recv().unwrap();
        let (counted, count) = mpsc::channel();
        let counter = hub.clone();
        std::thread::spawn(move || {
            counted
                .send((counter.deliveries("B", 1), counter.deliveries("B", 2)))
                .unwrap()
        });
        let deliveries = count.recv_timeout(Duration::from_secs(1));
        release.send(()).unwrap();
        replaying.join().unwrap();
        assert_eq!(deliveries, Ok((1, 0)));
    }

    #[tokio::test]
    async fn a_follow_that_names_kinds_gets_only_those() {
        use tokio::io::AsyncBufReadExt;
        let hub = Hub::default();
        let (near, far) = tokio::io::duplex(4096);
        let kinds = ["turn_finished".to_owned()].into_iter().collect();
        let sub = hub.subscribe(ALL, 1, Output::writer(near), 0, Some(kinds));
        sub.lock().unwrap().live = true;
        let event = |cursor: i64, kind: &str| json!({"cursor": cursor, "bot": "B", "event": kind});
        hub.live("B", json!({"bot": "B", "event": "text_delta"}))
            .await
            .unwrap();
        hub.durable("B", event(1, "tool_started")).await.unwrap();
        hub.durable("B", event(2, "turn_finished")).await.unwrap();
        let mut lines = tokio::io::BufReader::new(far).lines();
        let line = lines.next_line().await.unwrap().unwrap();
        let got: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(got, event(2, "turn_finished"));
        // What it passed by still counts as seen: no replay sends it later.
        assert_eq!(sub.lock().unwrap().last_cursor, 2);
    }

    #[tokio::test]
    async fn a_follow_of_a_pattern_gets_only_the_bots_it_names() {
        use tokio::io::AsyncBufReadExt;
        let hub = Hub::default();
        let (near, far) = tokio::io::duplex(4096);
        let sub = hub.subscribe("shop.*", 1, Output::writer(near), 0, None);
        sub.lock().unwrap().live = true;
        assert_eq!(hub.deliveries("shop.a", 1), 1);
        assert_eq!(hub.deliveries("web.a", 1), 0);
        let event =
            |cursor: i64, bot: &str| json!({"cursor": cursor, "bot": bot, "event": "accepted"});
        hub.durable("web.a", event(1, "web.a")).await.unwrap();
        hub.durable("shop.a", event(2, "shop.a")).await.unwrap();
        let mut lines = tokio::io::BufReader::new(far).lines();
        let line = lines.next_line().await.unwrap().unwrap();
        let got: Value = serde_json::from_str(&line).unwrap();
        // It names the pattern that brought it, as a replayed one does.
        let mut brought = event(2, "shop.a");
        brought["following"] = json!("shop.*");
        assert_eq!(got, brought);
        assert_eq!(
            followed(event(2, "shop.a"), Some(&Arc::from("shop.*"))),
            brought
        );
        assert_eq!(followed(event(2, "shop.a"), None), event(2, "shop.a"));
        // A replayed page passes the other bots' by too.
        let pattern: Arc<str> = Arc::from("shop.*");
        assert!(!wanted(None, Some(&pattern), &event(3, "web.a")));
        assert!(wanted(None, Some(&pattern), &event(3, "shop.b")));
        // Its session closing leaves no pattern behind.
        hub.close_session(1);
        assert!(hub.inner.lock().unwrap().patterns.is_empty());
    }

    #[tokio::test]
    async fn every_follower_queues_the_one_encoding_at_its_own_cost() {
        use agent_runtime::output::PACKET_BYTES;
        let hub = Hub::default();
        let mut sessions = Vec::new();
        for session in 1..=3 {
            let (output, lines) = Output::in_process();
            // The third names kinds the event is not: it gets nothing.
            let kinds = (session == 3).then(|| ["turn_finished".to_owned()].into());
            let sub = hub.subscribe("B", session, output.clone(), 0, kinds);
            sub.lock().unwrap().live = true;
            sessions.push((output, lines));
        }
        let room = sessions[0].0.room();
        let event = json!({"bot": "B", "event": "text_delta", "data": {"text": "word"}});
        hub.live("B", event.clone()).await.unwrap();
        // Charged to each session's budget while it waits to be read.
        let cost = serde_json::to_vec(&event).unwrap().len() + 1 + PACKET_BYTES;
        assert_eq!(sessions[0].0.room(), room - cost);
        assert_eq!(sessions[1].0.room(), room - cost);
        assert_eq!(sessions[2].0.room(), room);
        assert_eq!(hub.stats()["delivered"], 2);
        // The same bytes, not a copy.
        let first = sessions[0].1.next().await.unwrap();
        let second = sessions[1].1.next().await.unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&first).unwrap(), event);
        assert_eq!(first.as_ptr(), second.as_ptr());
        assert_eq!(first.len(), cost - PACKET_BYTES);
    }

    #[tokio::test]
    async fn an_event_too_large_to_send_closes_each_follower_it_reaches() {
        let hub = Hub::default();
        let mut outputs = Vec::new();
        for session in 1..=2 {
            let (output, _lines) = Output::in_process();
            let sub = hub.subscribe("B", session, output.clone(), 0, None);
            sub.lock().unwrap().live = true;
            outputs.push(output);
        }
        let text = "x".repeat(agent_runtime::output::MAX_EVENT);
        hub.live(
            "B",
            json!({"bot": "B", "event": "text_delta", "data": {"text": text}}),
        )
        .await
        .unwrap();
        assert_eq!(hub.stats()["dropped"], 2);
        assert_eq!(hub.deliveries("B", 1) + hub.deliveries("B", 2), 0);
    }

    #[test]
    fn a_page_of_more_kinds_than_the_index_reads_costs_its_limit() {
        let path =
            std::env::temp_dir().join(format!("agent-hub-kinds-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&path);
        drop(Database::initialize(rusqlite::Connection::open(&path).unwrap()).unwrap());
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "PRAGMA foreign_keys=OFF;
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<3000)
                 INSERT INTO events(bot,turn,kind,data) SELECT 'B',1,'tool_started','{}' FROM n",
            )
            .unwrap();
        let db = Database::initialize(rusqlite::Connection::open(&path).unwrap()).unwrap();
        let few: Arc<HashSet<String>> = Arc::new(["turn_finished".to_owned()].into());
        let many: Arc<HashSet<String>> = Arc::new(
            (0..=EVENT_PAGE_KINDS)
                .map(|at| format!("kind_{at}"))
                .collect(),
        );
        // A few kinds, none written: the store says so from the index.
        let page = event_page(&db, ALL, Some(&few), 0, 1).unwrap();
        assert_eq!(page["events"], json!([]));
        // More: the next event, wanted or not, so the follow keeps paging
        // and going live reads one event, not the whole tail.
        let page = event_page(&db, ALL, Some(&many), 0, 1).unwrap();
        assert_eq!(page["events"].as_array().unwrap().len(), 1);
        assert_eq!(page["next_cursor"], page["events"][0]["cursor"]);
        drop(db);
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn serving_ends_only_the_leases_that_ran_out() {
        use tokio::io::AsyncBufReadExt;
        let hub = Hub::default();
        let (writer, reader) = tokio::io::duplex(1 << 16);
        let told = Output::writer(writer);
        let quiet = || Output::writer(tokio::io::sink());
        let (ran_out, serving) = hub.serve("ran-out", 1, told.clone(), 1).unwrap();
        serving.lock().unwrap().go_live(0);
        hub.start("ran-out", 1, ran_out);
        // Renewed: its deadline moved past the key it was indexed under.
        let (lease, renewed) = hub.serve("renewed", 1, quiet(), 1).unwrap();
        renewed.lock().unwrap().go_live(0);
        hub.start("renewed", 1, lease);
        renewed.lock().unwrap().deadline = Instant::now() + Duration::from_secs(3600);
        // Still being listed, so its lease has not started.
        let (_listing, _) = hub.serve("listing", 1, quiet(), 1).unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;

        hub.serve("other", 2, quiet(), 60_000).unwrap();
        let mut line = String::new();
        let mut reader = tokio::io::BufReader::new(reader);
        tokio::time::timeout(Duration::from_secs(1), reader.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let lost: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            (lost["event"].as_str(), lost["lease"].as_u64()),
            (Some("approvals_lost"), Some(ran_out))
        );
        {
            let inner = hub.inner.lock().unwrap();
            let mut tags: Vec<&str> = inner.approvers.keys().map(String::as_str).collect();
            tags.sort();
            assert_eq!(tags, ["listing", "other", "renewed"]);
            // One key a lease, no later than its deadline.
            assert_eq!(inner.expiries.len(), inner.approvers.len());
            for (key, tag) in &inner.expiries {
                let held = inner.approvers[tag].lock().unwrap();
                assert_eq!(*key, (held.indexed, held.lease));
                assert!(held.indexed <= held.deadline);
            }
        }
        // Another session cannot take a tag still being listed.
        assert!(hub.serve("listing", 3, quiet(), 1).is_err());
        assert!(hub.serve("listing", 1, quiet(), 1).is_err());
        hub.close_session(1);
        let inner = hub.inner.lock().unwrap();
        assert_eq!(inner.approvers.keys().collect::<Vec<_>>(), ["other"]);
        assert_eq!(inner.expiries.len(), 1);
    }

    fn part(cursor: i64, bytes: usize) -> Served {
        Served::new(
            "Bob",
            cursor,
            cursor,
            vec![
                json!({"call_id":"c1","gates":["auto"],"arguments":{"command":"x".repeat(bytes)}}),
            ],
            None,
        )
    }

    #[tokio::test]
    async fn a_burst_larger_than_the_output_waits_for_a_reading_holder() {
        use tokio::io::AsyncBufReadExt;
        let hub = Hub::default();
        let (writer, reader) = tokio::io::duplex(1 << 16);
        let output = Output::writer(writer);
        let (lease, serving) = hub.serve("auto", 1, output.clone(), 60_000).unwrap();
        serving.lock().unwrap().go_live(0);
        hub.start("auto", 1, lease);
        // 24 parts of 200 KiB, more than twice the session's 2 MiB queue,
        // published at once as one group commit would.
        for cursor in 1..=24 {
            hub.approval(&part(cursor, 200 * 1024));
        }
        let mut lines = tokio::io::BufReader::new(reader).lines();
        for cursor in 1..=24 {
            let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let pushed: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(pushed["cursor"], cursor);
        }
        assert!(!*output.subscribe_closed().borrow());
        assert_eq!(hub.served(), ["auto"]);
        assert_eq!(hub.serving(["manual", "auto"]), ["auto"]);
    }

    /// Serve `auto` on a session whose reader is not reading yet, and push
    /// more parts than its output holds, so some wait in the feed.
    async fn backed_up(hub: &Hub) -> (Output, tokio::io::DuplexStream, u64) {
        let (writer, reader) = tokio::io::duplex(1 << 16);
        let output = Output::writer(writer);
        let (lease, serving) = hub.serve("auto", 1, output.clone(), 60_000).unwrap();
        serving.lock().unwrap().go_live(0);
        hub.start("auto", 1, lease);
        for cursor in 1..=24 {
            hub.approval(&part(cursor, 200 * 1024));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        (output, reader, lease)
    }

    async fn read(reader: tokio::io::DuplexStream, until: i64) -> Vec<(u64, i64)> {
        use tokio::io::AsyncBufReadExt;
        let mut lines = tokio::io::BufReader::new(reader).lines();
        let mut pushed = Vec::new();
        loop {
            let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let message: Value = serde_json::from_str(&line).unwrap();
            let cursor = message["cursor"].as_i64().unwrap();
            pushed.push((message["lease"].as_u64().unwrap(), cursor));
            if cursor == until {
                return pushed;
            }
        }
    }

    #[tokio::test]
    async fn duplicate_registration_preserves_the_lease_and_publications() {
        let hub = Hub::default();
        let (output, reader, lease) = backed_up(&hub).await;
        assert!(hub.serve("auto", 1, output, 60_000).is_err());
        hub.approval(&part(25, 16));
        assert_eq!(
            read(reader, 25).await,
            (1..=25).map(|cursor| (lease, cursor)).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn an_ended_lease_stops_a_push_still_waiting_for_room() {
        let hub = Hub::default();
        let (writer, reader) = tokio::io::duplex(1 << 16);
        let output = Output::writer(writer);
        let (lease, serving) = hub.serve("auto", 1, output.clone(), 60_000).unwrap();
        serving.lock().unwrap().go_live(0);
        hub.start("auto", 1, lease);
        // Two parts of 900 KiB fill the session's 2 MiB output; the third
        // waits for room.
        for cursor in 1..=3 {
            hub.approval(&part(cursor, 900 * 1024));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        hub.close_session(1);
        let (new, serving) = hub.serve("auto", 2, output, 60_000).unwrap();
        serving.lock().unwrap().go_live(3);
        hub.start("auto", 2, new);
        hub.approval(&part(4, 16));
        let cursors: Vec<i64> = read(reader, 4).await.into_iter().map(|(_, c)| c).collect();
        assert_eq!(
            cursors,
            [1, 2, 4],
            "the waiting part was on the new listing"
        );
        assert_eq!(
            hub.inner.lock().unwrap().approvers["auto"]
                .lock()
                .unwrap()
                .lease,
            new
        );
    }

    #[tokio::test]
    async fn ending_wins_when_output_room_is_ready_at_the_same_time() {
        use std::{
            future::Future,
            task::{Context, Waker},
        };
        use tokio::io::AsyncBufReadExt;
        let (writer, reader) = tokio::io::duplex(1 << 16);
        let output = Output::writer(writer);
        let large = json!({"padding": "x".repeat(900 * 1024)});
        output.try_send(large.clone()).unwrap();
        output.try_send(large.clone()).unwrap();
        let (flow, mut state) = watch::channel(Flow::Open);
        let mut waiting = std::pin::pin!(Feed::deliver(&output, &mut state, &large, false));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        // Free the output without polling the waiting send, then end its
        // lease. Both branches are ready on its very next poll.
        let mut lines = tokio::io::BufReader::new(reader).lines();
        for _ in 0..2 {
            lines.next_line().await.unwrap().unwrap();
        }
        output.drain().await.unwrap();
        flow.send_replace(Flow::Ended);
        assert!(matches!(
            waiting.as_mut().poll(&mut cx),
            std::task::Poll::Ready(Ok(()))
        ));
        output.send(json!({"sentinel": true})).await.unwrap();
        let next: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(next, json!({"sentinel": true}));
    }

    #[tokio::test]
    async fn a_failed_listing_releases_its_registration() {
        let hub = Hub::default();
        let output = Output::writer(tokio::io::sink());
        let (old, _) = hub.serve("auto", 1, output.clone(), 100).unwrap();
        hub.unserve("auto", old);
        let (new, _) = hub.serve("auto", 2, output, 100).unwrap();
        assert_ne!(old, new);
        hub.unserve("auto", old);
        hub.start("auto", 2, new);
        assert_eq!(hub.renew("auto", 2, new).unwrap(), 100);
    }

    #[tokio::test]
    async fn an_answer_holds_its_lease_until_its_reply() {
        let hub = Hub::default();
        let (writer, reader) = tokio::io::duplex(1 << 16);
        let output = Output::writer(writer);
        let (lease, serving) = hub.serve("auto", 1, output.clone(), 100).unwrap();
        serving.lock().unwrap().go_live(0);
        hub.start("auto", 1, lease);
        hub.hold("auto", 1, lease).unwrap();
        // Storage and reply backpressure can outlast the lease period.
        tokio::time::sleep(Duration::from_millis(150)).await;
        hub.inner.lock().unwrap().expire_due(Instant::now());
        assert_eq!(hub.served(), ["auto"]);
        assert!(hub.serve("auto", 2, output, 100).is_err());
        hub.approval(&part(1, 16));
        assert_eq!(read(reader, 1).await, [(lease, 1)]);
        // Storage is done, but a reply waiting for output room still owns
        // the lease. Another session cannot release that hold.
        hub.start("auto", 2, lease);
        assert!(serving.lock().unwrap().answering);
        hub.start("auto", 1, lease);
        assert!(!serving.lock().unwrap().answering);
        let deadline = serving.lock().unwrap().deadline;
        assert!(deadline > Instant::now());
        // A rejected request that never held the lease does not renew it.
        hub.start("auto", 1, lease);
        assert_eq!(serving.lock().unwrap().deadline, deadline);
        assert_eq!(hub.renew("auto", 1, lease).unwrap(), 100);
    }

    #[tokio::test]
    async fn a_lease_and_its_pushes_wait_for_the_serve_reply() {
        let hub = Hub::default();
        let (writer, reader) = tokio::io::duplex(1 << 16);
        let output = Output::writer(writer);
        let (lease, serving) = hub.serve("auto", 1, output.clone(), 100).unwrap();
        serving.lock().unwrap().go_live(0);
        // The rest of a storage group outlasts the lease period, and a
        // round lands, before the reply goes out.
        tokio::time::sleep(Duration::from_millis(150)).await;
        hub.approval(&part(1, 16));
        hub.serve("other", 2, Output::writer(tokio::io::sink()), 100)
            .unwrap();
        assert!(hub.served().iter().all(|tag| tag != "auto"), "not started");
        assert!(hub.serving(["auto"]).is_empty(), "not started");
        assert!(
            hub.inner.lock().unwrap().approvers.contains_key("auto"),
            "not ended"
        );
        output
            .try_respond(json!(1), Ok(json!({"lease":lease})))
            .unwrap();
        hub.start("auto", 1, lease);
        use tokio::io::AsyncBufReadExt;
        let mut lines = tokio::io::BufReader::new(reader).lines();
        let mut sent = Vec::new();
        while sent.len() < 2 {
            let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            sent.push(serde_json::from_str::<Value>(&line).unwrap());
        }
        assert_eq!(sent[0]["id"], 1, "the reply goes first");
        assert_eq!(sent[1]["cursor"], 1);
        assert_eq!(hub.renew("auto", 1, lease).unwrap(), 100);
    }

    #[tokio::test]
    async fn a_holder_that_stopped_reading_is_closed() {
        let hub = Hub::default();
        let (writer, _unread) = tokio::io::duplex(1024);
        let output = Output::writer(writer);
        let (lease, serving) = hub.serve("auto", 1, output.clone(), 60_000).unwrap();
        serving.lock().unwrap().go_live(0);
        hub.start("auto", 1, lease);
        // Past the session's queue, then past the parts that wait for it.
        for cursor in 1..=400 {
            hub.approval(&part(cursor, 16 * 1024));
            tokio::task::yield_now().await;
        }
        assert!(*output.subscribe_closed().borrow());
        assert!(hub.served().is_empty());
    }

    #[tokio::test]
    async fn a_session_closing_costs_the_same_however_many_bots_others_follow() {
        // One session follows every bot by name, as a program watching its
        // fleet might, and as many short sessions each follow one.
        let close_all = |bots: u64| {
            let hub = Hub::default();
            let output = || Output::writer(tokio::io::sink());
            for bot in 0..bots {
                hub.subscribe(&format!("b{bot}"), 1, output(), 0, None);
                hub.subscribe(&format!("b{bot}"), 2 + bot, output(), 0, None);
            }
            let started = std::time::Instant::now();
            for bot in 0..bots {
                hub.close_session(2 + bot);
            }
            let elapsed = started.elapsed();
            // The one left still follows every bot, and only it.
            let inner = hub.inner.lock().unwrap();
            assert_eq!(inner.subs.len(), bots as usize);
            assert!(inner.subs.values().all(|subs| subs.len() == 1));
            assert_eq!(inner.follows.len(), 1);
            elapsed
        };
        let n = 8_000;
        let grew = crate::doubling::outgrows(|twice| close_all(if twice { 2 * n } else { n }));
        assert_eq!(grew, None, "{n} bots, then twice as many");
    }

    #[tokio::test]
    async fn an_ended_follow_leaves_nothing_for_its_session_to_close() {
        let hub = Hub::default();
        let output = || Output::writer(tokio::io::sink());
        let sub = hub.subscribe("Ann", 1, output(), 0, None);
        hub.subscribe("Bob", 1, output(), 0, None);
        hub.subscribe("Bob", 2, output(), 0, None);
        hub.unsubscribe("Ann", 1);
        assert!(sub.lock().unwrap().cancelled);
        assert_eq!(hub.deliveries("Bob", 1), 1);
        hub.close_session(1);
        let inner = hub.inner.lock().unwrap();
        assert!(!inner.subs.contains_key("Ann"));
        assert_eq!(inner.subs["Bob"].len(), 1);
        assert_eq!(inner.subs["Bob"][0].0, 2);
        assert_eq!(inner.follows.keys().collect::<Vec<_>>(), [&2]);
    }

    #[tokio::test]
    async fn zero_listener_fast_path_skips_construction_and_tracks_live_count() {
        let hub = Hub::default();
        assert!(!hub.has_listeners());
        assert!(!hub.has_firehose.load(Ordering::Acquire));

        let mut built = false;
        hub.live_with("B", || {
            built = true;
            json!({"bot": "B", "event": "text_delta"})
        })
        .await
        .unwrap();
        assert!(!built, "closure must not run with zero listeners");
        assert_eq!(hub.stats()["live"], 1);
        assert_eq!(hub.stats()["delivered"], 0);

        // Durable events still advance published cursor with zero listeners.
        hub.durable("B", json!({"cursor": 7, "bot": "B", "event": "accepted"}))
            .await
            .unwrap();
        assert_eq!(hub.published(), 7);
        assert_eq!(hub.stats()["durable"], 1);

        // Subscribing activates listener fast-path; unsubscribing clears it.
        let (output, mut lines) = Output::in_process();
        let sub = hub.subscribe("B", 1, output, 0, None);
        sub.lock().unwrap().live = true;
        assert!(hub.has_listeners());
        assert!(!hub.has_firehose.load(Ordering::Acquire));
        hub.live_with("B", || {
            built = true;
            json!({"bot": "B", "event": "text_delta", "text": "hi"})
        })
        .await
        .unwrap();
        assert!(built);
        let received: Value = serde_json::from_slice(&lines.next().await.unwrap()).unwrap();
        assert_eq!(received["text"], "hi");
        hub.unsubscribe("B", 1);
        assert!(!hub.has_listeners());

        // Firehose toggles both flags and clears on close_session.
        let (fh_out, mut fh_lines) = Output::in_process();
        hub.add_firehose(2, fh_out);
        assert!(hub.has_listeners());
        assert!(hub.has_firehose.load(Ordering::Acquire));
        hub.live(
            "B",
            json!({"bot": "B", "event": "text_delta", "text": "fh"}),
        )
        .await
        .unwrap();
        let received: Value = serde_json::from_slice(&fh_lines.next().await.unwrap()).unwrap();
        assert_eq!(received["text"], "fh");
        hub.close_session(2);
        assert!(!hub.has_listeners());
        assert!(!hub.has_firehose.load(Ordering::Acquire));
    }

    #[test]
    fn pattern_index_matches_exact_prefix_glob_and_fallback_equivalently() {
        let mut patterns = vec![
            "shop.*",
            "shop.sub.*",
            "shop.**",
            "shop.w?",
            "shop.*.lead",
            "a.*",
            "ab.*",
            "abc.*",
            "a?",
            "proj-[0-9].*",
            "café.*",
            "café.w?",
            "*.lead",
            "?x",
            "[a-z].*",
        ];
        let bots = [
            "",
            "shop.",
            "shop.a",
            "shop.w1",
            "shop.w12",
            "shop.sub.x",
            "shop.sub.lead",
            "shop.x.lead",
            "a.",
            "a.1",
            "ab.1",
            "abc.1",
            "ax",
            "bx",
            "proj-3.task",
            "proj-a.task",
            "café.a",
            "café.w1",
            "café.w12",
            "web.lead",
            "z.bot",
            "Z.bot",
        ];
        let mut index = PatternIndex::default();
        for &pat in &patterns {
            index.insert(pat);
        }
        // Idempotent re-insert.
        index.insert("shop.*");
        index.insert("*.lead");

        let check = |index: &PatternIndex, active: &[&str]| {
            for &bot in &bots {
                let mut got: Vec<String> = Vec::new();
                index.for_each_match(bot, |pat| got.push(pat.to_owned()));
                got.sort();
                let mut expected: Vec<String> = active
                    .iter()
                    .copied()
                    .filter(|pat| glob(pat, bot))
                    .map(str::to_owned)
                    .collect();
                expected.sort();
                assert_eq!(got, expected, "mismatch for bot {bot:?}");
            }
        };
        check(&index, &patterns);

        // Remove in mixed order to exercise splits, merges, and fallback removal.
        for remove_pat in [
            "ab.*",
            "shop.w?",
            "*.lead",
            "a.*",
            "café.*",
            "shop.*",
            "shop.sub.*",
            "shop.**",
            "shop.*.lead",
            "abc.*",
            "a?",
            "proj-[0-9].*",
            "café.w?",
            "?x",
            "[a-z].*",
        ] {
            index.remove(remove_pat);
            patterns.retain(|&p| p != remove_pat);
            check(&index, &patterns);
        }
        assert!(index.is_empty());
    }

    #[tokio::test]
    async fn fan_out_delivers_with_many_namespace_patterns() {
        let hub = Hub::default();
        let mut target_lines = None;
        for i in 0..500u64 {
            let (out, lines) = Output::in_process();
            let sub = hub.subscribe(&format!("ns-{i}.*"), i + 1, out, 0, None);
            sub.lock().unwrap().live = true;
            if i == 321 {
                target_lines = Some(lines);
            }
        }
        hub.live(
            "ns-321.worker",
            json!({"bot": "ns-321.worker", "event": "text_delta", "text": "ok"}),
        )
        .await
        .unwrap();
        assert_eq!(hub.stats()["delivered"], 1);
        let msg: Value =
            serde_json::from_slice(&target_lines.unwrap().next().await.unwrap()).unwrap();
        assert_eq!(msg["following"], "ns-321.*");
        assert_eq!(msg["text"], "ok");
    }
}
