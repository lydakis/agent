//! Client sessions: one stdio owner, or any number of Unix-socket connections,
//! each feeding bounded JSONL requests into the service loop.
use super::{Command, Request, hub::Hub};
use agent_runtime::{Error, Result, fail, output::Output};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, Read};
use std::sync::{Arc, Mutex};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    sync::{Notify, OwnedSemaphorePermit, Semaphore},
};

// Keep requests inline in the input queue instead of allocating a box for
// every request. Open/Closed messages are infrequent control traffic.
#[allow(clippy::large_enum_variant)]
pub enum Inbound {
    /// A connection, the sandboxed bot whose own socket it came in on, the
    /// process at its other end, where the system says, and the call of
    /// the command the daemon handed it to, when it is bound to one.
    Open(
        u64,
        Output,
        Option<i64>,
        Option<u32>,
        Option<Arc<agent_runtime::sandbox::Launch>>,
    ),
    /// A request, with the input credit its line took, which goes back
    /// once the service has taken the request up, and when its line was
    /// read, so `stats` shows how long requests wait for the service.
    Request(u64, Result<Request>, Credit, std::time::Instant),
    Closed(u64),
}
impl Inbound {
    fn session(&self) -> u64 {
        match self {
            Inbound::Open(id, ..) | Inbound::Request(id, ..) | Inbound::Closed(id) => *id,
        }
    }
}

/// The service loop's input: each session's messages in its own queue, and
/// the sessions with any taken in turn, one message each, as Redis and NATS
/// serve their clients. A client that pipelines thousands of requests then
/// holds every other session up by one of them, not by all those read
/// before theirs. `capacity` bounds what all sessions have read ahead
/// together, and each reads at most an eighth of it ahead, so a few
/// pipelining sessions never fill it for the rest; a reader waits for room
/// in the order it asked.
#[cfg(test)]
pub fn channel(capacity: usize) -> (Sender, Receiver) {
    channel_with(capacity, 0)
}

/// `channel`, with `input_bytes` of request lines read ahead at most, or no
/// bound for 0; see `Credits`.
pub fn channel_with(capacity: usize, input_bytes: usize) -> (Sender, Receiver) {
    let shared = Arc::new(Shared {
        credits: Credits::new(input_bytes),
        queues: Mutex::new(Queues::default()),
        room: Semaphore::new(capacity),
        share: capacity.div_ceil(8),
        arrived: Notify::new(),
        taken: Notify::new(),
    });
    shared.lock().senders = 1;
    (Sender(shared.clone()), Receiver(shared))
}

struct Shared {
    credits: Credits,
    queues: Mutex<Queues>,
    room: Semaphore,
    /// The most one session reads ahead.
    share: usize,
    arrived: Notify,
    /// A message was taken or a session unparked: a reader held back may
    /// read on.
    taken: Notify,
}
impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, Queues> {
        self.queues.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[derive(Default)]
struct Queues {
    sessions: HashMap<u64, VecDeque<Inbound>>,
    /// The sessions with a message queued, each once, next first; a parked
    /// one leaves until it is unparked.
    turns: VecDeque<u64>,
    /// Sessions whose messages wait for one already taken to be answered.
    parked: HashSet<u64>,
    /// How many of a session's oldest queued messages the room no longer
    /// counts: those it read ahead before it was parked.
    uncharged: HashMap<u64, usize>,
    senders: usize,
}

/// How much of a request line is read on its first credit.
const SMALL: usize = 4 * 1024;

/// The bytes of request lines every session together has read and the
/// service has not yet taken up, bounded as an HTTP/2 flow-control window
/// bounds what a peer sends ahead: a reader takes credit before it reads,
/// and the request gives it back when the service has taken it up. A line
/// is read first on credit for 4 KiB; one that goes on gives that back and
/// waits for credit for the longest a line may be, at once, so readers
/// never each hold part of what they need while all wait for the rest, and
/// gives back what it did not use once it ends. An eighth of the budget is
/// kept for lines that end within their first 4 KiB, so interrupts,
/// renewals and status reads get in while long submits wait. A connection
/// waiting for its next line holds none.
struct Credits(Option<Pools>);
struct Pools {
    main: Arc<Semaphore>,
    reserve: Arc<Semaphore>,
}

/// The credit one line holds.
#[derive(Default)]
pub struct Credit(Option<OwnedSemaphorePermit>);
impl std::fmt::Debug for Credit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let bytes = self.0.as_ref().map_or(0, OwnedSemaphorePermit::num_permits);
        write!(f, "Credit({bytes} bytes)")
    }
}
impl Credit {
    /// Keep credit for `bytes`, the line as read, and give back the rest.
    fn trim(&mut self, bytes: usize) {
        if let Some(permit) = &mut self.0
            && permit.num_permits() > bytes.max(1)
        {
            self.0 = permit.split(bytes.max(1));
        }
    }
    /// Split off credit for one line from a multi-line frame.
    fn split_for(&mut self, bytes: usize) -> Credit {
        let Some(permit) = &mut self.0 else {
            return Credit::default();
        };
        let take = bytes.max(1).min(permit.num_permits());
        if take == permit.num_permits() {
            Credit(self.0.take())
        } else {
            Credit(permit.split(take))
        }
    }
}

