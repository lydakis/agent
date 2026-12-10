//! Workflows: a way an agent works, as Claude Code's dynamic workflows
//! are. The agent writes a script (`script`) that runs many fresh agents
//! in code, and hears back once, when it ends. The `workflow` tool starts
//! it; the tool host runs it, on a connection of its own, and the daemon
//! sees only bots, submits and waits.
//!
//! Each `agent()` call makes a worker: a bot the caller made, in its
//! folder (or a worktree of it), under its permissions row and gates, told
//! its folder's rules with what a workflow's worker is told, and given
//! none of the tools that start agents, so a run's fan-out stays where its
//! script says. Workers are no tasks: no tab, no `/status` row, no note to
//! the lead per worker; the run's one message stands in for them.
//!
//! A run is kept in a folder beside the store: `run.json`, the script, an
//! append-only journal and, once it ends, `result.json`. The journal is
//! the run's truth. A worker is named and asked by its call's key, the
//! hash of its prompt and options with how many such calls came before,
//! so asking again, after the host or its connection went, gets the same
//! bot and turn, and a run is picked up by running its script again with
//! each call it recorded answered from the journal. A run resumed from
//! another starts with that one's answers, so only the calls that changed
//! cost model calls.
pub mod schema;
pub mod script;
pub mod view;

use agent_client::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, Semaphore};

pub const NAME: &str = "workflow";

/// What starts the part of a worker's name after its project's: no
/// task's, which `start_task` refuses to start under it.
pub const WORKER: &str = "wf-";

/// How long a run waits to try the daemon again.
const AGAIN: Duration = Duration::from_secs(2);

/// The most of a run's result its message holds; the rest is in its
/// `result.json`.
const TOLD_BYTES: usize = 8 * 1024;

/// A worker's message in `Run::live` while its submission has no answer.
const SUBMITTED: i64 = -1;

/// The statuses of a turn that has ended.
const ENDED: [&str; 3] = ["completed", "failed", "interrupted"];

/// The statuses of a message still waiting in line.
const IN_LINE: [&str; 3] = ["queued", "attached", "ready"];

/// What every worker is told after its folder's rules, as Sonny ships it
/// beside its roles.
const WORKFLOW: &str = include_str!("../../agents/workflow.md");

/// [`WORKFLOW`] without its front matter.
pub(crate) fn told_text() -> &'static str {
    agent_client::policy::front_matter(WORKFLOW).1.trim()
}

/// Whether agents have the `workflow` tool: `[sonny.workflows] enabled`.
pub fn on() -> bool {
    agent_client::config::load().map_or(true, |config| config.sonny.workflows.enabled)
}

/// Whether `bot` is a workflow's worker, by its name.
pub fn is_worker(bot: &str) -> bool {
    worker_project(bot).is_some()
}

/// The project of worker `bot`, named `{project}.wf-{run}-{key}`: all
/// before its last dot, as a project's name may hold dots.
pub fn worker_project(bot: &str) -> Option<&str> {
    bot.rsplit_once('.')
        .filter(|(project, rest)| !project.is_empty() && rest.starts_with(WORKER))
        .map(|(project, _)| project)
}

/// The `workflow` tool, while workflows are on.
pub fn tool() -> Option<Value> {
    on().then(|| {
        json!({
            "name": NAME,
            "answered_by": crate::served::TAG,
            "description": "Run a workflow: a JavaScript plan that runs many fresh agents in code \
                and tells you once, when it ends. For work in many independent pieces (an audit \
                across files, find-then-verify, a migration, research over many sources) or when \
                the person asks for one; scout the work list first. Read the workflow skill \
                before writing one. Agents work in your folder with your permissions, each \
                costing tokens. Returns at once with the run's id.",
            "parameters": {
                "type": "object",
                "properties": {
                    "script": {"type": "string", "minLength": 1,
                        "description": "The script, starting with export const meta. \
                            Saved with the run: write no file for it."},
                    "script_path": {"type": "string", "minLength": 1,
                        "description": "A script file to run instead."},
                    "name": {"type": "string", "minLength": 1,
                        "description": "A saved workflow, .agents/workflows/NAME.js, to run \
                            instead."},
                    "args": {"description": "Any JSON value: the script's args."},
                    "resume_from_run_id": {"type": "string", "minLength": 1,
                        "description": "An earlier run whose answers to unchanged agent() \
                            calls this run reuses."},
                    "budget_tokens": {"type": "integer", "minimum": 1,
                        "description": "Only when the person names a token budget; by default a run has none. The run's budget.total, in output tokens."},
                    "stop": {"type": "string", "minLength": 1,
                        "description": "A run's id to end now, given alone."}
                },
                "additionalProperties": false
            }
        })
    })
}

/// Where the runs of the daemon of `store` are kept.
pub fn runs(store: &Path) -> PathBuf {
    let store = agent_client::socket::canonical_store(store).unwrap_or_else(|_| store.to_owned());
    let mut dir = store.into_os_string();
    dir.push(".workflows");
    PathBuf::from(dir)
}

/// What a run was started with, which a host that picks it up again reads.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Plan {
    id: String,
    /// The agent that started it, by name and id, and its turn that did.
    caller: String,
    caller_id: i64,
    turn: i64,
    /// The project its workers are named in, and its lead's folder, whose
    /// roles they are told.
    project: String,
    roles: PathBuf,
    /// The caller's folder, where its workers work.
    workspace: PathBuf,
    model: String,
    effort: Option<String>,
    /// The calling turn's speed; none is standard.
    speed: Option<String>,
    /// The caller's permissions row, whose sandbox its workers get, held
    /// to the caller's own settings as it was when the run started.
    mode: String,
    held: Value,
    state: Option<String>,
    args: Value,
    budget: Option<u64>,
    meta: Value,
    resumed_from: Option<String>,
    started_ms: u64,
    max_agents: u64,
    at_once: usize,
}

/// A run going on in this host.
struct Run {
    plan: Plan,
    /// None when it could not be read again: the run is then broken, and
    /// ends failed through `finish`, its workers interrupted.
    script: Option<script::Script>,
    dir: PathBuf,
    store: PathBuf,
    socket: PathBuf,
    /// Set by `stop`: the script is interrupted and the run ends stopped.
    stopping: AtomicBool,
    /// Woken when the run is to stop, or its connection is lost.
    halt: Notify,
    /// The recorded answers, by call key, and whether each came from the
    /// run it was resumed from.
    answers: Mutex<HashMap<String, Answer>>,
    spent: AtomicU64,
    /// Workers whose turn runs, by name, for `stop`.
    live: Mutex<HashMap<String, i64>>,
    /// Workers given a worktree, cleaned up once the run ends.
    trees: Mutex<BTreeSet<String>>,
    /// Held while a worktree is made, which a cancelled call does not
    /// stop: the run's end waits for every one.
    making: Arc<tokio::sync::RwLock<()>>,
    /// Instructions composed, by folder and profile: once a run.
    told: Mutex<HashMap<(PathBuf, Option<String>), Told>>,
    /// Its journal, opened to append: none when it could not be opened. A
    /// line it cannot take ends the run failed, as [`Run::broken`] says.
    journal: Mutex<Option<std::fs::File>>,
    /// Why the journal last refused a line: the run ends failed, saying so,
    /// since what it does next could not be picked up again.
    broken: Mutex<Option<String>>,
}

/// What a worker in a folder is told, and its profile's model and tools.
#[derive(Clone)]
struct Told {
    instructions: String,
    model: Option<String>,
    tools: Option<Vec<String>>,
    /// The tools its profile takes away, the daemon's or Sonny's.
    disallowed_tools: Option<Vec<String>>,
    sandbox: Option<String>,
}

