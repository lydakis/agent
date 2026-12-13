//! The nightly memory cleanup: memory's own job on Sonny's scheduler, as
//! Codex runs its memory consolidation itself rather than as one of the
//! person's automations. `memory schedule` writes one definition beside
//! the automations' ([`JOB`], a name no automation can take), whose
//! program is `sonny memory cleanup run`; the scheduler runs it at its
//! time, as cron runs a line of `cron.d`, with Sonny closed too.
//!
//! Each night it runs, when memory changed or the person wrote since the
//! last cleanup ([`crate::said::changed`]), it starts a new agent in the
//! memory folder, as start_task starts one ([`crate::made`]), sends it
//! [`agent_client::memory::CLEANUP_ASK`], waits for its turn to end, and
//! closes it after success only if nothing else needs it. Each history
//! stays available for inspection, never read by the next night. No
//! budget caps its turn. What it did, and the agent under way, is
//! `~/.agent/sonny/memory-cleanup.json`, written before each step, so a
//! night cut short is carried on by the next: the same agent, the same
//! request, which the daemon takes once.
//!
//! The cleanup is on by default: the first Sonny to open a lead schedules
//! it, on that lead's model ([`by_default`]). Once scheduled it is the
//! person's: `memory unschedule` turns it off, and it stays off, since the
//! memory folder it made a repository says it was scheduled
//! ([`agent_client::memory::scheduled_once`]).
use agent_client::Client;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

use crate::trigger::{self, Daemon, Places};

/// The job's name in the scheduler's folder: one no automation can take
/// ([`trigger`]'s names are letters, digits, `.`, `-` and `_`), so neither
/// lists, runs nor removes the other.
pub const JOB: &str = "@memory-cleanup";
/// What the nightly agents are named, before their night's number.
const AGENT: &str = agent_client::memory::AGENT;
/// How the request id of each night's turn begins: a memory change in
/// such a turn is the cleanup's, whichever night's agent makes it.
pub const SENT_PREFIX: &str = "memory-cleanup_";
/// What its turns say they are from (`origin`).
const ORIGIN: &str = "memory-cleanup";
/// When it runs when scheduled with no time: 03:30 every day.
const NIGHTLY: &str = "30 3 * * *";
/// How long a night waits for its agent's turn to end: the longest wait
/// the daemon takes. Past it, the next night carries the turn on.
const RUN_WAIT_MS: u64 = 86_400_000;
pub const USAGE: &str = "memory schedule [--model PROVIDER/MODEL [--effort LEVEL] [--speed SPEED]] [--cron 'MIN HOUR DAY MONTH WEEKDAY']\n         each night starts an agent on --model; without it, the model scheduled before\n       memory unschedule";

/// `sonny memory schedule|unschedule`, as `~/.agent/memory` runs them:
/// the person's, from their shell, on its daemon.
pub fn cli(verb: &str, args: &[String]) -> i32 {
    let done = (|| {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or("memory_failed: no HOME")?;
        match verb {
            "schedule" => {
                let sonny = crate::skills::sonny_path().ok_or("memory_failed: no path to Sonny")?;
                schedule(&home, &sonny, args, &Daemon::current()?)
            }
            _ if args.is_empty() => unschedule(&home),
            _ => Err(format!("usage: {USAGE}")),
        }
    })();
    match done {
        Ok(value) => {
            println!("{value}");
            0
        }
        Err(error) => {
            eprintln!("{}", trigger::error_json(&error));
            1
        }
    }
}

/// The job's definition.
fn job(places: &Places) -> PathBuf {
    places.job(JOB)
}

/// What its nights did, and the agent under way.
fn state_path(home: &Path) -> PathBuf {
    home.join(".agent/sonny/memory-cleanup.json")
}

fn memory_root(home: &Path) -> PathBuf {
    home.join(".agents/memory")
}

/// How the cleanup is scheduled: its time, its model, effort and speed, and the
/// daemon it runs on, as its definition's program carries them.
#[derive(Debug, Clone, PartialEq)]
pub struct Schedule {
    pub cron: String,
    pub model: String,
    pub effort: Option<String>,
    pub speed: Option<String>,
}

impl Schedule {
    /// The program's arguments after the executable.
    fn args(&self) -> Vec<String> {
        let mut args: Vec<String> = ["memory", "cleanup", "run", "--cron", &self.cron, "--model"]
            .map(String::from)
            .to_vec();
        args.push(self.model.clone());
        if let Some(effort) = &self.effort {
            args.extend(["--effort".to_owned(), effort.clone()]);
        }
        if let Some(speed) = &self.speed {
            args.extend(["--speed".to_owned(), speed.clone()]);
        }
        args
    }

    /// Read back from `memory cleanup run`'s arguments.
    fn parse(args: &[String]) -> Result<Self, String> {
        let usage = || format!("usage: {USAGE}");
        let (mut cron, mut model, mut effort, mut speed) = (None, None, None, None);
        let mut it = args.iter();
        while let Some(flag) = it.next() {
            let slot = match flag.as_str() {
                "--cron" => &mut cron,
                "--model" => &mut model,
                "--effort" => &mut effort,
                "--speed" => &mut speed,
                _ => return Err(usage()),
            };
            if slot.is_some() {
                return Err(usage());
            }
            *slot = Some(it.next().ok_or_else(usage)?.clone());
        }
        Ok(Self {
            cron: cron.ok_or_else(usage)?,
            model: model.ok_or_else(usage)?,
            effort,
            speed,
        })
    }
}