/// The default budget: a sixteenth of physical memory, at least 64 MiB.
pub fn default_input_bytes() -> usize {
    // SAFETY: sysconf reads system constants.
    let (pages, size) = unsafe {
        (
            libc::sysconf(libc::_SC_PHYS_PAGES),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    let memory = usize::try_from(pages)
        .unwrap_or(0)
        .saturating_mul(usize::try_from(size).unwrap_or(0));
    (memory / 16).max(64 << 20)
}

impl Credits {
    /// `budget` bytes, or none for 0. The reserve comes out of it, and the
    /// rest always holds one line of the most a line may be.
    fn new(budget: usize) -> Credits {
        if budget == 0 {
            return Credits(None);
        }
        let reserve = (budget / 8).max(SMALL);
        let main = budget.saturating_sub(reserve).max(LINE_LIMIT + 1);
        Credits(Some(Pools {
            main: Arc::new(Semaphore::new(main)),
            reserve: Arc::new(Semaphore::new(reserve)),
        }))
    }

    /// Credit for the rest of a line that `credit` holds `read` bytes of:
    /// how many more bytes may be read. Its first 4 KiB come from the
    /// budget or, when that is spent, the reserve; a line that goes on
    /// gives them back and waits on the budget alone for the longest line.
    async fn next(&self, credit: &mut Credit, read: usize) -> usize {
        let Some(pools) = &self.0 else {
            return LINE_LIMIT + 1 - read;
        };
        if read == 0 {
            let (main, reserve) = (pools.main.clone(), pools.reserve.clone());
            credit.0 = tokio::select! {
                biased;
                Ok(permit) = main.acquire_many_owned(SMALL as u32) => Some(permit),
                Ok(permit) = reserve.acquire_many_owned(SMALL as u32) => Some(permit),
            };
            return SMALL;
        }
        credit.0 = None;
        credit.0 = pools
            .main
            .clone()
            .acquire_many_owned((LINE_LIMIT + 1) as u32)
            .await
            .ok();
        LINE_LIMIT + 1 - read
    }

    /// Credit for a framed payload of `bytes` (at most `LINE_LIMIT`). Drops
    /// any smaller credit before waiting on `main` so readers never deadlock
    /// holding partial credit.
    async fn acquire(&self, credit: &mut Credit, bytes: usize) {
        let Some(pools) = &self.0 else {
            return;
        };
        let need = bytes.clamp(1, LINE_LIMIT + 1);
        if let Some(permit) = &credit.0
            && permit.num_permits() >= need
        {
            return;
        }
        credit.0 = None;
        if need <= SMALL {
            let (main, reserve) = (pools.main.clone(), pools.reserve.clone());
            credit.0 = tokio::select! {
                biased;
                Ok(permit) = main.acquire_many_owned(SMALL as u32) => Some(permit),
                Ok(permit) = reserve.acquire_many_owned(SMALL as u32) => Some(permit),
            };
        } else {
            credit.0 = pools
                .main
                .clone()
                .acquire_many_owned(need as u32)
                .await
                .ok();
        }
    }
}

/// The service loop is gone: nothing more is taken.
#[derive(Debug)]
pub struct Gone;

pub struct Sender(Arc<Shared>);
impl Sender {
    /// Queue `message` once there is room. A session with its share queued
    /// waits for one to be taken. A parked session's messages wait on its
    /// own answer, not on the loop, so they take no room: sessions waiting
    /// on reads never hold the room the others need, each holds at most its
    /// share, and its reader still reaches the lease renewals behind them.
    pub async fn send(&self, mut message: Inbound) -> std::result::Result<(), Gone> {
        if let Inbound::Request(_, Ok(request), _, _) = &mut message {
            let given = request.unresolved();
            if given.0.is_some() || given.1.is_some() {
                match tokio::task::spawn_blocking(move || super::resolve(given)).await {
                    Ok(found) => request.resolved(found),
                    Err(_) => request.workspace_error = Some(Error::new("workspace_lookup_failed")),
                }
            }
        }
        self.enqueue(message).await
    }

    async fn enqueue(&self, message: Inbound) -> std::result::Result<(), Gone> {
        let session = message.session();
        let parked = loop {
            let taken = self.0.taken.notified();
            tokio::pin!(taken);
            taken.as_mut().enable();
            {
                let queues = self.0.lock();
                let queued = queues.sessions.get(&session).map_or(0, VecDeque::len);
                if queued < self.0.share || self.0.room.is_closed() {
                    break queues.parked.contains(&session);
                }
            }
            taken.await;
        };
        if self.0.room.is_closed() {
            return Err(Gone);
        }
        let permit = match parked {
            true => None,
            false => Some(self.0.room.acquire().await.map_err(|_| Gone)?),
        };
        let mut guard = self.0.lock();
        let queues = &mut *guard;
        let parked = queues.parked.contains(&session);
        let queue = queues.sessions.entry(session).or_default();
        if queue.is_empty() && !parked {
            queues.turns.push_back(session);
        }
        queue.push_back(message);
        // A session's messages come from its one reader, in order, so an
        // uncharged one never lands behind a charged one.
        let charged = !parked && permit.is_some();
        if !charged {
            *queues.uncharged.entry(session).or_default() += 1;
        }
        drop(guard);
        if charged {
            permit.expect("charged with a permit").forget();
        }
        self.0.arrived.notify_one();
        Ok(())
    }
    /// Read one request line from `reader` under input credit: `None` at
    /// the connection's end, otherwise the line, whole when it ends in a
    /// newline within `LINE_LIMIT`, and the credit it holds.
    async fn read_line<R: tokio::io::AsyncBufRead + Unpin>(
        &self,
        reader: &mut R,
    ) -> Option<(std::io::Result<Vec<u8>>, Credit)> {
        // No credit is held for a line that has not begun.
        match reader.fill_buf().await {
            Ok([]) => return None,
            Ok(_) => {}
            Err(error) => return Some((Err(error), Credit::default())),
        }
        let (mut line, mut credit) = (Vec::new(), Credit::default());
        loop {
            let piece = self.0.credits.next(&mut credit, line.len()).await;
            let room = piece.min(LINE_LIMIT + 1 - line.len());
            match (&mut *reader)
                .take(room as u64)
                .read_until(b'\n', &mut line)
                .await
            {
                Err(error) => return Some((Err(error), credit)),
                Ok(n) if n == 0 || line.ends_with(b"\n") || line.len() > LINE_LIMIT => {
                    credit.trim(line.len());
                    return Some((Ok(line), credit));
                }
                Ok(_) => {}
            }
        }
    }
    /// Read one framed wire message `[flags: u8][len: u32 BE][payload]` under
    /// input credit: `None` at clean EOF, otherwise the decoded UTF-8 JSONL
    /// bytes bounded by `LINE_LIMIT` on both wire length and decompressed size.
    async fn read_frame<R: tokio::io::AsyncBufRead + Unpin>(
        &self,
        reader: &mut R,
    ) -> Option<(std::io::Result<Vec<u8>>, Credit)> {
        // No credit is held for a frame that has not begun.
        match reader.fill_buf().await {
            Ok([]) => return None,
            Ok(_) => {}
            Err(error) => return Some((Err(error), Credit::default())),
        }
        let mut header = [0u8; agent_client::wire::HEADER_LEN];
        if let Err(error) = reader.read_exact(&mut header).await {
            return Some((Err(error), Credit::default()));
        }
        let (flags, wire_len) = match agent_client::wire::parse_header(header, LINE_LIMIT) {
            Ok(parsed) => parsed,
            Err(error) => return Some((Err(error), Credit::default())),
        };
        if wire_len == 0 {
            return Some((Ok(Vec::new()), Credit::default()));
        }
        let mut credit = Credit::default();
        self.0.credits.acquire(&mut credit, wire_len).await;
        let mut payload = vec![0u8; wire_len];
        if let Err(error) = reader.read_exact(&mut payload).await {
            return Some((Err(error), credit));
        }
        let decoded = if flags == agent_client::wire::FLAG_ZSTD {
            let upper = zstd::bulk::Decompressor::upper_bound(&payload);
            if let Some(needed) = upper
                && needed > LINE_LIMIT
            {
                return Some((
                    Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "frame_size_limit",
                    )),
                    credit,
                ));
            }
            if payload.len() >= agent_client::wire::OFFLOAD_MIN
                || upper.is_some_and(|needed| needed >= agent_client::wire::OFFLOAD_MIN)
            {
                match tokio::task::spawn_blocking(move || {
                    agent_client::wire::decode_owned(flags, payload, LINE_LIMIT)
                })
                .await
                {
                    Ok(result) => result,
                    Err(_) => Err(std::io::Error::other("wire_decode_failed")),
                }
            } else {
                agent_client::wire::decode_owned(flags, payload, LINE_LIMIT)
            }
        } else {
            agent_client::wire::decode_owned(flags, payload, LINE_LIMIT)
        };
        match decoded {
            Ok(bytes) => {
                if bytes.len() > wire_len {
                    self.0.credits.acquire(&mut credit, bytes.len()).await;
                }
                credit.trim(bytes.len());
                Some((Ok(bytes), credit))
            }
            Err(error) => Some((Err(error), credit)),
        }
    }
    /// `read_line` from a thread outside the runtime, which `runtime`
    /// serves.
    fn blocking_read_line(
        &self,
        runtime: &tokio::runtime::Handle,
        reader: &mut impl BufRead,
    ) -> Option<(std::io::Result<Vec<u8>>, Credit)> {
        match reader.fill_buf() {
            Ok([]) => return None,
            Ok(_) => {}
            Err(error) => return Some((Err(error), Credit::default())),
        }
        let (mut line, mut credit) = (Vec::new(), Credit::default());
        loop {
            let piece = runtime.block_on(self.0.credits.next(&mut credit, line.len()));
            let room = piece.min(LINE_LIMIT + 1 - line.len());
            match (&mut *reader)
                .take(room as u64)
                .read_until(b'\n', &mut line)
            {
                Err(error) => return Some((Err(error), credit)),
                Ok(n) if n == 0 || line.ends_with(b"\n") || line.len() > LINE_LIMIT => {
                    credit.trim(line.len());
                    return Some((Ok(line), credit));
                }
                Ok(_) => {}
            }
        }
    }
    /// `send` from a thread outside the runtime, which `runtime` serves.
    pub fn blocking_send(
        &self,
        runtime: &tokio::runtime::Handle,
        mut message: Inbound,
    ) -> std::result::Result<(), Gone> {
        if let Inbound::Request(_, Ok(request), _, _) = &mut message {
            request.resolve_workspace();
        }
        runtime.block_on(self.enqueue(message))
    }
}
impl Clone for Sender {
    fn clone(&self) -> Self {
        self.0.lock().senders += 1;
        Sender(self.0.clone())
    }
}
impl Drop for Sender {
    fn drop(&mut self) {
        self.0.lock().senders -= 1;
        self.0.arrived.notify_one();
    }
}

