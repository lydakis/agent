//! What needs the person in the other projects: the footer's `← ? 1`,
//! and where `alt+n` goes once this project has no one. And every
//! question open, with the agents above the one that asked it, so the
//! window of each of them shows it, whatever window started it and
//! whichever were opened, closed or restarted since.
//!
//! One follow for every window of a store: the first window to open takes
//! a lock beside the store and follows; the others hear what it found on
//! a socket beside the store, one line each time it changes, and each
//! leaves out its own project. A window is woken only when what it draws
//! changes: what needs the person outside its project. When that window
//! closes, another takes the lock and follows on. So a hundred windows
//! cost the daemon and the machine what one does.
//!
//! It reads what `/status` reads, the way the sky and `/switch` do, on a
//! connection of its own: the calls held for the person ([`needs::listing`])
//! and every agent's questions at once, as the relations on their calls
//! say ([`needs::scan_all`]), a running agent's read again once its turn
//! ends. From then on the daemon's events keep it ([`needs::Needs`]), and
//! nothing is read again on a timer.
//!
//! Every agent is followed only for the events that can start a wait on
//! the person ([`WIDE`]): a call held for a verdict, a call starting (a
//! question is the ask tool's call), an agent closed (done: its question
//! is set aside, while a call it holds for the person still waits), a fork
//! made (it keeps its source's history, and any question open in it), and
//! an agent made (the event names who made it, so who is above whom is
//! known with nothing read). A copy made to expire, such as a side chat
//! or the copy that writes the sky's haiku or the composer's guess, is no
//! agent of a project, as `/status` leaves it out ([`copy`]): the question
//! open in the history it keeps is its source's, which shows already, and
//! a card for the copy would put it to the person again. The
//! rest of an agent's events, its calls ending and its turn's end, are
//! followed only while it waits or runs a turn begun before the follow
//! ([`NARROW`]), from that event on, so nothing is missed
//! between. The daemon has no unfollow: once none of those does any more,
//! a new connection follows every agent on from the last event, with
//! nothing read again.
//!
//! An agent's problem report ([`crate::problems`]) reaches every window the
//! same way: the tool host that kept it says so on the socket, once, and
//! the window that follows tells each window, which reads no file for it.
//!
//! The daemon replays each follow on a task of its own, so while one still
//! replays (every one at the start, and the wide one on a new connection),
//! an agent's call can end before the older approval that held it comes.
//! The events are applied in the order of their cursors ([`Lanes`]), so
//! what needs the person comes out as the daemon's history says.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agent_client::Client;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, broadcast, watch};

use crate::needs;
use crate::standing;

/// The kinds of event every agent is followed for: those that can start
/// a wait on the person, a call lifted out of its turn and its end (a
/// step of it held for the person waits past the turn), a fork made (it
/// keeps any question open in its source's history), an agent made (who
/// made it), an agent's closing or deletion, and an answer or close the
/// ask backfill relates apart from any message (goes with
/// `asks::RELATED`).
pub const WIDE: [&str; 10] = [
    "approval_requested",
    "approval_asked",
    "tool_started",
    "call_lifted",
    "lifted_ended",
    "forked",
    "created",
    "closed",
    "deleted",
    "related",
];

/// The kinds of event an agent that waits on the person is followed for as
/// well, which [`needs::Needs::event`] reads: its calls ending or decided,
/// which let a held call go or take a question's answer, the person's
/// words, an answer waiting in its line or taken back, and its turn's end.
pub const NARROW: [&str; 7] = [
    "tool_completed",
    "step_decided",
    "accepted",
    "steered",
    "queued",
    "message_ended",
    "turn_finished",
];

/// Every project's agents that need the person, followed while the window
/// is open: by this window, or heard from the one that follows. And, while
/// the window asks for them ([`Elsewhere::want_rows`]), every agent's row.
pub struct Elsewhere {
    /// What needs the person in every project.
    pub waiting: watch::Receiver<Shared>,
    /// The window's project, whose own it leaves out.
    pub project: String,
    /// Every agent's row, while the window asks for them and once the
    /// first are in.
    rows: Arc<std::sync::Mutex<Option<Rows>>>,
    /// The problems reported since the window last took them.
    reported: Arc<std::sync::Mutex<Vec<Reported>>>,
    want: watch::Sender<Wish>,
    task: tokio::task::JoinHandle<()>,
}

/// Every open agent of the store, by name, as the window that follows
/// keeps it from the daemon's events ([`standing::Follower`] of every
/// agent): one listing and one follow for every window, held only while a
/// window asks for them.
#[derive(Clone, Debug, Default)]
pub struct Rows {
    /// Moves on with each change, so a reader knows whether anything did;
    /// never back, and from a different start in each window that follows,
    /// so rows listed again after a pause or by another window never pass
    /// for ones already read.
    pub version: u64,
    /// Whether every row is in: a listing was told since the follow began.
    pub whole: bool,
    /// Shared with the change that told each and the reads counted from
    /// them: a row is copied once, as it comes.
    pub agents: BTreeMap<String, Arc<standing::Agent>>,
}

/// A change of [`Rows`], as told to the windows: every row (`all`), or
/// the rows set and the agents gone (closed or deleted) since.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Moved {
    version: u64,
    all: bool,
    set: Vec<Arc<standing::Agent>>,
    gone: Vec<String>,
}

impl Rows {
    fn take(&mut self, moved: &Moved) {
        if moved.all {
            self.agents.clear();
            self.whole = true;
        }
        for name in &moved.gone {
            self.agents.remove(name);
        }
        for agent in &moved.set {
            self.agents.insert(agent.name.clone(), agent.clone());
        }
        self.version = moved.version;
    }

    fn all(&self) -> Moved {
        Moved {
            version: self.version,
            all: true,
            set: self.agents.values().cloned().collect(),
            gone: Vec::new(),
        }
    }
}

/// One line the window that follows tells a window that connected.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum Line {
    Waiting(Shared),
    Rows(Moved),
    Reported(Reported),
}

/// A problem an agent reported, as the tool host that kept it tells the
/// window that follows, and that window every window: `fresh` when no
/// report was new before it.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Reported {
    pub agent: String,
    pub fresh: bool,
}

/// One line a window asks the one that follows: every agent's row, or no
/// more of them.
#[derive(serde::Serialize, serde::Deserialize)]
struct Asked {
    rows: bool,
}

/// What the window that follows tells the others: every project's agents
/// that need the person, in the order **Projects** lists their projects,
/// each with the agents above it, and the questions open.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Shared {
    /// Each project's place in **Projects**, by name.
    pub order: HashMap<String, usize>,
    /// Unknown, not an assertion that these agents have nothing open.
    pub unread: HashSet<String>,
    /// Each agent with its project's place and its project.
    pub agents: Vec<(usize, String, String)>,
    /// Each agent of `agents`, with the agents above it ([`above`]).
    pub above: BTreeMap<String, Vec<String>>,
    /// Each agent of `agents` with a question open, and every question
    /// it has open, oldest first, whole, as the window that answers it
    /// shows it.
    pub asks: BTreeMap<String, Vec<crate::asks::Ask>>,
    /// The calls held for the person: each agent's, its turn and the call.
    pub calls: BTreeSet<(String, i64, String)>,
}

/// The agents of other projects that need the person, in the order
/// **Projects** lists their projects.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Waiting {
    /// The place of the window's project in that order.
    pub here: usize,
    /// Each agent, with its project's place.
    pub agents: Vec<(usize, String)>,
}

/// The agents waiting on the person, each with the questions it has open,
/// oldest first (none while only a call of its is held for them).
pub type Questions = HashMap<String, Vec<crate::asks::Ask>>;

impl Shared {
    /// Every agent waiting on the person, as [`Questions`] says it.
    pub fn questions(&self) -> Questions {
        (self.agents.iter())
            .map(|(_, _, bot)| (bot.clone(), self.asks.get(bot).cloned().unwrap_or_default()))
            .collect()
    }

    /// How many questions `bot` has open, as this follow has it.
    pub fn open(&self, bot: &str) -> usize {
        self.asks.get(bot).map_or(0, Vec::len)
    }

    /// The calls held for the person, as the daemon lists them.
    pub fn held(&self) -> Vec<needs::Held> {
        (self.calls.iter())
            .map(|(bot, turn, call)| needs::Held::new(bot, *turn, call))
            .collect()
    }

    /// Whether this follow told anything yet: until it has, it knows of
    /// nothing waiting, which says nothing.
    pub fn told(&self) -> bool {
        !self.order.is_empty()
    }

    /// The place of `bot`'s project in **Projects**, if it is listed.
    pub fn place(&self, bot: &str) -> Option<usize> {
        self.order.get(project_in(bot, &self.order)).copied()
    }

    /// Whether `bot` needs the person, as this follow has it; `None` for
    /// one it does not follow (`closed`, a side chat, one of no project,
    /// or any before it told anything), which its own reads tell.
    pub fn waits(&self, bot: &str, closed: bool) -> Option<bool> {
        if self.order.is_empty()
            || closed
            || self.unread.contains(bot)
            || !other(bot, &HashSet::new())
        {
            return None;
        }
        Some(self.agents.iter().any(|(_, _, waiting)| waiting == bot))
    }

    /// The questions open that show in the window of `window`: those of
    /// the agents it is above, or one of the leads it follows (`follows`)
    /// is, as a question goes up to every agent above the one that asked
    /// it. Its own are its own.
    pub fn below<'a>(
        &'a self,
        window: &'a str,
        follows: &'a [String],
    ) -> impl Iterator<Item = (&'a str, &'a crate::asks::Ask)> {
        (self.asks.iter())
            .filter(move |(bot, _)| self.is_below(bot, window, follows))
            .flat_map(|(bot, asks)| asks.iter().map(move |ask| (bot.as_str(), ask)))
    }

    /// Whether `bot`, one of `agents`, is below `window`: `window` is
    /// above it, or it is a lead `window` follows, or one is above it.
    pub fn is_below(&self, bot: &str, window: &str, follows: &[String]) -> bool {
        let followed = |over: &str| follows.iter().any(|lead| lead == over);
        bot != window
            && (followed(bot)
                || (self.above.get(bot).into_iter().flatten())
                    .any(|over| over == window || followed(over)))
    }

    /// What needs the person outside `project`.
    pub fn outside(&self, project: &str) -> Waiting {
        Waiting {
            here: self.order.get(project).copied().unwrap_or(0),
            agents: (self.agents.iter())
                .filter(|(_, of, _)| of != project)
                .map(|(place, _, bot)| (*place, bot.clone()))
                .collect(),
        }
    }
}

impl Drop for Elsewhere {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Elsewhere {
    /// Follows what needs the person in every project, or hears it from
    /// the window that does, waking the window (`woken`) only when what
    /// needs the person outside `project` changes, what its footer draws,
    /// or the questions open or calls held do, which it may show.
    pub fn start(socket: PathBuf, store: PathBuf, project: String, woken: Arc<Notify>) -> Self {
        let (tell, waiting) = watch::channel(Shared::default());
        let mut seen = waiting.clone();
        let outside = project.clone();
        let rows = Arc::new(std::sync::Mutex::new(None));
        let reported = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (want, wanted) = watch::channel(Wish::default());
        let here = Here {
            rows: rows.clone(),
            reported: reported.clone(),
            wanted,
            woken: woken.clone(),
        };
        let task = tokio::spawn(async move {
            let wake = async {
                let mut was = Waiting::default();
                let mut asked = (
                    BTreeMap::new(),
                    BTreeMap::new(),
                    BTreeSet::new(),
                    HashSet::new(),
                );
                while seen.changed().await.is_ok() {
                    let shared = seen.borrow_and_update();
                    let now = shared.outside(&outside);
                    let moved = shared.asks != asked.0
                        || shared.above != asked.1
                        || shared.calls != asked.2
                        || shared.unread != asked.3;
                    if moved {
                        asked = (
                            shared.asks.clone(),
                            shared.above.clone(),
                            shared.calls.clone(),
                            shared.unread.clone(),
                        );
                    }
                    if now != was || moved {
                        was = now;
                        woken.notify_one();
                    }
                }
            };
            tokio::select! {
                () = share(&socket, &store, &tell, here) => {}
                () = wake => {}
            }
        });
        Elsewhere {
            waiting,
            project,
            rows,
            reported,
            want,
            task,
        }
    }

    /// The problems reported since this was last asked, taken.
    pub fn reported(&self) -> Vec<Reported> {
        (self.reported.lock())
            .map(|mut reported| std::mem::take(&mut *reported))
            .unwrap_or_default()
    }

    /// Ask for every agent's row, or no more of them (what was held is let
    /// go): while asked, the window is woken each time one moves.
    pub fn want_rows(&self, yes: bool) {
        self.want.send_if_modified(|was| {
            if was.yes == yes {
                return false;
            }
            // Each ask its own, so one that follows a let-go before the
            // hub saw it still gets every row again.
            was.ask += u64::from(yes);
            was.yes = yes;
            true
        });
        if !yes && let Ok(mut rows) = self.rows.lock() {
            *rows = None;
        }
    }

    /// Every agent's row, as last told: none until the first are in, or
    /// while not asked for.
    pub fn rows<T>(&self, read: impl FnOnce(Option<&Rows>) -> T) -> T {
        match self.rows.lock() {
            Ok(rows) => read(rows.as_ref()),
            Err(_) => read(None),
        }
    }

    /// Whether it stopped, as when the daemon went: to start again.
    pub fn ended(&self) -> bool {
        self.task.is_finished()
    }

    /// A problem reported, as the one that follows tells it, for tests.
    #[cfg(test)]
    pub fn hear_reported(&self, agent: &str, fresh: bool) {
        let agent = agent.to_owned();
        self.reported
            .lock()
            .unwrap()
            .push(Reported { agent, fresh });
    }

    /// One that tells what `told` sends, for tests.
    #[cfg(test)]
    pub fn told(project: &str) -> (Self, watch::Sender<Shared>) {
        let (tell, waiting) = watch::channel(Shared::default());
        let open = Elsewhere {
            waiting,
            project: project.to_owned(),
            rows: Default::default(),
            reported: Default::default(),
            want: watch::channel(Wish::default()).0,
            task: tokio::spawn(std::future::pending()),
        };
        (open, tell)
    }
}

/// The lock the window that follows holds, and the socket it tells the
/// others on: beside `store`, or, where that path is too long for a Unix
/// socket, the short one the client finds for a daemon's
/// ([`agent_client::socket::default_socket`]). Named for what is told on
/// it ([`Line`]): a Sonny that tells otherwise follows under another name,
/// so windows of two builds each hear their own.
fn beside(store: &Path) -> (PathBuf, PathBuf) {
    let store = agent_client::socket::canonical_store(store).unwrap_or_else(|_| store.into());
    let at = |end: &str| {
        let mut path = store.as_os_str().to_owned();
        path.push(end);
        PathBuf::from(path)
    };
    let lock = at(".open-asks.lock");
    let told = agent_client::socket::default_socket(&at(".open-asks"))
        .unwrap_or_else(|_| at(".open-asks.sock"));
    (lock, told)
}

/// What a window keeps of every agent's row, and whether it asks for them.
/// Whether the window asks for every agent's row, and its ask's number.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Wish {
    yes: bool,
    ask: u64,
}

struct Here {
    rows: Arc<std::sync::Mutex<Option<Rows>>>,
    reported: Arc<std::sync::Mutex<Vec<Reported>>>,
    wanted: watch::Receiver<Wish>,
    woken: Arc<Notify>,
}