/// The definition the scheduler runs: `sonny` with the schedule's
/// arguments, the environment a fire has and the daemon's, the calendar
/// of its cron, and a generation of its own, since its program names
/// none.
fn definition(sonny: &Path, schedule: &Schedule, daemon: &Daemon) -> Result<String, String> {
    let when = trigger::cron(&schedule.cron)?;
    let mut environment: serde_json::Map<String, Value> = trigger::fire_environment()
        .into_iter()
        .map(|(key, value)| (key.to_owned(), json!(value)))
        .collect();
    let absolute = |p: &Path| std::path::absolute(p).unwrap_or_else(|_| p.to_owned());
    for (key, path) in [
        ("AGENT_STORE", &daemon.store),
        ("AGENT_SOCKET", &daemon.socket),
    ] {
        if let Some(path) = path {
            environment.insert(key.to_owned(), json!(absolute(path)));
        }
    }
    let program: Vec<String> = std::iter::once(sonny.to_string_lossy().into_owned())
        .chain(schedule.args())
        .collect();
    Ok(json!({
        "program": program,
        "environment": environment,
        "calendar": when.entries.iter().map(trigger::Entry::json).collect::<Vec<_>>(),
        "generation": generation(),
    })
    .to_string()
        + "\n")
}

fn generation() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{}-{nanos}", std::process::id())
}

/// The schedule its definition holds, when it is there.
pub fn scheduled(places: &Places) -> Option<Schedule> {
    let text = std::fs::read_to_string(job(places)).ok()?;
    let job = trigger::Job::read(&text)?;
    let args = job
        .program
        .get(1..)?
        .strip_prefix(&["memory", "cleanup", "run"].map(String::from))?;
    Schedule::parse(args).ok()
}

/// `memory schedule`: the cleanup scheduled, on `daemon`, at `--cron` or
/// the time it had or 03:30, on `--model` or the model it had. The memory
/// folder becomes a repository, which says it was scheduled.
pub fn schedule(
    home: &Path,
    sonny: &Path,
    args: &[String],
    daemon: &Daemon,
) -> Result<Value, String> {
    let schedule = asked(args, scheduled(&Places::under(home)))?;
    write(home, sonny, &schedule, daemon)?;
    Ok(
        json!({"scheduled": JOB, "when": format!("cron {}", schedule.cron),
        "model": schedule.model, "effort": schedule.effort, "speed": schedule.speed}),
    )
}

/// The schedule `memory schedule ARGS` asks for, `kept` the one there:
/// scheduled again, it keeps its time and model unless given others.
fn asked(args: &[String], kept: Option<Schedule>) -> Result<Schedule, String> {
    let usage = || format!("usage: {USAGE}");
    let (mut model, mut effort, mut speed, mut cron) = (None, None, None, None);
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let slot = match flag.as_str() {
            "--model" => &mut model,
            "--effort" => &mut effort,
            "--speed" => &mut speed,
            "--cron" => &mut cron,
            _ => return Err(usage()),
        };
        if slot.is_some() {
            return Err(usage());
        }
        *slot = Some(it.next().ok_or_else(usage)?.clone());
    }
    if model.is_none() && (effort.is_some() || speed.is_some()) {
        return Err(usage());
    }
    if let Some(speed) = speed.as_deref()
        && !agent_client::config::SPEEDS.contains(&speed)
    {
        return Err(format!(
            "usage: --speed is standard, fast or ultrafast, not {speed}"
        ));
    }
    Ok(Schedule {
        cron: cron
            .or_else(|| kept.as_ref().map(|k| k.cron.clone()))
            .unwrap_or_else(|| NIGHTLY.into()),
        effort: match &model {
            Some(_) => effort,
            None => kept.as_ref().and_then(|k| k.effort.clone()),
        },
        speed: match &model {
            Some(_) => speed,
            None => kept.as_ref().and_then(|k| k.speed.clone()),
        },
        model: model.or_else(|| kept.map(|k| k.model)).ok_or_else(|| {
            "model_needed: the nightly cleanup is not scheduled to keep a model of; \
             schedule with --model PROVIDER/MODEL"
                .to_owned()
        })?,
    })
}

/// Write the job's definition and ring the scheduler; the memory folder
/// becomes a repository. When the scheduler cannot run here, the
/// definition goes, as an automation's add is undone.
fn write(home: &Path, sonny: &Path, schedule: &Schedule, daemon: &Daemon) -> Result<(), String> {
    let places = Places::under(home);
    let text = definition(sonny, schedule, daemon)?;
    std::fs::create_dir_all(&places.jobs).map_err(|e| format!("{}: {e}", places.jobs.display()))?;
    let path = job(&places);
    let old = std::fs::read_to_string(&path).ok();
    trigger::replace_mode(&path, text.as_bytes(), 0o644)?;
    if let Err(error) = trigger::ring() {
        let _ = match old {
            Some(old) => trigger::replace_mode(&path, old.as_bytes(), 0o644),
            None => std::fs::remove_file(&path).map_err(|e| e.to_string()),
        };
        return Err(error);
    }
    let root = memory_root(home);
    std::fs::create_dir_all(&root)
        .map_err(|e| format!("memory_failed: {}: {e}", root.display()))?;
    agent_client::memory::made_repository(&root)
}

/// `memory unschedule`: the job goes, and stays gone. What its nights
/// left stays: the night's agent, until the cleanup is scheduled again.
pub fn unschedule(home: &Path) -> Result<Value, String> {
    let places = Places::under(home);
    match std::fs::remove_file(job(&places)) {
        Ok(()) => {
            trigger::poke(&places);
            Ok(json!({"unscheduled": JOB}))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Err("not_scheduled: the nightly cleanup is not scheduled".into())
        }
        Err(e) => Err(format!("{}: {e}", job(&places).display())),
    }
}

/// The definition again for this Sonny and Agent, when it moved, as each
/// automation's is ([`trigger::refresh`]).
pub fn refresh(places: &Places, sonny: &Path, agent: Option<&str>) {
    let path = job(places);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    if let Some(want) = trigger::refreshed(&text, sonny, agent)
        && let Err(error) = trigger::replace_mode(&path, want.as_bytes(), 0o644)
    {
        eprintln!("{}", trigger::error_json(&error));
    }
}

/// One night's agent, and what came of its turn.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct Night {
    n: u64,
    bot: String,
    /// Its agent, once made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<i64>,
    /// The store it was made in: an agent's id is that store's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    store_id: Option<String>,
    /// Its turn, once sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    handle: Option<String>,
    /// How its turn ended: `completed`, `failed: ERROR`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ended: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ended_ms: Option<i64>,
}

