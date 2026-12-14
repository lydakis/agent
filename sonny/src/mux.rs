//! Where a project's work is laid out: a terminal multiplexer the person
//! watches (Rex, Herdr or cmux). Each project has a home there (a Rex
//! session, a Herdr or cmux workspace), with a window per task and a block
//! labelled with each bot's name, so it can be found again by that name.
//! `Layout` keeps what Sonny does there; a `Backend` says how, in its
//! multiplexer's CLI.
use std::{
    collections::{HashMap, HashSet},
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant, SystemTime},
};

/// How long a multiplexer's CLI may take to answer: one whose server has
/// stopped answering is given up on, rather than holding Sonny's screen.
const ANSWER: Duration = Duration::from_secs(10);

/// `command`'s output, as `Command::output` gives it, unless the command
/// takes longer than [`ANSWER`]: then it is stopped, and that is the error.
pub fn output(command: &mut Command) -> std::io::Result<Output> {
    output_within(command, ANSWER)
}

fn output_within(command: &mut Command, limit: Duration) -> std::io::Result<Output> {
    let mut child = agent_client::process::spawn(
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )?;
    // Each pipe read to its end on a thread of its own, so a full one
    // never holds the other up.
    fn read(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<Vec<u8>> {
        let (sent, read) = mpsc::channel();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            let _ = sent.send(bytes);
        });
        read
    }
    let (stdout, stderr) = (read(child.stdout.take()), read(child.stderr.take()));
    let deadline = Instant::now() + limit;
    let read = |pipe: &mpsc::Receiver<Vec<u8>>| {
        pipe.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .ok()
    };
    let answered = 'answered: {
        let (Some(stdout), Some(stderr)) = (read(&stdout), read(&stderr)) else {
            break 'answered None;
        };
        // Its output closed, the command has all but exited.
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    break 'answered Some(Output {
                        status,
                        stdout,
                        stderr,
                    });
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(1))
                }
                _ => break 'answered None,
            }
        }
    };
    answered.ok_or_else(|| {
        let _ = child.kill();
        let _ = child.wait();
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("no answer in {limit:?}"),
        )
    })
}

/// A block as its multiplexer lists it.
#[derive(Clone)]
pub struct Block {
    pub id: String,
    pub label: String,
    pub window: String,
}

/// Where a block may go beside another: on a side, or floating over its
/// window, for a moment.
pub const SPLITS: [&str; 5] = ["right", "left", "above", "below", FLOAT];
pub const FLOAT: &str = "float";

/// Where `show_agent` puts a task.
pub enum Placement {
    Window,
    /// Beside a block (a bot's, by its label), on one side.
    Split {
        side: String,
        beside: String,
    },
}

/// How many of a project's task windows a lead keeps open, as VS Code's
/// `workbench.editor.limit` keeps editors: past `most`, opening one closes
/// the window the person used least recently. A window whose task needs
/// the person or failed is never closed for room, as VS Code keeps a dirty
/// editor; with no other, the limit is passed. A window the person has
/// not used yet is not one they used least recently: it opened on its
/// own, as a VS Code editor never does, and closing it would take new
/// work out of view before they saw it. It stays, and while only such
/// windows could make room a new task's window does not open, until the
/// person asks for it.
pub struct Room {
    /// Task windows at most, 0 for no limit.
    pub most: usize,
    /// The project whose tasks' windows count: `shop.fix` for `shop`.
    pub project: String,
    /// The lead's own tasks: only their windows count and close, as
    /// another lead of the folder shares the home and keeps its own.
    pub mine: HashSet<String>,
    /// Tasks whose window stays, by name.
    pub keep: HashSet<String>,
    /// When the person last used a task's window there, as its own Sonny
    /// saw it.
    pub used: Used,
    /// Whether a task's window says its task failed or needs the person,
    /// as its own Sonny last reported: it stays, also when the lead started
    /// again since and has not heard so itself.
    pub held: Held,
}

/// When the person last used a task's window, by its task.
pub type Used = Arc<dyn Fn(&str) -> Option<SystemTime> + Send + Sync>;
/// Whether a task's window holds its place, by its task.
pub type Held = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Where a lead keeps which of its tasks' windows it closed for room, so
/// that a lead started again still opens one the person asks to see.
#[derive(Clone)]
pub struct Aside {
    pub was: Held,
    pub set: SetAside,
}

/// Mark a task's window as closed for room, or not.
pub type SetAside = Arc<dyn Fn(&str, bool) + Send + Sync>;

/// What [`Layout::show_task`] did.
#[derive(Debug, PartialEq)]
pub enum Shown {
    /// The task had a window already.
    Had,
    /// The task's window was closed for room, and opens again only when
    /// the person asks for it.
    Aside,
    /// A window opened, closing these tasks' for room.
    Opened(Vec<String>),
    /// No window opened: only windows the person has not used yet could
    /// have made room. It opens when the person asks for it.
    NoRoom,
}

/// Where each block sits, by label: its window, counted from 1, and in a
/// split, its side of its neighbour (`right of`, `below`, … a label).
pub type Places = HashMap<String, (usize, Option<(String, String)>)>;

pub trait Backend: Send {
    /// The project's home as the person reads it: `Rex session shop`.
    fn home(&self) -> String;
    /// Whether that home is the one Sonny runs in.
    fn here(&self) -> bool;
    /// Whether that home was made just now, with a shell nobody asked for.
    fn made(&self) -> bool;
    /// The home's blocks, in the multiplexer's order, or why they could
    /// not be read.
    fn blocks(&self) -> Result<Vec<Block>, String>;
    /// Resolve identities over the raw listing, including on a cache hit:
    /// a program switch need not change any multiplexer label. When Some,
    /// only these confirmed block IDs may be closed as tasks.
    fn identify(&self, _listed: &mut [Block]) -> Option<HashSet<String>> {
        None
    }
    /// What a [`window`](Self::window) opened `block` in, which counts and
    /// closes as one against a lead's [`Room`]: its window, where a window
    /// holds blocks side by side (Rex's windows, Herdr's tabs).
    fn tab(&self, block: &Block) -> String {
        block.window.clone()
    }
    fn close_block(&self, block: &str);
    /// Once a replacement exists, don't keep using a block we are
    /// about to close as the session selector.
    fn replaced(&mut self, _old: &str, _new: &str) {}
    fn rename_block(&self, block: &str, label: &str);
    fn rename_window(&self, window: &str, name: &str);
    /// A new window named `name` whose one block, labelled `label`, runs
    /// `command`, leaving the person's focus where it is. The block goes
    /// with the command. Returns the block's ID.
    fn window(&self, label: &str, name: &str, command: &[String]) -> Result<String, String>;
    /// A new block beside `anchor`, on `side` (`right`, `left`, `above`,
    /// `below`), as `window` makes one.
    fn split(
        &self,
        anchor: &str,
        side: &str,
        label: &str,
        command: &[String],
    ) -> Result<String, String>;
    /// A new block floating over `anchor`'s window, as `split` makes one.
    /// A multiplexer that cannot float one splits it on the right.
    fn float(&self, anchor: &str, label: &str, command: &[String]) -> Result<String, String> {
        self.split(anchor, "right", label, command)
    }
    /// Bring the block into view: its window made the one shown.
    fn focus(&self, block: &Block) -> Result<(), String>;
    /// The block Sonny itself runs in, when in this home.
    fn own_block(&self) -> Option<String>;
    fn places(&self) -> Result<Places, String>;
    /// The home, to find again.
    fn place(&self) -> Place;
    /// Where the multiplexer says what changes in the home, when it can.
    fn watch(&self) -> Option<Watch> {
        None
    }
}

/// A multiplexer's news of what changes in a home, one JSON object a line,
/// so that the blocks listed once are listed again only once one changed.
/// The host's events say that something changed, not what: the home is
/// read again whole, as Herdr's and cmux's event docs ask of a client
/// that keeps their state.
pub struct Watch {
    pub from: Stream,
    /// What a line says.
    pub heard: Box<dyn Fn(&serde_json::Value) -> Heard + Send>,
}

pub enum Stream {
    /// A command that prints the news until it is stopped.
    Command(Command),
    /// A socket that sends the news once asked, by the line given.
    Socket(PathBuf, String),
}

#[derive(Debug, PartialEq)]
pub enum Heard {
    /// Something in the home may have changed.
    Changed,
    /// Nothing that moves a block, said by a stream that is up.
    Same,
    /// The terminal moved to another home. Start the watch there when
    /// the layout is next used.
    Moved,
    /// The stream will say no more.
    Over,
}

/// What a home's watch has heard: whether it is up, and how many times the
/// home changed, which what was read before is checked against.
#[derive(Default)]
struct News {
    up: AtomicBool,
    moved: AtomicBool,
    changes: AtomicU64,
}

impl News {
    fn changes(&self) -> u64 {
        self.changes.load(Ordering::Acquire)
    }

    fn changed(&self) {
        self.changes.fetch_add(1, Ordering::AcqRel);
    }
}

/// What a watch holds open, closed with its layout.
enum Watching {
    Command(Child),
    Socket(UnixStream),
}

impl Watching {
    fn close(self) {
        match self {
            Self::Command(mut child) => {
                let _ = child.kill();
                let _ = child.wait();
            }
            Self::Socket(socket) => {
                let _ = socket.shutdown(std::net::Shutdown::Both);
            }
        }
    }
}

/// The watch's stream, opened on its own thread so that a host slow to
/// take it holds up no work. Once the layout is gone, one opened after
/// is closed at once.
#[derive(Default)]
struct Following {
    gone: bool,
    stream: Option<Watching>,
}

/// A project's home, as one of its Sonny windows found it in the
/// person's terminal: kept so that an agent's `show_agent` calls go
/// there, to that multiplexer, instead of one guessed from where the
/// lookout answering them runs, which is in neither.
#[derive(Clone, Debug, PartialEq)]
pub enum Place {
    Herdr {
        workspace: String,
    },
    Cmux {
        workspace: String,
    },
    Rex {
        /// Rex accepts the window's full block ID as a session selector.
        /// Keep that, not a snapshot of the session it happened to be in.
        session: String,
        host: Option<String>,
    },
}

impl Place {
    /// One file a project of a daemon, under `~/.agent/sonny/places`.
    fn file(socket: &Path, project: &str) -> Option<PathBuf> {
        let socket = std::fs::canonicalize(socket).unwrap_or_else(|_| socket.to_owned());
        let key = crate::project::fingerprint(&format!("{}\n{project}", socket.display()));
        let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
        Some(PathBuf::from(home).join(format!(".agent/sonny/places/{key}.json")))
    }

    fn json(&self) -> serde_json::Value {
        match self {
            Self::Herdr { workspace } => {
                serde_json::json!({"multiplexer": "herdr", "workspace": workspace})
            }
            Self::Cmux { workspace } => {
                serde_json::json!({"multiplexer": "cmux", "workspace": workspace})
            }
            Self::Rex { session, host } => {
                serde_json::json!({"multiplexer": "rex", "session": session, "host": host})
            }
        }
    }

    /// A window's place, or none, as `--window-place` carries it.
    pub fn encode(place: &Option<Place>) -> String {
        place
            .as_ref()
            .map_or(serde_json::Value::Null, Place::json)
            .to_string()
    }

    pub fn decode(text: &str) -> Option<Option<Place>> {
        let json: serde_json::Value = serde_json::from_str(text).ok()?;
        match json.is_null() {
            true => Some(None),
            false => Place::of(&json).map(Some),
        }
    }

    fn of(json: &serde_json::Value) -> Option<Self> {
        let text = |key: &str| json[key].as_str().map(str::to_owned);
        match json["multiplexer"].as_str()? {
            "herdr" => Some(Self::Herdr {
                workspace: text("workspace")?,
            }),
            "cmux" => Some(Self::Cmux {
                workspace: text("workspace")?,
            }),
            "rex" => Some(Self::Rex {
                session: text("session")?,
                host: text("host"),
            }),
            _ => None,
        }
    }
}

/// One of a project's Sonny windows, as the person last used it: its
/// process, the agent it shows, when, and where it is, `None` for a
/// terminal in no multiplexer.
#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    pub pid: u32,
    pub bot: String,
    pub used_ms: u64,
    pub place: Option<Place>,
}