impl Here {
    /// A problem reported, for the window to take.
    fn reported(&self, reported: Reported) {
        if let Ok(mut kept) = self.reported.lock() {
            kept.push(reported);
        }
        self.woken.notify_one();
    }

    /// A change of every agent's row, kept where the window asks for them.
    fn take(&self, moved: &Moved) {
        if !self.wanted.borrow().yes {
            return;
        }
        if let Ok(mut rows) = self.rows.lock() {
            match (&mut *rows, moved.all) {
                (Some(rows), _) => rows.take(moved),
                (None, true) => {
                    *rows = Some(Rows::default()).map(|mut rows| {
                        rows.take(moved);
                        rows
                    })
                }
                // A change before every row: the first all is to come.
                (None, false) => return,
            }
        }
        self.woken.notify_one();
    }
}

/// Follow, where no window of the store does; else hear the one that does,
/// and follow once it is gone. Ends when the daemon goes.
async fn share(socket: &Path, store: &Path, tell: &watch::Sender<Shared>, here: Here) {
    let (lock, told) = beside(store);
    let mut missed = 0;
    loop {
        if let Ok(Some(held)) = crate::scheduler::locked(&lock) {
            lead(socket, store, &told, tell, &here).await;
            drop(held);
            return;
        }
        match UnixStream::connect(&told).await {
            Ok(stream) => {
                missed = 0;
                hear(stream, tell, &here).await;
            }
            // The window that took the lock is still making its socket.
            Err(_) => {
                missed = (missed + 1).min(7);
                tokio::time::sleep(Duration::from_millis(40 << missed)).await;
            }
        }
    }
}

/// The socket the window that follows tells the others on, gone with it.
struct Told(PathBuf);

impl Drop for Told {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Every agent's row as the window that follows keeps it, for the windows
/// that ask: followed only while one does.
struct Book {
    rows: std::sync::Mutex<Rows>,
    moved: broadcast::Sender<Arc<Moved>>,
    /// How many windows ask for them.
    asking: watch::Sender<usize>,
    /// Each problem reported, as a tool host told it, for every window.
    reported: broadcast::Sender<Arc<Reported>>,
}

impl Book {
    fn new() -> Self {
        // Where this window's versions start: the time, so another window
        // following after it starts elsewhere.
        let start = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH))
            .map_or(1, |since| since.as_micros() as u64);
        Book {
            rows: std::sync::Mutex::new(Rows {
                version: start,
                ..Default::default()
            }),
            moved: broadcast::channel(64).0,
            asking: watch::channel(0).0,
            reported: broadcast::channel(64).0,
        }
    }

    /// A window asks for every agent's row: they are followed from now,
    /// and what is kept already comes first. Let go with the [`Asking`].
    fn ask(&self) -> (Asking<'_>, Option<Moved>, broadcast::Receiver<Arc<Moved>>) {
        self.asking.send_modify(|asking| *asking += 1);
        let moved = self.moved.subscribe();
        let kept = (self.rows.lock().ok())
            .filter(|rows| rows.whole)
            .map(|rows| rows.all());
        (Asking(self), kept, moved)
    }

    /// A change, kept and told.
    fn tell(&self, moved: Moved) {
        let Ok(mut rows) = self.rows.lock() else {
            return;
        };
        let moved = Moved {
            version: rows.version + 1,
            ..moved
        };
        rows.take(&moved);
        let _ = self.moved.send(Arc::new(moved));
    }
}

/// A task ended when dropped.
struct Ended(tokio::task::JoinHandle<()>);

impl Drop for Ended {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A window asking for every agent's row, until dropped.
struct Asking<'a>(&'a Book);

impl Drop for Asking<'_> {
    fn drop(&mut self) {
        self.0.asking.send_modify(|asking| *asking -= 1);
    }
}

/// Follow every project, and tell each window that connects what needs
/// the person, at once and each time it changes; and every agent's row to
/// each window that asks, followed while any does.
async fn lead(socket: &Path, store: &Path, told: &Path, tell: &watch::Sender<Shared>, here: &Here) {
    let _ = std::fs::remove_file(told);
    let listener = UnixListener::bind(told).ok();
    let _told = listener.as_ref().map(|_| Told(told.to_owned()));
    let book = Arc::new(Book::new());
    let mut hearing = tokio::task::JoinSet::new();
    let following = follow(socket, store, tell);
    tokio::pin!(following);
    let rows = follow_rows(socket, &book);
    tokio::pin!(rows);
    let mine = rows_here(&book, here);
    tokio::pin!(mine);
    let reported = reported_here(&book, here);
    tokio::pin!(reported);
    // What needs the person, written out once each time it changes and
    // that line sent to every window, not written out again for each.
    let mut shared = tell.subscribe();
    let (lines, _) = watch::channel(waiting_line(&shared.borrow_and_update()));
    let writing = async {
        while shared.changed().await.is_ok() {
            let line = waiting_line(&shared.borrow_and_update());
            lines.send_replace(line);
        }
    };
    tokio::pin!(writing);
    loop {
        tokio::select! {
            () = &mut following => return,
            () = &mut rows => return,
            () = &mut mine => return,
            () = &mut reported => return,
            () = &mut writing => return,
            Ok((stream, _)) = async { listener.as_ref().unwrap().accept().await }, if listener.is_some() => {
                hearing.spawn(tell_on(stream, lines.subscribe(), book.clone()));
            }
            Some(_) = hearing.join_next(), if !hearing.is_empty() => {}
        }
    }
}

/// Every agent's row, followed on a connection of its own while any window
/// asks for them ([`Book::asking`]), and let go once none does; ends when
/// the daemon goes.
async fn follow_rows(socket: &Path, book: &Book) {
    let mut asking = book.asking.subscribe();
    loop {
        if asking.wait_for(|asking| *asking > 0).await.is_err() {
            return;
        }
        let woken = Arc::new(Notify::new());
        let Some((client, follower, drain)) =
            standing::follow_apart_open(socket, crate::EVERY_PROJECT, &woken).await
        else {
            return;
        };
        // Ended however this does, dropped with the window's hub included.
        let drain = Ended(drain);
        let followed = async {
            let mut read_at: Option<std::time::Instant> = None;
            loop {
                woken.notified().await;
                // No oftener than `/status` reads its own: what moves
                // meanwhile is read together.
                if let Some(at) = read_at {
                    tokio::time::sleep(crate::STATUS_AGAIN.saturating_sub(at.elapsed())).await;
                }
                let changes = (follower.lock())
                    .map(|follower| follower.take())
                    .unwrap_or_default();
                if let Some(snapshot) = changes.snapshot {
                    book.tell(Moved {
                        all: true,
                        set: snapshot.into_iter().map(Arc::new).collect(),
                        ..Default::default()
                    });
                }
                // Moved since the listing, or since the last of these.
                if !changes.moved.is_empty() {
                    let names: Vec<String> = changes.moved.into_iter().collect();
                    read_at = Some(std::time::Instant::now());
                    let Ok(set) = standing::rows(&client, &names).await else {
                        return;
                    };
                    let listed: HashSet<&str> = set.iter().map(|row| row.name.as_str()).collect();
                    let gone = (names.into_iter())
                        .filter(|name| !listed.contains(name.as_str()))
                        .collect();
                    book.tell(Moved {
                        set: set.into_iter().map(Arc::new).collect(),
                        gone,
                        ..Default::default()
                    });
                }
                if drain.0.is_finished() {
                    return;
                }
            }
        };
        tokio::select! {
            () = followed => return,
            _ = asking.wait_for(|asking| *asking == 0) => {}
        }
        // None asks: the follow is let go, and what it kept.
        drop(drain);
        if let Ok(mut rows) = book.rows.lock() {
            rows.agents.clear();
            rows.whole = false;
        }
    }
}