/// The runs going on in this host, by id.
static RUNS: LazyLock<Mutex<HashMap<String, Arc<Run>>>> = LazyLock::new(Mutex::default);

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn str_of(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

/// Whether `error` is the connection's, not the request's: a request that
/// could not be written (`io`) is lost as one whose answer never came.
fn lost(error: &agent_client::Error) -> bool {
    matches!(
        error.code.as_str(),
        "daemon_disconnected" | "daemon_unavailable" | "daemon_connect_timeout" | "io"
    )
}

/// A `workflow` call: a run started, or stopped.
pub async fn call(
    client: &Arc<Client>,
    call: &Value,
    store: &Path,
    socket: &Path,
) -> Result<Value, (&'static str, String)> {
    let refused = |detail: String| ("workflow_refused", detail);
    let arguments = &call["arguments"];
    let bot = str_of(&call["bot"]);
    let record = client
        .request("inspect", json!({"bot": bot, "lean": true}))
        .await
        .map_err(|e| ("caller_unknown", e.to_string()))?;
    if crate::side_copy(&record).is_some() {
        return Err(refused(
            "a side chat runs no workflows; ask in its agent's own conversation".into(),
        ));
    }
    if let Some(id) = arguments["stop"].as_str() {
        return stop(client, &bot, id)
            .await
            .map(Value::String)
            .map_err(refused);
    }
    if !on() {
        return Err(refused(
            "workflows are off: [sonny.workflows] enabled = false in ~/.agent/config.toml".into(),
        ));
    }
    if is_worker(&bot) {
        return Err(refused(
            "a workflow's agent starts no workflows; return what you found".into(),
        ));
    }
    if !crate::approvals::may_run(&record, NAME) {
        return Err((
            "escalation_refused",
            format!(
                "{NAME} acts outside your sandbox, and no one reviews calls for you; do without it"
            ),
        ));
    }
    // A worker is one generation below the caller: refused as a start
    // would be, before anything is made.
    let depth = record["depth"].as_u64().unwrap_or(0);
    if let Some(most) = client.max_depth().filter(|most| depth >= *most) {
        return Err(refused(format!(
            "a workflow's agents would be {} generations below the agent that starts your line, \
             and the daemon's max_depth is {most}: do this work yourself",
            depth + 1
        )));
    }
    let config = agent_client::config::load()
        .map_err(refused)?
        .sonny
        .workflows;
    // A place among the runs is held from here, so calls at once never
    // start more than max_runs between them.
    let _seat = {
        let runs = RUNS.lock().unwrap();
        let going = runs.len() as u64 + STARTING.load(Ordering::SeqCst);
        if going >= config.max_runs {
            return Err(refused(format!(
                "{going} workflows are running, the most at once ([sonny.workflows] \
                 max_runs); wait for one to end"
            )));
        }
        STARTING.fetch_add(1, Ordering::SeqCst);
        Seat
    };
    // As the calling turn runs: its folder, model, effort and speed, which a
    // choice for that turn alone may make other than the bot's own.
    let turn = call["turn"].as_i64().unwrap_or(0);
    let running = crate::served::running_turn(client, &bot, turn)
        .await
        .map_err(|e| ("caller_unknown", e))?;
    let (workspace, model, effort, speed) = crate::served::as_running(&running, &record);
    let workspace = PathBuf::from(workspace);
    let (project, roles) = line_of(client, &record).await;
    let source = source_of(arguments, &workspace, &roles).map_err(refused)?;
    let script = script::read(&source).map_err(refused)?;
    let budget = match &arguments["budget_tokens"] {
        Value::Null => None,
        value => Some(
            value
                .as_u64()
                .filter(|n| *n > 0)
                .ok_or_else(|| refused("budget_tokens is a whole number, 1 or more".into()))?,
        ),
    };
    let dir_of = runs(store);
    let resumed_from = match arguments["resume_from_run_id"].as_str() {
        Some(id) => {
            let earlier = read_plan(&dir_of.join(valid_id(id).map_err(refused)?))
                .map_err(|e| refused(format!("no run {id} to resume: {e}")))?;
            if earlier.caller != bot && earlier.project != project {
                return Err(refused(format!(
                    "run {id} is {}'s, of another project",
                    earlier.caller
                )));
            }
            Some(earlier.id)
        }
        None => None,
    };
    let id = fresh_id(&dir_of);
    let plan = Plan {
        id: id.clone(),
        caller: bot.clone(),
        caller_id: record["bot_id"].as_i64().unwrap_or(0),
        turn,
        project,
        roles,
        workspace,
        model,
        effort,
        speed,
        mode: crate::approvals::mode(&record)
            .unwrap_or_else(crate::approvals::default)
            .to_owned(),
        state: crate::state::of(&record, &bot),
        held: json!({"settings": record["settings"]}),
        args: arguments.get("args").cloned().unwrap_or(Value::Null),
        budget,
        meta: script.meta.clone(),
        resumed_from,
        started_ms: now_ms(),
        max_agents: config.max_agents,
        at_once: config.at_once(),
    };
    let dir = dir_of.join(&id);
    let made = tokio::task::spawn_blocking({
        let (dir, plan, source, from) = (
            dir.clone(),
            plan.clone(),
            source.clone(),
            plan.resumed_from.clone().map(|from| dir_of.join(from)),
        );
        move || make(&dir, &plan, &source, from.as_deref())
    })
    .await
    .map_err(|e| refused(e.to_string()))?;
    made.map_err(|e| refused(format!("{}: {e}", dir.display())))?;
    let run = load(&dir, store, socket).map_err(refused)?;
    if let Some(why) = run.broken.lock().unwrap().clone() {
        return Err(refused(why));
    }
    let name = (run.script.as_ref()).map_or(String::new(), |script| script.name().to_owned());
    start(run);
    let reused = match &plan.resumed_from {
        Some(from) => {
            format!(" Calls unchanged since run {from} are answered from it, without a model call.")
        }
        None => String::new(),
    };
    Ok(Value::String(format!(
        "Started workflow {name} as run {id}.{reused} You hear back once, when it ends, in a \
         message from the workflow; carry on meanwhile. Its script is saved at {}: to change a \
         step and run it again, edit that file and call workflow with script_path and \
         resume_from_run_id \"{id}\". To end it early, call workflow with stop \"{id}\".",
        dir.join("script.js").display()
    )))
}

/// The project `record`'s line is in, and its lead's folder: the lead's
/// own for a lead, else that of the nearest lead that made it; with no
/// lead, its name's first part and its own folder.
async fn line_of(client: &Client, record: &Value) -> (String, PathBuf) {
    let own = PathBuf::from(str_of(&record["workspace"]));
    let mut at = record.clone();
    for _ in 0..256 {
        let name = str_of(&at["name"]);
        if let Some(project) = crate::project::lead_project(&name) {
            let folder = at["workspace"].as_str().map(PathBuf::from).unwrap_or(own);
            return (project.to_owned(), folder);
        }
        let Some(by) = at["created_by"].as_str() else {
            break;
        };
        match client
            .request("inspect", json!({"bot": by, "lean": true}))
            .await
        {
            Ok(maker)
                if at["created_by_id"].is_null() || maker["bot_id"] == at["created_by_id"] =>
            {
                at = maker
            }
            _ => break,
        }
    }
    let name = str_of(&record["name"]);
    let project = name.split_once('.').map_or(name.as_str(), |(p, _)| p);
    (project.to_owned(), own)
}

/// The script a call names: given inline, by its file, or saved by name.
fn source_of(arguments: &Value, workspace: &Path, roles: &Path) -> Result<String, String> {
    let given = ["script", "script_path", "name"]
        .iter()
        .filter(|key| arguments[**key].is_string())
        .count();
    if given != 1 {
        return Err("give one of script, script_path or name".into());
    }
    if let Some(script) = arguments["script"].as_str() {
        return Ok(script.to_owned());
    }
    let reference = match arguments["script_path"].as_str() {
        Some(path) => json!({"scriptPath": path}),
        None => arguments["name"].clone(),
    };
    resolve(&reference, workspace, roles).and_then(|path| read_file(&path))
}

/// The file a workflow reference names: a saved workflow's name, found in
/// the project's `.agents/workflows`, the caller's folder's, then the
/// person's; or `{scriptPath}` (`{script_path}` too), from the caller's
/// folder.
fn resolve(reference: &Value, workspace: &Path, roles: &Path) -> Result<PathBuf, String> {
    if let Some(path) = (reference["scriptPath"].as_str()).or(reference["script_path"].as_str()) {
        let path = Path::new(path);
        return Ok(match path.is_absolute() {
            true => path.to_owned(),
            false => workspace.join(path),
        });
    }
    let Some(name) = reference.as_str() else {
        return Err("workflow() takes a saved workflow's name or {scriptPath}".into());
    };
    if !agent_client::config::named(name) {
        return Err(format!(
            "{name:?} is no workflow's name: 1 to 64 letters, digits, _ or -"
        ));
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let places: Vec<PathBuf> = [Some(roles), Some(workspace), home.as_deref()]
        .into_iter()
        .flatten()
        .map(|dir| dir.join(".agents/workflows").join(format!("{name}.js")))
        .collect();
    places
        .iter()
        .find(|path| path.is_file())
        .cloned()
        .ok_or_else(|| {
            format!(
                "no saved workflow {name}: looked for {}",
                places
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
}

fn read_file(path: &Path) -> Result<String, String> {
    let size = std::fs::metadata(path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .len();
    if size > script::SCRIPT_BYTES {
        return Err(format!(
            "{} is {size} bytes, past the {} a script may be",
            path.display(),
            script::SCRIPT_BYTES
        ));
    }
    std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))
}

/// `id` when it can name a run's folder.
fn valid_id(id: &str) -> Result<&str, String> {
    match agent_client::config::named(id) {
        true => Ok(id),
        false => Err(format!("{id:?} is no run's id")),
    }
}

/// A run id no run in `dir` has: eight letters and digits.
fn fresh_id(dir: &Path) -> String {
    use sha2::Digest;
    static MADE: AtomicU64 = AtomicU64::new(0);
    loop {
        let seed = format!(
            "{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
            MADE.fetch_add(1, Ordering::Relaxed)
        );
        let hash = sha2::Sha256::digest(seed.as_bytes());
        let id: String = (hash.iter().take(5))
            .flat_map(|byte| [byte >> 4, byte & 15])
            .take(8)
            .map(|n| char::from_digit(u32::from(n), 16).unwrap_or('0'))
            .collect();
        if !dir.join(&id).exists() {
            return id;
        }
    }
}

/// A new run's folder: its plan, its script, and a journal holding the
/// answers of the run it resumes, `from`.
fn make(dir: &Path, plan: &Plan, source: &str, from: Option<&Path>) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join("script.js"), source)?;
    let mut journal = String::new();
    if let Some(from) = from {
        for (key, (value, ..)) in answers_of(from).map_err(std::io::Error::other)? {
            // A worker that failed then runs again.
            if !value.is_null() {
                journal.push_str(
                    &json!({"t": "agent", "key": key, "value": value, "earlier": true}).to_string(),
                );
                journal.push('\n');
            }
        }
    }
    std::fs::write(dir.join("events.jsonl"), journal)?;
    // The plan last: a folder without one is no run, for a host that starts
    // while this one is being made.
    let text = serde_json::to_vec_pretty(plan).map_err(std::io::Error::other)?;
    std::fs::write(dir.join("run.json"), text)
}

fn read_plan(dir: &Path) -> Result<Plan, String> {
    let text = std::fs::read(dir.join("run.json")).map_err(|e| e.to_string())?;
    serde_json::from_slice(&text).map_err(|e| e.to_string())
}

/// The answers the journal in `dir` records, by call key, each with
/// whether it came from an earlier run, and the output tokens this run's
/// own agents spent.
fn answers_of(dir: &Path) -> Result<HashMap<String, Answer>, String> {
    Ok(journal_of(dir)?.answers)
}

/// A call's recorded value, whether an earlier run gave it, and the
/// output tokens it cost this run.
type Answer = (Value, bool, u64);

/// What the journal of a run records.
#[derive(Default)]
struct Journal {
    answers: HashMap<String, Answer>,
    /// Output tokens the run's own agents spent.
    spent: u64,
    /// Whether its last line was cut short, so the next line written
    /// starts on a line of its own.
    cut: bool,
    /// Whether the run was told to stop.
    stopped: bool,
    /// The workers it submitted to.
    submitted: HashSet<String>,
}

/// The journal of the run in `dir`. One that cannot be read is an error,
/// never an empty journal: a run read from nothing would ask every call
/// again.
fn journal_of(dir: &Path) -> Result<Journal, String> {
    let mut journal = Journal::default();
    // Each line is read on its own, from bytes: a line a crash cut short,
    // even inside a character, costs only that line.
    let path = dir.join("events.jsonl");
    let bytes = std::fs::read(&path)
        .map_err(|e| format!("its journal {} could not be read: {e}", path.display()))?;
    journal.cut = bytes.last().is_some_and(|last| *last != b'\n');
    for line in bytes.split(|byte| *byte == b'\n') {
        let Ok(mut entry) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        match entry["t"].as_str() {
            Some("stop") => journal.stopped = true,
            Some("submit") => {
                journal.submitted.insert(str_of(&entry["worker"]));
            }
            _ => {}
        }
        if entry["t"] != "agent" {
            continue;
        }
        let earlier = entry["earlier"] == true;
        let tokens = match earlier {
            true => 0,
            false => entry["output_tokens"].as_u64().unwrap_or(0),
        };
        journal.spent += tokens;
        journal.answers.insert(
            str_of(&entry["key"]),
            (entry["value"].take(), earlier, tokens),
        );
    }
    Ok(journal)
}

/// The run kept in `dir`, read to go on.
fn load(dir: &Path, store: &Path, socket: &Path) -> Result<Arc<Run>, String> {
    let plan = read_plan(dir)?;
    let script = read_file(&dir.join("script.js")).and_then(|source| script::read(&source));
    let Journal {
        answers,
        spent,
        cut,
        stopped,
        submitted,
    } = journal_of(dir)?;
    // Workers it submitted to and has no answer from may still run: known,
    // so a stop or end interrupts them and a replay takes them up again.
    let worker = |key: &String| format!("{}.{WORKER}{}-{key}", plan.project, plan.id);
    let answered: HashSet<String> = answers.keys().map(worker).collect();
    let live: HashMap<String, i64> = (submitted.into_iter())
        .filter(|bot| !answered.contains(bot))
        .map(|bot| (bot, SUBMITTED))
        .collect();
    // A journal it can read but not write still loads, broken: a run picked
    // up again then ends failed through `finish`, which interrupts the
    // workers it knows of, and a new one is refused (`run`).
    let path = dir.join("events.jsonl");
    let unwritable =
        |e: std::io::Error| format!("its journal {} could not be written: {e}", path.display());
    let opened = std::fs::OpenOptions::new().append(true).open(&path);
    let opened = opened.and_then(|mut file| match cut {
        true => file.write_all(b"\n").map(|()| file),
        false => Ok(file),
    });
    let (journal, broken) = match opened {
        Ok(file) => (Some(file), None),
        Err(e) => (None, Some(unwritable(e))),
    };
    // So does a script that no longer reads: the workers its journal
    // knows of may still run.
    let (script, broken) = match script {
        Ok(script) => (Some(script), broken),
        Err(why) => (
            None,
            broken.or(Some(format!("its script could not be read again: {why}"))),
        ),
    };
    Ok(Arc::new(Run {
        script,
        dir: dir.to_owned(),
        store: store.to_owned(),
        socket: socket.to_owned(),
        // A stop the run was told of before the host went away still holds.
        stopping: AtomicBool::new(stopped),
        halt: Notify::new(),
        answers: Mutex::new(answers),
        spent: AtomicU64::new(spent),
        live: Mutex::new(live),
        // Its workers' worktrees, which its answers no longer make.
        trees: Mutex::new(crate::task::worker_trees(
            &plan.workspace,
            &format!("{}.{WORKER}{}-", plan.project, plan.id),
        )),
        making: Arc::default(),
        told: Mutex::default(),
        journal: Mutex::new(journal),
        broken: Mutex::new(broken),
        plan,
    }))
}

/// Go on with the runs of the daemon of `store` that had not ended when
/// the host last stopped, and tell each caller whose run ended but was not
/// told: called once, as the host starts.
pub fn resume(store: PathBuf, socket: PathBuf) {
    let dir = runs(&store);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let ended = std::fs::read(path.join("result.json"))
            .ok()
            .and_then(|text| serde_json::from_slice::<Value>(&text).ok())
            .filter(Value::is_object);
        match ended {
            Some(result) => {
                if result["told"] == false
                    && let Ok(plan) = read_plan(&path)
                {
                    deliver(plan, result, path, socket.clone());
                }
            }
            // Unended, or its ending never written whole: run again. One
            // that cannot be picked up ends failed, saying why: one whose
            // journal cannot be written, or whose script no longer reads, is
            // loaded broken and ends through `finish`, its workers
            // interrupted; this is one whose journal cannot be read, so
            // whose workers' turns are unknown. Its workers, known by their
            // names, are closed all the same before it is recorded ended.
            None => match load(&path, &store, &socket) {
                Ok(run) => {
                    let _ = run.note(json!({"t": "replay", "at_ms": now_ms()}));
                    start(run);
                }
                Err(why) => {
                    if let Ok(plan) = read_plan(&path) {
                        let socket = socket.clone();
                        tokio::spawn(async move {
                            close_workers(&plan, &socket, None).await;
                            let mut ended = json!({"status": "failed", "result": null,
                                "error": format!("the run could not be picked up again: {why}"),
                                "agents": 0, "nulls": 0, "reused": 0, "output_tokens": 0,
                                "kept": [], "ended_ms": now_ms(), "told": false});
                            let kept = keep_result(&path, &ended);
                            unsaved(&mut ended, kept);
                            deliver(plan, ended, path, socket);
                        });
                    }
                }
            },
        }
    }
}

/// Calls past the check on `max_runs` whose run has not started yet.
static STARTING: AtomicU64 = AtomicU64::new(0);

/// One of [`STARTING`], given back however its call ends.
struct Seat;

impl Drop for Seat {
    fn drop(&mut self) {
        STARTING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Run `run` to its end, as one of this host's.
fn start(run: Arc<Run>) {
    RUNS.lock()
        .unwrap()
        .insert(run.plan.id.clone(), Arc::clone(&run));
    tokio::spawn(drive(run));
}

/// `stop`: the run `id` ends as stopped, its workers' turns interrupted.
/// Only its caller stops it, or the lead of its project.
async fn stop(client: &Client, caller: &str, id: &str) -> Result<String, String> {
    let run = RUNS.lock().unwrap().get(id).cloned();
    let Some(run) = run else {
        return Err(format!("no workflow {id} is running"));
    };
    let lead = crate::project::lead_project(caller) == Some(run.plan.project.as_str());
    if run.plan.caller != caller && !lead {
        return Err(format!("run {id} is {}'s to stop", run.plan.caller));
    }
    // Kept before it is acknowledged, so a host that goes away before
    // the run ends still ends it stopped. A stop the journal refused still
    // stops it, and the run ends failed, saying why.
    let kept = run.note(json!({"t": "stop", "at_ms": now_ms()}));
    run.stopping.store(true, Ordering::SeqCst);
    run.halt.notify_waiters();
    let (stopped, _) = run.interrupt(client).await;
    let mut said = format!(
        "Stopping workflow {} (run {id}): {stopped} running agent{} interrupted. You hear back \
         once it has ended, with what finished.",
        (run.script.as_ref()).map_or(run.plan.id.as_str(), |script| script.name()),
        if stopped == 1 { "" } else { "s" }
    );
    if let Err(why) = kept {
        said.push_str(&format!(
            " The stop was not saved ({why}), so the run ends failed rather than stopped."
        ));
    }
    Ok(said)
}

impl Run {
    /// Add `line` to the journal. A line it cannot take halts the run,
    /// which then ends failed, saying why: its steps from here on could
    /// not be picked up again.
    fn note(&self, line: Value) -> Result<(), String> {
        let mut text = line.to_string();
        text.push('\n');
        let written = match self.journal.lock().unwrap().as_mut() {
            Some(file) => file.write_all(text.as_bytes()),
            None => Err(std::io::Error::other("it is not open")),
        };
        written.map_err(|e| {
            let why = format!(
                "its journal {} could not be written: {e}",
                self.dir.join("events.jsonl").display()
            );
            self.broken
                .lock()
                .unwrap()
                .get_or_insert_with(|| why.clone());
            self.halt.notify_waiters();
            why
        })
    }

    /// Whether the run is to stop: it was told to, or its journal broke.
    fn stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst) || self.broken.lock().unwrap().is_some()
    }

    /// Interrupt every worker whose turn runs: how many there were, and
    /// whether the daemon heard about each one.
    async fn interrupt(&self, client: &Client) -> (usize, bool) {
        let live: Vec<(String, i64)> = (self.live.lock().unwrap().iter())
            .map(|(bot, turn)| (bot.clone(), *turn))
            .collect();
        let mut heard = true;
        for (bot, turn) in &live {
            // A submission whose answer never came: each of its worker's
            // turns not yet ended and messages still in line.
            let turns = match *turn {
                SUBMITTED => match Self::pending(client, bot).await {
                    Ok(pending) => pending.into_iter().map(|(number, _)| number).collect(),
                    Err(error) => {
                        heard &= !lost(&error);
                        Vec::new()
                    }
                },
                turn => vec![turn],
            };
            for turn in turns {
                if let Err(error) = client
                    .request("interrupt", json!({"bot": bot, "turn": turn}))
                    .await
                {
                    heard &= !lost(&error);
                }
            }
        }
        (live.len(), heard)
    }

    /// The output tokens of every turn of the workers whose calls were
    /// never answered, which no answer has counted: once interrupted, what
    /// each turn spent. None when the connection is lost on the way.
    async fn unanswered(&self, client: &Client) -> Option<u64> {
        let workers: Vec<String> = self.live.lock().unwrap().keys().cloned().collect();
        let mut spent = 0;
        for bot in workers {
            match client
                .request("turns", json!({"bot": bot, "newest": true, "limit": 16}))
                .await
            {
                Ok(page) => {
                    for turn in page["turns"].as_array().into_iter().flatten() {
                        // Interrupted, a turn may still be counting what it
                        // spent: read once it has ended.
                        let ended = ENDED.contains(&turn["status"].as_str().unwrap_or(""));
                        let tokens = match (ended, turn["handle"].as_str()) {
                            (false, Some(handle)) => match Self::ended(client, handle).await {
                                Ok(turn) => turn["output_tokens"].as_u64(),
                                Err(error) if lost(&error) => return None,
                                Err(_) => turn["output_tokens"].as_u64(),
                            },
                            _ => turn["output_tokens"].as_u64(),
                        };
                        spent += tokens.unwrap_or(0);
                    }
                }
                Err(error) if lost(&error) => return None,
                Err(_) => {}
            }
        }
        Some(spent)
    }

    /// The turn `handle` names, once it has ended.
    /// `bot`'s turns not yet ended and messages still in line, each by
    /// its number and handle.
    async fn pending(
        client: &Client,
        bot: &str,
    ) -> Result<Vec<(i64, String)>, agent_client::Error> {
        let page =
            |op: &'static str| client.request(op, json!({"bot": bot, "newest": true, "limit": 8}));
        let (turns, messages) = (page("turns").await?, page("messages").await?);
        let runs = (turns["turns"].as_array().into_iter().flatten())
            .filter(|turn| !ENDED.contains(&turn["status"].as_str().unwrap_or("")));
        let waiting = (messages["messages"].as_array().into_iter().flatten())
            .filter(|message| IN_LINE.contains(&message["status"].as_str().unwrap_or("")));
        Ok(runs
            .chain(waiting)
            .filter_map(|row| {
                Some((
                    row["turn"].as_i64().or(row["message"].as_i64())?,
                    row["handle"].as_str()?.to_owned(),
                ))
            })
            .collect())
    }

    async fn ended(client: &Client, handle: &str) -> Result<Value, agent_client::Error> {
        loop {
            let mut waited = client.request("wait", json!({"handles": [handle]})).await?;
            if waited["results"][handle]["pending"] != true {
                return Ok(waited["results"][handle].take());
            }
        }
    }

    /// What a worker in `dir`, as profile `role`, is told: composed once a
    /// run for each.
    async fn told(&self, dir: &Path, role: Option<&str>) -> Result<Told, String> {
        let key = (dir.to_owned(), role.map(str::to_owned));
        if let Some(told) = self.told.lock().unwrap().get(&key) {
            return Ok(told.clone());
        }
        let (dir, roles, role) = (
            dir.to_owned(),
            self.plan.roles.clone(),
            role.map(str::to_owned),
        );
        let told = tokio::task::spawn_blocking(move || compose(&dir, &roles, role.as_deref()))
            .await
            .map_err(|e| e.to_string())??;
        self.told.lock().unwrap().insert(key, told.clone());
        Ok(told)
    }
}

/// What a worker in `dir` is told: the folder's rules and skills, the
/// memory of the project whose lead's folder is `roles`, the profile
/// `role` from there when given, and [`WORKFLOW`].
fn compose(dir: &Path, roles: &Path, role: Option<&str>) -> Result<Told, String> {
    let memory = agent_client::policy::memory_indexes(roles).map_err(|e| e.to_string())?;
    let role = role
        .map(|name| crate::project::profile(roles, name))
        .transpose()?;
    let composed = agent_client::policy::hiding(&agent_client::hidden::known(), || {
        agent_client::policy::instructions_before(
            dir,
            role.as_ref(),
            &memory,
            crate::project::end_room(told_text()),
        )
    })
    .map_err(|e| format!("{}: {e}", e.code()))?;
    Ok(Told {
        instructions: crate::project::ended(&composed.text, told_text()),
        model: role.as_ref().and_then(|role| role.model.clone()),
        sandbox: role.as_ref().and_then(|role| role.sandbox.clone()),
        disallowed_tools: role.as_ref().and_then(|role| role.disallowed_tools.clone()),
        tools: role.and_then(|role| role.tools),
    })
}

/// The model, effort and speed of a worker asked `asked`, whose profile
/// names `role`, in the project `info`: what it names, its profile's model
/// as a role's, else what a task its caller started would run, the caller
/// as the lead ([`crate::task::picks`]).
fn picks(
    info: &Value,
    config: &agent_client::config::Config,
    asked: &Opts,
    role: Option<String>,
    plan: &Plan,
) -> (String, Option<String>, Option<String>) {
    let named = crate::task::Picks {
        model: asked.model.clone().or(role),
        effort: asked.effort.clone(),
        speed: asked.speed.clone(),
    };
    let caller = crate::task::Picks {
        model: Some(plan.model.clone()),
        effort: plan.effort.clone(),
        speed: plan.speed.clone(),
    };
    let task = crate::task::Picks {
        model: None,
        effort: config.sonny.task_effort.clone(),
        speed: config.sonny.task_speed.clone(),
    };
    let picked = crate::task::picks(info, named, caller, task);
    let model = picked.model.unwrap_or_else(|| plan.model.clone());
    (model, picked.effort, picked.speed)
}

/// One go at running a run's script, on one connection: a lost connection
/// ends it, and the run is run again on the next.
struct Attempt {
    run: Arc<Run>,
    client: Arc<Client>,
    slots: Semaphore,
    /// Workers a lost connection left running, until their calls reach
    /// them again.
    survivors: Mutex<HashSet<String>>,
    /// The survivors one of `slots` is held back for, at most `at_once`:
    /// given back as each one's call ends, or as its turn ends first, so a
    /// script that has not reached it yet is never kept waiting on it.
    reserved: Mutex<HashSet<String>>,
    /// How many calls of each key came before, this go.
    seen: Mutex<HashMap<String, usize>>,
    calls: AtomicU64,
    nulls: AtomicU64,
    reused: AtomicU64,
    /// The output tokens `budget.spent()` shows.
    shown: AtomicU64,
    lost: AtomicBool,
}

/// A call's place among a run's `at_once`.
enum Slot<'a> {
    Taken(#[allow(dead_code)] tokio::sync::SemaphorePermit<'a>),
    /// A survivor's, given back to the run when its call ends if the run
    /// held one back for it.
    Held(&'a Semaphore, bool),
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        if let Slot::Held(slots, true) = self {
            slots.add_permits(1);
        }
    }
}

/// The options an `agent()` call takes, Claude Code's; others are left
/// as it leaves them, though they are part of the call's key.
#[derive(Default)]
struct Opts {
    label: Option<String>,
    phase: Option<String>,
    schema: Option<Value>,
    model: Option<String>,
    effort: Option<String>,
    speed: Option<String>,
    worktree: bool,
    agent_type: Option<String>,
}

impl Opts {
    fn of(opts: &Value) -> Result<Opts, String> {
        let text = |key: &str| -> Result<Option<String>, String> {
            match &opts[key] {
                Value::Null => Ok(None),
                Value::String(text) if !text.trim().is_empty() => Ok(Some(text.clone())),
                _ => Err(format!("agent()'s {key} is a string")),
            }
        };
        let worktree = match &opts["isolation"] {
            Value::Null => false,
            value if value == "worktree" => true,
            _ => return Err("agent()'s isolation is 'worktree' or left out".into()),
        };
        let schema = match &opts["schema"] {
            Value::Null => None,
            schema => {
                schema::check(schema)?;
                Some(schema.clone())
            }
        };
        Ok(Opts {
            label: text("label")?,
            phase: text("phase")?,
            schema,
            model: text("model")?,
            effort: text("effort")?,
            speed: text("speed")?,
            worktree,
            agent_type: text("agentType")?,
        })
    }
}

/// The key of an `agent()` call: a hash of its prompt and its options but
/// the label and phase, which only say where it shows.
fn key_of(prompt: &str, opts: &Value) -> String {
    use sha2::Digest;
    let mut kept = opts.clone();
    if let Value::Object(fields) = &mut kept {
        fields.remove("label");
        fields.remove("phase");
    }
    let mut hash = sha2::Sha256::new();
    hash.update(prompt.as_bytes());
    hash.update([0]);
    hash.update(canonical(&kept).as_bytes());
    hash.finalize()
        .iter()
        .take(6)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// `value` as JSON with each object's keys in order.
fn canonical(value: &Value) -> String {
    match value {
        Value::Object(fields) => {
            let mut keys: Vec<&String> = fields.keys().collect();
            keys.sort();
            let inner: Vec<String> = keys
                .into_iter()
                .map(|key| format!("{}:{}", json!(key), canonical(&fields[key])))
                .collect();
            format!("{{{}}}", inner.join(","))
        }
        Value::Array(items) => {
            format!(
                "[{}]",
                items.iter().map(canonical).collect::<Vec<_>>().join(",")
            )
        }
        other => other.to_string(),
    }
}

/// Why a worker gave no value.
enum Trouble {
    /// The connection went: the run is picked up on the next.
    Lost,
    /// What `agent()` throws.
    Thrown(String),
}

impl script::Host for Attempt {
    async fn agent(self: Arc<Self>, prompt: String, opts: Value) -> Result<Value, String> {
        let run = Arc::clone(&self.run);
        let asked = Opts::of(&opts)?;
        let key = key_of(&prompt, &opts);
        let key = {
            let mut seen = self.seen.lock().unwrap();
            let before = seen.entry(key.clone()).or_default();
            *before += 1;
            match *before {
                1 => key,
                n => format!("{key}-{}", n - 1),
            }
        };
        let calls = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if calls > run.plan.max_agents {
            return Err(format!(
                "this run has started {} agents, the most one run starts ([sonny.workflows] \
                 max_agents)",
                run.plan.max_agents
            ));
        }
        let answered = run.answers.lock().unwrap().get(&key).cloned();
        if let Some((value, earlier, tokens)) = answered {
            // What the script sees spent grows as its calls are answered
            // again, as it did the first time.
            self.shown.fetch_add(tokens, Ordering::SeqCst);
            if earlier {
                self.reused.fetch_add(1, Ordering::SeqCst);
            }
            if value.is_null() {
                self.nulls.fetch_add(1, Ordering::SeqCst);
            }
            return Ok(value);
        }
        let worker = format!("{}.{WORKER}{}-{key}", run.plan.project, run.plan.id);
        // Checked once a slot is free: calls queued behind it start no
        // worker once the run is stopping or its budget is spent. A worker
        // still running from before has its slot already.
        let survived = self.survivors.lock().unwrap().remove(&worker);
        let _slot = match survived {
            // Given back once, by whichever ends first: its call or its turn.
            true => Slot::Held(&self.slots, self.reserved.lock().unwrap().remove(&worker)),
            false => Slot::Taken(self.slots.acquire().await.map_err(|e| e.to_string())?),
        };
        if run.stopping() {
            return Err("the workflow is stopping".into());
        }
        // A worker the daemon has a message for is taken up again, spent
        // or not: no new work starts for it. One whose submission never
        // reached the daemon is new work.
        if let Some(total) = run.plan.budget
            && run.spent.load(Ordering::SeqCst) >= total
        {
            let started = match survived {
                false => false,
                true => match (self.client)
                    .request("messages", json!({"bot": worker, "limit": 1}))
                    .await
                {
                    Ok(page) => page["messages"].as_array().is_some_and(|m| !m.is_empty()),
                    Err(error) if lost(&error) => {
                        self.lost.store(true, Ordering::SeqCst);
                        run.halt.notify_waiters();
                        return Err(
                            "the daemon's connection was lost; the run picks up where it was"
                                .into(),
                        );
                    }
                    Err(_) => false,
                },
            };
            if !started {
                return Err(format!(
                    "this run's budget of {total} output tokens is spent"
                ));
            }
        }
        run.note(
            json!({"t": "asking", "key": key, "label": asked.label, "phase": asked.phase,
            "bot": worker, "at_ms": now_ms()}),
        )?;
        let done = || run.live.lock().unwrap().remove(&worker);
        match self.work(&worker, &key, &prompt, &asked).await {
            Ok((value, turn, tokens, error)) => {
                run.spent.fetch_add(tokens, Ordering::SeqCst);
                self.shown.fetch_add(tokens, Ordering::SeqCst);
                if value.is_null() {
                    self.nulls.fetch_add(1, Ordering::SeqCst);
                }
                // Unrecorded, the answer is still this go's; the run halts
                // and ends failed.
                let _ = run.note(json!({"t": "agent", "key": key, "label": asked.label,
                    "phase": asked.phase, "bot": worker, "turn": turn, "value": value,
                    "output_tokens": tokens, "error": error, "at_ms": now_ms()}));
                run.answers
                    .lock()
                    .unwrap()
                    .insert(key, (value.clone(), false, tokens));
                done();
                Ok(value)
            }
            Err(Trouble::Thrown(error)) => {
                // Not an answer: a replay asks again. It ends what a window
                // counts as running.
                let _ = run.note(json!({"t": "thrown", "key": key, "phase": asked.phase,
                    "error": error, "at_ms": now_ms()}));
                // With its journal broken the run ends here, its workers
                // still known, so a turn one still runs is interrupted
                // and counted.
                if run.broken.lock().unwrap().is_none() {
                    done();
                }
                Err(error)
            }
            Err(Trouble::Lost) => {
                self.lost.store(true, Ordering::SeqCst);
                run.halt.notify_waiters();
                Err("the daemon's connection was lost; the run picks up where it was".into())
            }
        }
    }

    fn phase(&self, title: &str) {
        let _ = (self.run).note(json!({"t": "phase", "title": title, "at_ms": now_ms()}));
    }

    fn log(&self, text: &str) {
        let _ = (self.run).note(json!({"t": "log", "text": text, "at_ms": now_ms()}));
    }

    /// What this go's calls cost so far, the ones answered from the
    /// journal as they cost then: so a replay takes the same branches.
    /// Admission goes by what the run truly spent.
    fn spent(&self) -> u64 {
        self.shown.load(Ordering::SeqCst)
    }

    fn load(&self, reference: &Value) -> Result<script::Script, String> {
        let plan = &self.run.plan;
        child(&self.run.dir, reference, &plan.workspace, &plan.roles)
    }

    fn halted(&self) -> bool {
        self.run.stopping() || self.lost.load(Ordering::SeqCst)
    }

    async fn stopped(&self) {
        loop {
            let woken = self.run.halt.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            if script::Host::halted(self) {
                return;
            }
            woken.await;
        }
    }
}

impl Attempt {
    /// Give back the slot held for survivor `worker` once its turns have
    /// ended, if its call has not taken it up by then.
    async fn release_when_ended(self: Arc<Self>, worker: String) {
        if let Ok(pending) = Run::pending(&self.client, &worker).await {
            for (_, handle) in pending {
                let _ = Run::ended(&self.client, &handle).await;
            }
        }
        if self.reserved.lock().unwrap().remove(&worker) {
            self.slots.add_permits(1);
        }
    }

    /// Make worker `worker` for the call `key`, ask it, and wait for its
    /// value: with the turn that gave it, the output tokens it spent and,
    /// for a null, why.
    async fn work(
        &self,
        worker: &str,
        key: &str,
        prompt: &str,
        asked: &Opts,
    ) -> Result<(Value, Option<i64>, u64, Option<String>), Trouble> {
        let plan = &self.run.plan;
        let failed = |why: String| Ok((Value::Null, None, 0, Some(why)));
        let confine = crate::approvals::sandbox(&plan.mode, &plan.workspace, None)
            .get("sandbox")
            .and_then(Value::as_str)
            != Some("danger-full-access");
        let dir = match asked.worktree {
            true => {
                // Known before it is made, and made to its end, so a call
                // cancelled meanwhile still leaves it to the run's end.
                self.run.trees.lock().unwrap().insert(worker.to_owned());
                let making = Arc::clone(&self.run.making).read_owned().await;
                let (here, name) = (plan.workspace.clone(), worker.to_owned());
                let made = tokio::task::spawn_blocking(move || {
                    let made = crate::task::worker_tree(&here, &name, confine);
                    drop(making);
                    made
                })
                .await
                .map_err(|e| Trouble::Thrown(e.to_string()))?;
                match made {
                    Ok(dir) => dir,
                    Err(why) => {
                        self.run.trees.lock().unwrap().remove(worker);
                        return failed(format!("no worktree: {why}"));
                    }
                }
            }
            false => plan.workspace.clone(),
        };
        // Told its source folder's rules, as a task in a worktree is, while
        // it works in its own worktree.
        let told = match (self.run)
            .told(&plan.workspace, asked.agent_type.as_deref())
            .await
        {
            Ok(told) => Some(told),
            // A worker this call made before the host restarted needs
            // nothing its profile says now: recover it, as it is.
            Err(why) => match self
                .client
                .request("inspect", json!({"bot": worker, "lean": true}))
                .await
            {
                Ok(made) if made["created_by_id"] == plan.caller_id => None,
                Err(again) if lost(&again) => return Err(Trouble::Lost),
                _ => return Err(Trouble::Thrown(why)),
            },
        };
        let request = format!("wf-{}-{key}", plan.id);
        if let Some(told) = told {
            let config = agent_client::config::load().unwrap_or_default();
            // A project file it cannot read makes nothing, as a task's
            // start fails on it, and recovers only a worker this call made.
            let (info, unread) = match crate::project::read(&plan.roles) {
                Ok(info) => (info, None),
                Err(why) => (Value::Null, Some(why)),
            };
            let (model, effort, speed) = picks(&info, &config, asked, told.model.clone(), plan);
            let taken = told.disallowed_tools.as_deref();
            let mut tools = told.tools.clone().unwrap_or_else(|| {
                agent_client::default_tools(
                    self.client.providers(),
                    &model,
                    config.web_search,
                    &config.web_search_off,
                )
                .into_iter()
                .map(str::to_owned)
                .collect()
            });
            tools.retain(|tool| agent_client::policy::allows(taken, tool));
            // Confined as the caller's row confines it, in its own folder, no
            // more than the caller is; the rest of its settings, rules and
            // environment, its maker's.
            let mut settings = crate::approvals::sandbox(&plan.mode, &dir, plan.state.as_deref());
            crate::approvals::within(&mut settings, &plan.held);
            // Its profile's own sandbox, never looser than that: one looser
            // makes nothing, and recovers only a worker this call made.
            let refused = (told.sandbox.as_deref())
                .and_then(|mode| agent_client::policy::with_sandbox(&mut settings, mode).err())
                .map(|why| format!("invalid_setting: {why}"))
                .or(unread);
            if let Some(ttl) = agent_client::policy::cache_ttl(&model) {
                settings.insert("cache_ttl".into(), json!(ttl));
            }
            if let Some(speed) = speed {
                settings.insert("speed".into(), json!(speed));
            }
            if let Some(outputs) = agent_client::policy::outputs_beside(&self.run.store) {
                settings.insert("outputs".into(), json!(outputs));
            }
            settings.insert("trailer".into(), json!(crate::stamp::trailer(&config)));
            settings.insert("steps_only".into(), crate::exec::steps_only(&config));
            if let Some(ms) = config.hold_ms {
                settings.insert("hold_ms".into(), json!(ms));
            }
            let prices = agent_client::config::prices(&config).ok();
            for (key, table) in agent_client::config::model_tables(&config, prices.as_deref()) {
                if !table.is_null() {
                    settings.insert(key.into(), table);
                }
            }
            // Sonny's first three sets, but what its profile takes away,
            // and none of its caller's own tools or selection.
            let chosen = crate::declared::chosen(crate::served::Role::WORKER, taken);
            let create = json!({"bot": worker, "workspace": dir, "model": model,
                "instructions": told.instructions, "effort": effort, "tools": tools,
                "sets": chosen["sets"],
                "select": chosen.get("select"),
                "declare": [],
                "created_by": plan.caller, "created_by_id": plan.caller_id,
                "compaction_instructions": agent_client::policy::DEFAULT_COMPACTION_INSTRUCTIONS,
                "settings": settings,
                "request_id": request,
                // The profile it is composed in, kept on it.
                "profile": asked.agent_type});
            let error = match refused {
                Some(why) => Some(why),
                None => match self.client.request("create", create).await {
                    Ok(_) => None,
                    Err(error) if lost(&error) => return Err(Trouble::Lost),
                    Err(error) => Some(error.to_string()),
                },
            };
            if let Some(error) = error {
                // Made by this call before, told what its folder said then.
                match self
                    .client
                    .request("inspect", json!({"bot": worker, "lean": true}))
                    .await
                {
                    Ok(made) if made["created_by_id"] == plan.caller_id => {}
                    Err(again) if lost(&again) => return Err(Trouble::Lost),
                    _ => return failed(format!("{worker} was not made: {error}")),
                }
            }
        }
        let schema = asked.schema.as_ref().map(schema::strict);
        let (value, turn, tokens, error) =
            self.ask(worker, &request, prompt, schema.as_ref()).await?;
        let Some(wanted) = &asked.schema else {
            return Ok((value, turn, tokens, error));
        };
        // A turn that did not complete is the call's end, null with why:
        // only a completed reply that misses the schema is asked again.
        if turn.is_none() || error.is_some() {
            return Ok((Value::Null, turn, tokens, error));
        }
        let text = value.as_str().unwrap_or_default();
        match schema::parse(text, wanted) {
            Ok(object) => Ok((object, turn, tokens, None)),
            Err(why) => {
                // Once more, on the same worker, as Claude Code's
                // StructuredOutput answers a mismatch.
                let again = format!(
                    "Your reply was not an object that follows the schema ({why}). Reply again \
                     with only that JSON object."
                );
                let (value, turn, more, error) = self
                    .ask(worker, &format!("{request}-again"), &again, schema.as_ref())
                    .await?;
                let text = value.as_str().unwrap_or_default();
                Ok(match schema::parse(text, wanted) {
                    Ok(object) => (object, turn, tokens + more, None),
                    Err(why) => (
                        Value::Null,
                        turn,
                        tokens + more,
                        error.or(Some(format!("its reply did not follow the schema: {why}"))),
                    ),
                })
            }
        }
    }

    /// Submit `prompt` to `worker` and wait for its turn: its text, the
    /// turn, its output tokens and, for a turn that did not complete, why.
    async fn ask(
        &self,
        worker: &str,
        request: &str,
        prompt: &str,
        schema: Option<&Value>,
    ) -> Result<(Value, Option<i64>, u64, Option<String>), Trouble> {
        let plan = &self.run.plan;
        let submit = json!({"bot": worker, "request_id": request, "prompt": prompt,
            "delivery": "queue", "from": {"bot": plan.caller, "turn": plan.turn},
            "output_schema": schema});
        // Known before it is sent: a call cancelled while the daemon takes
        // it, or whose connection is lost, still leaves its turn to stop.
        let live = |turn: Option<i64>| {
            let mut live = self.run.live.lock().unwrap();
            match turn {
                Some(turn) => live.insert(worker.to_owned(), turn),
                None => live.remove(worker),
            }
        };
        live(Some(SUBMITTED));
        // A submission the journal does not know of could not be stopped
        // after a restart: none is sent. The worker stays known, as one a
        // replay found submitted may still run from the go before: the
        // run's end interrupts it and counts what it spent.
        if let Err(why) =
            (self.run).note(json!({"t": "submit", "worker": worker, "at_ms": now_ms()}))
        {
            return Err(Trouble::Thrown(why));
        }
        let submitted = match self.client.request("submit", submit).await {
            Ok(submitted) => submitted,
            Err(error) if lost(&error) => return Err(Trouble::Lost),
            Err(error) => {
                live(None);
                return match error.code == "invalid_output_schema" {
                    true => Err(Trouble::Thrown(error.to_string())),
                    false => Ok((Value::Null, None, 0, Some(error.to_string()))),
                };
            }
        };
        let Some(number) = submitted["message"].as_i64() else {
            live(None);
            return Ok((Value::Null, None, 0, Some("no message was taken".into())));
        };
        live(Some(number));
        let handle = format!("{worker}/{number}");
        let waited = loop {
            match self
                .client
                .request("wait", json!({"handles": [handle]}))
                .await
            {
                Ok(mut waited) if waited["results"][&handle]["pending"] != true => {
                    break Ok(waited["results"][&handle].take());
                }
                Ok(_) => continue,
                Err(error) => break Err(error),
            }
        };
        // The worker stays known until its call's answer is recorded: a
        // turn whose wait the connection lost may still run, and one whose
        // whole reply is still to be read is taken up again on replay.
        let outcome = waited.map_err(|e| match lost(&e) {
            true => Trouble::Lost,
            false => Trouble::Thrown(e.to_string()),
        })?;
        let tokens = outcome["output_tokens"].as_u64().unwrap_or(0);
        // The turn that ran it: the one it opened, numbered as it is.
        let turn = outcome["turn"].as_i64().unwrap_or(number);
        if outcome["status"] != "completed" {
            let why = match outcome["detail"].as_str().or(outcome["error"].as_str()) {
                Some(detail) => format!("its turn {}: {detail}", str_of(&outcome["status"])),
                None => format!("its turn {}", str_of(&outcome["status"])),
            };
            return Ok((Value::Null, Some(turn), tokens, Some(why)));
        }
        // A whole reply that cannot be read leaves the call null, with
        // what its turn spent counted.
        let text = match outcome["text_truncated"] == true {
            true => match self.reply(worker, turn).await {
                Ok(text) => text,
                Err(Trouble::Thrown(why)) => {
                    return Ok((Value::Null, Some(turn), tokens, Some(why)));
                }
                Err(Trouble::Lost) => return Err(Trouble::Lost),
            },
            false => str_of(&outcome["text"]),
        };
        Ok((Value::String(text), Some(turn), tokens, None))
    }

    /// The whole of `worker`'s last reply in `turn`, which a wait's
    /// outcome cuts: never the cut one, which would be kept as its value,
    /// nor one from a later turn.
    async fn reply(&self, worker: &str, turn: i64) -> Result<String, Trouble> {
        let trouble = |e: agent_client::Error| match lost(&e) {
            true => Trouble::Lost,
            false => Trouble::Thrown(format!("its whole reply could not be read: {e}")),
        };
        let page = self
            .client
            .request("history_nodes", json!({"bot": worker, "limit": 400}))
            .await
            .map_err(trouble)?;
        let nodes: Vec<i64> = (page["nodes"].as_array().into_iter().flatten())
            .filter(|node| node["turn"] == turn)
            .filter_map(|node| node["node"].as_i64())
            .take(16)
            .collect();
        let read = self
            .client
            .request("history_items", json!({"bot": worker, "nodes": nodes}))
            .await
            .map_err(trouble)?;
        // Newest first: an item that could not be read before the reply
        // is found may be the reply, so none older stands in for it.
        for entry in read["items"].as_array().into_iter().flatten() {
            if let Some(error) = entry["error"].as_str() {
                return Err(Trouble::Thrown(format!(
                    "its whole reply could not be read: {error}"
                )));
            }
            let found = (crate::responses(&entry["item"]).into_iter())
                .filter(|item| item["role"] == "assistant")
                .map(|item| crate::text(&item))
                .find(|text| !text.is_empty());
            if let Some(text) = found {
                return Ok(text);
            }
        }
        Err(Trouble::Thrown("its whole reply could not be found".into()))
    }
}

/// Run `run`'s script to its end, again on a new connection whenever one
/// is lost, then record and tell how it ended.
async fn drive(run: Arc<Run>) {
    // A window stops a run by leaving a file in its folder.
    let watch = tokio::spawn({
        let run = Arc::clone(&run);
        async move {
            let stop = run.dir.join(view::STOP);
            loop {
                if !run.stopping() && tokio::fs::try_exists(&stop).await.unwrap_or(false) {
                    let _ = run.note(json!({"t": "stop", "at_ms": now_ms()}));
                    run.stopping.store(true, Ordering::SeqCst);
                    run.halt.notify_waiters();
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    });
    let (ended, attempt) = loop {
        let connected = tokio::select! {
            connected = Client::connect(&run.socket) => connected.ok(),
            () = halted(&run) => None,
        };
        let Some((client, mut events)) = connected else {
            if run.stopping() {
                break (script::Ended::Halted, None);
            }
            tokio::time::sleep(AGAIN).await;
            continue;
        };
        // Read, so the connection is never closed for a full queue.
        tokio::spawn(async move { while events.recv().await.is_some() {} });
        let survivors: HashSet<String> = run.live.lock().unwrap().keys().cloned().collect();
        let reserved: HashSet<String> =
            (survivors.iter()).take(run.plan.at_once).cloned().collect();
        let attempt = Arc::new(Attempt {
            run: Arc::clone(&run),
            client: client.clone(),
            slots: Semaphore::new(run.plan.at_once - reserved.len()),
            reserved: Mutex::new(reserved.clone()),
            survivors: Mutex::new(survivors),
            seen: Mutex::default(),
            calls: AtomicU64::new(0),
            nulls: AtomicU64::new(0),
            reused: AtomicU64::new(0),
            shown: AtomicU64::new(0),
            lost: AtomicBool::new(false),
        });
        for worker in reserved {
            tokio::spawn(Attempt::release_when_ended(Arc::clone(&attempt), worker));
        }
        let Some(script) = &run.script else {
            break (script::Ended::Halted, Some(attempt));
        };
        let ended = script::run(
            Arc::clone(&attempt),
            script,
            run.plan.args.clone(),
            run.plan.budget,
        )
        .await;
        if attempt.lost.load(Ordering::SeqCst) && !run.stopping() {
            client.close().await;
            let _ = run.note(json!({"t": "replay", "at_ms": now_ms()}));
            tokio::time::sleep(AGAIN).await;
            continue;
        }
        break (ended, Some(attempt));
    };
    watch.abort();
    finish(&run, ended, attempt.as_deref()).await;
    RUNS.lock().unwrap().remove(&run.plan.id);
}

/// Resolves once `run` is to stop.
async fn halted(run: &Run) {
    loop {
        let woken = run.halt.notified();
        tokio::pin!(woken);
        woken.as_mut().enable();
        if run.stopping() {
            return;
        }
        woken.await;
    }
}

/// Record how `run` ended, close its workers, take away the worktrees it
/// left clean, and tell its caller.
async fn finish(run: &Run, ended: script::Ended, attempt: Option<&Attempt>) {
    let plan = &run.plan;
    // Every worktree being made is made, and known, before any is taken.
    drop(run.making.write().await);
    // What still runs is the run's no longer: a call it did not await,
    // or one whose wait a lost connection left. The run is not recorded
    // ended until the daemon has heard every interrupt, on a new
    // connection if it must; a host gone meanwhile finds them again in the
    // journal.
    let mut heard = match attempt {
        Some(attempt) => run.interrupt(&attempt.client).await.1,
        None => run.live.lock().unwrap().is_empty(),
    };
    let mut wait = AGAIN;
    let mut spoke = None;
    while !heard {
        if let Ok((client, _events)) = Client::connect(&run.socket).await {
            heard = run.interrupt(&client).await.1;
            spoke = Some(client);
            if heard {
                break;
            }
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(Duration::from_secs(60));
    }
    // What the calls never answered spent all the same, read on the
    // connection that last worked, or a new one, until it is read.
    let mut client = spoke.or_else(|| attempt.map(|a| Arc::clone(&a.client)));
    let mut wait = AGAIN;
    while !run.live.lock().unwrap().is_empty() {
        if let Some(client) = &client
            && let Some(unanswered) = run.unanswered(client).await
        {
            run.spent.fetch_add(unanswered, Ordering::SeqCst);
            break;
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(Duration::from_secs(60));
        client = Client::connect(&run.socket)
            .await
            .ok()
            .map(|(client, _)| client);
    }
    // Done with, as a subagent is once it returns: every worker of the run
    // is closed, its history kept whole, before the run is recorded ended,
    // so a host gone meanwhile runs it to its end again and closes them
    // then. Its turns were interrupted above, so no close cuts one short.
    close_workers(plan, &run.socket, client).await;
    let (mut status, result, mut error) = match ended {
        script::Ended::Returned(value) => ("completed", value, None),
        script::Ended::Threw(error) => ("failed", Value::Null, Some(error)),
        script::Ended::Halted => ("stopped", Value::Null, None),
    };
    // A journal that refused a line, or refuses the end, fails the run
    // whatever its script did.
    let ending = json!({"t": "end", "status": status, "error": error, "at_ms": now_ms()});
    let journaled = run.note(ending);
    if let Some(why) = run.broken.lock().unwrap().clone().or(journaled.err()) {
        status = "failed";
        error = Some(match error {
            Some(thrown) => format!("{why}\n{thrown}"),
            None => why,
        });
    }
    let count =
        |of: fn(&Attempt) -> &AtomicU64| attempt.map_or(0, |a| of(a).load(Ordering::SeqCst));
    let trees: Vec<String> = run.trees.lock().unwrap().iter().cloned().collect();
    let (store, socket, here) = (
        run.store.clone(),
        run.socket.clone(),
        plan.workspace.clone(),
    );
    let kept = tokio::task::spawn_blocking(move || {
        // What stays: a branch with work on it, or a worktree not taken
        // away, and why.
        (trees.iter())
            .filter_map(
                |tree| match crate::task::remove(&here, tree, false, (&store, &socket)) {
                    Ok(said) => said.contains("is kept").then_some(said),
                    Err(why) => Some(match crate::task::worktree_of(&here, tree) {
                        Some(path) => format!("{why} (at {})", path.display()),
                        None => why,
                    }),
                },
            )
            .collect::<Vec<_>>()
    })
    .await
    .unwrap_or_default();
    let mut ended = json!({"status": status, "result": result, "error": error,
        "agents": count(|a| &a.calls), "nulls": count(|a| &a.nulls),
        "reused": count(|a| &a.reused), "output_tokens": run.spent.load(Ordering::SeqCst),
        "kept": kept, "ended_ms": now_ms(), "told": false});
    let kept = keep_result(&run.dir, &ended);
    unsaved(&mut ended, kept);
    deliver(plan.clone(), ended, run.dir.clone(), run.socket.clone());
}

/// Close every worker of `plan`'s run with the daemon's `close`, which
/// keeps each one's history whole and is undone by a turn of its: all the
/// open bots its workers' names match, `PROJECT.wf-RUN-*`, a page at a
/// time, on `client` or a new connection until the daemon has heard it.
async fn close_workers(plan: &Plan, socket: &Path, mut client: Option<Arc<Client>>) {
    let pattern = format!("{}.{WORKER}{}-*", plan.project, plan.id);
    let mut after: Option<String> = None;
    let mut wait = AGAIN;
    loop {
        if client.is_none() {
            client = Client::connect(socket).await.ok().map(|(client, _)| client);
        }
        if let Some(open) = &client {
            let mut asked = json!({"bot": pattern, "limit": 256});
            if let Some(after) = &after {
                asked["after"] = json!(after);
            }
            match open.request("close", asked).await {
                Ok(page) => match page["next_after"].as_str() {
                    Some(next) => {
                        after = Some(next.to_owned());
                        continue;
                    }
                    None => return,
                },
                Err(error) if lost(&error) => client = None,
                // Refused outright: asking again changes nothing.
                Err(_) => return,
            }
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(Duration::from_secs(60));
    }
}

/// Tell `plan`'s caller how its run ended, trying until the daemon takes
/// it, then mark it told.
fn deliver(plan: Plan, mut ended: Value, dir: PathBuf, socket: PathBuf) {
    tokio::spawn(async move {
        tell(&plan, &ended, &dir, &socket).await;
        ended["told"] = json!(true);
        // Unmarked, the caller is told again when the host next starts:
        // twice, never not at all.
        let _ = keep_result(&dir, &ended);
    });
}

/// Note in `ended`, for its caller, that it could not be saved: a host
/// that starts again runs it again.
fn unsaved(ended: &mut Value, kept: std::io::Result<()>) {
    if let Err(e) = kept {
        ended["unsaved"] = json!(e.to_string());
    }
}

/// The workflow `reference` names, as the run in `dir` first read it: its
/// source is kept in the run's folder, so a replay runs the same steps
/// whatever has happened to the file since.
fn child(
    dir: &Path,
    reference: &Value,
    workspace: &Path,
    roles: &Path,
) -> Result<script::Script, String> {
    let kept = (dir.join("children")).join(format!(
        "{}.js",
        key_of(&canonical(reference), &Value::Null)
    ));
    if let Ok(source) = std::fs::read_to_string(&kept) {
        return script::read(&source);
    }
    let source = read_file(&resolve(reference, workspace, roles)?)?;
    let script = script::read(&source)?;
    keep(&kept, &source).map_err(|e| format!("{}: {e}", kept.display()))?;
    Ok(script)
}

/// Write how the run in `dir` ended, whole or not at all: a host stopped
/// mid-write leaves the run unended, to be run again from its journal.
fn keep_result(dir: &Path, ended: &Value) -> std::io::Result<()> {
    keep(&dir.join("result.json"), &ended.to_string())
}

/// Write `text` to `path` whole or not at all.
fn keep(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut part = path.as_os_str().to_owned();
    part.push(".part");
    std::fs::write(&part, text)?;
    std::fs::rename(&part, path)
}

/// Tell `plan`'s caller how its run ended, once, as a message from the
/// workflow queued for its next turn, waiting out a daemon that is away.
async fn tell(plan: &Plan, ended: &Value, dir: &Path, socket: &Path) {
    let message = told(plan, ended, dir);
    let mut wait = AGAIN;
    loop {
        let Ok((client, _events)) = Client::connect(socket).await else {
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(Duration::from_secs(60));
            continue;
        };
        let sent = client
            .request(
                "submit",
                json!({"bot": plan.caller, "bot_id": plan.caller_id,
                    "request_id": format!("wf-end-{}", plan.id), "prompt": message,
                    "delivery": "queue", "origin": "workflow"}),
            )
            .await;
        client.close().await;
        match sent {
            // A daemon away, or a caller whose queue is full for now: told
            // once there is room.
            Err(error)
                if lost(&error)
                    || matches!(error.code.as_str(), "pending_limit" | "pending_bytes_limit") =>
            {
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(Duration::from_secs(60));
            }
            // Told, or the caller is gone: no one to tell again.
            _ => return,
        }
    }
}

/// The run a `workflow` call says it started, by its output: `Started
/// workflow NAME as run ID.`; none for a call that started none.
pub fn started_run(output: &str) -> Option<String> {
    let output = match serde_json::from_str::<Value>(output) {
        Ok(Value::String(said)) => said,
        _ => output.to_owned(),
    };
    let (_, rest) = output
        .strip_prefix("Started workflow ")?
        .split_once(" as run ")?;
    let id = rest.split(['.', ' ']).next().unwrap_or("");
    valid_id(id).ok().map(str::to_owned)
}

/// The name of the workflow whose end `text` tells its caller, as
/// [`told`] says it: `Workflow NAME (run ID) completed in 42s…`.
pub fn ended_name(text: &str) -> Option<&str> {
    let (name, _) = text.strip_prefix("Workflow ")?.split_once(" (run ")?;
    (!name.is_empty()).then_some(name)
}

/// The message a run's caller is sent at its end.
fn told(plan: &Plan, ended: &Value, dir: &Path) -> String {
    let name = plan.meta["name"].as_str().unwrap_or("workflow");
    let took = ended["ended_ms"]
        .as_u64()
        .unwrap_or(plan.started_ms)
        .saturating_sub(plan.started_ms)
        / 1000;
    let took = match took {
        0..60 => format!("{took}s"),
        60..3600 => format!("{}m {}s", took / 60, took % 60),
        _ => format!("{}h {}m", took / 3600, took % 3600 / 60),
    };
    let (agents, nulls, reused) = (
        ended["agents"].as_u64().unwrap_or(0),
        ended["nulls"].as_u64().unwrap_or(0),
        ended["reused"].as_u64().unwrap_or(0),
    );
    let mut counts = format!("{agents} agent{}", if agents == 1 { "" } else { "s" });
    if nulls > 0 {
        counts.push_str(&format!(", {nulls} null"));
    }
    if reused > 0 {
        counts.push_str(&format!(
            ", {reused} answered from run {}",
            plan.resumed_from.as_deref().unwrap_or("an earlier run")
        ));
    }
    let tokens = ended["output_tokens"].as_u64().unwrap_or(0);
    let id = &plan.id;
    let mut said = match ended["status"].as_str() {
        Some("completed") => format!("Workflow {name} (run {id}) completed in {took}"),
        Some("stopped") => format!("Workflow {name} (run {id}) was stopped after {took}"),
        _ => format!("Workflow {name} (run {id}) failed after {took}"),
    };
    said.push_str(&format!(": {counts}; {tokens} output tokens.\n\n"));
    if let Some(error) = ended["error"].as_str() {
        said.push_str(&format!("Error:\n{}\n\n", cut(error, TOLD_BYTES / 2)));
    }
    if let Some(why) = ended["unsaved"].as_str() {
        said.push_str(&format!(
            "How it ended could not be saved to {} ({why}): when the tool host starts again, \
             it runs this workflow again from its journal.\n\n",
            dir.join("result.json").display()
        ));
    }
    if ended["status"] == "completed" {
        let result = match &ended["result"] {
            Value::String(text) => text.clone(),
            other => serde_json::to_string_pretty(other).unwrap_or_default(),
        };
        // A result too long to read here is told by its shape, not cut in
        // the middle of a value: the whole is in result.json.
        match (result.len() <= TOLD_BYTES / 2, &ended["result"]) {
            (true, _) | (false, Value::String(_)) => {
                said.push_str(&format!("Result:\n{}\n\n", cut(&result, TOLD_BYTES)));
            }
            (false, value) => said.push_str(&format!(
                "Result ({} bytes, its outline):\n{}\n",
                result.len(),
                cut(&outline(value), TOLD_BYTES / 2)
            )),
        }
    }
    // What stays, within its share; the rest is in result.json.
    let kept: Vec<&Value> = ended["kept"].as_array().into_iter().flatten().collect();
    let mut room = TOLD_BYTES / 2;
    for (shown, each) in kept.iter().enumerate() {
        let line = format!("{}\n", str_of(each));
        if line.len() > room {
            said.push_str(&format!(
                "{} more kept; see \"kept\" in result.json.\n",
                kept.len() - shown
            ));
            break;
        }
        room -= line.len();
        said.push_str(&line);
    }
    said.push_str(&format!(
        "The whole result is in {}, each agent's value in {}; to run it again with some steps \
         changed, edit {} and call workflow with script_path and resume_from_run_id \"{id}\".",
        dir.join("result.json").display(),
        dir.join("events.jsonl").display(),
        dir.join("script.js").display()
    ));
    said
}

/// A result's shape, a line a top-level key or item: short values as they
/// are, the rest by their size.
fn outline(value: &Value) -> String {
    const SHORT: usize = 160;
    let brief = |value: &Value| match value {
        Value::Array(items) => format!("[{} items]", items.len()),
        Value::Object(fields) => {
            let keys: Vec<&str> = fields.keys().map(String::as_str).take(8).collect();
            let more = match fields.len() > keys.len() {
                true => ", …",
                false => "",
            };
            format!("{{{}{more}}}", keys.join(", "))
        }
        Value::String(text) if text.len() > SHORT => {
            let mut at = SHORT;
            while !text.is_char_boundary(at) {
                at -= 1;
            }
            format!("{:?}… ({} bytes)", &text[..at], text.len())
        }
        short => short.to_string(),
    };
    match value {
        Value::Object(fields) => (fields.iter())
            .map(|(key, value)| format!("{key}: {}\n", brief(value)))
            .collect(),
        Value::Array(items) => {
            let mut said = format!("[{} items], the first:\n", items.len());
            for item in items.iter().take(3) {
                said.push_str(&format!("{}\n", brief(item)));
            }
            said
        }
        other => format!("{}\n", brief(other)),
    }
}

/// `text` within `most` bytes: its start and its end, with how much was
/// left out between them.
fn cut(text: &str, most: usize) -> String {
    if text.len() <= most {
        return text.to_owned();
    }
    let floor = |mut at: usize| {
        while !text.is_char_boundary(at) {
            at -= 1;
        }
        at
    };
    let head = floor(most * 3 / 4);
    let tail = floor(text.len() - most / 4);
    format!(
        "{}\n[… {} bytes left out …]\n{}",
        &text[..head],
        tail - head,
        &text[tail..]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_worker_is_known_by_its_name_in_a_dotted_project_too() {
        assert_eq!(worker_project("shop.wf-r1-ab12"), Some("shop"));
        assert_eq!(worker_project("shop.web.wf-r1-ab12"), Some("shop.web"));
        assert!(!is_worker("shop.web.lead"));
        assert!(!is_worker(".wf-r1-ab12"));
        assert!(!is_worker("shop.task"));
    }

    #[test]
    fn a_worker_is_known_by_its_name() {
        assert!(is_worker("shop.wf-1a2b3c4d-0a1b2c3d4e5f"));
        assert!(!is_worker("shop.fix"));
        assert!(!is_worker("shop.lead"));
        assert!(!is_worker("wf-x"));
        assert!(!is_worker(".wf-x"));
    }

    #[test]
    fn a_call_s_key_is_its_prompt_and_options_but_where_it_shows() {
        let opts = json!({"label": "a", "phase": "Find", "effort": "low"});
        let other = json!({"effort": "low", "label": "b"});
        assert_eq!(key_of("p", &opts), key_of("p", &other));
        assert_ne!(key_of("p", &opts), key_of("q", &opts));
        assert_ne!(key_of("p", &opts), key_of("p", &json!({})));
        // Key order is no change.
        assert_eq!(
            key_of(
                "p",
                &json!({"schema": {"type": "object", "properties": {}}, "model": "m"})
            ),
            key_of(
                "p",
                &json!({"model": "m", "schema": {"properties": {}, "type": "object"}})
            )
        );
        assert_eq!(key_of("p", &opts).len(), 12);
    }

    #[test]
    fn options_are_claude_code_s() {
        assert!(
            Opts::of(&json!({"isolation": "worktree"}))
                .unwrap()
                .worktree
        );
        assert!(Opts::of(&json!({"isolation": "copy"})).is_err());
        assert!(Opts::of(&json!({"schema": {"type": "array"}})).is_err());
        let opts = Opts::of(&json!({"agentType": "reviewer", "model": "openai/gpt"})).unwrap();
        assert_eq!(opts.agent_type.as_deref(), Some("reviewer"));
        // A speed, as an effort.
        let opts = Opts::of(&json!({"effort": "low", "speed": "fast"})).unwrap();
        assert_eq!(
            (opts.effort.as_deref(), opts.speed.as_deref()),
            (Some("low"), Some("fast"))
        );
        assert!(Opts::of(&json!({"speed": 2})).is_err());
    }

    #[test]
    fn a_long_result_keeps_its_start_and_end() {
        let text = format!("{}{}", "a".repeat(10_000), "z".repeat(10_000));
        let cut = cut(&text, 1000);
        assert!(cut.starts_with("aaa") && cut.ends_with("zzz"), "{cut}");
        assert!(cut.len() < 1100);
        assert_eq!(super::cut("short", 1000), "short");
    }

    #[test]
    fn a_nested_workflow_replays_as_the_run_first_read_it() {
        let dir = std::env::temp_dir().join(format!("sonny-workflow-child-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("child.js");
        let first = "export const meta = {name: 'child', description: 'first'}\nreturn 1\n";
        std::fs::write(&file, first).unwrap();
        let reference = json!({"scriptPath": "child.js"});
        let run = dir.join("run");
        let name = |script: script::Script| script.name().to_owned();
        assert_eq!(name(child(&run, &reference, &dir, &dir).unwrap()), "child");
        std::fs::write(
            &file,
            "export const meta = {name: 'edited', description: 'x'}\n",
        )
        .unwrap();
        assert_eq!(name(child(&run, &reference, &dir, &dir).unwrap()), "child");
        std::fs::remove_file(&file).unwrap();
        assert_eq!(name(child(&run, &reference, &dir, &dir).unwrap()), "child");
        // Another run reads the file as it is now.
        assert!(child(&dir.join("other"), &reference, &dir, &dir).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_worker_naming_nothing_starts_as_a_task_would() {
        let plan: Plan = serde_json::from_value(json!({"id": "r", "caller": "shop.lead",
            "caller_id": 1, "turn": 1, "project": "shop", "roles": "/", "workspace": "/",
            "model": "a/lead", "effort": "high", "speed": "fast", "mode": "auto",
            "held": null, "state": null, "args": null, "budget": null, "meta": {},
            "resumed_from": null, "started_ms": 0, "max_agents": 1000, "at_once": 4}))
        .unwrap();
        let config = |effort: Option<&str>, speed: Option<&str>| {
            let mut config = agent_client::config::Config::default();
            config.sonny.task_effort = effort.map(str::to_owned);
            config.sonny.task_speed = speed.map(str::to_owned);
            config
        };
        let opts = |opts: Value| Opts::of(&opts).unwrap();
        let some = |s: &str| Some(s.to_owned());
        let none = json!({});
        let picks = |info: &Value, config, asked: Value, role: Option<&str>| {
            picks(info, &config, &opts(asked), role.map(str::to_owned), &plan)
        };
        // Nothing set: the caller's model, effort and speed.
        assert_eq!(
            picks(&none, config(None, None), json!({}), None),
            ("a/lead".to_owned(), some("high"), some("fast"))
        );
        // On another model, the caller's effort and speed are left.
        assert_eq!(
            picks(&none, config(None, None), json!({"model": "b/other"}), None),
            ("b/other".to_owned(), None, None)
        );
        // The config's task speed, on any model.
        assert_eq!(
            picks(
                &none,
                config(None, some("ultrafast").as_deref()),
                json!({"model": "b/other"}),
                None
            ),
            ("b/other".to_owned(), None, some("ultrafast"))
        );
        // A worker naming nothing whose profile runs another model too: on
        // main it ran standard, though the config set a task speed.
        assert_eq!(
            picks(
                &none,
                config(None, some("fast").as_deref()),
                json!({}),
                Some("r/s")
            ),
            ("r/s".to_owned(), None, some("fast"))
        );
        // The project's task_model when it names none; its own when it does.
        let pinned = json!({"task_model": "p/q"});
        assert_eq!(
            picks(&pinned, config(None, None), json!({}), None),
            ("p/q".to_owned(), None, None)
        );
        assert_eq!(
            picks(&pinned, config(None, None), json!({"model": "c/d"}), None),
            ("c/d".to_owned(), None, None)
        );
        // Its profile's model over the project's, as a task's role's.
        assert_eq!(
            picks(&pinned, config(None, None), json!({}), Some("r/s")),
            ("r/s".to_owned(), None, None)
        );
        // The project's task effort and speed over the config's and the
        // caller's.
        let set = json!({"task_effort": "medium", "task_speed": "fast"});
        assert_eq!(
            picks(
                &set,
                config(some("low").as_deref(), some("ultrafast").as_deref()),
                json!({}),
                None
            ),
            ("a/lead".to_owned(), some("medium"), some("fast"))
        );
        assert_eq!(
            picks(&set, config(None, None), json!({"model": "b/other"}), None),
            ("b/other".to_owned(), some("medium"), some("fast"))
        );
        // What it names wins.
        assert_eq!(
            picks(
                &set,
                config(None, None),
                json!({"model": "b/other", "effort": "low", "speed": "standard"}),
                None
            ),
            ("b/other".to_owned(), some("low"), some("standard"))
        );
    }

    #[test]
    fn a_run_s_journal_is_its_answers() {
        let dir = std::env::temp_dir().join(format!("sonny-workflow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let lines = [
            json!({"t": "phase", "title": "Find"}),
            json!({"t": "agent", "key": "k1", "value": "x", "output_tokens": 7}),
            json!({"t": "agent", "key": "k2", "value": null, "output_tokens": 3}),
            json!({"t": "agent", "key": "k3", "value": {"a": 1}, "earlier": true, "output_tokens": 9}),
        ];
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        // A line a crash cut short inside a character.
        let mut bytes = text.into_bytes();
        bytes.extend_from_slice("{\"t\": \"agent\", \"key\": \"k4\", \"value\": \"é".as_bytes());
        bytes.pop();
        std::fs::write(dir.join("events.jsonl"), bytes).unwrap();
        let Journal {
            answers,
            spent,
            cut,
            stopped,
            ..
        } = journal_of(&dir).unwrap();
        assert!(cut && !stopped);
        assert_eq!(spent, 10);
        assert_eq!(answers["k1"], (json!("x"), false, 7));
        assert_eq!(answers["k2"], (Value::Null, false, 3));
        assert_eq!(answers["k3"], (json!({"a": 1}), true, 0));
        assert!(!answers.contains_key("k4"));
        // A run resumed from it starts with what it answered, not its nulls.
        let next = dir.join("next");
        let plan: Plan = serde_json::from_value(json!({"id": "next", "caller": "shop.lead",
            "caller_id": 1, "turn": 1, "project": "shop", "roles": "/", "workspace": "/",
            "model": "openai/m", "effort": null, "mode": "auto", "held": null, "state": null, "args": null,
            "budget": null, "meta": {}, "resumed_from": "x", "started_ms": 0,
            "max_agents": 1000, "at_once": 4}))
        .unwrap();
        let source = "export const meta = {name: 'next', description: 'x'}\nreturn 1\n";
        make(&next, &plan, source, Some(&dir)).unwrap();
        let Journal { answers, spent, .. } = journal_of(&next).unwrap();
        assert_eq!(spent, 0);
        assert_eq!(answers.len(), 2);
        assert!(
            answers
                .values()
                .all(|(value, earlier, tokens)| !value.is_null() && *earlier && *tokens == 0)
        );
        assert_eq!(read_plan(&next).unwrap().id, "next");
        // A stop it was told of holds when it is read again; a run resumed
        // from it starts unstopped.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.join("events.jsonl"))
            .unwrap();
        file.write_all(b"\n{\"t\": \"stop\"}\n").unwrap();
        assert!(journal_of(&dir).unwrap().stopped);
        assert!(!journal_of(&next).unwrap().stopped);
        // Loaded again, a stopped run is stopping, and knows the workers it
        // submitted to that have not answered, to interrupt them.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(next.join("events.jsonl"))
            .unwrap();
        let more = [
            json!({"t": "submit", "worker": "shop.wf-next-k1"}),
            json!({"t": "submit", "worker": "shop.wf-next-k9"}),
            json!({"t": "stop"}),
        ];
        for line in more {
            file.write_all(format!("{line}\n").as_bytes()).unwrap();
        }
        let run = load(&next, &dir, &dir.join("socket")).unwrap();
        assert!(run.stopping());
        assert_eq!(
            *run.live.lock().unwrap(),
            HashMap::from([("shop.wf-next-k9".to_owned(), SUBMITTED)])
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_run_whose_journal_fails_ends_failed_saying_why() {
        let dir = std::env::temp_dir().join(format!("sonny-journal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let plan: Plan = serde_json::from_value(json!({"id": "r1", "caller": "shop.lead",
            "caller_id": 1, "turn": 1, "project": "shop", "roles": "/", "workspace": "/",
            "model": "openai/m", "effort": null, "mode": "auto", "held": null, "state": null,
            "args": null, "budget": null, "meta": {}, "resumed_from": null, "started_ms": 0,
            "max_agents": 1000, "at_once": 4}))
        .unwrap();
        let source = "export const meta = {name: 'r1', description: 'x'}\nreturn 1\n";
        let run_dir = dir.join("r1");
        make(&run_dir, &plan, source, None).unwrap();
        let socket = dir.join("socket");
        let _asked = daemon(&socket, 1, run_dir.join("result.json"));
        // A journal that cannot be read is no run to pick up, and no run
        // to resume from: never an empty one.
        let journal = run_dir.join("events.jsonl");
        std::fs::rename(&journal, dir.join("aside")).unwrap();
        let why = load(&run_dir, &dir, &socket).err().unwrap();
        assert!(why.contains("could not be read"), "{why}");
        let error = make(&dir.join("r2"), &plan, source, Some(&run_dir)).unwrap_err();
        assert!(error.to_string().contains("could not be read"), "{error}");
        std::fs::rename(dir.join("aside"), &journal).unwrap();
        // A line it cannot take halts the run, which ends failed saying why.
        let run = load(&run_dir, &dir, &socket).unwrap();
        assert!(run.note(json!({"t": "phase", "title": "Find"})).is_ok());
        assert!(!run.stopping());
        *run.journal.lock().unwrap() = Some(std::fs::File::open(&journal).unwrap());
        let why = run
            .note(json!({"t": "phase", "title": "Check"}))
            .unwrap_err();
        assert!(why.contains("could not be written"), "{why}");
        assert!(run.stopping());
        finish(&run, script::Ended::Halted, None).await;
        let ended: Value =
            serde_json::from_slice(&std::fs::read(run_dir.join("result.json")).unwrap()).unwrap();
        assert_eq!(ended["status"], "failed");
        assert_eq!(ended["error"], json!(why));
        let said = told(&plan, &ended, &run_dir);
        assert!(
            said.contains("failed after") && said.contains(&why),
            "{said}"
        );
        // A script that returned all the same fails: its run could not be
        // picked up again.
        std::fs::remove_file(run_dir.join("result.json")).unwrap();
        finish(&run, script::Ended::Returned(json!(1)), None).await;
        let ended: Value =
            serde_json::from_slice(&std::fs::read(run_dir.join("result.json")).unwrap()).unwrap();
        assert_eq!(
            (&ended["status"], &ended["result"]),
            (&json!("failed"), &json!(1))
        );
        // An ending that cannot be saved is told, with what follows.
        let mut ended = json!({"status": "completed", "result": 1, "ended_ms": 0, "kept": []});
        unsaved(&mut ended, Err(std::io::Error::other("disk full")));
        let said = told(&plan, &ended, &run_dir);
        assert!(
            said.contains("could not be saved") && said.contains("disk full"),
            "{said}"
        );
        // A journal it can read but not write loads broken, knowing the
        // workers it submitted to, so its end interrupts them. (Root writes
        // past a file's mode.)
        // SAFETY: geteuid takes nothing and cannot fail.
        if unsafe { libc::geteuid() } != 0 {
            use std::os::unix::fs::PermissionsExt;
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&journal)
                .unwrap();
            file.write_all(b"{\"t\": \"submit\", \"worker\": \"shop.wf-r1-k1\"}\n")
                .unwrap();
            std::fs::set_permissions(&journal, std::fs::Permissions::from_mode(0o444)).unwrap();
            let run = load(&run_dir, &dir, &socket).unwrap();
            assert!(run.stopping());
            assert!(run.live.lock().unwrap().contains_key("shop.wf-r1-k1"));
            let why = run.note(json!({"t": "replay"})).unwrap_err();
            assert!(why.contains("could not be written"), "{why}");
            std::fs::set_permissions(&journal, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        // A script that no longer reads loads broken too, knowing the
        // workers its journal submitted to, so its end interrupts them.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&journal)
            .unwrap()
            .write_all(b"{\"t\": \"submit\", \"worker\": \"shop.wf-r1-k2\"}\n")
            .unwrap();
        std::fs::write(run_dir.join("script.js"), "return 1\n").unwrap();
        let run = load(&run_dir, &dir, &socket).unwrap();
        assert!(run.script.is_none() && run.stopping());
        assert!(run.live.lock().unwrap().contains_key("shop.wf-r1-k2"));
        let why = run.broken.lock().unwrap().clone().unwrap();
        assert!(why.contains("its script could not be read again"), "{why}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A run `id` of project shop, as its caller started it.
    fn plan_of(id: &str) -> Plan {
        serde_json::from_value(json!({"id": id, "caller": "shop.lead",
            "caller_id": 1, "turn": 1, "project": "shop", "roles": "/", "workspace": "/",
            "model": "openai/m", "effort": null, "mode": "auto", "held": null, "state": null,
            "args": null, "budget": null, "meta": {}, "resumed_from": null, "started_ms": 0,
            "max_agents": 1000, "at_once": 4}))
        .unwrap()
    }

    /// A daemon on `socket` that keeps every ask it is sent, with whether
    /// `result` was written by then, and answers as a run's end needs: a
    /// worker runs turn 3 until it is interrupted, which then spent 5
    /// output tokens; a close by pattern answers `pages` pages; anything
    /// else, an empty answer.
    fn daemon(socket: &Path, pages: usize, result: PathBuf) -> Arc<Mutex<Vec<Value>>> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        let asked = Arc::new(Mutex::new(Vec::<Value>::new()));
        let kept = Arc::clone(&asked);
        let interrupted = Arc::new(AtomicBool::new(false));
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (kept, interrupted, result) =
                    (Arc::clone(&kept), Arc::clone(&interrupted), result.clone());
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let ready = json!({"event": "ready", "protocol": agent_client::PROTOCOL,
                        "providers": {}});
                    let _ = write.write_all(format!("{ready}\n").as_bytes()).await;
                    let mut lines = BufReader::new(read).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let mut ask: Value = serde_json::from_str(&line).unwrap();
                        ask["result_written"] = json!(result.exists());
                        let closes = {
                            let mut kept = kept.lock().unwrap();
                            kept.push(ask.clone());
                            kept.iter().filter(|ask| ask["op"] == "close").count()
                        };
                        let bot = str_of(&ask["bot"]);
                        let said = match ask["op"].as_str() {
                            Some("turns") => match interrupted.load(Ordering::SeqCst) {
                                false => json!({"turns": [{"turn": 3, "status": "running",
                                    "handle": format!("{bot}/3"), "output_tokens": 0}]}),
                                true => json!({"turns": [{"turn": 3, "status": "interrupted",
                                    "output_tokens": 5}]}),
                            },
                            Some("messages") => json!({"messages": []}),
                            Some("interrupt") => {
                                interrupted.store(true, Ordering::SeqCst);
                                json!({"interrupt_requested": true})
                            }
                            Some("wait") => {
                                let handle = str_of(&ask["handles"][0]);
                                json!({"results": {handle: {"pending": false,
                                    "status": "interrupted", "output_tokens": 5}}})
                            }
                            Some("close") => json!({"closed": [], "refused": [],
                                "next_after": (closes < pages).then(|| format!("{bot}{closes}"))}),
                            _ => json!({}),
                        };
                        let said = json!({"id": ask["id"], "result": said});
                        let _ = write.write_all(format!("{said}\n").as_bytes()).await;
                    }
                });
            }
        });
        asked
    }

    /// The asks of `asked` that are `op`.
    fn of(asked: &Mutex<Vec<Value>>, op: &str) -> Vec<Value> {
        (asked.lock().unwrap().iter())
            .filter(|ask| ask["op"] == op)
            .cloned()
            .collect()
    }

    #[tokio::test]
    async fn a_run_s_end_closes_its_workers_once_their_turns_are_stopped() {
        let dir = std::env::temp_dir().join(format!("sonny-wf-close-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let plan = plan_of("c1");
        let run_dir = dir.join("c1");
        let source = "export const meta = {name: 'c1', description: 'x'}\nreturn 1\n";
        make(&run_dir, &plan, source, None).unwrap();
        // A worker it asked, whose answer never came: its turn still runs.
        std::fs::write(
            run_dir.join("events.jsonl"),
            "{\"t\": \"submit\", \"worker\": \"shop.wf-c1-k1\"}\n",
        )
        .unwrap();
        let socket = dir.join("socket");
        let asked = daemon(&socket, 2, run_dir.join("result.json"));
        let run = load(&run_dir, &dir, &socket).unwrap();
        finish(&run, script::Ended::Returned(json!(1)), None).await;
        // Its turn is interrupted and counted, then every worker of the run
        // is closed by its name's pattern, page by page, before the run is
        // recorded ended.
        let ops: Vec<String> = (asked.lock().unwrap().iter())
            .map(|ask| str_of(&ask["op"]))
            .collect();
        let interrupted = ops.iter().position(|op| op == "interrupt").unwrap();
        let closed = ops.iter().position(|op| op == "close").unwrap();
        assert!(interrupted < closed, "{ops:?}");
        let closes = of(&asked, "close");
        assert_eq!(closes.len(), 2, "{closes:?}");
        assert_eq!(closes[0]["bot"], "shop.wf-c1-*");
        assert_eq!(closes[0]["after"], Value::Null);
        assert_eq!(closes[1]["bot"], "shop.wf-c1-*");
        assert_eq!(closes[1]["after"], "shop.wf-c1-*1");
        assert!(closes.iter().all(|ask| ask["result_written"] == false));
        let ended: Value =
            serde_json::from_slice(&std::fs::read(run_dir.join("result.json")).unwrap()).unwrap();
        assert_eq!(
            (&ended["status"], &ended["output_tokens"]),
            (&json!("completed"), &json!(5))
        );
        // Its history stays whole: nothing but reads, the interrupt and
        // the close reached a worker.
        let touched: BTreeSet<String> = (asked.lock().unwrap().iter())
            .filter(|ask| {
                ask["bot"]
                    .as_str()
                    .is_some_and(|bot| bot.starts_with("shop.wf-"))
            })
            .map(|ask| str_of(&ask["op"]))
            .collect();
        let allowed = ["close", "interrupt", "messages", "turns"];
        assert!(
            touched.iter().all(|op| allowed.contains(&op.as_str())),
            "{touched:?}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_host_gone_before_a_run_s_end_closes_its_workers_when_it_starts_again() {
        let dir = std::env::temp_dir().join(format!("sonny-wf-again-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("store");
        let source = |id: &str| {
            format!("export const meta = {{name: '{id}', description: 'x'}}\nreturn 1\n")
        };
        // One the host was running, and one whose journal can no longer be
        // read: neither recorded its end, so neither closed its workers.
        let (going, unread) = (runs(&store).join("c2"), runs(&store).join("c3"));
        make(&going, &plan_of("c2"), &source("c2"), None).unwrap();
        make(&unread, &plan_of("c3"), &source("c3"), None).unwrap();
        std::fs::remove_file(unread.join("events.jsonl")).unwrap();
        let socket = dir.join("socket");
        let asked = daemon(&socket, 1, dir.join("none"));
        resume(store, socket);
        let ended = |run: &Path| -> Option<Value> {
            serde_json::from_slice(&std::fs::read(run.join("result.json")).ok()?).ok()
        };
        for _ in 0..500 {
            if ended(&going).is_some() && ended(&unread).is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(ended(&going).unwrap()["status"], "completed");
        assert_eq!(ended(&unread).unwrap()["status"], "failed");
        let closed: BTreeSet<String> = of(&asked, "close")
            .iter()
            .map(|ask| str_of(&ask["bot"]))
            .collect();
        assert_eq!(
            closed,
            BTreeSet::from(["shop.wf-c2-*".to_owned(), "shop.wf-c3-*".to_owned()])
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_caller_hears_how_it_ended_with_where_the_rest_is() {
        let plan: Plan = serde_json::from_value(json!({"id": "r1", "caller": "shop.lead",
            "caller_id": 1, "turn": 1, "project": "shop", "roles": "/", "workspace": "/",
            "model": "openai/m", "effort": null, "mode": "auto", "held": null, "state": null, "args": null,
            "budget": null, "meta": {"name": "audit"}, "resumed_from": "r0", "started_ms": 0,
            "max_agents": 1000, "at_once": 4}))
        .unwrap();
        let ended = json!({"status": "completed", "result": {"bugs": 2}, "agents": 12,
            "nulls": 1, "reused": 4, "output_tokens": 5000, "ended_ms": 125_000, "kept": []});
        let said = told(&plan, &ended, Path::new("/runs/r1"));
        assert!(
            said.starts_with("Workflow audit (run r1) completed in 2m 5s: 12 agents, 1 null, 4 answered from run r0; 5000 output tokens."),
            "{said}"
        );
        assert!(said.contains("\"bugs\": 2"), "{said}");
        assert!(said.contains("/runs/r1/result.json"), "{said}");
        // The words view names the workflow that ended by it.
        assert_eq!(ended_name(&said), Some("audit"));
        assert_eq!(ended_name("Workflows are on"), None);
        let failed = json!({"status": "failed", "error": "TypeError: x", "agents": 1,
            "ended_ms": 5000});
        let said = told(&plan, &failed, Path::new("/runs/r1"));
        assert!(
            said.contains("failed after 5s") && said.contains("TypeError: x"),
            "{said}"
        );
        assert!(!said.contains("Result:"), "{said}");
        // A long result is told by its outline, never cut mid-value.
        let checks: Vec<Value> = (0..200)
            .map(|n| json!({"finding": format!("bug {n} in a long description"), "real": true}))
            .collect();
        let long = json!({"status": "completed", "ended_ms": 0, "kept": [],
            "result": {"found": 200, "checks": checks, "note": "x".repeat(400),
                "by_file": {"a.rs": 3, "b.rs": 4}}});
        let said = told(&plan, &long, Path::new("/runs/r1"));
        assert!(
            said.contains(
                "its outline):\nby_file: {a.rs, b.rs}\nchecks: [200 items]\nfound: 200\nnote: \"xxx"
            ),
            "{said}"
        );
        assert!(
            said.contains("… (400 bytes)") && !said.contains("left out"),
            "{said}"
        );
        let kept: Vec<String> = (0..1000)
            .map(|n| format!("shop.wf-r1-{n:040}'s worktree has uncommitted changes"))
            .collect();
        let many = json!({"status": "completed", "result": 1, "ended_ms": 0, "kept": kept});
        let said = told(&plan, &many, Path::new("/runs/r1"));
        assert!(said.len() < 2 * TOLD_BYTES, "{}", said.len());
        assert!(
            said.contains(" more kept; see \"kept\" in result.json."),
            "{said}"
        );
    }

    #[test]
    fn a_call_s_output_names_the_run_it_started() {
        let said = "Started workflow audit as run ab12cd34. You hear back once, when it ends.";
        assert_eq!(started_run(said).as_deref(), Some("ab12cd34"));
        let quoted = serde_json::to_string(said).unwrap();
        assert_eq!(started_run(&quoted).as_deref(), Some("ab12cd34"));
        assert_eq!(started_run("Stopping run ab12cd34."), None);
        assert_eq!(started_run("{\"error\": \"no\"}"), None);
    }
}
