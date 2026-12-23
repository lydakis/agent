//! Triggers: an agent woken with a message it wrote for itself, or one
//! written for it, when something happens: a time comes, a file is written,
//! a repository's HEAD moves, or someone fires it by name. Sonny's
//! scheduler watches ([`crate::scheduler`]): one job of the system's own
//! (a LaunchAgent on a Mac, a systemd user service on Linux) that Sonny sets
//! up once and never changes, so a trigger fires with Sonny closed, and
//! once on waking for times the machine slept through, while adding,
//! changing or removing one is a file and nothing the system registers.
//! The daemon has no clock or watcher of its own.
//!
//! A trigger is one definition, `~/.sonny/automations/jobs/NAME.json`: the
//! program its fire runs (this executable with `--trigger-fire` and
//! everything the fire needs as its arguments), the environment it runs
//! with, its calendar entries and the path it watches. The scheduler runs
//! it as launchd runs a job: one fire of a trigger at a time, again while
//! its queue of asks holds one. What its fires did and leave for the next
//! (the times its schedule came, messages sent, the commit it saw) is `~/.sonny/automations/NAME.json`. A fire messages the agent the
//! trigger was made for, pinned by its id: an agent that is there already,
//! as a systemd timer activates a unit that is there, made with start_task
//! or by the person; a working agent's fire waits behind its work, one
//! fire at a time. A deleted agent takes the triggers that message it with
//! it. The jobs folder is the scheduler's, as cron's `cron.d` is: Sonny's
//! own nightly memory cleanup is a job there too ([`crate::cleanup`]), and
//! no automation.
//!
//! `~/.sonny/automation`, a script Sonny writes, is how agents and people
//! add, list, fire and remove them.
use agent_client::Client;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

/// What `~/.sonny/automation` runs: `sonny automation ARGS`.
pub const VERB: &str = "automation";
/// The `when` of an automation that only runs when asked to.
pub const ON_DEMAND: &str = "on demand";
/// Why an automation ran when asked to, as its message's first line says.
const RUN_NOW: &str = "run now";
/// What prompts an automation sends say they are from (`origin`).
pub const ORIGIN: &str = "automation";
/// What they said before 0.8.0, when automations were triggers: the
/// store keeps what it was sent, so history still reads it.
pub const OLD_ORIGIN: &str = "trigger";
/// Whether `origin` is an automation's.
pub fn sent_it(origin: &str) -> bool {
    origin == ORIGIN || origin == OLD_ORIGIN
}
/// What a trigger's job runs.
pub const FIRE_FLAG: &str = "--trigger-fire";
/// A message is a reminder of what to do, not a document.
const MAX_MESSAGE: usize = 16 * 1024;
/// Calendar entries one trigger may expand to.
const MAX_ENTRIES: usize = 1024;
/// launchd's calendar has no year (Sonny writes systemd's without one too),
/// so a one-off time must fall within one.
const MAX_AHEAD: i64 = 364 * 24 * 3600;
/// How far from its time a one-off's fire may be and still be its own: a
/// time zone changed since it was made moves launchd's clock by up to a day.
const SLACK: i64 = 2 * 24 * 3600;
/// A one-off's calendar entry comes again a year later; a fire this late
/// is that, not a wake after a long sleep.
const STALE: i64 = 182 * 24 * 3600;
/// How long an `--if` command may run before its fire is skipped, unless
/// the automation sets its own (`--if-timeout`), as a Kubernetes probe's
/// `timeoutSeconds` is its own.
const GATE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long `run` waits past its gate's whole time for the send.
const SEND_WAIT: Duration = Duration::from_secs(30);
/// How long an agent's `automations` call may take (its `expire_ms`): a
/// run it asks for waits for what came of it within that, and past it says
/// the run is pending.
pub const CALL_TIME: Duration = Duration::from_secs(3 * 60);
pub const USAGE: &str = "usage: automation add [--name NAME] [WHEN] [--agent NAME] [--if CMD] [--if-timeout N{s,m,h}] [--runs N] [--until 'YYYY-MM-DD HH:MM'] [--replace] -- MESSAGE\n         WHEN: --every N{m,h,d} | --in N{m,h} | --at 'YYYY-MM-DD HH:MM' | --cron 'MIN HOUR DAY MONTH WEEKDAY' | --file PATH | --commit REPO; none: only run runs it\n       automation list [--after NAME]\n       automation show NAME\n       automation run NAME\n       automation remove NAME";

/// The system's own scheduler, which keeps Sonny's one job.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Scheduler {
    /// A LaunchAgent plist, loaded with `launchctl`.
    Launchd,
    /// A user service, through `systemctl --user`.
    Systemd,
}

impl Scheduler {
    /// This system's: launchd on a Mac, systemd elsewhere.
    pub fn here() -> Self {
        match cfg!(target_os = "macos") {
            true => Self::Launchd,
            false => Self::Systemd,
        }
    }
    /// How a job's file name ends.
    pub(crate) fn suffix(self) -> &'static str {
        match self {
            Self::Launchd => ".plist",
            Self::Systemd => ".service",
        }
    }
    /// The folder it reads jobs from under `home`: the LaunchAgents
    /// folder, or the user manager's unit folder.
    pub(crate) fn jobs(self, home: &Path) -> PathBuf {
        match self {
            Self::Launchd => home.join("Library/LaunchAgents"),
            // Where the user manager reads units it is not given a path for.
            Self::Systemd => xdg("XDG_CONFIG_HOME", home, ".config").join("systemd/user"),
        }
    }
}

/// Where triggers live, `~/.sonny/automations`: `jobs` holds their
/// definitions, and `state` what each one's fires did, their queues of
/// asks, and the scheduler's own files.
#[derive(Clone)]
pub struct Places {
    pub jobs: PathBuf,
    pub state: PathBuf,
}

impl Places {
    pub fn home() -> Result<Self, String> {
        let home = std::env::var_os("HOME").ok_or("no HOME for automations")?;
        Ok(Self::under(Path::new(&home)))
    }
    /// Under the HOME `home`.
    pub(crate) fn under(home: &Path) -> Self {
        let state = agent_client::config::home_in(home).join("automations");
        Self {
            jobs: state.join("jobs"),
            state,
        }
    }
    /// The trigger's definition.
    pub(crate) fn job(&self, name: &str) -> PathBuf {
        self.jobs.join(format!("{name}.json"))
    }
    fn last(&self, name: &str) -> PathBuf {
        self.state.join(format!("{name}.json"))
    }
    /// The trigger's asks: the scheduler runs its fire while any is there,
    /// one fire at a time, and again after one that ends with an ask still
    /// there.
    pub(crate) fn asks(&self, name: &str) -> PathBuf {
        self.state.join(format!("{name}.asks"))
    }
    /// The ask a fire took out of the queue, until it is done with it.
    pub(crate) fn taking(&self, name: &str) -> PathBuf {
        taking(&self.asks(name))
    }
    /// The turn an ask from `fire NAME` sent, for the `fire` waiting on it:
    /// beside the trigger's files, so a trigger that ends with that send
    /// does not take it. `fire` removes it, and Sonny's start one left.
    fn receipt(&self, name: &str, file: &str) -> PathBuf {
        self.state.join(format!(".fired.{name}.{file}"))
    }
    /// The scheduler's doorbell, a FIFO it listens on: a byte written
    /// there has it look again now.
    pub(crate) fn doorbell(&self) -> PathBuf {
        self.state.join(".ring")
    }
    /// What a fire of the trigger holds a lock on while it runs: a plain
    /// file, since not every system locks a folder or a FIFO.
    pub(crate) fn running(&self, name: &str) -> PathBuf {
        self.locks().join(format!("{name}.lock"))
    }
    /// What the one scheduler of this HOME holds a lock on.
    pub(crate) fn scheduling(&self) -> PathBuf {
        self.locks().join("scheduler")
    }
    /// Up to when the scheduler looked at each trigger's calendar.
    pub(crate) fn looked(&self) -> PathBuf {
        self.locks().join("looked")
    }
    /// What changed in [`Places::looked`] since it was last written whole,
    /// a line each.
    pub(crate) fn looked_log(&self) -> PathBuf {
        self.locks().join("looked.log")
    }
    /// The scheduler's own folder, which [`finish`] leaves, so neither a
    /// lock nor a write of its own under way is taken from it.
    fn locks(&self) -> PathBuf {
        self.state.join(".scheduler")
    }
}

/// A HOME's tag in the labels of jobs Sonny gives the system: eight hex
/// digits of a 64-bit FNV-1a hash of its path, folded to 32 bits, with any
/// trailing `/` left out. launchd keeps one domain per user, and systemd
/// one manager, whatever HOME is: a test or eval HOME's job sits beside the
/// user's own, under a label of its own.
pub(crate) fn home_tag(home: &std::ffi::OsStr) -> String {
    use std::os::unix::ffi::OsStrExt;
    let bytes = home.as_bytes();
    let end = bytes
        .iter()
        .rposition(|&b| b != b'/')
        .map_or(1, |at| at + 1);
    let hash = bytes[..end.min(bytes.len())]
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, &b| {
            (hash ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        });
    format!("{:08x}", (hash ^ (hash >> 32)) as u32)
}

/// An XDG base folder: its variable when set to a full path, else its
/// place under HOME.
pub(crate) fn xdg(key: &str, home: &Path, under: &str) -> PathBuf {
    std::env::var_os(key)
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .unwrap_or_else(|| home.join(under))
}

/// What is told once a trigger's definition changed: Sonny's scheduler,
/// made sure of and woken ([`ring`]). An error is a scheduler that cannot
/// run here, and the change is undone. Tests stand in for it.
pub type Ring<'a> = &'a dyn Fn() -> Result<(), String>;

/// Sonny's scheduler for this HOME, set up when it is not and woken.
pub fn ring() -> Result<(), String> {
    crate::scheduler::ring()
}

/// Wake the scheduler of `places` when it runs, writing `bytes` on its
/// doorbell. Whether one was listening.
fn poke_bytes(places: &Places, bytes: &[u8]) -> bool {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    // No reader is ENXIO at once, never a wait.
    std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(places.doorbell())
        .and_then(|mut fifo| match fifo.write(bytes) {
            // A named ring may not fit even when a general ring does.
            // A completely full pipe already gets a full pass.
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => match fifo.write(&[1]) {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(1),
                done => done,
            },
            done => done,
        })
        .is_ok()
}

/// Wake the scheduler of `places` when it runs: a byte on its doorbell.
/// Whether one was listening.
pub(crate) fn poke(places: &Places) -> bool {
    poke_bytes(places, &[1])
}

/// Wake the scheduler of `places` for an ask queued on trigger `name`:
/// atomic under `PIPE_BUF` (a valid name is at most 128 ASCII bytes).
fn poke_ask(places: &Places, name: &str) -> bool {
    poke_bytes(places, format!("?{name}\n").as_bytes())
}

/// Which daemon a trigger reaches: its store, which a fire may start the
/// daemon of, and the socket that daemon listens on, when it was given one.
/// A socket without its store is reached but never started.
#[derive(Debug, Clone, PartialEq)]
pub struct Daemon {
    pub store: Option<PathBuf>,
    pub socket: Option<PathBuf>,
}

/// The daemon's own socket for `socket`, which in a confined bot's shell
/// on macOS is that bot's (`SOCKET.d/ID`, as the daemon opens them), the
/// only one the shell itself reaches: what an automation keeps is reached
/// outside every sandbox, after that socket stops listening, and only the
/// daemon's own lends a gate its sandbox.
fn public(socket: PathBuf) -> PathBuf {
    let own = || {
        socket.file_name()?.to_str()?.parse::<i64>().ok()?;
        let folder = socket.parent()?;
        let name = folder.file_name()?.to_str()?.strip_suffix(".d")?;
        Some(folder.with_file_name(name))
    };
    own().unwrap_or(socket)
}

impl Daemon {
    /// The daemon of the shell the trigger is made from, found as the CLI
    /// finds it. An agent's shell has both its daemon's store and socket.
    pub(crate) fn current() -> Result<Self, String> {
        // A launchd job has no working folder: paths are kept absolute.
        let absolute = |p: PathBuf| std::path::absolute(&p).unwrap_or(p);
        let socket = std::env::var_os("AGENT_SOCKET")
            .map(PathBuf::from)
            .map(absolute);
        let store = std::env::var_os("AGENT_STORE")
            .map(PathBuf::from)
            .map(absolute)
            .or_else(|| {
                socket
                    .is_none()
                    .then(agent_client::config::home)
                    .flatten()
                    .map(|home| home.join("state.sqlite"))
            });
        if store.is_none() && socket.is_none() {
            return Err("no AGENT_STORE or HOME to find the daemon".into());
        }
        Ok(Self { store, socket })
    }
    pub(crate) fn socket(&self) -> Result<PathBuf, String> {
        match (&self.socket, &self.store) {
            (Some(socket), _) => Ok(socket.clone()),
            (None, Some(store)) => {
                agent_client::socket::default_socket(store).map_err(|e| e.to_string())
            }
            (None, None) => Err("no --store or --socket".into()),
        }
    }
}

/// Who wrote a trigger's `--if`, and so where it runs.
#[derive(Debug, Clone, PartialEq)]
pub enum Writer {
    /// The person, from their own terminal, or Sonny: it runs as the person.
    Person,
    /// An agent, pinned by id: it runs in that agent's sandbox, as its own
    /// commands do, since the agent can rewrite what it runs.
    Agent(String, i64),
}

/// One trigger, as its plist's arguments carry it.
#[derive(Debug, Clone, PartialEq)]
pub struct Trigger {
    pub name: String,
    pub generation: String,
    pub not_before: Option<i64>,
    /// The agent it messages, pinned by the id it had when the trigger was
    /// made.
    pub bot: String,
    pub bot_id: i64,
    /// The agent that added it, pinned by id; none for the person, from
    /// their own terminal, or Sonny.
    pub by: Option<(String, i64)>,
    /// How it was asked for, to show: `every 30m`, `file /a/b`, `fire`.
    pub when: String,
    /// A one-off's time; it fires once, then removes itself.
    pub at: Option<i64>,
    /// The repository whose HEAD it follows; a fire for any other write to
    /// its HEAD log sends nothing.
    pub commit: Option<PathBuf>,
    /// Where `--if` runs: the folder `add` ran in.
    pub dir: Option<PathBuf>,
    /// `sh -c` this first; anything but exit 0 skips the fire.
    pub gate: Option<String>,
    /// Who wrote `gate`. None for one written before Sonny recorded it
    /// (0.9.0), which runs only when it is one of Sonny's own.
    pub gate_by: Option<Writer>,
    /// How long `gate` may run, in seconds; [`GATE_TIMEOUT`] when none.
    pub gate_timeout: Option<u64>,
    /// Ends once its schedule came this many times, whatever came of each
    /// (iCalendar's `COUNT`): a message sent, its `--if` saying no, a busy
    /// agent's skip.
    pub runs: Option<u64>,
    /// Ends at this time, seconds since the epoch, sending nothing more.
    pub until: Option<i64>,
    /// The path `--file` watches, which each fire checks is still not one
    /// every fire writes.
    pub file: Option<PathBuf>,
    pub daemon: Daemon,
    /// The store lineage its daemon announced when it was made; a daemon
    /// on that socket serving another store is not its daemon.
    pub store_id: String,
    pub message: String,
}

impl Trigger {
    /// The fire's arguments, after the executable.
    fn args(&self) -> Vec<String> {
        let mut args = vec![
            FIRE_FLAG.into(),
            "--name".into(),
            self.name.clone(),
            "--generation".into(),
            self.generation.clone(),
        ];
        let mut pair = |flag: &str, value: String| args.extend([flag.to_owned(), value]);
        pair("--bot", self.bot.clone());
        pair("--bot-id", self.bot_id.to_string());
        if let Some((by, id)) = &self.by {
            pair("--by", by.clone());
            pair("--by-id", id.to_string());
        }
        pair("--when", self.when.clone());
        if let Some(first) = self.not_before {
            pair("--not-before", first.to_string());
        }
        if let Some(at) = self.at {
            pair("--at", at.to_string());
        }
        let path = |p: &PathBuf| p.to_string_lossy().into_owned();
        if let Some(repo) = &self.commit {
            pair("--commit", path(repo));
        }
        if let Some(dir) = &self.dir {
            pair("--dir", path(dir));
        }
        if let Some(gate) = &self.gate {
            pair("--if", gate.clone());
        }
        match &self.gate_by {
            Some(Writer::Agent(by, id)) => {
                pair("--if-by", by.clone());
                pair("--if-by-id", id.to_string());
            }
            Some(Writer::Person) => pair("--if-by-person", "1".into()),
            None => {}
        }
        if let Some(secs) = self.gate_timeout {
            pair("--if-timeout", secs.to_string());
        }
        if let Some(runs) = self.runs {
            pair("--runs", runs.to_string());
        }
        if let Some(until) = self.until {
            pair("--until", until.to_string());
        }
        if let Some(file) = &self.file {
            pair("--file", path(file));
        }
        if let Some(store) = &self.daemon.store {
            pair("--store", path(store));
        }
        if let Some(socket) = &self.daemon.socket {
            pair("--socket", path(socket));
        }
        pair("--store-id", self.store_id.clone());
        args.extend(["--".into(), self.message.clone()]);
        args
    }

    /// Read back from a fire's arguments, after the flag. One written with
    /// a flag automations no longer take is no trigger: its row names the
    /// flag (`invalid_automation: --start`), and it is added again.
    fn parse(args: &[String]) -> Result<Self, String> {
        let bad = |what: &str| format!("invalid_automation: {what}");
        let mut v = std::collections::HashMap::<&str, &String>::new();
        let mut iter = args.iter();
        let message = loop {
            let Some(flag) = iter.next() else {
                return Err(bad("no message"));
            };
            if flag == "--" {
                break iter.cloned().collect::<Vec<_>>().join(" ");
            }
            const FLAGS: [&str; 21] = [
                "--name",
                "--generation",
                "--bot",
                "--bot-id",
                "--by",
                "--by-id",
                "--when",
                "--not-before",
                "--at",
                "--commit",
                "--dir",
                "--if",
                "--if-by",
                "--if-by-id",
                "--if-by-person",
                "--if-timeout",
                "--runs",
                "--until",
                "--file",
                "--store",
                "--socket",
            ];
            let known = FLAGS
                .iter()
                .chain(&["--store-id"])
                .find(|f| **f == flag)
                .ok_or_else(|| bad(flag))?;
            let value = iter
                .next()
                .ok_or_else(|| bad(&format!("{flag} needs a value")))?;
            v.insert(*known, value);
        };
        let text = |flag: &str| v.get(flag).map(|s| s.to_string());
        let need = |flag: &str| text(flag).ok_or_else(|| bad(&format!("no {flag}")));
        let number = |flag: &str| -> Result<Option<i64>, String> {
            text(flag)
                .map(|s| s.parse().map_err(|_| bad(flag)))
                .transpose()
        };
        let pinned = |flag: &str, id: &str| -> Result<Option<(String, i64)>, String> {
            match (text(flag), number(id)?) {
                (Some(name), Some(id)) => Ok(Some((name, id))),
                (None, None) => Ok(None),
                _ => Err(bad(&format!("{flag} goes with {id}"))),
            }
        };
        let (bot, bot_id) = pinned("--bot", "--bot-id")?.ok_or_else(|| bad("no --bot"))?;
        let daemon = Daemon {
            store: text("--store").map(PathBuf::from),
            socket: text("--socket").map(PathBuf::from),
        };
        if daemon.store.is_none() && daemon.socket.is_none() {
            return Err(bad("no --store or --socket"));
        }
        Ok(Self {
            name: need("--name")?,
            generation: need("--generation")?,
            not_before: number("--not-before")?,
            bot,
            bot_id,
            by: pinned("--by", "--by-id")?,
            when: need("--when")?,
            at: number("--at")?,
            commit: text("--commit").map(PathBuf::from),
            dir: text("--dir").map(PathBuf::from),
            gate: text("--if"),
            gate_by: match (pinned("--if-by", "--if-by-id")?, text("--if-by-person")) {
                (Some((by, id)), None) => Some(Writer::Agent(by, id)),
                (None, Some(_)) => Some(Writer::Person),
                (None, None) => None,
                (Some(_), Some(_)) => return Err(bad("--if-by and --if-by-person")),
            },
            gate_timeout: number("--if-timeout")?.map(|secs| secs.max(1) as u64),
            runs: number("--runs")?.map(|n| n.max(1) as u64),
            until: number("--until")?,
            file: text("--file").map(PathBuf::from),
            daemon,
            store_id: need("--store-id")?,
            message,
        })
    }

    /// Its row, with what its fires left in `state`: the last outcome, the
    /// times its schedule came and the messages sent.
    fn json(&self, state: &Value) -> Value {
        let mut row = json!({"name": self.name, "generation": self.generation, "when": self.when,
            "bot": self.bot, "bot_id": self.bot_id,
            "by": self.by.as_ref().map(|(by, _)| by), "by_id": self.by.as_ref().map(|(_, id)| id),
            "if": self.gate, "runs": self.runs,
            "until": self.until.map(until_text),
            "ticks": state["ticks"].as_u64().unwrap_or(0),
            "sent": state["sent"].as_u64().unwrap_or(0), "message": self.message,
            "once": self.at.is_some(), "last": state["last"],
            "checked": state["checked"]});
        if let Some(limit) = self.gate_timeout_text() {
            row["if_timeout"] = json!(limit);
        }
        row
    }

    /// How long its `--if` may run, as it runs it.
    fn gate_limit(&self) -> Duration {
        self.gate_timeout.map_or(GATE_TIMEOUT, Duration::from_secs)
    }

    /// Its own `--if-timeout`, as `--if-timeout` takes one, when it set one.
    fn gate_timeout_text(&self) -> Option<String> {
        self.gate_timeout.map(|secs| format!("{secs}s"))
    }

    /// The first field another trigger of its name differs in, to name in
    /// `automation_exists`. Its generation and first time are when it was
    /// made, not what it is.
    fn differs(&self, other: &Self) -> Option<&'static str> {
        [
            ("when", self.when == other.when),
            (
                "bot",
                (&self.bot, self.bot_id) == (&other.bot, other.bot_id),
            ),
            ("message", self.message == other.message),
            (
                "if",
                (&self.gate, &self.gate_by) == (&other.gate, &other.gate_by),
            ),
            ("if_timeout", self.gate_timeout == other.gate_timeout),
            ("runs", self.runs == other.runs),
            ("until", self.until == other.until),
            ("by", self.by == other.by),
            ("commit", self.commit == other.commit),
            ("dir", self.dir == other.dir),
            ("daemon", self.daemon == other.daemon),
            ("store_id", self.store_id == other.store_id),
        ]
        .into_iter()
        .find(|(_, same)| !same)
        .map(|(field, _)| field)
    }
}

/// A local wall-clock time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Local {
    pub year: i32,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
}

pub(crate) fn local(epoch: i64) -> Local {
    let tm = agent_client::clock::local(epoch);
    Local {
        year: tm.tm_year + 1900,
        month: (tm.tm_mon + 1) as u8,
        day: tm.tm_mday as u8,
        hour: tm.tm_hour as u8,
        minute: tm.tm_min as u8,
    }
}

/// `epoch` as a date in local time, as a page writes one:
/// `Fri 20 Nov 09:00`.
pub(crate) fn date(epoch: i64) -> String {
    let tm = agent_client::clock::local(epoch);
    use agent_client::clock::{DAYS, MONTHS};
    format!(
        "{} {} {} {:02}:{:02}",
        DAYS[tm.tm_wday.clamp(0, 6) as usize],
        tm.tm_mday,
        MONTHS[tm.tm_mon.clamp(0, 11) as usize],
        tm.tm_hour,
        tm.tm_min
    )
}

/// The time a local wall-clock time names, when it names one.
pub(crate) fn epoch_of(at: Local) -> Option<i64> {
    mktime(at, -1)
}

/// Every moment a local time names, earliest first: two for a time the
/// clock goes through twice as daylight saving ends, none for one it
/// skips.
pub(crate) fn epochs_of(at: Local) -> Vec<i64> {
    let mut found: Vec<i64> = [0, 1]
        .into_iter()
        .filter_map(|dst| mktime(at, dst))
        .collect();
    found.sort_unstable();
    found.dedup();
    found
}

/// `at` as a moment, with daylight saving as `dst` says (-1: as the zone
/// has it), when it names that local time.
fn mktime(at: Local, dst: i32) -> Option<i64> {
    // SAFETY: mktime reads and normalizes the struct it is given.
    let epoch = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        tm.tm_year = at.year - 1900;
        tm.tm_mon = at.month as i32 - 1;
        tm.tm_mday = at.day as i32;
        tm.tm_hour = at.hour as i32;
        tm.tm_min = at.minute as i32;
        tm.tm_isdst = dst;
        libc::mktime(&mut tm)
    };
    (epoch != -1 && local(epoch as i64) == at).then_some(epoch as i64)
}

pub(crate) fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// One `StartCalendarInterval` entry; a field left out matches any value.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Entry {
    pub month: Option<u8>,
    pub day: Option<u8>,
    pub weekday: Option<u8>,
    pub hour: Option<u8>,
    pub minute: Option<u8>,
}

impl Entry {
    /// Its fields, `{"hour": 9, "minute": 0}`: one left out is any value.
    fn fields(&self) -> [(&'static str, Option<u8>); 5] {
        [
            ("month", self.month),
            ("day", self.day),
            ("weekday", self.weekday),
            ("hour", self.hour),
            ("minute", self.minute),
        ]
    }
    pub(crate) fn json(&self) -> Value {
        Value::Object(
            self.fields()
                .into_iter()
                .filter_map(|(key, value)| Some((key.to_owned(), json!(value?))))
                .collect(),
        )
    }
    fn of(value: &Value) -> Option<Self> {
        let field = |key: &str| match &value[key] {
            Value::Null => Some(None),
            v => v.as_u64().and_then(|n| u8::try_from(n).ok()).map(Some),
        };
        value.is_object().then_some(())?;
        Some(Self {
            month: field("month")?,
            day: field("day")?,
            weekday: field("weekday")?,
            hour: field("hour")?,
            minute: field("minute")?,
        })
    }
}

/// When, as asked for: how to show it, launchd's entries, a one-off's
/// time, and the path launchd watches.
#[derive(Debug, PartialEq)]
pub struct When {
    pub text: String,
    pub entries: Vec<Entry>,
    pub not_before: Option<i64>,
    pub at: Option<i64>,
    pub watch: Option<PathBuf>,
}

fn amount(value: &str) -> Option<(u32, char)> {
    let unit = value.chars().last()?;
    let n = value[..value.len() - unit.len_utf8()].parse().ok()?;
    (n > 0).then_some((n, unit))
}

/// `--every N{m,h,d}`: counted from the next whole minute, so the first
/// time is one interval after it. Minutes divide an hour and hours a day, which is what a calendar
/// can repeat; anything else is a `--cron`.
pub fn every(value: &str, now: i64) -> Result<When, String> {
    let bad = || {
        format!(
            "invalid_every: {value}: minutes that divide 60, hours that divide 24, or 1d; use --cron for others"
        )
    };
    let (n, unit) = amount(value).ok_or_else(bad)?;
    // From the next whole minute: launchd keeps minutes, and a time never comes early.
    let from = local(now + (60 - now.rem_euclid(60)) % 60);
    let entries = match unit {
        'm' if 60 % n == 0 => (0..60 / n)
            .map(|k| Entry {
                minute: Some(((from.minute as u32 % n) + k * n) as u8),
                ..Entry::default()
            })
            .collect(),
        'h' if 24 % n == 0 => (0..24 / n)
            .map(|k| Entry {
                hour: Some(((from.hour as u32 % n) + k * n) as u8),
                minute: Some(from.minute),
                ..Entry::default()
            })
            .collect(),
        'd' if n == 1 => vec![Entry {
            hour: Some(from.hour),
            minute: Some(from.minute),
            ..Entry::default()
        }],
        _ => return Err(bad()),
    };
    Ok(When {
        text: format!("every {value}"),
        not_before: Some(
            now + (60 - now.rem_euclid(60)) % 60
                + i64::from(n)
                    * match unit {
                        'm' => 60,
                        'h' => 3600,
                        _ => 86400,
                    },
        ),
        entries,
        at: None,
        watch: None,
    })
}

/// A one-off at `epoch`, whole minutes.
fn once(epoch: i64, now: i64) -> Result<When, String> {
    if epoch <= now {
        return Err("invalid_at: that time has passed".into());
    }
    if epoch - now > MAX_AHEAD {
        return Err("invalid_at: a one-off must be within a year".into());
    }
    let at = local(epoch);
    Ok(When {
        not_before: None,
        text: format!(
            "at {}-{:02}-{:02} {:02}:{:02}",
            at.year, at.month, at.day, at.hour, at.minute
        ),
        entries: vec![Entry {
            month: Some(at.month),
            day: Some(at.day),
            hour: Some(at.hour),
            minute: Some(at.minute),
            weekday: None,
        }],
        at: Some(epoch - epoch % 60),
        watch: None,
    })
}

/// `--in N{m,h}`: a one-off that long from now.
pub fn after(value: &str, now: i64) -> Result<When, String> {
    let bad = || format!("invalid_in: {value}: N minutes (m) or hours (h)");
    let (n, unit) = amount(value).ok_or_else(bad)?;
    let seconds = match unit {
        'm' => n as i64 * 60,
        'h' => n as i64 * 3600,
        _ => return Err(bad()),
    };
    // launchd keeps whole minutes: the next one at or after the delay, never before it.
    let epoch = now + seconds;
    once(epoch + (60 - epoch.rem_euclid(60)) % 60, now)
}

/// `YYYY-MM-DD HH:MM` in local time, as `--at` and `--until` and a
/// subscription's `until` are written, in seconds since the epoch.
pub fn moment(value: &str) -> Result<i64, String> {
    let bad = || format!("invalid_at: {value}: YYYY-MM-DD HH:MM");
    let (date, time) = value.trim().split_once([' ', 'T']).ok_or_else(bad)?;
    let parts =
        |text: &str, sep| -> Option<Vec<u32>> { text.split(sep).map(|p| p.parse().ok()).collect() };
    let (Some(date), Some(time)) = (parts(date, '-'), parts(time, ':')) else {
        return Err(bad());
    };
    let (&[year, month, day], &[hour, minute]) = (&date[..], &time[..]) else {
        return Err(bad());
    };
    let small = |v: u32, high: u32| (v <= high).then_some(v as u8).ok_or_else(bad);
    let wanted = Local {
        year: i32::try_from(year).map_err(|_| bad())?,
        month: small(month, 12)?,
        day: small(day, 31)?,
        hour: small(hour, 23)?,
        minute: small(minute, 59)?,
    };
    epoch_of(wanted).ok_or_else(bad)
}

/// `epoch` as `--until` and `--at` are written, in local time.
pub(crate) fn until_text(epoch: i64) -> String {
    let local = local(epoch);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        local.year, local.month, local.day, local.hour, local.minute
    )
}

/// `--at 'YYYY-MM-DD HH:MM'`, local time.
pub fn at(value: &str, now: i64) -> Result<When, String> {
    once(moment(value)?, now)
}

/// One cron field: `*`, or values, ranges and steps separated by commas.
/// `None` is any value.
fn field(text: &str, low: u8, high: u8) -> Result<Option<Vec<u8>>, String> {
    if text == "*" {
        return Ok(None);
    }
    let bad = || format!("invalid_cron: {text}");
    let mut values = Vec::new();
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => (
                range,
                step.parse::<u8>().ok().filter(|s| *s > 0).ok_or_else(bad)?,
            ),
            None => (part, 1),
        };
        let (from, to) = match range {
            "*" => (low, high),
            _ => match range.split_once('-') {
                Some((a, b)) => (a.parse().map_err(|_| bad())?, b.parse().map_err(|_| bad())?),
                None => {
                    let v = range.parse().map_err(|_| bad())?;
                    (v, if part.contains('/') { high } else { v })
                }
            },
        };
        if from < low || to > high || from > to {
            return Err(bad());
        }
        values.extend((from..=to).step_by(step as usize));
    }
    values.sort_unstable();
    values.dedup();
    Ok(Some(values))
}

/// `--cron 'MIN HOUR DAY MONTH WEEKDAY'`, as cron reads it: a time matches
/// when either the day or the weekday does, when both are given.
pub fn cron(expression: &str) -> Result<When, String> {
    let parts: Vec<&str> = expression.split_whitespace().collect();
    let [minute, hour, day, month, weekday] = parts[..] else {
        return Err(format!("invalid_cron: {expression}: five fields"));
    };
    let minutes = field(minute, 0, 59)?;
    let hours = field(hour, 0, 23)?;
    let days = field(day, 1, 31)?;
    let months = field(month, 1, 12)?;
    // 7 is Sunday as well as 0.
    let weekdays = field(weekday, 0, 7)?.map(|w| {
        let mut w: Vec<u8> = w.into_iter().map(|d| d % 7).collect();
        w.sort_unstable();
        w.dedup();
        w
    });
    let any = |values: &Option<Vec<u8>>| match values {
        None => vec![None],
        Some(values) => values.iter().copied().map(Some).collect(),
    };
    // Counted before any is made: a broad expression is refused, not built.
    let count = |f: &Option<Vec<u8>>| f.as_ref().map_or(1, Vec::len);
    let each = count(&months) * count(&hours) * count(&minutes);
    let needed = match (&days, &weekdays) {
        (Some(_), Some(_)) => each * (count(&days) + count(&weekdays)),
        _ => each * count(&days) * count(&weekdays),
    };
    if needed > MAX_ENTRIES {
        return Err(format!(
            "invalid_cron: {expression} needs more than {MAX_ENTRIES} calendar entries; narrow it"
        ));
    }
    let product = |days: &Option<Vec<u8>>, weekdays: &Option<Vec<u8>>| {
        let mut out = Vec::new();
        for month in any(&months) {
            for day in any(days) {
                for weekday in any(weekdays) {
                    for hour in any(&hours) {
                        for minute in any(&minutes) {
                            out.push(Entry {
                                month,
                                day,
                                weekday,
                                hour,
                                minute,
                            });
                        }
                    }
                }
            }
        }
        out
    };
    let entries = match (&days, &weekdays) {
        (Some(_), Some(_)) => {
            let mut both = product(&days, &None);
            both.extend(product(&None, &weekdays));
            both
        }
        _ => product(&days, &weekdays),
    };
    Ok(When {
        text: format!("cron {expression}"),
        not_before: None,
        entries,
        at: None,
        watch: None,
    })
}

pub(crate) fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// `--file PATH`: a write to the file, or a file added to or removed from
/// it when it is a folder. It need not exist yet.
pub fn file(value: &str) -> Result<When, String> {
    let path = std::path::absolute(value).map_err(|e| format!("invalid_file: {value}: {e}"))?;
    watchable(&path).map_err(|why| format!("invalid_file: {value}: {why}"))?;
    Ok(When {
        text: format!("file {}", path.display()),
        entries: Vec::new(),
        not_before: None,
        at: None,
        watch: Some(path),
    })
}

/// A path a trigger can watch: one with a control character, or ending in
/// a space or a backslash, reads back wrong wherever it is shown or
/// quoted (a systemd unit, as triggers once were, trims it or runs it on
/// into the next line), so it is refused on every system alike.
fn watchable(path: &Path) -> Result<(), &'static str> {
    let text = path.to_string_lossy();
    let end = text.ends_with(|c: char| c.is_whitespace() || c == '\\');
    match text.chars().any(char::is_control) || end {
        true => Err(
            "a path with a control character, or ending in a space or a backslash, cannot be watched",
        ),
        false => Ok(()),
    }
}

/// git about `repo` alone, which an agent may have written: in a
/// read-only sandbox with the network off, as every listing of a checkout
/// Sonny makes (#597), so nothing its config names (an fsmonitor, a
/// signature program, the transport a partial clone fetches a missing
/// object with) runs as the person, at the add or at any fire.
fn git(repo: &Path, args: &[&str]) -> Option<String> {
    let out = crate::task::confined_bytes(repo, args, &[]).ok()?;
    // Only the newline git ends its answer with goes: a path may end in
    // spaces.
    let text = String::from_utf8_lossy(&out);
    Some(text.strip_suffix('\n').unwrap_or(&text).to_owned())
}

/// Where a repository's HEAD was when the trigger last looked, and when.
#[derive(Debug, Default, Clone, PartialEq)]
struct Seen {
    head: Option<String>,
    at: Option<i64>,
}

/// Where HEAD is now, and whether a commit was made since `since`: one
/// HEAD now reaches that the HEAD then did not, committed after the trigger
/// looked. A checkout, a reset, a rebase's start and end or a fast-forward
/// to commits that were there already reach none; a commit, an amend, a
/// merge, a cherry-pick, a rebase that rewrote commits, or a pull of work
/// committed since do. One git run for HEAD and one for the question.
fn moved(repo: &Path, since: &Seen) -> (bool, Seen) {
    // The time first: a commit HEAD does not name yet is made after it.
    let at = Some(self::now());
    let now = Seen {
        head: head(repo),
        at,
    };
    let news = match (&since.head, &now.head) {
        (_, None) => false,
        (then, now) if then == now => false,
        (then, Some(head)) => made_since(repo, then.as_deref(), head, since.at),
    };
    (news, now)
}