/// A project's Sonny windows, newest use first, from the project's file.
fn windows(file: &Path) -> Vec<Window> {
    let json: serde_json::Value = (std::fs::read(file).ok())
        .and_then(|text| serde_json::from_slice(&text).ok())
        .unwrap_or_default();
    let mut windows: Vec<Window> = (json["windows"].as_array().into_iter().flatten())
        .filter_map(|window| {
            Some(Window {
                pid: u32::try_from(window["pid"].as_u64()?).ok()?,
                bot: window["bot"].as_str().unwrap_or_default().to_owned(),
                used_ms: window["used_ms"].as_u64()?,
                place: Place::of(&window["place"]),
            })
        })
        .collect();
    windows.sort_by_key(|window| std::cmp::Reverse(window.used_ms));
    windows
}

/// Whether process `pid` still runs: one this user may not signal runs too.
fn alive(pid: u32) -> bool {
    // 0 is a window closed by the process that goes on as another Sonny,
    // and `kill(0, …)` would ask about this process group instead.
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid == 0 {
        return false;
    }
    // SAFETY: signal 0 checks the process without sending it anything,
    // and `kill` reads nothing of this process's memory.
    let signalled = unsafe { libc::kill(pid, 0) } == 0;
    signalled || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// The window the person used last: the newest of those still open, else
/// the newest of all, and whether it is still open. As tmux acts on the
/// client used most recently when a command names none, this is where an
/// agent's window opens and its lead's new tabs go: the window being
/// typed in, not one in another terminal that only laid the project out
/// first.
fn latest_in(file: &Path, alive: impl Fn(u32) -> bool) -> Option<(Window, bool)> {
    let windows = windows(file);
    if let Some(open) = windows.iter().find(|window| alive(window.pid)) {
        return Some((open.clone(), true));
    }
    windows.into_iter().next().map(|window| (window, false))
}

/// Whether a Sonny window of `project` on the daemon at `socket` has
/// noted where it is.
pub fn noted(socket: &Path, project: &str) -> bool {
    Place::file(socket, project).is_some_and(|file| file.is_file())
}

pub fn latest(socket: &Path, project: &str) -> Option<(Window, bool)> {
    latest_in(&Place::file(socket, project)?, alive)
}

/// The window an agent acts in: the open one the person used last among
/// those showing it, else among those showing the agent that made it, and
/// so on up `chain` (the agent first, then its makers); else the project's
/// window used last. So an agent spoken to in one terminal acts there
/// while another terminal talks to another of the project's agents.
fn latest_for_in(
    file: &Path,
    chain: &[String],
    alive: impl Fn(u32) -> bool,
) -> Option<(Window, bool)> {
    let windows = windows(file);
    for bot in chain {
        if let Some(open) = (windows.iter()).find(|window| window.bot == *bot && alive(window.pid))
        {
            return Some((open.clone(), true));
        }
    }
    latest_in(file, alive)
}

pub fn latest_for(socket: &Path, project: &str, chain: &[String]) -> Option<(Window, bool)> {
    latest_for_in(&Place::file(socket, project)?, chain, alive)
}

/// Notes that the person used this window of `project`'s just now, at
/// `place`. The windows since closed go, but for the newest, whose place
/// still counts once every window is closed.
fn mark_in(file: &Path, me: Window, alive: impl Fn(u32) -> bool) {
    let mut kept: Vec<Window> = Vec::new();
    let mut closed = false;
    for window in windows(file) {
        if window.pid == me.pid {
            continue;
        }
        if alive(window.pid) {
            kept.push(window);
        } else if !closed {
            closed = true;
            kept.push(window);
        }
    }
    kept.insert(0, me);
    write(file, &kept);
}

/// Notes that window `me` of the project closed, though its process goes
/// on as another agent's Sonny (`exec` keeps the process): its place
/// stays, as a closed window's.
fn retire_in(file: &Path, me: u32) {
    let mut windows = windows(file);
    if !windows.iter().any(|window| window.pid == me) {
        return;
    }
    for window in windows.iter_mut().filter(|window| window.pid == me) {
        window.pid = 0;
    }
    write(file, &windows);
}

fn write(file: &Path, windows: &[Window]) {
    let list: Vec<serde_json::Value> = (windows.iter())
        .map(|window| {
            serde_json::json!({
                "pid": window.pid,
                "bot": window.bot,
                "used_ms": window.used_ms,
                "place": window.place.as_ref().map(Place::json),
            })
        })
        .collect();
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // Two windows writing at once can drop the other's line: it is written
    // again the next time the person uses that window.
    let temp = file.with_extension(format!("{}.tmp", std::process::id()));
    let json = serde_json::json!({ "windows": list });
    if std::fs::write(&temp, format!("{json}\n")).is_ok() {
        let _ = std::fs::rename(&temp, file);
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// This Sonny window of a project, noted as the one the person uses each
/// time they do, at most once a second. The note is a file of the
/// project's, written beside the window's loop, never on it: on a disk
/// another process keeps busy syncing, opening and renaming a file can wait
/// half a second, and every key typed meanwhile would wait with it.
pub struct Marker {
    noted: std::sync::Arc<Noted>,
    last: Option<Instant>,
}

/// What a [`Marker`] notes, and whether a note is on its way to the file.
struct Noted {
    window: std::sync::Mutex<Noting>,
    /// A note is on its way and not begun: a use meanwhile is in it, as its
    /// time is read when it is written.
    coming: std::sync::atomic::AtomicBool,
}

struct Noting {
    file: PathBuf,
    /// The agent this window shows.
    bot: String,
    place: Option<Place>,
    /// A window of an agent, not a lead, takes the place of the project's
    /// window used last, since it opened in that one's home.
    follows: bool,
    /// The window closed ([`Marker::retire`]): a note still on its way
    /// notes nothing.
    retired: bool,
}

impl Marker {
    fn new(file: PathBuf, bot: &str, place: Option<Place>, follows: bool) -> Self {
        let window = Noting {
            file,
            bot: bot.to_owned(),
            place,
            follows,
            retired: false,
        };
        Self {
            noted: std::sync::Arc::new(Noted {
                window: std::sync::Mutex::new(window),
                coming: std::sync::atomic::AtomicBool::new(false),
            }),
            last: None,
        }
    }

    fn noting(&self) -> std::sync::MutexGuard<'_, Noting> {
        self.noted.window.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A lead's window, laid out at `place` or in no multiplexer.
    pub fn lead(socket: &Path, project: &str, bot: &str, place: Option<Place>) -> Option<Self> {
        Some(Self::new(Place::file(socket, project)?, bot, place, false))
    }

    /// The window of one of the project's agents, not its lead.
    /// `given` comes from the window that opened this one or the window
    /// this one replaced in the same terminal (`/switch`).
    pub fn agent(
        socket: &Path,
        project: &str,
        bot: &str,
        layout: bool,
        host: Option<&str>,
        given: Option<Option<Place>>,
    ) -> Option<Self> {
        let here = layout.then(|| current(host)).flatten();
        // A Rex child inherits the server, not its parent's selector.
        // The controller itself keeps --rex-host across /switch: its
        // local terminal block cannot identify a block on that server.
        let given = match (&here, host, given) {
            (Some(Kind::Rex(_)), None, place) => {
                let host = match place {
                    Some(Some(Place::Rex { host, .. })) => host,
                    _ => None,
                };
                Some(crate::rex::block().map(|session| Place::Rex { session, host }))
            }
            (None, None, Some(Some(Place::Rex { .. }))) if layout => Some(None),
            (_, _, place) => place,
        };
        let follows = here.is_some() && given.is_none();
        Some(Self::new(
            Place::file(socket, project)?,
            bot,
            given.flatten(),
            follows,
        ))
    }

    /// Where this window is, once known: handed to the Sonny that
    /// replaces it in the same terminal.
    pub fn known(&self) -> Option<Option<Place>> {
        let noting = self.noting();
        (!noting.follows).then(|| noting.place.clone())
    }

    /// Typing: noted at most once a second.
    pub fn used(&mut self) {
        if self
            .last
            .is_some_and(|last| last.elapsed() < Duration::from_secs(1))
        {
            return;
        }
        self.used_now();
    }

    /// A click, a paste, Enter or the window coming to the front: noted
    /// at once, as the person may have just come back from another window,
    /// beside the window's loop where it runs on one.
    pub fn used_now(&mut self) {
        self.last = Some(Instant::now());
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.noting().note();
            return;
        };
        if self
            .noted
            .coming
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let noted = self.noted.clone();
        // One note waits at most: the flag stays up until this one holds
        // the window, so uses meanwhile ride on it, and one after it is
        // taken notes again behind it.
        runtime.spawn_blocking(move || {
            let mut window = noted.window.lock().unwrap_or_else(|e| e.into_inner());
            noted
                .coming
                .store(false, std::sync::atomic::Ordering::SeqCst);
            window.note();
        });
    }

    /// Noted now, on this thread: as a window opens, before what it opens
    /// reads where it is.
    pub fn mark(&mut self) {
        self.last = Some(Instant::now());
        self.noting().note();
    }

    /// This window is gone, though its process goes on as another
    /// agent's Sonny, which marks itself; a note still on its way notes
    /// nothing.
    pub fn retire(&self) {
        let mut noting = self.noting();
        noting.retired = true;
        retire_in(&noting.file, std::process::id());
    }
}

impl Noting {
    fn note(&mut self) {
        if self.retired {
            return;
        }
        // An agent's window Sonny opens is told its home; one opened by
        // hand in a multiplexer was most likely opened in the home of the
        // window used last that is in one, open or since closed. That home
        // is its own from then on, wherever the person goes after.
        if self.follows {
            let windows = windows(&self.file);
            let opened_in = (windows.iter())
                .find(|window| window.place.is_some() && alive(window.pid))
                .or_else(|| windows.iter().find(|window| window.place.is_some()))
                .cloned();
            let Some(window) = opened_in else {
                return;
            };
            self.place = window.place;
            self.follows = false;
        }
        let place = self.place.clone();
        let me = Window {
            pid: std::process::id(),
            bot: self.bot.clone(),
            used_ms: now_ms(),
            place,
        };
        mark_in(&self.file, me, alive);
    }
}

/// Whether the window `lead` acts in ([`latest_for`]) is in `home`, the
/// home of this lead's window (that window, or an agent's in the same
/// home), or no open window is known: only then does the lead's new work
/// open there.
pub fn mine(socket: &Path, project: &str, lead: &str, home: &Place) -> bool {
    Place::file(socket, project)
        .is_none_or(|file| mine_in(&file, std::process::id(), lead, home, alive))
}

fn mine_in(file: &Path, me: u32, lead: &str, home: &Place, alive: impl Fn(u32) -> bool) -> bool {
    latest_for_in(file, &[lead.to_owned()], alive).is_none_or(|(window, open)| {
        !open || window.pid == me || window.place.as_ref() == Some(home)
    })
}

pub struct Layout {
    backend: Box<dyn Backend>,
    /// Each task's block, by bot name.
    blocks: HashMap<String, String>,
    closable: Option<HashSet<String>>,
    /// The blocks a home made just now came with, closed once something
    /// is placed in it.
    spare: Vec<String>,
    /// The home's blocks and places as last read, with the changes the
    /// watch had heard of by then.
    listed: Option<(u64, Vec<Block>)>,
    placed: Option<(u64, Places)>,
    news: Arc<News>,
    following: Arc<Mutex<Following>>,
    /// When Sonny last opened or brought each task's window into view.
    used: HashMap<String, SystemTime>,
    /// Tasks whose window was closed for room ([`Room`]), and where they
    /// are kept past this Sonny, when they are.
    aside: HashSet<String>,
    kept: Option<Aside>,
}

impl Drop for Layout {
    fn drop(&mut self) {
        let mut following = self.following.lock().unwrap_or_else(|e| e.into_inner());
        following.gone = true;
        if let Some(stream) = following.stream.take() {
            stream.close();
        }
    }
}

impl Layout {
    /// Where its home is, to be kept for the window that laid it out.
    pub fn kept(&self) -> Place {
        self.backend.place()
    }

    pub fn new(backend: Box<dyn Backend>) -> Self {
        let spare = match backend.made() {
            true => (backend.blocks().unwrap_or_default().into_iter())
                .map(|b| b.id)
                .collect(),
            false => Vec::new(),
        };
        Self {
            backend,
            blocks: HashMap::new(),
            closable: None,
            spare,
            listed: None,
            placed: None,
            news: Arc::default(),
            following: Arc::default(),
            used: HashMap::new(),
            aside: HashSet::new(),
            kept: None,
        }
    }

    /// Keep which tasks' windows were closed for room in `kept` too.
    pub fn keep_aside(&mut self, kept: Aside) {
        self.kept = Some(kept);
    }

    fn set_aside(&mut self, bot: &str, aside: bool) {
        let changed = match aside {
            true => self.aside.insert(bot.to_owned()),
            false => self.aside.remove(bot),
        };
        if let Some(kept) = &self.kept
            && (changed || (kept.was)(bot) != aside)
        {
            (kept.set)(bot, aside);
        }
    }

    /// Follow the home's news, when its multiplexer gives it: from then
    /// on, what was read is read again only once the news says the home
    /// changed. The first line heard says the stream is up; until then,
    /// and once it ends, the home is read again for each batch of work.
    pub fn watch(&mut self) {
        let Some(Watch { from, heard }) = self.backend.watch() else {
            return;
        };
        let news = self.news.clone();
        let following = self.following.clone();
        std::thread::spawn(move || {
            let (stream, lines): (_, Box<dyn BufRead + Send>) = match from {
                Stream::Command(mut command) => {
                    let Ok(mut child) = agent_client::process::spawn(
                        command
                            .stdin(Stdio::null())
                            .stdout(Stdio::piped())
                            .stderr(Stdio::null()),
                    ) else {
                        return;
                    };
                    let Some(out) = child.stdout.take() else {
                        return;
                    };
                    (Watching::Command(child), Box::new(BufReader::new(out)))
                }
                Stream::Socket(path, ask) => {
                    let Ok(mut socket) = UnixStream::connect(&path) else {
                        return;
                    };
                    let Ok(kept) = socket.try_clone() else {
                        return;
                    };
                    if writeln!(socket, "{ask}").is_err() {
                        return;
                    }
                    (Watching::Socket(kept), Box::new(BufReader::new(socket)))
                }
            };
            {
                let mut following = following.lock().unwrap_or_else(|e| e.into_inner());
                if following.gone {
                    stream.close();
                    return;
                }
                following.stream = Some(stream);
            }
            let mut moved = false;
            for line in lines.lines() {
                let Ok(line) = line else { break };
                let said = serde_json::from_str(&line).map_or(Heard::Changed, |line| heard(&line));
                if matches!(said, Heard::Over | Heard::Moved) {
                    moved = said == Heard::Moved;
                    break;
                }
                // Up just now: what was read before it may have missed a
                // change, so it is read again.
                if !news.up.swap(true, Ordering::AcqRel) || said == Heard::Changed {
                    news.changed();
                }
            }
            news.up.store(false, Ordering::Release);
            news.changed();
            if moved {
                let stream = following
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .stream
                    .take();
                if let Some(stream) = stream {
                    stream.close();
                }
                news.moved.store(true, Ordering::Release);
            }
        });
    }

    /// Ready for a batch of work: with no news followed, what was read
    /// before may be out of date, so it is read again when next asked.
    pub fn fresh(&mut self) {
        if self.news.moved.swap(false, Ordering::AcqRel) {
            self.watch();
        }
        if !self.news.up.load(Ordering::Acquire) {
            self.listed = None;
            self.placed = None;
        }
    }

    /// The home's blocks, as last read unless the home changed since. A
    /// read that failed is none, and tried again when next asked.
    fn listed(&mut self) -> Vec<Block> {
        self.try_listed().unwrap_or_default()
    }

    fn try_listed(&mut self) -> Result<Vec<Block>, String> {
        let now = self.news.changes();
        let mut blocks = match &self.listed {
            Some((at, blocks)) if *at == now => blocks.clone(),
            _ => {
                let blocks = self.backend.blocks()?;
                self.listed = Some((now, blocks.clone()));
                blocks
            }
        };
        self.closable = self.backend.identify(&mut blocks);
        if self.closable.is_some() {
            // A block ID kept across /switch is no longer the old agent's.
            let identities: HashMap<_, _> = blocks.iter().map(|b| (&b.id, &b.label)).collect();
            self.blocks
                .retain(|bot, id| identities.get(&*id) == Some(&bot));
        }
        Ok(blocks)
    }

    /// What Sonny itself changes is read again after.
    fn forget(&mut self) {
        self.listed = None;
        self.placed = None;
    }

    /// A close or rename is not confirmed by its multiplexer, so the
    /// home is read again after rather than guessed.
    fn close_block(&mut self, block: &str) {
        if self.closable.as_ref().is_none_or(|ids| ids.contains(block)) {
            self.backend.close_block(block);
            self.forget();
        }
    }

    fn rename_block(&mut self, block: &str, label: &str) {
        self.backend.rename_block(block, label);
        self.forget();
    }

    /// Close the shell a home made just now came with, now that it holds
    /// something of its own.
    fn tidy(&mut self) {
        for block in std::mem::take(&mut self.spare) {
            // A new session's initial shell, not a task identified by name.
            self.backend.close_block(&block);
            self.forget();
        }
    }

    pub fn home(&self) -> String {
        self.backend.home()
    }

    pub fn here(&self) -> bool {
        self.backend.here()
    }

    /// Whether its home was made just now.
    pub fn made(&self) -> bool {
        self.backend.made()
    }

    /// A block already labelled with the bot's name.
    fn adopt(&mut self, bot: &str, listed: &[Block]) -> bool {
        let Some(found) = listed.iter().find(|b| b.label == bot) else {
            return false;
        };
        self.blocks.insert(bot.to_owned(), found.id.clone());
        true
    }

    /// A window for the task running `command`, named `name`, unless the
    /// task has a block already. Returns whether one was opened. The
    /// person's focus stays where it is.
    pub fn show(&mut self, bot: &str, name: &str, command: &[String]) -> Result<bool, String> {
        let listed = self.listed();
        if let Some(block) = self.blocks.get(bot)
            && listed.iter().any(|b| &b.id == block)
        {
            return Ok(false);
        }
        if self.adopt(bot, &listed) {
            return Ok(false);
        }
        self.place(bot, name, command, &Placement::Window)?;
        Ok(true)
    }

    /// A window for the task running `command`, named `name`, as
    /// [`show`](Self::show) opens one, within `room`. A task whose window
    /// was closed for room stays without one until `asked`: the person
    /// asked to see it.
    pub fn show_task(
        &mut self,
        bot: &str,
        name: &str,
        command: &[String],
        room: &Room,
        asked: bool,
    ) -> Result<Shown, String> {
        let listed = self.listed();
        if let Some(block) = self.blocks.get(bot)
            && listed.iter().any(|b| &b.id == block)
        {
            return Ok(Shown::Had);
        }
        if self.adopt(bot, &listed) {
            return Ok(Shown::Had);
        }
        if self.aside(bot) && !asked {
            return Ok(Shown::Aside);
        }
        let Some(closed) = self.make_room(bot, &listed, room, asked) else {
            self.set_aside(bot, true);
            return Ok(Shown::NoRoom);
        };
        self.place(bot, name, command, &Placement::Window)?;
        self.set_aside(bot, false);
        Ok(Shown::Opened(closed))
    }

    /// The tasks whose window this layout set aside, and where a lead
    /// keeps them across a restart, for [`Worker::aside`].
    fn asides(&self) -> (HashSet<String>, Option<Aside>) {
        (self.aside.clone(), self.kept.clone())
    }

    /// Whether the task's window was closed for room.
    pub fn aside(&self, bot: &str) -> bool {
        self.aside.contains(bot) || self.kept.as_ref().is_some_and(|kept| (kept.was)(bot))
    }

    /// Close the windows the person used least recently, so that one more
    /// for `bot` keeps the project's within `room`. A window counts once,
    /// with every task placed in it, and closes whole. Returns their tasks;
    /// or none, closing nothing, when windows the person has not used yet
    /// stand in the way of the room and they did not ask for this one.
    fn make_room(
        &mut self,
        bot: &str,
        listed: &[Block],
        room: &Room,
        asked: bool,
    ) -> Option<Vec<String>> {
        if room.most == 0 {
            return Some(Vec::new());
        }
        let tasks = format!("{}.", room.project);
        let task = |label: &str| {
            label.starts_with(&tasks)
                && !crate::project::is_lead(label)
                && room.mine.contains(label)
                && label != bot
        };
        // Each window and its tasks; a task window holds this lead's tasks
        // alone (a task split beside its lead is the lead's).
        let mut windows: Vec<(&str, Vec<&str>)> = Vec::new();
        let mut others: HashSet<&str> = HashSet::new();
        let tabs: Vec<String> = listed.iter().map(|block| self.backend.tab(block)).collect();
        for (block, tab) in listed.iter().zip(&tabs) {
            let label = block.label.as_str();
            if !task(label)
                || self
                    .closable
                    .as_ref()
                    .is_some_and(|ids| !ids.contains(&block.id))
            {
                others.insert(tab);
                continue;
            }
            match windows.iter_mut().find(|(window, _)| *window == tab) {
                Some((_, labels)) => labels.push(label),
                None => windows.push((tab, vec![label])),
            }
        }
        windows.retain(|(window, _)| !others.contains(window));
        for (_, labels) in &mut windows {
            labels.sort_unstable();
            labels.dedup();
        }
        let over = (windows.len() + 1).saturating_sub(room.most);
        if over == 0 {
            return Some(Vec::new());
        }
        let (mut spare, mut unseen) = (Vec::<(SystemTime, Vec<&str>)>::new(), false);
        for (_, labels) in windows {
            let holds = |label: &&str| room.keep.contains(*label) || (room.held)(label);
            if labels.iter().any(holds) {
                continue;
            }
            let used = (labels.iter())
                .filter_map(|label| self.used.get(*label).copied().max((room.used)(label)))
                .max();
            match used {
                Some(used) => spare.push((used, labels)),
                None => unseen = true,
            }
        }
        if spare.len() < over && unseen && !asked {
            return None;
        }
        spare.sort_unstable();
        let mut closed: Vec<String> = (spare.into_iter().take(over))
            .flat_map(|(_, labels)| labels)
            .map(str::to_owned)
            .collect();
        closed.sort_unstable();
        closed.dedup();
        for bot in &closed {
            self.close(bot);
            self.set_aside(bot, true);
        }
        Some(closed)
    }

    /// Open the task's block where asked, closing any it had.
    pub fn place(
        &mut self,
        bot: &str,
        name: &str,
        command: &[String],
        placement: &Placement,
    ) -> Result<(), String> {
        // A failed listing is not an empty home. Do not create a duplicate
        // or try to mutate a session that cannot be identified.
        let listed = self.try_listed()?;
        // What it stands beside is found before its own block closes, so a
        // split with nothing to stand beside leaves the agent's window open.
        let anchor = match placement {
            Placement::Window => None,
            Placement::Split { beside, .. } => Some(
                listed
                    .iter()
                    .find(|b| &b.label == beside && b.label != bot)
                    .map(|b| b.id.clone())
                    .ok_or(format!("no block labelled {beside} in {}", self.home()))?,
            ),
        };
        let prior = || {
            listed
                .iter()
                .filter(|b| b.label == bot && Some(&b.id) != anchor.as_ref())
        };
        // A Rex block may be the selector for the whole operation.
        // Leave it in place if the replacement cannot be opened.
        let rex = matches!(self.kept(), Place::Rex { .. });
        if !rex {
            for old in prior() {
                self.close_block(&old.id);
            }
        }
        let block = match (placement, anchor.as_deref()) {
            (Placement::Split { side, .. }, Some(anchor)) => match side.as_str() {
                FLOAT => (self.backend).float(anchor, bot, command)?,
                side => (self.backend).split(anchor, side, bot, command)?,
            },
            _ => self.backend.window(bot, name, command)?,
        };
        if rex {
            for old in prior().filter(|old| old.id != block) {
                if self
                    .closable
                    .as_ref()
                    .is_some_and(|ids| !ids.contains(&old.id))
                {
                    continue;
                }
                self.backend.replaced(&old.id, &block);
                self.close_block(&old.id);
            }
        }
        self.forget();
        self.blocks.insert(bot.to_owned(), block);
        self.tidy();
        Ok(())
    }

    /// Each window and the labels of its blocks, in the multiplexer's order.
    pub fn windows(&mut self) -> Vec<(String, Vec<String>)> {
        let mut windows: Vec<(String, Vec<String>)> = Vec::new();
        for block in self.listed() {
            match windows
                .iter_mut()
                .find(|(window, _)| *window == block.window)
            {
                Some((_, labels)) => labels.push(block.label),
                None => windows.push((block.window, vec![block.label])),
            }
        }
        windows
    }

    /// Where each block sits, as last read unless the home changed since.
    /// A read that failed is nowhere, and tried again when next asked.
    pub fn places(&mut self) -> Places {
        let now = self.news.changes();
        if let Some((at, places)) = &self.placed
            && *at == now
        {
            return places.clone();
        }
        let Ok(places) = self.backend.places() else {
            return Places::new();
        };
        self.placed = Some((now, places.clone()));
        places
    }

    pub fn rename_window(&self, window: &str, name: &str) {
        self.backend.rename_window(window, name);
    }

    /// Bring the bot's block into view where the person watches.
    pub fn focus(&mut self, bot: &str) -> Result<(), String> {
        let listed = self.listed();
        let known = self.blocks.get(bot).cloned();
        let block = (listed.iter())
            .find(|b| Some(&b.id) == known.as_ref())
            .or_else(|| listed.iter().find(|b| b.label == bot))
            .ok_or_else(|| format!("{bot} has no tab in {}", self.home()))?;
        self.backend.focus(block)?;
        self.used.insert(bot.to_owned(), SystemTime::now());
        Ok(())
    }

    /// Take on the block Sonny itself runs in, when in this home, named
    /// after the bot.
    pub fn adopt_own(&mut self, bot: &str) {
        let mine = self.backend.own_block();
        let listed = self.listed();
        let own = listed
            .iter()
            .find(|b| mine.as_ref().is_some_and(|mine| &b.id == mine))
            .or_else(|| listed.iter().find(|b| b.label == bot));
        let Some(own) = own else {
            return;
        };
        // A Rex pane may already have a name the person gave it.
        if own.label != bot && !matches!(self.kept(), Place::Rex { .. }) {
            self.rename_block(&own.id, bot);
        }
        self.blocks.insert(bot.to_owned(), own.id.clone());
    }

    /// Close the block this Sonny runs in, when it is `bot`'s, as its lead
    /// labeled it, as the lead would ([`Layout::close`]). One the person
    /// switched to `bot`, or opened on it by hand, is left as it is.
    /// Whether it closed.
    pub fn close_own(&mut self, bot: &str) -> bool {
        let Some(mine) = self.backend.own_block() else {
            return false;
        };
        if matches!(self.kept(), Place::Rex { .. }) {
            // The terminal itself knows its current bot. Only its own
            // original task label, never another pane with the same name.
            if self
                .backend
                .blocks()
                .is_ok_and(|blocks| blocks.iter().any(|b| b.id == mine && b.label == bot))
            {
                self.backend.close_block(&mine);
                self.forget();
                return true;
            }
            return false;
        }
        if !(self.listed().iter()).any(|b| b.id == mine && b.label == bot) {
            return false;
        }
        self.close(bot);
        true
    }

    /// Close every other block labelled with the bot's name, as one Sonny
    /// opened for the task while this one placed it.
    pub fn close_others(&mut self, bot: &str) {
        let listed = self.listed();
        let Some(mine) = self.blocks.get(bot).cloned() else {
            return;
        };
        for other in listed
            .into_iter()
            .filter(|b| b.label == bot && b.id != mine)
        {
            self.close_block(&other.id);
        }
    }

    /// Close a task's block, as when it is done or its bot is deleted.
    pub fn close(&mut self, bot: &str) {
        let listed = self.listed();
        let known = self.blocks.remove(bot);
        self.used.remove(bot);
        self.set_aside(bot, false);
        for block in
            (listed.into_iter()).filter(|b| b.label == bot || Some(&b.id) == known.as_ref())
        {
            self.close_block(&block.id);
        }
    }
}

/// A job for a [`Worker`]'s layout.
type Job = Box<dyn FnOnce(&mut Layout) + Send>;

enum Work {
    Job(Job),
    /// Naming the windows, which one sent after it makes needless.
    Names(Job),
    /// Reading where each block sits again.
    Places,
}

/// A [`Layout`] worked on a thread of its own, so that no multiplexer
/// call holds up Sonny's screen: jobs run in the order they are sent,
/// a naming of the windows that another follows is skipped, and where
/// each block sits is kept to be read at once. It follows the home's
/// news, so what nothing changed is not read again.
pub struct Worker {
    work: mpsc::Sender<Work>,
    home: String,
    here: bool,
    places: Arc<Mutex<Places>>,
    /// The tasks whose window was set aside for room, as the last batch
    /// of work left them.
    aside: Arc<Mutex<(HashSet<String>, Option<Aside>)>>,
}

impl Worker {
    pub fn new(layout: Layout) -> Self {
        let (work, queue) = mpsc::channel::<Work>();
        let places = Arc::new(Mutex::new(Places::new()));
        let kept = places.clone();
        let aside = Arc::new(Mutex::new(layout.asides()));
        let asides = aside.clone();
        let (home, here) = (layout.home(), layout.here());
        std::thread::spawn(move || {
            let mut layout = layout;
            layout.watch();
            while let Ok(first) = queue.recv() {
                let batch: Vec<Work> = std::iter::once(first).chain(queue.try_iter()).collect();
                layout.fresh();
                let last_names = batch.iter().rposition(|w| matches!(w, Work::Names(_)));
                let read = batch.iter().any(|w| matches!(w, Work::Places));
                for (n, work) in batch.into_iter().enumerate() {
                    match work {
                        Work::Job(job) => job(&mut layout),
                        Work::Names(job) if Some(n) == last_names => job(&mut layout),
                        Work::Names(_) | Work::Places => {}
                    }
                }
                if read {
                    let read = layout.places();
                    if let Ok(mut places) = kept.lock() {
                        *places = read;
                    }
                }
                if let Ok(mut aside) = asides.lock() {
                    *aside = layout.asides();
                }
            }
        });
        Self {
            work,
            home,
            here,
            places,
            aside,
        }
    }

    /// Whether the task's window was set aside for room, as the work sent
    /// so far left it: closed for room, or not opened for want of it.
    #[cfg(test)]
    pub fn aside(&self, bot: &str) -> bool {
        self.aside.lock().is_ok_and(|aside| {
            aside.0.contains(bot) || aside.1.as_ref().is_some_and(|kept| (kept.was)(bot))
        })
    }

    /// Whether a task's window was set aside for room, as the work sent so
    /// far left it, asked from beside the window: closed for room, or not
    /// opened for want of it.
    pub fn asides(&self) -> impl Fn(&str) -> bool + Send + Sync + 'static {
        let aside = self.aside.clone();
        move |bot| {
            aside.lock().is_ok_and(|aside| {
                aside.0.contains(bot) || aside.1.as_ref().is_some_and(|kept| (kept.was)(bot))
            })
        }
    }

    /// Run `job` on the layout, after those sent before it.
    pub fn send(&self, job: impl FnOnce(&mut Layout) + Send + 'static) {
        let _ = self.work.send(Work::Job(Box::new(job)));
    }

    /// Name the windows with `job`, unless another naming follows it.
    pub fn names(&self, job: impl FnOnce(&mut Layout) + Send + 'static) {
        let _ = self.work.send(Work::Names(Box::new(job)));
    }

    /// Where each block sat when last read, read again in the background.
    pub fn places(&self) -> Places {
        let _ = self.work.send(Work::Places);
        self.places.lock().map(|p| p.clone()).unwrap_or_default()
    }

    /// Where each block sits now, read after every job sent so far, for
    /// a view that opens: what was last read may be from long before,
    /// with windows closed and opened since. Waits at most `limit`, for
    /// a multiplexer slow to answer, and then gives what was last read.
    /// The read is asked for at the call; what it gives is awaited
    /// wherever the caller likes, beside the window's loop included.
    pub fn places_now(
        &self,
        limit: Duration,
    ) -> impl std::future::Future<Output = Places> + Send + 'static {
        let (read, now) = tokio::sync::oneshot::channel();
        let kept = self.places.clone();
        let last = self.places.clone();
        let _ = self.work.send(Work::Job(Box::new(move |layout| {
            let places = layout.places();
            if let Ok(mut kept) = kept.lock() {
                *kept = places.clone();
            }
            let _ = read.send(places);
        })));
        async move {
            match tokio::time::timeout(limit, now).await {
                Ok(Ok(places)) => places,
                _ => last.lock().map(|p| p.clone()).unwrap_or_default(),
            }
        }
    }

    pub fn home(&self) -> &str {
        &self.home
    }

    pub fn here(&self) -> bool {
        self.here
    }

    /// Wait until every job sent so far has run.
    #[cfg(test)]
    pub fn settle(&self) {
        let (done, settled) = mpsc::channel();
        self.send(move |_| {
            let _ = done.send(());
        });
        let _ = settled.recv();
    }
}