/// The window that follows asking for every agent's row itself.
async fn rows_here(book: &Book, here: &Here) {
    let mut wanted = here.wanted.clone();
    loop {
        let Ok(ask) = wanted.wait_for(|wish| wish.yes).await.map(|wish| wish.ask) else {
            return std::future::pending().await;
        };
        let (asking, kept, mut moved) = book.ask();
        if let Some(kept) = &kept {
            here.take(kept);
        }
        let mut at = kept.map_or(0, |kept| kept.version);
        loop {
            tokio::select! {
                got = moved.recv() => match got {
                    Ok(moved) if moved.version > at => {
                        at = moved.version;
                        here.take(&moved);
                    }
                    Ok(_) => {}
                    // Too far behind: every row again.
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let all = book.rows.lock().ok().filter(|rows| rows.whole).map(|rows| rows.all());
                        if let Some(all) = all {
                            at = all.version;
                            here.take(&all);
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                },
                _ = wanted.wait_for(|wish| !wish.yes || wish.ask != ask) => break,
            }
        }
        drop(asking);
    }
}

/// The problems reported, to the window that follows itself.
async fn reported_here(book: &Book, here: &Here) {
    let mut reported = book.reported.subscribe();
    loop {
        match reported.recv().await {
            Ok(said) => here.reported((*said).clone()),
            Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => return std::future::pending().await,
        }
    }
}

/// A problem `agent` reported, told to every window of `store` through
/// the one that follows: none, when no window is open. Waits on nothing
/// long: a window that does not answer at once is let go.
pub fn report(store: &Path, agent: &str, fresh: bool) {
    use std::io::{BufRead, Write};
    let (_, told) = beside(store);
    let Ok(stream) = std::os::unix::net::UnixStream::connect(&told) else {
        return;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
    // What needs the person comes first: once it has, the window reads
    // what this says before writing to it again.
    let mut first = String::new();
    if std::io::BufReader::new(&stream)
        .read_line(&mut first)
        .is_err()
    {
        return;
    }
    let line = Line::Reported(Reported {
        agent: agent.to_owned(),
        fresh,
    });
    let line = serde_json::to_string(&line).unwrap_or_default();
    let _ = (&stream).write_all(format!("{line}\n").as_bytes());
}

/// A line to a window that connected.
async fn write_line(write: &mut tokio::net::unix::OwnedWriteHalf, line: &Line) -> bool {
    let line = serde_json::to_string(line).unwrap_or_default();
    write
        .write_all(format!("{line}\n").as_bytes())
        .await
        .is_ok()
}

/// What needs the person as the line a window that connected is told.
fn waiting_line(shared: &Shared) -> Arc<str> {
    let line = serde_json::to_string(&Line::Waiting(shared.clone())).unwrap_or_default();
    format!("{line}\n").into()
}

/// What needs the person, to a window that connected: now, and again each
/// time it changes, one line each ([`waiting_line`]); and every agent's
/// row while it asks.
async fn tell_on(stream: UnixStream, mut shared: watch::Receiver<Arc<str>>, book: Arc<Book>) {
    let (read, mut write) = stream.into_split();
    let mut asks = BufReader::new(read).lines();
    let mut rows: Option<(Asking<'_>, broadcast::Receiver<Arc<Moved>>, u64)> = None;
    let mut reported = book.reported.subscribe();
    let mut told = false;
    loop {
        if !told {
            told = true;
            let line = shared.borrow_and_update().clone();
            if write.write_all(line.as_bytes()).await.is_err() {
                return;
            }
        }
        tokio::select! {
            changed = shared.changed() => match changed {
                Ok(()) => told = false,
                Err(_) => return,
            },
            asked = asks.next_line() => {
                // The window closed.
                let Ok(Some(asked)) = asked else { return };
                // A tool host that kept a problem report: for every window.
                if let Ok(Line::Reported(said)) = serde_json::from_str(&asked) {
                    let _ = book.reported.send(Arc::new(said));
                    continue;
                }
                let Ok(Asked { rows: yes }) = serde_json::from_str(&asked) else { continue };
                match (yes, rows.is_some()) {
                    (true, false) => {
                        let (asking, kept, moved) = book.ask();
                        let at = kept.as_ref().map_or(0, |kept| kept.version);
                        if let Some(kept) = kept
                            && !write_line(&mut write, &Line::Rows(kept)).await
                        {
                            return;
                        }
                        rows = Some((asking, moved, at));
                    }
                    (false, true) => rows = None,
                    _ => {}
                }
            }
            said = reported.recv() => match said {
                Ok(said) => {
                    if !write_line(&mut write, &Line::Reported((*said).clone())).await {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return,
            },
            got = async { rows.as_mut().unwrap().1.recv().await }, if rows.is_some() => {
                let Some((_, _, at)) = &mut rows else { continue };
                let line = match got {
                    Ok(moved) if moved.version > *at => (*moved).clone(),
                    Ok(_) => continue,
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let all = book.rows.lock().ok().filter(|rows| rows.whole).map(|rows| rows.all());
                        match all {
                            Some(all) => all,
                            None => continue,
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                };
                *at = line.version;
                if !write_line(&mut write, &Line::Rows(line)).await {
                    return;
                }
            }
        }
    }
}

/// What the window that follows tells, until it goes; and the window's
/// asks for every agent's row, told to it.
async fn hear(stream: UnixStream, tell: &watch::Sender<Shared>, here: &Here) {
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    let mut wanted = here.wanted.clone();
    wanted.mark_changed();
    let mut asked = Wish::default();
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Ok(Some(line)) = line else { return };
                match serde_json::from_str::<Line>(&line) {
                    Ok(Line::Waiting(mut shared)) => {
                        tell.send_if_modified(|was| {
                            let moved = *was != shared;
                            *was = std::mem::take(&mut shared);
                            moved
                        });
                    }
                    Ok(Line::Rows(moved)) => here.take(&moved),
                    Ok(Line::Reported(said)) => here.reported(said),
                    Err(_) => {}
                }
            }
            changed = wanted.changed() => {
                if changed.is_err() {
                    return;
                }
                let wish = *wanted.borrow_and_update();
                // Let go and asked again before this was seen: let go here
                // too, so every row comes again.
                let again = (asked.yes && wish.yes && asked.ask != wish.ask).then_some(false);
                for rows in again.into_iter().chain([wish.yes]) {
                    let line = serde_json::to_string(&Asked { rows }).unwrap_or_default();
                    if write.write_all(format!("{line}\n").as_bytes()).await.is_err() {
                        return;
                    }
                }
                asked = wish;
            }
        }
    }
}

/// Whether `bot` is an agent of a project: not one of Sonny's own (a
/// leading dot), nor a side chat, which `/status` leaves out too. A side
/// chat is named as `/side` names one, but for the tasks in
/// `named_as_sides`, listed with such a name though no side chat's record.
pub fn other(bot: &str, named_as_sides: &HashSet<String>) -> bool {
    !bot.starts_with('.')
        && bot.contains('.')
        && (crate::side_source(bot).is_none() || named_as_sides.contains(bot))
}

/// Whether `event` makes a copy that expires once idle, as a side chat
/// and the copies that write the sky's haiku and the composer's guess
/// are made: no agent of a project, as `/status` and the fleet count none.
fn copy(event: &Value) -> bool {
    matches!(event["event"].as_str(), Some("created" | "forked"))
        && !event["data"]["expire_ms"].is_null()
}

/// The project `bot` is an agent of: the longest start of its name that
/// names one of `projects`, as a window finds its own, so `shop.web.page`
/// is `shop.web`'s where both projects are; else up to its first dot.
pub fn project_in<'a>(bot: &'a str, projects: &HashMap<String, usize>) -> &'a str {
    (bot.match_indices('.').map(|(at, _)| &bot[..at]).rev())
        .find(|start| projects.contains_key(*start))
        .unwrap_or_else(|| bot.split_once('.').map_or(bot, |(of, _)| of))
}

/// Follow every project, telling what needs the person in `tell`.
async fn follow(socket: &Path, store: &Path, tell: &watch::Sender<Shared>) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64);
    // From now: where things stand comes from the reads below, and an
    // event that lands while they run is applied after them.
    // Where the follow of every agent has reached: its kinds are none of
    // [`NARROW`]'s, so each event of a [`WIDE`] kind is its, in order, while
    // an agent's own follow may run ahead of it.
    let mut wide_from = json!({"since_ms": now});
    let Some((mut client, mut events, mut lanes)) = follow_wide(socket, wide_from.clone()).await
    else {
        return;
    };
    let Some(seeded) = seed(&client, store).await else {
        return;
    };
    let Seeded {
        mut needs,
        mut order,
        mut named_as_sides,
        mut copies,
        running,
        mut closed,
        mut made_by,
    } = seeded;
    // The agents followed narrowly, and whether each has waited since:
    // those that wait now, and those whose turn runs, to its end.
    let mut narrow: HashMap<String, bool> = HashMap::new();
    // Those whose questions are answered in line wait on their line.
    let waiting: Vec<String> = (needs.waiting())
        .chain(needs.answered_in_line())
        .chain(needs.unread().map(String::as_str))
        .map(str::to_owned)
        .collect();
    for (bot, waited) in (waiting.into_iter().map(|bot| (bot, true)))
        .chain(running.into_iter().map(|bot| (bot, false)))
    {
        if narrow.contains_key(&bot) {
            continue;
        }
        let asked = json!({"bot": bot, "since_ms": now, "kinds": NARROW});
        if !lanes.follow(&client, asked).await {
            return;
        }
        narrow.insert(bot, waited);
    }
    // The agents closed (those holding a call when the follow started,
    // then those it hears close): done, so a question of theirs is set
    // aside once their turn ends, until a message opens them again. A call
    // one holds for the person waits on them all the same.
    tell_waiting(&needs, &order, &made_by, tell);
    // At most one repair in flight. Dropping this follow cancels it.
    let mut repairing = tokio::task::JoinSet::new();
    loop {
        // The next event in the order of the cursors, once every follow
        // that still replays has passed it.
        let Some(event) = lanes.next() else {
            tokio::select! {
                event = events.recv() => {
                    let Some(event) = event else { return; };
                    lanes.heard(event);
                }
                () = needs.retry_due(), if repairing.is_empty() => {
                    let bots = needs.retrying();
                    let client = client.clone();
                    repairing.spawn(async move {
                        let pattern = match bots.len() {
                            1 => bots.keys().next().unwrap().as_str(),
                            _ => "*.*",
                        };
                        let reads = needs::scan_all(&client, pattern, |bot| bots.contains_key(bot)).await;
                        (bots, reads)
                    });
                }
                result = repairing.join_next(), if !repairing.is_empty() => {
                    let Some(Ok((bots, mut reads))) = result else { return; };
                    for (bot, started) in bots {
                        let read = reads.as_mut().and_then(|reads| reads.take(&bot));
                        needs.repair(&bot, started, read, closed.contains(&bot));
                    }
                    tell_waiting(&needs, &order, &made_by, tell);
                }
            }
            continue;
        };
        let cursor = event["cursor"].clone();
        if (event["event"].as_str()).is_some_and(|kind| WIDE.contains(&kind)) {
            wide_from = json!({"after": cursor});
        }
        let Some(bot) = event["bot"].as_str() else {
            continue;
        };
        let bot = bot.to_owned();
        // A copy made to expire is no project's from its making on.
        if copy(&event) {
            copies.insert(bot.clone());
        } else if matches!(event["event"].as_str(), Some("created" | "forked")) {
            copies.remove(&bot);
            if crate::side_source(&bot).is_some() {
                named_as_sides.insert(bot.clone());
            }
        }
        let ours = other(&bot, &named_as_sides) && !copies.contains(&bot);
        let mut maker_gone = false;
        match event["event"].as_str() {
            // A creation can follow a gap in which a live-only deletion
            // was missed. Do not keep telling that name its old children.
            Some("created" | "forked") => {
                maker_gone = made_by.created(&bot, &event["data"], &order);
                if event["event"] == "created" {
                    if maker_gone {
                        tell_waiting(&needs, &order, &made_by, tell);
                    }
                    continue;
                }
            }
            Some("closed") => _ = closed.insert(bot.clone()),
            // Gone for good: what it made is its first lead's ([`above`]).
            Some("deleted") => {
                closed.remove(&bot);
                if let Some(id) = event["bot_id"].as_i64() {
                    maker_gone = made_by.gone(&bot, id);
                }
                copies.remove(&bot);
                named_as_sides.remove(&bot);
            }
            // A wait from an agent closed waits all the same: the daemon
            // holds the call for the person, and their answer runs it, as
            // a question waits while the turn that closed it runs on. A
            // message may have opened it again since: it is done no more.
            _ if ours && closed.contains(&bot) && waits_from(&event) => {
                if let Ok(rows) = standing::rows(&client, std::slice::from_ref(&bot)).await
                    && rows.iter().any(|row| row.name == bot && !row.closed)
                {
                    closed.remove(&bot);
                }
            }
            _ => {}
        }
        if !ours {
            if maker_gone {
                tell_waiting(&needs, &order, &made_by, tell);
            }
            continue;
        }
        // A lead the start did not list: its project is placed after the
        // others, so its agents are told as its own.
        if ours
            && crate::project::is_lead(&bot)
            && let Some(project) = crate::project::lead_project(&bot)
            && !order.contains_key(project)
        {
            order.insert(project.to_owned(), order.len());
        }
        // A fork made: any question open in the history it keeps.
        let mut read = false;
        let mut forked = false;
        if ours && event["event"] == "forked" {
            let stirred = needs.stirred(&bot);
            if let Some(seen) = needs::scan(&client, &bot).await
                && needs.stirred(&bot) == stirred
            {
                // One whose inherited question is answered in line is
                // followed too: the answer may yet be taken back.
                forked =
                    needs.read(&bot, &seen, closed.contains(&bot), false) || needs.answering(&bot);
                read = forked;
            } else {
                needs.failed(&bot);
                forked = true;
                read = true;
            }
        }
        // A call held for the person, or a question asked or kept: its
        // calls and its turn's end from here on, to see it let go,
        // answered or over.
        if !narrow.contains_key(&bot) && (waits_from(&event) || forked) {
            let asked = json!({"bot": bot, "after": cursor, "kinds": NARROW});
            if !lanes.follow(&client, asked).await {
                return;
            }
            narrow.insert(bot.clone(), forked);
        }
        // A turn ending that would let go a step of a call lifted before
        // the follow started: what the daemon holds of it, read again.
        let again = ours
            && event["event"] == "turn_finished"
            && (event["turn"].as_i64()).is_some_and(|turn| needs.ends_steps_of_unseen(&bot, turn));
        // Whether it waits changed, or which of its calls are held, or its
        // question: each is told.
        let (held, asked) = (needs.held_by(&bot), needs.version());
        let mut changed = needs.event(&event) || maker_gone;
        if again && let Ok(listed) = needs::listing(&client, Some(&bot)).await {
            let was = needs.waits(&bot);
            needs.held(listed, |of| of == bot);
            changed |= was != needs.waits(&bot);
        }
        changed |= ours && (held != needs.held_by(&bot) || asked != needs.version());
        // Closed, it is done: its question is set aside, as `/status`
        // files it under Done. A call it holds still waits on the person.
        if ours && event["event"] == "closed" {
            changed |= needs.done(&bot);
        }
        // A turn that may have asked or answered, read once it ends, or an
        // answer or close related apart from one.
        for (due, turn) in needs.due() {
            let stirred = needs.stirred(&due);
            let Some(seen) = needs::scan(&client, &due).await else {
                needs.failed(&due);
                read = true;
                if !narrow.contains_key(&due) {
                    let asked = json!({"bot": due, "after": cursor, "kinds": NARROW});
                    if !lanes.follow(&client, asked).await {
                        return;
                    }
                    narrow.insert(due.clone(), true);
                }
                continue;
            };
            // An event since changed its question: read again.
            if needs.stirred(&due) != stirred {
                needs.again(&due, turn);
                continue;
            }
            needs.read(&due, &seen, closed.contains(&due), false);
            read = true;
            // A question found by reading, as one a backfill put: its line
            // from here on, to see it answered.
            if needs.waits(&due) && !narrow.contains_key(&due) {
                let asked = json!({"bot": due, "after": cursor, "kinds": NARROW});
                if !lanes.follow(&client, asked).await {
                    return;
                }
                narrow.insert(due.clone(), true);
            }
        }
        if changed || read {
            tell_waiting(&needs, &order, &made_by, tell);
        }
        if let Some(waited) = narrow.get_mut(&bot) {
            *waited |= needs.waits(&bot) || event["event"] == "turn_finished";
        }
        // None followed narrowly waits, runs any more or is to be
        // read at its turn's end: their events are no longer wanted, and
        // the daemon has no unfollow. A new connection follows every agent
        // on from where its follow had reached, with nothing read again,
        // once every event heard is applied.
        if repairing.is_empty()
            && needs.unread().next().is_none()
            && lanes.is_empty()
            && done_with(&narrow, &needs)
        {
            drop((client, events));
            let Some(again) = follow_wide(socket, wide_from.clone()).await else {
                return;
            };
            (client, events, lanes) = again;
            narrow.clear();
        }
    }
}

/// Whether none of the agents followed narrowly is wanted any more: each
/// has waited or run to its turn's end, and none waits now, is to be read
/// when its turn ends (the person's words went past its question).
fn done_with(narrow: &HashMap<String, bool>, needs: &needs::Needs) -> bool {
    !narrow.is_empty()
        && (narrow.iter()).all(|(bot, waited)| {
            *waited && !needs.waits(bot) && !needs.answering(bot) && !needs.unsure(bot)
        })
}

/// A connection of its own following every agent for [`WIDE`], from
/// `from` (`since_ms` or `after`).
async fn follow_wide(
    socket: &std::path::Path,
    from: Value,
) -> Option<(Arc<Client>, agent_client::Events, Lanes)> {
    let (client, events) = Client::connect(socket).await.ok()?;
    let mut asked = json!({"bot": "*.*", "kinds": WIDE});
    if let (Some(asked), Some(from)) = (asked.as_object_mut(), from.as_object()) {
        asked.extend(from.clone());
    }
    let mut lanes = Lanes::default();
    lanes
        .follow(&client, asked)
        .await
        .then_some((client, events, lanes))
}

/// The events of every follow on one connection, given back in the order
/// of their cursors. The daemon replays each follow on a task of its own
/// until it sends `follow_live`, so while any replays, one follow's events
/// can come ahead of another's older ones: an agent's call ending and its
/// turn's end, on its own follow, before the approval that held the call,
/// on the follow of every agent. Each follow replays in order, so an event
/// is given once every follow still replaying has passed its cursor. Once
/// every follow is live, the daemon publishes in order and each event is
/// given as it comes.
#[derive(Default)]
struct Lanes {
    /// Each follow still replaying, by what it follows (an agent's name or
    /// `*.*`), with the newest cursor it gave.
    replaying: HashMap<String, i64>,
    /// The events heard and not yet given, by cursor.
    held: BTreeMap<i64, Vec<Value>>,
    /// Those given as they came: with no cursor, or heard once every
    /// follow was live with nothing held.
    loose: VecDeque<Value>,
}

impl Lanes {
    /// Follow as `asked`, replaying from the cursor the daemon answers.
    async fn follow(&mut self, client: &Client, asked: Value) -> bool {
        let Some(of) = asked["bot"].as_str().map(str::to_owned) else {
            return false;
        };
        let from = asked["after"].as_i64().unwrap_or(0);
        let Ok(answer) = client.request("follow", asked).await else {
            return false;
        };
        self.replaying
            .insert(of, answer["after"].as_i64().unwrap_or(from));
        true
    }

    /// An event as it came: kept to be given in order. A follow's
    /// `follow_live` says it replays no more.
    fn heard(&mut self, event: Value) {
        let of = (event["following"].as_str()).or(event["bot"].as_str());
        if event["event"] == "follow_live" {
            if let Some(of) = of {
                self.replaying.remove(of);
            }
            return;
        }
        // Every follow live and nothing held: as it comes, in the order
        // the daemon published it.
        let cursor = event["cursor"].as_i64();
        let Some(cursor) = cursor.filter(|_| !self.replaying.is_empty() || !self.held.is_empty())
        else {
            self.loose.push_back(event);
            return;
        };
        if let Some(reached) = of.and_then(|of| self.replaying.get_mut(of)) {
            *reached = (*reached).max(cursor);
        }
        self.held.entry(cursor).or_default().push(event);
    }

    /// The next event to apply: the oldest held, once no follow still
    /// replaying can give an older one.
    fn next(&mut self) -> Option<Value> {
        if let Some(event) = self.loose.pop_front() {
            return Some(event);
        }
        let passed = self.replaying.values().copied().min().unwrap_or(i64::MAX);
        let mut oldest = self.held.first_entry()?;
        if *oldest.key() > passed {
            return None;
        }
        let event = oldest.get_mut().remove(0);
        if oldest.get().is_empty() {
            oldest.remove();
        }
        Some(event)
    }

    /// Whether every event heard was given.
    fn is_empty(&self) -> bool {
        self.held.is_empty() && self.loose.is_empty()
    }
}

/// Where things stood when the follow began.
struct Seeded {
    needs: needs::Needs,
    /// Each project's place in **Projects**, by name.
    order: HashMap<String, usize>,
    /// The tasks listed with a side chat's name that are not side chats.
    named_as_sides: HashSet<String>,
    /// The copies listed that expire ([`copy`]): no project's agents.
    copies: HashSet<String>,
    /// The agents whose turn ran, read again once it ends.
    running: Vec<String>,
    /// The agents closed that hold a call for the person, or whose turn
    /// runs: done once it ends, so a question of theirs is set aside.
    closed: HashSet<String>,
    /// Who made each agent listed.
    made_by: Makers,
}

/// Only the name, identity and maker link survive a page for most agents.
/// A maker can sort either side of its child. Resolve the links only after
/// the last page, by the ID the daemon checked at creation, so a reused
/// name cannot inherit the former agent's children.
#[derive(Default)]
struct Lineage {
    names: HashMap<i64, String>,
    links: Vec<(i64, i64)>,
}

impl Lineage {
    fn take(&mut self, bot: standing::Agent) {
        if let Some(id) = bot.bot_id {
            self.names.insert(id, bot.name);
            if let Some(by) = bot.created_by_id {
                self.links.push((id, by));
            }
        }
    }

    fn resolve(self, order: &HashMap<String, usize>) -> Makers {
        let mut makers = Makers::default();
        for (id, by) in self.links {
            if let Some(maker) = self.names.get(&by) {
                makers.made(&self.names[&id], id, maker, by, order);
            }
        }
        makers
    }
}

/// The fields of a project's lead used to place it in Projects.
struct Lead {
    name: String,
    id: Option<i64>,
    workspace: Option<String>,
    title: Option<String>,
}