impl Night {
    fn is(&self, store_id: Option<&str>, bot: &str, id: i64) -> bool {
        self.bot == bot
            && self.id == Some(id)
            && store_id.is_none_or(|store| self.store_id.as_deref() == Some(store))
    }
}

/// What the nights left: the number the next takes, the night under way,
/// the latest that ended, and what the last look found.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct State {
    #[serde(default)]
    next: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    running: Option<Night>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last: Option<Night>,
    /// The last night's look: when, and what it found (`changed`,
    /// `unchanged`, `busy`, `failed`) and why.
    #[serde(default)]
    looked: Value,
}

fn read_state(home: &Path) -> State {
    std::fs::read(state_path(home))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn keep(home: &Path, state: &State) -> Result<(), String> {
    let path = state_path(home);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let text = serde_json::to_string(state).map_err(|e| e.to_string())?;
    trigger::replace_mode(&path, text.as_bytes(), 0o600)
}

fn now_ms() -> i64 {
    trigger::now() * 1000
}

/// Whether the agent `bot` (`id`, in the store `store_id`, or any) is a
/// night's of the cleanup: a memory change it makes is the cleanup's, so a
/// cleanup one night cut short and the next carried on has one owner.
pub fn night_of(home: &Path, store_id: Option<&str>, bot: &str, id: i64) -> bool {
    // No other agent is a night's: one read of the file for those only.
    // A recorded name is authoritative, including a night begun before
    // the internal mark. Its shape only saves an unnecessary file read.
    let numbered = bot
        .strip_prefix(crate::project::INTERNAL)
        .unwrap_or(bot)
        .strip_prefix(AGENT)
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    if !numbered {
        return false;
    }
    let state = read_state(home);
    [&state.running, &state.last]
        .into_iter()
        .flatten()
        .any(|night| night.is(store_id, bot, id))
}

/// Whether this shell's agent (`AGENT_BOT`, `AGENT_BOT_ID`, on the store
/// its daemon serves) is a night's of the cleanup, as a memory change from
/// its shell is the cleanup's. The daemon is asked only when the file
/// names the agent a night's.
pub fn shell_night() -> bool {
    let (Some(home), Ok(bot)) = (
        std::env::var_os("HOME").map(PathBuf::from),
        std::env::var("AGENT_BOT"),
    ) else {
        return false;
    };
    let Some(id) = std::env::var("AGENT_BOT_ID")
        .ok()
        .and_then(|id| id.parse().ok())
    else {
        return false;
    };
    if !night_of(&home, None, &bot, id) {
        return false;
    }
    let store = (|| {
        let daemon = Daemon::current().ok()?;
        let socket = daemon.socket().ok()?;
        trigger::runtime().ok()?.block_on(async {
            let client = trigger::connect(&socket, &daemon).await.ok()?;
            client.store().map(str::to_owned)
        })
    })();
    store.is_some_and(|store| night_of(&home, Some(&store), &bot, id))
}

/// `sonny memory cleanup run`, what the job runs: one night.
pub fn run_cli(args: &[String]) -> i32 {
    crate::scheduler::keep_lock();
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return 1;
    };
    // A HOME deleted since, such as a test's, has nothing to clean.
    if !home.exists() {
        return 0;
    }
    let done = Schedule::parse(args).and_then(|schedule| night(&home, &schedule));
    match done {
        Ok(()) => 0,
        Err(error) => {
            let mut state = read_state(&home);
            state.looked = json!({"at_ms": now_ms(), "found": "failed", "detail": error});
            let _ = keep(&home, &state);
            eprintln!("{}", trigger::error_json(&error));
            1
        }
    }
}

/// One night: a night under way is carried on, else, when there is work,
/// a new one starts; each waits for its own turn before closing.
fn night(home: &Path, schedule: &Schedule) -> Result<(), String> {
    let mut state = read_state(home);
    let daemon = Daemon::current()?;
    let socket = daemon.socket()?;
    let root = memory_root(home);
    std::fs::create_dir_all(&root)
        .map_err(|e| format!("memory_failed: {}: {e}", root.display()))?;
    trigger::runtime()?.block_on(async {
        // Whether there is work is asked before the daemon is: a quiet
        // night costs no daemon start when memory alone says so.
        if asks_memory_first(&state) {
            match crate::said::changed(home, &root).await {
                Ok(_) => {}
                Err(why) if why.starts_with("unchanged:") => {
                    state.looked = json!({"at_ms": now_ms(), "found": "unchanged", "detail": why});
                    return keep(home, &state);
                }
                Err(why) => return Err(why),
            }
        }
        let client = trigger::connect(&socket, &daemon).await?;
        let done = tonight(&client, home, schedule, &mut state).await;
        client.close().await;
        done
    })
}

/// Whether a run asks memory if there is work before it starts a night:
/// not while a night is under way, which is carried on whatever memory
/// says, its handle kept or not, as its ask goes again under the same
/// request, which the daemon answers with the turn it already took.
fn asks_memory_first(state: &State) -> bool {
    state.running.is_none()
}