/// Whether `head` reaches a commit `then` does not, committed after `at`.
/// A `then` the repository no longer has (made again) reaches nothing; a
/// question git cannot answer is news.
fn made_since(repo: &Path, then: Option<&str>, head: &str, at: Option<i64>) -> bool {
    // git's dates are whole seconds: one in the second it looked counts.
    let since = at.map(|at| format!("--since=@{at}"));
    let mut args = vec!["rev-list", "-n1"];
    args.extend(since.as_deref());
    args.push(head);
    let known =
        then.filter(|then| git(repo, &["cat-file", "-e", &format!("{then}^{{commit}}")]).is_some());
    if let Some(then) = known {
        args.extend(["--not", then]);
    }
    git(repo, &args).is_none_or(|found| !found.is_empty())
}

/// The commit a repository's HEAD names, when it names one.
fn head(repo: &Path) -> Option<String> {
    git(repo, &["rev-parse", "--verify", "-q", "HEAD"])
}

/// `--commit REPO`: its HEAD moves to another commit. git writes the HEAD
/// log, in the repository's own git folder (a worktree has its own), for
/// every move, so launchd watches that; the fire sends only when the commit
/// is not the one the trigger last saw.
pub fn commit(value: &str) -> Result<(When, PathBuf), String> {
    let repo = std::path::absolute(value).map_err(|e| format!("invalid_commit: {value}: {e}"))?;
    let git_dir = git(&repo, &["rev-parse", "--absolute-git-dir"])
        .ok_or_else(|| format!("invalid_commit: {value}: not a git repository"))?;
    let log = PathBuf::from(git_dir).join("logs/HEAD");
    watchable(&log).map_err(|why| format!("invalid_commit: {value}: {why}"))?;
    // git keeps the HEAD log only where core.logAllRefUpdates says so, which
    // a bare repository does not by default: there it would never fire.
    let logs = match git(&repo, &["config", "core.logAllRefUpdates"]) {
        Some(set) => !matches!(
            set.to_ascii_lowercase().as_str(),
            "false" | "no" | "off" | "0" | ""
        ),
        None => git(&repo, &["rev-parse", "--is-bare-repository"]).as_deref() != Some("true"),
    };
    if !logs {
        return Err(format!(
            "invalid_commit: {value}: git keeps no HEAD log here; git -C {} config core.logAllRefUpdates true",
            repo.display()
        ));
    }
    Ok((
        When {
            text: format!("commit {}", repo.display()),
            entries: Vec::new(),
            not_before: None,
            at: None,
            watch: Some(log),
        },
        repo,
    ))
}

/// A trigger's definition, as the scheduler reads it: the program its
/// fire runs, the environment it runs with besides the scheduler's own
/// (the shell whose login environment starts a daemon with your keys, as
/// Sonny starts one), its calendar entries and the path it watches.
/// Without entries or a path, the scheduler runs it only when asked
/// (`fire`): an ask is a file in its queue, `NAME.asks`.
pub fn definition(
    app: &Path,
    trigger: &Trigger,
    when: &When,
    environment: &[(&str, String)],
) -> String {
    let program: Vec<String> = std::iter::once(app.to_string_lossy().into_owned())
        .chain(trigger.args())
        .collect();
    let environment: serde_json::Map<String, Value> = environment
        .iter()
        .map(|(key, value)| ((*key).to_owned(), json!(value)))
        .collect();
    let mut job = json!({
        "program": program,
        "environment": environment,
        "calendar": when.entries.iter().map(Entry::json).collect::<Vec<_>>(),
    });
    if let Some(path) = &when.watch {
        job["watch"] = json!(path.to_string_lossy());
    }
    job.to_string() + "\n"
}

/// A definition read back, as the scheduler runs it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Job {
    pub program: Vec<String>,
    pub environment: Vec<(String, String)>,
    pub calendar: Vec<Entry>,
    pub watch: Option<PathBuf>,
    /// Its own generation, for a job whose program names none, as an
    /// automation's fire does ([`crate::cleanup`]).
    pub generation: Option<String>,
}

impl Job {
    pub(crate) fn read(text: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(text).ok()?;
        let program = value["program"]
            .as_array()?
            .iter()
            .map(|arg| arg.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()?;
        let environment = match &value["environment"] {
            Value::Object(map) => map
                .iter()
                .map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
                .collect::<Option<Vec<_>>>()?,
            Value::Null => Vec::new(),
            _ => return None,
        };
        let calendar = match &value["calendar"] {
            Value::Array(entries) => entries.iter().map(Entry::of).collect::<Option<Vec<_>>>()?,
            Value::Null => Vec::new(),
            _ => return None,
        };
        let watch = match &value["watch"] {
            Value::String(path) => Some(PathBuf::from(path)),
            Value::Null => None,
            _ => return None,
        };
        let generation = value["generation"].as_str().map(str::to_owned);
        (!program.is_empty()).then_some(Self {
            program,
            environment,
            calendar,
            watch,
            generation,
        })
    }
}

/// The definition, its program changed by `change`; none when it is not one.
fn with_program(text: &str, change: impl FnOnce(&mut Vec<Value>)) -> Option<String> {
    let mut value: Value = serde_json::from_str(text).ok()?;
    change(value["program"].as_array_mut()?);
    Some(value.to_string() + "\n")
}

/// Whether a definition runs its fires with this environment and no other.
fn runs_with(text: &str, environment: &[(&str, String)]) -> bool {
    Job::read(text).is_some_and(|job| {
        job.environment.len() == environment.len()
            && environment
                .iter()
                .all(|(key, value)| job.environment.iter().any(|(k, v)| k == key && v == value))
    })
}

/// The folder beside a queue that holds the ask a fire took.
fn taking(asks: &Path) -> PathBuf {
    asks.with_extension("taking")
}

/// Make a trigger's queue folders, which the scheduler watches.
fn queues(asks: &Path) -> Result<(), String> {
    [asks.to_owned(), taking(asks)].iter().try_for_each(|dir| {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))
    })
}

/// A definition's program arguments.
fn program(text: &str) -> Option<Vec<String>> {
    Job::read(text).map(|job| job.program)
}

/// The path a definition has the scheduler watch.
fn watched(text: &str) -> Option<PathBuf> {
    Job::read(text)?.watch
}

/// The trigger a definition runs, and the Sonny it runs it with.
fn read_job(text: &str) -> Option<(Trigger, PathBuf)> {
    trigger_of(&program(text)?)
}

/// The trigger a program runs, and the Sonny it runs it with.
pub(crate) fn trigger_of(program: &[String]) -> Option<(Trigger, PathBuf)> {
    parse_program(program).ok()
}

/// [`trigger_of`], or why its program reads as no trigger: one written
/// with a flag automations no longer take names it.
fn parse_program(program: &[String]) -> Result<(Trigger, PathBuf), String> {
    let unreadable = || "unreadable: not an automation's definition".to_owned();
    let (app, rest) = program.split_first().ok_or_else(unreadable)?;
    let args = rest
        .strip_prefix(&[FIRE_FLAG.to_owned()])
        .ok_or_else(unreadable)?;
    Ok((Trigger::parse(args)?, PathBuf::from(app)))
}

/// The definition with the Sonny it runs moved from `was` to `app`.
fn with_app(text: &str, was: &Path, app: &Path) -> String {
    with_program(text, |program| {
        if program.first().and_then(Value::as_str) == Some(&*was.to_string_lossy()) {
            program[0] = json!(app.to_string_lossy());
        }
    })
    .unwrap_or_else(|| text.to_owned())
}

/// One word of a systemd unit's command or environment, as systemd reads
/// it back: C escapes inside double quotes, `%` doubled for its specifiers
/// and, in a command, `$` doubled for its variables.
pub(crate) fn quoted(text: &str, command: bool) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out += "\\\"",
            '\\' => out += "\\\\",
            '\n' => out += "\\n",
            '\t' => out += "\\t",
            '\r' => out += "\\r",
            '%' => out += "%%",
            '$' if command => out += "$$",
            c => out.push(c),
        }
    }
    out + "\""
}

/// A definition's trigger and how the scheduler runs it, or why it could
/// not be read.
type Read = Result<(Trigger, Job), String>;

const PAGE_SIZE: usize = 64;
// Shared by plist writes and record reads; oversized definitions never replace a job.
const MAX_RECORD: u64 = 128 * 1024;

/// A row's limit: its definition, which [`MAX_RECORD`] bounds, and what
/// its fires keep, the largest of which is a run's request, its message
/// with a header, escaped.
const MAX_ROW: u64 = 2 * MAX_RECORD;

fn read_record(path: &Path) -> Result<String, String> {
    read_bounded(path, MAX_RECORD)
}

fn read_bounded(path: &Path, max: u64) -> Result<String, String> {
    use std::io::Read;
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(max + 1).read_to_string(&mut text))
        .map_err(|e| format!("unreadable: {e}"))?;
    if text.len() as u64 > max {
        return Err("unreadable: automation record too large".into());
    }
    Ok(text)
}

fn read_trigger(path: &Path) -> Read {
    read_record(path).and_then(|text| {
        let job = Job::read(&text)
            .ok_or_else(|| "unreadable: not an automation's definition".to_owned())?;
        Ok((parse_program(&job.program)?.0, job))
    })
}

/// Walk one definition at a time when refreshing Sonny's path.
fn read_all(places: &Places) -> impl Iterator<Item = (String, Read)> {
    std::fs::read_dir(&places.jobs)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(move |e| {
            let file = e.file_name().into_string().ok()?;
            let name = file.strip_suffix(".json")?.to_owned();
            valid_name(&name).ok()?;
            Some((name, read_trigger(&e.path())))
        })
}

impl Trigger {
    /// The agent whose sandbox runs its `--if`, or None to run it as the
    /// person. One written before Sonny recorded whose a gate is (0.9.0)
    /// could be an agent's, so it runs nowhere, and the check fails, told
    /// once to the agent, until the automation is added again; but for
    /// Sonny's own, which it knows by its whole text: an ask's deadline's
    /// `'SONNY' ask open 'BOT' TURN 'CALL'`.
    fn gate_runs_as(&self) -> Result<Option<(&str, i64)>, String> {
        match &self.gate_by {
            Some(Writer::Agent(by, id)) => Ok(Some((by, *id))),
            Some(Writer::Person) => Ok(None),
            None if self
                .gate
                .as_deref()
                .is_none_or(|gate| self.sonnys_gate(gate)) =>
            {
                Ok(None)
            }
            None => Err(
                "--if: added before Sonny 0.9.0 recorded who wrote a gate, so it does not \
                 run until the automation is added again (replace), which runs it in the sandbox \
                 of the agent that adds it"
                    .into(),
            ),
        }
    }

    /// Whether its `--if` can run as the scheduler runs its definition
    /// `job`: one an agent wrote runs in that agent's sandbox, which takes
    /// Agent's binary, looked for as the fire looks ([`crate::agent_bin`])
    /// with the definition's `AGENT_BIN` and Sonny. Its row says why not,
    /// ahead of the fire that would find it (`if_cannot_run`).
    fn say_gate_cannot_run(&self, job: &Job, row: &mut Value) {
        if self.gate.is_none() {
            return;
        }
        let cannot = match self.gate_runs_as() {
            Err(why) => why,
            Ok(None) => return,
            Ok(Some(_)) => {
                let given = (job.environment.iter())
                    .find(|(key, _)| key == AGENT_BIN)
                    .map(|(_, path)| PathBuf::from(path));
                let me = job.program.first().map(PathBuf::from);
                match crate::agent_at(&crate::agent_places(given, me.as_deref())) {
                    Ok(_) => return,
                    Err(missing) => no_agent(&missing),
                }
            }
        };
        row["if_cannot_run"] = json!(cannot);
    }

    /// Whether `gate` is one Sonny writes, word for word.
    fn sonnys_gate(&self, gate: &str) -> bool {
        let quote = |p: &Path| format!("'{}'", p.to_string_lossy().replace('\'', r"'\''"));
        /// What follows a quoted word with no quote in it.
        fn word(text: &str) -> Option<&str> {
            let text = text.strip_prefix('\'')?;
            Some(&text[text.find('\'')? + 1..])
        }
        let ask = || {
            let Some(sonny) = crate::skills::sonny_path() else {
                return false;
            };
            (|| {
                let rest = gate.strip_prefix(&format!("{} ask open ", quote(&sonny)))?;
                let (turn, rest) = word(rest)?.strip_prefix(' ')?.split_once(' ')?;
                (turn.bytes().all(|b| b.is_ascii_digit()) && !turn.is_empty()).then_some(())?;
                word(rest).filter(|end| end.is_empty())
            })()
            .is_some()
        };
        ask()
    }
}

fn triggers(places: &Places) -> Vec<(Trigger, Job)> {
    read_all(places).filter_map(|(_, r)| r.ok()).collect()
}

fn read_json(path: &Path) -> Option<Value> {
    read_bounded(path, MAX_ROW)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
}

/// What this trigger's fires left: its state file, when it is this
/// trigger's and not an earlier one's of the same name.
fn state(places: &Places, trigger: &Trigger) -> Value {
    read_json(&places.last(&trigger.name))
        .filter(|r| r["generation"] == trigger.generation)
        .unwrap_or(Value::Null)
}

/// A bounded page in name order. Directory scans retain only the next
/// PAGE_SIZE + 1 names; only that page's messages and results are read.
pub fn list(places: &Places, after: Option<&str>) -> Value {
    let mut names = std::collections::BTreeSet::new();
    for dir in [&places.jobs, &places.state] {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let file = e.file_name();
            let Some(name) = file.to_str().and_then(|f| f.strip_suffix(".json")) else {
                continue;
            };
            if valid_name(name).is_err() || after.is_some_and(|a| name <= a) {
                continue;
            }
            names.insert(name.to_owned());
            if names.len() > PAGE_SIZE + 1 {
                names.pop_last();
            }
        }
    }
    let more = names.len() > PAGE_SIZE;
    if more {
        names.pop_last();
    }
    let next = more.then(|| names.last().cloned()).flatten();
    let rows: Vec<_> = names.into_iter().map(|name| row(places, &name)).collect();
    json!({"automations": rows, "next_after": next})
}

/// What a backup keeps of this HOME's triggers: each one's definition as
/// it was asked for, by name, without what its fires did nor the ids its
/// daemon gave, which a new machine's store does not have. It is a list to
/// read: nothing is set up from it, and a restore hands it to each
/// folder's lead ([`restored`]).
pub fn backed_up(places: &Places) -> Vec<Value> {
    let mut all: Vec<Value> = (triggers(places).into_iter())
        .map(|(trigger, _)| trigger.backed_up())
        .collect();
    all.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    all
}

impl Trigger {
    fn backed_up(&self) -> Value {
        let mut kept = json!({"name": self.name, "when": self.when, "bot": self.bot,
            "by": self.by.as_ref().map(|(by, _)| by), "if": self.gate,
            "runs": self.runs, "until": self.until.map(until_text),
            "once": self.at.is_some(), "commit": self.commit, "file": self.file,
            "dir": self.dir, "message": self.message});
        if let Some(limit) = self.gate_timeout_text() {
            kept["if_timeout"] = json!(limit);
        }
        kept
    }
}

/// Where a restore leaves the backup's list of triggers, and which
/// projects' leads were handed theirs, a line each.
fn restored_list(home: &Path) -> PathBuf {
    agent_client::config::home_in(home).join("restored-automations.json")
}

fn restored_told(home: &Path) -> PathBuf {
    agent_client::config::home_in(home).join("restored-told")
}

/// A restore's list of triggers, `held` as the backup holds it, for the
/// leads of this machine to set up again; a backup that holds none leaves
/// none, and no lead was handed any of it yet.
pub fn restore(home: &Path, held: Option<&[u8]>) -> Result<(), String> {
    let (list, told) = (restored_list(home), restored_told(home));
    let _ = std::fs::remove_file(&told);
    match held {
        Some(bytes) => {
            if let Some(dir) = list.parent() {
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            }
            agent_client::files::replace_mode(&list, bytes, 0o600)
        }
        None => match std::fs::remove_file(&list) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
            _ => Ok(()),
        },
    }
}

/// What a restore brought that no lead was handed yet: the rows of the
/// folders whose lead has not opened since, which a backup keeps until it
/// has, so a sync before then does not lose them.
pub fn pending_restored(home: &Path) -> Vec<Value> {
    let told = crate::upgrade::lines(&restored_told(home));
    let list = restored_rows(home);
    let projects = restored_projects(&list, &told);
    (list.iter())
        .filter(|row| {
            let bot = row["bot"].as_str().unwrap_or_default();
            owner(bot, &projects).is_none_or(|project| !told.iter().any(|t| t == project))
        })
        .cloned()
        .collect()
}

fn restored_rows(home: &Path) -> Vec<Value> {
    (std::fs::read(restored_list(home)).ok())
        .and_then(|list| serde_json::from_slice(&list).ok())
        .unwrap_or_default()
}

/// The projects a restored list names: each lead a row messages or was
/// added by, with `more` (one told, or one opening now). A
/// folder's leads each have their own look in it, so each folder that had
/// one is there.
fn restored_projects(list: &[Value], more: &[String]) -> Vec<String> {
    let mut projects: Vec<String> = more.to_vec();
    for row in list {
        for field in ["bot", "by"] {
            if let Some(project) = row[field].as_str().and_then(crate::project::lead_project) {
                projects.push(project.to_owned());
            }
        }
    }
    projects.sort();
    projects.dedup();
    projects
}

/// The project `bot` is in: the longest of `projects` its name starts
/// with, so `shop.web.fix` is `shop.web`'s when both are projects.
fn owner<'a>(bot: &str, projects: &'a [String]) -> Option<&'a str> {
    (projects.iter())
        .filter(|project| bot.starts_with(&format!("{project}.")))
        .max_by_key(|project| project.len())
        .map(String::as_str)
}

/// How the note a restore leaves a lead starts.
pub const RESTORED: &str = "Sonny restored this home from its backup: ";

/// What sent that note, for the daemon's record of the turn.
pub const RESTORE_ORIGIN: &str = "sonny.restore";

/// The triggers a restore brought that were `project`'s, for its lead to
/// set up again, as a step an upgrade asks of it: which the person asked
/// for is the lead's to judge, from what they say and its memory. A lead's
/// own look (`LEAD.next`) is left out, since each lead sets its own.
pub struct Restored {
    home: PathBuf,
    project: String,
    /// Each note and the request id that makes it one turn, however often
    /// it is sent.
    notes: Vec<(String, String)>,
}

/// How much of a restored list one note carries: the daemon takes a
/// message of at most 1 MiB, and a definition is at most 128 KiB.
const RESTORED_PART: usize = 128 * 1024;

/// What the first lead of `project` opened since a restore is to set up
/// again; none once one was told, or when none of them were its.
pub fn restored(project: &str) -> Option<Restored> {
    restored_in(Path::new(&std::env::var_os("HOME")?), project)
}

pub(crate) fn restored_in(home: &Path, project: &str) -> Option<Restored> {
    let told = crate::upgrade::lines(&restored_told(home));
    if told.iter().any(|line| line == project) {
        return None;
    }
    let list = restored_rows(home);
    let projects = restored_projects(&list, &[told, vec![project.to_owned()]].concat());
    let theirs: Vec<String> = (list.iter())
        .filter(|row| {
            let (name, bot) = (
                row["name"].as_str(),
                row["bot"].as_str().unwrap_or_default(),
            );
            owner(bot, &projects) == Some(project)
                && !(crate::project::is_lead(bot) && name == Some(&format!("{bot}.next")))
        })
        .map(Value::to_string)
        .collect();
    if theirs.is_empty() {
        return None;
    }
    // In parts the daemon takes, each a turn of its own.
    let mut parts: Vec<Vec<String>> = vec![];
    let mut size = 0;
    for row in theirs {
        if parts.is_empty() || size + row.len() > RESTORED_PART {
            parts.push(vec![]);
            size = 0;
        }
        size += row.len() + 1;
        parts.last_mut().expect("a part").push(row);
    }
    let count = parts.len();
    let notes = (parts.iter().enumerate())
        .map(|(at, rows)| {
            let part = match count {
                1 => String::new(),
                _ => format!(" (part {} of {count})", at + 1),
            };
            let note = format!(
                "{RESTORED}its automations did not come back, since each was tied to an agent in \
                 the old machine's store, which a backup leaves out. These were this folder's, \
                 as the backup kept them, one a line{part}:\n{}\nSet up again with the automations \
                 tool the ones the person asked for that still have work to do, for the agents \
                 that do that work here now. Leave out what has run its course, such as a \
                 one-off whose time passed, and what an agent set only for its own work. Tell \
                 the person in a line what you set up and what you left out.",
                rows.join("\n")
            );
            let key = format!(
                "sonny-restore-{}",
                crate::project::fingerprint(&format!("{project}\n{note}"))
            );
            (note, key)
        })
        .collect();
    Some(Restored {
        home: home.to_owned(),
        project: project.to_owned(),
        notes,
    })
}

impl Restored {
    /// Each note, with the request id that makes the same note sent twice
    /// one turn.
    pub fn notes(&self) -> &[(String, String)] {
        &self.notes
    }

    #[cfg(test)]
    pub fn note(&self) -> String {
        let notes: Vec<&str> = self.notes.iter().map(|(note, _)| note.as_str()).collect();
        notes.join("\n")
    }

    /// Its lead was told: no other lead of the project is.
    pub fn told(&self) {
        crate::upgrade::add(
            &restored_told(&self.home),
            std::slice::from_ref(&self.project),
        );
    }
}

/// A trigger as the sky shows it: the agent it messages, how it was
/// asked for, and, when a clock sets it, its next two times (Unix
/// seconds), so how near the next is can be told against the wait.
#[derive(Debug, Clone, PartialEq)]
pub struct Upcoming {
    pub name: String,
    pub generation: String,
    pub bot: String,
    pub when: String,
    pub next: Option<i64>,
    pub then: Option<i64>,
}

/// The triggers of the daemon serving `store_id`, as of `now`: one that
/// watches a file or a repository has no next time, nor a one-off whose
/// time has gone.
pub fn upcoming(places: &Places, store_id: &str, now: i64) -> Vec<Upcoming> {
    let mut found: Vec<Upcoming> = triggers(places)
        .into_iter()
        .filter(|(t, _)| t.store_id == store_id)
        .map(|(t, _)| {
            let (next, then) = match t.at {
                Some(at) => ((at > now).then_some(at), None),
                None => {
                    let entries = when_again(&t).entries;
                    let from = t.not_before.map_or(now, |first| now.max(first - 1));
                    let next = crate::scheduler::next_after(&entries, from);
                    (
                        next,
                        next.and_then(|next| crate::scheduler::next_after(&entries, next)),
                    )
                }
            };
            Upcoming {
                bot: t.bot,
                name: t.name,
                generation: t.generation,
                when: t.when,
                next,
                then,
            }
        })
        .collect();
    found.sort_by(|a, b| {
        (a.next.is_none(), a.next, &a.name).cmp(&(b.next.is_none(), b.next, &b.name))
    });
    found
}

/// Every trigger there now that was made on the daemon whose store is
/// `store_id`, in name order: its row, as `list` shows it, and the agents
/// it is for: the one it messages and the one that added it.
pub fn on_store(places: &Places, store_id: &str) -> Vec<(Value, Vec<String>)> {
    on_store_until(places, store_id).0
}

/// [`on_store`], and the first time, in seconds, at which what it says
/// changes with time alone: a one-off's row that turns missed then.
pub fn on_store_until(places: &Places, store_id: &str) -> (Vec<(Value, Vec<String>)>, Option<i64>) {
    let now = now();
    let mut until: Option<i64> = None;
    let mut live = std::collections::HashSet::new();
    let mut found: Vec<(Value, Vec<String>)> = triggers(places)
        .into_iter()
        .filter(|(t, _)| t.store_id == store_id)
        .map(|(t, job)| {
            live.insert(t.name.clone());
            let mut row = t.json(&state(places, &t));
            t.say_gate_cannot_run(&job, &mut row);
            match t.at.map(|at| at + SLACK) {
                Some(missed) if now > missed => row["missed"] = json!(true),
                Some(missed) => until = Some(until.map_or(missed + 1, |u| u.min(missed + 1))),
                None => {}
            }
            // Whose it is: the agent it messages and the one that added it,
            // as an ended one's row says too.
            let bots = std::iter::once(t.bot.clone())
                .chain(t.by.as_ref().map(|(by, _)| by.clone()))
                .collect();
            (row, bots)
        })
        .collect();
    // One that ended keeps its row when it has something to say, as a
    // one-shot that did not deliver or one stopped by an error.
    for entry in std::fs::read_dir(&places.state)
        .into_iter()
        .flatten()
        .flatten()
    {
        let file = entry.file_name();
        let Some(name) = file.to_str().and_then(|f| f.strip_suffix(".json")) else {
            continue;
        };
        if valid_name(name).is_err() || live.contains(name) || places.job(name).exists() {
            continue;
        }
        let Some(mut row) = read_json(&places.last(name))
            .filter(|row| row["name"] == name && row["store_id"] == store_id)
        else {
            continue;
        };
        row["ended"] = json!(true);
        let bots: Vec<String> = ["bot", "by"]
            .iter()
            .filter_map(|key| row[*key].as_str().map(str::to_owned))
            .collect();
        found.push((row, bots));
    }
    found.sort_by(|a, b| a.0["name"].as_str().cmp(&b.0["name"].as_str()));
    (found, until)
}

/// One trigger's row, as `list` shows it; none when no trigger of that
/// name is there, or one that ended has been removed.
pub fn one(places: &Places, name: &str) -> Option<Value> {
    (valid_name(name).is_ok() && (places.job(name).exists() || places.last(name).exists()))
        .then(|| row(places, name))
}

fn row(places: &Places, name: &str) -> Value {
    let path = places.job(name);
    if !path.exists() {
        let mut row = read_json(&places.last(name))
            .filter(|r| r["name"] == name)
            .unwrap_or_else(|| json!({"name": name, "problem": "unreadable: result"}));
        row["ended"] = json!(true);
        return row;
    }
    match read_trigger(&path) {
        Ok((t, job)) => {
            let mut row = live_row(&t, &state(places, &t));
            t.say_gate_cannot_run(&job, &mut row);
            row
        }
        Err(problem) => json!({"name": name, "ended": false, "problem": problem}),
    }
}

/// The row of `t`, under way, with what its fires left in `state`.
fn live_row(t: &Trigger, state: &Value) -> Value {
    let mut row = t.json(state);
    row["ended"] = json!(false);
    if t.at.is_some_and(|at| now() > at + SLACK) {
        row["missed"] = json!(true);
    }
    row
}

/// Write a file whole beside its place, then rename it there.
fn replace(path: &Path, text: &str) -> Result<(), String> {
    replace_mode(path, text.as_bytes(), 0o644)
}

pub(crate) use agent_client::files::replace_mode;

/// A name is part of a launchd label and a file name.
pub(crate) fn valid_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
    ok.then_some(())
        .ok_or_else(|| format!("invalid_name: {name}: letters, digits, '.', '-' and '_'"))
}

/// Write the trigger's definition and ring the scheduler. A trigger of that
/// name already there is left as it is: the same one is returned, to say
/// so, and another is `automation_exists`, naming the first field that differs.
#[cfg(test)]
fn install(
    places: &Places,
    app: &Path,
    trigger: &Trigger,
    when: &When,
    environment: &[(&str, String)],
    replace: bool,
    ring: Ring,
) -> Result<Option<Trigger>, String> {
    install_as(places, app, trigger, when, environment, replace, ring, None)
}

/// [`install`], replacing only the definition `reviewed` is of.
#[allow(clippy::too_many_arguments)]
fn install_as(
    places: &Places,
    app: &Path,
    trigger: &Trigger,
    when: &When,
    environment: &[(&str, String)],
    replace: bool,
    ring: Ring,
    reviewed: Option<&Reviewed>,
) -> Result<Option<Trigger>, String> {
    valid_name(&trigger.name)?;
    let _lock = Lock::take(places)?;
    as_reviewed(places, &trigger.name, reviewed)?;
    // macOS folders ignore case: `Build` would overwrite `build`'s files,
    // its definition or an ended one's last result.
    let taken = |dir: &Path, file: &str| {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .find(|f| f != file && f.eq_ignore_ascii_case(file))
            .map(|f| f[..f.len() - ".json".len()].to_owned())
    };
    let file = format!("{}.json", trigger.name);
    if let Some(other) = taken(&places.jobs, &file).or_else(|| taken(&places.state, &file)) {
        return Err(format!(
            "name_taken: {}: automation {other} differs only in case; pass --name",
            trigger.name
        ));
    }
    let path = places.job(&trigger.name);
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let (there, there_app) = read_job(&text).ok_or_else(|| {
                format!(
                    "automation_exists: definition: {} is there but cannot be read; remove it first",
                    trigger.name
                )
            })?;
            return match there.differs(trigger) {
                None => {
                    // The same definition can watch another path: a
                    // repository made again at its path has another git
                    // folder. The scheduler is made to watch the one it is
                    // now, and to run it with the environment it is added
                    // with now. Its calendar stays as it is: an `--every`
                    // added again counts from another minute.
                    if watched(&text) != when.watch || !runs_with(&text, environment) {
                        let entries = Job::read(&text).map(|job| job.calendar);
                        let when = When {
                            text: when.text.clone(),
                            entries: entries.unwrap_or_else(|| when.entries.clone()),
                            not_before: when.not_before,
                            at: when.at,
                            watch: when.watch.clone(),
                        };
                        let want = definition(&there_app, &there, &when, environment);
                        swap(&path, Some(&text), &want, ring)?;
                    }
                    Ok(Some(there))
                }
                Some(_) if replace => {
                    // Another definition under the name: what its fires
                    // did stays on its row, and its counts of ticks and
                    // sends start again.
                    let durable = state(places, &there);
                    let mut kept = Kept {
                        sent: 0,
                        ticks: 0,
                        ..Kept::of(&durable)
                    };
                    if there.commit != trigger.commit {
                        kept.seen = Seen::default();
                    }
                    queues(&places.asks(&trigger.name))?;
                    let want = definition(app, trigger, when, environment);
                    swap(&path, Some(&text), &want, ring)?;
                    // Without what it keeps the new one would start over:
                    // the old one goes back in.
                    if let Err(error) = write_row(places, trigger, &durable["last"], &kept) {
                        let _ = swap(&path, Some(&want), &text, ring);
                        return Err(error);
                    }
                    Ok(None)
                }
                Some(field) => Err(format!(
                    "automation_exists: {field}: {} is an automation with another {field}; pass --replace, remove it first, or pass another --name",
                    trigger.name
                )),
            };
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{}: {e}", path.display())),
    }
    queues(&places.asks(&trigger.name))?;
    std::fs::create_dir_all(&places.jobs).map_err(|e| format!("{}: {e}", places.jobs.display()))?;
    swap(
        &path,
        None,
        &definition(app, trigger, when, environment),
        ring,
    )?;
    Ok(None)
}

/// Put `text` in the definition at `path` in place of `old` and ring the
/// scheduler: when it cannot run here, the old definition is written back,
/// or the new one goes.
fn swap(path: &Path, old: Option<&str>, text: &str, ring: Ring) -> Result<(), String> {
    // Check the serialized bytes once, before touching the job or its files.
    if text.len() as u64 > MAX_RECORD {
        return Err(format!(
            "invalid_automation: its definition exceeds {MAX_RECORD} bytes; narrow --cron or shorten the message"
        ));
    }
    replace(path, text)?;
    if let Err(error) = ring() {
        match old {
            Some(old) => {
                let _ = replace(path, old);
            }
            None => {
                let _ = forget(path);
            }
        }
        return Err(error);
    }
    Ok(())
}

/// Held while a trigger's files change, so `add`, `remove`, a fire ending its
/// trigger and Sonny's refresh never interleave. The lock goes with the
/// process.
struct Lock {
    _held: std::fs::File,
}

impl Lock {
    fn take(places: &Places) -> Result<Self, String> {
        Self::flock(places, libc::LOCK_EX)
    }

    /// The lock now, or an error when another holds it, for work that can
    /// wait for a later turn rather than hold up who asked.
    fn try_take(places: &Places) -> Result<Self, String> {
        Self::flock(places, libc::LOCK_EX | libc::LOCK_NB)
    }