/// The calls held for the person and each open agent's questions. Keep
/// only what the later reads need, not the fleet's full listing. Closed
/// agents can still connect a worker to its lead or resume without a
/// creation event, so they contribute to lineage and project order too.
async fn seed(client: &Client, store: &Path) -> Option<Seeded> {
    let mut needs = needs::Needs::default();
    let held = needs::listing(client, None).await.ok()?;
    let mut missing: HashSet<String> = held
        .iter()
        .filter(|call| !call.bot.starts_with('.') && call.bot.contains('.'))
        .map(|call| call.bot.clone())
        .collect();
    let mut closed = HashSet::new();
    let mut leads = Vec::new();
    let mut lineage = Lineage::default();
    let mut named_as_sides = HashSet::new();
    let mut copies = HashSet::new();
    let mut wanted = Vec::new();
    let ask = json!({"name": "*.*", "limit": 256});
    standing::pages(client, ask, |page| {
        for mut bot in page {
            if missing.remove(&bot.name) && bot.closed {
                closed.insert(bot.name.clone());
            }
            if bot.expire_ms.is_some() {
                copies.insert(bot.name.clone());
            } else {
                if crate::side_source(&bot.name).is_some() {
                    named_as_sides.insert(bot.name.clone());
                }
                if crate::project::is_lead(&bot.name)
                    && bot.maker().is_empty()
                    && !crate::project::is_internal(&bot.name)
                {
                    leads.push(Lead {
                        name: bot.name.clone(),
                        id: bot.bot_id,
                        workspace: bot.workspace.take(),
                        title: bot.metadata.take().and_then(|kept| kept.title),
                    });
                }
                if !bot.closed && bot.head.is_some() && other(&bot.name, &named_as_sides) {
                    wanted.push((bot.name.clone(), bot.running_turn.is_some()));
                }
            }
            lineage.take(bot);
        }
    })
    .await
    .ok()?;
    // The maker is immutable for a listed incarnation, closed or not.
    // Only go back for holders the walk missed.
    // Resolve side-looking tasks before filtering the approvals.
    let missing: Vec<_> = missing.into_iter().collect();
    for names in missing.chunks(256) {
        let ask = json!({"names": names, "limit": 256});
        standing::pages(client, ask, |page| {
            for bot in page {
                if bot.expire_ms.is_some() {
                    copies.insert(bot.name.clone());
                } else if crate::side_source(&bot.name).is_some() {
                    named_as_sides.insert(bot.name.clone());
                }
                lineage.take(bot);
            }
        })
        .await
        .ok()?;
    }
    closed.extend(missing);
    let theirs = |bot: &str| other(bot, &named_as_sides) && !copies.contains(bot);
    closed.retain(|bot| theirs(bot));
    needs.held(held, theirs);
    // Rows can close even while we walk; keep the separate active read.
    let active = json!({"name": "*.*", "active": true, "limit": 256});
    standing::pages(client, active, |page| {
        closed.extend(
            page.into_iter()
                .filter(|row| row.closed)
                .map(|row| row.name),
        );
    })
    .await
    .ok()?;
    let order = in_order(store, leads);
    let made_by = lineage.resolve(&order);
    // The headed open agents, still in name order from the listing.
    let read = |name: &str| {
        wanted
            .binary_search_by(|(bot, _)| bot.as_str().cmp(name))
            .is_ok()
    };
    let mut reads = if wanted.is_empty() {
        needs::Batch::default()
    } else {
        needs::scan_all(client, "*.*", read).await?
    };
    let mut running = Vec::new();
    for (name, runs) in wanted {
        match reads.take(&name) {
            Some(read) if !read.asks.is_empty() => needs.seen(&name, read, false, runs),
            Some(_) => {}
            None => needs.failed(&name),
        }
        if runs {
            needs.read_at_end(&name);
            running.push(name);
        }
    }
    Some(Seeded {
        needs,
        order,
        named_as_sides,
        copies,
        running,
        closed,
        made_by,
    })
}

/// Whether `event` holds a call for the person, or asks a question (the
/// ask tool's call starting): after it, the agent's calls ending say when
/// it no longer waits.
fn waits_from(event: &Value) -> bool {
    match event["event"].as_str() {
        Some("approval_asked") => true,
        Some("approval_requested") => {
            (event["data"]["calls"].as_array().into_iter().flatten()).any(needs::person_call)
        }
        Some("tool_started") => {
            event["data"]["name"] == crate::asks::TOOL
                && !crate::asks::lists_started(&event["data"])
        }
        _ => false,
    }
}

/// Each project's place in the order **Projects** lists them, by its
/// name, from its lead's listing and title.
fn in_order(store: &Path, leads: Vec<Lead>) -> HashMap<String, usize> {
    let mut titles = crate::title::Titles::read(store);
    let projects = leads
        .into_iter()
        .map(|lead| crate::projects::Project {
            name: crate::project::lead_project(&lead.name)
                .unwrap_or("")
                .to_owned(),
            title: (titles.named(
                &lead.name,
                lead.id,
                lead.workspace.as_deref(),
                lead.title.as_deref(),
            ))
            .unwrap_or_default(),
            folder: lead.workspace.unwrap_or_default(),
            lead: lead.name,
            ..Default::default()
        })
        .collect();
    let mut order = HashMap::new();
    for lead in crate::projects::order(projects, 0) {
        if let Some(name) = crate::project::lead_project(&lead) {
            let next = order.len();
            order.entry(name.to_owned()).or_insert(next);
        }
    }
    order
}

/// Every project's agents waiting on the person, in the order
/// **Projects** lists their projects (one made since, after), each with
/// the agents above it, and the questions open, told to the windows when
/// they changed.
fn tell_waiting(
    needs: &needs::Needs,
    order: &HashMap<String, usize>,
    made_by: &Makers,
    tell: &watch::Sender<Shared>,
) {
    let mut agents: Vec<(usize, String, String)> = (needs.waiting())
        .map(|bot| {
            let project = project_in(bot, order);
            let place = order.get(project).copied().unwrap_or(usize::MAX);
            (place, project.to_owned(), bot.to_owned())
        })
        .collect();
    agents.sort();
    let above = (agents.iter())
        .map(|(_, _, bot)| (bot.clone(), above(bot, made_by, order)))
        .collect();
    let mut asks: BTreeMap<String, Vec<crate::asks::Ask>> = BTreeMap::new();
    for (bot, ask) in needs.asks() {
        asks.entry(bot.to_owned()).or_default().push(ask.clone());
    }
    let calls = (needs.calls())
        .map(|(bot, turn, call)| (bot.to_owned(), turn, call.to_owned()))
        .collect();
    let shared = Shared {
        order: order.clone(),
        unread: needs.unread().cloned().collect(),
        agents,
        above,
        asks,
        calls,
    };
    if *tell.borrow() == shared {
        return;
    }
    tell.send_replace(shared);
}

/// Only non-default links survive the seed. Store a maker's name once,
/// by incarnation. Deleting it invalidates all links to it at once.
#[derive(Default)]
struct Makers {
    by: HashMap<Box<str>, Link>,
    names: HashMap<Arc<str>, i64>,
}

struct Link {
    id: i64,
    by: Arc<str>,
    maker: i64,
}

impl Makers {
    fn made(
        &mut self,
        bot: &str,
        id: i64,
        by: &str,
        maker: i64,
        projects: &HashMap<String, usize>,
    ) {
        let first_lead = !crate::project::is_lead(bot)
            && by.strip_suffix(".lead") == Some(project_in(bot, projects));
        if first_lead {
            self.by.remove(bot);
            return;
        }
        let by = match self.names.get_key_value(by) {
            Some((name, _)) => name.clone(),
            None => {
                let name: Arc<str> = by.into();
                self.names.insert(name.clone(), maker);
                name
            }
        };
        self.by.insert(bot.into(), Link { id, by, maker });
    }

    /// A creation or fork. Whether it invalidated links to a former
    /// agent of the same name, even when that agent's deletion was missed.
    fn created(&mut self, bot: &str, data: &Value, projects: &HashMap<String, usize>) -> bool {
        let Some(id) = data["bot_id"].as_i64() else {
            return false;
        };
        let replaced = self.names.get(bot).is_some_and(|known| *known != id);
        if replaced {
            self.names.remove(bot);
        }
        if let (Some(by), Some(maker)) =
            (data["created_by"].as_str(), data["created_by_id"].as_i64())
        {
            self.made(bot, id, by, maker, projects);
        } else {
            self.by.remove(bot);
        }
        replaced
    }

    fn gone(&mut self, bot: &str, id: i64) -> bool {
        if self.by.get(bot).is_some_and(|child| child.id == id) {
            self.by.remove(bot);
        }
        self.names.get(bot) == Some(&id) && self.names.remove(bot).is_some()
    }

    fn of(&self, bot: &str) -> Option<&str> {
        let link = self.by.get(bot)?;
        (self.names.get(&link.by) == Some(&link.maker)).then_some(link.by.as_ref())
    }
}

/// How many agents above one are walked at most: a chain of makers is
/// short, and this only stops a ring.
const MOST_ABOVE: usize = 64;

/// The agents above `bot`, nearest first: the agent that made it, the one
/// that made that, and so on, through leads, to a lead no agent made. One
/// no agent made that is no lead is its project's first lead's, as
/// `/status` counts it (and so is one whose maker is gone): that lead is
/// above it, and whatever is above that lead.
fn above(bot: &str, made_by: &Makers, projects: &HashMap<String, usize>) -> Vec<String> {
    let mut chain: Vec<String> = Vec::new();
    let mut at = bot.to_owned();
    while chain.len() < MOST_ABOVE {
        let next = match made_by.of(&at) {
            Some(by) => by.to_owned(),
            None if !crate::project::is_lead(&at) => format!("{}.lead", project_in(&at, projects)),
            None => break,
        };
        if next == bot || chain.contains(&next) {
            break;
        }
        chain.push(next.clone());
        at = next;
    }
    chain
}

/// Every agent that needs the person, in the order `alt+n` goes round
/// them from the window's project: `local`, those its window counts, and
/// `elsewhere`'s, each by its project's place in **Projects**, from the
/// window's own around to the one before it; in each project its lead
/// first, then by name. The same round from every agent of every project, so
/// `alt+n` reaches each.
pub fn round<'a>(local: &'a [(usize, String)], elsewhere: &'a Waiting) -> Vec<&'a str> {
    let here = elsewhere.here;
    let mut all: Vec<(bool, usize, bool, &str)> = (local.iter())
        .map(|(place, bot)| (*place, bot.as_str()))
        .chain((elsewhere.agents.iter()).map(|(place, bot)| (*place, bot.as_str())))
        .map(|(place, bot)| (place < here, place, !crate::project::is_lead(bot), bot))
        .collect();
    all.sort();
    let mut seen = HashSet::new();
    (all.into_iter())
        .map(|(_, _, _, bot)| bot)
        .filter(|bot| seen.insert(*bot))
        .collect()
}