pub struct Receiver(Arc<Shared>);
impl Receiver {
    /// The next session's oldest message, or `None` once every sender is
    /// gone and nothing is queued. Cancel-safe: a message is taken only
    /// when it is returned.
    pub async fn recv(&mut self) -> Option<Inbound> {
        loop {
            {
                let mut guard = self.0.lock();
                let queues = &mut *guard;
                if let Some(session) = queues.turns.pop_front() {
                    let queue = queues
                        .sessions
                        .get_mut(&session)
                        .expect("a turn has a queue");
                    let message = queue
                        .pop_front()
                        .expect("a queue with a turn has a message");
                    if queue.is_empty() {
                        queues.sessions.remove(&session);
                    } else {
                        queues.turns.push_back(session);
                    }
                    let charged = match queues.uncharged.get_mut(&session) {
                        Some(left) => {
                            *left -= 1;
                            if *left == 0 {
                                queues.uncharged.remove(&session);
                            }
                            false
                        }
                        None => true,
                    };
                    drop(guard);
                    if charged {
                        self.0.room.add_permits(1);
                    }
                    self.0.taken.notify_waiters();
                    return Some(message);
                }
                if queues.senders == 0 {
                    return None;
                }
            }
            self.0.arrived.notified().await;
        }
    }
}
impl Receiver {
    /// Take no more of `session`'s messages until `unpark`: its next ones
    /// wait for the one it sent last to be answered, so a session's own
    /// requests keep their order while the loop serves other sessions.
    /// What it read ahead is given back to the room, as it no longer waits
    /// on the loop: at most its share, kept until it is taken.
    pub fn park(&self, session: u64) {
        let mut guard = self.0.lock();
        let queues = &mut *guard;
        if !queues.parked.insert(session) {
            return;
        }
        queues.turns.retain(|turn| *turn != session);
        let queued = queues.sessions.get(&session).map_or(0, VecDeque::len);
        let uncharged = queues.uncharged.entry(session).or_default();
        let freed = queued - *uncharged;
        *uncharged = queued;
        if queued == 0 {
            queues.uncharged.remove(&session);
        }
        drop(guard);
        self.0.room.add_permits(freed);
    }
    /// Take `session`'s messages again, in its turn.
    pub fn unpark(&self, session: u64) {
        let mut guard = self.0.lock();
        let queues = &mut *guard;
        if queues.parked.remove(&session) {
            let queued = queues.sessions.contains_key(&session);
            if queued {
                queues.turns.push_back(session);
            }
            drop(guard);
            self.0.taken.notify_waiters();
            if queued {
                self.0.arrived.notify_one();
            }
        }
    }
}
impl Drop for Receiver {
    fn drop(&mut self) {
        self.0.room.close();
        self.0.taken.notify_waiters();
    }
}