/// The multiplexers Sonny lays work out in, by the CLI that drives each.
enum Kind {
    Rex(PathBuf),
    Herdr(PathBuf),
    Cmux(PathBuf),
}

/// The multiplexer this terminal is in: Herdr when Sonny runs in a Herdr
/// pane (even one in a cmux tab, as the innermost), cmux when in a cmux
/// tab, Rex when in a Rex block or `host` names a Rex server.
fn current(host: Option<&str>) -> Option<Kind> {
    if host.is_none() && crate::herdr::pane().is_some() {
        return crate::herdr::find().map(Kind::Herdr);
    }
    if host.is_none() && crate::cmux::surface().is_some() {
        return crate::cmux::find().map(Kind::Cmux);
    }
    let rex = host.is_some() || crate::rex::block().is_some();
    rex.then(crate::rex::find).flatten().map(Kind::Rex)
}

/// The project's home in the multiplexer Sonny runs in, from the person's
/// terminal; its window's [`Marker`] keeps it as the place its agents'
/// work goes while it is the window the person used last. None when Sonny
/// runs in none; tasks then run out of sight, in /status.
pub fn here(socket: &Path, project: &str, bot: &str, host: Option<&str>) -> Option<Layout> {
    let backend: Box<dyn Backend> = match current(host)? {
        Kind::Rex(bin) => Box::new(
            crate::rex::Rex::here(bin, host, project)
                .ok()?
                .showing(Some(bot.to_owned()), Place::file(socket, project)),
        ),
        Kind::Herdr(bin) => {
            let pane = crate::herdr::pane();
            Box::new(crate::herdr::Herdr::open(bin, project, pane.as_deref(), None).ok()?)
        }
        Kind::Cmux(bin) => {
            let surface = crate::cmux::surface();
            Box::new(crate::cmux::Cmux::open(bin, project, surface.as_deref(), None).ok()?)
        }
    };
    Some(Layout::new(backend))
}