    fn flock(places: &Places, how: libc::c_int) -> Result<Self, String> {
        std::fs::create_dir_all(&places.state)
            .map_err(|e| format!("{}: {e}", places.state.display()))?;
        let path = places.state.join(".lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        use std::os::fd::AsRawFd;
        // SAFETY: flock on a descriptor this struct owns.
        if unsafe { libc::flock(file.as_raw_fd(), how) } != 0 {
            return Err(format!(
                "{}: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        Ok(Self { _held: file })
    }
}

/// Delete a file for good: gone from its folder once that folder is synced.
/// One already gone is fine.
fn forget(path: &Path) -> Result<(), String> {
    let gone = match std::fs::remove_file(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        gone => gone,
    };
    gone.and_then(|()| match path.parent() {
        Some(dir) => std::fs::File::open(dir).and_then(|d| d.sync_all()),
        None => Ok(()),
    })
    .map_err(|e| format!("{}: {e}", path.display()))
}

/// Remove a trigger, whatever is left of it: its definition, its last
/// result and its queue.
pub fn remove(places: &Places, name: &str) -> Result<(), String> {
    remove_as(places, name, None)
}

/// [`remove`], of the definition `reviewed` is of.
fn remove_as(places: &Places, name: &str, reviewed: Option<&Reviewed>) -> Result<(), String> {
    valid_name(name)?;
    let _lock = Lock::take(places)?;
    as_reviewed(places, name, reviewed)?;
    match retire(places, name, false)? {
        true => Ok(()),
        false => Err(format!("automation_not_found: {name}")),
    }
}

/// `fire NAME`: an ask, which the scheduler runs the trigger's fire for.
/// While a fire of it runs it starts no other; it runs it again once that
/// one is done, for the ask it left. The ask's name, which what comes of
/// it carries.
pub fn fire_now(places: &Places, name: &str, ring: Ring) -> Result<String, String> {
    fire_as(places, name, ring, None)
}

/// [`fire_now`], of the definition `reviewed` is of.
fn fire_as(
    places: &Places,
    name: &str,
    ring: Ring,
    reviewed: Option<&Reviewed>,
) -> Result<String, String> {
    valid_name(name)?;
    let (file, listening) = {
        let _lock = Lock::take(places)?;
        as_reviewed(places, name, reviewed)?;
        if !stored(&places.job(name)) {
            return Err(format!("automation_not_found: {name}"));
        }
        ask(places, name, Ask::Fire)?
    };
    // Only start a missing scheduler. A second, general ring would
    // have a running one read every definition and queue again.
    if !listening {
        ring()?;
    }
    Ok(file)
}

/// How long `run` waits for launchd's run of the automation `name` to say
/// what came of it: its gate's whole time, and then some for the send.
fn run_wait(places: &Places, name: &str) -> Duration {
    let limit =
        read_trigger(&places.job(name)).map_or(GATE_TIMEOUT, |(trigger, _)| trigger.gate_limit());
    limit.saturating_add(SEND_WAIT)
}

/// What came of the fire for ask `file`, once launchd's run of the job says
/// within `wait`: the turn it sent and its handle, or why none went. Still
/// `pending` past that, which a busy Mac or a slow `--if` can be.
fn fired(places: &Places, name: &str, file: &str, wait: Duration) -> Value {
    let until = std::time::Instant::now() + wait;
    let came = |outcome: &Value| {
        let mut came = json!({"name": name, "ran": true});
        for key in ["outcome", "turn", "handle", "detail"] {
            if !outcome[key].is_null() {
                came[key] = outcome[key].clone();
            }
        }
        came
    };
    let receipt = places.receipt(name, file);
    let came = loop {
        let row = one(places, name).unwrap_or(Value::Null);
        if row["last"]["ask"] == file {
            break came(&row["last"]);
        }
        if row["checked"]["ask"] == file && row["checked"]["gate"] == "no" {
            break came(&json!({"outcome": "declined", "detail": row["checked"]["detail"]}));
        }
        // What came of it, also after it ended the trigger, row and all,
        // or once another fire's result is the row's.
        let received = std::fs::read(&receipt)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        if let Some(received) = received.filter(|r| r["outcome"].is_string()) {
            break came(&received);
        }
        if std::time::Instant::now() > until {
            break json!({"name": name, "ran": true, "pending": true});
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let _ = std::fs::remove_file(&receipt);
    came
}

/// What an ask asks of the fire launchd runs for it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Ask {
    /// Send, whatever the time or path says (`fire NAME`).
    Fire,
    /// Look as launchd would, and send only what is news: `add` asks so for
    /// a commit made while launchd began to watch, which woke nothing.
    Wake,
}

impl Ask {
    /// How its file's name starts.
    fn prefix(self) -> &'static str {
        match self {
            Ask::Fire => "",
            Ask::Wake => "wake.",
        }
    }
    /// Whether it asks for a message whatever the time or path says.
    fn sends(self) -> bool {
        matches!(self, Ask::Fire)
    }
    fn of(file: &str) -> Self {
        match file.starts_with(Ask::Wake.prefix()) {
            true => Ask::Wake,
            false => Ask::Fire,
        }
    }
}

/// Ask once more for a fire of `name` that Sonny's move ended while it
/// waited out a pause, before it sent: it goes from the new home, waiting
/// there as it did. None when an ask it took is still there, which runs
/// again on its own, or the trigger is gone.
pub(crate) fn ask_after_move(places: &Places, name: &str) -> Result<(), String> {
    valid_name(name)?;
    let _lock = Lock::take(places)?;
    let queued = [places.asks(name), places.taking(name)]
        .iter()
        .any(|dir| std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_some()));
    if queued || !stored(&places.job(name)) {
        return Ok(());
    }
    ask(places, name, Ask::Fire).map(drop)
}

/// How the name of an ask for a fire run again starts, before its own
/// ([`again`]): the ask is the same one, its name without it.
const AGAIN: &str = "again.";

/// Ask for a fire: a file in the trigger's queue, written whole beside it
/// first, so launchd never starts the job for half of one. Called under the
/// lock, with the plist there. Its file name and whether a scheduler listened.
fn ask(places: &Places, name: &str, kind: Ask) -> Result<(String, bool), String> {
    ask_as(places, name, kind.prefix(), "")
}

/// [`ask`], its file's name starting with `prefix`, holding `body`.
fn ask_as(places: &Places, name: &str, prefix: &str, body: &str) -> Result<(String, bool), String> {
    static ASKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let file = format!(
        "{}{}.{}.{}",
        prefix,
        now(),
        std::process::id(),
        ASKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let asks = places.asks(name);
    std::fs::create_dir_all(&asks).map_err(|e| format!("{}: {e}", asks.display()))?;
    let beside = places.state.join(format!(".ask.{name}.{file}"));
    replace(&beside, body)?;
    std::fs::rename(&beside, asks.join(&file))
        .and_then(|()| std::fs::File::open(&asks)?.sync_all())
        .map_err(|e| {
            let _ = std::fs::remove_file(&beside);
            format!("{}: {e}", asks.display())
        })?;
    Ok((file, poke_ask(places, name)))
}

/// An ask a fire took: out of the queue launchd watches, in the trigger's
/// `NAME.taking` folder until the fire is done with it.
#[derive(Debug)]
struct Asked {
    kind: Ask,
    path: PathBuf,
    receipt: PathBuf,
    /// Its fire is the one run again ([`again`]).
    again: bool,
}

impl Asked {
    /// The ask in `path`, of trigger `name`.
    fn at(places: &Places, name: &str, path: PathBuf) -> Self {
        let file = path.file_name().map(|f| f.to_string_lossy().into_owned());
        let file = file.unwrap_or_default();
        let own = file.strip_prefix(AGAIN);
        let file = own.unwrap_or(&file);
        Self {
            kind: Ask::of(file),
            receipt: places.receipt(name, file),
            again: own.is_some(),
            path,
        }
    }
    /// Its file's name, which no other ask has, run again or not.
    fn name(&self) -> String {
        let file = self.path.file_name().map(|f| f.to_string_lossy());
        let file = file.unwrap_or_default();
        file.strip_prefix(AGAIN).unwrap_or(&file).to_owned()
    }
}

/// The ask this fire is for: one a fire took and was cut short before it
/// was done with, else the oldest in the queue, moved out of it. Each ask is
/// one fire, and launchd runs the job again while any is left. One that
/// cannot be moved out would have launchd run the job for ever: an error,
/// which stops the trigger.
fn take_ask(places: &Places, trigger: &Trigger) -> Result<Option<Asked>, String> {
    let name = &trigger.name;
    // A queue that cannot be read is not an empty one: launchd would run
    // the job for it again and again.
    let oldest = |dir: &Path| -> Result<Option<(String, PathBuf)>, String> {
        let entries = match std::fs::read_dir(dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            entries => entries,
        };
        let stuck = |e: std::io::Error| format!("asks_stuck: {}: {e}", dir.display());
        let mut oldest: Option<(String, PathBuf)> = None;
        for entry in entries.map_err(stuck)? {
            let entry = entry.map_err(stuck)?;
            let found = (
                entry.file_name().to_string_lossy().into_owned(),
                entry.path(),
            );
            if oldest.as_ref().is_none_or(|first| found < *first) {
                oldest = Some(found);
            }
        }
        Ok(oldest)
    };
    let taking = places.taking(name);
    if let Some((_, path)) = oldest(&taking)? {
        return Ok(Some(Asked::at(places, name, path)));
    }
    let asks = places.asks(name);
    if let Some((file, path)) = oldest(&asks)? {
        let to = taking.join(&file);
        moved_ask(&path, &to)?;
        return Ok(Some(Asked::at(places, name, to)));
    }
    Ok(None)
}

/// An ask moved from `from` to `to`, between a trigger's queue and the one
/// a fire takes, both folders kept as they now are.
fn moved_ask(from: &Path, to: &Path) -> Result<(), String> {
    let dirs = [from, to].map(|path| path.parent().unwrap_or(Path::new("/")));
    std::fs::create_dir_all(dirs[1])
        .and_then(|()| std::fs::rename(from, to))
        .and_then(|()| {
            dirs.iter()
                .try_for_each(|dir| std::fs::File::open(dir)?.sync_all())
        })
        .map_err(|e| format!("asks_stuck: {}: {e}", from.display()))
}

/// The fire is done with its ask. One that cannot go would have launchd
/// run the job for it for ever; one already gone went with the trigger this
/// fire ended (systemd lets the fire finish).
fn done_with(asked: &Asked) -> Result<(), String> {
    match std::fs::symlink_metadata(&asked.path) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&asked.path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => std::fs::remove_file(&asked.path),
    }
    .map_err(|e| format!("asks_stuck: {}: {e}", asked.path.display()))
}

/// What a fire leaves for the next: the times its schedule came, messages
/// sent, and the commit it saw.
#[derive(Debug, Default, Clone, PartialEq)]
struct Kept {
    /// The times its schedule came, which `--runs` counts.
    ticks: u64,
    sent: u64,
    seen: Seen,
    /// What its `--if` said last, also when it said no and nothing went.
    checked: Value,
}

impl Kept {
    fn of(state: &Value) -> Self {
        Self {
            ticks: state["ticks"].as_u64().unwrap_or(0),
            sent: state["sent"].as_u64().unwrap_or(0),
            seen: Seen {
                head: state["head"].as_str().map(str::to_owned),
                at: state["seen_at"].as_i64(),
            },
            checked: state["checked"].clone(),
        }
    }

    /// Whether its schedule came as often as `runs` says it may.
    fn ran_out(&self, trigger: &Trigger) -> bool {
        trigger.runs.is_some_and(|runs| self.ticks >= runs)
    }
}

/// What a fire did goes on disk, and a trigger that is over ends: both
/// under the lock, and only while the definition is still this trigger's.
/// One replaced or removed while its message went out is left as it now
/// is; what is left of one whose definition went is removed. Whether that
/// is all done: false when what it did is not on disk, or the trigger it
/// ends is still there.
fn settle(places: &Places, trigger: &Trigger, outcome: &Value, kept: &Kept) -> bool {
    let log = |error: String| {
        eprintln!("{}", error_json(&error));
        false
    };
    received(places, trigger, outcome);
    let _lock = match Lock::take(places) {
        Ok(lock) => lock,
        Err(error) => return log(error),
    };
    let path = places.job(&trigger.name);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return retire(places, &trigger.name, true).map_or_else(log, |_| true);
        }
        Err(e) => return log(format!("{}: {e}", path.display())),
    };
    if read_job(&text).is_none_or(|(now, _)| now != *trigger) {
        return true;
    }
    let sent = outcome["outcome"] == "sent";
    let kept = Kept {
        sent: kept.sent + u64::from(sent),
        ..kept.clone()
    };
    let recorded = record_last(places, trigger, outcome, &kept);
    if let Err(error) = &recorded {
        log(error.clone());
    }
    let over = trigger.at.is_some()
        || outcome["outcome"] == "gone"
        || outcome["outcome"] == "ended"
        || kept.ran_out(trigger);
    // One that did not deliver ends only once why is on disk; else its
    // definition stays, listed. Its row stays whatever came of it: one that sent keeps
    // it until its turn is known to have ended well (`forget_done`), so a
    // turn that fails after the send still shows. A one-off its `--if`
    // said no to, or a last tick it said no to, has nothing to say, as an
    // ask's deadline once the ask was answered: it leaves nothing.
    if over && (sent || recorded.is_ok()) {
        let keep = !said_no(
            &json!({"once": trigger.at.is_some() || kept.ran_out(trigger),
            "last": outcome}),
        );
        return retire(places, &trigger.name, keep).map_or_else(log, |_| true);
    }
    recorded.is_ok()
}

/// What came of a `fire NAME`'s ask, in its receipt for that `fire`: the
/// trigger's row says only its latest, which another fire can write first.
fn received(places: &Places, trigger: &Trigger, outcome: &Value) {
    if let Some(file) = outcome["ask"].as_str().filter(|f| Ask::of(f) == Ask::Fire) {
        let _ = std::fs::write(places.receipt(&trigger.name, file), outcome.to_string());
    }
}

/// The one way a trigger goes, by `remove` or by its own end, under the lock:
/// its definition first, so the scheduler starts no fire of it, then its
/// queue and, unless `keep`, its last result, so an end nobody asked for
/// still shows, and why. A fire of it that runs as it goes runs to its
/// end. Whether any of it was there. A folder that ignores case finds
/// `build`'s files for `Build`: only the name as stored is that trigger.
fn retire(places: &Places, name: &str, keep: bool) -> Result<bool, String> {
    let [job, last, asks, taking] = its_files(places, name);
    let mut here = false;
    for (path, go) in [(&job, true), (&last, !keep), (&asks, true), (&taking, true)] {
        if !(go && stored(path)) {
            continue;
        }
        here = true;
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path)
                .map_err(|e| format!("{}: {e}", path.display()))
                .and_then(|()| synced(path)),
            _ => forget(path),
        }?;
    }
    if here {
        // A fire of it still running keeps its lock on the file it opened.
        let _ = std::fs::remove_file(places.running(name));
        poke(places);
    }
    Ok(here)
}

/// What a trigger has on disk: its plist, last result, asks and the one
/// being taken.
fn its_files(places: &Places, name: &str) -> [PathBuf; 4] {
    [
        places.job(name),
        places.last(name),
        places.asks(name),
        places.taking(name),
    ]
}

/// Whether a file is there by this name as stored: a folder that ignores
/// case finds `build`'s for `Build`.
fn stored(file: &Path) -> bool {
    let want = file.file_name();
    file.parent()
        .and_then(|dir| std::fs::read_dir(dir).ok())
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| Some(e.file_name().as_os_str()) == want)
}

/// The scheduler's own files in the triggers' folder, which [`finish`]
/// leaves: its doorbell, and the folder of its locks and what it keeps
/// across its restarts, where its writes are.
pub(crate) const SCHEDULER_FILES: [&str; 2] = [".ring", ".scheduler"];

/// At Sonny's start, under the lock, finish what was cut short: a write
/// that died before its rename, whose temporary nothing else would remove,
/// and what an end left set aside before triggers moved to Sonny's
/// scheduler. Every write here is under the lock, so no other is under way.
pub fn finish(places: &Places) {
    let Ok(_lock) = Lock::take(places) else {
        return;
    };
    for dir in [&places.state, &places.jobs] {
        let dots = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| {
                let file = e.file_name();
                let file = file.to_string_lossy();
                file.starts_with('.') && file != ".lock" && !SCHEDULER_FILES.contains(&&*file)
            });
        for entry in dots {
            let path = entry.path();
            let gone = match entry.file_type() {
                Ok(kind) if kind.is_dir() => {
                    std::fs::remove_dir_all(&path).map_err(|e| format!("{}: {e}", path.display()))
                }
                _ => forget(&path),
            };
            if let Err(error) = gone {
                eprintln!("{}", error_json(&error));
            }
        }
    }
}

/// Sync the folder a file was renamed in.
fn synced(path: &Path) -> Result<(), String> {
    match path.parent() {
        Some(dir) => std::fs::File::open(dir).and_then(|d| d.sync_all()),
        None => Ok(()),
    }
    .map_err(|e| format!("{}: {e}", path.display()))
}

/// The app moves when it is updated, so it writes its path into every
/// trigger again when it starts from somewhere else, and Agent's
/// ([`AGENT_BIN`]) when it is another. One that fails keeps the old paths,
/// so the next start tries it again. Agent not found here leaves each
/// definition's as it is.
pub fn refresh(places: &Places, app: &Path) {
    refresh_with(places, app, agent_path().as_deref());
}

fn refresh_with(places: &Places, app: &Path, agent: Option<&str>) {
    rewrite(places, |_, text| refreshed(text, app, agent));
}

/// A definition that runs this Sonny (`app`) and finds Agent at `agent`;
/// none when it does already, or is not a definition.
pub(crate) fn refreshed(text: &str, app: &Path, agent: Option<&str>) -> Option<String> {
    let was = PathBuf::from(program(text)?.into_iter().next()?);
    let moved = (was != app).then(|| with_app(text, &was, app));
    let text = moved.as_deref().unwrap_or(text);
    agent.and_then(|agent| with_agent(text, agent)).or(moved)
}

/// The definition with its fires finding Agent at `agent`; none when it
/// does already, or is not a definition.
fn with_agent(text: &str, agent: &str) -> Option<String> {
    let mut value: Value = serde_json::from_str(text).ok()?;
    if value["environment"][AGENT_BIN] == agent {
        return None;
    }
    if value["environment"].is_null() {
        value["environment"] = json!({});
    }
    value["environment"]
        .as_object_mut()?
        .insert(AGENT_BIN.into(), json!(agent));
    Some(value.to_string() + "\n")
}

/// A trigger made before triggers named their store by its lineage names
/// it by its file's identity, which a replaced file does not keep: each
/// that names `identity`, the daemon's now, names `lineage` from here on.
pub fn restamp(places: &Places, identity: &str, lineage: &str) {
    rewrite(places, |trigger, text| {
        (trigger.store_id == identity).then_some(())?;
        with_program(text, |program| {
            if let Some(at) = program.iter().position(|arg| arg == "--store-id")
                && program.get(at + 1).and_then(Value::as_str) == Some(identity)
            {
                program[at + 1] = json!(lineage);
            }
        })
        .filter(|stamped| stamped != text)
    });
}

/// Each definition `change` says another text for, written in its place,
/// one at a time under the lock, read again under it, as a `remove`, `add` or
/// fire may have come first.
fn rewrite(places: &Places, change: impl Fn(&Trigger, &str) -> Option<String>) {
    let mut changed = false;
    for (name, _) in read_all(places).filter(|(_, r)| r.is_ok()) {
        let Ok(_lock) = Lock::take(places) else {
            break;
        };
        let path = places.job(&name);
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Some(want) = read_job(&text).and_then(|(trigger, _)| change(&trigger, &text)) else {
            continue;
        };
        match replace(&path, &want) {
            Ok(()) => changed = true,
            Err(error) => eprintln!("{}", error_json(&error)),
        }
    }
    if changed {
        poke(places);
    }
}

/// Once Sonny knows its daemon: [`restamp`] the triggers made on its store.
pub fn restamp_at_start(identity: Option<&str>, lineage: Option<&str>) {
    let (Ok(places), Some(identity), Some(lineage)) = (Places::home(), identity, lineage) else {
        return;
    };
    let (identity, lineage) = (identity.to_owned(), lineage.to_owned());
    std::thread::spawn(move || restamp(&places, &identity, &lineage));
}

/// Upgrade migration (after 0.10.9): an automation that started an agent
/// of its own (`--start`) messages the agent it started, and the flags
/// automations no longer take go from every definition.
pub const START_GONE: &str = "start-gone";

/// [`START_GONE`] in the HOME `home`, once.
pub fn start_gone(home: &Path) {
    let places = Places::under(home);
    let record = agent_client::config::home_in(home).join("migrated");
    crate::upgrade::once(&record, START_GONE, || to_agents(&places));
}

/// Each definition written with a flag automations no longer take, written
/// again without it, under the same name and generation, so what its fires
/// kept stays its own. One that started an agent (`--start`) messages the
/// agent it last messaged, by id: the one it started, or with `--fresh`
/// its latest run's. Its model, effort, speed and `--fresh` go with it,
/// and so do `--live` and the token cap (`--turn-budget-tokens`,
/// `--budget-counts`) from any. One whose agent never started has none to
/// message, and stays as it is, its row naming `--start`. What it writes
/// is a definition every earlier Sonny reads too. Sonny's own nightly
/// cleanup is the cleanup's to move ([`crate::cleanup`]). Whether every
/// one it could write was written.
fn to_agents(places: &Places) -> bool {
    let names: Vec<String> = read_all(places)
        .filter(|(_, read)| read.is_err())
        .map(|(name, _)| name)
        .collect();
    let mut done = true;
    let mut changed = false;
    for name in names {
        let Ok(_lock) = Lock::take(places) else {
            return false;
        };
        let path = places.job(&name);
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Some(program) = program(&text).filter(|p| parse_program(p).is_err()) else {
            continue;
        };
        if name == agent_client::memory::AGENT
            && program
                .iter()
                .any(|arg| arg == agent_client::memory::CLEANUP_ASK)
        {
            continue;
        }
        let state = read_json(&places.last(&name)).unwrap_or(Value::Null);
        let Some(want) = without_gone_flags(&program, &state)
            .filter(|want| parse_program(want).is_ok())
            .and_then(|want| with_program(&text, |p| *p = want.iter().map(|a| json!(a)).collect()))
        else {
            continue;
        };
        match replace(&path, &want) {
            Ok(()) => changed = true,
            Err(error) => {
                eprintln!("{}", error_json(&error));
                done = false;
            }
        }
    }
    if changed {
        poke(places);
    }
    done
}

/// A fire's `program` without the flags automations no longer take, its
/// `--start` the agent it started as `--bot` and `--bot-id`, as `state`,
/// its fires' file, names it; none when it is no fire's, or started no
/// agent yet.
fn without_gone_flags(program: &[String], state: &Value) -> Option<Vec<String>> {
    const GONE: [&str; 7] = [
        "--model",
        "--effort",
        "--speed",
        "--fresh",
        "--live",
        "--turn-budget-tokens",
        "--budget-counts",
    ];
    let (app, rest) = program.split_first()?;
    let args = rest.strip_prefix(&[FIRE_FLAG.to_owned()])?;
    let end = args.iter().position(|arg| arg == "--")?;
    let (flags, message) = args.split_at(end);
    if flags.len() % 2 == 1 {
        return None;
    }
    let generation = flags
        .chunks(2)
        .find(|pair| pair[0] == "--generation")
        .map(|pair| &pair[1]);
    let kept = state.get("generation").and_then(Value::as_str) == generation.map(String::as_str);
    let fresh = flags.chunks(2).any(|pair| pair[0] == "--fresh");
    let mut out = vec![app.clone(), FIRE_FLAG.to_owned()];
    for pair in flags.chunks(2) {
        match pair[0].as_str() {
            "--start" => {
                let started = if fresh {
                    ["running", "finished", "failed"]
                        .iter()
                        .map(|key| &state["run"][key])
                        .find(|run| run["id"].is_i64())
                        .and_then(|run| {
                            Some((run["bot"].as_str()?.to_owned(), run["id"].as_i64()?))
                        })
                } else {
                    state["started_id"].as_i64().map(|id| (pair[1].clone(), id))
                };
                let (bot, id) = started.filter(|_| kept)?;
                out.extend(["--bot".into(), bot, "--bot-id".into(), id.to_string()]);
            }
            flag if GONE.contains(&flag) => {}
            _ => out.extend(pair.iter().cloned()),
        }
    }
    out.extend(message.iter().cloned());
    Some(out)
}

/// What `trigger add` was asked.
#[derive(Debug, PartialEq)]
struct Add {
    name: Option<String>,
    when: When,
    commit: Option<PathBuf>,
    bot: Option<String>,
    gate: Option<String>,
    gate_timeout: Option<u64>,
    runs: Option<u64>,
    until: Option<i64>,
    replace: bool,
    message: String,
}

fn parse_add(args: &[String], now: i64) -> Result<Add, String> {
    let bad = |what: String| format!("invalid_automation: {what}\n{USAGE}");
    let mut v = std::collections::HashMap::<String, String>::new();
    let (mut when, mut commit, mut replace) = (None, None, false);
    let mut iter = args.iter();
    let message = loop {
        let Some(flag) = iter.next() else {
            return Err(bad("a message goes after --".into()));
        };
        if flag == "--" {
            break iter.cloned().collect::<Vec<_>>().join(" ");
        }
        if flag == "--replace" {
            replace = true;
            continue;
        }
        let value = iter
            .next()
            .ok_or_else(|| bad(format!("{flag} needs a value")))?;
        let asked = match flag.as_str() {
            "--every" => every(value, now)?,
            "--in" => after(value, now)?,
            "--at" => at(value, now)?,
            "--cron" => cron(value)?,
            "--file" => file(value)?,
            "--commit" => {
                let (when, repo) = self::commit(value)?;
                commit = Some(repo);
                when
            }
            "--name" | "--agent" | "--if" | "--if-timeout" | "--runs" | "--until" => {
                if v.insert(flag.clone(), value.clone()).is_some() {
                    return Err(bad(format!("{flag} once")));
                }
                continue;
            }
            other => return Err(bad(other.to_owned())),
        };
        if when.replace(asked).is_some() {
            return Err(bad(
                "one of --every, --in, --at, --cron, --file or --commit".into(),
            ));
        }
    };
    let mut take = |flag: &str| v.remove(flag);
    let bot = take("--agent");
    // As high as its plist reads back.
    let runs = take("--runs")
        .map(|n| n.parse::<i64>().ok().filter(|n| *n > 0).map(|n| n as u64))
        .map(|n| n.ok_or_else(|| bad(format!("--runs takes a count from 1 to {}", i64::MAX))))
        .transpose()?;
    // As `--at` is written, and a time to come.
    let until = match take("--until") {
        Some(until) => {
            let at = moment(&until).map_err(|e| bad(e.replacen("invalid_at", "--until", 1)))?;
            if at <= now {
                return Err(bad(format!("--until {until} has passed")));
            }
            Some(at)
        }
        None => None,
    };
    if message.trim().is_empty() {
        return Err(bad("a message goes after --".into()));
    }
    if message.len() > MAX_MESSAGE {
        return Err(format!(
            "invalid_automation: a message is at most {MAX_MESSAGE} bytes"
        ));
    }
    // XML 1.0 has no place for other control characters.
    let control = |s: &str| {
        s.chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\t' | '\r'))
    };
    let gate = take("--if");
    // As the CLI's other spans are written, and only for an `--if`.
    let gate_timeout = match take("--if-timeout") {
        Some(_) if gate.is_none() => return Err(bad("--if-timeout goes with --if".into())),
        Some(limit) => match crate::config_file::span("--if-timeout", &limit).map_err(bad)? {
            0 => {
                return Err(bad(format!(
                    "--if-timeout is more than none, not {limit:?}"
                )));
            }
            secs if secs > i64::MAX as u64 => return Err(bad(format!("--if-timeout {limit}"))),
            secs => Some(secs),
        },
        None => None,
    };
    if control(&message) || gate.as_deref().is_some_and(control) {
        return Err("invalid_automation: the message or --if has control characters".into());
    }
    Ok(Add {
        name: take("--name"),
        when: when.unwrap_or(When {
            text: ON_DEMAND.into(),
            entries: Vec::new(),
            not_before: None,
            at: None,
            watch: None,
        }),
        commit,
        bot,
        gate,
        gate_timeout,
        runs,
        until,
        replace,
        message,
    })
}

/// What a trigger's fire, and Sonny's scheduler, start with besides the
/// system's own: the shell whose login environment starts a daemon with
/// your keys, as Sonny starts one.
pub(crate) fn environment() -> Vec<(&'static str, String)> {
    // PATH too: an `--if` command runs with the adder's, as typed there.
    let mut keys = vec!["HOME", "SHELL", "PATH"];
    // Where systemd's unit folder is, which a fire finds as `add` did.
    if Scheduler::here() == Scheduler::Systemd {
        keys.extend(["XDG_CONFIG_HOME", "XDG_DATA_HOME"]);
    }
    keys.into_iter()
        .filter_map(|key| std::env::var(key).ok().map(|v| (key, v)))
        .collect()
}

/// Where a fire finds Agent's binary, which its definition names beside
/// the Sonny it runs: the scheduler's own environment may name none (it
/// ran Sonny from a shell that set `AGENT_BIN`), or name one an upgrade
/// removed. [`refresh`] writes it again at each Sonny start.
const AGENT_BIN: &str = "AGENT_BIN";

/// The Agent this Sonny runs, by a path that outlasts upgrades: Homebrew's
/// `opt` path for one in its Cellar.
pub(crate) fn agent_path() -> Option<String> {
    let agent = crate::agent_bin()?;
    Some(
        crate::skills::opt_path(&agent)
            .to_string_lossy()
            .into_owned(),
    )
}

/// What a trigger's fire starts with besides the scheduler's own:
/// [`environment`], and where Agent's binary is ([`AGENT_BIN`]).
pub(crate) fn fire_environment() -> Vec<(&'static str, String)> {
    let mut environment = environment();
    environment.extend(agent_path().map(|agent| (AGENT_BIN, agent)));
    environment
}

pub(crate) fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())
}

/// A daemon's error as this module's: `CODE: detail`, its code kept for
/// software to branch on.
fn coded(error: agent_client::Error) -> String {
    format!("{}: {}", error.code, error.detail.unwrap_or_default())
}

/// One error shape, `{"error": CODE, "detail": ...}`, from the
/// `CODE: detail` this module's errors are; `automation_exists` also names the
/// `field` that differs.
pub(crate) fn error_json(message: &str) -> Value {
    let (code, detail) = match message.split_once(": ") {
        Some((code, detail))
            if !code.is_empty() && code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') =>
        {
            (code, detail)
        }
        _ => ("automation_failed", message),
    };
    match detail.split_once(": ") {
        Some((field, detail)) if code == "automation_exists" => {
            json!({"error": code, "field": field, "detail": detail})
        }
        _ => json!({"error": code, "detail": detail}),
    }
}

/// At Sonny's start, off its way: finish what was cut short, point every
/// trigger at this Sonny when it moved, and see that the scheduler runs
/// this Sonny when there is anything for it.
pub fn at_start() {
    std::thread::spawn(refresh_now);
}

/// [`at_start`]'s work, done here and now: `sonny upgrade` waits for it.
pub fn refresh_now() {
    let (Ok(places), Some(sonny)) = (Places::home(), crate::skills::sonny_path()) else {
        return;
    };
    finish(&places);
    refresh(&places, &sonny);
    crate::cleanup::refresh(&places, &sonny, agent_path().as_deref());
    crate::scheduler::at_start();
}

/// A trigger's calendar again, from what it carries: a one-off's time, an
/// interval counted from the minute it was made (its first time less one
/// interval), a cron expression.
fn when_again(trigger: &Trigger) -> When {
    let entries = if let Some(at) = trigger.at {
        let at = local(at);
        vec![Entry {
            month: Some(at.month),
            day: Some(at.day),
            hour: Some(at.hour),
            minute: Some(at.minute),
            weekday: None,
        }]
    } else if let Some(value) = trigger.when.strip_prefix("every ") {
        let interval = amount(value).map_or(0, |(n, unit)| {
            i64::from(n)
                * match unit {
                    'm' => 60,
                    'h' => 3600,
                    _ => 86400,
                }
        });
        let made = trigger
            .not_before
            .map_or_else(now, |first| first - interval - 1);
        every(value, made).map(|w| w.entries).unwrap_or_default()
    } else if let Some(expression) = trigger.when.strip_prefix("cron ") {
        cron(expression).map(|w| w.entries).unwrap_or_default()
    } else {
        Vec::new()
    };
    When {
        text: trigger.when.clone(),
        entries,
        not_before: trigger.not_before,
        at: trigger.at,
        watch: None,
    }
}

/// Whether HOME is gone: the trigger's job was added from a HOME deleted
/// since, such as a test's or an eval's, and has nothing left to fire into.
fn orphaned() -> bool {
    std::env::var_os("HOME").is_some_and(|home| {
        matches!(std::fs::symlink_metadata(home), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
    })
}

/// `sonny automation add|list|show|run|remove`, as `~/.sonny/automation`
/// runs it.
pub fn cli(args: &[String]) -> i32 {
    if crate::mcp::asks_help(args) {
        println!("{USAGE}");
        return 0;
    }
    let done = match Places::home().and_then(|places| match args.split_first() {
        Some((verb, rest)) if verb == "list" => match rest {
            [] => Ok(with_scheduler(list(&places, None))),
            [flag, name] if flag == "--after" => Ok(with_scheduler(list(&places, Some(name)))),
            _ => Err(format!("usage: {USAGE}")),
        },
        Some((verb, [name])) if verb == "remove" => {
            remove(&places, name).map(|()| json!({"removed": name}))
        }
        Some((verb, [name])) if verb == "show" => Ok(one(&places, name).unwrap_or(Value::Null)),
        Some((verb, [name])) if verb == "run" => fire_now(&places, name, &ring)
            .map(|file| fired(&places, name, &file, run_wait(&places, name))),
        Some((verb, rest)) if verb == "add" => add(&places, rest),
        _ => Err(format!("usage: {USAGE}")),
    }) {
        Ok(value) => {
            println!("{value}");
            return 0;
        }
        Err(error) => error,
    };
    eprintln!("{}", error_json(&done));
    1
}

/// An `automations` call: `add` one, or `remove`, `run` or `read` one by
/// name; with none, a page of the caller's own from `from`, their rows
/// whole until [`index`] makes each the line the listing shows.
pub fn tool(arguments: &Value, caller: &Caller, shell: &Shell) -> Result<Value, String> {
    let places = Places::home()?;
    let named = |key: &str| arguments[key].as_str().filter(|name| !name.is_empty());
    let reviewed = Reviewed::of(arguments);
    let reviewed = reviewed.as_ref();
    if let Some(asked) = arguments.get("add") {
        return add_as(&places, &add_args(asked, shell), true, reviewed, shell);
    }
    if let Some(name) = named("remove") {
        return remove_as(&places, name, reviewed).map(|()| json!({"removed": name}));
    }
    if let Some(name) = named("run") {
        // Within the call's own time, less the send's: past it the run
        // is pending, as a slow one is.
        let wait = run_wait(&places, name).min(CALL_TIME.saturating_sub(SEND_WAIT));
        return fire_as(&places, name, &ring, reviewed)
            .map(|file| fired(&places, name, &file, wait));
    }
    if let Some(name) = named("read") {
        return own(&places, name, caller).ok_or_else(|| {
            format!("automation_not_found: {name}: a call with nothing lists yours")
        });
    }
    let from = arguments["from"].as_u64().unwrap_or(0) as usize;
    Ok(with_scheduler(list_of(&places, caller, from)))
}

/// A listing of automations, and the scheduler's state when it lists
/// any and the scheduler does not run, in the system's own words: none
/// of them fires until it runs again. When the system could not be
/// asked from here, that goes under its own key instead.
fn with_scheduler(listed: Value) -> Value {
    with_read(listed, crate::scheduler::read)
}

/// A listing of automations with what `read` says of the scheduler, when
/// it lists any.
fn with_read(mut listed: Value, read: impl FnOnce() -> Option<crate::scheduler::Read>) -> Value {
    let any = listed["automations"]
        .as_array()
        .is_some_and(|rows| !rows.is_empty());
    if any && let Some(read) = read() {
        listed[read.key()] = json!(read.words());
    }
    listed
}

/// The agent asking for its own automations, as durably as the daemon
/// knows it: its id in the store its daemon announced. A name alone could
/// be an agent deleted since, or one of another store sharing this HOME.
#[derive(Debug, Clone, Default)]
pub struct Caller {
    pub id: Option<i64>,
    pub store: Option<String>,
}

/// The agent's shell an automation is added from: its agent, by name and
/// id, and its folder, which a relative path the automation names and its
/// gate go from. A shell's own, from its variables and working folder, or
/// the one a call of Sonny's tool names.
#[derive(Clone, Default)]
pub struct Shell {
    pub agent: Option<(String, i64)>,
    /// None for this process's working folder.
    pub dir: Option<PathBuf>,
    /// The daemon connection the call came with, which an add asks
    /// through; None to make one of its own.
    pub client: Option<std::sync::Arc<Client>>,
}

impl Shell {
    /// This process's: an agent's shell has its agent's name and id.
    pub fn this() -> Result<Self, String> {
        let env = |key: &str| std::env::var(key).ok().filter(|v| !v.is_empty());
        let agent = match (env("AGENT_BOT"), env("AGENT_BOT_ID")) {
            (Some(bot), Some(id)) => Some((
                bot,
                id.parse::<i64>()
                    .map_err(|_| "invalid_automation: AGENT_BOT_ID is not an id")?,
            )),
            _ => None,
        };
        Ok(Self {
            agent,
            ..Self::default()
        })
    }
}

/// The row of the automation `name` when it is `caller`'s, as a crontab
/// is its user's: it messages that agent, or that agent added it, each
/// pinned by id in the caller's store. None for any other, and for one
/// whose file cannot be read to tell.
fn own(places: &Places, name: &str, caller: &Caller) -> Option<Value> {
    let (Some(id), Some(store)) = (caller.id, caller.store.as_deref()) else {
        return None;
    };
    valid_name(name).ok()?;
    let path = places.job(name);
    if path.exists() {
        let (t, _) = match read_trigger(&path) {
            Ok(read) => read,
            // One an earlier Sonny wrote with a flag automations no longer
            // take: a problem row, to see and remove, for whose its ids
            // say it was.
            Err(problem) => {
                return theirs_unread(&path, store, id)
                    .then(|| json!({"name": name, "ended": false, "problem": problem}));
            }
        };
        let theirs = t.bot_id == id || t.by.as_ref().is_some_and(|(_, by)| *by == id);
        // The row of what was checked, not of a file read again, which
        // a replacement since could have made another's.
        return (t.store_id == store && theirs).then(|| live_row(&t, &state(places, &t)));
    }
    // One that ended: what its last row recorded of whose it was.
    let row = one(places, name)?;
    let theirs = row["store_id"] == store
        && ["bot_id", "by_id"]
            .iter()
            .any(|key| row[key].as_i64() == Some(id));
    theirs.then_some(row)
}

/// Whether the definition at `path`, which does not read as an
/// automation, is pinned to the agent `id` of the store `store`, as its
/// agent (`--bot-id`) or its adder (`--by-id`), by its fire's flags.
fn theirs_unread(path: &Path, store: &str, id: i64) -> bool {
    let Some(program) = read_record(path)
        .ok()
        .and_then(|text| Job::read(&text))
        .map(|job| job.program)
    else {
        return false;
    };
    // The flags alone, before the message.
    let end = program
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(program.len());
    let flags = &program[..end];
    let value = |flag: &str| {
        let at = flags.iter().position(|arg| arg == flag)?;
        flags.get(at + 1)
    };
    value("--store-id").is_some_and(|s| s == store)
        && ["--bot-id", "--by-id"]
            .iter()
            .any(|flag| value(flag).and_then(|v| v.parse::<i64>().ok()) == Some(id))
}

/// The key of an agent's `automations` call that names the definition
/// its parts were asked about ([`Reviewed`]); Sonny sets it, not the agent.
pub const REVIEWED: &str = "reviewed";

/// The definition of the automation `name` an agent's removal, run or
/// replacement of it had its parts asked about: its generation, or none
/// for one with no definition then.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Reviewed {
    pub name: String,
    pub generation: Option<String>,
}

impl Reviewed {
    /// As an `automations` call's arguments carry it, or none.
    fn of(arguments: &Value) -> Option<Reviewed> {
        serde_json::from_value(arguments.get(REVIEWED)?.clone()).ok()
    }
}

/// Refuse to act on the automation `name` when it is not the definition
/// `reviewed` is of: one replaced, or added, since its parts were asked
/// about, whose own were not. Called with the lock held, so none changes
/// between this and the act.
fn as_reviewed(places: &Places, name: &str, reviewed: Option<&Reviewed>) -> Result<(), String> {
    let Some(reviewed) = reviewed.filter(|reviewed| reviewed.name == name) else {
        return Ok(());
    };
    let now = read_trigger(&places.job(name))
        .ok()
        .map(|(t, _)| t.generation);
    match now.is_some() && now != reviewed.generation {
        true => Err(format!(
            "automation_changed: {name} changed while what it does was asked about; ask again"
        )),
        false => Ok(()),
    }
}

/// The automation `name` as its definition stands, and whether `caller`
/// has a part in it ([`own`]): what an agent's removal or run of it acts
/// on. None for one with no definition, or whose definition cannot be
/// read.
pub fn standing(places: &Places, name: &str, caller: &Caller) -> Option<(Trigger, bool)> {
    valid_name(name).ok()?;
    let (trigger, _) = read_trigger(&places.job(name)).ok()?;
    let mine = own(places, name, caller).is_some();
    Some((trigger, mine))
}

/// A page, in name order, of the automations `caller` has a part in, from
/// the `from`th, as the agent's own tool lists them; the person's `sonny
/// automation list` lists every one ([`list`]). Each one's row is read to
/// tell, and only the page's rows are kept, whole: the page holds as many
/// as their [`index`] lines fit, as every tool that lists pages them
/// ([`crate::served::paged`]), which the tool host makes them once it has
/// added how their last turns ended.
fn list_of(places: &Places, caller: &Caller, from: usize) -> Value {
    let mut names = std::collections::BTreeSet::new();
    for dir in [&places.jobs, &places.state] {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let file = e.file_name();
            let Some(name) = file.to_str().and_then(|f| f.strip_suffix(".json")) else {
                continue;
            };
            if valid_name(name).is_ok() {
                names.insert(name.to_owned());
            }
        }
    }
    let (mut rows, mut of, mut size, mut full) = (Vec::new(), 0, 0, false);
    for name in names {
        let Some(row) = own(places, &name, caller) else {
            continue;
        };
        of += 1;
        if of <= from || full {
            continue;
        }
        size += index(&row).to_string().len() + 1;
        if !rows.is_empty() && size > crate::served::PAGE_BYTES {
            full = true;
            continue;
        }
        rows.push(row);
    }
    let next = from + rows.len();
    let mut listed = json!({"automations": rows});
    if next < of {
        listed["next"] = json!(next);
        listed["of"] = json!(of);
    }
    listed
}