/// Room for a prompt with its pictures: 5 MiB of images, in base64.
pub const LINE_LIMIT: usize = 8 * 1024 * 1024;

/// A request line. A line that is JSON but not a request is refused with
/// what is wrong with it, under its `id` when that is one, so the client
/// knows which request failed and why.
fn parse(line: &[u8]) -> Result<Request> {
    serde_json::from_slice(line).map_err(|error| {
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
            return Error::new("invalid_json");
        };
        let refused = Error::with("invalid_request", error.to_string());
        match value.get("id") {
            Some(id) if id.is_u64() || id.as_str().is_some_and(|id| id.len() <= 128) => {
                refused.facts(serde_json::json!({"id": id}))
            }
            _ => refused,
        }
    })
}

pub fn stdio_reader(sender: Sender) {
    let runtime = tokio::runtime::Handle::current();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut reader = stdin.lock();
        while let Some((result, credit)) = sender.blocking_read_line(&runtime, &mut reader) {
            match result {
                Ok(line) if line.len() <= LINE_LIMIT && line.ends_with(b"\n") => {
                    let request = parse(&line);
                    drop(line);
                    if sender
                        .blocking_send(
                            &runtime,
                            Inbound::Request(0, request, credit, std::time::Instant::now()),
                        )
                        .is_err()
                    {
                        break;
                    }
                }
                _ => {
                    let _ = sender.blocking_send(
                        &runtime,
                        Inbound::Request(
                            0,
                            fail("input_line_limit_or_truncation"),
                            credit,
                            std::time::Instant::now(),
                        ),
                    );
                    break;
                }
            }
        }
        let _ = sender.blocking_send(&runtime, Inbound::Closed(0));
    });
}

/// Accept connections on `listener` until the service stops, each a session
/// numbered from `next`, every one on a bot's own socket answered as `caller`.
/// With `hub`, each session's lease renewals are answered as they are read.
pub async fn accept(
    listener: tokio::net::UnixListener,
    sender: Sender,
    next: std::sync::Arc<std::sync::atomic::AtomicU64>,
    caller: Option<i64>,
    hub: Option<Hub>,
) {
    accept_after(Vec::new(), listener, sender, next, caller, hub).await
}

/// [`accept`], taking up first the connections `waiting` holds, in the
/// order they came: those [`starting`] kept while the daemon opened its
/// store.
pub async fn accept_after(
    waiting: Vec<tokio::net::UnixStream>,
    listener: tokio::net::UnixListener,
    sender: Sender,
    next: std::sync::Arc<std::sync::atomic::AtomicU64>,
    caller: Option<i64>,
    hub: Option<Hub>,
) {
    for stream in waiting {
        if !open(stream, &sender, &next, caller, hub.as_ref(), None).await {
            return;
        }
    }
    loop {
        // An accept that fails (the process out of descriptors, a
        // connection gone before it was taken) leaves the listener as good
        // as it was: the next is taken after a moment, where ending here
        // would leave the socket unanswered for as long as the daemon runs.
        let Ok((stream, _)) = listener.accept().await else {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            continue;
        };
        if !open(stream, &sender, &next, caller, hub.as_ref(), None).await {
            break;
        }
    }
}

/// Make `stream`, the daemon's end of a connection it hands a command run
/// for a call, a session of `launch`'s bot bound to that call. False once
/// the service has gone.
pub async fn open_launched(
    stream: tokio::net::UnixStream,
    sender: &Sender,
    next: &std::sync::atomic::AtomicU64,
    launch: Arc<agent_runtime::sandbox::Launch>,
) -> bool {
    let bot = launch.bot;
    open(stream, sender, next, Some(bot), None, Some(launch)).await
}

/// Make `stream` a session: the service is told it opened, and its lines
/// are read. False once the service has gone.
async fn open(
    stream: tokio::net::UnixStream,
    sender: &Sender,
    next: &std::sync::atomic::AtomicU64,
    caller: Option<i64>,
    hub: Option<&Hub>,
    launch: Option<Arc<agent_runtime::sandbox::Launch>>,
) -> bool {
    let id = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let peer = stream
        .peer_cred()
        .ok()
        .and_then(|cred| cred.pid())
        .and_then(|pid| u32::try_from(pid).ok());
    let (read, write) = stream.into_split();
    let output = Output::writer(write);
    let renewals = hub.cloned().map(|hub| (hub, output.clone()));
    if sender
        .send(Inbound::Open(id, output, caller, peer, launch))
        .await
        .is_err()
    {
        return false;
    }
    tokio::spawn(socket_reader(
        id,
        BufReader::new(read),
        sender.clone(),
        renewals,
    ));
    true
}

/// How often a connection made while the daemon opens its store is told
/// again that it starts: well inside the time a client waits for a line.
pub const STARTING_EVERY: std::time::Duration = std::time::Duration::from_secs(2);