/// Where an agent's calls act, before anything there is opened: the
/// multiplexer, by the CLI that drives it, and the home in it that a
/// window of the project's is in, or `None` for the project's own home
/// there, found or made.
#[derive(Debug, PartialEq)]
pub enum Aim {
    Herdr {
        bin: PathBuf,
        workspace: Option<String>,
    },
    Cmux {
        bin: PathBuf,
        workspace: Option<String>,
    },
    Rex {
        bin: PathBuf,
        host: Option<String>,
        session: Option<crate::rex::Resolved>,
        /// Which agent the terminal shows, even with a custom pane name.
        showing: Option<String>,
    },
}

impl Aim {
    /// One line for `sonny where`: the multiplexer and the home in it.
    pub fn said(&self, project: &str) -> String {
        let own = |home: &str| format!("{project}'s own {home}, found or made at the first call");
        match self {
            Self::Herdr { workspace, .. } => match workspace {
                Some(workspace) => format!("Herdr, workspace {workspace}"),
                None => format!("Herdr, {}", own("workspace")),
            },
            Self::Cmux { workspace, .. } => match workspace {
                Some(workspace) => format!("cmux, workspace {workspace}"),
                None => format!("cmux, {}", own("workspace")),
            },
            Self::Rex { host, session, .. } => {
                let home = match session {
                    Some(session) => format!("Rex, session {}", session.id),
                    None => format!("Rex, {}", own("session")),
                };
                match host {
                    Some(host) => format!("{home}, on {host}"),
                    None => home,
                }
            }
        }
    }
}