/// An automation's line in the agent's listing, from its whole row: what
/// it takes to pick it. Its name, when it runs, the agent it messages,
/// when its last run was and how it went (and how the turn it sent ended,
/// once the tool host added that), when its `--if` last checked and what
/// it said, and any problem: why its last run or its turn failed, or what
/// keeps it from running. A run that failed stays the problem until one
/// sends: a check that worked since sent nothing, so it says only that the
/// automation still runs.
pub fn index(row: &Value) -> Value {
    let mut line = json!({"name": row["name"]});
    for key in ["when", "bot"] {
        if row[key].is_string() {
            line[if key == "bot" { "agent" } else { key }] = row[key].clone();
        }
    }
    let last = &row["last"];
    if let Some(outcome) = last["outcome"].as_str() {
        let mut said = match last["fired_ms"].as_u64() {
            Some(ms) => format!(
                "{} {outcome}",
                crate::lookout::sources::clock(u128::from(ms))
            ),
            None => outcome.to_owned(),
        };
        if let Some(status) = last["turn_status"].as_str() {
            said.push_str(&format!(", turn {status}"));
        }
        line["last"] = json!(said);
    }
    let checked = &row["checked"];
    let checked_ms = checked["checked_ms"].as_u64();
    if let (Some(ms), Some(gate)) = (checked_ms, checked["gate"].as_str()) {
        let at = crate::lookout::sources::clock(u128::from(ms));
        line["checked"] = json!(format!("{at} {gate}"));
    }
    // An `if` that fails keeps the last run as it was, and stops the
    // next: that is its problem first.
    let check = (checked["gate"] == "failed").then(|| {
        (checked["detail"].as_str())
            .filter(|detail| !detail.is_empty())
            .map_or_else(
                || "its if could not check".to_owned(),
                |detail| format!("its if failed: {detail}"),
            )
    });
    let problem = check.or_else(|| {
        [&row["problem"], &last["turn_error"]]
            .into_iter()
            .chain((last["outcome"] == "failed").then_some(&last["detail"]))
            .find_map(|said| said.as_str().filter(|said| !said.is_empty()))
            .map(str::to_owned)
    });
    if let Some(problem) = problem {
        line["problem"] = json!(crate::lookout::sources::cut(&problem, PROBLEM_CHARS));
    }
    for key in ["missed", "ended"] {
        if row[key] == true {
            line[key] = json!(true);
        }
    }
    line
}

/// A page of [`list_of`], each row made its [`index`] line, as many as
/// [`crate::served::PAGE_BYTES`] holds with what the tool host added
/// since the page was chosen (how each one's last turn ended), the rest
/// left to `next`, as [`crate::served::paged`] pages.
pub fn indexed(listed: &mut Value, from: usize) {
    let rows = match listed["automations"].take() {
        Value::Array(rows) => rows,
        _ => Vec::new(),
    };
    let shown = rows.len();
    let of = listed["of"].as_u64().map_or(from + shown, |of| of as usize);
    let lines = rows.iter().map(index).collect();
    let mut page = json!({});
    crate::served::paged(
        &mut page,
        "automations",
        lines,
        0,
        crate::served::PAGE_BYTES,
    );
    let kept = page["automations"].as_array().map_or(0, Vec::len);
    listed["automations"] = page["automations"].take();
    if from + kept < of {
        listed["next"] = json!(from + kept);
        listed["of"] = json!(of);
    }
}

/// The most of a problem an automation's line says: `read` says the rest.
const PROBLEM_CHARS: usize = 160;

/// The `add` arguments a `triggers` call's `add` names, a relative file
/// or repository named from `shell`'s folder.
fn add_args(asked: &Value, shell: &Shell) -> Vec<String> {
    let mut args = Vec::new();
    for (key, flag) in [
        ("name", "--name"),
        ("every", "--every"),
        ("in", "--in"),
        ("at", "--at"),
        ("cron", "--cron"),
        ("file", "--file"),
        ("commit", "--commit"),
        ("agent", "--agent"),
        ("if", "--if"),
        ("if_timeout", "--if-timeout"),
        ("until", "--until"),
    ] {
        if let Some(value) = asked[key].as_str() {
            let value = match (&shell.dir, key) {
                (Some(dir), "file" | "commit") if !value.is_empty() => {
                    dir.join(value).display().to_string()
                }
                _ => value.to_owned(),
            };
            args.extend([flag.to_owned(), value]);
        }
    }
    if let Some(count) = asked["runs"].as_u64() {
        args.extend(["--runs".to_owned(), count.to_string()]);
    }
    if asked["replace"] == true {
        args.push("--replace".to_owned());
    }
    let message = asked["message"].as_str().unwrap_or_default();
    args.extend(["--".to_owned(), message.to_owned()]);
    args
}

/// A trigger that watched the triggers' own folder would fire itself: each
/// fire writes its result there; so would one watching its daemon's store,
/// which each message it sends writes, or that store's `-wal` and `-shm`.
/// Folders on a Mac ignore case, and a link is followed as far as the path
/// exists.
fn watches_itself(places: &Places, store: Option<&Path>, watch: &Path) -> Result<(), String> {
    let real = |path: &Path| {
        let mut at = path.to_path_buf();
        let mut rest = Vec::new();
        loop {
            if let Ok(found) = at.canonicalize() {
                return rest
                    .iter()
                    .rev()
                    .fold(found, |p: PathBuf, part: &std::ffi::OsString| p.join(part));
            }
            match (at.file_name().map(|f| f.to_owned()), at.parent()) {
                (Some(part), Some(up)) => {
                    rest.push(part);
                    at = up.to_path_buf();
                }
                _ => return path.to_path_buf(),
            }
        }
    };
    let lower = |path: PathBuf| path.to_string_lossy().to_lowercase();
    let (real_watch, state) = (lower(real(watch)), lower(real(&places.state)));
    if real_watch == state || real_watch.starts_with(&format!("{state}/")) {
        return Err(format!(
            "invalid_file: {}: the automations' own folder changes on every run; watch another path",
            watch.display()
        ));
    }
    if let Some(store) = store.map(|s| lower(real(s)))
        && (real_watch == store || real_watch.starts_with(&format!("{store}-")))
    {
        return Err(format!(
            "invalid_file: {}: its daemon's store changes with every message; watch another path",
            watch.display()
        ));
    }
    // A hard link is the store's file by another name: the same file.
    use std::os::unix::fs::MetadataExt;
    let same = |other: &Path| match (std::fs::metadata(watch), std::fs::metadata(other)) {
        (Ok(a), Ok(b)) => (a.dev(), a.ino()) == (b.dev(), b.ino()),
        _ => false,
    };
    if let Some(store) = store {
        let name = store.as_os_str().to_owned();
        let with = |suffix: &str| {
            let mut name = name.clone();
            name.push(suffix);
            PathBuf::from(name)
        };
        if [with(""), with("-wal"), with("-shm")]
            .iter()
            .any(|f| same(f))
        {
            return Err(format!(
                "invalid_file: {}: it is its daemon's store by another name, which changes with every message; watch another path",
                watch.display()
            ));
        }
    }
    Ok(())
}

/// An agent's id by its name, now.
async fn bot_id(client: &Client, name: &str) -> Result<i64, String> {
    let record = client
        .request("inspect", json!({"bot": name}))
        .await
        .map_err(coded)?;
    record["bot_id"]
        .as_i64()
        .ok_or_else(|| "the daemon named no bot id".into())
}

/// A one-off `name` at `at` (`YYYY-MM-DD HH:MM`) that Sonny adds for the
/// shell's agent with a gate Sonny wrote, as an ask's deadline is: its gate
/// runs as the person, not in the agent's sandbox, since the agent wrote
/// none of it.
pub fn add_sonnys(
    name: &str,
    at: &str,
    gate: &str,
    message: &str,
    shell: &Shell,
) -> Result<Value, String> {
    add_as(
        &Places::home()?,
        &sonnys_args(name, at, gate, message),
        false,
        None,
        shell,
    )
}

/// [`add_sonnys`]'s `add` arguments.
fn sonnys_args(name: &str, at: &str, gate: &str, message: &str) -> Vec<String> {
    ["--name", name, "--at", at, "--if", gate, "--", message]
        .map(String::from)
        .to_vec()
}

fn add(places: &Places, args: &[String]) -> Result<Value, String> {
    add_as(places, args, true, None, &Shell::this()?)
}

/// [`add`]; `agents_gate` says whether a gate the shell's agent gives is
/// that agent's, to run in its sandbox, and one it replaces is the
/// definition `reviewed` is of.
fn add_as(
    places: &Places,
    args: &[String],
    agents_gate: bool,
    reviewed: Option<&Reviewed>,
    from: &Shell,
) -> Result<Value, String> {
    let asked = parse_add(args, now())?;
    // The shell's own agent, when it is an agent's shell.
    let shell = from.agent.clone();
    // A gate an agent wrote runs in its sandbox, as Codex runs what an
    // agent wrote: one the person or Sonny wrote runs as the person.
    let gate_by = asked.gate.as_ref().map(|_| match (&shell, agents_gate) {
        (Some((bot, id)), true) => Writer::Agent(bot.clone(), *id),
        _ => Writer::Person,
    });
    let daemon = Daemon::current()?;
    if let Some(watch) = &asked.when.watch {
        // A watched file could be the store, which every send writes: one
        // whose store is not known cannot be told apart from it.
        if asked.commit.is_none() && daemon.store.is_none() {
            return Err(
                "invalid_file: the daemon's store is not known (AGENT_SOCKET without AGENT_STORE), so --file cannot be checked against it"
                    .into(),
            );
        }
        watches_itself(places, daemon.store.as_deref(), watch)?;
    }
    let socket = daemon.socket()?;
    let name = asked
        .name
        .clone()
        .or_else(|| asked.bot.clone())
        .or_else(|| shell.as_ref().map(|s| s.0.clone()))
        .ok_or("invalid_automation: --agent NAME, or run it from an agent's shell")?;
    let ((bot, bot_id), store_id) = runtime()?.block_on(async {
        let client = match &from.client {
            Some(client) => client.clone(),
            None => connect(&socket, &daemon).await?,
        };
        let resolved = async {
            // The shell's agent, which it is pinned to as its adder, and as
            // its agent when it names none, must still be that agent.
            if let Some((bot, id)) = &shell
                && bot_id(&client, bot).await? != *id
            {
                return Err("bot_not_found: the shell's bot identity no longer exists".into());
            }
            let target = match (&asked.bot, &shell) {
                (Some(bot), _) => (bot.clone(), bot_id(&client, bot).await?),
                (None, Some(shell)) => shell.clone(),
                (None, None) => {
                    return Err(
                        "invalid_automation: --agent NAME, or run it from an agent's shell".into(),
                    );
                }
            };
            let store_id = client
                .store()
                .map(str::to_owned)
                .ok_or_else(|| "the daemon announced no store identity".to_owned())?;
            Ok::<_, String>((target, store_id))
        }
        .await;
        if from.client.is_none() {
            client.close().await;
        }
        resolved
    })?;
    let trigger = Trigger {
        generation: format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|e| e.to_string())?
                .as_nanos()
        ),
        not_before: asked.when.not_before,
        name,
        bot,
        bot_id,
        by: shell,
        when: asked.when.text.clone(),
        at: asked.when.at,
        file: asked
            .commit
            .is_none()
            .then(|| asked.when.watch.clone())
            .flatten(),
        commit: asked.commit,
        dir: match (&asked.gate, &from.dir) {
            (None, _) => None,
            (Some(_), Some(dir)) => Some(dir.clone()),
            (Some(_), None) => Some(std::env::current_dir().map_err(|e| e.to_string())?),
        },
        gate: asked.gate,
        gate_by,
        gate_timeout: asked.gate_timeout,
        runs: asked.runs,
        until: asked.until,
        // Kept as the fire, outside every sandbox, reaches it.
        daemon: Daemon {
            socket: daemon.socket.map(public),
            ..daemon
        },
        store_id,
        message: asked.message,
    };
    // Where HEAD is now is seen, a repository with no commit yet too: only
    // a commit after it fires. It is read before launchd watches; one made
    // before launchd did is asked for.
    let seen = trigger
        .commit
        .as_deref()
        .map(|repo| moved(repo, &Seen::default()).1);
    let there = std::fs::read_to_string(places.job(&trigger.name))
        .ok()
        .and_then(|text| Job::read(&text));
    let watching = there.as_ref().and_then(|job| job.watch.clone());
    let keeps_seen = asked.replace && keeps_seen(places, &trigger);
    let app = crate::skills::sonny_path().ok_or("no path to this Sonny")?;
    let mut environment = fire_environment();
    // Added again where Agent is not found, it keeps where it finds it.
    if !environment.iter().any(|(key, _)| *key == AGENT_BIN) {
        let kept = (there.iter().flat_map(|job| &job.environment))
            .find(|(key, _)| key == AGENT_BIN)
            .map(|(_, agent)| (AGENT_BIN, agent.clone()));
        environment.extend(kept);
    }
    match install_as(
        places,
        &app,
        &trigger,
        &asked.when,
        &environment,
        asked.replace,
        &ring,
        reviewed,
    )? {
        Some(there) => {
            // The same repository made again has another git folder, and
            // launchd watches that one now.
            if let Some(seen) = seen.filter(|_| watching != asked.when.watch) {
                baseline(places, &there, &seen, false)?;
            }
            let mut row = there.json(&state(places, &there));
            row["duplicate"] = json!(true);
            Ok(row)
        }
        None => {
            // A trigger without its baseline would take the commit there for
            // news, so it goes.
            if let Some(seen) = seen.filter(|_| !keeps_seen)
                && let Err(error) = baseline(places, &trigger, &seen, !asked.replace)
            {
                let _ = remove(places, &trigger.name);
                return Err(error);
            }
            Ok(trigger.json(&state(places, &trigger)))
        }
    }
}

/// Whether the trigger `replace` puts in a name's place keeps where the one
/// there last looked: one on the same repository, to which a commit since
/// is still news.
fn keeps_seen(places: &Places, trigger: &Trigger) -> bool {
    std::fs::read_to_string(places.job(&trigger.name))
        .ok()
        .and_then(|text| read_job(&text))
        .is_some_and(|(there, _)| {
            there.commit == trigger.commit && !state(places, &there)["seen_at"].is_null()
        })
}

/// What a fire did, kept for `list` to show and the next fire to read.
/// It is the trigger's whole row, which Settings still shows once the
/// trigger has ended on its own.
fn record_last(
    places: &Places,
    trigger: &Trigger,
    outcome: &Value,
    kept: &Kept,
) -> Result<(), String> {
    let mut outcome = outcome.clone();
    if !outcome.is_null() {
        outcome["fired_ms"] = json!(now() * 1000);
    }
    write_row(places, trigger, &outcome, kept)
}

fn write_row(places: &Places, trigger: &Trigger, last: &Value, kept: &Kept) -> Result<(), String> {
    let mut row = trigger.json(
        &json!({"last": last, "ticks": kept.ticks, "sent": kept.sent,
        "checked": kept.checked}),
    );
    // Whose it is once its job is gone: a failure it retired with is
    // shown on that daemon's windows only, to the agents its row names.
    row["store_id"] = json!(trigger.store_id);
    row["head"] = json!(kept.seen.head);
    row["seen_at"] = json!(kept.seen.at);
    row["checked"] = kept.checked.clone();
    // One its next fire could not read would start it over, its counts
    // forgotten: it is not written.
    let text = row.to_string();
    if text.len() as u64 > MAX_ROW {
        return Err(format!(
            "automation_too_large: {}: its row is over {MAX_ROW} bytes",
            trigger.name
        ));
    }
    replace(&places.last(&trigger.name), &text)
}

/// Where a commit trigger's repository is now becomes what its next fire
/// compares with, its last result kept: at `add`, unless a fire wrote one
/// first (`fresh`), whenever `add` finds the repository made again, whose
/// log has nothing to do with the last one, and after a fire that found no
/// news or whose `--if` said no to it. A commit made while
/// launchd began to watch woke nothing, so it is asked for. Under the lock,
/// and only while the plist is this trigger's.
fn baseline(places: &Places, trigger: &Trigger, seen: &Seen, fresh: bool) -> Result<(), String> {
    let _lock = Lock::take(places)?;
    let durable = state(places, trigger);
    if (fresh && !durable.is_null()) || !ours(places, trigger) {
        return Ok(());
    }
    let kept = Kept {
        seen: seen.clone(),
        ..Kept::of(&durable)
    };
    write_row(places, trigger, &durable["last"], &kept)?;
    let repo = trigger.commit.as_deref().unwrap_or(Path::new(""));
    match moved(repo, seen).0 {
        true => ask(places, &trigger.name, Ask::Wake).map(drop),
        false => Ok(()),
    }
}

/// `YYYY-MM-DD HH:MM`, local.
fn stamp(epoch: i64) -> String {
    let t = local(epoch);
    format!(
        "{}-{:02}-{:02} {:02}:{:02}",
        t.year, t.month, t.day, t.hour, t.minute
    )
}

/// An agent's `--if` that cannot run for want of Agent's binary, which
/// runs its sandbox.
fn no_agent(missing: &str) -> String {
    format!("--if: {missing}")
}

/// How much of what a gate wrote to stderr its failure keeps: the end,
/// where a shell says what it could not find.
const GATE_SAID: usize = 300;

/// How `agent sandbox` exits when it could not run its command.
const SANDBOX_FAILED: i32 = 125;

/// `sh -c CMD` in the trigger's folder, on its daemon (`AGENT_SOCKET`,
/// `AGENT_STORE`), given `limit`, as `test` and `grep -q` answer:
/// exit 0 says go, exit 1 says no (and why not), and anything else (a
/// command not found, a crash, a signal, running past its time) says it
/// could not check, which is the fire failing, not a no, with the end of
/// what it wrote to stderr. One an agent wrote runs as that agent's own
/// commands do (`agent sandbox --bot`): in its sandbox, with its variables,
/// reaching the daemon through its own socket; that agent gone, it does
/// not run. One whose sandbox failed runs once more, since what the
/// sandbox is made of, such as another program's mount, can go away as it
/// is made. A check that itself exits 125 does too: the two exit alike.
fn gate(
    command: &str,
    by: Option<(&str, i64)>,
    dir: Option<&Path>,
    daemon: &Daemon,
    limit: Duration,
) -> Result<Result<(), String>, String> {
    let mut sh = match by {
        None => std::process::Command::new("/bin/sh"),
        Some((bot, id)) => {
            let agent = crate::agent_at(&crate::agent_places_here())
                .map_err(|missing| no_agent(&missing))?;
            let mut sh = std::process::Command::new(agent);
            sh.args(["sandbox", "--bot", bot, "--bot-id", &id.to_string()]);
            for (flag, value) in [("--store", &daemon.store), ("--socket", &daemon.socket)] {
                if let Some(value) = value {
                    sh.arg(flag).arg(value);
                }
            }
            sh.args(["--", "/bin/sh"]);
            sh
        }
    };
    for (key, value) in [
        ("AGENT_SOCKET", &daemon.socket),
        ("AGENT_STORE", &daemon.store),
    ] {
        match value {
            Some(value) => sh.env(key, value),
            None => sh.env_remove(key),
        };
    }
    sh.args(["-c", command])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    if let Some(dir) = dir {
        sh.current_dir(dir);
    }
    // Its own process group: whatever it started goes with it, whatever it
    // says, so nothing it forked outlives the check.
    use std::os::unix::process::CommandExt;
    sh.process_group(0);
    let (mut ended, mut wrote) = gate_ran(&mut sh, limit);
    if by.is_some() && matches!(&ended, Ok(status) if status.code() == Some(SANDBOX_FAILED)) {
        (ended, wrote) = gate_ran(&mut sh, limit);
    }
    let why = match ended {
        Ok(status) if status.success() => return Ok(Ok(())),
        Ok(status) if status.code() == Some(1) => return Ok(Err(format!("--if: {status}"))),
        Ok(status) => format!("--if: {status}"),
        Err(why) => format!("--if: {why}"),
    };
    Err(match wrote.is_empty() {
        true => why,
        false => format!("{why}: {wrote}"),
    })
}

/// One run of a gate's command, given `limit`: how it exited, or why that
/// is not known, and the end of what it wrote to stderr.
fn gate_ran(
    sh: &mut std::process::Command,
    limit: Duration,
) -> (Result<std::process::ExitStatus, String>, String) {
    let mut child = match agent_client::process::spawn(sh) {
        Ok(child) => child,
        Err(e) => return (Err(e.to_string()), String::new()),
    };
    // Read as it is written, so a gate that writes much never blocks on a
    // full pipe; only its end is kept.
    let wrote = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (read_all, all_read) = std::sync::mpsc::channel::<()>();
    if let Some(mut stderr) = child.stderr.take() {
        let wrote = wrote.clone();
        std::thread::spawn(move || {
            use std::io::Read;
            let _done = read_all;
            let mut chunk = [0u8; 4096];
            while let Ok(n @ 1..) = stderr.read(&mut chunk) {
                let mut kept = wrote.lock().unwrap_or_else(|e| e.into_inner());
                kept.extend_from_slice(&chunk[..n]);
                if kept.len() > 2 * GATE_SAID {
                    let cut = kept.len() - GATE_SAID;
                    kept.drain(..cut);
                }
            }
        });
    }
    let group = child.id() as libc::pid_t;
    // SAFETY: a signal to the process group this function made.
    let end_group = || unsafe {
        libc::kill(-group, libc::SIGKILL);
    };
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let _ = done_tx.send(child.wait());
    });
    let ended = match done_rx.recv_timeout(limit) {
        Ok(ended) => ended.map_err(|e| e.to_string()),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            Err(format!("ran past {}s", limit.as_secs()))
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err("wait ended".into()),
    };
    // With the group gone its stderr closes, unless something it started
    // left the group; what was read by then is what it said.
    end_group();
    let _ = waiter.join();
    let _ = all_read.recv_timeout(Duration::from_millis(200));
    let wrote = wrote.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let wrote = String::from_utf8_lossy(&wrote);
    let wrote = wrote.trim();
    let tail = |at: usize| wrote.ceil_char_boundary(at);
    let wrote = &wrote[tail(wrote.len().saturating_sub(GATE_SAID))..];
    (ended, wrote.to_owned())
}

/// How a turn a trigger sent says so in its `request_id`, by the trigger's
/// generation, which has no `_` (a request id is a name's characters, so
/// the trigger's own name could not be told apart), so a turn shows which
/// trigger sent it.
fn sent_by(trigger: &Trigger) -> String {
    format!("{SENT_PREFIX}{}_", trigger.generation)
}

/// How the request id of every turn a trigger sends begins.
pub const SENT_PREFIX: &str = "trigger_";

/// Send the fire's message: a new turn when the agent is resting; a working
/// agent reads it at its running turn's next step, as a note is read, and
/// as a Codex heartbeat steers a thread's active turn: a turn that never
/// ends, taking notes, never lets work queued behind it start. A repeating
/// trigger's goes only when no fire of it waits there already. A deleted
/// agent's trigger goes.
async fn deliver(
    client: &Client,
    places: &Places,
    trigger: &Trigger,
    why: &str,
    ask: Option<&Asked>,
) -> Value {
    // An ask keeps the request sent for it, before it goes: a fire cut
    // short, or the trigger that replaced this one, sends it again as it
    // was, under the same request id, which the daemon takes once.
    if let Some((sent, sender)) = ask.and_then(|ask| sent_for(ask, trigger)) {
        let bot = sent["bot"].as_str().unwrap_or_default().to_owned();
        return submit(client, &sender, &bot, sent, ask).await;
    }
    let prompt = format!(
        "[automation {} · {} · {why}]\n{}",
        trigger.name,
        stamp(now()),
        trigger.message,
    );
    // Sent in the person's place, as Codex's scheduled input is the
    // user's: it cuts a script the agent runs short, as their own does.
    let asking = json!({"bot": trigger.bot, "bot_id": trigger.bot_id,
        "request_id": request_id(trigger, ask), "prompt": prompt, "delivery": "steer",
        "origin": ORIGIN, "as_person": true});
    if let Some(ask) = ask {
        let sent = json!({"store_id": trigger.store_id, "generation": trigger.generation,
            "submit": asking});
        // On disk before it goes, or it does not go: an ask that lost it
        // would send another request.
        if let Err(error) = keep_sent(places, trigger, ask, &sent) {
            return json!({"outcome": "failed", "detail": error});
        }
    }
    submit(client, trigger, &trigger.bot, asking, ask).await
}

/// Write what an ask sends into it, durably: beside the queue first, where
/// a fire taking asks does not look, then renamed into its place.
fn keep_sent(places: &Places, trigger: &Trigger, ask: &Asked, sent: &Value) -> Result<(), String> {
    let beside = places
        .state
        .join(format!(".sent.{}.{}", trigger.name, ask.name()));
    replace(&beside, &sent.to_string())?;
    let taking = ask.path.parent().unwrap_or(Path::new("."));
    std::fs::rename(&beside, &ask.path)
        .and_then(|()| std::fs::File::open(taking)?.sync_all())
        .map_err(|e| {
            let _ = std::fs::remove_file(&beside);
            format!("{}: {e}", ask.path.display())
        })
}