async fn tonight(
    client: &Client,
    home: &Path,
    schedule: &Schedule,
    state: &mut State,
) -> Result<(), String> {
    let store_id = client
        .store()
        .ok_or("the daemon did not identify its store")?;
    // The night under way, from a run cut short, else a new one: its
    // number and its agent's name kept before the agent is made, so a run
    // cut short asks again under the same request and gets that agent.
    let mut night = match state.running.take() {
        Some(night) if night.store_id.as_deref() == Some(store_id) || night.id.is_none() => night,
        // Made on another store: this daemon cannot reach it.
        Some(_) | None => {
            let n = state.next.max(1);
            state.next = n + 1;
            Night {
                n,
                bot: crate::project::internal(&format!("{AGENT}-{n}")),
                ..Night::default()
            }
        }
    };
    night.store_id = Some(store_id.to_owned());
    state.looked = json!({"at_ms": now_ms(), "found": "changed"});
    state.running = Some(night.clone());
    keep(home, state)?;
    let root = memory_root(home);
    while night.id.is_none() {
        match start(client, &root, schedule, &night).await {
            Ok(id) => night.id = Some(id),
            // A name an agent the cleanup did not make holds, or the agent
            // this night's request made was deleted before its id was
            // kept: the next number. Each try takes one, so this ends past
            // the names taken.
            Err(error) if error.starts_with("bot_exists") || error.starts_with("bot_deleted") => {
                let n = state.next.max(night.n + 1);
                state.next = n + 1;
                night.n = n;
                night.bot = crate::project::internal(&format!("{AGENT}-{n}"));
            }
            // Any other failure keeps the night: the daemon may have made
            // the agent and lost the answer, and the next run asks again
            // under the same request, getting that agent.
            Err(error) => {
                state.running = Some(night.clone());
                keep(home, state)?;
                return Err(error);
            }
        }
        state.running = Some(night.clone());
        keep(home, state)?;
    }
    let id = night.id.unwrap_or_default();
    // Its agent was deleted, or the daemon no longer reads the handle:
    // that night is over, as gone, and a later night makes another.
    let gone = |code: &str| {
        matches!(code, "invalid_handle" | "bot_not_found")
            .then(|| json!({"status": "gone", "error": code}))
    };
    let mut ended = None;
    if night.handle.is_none() {
        let asked = json!({"bot": night.bot, "bot_id": id,
            "request_id": format!("{SENT_PREFIX}{}", night.n),
            "prompt": agent_client::memory::CLEANUP_ASK, "delivery": "queue", "origin": ORIGIN});
        match client.request("submit", asked).await {
            Ok(turn) => {
                night.handle = Some(format!("{}/{}", night.bot, turn["message"]));
                state.running = Some(night.clone());
                keep(home, state)?;
            }
            Err(e) => ended = Some(gone(&e.code).ok_or_else(|| e.to_string())?),
        }
    }
    let result = match ended {
        Some(result) => result,
        None => {
            let handle = night.handle.clone().unwrap_or_default();
            let waited = client
                .request(
                    "wait",
                    json!({"handles": [handle], "timeout_ms": RUN_WAIT_MS}),
                )
                .await;
            match waited {
                Ok(waited) => waited["results"][&handle].clone(),
                Err(e) => gone(&e.code).ok_or_else(|| e.to_string())?,
            }
        }
    };
    // Still working past the longest wait: the next night carries it on.
    if result["pending"] == true {
        state.looked = json!({"at_ms": now_ms(), "found": "busy",
            "detail": format!("{} still works", night.bot)});
        return keep(home, state);
    }
    let status = result["status"].as_str().unwrap_or("gone");
    night.ended = Some(match result["error"].as_str().filter(|e| !e.is_empty()) {
        Some(error) => format!("{status}: {error}"),
        None => status.to_owned(),
    });
    night.ended_ms = Some(now_ms());
    // Leave the exact handle recorded until the close is acknowledged.
    // A lost answer replays the wait and conditional close, not the work.
    // A later turn, a message in line or a replacement is not ours to close.
    if night.ended.as_deref() == Some("completed") {
        let turn = night
            .handle
            .as_deref()
            .and_then(|handle| handle.rsplit_once('/'))
            .filter(|(bot, _)| *bot == night.bot)
            .and_then(|(_, n)| n.parse::<i64>().ok())
            .ok_or("cleanup: expected the night's turn handle")?;
        let close = json!({"bot":night.bot, "bot_id":id, "if_completed_turn":turn});
        match client.request("close", close).await {
            Ok(_) => {}
            Err(e) if matches!(e.code.as_str(), "bot_not_found" | "close_condition_failed") => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    state.running = None;
    state.last = Some(night);
    keep(home, state)
}

/// A night's agent, made in the memory folder as start_task makes a task:
/// its folder's composed policy, the default tools and Sonny's own, gated
/// and sandboxed as the person's default confines them. Its request id is
/// the night's: one cut short after the daemon made it asks again and gets
/// the same agent, and a name anyone else took fails.
async fn start(
    client: &Client,
    root: &Path,
    schedule: &Schedule,
    night: &Night,
) -> Result<i64, String> {
    let instructions = crate::project::plain(root)?;
    let mut asked = json!({"bot": night.bot, "workspace": root, "model": schedule.model,
        "effort": schedule.effort, "instructions": instructions,
        "request_id": format!("{AGENT}-night-{}", night.n)});
    let state = crate::state::folder(&night.bot);
    crate::made(client, &mut asked, &schedule.model, root, state.as_deref())?;
    if let Some(speed) = &schedule.speed {
        asked["settings"]["speed"] = json!(speed);
    }
    let made = client
        .request("create", asked)
        .await
        .map_err(|e| format!("{}: {}", e.code, e.detail.unwrap_or_default()))?;
    made["bot_id"]
        .as_i64()
        .ok_or_else(|| "create: no bot id".into())
}

/// What [`row`] reads: the job's definition and its nights' file.
pub fn paths(home: &Path) -> Vec<PathBuf> {
    vec![job(&Places::under(home)), state_path(home)]
}

/// The cleanup as `/background` shows it: its time and model, the last
/// night's look and its agent's turn, and the night under way.
pub fn row(home: &Path) -> Option<Value> {
    let schedule = scheduled(&Places::under(home))?;
    let state = read_state(home);
    Some(
        json!({"when": format!("cron {}", schedule.cron), "model": schedule.model,
        "effort": schedule.effort, "speed": schedule.speed, "looked": state.looked,
        "last": state.last, "running": state.running}),
    )
}

/// Upgrade migration (after 0.10.9): the nightly cleanup, an automation
/// before, moves to its own job, keeping its time, model, effort, speed and
/// daemon, and the automation goes. Done when there is none to move.
pub const MOVED: &str = "cleanup-job";

/// [`MOVED`]'s work: the automation `memory-cleanup` Sonny scheduled,
/// moved to the job, on the lead's model (`lead`) when it named none.
/// Done when there is none to move, or it moved.
fn moved(home: &Path, sonny: &Path, lead: Option<&str>) -> bool {
    let places = Places::under(home);
    let Some(program) = std::fs::read_to_string(places.job(AGENT))
        .ok()
        .and_then(|text| trigger::Job::read(&text))
        .map(|job| job.program)
    else {
        return true;
    };
    match moving(&program, lead) {
        Moving::NotOurs => true,
        Moving::NoModel => false,
        Moving::To(schedule, daemon) => {
            write(home, sonny, &schedule, &daemon).is_ok()
                && trigger::remove(&places, AGENT).is_ok()
        }
    }
}

/// What becomes of an automation `memory-cleanup` an earlier Sonny wrote.
#[derive(Debug, PartialEq)]
enum Moving {
    /// The person's own, in their words, or none of Sonny's: left.
    NotOurs,
    /// Sonny's, naming no model, with no lead's model to run it on yet.
    NoModel,
    /// Sonny's: the job, at its time, on its model and daemon.
    To(Schedule, Daemon),
}

/// [`Moving`] for its program, read from its fire's arguments as they
/// were written, since it no longer reads as an automation.
fn moving(program: &[String], lead: Option<&str>) -> Moving {
    let end = program.iter().position(|arg| arg == "--");
    let message = end.map(|at| program[at + 1..].join(" "));
    if program.get(1).map(String::as_str) != Some(trigger::FIRE_FLAG)
        || message.as_deref() != Some(agent_client::memory::CLEANUP_ASK)
    {
        return Moving::NotOurs;
    }
    let flags = &program[..end.unwrap_or(program.len())];
    let value = |flag: &str| {
        let at = flags.iter().position(|arg| arg == flag)?;
        flags.get(at + 1).cloned()
    };
    let cron = value("--when")
        .and_then(|when| when.strip_prefix("cron ").map(str::to_owned))
        .unwrap_or_else(|| NIGHTLY.into());
    // One that messaged an agent of its own named no model: the lead's.
    let (model, effort, speed) = match value("--model") {
        Some(model) => (model, value("--effort"), value("--speed")),
        None => match lead {
            Some(lead) => (lead.to_owned(), None, None),
            None => return Moving::NoModel,
        },
    };
    let daemon = Daemon {
        store: value("--store").map(PathBuf::from),
        socket: value("--socket").map(PathBuf::from),
    };
    Moving::To(
        Schedule {
            cron,
            model,
            effort,
            speed,
        },
        daemon,
    )
}

/// The nightly cleanup is on by default: the first Sonny to open a lead
/// schedules it, on that lead's model, on its daemon, as `memory schedule
/// --model` would. One that could not be scheduled (no scheduler here)
/// says why in `/background` until it is ([`unscheduled`]), and is tried
/// again at the next start.
pub fn by_default(lead: &Value, store: &Path, socket: &Path) {
    let (Some(home), Some(sonny)) = (
        std::env::var_os("HOME").map(PathBuf::from),
        crate::skills::sonny_path(),
    ) else {
        return;
    };
    let model = (|| {
        Some(format!(
            "{}/{}",
            lead["provider"].as_str()?,
            lead["model"].as_str()?
        ))
    })();
    let daemon = Daemon {
        store: Some(store.to_owned()),
        socket: Some(socket.to_owned()),
    };
    std::thread::spawn(move || {
        let record = home.join(".agent/sonny/migrated");
        if !crate::upgrade::once(&record, MOVED, || moved(&home, &sonny, model.as_deref())) {
            return;
        }
        if agent_client::memory::scheduled_once(&home) {
            return;
        }
        let Some(model) = model else {
            return;
        };
        let done = schedule(&home, &sonny, &["--model".into(), model], &daemon);
        settle_unscheduled(&home, done.err().as_deref(), trigger::now());
    });
}

/// Where why Sonny could not schedule the nightly cleanup is kept, until
/// it can.
pub(crate) fn unscheduled_path(home: &Path) -> PathBuf {
    home.join(".agent/sonny/cleanup-not-scheduled.json")
}

/// Keep why the cleanup could not be scheduled, or, once it was, forget it.
fn settle_unscheduled(home: &Path, failure: Option<&str>, at: i64) {
    let path = unscheduled_path(home);
    match failure {
        None => {
            let _ = std::fs::remove_file(&path);
        }
        Some(why) => {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let text = json!({"why": why, "at": at}).to_string();
            let _ = trigger::replace_mode(&path, text.as_bytes(), 0o644);
        }
    }
}

/// Why the nightly cleanup Sonny turns on by default is not scheduled, and
/// when it last tried, while it is not: none once it was scheduled, by
/// Sonny or the person, and so none after the person turned it off, which
/// is their choice, not a failure. Each window's background count asks
/// every ten seconds: mostly one open of a file that is not there.
pub fn unscheduled(home: &Path) -> Option<(String, i64)> {
    let kept: Value = serde_json::from_slice(&std::fs::read(unscheduled_path(home)).ok()?).ok()?;
    if agent_client::memory::scheduled_once(home) {
        return None;
    }
    Some((kept["why"].as_str()?.to_owned(), kept["at"].as_i64()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    fn home(tag: &str) -> PathBuf {
        let home = std::env::temp_dir().join(format!("cleanup-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        home
    }

    #[test]
    fn a_schedule_keeps_its_time_and_model_unless_given_others() {
        let new = asked(&args(&["--model", "openai/mini"]), None).unwrap();
        assert_eq!(
            new,
            Schedule {
                cron: "30 3 * * *".into(),
                model: "openai/mini".into(),
                effort: None,
                speed: None,
            }
        );
        let kept = Schedule {
            cron: "15 2 * * *".into(),
            model: "anthropic/opus".into(),
            effort: Some("high".into()),
            speed: Some("fast".into()),
        };
        // Another time keeps the model; another model takes its own effort
        // and speed.
        let later = asked(&args(&["--cron", "0 5 * * *"]), Some(kept.clone())).unwrap();
        assert_eq!(
            (
                later.cron.as_str(),
                &later.model,
                &later.effort,
                &later.speed
            ),
            ("0 5 * * *", &kept.model, &kept.effort, &kept.speed)
        );
        let other = asked(&args(&["--model", "m"]), Some(kept.clone())).unwrap();
        assert_eq!(
            (other.cron, other.effort, other.speed),
            (kept.cron.clone(), None, None)
        );
        assert!(asked(&[], None).unwrap_err().starts_with("model_needed: "));
        for bad in [
            &["--effort", "low"][..],
            &["--speed", "fast"],
            &["--model", "m", "--speed", "warp"],
            &["--model"],
            &["--model", "m", "--model", "n"],
            &["--every", "1d"],
        ] {
            assert!(
                asked(&args(bad), Some(kept.clone()))
                    .unwrap_err()
                    .starts_with("usage: "),
                "{bad:?}"
            );
        }
        // Its program carries it, and reads back.
        let full = Schedule {
            effort: Some("low".into()),
            speed: Some("ultrafast".into()),
            ..new
        };
        assert_eq!(Schedule::parse(&full.args()[3..]).unwrap(), full);
    }

    #[test]
    fn the_job_runs_the_cleanup_on_the_scheduler_with_no_budget_and_a_generation_of_its_own() {
        let home = home("job");
        let places = Places::under(&home);
        let schedule = Schedule {
            cron: "30 3 * * *".into(),
            model: "openai/mini".into(),
            effort: None,
            speed: None,
        };
        let daemon = Daemon {
            store: Some("/s/state.sqlite".into()),
            socket: Some("/s/agent.sock".into()),
        };
        let text = definition(Path::new("/A/sonny"), &schedule, &daemon).unwrap();
        let job = trigger::Job::read(&text).unwrap();
        assert_eq!(
            job.program,
            args(&[
                "/A/sonny",
                "memory",
                "cleanup",
                "run",
                "--cron",
                "30 3 * * *",
                "--model",
                "openai/mini"
            ])
        );
        assert!(!text.contains("budget"), "{text}");
        assert!(job.generation.is_some());
        assert_eq!(
            job.calendar,
            [trigger::Entry {
                hour: Some(3),
                minute: Some(30),
                ..trigger::Entry::default()
            }]
        );
        assert!(
            job.environment
                .contains(&("AGENT_STORE".into(), "/s/state.sqlite".into()))
        );
        // No automation: its name is none an automation can take.
        assert!(trigger::valid_name(JOB).is_err());
        assert_eq!(scheduled(&places), None);
        std::fs::create_dir_all(&places.jobs).unwrap();
        std::fs::write(super::job(&places), &text).unwrap();
        assert_eq!(scheduled(&places), Some(schedule));
        assert_eq!(trigger::list(&places, None)["automations"], json!([]));
        // Unscheduled, it is gone; again, it says it is not there.
        unschedule(&home).unwrap();
        assert_eq!(scheduled(&places), None);
        assert!(unschedule(&home).unwrap_err().starts_with("not_scheduled"));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn only_sonnys_cleanup_automation_moves_keeping_its_time_model_and_daemon() {
        let program = |flags: &[&str], message: &str| -> Vec<String> {
            let mut program = args(&["/A/sonny", trigger::FIRE_FLAG, "--name", "memory-cleanup"]);
            program.extend(args(flags));
            program.extend(args(&["--", message]));
            program
        };
        let ask = agent_client::memory::CLEANUP_ASK;
        let fresh = program(
            &[
                "--start",
                "memory-cleanup",
                "--model",
                "anthropic/opus",
                "--effort",
                "high",
                "--speed",
                "fast",
                "--fresh",
                "1",
                "--when",
                "cron 15 2 * * *",
                "--turn-budget-tokens",
                "1000000",
                "--store",
                "/s/state.sqlite",
                "--socket",
                "/s/agent.sock",
            ],
            ask,
        );
        assert_eq!(
            moving(&fresh, Some("openai/mini")),
            Moving::To(
                Schedule {
                    cron: "15 2 * * *".into(),
                    model: "anthropic/opus".into(),
                    effort: Some("high".into()),
                    speed: Some("fast".into()),
                },
                Daemon {
                    store: Some("/s/state.sqlite".into()),
                    socket: Some("/s/agent.sock".into()),
                }
            )
        );
        // One that messaged its agent named no model: the lead's, once
        // there is a lead.
        let bot = program(
            &[
                "--bot",
                "memory-cleanup",
                "--bot-id",
                "7",
                "--when",
                "cron 0 4 * * *",
            ],
            ask,
        );
        assert!(matches!(
            moving(&bot, Some("openai/mini")),
            Moving::To(Schedule { ref model, ref cron, .. }, _) if model == "openai/mini" && cron == "0 4 * * *"
        ));
        assert_eq!(moving(&bot, None), Moving::NoModel);
        // The person's own words, by that name: theirs, left.
        let theirs = program(
            &["--bot", "memory-cleanup", "--bot-id", "7"],
            "Tidy my notes.",
        );
        assert_eq!(moving(&theirs, Some("openai/mini")), Moving::NotOurs);
        assert_eq!(moving(&args(&["/bin/sh"]), None), Moving::NotOurs);
    }

    #[test]
    fn a_night_under_way_is_carried_on_though_its_handle_was_never_kept() {
        // A quiet night asks memory first.
        assert!(asks_memory_first(&State::default()));
        // Its ask went, but the run stopped before it kept the turn: the
        // turn may have committed everything, so memory says unchanged,
        // and the night is carried on all the same.
        let state = State {
            running: Some(Night {
                n: 3,
                bot: "memory-cleanup-3".into(),
                id: Some(7),
                ..Night::default()
            }),
            ..State::default()
        };
        assert!(!asks_memory_first(&state));
    }

    #[test]
    fn a_nights_agent_is_the_cleanups_on_its_store() {
        let home = home("nights");
        let night = |n: u64, id: i64| Night {
            n,
            bot: format!("memory-cleanup-{n}"),
            id: Some(id),
            store_id: Some("00ab".into()),
            ..Night::default()
        };
        let state = State {
            next: 4,
            running: Some(Night {
                bot: ".memory-cleanup-3".into(),
                ..night(3, 30)
            }),
            last: Some(night(2, 20)),
            ..State::default()
        };
        keep(&home, &state).unwrap();
        assert_eq!(read_state(&home), state);
        for (bot, id) in [(".memory-cleanup-3", 30), ("memory-cleanup-2", 20)] {
            assert!(night_of(&home, Some("00ab"), bot, id));
            assert!(night_of(&home, None, bot, id));
        }
        assert!(
            !night_of(&home, Some("ffff"), ".memory-cleanup-3", 30),
            "another store"
        );
        assert!(
            !night_of(&home, Some("00ab"), ".memory-cleanup-3", 31),
            "another agent"
        );
        assert!(!night_of(&home, Some("00ab"), "memory-cleanup-3", 30));
        assert!(!night_of(&home, Some("00ab"), ".memory-cleanup-2", 20));
        assert!(!night_of(&home, Some("00ab"), "memory-cleanup", 30));
        assert!(!night_of(&home, Some("00ab"), "p.lead", 30));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn a_night_replays_only_its_wait_and_guarded_close_after_a_lost_answer() {
        let home = home("close-lost");
        let schedule = asked(&args(&["--model", "openai/mini"]), None).unwrap();
        let night = Night {
            n: 12,
            // This name predates the internal prefix. Keep the exact handle,
            // never rediscover an agent from its number.
            bot: "memory-cleanup-12".into(),
            id: Some(71),
            handle: Some("memory-cleanup-12/19".into()),
            store_id: Some("test".into()),
            ..Night::default()
        };
        let mut state = State {
            running: Some(night.clone()),
            next: 13,
            ..State::default()
        };
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = asked.clone();
        let client = on_store(move |r| {
            let mut log = log.lock().unwrap();
            log.push(r.clone());
            match r["op"].as_str() {
                Some("wait") => json!({"results":{"memory-cleanup-12/19":{"status":"completed"}}}),
                Some("close") if log.len() == 2 => json!({"error":"daemon_disconnected"}),
                Some("close") => json!({"error":"close_condition_failed"}),
                other => panic!("unexpected {other:?}"),
            }
        })
        .await;
        assert!(
            tonight(&client, &home, &schedule, &mut state)
                .await
                .is_err()
        );
        let mut state = read_state(&home);
        assert!(!asks_memory_first(&state));
        assert_eq!(state.running, Some(night));
        tonight(&client, &home, &schedule, &mut state)
            .await
            .unwrap();
        assert!(state.running.is_none());
        assert_eq!(state.last.unwrap().ended.as_deref(), Some("completed"));
        let log = asked.lock().unwrap();
        assert_eq!(log.len(), 4);
        for attempt in log.as_chunks::<2>().0 {
            assert_eq!(attempt[0]["handles"], json!(["memory-cleanup-12/19"]));
            assert_eq!(attempt[1]["op"], "close");
            assert_eq!(attempt[1]["bot"], "memory-cleanup-12");
            assert_eq!(attempt[1]["bot_id"], 71);
            assert_eq!(attempt[1]["if_completed_turn"], 19);
        }
        std::fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn a_pending_or_failed_night_is_never_closed_or_deleted() {
        let home = home("night-failed");
        let schedule = asked(&args(&["--model", "openai/mini"]), None).unwrap();
        let mut state = State {
            running: Some(Night {
                n: 4,
                bot: ".memory-cleanup-4".into(),
                id: Some(44),
                store_id: Some("test".into()),
                handle: Some(".memory-cleanup-4/55".into()),
                ..Night::default()
            }),
            next: 5,
            ..State::default()
        };
        for result in [
            json!({"pending":true}),
            json!({"status":"failed","error":"provider_failed"}),
        ] {
            let pending = result["pending"] == true;
            let client = on_store(move |r| {
                assert_eq!(r["op"], "wait");
                json!({"results":{".memory-cleanup-4/55":result}})
            })
            .await;
            tonight(&client, &home, &schedule, &mut state)
                .await
                .unwrap();
            state = read_state(&home);
            assert_eq!(state.running.is_some(), pending);
        }
        assert_eq!(
            state.last.unwrap().ended.as_deref(),
            Some("failed: provider_failed")
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    async fn on_store(answer: impl Fn(&Value) -> Value + Send + 'static) -> std::sync::Arc<Client> {
        crate::tests::daemon_on_store(json!({}), Some("test"), answer)
            .await
            .0
    }

    #[tokio::test]
    async fn a_create_that_failed_keeps_its_night_so_the_next_run_asks_again_the_same() {
        let home = home("create-lost");
        std::fs::create_dir_all(memory_root(&home)).unwrap();
        let schedule = Schedule {
            cron: NIGHTLY.into(),
            model: "openai/mini".into(),
            effort: None,
            speed: None,
        };
        let mut state = State {
            next: 5,
            ..State::default()
        };
        let failing = on_store(|request| match request["op"].as_str() {
            Some("create") => json!({"error": "internal", "detail": "lost"}),
            other => panic!("asked {other:?}"),
        })
        .await;
        assert!(
            tonight(&failing, &home, &schedule, &mut state)
                .await
                .is_err()
        );
        let kept = read_state(&home).running.unwrap();
        assert_eq!((kept.n, kept.id), (5, None));
        // The next run asks under the same request.
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = asked.clone();
        let client = on_store(move |request| {
            seen.lock().unwrap().push(request.clone());
            match request["op"].as_str() {
                Some("create") => json!({"bot_id": 50}),
                Some("submit") => json!({"message": 1, "turn": 1}),
                Some("wait") => {
                    let handle = request["handles"][0].as_str().unwrap().to_owned();
                    json!({"results": {handle: {"status": "completed", "error": null}}})
                }
                _ => json!({}),
            }
        })
        .await;
        let mut state = read_state(&home);
        tonight(&client, &home, &schedule, &mut state)
            .await
            .unwrap();
        let log = asked.lock().unwrap().clone();
        assert_eq!(log[0]["request_id"], "memory-cleanup-night-5");
        assert_eq!(state.last.as_ref().unwrap().n, 5);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn a_night_whose_made_agent_was_deleted_before_its_id_was_kept_takes_the_next_number() {
        let home = home("create-deleted");
        std::fs::create_dir_all(memory_root(&home)).unwrap();
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = asked.clone();
        let client = on_store(move |request| {
            seen.lock().unwrap().push(request.clone());
            match (request["op"].as_str(), request["request_id"].as_str()) {
                (Some("create"), Some("memory-cleanup-night-5")) => {
                    json!({"error": "bot_deleted", "detail": "the agent this request made"})
                }
                (Some("create"), _) => json!({"bot_id": 60}),
                (Some("submit"), _) => json!({"message": 1, "turn": 1}),
                (Some("wait"), _) => {
                    let handle = request["handles"][0].as_str().unwrap().to_owned();
                    json!({"results": {handle: {"status": "completed", "error": null}}})
                }
                _ => json!({}),
            }
        })
        .await;
        let schedule = Schedule {
            cron: NIGHTLY.into(),
            model: "openai/mini".into(),
            effort: None,
            speed: None,
        };
        // A night kept before its agent's id was.
        let mut state = State {
            next: 6,
            running: Some(Night {
                n: 5,
                bot: "memory-cleanup-5".into(),
                ..Night::default()
            }),
            ..State::default()
        };
        tonight(&client, &home, &schedule, &mut state)
            .await
            .unwrap();
        let log = asked.lock().unwrap().clone();
        assert_eq!(log[0]["bot"], "memory-cleanup-5");
        assert_eq!(log[1]["bot"], ".memory-cleanup-6");
        assert_eq!(log[1]["request_id"], "memory-cleanup-night-6");
        let last = state.last.as_ref().unwrap();
        assert_eq!((last.n, last.id), (6, Some(60)));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn a_nights_agent_deleted_before_its_ask_went_ends_that_night_not_every_later_one() {
        let home = home("deleted");
        std::fs::create_dir_all(memory_root(&home)).unwrap();
        let client = on_store(|request| match request["op"].as_str() {
            Some("submit") => json!({"error": "bot_not_found", "detail": "no such bot"}),
            other => panic!("asked {other:?}"),
        })
        .await;
        let schedule = Schedule {
            cron: NIGHTLY.into(),
            model: "openai/mini".into(),
            effort: None,
            speed: None,
        };
        // A run cut short after its agent was made, before its ask went.
        let mut state = State {
            next: 4,
            running: Some(Night {
                n: 3,
                bot: "memory-cleanup-3".into(),
                id: Some(30),
                store_id: Some("test".into()),
                ..Night::default()
            }),
            ..State::default()
        };
        tonight(&client, &home, &schedule, &mut state)
            .await
            .unwrap();
        assert!(state.running.is_none());
        let last = state.last.as_ref().unwrap();
        assert_eq!(
            (last.n, last.ended.as_deref()),
            (3, Some("gone: bot_not_found"))
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn a_night_closes_only_its_own_success_and_preserves_the_night_before() {
        let home = home("tonight");
        std::fs::create_dir_all(memory_root(&home)).unwrap();
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = asked.clone();
        let client = on_store(move |request| {
            seen.lock().unwrap().push(request.clone());
            match request["op"].as_str() {
                Some("create") => json!({"bot_id": 31}),
                Some("submit") => json!({"message": 1, "turn": 1}),
                Some("wait") => {
                    let handle = request["handles"][0].as_str().unwrap().to_owned();
                    json!({"results": {handle: {"status": "completed", "error": null}}})
                }
                _ => json!({}),
            }
        })
        .await;
        let schedule = Schedule {
            cron: NIGHTLY.into(),
            model: "openai/mini".into(),
            effort: None,
            speed: Some("fast".into()),
        };
        let before = Night {
            n: 2,
            bot: "memory-cleanup-2".into(),
            id: Some(20),
            ended: Some("completed".into()),
            ..Night::default()
        };
        let mut state = State {
            next: 3,
            last: Some(before),
            ..State::default()
        };
        tonight(&client, &home, &schedule, &mut state)
            .await
            .unwrap();
        let log = asked.lock().unwrap().clone();
        let ops: Vec<&str> = log.iter().map(|r| r["op"].as_str().unwrap()).collect();
        assert_eq!(ops, ["create", "submit", "wait", "close"]);
        assert_eq!(
            (&log[0]["bot"], &log[0]["workspace"], &log[0]["model"]),
            (
                &json!(".memory-cleanup-3"),
                &json!(memory_root(&home)),
                &json!("openai/mini")
            )
        );
        // At the speed it was scheduled with.
        assert_eq!(log[0]["settings"]["speed"], "fast");
        let submit = &log[1];
        assert_eq!(
            (&submit["bot"], &submit["bot_id"], &submit["prompt"]),
            (
                &json!(".memory-cleanup-3"),
                &json!(31),
                &json!(agent_client::memory::CLEANUP_ASK)
            )
        );
        assert_eq!(submit["request_id"], "memory-cleanup_3");
        // No budget caps its turn.
        assert!(
            submit
                .as_object()
                .unwrap()
                .keys()
                .all(|key| !key.contains("budget")),
            "{submit}"
        );
        assert_eq!(
            (&log[3]["bot"], &log[3]["bot_id"]),
            (&json!(".memory-cleanup-3"), &json!(31))
        );
        assert_eq!(log[3]["if_completed_turn"], 1);
        let kept = read_state(&home);
        assert_eq!(kept, state);
        assert_eq!((kept.next, kept.running), (4, None));
        let last = kept.last.unwrap();
        assert_eq!(
            (last.bot.as_str(), last.id, last.ended.as_deref()),
            (".memory-cleanup-3", Some(31), Some("completed"))
        );
        assert!(crate::project::is_internal(&last.bot));
        // As /background shows it: none while it is not scheduled.
        assert_eq!(row(&home), None);
        std::fs::remove_dir_all(home).unwrap();
    }
}