/// Until `ready` fires, tell each connection to `listener` that the daemon
/// starts (`line`, a `starting` event), as it comes and every
/// [`STARTING_EVERY`] after, so a client waits for the daemon's `ready`
/// rather than taking a store being opened (upgraded, perhaps, for
/// minutes) for no daemon and starting another, which could only lose the
/// store to this one. Each write is one non-blocking call; a connection
/// that cannot take a whole line has stopped reading or gone, and is
/// dropped. What it kept goes back, in order, with the listener, for
/// [`accept_after`].
pub async fn starting(
    listener: tokio::net::UnixListener,
    line: Vec<u8>,
    ready: tokio::sync::oneshot::Receiver<()>,
) -> (tokio::net::UnixListener, Vec<tokio::net::UnixStream>) {
    use std::io::Write;
    let tell = |stream: &mut std::os::unix::net::UnixStream| matches!(stream.write(&line), Ok(written) if written == line.len());
    let mut waiting: Vec<std::os::unix::net::UnixStream> = Vec::new();
    let mut again =
        tokio::time::interval_at(tokio::time::Instant::now() + STARTING_EVERY, STARTING_EVERY);
    let mut ready = ready;
    loop {
        tokio::select! {
            biased;
            _ = &mut ready => break,
            accepted = listener.accept() => match accepted.and_then(|(stream, _)| stream.into_std()) {
                // Kept as the system's own socket, non-blocking, until
                // the daemon takes it up.
                Ok(mut stream) => {
                    if tell(&mut stream) {
                        waiting.push(stream);
                    }
                }
                // As `accept_after` does: the next after a moment.
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
            },
            _ = again.tick() => waiting.retain_mut(|stream| tell(stream)),
        }
    }
    let waiting = (waiting.into_iter())
        .filter_map(|stream| tokio::net::UnixStream::from_std(stream).ok())
        .collect();
    (listener, waiting)
}

/// The answer to `request` when it renews a lease under a valid id.
fn renewal(hub: &Hub, session: u64, request: &Request) -> Option<Result<serde_json::Value>> {
    let Command::RenewApprovals { tag, lease } = &request.command else {
        return None;
    };
    match &request.id {
        serde_json::Value::Number(number) if number.is_u64() => {}
        serde_json::Value::String(text) if text.len() <= 128 => {}
        _ => return None,
    }
    Some(
        hub.renew(tag, session, *lease)
            .map(|lease_ms| serde_json::json!({"tag":tag,"lease":lease,"lease_ms":lease_ms})),
    )
}

/// Forward one parsed request line, answering lease renewals inline.
/// Returns `false` when the session or service is gone.
async fn deliver(
    id: u64,
    request: Result<Request>,
    credit: Credit,
    sender: &Sender,
    renewals: &Option<(Hub, Output)>,
) -> bool {
    // A renewal touches only the hub, so it is answered here and
    // not behind the session's other requests: a holder with
    // thousands of calls in flight keeps its tag (Kafka's
    // heartbeat thread, Kubernetes leases).
    if let (Some((hub, output)), Ok(request)) = (renewals, &request)
        && let Some(answer) = renewal(hub, id, request)
    {
        if output.try_respond(request.id.clone(), answer).is_err() {
            output.close();
            return false;
        }
        return true;
    }
    sender
        .send(Inbound::Request(
            id,
            request,
            credit,
            std::time::Instant::now(),
        ))
        .await
        .is_ok()
}