/// Where `alt+n` goes from `here`: the next of `waiting` ([`round`]),
/// around the end, and the first from one not in it.
pub fn next<'a>(waiting: &[&'a str], here: &str) -> Option<&'a str> {
    let first = waiting.first()?;
    Some(match waiting.iter().position(|bot| *bot == here) {
        Some(at) => waiting[(at + 1) % waiting.len()],
        None => first,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn other_projects_are_every_project_but_this_one_and_not_sonnys_own() {
        let projects: HashMap<String, usize> =
            [("tally", 0), ("site", 1), ("shop", 2), ("shop.web", 3)]
                .map(|(name, at)| (name.to_owned(), at))
                .into();
        let sides: HashSet<String> = ["site.side-feed".to_owned()].into();
        // Every window's: what its own project holds is left out below.
        let other = |bot| other(bot, &sides);
        assert!(other("site.lead"));
        assert!(other("books.fix"));
        assert!(!other(".sky.lead"));
        // A side chat is left out, as `/status` leaves it.
        assert!(!other("site.lead.side-1a2b"));
        // A task named like one, which its record says it is not.
        assert!(other("site.side-feed"));
        // A project named with a dot is its own, not the one it starts with.
        let waiting = [
            "tally.readme",
            "shop.web.lead",
            "shop.web.page",
            "shop.webby",
            "shop.fix",
        ];
        let shared = Shared {
            order: projects.clone(),
            agents: (waiting.iter())
                .map(|bot| {
                    let project = project_in(bot, &projects);
                    (projects[project], project.to_owned(), (*bot).to_owned())
                })
                .collect(),
            ..Default::default()
        };
        let outside = |project: &str| -> Vec<String> {
            (shared.outside(project).agents.into_iter())
                .map(|(_, bot)| bot)
                .collect()
        };
        assert_eq!(
            outside("shop"),
            ["tally.readme", "shop.web.lead", "shop.web.page"]
        );
        assert_eq!(
            outside("tally"),
            ["shop.web.lead", "shop.web.page", "shop.webby", "shop.fix"]
        );
        assert_eq!(
            outside("shop.web"),
            ["tally.readme", "shop.webby", "shop.fix"]
        );
        assert_eq!(shared.outside("shop.web").here, 3);
        assert_eq!(project_in("shop.web.page", &projects), "shop.web");
        assert_eq!(project_in("new.lead", &projects), "new");
    }

    /// A question goes up the makers to a lead no agent made: through
    /// leads, through one gone, and from one no agent made to its project's
    /// first lead; a ring stops where it closes.
    #[test]
    fn the_agents_above_one_are_its_makers_up_to_the_top() {
        let projects: HashMap<String, usize> = [("shop", 0), ("shop.web", 1), ("top", 2)]
            .map(|(name, at)| (name.to_owned(), at))
            .into();
        let mut made_by = Makers::default();
        for (bot, id, by, maker) in [
            ("shop.lead", 2, "top.lead", 1),
            ("shop.fix", 3, "shop.lead", 2),
            ("shop.fix.tests", 4, "shop.fix", 3),
            ("shop.orphan", 5, "shop.gone", 6),
            ("shop.ring", 7, "shop.loop", 8),
            ("shop.loop", 8, "shop.ring", 7),
        ] {
            made_by.made(bot, id, by, maker, &projects);
        }
        // Made again by no agent, and one gone for good: its first lead's.
        made_by.made("shop.again", 9, "shop.fix", 3, &projects);
        made_by.created("shop.again", &json!({"bot_id":10}), &projects);
        made_by.made("shop.deleted", 11, "shop.fix", 3, &projects);
        made_by.gone("shop.deleted", 11);
        // Made by its project's first lead, as most are: found without
        // being kept.
        made_by.made("shop.plain", 12, "shop.lead", 2, &projects);
        made_by.made("shop.web.page", 13, "shop.web.lead", 14, &projects);
        assert_eq!(made_by.by.len(), 5);
        assert_eq!(made_by.names.len(), 5);
        assert_eq!(
            above("shop.plain", &made_by, &projects),
            ["shop.lead", "top.lead"]
        );
        let above = |bot| above(bot, &made_by, &projects);
        assert_eq!(above("shop.again"), ["shop.lead", "top.lead"]);
        assert_eq!(above("shop.deleted"), ["shop.lead", "top.lead"]);
        assert_eq!(
            above("shop.fix.tests"),
            ["shop.fix", "shop.lead", "top.lead"]
        );
        assert_eq!(above("shop.lead"), ["top.lead"]);
        assert!(above("top.lead").is_empty());
        // Made by no agent: its project's first lead's, and what is above it.
        assert_eq!(above("shop.own"), ["shop.lead", "top.lead"]);
        assert_eq!(above("shop.web.page"), ["shop.web.lead"]);
        // Its maker gone, and one made since the follow listed (none).
        assert_eq!(above("shop.orphan"), ["shop.gone", "shop.lead", "top.lead"]);
        assert_eq!(above("shop.new"), ["shop.lead", "top.lead"]);
        assert_eq!(above("shop.ring"), ["shop.loop"]);
    }

    #[test]
    fn a_replacement_does_not_inherit_children_or_lose_its_own_maker_to_an_old_delete() {
        let order = HashMap::new();
        let mut makers = Makers::default();
        makers.made("shop.child", 4, "shop.manager", 3, &order);
        makers.made("shop.manager", 3, "home.lead", 1, &order);
        assert!(makers.gone("shop.manager", 3));
        makers.created(
            "shop.manager",
            &json!({"bot_id":5,"created_by":"else.lead","created_by_id":6}),
            &order,
        );
        makers.gone("shop.manager", 3);
        assert_eq!(above("shop.manager", &makers, &order), ["else.lead"]);
        assert_eq!(above("shop.child", &makers, &order), ["shop.lead"]);
    }

    /// A window shows the questions of every agent below its own, and of
    /// every agent below the leads it follows, never its own.
    #[test]
    fn a_window_shows_every_question_below_it() {
        let ask = |question: &str| crate::asks::Ask {
            id: format!("ask:1/{question}"),
            question: question.into(),
            why: String::new(),
            options: Vec::new(),
            recommended: None,
            unanswered: None,
            deadline: None,
            covers: None,
            task: None,
            node: None,
        };
        let chain = |bots: &[&str]| bots.iter().map(|bot| (*bot).to_owned()).collect();
        let shared = Shared {
            above: [
                (
                    "shop.fix.tests".to_owned(),
                    chain(&["shop.fix", "shop.lead", "top.lead"]),
                ),
                ("shop.fix".to_owned(), chain(&["shop.lead", "top.lead"])),
                ("calc.add".to_owned(), chain(&["calc.lead"])),
                ("calc.lead".to_owned(), Vec::new()),
                ("top.lead".to_owned(), Vec::new()),
            ]
            .into(),
            asks: [
                ("shop.fix.tests".to_owned(), vec![ask("Which suite?")]),
                ("shop.fix".to_owned(), vec![ask("Which fix?")]),
                ("calc.add".to_owned(), vec![ask("Round?")]),
                (
                    "calc.lead".to_owned(),
                    vec![ask("Which release?"), ask("Tag it?")],
                ),
                ("top.lead".to_owned(), vec![ask("Own?")]),
            ]
            .into(),
            ..Default::default()
        };
        let below = |window: &str, follows: &[String]| -> Vec<String> {
            (shared.below(window, follows))
                .map(|(bot, _)| bot.to_owned())
                .collect()
        };
        assert_eq!(below("top.lead", &[]), ["shop.fix", "shop.fix.tests"]);
        assert_eq!(below("shop.lead", &[]), ["shop.fix", "shop.fix.tests"]);
        assert_eq!(below("shop.fix", &[]), ["shop.fix.tests"]);
        assert!(below("shop.fix.tests", &[]).is_empty());
        // A lead followed: its own questions too, every one, and its
        // tasks'.
        let calc = ["calc.lead".to_owned()];
        let questions: Vec<&str> = (shared.below("top.lead", &calc))
            .map(|(_, ask)| ask.question.as_str())
            .collect();
        assert_eq!(
            questions,
            [
                "Round?",
                "Which release?",
                "Tag it?",
                "Which fix?",
                "Which suite?"
            ]
        );
        assert_eq!(below("calc.lead", &[]), ["calc.add"]);
        assert!(shared.is_below("calc.add", "top.lead", &["calc.lead".to_owned()]));
        assert!(!shared.is_below("top.lead", "top.lead", &[]));
        // The follow tells every question an agent has open, oldest first.
        let mut needs = needs::Needs::default();
        needs.asked("calc.lead", vec![ask("Which release?"), ask("Tag it?")]);
        let (tell, told) = watch::channel(Shared::default());
        tell_waiting(&needs, &HashMap::new(), &Makers::default(), &tell);
        let told = told.borrow();
        assert_eq!(told.asks.len(), 1);
        assert_eq!(told.asks["calc.lead"], shared.asks["calc.lead"]);
    }

    /// The socket the others hear on fits a Unix socket's address, however
    /// long the store's path.
    #[test]
    fn the_shared_socket_fits_beside_a_long_store() {
        let short = std::env::temp_dir().join("s/state.sqlite");
        let (lock, told) = beside(&short);
        assert!(
            lock.to_string_lossy()
                .ends_with("state.sqlite.open-asks.lock")
        );
        assert!(
            told.to_string_lossy()
                .ends_with("state.sqlite.open-asks.sock")
        );
        let long = std::env::temp_dir()
            .join("a".repeat(120))
            .join("state.sqlite");
        let (lock, told) = beside(&long);
        assert!(
            lock.to_string_lossy()
                .ends_with("state.sqlite.open-asks.lock")
        );
        assert!(
            std::os::unix::net::SocketAddr::from_pathname(&told).is_ok(),
            "{told:?}"
        );
    }

    #[tokio::test]
    async fn projects_keeps_the_idle_agents_question_across_row_round_trips() {
        // The daemon omits the time or gives null while open. One
        // agent closed while its turn was still running.
        let snapshot = json!({"all": true, "set": [
            {"name": "shop.lead", "bot_id": 1, "closed_ms": null,
                "last": {"turn": 1, "status": "completed"}},
            {"name": "shop.ask", "bot_id": 2, "created_by": "shop.lead",
                "last": {"turn": 2, "status": "completed"}},
            {"name": "shop.busy", "bot_id": 3, "created_by": "shop.lead", "running_turn": 3},
            {"name": "shop.closing", "bot_id": 4, "created_by": "shop.lead",
                "running_turn": 4, "closed_ms": 42},
            {"name": "shop.done", "bot_id": 5, "created_by": "shop.lead", "closed_ms": 0}
        ]});
        let mut rows = Rows::default();
        rows.take(&serde_json::from_value(snapshot).unwrap());
        for _ in 0..2 {
            let line = serde_json::to_string(&Line::Rows(rows.all())).unwrap();
            let Line::Rows(moved) = serde_json::from_str(&line).unwrap() else {
                panic!("expected rows");
            };
            rows.take(&moved);
            assert!(!rows.agents["shop.lead"].closed);
            assert!(!rows.agents["shop.ask"].closed);
            assert!(!rows.agents["shop.busy"].closed);
            assert!(rows.agents["shop.closing"].closed);
            assert!(rows.agents["shop.done"].closed);
        }

        // Projects combines those rows with the questions the other
        // follow supplies. Done would hide the open question.
        let (root, dir) = crate::testing::fixture();
        std::fs::create_dir(&dir).unwrap();
        let client = crate::tests::daemon_answering(|_| json!({})).await;
        let ask = crate::asks::call(&crate::asks::id(2, "ask"), &json!({"question": "Ship?"}));
        let waiting = Questions::from([("shop.ask".into(), vec![ask.unwrap()])]);
        let mut state = crate::ProjectsState::default();
        let listed: Vec<_> = rows.agents.into_values().collect();
        let (found, whole) = crate::read_projects(
            &client,
            &dir.join("state.sqlite"),
            &listed,
            "other.lead",
            &[],
            &[],
            &waiting,
            &[],
            &mut state,
        )
        .await
        .unwrap();
        assert!(whole);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].state, crate::status::NEEDS_YOU);
        let counts = found[0].counts;
        assert_eq!(counts.needs_you, 1);
        assert_eq!(counts.idle, 1);
        assert_eq!(counts.working, 2);
        assert_eq!(counts.done, 1);
        if let Some(writing) = state.writing.take() {
            writing.await.unwrap();
        }
        crate::testing::cleaned(root, &dir);
    }

    /// Every agent's row is followed only while a window asks for them: a
    /// window that hears the one that follows gets every row, then only
    /// the rows that moved, and once none asks the follow is let go; the
    /// window that follows asks for them the same way.
    #[tokio::test]
    async fn every_agents_row_is_followed_once_for_the_windows_that_ask_and_only_while_they_do() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let dir = std::env::temp_dir().join(format!("hub-rows-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("agent.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        // The rows' follows asked, the rows' connections gone, and the
        // events to send the rows' follow.
        let follows = Arc::new(std::sync::Mutex::new(0));
        let ended = Arc::new(std::sync::Mutex::new(0));
        let to_rows: Arc<std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedSender<Value>>>> =
            Default::default();
        let heads = Arc::new(std::sync::Mutex::new(HashMap::from([
            ("site.lead".to_owned(), 1),
            ("tally.lead".to_owned(), 1),
        ])));
        {
            let (follows, ended, to_rows, heads) = (
                follows.clone(),
                ended.clone(),
                to_rows.clone(),
                heads.clone(),
            );
            tokio::spawn(async move {
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    let (follows, ended, to_rows, heads) = (
                        follows.clone(),
                        ended.clone(),
                        to_rows.clone(),
                        heads.clone(),
                    );
                    tokio::spawn(async move {
                        let (read, mut write) = stream.into_split();
                        let ready = json!({"event": "ready", "protocol": agent_client::PROTOCOL});
                        write
                            .write_all(format!("{ready}\n").as_bytes())
                            .await
                            .unwrap();
                        let mut lines = BufReader::new(read).lines();
                        let (send, mut events) = tokio::sync::mpsc::unbounded_channel::<Value>();
                        let mut rows = false;
                        let row = |name: &str, heads: &HashMap<String, i64>| {
                            heads.get(name).map(|head| {
                                let mut row = json!({"name": name, "head": head});
                                if name == "site.lead" {
                                    if *head == 1 {
                                        row["running_turn"] = json!(8);
                                    } else {
                                        row["last"] = json!({"turn": 8, "status": "completed"});
                                    }
                                }
                                row
                            })
                        };
                        loop {
                            tokio::select! {
                                line = lines.next_line() => {
                                    let Ok(Some(line)) = line else { break };
                                    let request: Value = serde_json::from_str(&line).unwrap();
                                    let heads = heads.lock().unwrap().clone();
                                    let result = match request["op"].as_str() {
                                        Some("bots") if request["names"].is_array() => {
                                            let named: Vec<Value> = (request["names"].as_array().unwrap().iter())
                                                .filter_map(|name| row(name.as_str().unwrap(), &heads))
                                                .collect();
                                            json!({"bots": named})
                                        }
                                        Some("bots") if request["active"] == true => json!({"bots": []}),
                                        Some("bots") => {
                                            let mut names: Vec<&String> = heads.keys().collect();
                                            names.sort();
                                            let all: Vec<Value> =
                                                names.into_iter().filter_map(|name| row(name, &heads)).collect();
                                            json!({"bots": all, "cursor": 1})
                                        }
                                        Some("approvals") => json!({"approvals": []}),
                                        Some("follow") if request["kinds"] == json!(standing::KINDS) => {
                                            rows = true;
                                            *follows.lock().unwrap() += 1;
                                            *to_rows.lock().unwrap() = Some(send.clone());
                                            json!({"following": "*.*"})
                                        }
                                        _ => json!({}),
                                    };
                                    let out = json!({"id": request["id"], "result": result});
                                    if write.write_all(format!("{out}\n").as_bytes()).await.is_err() {
                                        break;
                                    }
                                    // Nothing to replay: each follow is live at once.
                                    if request["op"] == "follow" {
                                        let live = json!({"event": "follow_live",
                                            "bot": request["bot"], "cursor": 0});
                                        if write.write_all(format!("{live}\n").as_bytes()).await.is_err() {
                                            break;
                                        }
                                    }
                                }
                                Some(event) = events.recv() => {
                                    if write.write_all(format!("{event}\n").as_bytes()).await.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                        if rows {
                            *ended.lock().unwrap() += 1;
                        }
                    });
                }
            });
        }
        let wait = std::time::Duration::from_secs(5);
        async fn until(what: &str, done: impl Fn() -> bool) {
            let began = std::time::Instant::now();
            while !done() {
                assert!(
                    began.elapsed() < std::time::Duration::from_secs(5),
                    "waiting for {what}"
                );
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }
        let store = dir.join("state.sqlite");
        let woken = Arc::new(Notify::new());
        let first = Elsewhere::start(socket.clone(), store.clone(), "tally".into(), woken.clone());
        let mut waiting = first.waiting.clone();
        tokio::time::timeout(wait, waiting.changed())
            .await
            .unwrap()
            .unwrap();
        let second = Elsewhere::start(socket.clone(), store, "site".into(), woken);
        // No window asks: no follow of every agent's row.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(*follows.lock().unwrap(), 0);
        let head = |open: &Elsewhere, name: &str| {
            open.rows(|rows| {
                rows.and_then(|rows| rows.agents.get(name))
                    .and_then(|row| row.head)
            })
        };
        // A window that hears asks: every row, followed once.
        second.want_rows(true);
        until("every row", || head(&second, "site.lead") == Some(1)).await;
        second.rows(|rows| {
            let site = &rows.unwrap().agents["site.lead"];
            assert!(!site.closed);
            assert_eq!(site.running_turn, Some(8));
        });
        assert_eq!(head(&second, "tally.lead"), Some(1));
        assert_eq!(*follows.lock().unwrap(), 1);
        // One moves: its row alone is read and told.
        heads.lock().unwrap().insert("site.lead".into(), 9);
        let tell = |event: Value| {
            to_rows
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .send(event)
                .unwrap()
        };
        tell(
            json!({"cursor": 5, "bot": "site.lead", "event": "turn_finished",
            "following": "*.*"}),
        );
        until("the moved row", || head(&second, "site.lead") == Some(9)).await;
        second.rows(|rows| {
            let site = &rows.unwrap().agents["site.lead"];
            assert!(!site.closed);
            assert_eq!(site.running_turn, None);
            assert_eq!(site.last.as_ref().unwrap().status, "completed");
        });
        // One goes: it is let go.
        heads.lock().unwrap().remove("tally.lead");
        tell(json!({"cursor": 6, "bot": "tally.lead", "event": "deleted",
            "following": "*.*"}));
        until("the row gone", || {
            second.rows(|rows| rows.is_some_and(|rows| !rows.agents.contains_key("tally.lead")))
        })
        .await;
        // The window that follows asks too: what is kept, no second follow.
        first.want_rows(true);
        until("the rows kept", || head(&first, "site.lead") == Some(9)).await;
        assert_eq!(*follows.lock().unwrap(), 1);
        // None asks any more: what each held is let go, and the follow too.
        let read = second.rows(|rows| rows.unwrap().version);
        second.want_rows(false);
        first.want_rows(false);
        assert!(second.rows(|rows| rows.is_none()));
        until("the follow let go", || *ended.lock().unwrap() == 1).await;
        // Asked again: followed again from a new listing.
        second.want_rows(true);
        until("every row again", || head(&second, "site.lead") == Some(9)).await;
        assert_eq!(*follows.lock().unwrap(), 2);
        // Listed anew, never at a version already read.
        assert!(second.rows(|rows| rows.unwrap().version) > read);
        // Let go and asked again at once, before the hub sees either: every
        // row comes again, to a window that hears and to the one that
        // follows.
        first.want_rows(true);
        until("the rows kept again", || {
            head(&first, "site.lead") == Some(9)
        })
        .await;
        for open in [&second, &first] {
            open.want_rows(false);
            open.want_rows(true);
        }
        until("every row after a quick reopen", || {
            head(&second, "site.lead") == Some(9) && head(&first, "site.lead") == Some(9)
        })
        .await;
    }

    /// What the follow says of an agent is the whole word only for an open
    /// agent of a project, once it told anything.
    #[test]
    fn the_follow_answers_only_for_the_open_agents_of_a_project_it_told() {
        assert_eq!(Shared::default().waits("shop.fix", false), None);
        let shared = Shared {
            unread: HashSet::from(["shop.unread".to_owned()]),
            order: HashMap::from([("shop".to_owned(), 0)]),
            agents: vec![(0, "shop".to_owned(), "shop.fix".to_owned())],
            ..Default::default()
        };
        assert_eq!(shared.waits("shop.fix", false), Some(true));
        assert_eq!(shared.waits("shop.lead", false), Some(false));
        assert_eq!(shared.waits("shop.unread", false), None);
        assert_eq!(shared.waits("shop.fix", true), None);
        assert_eq!(shared.waits("calc", false), None);
        assert_eq!(shared.waits(".sky", false), None);
        assert_eq!(shared.waits("shop.lead.side-ab12", false), None);
    }

    /// An approval held in another project is told the window as the
    /// daemon's event comes, with no read on a timer; one in the window's
    /// own project is not. Every agent is followed for the few events of
    /// a turn; the held one's calls only from its approval on, and once it
    /// no longer waits, the connection is made again. One window of the
    /// store follows, the others hear it, and one of them follows on once
    /// it closes.
    #[tokio::test]
    async fn an_approval_in_another_project_is_told_as_its_event_comes_closed_or_not() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let dir = std::env::temp_dir().join(format!("elsewhere-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("agent.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        // Each request as (connection, request); events sent to the newest.
        let (asked, mut requests) = tokio::sync::mpsc::unbounded_channel::<(usize, Value)>();
        let (go, gone) = tokio::sync::mpsc::unbounded_channel::<Value>();
        let gone = Arc::new(tokio::sync::Mutex::new(gone));
        tokio::spawn(async move {
            let mut at = 0;
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                at += 1;
                let (asked, gone) = (asked.clone(), gone.clone());
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let ready = json!({"event": "ready", "protocol": agent_client::PROTOCOL});
                    write
                        .write_all(format!("{ready}\n").as_bytes())
                        .await
                        .unwrap();
                    let mut lines = BufReader::new(read).lines();
                    let mut gone = gone.lock().await;
                    loop {
                        tokio::select! {
                            line = lines.next_line() => {
                                let Ok(Some(line)) = line else { return };
                                let request: Value = serde_json::from_str(&line).unwrap();
                                let result = match request["op"].as_str() {
                                    // At work, closed: its turn can still ask.
                                    Some("bots") if request["active"] == true => json!({"bots": [
                                        {"name": "site.shut", "bot_id": 3, "running_turn": 2,
                                            "closed_ms": 1}]}),
                                    Some("bots") => json!({"bots": [
                                        {"name": "site.lead", "bot_id": 2},
                                        {"name": "tally.lead", "bot_id": 1}], "cursor": 1}),
                                    Some("approvals") => json!({"approvals": []}),
                                    _ => json!({}),
                                };
                                let _ = asked.send((at, request.clone()));
                                let out = json!({"id": request["id"], "result": result});
                                write.write_all(format!("{out}\n").as_bytes()).await.unwrap();
                                // Nothing to replay: each follow is live at once.
                                if request["op"] == "follow" {
                                    let live = json!({"event": "follow_live",
                                        "bot": request["bot"], "cursor": 0});
                                    write.write_all(format!("{live}\n").as_bytes()).await.unwrap();
                                }
                            }
                            Some(mut event) = gone.recv() => {
                                // The follow of every agent's, naming it.
                                if (event["event"].as_str()).is_some_and(|kind| WIDE.contains(&kind)) {
                                    event["following"] = json!("*.*");
                                }
                                write.write_all(format!("{event}\n").as_bytes()).await.unwrap();
                            }
                        }
                    }
                });
            }
        });
        let woken = Arc::new(Notify::new());
        let store = dir.join("state.sqlite");
        let open = Elsewhere::start(socket.clone(), store.clone(), "tally".into(), woken.clone());
        let mut waiting = open.waiting.clone();
        let held = |bot: &str, call: &str, cursor: i64| {
            json!({"cursor": cursor, "bot": bot, "turn": 1, "event": "approval_requested",
                "data": {"calls": [{"call_id": call, "gates": ["manual"], "name": "shell"}]}})
        };
        let started = |bot: &str, call: &str, cursor: i64| {
            json!({"cursor": cursor, "bot": bot, "turn": 1, "event": "tool_started",
                "data": {"call_id": call, "name": "shell"}})
        };
        let wait = std::time::Duration::from_secs(5);
        let op = |request: &Value| request["op"].as_str().unwrap_or("").to_owned();
        // Every agent, for the few events of a turn; the held calls and
        // the agents read once.
        let (_, first) = requests.recv().await.unwrap();
        assert_eq!(
            (op(&first), first["bot"].clone()),
            ("follow".into(), json!("*.*"))
        );
        assert_eq!(first["kinds"], json!(WIDE));
        // Then those at work, closed ones too.
        while requests.recv().await.unwrap().1["active"] != true {}
        // A second window of the store hears the first: it follows nothing.
        let second = Elsewhere::start(socket, store, "site".into(), woken);
        let mut heard = second.waiting.clone();
        // An approval in each project.
        go.send(held("tally.readme", "c1", 7)).unwrap();
        go.send(held("site.fix", "c2", 8)).unwrap();
        let names = |waiting: &Waiting| -> Vec<String> {
            waiting.agents.iter().map(|(_, bot)| bot.clone()).collect()
        };
        for shared in [&mut waiting, &mut heard] {
            tokio::time::timeout(wait, shared.wait_for(|shared| shared.agents.len() == 2))
                .await
                .unwrap()
                .unwrap();
        }
        // Each window leaves out its own project's.
        assert_eq!(names(&waiting.borrow().outside("tally")), ["site.fix"]);
        assert_eq!(names(&heard.borrow().outside("site")), ["tally.readme"]);
        // The held agents' calls, each from its approval on.
        for (bot, after) in [("tally.readme", 7), ("site.fix", 8)] {
            let (at, narrow) = requests.recv().await.unwrap();
            assert_eq!(at, 1);
            assert_eq!(
                narrow,
                json!({"id": narrow["id"], "op": "follow", "bot": bot,
                "after": after, "kinds": NARROW})
            );
        }
        // Allowed, they start: no one waits, and a new connection.
        go.send(started("tally.readme", "c1", 9)).unwrap();
        go.send(started("site.fix", "c2", 10)).unwrap();
        tokio::time::timeout(wait, heard.wait_for(|shared| shared.agents.is_empty()))
            .await
            .unwrap()
            .unwrap();
        let (again, follow) = tokio::time::timeout(wait, requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                again,
                op(&follow),
                follow["bot"].clone(),
                follow["after"].clone()
            ),
            (2, "follow".into(), json!("*.*"), json!(10))
        );
        // The first window closes: the second follows on, on its own.
        drop(open);
        let (at, follow) = tokio::time::timeout(wait, requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (at, op(&follow), follow["bot"].clone()),
            (3, "follow".into(), json!("*.*"))
        );
        go.send(held("tally.readme", "c3", 11)).unwrap();
        tokio::time::timeout(wait, heard.wait_for(|shared| shared.agents.len() == 1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(names(&heard.borrow().outside("site")), ["tally.readme"]);
        // Another call held by one that waits already, and one let go
        // while another waits on: each told, for the windows above.
        go.send(held("tally.readme", "c3b", 12)).unwrap();
        tokio::time::timeout(wait, heard.wait_for(|shared| shared.calls.len() == 2))
            .await
            .unwrap()
            .unwrap();
        go.send(started("tally.readme", "c3", 13)).unwrap();
        tokio::time::timeout(wait, heard.wait_for(|shared| shared.calls.len() == 1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            heard.borrow().calls,
            [("tally.readme".to_owned(), 1, "c3b".to_owned())].into()
        );
        // Closed while its turn runs, it is done once that turn ends, but
        // the call it holds for the person waits on them all the same, and
        // so does what that turn holds after, as the sky and its own
        // window show them; and so does a closed agent's at work.
        let closed = json!({"cursor": 14, "bot": "tally.readme", "event": "closed",
            "data": {"closed_ms": 1}});
        go.send(closed).unwrap();
        go.send(held("tally.readme", "c4", 15)).unwrap();
        go.send(held("site.shut", "c6", 16)).unwrap();
        go.send(held("site.fix", "c5", 17)).unwrap();
        tokio::time::timeout(wait, heard.wait_for(|shared| shared.calls.len() == 4))
            .await
            .unwrap()
            .unwrap();
        let bots: Vec<String> = (heard.borrow().agents.iter())
            .map(|(_, _, bot)| bot.clone())
            .collect();
        assert_eq!(bots, ["site.fix", "site.shut", "tally.readme"]);
        assert_eq!(names(&heard.borrow().outside("site")), ["tally.readme"]);
        drop(second);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Applied in the order they came, an agent's call ending and its
    /// turn's end, on its own follow, run ahead of the older approval
    /// that held the call, still on its way on the follow of every agent
    /// as it replays: the agent would need the person until the follow
    /// starts again (#1222). Applied in the order of their cursors, it
    /// needs no one, and those that wait still do.
    #[tokio::test]
    async fn an_approval_replayed_after_its_own_end_does_not_wait() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let dir = std::env::temp_dir().join(format!("elsewhere-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("agent.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (asked, mut requests) = tokio::sync::mpsc::unbounded_channel::<Value>();
        let wide = |event: Value| {
            let mut event = event;
            event["following"] = json!("*.*");
            event
        };
        let of = |bot: &str, kind: &str, call: &str, cursor: i64| {
            let data = match kind {
                "approval_requested" => {
                    json!({"calls": [{"call_id": call, "gates": ["manual"], "name": "shell"}]})
                }
                _ => json!({"call_id": call}),
            };
            json!({"cursor": cursor, "bot": bot, "turn": 1, "event": kind, "data": data})
        };
        let live =
            |of: &str, cursor: i64| json!({"event": "follow_live", "bot": of, "cursor": cursor});
        // Its approval, when the follow of every agent replays.
        let first = vec![
            live("site.wait", 6),
            wide(of("site.fix", "approval_requested", "c1", 7)),
        ];
        // Its own follow, at once to the present; then the follow of every
        // agent goes on with the older approval, and one more.
        let then = vec![
            of("site.fix", "tool_completed", "c1", 8),
            of("site.fix", "tool_completed", "c2", 10),
            of("site.fix", "turn_finished", "", 11),
            live("site.fix", 11),
            wide(of("site.fix", "approval_requested", "c2", 9)),
            wide(of("site.next", "approval_requested", "c3", 12)),
            live("*.*", 12),
        ];
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let ready = json!({"event": "ready", "protocol": agent_client::PROTOCOL});
            write
                .write_all(format!("{ready}\n").as_bytes())
                .await
                .unwrap();
            let mut lines = BufReader::new(read).lines();
            let (mut first, mut then) = (Some(first), Some(then));
            while let Ok(Some(line)) = lines.next_line().await {
                let request: Value = serde_json::from_str(&line).unwrap();
                let result = match request["op"].as_str() {
                    Some("bots") if request["active"] == true => json!({"bots": []}),
                    Some("bots") => json!({"bots": [
                        {"name": "site.fix", "bot_id": 3},
                        {"name": "site.lead", "bot_id": 2},
                        {"name": "site.next", "bot_id": 4},
                        {"name": "site.wait", "bot_id": 5},
                        {"name": "tally.lead", "bot_id": 1}], "cursor": 1}),
                    // Held when the follow starts.
                    Some("approvals") => json!({"approvals": [
                        {"bot": "site.wait", "turn": 1, "call_id": "c9", "gates": ["manual"]}]}),
                    Some("follow") => json!({"following": request["bot"],
                        "after": request["after"].as_i64().unwrap_or(6)}),
                    _ => json!({}),
                };
                let out = json!({"id": request["id"], "result": result});
                write
                    .write_all(format!("{out}\n").as_bytes())
                    .await
                    .unwrap();
                let events = match (request["op"].as_str(), request["bot"].as_str()) {
                    (Some("follow"), Some("site.wait")) => first.take(),
                    (Some("follow"), Some("site.fix")) => then.take(),
                    _ => None,
                };
                for event in events.into_iter().flatten() {
                    write
                        .write_all(format!("{event}\n").as_bytes())
                        .await
                        .unwrap();
                }
                let _ = asked.send(request);
            }
        });
        let store = dir.join("state.sqlite");
        let open = Elsewhere::start(socket, store, "tally".into(), Arc::new(Notify::new()));
        let mut waiting = open.waiting.clone();
        let wait = std::time::Duration::from_secs(5);
        tokio::time::timeout(
            wait,
            waiting.wait_for(|shared| shared.agents.iter().any(|(_, _, bot)| bot == "site.next")),
        )
        .await
        .unwrap()
        .unwrap();
        let bots: Vec<String> = (waiting.borrow().agents.iter())
            .map(|(_, _, bot)| bot.clone())
            .collect();
        assert_eq!(bots, ["site.next", "site.wait"]);
        // Its own follow, from the approval that held it.
        let mut follows = Vec::new();
        while let Ok(request) = requests.try_recv() {
            if request["op"] == "follow" {
                follows.push((request["bot"].clone(), request["after"].clone()));
            }
        }
        assert!(follows.contains(&(json!("site.fix"), json!(7))));
        drop(open);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_replayed_creation_invalidates_children_even_if_the_live_delete_was_missed() {
        let order = HashMap::new();
        let mut makers = Makers::default();
        makers.made("shop.child", 4, "shop.manager", 3, &order);
        assert!(makers.created("shop.manager", &json!({"bot_id":5}), &order));
        makers.made("shop.next", 6, "shop.manager", 5, &order);
        assert_eq!(above("shop.child", &makers, &order), ["shop.lead"]);
        assert_eq!(
            above("shop.next", &makers, &order),
            ["shop.manager", "shop.lead"]
        );
    }

    /// Short pages on both sides of the maker: neither page order nor
    /// being closed changes where a wait belongs. A reused name does.
    #[tokio::test]
    async fn a_seed_keeps_closed_makers_and_projects_but_not_old_identities() {
        let client = crate::tests::daemon_answering(|request| {
            let held = |bot: &str| {
                json!({"bot": bot, "turn": 1, "call_id": "ask", "gates": ["manual"]})
            };
            match request["op"].as_str() {
                Some("approvals") => json!({"approvals": [
                    held("shop.child"), held("shop.web.page"), held("shop.orphan"),
                    held("site.side-feed"), held("site.side-cafe"), held("site.copy")
                ]}),
                Some("bots") if request["active"] == true => json!({"bots": []}),
                Some("bots") if request["names"].is_array() => {
                    panic!("a listed holder's maker link needs no second read")
                }
                Some("bots") => {
                    assert_eq!(request["name"], "*.*");
                    assert!(request.get("open").is_none());
                    match request["after"].as_str() {
                        None => json!({"bots": [
                            {"name":"home.lead","bot_id":1},
                            {"name":"shop.child","bot_id":2,"created_by":"shop.middle","created_by_id":5},
                            {"name":"shop.lead","bot_id":3},
                            {"name":"shop.manager","bot_id":4,"created_by":"home.lead","created_by_id":1}
                        ], "next_after":"shop.manager"}),
                        Some("shop.manager") => json!({"bots": [
                            {"name":"shop.middle","bot_id":5,"closed_ms":1,
                                "created_by":"shop.manager","created_by_id":4},
                            {"name":"shop.orphan","bot_id":6,"created_by":"shop.middle","created_by_id":45},
                            {"name":"shop.web.lead","bot_id":7,"closed_ms":1},
                            {"name":"shop.web.page","bot_id":8,"created_by":"shop.web.lead","created_by_id":7}
                        ], "next_after":"shop.web.page"}),
                        Some("shop.web.page") => json!({"bots": [
                            {"name":"shop.worker","bot_id":9,"closed_ms":1,
                                "created_by":"shop.manager","created_by_id":4},
                            {"name":"site.copy","bot_id":10,"expire_ms":10,"closed_ms":1},
                            {"name":"site.lead","bot_id":11,"closed_ms":1,
                                "created_by":"shop.manager","created_by_id":4},
                            {"name":"site.side-cafe","bot_id":13,"closed_ms":1,
                                "created_by":"site","created_by_id":12,"expire_ms":10},
                            {"name":"site.side-feed","bot_id":14,"closed_ms":1,
                                "created_by":"shop.manager","created_by_id":4}
                        ], "next_after":null}),
                        _ => panic!("unexpected page"),
                    }
                }
                _ => json!({}),
            }
        })
        .await;
        let store = std::env::temp_dir().join(crate::unique("seed"));
        let mut seeded = seed(&client, &store).await.unwrap();
        let (tell, heard) = watch::channel(Shared::default());
        // No creation event when a closed worker resumes. Its wait can
        // start long after this snapshot, as can an implicit lead's.
        for bot in ["shop.worker", "site.new"] {
            seeded
                .needs
                .event(&json!({"bot":bot, "turn":2, "event":"approval_asked",
                "data":{"call_id":"late"}}));
        }
        tell_waiting(&seeded.needs, &seeded.order, &seeded.made_by, &tell);
        let shared = heard.borrow();
        assert_eq!(
            shared.above["shop.child"],
            ["shop.middle", "shop.manager", "home.lead"]
        );
        assert_eq!(shared.above["shop.worker"], ["shop.manager", "home.lead"]);
        assert_eq!(
            shared.above["site.new"],
            ["site.lead", "shop.manager", "home.lead"]
        );
        assert_eq!(shared.above["shop.orphan"], ["shop.lead"]);
        assert!(shared.order.contains_key("shop.web"));
        assert_eq!(shared.above["shop.web.page"], ["shop.web.lead"]);
        assert!(
            shared
                .outside("shop")
                .agents
                .iter()
                .any(|(_, bot)| bot == "shop.web.page")
        );
        assert_eq!(
            shared.above["site.side-feed"],
            ["shop.manager", "home.lead"]
        );
        assert!(seeded.closed.contains("site.side-feed"));
        assert!(!shared.above.contains_key("site.side-cafe"));
        assert!(!shared.above.contains_key("site.copy"));
        assert_eq!(shared.calls.len(), 6);
    }

    #[tokio::test]
    async fn an_incomplete_or_stalled_lineage_walk_cannot_seed_a_follow() {
        for failed in [false, true] {
            let client =
                crate::tests::daemon_answering(move |request| match request["op"].as_str() {
                    Some("bots") if request["active"] == true => json!({"bots":[]}),
                    Some("bots") if failed && !request["after"].is_null() => {
                        json!({"error":{"code":"disconnected"}})
                    }
                    Some("bots") => json!({"bots":[{"name":"shop.lead","bot_id":1}],
                        "next_after":"shop.lead"}),
                    _ => json!({}),
                })
                .await;
            let store = std::env::temp_dir().join(crate::unique("seed"));
            assert!(seed(&client, &store).await.is_none());
        }
    }

    /// A helper that closed itself while a call of its waited on the
    /// person, as its reviewer handed it over: the call still waits on
    /// them (the daemon holds it, and their answer runs it), so it goes up
    /// to every window above the helper, the superlead's too, whether the
    /// follow started before it closed or after (Sonny opened later). Its
    /// question, once its turn is over, is set aside: it is done.
    #[tokio::test]
    async fn a_call_held_by_an_agent_closed_still_goes_up_to_the_superlead() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let dir = std::env::temp_dir().join(format!("elsewhere-closed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("agent.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (go, gone) = tokio::sync::mpsc::unbounded_channel::<Value>();
        let gone = Arc::new(tokio::sync::Mutex::new(gone));
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let gone = gone.clone();
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let ready = json!({"event": "ready", "protocol": agent_client::PROTOCOL});
                    let ready = format!("{ready}\n");
                    write.write_all(ready.as_bytes()).await.unwrap();
                    let mut lines = BufReader::new(read).lines();
                    let mut gone = gone.lock().await;
                    loop {
                        tokio::select! {
                            line = lines.next_line() => {
                                let Ok(Some(line)) = line else { return };
                                let request: Value = serde_json::from_str(&line).unwrap();
                                let result = match request["op"].as_str() {
                                    Some("bots") if request["active"] == true => {
                                        json!({"bots": []})
                                    }
                                    // Read by name: closed, made by its task.
                                    Some("bots") if request["names"].is_array() => {
                                        json!({"bots": [{"name": "site.help", "bot_id": 4,
                                            "created_by": "site.fix", "created_by_id": 3, "closed_ms": 1}]})
                                    }
                                    // The listing leaves the closed out.
                                    Some("bots") => json!({"bots": [
                                        {"name": "home.lead", "bot_id": 1},
                                        {"name": "site.fix", "bot_id": 3,
                                            "created_by": "site.lead"},
                                        {"name": "site.lead", "bot_id": 2}], "cursor": 1}),
                                    // Handed to the person by its reviewer,
                                    // before the follow began.
                                    Some("approvals") => json!({"approvals": [
                                        {"bot": "site.help", "turn": 3, "call_id": "s1",
                                            "step_of": "x1", "gates": ["auto"],
                                            "asked": {"tag": "auto"}}]}),
                                    _ => json!({}),
                                };
                                let out = json!({"id": request["id"], "result": result});
                                write.write_all(format!("{out}\n").as_bytes()).await.unwrap();
                                if request["op"] == "follow" {
                                    let live = json!({"event": "follow_live",
                                        "bot": request["bot"], "cursor": 0});
                                    write.write_all(format!("{live}\n").as_bytes()).await.unwrap();
                                }
                            }
                            Some(mut event) = gone.recv() => {
                                if (event["event"].as_str()).is_some_and(|kind| WIDE.contains(&kind)) {
                                    event["following"] = json!("*.*");
                                }
                                write.write_all(format!("{event}\n").as_bytes()).await.unwrap();
                            }
                        }
                    }
                });
            }
        });
        let store = dir.join("state.sqlite");
        let open = Elsewhere::start(socket, store, "home".into(), Arc::new(Notify::new()));
        let mut waiting = open.waiting.clone();
        let wait = std::time::Duration::from_secs(5);
        // Held when the follow began, by a helper closed since: it waits,
        // with its task and its lead above it, so the superlead that
        // follows the lead shows it.
        tokio::time::timeout(wait, waiting.wait_for(|shared| !shared.calls.is_empty()))
            .await
            .unwrap()
            .unwrap();
        {
            let shared = waiting.borrow();
            assert_eq!(
                shared.calls,
                [("site.help".to_owned(), 3, "s1".to_owned())].into()
            );
            assert_eq!(shared.above["site.help"], ["site.fix", "site.lead"]);
            let follows = ["site.lead".to_owned()];
            assert!(shared.is_below("site.help", "home.lead", &follows));
            assert!(shared.is_below("site.help", "site.fix", &[]));
            let outside: Vec<String> = (shared.outside("home").agents.into_iter())
                .map(|(_, bot)| bot)
                .collect();
            assert_eq!(outside, ["site.help"]);
        }
        // Another helper made since the snapshot, with a name like
        // a side chat's. It closes itself, and its next call waits too.
        let at = |cursor: i64, bot: &str, kind: &str, data: Value| json!({"cursor": cursor, "bot": bot, "turn": 5, "event": kind, "data": data});
        go.send(at(
            5,
            "site.side-beef",
            "created",
            json!({"bot_id": 5, "created_by": "site.fix", "created_by_id": 3}),
        ))
        .unwrap();
        go.send(at(6, "site.side-beef", "closed", json!({"closed_ms": 2})))
            .unwrap();
        go.send(at(
            7,
            "site.side-beef",
            "approval_asked",
            json!({"call_id": "x2", "tag": "auto"}),
        ))
        .unwrap();
        tokio::time::timeout(wait, waiting.wait_for(|shared| shared.calls.len() == 2))
            .await
            .unwrap()
            .unwrap();
        {
            let shared = waiting.borrow();
            assert!(
                shared
                    .calls
                    .contains(&("site.side-beef".to_owned(), 5, "x2".to_owned()))
            );
            assert!(shared.is_below("site.side-beef", "home.lead", &["site.lead".to_owned()]));
            assert!(shared.is_below("site.side-beef", "site.fix", &[]));
        }
        // Answered, it waits no more; the other still does.
        go.send(at(
            8,
            "site.side-beef",
            "step_decided",
            json!({"call_id": "x2"}),
        ))
        .unwrap();
        tokio::time::timeout(wait, waiting.wait_for(|shared| shared.calls.len() == 1))
            .await
            .unwrap()
            .unwrap();
        let bots: Vec<String> = (waiting.borrow().agents.iter())
            .map(|(_, _, bot)| bot.clone())
            .collect();
        assert_eq!(bots, ["site.help"]);
        drop(open);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A copy made to expire, as the sky's haiku and the composer's guess
    /// are written by, keeps its source's history and the question open in
    /// it, but is no agent of a project: the question shows once, as its
    /// source's, never again as the copy's, whether the copy was there
    /// when the follow began or made after. A fork an agent made to keep
    /// is an agent like any other, and its question shows.
    #[tokio::test]
    async fn a_copy_made_to_expire_puts_no_question_of_its_sources_again() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let dir = std::env::temp_dir().join(format!("elsewhere-copies-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("agent.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (go, gone) = tokio::sync::mpsc::unbounded_channel::<Value>();
        let gone = Arc::new(tokio::sync::Mutex::new(gone));
        // Every agent's history: the task's open question, which a copy or
        // a fork keeps.
        let ask = json!({"type": "function_call", "name": crate::asks::TOOL, "call_id": "q1",
            "arguments": json!({"question": "Ship 2.4.0 today?", "why": "The build is green.",
                "options": [{"label": "Now", "explanation": "Out within the hour."},
                    {"label": "Later", "explanation": "It waits until Monday."}],
                "recommended": 1, "one_way": true}).to_string()});
        let taken = json!({"type": "function_call_output", "call_id": "q1",
            "output": json!({"id": "ask:7/q1", "if_unanswered": "wait"}).to_string()});
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let gone = gone.clone();
                let (ask, taken) = (ask.clone(), taken.clone());
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let ready = json!({"event": "ready", "protocol": agent_client::PROTOCOL});
                    let ready = format!("{ready}\n");
                    write.write_all(ready.as_bytes()).await.unwrap();
                    let mut lines = BufReader::new(read).lines();
                    let mut gone = gone.lock().await;
                    loop {
                        tokio::select! {
                            line = lines.next_line() => {
                                let Ok(Some(line)) = line else { return };
                                let request: Value = serde_json::from_str(&line).unwrap();
                                let reply = |request: &Value| match request["op"].as_str() {
                                    Some("bots") if request["active"] == true => {
                                        json!({"bots": []})
                                    }
                                    // The task, and a copy of it the sky's
                                    // haiku is being written by.
                                    Some("bots") => json!({"bots": [
                                        {"name": "site.fix", "bot_id": 3, "head": 2,
                                            "created_by": "site.lead"},
                                        {"name": "site.fix.haiku-0abc12", "bot_id": 4,
                                            "head": 2, "expire_ms": 120_000},
                                        {"name": "site.lead", "bot_id": 2}], "cursor": 1}),
                                    Some("approvals") => json!({"approvals": []}),
                                    // Its question, which every copy and
                                    // fork holds.
                                    Some("relations") => {
                                        let holders = match request["bot"].as_str() {
                                            Some("*.*") => vec!["site.fix", "site.fix.haiku-0abc12"],
                                            bot => Vec::from_iter(bot),
                                        };
                                        let related: Vec<Value> = (holders.iter().enumerate())
                                            .map(|(id, bot)| json!({"id": id + 1, "bot": bot,
                                                "kind": "opened", "node": 1, "call_id": "q1",
                                                "at": 1, "by": {"from": {"bot": "site.fix", "turn": 7}}}))
                                            .collect();
                                        json!({"relations": related, "next_before": null})
                                    }
                                    Some("history_nodes") if request["bot"] != "site.lead" => {
                                        json!({"nodes": [{"node": 2, "turn": 7},
                                            {"node": 1, "turn": 7}]})
                                    }
                                    Some("history_items") => json!({"items": [
                                        {"node": 2, "item": taken},
                                        {"node": 1, "item": ask}]}),
                                    _ => json!({}),
                                };
                                let result = crate::needs::flags_of_relations(&request, &reply);
                                let out = json!({"id": request["id"], "result": result});
                                write.write_all(format!("{out}\n").as_bytes()).await.unwrap();
                                if request["op"] == "follow" {
                                    let live = json!({"event": "follow_live",
                                        "bot": request["bot"], "cursor": 0});
                                    write.write_all(format!("{live}\n").as_bytes()).await.unwrap();
                                }
                            }
                            Some(mut event) = gone.recv() => {
                                if (event["event"].as_str()).is_some_and(|kind| WIDE.contains(&kind)) {
                                    event["following"] = json!("*.*");
                                }
                                write.write_all(format!("{event}\n").as_bytes()).await.unwrap();
                            }
                        }
                    }
                });
            }
        });
        let store = dir.join("state.sqlite");
        let open = Elsewhere::start(socket, store, "home".into(), Arc::new(Notify::new()));
        let mut waiting = open.waiting.clone();
        let wait = std::time::Duration::from_secs(5);
        tokio::time::timeout(wait, waiting.wait_for(|shared| !shared.asks.is_empty()))
            .await
            .unwrap()
            .unwrap();
        // The copy there from the start puts none.
        let asking = |shared: &Shared| shared.asks.keys().cloned().collect::<Vec<_>>();
        assert_eq!(asking(&waiting.borrow()), ["site.fix"]);
        // A copy made after, for the composer's guess, puts none either;
        // the task's own fork, made to keep, does.
        let forked = |cursor: i64, bot: &str, data: Value| json!({"cursor": cursor, "bot": bot, "event": "forked", "data": data});
        go.send(forked(
            5,
            "site.fix.suggest-1f",
            json!({"source": "site.fix", "expire_ms": 120_000}),
        ))
        .unwrap();
        go.send(forked(
            6,
            "site.fix.try",
            json!({"source": "site.fix", "bot_id": 6, "created_by": "site.fix", "created_by_id": 3}),
        ))
        .unwrap();
        tokio::time::timeout(wait, waiting.wait_for(|shared| shared.asks.len() > 1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(asking(&waiting.borrow()), ["site.fix", "site.fix.try"]);
        drop(open);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A question an idle agent's relations hold open, whose answer waits
    /// in its line ready for a turn, is told answered from the start: its
    /// line is read with it.
    #[tokio::test]
    async fn a_question_whose_answer_waits_in_line_is_not_told_from_the_start() {
        for waits in [false, true] {
            let dir =
                std::env::temp_dir().join(format!("elsewhere-line-{waits}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let store = dir.join("state.sqlite");
            std::fs::write(&store, b"").unwrap();
            let asked = json!({"type": "function_call", "name": crate::asks::TOOL,
                "call_id": "q1", "arguments": json!({"question": "Ship it?"}).to_string()});
            let client = crate::tests::daemon_answering(move |request| {
                match request["op"].as_str().unwrap_or_default() {
                    "bots" => json!({"bots": [
                        {"name": "site.fix", "bot_id": 3, "head": 9, "created_by": "site.lead",
                            "last": {"turn": 7, "status": "completed"}},
                        {"name": "site.lead", "bot_id": 2}], "next_after": null}),
                    "approvals" => json!({"approvals": []}),
                    "relations" => json!({"relations": [{"id": 1, "bot": "site.fix",
                        "kind": "opened", "node": 8, "call_id": "q1", "at": 8,
                        "by": {"from": {"bot": "site.fix", "turn": 7}}}], "next_before": null}),
                    "history_items" => json!({"items": [{"node": 8, "item": asked}]}),
                    "history_nodes" => json!({"nodes": [], "next_from": null}),
                    "messages" if waits => json!({"messages": [{"message": 30,
                        "bot": "site.fix", "status": "ready", "relates_to": {"kind": "answer",
                        "target": {"node": 8, "call_id": "q1"}, "body": {"words": "Now"}}}],
                        "next_after": null}),
                    "messages" => json!({"messages": [], "next_after": null}),
                    _ => json!({}),
                }
            })
            .await;
            let seeded = seed(&client, &store).await.unwrap();
            assert_eq!(seeded.needs.waits("site.fix"), !waits);
            assert_eq!(seeded.needs.answering("site.fix"), waits);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    /// A follow that starts while an agent's turn runs tells the question
    /// it has open at once, as a window taking over from one that closed,
    /// or opened again, had it: none goes away until that turn ends, to
    /// come back as new. The read is never kept, and the turn's end reads
    /// it again.
    #[tokio::test]
    async fn a_question_open_while_its_agent_runs_is_told_from_the_start() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let dir = std::env::temp_dir().join(format!("elsewhere-running-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("agent.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (go, gone) = tokio::sync::mpsc::unbounded_channel::<Value>();
        let gone = Arc::new(tokio::sync::Mutex::new(gone));
        // The task's question, asked in the turn that still runs; the
        // person's pick, steered into it, once `answered`.
        let ask = json!({"type": "function_call", "name": crate::asks::TOOL, "call_id": "q1",
            "arguments": json!({"question": "Ship 2.4.0 today?", "why": "The build is green.",
                "options": [{"label": "Now", "explanation": "Out within the hour."},
                    {"label": "Later", "explanation": "It waits until Monday."}],
                "recommended": 1, "one_way": true}).to_string()});
        let taken = json!({"type": "function_call_output", "call_id": "q1",
            "output": json!({"id": "ask:8/q1", "if_unanswered": "wait"}).to_string()});
        let pick = json!({"role": "user", "content": [{"type": "input_text",
            "text": "You asked (ask:8/q1): Ship 2.4.0 today?\n\nNow"}]});
        let answered = Arc::new(AtomicBool::new(false));
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (answered_there, reads_there) = (answered.clone(), reads.clone());
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let gone = gone.clone();
                let (ask, taken, pick) = (ask.clone(), taken.clone(), pick.clone());
                let (answered, reads) = (answered_there.clone(), reads_there.clone());
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let ready = json!({"event": "ready", "protocol": agent_client::PROTOCOL});
                    let ready = format!("{ready}\n");
                    write.write_all(ready.as_bytes()).await.unwrap();
                    let mut lines = BufReader::new(read).lines();
                    let mut gone = gone.lock().await;
                    loop {
                        tokio::select! {
                            line = lines.next_line() => {
                                let Ok(Some(line)) = line else { return };
                                let request: Value = serde_json::from_str(&line).unwrap();
                                let picked = answered.load(Ordering::SeqCst);
                                let reply = |request: &Value| match request["op"].as_str() {
                                    Some("bots") if request["active"] == true => {
                                        json!({"bots": []})
                                    }
                                    // The task runs turn 8; its last ended
                                    // turn is 7.
                                    Some("bots") => json!({"bots": [
                                        {"name": "site.fix", "bot_id": 3, "head": 2,
                                            "created_by": "site.lead", "running_turn": 8,
                                            "last": {"turn": 7, "status": "completed"}},
                                        {"name": "site.lead", "bot_id": 2}], "cursor": 1}),
                                    Some("approvals") => json!({"approvals": []}),
                                    // The ask's, and once picked, the
                                    // pick's.
                                    Some("relations") => {
                                        reads.fetch_add(1, Ordering::SeqCst);
                                        let mut related = vec![json!({"id": 1, "bot": "site.fix",
                                            "kind": "opened", "node": 1, "call_id": "q1", "at": 1,
                                            "by": {"from": {"bot": "site.fix", "turn": 8}}})];
                                        if picked {
                                            let mut answer =
                                                crate::asks::answer_relation("q1", 3, "Now");
                                            answer["id"] = json!(2);
                                            answer["bot"] = json!("site.fix");
                                            related.insert(0, answer);
                                        }
                                        json!({"relations": related, "next_before": null})
                                    }
                                    Some("history_nodes") if request["bot"] == "site.fix" => {
                                        match picked {
                                            true => json!({"nodes": [{"node": 3, "turn": 8},
                                                {"node": 2, "turn": 8}, {"node": 1, "turn": 8}]}),
                                            false => json!({"nodes": [{"node": 2, "turn": 8},
                                                {"node": 1, "turn": 8}]}),
                                        }
                                    }
                                    Some("history_items") => {
                                        let mut items = vec![json!({"node": 2, "item": taken}),
                                            json!({"node": 1, "item": ask})];
                                        if picked {
                                            items.insert(0, json!({"node": 3, "item": pick}));
                                            // The pick's relation, on the ask.
                                            items[2]["relations"] = json!([
                                                crate::asks::answer_relation("q1", 3, "Now")]);
                                        }
                                        let asked: Vec<i64> = (request["nodes"].as_array())
                                            .into_iter().flatten()
                                            .filter_map(Value::as_i64).collect();
                                        items.retain(|item| {
                                            asked.contains(&item["node"].as_i64().unwrap())
                                        });
                                        json!({"items": items})
                                    }
                                    _ => json!({}),
                                };
                                let result = crate::needs::flags_of_relations(&request, &reply);
                                let out = json!({"id": request["id"], "result": result});
                                write.write_all(format!("{out}\n").as_bytes()).await.unwrap();
                                if request["op"] == "follow" {
                                    let live = json!({"event": "follow_live",
                                        "bot": request["bot"], "cursor": 0});
                                    write.write_all(format!("{live}\n").as_bytes()).await.unwrap();
                                }
                            }
                            Some(event) = gone.recv() => {
                                write.write_all(format!("{event}\n").as_bytes()).await.unwrap();
                            }
                        }
                    }
                });
            }
        });
        let store = dir.join("state.sqlite");
        let open = Elsewhere::start(
            socket,
            store.clone(),
            "home".into(),
            Arc::new(Notify::new()),
        );
        let mut waiting = open.waiting.clone();
        let wait = std::time::Duration::from_secs(5);
        // Told while the turn still runs.
        tokio::time::timeout(wait, waiting.wait_for(|shared| !shared.asks.is_empty()))
            .await
            .unwrap()
            .unwrap();
        let told = waiting
            .borrow()
            .asks
            .get("site.fix")
            .map(|asks| asks[0].id.clone());
        assert_eq!(told.as_deref(), Some("ask:8/q1"));
        // The pick steered into the turn; its end reads it again.
        answered.store(true, Ordering::SeqCst);
        let before = reads.load(Ordering::SeqCst);
        go.send(
            json!({"cursor": 5, "bot": "site.fix", "following": "site.fix", "turn": 8,
            "event": "turn_finished", "data": {"status": "completed"}}),
        )
        .unwrap();
        tokio::time::timeout(wait, waiting.wait_for(|shared| shared.asks.is_empty()))
            .await
            .unwrap()
            .unwrap();
        assert!(reads.load(Ordering::SeqCst) > before);
        drop(open);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Events from follows that replay at once come out in the order of
    /// their cursors, none before every follow still replaying passed it;
    /// a follow's `follow_live` lets the rest go.
    #[test]
    fn events_come_out_in_cursor_order_while_a_follow_replays() {
        let mut lanes = Lanes::default();
        lanes.replaying.insert("*.*".into(), 6);
        lanes.replaying.insert("site.fix".into(), 7);
        let event = |cursor: i64, following: Option<&str>| {
            let mut event = json!({"cursor": cursor, "bot": "site.fix", "event": "e"});
            if let Some(following) = following {
                event["following"] = json!(following);
            }
            event
        };
        let given = |lanes: &mut Lanes| {
            std::iter::from_fn(|| lanes.next())
                .map(|event| event["cursor"].as_i64().unwrap())
                .collect::<Vec<_>>()
        };
        lanes.heard(event(8, None));
        lanes.heard(event(10, None));
        lanes.heard(json!({"event": "follow_live", "bot": "site.fix", "cursor": 10}));
        // The follow of every agent has passed none of them.
        assert!(given(&mut lanes).is_empty());
        lanes.heard(event(9, Some("*.*")));
        assert_eq!(given(&mut lanes), [8, 9]);
        assert!(!lanes.is_empty());
        lanes.heard(json!({"event": "follow_live", "bot": "*.*", "cursor": 10}));
        assert_eq!(given(&mut lanes), [10]);
        // Every follow live: each as it comes.
        lanes.heard(event(11, Some("*.*")));
        assert_eq!(given(&mut lanes), [11]);
        assert!(lanes.is_empty());
    }

    /// A question the person's words may have answered is read again at
    /// once, and waits on them till then.
    #[test]
    fn an_agent_whose_question_is_unsure_is_followed_to_its_turn_end() {
        let event = |kind: &str, data: Value| json!({"bot": "site.fix", "turn": 1, "event": kind, "data": data});
        let mut needs = needs::Needs::default();
        let asked = json!({"call_id": "c1", "name": crate::asks::TOOL});
        needs.event(&event("tool_started", asked));
        let narrow: HashMap<String, bool> = [("site.fix".to_owned(), true)].into();
        assert!(!done_with(&narrow, &needs));
        // A reaction or words of the person's: answered or not, the
        // history, read at once, says.
        needs.event(&event("accepted", json!({"text": "ok"})));
        assert!(needs.waits("site.fix"));
        assert!(!done_with(&narrow, &needs));
        assert_eq!(needs.due().len(), 1);
        needs.asked("site.fix", Vec::new());
        assert!(done_with(&narrow, &needs));
    }

    #[test]
    fn alt_n_goes_to_the_next_that_needs_you_around_the_end() {
        let waiting = ["tally.readme", "site.lead", "books.fix"];
        assert_eq!(next(&waiting, "tally.lead"), Some("tally.readme"));
        assert_eq!(next(&waiting, "tally.readme"), Some("site.lead"));
        assert_eq!(next(&waiting, "books.fix"), Some("tally.readme"));
        assert_eq!(next(&[], "tally.lead"), None);
    }

    /// Agents waiting in three projects, A, B and C as **Projects** lists
    /// them, two in B, and A's lead follows C's, so A's window counts
    /// `c.fix` as its own: from each agent's window, `alt+n` goes to the
    /// next, and so to all, whatever order a window's own are in.
    #[test]
    fn alt_n_reaches_every_project_from_any() {
        let places = [("a.lead", 0), ("b.ask", 1), ("b.lead", 1), ("c.fix", 2)];
        let own =
            |here: usize, bot: &str, place: usize| place == here || (here == 0 && bot == "c.fix");
        let from = |at: &str| {
            let here = places.iter().find(|(bot, _)| *bot == at).unwrap().1;
            let elsewhere = Waiting {
                here,
                agents: (places.iter())
                    .filter(|(bot, place)| !own(here, bot, *place))
                    .map(|(bot, place)| (*place, (*bot).to_owned()))
                    .collect(),
            };
            let local: Vec<(usize, String)> = (places.iter())
                .filter(|(bot, place)| own(here, bot, *place))
                .map(|(bot, place)| (*place, (*bot).to_owned()))
                .collect();
            let round: Vec<&str> = round(&local, &elsewhere);
            next(&round, at).map(str::to_owned)
        };
        let mut at = "a.lead".to_owned();
        let mut went = Vec::new();
        for _ in 0..places.len() {
            at = from(&at).unwrap();
            went.push(at.clone());
        }
        assert_eq!(went, ["b.lead", "b.ask", "c.fix", "a.lead"]);
    }

    /// A problem a tool host kept reaches every window of the store once,
    /// the one that follows included, through that one's socket: no window
    /// reads the reports' file for it, and with no window open nothing
    /// waits.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_problem_reported_reaches_every_window_once_through_the_one_that_follows() {
        let dir = std::env::temp_dir().join(crate::unique("reported"));
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("state.sqlite");
        // No window open: told to none, at once.
        report(&store, "shop.fix", true);
        let (_, told) = beside(&store);
        let listener = UnixListener::bind(&told).unwrap();
        let book = Arc::new(Book::new());
        let (lines, _) = watch::channel(waiting_line(&Shared::default()));
        // Each window's wish kept, as a window keeps it while it is open.
        let (wish, wanted) = watch::channel(Wish::default());
        let here = || Here {
            rows: Default::default(),
            reported: Default::default(),
            wanted: wanted.clone(),
            woken: Arc::new(Notify::new()),
        };
        let windows = [here(), here(), here()];
        let kept: Vec<_> = windows.iter().map(|w| w.reported.clone()).collect();
        let [lead, one, two] = windows;
        tokio::spawn({
            let book = book.clone();
            async move { reported_here(&book, &lead).await }
        });
        tokio::spawn({
            let (book, lines) = (book.clone(), lines.clone());
            async move {
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    tokio::spawn(tell_on(stream, lines.subscribe(), book.clone()));
                }
            }
        });
        for window in [one, two] {
            let stream = UnixStream::connect(&told).await.unwrap();
            tokio::spawn(async move {
                let tell = watch::channel(Shared::default()).0;
                hear(stream, &tell, &window).await
            });
        }
        // The window that follows and both that hear it listen.
        let at = std::time::Instant::now();
        while book.reported.receiver_count() < 3 {
            assert!(at.elapsed().as_secs() < 5, "windows connected");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let at_store = store.clone();
        tokio::task::spawn_blocking(move || report(&at_store, "shop.fix", true))
            .await
            .unwrap();
        let said = Reported {
            agent: "shop.fix".into(),
            fresh: true,
        };
        let at = std::time::Instant::now();
        loop {
            let got: Vec<Vec<Reported>> = (kept.iter())
                .map(|kept| kept.lock().unwrap().clone())
                .collect();
            if got.iter().all(|got| !got.is_empty()) {
                assert_eq!(got, vec![vec![said.clone()]; 3]);
                break;
            }
            assert!(at.elapsed().as_secs() < 5, "told: {got:?}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(wish);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