/// The request an ask sent before, to send again, and the trigger that sent
/// it, under its generation: only to the store it went to, since one that
/// replaced its trigger on another store sends its own.
fn sent_for(ask: &Asked, trigger: &Trigger) -> Option<(Value, Trigger)> {
    let sent = std::fs::read(&ask.path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter(|sent| sent["store_id"] == trigger.store_id.as_str())?;
    let submit = &sent["submit"];
    if !submit["request_id"].is_string() || !submit["bot"].is_string() {
        return None;
    }
    let sender = sent_as(&sent, trigger)?;
    Some((submit.clone(), sender))
}

/// The trigger a request kept with its generation (`sent`) went for: this
/// one, as it was then.
fn sent_as(sent: &Value, trigger: &Trigger) -> Option<Trigger> {
    Some(Trigger {
        generation: sent["generation"].as_str()?.to_owned(),
        ..trigger.clone()
    })
}

/// Send a fire's turn.
async fn submit(
    client: &Client,
    trigger: &Trigger,
    bot: &str,
    asking: Value,
    ask: Option<&Asked>,
) -> Value {
    // A repeating trigger's fire that finds its agent busy waits for its
    // next step, as anacron runs a missed job once: one fire of the trigger
    // waits at a time, so a frequent one does not pile up. A one-off and a
    // fire asked for always go.
    let repeating = trigger.at.is_none() && !ask.is_some_and(|a| a.kind.sends());
    let request = asking["request_id"].as_str().unwrap_or_default();
    // The turn already waiting reads what this fire is for.
    if repeating && waiting_fire(client, trigger, bot, request).await {
        return json!({"outcome": "skipped", "detail": "bot_busy: an earlier fire waits behind its work"});
    }
    // What a send that loses its daemon sends again ([`again`]).
    let resend = json!({"store_id": trigger.store_id, "generation": trigger.generation,
        "submit": asking.clone()});
    match client.request("submit", asking).await {
        Ok(turn) => {
            let mut sent = json!({"outcome": "sent", "turn": turn["message"],
                "handle": format!("{bot}/{}", turn["message"])});
            // For the agent's next step, or waiting for room to run.
            if matches!(turn["status"].as_str(), Some("queued" | "ready")) {
                sent["late"] = json!(true);
            }
            // A `fire NAME` waiting for this one finds its turn in its
            // receipt, also after a trigger this send ends has gone.
            if let Some(ask) = ask.filter(|a| a.kind == Ask::Fire) {
                let _ = std::fs::write(&ask.receipt, sent.to_string());
            }
            sent
        }
        Err(error) if error.code == "bot_busy" || error.code == "active_agent_limit" => {
            json!({"outcome": "skipped", "detail": error.to_string()})
        }
        Err(error) if error.code == "bot_not_found" => {
            json!({"outcome": "gone", "detail": error.to_string()})
        }
        Err(error) if lost(&error) => json!({"outcome": "failed", "detail": error.to_string(),
            "lost": true, "resend": resend}),
        Err(error) => json!({"outcome": "failed", "detail": error.to_string()}),
    }
}

/// `prompt` for `to` as a trigger's note: a steer, so an agent at work
/// reads it in its next model call and an idle one wakes to it, under a
/// request id of its own.
async fn note(
    client: &Client,
    trigger: &Trigger,
    (to, to_id): (&str, i64),
    prompt: &str,
) -> agent_client::Result<()> {
    let request = format!(
        "{}note.{to_id}.{}.{}.{}",
        sent_by(trigger),
        now(),
        std::process::id(),
        sends()
    );
    client
        .request(
            "submit",
            json!({"bot": to, "bot_id": to_id, "request_id": request, "prompt": prompt,
                "delivery": "steer", "origin": ORIGIN}),
        )
        .await
        .map(drop)
}

/// What a fire's `--if` says that its agents hear, as monitoring alerts
/// on a change of state rather than on each check: that it broke, the
/// first time it could not say, and that it works again, the first time
/// after that it said yes or no. `before` is what it said last, as the
/// row keeps it.
#[derive(Debug, PartialEq)]
enum GateNews {
    Broke(String),
    Works,
}

impl GateNews {
    /// What `said` is news of after `before`, whose `told` says a break
    /// was told and no note since said it works again. A break told
    /// already is not told again; one not told yet (its note did not go)
    /// is, and so is a recovery whose note did not go.
    fn of(before: &Value, said: &Result<Result<(), String>, String>) -> Option<Self> {
        let told = before["told"] == true;
        match said {
            Err(why) => (!told).then(|| Self::Broke(why.clone())),
            Ok(_) => told.then_some(Self::Works),
        }
    }

    fn prompt(&self, trigger: &Trigger) -> String {
        let (name, at) = (&trigger.name, stamp(now()));
        match self {
            Self::Broke(why) => format!(
                "[automation {name} · {at} · its --if could not check, so {} sends nothing to {} \
                 until it can: {why}. An --if says go with exit 0 and no with exit 1; any \
                 other end is a check that failed. Told once; the next note says it works \
                 again.]",
                trigger.when, trigger.bot
            ),
            Self::Works => format!("[automation {name} · {at} · its --if works again]"),
        }
    }
}

/// Tell the agent the trigger wakes of `news`, through its daemon.
/// Whether it went.
fn tell_gate(trigger: &Trigger, news: &GateNews) -> bool {
    let prompt = news.prompt(trigger);
    let told = with_daemon(trigger, async |client| {
        note(client, trigger, (&trigger.bot, trigger.bot_id), &prompt).await
    });
    matches!(told, Ok(Ok(())))
}

/// A fire's request id, which says its trigger sent it (`sent_by`). A fire
/// cut short is run again for its ask, which sends the same request: the
/// daemon takes it once.
fn request_id(trigger: &Trigger, ask: Option<&Asked>) -> String {
    let id = trigger.bot_id;
    match ask {
        Some(ask) => format!("{}{id}.{}", sent_by(trigger), ask.name()),
        None => format!(
            "{}{id}.{}.{}.{}",
            sent_by(trigger),
            now(),
            std::process::id(),
            sends()
        ),
    }
}

/// Whether another fire of `trigger` already waits for `bot`: its own
/// sends (`request_id`), not the notes its `--if` sends (`note`).
/// Queued work starts in order, so nothing older than a turn that started
/// still waits: the messages are read newest first, a page at a time,
/// until one that opened a turn. Those that opened none (a steer the
/// running turn took in, a message withdrawn while it waited, a note
/// attached to the next turn) are passed over. `request` itself, sent
/// before by an attempt cut short, is not another: sent again, it is the
/// same message. Messages that cannot be read hold no fire back, so a fire
/// is never lost to a read.
///
/// Every repeating fire asks, so the first page is small: an agent at rest
/// or at work is answered by its newest message.
async fn waiting_fire(client: &Client, trigger: &Trigger, bot: &str, request: &str) -> bool {
    let ours = format!("{}{}.", sent_by(trigger), trigger.bot_id);
    let mut before: Option<i64> = None;
    let mut limit = 8;
    loop {
        let mut page = json!({"bot": bot, "newest": true, "limit": limit});
        if let Some(before) = before {
            page["before"] = json!(before);
        }
        let Ok(read) = client.request("messages", page).await else {
            return false;
        };
        let Some(messages) = read["messages"].as_array() else {
            return false;
        };
        for message in messages {
            let id = message["request_id"].as_str();
            match message["status"].as_str() {
                Some("running" | "waiting" | "paced" | "completed" | "failed") | None => {
                    return false;
                }
                Some("queued" | "ready") if id == Some(request) => return false,
                Some("queued" | "ready") if id.is_some_and(|id| id.starts_with(&ours)) => {
                    return true;
                }
                _ => {}
            }
        }
        match messages
            .last()
            .and_then(|message| message["message"].as_i64())
        {
            Some(oldest) if messages.len() == limit => before = Some(oldest),
            _ => return false,
        }
        limit = 256;
    }
}

/// How the turn `row`'s fire sent ended, as `ended` read it.
fn ended_for<'a>(row: &'a Value, ended: &'a HashMap<String, Value>) -> Option<&'a Value> {
    ended.get(&sent(row)?)
}

/// The turn the last fire of `row` sent, by handle, when it sent one.
pub fn sent(row: &Value) -> Option<String> {
    let last = &row["last"];
    (last["outcome"] == "sent")
        .then(|| last["handle"].as_str().map(str::to_owned))
        .flatten()
}

/// How the turns of `handles` ended, read from the daemon at once: each
/// one that ended, by handle, as `wait` gives it. A turn still running,
/// or a daemon that does not answer, is left out.
pub async fn ended(client: &Client, handles: Vec<String>) -> HashMap<String, Value> {
    let mut found = HashMap::new();
    // As many as one `wait` takes at a time.
    for some in handles.chunks(64) {
        let Ok(waited) = client
            .request("wait", json!({"handles": some, "timeout_ms": 0}))
            .await
        else {
            continue;
        };
        found.extend(
            (waited["results"].as_object().into_iter().flatten())
                .filter(|(_, result)| result["pending"] != true && result["status"].is_string())
                .map(|(handle, result)| (handle.clone(), result.clone())),
        );
    }
    found
}

/// The rows of triggers that ended, made on the daemon whose store is
/// `store_id`, whose last fire sent a turn that `ended` says completed,
/// with any answer passed on: nothing is left to say, so they go. One whose
/// turn failed stays, shown until it is removed, as systemd keeps a failed
/// unit until `reset-failed` and Kubernetes a finished Job until its TTL.
/// Run by whoever asked the daemon how those turns ended. How many went.
pub fn forget_done(places: &Places, store_id: &str, ended: &HashMap<String, Value>) -> usize {
    forget_among(places, store_id, ended, &on_store(places, store_id))
}

/// [`forget_done`] among `rows`, as [`on_store`] read them: only those
/// it finds done are read again, under the lock, before they go. A
/// one-off whose `--if` said no goes too, nothing having come of it, as
/// those an earlier Sonny kept do.
pub fn forget_among(
    places: &Places,
    store_id: &str,
    ended: &HashMap<String, Value>,
    rows: &[(Value, Vec<String>)],
) -> usize {
    let done_row = |row: &Value, name: &str| {
        row["name"] == name
            && row["store_id"] == store_id
            && (said_no(row)
                || (sent(row).is_some()
                    && ended_for(row, ended).is_some_and(|e| {
                        // Its message read in a turn already running is
                        // as done as a turn of its own that completed.
                        e["status"] == "completed" || e["status"] == "taken"
                    })))
    };
    let done = |name: &str| {
        read_json(&places.last(name)).is_some_and(|row| done_row(&row, name))
            && !places.job(name).exists()
    };
    let names: Vec<&str> = (rows.iter())
        .filter(|(row, _)| row["ended"] == true)
        .filter_map(|(row, _)| row["name"].as_str().filter(|name| done_row(row, name)))
        .filter(|name| valid_name(name).is_ok())
        .collect();
    if names.is_empty() {
        return 0;
    }
    // Sonny's window asks every ten seconds, from its event loop: it never
    // waits for the lock another holds, and tries again next time.
    let Ok(_lock) = Lock::try_take(places) else {
        return 0;
    };
    // Under the lock, only while it is still that row: a trigger made since
    // under the name has a job, or a row of its own.
    let mut gone = 0;
    for name in names {
        if !done(name) {
            continue;
        }
        match std::fs::remove_file(places.last(name)) {
            Ok(()) => gone += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => eprintln!(
                "{}",
                error_json(&format!("{}: {e}", places.last(name).display()))
            ),
        }
    }
    gone
}

/// Whether `row` is a one-off's whose `--if` said no at its time: it
/// ended, and nothing came of it to tell.
fn said_no(row: &Value) -> bool {
    row["once"] == true && row["last"]["outcome"] == "declined"
}

/// `row`, its `last` taking how the turn its fire sent ended, from
/// `ended`: its `turn_status`, and `turn_error` when it did not complete,
/// so a fire that went out and whose turn then failed, as when the machine
/// was offline or a login expired, reads so wherever its row is shown.
pub fn with_turn(row: &mut Value, ended: &HashMap<String, Value>) {
    let Some(result) = ended_for(row, ended).cloned() else {
        return;
    };
    let status = result["status"].clone();
    if status != "completed" {
        let error = answer(&json!({"error": result["error"]}));
        row["last"]["turn_error"] = json!(match result["detail"].as_str() {
            Some(detail) if !error.is_empty() => format!("{error}: {detail}"),
            Some(detail) => detail.to_owned(),
            None => error,
        });
    }
    row["last"]["turn_status"] = status;
}

/// What a turn's `wait` result says: its text, else its error. A turn that
/// ended saying nothing passes on nothing, not "null".
fn answer(result: &Value) -> String {
    match (result["text"].as_str(), &result["error"]) {
        (Some(text), _) if !text.is_empty() => text.to_owned(),
        (_, Value::Null) => String::new(),
        (_, Value::String(error)) => error.clone(),
        (_, error) => error.to_string(),
    }
}

/// `APP --trigger-fire ...`, run by Sonny's scheduler.
pub fn fire_cli(args: &[String]) -> i32 {
    crate::scheduler::keep_lock();
    let (trigger, places) = match Trigger::parse(args).and_then(|t| Ok((t, Places::home()?))) {
        Ok(found) => found,
        Err(error) => {
            eprintln!("{}", error_json(&error));
            return 1;
        }
    };
    // A HOME deleted since, such as a test's or an eval's, has nothing
    // left to fire into: its scheduler lets its own job go.
    if orphaned() {
        eprintln!(
            "{}",
            error_json(&format!("home_gone: {}: its HOME is gone", trigger.name))
        );
        return 0;
    }
    let asked = match take_ask(&places, &trigger) {
        Ok(asked) => asked,
        Err(error) => {
            stops(&places, &trigger, error);
            return 1;
        }
    };
    fire(&places, &trigger, asked.as_ref());
    match asked.as_ref().map(done_with) {
        Some(Err(error)) => {
            stops(&places, &trigger, error);
            1
        }
        _ => 0,
    }
}

/// A trigger that cannot go on ends, saying why: its row stays.
fn stops(places: &Places, trigger: &Trigger, detail: String) {
    let log = |error: String| eprintln!("{}", error_json(&error));
    log(detail.clone());
    let _lock = match Lock::take(places) {
        Ok(lock) => lock,
        Err(error) => return log(error),
    };
    if !ours(places, trigger) {
        return;
    }
    let failed = json!({"outcome": "failed", "detail": detail});
    let kept = Kept::of(&state(places, trigger));
    if let Err(error) = record_last(places, trigger, &failed, &kept)
        .and_then(|()| retire(places, &trigger.name, true).map(drop))
    {
        log(error);
    }
}

/// This process's sends so far: each send is its own request.
fn sends() -> u64 {
    static SENT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    SENT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// One fire: send the message when it is time, or when it was asked for;
/// none of launchd's own runs is asked for.
fn fire(places: &Places, trigger: &Trigger, ask: Option<&Asked>) {
    let asked = ask.is_some_and(|a| a.kind.sends());
    // What came of an ask names it: a `fire NAME` finds its own, and a
    // fire run again for one already settled knows it.
    let named = |mut outcome: Value| {
        if let Some(ask) = ask {
            outcome["ask"] = json!(ask.name());
        }
        outcome
    };
    // A link moved since `add` can make its path one every fire writes: it
    // would fire itself for ever. It ends saying why, in the one write its
    // end makes before launchd lets the job go.
    if let Some(file) = &trigger.file
        && let Err(error) = watches_itself(places, trigger.daemon.store.as_deref(), file)
    {
        return stops(places, trigger, error);
    }
    let now = now();
    let durable = state(places, trigger);
    let mut kept = Kept::of(&durable);
    // An ask that sent its request is past its time, its commit and its
    // `--if`: what is left is sending it again, which the daemon takes once.
    if let Some(ask) = ask.filter(|a| sent_for(a, trigger).is_some()) {
        // Settled already, and cut short before it was done with its ask:
        // its send is counted.
        if durable["last"]["ask"] == ask.name() {
            return;
        }
        // A send run again after its daemon was lost keeps what its fire
        // saw ([`redo`]). Else a wake was its schedule's time: the tick it
        // counted went with the fire cut short, before anything was kept
        // but the send.
        let saw = ask.again && redone(ask, trigger, &mut kept).is_some();
        if !saw && !ask.kind.sends() {
            kept.ticks += 1;
        }
        let outcome = with_daemon_after(trigger, CONNECTS, async |client| {
            deliver(client, places, trigger, RUN_NOW, Some(ask)).await
        });
        let (Ok(mut outcome) | Err(mut outcome)) = outcome;
        if !again(places, trigger, Some(ask), &mut outcome, None) {
            settle(places, trigger, &named(outcome), &kept);
        }
        return;
    }
    // Its `--until` came: it ends now, sending nothing, as a subscription's
    // `until` ends it, and its row says why. Asked again after a wait for a
    // resume or its `--if`, so neither carries a send past it.
    let ended = |at: i64| trigger.until.is_some_and(|until| at >= until);
    let ends_now = |kept: &Kept| {
        let ended = named(json!({"outcome": "ended", "detail": "its until came"}));
        settle(places, trigger, &ended, kept);
    };
    // The send, for `why`, and what comes of it on disk with `kept`.
    let send = |why: &str, kept: Kept, tick: bool| {
        if ended(self::now()) {
            return ends_now(&kept);
        }
        // Asked again once connected: the connects tried again may have
        // waited past its `--until`.
        let outcome = with_daemon_after(trigger, CONNECTS, async |client| {
            if ended(self::now()) {
                return None;
            }
            Some(deliver(client, places, trigger, why, ask).await)
        });
        let mut outcome = match outcome {
            Ok(None) => return ends_now(&kept),
            Ok(Some(outcome)) | Err(outcome) => outcome,
        };
        let redo = redo(trigger, why, &kept, tick);
        if !again(places, trigger, ask, &mut outcome, Some(&redo)) {
            settle(places, trigger, &named(outcome), &kept);
        }
    };
    // Run again after a newer daemon turned it away, or one that did not
    // answer: its time, its commit and its `--if` were settled then, and
    // what is left is the send.
    if let Some((why, tick)) = ask
        .filter(|ask| ask.again)
        .and_then(|ask| redone(ask, trigger, &mut kept))
    {
        return send(&why, kept, tick);
    }
    // Its schedule came its last time but its end did not go (launchd
    // would not unload it): it ends now, sending nothing more.
    if kept.ran_out(trigger) {
        return ends(places, trigger, true);
    }
    if ended(now) {
        return ends_now(&kept);
    }
    if !asked {
        // A one-off's calendar entry has no year: the same date a year early
        // is not its time. A day's slack keeps its time when the Mac's time
        // zone changed since it was made, which launchd follows and `at`
        // does not.
        if trigger.at.is_some_and(|at| now < at - SLACK) {
            return;
        }
        if trigger.not_before.is_some_and(|first| now < first) {
            return;
        }
        // Months late is the entry's next year: the Mac was off at its time,
        // or its end was cut short. It is not sent; if it is still listed, it
        // ends saying so.
        if trigger.at.is_some_and(|at| now > at + STALE) {
            let missed = json!({"outcome": "missed", "detail": "its time passed long ago"});
            settle(places, trigger, &missed, &kept);
            return;
        }
    }
    let mut why = match asked {
        true => RUN_NOW.to_owned(),
        false => trigger.when.clone(),
    };
    // Any write to the HEAD log wakes it; only another commit is news.
    if let Some(repo) = &trigger.commit {
        let (news, now) = moved(repo, &kept.seen);
        if !asked && !news {
            // Moves read once are not read again: the next look starts
            // past them.
            if now.head.is_some() && now != kept.seen {
                looked(places, trigger, &now);
            }
            return;
        }
        // A HEAD that cannot be read now keeps the last one seen.
        if let Some(sha) = &now.head {
            why = format!("{why} at {}", &sha[..sha.len().min(12)]);
            kept.seen = now;
        }
    }
    // Its schedule came: a tick, which `--runs` counts whatever comes of
    // it. A run asked for is not its schedule.
    if !asked {
        kept.ticks += 1;
    }
    // A gate that says no costs this process and nothing else, and its row
    // says when it last looked; a one-off had its one time, and ends saying
    // so. One that could not say is a failed fire, shown as one.
    // A check is work too: it waits for its daemon to answer, and while it
    // is paused for the resume, as the turn a fire sends then waits for
    // it. A daemon that does not answer has the fire run again, as one
    // whose send it lost.
    let not_yet = || {
        until_ready(trigger).is_err_and(|mut failed| {
            failed["lost"] == true && again(places, trigger, ask, &mut failed, None)
        })
    };
    if trigger.gate.is_some() && not_yet() {
        return;
    }
    let said = trigger.gate.as_deref().map(|c| {
        let by = trigger.gate_runs_as()?;
        gate(
            c,
            by,
            trigger.dir.as_deref(),
            &trigger.daemon,
            trigger.gate_limit(),
        )
    });
    // One that could not say while its daemon went away has not checked
    // yet: it checks again once the daemon answers.
    if matches!(said, Some(Err(_))) && not_yet() {
        return;
    }
    // A check that broke is told once, and that it works again once: an
    // `--if` that fails every minute is one note, not one a minute.
    let news = said
        .as_ref()
        .and_then(|said| GateNews::of(&kept.checked, said));
    // Whether the break stays told and not yet told over: a recovery whose
    // note did not go is told on the next check that works.
    let told = match &news {
        Some(news @ GateNews::Broke(_)) => tell_gate(trigger, news),
        Some(news @ GateNews::Works) => !tell_gate(trigger, news),
        None => kept.checked["told"] == true,
    };
    let before = kept.checked.clone();
    let checked = |gate: &str, detail: Option<&String>| {
        named(checked_now(&before, gate, detail, now * 1000, told))
    };
    match said {
        None => {}
        Some(Ok(Ok(()))) => kept.checked = checked("go", None),
        Some(Ok(Err(no))) => {
            kept.checked = checked("no", Some(&no));
            // Its `--until` came while it checked: it ends, as one sending
            // would.
            if ended(self::now()) {
                return ends_now(&kept);
            }
            if trigger.at.is_some() || kept.ran_out(trigger) {
                let declined = named(json!({"outcome": "declined", "detail": no}));
                settle(places, trigger, &declined, &kept);
                return;
            }
            noted(places, trigger, &kept);
            received(
                places,
                trigger,
                &named(json!({"outcome": "declined", "detail": no})),
            );
            if trigger.commit.is_some() {
                // The commit it said no to is not news again.
                looked(places, trigger, &kept.seen);
            }
            return;
        }
        Some(Err(broken)) => {
            kept.checked = checked("failed", Some(&broken));
            // Its `--if` could not answer: no run, and a later check that
            // answers ends this failure (the person's `/background` says so).
            let failed = named(json!({"outcome": "failed", "detail": broken, "gate": "failed"}));
            if trigger.at.is_some() || kept.ran_out(trigger) {
                settle(places, trigger, &failed, &kept);
                return;
            }
            // A repeating one ran nothing: its row keeps its last run, as
            // one its check said no to does, and the check says why.
            noted(places, trigger, &kept);
            received(places, trigger, &failed);
            return;
        }
    }
    send(&why, kept, !asked);
}

/// What a fire turned away by a newer daemon leaves its run again
/// ([`redone`]): why it sends, whether its time counted a tick, the commit
/// it saw and what its `--if` said, for the trigger as it was then.
fn redo(trigger: &Trigger, why: &str, kept: &Kept, tick: bool) -> Value {
    json!({"store_id": trigger.store_id, "generation": trigger.generation, "why": why,
        "tick": tick, "head": kept.seen.head, "seen_at": kept.seen.at,
        "checked": kept.checked})
}

/// The send a fire run again redoes, from its ask ([`redo`]), and what that
/// fire settled added to `kept`, as it is now: its tick, and its commit and
/// check unless a fire since saw a later one. Whether it counted a tick,
/// for its ask should it run again once more. None for one whose trigger
/// changed since, which fires as any.
fn redone(ask: &Asked, trigger: &Trigger, kept: &mut Kept) -> Option<(String, bool)> {
    let redo = std::fs::read(&ask.path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter(|redo| {
            redo["store_id"] == trigger.store_id.as_str()
                && redo["generation"] == trigger.generation.as_str()
        })?;
    let why = redo["why"].as_str()?.to_owned();
    let then = Kept::of(&redo);
    let tick = redo["tick"] == true;
    if tick {
        kept.ticks += 1;
    }
    if then.seen.at > kept.seen.at {
        kept.seen = then.seen;
    }
    if then.checked["checked_ms"].as_i64() > kept.checked["checked_ms"].as_i64() {
        kept.checked = then.checked;
    }
    Some((why, tick))
}

/// A fire that met a daemon newer than this Sonny ran nothing: Sonny was
/// upgraded under it, and the scheduler runs the new Sonny within a
/// minute. One that lost its daemon ([`lost`]) ran nothing yet, or sent
/// a request that may not have arrived. Either records nothing and asks
/// for its fire again: its ask goes back to the queue, named as run again,
/// or one that came for its time or its path leaves one there. The ask
/// holds `redo`, so the fire run again only sends: its `--if` is not asked
/// again, since one that keeps what it saw can say yes once and no after.
/// A request that went holds what it sent (`resend`), sent again as it was
/// under the same request id, which the daemon takes once. One with
/// neither keeps what its ask holds. The fire run again is the new
/// Sonny's, or waits for the daemon to answer. One run again after a newer
/// daemon that meets a newer daemon too fails as any other, as does one
/// that meets an older daemon; one that loses its daemon again asks again,
/// until the daemon answers. Whether it asked; `outcome` no longer says
/// what it met.
fn again(
    places: &Places,
    trigger: &Trigger,
    ask: Option<&Asked>,
    outcome: &mut Value,
    redo: Option<&Value>,
) -> bool {
    let Some(outcome) = outcome.as_object_mut() else {
        return false;
    };
    let newer = outcome.remove("newer_daemon").is_some();
    let lost = outcome.remove("lost").is_some();
    let resend = outcome.remove("resend");
    if !lost && (!newer || ask.is_some_and(|ask| ask.again)) {
        return false;
    }
    // What the fire run again reads: what was sent, and what it saw then.
    // A send run again with no `redo` keeps the one its ask holds.
    let body = match (resend, redo) {
        (Some(Value::Object(mut sent)), Some(Value::Object(redo))) => {
            for (key, value) in redo {
                sent.entry(key.clone()).or_insert_with(|| value.clone());
            }
            Some(Value::Object(sent))
        }
        (_, redo) => redo.cloned(),
    };
    let name = &trigger.name;
    let asked = Lock::take(places).and_then(|_lock| {
        // One removed or replaced meanwhile has nothing to run again.
        if !ours(places, trigger) {
            return Ok(());
        }
        match ask {
            Some(ask) => {
                if let Some(body) = &body {
                    keep_sent(places, trigger, ask, body)?;
                }
                let to = places.asks(name).join(format!("{AGAIN}{}", ask.name()));
                moved_ask(&ask.path, &to)?;
                poke_ask(places, name);
                Ok(())
            }
            None => {
                let body = body.as_ref().map(Value::to_string).unwrap_or_default();
                ask_as(
                    places,
                    name,
                    &format!("{AGAIN}{}", Ask::Wake.prefix()),
                    &body,
                )
                .map(drop)
            }
        }
    });
    match asked {
        Ok(()) => true,
        Err(error) => {
            eprintln!("{}", error_json(&error));
            false
        }
    }
}

/// What a check of an `--if` leaves on the trigger's row (`checked`): when
/// it ran (`now_ms`), what it said (`go`, `no` or `failed`), why, and
/// whether a break is told. One that could not answer keeps when the checks
/// first could not (`since_ms`), so a gate that fails every minute is one
/// break, not one a minute.
fn checked_now(
    before: &Value,
    gate: &str,
    detail: Option<&String>,
    now_ms: i64,
    told: bool,
) -> Value {
    let mut checked = json!({"checked_ms": now_ms, "gate": gate, "detail": detail});
    if told {
        checked["told"] = json!(true);
    }
    if gate == "failed" {
        checked["since_ms"] = match before["gate"] == "failed" {
            true => before["since_ms"].clone(),
            false => Value::Null,
        };
        if checked["since_ms"].is_null() {
            checked["since_ms"] = json!(now_ms);
        }
    }
    checked
}

/// A repeating trigger's `--if` that said no: its row says so, its last
/// result kept. Under the lock, and only while the plist is this trigger's.
fn noted(places: &Places, trigger: &Trigger, kept: &Kept) {
    let written = Lock::take(places).and_then(|_lock| match ours(places, trigger) {
        true => write_row(places, trigger, &state(places, trigger)["last"], kept),
        false => Ok(()),
    });
    if let Err(error) = written {
        eprintln!("{}", error_json(&error));
    }
}

/// A commit trigger's look that sent nothing is where its next one starts.
fn looked(places: &Places, trigger: &Trigger, seen: &Seen) {
    if let Err(error) = baseline(places, trigger, seen, false) {
        eprintln!("{}", error_json(&error));
    }
}

/// How often a fire waiting out a pause looks again.
const PAUSE_LOOK: std::time::Duration = std::time::Duration::from_secs(5);

/// Wait for `trigger`'s daemon to answer, as a send does, and while it is
/// paused. Why not, as a failed outcome, when it does not answer.
fn until_ready(trigger: &Trigger) -> Result<(), Value> {
    while with_daemon_after(trigger, CONNECTS, async |client| {
        client.paused().is_object()
    })? {
        std::thread::sleep(PAUSE_LOOK);
    }
    Ok(())
}

/// How long a fire waits before each further connect to a daemon it lost
/// ([`lost`]): about half a minute in all, so a fire at the top of the
/// hour, when the daemon is briefly busy, still goes out.
const CONNECT_AGAIN: [std::time::Duration; 3] = [
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(10),
    std::time::Duration::from_secs(15),
];

/// The waits a fire's connects take: [`CONNECT_AGAIN`], and none in
/// tests, whose daemons go away on purpose.
const CONNECTS: &[std::time::Duration] = match cfg!(test) {
    true => &[std::time::Duration::ZERO; 3],
    false => &CONNECT_AGAIN,
};

/// Whether a fire lost its daemon: one busy or not up yet, which a later
/// connect may reach, or one that went away or shuts down under what it
/// asked, which may have arrived.
fn lost(error: &agent_client::Error) -> bool {
    matches!(
        error.code.as_str(),
        "daemon_ready_timeout"
            | "daemon_connect_timeout"
            | "daemon_unavailable"
            | "daemon_disconnected"
            | "daemon_draining"
    )
}

/// `attempt`, again after each of `waits` while it fails as [`lost`]; its
/// last failure as it came.
async fn patiently<T>(
    waits: &[std::time::Duration],
    mut attempt: impl AsyncFnMut() -> Result<T, agent_client::Error>,
) -> Result<T, agent_client::Error> {
    for wait in waits {
        match attempt().await {
            Err(error) if lost(&error) => tokio::time::sleep(*wait).await,
            done => return done,
        }
    }
    attempt().await
}

/// `f` with the trigger's daemon; why not, as a failed outcome, when it
/// cannot be reached or serves another store.
fn with_daemon<T>(trigger: &Trigger, f: impl AsyncFnOnce(&Client) -> T) -> Result<T, Value> {
    with_daemon_after(trigger, &[], f)
}

/// [`with_daemon`], connecting again after each of `waits` while the
/// daemon is [`lost`]. Only the connect is tried again: `f`, which may
/// send, runs once. A daemon newer than this Sonny, or one [`lost`], says
/// so in its failure (`newer_daemon`, `lost`), for [`again`].
fn with_daemon_after<T>(
    trigger: &Trigger,
    waits: &[std::time::Duration],
    f: impl AsyncFnOnce(&Client) -> T,
) -> Result<T, Value> {
    let failed = |detail: String| json!({"outcome": "failed", "detail": detail});
    let runtime = runtime().map_err(failed)?;
    runtime.block_on(async {
        let socket = trigger.daemon.socket().map_err(failed)?;
        let client = patiently(waits, async || reach(&socket, &trigger.daemon).await)
            .await
            .map_err(|error| {
                let (newer, lost) = (crate::newer_daemon(&error), lost(&error));
                let mut failed = failed(coded(error));
                if newer {
                    failed["newer_daemon"] = json!(true);
                }
                if lost {
                    failed["lost"] = json!(true);
                }
                failed
            })?;
        // The socket may now be another store's daemon's; its bot ids are its own.
        if client.store() != Some(trigger.store_id.as_str()) {
            client.close().await;
            return Err(failed(format!(
                "store_mismatch: the daemon at {} serves another store",
                socket.display()
            )));
        }
        let outcome = f(&client).await;
        client.close().await;
        Ok(outcome)
    })
}

/// Whether the plist is still this trigger's. Read under the lock.
fn ours(places: &Places, trigger: &Trigger) -> bool {
    std::fs::read_to_string(places.job(&trigger.name))
        .is_ok_and(|text| read_job(&text).is_some_and(|(now, _)| now == *trigger))
}

/// The trigger ends, under the lock, while the plist is still its own.
fn ends(places: &Places, trigger: &Trigger, keep: bool) {
    let log = |error: String| eprintln!("{}", error_json(&error));
    let _lock = match Lock::take(places) {
        Ok(lock) => lock,
        Err(error) => return log(error),
    };
    if ours(places, trigger)
        && let Err(error) = retire(places, &trigger.name, keep)
    {
        log(error);
    }
}

/// The daemon, started the way Sonny starts one when none answers and
/// the trigger names its store, on the socket the trigger was made with,
/// with the login shell's environment, since launchd's has no provider keys.
pub(crate) async fn connect(
    socket: &Path,
    daemon: &Daemon,
) -> Result<std::sync::Arc<Client>, String> {
    reach(socket, daemon).await.map_err(coded)
}

/// [`connect`], its failure as the client gave it.
async fn reach(
    socket: &Path,
    daemon: &Daemon,
) -> Result<std::sync::Arc<Client>, agent_client::Error> {
    match Client::connect(socket).await {
        Ok((client, _events)) => Ok(client),
        Err(error) if error.code == "daemon_unavailable" => {
            let Some(store) = &daemon.store else {
                return Err(error);
            };
            crate::start_daemon(store, socket, true)
                .map_err(|e| agent_client::Error::with("daemon_unavailable", &e.to_string()))?;
            let (client, _events) = Client::connect(socket).await?;
            Ok(client)
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn a_fire_connects_again_while_its_daemon_is_busy() {
        // About half a minute in all, in longer waits.
        let total: std::time::Duration = CONNECT_AGAIN.iter().sum();
        assert_eq!(total, std::time::Duration::from_secs(30));
        assert!(CONNECT_AGAIN.is_sorted());
        let waits = [std::time::Duration::ZERO; 3];
        let runtime = runtime().unwrap();
        // Busy twice, then up: the third connect is the one the fire uses.
        let mut tries = 0;
        let connected = runtime.block_on(patiently(&waits, async || {
            tries += 1;
            match tries {
                1 => Err(agent_client::Error::new("daemon_ready_timeout")),
                2 => Err(agent_client::Error::new("daemon_connect_timeout")),
                _ => Ok(tries),
            }
        }));
        assert_eq!(connected.unwrap(), 3);
        // Busy every time: four connects, and the last failure is the fire's.
        let mut tries = 0;
        let failed = runtime.block_on(patiently(&waits, async || {
            tries += 1;
            let detail = format!("try {tries}");
            Err::<(), _>(agent_client::Error::with("daemon_unavailable", &detail))
        }));
        assert_eq!(coded(failed.unwrap_err()), "daemon_unavailable: try 4");
        // Any other failure is not tried again.
        let mut tries = 0;
        let failed = runtime.block_on(patiently(&waits, async || {
            tries += 1;
            Err::<(), _>(agent_client::Error::new("daemon_protocol_mismatch"))
        }));
        assert_eq!((failed.is_err(), tries), (true, 1));
    }

    #[test]
    fn a_fire_whose_daemon_stays_unreachable_fails_as_before_and_one_that_sent_is_not_sent_again() {
        use std::io::{BufRead, Write};
        let dir = std::env::temp_dir().join(format!("sonny-busy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("agent.sock");
        let s = Trigger {
            daemon: Daemon {
                store: None,
                socket: Some(socket.clone()),
            },
            ..trigger()
        };
        let waits = [std::time::Duration::ZERO; 3];
        // No daemon at all: the failure is recorded as it was, and nothing ran.
        let mut ran = false;
        let outcome = with_daemon_after(&s, &waits, async |_| ran = true).unwrap_err();
        assert_eq!(outcome["outcome"], "failed");
        let detail = outcome["detail"].as_str().unwrap();
        assert!(detail.starts_with("daemon_unavailable: "), "{detail}");
        assert!(!ran);
        // A daemon that takes the send and then fails it with a busy code:
        // one connect, one send, and the failure is the fire's.
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let counts = std::sync::Arc::new((
            std::sync::atomic::AtomicUsize::new(0),
            std::sync::atomic::AtomicUsize::new(0),
        ));
        let seen = counts.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let stream = stream.unwrap();
                seen.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut write = stream.try_clone().unwrap();
                let ready = json!({"event": "ready", "protocol": agent_client::PROTOCOL,
                    "store": {"lineage": "00ab"}});
                writeln!(write, "{ready}").unwrap();
                for line in std::io::BufReader::new(stream).lines() {
                    let asked: Value = serde_json::from_str(&line.unwrap()).unwrap();
                    seen.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let answer = json!({"id": asked["id"], "error": "daemon_ready_timeout"});
                    writeln!(write, "{answer}").unwrap();
                }
            }
        });
        let sent = with_daemon_after(&s, &waits, async |client| {
            client
                .request("submit", json!({"bot": "p.fix-login"}))
                .await
        })
        .unwrap();
        assert_eq!(sent.unwrap_err().code, "daemon_ready_timeout");
        let connects = counts.0.load(std::sync::atomic::Ordering::SeqCst);
        let sends = counts.1.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!((connects, sends), (1, 1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_backup_keeps_each_definition_and_a_restore_hands_a_folders_to_its_lead() {
        let w = World::new("backed-up");
        let look = Trigger {
            name: "p.lead.next".into(),
            bot: "p.lead".into(),
            bot_id: 3,
            ..trigger()
        };
        let digest = Trigger {
            name: "p.digest".into(),
            bot: "p.digest".into(),
            bot_id: 5,
            by: Some(("p.lead".into(), 3)),
            gate: Some("test -s inbox".into()),
            dir: Some("/work/p".into()),
            ..trigger()
        };
        let other = Trigger {
            name: "q.check".into(),
            bot: "q.lead".into(),
            bot_id: 8,
            ..trigger()
        };
        for t in [&look, &digest, &trigger(), &other] {
            w.install(t).unwrap();
        }
        w.settle(&digest, json!({"outcome": "sent", "turn": 5}));
        let list = backed_up(&w.places);
        let names: Vec<_> = list
            .iter()
            .map(|row| row["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["p.digest", "p.fix-login", "p.lead.next", "q.check"]);
        assert_eq!(
            list[0],
            json!({"name": "p.digest", "when": "every 30m", "bot": "p.digest",
                "by": "p.lead", "if": "test -s inbox", "runs": null, "until": null,
                "once": false, "commit": null, "file": null,
                "dir": "/work/p", "message": digest.message}),
            "what it did and its daemon's ids stay out"
        );

        let home = w.root.join("restored-home");
        let text = serde_json::to_vec(&list).unwrap();
        restore(&home, Some(&text)).unwrap();
        let p = restored_in(&home, "p").unwrap();
        assert!(p.note().starts_with(RESTORED), "{}", p.note());
        assert!(p.note().contains(r#""name":"p.digest""#));
        assert!(p.note().contains(r#""name":"p.fix-login""#));
        assert!(
            !p.note().contains("p.lead.next"),
            "a lead's own look is its own"
        );
        assert!(!p.note().contains("q.check"), "another folder's");
        assert_eq!(p.notes().len(), 1);
        assert!(p.notes()[0].1.starts_with("sonny-restore-"));
        assert!(restored_in(&home, "r").is_none(), "nothing of its own");
        p.told();
        assert!(
            restored_in(&home, "p").is_none(),
            "one lead of a folder is told"
        );
        assert!(restored_in(&home, "q").is_some());
        // A restore again starts over; one from a backup with none leaves none.
        restore(&home, Some(&text)).unwrap();
        assert!(restored_in(&home, "p").is_some());
        restore(&home, None).unwrap();
        assert!(restored_in(&home, "q").is_none());
        // A folder named inside another's name is its own: `shop.web`'s
        // look names it, so its triggers are neither `shop`'s to set up nor
        // dropped from the backup when `shop` was told.
        let rows = json!([
            {"name": "shop.lead.next", "bot": "shop.lead"},
            {"name": "shop.web.lead.next", "bot": "shop.web.lead"},
            {"name": "shop.web.deploy", "bot": "shop.web.deploy", "by": "shop.web.lead"},
            {"name": "shop.audit", "bot": "shop.audit"}]);
        restore(&home, Some(rows.to_string().as_bytes())).unwrap();
        let shop = restored_in(&home, "shop").unwrap();
        assert!(shop.note().contains("shop.audit"), "{}", shop.note());
        assert!(!shop.note().contains("shop.web.deploy"), "{}", shop.note());
        shop.told();
        let pending: Vec<_> = (pending_restored(&home).into_iter())
            .map(|row| row["name"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(pending, ["shop.web.lead.next", "shop.web.deploy"]);
        let web = restored_in(&home, "shop.web").unwrap();
        assert!(web.note().contains("shop.web.deploy"), "{}", web.note());
        // A list longer than one message takes goes in parts, each one the
        // daemon takes, each its own turn.
        let big: Vec<Value> = (0..20)
            .map(|n| json!({"name": format!("r.job-{n}"), "bot": "r.job", "message": "x".repeat(16 * 1024)}))
            .collect();
        restore(&home, Some(serde_json::to_vec(&big).unwrap().as_slice())).unwrap();
        let r = restored_in(&home, "r").unwrap();
        assert_eq!(r.notes().len(), 3);
        for (at, (note, key)) in r.notes().iter().enumerate() {
            assert!(note.len() < 256 * 1024, "{}", note.len());
            assert!(note.contains(&format!("(part {} of 3)", at + 1)));
            assert!(r.notes()[..at].iter().all(|(_, other)| other != key));
        }
        assert_eq!(r.note().matches("\"name\":\"r.job-").count(), 20);
    }

    #[test]
    fn a_gate_that_breaks_is_told_once_and_again_when_it_works() {
        let broke: Result<Result<(), String>, String> = Err("--if: ran past 60s".into());
        let (yes, no) = (Ok(Ok(())), Ok(Err("--if: exit status: 1".into())));
        let never = Value::Null;
        let went = json!({"gate": "go"});
        let told = json!({"gate": "failed", "detail": "--if: ran past 60s", "told": true});
        let untold = json!({"gate": "failed", "detail": "--if: ran past 60s", "told": false});
        // The first break is news, from any state but one told already.
        let news = Some(GateNews::Broke("--if: ran past 60s".into()));
        assert_eq!(GateNews::of(&never, &broke), news);
        assert_eq!(GateNews::of(&went, &broke), news);
        assert_eq!(GateNews::of(&json!({"gate": "no"}), &broke), news);
        assert_eq!(GateNews::of(&told, &broke), None, "told once");
        assert_eq!(GateNews::of(&untold, &broke), news, "its note did not go");
        // Working again is news only after a break someone heard of.
        assert_eq!(GateNews::of(&told, &yes), Some(GateNews::Works));
        assert_eq!(GateNews::of(&told, &no), Some(GateNews::Works));
        assert_eq!(GateNews::of(&untold, &yes), None);
        assert_eq!(GateNews::of(&went, &yes), None);
        assert_eq!(GateNews::of(&never, &no), None);
        // A recovery whose note did not go stays owed on a check that went.
        let owed = json!({"gate": "go", "told": true});
        assert_eq!(GateNews::of(&owed, &yes), Some(GateNews::Works));
        assert_eq!(GateNews::of(&owed, &broke), None, "the break was heard of");
        let s = trigger();
        let prompt = GateNews::Broke("--if: ran past 60s".into()).prompt(&s);
        assert!(prompt.starts_with("[automation p.fix-login · "), "{prompt}");
        assert!(
            prompt.contains(" · its --if could not check, so every 30m sends nothing to p.fix-login until it can: --if: ran past 60s. "),
            "{prompt}"
        );
        assert!(
            GateNews::Works
                .prompt(&s)
                .ends_with(" · its --if works again]")
        );
    }

    #[test]
    fn a_check_that_cannot_answer_keeps_when_the_break_began() {
        let why = "--if: exit status: 2".to_owned();
        let first = checked_now(&Value::Null, "failed", Some(&why), 1_000, true);
        assert_eq!(
            (&first["since_ms"], &first["told"]),
            (&json!(1_000), &json!(true))
        );
        let again = checked_now(&first, "failed", Some(&why), 61_000, true);
        assert_eq!(again["checked_ms"], 61_000);
        assert_eq!(again["since_ms"], 1_000, "one break, however many checks");
        let works = checked_now(&again, "no", None, 121_000, false);
        assert!(works["since_ms"].is_null());
        let next = checked_now(&works, "failed", Some(&why), 181_000, false);
        assert_eq!(next["since_ms"], 181_000, "a new break");
    }

    #[tokio::test]
    async fn a_gates_note_is_a_steer() {
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = asked.clone();
        let client = crate::tests::daemon_answering(move |request| {
            seen.lock().unwrap().push(request.clone());
            json!({})
        })
        .await;
        let s = trigger();
        note(
            &client,
            &s,
            ("p.lead", 3),
            "[automation p.fix-login · its --if works again]",
        )
        .await
        .unwrap();
        let submit = asked.lock().unwrap()[0].clone();
        assert_eq!(
            (&submit["bot"], &submit["bot_id"]),
            (&json!("p.lead"), &json!(3))
        );
        assert_eq!(submit["delivery"], "steer");
        assert_eq!(submit.get("wait_ms"), None);
        assert_eq!(submit["origin"], "automation");
        let request = submit["request_id"].as_str().unwrap();
        assert!(request.starts_with("trigger_test-1_note.3."), "{request}");
    }

    /// A time on a known local clock.
    fn clock(y: i32, mo: u8, d: u8, h: u8, mi: u8) -> i64 {
        epoch_of(Local {
            year: y,
            month: mo,
            day: d,
            hour: h,
            minute: mi,
        })
        .unwrap()
    }

    fn minutes(when: &When) -> Vec<u8> {
        when.entries.iter().map(|e| e.minute.unwrap()).collect()
    }

    #[test]
    fn every_counts_from_the_next_whole_minute() {
        let now = clock(2026, 9, 28, 23, 52) + 30;
        // Half a minute in: 23:53 is the start, never 23:52 already gone.
        let half = every("30m", now).unwrap();
        assert_eq!(minutes(&half), [23, 53]);
        assert_eq!(half.text, "every 30m");
        assert!(
            half.entries
                .iter()
                .all(|e| e.hour.is_none() && e.day.is_none())
        );
        let two = every("2h", now).unwrap();
        assert_eq!(
            two.entries
                .iter()
                .map(|e| e.hour.unwrap())
                .collect::<Vec<_>>(),
            [1, 3, 5, 7, 9, 11, 13, 15, 17, 19, 21, 23]
        );
        assert!(two.entries.iter().all(|e| e.minute == Some(53)));
        let daily = every("1d", now).unwrap();
        assert_eq!(
            daily.entries,
            [Entry {
                hour: Some(23),
                minute: Some(53),
                ..Entry::default()
            }]
        );
        for bad in ["7m", "5h", "2d", "0m", "m", "30s", "x"] {
            assert!(
                every(bad, now).unwrap_err().starts_with("invalid_every"),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_one_off_is_a_dated_entry_within_a_year() {
        let now = clock(2026, 9, 28, 23, 52);
        let soon = after("45m", now).unwrap();
        assert_eq!(soon.text, "at 2026-09-29 00:37");
        assert_eq!(
            soon.entries,
            [Entry {
                month: Some(9),
                day: Some(29),
                hour: Some(0),
                minute: Some(37),
                weekday: None
            }]
        );
        assert_eq!(soon.at, Some(clock(2026, 9, 29, 0, 37)));
        let morning = at("2026-09-29 09:07", now).unwrap();
        assert_eq!(morning.at, Some(clock(2026, 9, 29, 9, 7)));
        assert_eq!(at("2026-09-29T09:07", now).unwrap(), morning);
        assert!(at("2026-09-28 09:00", now).unwrap_err().contains("passed"));
        assert!(
            at("2027-10-01 09:00", now)
                .unwrap_err()
                .contains("within a year")
        );
        assert!(at("2026-02-30 09:00", now).is_err());
        assert!(at("tomorrow", now).is_err());
        assert!(after("2d", now).is_err());
        // A part out of range is refused, not wrapped; nothing after the minute.
        assert!(at("2027-257-29 09:07", now).is_err());
        assert!(at("2026-10-01 09:07:99", now).is_err());
        assert!(at("2026-10-01-5 09:07", now).is_err());
        // A delay is never cut short to the start of its minute.
        let late = after("1m", now + 59).unwrap();
        assert_eq!(late.at, Some(clock(2026, 9, 28, 23, 54)));
    }

    #[test]
    fn cron_expands_to_calendar_entries() {
        let weekdays = cron("7 9 * * 1-5").unwrap();
        assert_eq!(weekdays.entries.len(), 5);
        assert_eq!(
            weekdays.entries[0],
            Entry {
                weekday: Some(1),
                hour: Some(9),
                minute: Some(7),
                ..Entry::default()
            }
        );
        assert_eq!(minutes(&cron("*/15 * * * *").unwrap()), [0, 15, 30, 45]);
        assert_eq!(minutes(&cron("5/20 * * * *").unwrap()), [5, 25, 45]);
        assert_eq!(cron("0 0 * * 7").unwrap().entries[0].weekday, Some(0));
        // Day or weekday, as cron reads both.
        let either = cron("0 12 1 * 1").unwrap();
        assert_eq!(either.entries.len(), 2);
        assert_eq!(
            (either.entries[0].day, either.entries[0].weekday),
            (Some(1), None)
        );
        assert_eq!(
            (either.entries[1].day, either.entries[1].weekday),
            (None, Some(1))
        );
        assert!(cron("* * * *").is_err());
        assert!(cron("60 * * * *").is_err());
        assert!(cron("* * * * * *").is_err());
        assert!(cron("5-1 * * * *").is_err());
        assert!(cron("* * * * *").is_ok());
        assert!(cron("0-59 0-23 * * *").unwrap_err().contains("narrow"));
        // Refused before it is built: this one would be 656,208 entries.
        assert!(
            cron("0-59 0-23 1-31 1-12 0-6")
                .unwrap_err()
                .contains("narrow")
        );
    }

    /// A definition of `name`, as `add` writes one, for tests elsewhere.
    pub(crate) fn definition_of(name: &str) -> String {
        let named = Trigger {
            name: name.into(),
            ..trigger()
        };
        let when = every("30m", clock(2026, 9, 28, 9, 7)).unwrap();
        definition(Path::new("/A/agent-app"), &named, &when, &[])
    }

    fn trigger() -> Trigger {
        Trigger {
            generation: "test-1".into(),
            not_before: None,
            name: "p.fix-login".into(),
            bot: "p.fix-login".into(),
            bot_id: 42,
            by: None,
            when: "every 30m".into(),
            at: None,
            commit: None,
            dir: None,
            gate: None,
            gate_by: None,
            gate_timeout: None,
            runs: None,
            until: None,
            file: None,
            daemon: Daemon {
                store: Some("/Users/a/.agent/state.sqlite".into()),
                socket: Some("/tmp/s".into()),
            },
            store_id: "00ab".into(),
            message: "Check the PR's CI & reviews; <fix> what's \"red\".\nThen say so.".into(),
        }
    }

    #[test]
    fn an_automation_keeps_the_daemon_s_own_socket() {
        let own = |path: &str| public(PathBuf::from(path));
        assert_eq!(own("/r/agent.sock.d/42"), PathBuf::from("/r/agent.sock"));
        for kept in ["/r/agent.sock", "/r/agent.sock.d/x", "/r/other/42", "42"] {
            assert_eq!(own(kept), PathBuf::from(kept));
        }
    }

    #[test]
    fn sonny_adds_a_one_off_with_its_own_gate() {
        let now = clock(2026, 9, 28, 9, 7);
        let asked = sonnys_args(
            "p.lead.ask-1",
            "2026-09-28 10:00",
            "'s' ask open 'b' 3 'c'",
            "Ask again",
        );
        let add = parse_add(&asked, now).unwrap();
        assert_eq!(add.name.as_deref(), Some("p.lead.ask-1"));
        assert_eq!(add.gate.as_deref(), Some("'s' ask open 'b' 3 'c'"));
        assert_eq!(add.message, "Ask again");
        assert!(add.when.at.is_some());
    }

    #[test]
    fn a_gate_runs_as_its_writer_and_one_from_before_only_when_sonny_wrote_it() {
        let gated = |gate: &str, by: Option<Writer>| Trigger {
            gate: Some(gate.into()),
            gate_by: by,
            ..trigger()
        };
        let agent = Writer::Agent("p.lead".into(), 7);
        assert_eq!(
            gated("x", Some(agent)).gate_runs_as(),
            Ok(Some(("p.lead", 7)))
        );
        assert_eq!(gated("x", Some(Writer::Person)).gate_runs_as(), Ok(None));
        assert_eq!(trigger().gate_runs_as(), Ok(None));
        // From before: whoever wrote it, it does not run, and says why.
        let unknown = gated("cd /w && ! ./quiet", None)
            .gate_runs_as()
            .unwrap_err();
        assert!(unknown.contains("added again"), "{unknown}");
        // But Sonny's own, word for word.
        let sonny = crate::skills::sonny_path().unwrap();
        let ask = format!("'{}' ask open 'p.lead' 12 'call_1'", sonny.display());
        assert_eq!(gated(&ask, None).gate_runs_as(), Ok(None));
        for other in [
            format!("{ask}; touch x"),
            format!("'{}' ask open 'p.lead' 1x 'call_1'", sonny.display()),
            format!("'{}' ask open 'p.lead' 12 'call_1'", "/w/sonny"),
            format!("'{}' ask open 'p.lead' 12 'call'1'", sonny.display()),
        ] {
            assert!(gated(&other, None).gate_runs_as().is_err(), "{other}");
        }
    }

    /// Only `fire` runs it.
    fn fired() -> When {
        When {
            text: "fire".into(),
            entries: Vec::new(),
            not_before: None,
            at: None,
            watch: None,
        }
    }

    #[test]
    fn a_definition_carries_everything_a_fire_needs() {
        let s = Trigger {
            // A message about a plist or a unit leaves the definition one.
            message: "100% sure: $HOME is \"home\" \\ not\tthere;\nThen say so. <key>ProgramArguments</key>".into(),
            ..trigger()
        };
        let when = every("30m", clock(2026, 9, 28, 23, 52)).unwrap();
        let app = Path::new("/Applications/Agent.app/Contents/MacOS/agent-app");
        let environment = [("SHELL", "/bin/zsh".to_owned())];
        let text = definition(app, &s, &when, &environment);
        let job = Job::read(&text).unwrap();
        assert_eq!(
            job.calendar,
            [
                Entry {
                    minute: Some(22),
                    ..Entry::default()
                },
                Entry {
                    minute: Some(52),
                    ..Entry::default()
                }
            ]
        );
        assert_eq!(
            job.environment,
            [("SHELL".to_owned(), "/bin/zsh".to_owned())]
        );
        assert_eq!(job.watch, None);
        assert_eq!(watched(&text), None);
        let args = program(&text).unwrap();
        assert_eq!(args[0], app.to_str().unwrap());
        assert_eq!(args[1], FIRE_FLAG);
        assert_eq!(Trigger::parse(&args[2..]).unwrap(), s);
        assert_eq!(read_job(&text).unwrap(), (s.clone(), app.to_owned()));
        assert!(runs_with(&text, &environment) && !runs_with(&text, &[]));
        let bare = definition(app, &s, &fired(), &[]);
        assert!(runs_with(&bare, &[]) && !runs_with(&bare, &environment));
        // Only an ask runs one with no times and no path.
        assert!(Job::read(&bare).unwrap().calendar.is_empty());
        let once = Trigger {
            at: Some(1_790_000_000),
            daemon: Daemon {
                store: None,
                socket: Some("/tmp/s".into()),
            },
            ..s.clone()
        };
        assert_eq!(Trigger::parse(&once.args()[1..]).unwrap(), once);
        // Everything else a trigger may carry comes back as it went.
        let full = Trigger {
            bot: "p.review".into(),
            bot_id: 9,
            by: Some(("p.lead".into(), 7)),
            when: "commit /r".into(),
            commit: Some("/r".into()),
            dir: Some("/r/sub dir".into()),
            gate: Some("test -n \"$(git status --porcelain)\" -- x".into()),
            gate_by: Some(Writer::Agent("p.lead".into(), 7)),
            runs: Some(3),
            until: Some(1_790_000_000),
            ..s.clone()
        };
        // Another adder is another automation.
        let by_other = Trigger {
            by: Some(("p.other".into(), 8)),
            ..full.clone()
        };
        assert_eq!(by_other.differs(&full), Some("by"));
        // The same gate written by another is another gate.
        let by_person = Trigger {
            gate_by: Some(Writer::Person),
            ..full.clone()
        };
        assert_eq!(Trigger::parse(&by_person.args()[1..]).unwrap(), by_person);
        assert_eq!(by_person.differs(&full), Some("if"));
        let watching = When {
            watch: Some("/r/50% done/.git/logs/HEAD".into()),
            ..fired()
        };
        let text = definition(Path::new("/A/app"), &full, &watching, &[]);
        assert_eq!(watched(&text), watching.watch);
        assert!(Job::read(&text).unwrap().calendar.is_empty());
        assert_eq!(read_job(&text).unwrap().0, full);
        // The app as it moved, and nothing else.
        let moved = with_app(&text, Path::new("/A/app"), Path::new("/new/100%/sonny"));
        assert_eq!(
            read_job(&moved).unwrap(),
            (full.clone(), PathBuf::from("/new/100%/sonny"))
        );
        assert_eq!(
            with_app(&moved, Path::new("/A/app"), Path::new("/x")),
            moved
        );
        for bad in [
            vec!["--bot", "x"],
            vec!["--bot-id", "1"],
            vec!["--bot", "x", "--bot-id", "y"],
        ] {
            let mut args: Vec<String> = s.args()[1..].to_vec();
            let at = args.iter().position(|a| a == "--bot").unwrap();
            args.drain(at..at + 4);
            args.splice(0..0, bad.iter().map(|a| a.to_string()));
            assert!(Trigger::parse(&args).is_err(), "{bad:?}");
        }
        // Not a definition: none.
        for odd in [
            "",
            "{}",
            "<plist/>",
            r#"{"program": []}"#,
            r#"{"program": ["a"], "calendar": [{"minute": 300}]}"#,
        ] {
            assert_eq!(Job::read(odd), None, "{odd}");
        }
    }

    #[test]
    fn a_path_systemd_cannot_hold_is_refused() {
        for bad in [
            "/tmp/a\nExecStartPre=/bin/true",
            "/tmp/a ",
            "/tmp/\u{7}",
            "/tmp/a\\",
        ] {
            assert!(
                file(bad).unwrap_err().starts_with("invalid_file:"),
                "{bad:?}"
            );
        }
        assert!(file("/tmp/a b/c").is_ok());
    }

    #[tokio::test]
    async fn a_save_while_its_agent_works_waits_behind_the_work_once() {
        // The daemon: an agent at work (turn 1), its messages newest first.
        let turns = std::sync::Arc::new(std::sync::Mutex::new(vec![
            json!({"message": 1, "turn": 1, "status": "running", "request_id": "r1"}),
        ]));
        let notes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (seen, noted) = (turns.clone(), notes.clone());
        let client = crate::tests::daemon_answering(move |request| {
            let mut turns = seen.lock().unwrap();
            let note = request["request_id"]
                .as_str()
                .is_some_and(|id| id.contains("_note."));
            match (request["op"].as_str(), note) {
                (Some("messages"), _) => json!({"messages": *turns}),
                (Some("submit"), true) => {
                    noted.lock().unwrap().push(request["prompt"].clone());
                    json!({"message": 1, "turn": 1})
                }
                (Some("submit"), _) => {
                    let turn = turns.len() + 1;
                    let queued = json!({"message": turn, "status": "queued",
                        "request_id": request["request_id"]});
                    turns.insert(0, queued);
                    json!({"message": turn, "status": "queued"})
                }
                _ => json!({}),
            }
        })
        .await;
        let w = World::new("busy-saves");
        std::fs::create_dir_all(&w.root).unwrap();
        let s = Trigger {
            when: "when notes.md changes".into(),
            file: Some(w.root.join("notes.md")),
            ..trigger()
        };
        w.install(&s).unwrap();
        // The first save during its turn: a turn after it, late.
        let first = deliver(&client, &w.places, &s, "notes.md changed", None).await;
        assert_eq!(
            (&first["outcome"], &first["late"]),
            (&json!("sent"), &json!(true)),
            "{first}"
        );
        // Saves while that one waits: no second turn, and nothing to tell,
        // as the turn waiting reads the file as it is then.
        let second = deliver(&client, &w.places, &s, "notes.md changed", None).await;
        assert_eq!(second["outcome"], "skipped", "{second}");
        assert_eq!(turns.lock().unwrap().len(), 2);
        assert!(notes.lock().unwrap().is_empty());
        // Once the waiting turn runs, the next save waits behind it again.
        turns.lock().unwrap()[0]["status"] = json!("running");
        // A note its `--if` sent, still waiting, is no fire of it.
        let note = format!("{}note.{}.1.2.3", sent_by(&s), s.bot_id);
        turns.lock().unwrap().insert(
            0,
            json!({"message": 9, "status": "queued", "request_id": note}),
        );
        let third = deliver(&client, &w.places, &s, "notes.md changed", None).await;
        assert_eq!(
            (&third["outcome"], &third["late"]),
            (&json!("sent"), &json!(true)),
            "{third}"
        );
    }

    /// Sonny's scheduler as triggers see it: how often it was rung, and
    /// whether it cannot run here.
    #[derive(Default)]
    struct Fake {
        rings: std::cell::Cell<usize>,
        refuse: std::cell::Cell<bool>,
    }

    impl Fake {
        fn ring(&self) -> Result<(), String> {
            self.rings.set(self.rings.get() + 1);
            match self.refuse.get() {
                true => Err("automations_unsupported: no scheduler here".into()),
                false => Ok(()),
            }
        }
    }

    struct World {
        root: PathBuf,
        places: Places,
        fake: Fake,
    }

    impl World {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!("agent-app-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            Self {
                places: Places::under(&root),
                root,
                fake: Fake::default(),
            }
        }
        fn install(&self, s: &Trigger) -> Result<Option<Trigger>, String> {
            let when = every("1d", clock(2026, 9, 28, 9, 7)).unwrap();
            install(
                &self.places,
                Path::new("/A/agent-app"),
                s,
                &when,
                &[],
                false,
                &|| self.fake.ring(),
            )
        }
        fn replace(&self, s: &Trigger) {
            let when = every("1d", clock(2026, 9, 28, 9, 7)).unwrap();
            let ring = || self.fake.ring();
            let app = Path::new("/A/agent-app");
            install(&self.places, app, s, &when, &[], true, &ring).unwrap();
        }
        fn settle(&self, s: &Trigger, outcome: Value) {
            let kept = Kept::of(&state(&self.places, s));
            settle(&self.places, s, &outcome, &kept);
        }
        fn remove(&self, name: &str) -> Result<(), String> {
            remove(&self.places, name)
        }
        /// Its definition, and its last result.
        fn state(&self, name: &str) -> (bool, bool) {
            (
                self.places.job(name).exists(),
                self.places.last(name).exists(),
            )
        }
        fn plist(&self, name: &str) -> String {
            std::fs::read_to_string(self.places.job(name)).unwrap()
        }
        fn rows(&self) -> Vec<Value> {
            list(&self.places, None)["automations"]
                .as_array()
                .unwrap()
                .clone()
        }
    }

    impl Drop for World {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn a_store_s_triggers_name_every_agent_they_are_for() {
        let w = World::new("on-store");
        let started = Trigger {
            name: "p.digest".into(),
            bot: "p.digest".into(),
            bot_id: 8,
            by: Some(("p.lead".into(), 7)),
            ..trigger()
        };
        let elsewhere = Trigger {
            name: "q.other".into(),
            store_id: "another-store".into(),
            ..trigger()
        };
        for t in [&trigger(), &started, &elsewhere] {
            w.install(t).unwrap();
        }
        let found = on_store(&w.places, "00ab");
        let named: Vec<(&str, &[String])> = found
            .iter()
            .map(|(row, bots)| (row["name"].as_str().unwrap(), bots.as_slice()))
            .collect();
        assert_eq!(
            named,
            [
                ("p.digest", &["p.digest".into(), "p.lead".into()][..]),
                ("p.fix-login", &["p.fix-login".into()][..]),
            ]
        );
        assert_eq!(found[1].0["when"], "every 30m");
        assert_eq!(found[0].0["by"], "p.lead");
    }

    #[test]
    fn a_trigger_made_by_its_store_file_s_identity_names_its_lineage_instead() {
        let w = World::new("restamp");
        let elsewhere = Trigger {
            name: "q.other".into(),
            store_id: "another-store".into(),
            ..trigger()
        };
        for t in [&trigger(), &elsewhere] {
            w.install(t).unwrap();
        }
        restamp(&w.places, "00ab", "0123456789abcdef");
        let mut ids: Vec<(String, String)> = triggers(&w.places)
            .into_iter()
            .map(|(t, _)| (t.name, t.store_id))
            .collect();
        ids.sort();
        assert_eq!(
            ids,
            [
                ("p.fix-login".into(), "0123456789abcdef".into()),
                ("q.other".into(), "another-store".into())
            ]
        );
        // Again it changes nothing.
        let text = w.plist("p.fix-login");
        restamp(&w.places, "00ab", "0123456789abcdef");
        assert_eq!(w.plist("p.fix-login"), text);
    }

    fn once() -> Trigger {
        Trigger {
            name: "p.once".into(),
            when: "in 2h".into(),
            at: Some(1_790_000_000),
            ..trigger()
        }
    }

    #[test]
    fn a_row_says_ahead_when_an_agents_if_cannot_run() {
        let dir = std::env::temp_dir().join(format!("if-agent-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let agent = dir.join("agent");
        std::fs::write(&agent, "").unwrap();
        let gone = dir.join("gone");
        // A Sonny with no path to it: only the definition's AGENT_BIN is looked at.
        let job = |agent: Option<&Path>| Job {
            program: vec!["/nowhere/sonny".into()],
            environment: (agent.into_iter())
                .map(|agent| ("AGENT_BIN".to_owned(), agent.display().to_string()))
                .collect(),
            calendar: Vec::new(),
            watch: None,
            generation: None,
        };
        let said = |t: &Trigger, job: &Job| {
            let mut row = json!({});
            t.say_gate_cannot_run(job, &mut row);
            row["if_cannot_run"].clone()
        };
        let gated = Trigger {
            gate: Some("test -f ready".into()),
            gate_by: Some(Writer::Agent("p.fix".into(), 7)),
            ..trigger()
        };
        assert_eq!(said(&gated, &job(Some(&agent))), Value::Null);
        assert_eq!(
            said(&gated, &job(Some(&gone))),
            json!(format!(
                "--if: Agent's binary was not found at {}",
                gone.display()
            ))
        );
        assert_eq!(
            said(&gated, &job(None)),
            json!(
                "--if: Agent's binary was not found: no AGENT_BIN, and no path to this Sonny to look beside"
            )
        );
        // The person's runs as them, and none at all runs nothing.
        let persons = Trigger {
            gate_by: Some(Writer::Person),
            ..gated.clone()
        };
        assert_eq!(said(&persons, &job(None)), Value::Null);
        assert_eq!(said(&trigger(), &job(None)), Value::Null);
        // One added before Sonny recorded whose it is does not run at all.
        let unowned = Trigger {
            gate_by: None,
            ..gated.clone()
        };
        let cannot = said(&unowned, &job(Some(&agent)));
        assert!(
            cannot
                .as_str()
                .unwrap()
                .starts_with("--if: added before Sonny 0.9.0"),
            "{cannot}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_agent_acts_only_on_the_definition_its_parts_were_asked_about() {
        let w = World::new("reviewed");
        let s = trigger();
        let of = |generation: Option<&str>| Reviewed {
            name: s.name.clone(),
            generation: generation.map(str::to_owned),
        };
        let changed =
            |refused: String| assert!(refused.starts_with("automation_changed"), "{refused}");
        let ring = || w.fake.ring();
        // None there when it was asked about: one added since is not it.
        w.install(&s).unwrap();
        changed(fire_as(&w.places, &s.name, &ring, Some(&of(None))).unwrap_err());
        // Replaced since: neither run nor removed, nor replaced again.
        let replacement = Trigger {
            generation: "test-2".into(),
            message: "Something else.".into(),
            ..s.clone()
        };
        w.replace(&replacement);
        let asked = of(Some(&s.generation));
        changed(fire_as(&w.places, &s.name, &ring, Some(&asked)).unwrap_err());
        changed(remove_as(&w.places, &s.name, Some(&asked)).unwrap_err());
        let when = every("1d", clock(2026, 9, 28, 9, 7)).unwrap();
        let app = Path::new("/A/agent-app");
        let again = install_as(&w.places, app, &s, &when, &[], true, &ring, Some(&asked));
        changed(again.unwrap_err());
        assert_eq!(w.rows()[0]["message"], "Something else.");
        // Another name's review says nothing of this one; its own does.
        let other = Reviewed {
            name: "other".into(),
            generation: None,
        };
        fire_as(&w.places, &s.name, &ring, Some(&other)).unwrap();
        remove_as(&w.places, &s.name, Some(&of(Some("test-2")))).unwrap();
        assert!(!w.state(&s.name).0);
        std::fs::remove_dir_all(&w.root).ok();
    }

    #[test]
    fn add_again_is_the_same_trigger_and_rm_removes_it() {
        let w = World::new("add");
        let s = trigger();
        assert_eq!(w.install(&s).unwrap(), None);
        // The same again changes nothing and says it was there; its result stays.
        record_last(
            &w.places,
            &s,
            &json!({"outcome": "skipped"}),
            &Kept::default(),
        )
        .unwrap();
        let rings = w.fake.rings.get();
        let again = Trigger {
            generation: "test-2".into(),
            not_before: Some(1),
            ..s.clone()
        };
        assert_eq!(w.install(&again).unwrap(), Some(s.clone()));
        assert_eq!(w.fake.rings.get(), rings);
        assert_eq!(w.rows()[0]["last"]["outcome"], "skipped");
        // Added again with another environment, its fires run with that one,
        // at the times it had, though `--every` counts from now.
        let calendar = Job::read(&w.plist(&s.name)).unwrap().calendar;
        let when = every("1d", clock(2026, 9, 28, 11, 42)).unwrap();
        assert_ne!(when.entries, calendar);
        let path = [("PATH", "/opt/new/bin".to_owned())];
        let add = |environment: &[(&str, String)]| {
            install(
                &w.places,
                Path::new("/A/agent-app"),
                &again,
                &when,
                environment,
                false,
                &|| w.fake.ring(),
            )
        };
        assert_eq!(add(&path).unwrap(), Some(s.clone()));
        let job = Job::read(&w.plist(&s.name)).unwrap();
        assert_eq!(
            job.environment,
            [("PATH".to_owned(), "/opt/new/bin".to_owned())]
        );
        assert_eq!(job.calendar, calendar);
        assert_eq!(w.fake.rings.get(), rings + 1);
        assert_eq!(add(&path).unwrap(), Some(s.clone()));
        assert_eq!(w.fake.rings.get(), rings + 1);
        assert_eq!(add(&[]).unwrap(), Some(s.clone()));
        assert!(Job::read(&w.plist(&s.name)).unwrap().environment.is_empty());
        assert_eq!(w.rows()[0]["last"]["outcome"], "skipped");
        // Another under its name is refused, naming what differs.
        let other = Trigger {
            message: "something else".into(),
            ..s.clone()
        };
        let refused = w.install(&other).unwrap_err();
        assert_eq!(
            error_json(&refused),
            json!({"error": "automation_exists", "field": "message",
                "detail": "p.fix-login is an automation with another message; pass --replace, remove it first, or pass another --name"})
        );
        let to_another = Trigger {
            bot: "p.other".into(),
            bot_id: 43,
            ..s.clone()
        };
        assert!(
            w.install(&to_another)
                .unwrap_err()
                .starts_with("automation_exists: bot:")
        );
        assert_eq!(
            w.plist(&s.name),
            definition(
                Path::new("/A/agent-app"),
                &s,
                &every("1d", clock(2026, 9, 28, 9, 7)).unwrap(),
                &[]
            )
        );
        // A name differing only in case would share its files on macOS.
        let cased = Trigger {
            name: "P.Fix-Login".into(),
            ..trigger()
        };
        let taken = w.install(&cased).unwrap_err();
        assert!(
            taken.starts_with("name_taken: P.Fix-Login: automation p.fix-login"),
            "{taken}"
        );
        // Nor does `remove` of that other case reach it, even where the folder would alias it.
        assert!(
            w.remove("P.Fix-Login")
                .unwrap_err()
                .starts_with("automation_not_found")
        );
        // A move of Sonny is written into every trigger.
        refresh_with(&w.places, Path::new("/B/agent-app"), None);
        assert_eq!(triggers(&w.places)[0].1.program[0], "/B/agent-app");
        assert_eq!(triggers(&w.places)[0].0, s);
        let text = w.plist(&s.name);
        refresh_with(&w.places, Path::new("/B/agent-app"), None);
        assert_eq!(w.plist(&s.name), text, "an unmoved app changes nothing");
        // Where Agent is goes into every trigger's environment, for its
        // fires to find it, written again only when it moved; Agent not
        // found leaves the one there.
        let agent = |w: &World| {
            let job = triggers(&w.places).remove(0).1;
            (job.program[0].clone(), job.environment)
        };
        let at = |path: &str| vec![("AGENT_BIN".to_owned(), path.to_owned())];
        refresh_with(&w.places, Path::new("/B/agent-app"), Some("/B/agent"));
        assert_eq!(agent(&w), ("/B/agent-app".into(), at("/B/agent")));
        let text = w.plist(&s.name);
        refresh_with(&w.places, Path::new("/B/agent-app"), Some("/B/agent"));
        assert_eq!(w.plist(&s.name), text, "an unmoved agent changes nothing");
        refresh_with(&w.places, Path::new("/C/agent-app"), Some("/C/agent"));
        assert_eq!(agent(&w), ("/C/agent-app".into(), at("/C/agent")));
        refresh_with(&w.places, Path::new("/C/agent-app"), None);
        assert_eq!(agent(&w), ("/C/agent-app".into(), at("/C/agent")));
        w.remove(&s.name).unwrap();
        assert_eq!(w.rows(), Vec::<Value>::new());
        assert_eq!(w.state(&s.name), (false, false));
        let bad = Trigger {
            name: "../x".into(),
            ..trigger()
        };
        assert!(w.install(&bad).is_err());
    }

    #[test]
    fn oversized_definitions_are_refused_before_installing_a_trigger() {
        let w = World::new("record-limit");
        let broad = cron("0-7 0-7 1-4 1-4 *").unwrap();
        // Escaped, a control character is six bytes.
        let s = Trigger {
            when: broad.text.clone(),
            message: "\u{1}".repeat(MAX_MESSAGE),
            ..trigger()
        };
        let app = Path::new("/A/agent-app");
        assert!(definition(app, &s, &broad, &[]).len() as u64 > MAX_RECORD);
        let refused = install(&w.places, app, &s, &broad, &[], false, &|| w.fake.ring());
        assert!(refused.unwrap_err().starts_with("invalid_automation:"));
        assert_eq!(w.state(&s.name), (false, false));
        assert_eq!(w.fake.rings.get(), 0);
        // A large readable one still lists and follows an app move. The
        // limit is serialized bytes, not message bytes.
        let when = cron("0-7 0-7 1-2 1-4 *").unwrap();
        let kept = Trigger {
            when: when.text.clone(),
            ..s.clone()
        };
        install(&w.places, app, &kept, &when, &[], false, &|| w.fake.ring()).unwrap();
        let text = w.plist(&s.name);
        assert!(text.len() as u64 > MAX_RECORD * 3 / 4);
        assert!(text.len() as u64 <= MAX_RECORD);
        assert_eq!(w.rows()[0]["message"], kept.message);
        refresh(&w.places, Path::new("/B/agent-app"));
        assert_eq!(
            read_job(&w.plist(&s.name)).unwrap().1,
            Path::new("/B/agent-app")
        );
    }

    #[test]
    fn an_agent_s_list_holds_only_the_automations_it_has_a_part_in() {
        let w = World::new("scoped");
        std::fs::create_dir_all(&w.places.jobs).unwrap();
        // p.lead is id 1 and q.lead id 2, in store 00ab.
        // Each wakes its agent; `added` ones, p.watch (id 9), added by another.
        let mine = |name: &str, (bot, bot_id, by): (&str, i64, Option<(String, i64)>)| Trigger {
            name: name.into(),
            bot: bot.into(),
            bot_id,
            by,
            ..trigger()
        };
        let bot = |name: &'static str, id: i64| (name, id, None);
        let start = |by: &str, id: i64| ("p.watch", 9, Some((by.to_owned(), id)));
        let write = |t: &Trigger| {
            std::fs::write(
                w.places.job(&t.name),
                definition(Path::new("/A/app"), t, &fired(), &[]),
            )
            .unwrap()
        };
        for t in [
            mine("a-messages-it", bot("p.lead", 1)),
            mine("c-it-started", start("p.lead", 1)),
            mine("d-another-s", bot("q.lead", 2)),
            mine("e-another-s-start", start("q.lead", 2)),
            // An earlier p.lead, deleted since: its name, another id.
            mine("f-a-predecessor-s", bot("p.lead", 5)),
            // Another store's p.lead, id 1 there, sharing this HOME.
            Trigger {
                store_id: "77cd".into(),
                ..mine("g-another-store-s", bot("p.lead", 1))
            },
        ] {
            write(&t);
        }
        let caller = |id: i64| Caller {
            id: Some(id),
            store: Some("00ab".into()),
        };
        let names = |listed: Value| -> Vec<String> {
            (listed["automations"].as_array().unwrap().iter())
                .map(|row| row["name"].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(
            names(list_of(&w.places, &caller(1), 0)),
            ["a-messages-it", "c-it-started"]
        );
        assert_eq!(
            names(list_of(&w.places, &caller(2), 0)),
            ["d-another-s", "e-another-s-start"]
        );
        assert!(names(list_of(&w.places, &caller(3), 0)).is_empty());
        // No id or no store to match is no one's.
        assert!(names(list_of(&w.places, &Caller::default(), 0)).is_empty());
        let unknown = Caller {
            store: None,
            ..caller(1)
        };
        assert!(names(list_of(&w.places, &unknown, 0)).is_empty());
        assert!(own(&w.places, "f-a-predecessor-s", &caller(1)).is_none());
        assert!(own(&w.places, "g-another-store-s", &caller(1)).is_none());
        // The person's list holds every one.
        assert_eq!(names(list(&w.places, None)).len(), 6);
        // One that ended is told by the ids its last row kept.
        let ended = mine("h-ended", start("p.lead", 1));
        write_row(
            &w.places,
            &ended,
            &json!({"outcome": "ok"}),
            &Kept::default(),
        )
        .unwrap();
        assert!(own(&w.places, "h-ended", &caller(1)).is_some());
        assert!(own(&w.places, "h-ended", &caller(5)).is_none());
        // A page fills with the asker's own past others' names, as many
        // as their lines fit, and from goes on where next says.
        for i in 0..1500 {
            write(&mine(&format!("z-{i:04}"), bot("p.lead", 1)));
        }
        let page = list_of(&w.places, &caller(2), 0);
        assert_eq!(names(page.clone()), ["d-another-s", "e-another-s-start"]);
        assert!(page.get("next").is_none(), "{page}");
        let first = list_of(&w.places, &caller(1), 0);
        let shown = names(first.clone()).len();
        assert!((100..1503).contains(&shown), "{shown}");
        assert_eq!(
            (&first["next"], &first["of"]),
            (&json!(shown), &json!(1503))
        );
        let lines: usize = (first["automations"].as_array().unwrap().iter())
            .map(|row| index(row).to_string().len() + 1)
            .sum();
        assert!(lines <= crate::served::PAGE_BYTES, "{lines}");
        let mut seen = names(first);
        let mut from = shown;
        while from < 1503 {
            let page = list_of(&w.places, &caller(1), from);
            seen.extend(names(page.clone()));
            from = page["next"].as_u64().map_or(1503, |next| next as usize);
        }
        let mut sorted = seen.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!((seen.len(), sorted), (1503, seen));
        // Past the end, nothing.
        assert!(names(list_of(&w.places, &caller(1), 1503)).is_empty());
    }

    /// Sixty automations of one lead, each with a message as agents write
    /// them and a last run that sent a turn, one failed. The world they
    /// are in, and the lead, as it asks.
    fn sixty(tag: &str) -> (World, Caller) {
        let w = World::new(tag);
        std::fs::create_dir_all(&w.places.jobs).unwrap();
        for n in 0..60 {
            let t = Trigger {
                name: format!("watch-{n:02}"),
                bot: "p.lead".into(),
                bot_id: 1,
                when: ["every 30m", "every 1h", "cron 0 9 * * 1-5"][n % 3].into(),
                message: format!(
                    "Check PR #{n}'s CI and reviews. If CI is red, read the failing job's log and fix what \
                     broke in a task of its own; if a reviewer asked for changes, make them and reply on \
                     the thread. Stop when the PR is merged or closed, and remove this automation then. \
                     Say nothing when nothing changed since the last run."
                ),
                ..trigger()
            };
            std::fs::write(
                w.places.job(&t.name),
                definition(Path::new("/A/app"), &t, &fired(), &[]),
            )
            .unwrap();
            let last = match n {
                7 => {
                    json!({"outcome": "failed", "detail": "bot_busy: p.lead's turn ran past the run's wait"})
                }
                _ => {
                    json!({"outcome": "sent", "turn": 100 + n, "handle": format!("p.lead/{}", 100 + n)})
                }
            };
            let kept = Kept {
                sent: 3,
                ..Kept::default()
            };
            record_last(&w.places, &t, &last, &kept).unwrap();
        }
        let caller = Caller {
            id: Some(1),
            store: Some("00ab".into()),
        };
        (w, caller)
    }

    /// A call with nothing lists one line each, a fifth or less of what
    /// it listed when it gave each row whole; read gives one whole.
    #[test]
    fn a_listing_is_one_line_each_and_read_gives_one_whole() {
        let (w, caller) = sixty("sixty-bare");
        let page = list_of(&w.places, &caller, 0);
        let rows = page["automations"].as_array().unwrap().clone();
        assert_eq!(rows.len(), 60);
        assert!(page.get("next").is_none(), "{page}");
        // What a call with nothing answered before: every row whole, as
        // many as 64, with where the next page started.
        let before = json!({"automations": rows, "next_after": null})
            .to_string()
            .len();
        let mut shown = page.clone();
        indexed(&mut shown, 0);
        let lines: Vec<Value> = shown["automations"].as_array().unwrap().clone();
        let after = shown.to_string().len();
        eprintln!("60 automations, a call with nothing: {before} characters before, {after} now");
        assert!(after * 5 <= before, "{after} of {before}");
        let line = &lines[0];
        assert_eq!(line["name"], "watch-00");
        assert_eq!(line["when"], "every 30m");
        assert_eq!(line["agent"], "p.lead");
        assert!(line["last"].as_str().unwrap().ends_with(" sent"), "{line}");
        assert!(line.get("message").is_none(), "{line}");
        let failed = &lines[7];
        assert!(
            failed["last"].as_str().unwrap().ends_with(" failed"),
            "{failed}"
        );
        assert_eq!(
            failed["problem"],
            "bot_busy: p.lead's turn ran past the run's wait"
        );
        // How the turn its last run sent ended, once the tool host says.
        let mut ended = rows[1].clone();
        ended["last"]["turn_status"] = json!("failed");
        ended["last"]["turn_error"] = json!("login expired");
        let line = index(&ended);
        assert!(
            line["last"]
                .as_str()
                .unwrap()
                .ends_with(" sent, turn failed"),
            "{line}"
        );
        assert_eq!(line["problem"], "login expired");
        // What the tool host adds once the page is chosen (how each one's
        // last turn ended) still fits: the rest goes to next.
        let ended: Vec<Value> = (0..400)
            .map(|n| {
                let mut row = rows[n % 60].clone();
                row["name"] = json!(format!("w-{n:03}"));
                row["last"]["turn_status"] = json!("interrupted");
                row["last"]["turn_error"] = json!("x".repeat(400));
                row
            })
            .collect();
        let mut ended = json!({"automations": ended, "next": 450, "of": 1000});
        indexed(&mut ended, 50);
        assert!(
            ended.to_string().len() <= crate::served::PAGE_BYTES + 64,
            "{}",
            ended.to_string().len()
        );
        let kept = ended["automations"].as_array().unwrap().len();
        assert!((1..400).contains(&kept), "{kept}");
        assert_eq!(
            (&ended["next"], &ended["of"]),
            (&json!(50 + kept), &json!(1000))
        );
        // An if that fails keeps the last run, and is the problem.
        let mut broken = rows[2].clone();
        broken["checked"] = json!({"gate": "failed", "detail": "gh: not logged in"});
        let line = index(&broken);
        assert!(line["last"].as_str().unwrap().ends_with(" sent"), "{line}");
        assert_eq!(line["problem"], "its if failed: gh: not logged in");
        // A run that failed, then a check: both shown. The failure stays
        // the problem until a run sends, as a check sends nothing; one
        // that failed is the problem first.
        let run_ms = 1_765_000_000_000u64;
        let mut failed = rows[7].clone();
        failed["last"]["fired_ms"] = json!(run_ms);
        let busy = "bot_busy: p.lead's turn ran past the run's wait";
        for (gate, problem) in [
            ("no", busy),
            ("go", busy),
            ("failed", "its if could not check"),
        ] {
            failed["checked"] = json!({"checked_ms": run_ms + 60_000, "gate": gate});
            let line = index(&failed);
            assert!(
                line["last"].as_str().unwrap().ends_with(" failed"),
                "{line}"
            );
            let checked = line["checked"].as_str().unwrap();
            assert!(checked.ends_with(&format!(" {gate}")), "{line}");
            assert_eq!(line["problem"], problem, "{line}");
        }
        // Read gives it whole, its message too.
        let whole = own(&w.places, "watch-03", &caller).unwrap();
        assert!(
            whole["message"]
                .as_str()
                .unwrap()
                .starts_with("Check PR #3")
        );
        assert_eq!(whole, rows[3]);
    }

    #[test]
    fn pages_bound_messages_and_keep_results_with_their_generation() {
        let w = World::new("pages");
        let s = trigger();
        w.install(&s).unwrap();
        let sent = Kept {
            sent: 1,
            ..Kept::default()
        };
        record_last(&w.places, &s, &json!({"outcome": "sent", "turn": 7}), &sent).unwrap();
        assert_eq!(
            (&w.rows()[0]["last"]["turn"], &w.rows()[0]["sent"]),
            (&json!(7), &json!(1))
        );
        // Another of its name made since (a `remove`, then an `add`) does not
        // take its result; the first one put back sees it again.
        let changed = Trigger {
            generation: "test-next".into(),
            ..s.clone()
        };
        std::fs::write(
            w.places.job(&s.name),
            definition(Path::new("/A/app"), &changed, &fired(), &[]),
        )
        .unwrap();
        assert!(w.rows()[0]["last"].is_null());
        assert_eq!(w.rows()[0]["sent"], 0);
        std::fs::write(
            w.places.job(&s.name),
            definition(Path::new("/A/app"), &s, &fired(), &[]),
        )
        .unwrap();
        assert_eq!(w.rows()[0]["last"]["turn"], 7);
        for i in 0..PAGE_SIZE + 2 {
            let item = Trigger {
                name: format!("task-{i:03}"),
                message: "x".repeat(MAX_MESSAGE),
                ..s.clone()
            };
            std::fs::write(
                w.places.job(&item.name),
                definition(Path::new("/A/app"), &item, &fired(), &[]),
            )
            .unwrap();
        }
        let first = list(&w.places, None);
        assert_eq!(first["automations"].as_array().unwrap().len(), PAGE_SIZE);
        let second = list(&w.places, first["next_after"].as_str());
        assert_eq!(second["automations"].as_array().unwrap().len(), 3);
        assert!(second["next_after"].is_null());
        let before = first["next_after"].as_str().unwrap();
        assert!(
            second["automations"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["name"].as_str().unwrap() > before)
        );
        // One row by name, past the first page too; none for a name not there.
        assert_eq!(
            one(&w.places, "task-065").unwrap(),
            second["automations"][2]
        );
        assert!(one(&w.places, "task-999").is_none());
        assert!(one(&w.places, "../x").is_none());
    }

    #[test]
    fn recurring_triggers_wait_a_full_interval_before_the_first_fire() {
        let now = clock(2026, 9, 28, 23, 52) + 30;
        for (value, seconds) in [("30m", 1800), ("2h", 7200), ("1d", 86400)] {
            let when = every(value, now).unwrap();
            assert_eq!(when.not_before, Some(now + 30 + seconds));
            let s = Trigger {
                not_before: when.not_before,
                ..trigger()
            };
            assert_eq!(
                Trigger::parse(&s.args()[1..]).unwrap().not_before,
                when.not_before
            );
        }
    }

    #[test]
    fn the_sky_reads_each_trigger_s_next_two_times_on_its_own_store() {
        let w = World::new("upcoming");
        let now = clock(2026, 9, 28, 9, 7) + 30;
        // Every 30m, made a minute ago: first at 09:36, then 10:06.
        let every = Trigger {
            not_before: Some(clock(2026, 9, 28, 9, 36)),
            ..trigger()
        };
        let soon = Trigger {
            name: "p.soon".into(),
            when: "in 2h".into(),
            at: Some(now + 7200),
            ..trigger()
        };
        let gone = Trigger {
            name: "p.gone".into(),
            at: Some(now - 60),
            ..soon.clone()
        };
        let watch = Trigger {
            name: "p.watch".into(),
            when: "file /a/b".into(),
            ..trigger()
        };
        let other = Trigger {
            name: "p.other".into(),
            store_id: "ffee".into(),
            ..trigger()
        };
        for t in [&every, &soon, &gone, &watch, &other] {
            w.install(t).unwrap();
        }
        let found = upcoming(&w.places, "00ab", now);
        let times: Vec<(&str, Option<i64>, Option<i64>)> = (found.iter())
            .map(|u| (u.name.as_str(), u.next, u.then))
            .collect();
        assert_eq!(
            times,
            [
                (
                    "p.fix-login",
                    Some(clock(2026, 9, 28, 9, 36)),
                    Some(clock(2026, 9, 28, 10, 6))
                ),
                ("p.soon", Some(now + 7200), None),
                ("p.gone", None, None),
                ("p.watch", None, None),
            ]
        );
        assert_eq!(
            (found[0].bot.as_str(), found[0].when.as_str()),
            ("p.fix-login", "every 30m")
        );
    }

    #[test]
    fn a_definition_with_a_flag_automations_no_longer_take_is_a_problem_until_removed() {
        let w = World::new("gone-flags");
        std::fs::create_dir_all(&w.places.jobs).unwrap();
        for (name, flags) in [
            (
                "p.answers",
                &["--reply-to", "p.lead", "--reply-to-id", "3"][..],
            ),
            ("p.dry", &["--shadow", "1"][..]),
        ] {
            let t = Trigger {
                name: name.into(),
                ..trigger()
            };
            let text = definition(Path::new("/A/app"), &t, &fired(), &[]);
            let old = with_program(&text, |program| {
                let at = program.iter().position(|arg| arg == "--").unwrap();
                for (i, flag) in flags.iter().enumerate() {
                    program.insert(at + i, json!(flag));
                }
            })
            .unwrap();
            std::fs::write(w.places.job(name), old).unwrap();
            // Listed, naming the flag, and never fired: no trigger reads it.
            let row = w.rows().into_iter().find(|r| r["name"] == name).unwrap();
            assert_eq!(
                row["problem"],
                format!("invalid_automation: {}", flags[0]),
                "{row}"
            );
            assert!(triggers(&w.places).iter().all(|(t, _)| t.name != name));
            w.remove(name).unwrap();
            assert_eq!(w.state(name), (false, false));
        }
    }

    #[test]
    fn an_old_definition_is_a_problem_row_on_its_agents_list_and_its_adders() {
        let w = World::new("old-flags");
        std::fs::create_dir_all(&w.places.jobs).unwrap();
        // As an earlier Sonny wrote them: a run that started its agent
        // fresh, added by p.lead (id 1), and one that capped each turn of
        // the agent it wakes (id 42).
        let write = |name: &str, flags: &[&str]| {
            let t = Trigger {
                name: name.into(),
                ..trigger()
            };
            let text = definition(Path::new("/A/app"), &t, &fired(), &[]);
            let old = with_program(&text, |program| {
                let at = program.iter().position(|arg| arg == "--bot").unwrap();
                program.drain(at..at + 4);
                for (i, flag) in flags.iter().enumerate() {
                    program.insert(at + i, json!(flag));
                }
            })
            .unwrap();
            std::fs::write(w.places.job(name), old).unwrap();
        };
        write(
            "p.digest",
            &[
                "--start", "p.digest", "--model", "m", "--by", "p.lead", "--by-id", "1", "--fresh",
                "1",
            ],
        );
        write(
            "p.watch",
            &[
                "--bot",
                "p.fix-login",
                "--bot-id",
                "42",
                "--turn-budget-tokens",
                "9000",
            ],
        );
        let caller = |id: i64, store: &str| Caller {
            id: Some(id),
            store: Some(store.into()),
        };
        let digest = own(&w.places, "p.digest", &caller(1, "00ab")).unwrap();
        assert_eq!(digest["problem"], "invalid_automation: --start", "{digest}");
        let watch = own(&w.places, "p.watch", &caller(42, "00ab")).unwrap();
        assert_eq!(watch["problem"], "invalid_automation: --turn-budget-tokens");
        assert!(own(&w.places, "p.watch", &caller(1, "00ab")).is_none());
        assert!(
            own(&w.places, "p.watch", &caller(42, "ffff")).is_none(),
            "another store's"
        );
        let listed = list_of(&w.places, &caller(42, "00ab"), 0);
        assert_eq!(listed["automations"][0]["name"], "p.watch", "{listed}");
        // No trigger reads them: none fires.
        assert!(triggers(&w.places).is_empty());
    }

    #[test]
    fn an_old_definition_that_started_its_agent_messages_that_agent_after_the_upgrade() {
        let w = World::new("start-gone");
        std::fs::create_dir_all(&w.places.jobs).unwrap();
        let write = |name: &str, flags: &[&str], kept: Value| {
            let t = Trigger {
                name: name.into(),
                ..trigger()
            };
            let text = definition(Path::new("/A/app"), &t, &fired(), &[]);
            let old = with_program(&text, |program| {
                let at = program.iter().position(|arg| arg == "--bot").unwrap();
                program.drain(at..at + 4);
                for (i, flag) in flags.iter().enumerate() {
                    program.insert(at + i, json!(flag));
                }
            })
            .unwrap();
            std::fs::write(w.places.job(name), old).unwrap();
            if !kept.is_null() {
                std::fs::write(w.places.last(name), kept.to_string()).unwrap();
            }
        };
        let by = ["--by", "p.lead", "--by-id", "1"];
        let start = |name: &'static str, fresh: bool| {
            let mut flags = vec!["--start", name, "--model", "m", "--speed", "fast"];
            flags.extend(by);
            if fresh {
                flags.extend(["--fresh", "1"]);
            }
            flags
        };
        // Started its agent at its first fire, as every fire after messaged.
        write(
            "p.watch",
            &start("p.watch", false),
            json!({"generation": "test-1", "sent": 3, "started_id": 9}),
        );
        // Started one of its own each run: its latest run's.
        write(
            "p.digest",
            &start("p.digest", true),
            json!({"generation": "test-1", "run": {"next": 4,
                "finished": {"n": 3, "bot": "p.digest-3", "id": 12}}}),
        );
        // Not fired yet, or what was kept is an earlier one's of its name.
        write("p.never", &start("p.never", false), Value::Null);
        write(
            "p.earlier",
            &start("p.earlier", false),
            json!({"generation": "test-0", "started_id": 5}),
        );
        // Each turn of the agent it wakes capped, its message a template.
        let mut capped = vec!["--bot", "p.fix", "--bot-id", "42", "--live", "1"];
        capped.extend(["--turn-budget-tokens", "9000", "--budget-counts", "work"]);
        write("p.capped", &capped, Value::Null);
        assert!(to_agents(&w.places));
        let read: HashMap<String, Trigger> = (triggers(&w.places).into_iter())
            .map(|(t, _)| (t.name.clone(), t))
            .collect();
        let target = |name: &str| {
            let t = &read[name];
            (t.bot.as_str(), t.bot_id, t.by.clone())
        };
        let lead = Some(("p.lead".to_owned(), 1));
        assert_eq!(target("p.watch"), ("p.watch", 9, lead.clone()));
        assert_eq!(target("p.digest"), ("p.digest-3", 12, lead));
        assert_eq!(target("p.capped"), ("p.fix", 42, None));
        assert_eq!(read["p.watch"].generation, "test-1");
        assert_eq!(Kept::of(&state(&w.places, &read["p.watch"])).sent, 3);
        // With no agent to message, each stays as it was, its row naming
        // the flag.
        assert_eq!(read.len(), 3, "{:?}", read.keys());
        let rows = w.rows();
        for name in ["p.never", "p.earlier"] {
            let row = rows.iter().find(|r| r["name"] == name).unwrap();
            assert_eq!(row["problem"], "invalid_automation: --start", "{row}");
        }
        // What it wrote, an earlier Sonny reads too: only flags it takes.
        let text = std::fs::read_to_string(w.places.job("p.watch")).unwrap();
        let program = program(&text).unwrap();
        assert!(
            !program
                .iter()
                .any(|arg| ["--model", "--speed", "--start"].contains(&arg.as_str()))
        );
    }

    #[test]
    fn a_time_its_check_said_no_to_is_one_of_its_runs() {
        let w = World::new("ticks");
        let s = Trigger {
            runs: Some(2),
            gate: Some("false".into()),
            gate_by: Some(Writer::Person),
            dir: Some(w.root.clone()),
            daemon: fake_daemon(&w.root).daemon,
            ..trigger()
        };
        w.install(&s).unwrap();
        fire(&w.places, &s, None);
        assert_eq!(w.state(&s.name), (true, true));
        assert_eq!(Kept::of(&state(&w.places, &s)).ticks, 1);
        // Its second time is its last, though it sent nothing.
        fire(&w.places, &s, None);
        assert!(!w.state(&s.name).0);
    }

    #[test]
    fn a_wake_cut_short_after_its_send_counts_its_tick_when_it_sends_again() {
        use std::io::{BufRead, Write};
        let w = World::new("wake-again");
        std::fs::create_dir_all(&w.root).unwrap();
        let socket = w.root.join("agent.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let submits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = submits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let stream = stream.unwrap();
                let mut write = stream.try_clone().unwrap();
                let ready = json!({"event": "ready", "protocol": agent_client::PROTOCOL,
                    "store": {"lineage": "00ab"}});
                writeln!(write, "{ready}").unwrap();
                for line in std::io::BufReader::new(stream).lines() {
                    let asked: Value = serde_json::from_str(&line.unwrap()).unwrap();
                    let result = match asked["op"].as_str() {
                        Some("submit") => {
                            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            json!({"message": 7, "status": "running"})
                        }
                        _ => json!({"messages": []}),
                    };
                    writeln!(write, "{}", json!({"id": asked["id"], "result": result})).unwrap();
                }
            }
        });
        let s = Trigger {
            runs: Some(1),
            daemon: Daemon {
                store: None,
                socket: Some(socket),
            },
            ..trigger()
        };
        w.install(&s).unwrap();
        // A wake whose fire kept its send and was cut short before it
        // settled: its tick went with it.
        let taking = w.places.taking(&s.name);
        std::fs::create_dir_all(&taking).unwrap();
        let ask = Asked::at(&w.places, &s.name, taking.join("wake.1"));
        let sent = json!({"store_id": s.store_id, "generation": s.generation,
            "submit": {"bot": s.bot, "bot_id": s.bot_id, "request_id": "r-1",
                "prompt": "x", "delivery": "queue", "origin": ORIGIN}});
        std::fs::write(&ask.path, sent.to_string()).unwrap();
        fire(&w.places, &s, Some(&ask));
        assert_eq!(submits.load(std::sync::atomic::Ordering::SeqCst), 1);
        // Sent again, its one run is counted, and it ends.
        assert!(!w.state(&s.name).0);
        let _ = std::fs::remove_dir_all(&w.root);
    }

    /// A daemon at `root`'s `agent.sock`, greeting with its `protocol`.
    /// It counts each submit it reads (`submits`) and keeps the request
    /// ids it took (`taken`), each once, as a daemon takes a request.
    /// While `root` holds `down` it closes each connection at once, and
    /// while it holds `cut` it takes a submit and closes the connection
    /// without answering.
    struct FakeDaemon {
        protocol: std::sync::Arc<std::sync::atomic::AtomicU64>,
        submits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        taken: std::sync::Arc<std::sync::Mutex<std::collections::BTreeSet<String>>>,
        daemon: Daemon,
    }

    fn fake_daemon(root: &Path) -> FakeDaemon {
        use std::io::{BufRead, Write};
        use std::sync::atomic::Ordering::SeqCst;
        std::fs::create_dir_all(root).unwrap();
        let socket = root.join("agent.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let fake = FakeDaemon {
            protocol: std::sync::Arc::new(agent_client::PROTOCOL.into()),
            submits: std::sync::Arc::default(),
            taken: std::sync::Arc::default(),
            daemon: Daemon {
                store: None,
                socket: Some(socket),
            },
        };
        let (speaks, seen, taken) = (
            fake.protocol.clone(),
            fake.submits.clone(),
            fake.taken.clone(),
        );
        let root = root.to_owned();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let stream = stream.unwrap();
                if root.join("down").exists() {
                    continue;
                }
                let mut write = stream.try_clone().unwrap();
                let ready = json!({"event": "ready", "protocol": speaks.load(SeqCst),
                    "pid": 7, "store": {"lineage": "00ab"}});
                writeln!(write, "{ready}").unwrap();
                for line in std::io::BufReader::new(stream).lines() {
                    let Ok(line) = line else { break };
                    let asked: Value = serde_json::from_str(&line).unwrap();
                    let result = match asked["op"].as_str() {
                        Some("submit") => {
                            seen.fetch_add(1, SeqCst);
                            let id = asked["request_id"].as_str().unwrap_or_default();
                            taken.lock().unwrap().insert(id.to_owned());
                            if root.join("cut").exists() {
                                break;
                            }
                            json!({"message": 7, "status": "running"})
                        }
                        _ => json!({"messages": []}),
                    };
                    writeln!(write, "{}", json!({"id": asked["id"], "result": result})).unwrap();
                }
            }
        });
        fake
    }

    /// The next fire of `s`, as the scheduler runs it: for the ask it takes.
    fn fire_next(places: &Places, s: &Trigger) -> Option<Asked> {
        let asked = take_ask(places, s).unwrap();
        fire(places, s, asked.as_ref());
        if let Some(asked) = &asked {
            done_with(asked).unwrap();
        }
        asked
    }

    #[test]
    fn a_fire_that_meets_a_newer_daemon_runs_again_once_and_records_nothing() {
        use std::sync::atomic::Ordering::SeqCst;
        let w = World::new("newer-daemon");
        // The protocol the daemon greets with, and the turns it took.
        let FakeDaemon {
            protocol,
            submits,
            daemon,
            ..
        } = fake_daemon(&w.root);
        protocol.store(agent_client::PROTOCOL + 1, SeqCst);
        let s = Trigger {
            daemon,
            ..trigger()
        };
        w.install(&s).unwrap();
        let queued = || queued(&w.places, &s);
        let fire_next = || fire_next(&w.places, &s);
        // Its time came while Sonny was upgraded under it: no run, no row,
        // and a wake in its queue, which the scheduler starts a fire for.
        fire_next();
        assert_eq!(submits.load(SeqCst), 0);
        assert_eq!(w.state(&s.name), (true, false));
        let again = queued();
        assert!(
            again.len() == 1 && again[0].starts_with("again.wake."),
            "{again:?}"
        );
        // A `fire NAME` the new Sonny runs first sends, its row written.
        protocol.store(agent_client::PROTOCOL, SeqCst);
        let (first, _) = ask(&w.places, &s.name, Ask::Fire).unwrap();
        assert_eq!(fire_next().unwrap().name(), first);
        assert_eq!(submits.load(SeqCst), 1);
        let row = &w.rows()[0];
        assert_eq!(
            (&row["sent"], &row["ticks"]),
            (&json!(1), &json!(0)),
            "{row}"
        );
        // Run again, it sends, and adds its tick to the row as it is now.
        let asked = fire_next().unwrap();
        assert_eq!((asked.again, asked.kind), (true, Ask::Wake));
        assert_eq!(submits.load(SeqCst), 2);
        let row = &w.rows()[0];
        assert_eq!(row["last"]["outcome"], "sent", "{row}");
        assert_eq!(
            (&row["sent"], &row["ticks"]),
            (&json!(2), &json!(1)),
            "{row}"
        );
        assert!(queued().is_empty());
        // Run again only once: one that meets a newer daemon again fails.
        protocol.store(agent_client::PROTOCOL + 1, SeqCst);
        fire_next();
        assert_eq!(queued().len(), 1);
        fire_next();
        let row = &w.rows()[0];
        assert_eq!(row["last"]["outcome"], "failed", "{row}");
        assert!(queued().is_empty());
        // A `fire NAME` keeps its ask through it: the same ask, its result
        // where that `fire` waits for it.
        let (file, _) = ask(&w.places, &s.name, Ask::Fire).unwrap();
        fire_next();
        assert_eq!(queued(), [format!("{AGAIN}{file}")]);
        assert!(!w.places.taking(&s.name).join(&file).exists());
        protocol.store(agent_client::PROTOCOL, SeqCst);
        let asked = fire_next().unwrap();
        assert_eq!((asked.name(), asked.kind), (file.clone(), Ask::Fire));
        assert_eq!(submits.load(SeqCst), 3);
        assert_eq!(w.rows()[0]["last"]["ask"], file);
        let receipt = std::fs::read(w.places.receipt(&s.name, &file)).unwrap();
        let receipt: Value = serde_json::from_slice(&receipt).unwrap();
        assert_eq!(receipt["outcome"], "sent", "{receipt}");
        // An older daemon is no upgrade under it: the fire fails as before.
        protocol.store(agent_client::PROTOCOL - 1, SeqCst);
        fire_next();
        let row = &w.rows()[0];
        assert_eq!(row["last"]["outcome"], "failed", "{row}");
        let detail = row["last"]["detail"].as_str().unwrap();
        assert!(detail.starts_with("daemon_protocol_mismatch: "), "{detail}");
        assert!(row["last"].get("newer_daemon").is_none(), "{row}");
        assert!(queued().is_empty());
        let _ = std::fs::remove_dir_all(&w.root);
    }

    /// The asks in `s`'s queue, by name.
    fn queued(places: &Places, s: &Trigger) -> Vec<String> {
        let mut files: Vec<String> = std::fs::read_dir(places.asks(&s.name))
            .map(|dir| {
                dir.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        files.sort();
        files
    }

    #[test]
    fn a_fire_whose_daemon_goes_away_under_its_send_sends_it_again_once_it_answers() {
        use std::sync::atomic::Ordering::SeqCst;
        let w = World::new("lost-send");
        let fake = fake_daemon(&w.root);
        let (cut, down) = (w.root.join("cut"), w.root.join("down"));
        let s = Trigger {
            daemon: fake.daemon.clone(),
            ..trigger()
        };
        w.install(&s).unwrap();
        let fire_next = || fire_next(&w.places, &s);
        let taken = || fake.taken.lock().unwrap().len();
        // Its time came as the daemon took its send and went away before
        // it answered: no row, and a wake in its queue.
        std::fs::write(&cut, "").unwrap();
        fire_next();
        assert_eq!((fake.submits.load(SeqCst), taken()), (1, 1));
        assert_eq!(w.state(&s.name), (true, false));
        let again = queued(&w.places, &s);
        assert!(
            again.len() == 1 && again[0].starts_with("again.wake."),
            "{again:?}"
        );
        // Run again while the daemon does not answer: back in its queue,
        // nothing recorded, nothing sent.
        std::fs::remove_file(&cut).unwrap();
        std::fs::write(&down, "").unwrap();
        assert!(fire_next().unwrap().again);
        assert_eq!(queued(&w.places, &s), again);
        assert_eq!(fake.submits.load(SeqCst), 1);
        assert_eq!(w.state(&s.name), (true, false));
        // Back: the same request goes again, which the daemon takes once,
        // and the row counts one send and the one tick it was.
        std::fs::remove_file(&down).unwrap();
        fire_next();
        assert_eq!((fake.submits.load(SeqCst), taken()), (2, 1));
        let row = &w.rows()[0];
        assert_eq!(row["last"]["outcome"], "sent", "{row}");
        assert_eq!((&row["sent"], &row["ticks"]), (&json!(1), &json!(1)));
        assert!(queued(&w.places, &s).is_empty());
        // A `fire NAME` keeps its ask through it: the same ask, its result
        // where that `fire` waits for it.
        std::fs::write(&cut, "").unwrap();
        let (file, _) = ask(&w.places, &s.name, Ask::Fire).unwrap();
        fire_next();
        assert_eq!(queued(&w.places, &s), [format!("{AGAIN}{file}")]);
        std::fs::remove_file(&cut).unwrap();
        assert_eq!(fire_next().unwrap().name(), file);
        assert_eq!((fake.submits.load(SeqCst), taken()), (4, 2));
        let receipt = std::fs::read(w.places.receipt(&s.name, &file)).unwrap();
        let receipt: Value = serde_json::from_slice(&receipt).unwrap();
        assert_eq!(receipt["outcome"], "sent", "{receipt}");
        let row = &w.rows()[0];
        assert_eq!((&row["sent"], &row["ticks"]), (&json!(2), &json!(1)));
        let _ = std::fs::remove_dir_all(&w.root);
    }

    #[test]
    fn a_one_off_whose_if_runs_before_its_daemon_answers_checks_again_once_it_does() {
        use std::sync::atomic::Ordering::SeqCst;
        let w = World::new("not-ready");
        let fake = fake_daemon(&w.root);
        let down = w.root.join("down");
        // An `--if` that keeps its runs, under which the daemon goes away
        // the first time it runs.
        let s = Trigger {
            at: Some(now() - 60),
            gate: Some("echo >> runs; test -e twice || { touch twice down; exit 2; }".into()),
            gate_by: Some(Writer::Person),
            dir: Some(w.root.clone()),
            daemon: fake.daemon.clone(),
            ..once()
        };
        w.install(&s).unwrap();
        let runs =
            || std::fs::read_to_string(w.root.join("runs")).map_or(0, |runs| runs.lines().count());
        let not_yet = || {
            assert_eq!(fake.submits.load(SeqCst), 0);
            assert_eq!(w.state(&s.name), (true, false));
            let again = queued(&w.places, &s);
            assert!(
                again.len() == 1 && again[0].starts_with("again.wake."),
                "{again:?}"
            );
        };
        // Its time came before the daemon answered: its `--if` waits for it.
        std::fs::write(&down, "").unwrap();
        fire_next(&w.places, &s);
        assert_eq!(runs(), 0);
        not_yet();
        // It ran once the daemon answered, and could not say as the daemon
        // went away: not yet, nothing recorded or told.
        std::fs::remove_file(&down).unwrap();
        fire_next(&w.places, &s);
        assert_eq!(runs(), 1);
        not_yet();
        // The daemon back, it checks again, says go, and sends.
        std::fs::remove_file(&down).unwrap();
        fire_next(&w.places, &s);
        assert_eq!((runs(), fake.submits.load(SeqCst)), (2, 1));
        assert_eq!(w.state(&s.name), (false, true));
        let row = &w.rows()[0];
        assert_eq!(row["last"]["outcome"], "sent", "{row}");
        assert_eq!(row["checked"]["gate"], "go", "{row}");
        let _ = std::fs::remove_dir_all(&w.root);
    }

    #[test]
    fn a_fire_run_again_after_a_newer_daemon_keeps_its_if_s_yes_and_only_sends() {
        use std::sync::atomic::Ordering::SeqCst;
        let w = World::new("newer-daemon-if");
        let FakeDaemon {
            protocol,
            submits,
            daemon,
            ..
        } = fake_daemon(&w.root);
        protocol.store(agent_client::PROTOCOL + 1, SeqCst);
        // An `--if` that keeps what it saw: yes the first time, no after.
        let s = Trigger {
            gate: Some("test ! -e seen && touch seen".into()),
            gate_by: Some(Writer::Person),
            dir: Some(w.root.clone()),
            daemon,
            ..trigger()
        };
        w.install(&s).unwrap();
        fire_next(&w.places, &s);
        assert!(w.root.join("seen").exists());
        assert_eq!((submits.load(SeqCst), w.state(&s.name)), (0, (true, false)));
        // Run again as the new Sonny: it sends on that yes, its check not
        // asked again, and its row keeps the check and the tick it was.
        protocol.store(agent_client::PROTOCOL, SeqCst);
        let asked = fire_next(&w.places, &s).unwrap();
        assert!(asked.again);
        assert_eq!(submits.load(SeqCst), 1);
        let row = &w.rows()[0];
        assert_eq!(row["last"]["outcome"], "sent", "{row}");
        assert_eq!(row["checked"]["gate"], "go", "{row}");
        assert_eq!(row["ticks"], 1, "{row}");
        let prompt = submits.load(SeqCst);
        // Its next time asks its check, which says no now.
        fire_next(&w.places, &s);
        assert_eq!(submits.load(SeqCst), prompt);
        assert_eq!(w.rows()[0]["checked"]["gate"], "no");
        let _ = std::fs::remove_dir_all(&w.root);
    }

    #[test]
    fn creating_leaves_a_trigger_whole_or_nothing() {
        let w = World::new("create");
        let s = trigger();
        // A scheduler that cannot run here leaves nothing.
        w.fake.refuse.set(true);
        assert!(
            w.install(&s)
                .unwrap_err()
                .starts_with("automations_unsupported")
        );
        assert_eq!(w.state(&s.name), (false, false));
        w.fake.refuse.set(false);
        w.install(&s).unwrap();
        assert_eq!(w.state(&s.name), (true, false));
        // A definition there that cannot be read is not replaced.
        let odd = Trigger {
            name: "p.odd".into(),
            ..trigger()
        };
        std::fs::create_dir_all(w.places.job(&odd.name).join("x")).unwrap();
        let rings = w.fake.rings.get();
        assert!(w.install(&odd).is_err());
        assert_eq!(w.fake.rings.get(), rings);
        // It is listed, saying why.
        let row = w.rows().into_iter().find(|r| r["name"] == "p.odd").unwrap();
        assert!(row["problem"].as_str().unwrap().starts_with("unreadable"));
        std::fs::remove_dir_all(w.places.job(&odd.name)).unwrap();
        std::fs::write(w.places.job(&odd.name), "not a definition").unwrap();
        assert!(
            w.install(&odd)
                .unwrap_err()
                .starts_with("automation_exists: definition:")
        );
        std::fs::remove_file(w.places.job(&odd.name)).unwrap();
        // Nor may a name differing only in case take an ended one's result.
        record_last(
            &w.places,
            &once(),
            &json!({"outcome": "failed"}),
            &Kept::default(),
        )
        .unwrap();
        let cased = Trigger {
            name: "P.Once".into(),
            ..trigger()
        };
        assert!(w.install(&cased).unwrap_err().starts_with("name_taken"));
        w.install(&odd).unwrap();
        assert_eq!(w.state(&odd.name), (true, false));
    }

    #[test]
    fn a_one_off_its_check_said_no_to_leaves_nothing() {
        let w = World::new("declined");
        let one = once();
        // As an ask's deadline finds the ask answered.
        w.install(&one).unwrap();
        w.settle(
            &one,
            json!({"outcome": "declined", "detail": "--if: exit status: 1"}),
        );
        assert_eq!(w.state(&one.name), (false, false));
        assert!(!w.places.asks(&one.name).exists());
        // One that did not deliver still says why.
        w.install(&one).unwrap();
        w.settle(&one, json!({"outcome": "skipped", "detail": "bot_busy"}));
        assert_eq!(w.state(&one.name), (false, true));
        // A repeating one its check said no to goes on, its row kept.
        let s = trigger();
        w.install(&s).unwrap();
        w.settle(&s, json!({"outcome": "declined"}));
        assert_eq!(w.state(&s.name), (true, true));
    }

    #[test]
    fn rows_an_earlier_sonny_kept_of_one_offs_said_no_to_go() {
        let w = World::new("declined-kept");
        let one = once();
        // As Sonny before kept it: the row stays, the definition gone.
        w.install(&one).unwrap();
        record_last(
            &w.places,
            &one,
            &json!({"outcome": "declined", "detail": "--if: exit status: 1"}),
            &Kept::default(),
        )
        .unwrap();
        std::fs::remove_file(w.places.job(&one.name)).unwrap();
        let none = HashMap::new();
        // Another daemon's is not this one's to remove.
        assert_eq!(forget_done(&w.places, "ffff", &none), 0);
        assert_eq!(forget_done(&w.places, "00ab", &none), 1);
        assert_eq!(w.state(&one.name), (false, false));
        // Found among rows already read, a row gone since is no error.
        let rows = on_store(&w.places, "00ab");
        assert_eq!(forget_among(&w.places, "00ab", &none, &rows), 0);
    }

    #[test]
    fn a_fire_ends_only_the_trigger_it_ran_for() {
        let w = World::new("fire");
        let one = once();
        // Delivered: its row stays until its turn is known to have ended,
        // and stays when that turn failed.
        w.install(&one).unwrap();
        let handle = "p.fix-login/2";
        w.settle(
            &one,
            json!({"outcome": "sent", "turn": 2, "handle": handle}),
        );
        assert_eq!(w.state(&one.name), (false, true));
        let ended = |status: &str| HashMap::from([(handle.to_owned(), json!({"status": status}))]);
        assert_eq!(forget_done(&w.places, "00ab", &ended("failed")), 0);
        // Another daemon's turn of that handle is not its.
        forget_done(&w.places, "ffff", &ended("completed"));
        assert_eq!(w.state(&one.name), (false, true));
        // Not while another holds the lock: it waits for a later turn.
        let held = Lock::take(&w.places).unwrap();
        assert_eq!(forget_done(&w.places, "00ab", &ended("completed")), 0);
        drop(held);
        // One that completed leaves nothing. A process another test forks
        // shares the lock's descriptor until it execs, so the lock can stay
        // taken a moment after the drop; like the window, try again.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut gone = forget_done(&w.places, "00ab", &ended("completed"));
        while gone == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
            gone = forget_done(&w.places, "00ab", &ended("completed"));
        }
        assert_eq!(gone, 1);
        assert_eq!(w.state(&one.name), (false, false));
        // One a running turn took in is as done.
        w.install(&one).unwrap();
        w.settle(
            &one,
            json!({"outcome": "sent", "turn": 2, "handle": handle}),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut gone = forget_done(&w.places, "00ab", &ended("taken"));
        while gone == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
            gone = forget_done(&w.places, "00ab", &ended("taken"));
        }
        assert_eq!(gone, 1);
        assert_eq!(w.state(&one.name), (false, false));
        // Not delivered: it ends, and its row says why until it is removed.
        w.install(&one).unwrap();
        w.settle(
            &one,
            json!({"outcome": "failed", "detail": "daemon_unavailable"}),
        );
        assert_eq!(w.state(&one.name), (false, true));
        let listed = w.rows();
        assert_eq!(listed.len(), 1);
        assert_eq!(
            (&listed[0]["ended"], &listed[0]["last"]["outcome"]),
            (&json!(true), &json!("failed"))
        );
        assert_eq!(listed[0]["message"], one.message);
        w.remove(&one.name).unwrap();
        assert_eq!(w.rows(), Vec::<Value>::new());
        // Replaced while its message went out: the new one is left alone.
        w.install(&one).unwrap();
        let replacement = Trigger {
            message: "a new reminder".into(),
            ..once()
        };
        w.remove(&one.name).unwrap();
        w.install(&replacement).unwrap();
        w.settle(&one, json!({"outcome": "sent", "turn": 3}));
        assert_eq!(w.state(&one.name), (true, false));
        assert_eq!(triggers(&w.places)[0].0, replacement);
        // Its own end keeps what it did on its row.
        w.settle(&replacement, json!({"outcome": "sent", "turn": 4}));
        assert_eq!(w.state(&one.name), (false, true));
        assert_eq!(w.rows()[0]["last"]["turn"], 4);
        // A definition removed while its fire ran: what is left of it goes,
        // and its fire records nothing over the result there was.
        w.install(&replacement).unwrap();
        std::fs::remove_file(w.places.job(&one.name)).unwrap();
        w.settle(&replacement, json!({"outcome": "missed"}));
        assert_eq!(w.state(&one.name), (false, true));
        assert!(!w.places.asks(&one.name).exists());
        assert_eq!(w.rows()[0]["last"]["turn"], 4);
        w.remove(&one.name).unwrap();
        // A repeating one ends only when its agent is gone, keeping why.
        let s = trigger();
        w.install(&s).unwrap();
        w.settle(&s, json!({"outcome": "skipped"}));
        assert_eq!(w.state(&s.name), (true, true));
        w.settle(&s, json!({"outcome": "gone", "detail": "bot_not_found"}));
        assert_eq!(w.state(&s.name), (false, true));
    }

    #[test]
    fn runs_end_a_trigger_once_its_time_came_that_many_times_whatever_each_did() {
        let w = World::new("runs");
        let s = Trigger {
            runs: Some(2),
            ..trigger()
        };
        w.install(&s).unwrap();
        // Its first time came and its agent was busy: a run all the same.
        let first = Kept {
            ticks: 1,
            ..Kept::default()
        };
        settle(&w.places, &s, &json!({"outcome": "skipped"}), &first);
        assert_eq!(w.state(&s.name), (true, true));
        assert_eq!(Kept::of(&state(&w.places, &s)), first);
        // Its second sent, and it is over.
        let second = Kept {
            ticks: 2,
            ..Kept::of(&state(&w.places, &s))
        };
        settle(
            &w.places,
            &s,
            &json!({"outcome": "sent", "turn": 5}),
            &second,
        );
        assert_eq!(w.state(&s.name), (false, true));
        let row = &w.rows()[0];
        assert_eq!((&row["ticks"], &row["sent"]), (&json!(2), &json!(1)));
        assert!(second.ran_out(&s) && !first.ran_out(&s));
    }

    #[test]
    fn fire_asks_the_scheduler_to_run_the_fire_and_its_fire_knows() {
        let w = World::new("fire-now");
        let s = trigger();
        assert!(
            fire_now(&w.places, &s.name, &|| w.fake.ring())
                .unwrap_err()
                .starts_with("automation_not_found")
        );
        w.install(&s).unwrap();
        let asks = w.places.asks(&s.name);
        assert!(asks.is_dir() && w.places.taking(&s.name).is_dir());
        let take = |places: &Places| {
            let asked = take_ask(places, &s).unwrap()?;
            done_with(&asked).unwrap();
            Some(asked.kind)
        };
        assert_eq!(take(&w.places), None, "a fire for its time");
        // Each ask is one fire, oldest first; the scheduler runs it again
        // while any is left, rung for each.
        let rings = w.fake.rings.get();
        for _ in 0..2 {
            let file = fire_now(&w.places, &s.name, &|| w.fake.ring()).unwrap();
            assert!(asks.join(file).exists());
        }
        assert_eq!(w.fake.rings.get(), rings + 2);
        ask(&w.places, &s.name, Ask::Wake).unwrap();
        assert_eq!(std::fs::read_dir(&asks).unwrap().count(), 3);
        assert_eq!(take(&w.places), Some(Ask::Fire));
        assert_eq!(take(&w.places), Some(Ask::Fire));
        assert_eq!(take(&w.places), Some(Ask::Wake));
        assert_eq!(take(&w.places), None);
        // One a fire took and did not finish with is the next fire's.
        fire_now(&w.places, &s.name, &|| w.fake.ring()).unwrap();
        let cut = take_ask(&w.places, &s).unwrap().unwrap();
        assert_eq!(std::fs::read_dir(&asks).unwrap().count(), 0);
        assert_eq!(take_ask(&w.places, &s).unwrap().unwrap().path, cut.path);
        done_with(&cut).unwrap();
        // Whatever is in the queue goes out of it, a folder too.
        std::fs::create_dir_all(asks.join("x/y")).unwrap();
        assert_eq!(take(&w.places), Some(Ask::Fire));
        assert_eq!(std::fs::read_dir(&asks).unwrap().count(), 0);
        // Nothing half written is ever in the queue.
        let beside = std::fs::read_dir(&w.places.state)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
            .filter(|e| e.file_name() != ".lock")
            .count();
        assert_eq!(beside, 0);
        // A trigger that goes takes its asks with it.
        fire_now(&w.places, &s.name, &|| w.fake.ring()).unwrap();
        w.remove(&s.name).unwrap();
        assert!(!asks.exists());
    }

    #[test]
    fn fire_says_what_came_of_its_own_ask() {
        let w = World::new("fire-came");
        let s = trigger();
        w.install(&s).unwrap();
        let wait = |file: &str| super::fired(&w.places, &s.name, file, Duration::ZERO);
        // launchd has not run the job yet.
        let first = fire_now(&w.places, &s.name, &|| w.fake.ring()).unwrap();
        assert_eq!(
            wait(&first),
            json!({"name": s.name, "ran": true, "pending": true})
        );
        // Sent, its answer still on its way to `--reply-to`, or the trigger
        // it ended gone: its receipt says, once.
        let sent = json!({"outcome": "sent", "turn": 7, "handle": "p.fix-login/7"});
        let receipt = w.places.receipt(&s.name, &first);
        std::fs::write(&receipt, sent.to_string()).unwrap();
        assert_eq!(
            wait(&first),
            json!({"name": s.name, "ran": true, "outcome": "sent", "turn": 7,
                "handle": "p.fix-login/7"})
        );
        assert!(!receipt.exists());
        let ending = fire_now(&w.places, &s.name, &|| w.fake.ring()).unwrap();
        std::fs::write(w.places.receipt(&s.name, &ending), sent.to_string()).unwrap();
        w.remove(&s.name).unwrap();
        assert_eq!(wait(&ending)["handle"], "p.fix-login/7");
        w.install(&s).unwrap();
        // Settled: the row says, for this ask and no other.
        let second = fire_now(&w.places, &s.name, &|| w.fake.ring()).unwrap();
        w.settle(
            &s,
            json!({"outcome": "skipped", "detail": "bot_busy", "ask": second}),
        );
        assert_eq!(
            wait(&second),
            json!({"name": s.name, "ran": true, "outcome": "skipped", "detail": "bot_busy"})
        );
        assert_eq!(wait("another")["pending"], true);
        // Two settled before the first one's `fire` looked: each finds its own.
        let (one, two) = (
            fire_now(&w.places, &s.name, &|| w.fake.ring()).unwrap(),
            fire_now(&w.places, &s.name, &|| w.fake.ring()).unwrap(),
        );
        w.settle(
            &s,
            json!({"outcome": "skipped", "detail": "bot_busy", "ask": one}),
        );
        w.settle(
            &s,
            json!({"outcome": "failed", "detail": "down", "ask": two}),
        );
        assert_eq!(wait(&one)["outcome"], "skipped");
        assert_eq!(wait(&two)["outcome"], "failed");
        // Its `--if` said no: nothing went, and the row's check says why.
        let third = fire_now(&w.places, &s.name, &|| w.fake.ring()).unwrap();
        let kept = Kept {
            checked: json!({"checked_ms": 1, "gate": "no", "detail": "--if: exit status: 1",
                "ask": third}),
            ..Kept::of(&state(&w.places, &s))
        };
        noted(&w.places, &s, &kept);
        assert_eq!(
            wait(&third),
            json!({"name": s.name, "ran": true, "outcome": "declined",
                "detail": "--if: exit status: 1"})
        );
    }

    #[test]
    fn a_gate_that_says_no_shows_on_the_row_and_keeps_the_last_result() {
        let w = World::new("gate-noted");
        let s = trigger();
        w.install(&s).unwrap();
        w.settle(&s, json!({"outcome": "sent", "turn": 5}));
        let kept = Kept {
            checked: json!({"checked_ms": 1000, "gate": "no", "detail": "--if: exit status: 1"}),
            ..Kept::of(&state(&w.places, &s))
        };
        noted(&w.places, &s, &kept);
        let row = &w.rows()[0];
        assert_eq!(
            (&row["last"]["outcome"], &row["sent"]),
            (&json!("sent"), &json!(1))
        );
        assert_eq!(row["checked"]["gate"], "no");
        // Another trigger under the name since: its row is not this one's.
        let other = Trigger {
            generation: "test-2".into(),
            ..s.clone()
        };
        std::fs::remove_file(w.places.job(&s.name)).unwrap();
        w.install(&other).unwrap();
        noted(&w.places, &s, &kept);
        assert!(w.rows()[0]["checked"].is_null());
    }

    #[test]
    fn replace_keeps_what_the_trigger_did() {
        let w = World::new("replace");
        let s = Trigger {
            commit: Some("/repo".into()),
            ..trigger()
        };
        w.install(&s).unwrap();
        let seen = Seen {
            head: Some("abc".into()),
            at: Some(3),
        };
        let kept = Kept {
            ticks: 1,
            seen: seen.clone(),
            ..Kept::default()
        };
        settle(&w.places, &s, &json!({"outcome": "sent", "turn": 5}), &kept);
        let other = Trigger {
            generation: "test-2".into(),
            message: "something else".into(),
            ..s.clone()
        };
        let when = every("1d", clock(2026, 9, 28, 9, 7)).unwrap();
        let app = Path::new("/A/agent-app");
        let add = |t: &Trigger, replace| {
            install(&w.places, app, t, &when, &[], replace, &|| w.fake.ring())
        };
        assert!(
            add(&other, false)
                .unwrap_err()
                .starts_with("automation_exists")
        );
        assert!(keeps_seen(&w.places, &other), "a commit since is news");
        assert_eq!(add(&other, true).unwrap(), None);
        assert!(w.plist(&s.name).contains("something else"));
        let row = &w.rows()[0];
        assert_eq!(row["generation"], "test-2");
        assert_eq!(row["message"], "something else");
        assert_eq!(row["last"]["outcome"], "sent");
        assert_eq!(row["sent"], 0, "its count starts again");
        assert_eq!(row["ticks"], 0, "and its runs");
        assert_eq!(Kept::of(&state(&w.places, &other)).seen, seen);
        // Another repository is not where the last one was.
        let moved = Trigger {
            generation: "test-3".into(),
            commit: Some("/elsewhere".into()),
            ..other.clone()
        };
        assert!(!keeps_seen(&w.places, &moved));
        add(&moved, true).unwrap();
        assert_eq!(Kept::of(&state(&w.places, &moved)).seen, Seen::default());
        assert_eq!(w.rows()[0]["last"]["outcome"], "sent");
    }

    #[test]
    fn a_replace_whose_row_cannot_be_written_puts_the_old_trigger_back() {
        let w = World::new("replace-unwritten");
        let s = trigger();
        w.install(&s).unwrap();
        // A row nothing can be written over.
        let row = w.places.last(&s.name);
        let _ = std::fs::remove_file(&row);
        std::fs::create_dir_all(row.join("x")).unwrap();
        let other = Trigger {
            generation: "test-2".into(),
            message: "something else".into(),
            ..s.clone()
        };
        let when = every("1d", clock(2026, 9, 28, 9, 7)).unwrap();
        let replaced = install(
            &w.places,
            Path::new("/A/agent-app"),
            &other,
            &when,
            &[],
            true,
            &|| w.fake.ring(),
        );
        assert!(replaced.is_err());
        let back = read_job(&w.plist(&s.name)).unwrap().0;
        assert_eq!(back, s);
    }

    #[test]
    fn a_queue_a_fire_cannot_take_from_stops_its_trigger() {
        let w = World::new("stuck-asks");
        let s = trigger();
        w.install(&s).unwrap();
        // A taking folder that is a file: nothing can be moved into it.
        std::fs::remove_dir(w.places.taking(&s.name)).unwrap();
        std::fs::write(w.places.taking(&s.name), "").unwrap();
        fire_now(&w.places, &s.name, &|| w.fake.ring()).unwrap();
        let stuck = take_ask(&w.places, &s).unwrap_err();
        assert!(stuck.starts_with("asks_stuck:"), "{stuck}");
        stops(&w.places, &s, stuck);
        assert_eq!(w.state(&s.name), (false, true));
        let row = &w.rows()[0];
        assert_eq!(row["last"]["outcome"], "failed");
        assert!(
            row["last"]["detail"]
                .as_str()
                .unwrap()
                .starts_with("asks_stuck:")
        );
        // Its job gone, its failure is still its store's to show, and no
        // other's.
        let kept = on_store(&w.places, &s.store_id);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].0["ended"], true);
        assert_eq!(kept[0].0["last"]["outcome"], "failed");
        assert_eq!(kept[0].1, std::slice::from_ref(&s.bot));
        assert!(on_store(&w.places, "another-store").is_empty());
        // One another agent added stays the adder's too.
        let added = Trigger {
            name: "digest".into(),
            bot: "digest".into(),
            bot_id: 8,
            by: Some(("p.lead".into(), 7)),
            ..trigger()
        };
        w.install(&added).unwrap();
        stops(&w.places, &added, "asks_stuck: no".into());
        let kept = on_store(&w.places, &s.store_id);
        let digest = kept
            .iter()
            .find(|(row, _)| row["name"] == "digest")
            .unwrap();
        assert_eq!(digest.1, ["digest".to_owned(), "p.lead".to_owned()]);
    }

    #[test]
    fn an_answer_is_the_turns_text_else_its_error_else_nothing() {
        assert_eq!(answer(&json!({"text": "done", "error": null})), "done");
        assert_eq!(answer(&json!({"text": "", "error": null})), "");
        assert_eq!(answer(&json!({"text": ""})), "");
        assert_eq!(
            answer(&json!({"text": "", "error": "rate limited"})),
            "rate limited"
        );
        assert_eq!(answer(&json!({"error": {"code": "x"}})), r#"{"code":"x"}"#);
    }

    #[test]
    fn a_gate_says_go_with_zero_no_with_one_and_could_not_check_with_anything_else() {
        let none = Daemon {
            store: None,
            socket: None,
        };
        let gate = |command: &str, dir: Option<&Path>| {
            super::gate(command, None, dir, &none, GATE_TIMEOUT)
        };
        assert_eq!(gate("true", None), Ok(Ok(())));
        // It asks its trigger's daemon.
        let daemon = Daemon {
            store: Some("/s/state.sqlite".into()),
            socket: None,
        };
        let on = "test \"$AGENT_STORE\" = /s/state.sqlite && test -z \"$AGENT_SOCKET\"";
        assert_eq!(
            super::gate(on, None, None, &daemon, GATE_TIMEOUT),
            Ok(Ok(()))
        );
        assert_eq!(gate("exit 1", None), Ok(Err("--if: exit status: 1".into())));
        assert_eq!(gate("false", None), Ok(Err("--if: exit status: 1".into())));
        // Any other end is no answer, not a no: a status past 1, a command
        // that is not there, a crash, with the end of what it wrote.
        assert_eq!(gate("exit 3", None), Err("--if: exit status: 3".into()));
        let missing = gate("no-such-gate-here --flag", None).unwrap_err();
        assert!(missing.starts_with("--if: exit status: 127: "), "{missing}");
        assert!(missing.contains("no-such-gate-here"), "{missing}");
        let killed = gate("kill -9 $$", None).unwrap_err();
        assert!(killed.contains("signal: 9"), "{killed}");
        // What it said is its end, kept short, whatever it wrote before.
        let said = gate(
            "yes early | head -c 200000 >&2; echo late >&2; exit 2",
            None,
        )
        .unwrap_err();
        assert!(said.starts_with("--if: exit status: 2: "), "{said}");
        assert!(said.ends_with("late"), "{said}");
        assert!(said.len() < GATE_SAID + 40, "{}", said.len());
        // Its stderr is not read past the gate: something it started that
        // left its group and holds stderr open does not hold the check.
        let started = std::time::Instant::now();
        // (`setsid(1)` is Linux's; Python's `os.setsid` is on macOS too.)
        let leave = "python3 -c 'import os, time; os.setsid(); time.sleep(5)'";
        let left = gate(&format!("{leave} & echo gone >&2; exit 2"), None).unwrap_err();
        assert!(left.ends_with("gone"), "{left}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
        // One that cannot run says nothing: that is no answer, not a no.
        assert!(gate("true", Some(Path::new("/nonexistent/agent-gate"))).is_err());
        // What it started in the background ends with it.
        let pid = std::env::temp_dir().join(format!("agent-app-gate-{}", std::process::id()));
        let command = format!("sleep 30 & echo $! > {}", pid.display());
        assert_eq!(gate(&command, None), Ok(Ok(())));
        let pid: libc::pid_t = std::fs::read_to_string(&pid)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));
        // SAFETY: signal 0 only asks whether the process is there.
        let alive = unsafe { libc::kill(pid, 0) } == 0
            && std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .map_or(true, |stat| !stat.contains(") Z "));
        assert!(!alive, "the gate's background sleep outlived it");
        let dir = std::env::temp_dir();
        assert!(
            gate(
                "test \"$(pwd -P)\" = \"$(cd \"$0\" && pwd -P)\"",
                Some(&dir)
            )
            .unwrap()
            .is_err()
        );
        assert!(
            gate(
                &format!(
                    "cd {} && test \"$(pwd -P)\" = \"$(cd {} && pwd -P)\"",
                    dir.display(),
                    dir.display()
                ),
                Some(&dir)
            ) == Ok(Ok(()))
        );
    }

    #[test]
    fn a_file_trigger_cannot_watch_the_triggers_own_folder() {
        let w = World::new("own-state");
        std::fs::create_dir_all(&w.places.state).unwrap();
        for own in [
            w.places.state.clone(),
            w.places.last("p.x"),
            w.root.join(".agent/Automations/p.x.json"),
            w.root.join(".agent/./automations/new/file"),
        ] {
            let refused = watches_itself(&w.places, None, &own).unwrap_err();
            assert!(refused.starts_with("invalid_file:"), "{own:?}: {refused}");
        }
        std::os::unix::fs::symlink(&w.places.state, w.root.join("link")).unwrap();
        assert!(watches_itself(&w.places, None, &w.root.join("link/p.x.json")).is_err());
        for other in [w.root.join(".agent"), w.root.join(".agent/automations-not")] {
            assert_eq!(watches_itself(&w.places, None, &other), Ok(()), "{other:?}");
        }
        // Nor its daemon's store, or what SQLite keeps beside it.
        let store = w.root.join(".agent/state.sqlite");
        for own in ["state.sqlite", "state.sqlite-wal", "State.sqlite-shm"] {
            let refused = watches_itself(&w.places, Some(&store), &w.root.join(".agent").join(own));
            assert!(refused.unwrap_err().contains("store"), "{own}");
        }
        assert_eq!(
            watches_itself(
                &w.places,
                Some(&store),
                &w.root.join(".agent/state.sqlite.bak")
            ),
            Ok(())
        );
        // Nor the store's file by another name.
        std::fs::write(store.with_extension("sqlite-wal"), "").unwrap();
        let alias = w.root.join("elsewhere");
        std::fs::hard_link(store.with_extension("sqlite-wal"), &alias).unwrap();
        assert!(
            watches_itself(&w.places, Some(&store), &alias)
                .unwrap_err()
                .contains("store")
        );
    }

    #[test]
    fn a_commit_trigger_watches_the_head_log_and_names_the_commit() {
        let root = std::env::temp_dir().join(format!("agent-app-commit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let git = |args: &[&str]| {
            assert!(
                agent_client::process::output(
                    std::process::Command::new("git")
                        .arg("-C")
                        .arg(&root)
                        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                        .args(args)
                )
                .unwrap()
                .status
                .success(),
                "{args:?}"
            );
        };
        git(&["init", "-q"]);
        assert!(commit(root.to_str().unwrap()).is_ok());
        assert_eq!(head(&root), None, "no commit yet");
        git(&["commit", "-q", "--allow-empty", "-m", "one"]);
        let (when, repo) = commit(root.to_str().unwrap()).unwrap();
        assert_eq!(repo, root);
        assert_eq!(when.text, format!("commit {}", root.display()));
        let log = when.watch.clone().unwrap();
        assert!(log.ends_with(".git/logs/HEAD") && log.exists());
        let first = head(&root).unwrap();
        // A long title in a legacy encoding: its log is not UTF-8.
        let message = root.join("message");
        let mut title = b"caf\xe9 ".to_vec();
        title.extend([b'x'; 4096]);
        std::fs::write(&message, title).unwrap();
        git(&[
            "-c",
            "i18n.commitEncoding=ISO-8859-1",
            "commit",
            "-q",
            "--allow-empty",
            "-F",
            message.to_str().unwrap(),
        ]);
        let two = head(&root);
        assert_ne!(two.as_deref().unwrap(), first);
        let (news, at_two) = moved(&root, &Seen::default());
        assert!(news && at_two.head == two && at_two.at.is_some());
        assert!(!moved(&root, &at_two).0);
        // Checking out a commit that was there is a move, not a commit.
        git(&["checkout", "-q", &first]);
        assert!(!moved(&root, &at_two).0);
        let at_first = moved(&root, &at_two).1;
        // A commit, then back, then to it again: it is one HEAD reaches
        // now and did not then.
        git(&["commit", "-q", "--allow-empty", "-m", "three"]);
        let three = head(&root).unwrap();
        git(&["reset", "-q", "--hard", &first]);
        assert!(!moved(&root, &at_first).0, "back where it was");
        git(&["checkout", "-q", &three]);
        assert!(moved(&root, &at_first).0);
        // A fast-forward to commits that were there before the look moves
        // HEAD and makes none.
        git(&["checkout", "-q", "-B", "main", &first]);
        let at_main = moved(&root, &at_first).1;
        let looked = Seen {
            at: at_main.at.map(|at| at + 2),
            ..at_main.clone()
        };
        git(&["merge", "-q", "--ff-only", &three]);
        assert!(!moved(&root, &looked).0);
        // A HEAD the repository no longer has (made again) excludes nothing:
        // what HEAD reaches is news when it was committed since the last look.
        let gone = Seen {
            head: Some("0".repeat(40)),
            ..at_first.clone()
        };
        assert!(moved(&root, &gone).0);
        let gone_after = Seen {
            at: looked.at,
            ..gone
        };
        assert!(!moved(&root, &gone_after).0);
        assert!(
            commit(root.join("nope").to_str().unwrap())
                .unwrap_err()
                .starts_with("invalid_commit")
        );
        // Where git keeps no HEAD log, nothing would ever fire it.
        git(&["config", "core.logAllRefUpdates", "false"]);
        let none = commit(root.to_str().unwrap()).unwrap_err();
        assert!(none.contains("git keeps no HEAD log here"), "{none}");
        git(&["config", "core.logAllRefUpdates", "always"]);
        assert!(commit(root.to_str().unwrap()).is_ok());
        let bare = root.join("bare.git");
        git(&["init", "-q", "--bare", bare.to_str().unwrap()]);
        assert!(commit(bare.to_str().unwrap()).is_err());
        // A repository made again at its path is watched where it is now.
        let w = World::new("commit-again");
        let s = Trigger {
            when: when.text.clone(),
            commit: Some(root.clone()),
            ..trigger()
        };
        let app = Path::new("/A/agent-app");
        install(&w.places, app, &s, &when, &[], false, &|| w.fake.ring()).unwrap();
        let moved = When {
            watch: Some(root.join("elsewhere/logs/HEAD")),
            ..commit(root.to_str().unwrap()).unwrap().0
        };
        let again = install(&w.places, app, &s, &moved, &[], false, &|| w.fake.ring());
        assert_eq!(again.unwrap(), Some(s.clone()));
        assert_eq!(watched(&w.plist(&s.name)), moved.watch);
        assert_eq!(w.state(&s.name), (true, false));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn removal_reaches_whatever_is_left_of_a_trigger() {
        let w = World::new("remove");
        let s = trigger();
        w.install(&s).unwrap();
        record_last(&w.places, &s, &json!({"outcome": "sent"}), &Kept::default()).unwrap();
        w.remove(&s.name).unwrap();
        assert_eq!(w.state(&s.name), (false, false));
        assert!(
            w.remove(&s.name)
                .unwrap_err()
                .starts_with("automation_not_found")
        );
        // Its queue alone, or its result alone, is what is left of it.
        queues(&w.places.asks(&s.name)).unwrap();
        w.remove(&s.name).unwrap();
        assert!(!w.places.asks(&s.name).exists());
        record_last(
            &w.places,
            &s,
            &json!({"outcome": "failed"}),
            &Kept::default(),
        )
        .unwrap();
        w.remove(&s.name).unwrap();
        assert_eq!(w.state(&s.name), (false, false));
        // A one-off still there two days after its time is listed as missed.
        let late = Trigger {
            at: Some(now() - 3 * 24 * 3600),
            ..once()
        };
        w.install(&late).unwrap();
        assert_eq!(w.rows()[0]["missed"], true);
        // Its fire the next year does not send it; it ends, saying so.
        w.remove(&late.name).unwrap();
        let stale = Trigger {
            at: Some(now() - STALE - 3600),
            ..once()
        };
        w.install(&stale).unwrap();
        w.settle(
            &stale,
            json!({"outcome": "missed", "detail": "its time passed long ago"}),
        );
        assert_eq!(w.state(&stale.name), (false, true));
        assert_eq!(w.rows()[0]["last"]["outcome"], "missed");
    }

    #[test]
    fn sonny_s_start_removes_what_writes_that_died_left() {
        let w = World::new("cut-short");
        let s = trigger();
        w.install(&s).unwrap();
        // What a write that died before its rename left, and what an end
        // set aside before triggers moved to the scheduler.
        let left = [
            w.places.state.join(format!(".{}.json.4242", s.name)),
            w.places.jobs.join(format!(".{}.json.4242", s.name)),
            w.places.state.join(format!(".{}.json.retiring", s.name)),
        ];
        for path in &left {
            std::fs::write(path, "half").unwrap();
        }
        std::fs::create_dir_all(w.places.state.join(".p.x.asks.retiring/a")).unwrap();
        // The scheduler's own files stay.
        for file in SCHEDULER_FILES {
            std::fs::write(w.places.state.join(file), "").unwrap();
        }
        finish(&w.places);
        assert_eq!(w.state(&s.name), (true, false));
        assert!(left.iter().all(|path| !path.exists()));
        assert!(!w.places.state.join(".p.x.asks.retiring").exists());
        assert!(w.places.state.join(".lock").exists());
        assert!(
            SCHEDULER_FILES
                .iter()
                .all(|f| w.places.state.join(f).exists())
        );
    }

    #[test]
    fn errors_have_one_shape() {
        assert_eq!(
            error_json("automation_not_found: x"),
            json!({"error": "automation_not_found", "detail": "x"})
        );
        assert_eq!(
            error_json("/a/b: no such file"),
            json!({"error": "automation_failed", "detail": "/a/b: no such file"})
        );
        assert_eq!(error_json("usage: trigger ls")["error"], "usage");
        // A daemon's code is kept, with or without a detail.
        let mut missing = agent_client::Error::new("bot_not_found");
        assert_eq!(
            error_json(&coded(missing.clone())),
            json!({"error": "bot_not_found", "detail": ""})
        );
        missing.detail = Some("p.x".into());
        assert_eq!(
            error_json(&coded(missing)),
            json!({"error": "bot_not_found", "detail": "p.x"})
        );
    }

    #[test]
    fn a_triggers_call_adds_as_add_does() {
        let now = clock(2026, 9, 28, 23, 52);
        let asked = json!({"name": "pr", "cron": "0 9 * * 1", "agent": "p.r", "if": "test -e x",
            "runs": 3, "replace": true, "message": "-- check the PR --"});
        let add = parse_add(&add_args(&asked, &Shell::default()), now).unwrap();
        assert_eq!(add.name.as_deref(), Some("pr"));
        assert_eq!(add.when.text, "cron 0 9 * * 1");
        assert_eq!(add.bot.as_deref(), Some("p.r"));
        assert_eq!(
            (add.gate.as_deref(), add.runs, add.replace),
            (Some("test -e x"), Some(3), true)
        );
        // The message is the message, flags and all.
        assert_eq!(add.message, "-- check the PR --");
        let mine = parse_add(
            &add_args(&json!({"every": "30m", "message": "go"}), &Shell::default()),
            now,
        )
        .unwrap();
        assert_eq!((mine.bot, mine.when.text.as_str()), (None, "every 30m"));
        assert!(
            parse_add(
                &add_args(&json!({"every": "7m", "message": "go"}), &Shell::default()),
                now
            )
            .is_err()
        );
        // A file it names is the calling agent's folder's, not this
        // process's.
        let shell = Shell {
            dir: Some(PathBuf::from("/work/calc")),
            ..Shell::default()
        };
        let named = |file: &str| add_args(&json!({"file": file, "message": "go"}), &shell);
        assert_eq!(named("notes.md")[..2], ["--file", "/work/calc/notes.md"]);
        assert_eq!(named("/etc/hosts")[..2], ["--file", "/etc/hosts"]);
        // `until` is a time to come, as a subscription's is.
        let until = json!({"every": "30m", "until": "2026-10-01 09:00", "message": "go"});
        assert_eq!(
            parse_add(&add_args(&until, &Shell::default()), now)
                .unwrap()
                .until,
            moment("2026-10-01 09:00").ok()
        );
        let past = json!({"every": "30m", "until": "2026-09-28 09:00", "message": "go"});
        let refused = parse_add(&add_args(&past, &Shell::default()), now).unwrap_err();
        assert!(
            refused.contains("--until 2026-09-28 09:00 has passed"),
            "{refused}"
        );
    }

    #[test]
    fn an_automation_ends_at_its_until_sending_nothing() {
        let w = World::new("until");
        let s = Trigger {
            until: Some(now() - 60),
            ..trigger()
        };
        w.install(&s).unwrap();
        assert_eq!(w.state(&s.name), (true, false));
        fire(&w.places, &s, None);
        assert_eq!(w.state(&s.name), (false, true));
        let last = &w.rows()[0]["last"];
        assert_eq!(
            (&last["outcome"], &last["detail"]),
            (&json!("ended"), &json!("its until came"))
        );
        // Its program says it, and its row says when.
        assert_eq!(Trigger::parse(&s.args()[1..]).unwrap(), s);
        assert_eq!(
            s.json(&json!({}))["until"],
            json!(until_text(s.until.unwrap()))
        ); // A run asked for past its until ends naming the ask, so the one who
        // asked hears it ended rather than waiting.
        let t = Trigger {
            name: "until-asked".into(),
            ..s.clone()
        };
        w.install(&t).unwrap();
        let taking = w.places.taking(&t.name);
        std::fs::create_dir_all(&taking).unwrap();
        let ask = Asked::at(&w.places, &t.name, taking.join("1"));
        std::fs::write(&ask.path, "").unwrap();
        fire(&w.places, &t, Some(&ask));
        let row = (w.rows().into_iter())
            .find(|row| row["name"] == "until-asked")
            .unwrap();
        assert_eq!(
            (&row["last"]["outcome"], &row["last"]["ask"]),
            (&json!("ended"), &json!("1"))
        ); // Its `--if` ran past its until: it ends, sending nothing, also
        // when it said no.
        let daemon = fake_daemon(&w.root).daemon;
        for (name, gate) in [("until-slow", "sleep 2"), ("until-no", "sleep 2; false")] {
            let slow = Trigger {
                name: name.into(),
                until: Some(now() + 1),
                gate: Some(gate.into()),
                gate_by: Some(Writer::Person),
                dir: Some(w.root.clone()),
                daemon: daemon.clone(),
                ..s.clone()
            };
            w.install(&slow).unwrap();
            fire(&w.places, &slow, None);
            let row = (w.rows().into_iter())
                .find(|row| row["name"] == name)
                .unwrap();
            assert_eq!(row["last"]["outcome"], "ended", "{row}");
        }
    }

    #[test]
    fn an_if_runs_as_long_as_its_automation_lets_it() {
        let none = Daemon {
            store: None,
            socket: None,
        };
        let gate =
            |limit: u64| super::gate("sleep 2", None, None, &none, Duration::from_secs(limit));
        assert_eq!(gate(1), Err("--if: ran past 1s".into()));
        assert_eq!(gate(5), Ok(Ok(())));
        // Its own limit is its definition's, read back as it was written,
        // and its row says it; one with none runs a minute, as before.
        let now = clock(2026, 9, 28, 23, 52);
        let words = |s: &str| s.split(' ').map(str::to_owned).collect::<Vec<_>>();
        let asked = parse_add(&words("--every 15m --if true --if-timeout 5m -- go"), now).unwrap();
        assert_eq!(asked.gate_timeout, Some(300));
        let plain = parse_add(&words("--every 15m --if true -- go"), now).unwrap();
        assert_eq!(plain.gate_timeout, None);
        assert_eq!(trigger().gate_limit(), Duration::from_secs(60));
        let limited = Trigger {
            gate: Some("true".into()),
            gate_by: Some(Writer::Person),
            gate_timeout: Some(300),
            ..trigger()
        };
        assert_eq!(limited.gate_limit(), Duration::from_secs(300));
        assert_eq!(Trigger::parse(&limited.args()[1..]).unwrap(), limited);
        assert_eq!(limited.json(&json!({}))["if_timeout"], "300s");
        assert!(trigger().json(&json!({})).get("if_timeout").is_none());
        assert_eq!(limited.backed_up()["if_timeout"], "300s");
        assert!(trigger().backed_up().get("if_timeout").is_none());
        assert_eq!(trigger().differs(&limited), Some("if"));
        let longer = Trigger {
            gate_timeout: Some(600),
            ..limited.clone()
        };
        assert_eq!(limited.differs(&longer), Some("if_timeout"));
        // The tool's add names it as the CLI does.
        let tool = json!({"every": "15m", "if": "true", "if_timeout": "90s", "message": "go"});
        assert_eq!(
            parse_add(&add_args(&tool, &Shell::default()), now)
                .unwrap()
                .gate_timeout,
            Some(90)
        );
        // Only an `--if` has one, and it is a span of more than none.
        for bad in [
            "--every 15m --if-timeout 5m -- go",
            "--every 15m --if true --if-timeout 0 -- go",
            "--every 15m --if true --if-timeout 5 -- go",
            "--every 15m --if true --if-timeout 1d -- go",
            "--every 15m --if true --if-timeout 1m --if-timeout 2m -- go",
        ] {
            let refused = parse_add(&words(bad), now).unwrap_err();
            assert!(
                refused.starts_with("invalid_automation: --if-timeout"),
                "{bad}: {refused}"
            );
        }
        let alone = parse_add(&words("--every 15m --if-timeout 5m -- go"), now).unwrap_err();
        assert!(alone.contains("--if-timeout goes with --if"), "{alone}");
    }

    #[test]
    fn a_run_waits_for_its_automation_s_whole_if() {
        let w = World::new("if-timeout");
        // A gate past its own limit is a failed check, the limit named.
        let slow = Trigger {
            name: "if-slow".into(),
            gate: Some("sleep 2".into()),
            gate_by: Some(Writer::Person),
            gate_timeout: Some(1),
            dir: Some(w.root.clone()),
            daemon: fake_daemon(&w.root).daemon,
            ..trigger()
        };
        w.install(&slow).unwrap();
        fire(&w.places, &slow, None);
        let row = (w.rows().into_iter())
            .find(|row| row["name"] == "if-slow")
            .unwrap();
        assert_eq!(
            (&row["checked"]["gate"], &row["checked"]["detail"]),
            (&json!("failed"), &json!("--if: ran past 1s")),
            "{row}"
        );
        assert_eq!(row["if_timeout"], "1s");
        // `run` waits its gate's whole time and then the send's; one with
        // none, a minute's.
        let long = Trigger {
            name: "if-long".into(),
            gate_timeout: Some(600),
            ..slow.clone()
        };
        w.install(&long).unwrap();
        assert_eq!(run_wait(&w.places, "if-long"), Duration::from_secs(630));
        let plain = Trigger {
            name: "if-plain".into(),
            gate_timeout: None,
            ..slow.clone()
        };
        w.install(&plain).unwrap();
        assert_eq!(run_wait(&w.places, "if-plain"), Duration::from_secs(90));
    }

    #[test]
    fn add_takes_one_when_one_target_and_a_message() {
        let now = clock(2026, 9, 28, 23, 52);
        let words = |s: &str| s.split(' ').map(str::to_owned).collect::<Vec<_>>();
        let asked = parse_add(&words("--every 30m --agent p.x -- check the PR"), now).unwrap();
        assert_eq!(
            (asked.bot.as_deref(), asked.message.as_str()),
            (Some("p.x"), "check the PR")
        );
        let counted = parse_add(&words("--agent p.r --runs 3 --if true -- go"), now).unwrap();
        assert_eq!(
            (counted.runs, counted.when.text.as_str()),
            (Some(3), ON_DEMAND)
        );
        let watched = parse_add(&words("--file notes.md -- x"), now).unwrap();
        assert_eq!(
            watched.when.watch,
            Some(std::path::absolute("notes.md").unwrap())
        );
        for bad in [
            // Flags automations no longer take: an agent is made with
            // start_task, and no budget caps a turn.
            "--budget-counts work -- x",
            "--turn-budget-tokens 9 -- x",
            "--live -- x",
            "--count 3 -- x",
            "--turn-end a -- x",
            "--every 30m --in 5m -- x",
            "--every 30m --file x -- x",
            "--every 30m",
            "--every 30m --",
            "--start p.r -- x",
            "--model a/m -- x",
            "--agent p.x --start p.r --model a/m -- x",
            "--fresh -- x",
            "--agent p.x --fresh -- x",
            "--agent p.x --reply-to p.lead -- x",
            "--agent p.x --shadow -- x",
            "--runs 0 -- x",
            "--runs 9223372036854775808 -- x",
            "--agent a --agent b -- x",
            "--wat x -- x",
        ] {
            assert!(
                parse_add(&words(bad), now)
                    .unwrap_err()
                    .starts_with("invalid_automation:"),
                "{bad}"
            );
        }
        assert!(
            parse_add(&words("-- x"), now).is_ok(),
            "fire only, for the shell's agent"
        );
        assert!(
            parse_add(
                &["--in".into(), "5m".into(), "--".into(), "a\u{7}b".into()],
                now
            )
            .is_err()
        );
    }

    #[test]
    fn each_home_has_its_own_tag() {
        use std::ffi::OsStr;
        // tests/test_trigger.py computes the same tag.
        assert_eq!(home_tag(OsStr::new("/Users/ana")), "21fce129");
        assert_eq!(home_tag(OsStr::new("/Users/ana/")), "21fce129");
        assert_eq!(home_tag(OsStr::new("/tmp/eval-1")), "535e3091");
        assert_eq!(home_tag(OsStr::new("/")), "29622bb2");
    }

    #[test]
    fn a_listing_says_a_scheduler_it_could_not_read_apart_from_one_stopped() {
        use crate::scheduler::{NOT_RUNNING, Read, STATE_UNKNOWN};
        let listing = || json!({"automations": [{"name": "nightly"}]});
        // 12-02: an agent's sandbox could not reach the user's bus.
        let unknown = with_read(listing(), || {
            Some(Read::Unknown(
                "Failed to connect to bus: No data available".into(),
            ))
        });
        assert_eq!(
            unknown[STATE_UNKNOWN],
            "Failed to connect to bus: No data available"
        );
        assert!(unknown.get(NOT_RUNNING).is_none());
        // The service manager said it failed: as before.
        let stopped = with_read(listing(), || {
            Some(Read::NotRunning("failed (Result: resources)".into()))
        });
        assert_eq!(stopped[NOT_RUNNING], "failed (Result: resources)");
        assert!(stopped.get(STATE_UNKNOWN).is_none());
        // Running: neither.
        let running = with_read(listing(), || None);
        assert!(running.get(NOT_RUNNING).is_none() && running.get(STATE_UNKNOWN).is_none());
        // No automations: the scheduler is not asked.
        let none = with_read(json!({"automations": []}), || panic!("asked"));
        assert!(none.get(NOT_RUNNING).is_none() && none.get(STATE_UNKNOWN).is_none());
    }

    #[test]
    fn running_an_automation_sends_only_its_named_ring() {
        let w = World::new("ask-ring");
        let s = trigger();
        w.install(&s).unwrap();
        // Capture every write without installing the scheduler's signal handler.
        let bell = w.places.doorbell();
        std::fs::File::create(&bell).unwrap();
        let file = fire_now(&w.places, &s.name, &|| panic!("general ring")).unwrap();
        assert!(w.places.asks(&s.name).join(file).exists());
        assert_eq!(
            std::fs::read_to_string(bell).unwrap(),
            format!("?{}\n", s.name)
        );
    }
}