pub async fn socket_reader(
    id: u64,
    mut reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    sender: Sender,
    renewals: Option<(Hub, Output)>,
) {
    let mut framed = false;
    loop {
        if !framed {
            let Some((result, credit)) = sender.read_line(&mut reader).await else {
                break;
            };
            match result {
                Ok(line) if line.len() <= LINE_LIMIT && line.ends_with(b"\n") => {
                    let request = parse(&line);
                    drop(line);
                    if request.as_ref().is_ok_and(super::hello_requests_zstd) {
                        framed = true;
                    }
                    if !deliver(id, request, credit, &sender, &renewals).await {
                        break;
                    }
                }
                _ => {
                    let _ = sender
                        .send(Inbound::Request(
                            id,
                            fail("input_line_limit_or_truncation"),
                            credit,
                            std::time::Instant::now(),
                        ))
                        .await;
                    break;
                }
            }
            continue;
        }
        let Some((result, mut credit)) = sender.read_frame(&mut reader).await else {
            break;
        };
        match result {
            Ok(payload) if payload.is_empty() => continue,
            Ok(payload) if payload.len() <= LINE_LIMIT && payload.ends_with(b"\n") => {
                let mut rest = &payload[..];
                let mut alive = true;
                while let Some(pos) = rest.iter().position(|&b| b == b'\n') {
                    let (line, tail) = rest.split_at(pos + 1);
                    let line_credit = if tail.is_empty() {
                        std::mem::take(&mut credit)
                    } else {
                        credit.split_for(line.len())
                    };
                    let request = parse(line);
                    if !deliver(id, request, line_credit, &sender, &renewals).await {
                        alive = false;
                        break;
                    }
                    rest = tail;
                }
                if !alive {
                    break;
                }
            }
            _ => {
                let _ = sender
                    .send(Inbound::Request(
                        id,
                        fail("input_line_limit_or_truncation"),
                        credit,
                        std::time::Instant::now(),
                    ))
                    .await;
                break;
            }
        }
    }
    let _ = sender.send(Inbound::Closed(id)).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    fn order(messages: &[Inbound]) -> Vec<u64> {
        messages.iter().map(Inbound::session).collect()
    }

    #[test]
    fn workspace_resolution_holds_only_its_own_session() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (release, hold) = std::sync::mpsc::channel::<()>();
            let worker = tokio::task::spawn_blocking(move || {
                let _ = hold.recv();
            });
            let (sender, mut inbound) = channel(16);
            let line = |session, text: &[u8]| {
                Inbound::Request(
                    session,
                    parse(text),
                    Credit::default(),
                    std::time::Instant::now(),
                )
            };
            let pending = sender.send(line(
                1,
                br#"{"id":1,"op":"create","bot":"A","workspace":"/tmp"}"#,
            ));
            tokio::pin!(pending);
            use std::{
                future::Future,
                task::{Context, Waker},
            };
            assert!(
                pending
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
            sender
                .send(line(2, br#"{"id":2,"op":"stats"}"#))
                .await
                .unwrap();
            assert_eq!(inbound.recv().await.unwrap().session(), 2);
            drop(release);
            pending.await.unwrap();
            let Some(Inbound::Request(1, Ok(mut request), ..)) = inbound.recv().await else {
                panic!()
            };
            assert_eq!(
                std::path::Path::new(request.workspace_slot().unwrap()),
                std::fs::canonicalize("/tmp").unwrap()
            );
            worker.await.unwrap();
        });
    }

    #[tokio::test]
    async fn sessions_take_turns_however_much_one_sent_first() {
        let (sender, mut inbound) = channel(64);
        for _ in 0..3 {
            sender.send(Inbound::Closed(1)).await.unwrap();
        }
        sender.send(Inbound::Closed(2)).await.unwrap();
        sender.send(Inbound::Closed(3)).await.unwrap();
        sender.send(Inbound::Closed(2)).await.unwrap();
        let mut taken = Vec::new();
        for _ in 0..6 {
            taken.push(inbound.recv().await.unwrap());
        }
        assert_eq!(order(&taken), [1, 2, 3, 1, 2, 1]);
    }

    #[tokio::test]
    async fn a_session_reads_at_most_its_share_ahead() {
        // Room for 16: each session reads 2 ahead.
        let (sender, mut inbound) = channel(16);
        sender.send(Inbound::Closed(1)).await.unwrap();
        sender.send(Inbound::Closed(1)).await.unwrap();
        let reader = sender.clone();
        let held = tokio::spawn(async move { reader.send(Inbound::Closed(1)).await.is_ok() });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(!held.is_finished(), "a session read past its share");
        // Another session has room meanwhile.
        sender.send(Inbound::Closed(2)).await.unwrap();
        assert_eq!(inbound.recv().await.unwrap().session(), 1);
        assert!(held.await.unwrap());
        let mut taken = Vec::new();
        for _ in 0..3 {
            taken.push(inbound.recv().await.unwrap());
        }
        assert_eq!(order(&taken), [2, 1, 1]);
    }

    #[tokio::test]
    async fn a_parked_session_waits_while_the_others_take_turns() {
        let (sender, mut inbound) = channel(64);
        for session in [1, 1, 2, 2] {
            sender.send(Inbound::Closed(session)).await.unwrap();
        }
        assert_eq!(inbound.recv().await.unwrap().session(), 1);
        inbound.park(1);
        assert_eq!(inbound.recv().await.unwrap().session(), 2);
        assert_eq!(inbound.recv().await.unwrap().session(), 2);
        let waiting = tokio::time::timeout(std::time::Duration::from_millis(20), inbound.recv());
        assert!(
            waiting.await.is_err(),
            "a parked session's message was taken"
        );
        inbound.unpark(1);
        assert_eq!(inbound.recv().await.unwrap().session(), 1);
        // Parked, a session reads on to its share without taking room.
        inbound.park(1);
        let room = sender.0.room.available_permits();
        sender.send(Inbound::Closed(1)).await.unwrap();
        assert_eq!(sender.0.room.available_permits(), room);
        inbound.unpark(1);
        assert_eq!(inbound.recv().await.unwrap().session(), 1);
        assert_eq!(sender.0.room.available_permits(), room);
        // Parked with nothing queued, then unparked: nothing to take.
        inbound.park(3);
        inbound.unpark(3);
        sender.send(Inbound::Closed(3)).await.unwrap();
        assert_eq!(inbound.recv().await.unwrap().session(), 3);
    }

    #[tokio::test]
    async fn parked_sessions_give_the_room_back_to_the_others() {
        // Room for 16, each session 2 ahead: eight sessions fill it, then
        // each is parked behind its first message.
        let (sender, mut inbound) = channel(16);
        for session in 1..=8 {
            for _ in 0..2 {
                sender.send(Inbound::Closed(session)).await.unwrap();
            }
        }
        for _ in 1..=8 {
            let session = inbound.recv().await.unwrap().session();
            inbound.park(session);
        }
        // What they read ahead waits for them without holding the room, and
        // so does what they read while parked, up to their share: a new
        // session reads and is served at once.
        let room = |sender: &Sender| sender.0.room.available_permits();
        assert_eq!(room(&sender), 16);
        sender.send(Inbound::Closed(1)).await.unwrap();
        assert_eq!(room(&sender), 16);
        let quick = std::time::Duration::from_millis(100);
        for _ in 0..2 {
            tokio::time::timeout(quick, sender.send(Inbound::Closed(9)))
                .await
                .expect("a new session waited behind parked ones")
                .unwrap();
        }
        assert_eq!(inbound.recv().await.unwrap().session(), 9);
        assert_eq!(inbound.recv().await.unwrap().session(), 9);
        // Unparked, they are served what they read ahead, and the room is
        // whole again.
        for session in 1..=8 {
            inbound.unpark(session);
        }
        for _ in 0..9 {
            inbound.recv().await.unwrap();
        }
        assert_eq!(room(&sender), 16);
        // Parked again while one it read ahead is still uncharged: only
        // the charged ones go back.
        sender.send(Inbound::Closed(10)).await.unwrap();
        sender.send(Inbound::Closed(10)).await.unwrap();
        inbound.recv().await.unwrap();
        inbound.park(10);
        assert_eq!(room(&sender), 16);
        inbound.unpark(10);
        sender.send(Inbound::Closed(10)).await.unwrap();
        assert_eq!(room(&sender), 15);
        inbound.recv().await.unwrap();
        inbound.park(10);
        assert_eq!(room(&sender), 16);
        inbound.unpark(10);
        inbound.recv().await.unwrap();
        assert_eq!(room(&sender), 16);
    }

    #[tokio::test]
    async fn a_full_queue_holds_a_reader_until_one_is_taken() {
        let (sender, mut inbound) = channel(1);
        sender.send(Inbound::Closed(1)).await.unwrap();
        let waiting = sender.clone();
        let blocked = tokio::spawn(async move { waiting.send(Inbound::Closed(2)).await.is_ok() });
        tokio::task::yield_now().await;
        assert!(!blocked.is_finished());
        assert_eq!(inbound.recv().await.unwrap().session(), 1);
        assert!(blocked.await.unwrap());
        assert_eq!(inbound.recv().await.unwrap().session(), 2);
        // Every sender gone and nothing queued: the loop's input ends.
        drop(sender);
        assert!(inbound.recv().await.is_none());
        // And with the loop gone, a reader is told so.
        let (sender, inbound) = channel(1);
        drop(inbound);
        assert!(sender.send(Inbound::Closed(1)).await.is_err());
    }

    #[tokio::test]
    async fn long_lines_wait_for_credit_and_short_ones_get_in_on_the_reserve() {
        use tokio::io::AsyncWriteExt;
        // The least a budget holds: one longest line, and a reserve.
        let (sender, mut inbound) = channel_with(64, 1 << 20);
        let mut writers = Vec::new();
        for session in 1..=3 {
            let (daemon, client) = tokio::net::UnixStream::pair().unwrap();
            let (read, _) = daemon.into_split();
            tokio::spawn(socket_reader(
                session,
                BufReader::new(read),
                sender.clone(),
                None,
            ));
            writers.push(Some(client.into_split().1));
        }
        let mut send = |session: usize, bytes: usize| {
            let mut line = br#"{"id":1,"op":"bots"}"#.to_vec();
            line.resize(bytes - 1, b' ');
            line.push(b'\n');
            let mut write = writers[session - 1].take().unwrap();
            tokio::spawn(async move { write.write_all(&line).await.map(|_| write) })
        };
        let quick = std::time::Duration::from_millis(300);
        // The first long line takes nearly all of the budget, and the
        // service holds it while it serves it.
        let _first = send(1, LINE_LIMIT);
        let held = inbound.recv().await.unwrap();
        assert_eq!(held.session(), 1);
        // Another long line waits for credit, and a short one does not.
        let _second = send(2, 1 << 20);
        tokio::time::sleep(quick).await;
        let _third = send(3, 64);
        let next = tokio::time::timeout(quick * 10, inbound.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next.session(), 3);
        assert!(tokio::time::timeout(quick, inbound.recv()).await.is_err());
        // The first given back, the second gets in.
        drop(held);
        let next = tokio::time::timeout(quick * 10, inbound.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next.session(), 2);
    }

    #[tokio::test]
    async fn long_lines_past_the_budget_together_all_get_in() {
        use tokio::io::AsyncWriteExt;
        // Eight lines of 2 MiB, against a budget for about four: none may
        // hold part of its credit while waiting for the rest.
        let (sender, mut inbound) = channel_with(64, 1 << 20);
        let mut writes = Vec::new();
        for session in 1..=8 {
            let (daemon, client) = tokio::net::UnixStream::pair().unwrap();
            let (read, _) = daemon.into_split();
            tokio::spawn(socket_reader(
                session,
                BufReader::new(read),
                sender.clone(),
                None,
            ));
            let mut line = br#"{"id":1,"op":"bots"}"#.to_vec();
            line.resize((2 << 20) - 1, b' ');
            line.push(b'\n');
            let (_, mut write) = client.into_split();
            writes.push(tokio::spawn(async move {
                write.write_all(&line).await.map(|_| write)
            }));
        }
        let mut sessions = Vec::new();
        for _ in 0..8 {
            let taken = tokio::time::timeout(std::time::Duration::from_secs(10), inbound.recv())
                .await
                .expect("a line waited forever for credit")
                .unwrap();
            sessions.push(taken.session());
        }
        sessions.sort();
        assert_eq!(sessions, (1..=8).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn a_renewal_is_answered_while_the_service_loop_is_busy() {
        let (daemon, client) = tokio::net::UnixStream::pair().unwrap();
        let (read, write) = daemon.into_split();
        let output = Output::writer(write);
        let hub = Hub::default();
        let (lease, _) = hub.serve("auto", 7, output.clone(), 5000).unwrap();
        hub.start("auto", 7, lease);
        // A service loop that takes nothing: a request sent to it waits.
        let (sender, _inbound) = channel(1);
        sender.send(Inbound::Closed(99)).await.unwrap();
        tokio::spawn(socket_reader(
            7,
            BufReader::new(read),
            sender,
            Some((hub, output)),
        ));
        let (client_read, mut client_write) = client.into_split();
        let line = serde_json::json!({"id":1,"op":"renew_approvals","tag":"auto","lease":lease});
        client_write
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        let mut lines = BufReader::new(client_read).lines();
        let answer = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
            .await
            .expect("the renewal waited for the service loop")
            .unwrap()
            .unwrap();
        let answer: serde_json::Value = serde_json::from_str(&answer).unwrap();
        assert_eq!(answer["id"], 1);
        assert_eq!(answer["result"]["lease"], lease);
        assert_eq!(answer["result"]["lease_ms"], 5000);
    }

    #[tokio::test]
    async fn a_parked_session_still_renews_behind_its_requests() {
        let (daemon, client) = tokio::net::UnixStream::pair().unwrap();
        let (read, write) = daemon.into_split();
        let output = Output::writer(write);
        let hub = Hub::default();
        let (lease, _) = hub.serve("auto", 7, output.clone(), 5000).unwrap();
        hub.start("auto", 7, lease);
        // The session waits on an observation read: what it sends next
        // waits for that answer, and the renewal after it does not.
        let (sender, inbound) = channel(64);
        inbound.park(7);
        tokio::spawn(socket_reader(
            7,
            BufReader::new(read),
            sender,
            Some((hub, output)),
        ));
        let (client_read, mut client_write) = client.into_split();
        let renew = serde_json::json!({"id":3,"op":"renew_approvals","tag":"auto","lease":lease});
        let lines = [
            serde_json::json!({"id":1,"op":"bots"}),
            serde_json::json!({"id":2,"op":"bots"}),
            renew,
        ];
        for line in lines {
            client_write
                .write_all(format!("{line}\n").as_bytes())
                .await
                .unwrap();
        }
        let mut lines = BufReader::new(client_read).lines();
        let answer = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
            .await
            .expect("the renewal waited behind a parked request")
            .unwrap()
            .unwrap();
        let answer: serde_json::Value = serde_json::from_str(&answer).unwrap();
        assert_eq!(answer["id"], 3);
        drop(inbound);
    }

    #[tokio::test]
    async fn hello_wire_zstd_upgrades_reader_including_pipelined_and_large_frames() {
        let (daemon, client) = tokio::net::UnixStream::pair().unwrap();
        let (read, _) = daemon.into_split();
        let (sender, mut inbound) = channel_with(64, 16 << 20);
        tokio::spawn(socket_reader(1, BufReader::new(read), sender, None));
        let (_, mut write) = client.into_split();

        // Pipeline plain NDJSON hello + raw frame + zstd frame + multi-line frame + >64 KiB offloaded frame.
        let mut wire = Vec::new();
        wire.extend_from_slice(br#"{"id":1,"op":"hello","wire":"zstd"}"#);
        wire.push(b'\n');
        let small = br#"{"id":2,"op":"stats"}"#;
        let mut small_line = small.to_vec();
        small_line.push(b'\n');
        wire.extend_from_slice(&agent_client::wire::encode(&small_line));

        let multi = format!(
            "{}\n{}\n",
            serde_json::json!({"id": 3, "op": "bots", "name": "a".repeat(300)}),
            serde_json::json!({"id": 4, "op": "stats"}),
        );
        let multi_frame = agent_client::wire::encode(multi.as_bytes());
        assert_eq!(multi_frame[0], agent_client::wire::FLAG_ZSTD);
        wire.extend_from_slice(&multi_frame);

        let large = format!(
            "{}\n",
            serde_json::json!({"id": 5, "op": "bots", "name": "b".repeat(100_000)})
        );
        let large_frame = agent_client::wire::encode(large.as_bytes());
        assert_eq!(large_frame[0], agent_client::wire::FLAG_ZSTD);
        wire.extend_from_slice(&large_frame);

        write.write_all(&wire).await.unwrap();
        drop(write);

        let mut ids = Vec::new();
        while let Some(msg) = inbound.recv().await {
            match msg {
                Inbound::Request(1, Ok(req), ..) => ids.push(req.id),
                Inbound::Request(1, Err(err), ..) => panic!("unexpected parse error: {err}"),
                Inbound::Closed(1) => break,
                _ => panic!("unexpected inbound"),
            }
        }
        assert_eq!(
            ids,
            vec![
                serde_json::json!(1),
                serde_json::json!(2),
                serde_json::json!(3),
                serde_json::json!(4),
                serde_json::json!(5),
            ]
        );
    }

    #[tokio::test]
    async fn invalid_hello_wire_does_not_switch_reader_to_framed_mode() {
        let (daemon, client) = tokio::net::UnixStream::pair().unwrap();
        let (read, _) = daemon.into_split();
        let (sender, mut inbound) = channel(16);
        tokio::spawn(socket_reader(1, BufReader::new(read), sender, None));
        let (_, mut write) = client.into_split();
        write
            .write_all(
                b"{\"id\":1,\"op\":\"hello\",\"wire\":\"gzip\"}\n{\"id\":2,\"op\":\"stats\"}\n",
            )
            .await
            .unwrap();
        drop(write);

        let mut ids = Vec::new();
        while let Some(msg) = inbound.recv().await {
            match msg {
                Inbound::Request(1, Ok(req), ..) => ids.push(req.id),
                Inbound::Closed(1) => break,
                _ => panic!("unexpected inbound"),
            }
        }
        assert_eq!(ids, vec![serde_json::json!(1), serde_json::json!(2)]);
    }

    #[tokio::test]
    async fn framed_reader_rejects_oversized_wire_header_and_decompression_bomb() {
        // 1. Oversized wire length header (> LINE_LIMIT) rejected before reading body.
        {
            let (daemon, client) = tokio::net::UnixStream::pair().unwrap();
            let (read, _) = daemon.into_split();
            let (sender, mut inbound) = channel(16);
            tokio::spawn(socket_reader(1, BufReader::new(read), sender, None));
            let (_, mut write) = client.into_split();
            let mut wire = b"{\"id\":1,\"op\":\"hello\",\"wire\":\"zstd\"}\n".to_vec();
            wire.push(agent_client::wire::FLAG_RAW);
            wire.extend_from_slice(&((LINE_LIMIT as u32) + 1).to_be_bytes());
            write.write_all(&wire).await.unwrap();
            drop(write);

            let Some(Inbound::Request(1, Ok(_), ..)) = inbound.recv().await else {
                panic!("expected hello");
            };
            let Some(Inbound::Request(1, Err(err), ..)) = inbound.recv().await else {
                panic!("expected oversized frame error");
            };
            assert_eq!(err.code, "input_line_limit_or_truncation");
        }

        // 2. Zstd decompression bomb (small wire len, decompressed > LINE_LIMIT).
        {
            let (daemon, client) = tokio::net::UnixStream::pair().unwrap();
            let (read, _) = daemon.into_split();
            let (sender, mut inbound) = channel(16);
            tokio::spawn(socket_reader(1, BufReader::new(read), sender, None));
            let (_, mut write) = client.into_split();
            let mut wire = b"{\"id\":1,\"op\":\"hello\",\"wire\":\"zstd\"}\n".to_vec();
            let bomb = vec![b'a'; LINE_LIMIT + 1024];
            let bomb_frame = agent_client::wire::encode(&bomb);
            assert!(bomb_frame.len() < 4096);
            wire.extend_from_slice(&bomb_frame);
            write.write_all(&wire).await.unwrap();
            drop(write);

            let Some(Inbound::Request(1, Ok(_), ..)) = inbound.recv().await else {
                panic!("expected hello");
            };
            let Some(Inbound::Request(1, Err(err), ..)) = inbound.recv().await else {
                panic!("expected bomb rejection");
            };
            assert_eq!(err.code, "input_line_limit_or_truncation");
        }
    }
}