/// Where an agent's call acts, from the tool host answering it, whose
/// multiplexer variables would name the terminal Sonny started it in:
/// where the project's Sonny window the person used last is, in that
/// multiplexer; when that window is open in a terminal in none, nowhere,
/// since another terminal is not where they look. Without a window, in
/// Herdr or cmux when the project's lead is in a Herdr pane or a cmux tab,
/// else in the multiplexer project `like`'s home is in. With none of
/// these, the lead is in no multiplexer, and neither is anything it would
/// see. Read the window's place and, for Rex, resolve its block now:
/// it may have moved to another session since the last keystroke.
pub fn aim(
    socket: &Path,
    project: &str,
    chain: &[String],
    like: Option<&str>,
) -> Result<Aim, String> {
    let like = like
        .and_then(|like| latest(socket, like))
        .and_then(|(window, _)| window.place);
    let found = Found {
        herdr: crate::herdr::find(),
        cmux: crate::cmux::find(),
        rex: crate::rex::find(),
    };
    let has_lead = |kind: Kind| match kind {
        Kind::Herdr(bin) => crate::herdr::has_lead(&bin, project),
        Kind::Cmux(bin) => crate::cmux::has_lead(&bin, project),
        Kind::Rex(_) => false,
    };
    aimed(
        project,
        latest_for(socket, project, chain),
        like,
        found,
        has_lead,
    )
}

/// The multiplexers' CLIs this machine has.
struct Found {
    herdr: Option<PathBuf>,
    cmux: Option<PathBuf>,
    rex: Option<PathBuf>,
}

/// [`aim`], from the window the agent acts in, if any, and whether it is
/// open; where project `like`'s home is; and which of the multiplexers
/// this machine has hold the project's lead, asked only when no window
/// says.
fn aimed(
    project: &str,
    window: Option<(Window, bool)>,
    like: Option<Place>,
    found: Found,
    has_lead: impl Fn(Kind) -> bool,
) -> Result<Aim, String> {
    let (kept, showing) = match window {
        Some((Window { place: None, .. }, true)) => {
            return Err(format!(
                "{project}'s Sonny was used last in a terminal outside Rex, Herdr and cmux, \
                 so nothing opened in one would be seen there"
            ));
        }
        Some((window, open)) => (window.place, open.then_some(window.bot)),
        None => (None, None),
    };
    let Found { herdr, cmux, rex } = found;
    Ok(match (kept, herdr, cmux, rex) {
        (Some(Place::Herdr { workspace }), Some(bin), _, _) => Aim::Herdr {
            bin,
            workspace: Some(workspace),
        },
        (Some(Place::Cmux { workspace }), _, Some(bin), _) => Aim::Cmux {
            bin,
            workspace: Some(workspace),
        },
        (Some(Place::Rex { session, host }), _, _, Some(bin)) => Aim::Rex {
            session: Some(crate::rex::resolve(&bin, host.as_deref(), &session)?),
            showing,
            bin,
            host,
        },
        (Some(Place::Rex { .. }), _, _, None) => return Err("rex: CLI not found".into()),
        (_, Some(bin), _, _)
            if matches!(like, Some(Place::Herdr { .. })) || has_lead(Kind::Herdr(bin.clone())) =>
        {
            Aim::Herdr {
                bin,
                workspace: None,
            }
        }
        (_, _, Some(bin), _)
            if matches!(like, Some(Place::Cmux { .. })) || has_lead(Kind::Cmux(bin.clone())) =>
        {
            Aim::Cmux {
                bin,
                workspace: None,
            }
        }
        (_, _, _, Some(bin)) if let Some(Place::Rex { host, .. }) = like => Aim::Rex {
            bin,
            host,
            session: None,
            showing: None,
        },
        // A home no one watches would hide what it runs: the person
        // reads this project's work in its lead's Sonny instead.
        _ => {
            return Err(format!(
                "{project}'s lead is not in Rex, Herdr or cmux, so nothing opened there would be seen"
            ));
        }
    })
}

/// The project's home for an agent's call, where [`aim`] says, made when
/// needed.
pub fn for_agent(
    socket: &Path,
    project: &str,
    chain: &[String],
    like: Option<&str>,
) -> Result<Layout, String> {
    let backend: Box<dyn Backend> = match aim(socket, project, chain, like)? {
        Aim::Herdr { bin, workspace } => Box::new(crate::herdr::Herdr::open(
            bin,
            project,
            None,
            workspace.as_deref(),
        )?),
        Aim::Cmux { bin, workspace } => Box::new(crate::cmux::Cmux::open(
            bin,
            project,
            None,
            workspace.as_deref(),
        )?),
        Aim::Rex {
            bin,
            host,
            session,
            showing,
        } => Box::new(
            crate::rex::Rex::open(bin, host.as_deref(), project, session)?
                .showing(showing, Place::file(socket, project)),
        ),
    };
    Ok(Layout::new(backend))
}

/// Every live window in this project on the same server. Stale labels
/// must not win just because a window switched without changing its pane.
pub fn rex_windows(file: &Path, host: Option<&str>) -> Vec<(String, String)> {
    windows(file)
        .into_iter()
        .filter_map(|window| {
            if let Some(Place::Rex {
                session,
                host: server,
            }) = window.place
                && server.as_deref() == host
                && session.starts_with("block:")
                && alive(window.pid)
            {
                Some((session, window.bot))
            } else {
                None
            }
        })
        .collect()
}

/// The project's own home, for another project's agent to open its lead
/// in: in the multiplexer [`aim`] says, the workspace or session labelled
/// with the project's name, made when there is none, never the one a
/// window of the project was last in, which may be the caller's.
pub fn own_home(
    socket: &Path,
    project: &str,
    chain: &[String],
    like: Option<&str>,
) -> Result<Layout, String> {
    let backend: Box<dyn Backend> = match aim(socket, project, chain, like)? {
        Aim::Herdr { bin, .. } => Box::new(crate::herdr::Herdr::own(bin, project)?),
        Aim::Cmux { bin, .. } => Box::new(crate::cmux::Cmux::own(bin, project)?),
        Aim::Rex { bin, host, .. } => Box::new(
            crate::rex::Rex::own(bin, host.as_deref(), project)?
                .showing(None, Place::file(socket, project)),
        ),
    };
    Ok(Layout::new(backend))
}

/// The skills that let any agent run long work where the person can see
/// it, one for each multiplexer this machine has (one it no longer has
/// goes), and show the person pictures. Each names its multiplexer's CLI
/// and sends the agent to `sonny where` first: windows of one project in
/// two multiplexers are each where their agents' work goes, so no one
/// multiplexer is every agent's.
pub fn install_skill() {
    crate::skills::install("pictures", include_str!("../skills/pictures/SKILL.md"));
    let found = Found {
        herdr: crate::herdr::find(),
        cmux: crate::cmux::find(),
        rex: crate::rex::find(),
    };
    multiplexer_skills(found, crate::skills::install, crate::skills::remove);
}

/// Each multiplexer's skill installed, naming its CLI, when this machine
/// has it, and removed when not.
fn multiplexer_skills<T>(
    found: Found,
    mut install: impl FnMut(&str, &str) -> T,
    mut remove: impl FnMut(&str),
) {
    let skills = [
        (
            "rex-windows",
            include_str!("../skills/rex-windows/SKILL.md"),
            "REX_BIN",
            found.rex,
        ),
        (
            "herdr-panes",
            include_str!("../skills/herdr-panes/SKILL.md"),
            "HERDR_BIN",
            found.herdr,
        ),
        (
            "cmux-tabs",
            include_str!("../skills/cmux-tabs/SKILL.md"),
            "CMUX_BIN",
            found.cmux,
        ),
    ];
    for (name, text, placeholder, bin) in skills {
        match bin {
            Some(bin) => {
                let quoted = format!("\"{}\"", bin.to_string_lossy());
                install(name, &text.replace(placeholder, &quoted));
            }
            None => remove(name),
        }
    }
}

/// A layout on a multiplexer in memory holding `blocks`, by label and
/// window, for another module's tests.
#[cfg(test)]
pub fn in_memory(blocks: &[(&str, &str)]) -> Layout {
    let fake = tests::Fake::default();
    for (label, window) in blocks {
        fake.add(label, window);
    }
    Layout::new(Box::new(fake))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn rex_needs_its_own_block_and_yields_to_inner_multiplexers() {
        // Exercise the real environment checks with private values and
        // dummy CLI paths: finding a terminal runs no command.
        if let Ok(want) = std::env::var("SONNY_TEST_KIND") {
            let got = match current(None) {
                Some(Kind::Rex(_)) => "rex",
                Some(Kind::Herdr(_)) => "herdr",
                Some(Kind::Cmux(_)) => "cmux",
                None => "none",
            };
            assert_eq!(got, want);
            assert!(matches!(current(Some("elsewhere")), Some(Kind::Rex(_))));
            return;
        }
        let name = "mux::tests::rex_needs_its_own_block_and_yields_to_inner_multiplexers";
        for (want, block, key) in [
            ("none", "", "SSH_CONNECTION"),
            ("none", "abcd", "REX_SERVER"),
            ("none", "block:mine", "TMUX"),
            ("rex", "block:mine", "TERM"),
            ("rex", "block:mine", "SSH_CONNECTION"),
            ("herdr", "block:mine", "HERDR_PANE_ID"),
            ("cmux", "block:mine", "CMUX_SURFACE_ID"),
        ] {
            let output = agent_client::process::output(
                Command::new(std::env::current_exe().unwrap())
                    .env_clear()
                    .env("SONNY_TEST_KIND", want)
                    .env("REX", "/fake/rex")
                    .env("HERDR", "/fake/herdr")
                    .env("CMUX_BUNDLED_CLI_PATH", "/fake/cmux")
                    .env("REX_BLOCK", block)
                    .env(key, "present")
                    .args(["--exact", name]),
            )
            .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{output:?}"
            );
        }
    }

    /// A multiplexer in memory: its blocks, and Sonny's own.
    #[derive(Default)]
    pub(super) struct Fake {
        blocks: RefCell<Vec<Block>>,
        own: Option<String>,
        made: bool,
        /// How many times the blocks were listed.
        lists: Arc<std::sync::atomic::AtomicUsize>,
        /// While set, the blocks cannot be read.
        down: Arc<AtomicBool>,
        news: RefCell<Option<Watch>>,
        focused: RefCell<Vec<String>>,
        /// Each block a tab of its own, as cmux's tabs share a pane.
        pub(super) own_tabs: bool,
        /// Where each block sits read as its window's number, in order;
        /// else nowhere.
        numbered: bool,
    }

    impl Fake {
        pub(super) fn add(&self, label: &str, window: &str) -> String {
            let id = format!("b{}", self.blocks.borrow().len() + 1);
            self.blocks.borrow_mut().push(Block {
                id: id.clone(),
                label: label.into(),
                window: window.into(),
            });
            id
        }
    }

    impl Backend for Fake {
        fn home(&self) -> String {
            "Fake home".into()
        }
        fn tab(&self, block: &Block) -> String {
            match self.own_tabs {
                true => block.id.clone(),
                false => block.window.clone(),
            }
        }
        fn here(&self) -> bool {
            true
        }
        fn made(&self) -> bool {
            self.made
        }
        fn blocks(&self) -> Result<Vec<Block>, String> {
            self.lists.fetch_add(1, Ordering::SeqCst);
            if self.down.load(Ordering::SeqCst) {
                return Err("down".into());
            }
            Ok((self.blocks.borrow().iter())
                .map(|b| Block {
                    id: b.id.clone(),
                    label: b.label.clone(),
                    window: b.window.clone(),
                })
                .collect())
        }
        fn close_block(&self, block: &str) {
            self.blocks.borrow_mut().retain(|b| b.id != block);
        }
        fn rename_block(&self, block: &str, label: &str) {
            for b in self
                .blocks
                .borrow_mut()
                .iter_mut()
                .filter(|b| b.id == block)
            {
                b.label = label.into();
            }
        }
        fn rename_window(&self, _: &str, _: &str) {}
        fn window(&self, label: &str, name: &str, _: &[String]) -> Result<String, String> {
            Ok(self.add(label, name))
        }
        fn split(
            &self,
            anchor: &str,
            _: &str,
            label: &str,
            _: &[String],
        ) -> Result<String, String> {
            let window = (self.blocks.borrow().iter())
                .find(|b| b.id == anchor)
                .map(|b| b.window.clone())
                .ok_or("no anchor")?;
            Ok(self.add(label, &window))
        }
        fn own_block(&self) -> Option<String> {
            self.own.clone()
        }
        fn places(&self) -> Result<Places, String> {
            let mut places = Places::new();
            let mut windows: Vec<String> = Vec::new();
            for block in self.blocks.borrow().iter().filter(|_| self.numbered) {
                if !windows.contains(&block.window) {
                    windows.push(block.window.clone());
                }
                places.insert(block.label.clone(), (windows.len(), None));
            }
            Ok(places)
        }
        fn place(&self) -> Place {
            Place::Herdr {
                workspace: "w1".into(),
            }
        }
        fn focus(&self, block: &Block) -> Result<(), String> {
            self.focused.borrow_mut().push(block.id.clone());
            Ok(())
        }
        fn watch(&self) -> Option<Watch> {
            self.news.borrow_mut().take()
        }
    }

    #[test]
    fn past_its_room_a_task_window_closes_the_one_used_least_recently() {
        let fake = Fake::default();
        fake.add("shop.lead", "lead");
        // Another lead's task window, never used: not this lead's to count
        // or close.
        fake.add("shop.other", "other");
        let mut layout = Layout::new(Box::new(fake));
        let at = |secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        // As each window's own Sonny marked it: `b` was used last, `a`
        // before it, `c` never.
        let room = |most, keep: &[&str]| Room {
            most,
            project: "shop".into(),
            // `shop.other` is another lead's of the folder.
            mine: ["a", "b", "c", "d", "e", "f"]
                .map(|t| format!("shop.{t}"))
                .into(),
            keep: keep.iter().map(|k| k.to_string()).collect(),
            used: Arc::new(move |bot: &str| match bot {
                "shop.a" => Some(at(20)),
                "shop.b" => Some(at(30)),
                _ => None,
            }),
            held: Arc::new(|_: &str| false),
        };
        let open = |layout: &mut Layout, bot: &str, room: &Room, asked| {
            layout.show_task(bot, bot, &[], room, asked).unwrap()
        };
        let labels = |layout: &mut Layout| -> Vec<String> {
            let mut labels: Vec<String> = (layout.windows().into_iter())
                .flat_map(|(_, labels)| labels)
                .collect();
            labels.sort();
            labels
        };
        let three = room(3, &[]);
        for bot in ["shop.a", "shop.b", "shop.c"] {
            assert_eq!(open(&mut layout, bot, &three, false), Shown::Opened(vec![]));
        }
        assert_eq!(open(&mut layout, "shop.a", &three, false), Shown::Had);
        // Opening one is no use of it; one the person brought into view
        // counts from then.
        layout.focus("shop.c").unwrap();
        // The lead's own window never counts and never closes.
        assert_eq!(
            open(&mut layout, "shop.d", &three, false),
            Shown::Opened(vec!["shop.a".into()])
        );
        assert_eq!(
            labels(&mut layout),
            ["shop.b", "shop.c", "shop.d", "shop.lead", "shop.other"]
        );
        // Closed for room, it stays closed as its task works on...
        assert_eq!(open(&mut layout, "shop.a", &three, false), Shown::Aside);
        assert!(layout.aside("shop.a"));
        // ...until the person asks for it. What needs them keeps its
        // window.
        assert_eq!(
            open(&mut layout, "shop.a", &room(3, &["shop.b", "shop.d"]), true),
            Shown::Opened(vec!["shop.c".into()])
        );
        assert!(!layout.aside("shop.a"));
        // With none to close, the room is passed rather than refused.
        let full = room(2, &["shop.a", "shop.b", "shop.d"]);
        assert_eq!(
            open(&mut layout, "shop.e", &full, false),
            Shown::Opened(vec![])
        );
        // A limit of 0 is none.
        assert_eq!(
            open(&mut layout, "shop.f", &room(0, &[]), false),
            Shown::Opened(vec![])
        );
        // A task closed as done is no longer set aside.
        layout.close("shop.c");
        assert!(!layout.aside("shop.c"));
        assert_eq!(
            open(&mut layout, "shop.c", &room(0, &[]), false),
            Shown::Opened(vec![])
        );
    }

    #[test]
    fn a_window_counts_once_with_every_task_placed_in_it_and_closes_whole() {
        let fake = Fake::default();
        fake.add("shop.lead", "lead");
        let mut layout = Layout::new(Box::new(fake));
        let mut room = Room {
            most: 2,
            project: "shop".into(),
            mine: ["shop.a", "shop.b", "shop.c", "shop.d"]
                .map(String::from)
                .into(),
            keep: HashSet::new(),
            // `b`'s window was used before `a`'s, `c` placed in it never.
            used: Arc::new(|bot: &str| match bot {
                "shop.a" => Some(SystemTime::UNIX_EPOCH + Duration::from_secs(20)),
                "shop.b" => Some(SystemTime::UNIX_EPOCH + Duration::from_secs(10)),
                _ => None,
            }),
            held: Arc::new(|_: &str| false),
        };
        for bot in ["shop.a", "shop.b"] {
            layout.show_task(bot, bot, &[], &room, false).unwrap();
        }
        // `c` shown beside `b`: two windows still, so nothing closes.
        let beside = Placement::Split {
            side: "right".into(),
            beside: "shop.b".into(),
        };
        layout.place("shop.c", "shop.c", &[], &beside).unwrap();
        // One more is over: the window used longest ago goes, both its tasks.
        assert_eq!(
            layout
                .show_task("shop.d", "shop.d", &[], &room, false)
                .unwrap(),
            Shown::Opened(vec!["shop.b".into(), "shop.c".into()])
        );
        // A window one of whose tasks failed stays whole.
        room.most = 1;
        room.held = Arc::new(|bot: &str| bot == "shop.d");
        assert_eq!(
            layout
                .show_task("shop.b", "shop.b", &[], &room, true)
                .unwrap(),
            Shown::Opened(vec!["shop.a".into()])
        );
    }

    #[test]
    fn tabs_that_share_the_lead_s_pane_each_count_as_a_window() {
        // As cmux opens a task's tab in the lead's pane.
        let fake = Fake {
            own_tabs: true,
            ..Fake::default()
        };
        for label in ["shop.lead", "shop.a", "shop.b"] {
            fake.add(label, "pane");
        }
        let mut layout = Layout::new(Box::new(fake));
        let room = Room {
            most: 2,
            project: "shop".into(),
            mine: ["shop.a", "shop.b", "shop.c"].map(String::from).into(),
            keep: HashSet::new(),
            used: Arc::new(|bot: &str| match bot {
                "shop.b" => Some(SystemTime::now()),
                _ => Some(SystemTime::UNIX_EPOCH),
            }),
            held: Arc::new(|_: &str| false),
        };
        assert_eq!(
            layout
                .show_task("shop.c", "shop.c", &[], &room, false)
                .unwrap(),
            Shown::Opened(vec!["shop.a".into()])
        );
    }

    #[test]
    fn a_lead_started_again_still_opens_a_window_it_closed_for_room() {
        let kept: Arc<Mutex<HashSet<String>>> = Arc::default();
        let aside = || {
            let (was, set) = (kept.clone(), kept.clone());
            Aside {
                was: Arc::new(move |bot: &str| was.lock().unwrap().contains(bot)),
                set: Arc::new(move |bot: &str, aside| {
                    let mut set = set.lock().unwrap();
                    match aside {
                        true => set.insert(bot.to_owned()),
                        false => set.remove(bot),
                    };
                }),
            }
        };
        let room = Room {
            most: 1,
            project: "shop".into(),
            mine: ["shop.a", "shop.b"].map(String::from).into(),
            keep: HashSet::new(),
            used: Arc::new(|_: &str| Some(SystemTime::UNIX_EPOCH)),
            held: Arc::new(|_: &str| false),
        };
        let fake = Fake::default();
        let mut layout = Layout::new(Box::new(fake));
        layout.keep_aside(aside());
        layout
            .show_task("shop.a", "shop.a", &[], &room, false)
            .unwrap();
        layout
            .show_task("shop.b", "shop.b", &[], &room, false)
            .unwrap();
        assert!(kept.lock().unwrap().contains("shop.a"));
        // Started again: it knows `a` was closed for room, not done.
        let mut again = Layout::new(Box::new(Fake::default()));
        again.keep_aside(aside());
        assert!(again.aside("shop.a"));
        assert_eq!(
            again
                .show_task("shop.a", "shop.a", &[], &room, false)
                .unwrap(),
            Shown::Aside
        );
        again
            .show_task("shop.a", "shop.a", &[], &room, true)
            .unwrap();
        assert!(!kept.lock().unwrap().contains("shop.a"));
    }

    #[test]
    fn a_window_that_says_its_task_failed_keeps_its_place() {
        let fake = Fake::default();
        fake.add("shop.lead", "lead");
        let mut layout = Layout::new(Box::new(fake));
        // As the windows' own Sonny reported: `a` failed, which this lead,
        // started again since, has not heard itself.
        let room = Room {
            most: 2,
            project: "shop".into(),
            mine: ["shop.a", "shop.b", "shop.c"].map(String::from).into(),
            keep: HashSet::new(),
            used: Arc::new(|_: &str| Some(SystemTime::UNIX_EPOCH)),
            held: Arc::new(|bot: &str| bot == "shop.a"),
        };
        for bot in ["shop.a", "shop.b"] {
            assert_eq!(
                layout.show_task(bot, bot, &[], &room, false).unwrap(),
                Shown::Opened(vec![])
            );
        }
        assert_eq!(
            layout
                .show_task("shop.c", "shop.c", &[], &room, false)
                .unwrap(),
            Shown::Opened(vec!["shop.b".into()])
        );
    }

    #[test]
    fn a_window_the_person_has_not_used_yet_is_not_closed_for_room() {
        let fake = Fake::default();
        fake.add("shop.lead", "lead");
        let mut layout = Layout::new(Box::new(fake));
        let seen: Arc<Mutex<HashSet<String>>> = Arc::default();
        let marks = seen.clone();
        let room = Room {
            most: 2,
            project: "shop".into(),
            mine: ["a", "b", "c", "d"].map(|t| format!("shop.{t}")).into(),
            keep: HashSet::new(),
            // As each window's own Sonny marks it once the person looks.
            used: Arc::new(move |bot: &str| {
                (marks.lock().unwrap().contains(bot)).then_some(SystemTime::UNIX_EPOCH)
            }),
            held: Arc::new(|_: &str| false),
        };
        // Tasks started at once: the first two fill the room, and the
        // third, with only windows nobody has looked at to close, waits
        // for the person, rather than closing new work seconds after it
        // opened.
        for bot in ["shop.a", "shop.b"] {
            assert_eq!(
                layout.show_task(bot, bot, &[], &room, false).unwrap(),
                Shown::Opened(vec![])
            );
        }
        assert_eq!(
            layout.show_task("shop.c", "c", &[], &room, false).unwrap(),
            Shown::NoRoom
        );
        assert!(layout.aside("shop.c"));
        assert_eq!(layout.windows().len(), 3);
        // Once the person has looked at one, it is theirs to close for
        // the next.
        seen.lock().unwrap().insert("shop.a".into());
        assert_eq!(
            layout.show_task("shop.d", "d", &[], &room, false).unwrap(),
            Shown::Opened(vec!["shop.a".into()])
        );
        // Asked for, the waiting one opens, past the room if it must.
        assert_eq!(
            layout.show_task("shop.c", "c", &[], &room, true).unwrap(),
            Shown::Opened(vec![])
        );
        assert!(!layout.aside("shop.c"));
        assert_eq!(layout.windows().len(), 4);
    }

    #[test]
    fn a_multiplexer_that_does_not_answer_is_given_up_on() {
        let answered =
            super::output(std::process::Command::new("sh").args(["-c", "echo hi; echo oh >&2"]))
                .unwrap();
        assert!(answered.status.success());
        assert_eq!(
            (&answered.stdout[..], &answered.stderr[..]),
            (&b"hi\n"[..], &b"oh\n"[..])
        );
        let started = std::time::Instant::now();
        let mut hung = std::process::Command::new("sleep");
        let error = super::output_within(hung.arg("30"), std::time::Duration::from_millis(200));
        assert_eq!(error.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    /// Wait until `news` has heard of `changes` changes.
    fn hear(news: &News, changes: u64) {
        let started = Instant::now();
        while news.changes() < changes {
            assert!(started.elapsed() < Duration::from_secs(5), "never heard");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_task_is_brought_into_view_by_its_block() {
        let fake = Fake::default();
        fake.add("shop.fix", "w1");
        let mut layout = Layout::new(Box::new(fake));
        assert_eq!(layout.focus("shop.fix"), Ok(()));
        let none = layout.focus("shop.gone");
        assert_eq!(none, Err("shop.gone has no tab in Fake home".into()));
    }

    #[test]
    fn with_no_news_the_home_is_read_once_a_batch() {
        let fake = Fake::default();
        let lists = fake.lists.clone();
        fake.add("shop.fix", "w1");
        let mut layout = Layout::new(Box::new(fake));
        layout.windows();
        layout.windows();
        assert_eq!(lists.load(Ordering::SeqCst), 1);
        layout.fresh();
        layout.windows();
        assert_eq!(lists.load(Ordering::SeqCst), 2);
        // What Sonny opens itself, it reads again.
        layout.show("shop.new", "new", &[]).unwrap();
        assert_eq!(lists.load(Ordering::SeqCst), 2);
        let windows = layout.windows();
        assert_eq!((lists.load(Ordering::SeqCst), windows.len()), (3, 2));
    }

    #[test]
    fn with_news_the_home_is_read_again_only_once_it_changed() {
        let (_fixture, dir) = crate::testing::fixture();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("news.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let fake = Fake::default();
        let lists = fake.lists.clone();
        let down = fake.down.clone();
        fake.add("shop.fix", "w1");
        *fake.news.borrow_mut() = Some(Watch {
            from: Stream::Socket(path, "{\"ask\":1}".into()),
            heard: Box::new(|line| match line["said"].as_str() {
                Some("changed") => Heard::Changed,
                Some("over") => Heard::Over,
                _ => Heard::Same,
            }),
        });
        let mut layout = Layout::new(Box::new(fake));
        let news = layout.news.clone();
        layout.watch();
        let (socket, _) = listener.accept().unwrap();
        let mut asked = String::new();
        BufReader::new(socket.try_clone().unwrap())
            .read_line(&mut asked)
            .unwrap();
        assert_eq!(asked, "{\"ask\":1}\n");
        let say = |said: &str| writeln!(&socket, "{{\"said\":\"{said}\"}}").unwrap();
        // Up: read again once, then not, batch after batch.
        say("started");
        hear(&news, 1);
        layout.windows();
        layout.fresh();
        layout.places();
        layout.windows();
        assert_eq!(lists.load(Ordering::SeqCst), 1);
        // What does not move a block changes nothing.
        say("focus");
        say("changed");
        hear(&news, 2);
        layout.windows();
        assert_eq!(lists.load(Ordering::SeqCst), 2);
        // A read that failed is not kept: it is tried again until it is
        // read.
        say("changed");
        hear(&news, 3);
        down.store(true, Ordering::SeqCst);
        assert!(layout.windows().is_empty());
        layout.windows();
        down.store(false, Ordering::SeqCst);
        assert_eq!(layout.windows().len(), 1);
        layout.windows();
        assert_eq!(lists.load(Ordering::SeqCst), 5);
        // Once the news ends, each batch reads the home again.
        say("over");
        hear(&news, 4);
        assert!(!news.up.load(Ordering::SeqCst));
        layout.windows();
        layout.fresh();
        layout.windows();
        assert_eq!(lists.load(Ordering::SeqCst), 7);
    }

    #[test]
    fn a_worker_runs_jobs_in_order_and_skips_a_naming_that_another_follows() {
        let worker = Worker::new(Layout::new(Box::new(Fake::default())));
        assert_eq!((worker.home(), worker.here()), ("Fake home", true));
        let named = Arc::new(Mutex::new(Vec::new()));
        // Held until all are sent, so they arrive as one batch.
        let (go, wait) = mpsc::channel::<()>();
        worker.send(move |_| {
            let _ = wait.recv();
        });
        let sonny = ["sonny".to_owned()];
        worker.send(move |layout| {
            layout.show("shop.fix", "fix", &sonny).unwrap();
        });
        for n in 0..3 {
            let named = named.clone();
            worker.names(move |layout| {
                let windows = layout.windows();
                named.lock().unwrap().push((n, windows.len()));
            });
        }
        go.send(()).unwrap();
        worker.settle();
        // Only the last naming ran, after the task's window was opened.
        assert_eq!(*named.lock().unwrap(), [(2, 1)]);
    }

    #[tokio::test]
    async fn a_view_that_opens_reads_where_the_windows_sit_now() {
        let fake = Fake {
            numbered: true,
            ..Fake::default()
        };
        fake.add("shop.a", "a");
        fake.add("shop.b", "b");
        let worker = Worker::new(Layout::new(Box::new(fake)));
        let limit = Duration::from_secs(10);
        let tab = |places: &Places, bot: &str| places.get(bot).map(|(tab, _)| *tab);
        let read = worker.places_now(limit).await;
        assert_eq!(
            (tab(&read, "shop.a"), tab(&read, "shop.b")),
            (Some(1), Some(2))
        );
        // `shop.a`'s window closed for room and `shop.c`'s opened, the
        // worker held until what was kept is read, so it can't run first.
        let (go, wait) = std::sync::mpsc::channel::<()>();
        worker.send(move |_| {
            let _ = wait.recv();
        });
        let sonny = ["sonny".to_owned()];
        worker.send(move |layout| {
            layout.close("shop.a");
            layout.show("shop.c", "c", &sonny).unwrap();
        });
        // What was last read still has the closed window and not the new.
        let kept = worker.places();
        assert_eq!(
            (tab(&kept, "shop.a"), tab(&kept, "shop.c")),
            (Some(1), None)
        );
        go.send(()).unwrap();
        // Read now, after the jobs before it: as the windows are.
        let now = worker.places_now(limit).await;
        assert_eq!(
            (
                tab(&now, "shop.a"),
                tab(&now, "shop.b"),
                tab(&now, "shop.c")
            ),
            (None, Some(1), Some(2))
        );
        // And kept for the views that read it after.
        assert_eq!(worker.places(), now);
    }

    #[test]
    fn a_project_keeps_each_place_it_was_laid_out_in() {
        let file = std::env::temp_dir().join(format!("sonny-place-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let places = [
            Place::Herdr {
                workspace: "wD".into(),
            },
            Place::Cmux {
                workspace: "8F2C".into(),
            },
            Place::Rex {
                session: "s7".into(),
                host: Some("mini".into()),
            },
        ];
        for (at, place) in places.iter().enumerate() {
            let me = Window {
                pid: 10 + at as u32,
                bot: "shop.lead".into(),
                used_ms: 100 + at as u64,
                place: Some(place.clone()),
            };
            mark_in(&file, me.clone(), |_| true);
            assert_eq!(latest_in(&file, |_| true), Some((me, true)));
        }
        assert_eq!(windows(&file).len(), 3);
        for place in [Some(places[2].clone()), None] {
            assert_eq!(Place::decode(&Place::encode(&place)), Some(place));
        }
        std::fs::write(
            &file,
            "{\"windows\": [{\"pid\": 1, \"used_ms\": 1, \"place\": {\"multiplexer\": \"tmux\"}}]}",
        )
        .unwrap();
        assert_eq!(windows(&file)[0].place, None);
        let _ = std::fs::remove_file(&file);
        let socket = Path::new("/tmp/agent.sock");
        assert_ne!(Place::file(socket, "shop"), Place::file(socket, "shop.web"));
    }

    /// Ghostty's Sonny typed in after Rex's: an agent's window opens in
    /// neither, rather than in the terminal the person is not in.
    #[test]
    fn the_window_used_last_says_where_agents_open() {
        let file = std::env::temp_dir().join(format!("sonny-used-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let rex = Window {
            pid: 1,
            bot: "shop.lead".into(),
            used_ms: 100,
            place: Some(Place::Rex {
                session: "s1".into(),
                host: None,
            }),
        };
        let ghostty = Window {
            pid: 2,
            bot: "shop.lead".into(),
            used_ms: 200,
            place: None,
        };
        mark_in(&file, rex.clone(), |_| true);
        mark_in(&file, ghostty.clone(), |_| true);
        assert_eq!(latest_in(&file, |_| true), Some((ghostty.clone(), true)));
        // Rex's typed in again: it is the one.
        let again = Window {
            used_ms: 300,
            ..rex.clone()
        };
        mark_in(&file, again.clone(), |_| true);
        assert_eq!(latest_in(&file, |_| true), Some((again.clone(), true)));
        // Rex's closed: Ghostty's is the newest still open.
        assert_eq!(latest_in(&file, |pid| pid != 1), Some((ghostty, true)));
        // Every window closed: the last used still names its place.
        assert_eq!(latest_in(&file, |_| false), Some((again.clone(), false)));
        // A new window drops every closed one but the newest.
        let third = Window {
            pid: 3,
            bot: "shop.lead".into(),
            used_ms: 400,
            place: None,
        };
        mark_in(&file, third.clone(), |pid| pid == 3);
        assert_eq!(windows(&file), [third, again]);
        let _ = std::fs::remove_file(&file);
    }

    /// Ghostty's Sonny talks to the lead and Rex's to another lead of the
    /// project at once: each agent acts in the terminal it is spoken to
    /// in, its tasks in their maker's, and an agent no window shows in the
    /// project's window used last.
    #[test]
    fn each_agent_acts_in_the_terminal_it_is_spoken_to_in() {
        let file = std::env::temp_dir().join(format!("sonny-each-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let home = Place::Rex {
            session: "s1".into(),
            host: None,
        };
        let rex = Window {
            pid: 1,
            bot: "shop.lead.web".into(),
            used_ms: 100,
            place: Some(home.clone()),
        };
        let ghostty = Window {
            pid: 2,
            bot: "shop.lead".into(),
            used_ms: 200,
            place: None,
        };
        mark_in(&file, rex.clone(), |_| true);
        mark_in(&file, ghostty.clone(), |_| true);
        let chain = |bots: &[&str]| bots.iter().map(|bot| bot.to_string()).collect::<Vec<_>>();
        let open = |pid| pid == 1 || pid == 2;
        assert_eq!(
            latest_for_in(&file, &chain(&["shop.lead"]), open),
            Some((ghostty.clone(), true))
        );
        assert_eq!(
            latest_for_in(&file, &chain(&["shop.lead.web"]), open),
            Some((rex.clone(), true))
        );
        // A task of the Rex lead's, shown nowhere, acts in its maker's.
        let task = chain(&["shop.fix", "shop.lead.web"]);
        assert_eq!(latest_for_in(&file, &task, open), Some((rex.clone(), true)));
        // An agent no window shows, made by none that is: the project's
        // window used last.
        assert_eq!(
            latest_for_in(&file, &chain(&["shop.cron"]), open),
            Some((ghostty, true))
        );
        // The Rex lead's window opens its tasks' tabs though Ghostty's was
        // used since; the Ghostty lead's work opens none in Rex.
        assert!(mine_in(&file, 1, "shop.lead.web", &home, open));
        let other = Place::Herdr {
            workspace: "w2".into(),
        };
        assert!(!mine_in(&file, 3, "shop.lead", &other, open));
        // The Rex lead's window closed: its tasks go by the project's.
        assert_eq!(
            latest_for_in(&file, &task, |pid| pid == 2).map(|(w, _)| w.pid),
            Some(2)
        );
        let _ = std::fs::remove_file(&file);
    }

    /// One agent shown in a Herdr window and a cmux window: its calls, and
    /// `sonny where`, go to the one the person used last, and follow them
    /// when they switch; every multiplexer this machine has keeps its
    /// skill, whichever window started last.
    #[test]
    fn an_agent_in_herdr_and_cmux_acts_in_the_one_used_last() {
        let file = std::env::temp_dir().join(format!("sonny-two-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let herdr = Window {
            pid: 1,
            bot: "shop.lead".into(),
            used_ms: 100,
            place: Some(Place::Herdr {
                workspace: "w1".into(),
            }),
        };
        let cmux = Window {
            pid: 2,
            bot: "shop.lead".into(),
            used_ms: 200,
            place: Some(Place::Cmux {
                workspace: "workspace:3".into(),
            }),
        };
        mark_in(&file, herdr.clone(), |_| true);
        mark_in(&file, cmux.clone(), |_| true);
        let found = || Found {
            herdr: Some("/bin/herdr".into()),
            cmux: Some("/bin/cmux".into()),
            rex: Some("/bin/rex".into()),
        };
        let asked = |_: Kind| panic!("a window says where; no multiplexer is asked");
        let task = ["shop.fix".to_owned(), "shop.lead".to_owned()];
        let aim = |file: &Path| {
            let window = latest_for_in(file, &task, |_| true);
            aimed("shop", window, None, found(), asked).unwrap()
        };
        let in_cmux = aim(&file);
        assert_eq!(
            in_cmux,
            Aim::Cmux {
                bin: "/bin/cmux".into(),
                workspace: Some("workspace:3".into()),
            }
        );
        assert_eq!(in_cmux.said("shop"), "cmux, workspace workspace:3");
        // Back in Herdr: the next call goes there.
        mark_in(
            &file,
            Window {
                used_ms: 300,
                ..herdr
            },
            |_| true,
        );
        assert_eq!(aim(&file).said("shop"), "Herdr, workspace w1");
        let mut skills = Vec::new();
        multiplexer_skills(
            found(),
            |name, text| skills.push((name.to_owned(), text.contains("sonny where"))),
            |name| panic!("{name} is on this machine"),
        );
        let installed = [
            ("rex-windows".to_owned(), true),
            ("herdr-panes".to_owned(), true),
            ("cmux-tabs".to_owned(), true),
        ];
        assert_eq!(skills, installed);
        let _ = std::fs::remove_file(&file);
    }

    /// With no window to go by, an agent's calls go where the project's
    /// lead is, asking only the multiplexers this machine has; a window
    /// open outside every multiplexer, or a lead in none, is nowhere.
    #[test]
    fn an_agent_with_no_window_acts_where_its_lead_is_or_nowhere() {
        let found = |cmux: bool| Found {
            herdr: Some("/bin/herdr".into()),
            cmux: cmux.then(|| "/bin/cmux".into()),
            rex: None,
        };
        let in_cmux = |kind: Kind| matches!(kind, Kind::Cmux(_));
        let aim = aimed("shop", None, None, found(true), in_cmux).unwrap();
        assert_eq!(
            aim.said("shop"),
            "cmux, shop's own workspace, found or made at the first call"
        );
        let nowhere = aimed("shop", None, None, found(false), in_cmux).unwrap_err();
        assert!(nowhere.contains("not in Rex, Herdr or cmux"), "{nowhere}");
        let bare = Window {
            pid: 1,
            bot: "shop.lead".into(),
            used_ms: 1,
            place: None,
        };
        let outside = aimed("shop", Some((bare, true)), None, found(true), in_cmux).unwrap_err();
        assert!(outside.contains("outside Rex, Herdr and cmux"), "{outside}");
        // A multiplexer this machine no longer has loses its skill.
        let mut removed = Vec::new();
        multiplexer_skills(
            found(false),
            |_, _| (),
            |name| removed.push(name.to_owned()),
        );
        assert_eq!(removed, ["rex-windows", "cmux-tabs"]);
    }

    /// A task's window, opened in the lead's home, takes that home as its
    /// own when it starts and keeps it: used, it leaves the lead's new
    /// tasks opening there, and never moves to a home typed in since.
    #[test]
    fn an_agents_window_keeps_the_home_it_opened_in() {
        let file = std::env::temp_dir().join(format!("sonny-agent-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let me = std::process::id();
        let gone = {
            let mut child = agent_client::process::spawn(&mut Command::new("true")).unwrap();
            let pid = child.id();
            child.wait().unwrap();
            pid
        };
        let home = Place::Rex {
            session: "s1".into(),
            host: None,
        };
        let other = Place::Herdr {
            workspace: "w2".into(),
        };
        // The lead's window in Rex, open; this test's process stands in
        // for the task's window.
        let lead = Window {
            pid: gone,
            bot: "shop.lead".into(),
            used_ms: now_ms() - 10,
            place: Some(home.clone()),
        };
        mark_in(&file, lead, |_| true);
        let mut task = Marker::new(file.clone(), "shop.fix", None, true);
        // Read while the lead's window counts as open.
        let opened_in = windows(&file)[0].place.clone();
        task.noting().place = opened_in;
        task.noting().follows = false;
        task.used();
        assert_eq!(windows(&file)[0].place, Some(home.clone()));
        // The task's window used last, in the lead's home: the lead still
        // opens its tasks there; a lead elsewhere does not.
        assert!(mine_in(&file, gone, "shop.fix", &home, |pid| pid == me));
        assert!(!mine_in(&file, 2, "shop.fix", &other, |pid| pid == me));
        // A window in another home used since: the task keeps its own.
        mark_in(
            &file,
            Window {
                pid: 1,
                bot: "shop.lead".into(),
                used_ms: now_ms() + 1000,
                place: Some(other.clone()),
            },
            |_| true,
        );
        task.last = None;
        task.used();
        let own = windows(&file).into_iter().find(|window| window.pid == me);
        assert_eq!(own.and_then(|window| window.place), Some(home));
        let _ = std::fs::remove_file(&file);
    }

    /// `/switch` to another project keeps the process: the window it was
    /// is closed for its old project, its place kept.
    #[test]
    fn a_window_switched_away_counts_as_closed() {
        let file = std::env::temp_dir().join(format!("sonny-retire-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let me = std::process::id();
        let bare = Window {
            pid: me,
            bot: "shop.lead".into(),
            used_ms: 5,
            place: None,
        };
        mark_in(&file, bare, |_| true);
        assert_eq!(latest_in(&file, alive).map(|(_, open)| open), Some(true));
        retire_in(&file, me);
        let (window, open) = latest_in(&file, alive).unwrap();
        assert_eq!((window.pid, window.place, open), (0, None, false));
        let _ = std::fs::remove_file(&file);
    }

    /// `/switch` from a lead's window to one of its tasks: the task's
    /// window is in the same terminal, so it takes the lead's place even
    /// with no open window left to read it from, and hands it on in turn.
    #[test]
    fn a_window_switched_to_takes_the_place_it_replaced() {
        let file = std::env::temp_dir().join(format!("sonny-given-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let home = Place::Cmux {
            workspace: "9A".into(),
        };
        let mut task = Marker::new(file.clone(), "shop.fix", Some(home.clone()), false);
        assert_eq!(task.known(), Some(Some(home.clone())));
        task.used_now();
        assert_eq!(windows(&file)[0].place, Some(home));
        // One still to learn its home hands nothing on.
        task.noting().follows = true;
        assert_eq!(task.known(), None);
        let _ = std::fs::remove_file(&file);
    }

    /// A use is noted beside the window's loop: while the note before it
    /// is still being written (the disk slow to take it), the window goes
    /// on at once, and the note lands once the disk lets it.
    #[tokio::test]
    async fn a_note_the_disk_holds_never_holds_the_window() {
        let file =
            std::env::temp_dir().join(format!("sonny-held-note-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let mut window = Marker::new(file.clone(), "shop.lead", None, false);
        let noted = window.noted.clone();
        let holding = noted.window.lock().unwrap();
        let at = Instant::now();
        window.used_now();
        window.used_now();
        assert!(at.elapsed() < Duration::from_millis(500));
        assert!(windows(&file).is_empty());
        // One note waits for the disk: uses meanwhile ride on it rather
        // than each sending another after it.
        std::thread::sleep(Duration::from_millis(50));
        assert!(noted.coming.load(std::sync::atomic::Ordering::SeqCst));
        drop(holding);
        let deadline = Instant::now() + Duration::from_secs(10);
        while windows(&file).is_empty() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(windows(&file)[0].bot, "shop.lead");
        // Closed, a note still on its way notes nothing.
        window.retire();
        window.used_now();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(windows(&file)[0].pid, 0);
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn a_process_that_runs_is_alive_and_one_gone_is_not() {
        assert!(alive(std::process::id()));
        let mut child = agent_client::process::spawn(&mut Command::new("true")).unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert!(!alive(pid));
    }

    fn labels(layout: &mut Layout) -> Vec<(String, Vec<String>)> {
        layout.windows()
    }

    #[test]
    fn a_task_window_closes_itself_only_as_its_lead_labeled_it() {
        // Sonny runs in the task's block, as its lead opened it.
        let fake = Fake::default();
        fake.add("shop.lead", "home");
        let own = fake.add("shop.fix", "fix");
        let fake = Fake {
            own: Some(own),
            ..fake
        };
        let mut layout = Layout::new(Box::new(fake));
        assert!(!layout.close_own("shop.other"));
        assert!(layout.close_own("shop.fix"));
        assert_eq!(
            labels(&mut layout),
            [("home".into(), vec!["shop.lead".into()])]
        );
        // One the person switched to the task, still the lead's block, or
        // in no multiplexer it knows, stays.
        let fake = Fake::default();
        let own = fake.add("shop.lead", "home");
        let mut layout = Layout::new(Box::new(Fake {
            own: Some(own),
            ..fake
        }));
        assert!(!layout.close_own("shop.fix"));
        assert!(!Layout::new(Box::new(Fake::default())).close_own("shop.fix"));
    }

    #[test]
    fn a_task_has_one_block_wherever_it_is_put() {
        let fake = Fake::default();
        let own = fake.add("zsh", "home");
        let fake = Fake {
            own: Some(own),
            ..fake
        };
        let mut layout = Layout::new(Box::new(fake));
        layout.adopt_own("shop.lead");
        let sonny = ["sonny".to_owned()];
        assert!(layout.show("shop.fix", "fix", &sonny).unwrap());
        // Shown again, it is already there.
        assert!(!layout.show("shop.fix", "fix", &sonny).unwrap());
        let split = Placement::Split {
            side: "right".into(),
            beside: "shop.lead".into(),
        };
        layout.place("shop.fix", "fix", &sonny, &split).unwrap();
        assert_eq!(
            labels(&mut layout),
            [("home".into(), vec!["shop.lead".into(), "shop.fix".into()])]
        );
        layout.close("shop.fix");
        assert_eq!(
            labels(&mut layout),
            [("home".into(), vec!["shop.lead".into()])]
        );
    }

    #[test]
    fn a_home_made_for_a_lead_holds_only_its_sonny() {
        let fake = Fake {
            made: true,
            ..Fake::default()
        };
        fake.add("", "shell");
        let mut layout = Layout::new(Box::new(fake));
        let sonny = ["sonny".to_owned()];
        assert!(layout.show("web.lead", "lead", &sonny).unwrap());
        assert_eq!(
            labels(&mut layout),
            [("lead".into(), vec!["web.lead".into()])]
        );
        // The lead's Sonny is there already: left alone.
        assert!(!layout.show("web.lead", "lead", &sonny).unwrap());
    }

    #[test]
    fn a_home_sonny_was_opened_in_keeps_what_was_there() {
        let fake = Fake::default();
        fake.add("editor", "work");
        let own = fake.add("zsh", "work");
        let fake = Fake {
            own: Some(own),
            ..fake
        };
        let mut layout = Layout::new(Box::new(fake));
        layout.adopt_own("shop.lead");
        let sonny = ["sonny".to_owned()];
        layout.show("shop.fix", "fix", &sonny).unwrap();
        layout.close("shop.fix");
        assert_eq!(
            labels(&mut layout),
            [("work".into(), vec!["editor".into(), "shop.lead".into()])]
        );
    }
}
