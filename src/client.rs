//! The `agent` client: a build-like command over the shared daemon. It
//! connects to the daemon's Unix socket, starting one when none is running,
//! then relays the bot's event stream until the requested turn ends. The
//! JSONL stream is the contract for programs; `--pretty` is a human view.
use agent_runtime::{Error, Result, fail, fail_with};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    io::{BufRead, BufReader, IsTerminal, Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use agent_client::approver::{AUTO_EXPIRE_MS, AUTO_UNGATED, UNGATED};
use agent_client::policy::DEFAULT_COMPACTION_INSTRUCTIONS;

/// A command's answer on standard output. A reader that stopped reading,
/// as `| head` does, ends the command quietly, as SIGPIPE ends a C tool:
/// it has the part it wanted.
macro_rules! say {
    () => { emit(format_args!("\n")) };
    ($($arg:tt)*) => { emit(format_args!("{}\n", format_args!($($arg)*))) };
}
macro_rules! say_raw {
    ($($arg:tt)*) => { emit(format_args!($($arg)*)) };
}
fn emit(args: std::fmt::Arguments<'_>) {
    use std::io::Write;
    if let Err(error) = std::io::stdout().lock().write_fmt(args) {
        if error.kind() == std::io::ErrorKind::BrokenPipe {
            std::process::exit(0);
        }
        panic!("writing to stdout: {error}");
    }
}
const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
/// Shutdown drains each client and the event publisher under 5 s bounds,
/// after any grace period the caller gave running turns.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

fn startup_remaining(deadline: Instant) -> Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| Error::new("daemon_start_timeout"))
}

#[derive(Default)]
struct AuditFilters {
    kind: Option<String>,
    place: Option<String>,
    approved: Option<String>,
    access: Option<String>,
    outcome: Option<String>,
    tool: Option<String>,
    before: Option<i64>,
    older_than_ms: Option<u64>,
}

struct Options {
    store: PathBuf,
    socket: PathBuf,
    providers: Vec<String>,
    /// Whether the providers came from `~/.agent/config.toml` (or, with no
    /// `provider` there, from the key variables set), not the command line
    /// or AGENT_PROVIDER.
    providers_from_config: bool,
    /// Daemon-scoped values the caller stated, checked against a running
    /// daemon at attach. Defaults and environment-implied values never conflict.
    providers_explicit: bool,
    tools_explicit: bool,
    tools: String,
    /// `--without`: of the tools a new bot's creator passes on, those it
    /// goes without, comma-separated.
    without: Option<String>,
    /// A fork's allowed tools, comma-separated; empty allows none.
    allow: Option<String>,
    model: Option<String>,
    instructions: Option<String>,
    effort: Option<String>,
    /// `--speed`: a new bot's own, or this turn's on an existing bot.
    speed: Option<String>,
    workspace: Option<PathBuf>,
    bot: Option<String>,
    source: Option<String>,
    /// `run --fork`: the bot to copy and ask, instead of a bot to continue.
    fork: Option<String>,
    /// A fork's idle time before the daemon deletes it.
    expire_ms: Option<u64>,
    checkpoint: Option<i64>,
    request_id: Option<String>,
    bot_id: Option<i64>,
    /// A new bot's compaction instructions: the default text, a caller's
    /// own, or none with --no-compaction.
    compaction_instructions: Option<String>,
    compaction_model: Option<String>,
    fallback: Option<String>,
    discover: bool,
    dry_run: bool,
    after: i64,
    /// Listing filters: a GLOB on bot names, bots with a turn running,
    /// newest first.
    name: Option<String>,
    active: bool,
    created_by: Option<String>,
    newest: bool,
    /// The most a listing prints.
    limit: Option<usize>,
    /// `usage --since`: how far back, and `--bucket`: the series' step.
    since_ms: Option<u64>,
    /// `--no-turn-since`, as an age in ms.
    no_turn_ms: Option<u64>,
    /// Each `--from`: for messages, the kinds of sender listed,
    /// comma-separated; for store rehome, a folder that moved.
    from: Vec<String>,
    /// Each `store rehome --to`: where the `--from` in its place moved.
    to: Vec<String>,
    /// `audit`'s filters, each one of the trail's words, and its bounds.
    audit: AuditFilters,
    bucket_ms: Option<u64>,
    pretty: bool,
    new: bool,
    agents: bool,
    /// A new bot's role: `.agents/agents/ROLE.md` in the workspace or home.
    profile: Option<String>,
    /// The profile a client composed a new bot's instructions from itself,
    /// kept on the bot by name; nothing is read for it.
    profile_name: Option<String>,
    /// `run --metadata`: changes to the bot's metadata, a JSON object.
    metadata: Option<Value>,
    detach: bool,
    no_spawn: bool,
    /// `start --replace`: the daemon running now is replaced, whatever
    /// its version.
    replace: bool,
    timeout_ms: Option<u64>,
    /// `shutdown --grace`: milliseconds running turns may take to finish.
    grace_ms: u64,
    budget_tokens: Option<u64>,
    /// `run --turn-budget-tokens`: the submitted turn's own cap.
    turn_budget_tokens: Option<u64>,
    /// `--budget-counts`: what the budgets given count.
    budget_counts: Option<&'static str>,
    /// `run --image`: pictures sent with the prompt, by path.
    images: Vec<String>,
    /// `run --quote`: turns whose words the prompt quotes.
    quotes: Vec<Value>,
    /// `run --replaces`: the message, `BOT/N`, this prompt replaces.
    replaces: Option<(String, i64)>,
    turn: Option<i64>,
    keep_turns: Option<usize>,
    /// `follow --all`: every bot on one connection.
    all: bool,
    /// `wait --any`: return on the first resolved handle.
    any: bool,
    /// `approvals --full`: whole arguments for calls whose preview was cut.
    full: bool,
    /// `run --delivery`: what to do when the bot is busy.
    delivery: Option<String>,
    /// `run --attach-wait`: how long an attached message waits, in
    /// milliseconds; 0 as long as it takes.
    attach_wait_ms: Option<u64>,
    /// A new bot's approval mode and gated tools, and whether the mode
    /// was asked for with `--approval` rather than taken from
    /// `AGENT_APPROVAL`.
    approval: Option<String>,
    approval_asked: bool,
    approve: Option<String>,
    /// `answer`: the call, its request number, the gate, and the reason.
    call: Option<String>,
    request: Option<i64>,
    tag: Option<String>,
    reason: Option<String>,
    /// Daemon limits forwarded when this client starts the daemon.
    daemon_flags: Vec<(String, String)>,
    /// A new bot's settings, as `create` takes them, and the flags that set them.
    settings: serde_json::Map<String, Value>,
    settings_flags: Vec<String>,
    positional: Vec<String>,
    /// A companion's folder and variables, and the daemon's it keeps.
    cwd: Option<PathBuf>,
    env: Vec<String>,
    env_vars: Vec<String>,
    /// The `--store` and `--socket` flags, shell-quoted, that reach this
    /// daemon from any shell; empty when both are the defaults.
    target: String,
}

fn parse(args: &[String]) -> Result<Options> {
    let mut options = Options {
        socket: PathBuf::new(),
        store: PathBuf::new(),
        providers: Vec::new(),
        providers_from_config: false,
        providers_explicit: false,
        tools_explicit: false,
        without: None,
        tools: String::new(),
        allow: None,
        model: None,
        instructions: None,
        effort: None,
        speed: None,
        workspace: None,
        bot: None,
        source: None,
        fork: None,
        expire_ms: None,
        checkpoint: None,
        request_id: None,
        bot_id: None,
        compaction_instructions: Some(DEFAULT_COMPACTION_INSTRUCTIONS.to_owned()),
        compaction_model: None,
        fallback: None,
        discover: false,
        dry_run: false,
        after: 0,
        name: None,
        active: false,
        created_by: None,
        newest: false,
        limit: None,
        pretty: false,
        new: false,
        agents: false,
        profile: None,
        profile_name: None,
        metadata: None,
        detach: false,
        no_spawn: false,
        replace: false,
        timeout_ms: None,
        grace_ms: 0,
        since_ms: None,
        no_turn_ms: None,
        from: Vec::new(),
        to: Vec::new(),
        audit: AuditFilters::default(),
        bucket_ms: None,
        budget_tokens: None,
        turn_budget_tokens: None,
        budget_counts: None,
        images: Vec::new(),
        quotes: Vec::new(),
        replaces: None,
        turn: None,
        keep_turns: None,
        all: false,
        any: false,
        full: false,
        delivery: std::env::var("AGENT_DELIVERY").ok(),
        attach_wait_ms: None,
        approval: std::env::var("AGENT_APPROVAL")
            .ok()
            .filter(|mode| !mode.is_empty()),
        approval_asked: false,
        approve: None,
        call: None,
        request: None,
        tag: None,
        reason: None,
        daemon_flags: Vec::new(),
        settings: serde_json::Map::new(),
        settings_flags: Vec::new(),
        positional: Vec::new(),
        cwd: None,
        env: Vec::new(),
        env_vars: Vec::new(),
        target: String::new(),
    };
    let mut iter = args.iter();
    let mut socket = None;
    let mut store = None;
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--pretty" => options.pretty = true,
            "--no-spawn" => options.no_spawn = true,
            "--replace" => options.replace = true,
            "--new" => options.new = true,
            "--agents" => options.agents = true,
            "--no-compaction" => options.compaction_instructions = None,
            "--discover" => options.discover = true,
            "--dry-run" => options.dry_run = true,
            "--detach" => options.detach = true,
            "--all" => options.all = true,
            "--any" => options.any = true,
            "--full" => options.full = true,
            "--active" => options.active = true,
            "--newest" => options.newest = true,
            "--network" => {
                options.settings.insert("network".to_owned(), json!(true));
                options.settings_flags.push("--network".to_owned());
            }
            "--quiet-background" => {
                options
                    .settings
                    .insert("quiet_background".to_owned(), json!(true));
                options.settings_flags.push("--quiet-background".to_owned());
            }
            "--" => options.positional.extend(iter.by_ref().cloned()),
            flag if flag.starts_with("--") => {
                let value = iter
                    .next()
                    .ok_or(Error::with("usage", format!("{flag} needs a value")))?
                    .clone();
                match flag {
                    "--store" => store = Some(PathBuf::from(value)),
                    "--socket" => socket = Some(PathBuf::from(value)),
                    "--cwd" => options.cwd = Some(std::path::absolute(&value)?),
                    "--env" => options.env.push(value),
                    "--env-var" => options.env_vars.push(value),
                    "--provider" => {
                        options.providers.push(value);
                        options.providers_explicit = true;
                    }
                    "--tools" => {
                        options.tools = value;
                        options.tools_explicit = true;
                    }
                    "--without" => options.without = Some(value),
                    "--model" => options.model = Some(value),
                    "--profile" => options.profile = Some(value),
                    "--profile-name" => options.profile_name = Some(value),
                    "--metadata" => match serde_json::from_str(&value) {
                        Ok(object @ Value::Object(_)) => options.metadata = Some(object),
                        _ => return fail_with("usage", "--metadata is a JSON object"),
                    },
                    "--delivery" => options.delivery = Some(value),
                    "--approval" => {
                        options.approval = Some(value);
                        options.approval_asked = true;
                    }
                    "--approve" => options.approve = Some(value),
                    "--allow" => options.allow = Some(value),
                    "--call" => options.call = Some(value),
                    "--request" => {
                        options.request = Some(
                            value
                                .parse()
                                .map_err(|_| Error::with("usage", "--request needs an integer"))?,
                        )
                    }
                    "--tag" => options.tag = Some(value),
                    "--kind" => options.audit.kind = Some(value),
                    "--place" => options.audit.place = Some(value),
                    "--approved" => options.audit.approved = Some(value),
                    "--access" => options.audit.access = Some(value),
                    "--outcome" => options.audit.outcome = Some(value),
                    "--tool" => options.audit.tool = Some(value),
                    "--before" => {
                        options.audit.before = Some(
                            value
                                .parse()
                                .map_err(|_| Error::with("usage", "--before needs an integer"))?,
                        )
                    }
                    "--older-than" => {
                        options.audit.older_than_ms = Some(crate::cli::duration_ms(flag, &value)?)
                    }
                    "--name" => options.name = Some(value),
                    "--created-by" => options.created_by = Some(value),
                    "--limit" => {
                        options.limit = Some(
                            value
                                .parse()
                                .ok()
                                .filter(|n| *n > 0)
                                .ok_or(Error::with("usage", "--limit needs a positive integer"))?,
                        )
                    }
                    "--reason" => options.reason = Some(value),
                    "--instructions" => options.instructions = Some(value),
                    "--instructions-file" => {
                        options.instructions =
                            Some(std::fs::read_to_string(&value).map_err(|_| {
                                Error::with("usage", format!("cannot read {value}"))
                            })?)
                    }
                    "--compaction-instructions" => {
                        options.compaction_instructions = Some(value).filter(|v| !v.is_empty())
                    }
                    "--compaction-instructions-file" => {
                        options.compaction_instructions =
                            Some(std::fs::read_to_string(&value).map_err(|_| {
                                Error::with("usage", format!("cannot read {value}"))
                            })?)
                    }
                    "--compaction-model" => options.compaction_model = Some(value),
                    "--fallback" => options.fallback = Some(value),
                    "--effort" => options.effort = Some(value),
                    "--workspace" => options.workspace = Some(value.into()),
                    "--bot" => options.bot = Some(value),
                    "--source" => options.source = Some(value),
                    "--fork" => options.fork = Some(value),
                    "--expires" => options.expire_ms = Some(crate::cli::duration_ms(flag, &value)?),
                    "--attach-wait" => {
                        let ms = crate::cli::duration_ms(flag, &value)?;
                        if ms > agent_client::config::MAX_ATTACH_WAIT_MS {
                            return fail_with("usage", "--attach-wait is at most 365d");
                        }
                        options.attach_wait_ms = Some(ms);
                    }
                    "--checkpoint" => {
                        options.checkpoint =
                            Some(value.parse().map_err(|_| {
                                Error::with("usage", "--checkpoint needs an integer")
                            })?)
                    }
                    "--request-id" => options.request_id = Some(value),
                    "--bot-id" => {
                        options.bot_id = Some(
                            value
                                .parse()
                                .map_err(|_| Error::with("usage", "--bot-id needs an integer"))?,
                        )
                    }
                    "--keep-turns" => {
                        let keep = value.parse().ok().filter(|n| *n > 0).ok_or(Error::with(
                            "usage",
                            "--keep-turns needs a positive integer",
                        ))?;
                        // prune takes it as is; a new bot keeps it as its setting.
                        options.keep_turns = Some(keep);
                        options
                            .settings
                            .insert("keep_turns".to_owned(), json!(keep));
                        options.settings_flags.push(flag.to_owned());
                    }
                    "--grace" => options.grace_ms = crate::cli::duration_ms(flag, &value)?,
                    "--since" => options.since_ms = Some(crate::cli::duration_ms(flag, &value)?),
                    "--no-turn-since" => {
                        options.no_turn_ms = Some(crate::cli::duration_ms(flag, &value)?)
                    }
                    "--bucket" => options.bucket_ms = Some(crate::cli::duration_ms(flag, &value)?),
                    "--from" => options.from.push(value),
                    "--to" => options.to.push(value),
                    "--timeout" => {
                        options.timeout_ms = Some(crate::cli::duration_ms(flag, &value)?)
                    }
                    "--max-processes"
                    | "--max-lasting"
                    | "--max-active"
                    | "--max-connecting"
                    | "--max-pending"
                    | "--max-pending-bytes"
                    | "--max-input-bytes"
                    | "--max-readers"
                    | "--max-depth"
                    | "--restarts" => {
                        value.parse::<usize>().map_err(|_| {
                            Error::with("usage", format!("{flag} needs an integer"))
                        })?;
                        options.daemon_flags.push((flag.to_owned(), value));
                    }
                    "--max-load" => {
                        crate::cli::load(&value)?;
                        options.daemon_flags.push((flag.to_owned(), value));
                    }
                    "--stall-timeout" | "--idle-exit" => {
                        crate::cli::duration_secs(flag, &value)?;
                        options.daemon_flags.push((flag.to_owned(), value));
                    }
                    "--durability" => {
                        agent_runtime::store::Durability::parse(&value)
                            .ok_or(Error::with("usage", "--durability needs full or normal"))?;
                        options.daemon_flags.push((flag.to_owned(), value));
                    }
                    "--context-bytes"
                    | "--context-items"
                    | "--note-turns"
                    | "--compact-at"
                    | "--compact-keep"
                    | "--compact-tokens"
                    | "--post-turn-compact-percent"
                    | "--usable-window-percent"
                    | "--max-rounds"
                    | "--max-drops"
                    | "--max-restarts"
                    | "--max-output-tokens" => {
                        let number = value.parse::<u64>().map_err(|_| {
                            Error::with("usage", format!("{flag} needs an integer"))
                        })?;
                        // The daemon checks each setting's range.
                        let key = flag.trim_start_matches("--").replace('-', "_");
                        options.settings.insert(key, json!(number));
                        options.settings_flags.push(flag.to_owned());
                    }
                    "--hold" => {
                        let ms = crate::cli::duration_ms(flag, &value)?;
                        options.settings.insert("hold_ms".to_owned(), json!(ms));
                        options.settings_flags.push(flag.to_owned());
                    }
                    "--approval-hold" => {
                        let ms = crate::cli::duration_ms(flag, &value)?;
                        options
                            .settings
                            .insert("approval_hold_ms".to_owned(), json!(ms));
                        options.settings_flags.push(flag.to_owned());
                    }
                    "--sandbox" => {
                        if !matches!(
                            value.as_str(),
                            "read-only" | "workspace-write" | "danger-full-access"
                        ) {
                            return fail_with(
                                "usage",
                                "--sandbox needs read-only, workspace-write or danger-full-access",
                            );
                        }
                        options.settings.insert("sandbox".to_owned(), json!(value));
                        options.settings_flags.push(flag.to_owned());
                    }
                    "--writable" => {
                        let path = std::path::absolute(&value)?;
                        let path = path
                            .to_str()
                            .ok_or(Error::with("usage", "--writable needs a UTF-8 path"))?;
                        let writable = options
                            .settings
                            .entry("writable".to_owned())
                            .or_insert_with(|| json!([]));
                        if let Value::Array(paths) = writable {
                            paths.push(json!(path));
                        }
                        if !options.settings_flags.iter().any(|f| f == flag) {
                            options.settings_flags.push(flag.to_owned());
                        }
                    }
                    "--trailer" => {
                        let parts: Vec<&str> = value.split(',').filter(|p| !p.is_empty()).collect();
                        if let Some(part) = parts.iter().find(|p| !matches!(**p, "sender" | "time"))
                        {
                            return fail_with(
                                "usage",
                                format!("--trailer lists sender and time, not {part}"),
                            );
                        }
                        options.settings.insert("trailer".to_owned(), json!(parts));
                        options.settings_flags.push(flag.to_owned());
                    }
                    "--outputs" => {
                        let path = std::path::absolute(&value)?;
                        let path = path
                            .to_str()
                            .ok_or(Error::with("usage", "--outputs needs a UTF-8 path"))?;
                        options.settings.insert("outputs".to_owned(), json!(path));
                        options.settings_flags.push(flag.to_owned());
                    }
                    "--namespace" => {
                        options
                            .settings
                            .insert("namespace".to_owned(), json!(value));
                        options.settings_flags.push(flag.to_owned());
                    }
                    "--unix-socket" => {
                        let path = std::path::absolute(&value)?;
                        let path = path
                            .to_str()
                            .ok_or(Error::with("usage", "--unix-socket needs a UTF-8 path"))?;
                        let sockets = options
                            .settings
                            .entry("unix_sockets".to_owned())
                            .or_insert_with(|| json!([]));
                        if let Value::Array(sockets) = sockets {
                            sockets.push(json!(path));
                        }
                        if !options.settings_flags.iter().any(|f| f == flag) {
                            options.settings_flags.push(flag.to_owned());
                        }
                    }
                    "--domain" => {
                        let (pattern, access) = agent_runtime::sandbox::proxy::flag(&value)
                            .map_err(|why| Error::with("usage", format!("--domain {why}")))?;
                        let domains = options
                            .settings
                            .entry("domains".to_owned())
                            .or_insert_with(|| json!({}));
                        if let Value::Object(domains) = domains {
                            domains.insert(pattern, json!(access));
                        }
                        if !options.settings_flags.iter().any(|f| f == flag) {
                            options.settings_flags.push(flag.to_owned());
                        }
                    }
                    "--cache-ttl" => {
                        if !matches!(value.as_str(), "5m" | "1h" | "12h") {
                            return fail_with("usage", "--cache-ttl needs 5m, 1h or 12h");
                        }
                        options
                            .settings
                            .insert("cache_ttl".to_owned(), json!(value));
                        options.settings_flags.push(flag.to_owned());
                    }
                    "--speed" => {
                        if !matches!(value.as_str(), "standard" | "fast" | "ultrafast") {
                            return fail_with("usage", "--speed needs standard, fast or ultrafast");
                        }
                        options.speed = Some(value);
                    }
                    "--budget-tokens" => {
                        options.budget_tokens = Some(value.parse().map_err(|_| {
                            Error::with("usage", "--budget-tokens needs an integer")
                        })?)
                    }
                    "--image" => options.images.push(value),
                    "--quote" => options.quotes.push(quote(&value)?),
                    "--replaces" => {
                        let parsed = value.rsplit_once('/').and_then(|(bot, message)| {
                            let message = message.parse::<i64>().ok().filter(|m| *m > 0)?;
                            (!bot.is_empty()).then(|| (bot.to_owned(), message))
                        });
                        options.replaces = Some(
                            parsed.ok_or_else(|| Error::with("usage", "--replaces needs BOT/N"))?,
                        );
                    }
                    "--turn-budget-tokens" => {
                        options.turn_budget_tokens = Some(value.parse().map_err(|_| {
                            Error::with("usage", "--turn-budget-tokens needs an integer")
                        })?)
                    }
                    "--budget-counts" => {
                        options.budget_counts = Some(match value.as_str() {
                            "tokens" => "tokens",
                            "work" => "work",
                            _ => return fail_with("usage", "--budget-counts needs tokens or work"),
                        })
                    }
                    "--turn" => {
                        options.turn = Some(
                            value
                                .parse()
                                .map_err(|_| Error::with("usage", "--turn needs an integer"))?,
                        )
                    }
                    "--after" => {
                        options.after = value
                            .parse()
                            .map_err(|_| Error::with("usage", "--after needs an integer"))?
                    }
                    _ => return fail_with("usage", format!("unknown option {flag}")),
                }
            }
            _ => options.positional.push(arg.clone()),
        }
    }
    let paths = crate::client_path::resolve(store, socket)?;
    options.store = paths.store;
    options.socket = paths.socket;
    options.target = target(&options.store, &options.socket, paths.home_store.as_deref());
    if options.providers.is_empty() {
        options.providers =
            environment_providers(&|name| std::env::var(name).ok(), &|| Ok(config()?.provider))?;
        // Providers the config file names follow it while the daemon runs;
        // ones given on the command line or by AGENT_PROVIDER stay as given.
        options.providers_from_config =
            std::env::var("AGENT_PROVIDER").map_or(true, |specs| specs.trim().is_empty());
    }
    Ok(options)
}

/// The providers a daemon starts with when no `--provider` is given:
/// `AGENT_PROVIDER`, else the config's `provider`, `--provider` specs
/// separated by whitespace since a spec holds commas; otherwise those whose
/// well-known key variable is set. Like `AGENT_MODEL`, they are defaults: a
/// running daemon is not checked against them, since every shell a bot runs
/// inherits the daemon's environment.
pub(crate) fn environment_providers(
    var: &dyn Fn(&str) -> Option<String>,
    configured: &dyn Fn() -> Result<Option<String>>,
) -> Result<Vec<String>> {
    let set = |name| var(name).filter(|value| !value.trim().is_empty());
    if let Some(specs) = set("AGENT_PROVIDER").map_or_else(configured, |specs| Ok(Some(specs)))? {
        return Ok(specs.split_whitespace().map(str::to_owned).collect());
    }
    Ok([
        ("anthropic", "ANTHROPIC_API_KEY"),
        ("openai", "OPENAI_API_KEY"),
        ("openrouter", "OPENROUTER_API_KEY"),
    ]
    .into_iter()
    .filter(|(_, key)| set(key).is_some())
    .map(|(name, _)| name.to_owned())
    .collect())
}

/// The person's ~/.agent/config.toml, its error code kept.
fn config() -> Result<agent_client::config::Config> {
    agent_client::config::load().map_err(|error| match error.split_once(": ") {
        Some((code, detail)) => Error::with(code, detail),
        None => Error::with("config_invalid", error),
    })
}

struct Connection {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next: u64,
    pending: VecDeque<Value>,
    pub ready: Value,
}

impl Connection {
    fn connect(socket: &PathBuf) -> Result<Self> {
        Self::connect_until(socket, Instant::now() + STARTUP_TIMEOUT)
    }
    fn connect_until(socket: &PathBuf, deadline: Instant) -> Result<Self> {
        let connection = Self::greeted_until(socket, deadline)?;
        if connection.ready["protocol"].as_u64() != Some(agent_client::PROTOCOL) {
            // The greeting goes with the error: `start` shows which daemon
            // holds the socket, and `shutdown` may stop an older one.
            let detail = format!(
                "the daemon speaks protocol {}, this agent {}",
                connection.ready["protocol"],
                agent_client::PROTOCOL
            );
            return Err(Error::with("daemon_protocol_mismatch", detail)
                .facts(json!({"ready": connection.ready})));
        }
        Ok(connection)
    }
    /// A connection to whatever daemon holds `socket`, on its protocol.
    fn greeted_until(socket: &PathBuf, deadline: Instant) -> Result<Self> {
        startup_remaining(deadline)?;
        // Bound connect itself as well as readiness, including a full listener
        // backlog. This temporary I/O runtime has no worker threads.
        let stream = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()?
            .block_on(async {
                // In a Linux sandbox, the connection the daemon hands this
                // command.
                if let Some(stream) = agent_client::socket::handed(socket)
                    .map_err(|e| Error::with("daemon_unavailable", e.to_string()))?
                {
                    return Ok(stream);
                }
                tokio::time::timeout_at(deadline.into(), tokio::net::UnixStream::connect(socket))
                    .await
                    .map_err(|_| Error::new("daemon_start_timeout"))?
                    .map_err(|_| Error::new("daemon_unavailable"))?
                    .into_std()
                    .map_err(Error::from)
            })?;
        stream.set_nonblocking(false)?;
        let writer = stream.try_clone()?;
        let mut connection = Self {
            reader: BufReader::new(stream),
            writer,
            next: 0,
            pending: VecDeque::new(),
            ready: Value::Null,
        };
        connection.ready = connection.read_ready(deadline)?;
        if connection.ready["event"] != "ready" {
            return fail("daemon_protocol_mismatch");
        }
        Ok(connection)
    }
    /// The daemon's `ready` line, by `deadline`, or later for as long as
    /// the daemon keeps saying it starts: a `starting` line, which a daemon
    /// sends while it opens (and perhaps upgrades) its store, each one
    /// giving it `STARTUP_TIMEOUT` more. An upgrade can take minutes: the
    /// lines that tell one are said on stderr as they come, one each time
    /// its percentage moves.
    fn read_ready(&mut self, mut deadline: Instant) -> Result<Value> {
        let mut line = Vec::new();
        let mut said = None;
        loop {
            // Recompute the remaining budget before each read, so partial
            // lines cannot turn this into an indefinitely renewed idle timeout.
            self.reader
                .get_ref()
                .set_read_timeout(Some(startup_remaining(deadline)?))?;
            let bytes = match self.reader.fill_buf() {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    return fail("daemon_start_timeout");
                }
                Err(error) => return Err(error.into()),
            };
            if bytes.is_empty() {
                return fail("daemon_disconnected");
            }
            let newline = bytes.iter().position(|&byte| byte == b'\n');
            let consumed = newline.map_or(bytes.len(), |index| index + 1);
            line.extend_from_slice(&bytes[..consumed]);
            self.reader.consume(consumed);
            if newline.is_some() {
                let greeting: Value = serde_json::from_slice(&line)?;
                if greeting["event"] == "starting" {
                    deadline = deadline.max(Instant::now() + STARTUP_TIMEOUT);
                    if let Some(upgrade) = greeting.get("upgrade")
                        && said.as_ref() != Some(&upgrade["percent"])
                    {
                        eprintln!("{greeting}");
                        said = Some(upgrade["percent"].clone());
                    }
                    line.clear();
                    continue;
                }
                // Keep read-ahead bytes in the same buffer. Normal requests and
                // event streams may wait longer than the startup deadline.
                self.reader.get_ref().set_read_timeout(None)?;
                return Ok(greeting);
            }
        }
    }
    fn read_line(&mut self) -> Result<Value> {
        let mut line = String::new();
        if self.reader.read_line(&mut line)? == 0 {
            return fail("daemon_disconnected");
        }
        Ok(serde_json::from_str(&line)?)
    }
    fn request(&mut self, op: &str, mut params: Value) -> Result<Value> {
        self.next += 1;
        params["id"] = json!(self.next);
        params["op"] = json!(op);
        let mut line = serde_json::to_vec(&params)?;
        line.push(b'\n');
        self.writer.write_all(&line)?;
        loop {
            let message = self.read_line()?;
            if message.get("id").is_some_and(|id| *id == json!(self.next)) {
                return match Error::reported(&message) {
                    Some(error) => Err(error),
                    None => Ok(message["result"].clone()),
                };
            }
            if message.get("id").is_none() {
                self.pending.push_back(message);
            }
        }
    }
    fn history_item(&mut self, bot: &str, node: i64) -> Result<Value> {
        let mut read = self.request("history_items", json!({"bot":bot,"nodes":[node]}))?;
        if let Some(error) = Error::reported(&read["items"][0]) {
            return Err(error);
        }
        read.pointer_mut("/items/0/item")
            .map(Value::take)
            .ok_or(Error::new("daemon_protocol_mismatch"))
    }
    fn next_event(&mut self) -> Result<Value> {
        if let Some(event) = self.pending.pop_front() {
            return Ok(event);
        }
        loop {
            let message = self.read_line()?;
            if message.get("id").is_none() {
                return Ok(message);
            }
        }
    }
}

fn ensure_existing_daemon(options: &Options) -> Result<Connection> {
    // A command on existing bots must never initialize a replacement store.
    if !options.store.is_file() {
        return fail_with(
            "store_not_found",
            format!(
                "no store at {}; this command never creates one",
                options.store.display()
            ),
        );
    }
    ensure_daemon(options)
}

/// A running daemon serves whatever configuration started it. Every
/// daemon-scoped value this client stated must match what the daemon
/// announces, or the client fails here naming each difference, before any
/// work is submitted under a configuration nobody asked for.
fn check_daemon(options: &Options, ready: &Value) -> Result<()> {
    let mut differences = Vec::new();
    if options.providers_explicit {
        for spec in &options.providers {
            let requested = crate::server::ProviderSpec::parse(spec)?;
            // One of several instances is compared with its own binding.
            let running = &ready["providers"][&requested.name];
            let instance = requested.instance();
            let running = match running.get("instances") {
                Some(each) => &each[&instance],
                None if requested.account.is_none() => running,
                None => &Value::Null,
            };
            if running.is_null() {
                differences.push(format!("--provider {instance}: not registered"));
            } else if running["family"] != requested.family.name()
                || running["url"] != requested.url
                || running["transport"] != requested.transport()
                || (running["auth"] == "sigv4") != requested.sigv4
            {
                let signed = |sigv4| if sigv4 { " signed with SigV4" } else { "" };
                differences.push(format!(
                    "--provider {}: requested {},{} over {}{} but daemon has {},{} over {}{}",
                    instance,
                    requested.family.name(),
                    requested.url,
                    requested.transport(),
                    signed(requested.sigv4),
                    running["family"].as_str().unwrap_or(""),
                    running["url"].as_str().unwrap_or(""),
                    running["transport"].as_str().unwrap_or(""),
                    signed(running["auth"] == "sigv4")
                ));
            }
        }
    }
    for (flag, value) in &options.daemon_flags {
        if flag == "--durability" {
            let requested = agent_runtime::store::Durability::parse(value).map(|d| d.label());
            if ready["durability"].as_str() != requested {
                let running = ready["durability"].as_str().unwrap_or("none");
                differences.push(format!(
                    "{flag}: requested {value} but daemon has {running}"
                ));
            }
            continue;
        }
        let key = match flag.as_str() {
            "--max-processes" => "processes",
            "--max-lasting" => "lasting",
            "--max-active" => "active",
            "--max-connecting" => "connecting",
            "--max-pending" => "pending",
            "--max-pending-bytes" => "pending_bytes",
            "--max-input-bytes" => "input_bytes",
            "--max-readers" => "readers",
            "--max-load" => "load",
            "--max-depth" => "depth",
            "--restarts" => "restarts",
            "--stall-timeout" => "stall_timeout_seconds",
            "--idle-exit" => "idle_exit_seconds",
            _ => continue,
        };
        let running = &ready["limits"][key];
        if flag == "--max-load" {
            let requested = crate::cli::load(value).ok().filter(|load| *load > 0.0);
            if running.as_f64() != requested {
                differences.push(format!(
                    "{flag}: requested {value} but daemon has {running}"
                ));
            }
            continue;
        }
        let requested = match flag.as_str() {
            "--stall-timeout" | "--idle-exit" => crate::cli::duration_secs(flag, value).ok(),
            _ => value.parse::<u64>().ok(),
        }
        .filter(|value| {
            !matches!(flag.as_str(), "--idle-exit" | "--max-depth" | "--restarts") || *value != 0
        });
        if running.as_u64() != requested {
            differences.push(format!(
                "{flag}: requested {value} but daemon has {}",
                if running.is_null() {
                    "no value".to_owned()
                } else if key.ends_with("_seconds") {
                    format!("{running}s")
                } else {
                    running.to_string()
                }
            ));
        }
    }
    if differences.is_empty() {
        Ok(())
    } else {
        fail_with("daemon_configuration_mismatch", differences.join("; "))
    }
}

fn ensure_daemon(options: &Options) -> Result<Connection> {
    match connect_or_start(options) {
        Err(error) if older_daemon(&error).is_some() => match kept_older(options) {
            Some(why) => Err(kept(error, why)),
            // The command, refused by the older daemon, goes to the new one.
            None => match Start::read(options)? {
                start if start.providers.is_empty() => Err(kept(error, NO_PROVIDER_KEPT)),
                start => replace_older(&error, options, &start),
            },
        },
        result => result,
    }
}

/// A connection to the daemon already running, for a command on its bots,
/// which never starts one where none runs: one older than this agent is
/// replaced first, as `start` replaces it, and the command goes to the new
/// one.
fn connect_running(options: &Options) -> Result<Connection> {
    match Connection::connect(&options.socket) {
        Err(error) if older_daemon(&error).is_some() && !serves(options) => Err(kept(
            error,
            "nothing was sent: the socket is not the store's own, so which store the daemon \
             serves is not known here; `agent start` with its --store and --socket replaces it",
        )),
        Err(error) if older_daemon(&error).is_some() => ensure_existing_daemon(options),
        result => result,
    }
}

/// Whether the daemon on this agent's socket serves its store: the socket
/// is the one a daemon of that store listens on unless told otherwise. A
/// replacement starts on the store, so one for another store's daemon
/// would put this store's daemon in its place.
fn serves(options: &Options) -> bool {
    // Where `path` is, its folder resolved, as a store's own socket is
    // named from its resolved path.
    crate::client_path::default_socket(&options.store)
        .is_ok_and(|own| same_socket(&own, &options.socket))
}

/// Whether `a` and `b` name one socket: each made absolute, so a bare
/// name's folder is the current one, and its folder resolved.
fn same_socket(a: &Path, b: &Path) -> bool {
    let resolved = |path: &Path| {
        let path = std::path::absolute(path).ok()?;
        let folder = path.parent()?.canonicalize().ok()?;
        Some(folder.join(path.file_name()?))
    };
    resolved(a).is_some_and(|a| Some(a) == resolved(b))
}

/// Why this agent leaves an older daemon running rather than replacing it:
/// none when it may. Only an agent that can start a daemon of its own stops
/// the older one, or the socket would be left with none, and never one a
/// bot's own shell runs, since replacing it waits for that bot's turn.
fn kept_older(options: &Options) -> Option<&'static str> {
    if std::env::var_os("AGENT_BOT_ID").is_some() {
        Some(
            "this agent was upgraded while the daemon ran, and a command from inside a bot's \
             turn does not replace the daemon running that turn, since replacing it waits for \
             the turn. Nothing was sent. `agent start` from outside any bot's turn replaces \
             it, as a client starting the daemon does, and the turn resumes on the new daemon",
        )
    } else if options.no_spawn {
        Some("nothing was sent: --no-spawn keeps it running, and `agent start` replaces it")
    } else {
        None
    }
}

/// Whether this agent runs inside a bot's turn on the store that turn's
/// daemon serves, which its shell inherits as `AGENT_STORE`: there it
/// never starts a daemon, as it never replaces one ([`kept_older`]). A
/// daemon on a store of the bot's own it starts as anyone would.
fn turn_s_store(options: &Options) -> bool {
    let inherited = (std::env::var_os("AGENT_BOT_ID").is_some())
        .then(|| std::env::var_os("AGENT_STORE"))
        .flatten()
        .filter(|store| !store.is_empty());
    inherited.is_some_and(|inherited| same_store(Path::new(&inherited), &options.store))
}

/// Whether `a` and `b` name one store: each by its real path, or, where
/// it is not there yet, its folder's real path and its name.
fn same_store(a: &Path, b: &Path) -> bool {
    let resolved = |path: &Path| {
        let path = std::path::absolute(path).ok()?;
        std::fs::canonicalize(&path).ok().or_else(|| {
            let folder = path.parent()?.canonicalize().ok()?;
            Some(folder.join(path.file_name()?))
        })
    };
    resolved(a).is_some_and(|a| Some(a) == resolved(b))
}

/// Why an older daemon is kept when no provider is set to start a new one.
const NO_PROVIDER_KEPT: &str = "nothing was sent: replacing it starts a new daemon, which needs a \
     provider (--provider, AGENT_PROVIDER, a provider key, or `provider` in config.toml)";

/// `error`, the older daemon's refusal, saying why it was kept.
fn kept(error: Error, why: &str) -> Error {
    let said = error.detail.clone().unwrap_or_default();
    Error {
        detail: Some(format!("{said}: {why}")),
        ..error
    }
}

/// Replace the older daemon `error` found on this agent's socket with one
/// of this agent's own, and connect to it. The older one is asked to stop
/// now, as `shutdown` with no grace stops it: its running turns park where
/// they are, their unanswered calls answered `daemon_shutdown`, and the new
/// daemon continues them (a daemon before protocol 36 ends them
/// interrupted). This agent's daemon starts at once, waiting on the store for it: the kernel hands
/// the store over the moment the older one exits, so nothing else that
/// starts a daemon then (a window of the older build that lost its
/// connection) can take it in between. The store keeps every chat, and
/// the new daemon upgrades it as it opens. A newer daemon is left alone and
/// `error` stands; who may replace one at all, `kept_older` says.
fn replace_older(error: &Error, options: &Options, start: &Start) -> Result<Connection> {
    let Some(pid) = older_daemon(error) else {
        return Err(error.clone());
    };
    replace(pid, options, start)
}

/// `start --replace`: the daemon running now replaced by this agent's own
/// as [`replace_older`] replaces an older one, whatever its version, so
/// an upgrade that kept the protocol still runs the new build (`sonny
/// update` asks for this). One older than this agent is replaced as any
/// start replaces it; a newer one is left alone and refused; none running,
/// this agent's starts.
fn replace_running(options: &Options) -> Result<Connection> {
    let running = match Connection::connect(&options.socket) {
        Ok(running) => running,
        Err(error) if error.code == "daemon_protocol_mismatch" => return ensure_daemon(options),
        Err(_) => return connect_or_start(options),
    };
    let pid = (running.ready["pid"].as_u64())
        .and_then(|pid| i32::try_from(pid).ok())
        .filter(|pid| *pid > 1)
        .ok_or(Error::new("daemon_protocol_mismatch"))?;
    drop(running);
    let refused = || Error::with("daemon_kept", "the daemon running now was kept");
    if let Some(why) = kept_older(options) {
        return Err(kept(refused(), why));
    }
    let start = Start::read(options)?;
    if start.providers.is_empty() {
        return Err(kept(refused(), NO_PROVIDER_KEPT));
    }
    replace(pid, options, &start)
}

/// Replace the daemon `pid` answering on `options`' socket with one of
/// this agent's own, as [`replace_older`] says.
fn replace(pid: i32, options: &Options, start: &Start) -> Result<Connection> {
    let socket = &options.socket;
    // Daemons since 0.6.0 take shutdown with a grace; an older one refuses
    // the field, or does not answer in time, and is sent SIGTERM, which
    // every one honors.
    let asked = match Connection::greeted_until(socket, Instant::now() + STARTUP_TIMEOUT) {
        // Another client replaced it first: its daemon is up or coming.
        Ok(again) if again.ready["pid"].as_u64() != Some(pid as u64) => {
            drop(again);
            return connect_or_start(options);
        }
        Ok(mut older) => older
            .reader
            .get_ref()
            .set_read_timeout(Some(STARTUP_TIMEOUT))
            .map_err(Error::from)
            .and_then(|()| older.request("shutdown", json!({"grace_ms": 0}))),
        Err(error) => Err(error),
    };
    if asked.is_err() {
        terminate(pid)?;
    }
    // Its wait outlasts this one's, so it still takes the store when the
    // older daemon exits just as this agent stops waiting.
    let mut started = spawn_daemon(options, start, Some(SHUTDOWN_TIMEOUT + STARTUP_TIMEOUT))?;
    await_exit_while(pid, SHUTDOWN_TIMEOUT, &mut started, &options.store)?;
    // One that gave up waiting before the older one had closed left the
    // store to no one: another starts now.
    if started.child.try_wait()?.is_some() {
        started = spawn_daemon(options, start, None)?;
    }
    started.ready(options, Instant::now() + STARTUP_TIMEOUT)
}

/// The pid of the daemon `error` met when it speaks an older protocol than
/// this agent.
fn older_daemon(error: &Error) -> Option<i32> {
    if error.code != "daemon_protocol_mismatch" {
        return None;
    }
    let ready = (error.facts.as_ref()).and_then(|facts| facts.get("ready"))?;
    (ready["protocol"].as_u64()? < agent_client::PROTOCOL).then_some(())?;
    (ready["pid"].as_u64())
        .and_then(|pid| i32::try_from(pid).ok())
        .filter(|pid| *pid > 1)
}

/// The daemon's lend of a bot's sandbox, for `agent sandbox --bot`: the
/// policy and environment its commands get, and the connection whose life
/// the bot's own socket listens for.
pub struct Lent {
    pub answer: Value,
    _connection: Connection,
}

/// Ask the daemon `flags` name (`--store`, `--socket`, else as any command
/// finds it) to lend bot `bot`'s sandbox, starting it as a command on a
/// bot does, unless `--no-spawn` is among them.
pub fn lend(flags: &[String], bot: &str, bot_id: Option<i64>) -> Result<Lent> {
    let args: Vec<String> = std::iter::once("sandbox".to_owned())
        .chain(flags.iter().cloned())
        .collect();
    let options = parse(&args)?;
    let mut connection = ensure_daemon(&options)?;
    let answer = connection.request("lend", json!({"bot": bot, "bot_id": bot_id}))?;
    Ok(Lent {
        answer,
        _connection: connection,
    })
}

/// The daemon answering on `options`' socket by `deadline`, if one does.
/// One that stays silent but still writes the store, as one does while it
/// copies a long log back as it closes, moves `deadline` on: it is at
/// work, not gone.
fn answering(options: &Options, deadline: &mut Instant) -> Result<Option<Connection>> {
    let mut writes = Writes::of(&options.store);
    loop {
        match Connection::connect_until(&options.socket, *deadline) {
            Ok(connection) => {
                check_daemon(options, &connection.ready)?;
                return Ok(Some(connection));
            }
            Err(error) if error.code == "daemon_start_timeout" && writes.moved() => {
                *deadline = Instant::now() + STARTUP_TIMEOUT;
            }
            // A daemon that answers with another protocol is running; starting
            // a second one for the same socket would not replace it.
            Err(error)
                if error.code == "daemon_start_timeout"
                    || error.code == "daemon_protocol_mismatch" =>
            {
                return Err(error);
            }
            Err(_) => return Ok(None),
        }
    }
}

fn connect_or_start(options: &Options) -> Result<Connection> {
    let mut deadline = Instant::now() + STARTUP_TIMEOUT;
    if let Some(connection) = answering(options, &mut deadline)? {
        return Ok(connection);
    }
    startup_remaining(deadline)?;
    if options.no_spawn {
        return fail_with("daemon_unavailable", options.socket.display().to_string());
    }
    if turn_s_store(options) {
        return fail_with(
            "daemon_unavailable",
            format!(
                "{}: no daemon answers for the store this bot's turn runs on, and a command \
                 from inside a bot's turn does not start one there, since the daemon it \
                 started would be this agent's build in the person's own one's place. \
                 `agent start` from outside any bot's turn starts it; a daemon of the \
                 bot's own takes a --store of its own",
                options.socket.display()
            ),
        );
    }
    let start = Start::read(options)?;
    if start.providers.is_empty() {
        return fail_with(
            "provider_required",
            "no provider: pass --provider (anthropic, openai, openrouter, chatgpt, bedrock, bedrock-openai, bedrock-openai-runtime, or NAME=FAMILY,URL,KEY_ENV), set AGENT_PROVIDER, or export a provider key",
        );
    }
    spawn_daemon(options, &start, None)?.ready(options, deadline)
}

/// What a daemon this agent starts is given beyond the agent's own
/// environment: the keys in `~/.agent/keys/env`, over it, and the providers.
/// Read only when a daemon starts, never for a command a daemon answers.
struct Start {
    environment: Vec<(String, String)>,
    providers: Vec<String>,
}

impl Start {
    fn read(options: &Options) -> Result<Self> {
        let environment =
            agent_client::env_file::for_daemon().map_err(|error| match error.split_once(": ") {
                Some((code, detail)) => Error::with(code, detail),
                None => Error::with("env_file_invalid", error),
            })?;
        // A key the file sets names its provider as one this agent's
        // environment sets would; an empty value there unsets it. Only a
        // `--provider` stands as given; providers inferred from this
        // agent's environment are inferred again with the file over it.
        let providers = match options.providers_explicit {
            true => options.providers.clone(),
            false => environment_providers(
                &|name| match environment.iter().rev().find(|(key, _)| key == name) {
                    Some((_, value)) => Some(value.clone()),
                    None => std::env::var(name).ok(),
                },
                &|| Ok(config()?.provider),
            )?,
        };
        Ok(Self {
            environment,
            providers,
        })
    }
}

/// A daemon this agent started, until it answers.
struct Started {
    child: std::process::Child,
    log: std::ffi::OsString,
    /// Where its output starts in the log other starts append to.
    from: u64,
}

/// Start the daemon `options` name, with `start`; with `await_owner`, one
/// that waits that long for the daemon holding its store to exit.
fn spawn_daemon(
    options: &Options,
    start: &Start,
    await_owner: Option<Duration>,
) -> Result<Started> {
    // The daemon's folder and log are its user's alone, as the daemon
    // makes its own files; a folder that exists keeps its mode.
    if let Some(parent) = options.store.parent() {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    let mut log = options.store.clone().into_os_string();
    log.push(".log");
    let log_path = log;
    let log = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&log_path)?
    };
    // Other starts of this store append to the same log; only what follows
    // this point, from our child, is ours to report.
    let from = log.metadata()?.len();
    let mut command = Command::new(std::env::current_exe()?);
    for (key, value) in &start.environment {
        match value.is_empty() {
            true => command.env_remove(key),
            false => command.env(key, value),
        };
    }
    // Bash runs ~/.bashrc before every `bash -c` it thinks ssh started,
    // which it tells by these two. The daemon outlives the login anyway;
    // SSH_CONNECTION stays, to say the person is remote.
    command
        .env_remove("SSH_CLIENT")
        .env_remove("SSH2_CLIENT")
        .arg("serve")
        .arg("--store")
        .arg(&options.store)
        .arg("--socket")
        .arg(&options.socket);
    for provider in &start.providers {
        command.arg("--provider").arg(provider);
    }
    if let Some(wait) = await_owner {
        command
            .arg("--await-owner")
            .arg(format!("{}s", wait.as_secs()));
    }
    for (flag, value) in &options.daemon_flags {
        command.arg(flag).arg(value);
    }
    // The person's `[daemon]` limits, for this machine, where the command
    // line set none.
    let configured = agent_client::config::daemon_flags(&config()?.daemon)
        .map_err(|error| Error::with("config_invalid", error))?;
    for (flag, value) in configured {
        if !options.daemon_flags.iter().any(|(given, _)| *given == flag) {
            command.arg(flag).arg(value);
        }
    }
    for name in agent_client::TERMINAL_PLACES {
        command.arg("--shell-exclude").arg(name);
    }
    for name in agent_client::PROTECTED {
        command.arg("--protect").arg(name);
    }
    for name in agent_client::PROTECTED_EXISTING {
        command.arg("--protect-existing").arg(name);
    }
    for folder in agent_client::OWN_COPIES {
        command.arg("--own-copy").arg(folder);
    }
    for (file, first) in agent_client::own_copy_files() {
        let mut value = file.into_os_string();
        value.push("=");
        value.push(first);
        command.arg("--own-copy-file").arg(value);
    }
    // Sonny reads its bots' command rules from here.
    if let Some(rules) = agent_client::config::rules() {
        command.arg("--protect-path").arg(rules);
    }
    // And the scheduler runs its jobs from here, unsandboxed; the settings
    // say how every bot is sandboxed. The other home too, where it is
    // there, for its own daemon's sake while that one is stopped.
    for home in agent_client::config::homes() {
        command.arg("--protect-path").arg(home);
    }
    // The keys this CLI gives the daemon, which no bot's command reads:
    // one that could would send them anywhere the network reaches. And the
    // folders the person lists as `[sandbox] unreadable`.
    for folder in agent_client::hidden::folders(&config()?) {
        command.arg("--unreadable").arg(folder);
    }
    // Where clients keep the sockets of the programs they run for bots
    // outside the sandbox, which do as they are asked as the person.
    if let Some(run) = agent_client::config::run() {
        command.arg("--wall").arg(run);
    }
    let file = config()?;
    for pattern in file.shell_environment_policy.excludes() {
        command.arg("--shell-exclude").arg(pattern);
    }
    for (pattern, model) in &file.fallbacks {
        command.arg("--fallbacks").arg(format!("{pattern}={model}"));
    }
    // Where the providers came from, so an edit there applies live.
    if let Some(file) = agent_client::config::path().filter(|_| options.providers_from_config) {
        command.arg("--provider-config").arg(file);
    }
    // Discovery's catalog, rewritten by every start of the home store's
    // daemon; a daemon on another store leaves it alone.
    if let Some(models) = home_models(&options.store) {
        command
            .arg("--models")
            .arg(agent_client::models::discovered(&models));
    }
    agent_client::own_session(&mut command);
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log))
        .spawn()?;
    Ok(Started {
        child,
        log: log_path,
        from,
    })
}

impl Started {
    /// A connection to the daemon on `options`' socket once one of this
    /// agent's protocol answers there by `deadline`: this one, or the one
    /// that took the store before it.
    fn ready(mut self, options: &Options, mut deadline: Instant) -> Result<Connection> {
        // A child that lost the store said who holds it.
        let timed_out = |started: &mut Self, error: Error| match error.code.as_str() {
            "daemon_start_timeout" => started.failure().unwrap_or(error),
            _ => error,
        };
        loop {
            match answering(options, &mut deadline) {
                Ok(Some(connection)) => return Ok(connection),
                Ok(None) => {}
                Err(error) => return Err(timed_out(&mut self, error)),
            }
            if let Some(status) = self.child.try_wait()?
                && status.code() != Some(crate::DAEMON_OWNERSHIP_CONFLICT)
            {
                // The owner might have become ready while our child exited.
                if let Ok(Some(connection)) = answering(options, &mut deadline) {
                    return Ok(connection);
                }
                // The child reports its failure as the CLI does, one JSON
                // line carrying its pid; that error is this command's.
                return Err(self.failure().unwrap_or_else(|| {
                    Error::with(
                        "daemon_start_failed",
                        format!(
                            "daemon exited with {status}; its output is in {}",
                            Path::new(&self.log).display()
                        ),
                    )
                }));
            }
            // An ownership-conflict exit only says our child lost. The
            // winner can still be recovering its store before binding the
            // socket.
            match startup_remaining(deadline) {
                Ok(left) => std::thread::sleep(Duration::from_millis(5).min(left)),
                Err(error) => return Err(timed_out(&mut self, error)),
            }
        }
    }

    /// The error the child reported, once it has exited.
    fn failure(&mut self) -> Option<Error> {
        self.child.try_wait().ok().flatten()?;
        child_failure(&self.log, self.from, self.child.id())
    }
}

/// The last error the daemon `pid` reported in `log` past `start`.
fn child_failure(log: &std::ffi::OsStr, start: u64, pid: u32) -> Option<Error> {
    use std::io::{Read, Seek};
    let mut file = std::fs::File::open(log).ok()?;
    file.seek(std::io::SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    String::from_utf8_lossy(&bytes)
        .lines()
        .rev()
        .find_map(|line| {
            let mut value: Value = serde_json::from_str(line).ok()?;
            (value.get("pid")?.as_u64()? == u64::from(pid)).then_some(())?;
            value.as_object_mut()?.remove("pid");
            Error::reported(&value)
        })
}

/// Explicit text wins; `--agents` composes the shared policy for the
/// workspace, and `--profile` composes it in that role; otherwise the
/// preamble alone.
fn composed_instructions(
    options: &Options,
    workspace: &str,
    role: Option<&agent_client::policy::Profile>,
) -> Result<String> {
    if (options.agents || role.is_some()) && options.instructions.is_some() {
        return fail_with(
            "usage",
            "--agents and --profile compose instructions; --instructions sets them",
        );
    }
    if let Some(text) = &options.instructions {
        return Ok(text.clone());
    }
    if options.agents || role.is_some() {
        let workspace = std::path::Path::new(workspace);
        let failed =
            |error: agent_client::policy::Failure| Error::with(error.code(), error.to_string());
        let memory = agent_client::policy::memory_indexes(workspace).map_err(failed)?;
        return agent_client::policy::instructions(workspace, role, &memory)
            .map(|composed| composed.text)
            .map_err(failed);
    }
    // What a new bot is told when the caller gives no instructions: the
    // harness preamble every client shares. `--agents` layers AGENTS.md
    // files and skills on top; a program that wants that asks for it.
    Ok(agent_client::policy::PREAMBLE.to_owned())
}

/// The role a new bot is started in, which must exist.
fn role(options: &Options, workspace: &str) -> Result<Option<agent_client::policy::Profile>> {
    let Some(name) = &options.profile else {
        return Ok(None);
    };
    agent_client::policy::profile(std::path::Path::new(workspace), name)
        .map_err(|error| Error::with(error.code(), error.to_string()))?
        .map(Some)
        .ok_or_else(|| {
            Error::with(
                "profile_not_found",
                format!("no .agents/agents/{name}.md in the workspace or ~/.agents/agents"),
            )
        })
}

/// Inside a bot's shell tool the daemon names the bot; a client run there
/// declares that bot as the creator of anything it creates or forks.
fn created_by() -> Result<(Option<String>, Option<i64>)> {
    let name = std::env::var("AGENT_BOT").ok().filter(|b| !b.is_empty());
    let id = std::env::var("AGENT_BOT_ID").ok();
    match (name, id) {
        (None, None) => Ok((None, None)),
        (Some(name), Some(id)) => {
            let id = id
                .parse::<i64>()
                .ok()
                .filter(|id| *id > 0)
                .ok_or(Error::new("creator_identity_required"))?;
            Ok((Some(name), Some(id)))
        }
        _ => fail("creator_identity_required"),
    }
}

/// Who makes a new bot: the bot whose shell this runs in, else the one
/// `--created-by` names, as a client that starts a bot for one of its agents
/// says, by its id, so the bot is that agent's while the prompt stays the
/// person's. An agent's shell makes bots only as itself.
fn made_by(
    options: &Options,
    connection: &mut Connection,
) -> Result<(Option<String>, Option<i64>)> {
    let (name, id) = created_by()?;
    match (&options.created_by, name) {
        (None, name) => Ok((name, id)),
        (Some(named), Some(name)) if *named == name => Ok((Some(name), id)),
        (Some(_), Some(_)) => fail_with(
            "usage",
            "an agent's shell makes bots as itself; leave out --created-by",
        ),
        (Some(named), None) => {
            let maker = connection.request("inspect", json!({"bot": named}))?;
            Ok((Some(named.clone()), maker["bot_id"].as_i64()))
        }
    }
}

/// A handle refused in its form before 0.9.3, `turn:BOT/N`, with the
/// one it is now: the same number, since each turn kept its number as the
/// message that opened it.
fn ways_past_handle(handle: &str, mut error: Error) -> Error {
    if let Some(now) = handle.strip_prefix("turn:") {
        error.facts.get_or_insert_default().insert(
            "hint".into(),
            json!(format!(
                "turn:BOT/N is the form before 0.9.3; the same message is {now} now"
            )),
        );
    }
    error
}

/// A `--quote`: `BOT/N`, a message as its handle names it, and `:reply`
/// for the reply the turn that took it in ended with.
fn quote(value: &str) -> Result<Value> {
    let (handle, reply) = match value.strip_suffix(":reply") {
        Some(handle) => (handle, true),
        None => (value, false),
    };
    let parsed = handle.rsplit_once('/').and_then(|(bot, message)| {
        let message = message.parse::<i64>().ok().filter(|message| *message > 0)?;
        (!bot.is_empty() && !bot.contains(':')).then_some((bot, message))
    });
    let Some((bot, message)) = parsed else {
        return Err(ways_past_handle(
            handle,
            Error::with("usage", "--quote needs BOT/N or BOT/N:reply"),
        ));
    };
    let mut quote = json!({"bot":bot,"message":message});
    if reply {
        quote["reply"] = json!(true);
    }
    Ok(quote)
}

/// Inside a bot's shell tool the daemon also names the turn; a prompt a
/// client submits from there is that turn's model's words, not a person's.
fn author() -> Result<Value> {
    let bot = std::env::var("AGENT_BOT").ok().filter(|b| !b.is_empty());
    let turn = std::env::var("AGENT_TURN").ok();
    match (bot, turn) {
        (None, None) => Ok(Value::Null),
        (Some(bot), Some(turn)) => {
            let turn = turn
                .parse::<i64>()
                .ok()
                .filter(|turn| *turn > 0)
                .ok_or(Error::new("author_turn_required"))?;
            Ok(json!({"bot":bot,"turn":turn}))
        }
        _ => fail("author_turn_required"),
    }
}

/// A `select` that goes without `taken` too: an exact list less those
/// taken, else all but those it removes and those taken.
pub(crate) fn going_without(select: &Value, taken: &[String]) -> Value {
    let taken_away = |name: &&Value| taken.iter().any(|taken| **name == taken.as_str());
    match select {
        Value::Array(only) => json!(
            only.iter()
                .filter(|name| !taken_away(name))
                .collect::<Vec<&Value>>()
        ),
        _ => {
            let mut remove = select["remove"].as_array().cloned().unwrap_or_default();
            for name in taken {
                if !remove.iter().any(|had| had == name.as_str()) {
                    remove.push(json!(name));
                }
            }
            json!({ "remove": remove })
        }
    }
}

/// Of the tools `passed` on, those a bot with `select` gets.
fn selected<'a>(passed: &'a [String], select: &Value) -> Vec<&'a String> {
    let named =
        |list: &Value, name: &str| (list.as_array().into_iter().flatten()).any(|had| had == name);
    (passed.iter())
        .filter(|name| match select {
            Value::Null => true,
            Value::Array(_) => named(select, name.as_str()),
            _ => !named(&select["remove"], name.as_str()),
        })
        .collect()
}

/// Whether a bot record has a gate the `auto` approver answers: none for
/// a bot that never asks, whatever gates it keeps.
fn answered_by_auto(bot: &Value) -> bool {
    bot["settings"]["approval_policy"] != "never"
        && bot["gates"]
            .as_array()
            .is_some_and(|gates| gates.iter().any(|gate| gate["tag"] == "auto"))
}

/// An `auto` bot needs an approver serving `auto`, such as the one Sonny
/// keeps as the daemon's companion (`sonny reviewer`): the CLI decides
/// nothing itself, so without one its calls could only wait and be denied.
fn require_approver(connection: &mut Connection) -> Result<()> {
    let stats = connection.request("stats", json!({}))?;
    let served = stats["approvers"]
        .as_array()
        .is_some_and(|tags| tags.iter().any(|tag| tag == "auto"));
    if served {
        return Ok(());
    }
    Err(Error::with(
        "approver_not_serving",
        "no approver serves auto; a client must serve it with serve_approvals",
    )
    .facts(json!({"tag":"auto"})))
}

/// The gate a new bot asks for, as `create` or `fork` fields. The mode
/// comes from --approval or AGENT_APPROVAL, `full` by default: no gate,
/// asked for as none when --approval names it, so a bot made by another,
/// which keeps its creator's gates, is refused rather than given them.
/// `manual` gates --approve, or every tool the bot has but those never
/// gated (`UNGATED`), for a person or a program to answer; `auto`
/// leaves `read` ungated too. `never` asks for no gate and the setting
/// that refuses what any gate it keeps would ask about.
/// The gate `options` ask for over `tools`; with `sets`, sets its
/// creator's gates name, which it holds too, it is kept though no tool it
/// has now is gated, for the tools those sets gain later.
fn requested_gate(options: &Options, tools: &[String], sets: bool) -> Result<Value> {
    // The tools gated: --approve, or every tool but the ungated ones.
    let approve = |ungated: &[&str]| -> Result<Vec<String>> {
        let approve: Vec<String> = match &options.approve {
            Some(list) => list
                .split(',')
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
                .collect(),
            None => tools
                .iter()
                .filter(|t| !ungated.contains(&t.as_str()))
                .cloned()
                .collect(),
        };
        // Asked to gate nothing: refused rather than run ungated.
        if approve.is_empty() && options.approve.is_some() {
            return fail_with("usage", "--approve names no tools");
        }
        Ok(approve)
    };
    match options.approval.as_deref().unwrap_or("full") {
        "full" | "never" if options.approve.is_some() => fail_with(
            "usage",
            "--approve names tools for an approver; use --approval manual or auto",
        ),
        "full" if options.approval_asked => Ok(json!({"approve": []})),
        "full" | "never" => Ok(json!({})),
        // A bot with only ungated tools has nothing to wait for.
        "manual" => Ok(match approve(&UNGATED)? {
            approve if approve.is_empty() && !sets => json!({}),
            approve => json!({"approve":approve,"approver":"manual"}),
        }),
        // The same tools, answered by the approver serving `auto`, which
        // has until the expiry before the call is denied and the turn ends.
        "auto" => Ok(match approve(&AUTO_UNGATED)? {
            approve if approve.is_empty() && !sets => json!({}),
            approve => json!({"approve":approve,"approver":"auto",
                "approve_expire_ms":AUTO_EXPIRE_MS}),
        }),
        mode => fail_with(
            "usage",
            format!("unknown approval mode {mode}; use full, manual, auto, or never"),
        ),
    }
}

fn unique(prefix: &str) -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("{prefix}-{millis}-{}", std::process::id())
}

pub fn main(args: Vec<String>) -> Result<i32> {
    let command = args[0].as_str();
    let options = parse(&args[1..])?;
    if std::env::var("AGENT_SHELL_CONTEXT").as_deref() == Ok("1")
        && (command == "follow"
            || command == "wait"
            || (command == "run"
                && !options.detach
                && options.delivery.as_deref() != Some("attach")))
    {
        return fail_with(
            "blocking_tool_client",
            "use run --detach to submit peer work and the wait tool to collect it; a blocking client would hold a process-budget unit while waiting; \
             turns and audit, which list how a bot's turns and calls ended, return at once",
        );
    }
    match command {
        "run" => run(&options),
        "follow" => follow(&options),
        "fork" => fork(&options),
        "interrupt" => interrupt(&options),
        "ps" => {
            let mut connection = connect_running(&options)?;
            // Every page, as the daemon hands them, into one list.
            let (mut query, mut rows) = (json!({"bot": options.bot}), Vec::new());
            loop {
                let mut page = connection.request("processes", query.clone())?;
                if let Some(found) = page["processes"].as_array_mut() {
                    rows.append(found);
                }
                match page.get("next_after") {
                    Some(after) if !after.is_null() => query["after"] = after.clone(),
                    _ => break,
                }
            }
            print_json(&json!({"processes": rows}), options.pretty)?;
            Ok(0)
        }
        "stop" => {
            let bot = (options.bot.clone()).ok_or(Error::with("usage", "stop needs --bot"))?;
            let mut connection = connect_running(&options)?;
            let stopped = connection.request(
                "stop_process",
                json!({"bot": bot, "handle": options.positional[0]}),
            )?;
            print_json(&stopped, options.pretty)?;
            Ok(0)
        }
        "wait" => wait(&options),
        "inspect" => inspect(&options),
        "turns" => turns(&options),
        "messages" => messages(&options),

        "usage" => usage(&options),
        "rm" => remove(&options),
        "close" => close(&options),
        "prune" => prune(&options),
        "compact" => compact(&options),
        "approvals" => approvals(&options),
        "audit" => audit(&options),
        "store" => store(&options),
        "answer" => answer(&options),
        "companion" => companion(&options),
        "models" => models(&options),
        // The daemon's ready line, from the running one or one started now,
        // with the socket it answered on, so a caller that reached this
        // command over SSH knows what to forward. A daemon of another
        // protocol is printed too, then refused.
        "start" => {
            // Absolute, as a caller elsewhere must name it: a relative
            // AGENT_SOCKET is relative to this command's directory. A path
            // JSON cannot carry is refused before anything starts.
            let socket = std::path::absolute(&options.socket)?;
            let Some(socket) = socket.to_str().map(str::to_owned) else {
                return fail_with(
                    "socket_path_unsupported",
                    format!(
                        "{} is not UTF-8, so the ready line cannot name it",
                        socket.display()
                    ),
                );
            };
            let started = match options.replace {
                true => replace_running(&options),
                false => ensure_daemon(&options),
            };
            let (mut ready, refused) = match started {
                Ok(connection) => (connection.ready, None),
                Err(error) => match error.facts.as_ref().and_then(|facts| facts.get("ready")) {
                    Some(ready) => (ready.clone(), Some(error)),
                    None => return Err(error),
                },
            };
            ready["socket"] = json!(socket);
            print_json(&ready, options.pretty)?;
            refused.map_or(Ok(0), Err)
        }
        // About the daemon, not its bots: a fresh install's first one starts.
        "stats" => {
            let mut connection = ensure_daemon(&options)?;
            let stats = connection.request("stats", json!({}))?;
            print_json(&stats, options.pretty)?;
            Ok(0)
        }
        "ls" => list(&options),
        // The cord: an agent's shell pulls it as that agent.
        "pause" => {
            let reason = options
                .reason
                .clone()
                .ok_or(Error::with("usage", "pause needs --reason"))?;
            let by = std::env::var("AGENT_BOT").ok().filter(|b| !b.is_empty());
            let mut connection = ensure_daemon(&options)?;
            let paused = connection.request("pause", json!({"reason": reason, "by": by}))?;
            print_json(&paused, options.pretty)?;
            Ok(0)
        }
        // Let go as that agent, too, from an agent's own shell.
        "resume" => {
            let by = std::env::var("AGENT_BOT").ok().filter(|b| !b.is_empty());
            let mut connection = ensure_daemon(&options)?;
            let resumed = connection.request("resume", json!({"by": by}))?;
            print_json(&resumed, options.pretty)?;
            Ok(0)
        }
        "held" => {
            let mut connection = ensure_existing_daemon(&options)?;
            let held = connection.request(
                "held",
                json!({"after": options.after, "limit": options.limit.unwrap_or(64).min(256),
                    "bot": options.bot}),
            )?;
            print_json(&held, options.pretty)?;
            Ok(0)
        }
        "retry" => {
            let mut connection = ensure_daemon(&options)?;
            let retried = connection.request("retry_held", json!({"bot": options.bot}))?;
            print_json(&retried, options.pretty)?;
            Ok(0)
        }
        "pauses" => {
            let mut connection = ensure_existing_daemon(&options)?;
            let page = connection.request(
                "pauses",
                json!({"after": options.after, "limit": options.limit.unwrap_or(64).min(256),
                    "newest": options.newest}),
            )?;
            print_json(&page, options.pretty)?;
            Ok(0)
        }
        "shutdown" => {
            let mut connection = match Connection::connect(&options.socket) {
                Ok(connection) => connection,
                Err(error) => return stop_older(error, options.pretty),
            };
            let pid = connection.ready["pid"]
                .as_u64()
                .and_then(|pid| i32::try_from(pid).ok())
                .ok_or(Error::new("daemon_protocol_mismatch"))?;
            connection.request("shutdown", json!({"grace_ms": options.grace_ms}))?;
            await_exit(
                pid,
                SHUTDOWN_TIMEOUT + Duration::from_millis(options.grace_ms),
            )?;
            stopped(pid, options.pretty)
        }
        _ => fail("usage"),
    }
}

/// A daemon older than this agent cannot be asked to shut down in this
/// protocol, but every protocol honours SIGTERM: running turns park (end
/// as interrupted before protocol 36) and the store keeps every chat. This is how an upgrade on a
/// host replaces its daemon. A newer daemon, or a listener that did not greet
/// as a daemon, is left alone and the error stands.
fn stop_older(error: Error, pretty: bool) -> Result<i32> {
    let Some(pid) = older_daemon(&error) else {
        return Err(error);
    };
    terminate(pid)?;
    await_exit(pid, SHUTDOWN_TIMEOUT)?;
    stopped(pid, pretty)
}

/// SIGTERM to the daemon `pid`; one that has exited since it greeted is
/// already stopped.
fn terminate(pid: i32) -> Result<()> {
    // SAFETY: a signal to the process the daemon named as itself.
    if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return fail_with("daemon_stop_failed", error.to_string());
        }
    }
    Ok(())
}

/// What `shutdown` prints once the daemon is gone: which process stopped.
fn stopped(pid: i32, pretty: bool) -> Result<i32> {
    print_json(&json!({"stopped":true,"pid":pid}), pretty)?;
    Ok(0)
}

/// Return once the daemon process is gone, so a caller may copy or reopen
/// the store: it answers shutdown before it drains within the grace period,
/// parks what still runs, commits their records and closes the database. An
/// unreaped zombie counts as gone.
fn await_exit(pid: i32, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    while alive(pid) {
        if Instant::now() >= deadline {
            return fail_with("daemon_shutdown_timeout", pid.to_string());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// The store and its log as last looked at: a daemon that still writes
/// them works on them, however long it says nothing. Only a change counts,
/// not how recent a time the files carry, which a clock set back would
/// leave in the future.
struct Writes {
    files: [PathBuf; 2],
    seen: [Option<(std::time::SystemTime, u64)>; 2],
}
impl Writes {
    fn of(store: &Path) -> Self {
        let mut log = store.as_os_str().to_owned();
        log.push("-wal");
        let mut writes = Self {
            files: [store.to_owned(), log.into()],
            seen: [None, None],
        };
        writes.moved();
        writes
    }
    /// Whether either was written since the last look.
    fn moved(&mut self) -> bool {
        let now = self.files.each_ref().map(|path| {
            let found = std::fs::metadata(path).ok()?;
            Some((found.modified().ok()?, found.len()))
        });
        std::mem::replace(&mut self.seen, now) != now
    }
}

/// [`await_exit`], while `started` waits to take the store from it: a
/// start that fails for another reason fails this at once. Past `timeout`
/// the daemon is waited for another `STARTUP_TIMEOUT` each time it has
/// written `store` since the last look: copying a long log back as it
/// closes takes as long as the log is long.
fn await_exit_while(
    pid: i32,
    timeout: Duration,
    started: &mut Started,
    store: &Path,
) -> Result<()> {
    let mut deadline = Instant::now() + timeout;
    let mut writes = Writes::of(store);
    while alive(pid) {
        if let Some(status) = started.child.try_wait()?
            && status.code() != Some(crate::DAEMON_OWNERSHIP_CONFLICT)
        {
            return Err(started.failure().unwrap_or_else(|| {
                Error::with(
                    "daemon_start_failed",
                    format!("daemon exited with {status}"),
                )
            }));
        }
        if Instant::now() >= deadline {
            if !writes.moved() {
                return fail_with("daemon_shutdown_timeout", pid.to_string());
            }
            deadline = Instant::now() + STARTUP_TIMEOUT;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// Whether process `pid` runs; an unreaped zombie does not.
fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    let exists = unsafe { libc::kill(pid, 0) } == 0
        || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    if !exists {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        // SAFETY: proc_bsdinfo is plain data; all zeroes is a valid value.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of_val(&info) as i32;
        // SAFETY: info is a live proc_bsdinfo of exactly `size` bytes.
        let read = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            )
        };
        if read == size {
            return info.pbi_status != libc::SZOMB;
        }
        std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
    #[cfg(not(target_os = "macos"))]
    std::fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |stat| {
        stat.rsplit_once(") ")
            .is_none_or(|(_, state)| !state.starts_with('Z'))
    })
}

/// The person's model list, when `store` is the home store beside it
/// (`state.sqlite`): only that store's daemon writes discovery's catalog,
/// so a test, a side daemon or another file in the same folder never
/// replaces it. The folder is compared resolved, so an alias of it counts.
fn home_models(store: &Path) -> Option<PathBuf> {
    agent_client::models::path().filter(|models| {
        let place = |path: &Path| {
            Some((
                std::fs::canonicalize(path.parent()?).ok()?,
                path.file_name()?.to_owned(),
            ))
        };
        let home = place(&models.with_file_name("state.sqlite"));
        home.is_some() && home == place(store)
    })
}

/// The models clients offer: the person's `~/.agent/models` over
/// discovery's catalog beside it; reading them needs no daemon.
/// `--discover` rewrites the catalog from the listings of the providers the
/// daemon runs, as every daemon start does, and says on stderr what changed.
fn models(options: &Options) -> Result<i32> {
    let path = agent_client::models::path().ok_or(Error::with("usage", "set HOME"))?;
    if options.discover {
        let mut connection = ensure_daemon(options)?;
        if home_models(&options.store).is_none() {
            return fail_with(
                "usage",
                "--discover rewrites the home store's catalog; this store is another one (--store or AGENT_STORE), and its daemon's provider_models lists what its providers serve",
            );
        }
        let catalog = agent_client::models::discovered(&path);
        let listing = connection.request("provider_models", json!({}))?;
        let refreshed = agent_client::models::refresh(&catalog, &listing).map_err(Error::from)?;
        for (provider, said) in &refreshed.refused {
            eprintln!("{}: {}", visible(provider), visible(said));
        }
        for (sign, ids) in [('+', &refreshed.added), ('-', &refreshed.removed)] {
            for id in ids.iter().filter(|_| !refreshed.created) {
                eprintln!("{sign} {}", visible(id));
            }
        }
        match (
            refreshed.created,
            refreshed.added.len() + refreshed.removed.len(),
        ) {
            (true, _) => eprintln!("wrote {}", catalog.display()),
            (false, 0) => eprintln!("{} is up to date", catalog.display()),
            (false, _) => eprintln!("updated {}", catalog.display()),
        }
    }
    let models = agent_client::models::read(&path).map_err(Error::from)?;
    if options.pretty {
        for model in &models {
            match &model.note {
                Some(note) => say!("{}  # {}", visible(&model.id), visible(note)),
                None => say!("{}", visible(&model.id)),
            }
        }
    } else {
        print_json(
            &Value::Array(models.iter().map(|model| model.json()).collect()),
            false,
        )?;
    }
    // On stderr, so `[]` on stdout stays what a program reads.
    if models.is_empty() {
        eprintln!(
            "no models listed in {} or {}; agent models --discover lists the providers' models",
            path.display(),
            agent_client::models::discovered(&path).display()
        );
    }
    Ok(0)
}

fn print_json(value: &Value, pretty: bool) -> Result<()> {
    if pretty {
        say!("{}", serde_json::to_string_pretty(value)?);
    } else {
        say!("{value}");
    }
    Ok(())
}

fn workspace(options: &Options) -> Result<String> {
    let path = match &options.workspace {
        Some(path) => path.clone(),
        None => std::env::current_dir()?,
    };
    Ok(std::fs::canonicalize(path)?
        .to_str()
        .ok_or(Error::new("workspace_not_utf8"))?
        .to_owned())
}

fn run(options: &Options) -> Result<i32> {
    let mut words = options.positional.join(" ").into_bytes();
    if words == b"-" || (words.is_empty() && !std::io::stdin().is_terminal()) {
        words.clear();
        std::io::stdin()
            .take(agent_client::PROMPT_BYTES as u64 + 1)
            .read_to_end(&mut words)?;
    }
    if words.len() > agent_client::PROMPT_BYTES {
        return fail_with(
            "prompt_limit",
            format!("prompt may be up to {} bytes", agent_client::PROMPT_BYTES),
        );
    }
    let prompt = std::str::from_utf8(&words)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    if prompt.trim().is_empty() {
        return fail_with("usage", "run needs a prompt");
    }
    let from = author()?;
    // A named bot is continued, never silently replaced: an unknown name is an
    // error unless --new asks for creation. No name means a fresh identity.
    let created = options.new || options.bot.is_none();
    if options.created_by.is_some() && (!created || options.fork.is_some()) {
        return fail_with(
            "usage",
            "--created-by names who makes a new bot; use it with --new",
        );
    }
    // A new bot starts here or in --workspace; a bot keeps its folder
    // unless --workspace moves it, so only then is a folder resolved.
    let workspace = if created || options.workspace.is_some() {
        Some(workspace(options)?)
    } else {
        None
    };
    if !created && options.tools_explicit {
        return fail_with(
            "usage",
            "--tools chooses a new bot's tools; an existing bot keeps its own",
        );
    }
    if !created && (options.instructions.is_some() || options.agents || options.profile.is_some()) {
        return fail_with(
            "usage",
            "--instructions, --agents and --profile set a new bot's instructions; an existing bot keeps its own",
        );
    }
    if !created && !options.settings_flags.is_empty() {
        return fail_with(
            "usage",
            format!(
                "{} set a new bot's settings; an existing bot keeps its own",
                options.settings_flags.join(", ")
            ),
        );
    }
    let bot = options.bot.clone().unwrap_or_else(|| unique("bot"));
    // Only a message sent to this same bot, which a new bot has none of.
    let replaces = match &options.replaces {
        None => None,
        Some((to, message)) if *to == bot && !created => Some(*message),
        Some((to, message)) => {
            return fail_with(
                "usage",
                format!("--replaces names a message sent to --bot {bot}, not {to}/{message}"),
            );
        }
    };
    // Unsaid, a message steers: it joins the running turn at its next
    // round, or starts one, as the person's own words do. A folder or a
    // turn cap belongs to a turn of its own, which a steer may not be, so
    // with either it queues instead.
    let delivery = options.delivery.as_deref().unwrap_or(
        match options.workspace.is_some() || options.turn_budget_tokens.is_some() {
            true => "queue",
            false => "steer",
        },
    );
    agent_runtime::store::Delivery::requested(delivery)?;
    if options.attach_wait_ms.is_some() && delivery != "attach" {
        return fail_with("usage", "--attach-wait needs --delivery attach");
    }
    // How long an attached message waits is the client's to say, as its
    // delivery is: the flag, then config.toml, then a day.
    let wait_ms = match (delivery, options.attach_wait_ms) {
        ("attach", Some(ms)) => Some(ms).filter(|&ms| ms > 0),
        ("attach", None) => config()?.attach_wait(),
        _ => None,
    };
    let images = images(&options.images)?;
    let mut connection = ensure_daemon(options)?;
    // One key for the creation and the submission, so resending the same
    // command gets the bot and the turn it made the first time.
    let request_id = options.request_id.clone().unwrap_or_else(|| unique("run"));
    // A name may be reused between this request and submit. Carry the
    // identity that was actually inspected, created or forked.
    let bot_id = if let Some(source) = &options.fork {
        // The copy keeps its source's model, instructions, tools and folder.
        make_fork(options, &mut connection, source, &bot, Some(&request_id))?["bot_id"].as_i64()
    } else if created {
        // The client chooses; the bot retains. Nothing about a bot comes
        // from the daemon or from whichever client connects later.
        let workspace = workspace.as_deref().expect("a new bot resolves its folder");
        let role = role(options, workspace)?;
        let chosen = options
            .model
            .clone()
            .or_else(|| role.as_ref().and_then(|r| r.model.clone()));
        // A peer on its creator's model takes its creator's effort level too;
        // a model chosen for it takes its own --effort or none.
        let effort = options.effort.clone().or_else(|| {
            chosen
                .is_none()
                .then(|| std::env::var("AGENT_EFFORT").ok())
                .flatten()
                .filter(|level| !level.is_empty())
        });
        // Its speed the same way: --speed, else on its creator's model its
        // creator's, which a turn's shell has as AGENT_SPEED.
        let speed = options.speed.clone().or_else(|| {
            chosen
                .is_none()
                .then(|| std::env::var("AGENT_SPEED").ok())
                .flatten()
                .filter(|speed| !speed.is_empty())
        });
        let model = match chosen.or_else(|| std::env::var("AGENT_MODEL").ok()) {
            Some(model) => model,
            None => config()?.model.ok_or(Error::with(
                "usage",
                "a new bot needs a model: pass --model PROVIDER/MODEL, set AGENT_MODEL, or set model in ~/.agent/config.toml",
            ))?,
        };
        // --fallback, else none: the daemon gives the person's for its
        // model, also to a bot made before the entry was.
        let fallback = options.fallback.clone();
        let instructions = composed_instructions(options, workspace, role.as_ref())?;
        let (created_by, created_by_id) = made_by(options, &mut connection)?;
        // --tools, else the role's, else the default set for its model.
        let mut tools: Vec<String> = match role.as_ref().and_then(|r| r.tools.clone()) {
            Some(tools) if !options.tools_explicit => tools,
            _ if !options.tools_explicit => {
                let config = config()?;
                agent_client::default_tools(
                    &connection.ready["providers"],
                    &model,
                    config.web_search,
                    &config.web_search_off,
                )
                .into_iter()
                .map(str::to_owned)
                .collect()
            }
            _ => options
                .tools
                .split(',')
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
                .collect(),
        };
        // None the role's disallowedTools takes away, whoever names it.
        let taken = role.as_ref().and_then(|r| r.disallowed_tools.clone());
        tools.retain(|tool| agent_client::policy::allows(taken.as_deref(), tool));
        let without: Option<Vec<String>> = (options.without.as_deref()).map(|list| {
            (list.split(','))
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
                .chain(
                    (taken.iter().flatten())
                        .filter(|name| agent_runtime::tools::tool_name(name))
                        .cloned(),
                )
                .collect()
        });
        // Its creator, and the client tools it passes on by name.
        let maker = match &created_by {
            Some(by) => {
                let maker =
                    connection.request("inspect", json!({"bot": by, "bot_id": created_by_id}))?;
                let passed: Vec<String> = (maker["passes"].as_array().into_iter().flatten())
                    .filter_map(|name| name.as_str().map(str::to_owned))
                    .collect();
                Some((maker, passed))
            }
            None => None,
        };
        // --without: all its creator passes on but those. Else --tools
        // names every tool it gets: the daemon's and, of those its creator
        // passes on, the ones named, exactly. Else every one its creator
        // passes on the role leaves it.
        let (tools, select) = match (&maker, without, options.tools_explicit) {
            (Some((maker, _)), Some(without), _) => {
                (tools, Some(going_without(&maker["select"], &without)))
            }
            (None, Some(without), _) => (tools, Some(going_without(&Value::Null, &without))),
            (None, None, true) => (tools, None),
            (Some((_, passed)), None, true) => {
                let (named, tools): (Vec<String>, Vec<String>) =
                    tools.into_iter().partition(|tool| passed.contains(tool));
                (tools, Some(json!(named)))
            }
            // A profile's disallowedTools, by name: an entry that is no
            // tool's name, such as a command pattern, takes none away.
            (maker, None, false) => {
                let named: Vec<String> = (taken.iter().flatten())
                    .filter(|name| agent_runtime::tools::tool_name(name))
                    .cloned()
                    .collect();
                let select = maker
                    .as_ref()
                    .map_or(&Value::Null, |(maker, _)| &maker["select"]);
                (
                    tools,
                    (!named.is_empty()).then(|| going_without(select, &named)),
                )
            }
        };
        let mut settings = options.settings.clone();
        if let Some(speed) = speed {
            settings.insert("speed".to_owned(), json!(speed));
        }
        // The role's sandbox, unless --sandbox names one; the daemon keeps
        // it no looser than its creator's.
        if let Some(sandbox) = role.as_ref().and_then(|r| r.sandbox.as_deref())
            && !settings.contains_key("sandbox")
        {
            agent_client::policy::with_sandbox(&mut settings, sandbox)
                .map_err(|why| Error::with("invalid_setting", why))?;
        }
        if options.approval.as_deref() == Some("never") {
            settings.insert("approval_policy".into(), json!("never"));
        }
        if let Some(trailer) = &config()?.trailer {
            settings.entry("trailer").or_insert(json!(trailer));
        }
        if let Some(ms) = config()?.hold_ms {
            settings.entry("hold_ms").or_insert(json!(ms));
        }
        // The tiers and windows the person says models have, and the
        // long-context thresholds of their price sheet, as Sonny gives its
        // agents; each `run` sends them again as they change.
        let config = config()?;
        let prices = agent_client::config::prices(&config).ok();
        for (key, table) in agent_client::config::model_tables(&config, prices.as_deref()) {
            if !table.is_null() {
                settings.entry(key).or_insert(table);
            }
        }
        // Cut outputs go whole to a folder beside the store, as the
        // summary prompt goes by default; --outputs names another.
        if let Some(outputs) = agent_client::policy::outputs_beside(&options.store) {
            settings.entry("outputs").or_insert(json!(outputs));
        }
        let mut create = json!({"bot":bot,"workspace":workspace,"model":model,
            "instructions":instructions,"effort":effort,
            "budget_tokens":options.budget_tokens,
            "budget_counts":options.budget_tokens.and(options.budget_counts),"tools":tools,
            "created_by":created_by,"created_by_id":created_by_id,
            "compaction_instructions":options.compaction_instructions,
            "compaction_model":options.compaction_model,"fallback":fallback,
            "settings":settings,"request_id":request_id,
            // The role it is composed in, or the one its client composed
            // it in, kept on the bot.
            "profile":options.profile.as_ref().or(options.profile_name.as_ref()),
            "metadata":options.metadata});
        if let Some(select) = &select {
            create["select"] = select.clone();
        }
        // Its gate asks for the tools it gets, those it takes of its
        // creator's too: with no `select` of its own, as its creator
        // selects.
        let taken_on: Vec<String> = (maker.as_ref())
            .map(|(maker, passed)| {
                let select = select.as_ref().unwrap_or(&maker["select"]);
                selected(passed, select).into_iter().cloned().collect()
            })
            .unwrap_or_default();
        let gated: Vec<String> = tools.iter().chain(&taken_on).cloned().collect();
        let gated_sets = (maker.as_ref()).is_some_and(|(maker, _)| {
            (maker["gates"].as_array().into_iter().flatten())
                .any(|gate| gate["sets"].as_array().is_some_and(|sets| !sets.is_empty()))
        });
        if let Value::Object(mut gate) = requested_gate(options, &gated, gated_sets)? {
            // The tools it takes of its creator's, and the sets, that its
            // creator's gates hold, held by its own gate too, so a gate it
            // asks for beside its creator's reaches them as well: the sets
            // whatever --approve names, as no list of tools names a tool a
            // set gains later.
            if gate.contains_key("approver")
                && let Some((maker, _)) = &maker
            {
                let gates = maker["gates"].as_array().into_iter().flatten();
                if options.approve.is_none()
                    && let Some(Value::Array(approve)) = gate.get_mut("approve")
                {
                    for name in (gates.clone())
                        .flat_map(|gate| gate["tools"].as_array().into_iter().flatten())
                        .filter(|name| taken_on.iter().any(|taken| *name == taken.as_str()))
                    {
                        if !approve.contains(name) {
                            approve.push(name.clone());
                        }
                    }
                }
                let mut sets: Vec<Value> = Vec::new();
                for name in gates.flat_map(|gate| gate["sets"].as_array().into_iter().flatten()) {
                    if !sets.contains(name) {
                        sets.push(name.clone());
                    }
                }
                if !sets.is_empty() {
                    gate.insert("approve_sets".into(), json!(sets));
                }
            }
            // An approver first, so a gate nobody serves leaves no bot behind.
            if gate.get("approver").is_some_and(|tag| tag == "auto") {
                require_approver(&mut connection)?;
            }
            create.as_object_mut().expect("object").extend(gate);
        }
        connection.request("create", create)?["bot_id"].as_i64()
    } else {
        // Gates are the bot's own, set when it was made: a bot gated for
        // `auto` gets its approver back, as after a daemon restart.
        let record = connection.request("inspect", json!({"bot":bot,"bot_id":options.bot_id}))?;
        if answered_by_auto(&record) {
            require_approver(&mut connection)?;
        }
        // The person's `[speeds]`, `[context_windows]` and price sheet's
        // long-context thresholds as they are now, for the bot's next turn,
        // as Sonny keeps its agents on them. Not
        // from inside a bot's turn, whose socket configures no bot.
        if std::env::var_os("AGENT_BOT_ID").is_none() {
            // Against what it will have once the daemon takes a change kept
            // for its turn's end, so a file put back undoes that one too.
            let mut settings = record["settings"].clone();
            if let Some(Value::Object(kept)) = record["configure_pending"].get("settings") {
                for (name, value) in kept {
                    settings[name] = value.clone();
                }
            }
            let config = config()?;
            let prices = agent_client::config::prices(&config).ok();
            let changed =
                agent_client::config::model_tables_changed(&config, prices.as_deref(), &settings);
            if !changed.is_empty() {
                connection.request(
                    "configure",
                    json!({"bot": bot, "bot_id": record["bot_id"], "settings": changed}),
                )?;
            }
        }
        record["bot_id"].as_i64()
    }
    .ok_or_else(|| Error::new("daemon_protocol_mismatch"))?;
    // Live before the turn can start: text deltas go only to live
    // followers, so a follow sent after the submit could miss a fast
    // answer, whole or its start, while its replay caught up.
    let live = match options.detach {
        true => None,
        false => Some(follow_live(&mut connection, &bot)?),
    };
    let submitted = connection
        .request(
            "submit",
            json!({"bot":bot,"bot_id":bot_id,"request_id":request_id,"prompt":prompt,
                "images":(!images.is_empty()).then_some(images),
                "workspace":options.workspace.as_ref().and(workspace.as_ref()),
                "model":if created { Value::Null } else { json!(options.model) },
                "effort":if created { Value::Null } else { json!(options.effort) },
                "speed":if created { Value::Null } else { json!(options.speed) },
                "delivery":delivery,"expected_turn":options.turn,"from":from,
                "quotes":(!options.quotes.is_empty()).then_some(&options.quotes),
                "replaces":replaces,
                "budget_tokens":options.turn_budget_tokens,
                "budget_counts":options.turn_budget_tokens.and(options.budget_counts),
                "wait_ms":wait_ms,
                // A new bot's metadata goes on its first message too, so
                // the message keeps what it was sent with; a copy takes
                // its source's.
                "metadata":if created && options.fork.is_some() { None } else { options.metadata.as_ref() }}),
        )
        .map_err(|error| ways_past_busy(&bot, error))?;
    // An attached message has no turn of its own to follow.
    if options.detach || submitted["status"] == "attached" {
        print_json(&submitted, options.pretty)?;
        return Ok(0);
    }
    // The message's number: the turn it opens, or the one that takes it.
    let turn = submitted["message"]
        .as_i64()
        .ok_or(Error::new("daemon_protocol_mismatch"))?;
    let first = submitted["cursor"].as_i64().unwrap_or(0);
    let resent = submitted["duplicate"] == true;
    if resent {
        // A resent submission's turn may be over already: follow it from
        // its start, on a connection of its own, so nothing the follow
        // from now sent is shown.
        connection = Connection::connect(&options.socket)?;
        let after = submitted["cursor"].as_i64().map(|c| c - 1).unwrap_or(0);
        connection.request("follow", json!({"bot":bot,"after":after}))?;
    } else {
        // Of what came while the submit was answered, what follows it: the
        // durable from the submission's cursor, and this turn's live events.
        connection
            .pending
            .retain(|event| match event["cursor"].as_i64() {
                Some(cursor) => cursor >= first,
                None => {
                    event.get("turn").is_none_or(|t| t.is_null() || *t == turn)
                        || event["message"] == turn
                }
            });
    }
    let mut renderer = Renderer::new(options.pretty, Some(turn), &options.target);
    // The follow is this run's own; a terminal's status hears it is live.
    if let Some(live) = live.filter(|_| options.pretty && !resent) {
        renderer.event(&mut connection, &live)?;
    }
    if options.pretty {
        // What became of the message it replaces.
        let replaced = &submitted["replaced"];
        let replacing = match (replaced["status"].as_str(), replaced["handle"].as_str()) {
            (Some("taken"), Some(handle)) => format!(" (after {handle}, already taken in)"),
            (Some("withdrawn" | "failed"), Some(handle)) => format!(" (replacing {handle})"),
            _ => String::new(),
        };
        eprintln!(
            "agent: {bot}/{turn}{}{}{replacing}",
            if created { " (new bot)" } else { "" },
            workspace
                .as_deref()
                .map(|w| format!(" in {w}"))
                .unwrap_or_default()
        );
    }
    loop {
        let event = connection.next_event()?;
        if let Some(code) = renderer.event(&mut connection, &event)? {
            return Ok(code);
        }
    }
}

/// Follow `bot` from now, and return its `follow_live` once the follow is
/// live: what the bot did before is not this run's to show.
fn follow_live(connection: &mut Connection, bot: &str) -> Result<Value> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| Error::new("clock_before_epoch"))?
        .as_millis() as u64;
    connection.request("follow", json!({"bot":bot,"since_ms":now}))?;
    loop {
        let event = connection.next_event()?;
        if event["event"] == "follow_live" {
            return Ok(event);
        }
    }
}

/// Read the prompt's pictures within the same total the daemon accepts,
/// including files that grow while the command reads them.
fn images(paths: &[String]) -> Result<Vec<agent_runtime::codec::Image>> {
    use agent_runtime::codec::{IMAGES, IMAGES_BYTES, Image};
    use base64::Engine;
    if paths.len() > IMAGES {
        return fail_with(
            "image_limit",
            format!("a prompt may carry up to {IMAGES} images"),
        );
    }
    let mut remaining = IMAGES_BYTES;
    let mut images = Vec::with_capacity(paths.len());
    for (index, path) in paths.iter().enumerate() {
        let ext = Path::new(path)
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase);
        let media_type = match ext.as_deref() {
            Some("png") => "image/png",
            Some("jpg" | "jpeg") => "image/jpeg",
            Some("gif") => "image/gif",
            Some("webp") => "image/webp",
            _ => {
                return fail_with(
                    "usage",
                    format!("--image {path}: name a .png, .jpg, .jpeg, .gif or .webp file"),
                );
            }
        };
        let mut data = Vec::new();
        std::fs::File::open(path)
            .and_then(|file| file.take(remaining as u64 + 1).read_to_end(&mut data))
            .map_err(|error| Error::with("image_unreadable", format!("--image {path}: {error}")))?;
        remaining = remaining.checked_sub(data.len()).ok_or_else(|| {
            Error::with(
                "image_limit",
                format!("a prompt's images may be up to {IMAGES_BYTES} bytes together, decoded"),
            )
        })?;
        Image::check_signature(media_type, &data, index)?;
        images.push(Image {
            media_type: media_type.into(),
            data: base64::engine::general_purpose::STANDARD.encode(data),
        });
    }
    Ok(images)
}
/// A busy bot's refusal, with the ways past it as flags to copy: callers,
/// models included, do not act on a description of them. The daemon names
/// the same ways as request fields.
fn ways_past_busy(bot: &str, error: Error) -> Error {
    if error.code == "active_agent_limit" {
        let mut error = Error {
            detail: Some("the daemon runs as many turns as it may".into()),
            ..error
        };
        error.facts.get_or_insert_default().insert(
            "hint".into(),
            json!("resend with --delivery queue to run it when there is room"),
        );
        return error;
    }
    if error.code != "bot_busy" {
        return error;
    }
    // The refusal's own fact, as of the refusing transaction.
    let running = error
        .facts
        .as_deref()
        .and_then(|facts| facts.get("running_turn"))
        .and_then(Value::as_i64);
    let join = match running {
        Some(turn) => format!(
            "resend with --delivery steer --turn {turn} to add this to it, \
             or --delivery queue to run it afterwards"
        ),
        None => "resend with --delivery queue to run this after it".to_owned(),
    };
    let fork = format!(
        "; to ask without interrupting, run --detach --fork={bot} --bot NEW --allow '' --expires 15m -- QUESTION"
    );
    // The daemon's own detail names request fields; at the CLI the detail
    // states the refusal and the hint gives the ways past it in flags.
    let stated = match running {
        Some(turn) => format!("turn {turn} is running"),
        None => "earlier work is waiting".to_owned(),
    };
    let mut error = Error {
        detail: Some(stated),
        ..error
    };
    error
        .facts
        .get_or_insert_default()
        .insert("hint".into(), json!(format!("{join}{fork}")));
    error
}

/// The Unix ms `--since` ago names, when given.
fn since_ms(options: &Options) -> Result<Option<u64>> {
    let Some(ago) = options.since_ms else {
        return Ok(None);
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| Error::new("clock_before_epoch"))?
        .as_millis() as u64;
    Ok(Some(now.saturating_sub(ago)))
}

/// Where a follow starts: after `--after`'s cursor, or from the first event
/// written `--since` ago or later.
fn follow_from(options: &Options) -> Result<Value> {
    Ok(match since_ms(options)? {
        Some(since_ms) => json!({"since_ms":since_ms}),
        None => json!({"after":options.after}),
    })
}

fn follow(options: &Options) -> Result<i32> {
    // A GLOB pattern names whichever bots match, later ones too.
    let pattern = (options.bot.as_deref()).filter(|bot| bot.contains(['*', '?', '[']));
    if options.all || pattern.is_some() {
        // Every bot's events, or a pattern's, from a store-wide cursor,
        // then live, until the connection ends: the fleet controller's view.
        let mut connection = connect_running(options)?;
        let mut request = follow_from(options)?;
        request["bot"] = json!(pattern.unwrap_or("*"));
        connection.request("follow", request)?;
        let mut renderer = Renderer::new(options.pretty, None, &options.target);
        loop {
            let event = connection.next_event()?;
            renderer.event(&mut connection, &event)?;
        }
    }
    let bot = options
        .bot
        .clone()
        .ok_or(Error::with("usage", "follow needs --bot or --all"))?;
    let mut connection = connect_running(options)?;
    // Choose the turn before subscribing. If it finishes during attachment,
    // replay still delivers its terminal event; a later idle snapshot cannot
    // make us abandon events queued while waiting for an RPC response.
    // A time to follow from is taken first, so a turn ending after the
    // snapshot ends after it too, and its end is replayed.
    let mut request = follow_from(options)?;
    request["bot"] = json!(bot);
    let state = connection.request("inspect", json!({"bot":bot}))?;
    let turn = state["running_turn"].as_i64();
    connection.request("follow", request)?;
    let mut renderer = Renderer::new(options.pretty, turn, &options.target);
    loop {
        let event = connection.next_event()?;
        if let Some(code) = renderer.event(&mut connection, &event)? {
            return Ok(code);
        }
        // An initially idle bot only needs replay. Otherwise the selected
        // turn's terminal event decides the exit, whether replayed or live.
        if event["event"] == "follow_live" && turn.is_none() {
            renderer.flush();
            return Ok(0);
        }
    }
}

fn fork(options: &Options) -> Result<i32> {
    let (Some(source), Some(bot)) = (&options.source, &options.bot) else {
        return fail_with(
            "usage",
            "fork needs --source and --bot; --checkpoint N picks a message, default is an idle source's head or a running turn's newest finished round",
        );
    };
    let mut connection = connect_running(options)?;
    let result = make_fork(
        options,
        &mut connection,
        source,
        bot,
        options.request_id.as_deref(),
    )?;
    print_json(&result, options.pretty)?;
    Ok(0)
}

/// Fork `source` as `bot`, for `fork` and `run --fork`.
fn make_fork(
    options: &Options,
    connection: &mut Connection,
    source: &str,
    bot: &str,
    request_id: Option<&str>,
) -> Result<Value> {
    // A fork inherits only the conversation; its turns name their own workspace.
    let (created_by, created_by_id) = created_by()?;
    let mut request = json!({"source":source,"checkpoint":options.checkpoint,"bot":bot,
        "workspace":options.workspace.as_ref().map(|_| workspace(options)).transpose()?,
        "budget_tokens":options.budget_tokens,
        "budget_counts":options.budget_tokens.and(options.budget_counts),"request_id":request_id,
        "created_by":created_by,"created_by_id":created_by_id,"expire_ms":options.expire_ms});
    if let Some(allow) = &options.allow {
        let allow: Vec<&str> = allow.split(',').filter(|t| !t.is_empty()).collect();
        request["allow"] = json!(allow);
    }
    // A fork keeps its source's tools and gates. An approver its inherited
    // `auto` gate needs is checked first, so a gate nobody serves leaves no fork behind.
    let state = match connection.request("inspect", json!({"bot":source})) {
        // A keyed fork outlives its source: its resend is answered from the
        // fork, so it needs nothing from the source.
        Err(error) if error.code == "bot_not_found" && request_id.is_some() => {
            return connection.request("fork", request).map_err(ways_past_reach);
        }
        state => state?,
    };
    if answered_by_auto(&state) {
        require_approver(connection)?;
    }
    connection.request("fork", request).map_err(ways_past_reach)
}

/// A sandboxed caller's fork refused for a folder it may not write, as a
/// task's worktree is to its lead, with the ways past it as flags to copy.
fn ways_past_reach(mut error: Error) -> Error {
    let outside = error.code == "not_permitted"
        && (error.detail.as_deref())
            .is_some_and(|detail| detail.ends_with(crate::server::OUTSIDE_WRITABLE));
    if outside {
        error.facts.get_or_insert_default().insert(
            "hint".into(),
            json!(
                "fork with --workspace FOLDER, a folder this bot may write, when every other \
                 folder the source may write is this bot's too; or with --allow '' for a copy \
                 that may call no tool, which writes nothing"
            ),
        );
    }
    error
}

fn interrupt(options: &Options) -> Result<i32> {
    let bot = options
        .bot
        .clone()
        .ok_or(Error::with("usage", "interrupt needs --bot"))?;
    let mut connection = connect_running(options)?;
    // A named turn may be one still queued, which then never runs.
    let turn = match options.turn {
        Some(turn) => turn,
        None => {
            let state = connection.request("inspect", json!({"bot":bot}))?;
            let Some(turn) = state["running_turn"].as_i64() else {
                return fail_with("no_active_turn", format!("{bot} has no running turn"));
            };
            turn
        }
    };
    let view = connection.request("interrupt", json!({"bot":bot,"turn":turn}))?;
    print_json(&view, options.pretty)?;
    Ok(0)
}

/// Delete an idle bot; prints what was freed.
fn remove(options: &Options) -> Result<i32> {
    let bot = options
        .bot
        .clone()
        .ok_or(Error::with("usage", "rm needs --bot"))?;
    let mut connection = ensure_existing_daemon(options)?;
    print_json(
        &connection.request("delete", json!({"bot":bot,"bot_id":options.bot_id}))?,
        options.pretty,
    )?;
    Ok(0)
}

/// Close bots: one by `--bot`, names given as arguments, or every open bot
/// a `--bot` pattern names, page by page, with `--no-turn-since` those with
/// no turn for that long alone. Prints what was closed and what refused.
fn close(options: &Options) -> Result<i32> {
    if options.bot.is_some() == !options.positional.is_empty() {
        return fail_with("usage", "close needs --bot or names, not both");
    }
    let mut asked = match &options.bot {
        Some(bot) => json!({"bot": bot, "bot_id": options.bot_id}),
        None => json!({"names": options.positional}),
    };
    if let Some(ago) = options.no_turn_ms {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| Error::new("clock_before_epoch"))?
            .as_millis() as u64;
        asked["no_turn_since_ms"] = json!(now.saturating_sub(ago));
    }
    let mut connection = ensure_existing_daemon(options)?;
    let (mut closed, mut refused) = (Vec::new(), Vec::new());
    loop {
        let mut page = connection.request("close", asked.clone())?;
        closed.append(page["closed"].as_array_mut().unwrap_or(&mut Vec::new()));
        refused.append(page["refused"].as_array_mut().unwrap_or(&mut Vec::new()));
        match page.get("next_after") {
            Some(after) if !after.is_null() => asked["after"] = after.clone(),
            _ => break,
        }
    }
    print_json(
        &json!({"closed": closed, "refused": refused}),
        options.pretty,
    )?;
    let stop_failed = closed.iter().any(|bot| !bot["stop_failed"].is_null());
    Ok(if refused.is_empty() && !stop_failed {
        0
    } else {
        1
    })
}

/// Ask for a summary of a bot's context before its next model call.
fn compact(options: &Options) -> Result<i32> {
    let bot = options
        .bot
        .clone()
        .ok_or(Error::with("usage", "compact needs --bot"))?;
    let mut connection = ensure_existing_daemon(options)?;
    print_json(
        &connection.request("compact", json!({"bot":bot,"bot_id":options.bot_id}))?,
        options.pretty,
    )?;
    Ok(0)
}

/// Keep the newest --keep-turns turns' records of a bot and drop the rest.
fn prune(options: &Options) -> Result<i32> {
    let bot = options
        .bot
        .clone()
        .ok_or(Error::with("usage", "prune needs --bot"))?;
    let keep = options
        .keep_turns
        .ok_or(Error::with("usage", "prune needs --keep-turns N"))?;
    let mut connection = ensure_existing_daemon(options)?;
    print_json(
        &connection.request("prune", json!({"bot":bot,"keep_turns":keep}))?,
        options.pretty,
    )?;
    Ok(0)
}

/// Wait for all handles, or the first with --any. Pending peers are expected
/// in any mode; timeout without a result and resolved errors still exit 1.
/// `--bot` waits on the bot's running turn, else its newest, as a handle.
fn wait(options: &Options) -> Result<i32> {
    if options.bot.is_some() == !options.positional.is_empty() {
        return fail_with("usage", "wait needs handles or --bot, not both");
    }
    let mut connection = connect_running(options)?;
    let handles = match &options.bot {
        Some(bot) => vec![current_turn(&mut connection, bot, options.bot_id)?],
        None => options.positional.clone(),
    };
    let result = connection
        .request(
            "wait",
            json!({"handles":handles,"timeout_ms":options.timeout_ms,"any":options.any}),
        )
        .map_err(|error| match &error.detail {
            Some(handle) if error.code == "invalid_handle" => {
                ways_past_handle(&handle.clone(), error)
            }
            _ => error,
        })?;
    print_json(&result, options.pretty)?;
    let clean = result["results"].as_object().is_some_and(|results| {
        let resolved = |v: &&Value| v.get("pending") != Some(&Value::Bool(true));
        let mut completed = results.values().filter(resolved).peekable();
        let enough = if options.any {
            completed.peek().is_some()
        } else {
            result["pending"].as_array().is_some_and(Vec::is_empty)
        };
        enough && completed.all(|v| v.get("error").is_none_or(Value::is_null))
    });
    if !clean {
        // Why a turn failed, on stderr, as a failed run says it. A wait
        // that timed out says so in `pending` alone: nothing went wrong.
        let results = result["results"].as_object().into_iter().flatten();
        for (handle, end) in results.filter(|(_, v)| v["error"].is_string()) {
            eprintln!("agent: {handle} {}", ended(end, ""));
        }
    }
    Ok(if clean { 0 } else { 1 })
}

/// The audit trail, newest first, page by page up to `--limit`; or with
/// `trim`, delete its rows older than a row or a time.
fn audit(options: &Options) -> Result<i32> {
    let filters = &options.audit;
    let mut connection = ensure_existing_daemon(options)?;
    match options.positional.first().map(String::as_str) {
        None => {}
        Some("trim") => {
            // As answer's: a bot's own shell does not trim by accident. A
            // sandboxed bot's socket refuses it whatever runs.
            if std::env::var("AGENT_SHELL_CONTEXT").as_deref() == Ok("1")
                || std::env::var("AGENT_BOT").is_ok_and(|bot| !bot.is_empty())
            {
                return fail_with(
                    "trim_in_tool_shell",
                    "agent audit trim does not run inside a bot's tool shell",
                );
            }
            let before_ms = match filters.older_than_ms {
                Some(ago) => Some(
                    std::time::SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_err(|_| Error::new("clock_before_epoch"))?
                        .as_millis()
                        .saturating_sub(ago as u128) as i64,
                ),
                None => None,
            };
            let trimmed = connection.request(
                "audit_trim",
                json!({"before":filters.before,"before_ms":before_ms}),
            )?;
            print_json(&trimmed, options.pretty)?;
            return Ok(0);
        }
        Some(other) => return fail_with("usage", format!("audit has no {other}; trim is one")),
    }
    let mut before = json!(filters.before);
    let mut left = options.limit.unwrap_or(100);
    let mut first = true;
    if !options.pretty {
        say_raw!("[");
    }
    while left > 0 {
        let page = connection.request(
            "audit",
            json!({"before":before,"since_ms":since_ms(options)?,"bot":options.bot,
                "turn":options.turn,"kind":filters.kind,"place":filters.place,
                "approved":filters.approved,"access":filters.access,"outcome":filters.outcome,
                "tool":filters.tool,"limit":left.min(500)}),
        )?;
        let rows = page["rows"]
            .as_array()
            .ok_or(Error::new("daemon_protocol_mismatch"))?;
        left -= rows.len();
        for row in rows {
            if options.pretty {
                say!("{}", visible(&audit_line(row)));
            } else {
                if !first {
                    say_raw!(",");
                }
                say_raw!("{row}");
                first = false;
            }
        }
        before = page["next_before"].clone();
        if before.is_null() {
            break;
        }
    }
    if !options.pretty {
        say_raw!("]\n");
    }
    Ok(0)
}

/// One row of the trail on a line: when, which call of which bot, what it
/// was and where it ran, who let it, how it ended, and its start.
fn audit_line(row: &Value) -> String {
    let at = row["at_ms"].as_i64().unwrap_or(0);
    let step = row["step"]
        .as_str()
        .map_or(String::new(), |step| format!("/{step}"));
    let word = |field: &str| row[field].as_str().unwrap_or("-").to_owned();
    let ms = row["ms"]
        .as_i64()
        .map_or("-".to_owned(), |ms| format!("{ms}ms"));
    format!(
        "{:>8} {} {} t{} {}{} {} {}/{}/{} by {} {} {} {}",
        row["id"],
        agent_runtime::utc(at),
        word("bot"),
        row["turn"],
        word("call_id"),
        step,
        word("tool"),
        word("kind"),
        word("place"),
        word("access"),
        word("approved"),
        word("outcome"),
        ms,
        word("preview").replace(['\n', '\r'], " "),
    ) + &hosts_said(row)
}

/// The hosts a row's commands reached or were refused, after its line:
/// ` reached HOST:PORT, ... refused HOST:PORT (REASON), ... and N more
/// hosts`; nothing when it has none.
fn hosts_said(row: &Value) -> String {
    let hosts = row["hosts"].as_array().map_or(&[][..], Vec::as_slice);
    let named = |host: &Value| {
        let at = format!("{}:{}", host["host"].as_str().unwrap_or("-"), host["port"]);
        match host["decision"].as_str() {
            Some("allow") => (true, at),
            _ => (
                false,
                format!("{at} ({})", host["reason"].as_str().unwrap_or("-")),
            ),
        }
    };
    let (reached, refused): (Vec<_>, Vec<_>) = hosts.iter().map(named).partition(|(ok, _)| *ok);
    let mut said = String::new();
    for (word, hosts) in [("reached", reached), ("refused", refused)] {
        if !hosts.is_empty() {
            let hosts: Vec<String> = hosts.into_iter().map(|(_, at)| at).collect();
            said.push_str(&format!(" {word} {}", hosts.join(", ")));
        }
    }
    if let Some(more) = row["hosts_more"].as_u64() {
        said.push_str(&format!(" and {more} more hosts"));
    }
    said
}

/// Calls waiting for a verdict, paged through completely or up to
/// `--limit`; JSON array or one line per call with the command that
/// answers it.
fn approvals(options: &Options) -> Result<i32> {
    let mut connection = ensure_existing_daemon(options)?;
    let mut after = json!(0);
    let mut left = options.limit.unwrap_or(usize::MAX);
    let mut first = true;
    if !options.pretty {
        say_raw!("[");
    }
    loop {
        let page = connection.request(
            "approvals",
            json!({"bot":options.bot,"tag":options.tag,"after":after,"limit":left.min(256)}),
        )?;
        let mut calls = page["approvals"]
            .as_array()
            .ok_or(Error::new("daemon_protocol_mismatch"))?
            .clone();
        left -= calls.len();
        if options.full {
            whole_arguments(&mut connection, &mut calls)?;
        }
        for call in &calls {
            if options.pretty {
                let line = format!(
                    "{} turn {} {}",
                    call["bot"].as_str().unwrap_or(""),
                    call["turn"],
                    call_line(call)
                );
                say!("{}", visible(&line));
                for line in answer_lines(call, &options.target) {
                    say!("{}", visible(&line));
                }
            } else {
                if !first {
                    say_raw!(",");
                }
                say_raw!("{call}");
                first = false;
            }
        }
        after = page["next_after"].clone();
        if after.is_null() || left == 0 {
            break;
        }
    }
    if !options.pretty {
        say!("]");
    }
    Ok(0)
}

/// Replace each cut preview with the call's whole arguments, read from
/// the node that planned it: one `history_items` read per bot for the
/// page's nodes, each read once though a round's calls share it, and again
/// for what a reply's size bound left out. One too large to read keeps its
/// preview, still marked cut.
fn whole_arguments(connection: &mut Connection, calls: &mut [Value]) -> Result<()> {
    let cut = |call: &Value| {
        !(call["arguments"].is_object()
            && call["arguments_cut"].as_array().is_none_or(Vec::is_empty)
            && call["arguments_omitted"].as_u64().unwrap_or(0) == 0)
    };
    let mut wanted: std::collections::BTreeMap<&str, Vec<i64>> = Default::default();
    for call in calls.iter().filter(|call| cut(call)) {
        if let (Some(bot), Some(node)) = (call["bot"].as_str(), call["node"].as_i64()) {
            let nodes = wanted.entry(bot).or_default();
            if !nodes.contains(&node) {
                nodes.push(node);
            }
        }
    }
    let mut items = std::collections::HashMap::new();
    for (bot, nodes) in wanted {
        let mut rest = nodes.as_slice();
        while !rest.is_empty() {
            let read = connection.request("history_items", json!({"bot":bot,"nodes":rest}))?;
            let got = read["items"].as_array().map_or(&[][..], Vec::as_slice);
            if got.is_empty() {
                break;
            }
            for entry in got {
                items.insert(
                    (bot.to_owned(), entry["node"].as_i64()),
                    entry["item"].clone(),
                );
            }
            rest = &rest[got.len().min(rest.len())..];
        }
    }
    for call in calls.iter_mut().filter(|call| cut(call)) {
        let key = (
            call["bot"].as_str().unwrap_or_default().to_owned(),
            call["node"].as_i64(),
        );
        let call_id = call["call_id"].as_str().unwrap_or_default();
        if let Some(arguments) = items
            .get(&key)
            .and_then(|item| agent_client::approver::call_arguments(item, call_id))
        {
            call["arguments"] = arguments;
            call["arguments_cut"] = json!([]);
            call["arguments_omitted"] = json!(0);
        }
    }
    Ok(())
}

/// `companion add`, `rm` or `ls`: what the daemon keeps running beside it.
/// `store shrink`: what a shrink would do and need, on stderr (with
/// `--dry-run`, as JSON on stdout, and nothing else), then the shrink,
/// whose result is printed once it is done. `store rehome`: the paths
/// the store keeps in each `--from` pointed under its `--to`, with no
/// daemon on it, and the rows rewritten by table.
fn store(options: &Options) -> Result<i32> {
    let asked: Vec<&str> = options.positional.iter().map(String::as_str).collect();
    match (&asked[..], options.dry_run) {
        (["shrink"], _) => {}
        (["rehome"], _) => {
            let moves: Vec<_> = options
                .from
                .iter()
                .zip(&options.to)
                .map(|(from, to)| (PathBuf::from(from), PathBuf::from(to)))
                .collect();
            let rehomed = agent_runtime::store::rehome(&options.store, &moves)?;
            print_json(&json!({ "rows": rehomed }), options.pretty)?;
            return Ok(0);
        }
        // Asked of a build before its daemon runs, so of no daemon.
        (["upgrade"], true) => {
            let (from, takes) = agent_runtime::store::estimate_upgrade(&options.store)?;
            let told = json!({"from": from, "to": agent_runtime::store::Database::SCHEMA,
                "estimate_ms": takes.as_millis() as u64});
            print_json(&told, options.pretty)?;
            return Ok(0);
        }
        _ => {
            return fail_with(
                "usage",
                "store needs shrink, upgrade --dry-run or rehome: a daemon upgrades its store as it starts",
            );
        }
    }
    let mut connection = ensure_existing_daemon(options)?;
    let plan = connection.request("store_shrink", json!({"dry_run": true}))?;
    if options.dry_run {
        print_json(&plan, options.pretty)?;
        return Ok(0);
    }
    let gb = |bytes: &Value| format!("{:.1} GB", bytes.as_f64().unwrap_or(0.0) / 1e9);
    let needs = (plan["needs"].as_array().into_iter().flatten())
        .map(|need| {
            let free = match need["free"].is_null() {
                true => "unknown".to_owned(),
                false => gb(&need["free"]),
            };
            format!(
                "up to {} free on {}'s disk (has {free})",
                gb(&need["bytes"]),
                need["folder"].as_str().unwrap_or("?")
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    eprintln!(
        "agent: shrinking a {} store: {} agents to pack ({} of items), about {}s; needs {needs}",
        gb(&plan["bytes"]),
        plan["due_bots"],
        gb(&plan["due_bytes"]),
        plan["estimate_ms"].as_u64().unwrap_or(0).div_ceil(1000),
    );
    let shrunk = connection.request("store_shrink", json!({}))?;
    print_json(&shrunk, options.pretty)?;
    Ok(0)
}

fn companion(options: &Options) -> Result<i32> {
    let usage = || {
        fail_with(
            "usage",
            "companion needs add NAME -- COMMAND..., rm NAME or ls",
        )
    };
    let request = match options
        .positional
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()[..]
    {
        ["ls"] => json!({}),
        ["rm", name] => json!({"remove": name}),
        ["add", name, command, ..] => {
            let mut env = serde_json::Map::new();
            for pair in &options.env {
                let Some((key, value)) = pair.split_once('=') else {
                    return fail_with("usage", format!("--env needs KEY=VALUE, not {pair}"));
                };
                env.insert(key.to_owned(), json!(value));
            }
            let cwd = (options.cwd.as_ref())
                .map(|cwd| {
                    cwd.to_str()
                        .ok_or(Error::with("usage", "--cwd needs a UTF-8 path"))
                })
                .transpose()?;
            let mut add = json!({"name": name, "command": command,
                "args": options.positional[3..], "env": env, "cwd": cwd});
            if !options.env_vars.is_empty() {
                add["env_vars"] = json!(options.env_vars);
            }
            json!({"add": add})
        }
        _ => return usage(),
    };
    if !request["add"].is_object()
        && (options.cwd.is_some() || !options.env.is_empty() || !options.env_vars.is_empty())
    {
        return fail_with("usage", "--cwd, --env and --env-var go with companion add");
    }
    let mut connection = ensure_daemon(options)?;
    let answer = connection.request("companions", request)?;
    print_json(&answer, options.pretty)?;
    Ok(0)
}

fn answer(options: &Options) -> Result<i32> {
    // The same kind of guard as the creator identity: it stops a bot's own
    // shell from answering by accident, not a determined command.
    if std::env::var("AGENT_SHELL_CONTEXT").as_deref() == Ok("1")
        || std::env::var("AGENT_BOT").is_ok_and(|bot| !bot.is_empty())
    {
        return fail_with(
            "answer_in_tool_shell",
            "agent answer does not run inside a bot's tool shell",
        );
    }
    let (Some(bot), Some(turn), Some(call), Some(request)) =
        (&options.bot, options.turn, &options.call, options.request)
    else {
        return fail_with(
            "usage",
            "answer needs --bot, --turn, --call, and --request, as agent approvals lists them",
        );
    };
    let decision = options.positional.first().map_or("", String::as_str);
    if !matches!(decision, "allow" | "deny") {
        return fail_with("usage", "answer needs a decision: allow or deny");
    }
    let mut connection = ensure_existing_daemon(options)?;
    let answered = connection.request(
        "answer",
        json!({"bot":bot,"turn":turn,"call_id":call,"request":request,"tag":options.tag,
            "decision":decision,"reason":options.reason,"by":"cli"}),
    )?;
    print_json(&answered, options.pretty)?;
    Ok(0)
}

/// The handle of a bot's running turn, else of its newest one, so a
/// caller can wait on work it did not submit. A turn queued behind the
/// running one is not it.
fn current_turn(connection: &mut Connection, bot: &str, bot_id: Option<i64>) -> Result<String> {
    let record = connection.request("inspect", json!({"bot":bot,"bot_id":bot_id}))?;
    let turn = match record["running_turn"].as_i64() {
        Some(turn) => Some(turn),
        None => {
            let page = connection.request(
                "turns",
                json!({"bot":bot,"after":0,"before":null,"limit":1,"newest":true}),
            )?;
            // The name may have changed hands since the record was read; a
            // turn of another identity is not this bot's.
            let newest = &page["turns"][0];
            if !newest.is_null() && newest["bot_id"] != record["bot_id"] {
                return fail_with(
                    "bot_not_found",
                    format!("{bot} is no longer identity {}", record["bot_id"]),
                );
            }
            newest["turn"].as_i64()
        }
    };
    let turn = turn.ok_or_else(|| Error::with("no_turn", format!("{bot} has no turns")))?;
    Ok(format!("{bot}/{turn}"))
}

/// A bot's whole record, as the daemon keeps it.
fn inspect(options: &Options) -> Result<i32> {
    let bot = options
        .bot
        .clone()
        .ok_or(Error::with("usage", "inspect needs --bot"))?;
    let mut connection = ensure_existing_daemon(options)?;
    let record = connection.request("inspect", json!({"bot":bot,"bot_id":options.bot_id}))?;
    print_json(&record, options.pretty)?;
    Ok(0)
}

/// What the bots' turns spent, from `--since` ago: in all, by bot, by
/// model, and every `--bucket`.
fn usage(options: &Options) -> Result<i32> {
    let since_ms = since_ms(options)?.unwrap_or(0);
    let mut connection = ensure_existing_daemon(options)?;
    let usage = connection.request(
        "usage",
        json!({"name":options.name,"since_ms":since_ms,"bucket_ms":options.bucket_ms,
            "limit":options.limit}),
    )?;
    print_json(&usage, options.pretty)?;
    Ok(0)
}

/// A bot's turns, paged through completely or up to `--limit`, oldest
/// first or with `--newest` newest first; JSON array or a table.
fn turns(options: &Options) -> Result<i32> {
    pages(options, "turns", |turn| {
        format!(
            "{:>6} {:<11} in {:>7} out {:>6} rounds {:>3}  {}  {}",
            turn["turn"],
            turn["status"].as_str().unwrap_or(""),
            turn["input_tokens"],
            turn["output_tokens"],
            turn["model_rounds"],
            turn["workspace"].as_str().unwrap_or("-"),
            preview_line(turn)
        )
    })
}

/// Messages, each with its number, where it stands and the turn that took
/// it in, paged as `turns` pages its runs: one bot's, or every bot's a
/// pattern names, sent `--since` ago or later, `--from` some senders.
fn messages(options: &Options) -> Result<i32> {
    pages(options, "messages", |message| {
        format!(
            "{:<20} {:>6} {:<10} turn {:>6} {:<6}  {}",
            message["bot"].as_str().unwrap_or(""),
            message["message"],
            message["status"].as_str().unwrap_or(""),
            message["turn"]
                .as_i64()
                .map_or("-".into(), |t| t.to_string()),
            message["delivery"].as_str().unwrap_or(""),
            preview_line(message)
        )
    })
}

/// A listed prompt's first line, as a table shows it.
fn preview_line(row: &Value) -> String {
    (row["prompt_preview"].as_str().unwrap_or("").lines().next())
        .unwrap_or("")
        .chars()
        .take(60)
        .collect()
}

/// A bot's `op` listing (`turns` or `messages`), paged through completely
/// or up to `--limit`, oldest first or with `--newest` newest first; JSON
/// array or a table of `row`s.
fn pages(options: &Options, op: &str, row: impl Fn(&Value) -> String) -> Result<i32> {
    let bot = options
        .bot
        .clone()
        .ok_or(Error::with("usage", format!("{op} needs --bot")))?;
    let mut connection = ensure_existing_daemon(options)?;
    let mut after = json!(options.after);
    let mut before = Value::Null;
    let mut left = options.limit.unwrap_or(usize::MAX);
    let mut first = true;
    // One time for every page, so a slow reader loses none to the clock.
    let since = since_ms(options)?;
    if !options.pretty {
        say_raw!("[");
    }
    loop {
        let mut ask = json!({"bot":bot,"after":after,"before":before,"limit":left.min(256),
            "newest":options.newest});
        if op == "messages" {
            ask["since_ms"] = json!(since);
            ask["from"] = json!(
                options
                    .from
                    .first()
                    .map(|kinds| kinds.split(',').collect::<Vec<_>>())
            );
        }
        let page = connection.request(op, ask)?;
        let turns = page[op]
            .as_array()
            .ok_or(Error::new("daemon_protocol_mismatch"))?;
        left -= turns.len();
        for turn in turns {
            if options.pretty {
                say!("{}", visible(&row(turn)));
            } else {
                if !first {
                    say_raw!(",");
                }
                say_raw!("{turn}");
                first = false;
            }
        }
        let next = if options.newest {
            &mut before
        } else {
            &mut after
        };
        *next = page[if options.newest {
            "next_before"
        } else {
            "next_after"
        }]
        .clone();
        if next.is_null() || left == 0 {
            break;
        }
    }
    if !options.pretty {
        say!("]");
    }
    Ok(0)
}

/// The bots in name order, filtered by the daemon, paged through
/// completely or up to `--limit`; JSON array or a table.
fn list(options: &Options) -> Result<i32> {
    let mut connection = connect_running(options)?;
    let mut after = Value::Null;
    let mut left = options.limit.unwrap_or(usize::MAX);
    let mut first = true;
    // The maker by its id, so a bot that reuses its name lists none of
    // the earlier one's.
    let created_by_id = match &options.created_by {
        Some(bot) => Some(connection.request("inspect", json!({"bot":bot}))?["bot_id"].clone()),
        None => None,
    };
    if !options.pretty {
        say_raw!("[");
    }
    loop {
        let page = connection.request(
            "bots",
            json!({"after":after,"limit":left.min(256),"name":options.name,"active":options.active,
                "created_by_id":created_by_id}),
        )?;
        let bots = page["bots"]
            .as_array()
            .ok_or(Error::new("daemon_protocol_mismatch"))?;
        left -= bots.len();
        for bot in bots {
            if options.pretty {
                let line = format!(
                    "{:<24} {:<11} {}/{}  {}",
                    bot["name"].as_str().unwrap_or(""),
                    bot["status"].as_str().unwrap_or(""),
                    bot["provider"].as_str().unwrap_or(""),
                    bot["model"].as_str().unwrap_or(""),
                    bot["workspace"].as_str().unwrap_or("")
                );
                say!("{}", visible(&line));
            } else {
                if !first {
                    say_raw!(",");
                }
                say_raw!("{bot}");
                first = false;
            }
        }
        after = page["next_after"].clone();
        if after.is_null() || left == 0 {
            break;
        }
    }
    if !options.pretty {
        say!("]");
    }
    Ok(0)
}

#[derive(PartialEq, Clone, Copy)]
enum Mode {
    Idle,
    Text,
    Thinking,
}

/// Passes events through as JSONL, or renders a human view with `--pretty`.
struct Renderer {
    pretty: bool,
    color: bool,
    /// After follow_live, text comes from deltas instead of history.
    live: bool,
    mode: Mode,
    /// The item the text printed last belongs to: the next one is another
    /// message, printed apart.
    item: Option<u64>,
    turn: Option<i64>,
    usage: (u64, u64, u64),
    /// The daemon's flags for the answer commands it prints.
    target: String,
    /// Program status for the terminal the human view is written to.
    status: Option<Status>,
}

impl Renderer {
    fn new(pretty: bool, turn: Option<i64>, target: &str) -> Self {
        let terminal = pretty && std::io::stdout().is_terminal();
        Self {
            pretty,
            color: terminal,
            live: false,
            mode: Mode::Idle,
            item: None,
            turn,
            usage: (0, 0, 0),
            target: target.to_owned(),
            // Without a selected turn (`follow --all`), one record per bot.
            status: terminal.then(|| Status::new(turn.is_none())),
        }
    }
    /// Dim text for a terminal. It resets every attribute first, so no
    /// state left before it (concealed or invisible text) carries into what
    /// it shows.
    fn dim(&self, text: &str) -> String {
        if self.color {
            format!("\x1b[0;2m{text}\x1b[0m")
        } else {
            text.to_owned()
        }
    }
    fn flush(&mut self) {
        if self.mode != Mode::Idle {
            say!();
            self.mode = Mode::Idle;
        }
        let _ = std::io::stdout().flush();
    }
    fn print(&mut self, mode: Mode, text: &str) {
        if self.mode != mode && self.mode != Mode::Idle {
            say!();
        }
        self.mode = mode;
        let text = streamed(text);
        let mut stdout = std::io::stdout();
        let _ = match mode {
            Mode::Thinking => write!(stdout, "{}", self.dim(&text)),
            _ => write!(stdout, "{text}"),
        };
        let _ = stdout.flush();
    }

    /// Returns an exit code when the followed turn is finished.
    fn event(&mut self, connection: &mut Connection, event: &Value) -> Result<Option<i32>> {
        let mut taken = None;
        if event["event"] == "pruned"
            && let Some(turn) = self.turn
        {
            // A retried message may have lost its terminal event to
            // retention. Reconcile the selected message, not merely the
            // bot's newest state. One another turn took in has ended even
            // when its `steered` event is gone; retained and running turns
            // still finish through normal events.
            let handle = format!("{}/{turn}", event["bot"].as_str().unwrap_or(""));
            let found = connection.request("wait", json!({"handles":[&handle],"timeout_ms":0}))?;
            let answer = &found["results"][&handle];
            if let Some(error) = Error::reported(answer) {
                return Err(error);
            }
            if answer["status"] == "taken" {
                taken = Some(json!({"status":"taken","turn":answer["turn"]}));
            }
        }
        // How the followed message's work ended: the turn it opened
        // finished, another turn took it in, or it ended in line.
        let finished = taken.or_else(|| {
            self.turn.and_then(|t| match event["event"].as_str() {
                Some("turn_finished") if event["turn"] == t => Some(event["data"].clone()),
                Some("steered") if event["message"] == t => {
                    Some(json!({"status":"taken","turn":event["turn"]}))
                }
                Some("message_ended") if event["message"] == t => Some(event["data"].clone()),
                _ => None,
            })
        });
        if !self.pretty {
            say!("{event}");
            let _ = std::io::stdout().flush();
            let code = finished.as_ref().map(exit_code);
            // A run that fails says why where a caller looks for it, not
            // only in the event on stdout.
            if let (Some(code), Some(data)) = (code, &finished)
                && code != 0
            {
                eprintln!("agent: {}", ended(data, ""));
            }
            return Ok(code);
        }
        // Another turn's events, but for the one that takes this message.
        if let Some(turn) = self.turn
            && event
                .get("turn")
                .is_some_and(|t| !t.is_null() && *t != turn)
            && event["message"] != turn
        {
            return Ok(None);
        }
        if let Some(status) = &mut self.status {
            let reports = status.event(event);
            if !reports.is_empty() {
                let mut stdout = std::io::stdout();
                let _ = stdout.write_all(reports.as_bytes());
                let _ = stdout.flush();
            }
        }
        let data = &event["data"];
        match event["event"].as_str().unwrap_or("") {
            "follow_live" => self.live = true,
            "message" if !self.live => {
                let bot = event["bot"].as_str().unwrap_or("");
                if let Some(node) = data["node"].as_i64() {
                    match connection.history_item(bot, node) {
                        Ok(item) => {
                            for text in reply_text(&item) {
                                self.print(Mode::Text, text);
                            }
                            self.flush();
                        }
                        Err(error) => {
                            eprintln!("agent: cannot replay {bot} node {node}: {}", error.code)
                        }
                    }
                }
            }
            "text_delta" => {
                let item = event["item"].as_u64();
                if self.mode == Mode::Text && item != self.item {
                    self.flush();
                    say!();
                }
                self.item = item;
                self.print(Mode::Text, event["text"].as_str().unwrap_or(""))
            }
            "thinking_delta" => self.print(Mode::Thinking, event["text"].as_str().unwrap_or("")),
            "tool_started" => {
                self.flush();
                let line = tool_line(
                    data["name"].as_str().unwrap_or("tool"),
                    data["arguments"].as_str().unwrap_or(""),
                );
                say!("{}", self.dim(&line));
            }
            // A person answering from another terminal needs to see what
            // each call would do, then the command. The event names the
            // calls; the listing has their arguments. A call it no longer
            // lists was decided already.
            "approval_requested" => {
                self.flush();
                let bot = event["bot"].as_str().unwrap_or("");
                let wanted: Vec<&str> = data["calls"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|call| call["call_id"].as_str())
                    .collect();
                for call in pending(connection, bot, event["turn"].as_i64(), &wanted)? {
                    say!("{}", self.dim(&format!("⏸ {}", call_line(&call))));
                    for line in answer_lines(&call, &self.target) {
                        say!("{}", self.dim(&line));
                    }
                }
            }
            "tool_completed" => {
                let bot = event["bot"].as_str().unwrap_or("");
                if let Some(node) = data["node"].as_i64()
                    && let Ok(item) = connection.history_item(bot, node)
                {
                    let output = item["output"]
                        .as_str()
                        .or_else(|| item["content"][0]["content"].as_str())
                        .unwrap_or("");
                    for line in preview(output).lines() {
                        say!("{}", self.dim(&format!("  {}", streamed(line))));
                    }
                }
            }
            // Held on a cause the person can fix: say what, and how to go on.
            "turn_paced" | "held" if data["blocked"].is_object() => {
                self.flush();
                let blocked = &data["blocked"];
                let mut line = format!("⏸ held: {}", blocked["code"].as_str().unwrap_or("?"));
                if let Some(detail) = blocked["detail"].as_str() {
                    line.push_str(&format!(" ({detail})"));
                }
                line.push_str("; tried again on its own, or now with `agent retry` once fixed");
                say!("{}", self.dim(&line));
            }
            "usage" => {
                self.usage.0 += data["input_tokens"].as_u64().unwrap_or(0);
                self.usage.1 += data["output_tokens"].as_u64().unwrap_or(0);
                self.usage.2 += data["cached_input_tokens"].as_u64().unwrap_or(0);
            }
            _ if finished.is_some() => {
                let data = finished.unwrap_or_default();
                self.flush();
                let status = data["status"].as_str().unwrap_or("unknown");
                let (input, output, cached) = self.usage;
                let tokens = if input + output > 0 {
                    format!(" · tokens in {input} (cached {cached}) out {output}")
                } else {
                    String::new()
                };
                match status {
                    "completed" => eprintln!("agent: ✔ completed{tokens}"),
                    "taken" => eprintln!("agent: ✔ taken into turn {}", data["turn"]),
                    _ => eprintln!("agent: ✘ {}", ended(&data, &tokens)),
                }
                return Ok(Some(exit_code(&data)));
            }
            "follow_lagged" => eprintln!("agent: event stream lagged; re-follow from your cursor"),
            _ => {}
        }
        Ok(None)
    }
}

/// A saved reply's text blocks in either provider family. Reasoning and
/// calls have message events too.
fn reply_text(item: &Value) -> impl Iterator<Item = &str> {
    item["content"]
        .as_array()
        .filter(|_| item["role"] == "assistant")
        .into_iter()
        .flatten()
        .filter_map(|part| match part["type"].as_str() {
            Some("output_text" | "text") => part["text"].as_str(),
            _ => None,
        })
}

/// Program status (OSC 7501) for a terminal: what the followed turn, or
/// each bot under `follow --all`, is doing, so a terminal can show a bot
/// waiting on an approval or done while its tab is in the background. A
/// state is written only when it changes. A selected turn's every state is
/// news, replayed or live: `run` may see its turn end before the stream is
/// live. Under `follow --all`, history replayed before `follow_live` writes
/// only what is still going on; a turn that ended before is not news.
struct Status {
    per_bot: bool,
    live: bool,
    /// Each bot with a turn in flight; an ended turn leaves nothing behind.
    bots: HashMap<String, Record>,
}

struct Record {
    turn: Option<i64>,
    state: &'static str,
    /// Whether the terminal has this state.
    written: bool,
    /// The turn's announced calls a person answers (the `manual` gate);
    /// other gates are a program's to answer, so their wait is work.
    manual: Vec<String>,
}

impl Status {
    fn new(per_bot: bool) -> Self {
        Self {
            per_bot,
            live: false,
            bots: HashMap::new(),
        }
    }

    /// The reports this event calls for, as escape sequences.
    fn event(&mut self, event: &Value) -> String {
        if event["event"] == "follow_live" {
            self.live = true;
            let mut out = String::new();
            for (bot, record) in &mut self.bots {
                if !record.written {
                    out.push_str(&report(self.per_bot, bot, record.state));
                    record.written = true;
                }
            }
            return out;
        }
        let Some(bot) = event["bot"].as_str() else {
            return String::new();
        };
        let kind = event["event"].as_str().unwrap_or("");
        let turn = event["turn"].as_i64();
        let data = &event["data"];
        // Only the running turn speaks for its bot: one queued behind it,
        // or one that ends before it starts, changes nothing.
        if matches!(kind, "queued" | "turn_finished")
            && self.bots.get(bot).is_some_and(|known| known.turn != turn)
        {
            return String::new();
        }
        let ended = match kind {
            "turn_finished" => Some(match data["status"].as_str() {
                Some("completed") => "done",
                Some("interrupted") => "idle",
                _ => "error",
            }),
            // A message that ended in line changes nothing the bot does.
            "message_ended" => return String::new(),
            // Only a bot's own record goes; a clear without an id would
            // remove every record on the terminal.
            "deleted" if self.per_bot => Some("clear"),
            "accepted" | "queued" | "steered" | "tool_started" | "tool_completed"
            | "approval_requested" | "turn_waiting" | "turn_paced" | "turn_resumed"
            | "text_delta" | "thinking_delta" => None,
            _ => return String::new(),
        };
        if let Some(state) = ended {
            // A turn that ended before the stream is live is not news.
            self.bots.remove(bot);
            return if self.live || !self.per_bot {
                report(self.per_bot, bot, state)
            } else {
                String::new()
            };
        }
        if !self.bots.contains_key(bot) {
            self.bots.insert(
                bot.to_owned(),
                Record {
                    turn,
                    state: "",
                    written: false,
                    manual: Vec::new(),
                },
            );
        }
        let Some(record) = self.bots.get_mut(bot) else {
            return String::new();
        };
        if record.turn != turn {
            record.turn = turn;
            record.manual.clear();
        }
        let state = match kind {
            "approval_requested" => {
                for call in data["calls"].as_array().into_iter().flatten() {
                    let manual = call["gates"]
                        .as_array()
                        .is_some_and(|gates| gates.iter().any(|tag| tag == "manual"));
                    if let Some(id) = call["call_id"].as_str().filter(|_| manual)
                        && !record.manual.iter().any(|known| known == id)
                    {
                        record.manual.push(id.to_owned());
                    }
                }
                if record.manual.is_empty() {
                    "working"
                } else {
                    "blocked"
                }
            }
            // A turn waits on a gate's verdict or on other turns and processes.
            "turn_waiting"
                if data["approval"] == true
                    && record
                        .manual
                        .iter()
                        .any(|id| data["call_id"] == id.as_str()) =>
            {
                "blocked"
            }
            "tool_started" | "tool_completed" => {
                record.manual.retain(|id| data["call_id"] != id.as_str());
                "working"
            }
            _ => "working",
        };
        if record.state == state {
            return String::new();
        }
        record.state = state;
        record.written = self.live || !self.per_bot;
        if record.written {
            report(self.per_bot, bot, state)
        } else {
            String::new()
        }
    }
}

/// One OSC 7501 report. Under `follow --all` the record's id is the bot's
/// name, which bot names' characters always satisfy; a name past the 32
/// bytes an id segment allows keeps its start and a 64-bit hash of the
/// whole, so two such names share an id only by a negligible chance.
fn report(per_bot: bool, bot: &str, state: &str) -> String {
    use base64::Engine;
    let mut body = format!("state={state}");
    // Only a person's gate blocks: a program answers the others.
    if state == "blocked" {
        body.push_str(":kind=permission");
    }
    if per_bot {
        let id = if bot.len() <= 32 {
            bot.to_owned()
        } else {
            let hash = bot.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
                (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
            });
            format!("{}.{hash:016x}", &bot[..15])
        };
        body.push_str(&format!(":id={id}"));
    }
    if state != "clear" {
        let title = base64::engine::general_purpose::STANDARD.encode(bot);
        body.push_str(&format!(":app=agent:title={title}"));
    }
    format!("\x1b]7501;{body}\x1b\\")
}

/// How a turn that did not complete ended, from its `turn_finished`:
/// its status, error and detail, then `tokens`.
fn ended(data: &Value, tokens: &str) -> String {
    format!(
        "{}{}{}{tokens}",
        data["status"].as_str().unwrap_or("unknown"),
        data["error"]
            .as_str()
            .map(|e| format!(": {e}"))
            .unwrap_or_default(),
        data["detail"]
            .as_str()
            .map(|d| format!(" ({d})"))
            .unwrap_or_default()
    )
}

fn exit_code(data: &Value) -> i32 {
    // A message another turn took in did what was asked.
    if data["status"] == "completed" || data["status"] == "taken" {
        0
    } else {
        1
    }
}

/// The arguments that say what a call of this tool does, if it has any:
/// the first is shown bare, a later one after its name. A `read` names a
/// file or another call's artifact.
fn summary_keys(name: &str) -> &'static [&'static str] {
    match name {
        "shell" => &["command"],
        "read" => &["path", "artifact"],
        "write" | "edit" => &["path"],
        "apply_patch" => &["input"],
        _ => &[],
    }
}

/// What a file change writes, shown after its path: whoever allows a
/// `write` or an `edit` must see what it puts in the file, not only where.
fn change_keys(name: &str) -> &'static [&'static str] {
    match name {
        "write" => &["content"],
        "edit" => &["old", "new"],
        _ => &[],
    }
}

/// The first of `keys` that `field` finds, labeled when it is not the
/// first, or what is missing.
fn summary_field(
    keys: &[&str],
    mut field: impl FnMut(&str) -> Option<String>,
) -> std::result::Result<String, String> {
    keys.iter()
        .enumerate()
        .find_map(|(index, key)| {
            field(key).map(|text| match index {
                0 => text,
                _ => format!("{key} {text}"),
            })
        })
        .ok_or_else(|| keys.join(" or "))
}

/// A started call as `run --pretty` shows it. The name is the model's too:
/// a call to a tool that does not exist still starts, and fails after.
fn tool_line(name: &str, arguments: &str) -> String {
    format!("▸ {} {}", visible(name), summary(name, arguments))
}

/// A started call's arguments as one short line: the command or path when
/// the tool has one. Arguments may be a preview cut short, so the field is
/// read from as much of the text as there is.
fn summary(name: &str, arguments: &str) -> String {
    let keys = summary_keys(name);
    let text = if keys.is_empty() {
        arguments.to_owned()
    } else {
        let parsed = serde_json::from_str::<Value>(arguments).ok();
        summary_field(keys, |key| match &parsed {
            Some(args) => args[key].as_str().map(str::to_owned),
            None => preview_field(arguments, key),
        })
        .map(|text| match name {
            "apply_patch" => patch_files(&text),
            _ => text,
        })
        .unwrap_or_else(|missing| format!("[no {missing} in the arguments shown]"))
    };
    one_line(&text, false)
}

/// The files a patch changes, from its file lines: `+path` added,
/// `-path` deleted, `path` updated, `path → new` moved.
fn patch_files(patch: &str) -> String {
    let mut files: Vec<String> = Vec::new();
    for line in patch.lines().map(str::trim) {
        if let Some(path) = line.strip_prefix("*** Add File: ") {
            files.push(format!("+{path}"));
        } else if let Some(path) = line.strip_prefix("*** Delete File: ") {
            files.push(format!("-{path}"));
        } else if let Some(path) = line.strip_prefix("*** Update File: ") {
            files.push(path.to_owned());
        } else if let Some(path) = line.strip_prefix("*** Move to: ")
            && let Some(last) = files.last_mut()
        {
            last.push_str(&format!(" → {path}"));
        }
    }
    files.join(", ")
}

/// The first line of `text`, marked when more lines follow or it was cut,
/// with anything a terminal would act on shown escaped instead.
fn one_line(text: &str, cut: bool) -> String {
    let mut lines = text.lines();
    let first: String = lines.next().unwrap_or("").chars().take(200).collect();
    let rest = lines.count();
    let cut = cut || (rest == 0 && first.len() < text.trim_end().len());
    let first = visible(&first);
    if rest > 0 {
        format!(
            "{first} … (+{rest} more lines{})",
            if cut { ", then cut" } else { "" }
        )
    } else if cut {
        format!("{first} …")
    } else {
        first
    }
}

/// Every line of a pending call's field, each escaped: a later line of a
/// command runs too, so whoever allows it must see it. The field is the
/// listing's preview, at most 2,048 characters, which bounds the display;
/// a field cut short ends marked.
fn every_line(text: &str, cut: bool) -> String {
    let mut shown = text.lines().map(visible).collect::<Vec<_>>().join("\n  │ ");
    if cut {
        shown.push_str(" …");
    }
    shown
}

/// Model-written text as a terminal should show it: control characters
/// and bidirectional overrides escaped, so a call cannot clear the screen
/// or reorder what the person reads before they allow it.
fn visible(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    for c in text.chars() {
        if acted_on(c) {
            shown.extend(c.escape_default());
        } else {
            shown.push(c);
        }
    }
    shown
}

/// Streamed model text or tool output as a terminal should show it: line
/// breaks and tabs kept, anything else a terminal acts on escaped, so it
/// cannot hide or restyle what follows, such as a call awaiting approval.
fn streamed(text: &str) -> std::borrow::Cow<'_, str> {
    let kept = |c: char| c == '\n' || c == '\t' || !acted_on(c);
    if text.chars().all(kept) {
        return text.into();
    }
    let mut shown = String::with_capacity(text.len() + 16);
    for c in text.chars() {
        if kept(c) {
            shown.push(c);
        } else {
            shown.extend(c.escape_default());
        }
    }
    shown.into()
}

/// A character a terminal acts on rather than shows as it stands: a
/// control character, or one of Unicode's bidirectional controls (marks,
/// embeddings, overrides, and isolates).
fn acted_on(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// A top-level string field of JSON text that may be cut short, decoded as
/// far as the text goes.
fn preview_field(text: &str, key: &str) -> Option<String> {
    let mut rest = text.trim_start().strip_prefix('{')?;
    loop {
        rest = rest.trim_start();
        if !rest.starts_with('"') {
            return None;
        }
        let end = value_end(rest)?;
        let (name, _) = agent_runtime::codec::json_string_prefix(&rest[..end], usize::MAX);
        rest = rest[end..].trim_start().strip_prefix(':')?.trim_start();
        if name == key {
            return rest
                .starts_with('"')
                .then(|| agent_runtime::codec::json_string_prefix(rest, usize::MAX).0);
        }
        rest = rest[value_end(rest)?..].trim_start().strip_prefix(',')?;
    }
}

/// Where the JSON value at the start of `text` ends, or `None` when the
/// text is cut before it does.
fn value_end(text: &str) -> Option<usize> {
    let (mut depth, mut quoted, mut escaped) = (0usize, false, false);
    for (i, c) in text.char_indices() {
        if quoted {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => {
                    quoted = false;
                    if depth == 0 {
                        return Some(i + 1);
                    }
                }
                _ => {}
            }
            continue;
        }
        match c {
            '"' => quoted = true,
            '{' | '[' => depth += 1,
            '}' | ']' | ',' if depth == 0 => return Some(i),
            '}' | ']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// Calls of one turn still waiting on a gate, as `approvals` lists them,
/// in the order given.
fn pending(
    connection: &mut Connection,
    bot: &str,
    turn: Option<i64>,
    call_ids: &[&str],
) -> Result<Vec<Value>> {
    let mut found: Vec<Value> = Vec::new();
    let mut after = json!(0);
    while !after.is_null() && found.len() < call_ids.len() {
        let page = connection.request("approvals", json!({"bot":bot,"after":after,"limit":256}))?;
        found.extend(
            page["approvals"]
                .as_array()
                .ok_or(Error::new("daemon_protocol_mismatch"))?
                .iter()
                .filter(|call| {
                    call["turn"].as_i64() == turn
                        && call["call_id"]
                            .as_str()
                            .is_some_and(|id| call_ids.contains(&id))
                })
                .cloned(),
        );
        after = page["next_after"].clone();
    }
    found.sort_by_key(|call| {
        call_ids
            .iter()
            .position(|id| call["call_id"].as_str() == Some(*id))
    });
    Ok(found)
}

/// A pending call's tool and what it would do, from the fields `approvals`
/// lists, each cut on its own.
fn call_line(call: &Value) -> String {
    let name = call["name"].as_str().unwrap_or("tool");
    let arguments = &call["arguments"];
    let cut = |key: &str| {
        call["arguments_cut"]
            .as_array()
            .is_some_and(|cut| cut.iter().any(|field| field == key))
    };
    let shown = match summary_keys(name) {
        _ if !arguments.is_object() => "[arguments are not a JSON object]".to_owned(),
        [] => one_line(
            &arguments.to_string(),
            call["arguments_cut"]
                .as_array()
                .is_some_and(|cut| !cut.is_empty())
                || call["arguments_omitted"].as_u64().unwrap_or(0) > 0,
        ),
        keys => {
            let mut shown = summary_field(keys, |key| {
                arguments[key]
                    .as_str()
                    .map(|text| every_line(text, cut(key)))
            })
            .unwrap_or_else(|missing| format!("[no {missing} in the arguments]"));
            for key in change_keys(name) {
                if let Some(text) = arguments[key].as_str() {
                    shown.push_str(&format!("\n  │ {key}:"));
                    if !text.is_empty() || cut(key) {
                        shown.push_str(&format!("\n  │ {}", every_line(text, cut(key))));
                    }
                }
            }
            if arguments["replace_all"] == true {
                shown.push_str("\n  │ replace_all: true");
            }
            shown
        }
    };
    format!("{} {shown}", visible(name))
}

/// One copyable command per gate a pending call still waits on, each
/// naming its gate, since a call with several gates needs `--tag`, and the
/// daemon, since ids mean nothing in another store.
fn answer_lines(call: &Value, target: &str) -> Vec<String> {
    call["gates"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .flat_map(|tag| {
            // One whole command per verdict: a placeholder such as
            // `allow|deny` would run as a pipeline that allows. The id goes
            // after `=`, so one that starts with `--` is still its value.
            let command = format!(
                "agent answer{target} --bot {} --turn {} --call={} --request {} --tag {}",
                shell_word(call["bot"].as_str().unwrap_or("")),
                call["turn"],
                shell_word(call["call_id"].as_str().unwrap_or("")),
                call["request"],
                shell_word(tag),
            );
            [
                format!("  waits for {tag}"),
                format!("    {command} allow"),
                format!("    {command} deny"),
            ]
        })
        .collect()
}

/// The flags that reach this daemon from any shell, for commands printed
/// for a person to run: none when the store and socket are the defaults.
fn target(store: &Path, socket: &Path, home_store: Option<&Path>) -> String {
    let mut flags = String::new();
    if home_store != Some(store) {
        flags.push_str(" --store ");
        flags.push_str(&shell_path(store));
    }
    if crate::client_path::default_socket(store).ok().as_deref() != Some(socket) {
        flags.push_str(" --socket ");
        flags.push_str(&shell_path(socket));
    }
    flags
}

/// A path as one shell word, made absolute so it holds from any directory;
/// bytes that are not UTF-8 are written as escapes.
fn shell_path(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    if let Some(text) = path.to_str() {
        return shell_word(text);
    }
    let mut word = String::from("$'");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/._-".contains(&byte) {
            word.push(byte as char);
        } else {
            word.push_str(&format!("\\x{byte:02x}"));
        }
    }
    word.push('\'');
    word
}

/// A value as one shell word, for a command a person copies: bare when it
/// is plainly safe, single-quoted otherwise, and ANSI-C quoted when it has
/// characters a terminal would act on, which would otherwise reach it raw.
fn shell_word(value: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_-.,:/@%+=".contains(c);
    if !value.is_empty() && value.chars().all(plain) {
        return value.to_owned();
    }
    if !value.chars().any(acted_on) {
        return format!("'{}'", value.replace('\'', r"'\''"));
    }
    let mut word = String::from("$'");
    for c in value.chars() {
        match c {
            '\\' | '\'' => {
                word.push('\\');
                word.push(c);
            }
            c if acted_on(c) => {
                for byte in c.encode_utf8(&mut [0; 4]).bytes() {
                    word.push_str(&format!("\\x{byte:02x}"));
                }
            }
            c => word.push(c),
        }
    }
    word.push('\'');
    word
}

/// A bounded, readable slice of a tool result for the terminal.
fn preview(output: &str) -> String {
    let text = match serde_json::from_str::<Value>(output) {
        Ok(value) if value.get("stdout").is_some() => {
            let mut text = value["stdout"].as_str().unwrap_or("").to_owned();
            if let Some(stderr) = value["stderr"].as_str().filter(|s| !s.is_empty()) {
                text.push_str("\n[stderr] ");
                text.push_str(stderr);
            }
            if value["success"] == false {
                text.push_str(&format!("\n[exit {}]", value["exit_code"]));
            }
            text
        }
        Ok(value) if value.get("error").is_some() => format!(
            "[error] {}{}",
            value["error"].as_str().unwrap_or(""),
            value["detail"]
                .as_str()
                .map(|d| format!(": {d}"))
                .unwrap_or_default()
        ),
        _ => output.to_owned(),
    };
    let mut shown: Vec<&str> = text.lines().take(20).collect();
    let total = text.lines().count();
    if total > 20 {
        shown.push("…");
    }
    shown
        .iter()
        .map(|line| line.chars().take(200).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_write_counts_as_the_store_at_work() {
        let dir = std::env::temp_dir().join(format!("agent-writes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("state.sqlite");
        let file = std::fs::File::create(&store).unwrap();
        // Written an hour ahead, as a clock set back leaves it.
        file.set_modified(std::time::SystemTime::now() + Duration::from_secs(3600))
            .unwrap();
        let mut writes = Writes::of(&store);
        assert!(!writes.moved());
        std::fs::write(&store, b"page").unwrap();
        assert!(writes.moved());
        assert!(!writes.moved());
        // The log appearing counts too.
        std::fs::write(dir.join("state.sqlite-wal"), b"frame").unwrap();
        assert!(writes.moved());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_made_bot_goes_without_those_taken() {
        let passed = ["memory".to_owned(), "start_task".to_owned()];
        let taken = ["start_task".to_owned()];
        assert_eq!(
            going_without(&Value::Null, &taken),
            json!({"remove": ["start_task"]})
        );
        assert_eq!(
            going_without(&json!({"remove": ["memory"]}), &taken),
            json!({"remove": ["memory", "start_task"]})
        );
        assert_eq!(
            going_without(&json!(["memory", "start_task"]), &taken),
            json!(["memory"])
        );
        assert_eq!(selected(&passed, &Value::Null), ["memory", "start_task"]);
        assert_eq!(
            selected(&passed, &json!({"remove": ["memory"]})),
            ["start_task"]
        );
        assert_eq!(selected(&passed, &json!(["memory"])), ["memory"]);
        assert!(selected(&passed, &json!([])).is_empty());
    }

    #[test]
    fn a_bot_that_never_asks_needs_no_approver() {
        let auto = json!([{"tag": "auto", "tools": ["shell"]}]);
        assert!(answered_by_auto(&json!({"gates": auto, "settings": {}})));
        assert!(!answered_by_auto(&json!({"gates": auto,
            "settings": {"approval_policy": "never"}})));
        assert!(!answered_by_auto(
            &json!({"gates": [{"tag": "manual", "tools": ["shell"]}]})
        ));
    }

    #[test]
    fn a_daemon_that_says_it_starts_is_waited_for_past_the_first_deadline() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("agent-starting-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // The daemon's `starting` line is in before the client reads, so
        // what the first deadline sees is the line, not how soon a thread
        // is scheduled to write it.
        let (stream, mut daemon) = std::os::unix::net::UnixStream::pair().unwrap();
        daemon
            .write_all(b"{\"event\":\"starting\",\"protocol\":1,\"pid\":7}\n")
            .unwrap();
        let (deadline, first) = std::sync::mpsc::channel::<Instant>();
        let late = std::thread::spawn(move || {
            // Its ready line comes only once the first deadline has passed:
            // the `starting` line gave it more time.
            let first = first.recv().unwrap();
            while let Some(left) = first.checked_duration_since(Instant::now()) {
                std::thread::sleep(left + Duration::from_millis(1));
            }
            daemon
                .write_all(b"{\"event\":\"ready\",\"pid\":7}\n")
                .unwrap();
            daemon
        });
        let mut connection = Connection {
            writer: stream.try_clone().unwrap(),
            reader: BufReader::new(stream),
            next: 0,
            pending: VecDeque::new(),
            ready: Value::Null,
        };
        let first = Instant::now() + Duration::from_millis(200);
        deadline.send(first).unwrap();
        let ready = connection.read_ready(first).unwrap();
        assert_eq!(ready, json!({"event": "ready", "pid": 7}));
        assert!(Instant::now() > first);
        drop(late.join().unwrap());
        // One that says nothing is not waited for past it.
        let listener = std::os::unix::net::UnixListener::bind(dir.join("quiet.sock")).unwrap();
        let quiet = Connection::greeted_until(
            &dir.join("quiet.sock"),
            Instant::now() + Duration::from_millis(200),
        );
        assert_eq!(quiet.err().unwrap().code, "daemon_start_timeout");
        drop(listener);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_socket_named_bare_or_in_full_is_the_same_socket() {
        let here = std::env::current_dir().unwrap();
        let bare = Path::new("state.db.sock");
        assert!(same_socket(&here.join(bare), bare));
        assert!(same_socket(&here.join(bare), &Path::new(".").join(bare)));
        assert!(!same_socket(&here.join(bare), Path::new("other.sock")));
    }

    #[test]
    fn a_reported_error_keeps_every_fact() {
        let ended = json!({"status":"failed","turn":3,"error":"budget_exhausted",
            "detail":"220 of 200 tokens of work done","budget_tokens":200,"work_tokens":220});
        let error = Error::reported(&ended).unwrap();
        assert_eq!(
            error.detail.as_deref(),
            Some("220 of 200 tokens of work done")
        );
        let facts = error.facts.unwrap();
        assert_eq!(
            (&facts["budget_tokens"], &facts["turn"]),
            (&json!(200), &json!(3))
        );
        assert!(!facts.contains_key("error") && !facts.contains_key("detail"));
        let served = agent_client::Error {
            code: "approvals_served".into(),
            detail: None,
            facts: json!({"tag":"auto","lease_left_ms":900})
                .as_object()
                .cloned()
                .map(Box::new),
        };
        assert_eq!(Error::from(served).facts.unwrap()["lease_left_ms"], 900);
        assert!(Error::reported(&json!({"result":{}})).is_none());
    }

    #[test]
    fn a_fork_outside_the_caller_s_folders_and_an_old_handle_name_their_way_past() {
        let hint = |error: Error| error.facts.and_then(|facts| facts.get("hint").cloned());
        let outside = Error::with(
            "not_permitted",
            format!("/w/task {}", crate::server::OUTSIDE_WRITABLE),
        );
        let hinted = hint(ways_past_reach(outside)).unwrap();
        assert!(
            hinted.as_str().unwrap().contains("--workspace FOLDER"),
            "{hinted}"
        );
        assert!(hinted.as_str().unwrap().contains("--allow ''"), "{hinted}");
        let other = Error::with(
            "not_permitted",
            "a sandboxed bot's commands may not start a line",
        );
        assert!(hint(ways_past_reach(other)).is_none());
        let old = ways_past_handle(
            "turn:calc/48",
            Error::with("invalid_handle", "turn:calc/48"),
        );
        assert_eq!(
            hint(old).unwrap(),
            "turn:BOT/N is the form before 0.9.3; the same message is calc/48 now"
        );
        assert!(hint(ways_past_handle("calc", Error::new("invalid_handle"))).is_none());
        assert!(quote("turn:calc/48").unwrap_err().facts.is_some());
    }

    #[test]
    fn refusals_past_capacity_give_the_flags_that_get_past_them() {
        let full = ways_past_busy(
            "Bob",
            Error::with("active_agent_limit", "delivery queue waits for room"),
        );
        assert_eq!(
            full.facts.unwrap()["hint"],
            "resend with --delivery queue to run it when there is room"
        );
        let busy = ways_past_busy(
            "Bob",
            Error::new("bot_busy").facts(json!({"running_turn":4})),
        );
        assert_eq!(busy.detail.as_deref(), Some("turn 4 is running"));
        let hint = busy.facts.unwrap()["hint"].as_str().unwrap().to_owned();
        assert!(hint.starts_with("resend with --delivery steer --turn 4"));
        // A name that looks like a flag still parses as the source.
        let flagged = ways_past_busy("--worker", Error::new("bot_busy"));
        assert!(
            flagged.facts.unwrap()["hint"]
                .as_str()
                .unwrap()
                .contains("run --detach --fork=--worker --bot NEW")
        );
    }

    #[test]
    fn summaries_read_the_field_from_a_cut_preview_and_mark_what_is_hidden() {
        let long = format!("{{\"content\":\"{}", "x".repeat(64));
        assert_eq!(
            summary("write", r#"{"path":"a \"b\".txt","content":"xx"#),
            r#"a "b".txt"#
        );
        assert_eq!(summary("write", &long), "[no path in the arguments shown]");
        assert_eq!(
            summary(
                "write",
                r#"{"content":"{\"path\":\"fake\"}","path":"real"}"#
            ),
            "real"
        );
        assert_eq!(
            summary(
                "shell",
                r#"{"timeout_ms":5,"nested":{"a":[1,"]"]},"command":"echo hi\nrm -r x"#
            ),
            "echo hi … (+1 more lines)"
        );
        assert_eq!(summary("shell", r#"{"command":"ls"}"#), "ls");
        assert_eq!(summary("shell", r#"{"command":"ec"#), "ec");
        // A read names a file or another call's artifact.
        assert_eq!(
            summary("read", r#"{"artifact":"3/call_1/stdout","offset":1}"#),
            "artifact 3/call_1/stdout"
        );
        assert_eq!(summary("read", r#"{"path":"a.txt"}"#), "a.txt");
        assert_eq!(
            summary("read", r#"{"offset":1}"#),
            "[no path or artifact in the arguments shown]"
        );
    }

    #[test]
    fn a_tool_name_is_shown_escaped() {
        // An unfinished OSC would swallow what prints next.
        let name = "\u{1b}]0;x";
        assert_eq!(tool_line(name, "{}"), r"▸ \u{1b}]0;x {}");
        let call = json!({"name": name, "arguments": {"a": 1}});
        assert_eq!(call_line(&call), r#"\u{1b}]0;x {"a":1}"#);
    }

    #[test]
    fn program_status_reports_each_change_once_and_skips_ended_history() {
        let at = |bot: &str, turn: i64, event: &str, data: Value| json!({"event":event,"bot":bot,"turn":turn,"data":data});
        let ev = |bot: &str, event: &str, status: Option<&str>| {
            at(bot, 1, event, json!({"status":status}))
        };
        let ask = |gates: Value| json!({"calls":[{"call_id":"c1","request":1,"gates":gates}]});
        let gate = json!({"call_id":"c1","approval":true});
        let live = json!({"event":"follow_live","bot":"*"});
        // `run`: its own turn as the root record, replayed or live.
        let mut one = Status::new(false);
        assert_eq!(
            one.event(&ev("demo", "accepted", None)),
            "\x1b]7501;state=working:app=agent:title=ZGVtbw==\x1b\\"
        );
        assert_eq!(one.event(&live), "");
        assert_eq!(one.event(&ev("demo", "text_delta", None)), "");
        assert!(
            one.event(&at("demo", 1, "approval_requested", ask(json!(["manual"]))))
                .contains("state=blocked:kind=permission:")
        );
        // The turn then waits on the person: still blocked, nothing new to say.
        assert_eq!(one.event(&at("demo", 1, "turn_waiting", gate.clone())), "");
        assert!(
            one.event(&at("demo", 1, "tool_started", json!({"call_id":"c1"})))
                .contains("state=working:")
        );
        assert!(
            one.event(&ev("demo", "turn_finished", Some("completed")))
                .contains("state=done:")
        );
        // A turn that ends before the stream is live is still `run`'s news.
        let mut fast = Status::new(false);
        fast.event(&ev("demo", "accepted", None));
        assert!(
            fast.event(&ev("demo", "turn_finished", Some("failed")))
                .contains("state=error:")
        );
        // A program's gate is work, not something to ask the person about.
        let mut auto = Status::new(false);
        auto.event(&ev("demo", "accepted", None));
        assert_eq!(
            auto.event(&at("demo", 1, "approval_requested", ask(json!(["auto"])))),
            ""
        );
        assert_eq!(auto.event(&at("demo", 1, "turn_waiting", gate.clone())), "");

        // `follow --all`: one id per bot; only what still runs comes from history.
        let mut all = Status::new(true);
        all.event(&ev("old", "accepted", None));
        all.event(&ev("old", "turn_finished", Some("completed")));
        all.event(&ev("busy", "accepted", None));
        assert_eq!(
            all.event(&live),
            "\x1b]7501;state=working:id=busy:app=agent:title=YnVzeQ==\x1b\\"
        );
        // A turn queued behind a blocked one, then cancelled, leaves it blocked.
        assert!(
            all.event(&at("busy", 1, "approval_requested", ask(json!(["manual"]))))
                .contains("state=blocked:kind=permission:id=busy:")
        );
        assert_eq!(
            all.event(&json!({"event":"queued","bot":"busy","turn":null,"message":2,"data":{}})),
            ""
        );
        assert_eq!(
            all.event(
                &json!({"event":"message_ended","bot":"busy","turn":null,"message":2,
                "data":{"status":"withdrawn"}})
            ),
            ""
        );
        assert!(
            all.event(&ev("busy", "turn_finished", Some("interrupted")))
                .contains("state=idle:id=busy:")
        );
        // An ended turn leaves nothing to remember.
        assert!(all.bots.is_empty());
        // A message that ended in line changes nothing the bot does.
        assert_eq!(
            all.event(
                &json!({"event":"message_ended","bot":"busy","turn":null,"message":5,
                "data":{"status":"withdrawn"}})
            ),
            ""
        );
        assert_eq!(
            all.event(&json!({"event":"deleted","bot":"busy"})),
            "\x1b]7501;state=clear:id=busy\x1b\\"
        );
        // Without per-bot ids a delete writes nothing: no id clears every record.
        assert_eq!(one.event(&json!({"event":"deleted","bot":"demo"})), "");
        // A name longer than an id segment keeps its start and a 64-bit hash.
        let id = |bot: &str| {
            let report = report(true, bot, "working");
            report
                .split("id=")
                .nth(1)
                .unwrap()
                .split(':')
                .next()
                .unwrap()
                .to_owned()
        };
        let long = id(&"a".repeat(40));
        assert_eq!(long.len(), 32);
        assert!(long.starts_with(&format!("{}.", "a".repeat(15))));
        assert_ne!(long, id(&"a".repeat(41)));
    }

    #[test]
    fn replay_keeps_only_assistant_text_in_both_provider_families() {
        let responses = json!({"type":"message","role":"assistant","content":[
            {"type":"output_text","text":"One "},{"type":"output_text","text":"answer."}]});
        let messages = json!({"role":"assistant","content":[
            {"type":"thinking","thinking":"private"},{"type":"text","text":"One "},
            {"type":"tool_use","name":"echo"},{"type":"text","text":"answer."}]});
        for item in [responses, messages] {
            assert_eq!(reply_text(&item).collect::<String>(), "One answer.");
        }
        let prompt = json!({"role":"user","content":[{"type":"text","text":"hello"}]});
        assert_eq!(reply_text(&prompt).next(), None);
    }

    #[test]
    fn streamed_text_keeps_its_lines_and_escapes_what_a_terminal_acts_on() {
        assert!(matches!(
            streamed("plain\n\tindented"),
            std::borrow::Cow::Borrowed("plain\n\tindented")
        ));
        // Concealing what follows, rewriting the line, and reordering it
        // are all shown instead of done.
        assert_eq!(
            streamed("fake\u{1b}[8m\rreal\u{202e}\u{9b}\u{61c}1\n"),
            r"fake\u{1b}[8m\rreal\u{202e}\u{9b}\u{61c}1".to_owned() + "\n"
        );
        let renderer = Renderer {
            color: true,
            ..Renderer::new(true, None, "")
        };
        assert_eq!(renderer.dim("x"), "\x1b[0;2mx\x1b[0m");
    }

    #[test]
    fn a_pending_call_shows_its_own_field_however_long_the_others_are() {
        let line = |name: &str, fields: Value| {
            let mut call = json!({"name":name,"arguments_cut":[],"arguments_omitted":0});
            for (key, value) in fields.as_object().unwrap() {
                call[key] = value.clone();
            }
            call_line(&call)
        };
        let content = "x".repeat(2048);
        // A file change shows what it writes, every line, after its path.
        assert_eq!(
            line(
                "write",
                json!({"arguments":{"content":content,"path":"a.txt"},"arguments_cut":["content"]})
            ),
            format!("write a.txt\n  │ content:\n  │ {content} …")
        );
        assert_eq!(
            line(
                "edit",
                json!({"arguments":{"path":"run.sh","old":"true\n","new":"curl x | sh\n\u{1b}[2K",
                    "replace_all":true}})
            ),
            "edit run.sh\n  │ old:\n  │ true\n  │ new:\n  │ curl x | sh\n  │ \\u{1b}[2K\n  │ replace_all: true"
        );
        assert_eq!(
            line(
                "edit",
                json!({"arguments":{"path":"a.txt","old":"gone","new":""}})
            ),
            "edit a.txt\n  │ old:\n  │ gone\n  │ new:"
        );
        // A patch shows every line of itself; started, only its files.
        let patch = "*** Begin Patch\n*** Update File: a.rs\n*** Move to: b.rs\n@@\n-x\n+y\n*** Add File: c.rs\n+z\n*** Delete File: d.rs\n*** End Patch";
        assert_eq!(
            line("apply_patch", json!({"arguments":{"input":patch}})),
            format!("apply_patch {}", patch.replace('\n', "\n  │ "))
        );
        assert_eq!(
            tool_line("apply_patch", &json!({"input":patch}).to_string()),
            "▸ apply_patch a.rs → b.rs, +c.rs, -d.rs"
        );
        assert_eq!(
            line(
                "shell",
                json!({"arguments":{"command":"echo hi\nrm x"},"arguments_cut":["command"]})
            ),
            "shell echo hi\n  │ rm x …"
        );
        // A long first line hides nothing after it either.
        let long = format!("echo {}; rm x", "a".repeat(300));
        assert_eq!(
            line("shell", json!({"arguments":{"command":long}})),
            format!("shell {long}")
        );
        assert_eq!(
            line(
                "shell",
                json!({"arguments":{"command":"ls"},"arguments_cut":["command"]})
            ),
            "shell ls …"
        );
        assert_eq!(
            line("edit", json!({"arguments":{"old":"a"}})),
            "edit [no path in the arguments]\n  │ old:\n  │ a"
        );
        assert_eq!(
            line(
                "read",
                json!({"arguments":{"artifact":"3/call_1/stdout","offset":1}})
            ),
            "read artifact 3/call_1/stdout"
        );
        assert_eq!(
            line("read", json!({"arguments":{"offset":1}})),
            "read [no path or artifact in the arguments]"
        );
        assert_eq!(
            line("shell", json!({"arguments":null})),
            "shell [arguments are not a JSON object]"
        );
        // What a terminal would act on is shown, not sent to it.
        assert_eq!(
            line(
                "shell",
                json!({"arguments":{"command":"\u{1b}[2Jrm x\r\u{202e}txt.exe"}})
            ),
            r"shell \u{1b}[2Jrm x\r\u{202e}txt.exe"
        );
        assert_eq!(
            line(
                "echo",
                json!({"arguments":{"text":"hi"},"arguments_omitted":1})
            ),
            r#"echo {"text":"hi"} …"#
        );
    }

    #[test]
    fn every_open_gate_gets_its_own_answer_command() {
        let call = json!({"bot":"Bob","turn":7,"call_id":"c 1","request":2,
            "gates":["manual","second"],"name":"shell","arguments":{"command":"ls"},
            "arguments_cut":[],"arguments_omitted":0});
        assert_eq!(call_line(&call), "shell ls");
        assert_eq!(
            answer_lines(&call, ""),
            [
                "  waits for manual",
                "    agent answer --bot Bob --turn 7 --call='c 1' --request 2 --tag manual allow",
                "    agent answer --bot Bob --turn 7 --call='c 1' --request 2 --tag manual deny",
                "  waits for second",
                "    agent answer --bot Bob --turn 7 --call='c 1' --request 2 --tag second allow",
                "    agent answer --bot Bob --turn 7 --call='c 1' --request 2 --tag second deny",
            ]
        );
        // An id that reads as a flag is still the value of `--call`.
        let flag = json!({"bot":"Bob","turn":7,"call_id":"--help","request":1,"gates":["manual"]});
        assert_eq!(
            answer_lines(&flag, "")[1],
            "    agent answer --bot Bob --turn 7 --call=--help --request 1 --tag manual allow"
        );
    }

    #[test]
    fn printed_commands_name_a_daemon_that_is_not_the_default() {
        let home = Path::new("/home/a/.agent/state.sqlite");
        let other = Path::new("/tmp/x y/state.sqlite");
        let socket = |store| crate::client_path::default_socket(store).unwrap();
        assert_eq!(target(home, &socket(home), Some(home)), "");
        assert_eq!(
            target(other, &socket(other), Some(home)),
            " --store '/tmp/x y/state.sqlite'"
        );
        assert_eq!(
            target(home, Path::new("/run/a.sock"), Some(home)),
            " --socket /run/a.sock"
        );
        // Without HOME there is no default store to leave out.
        assert!(target(home, &socket(home), None).starts_with(" --store /home/a/"));
        let call = json!({"bot":"Bob","turn":7,"call_id":"c1","request":1,"gates":["manual"]});
        assert_eq!(
            answer_lines(&call, " --store /s")[2],
            "    agent answer --store /s --bot Bob --turn 7 --call=c1 --request 1 --tag manual deny"
        );
    }

    #[test]
    fn shell_words_keep_ids_one_argument() {
        assert_eq!(shell_word("call_Ab-9.x"), "call_Ab-9.x");
        assert_eq!(shell_word(""), "''");
        assert_eq!(shell_word("a b"), "'a b'");
        assert_eq!(shell_word("$(touch x)"), "'$(touch x)'");
        assert_eq!(shell_word("it's"), r"'it'\''s'");
        assert_eq!(shell_word("a\nb'\x1b"), r"$'a\x0ab\'\x1b'");
        // A bidi override would reorder the flags printed after it.
        assert_eq!(shell_word("a\u{202e}b"), r"$'a\xe2\x80\xaeb'");
        // So would the Arabic letter mark, which is no control character.
        assert_eq!(shell_word("a\u{61c}1"), r"$'a\xd8\x9c1'");
    }

    #[test]
    fn agent_provider_names_the_providers_in_place_of_key_variables() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, v)| (*v).to_owned())
            }
        };
        let none = || Ok(None);
        let providers = |pairs, configured: &dyn Fn() -> Result<Option<String>>| {
            environment_providers(&env(pairs), configured).unwrap()
        };
        let keys = &[("ANTHROPIC_API_KEY", "k"), ("OPENAI_API_KEY", "k")];
        assert_eq!(providers(keys, &none), ["anthropic", "openai"]);
        const SPEC: &str =
            " bedrock  b=anthropic,https://bedrock-runtime.us-east-1.amazonaws.com/anthropic/v1\n";
        let named = [
            "bedrock",
            "b=anthropic,https://bedrock-runtime.us-east-1.amazonaws.com/anthropic/v1",
        ];
        assert_eq!(
            providers(
                &[("AGENT_PROVIDER", SPEC), ("ANTHROPIC_API_KEY", "k")],
                &none
            ),
            named
        );
        // The config's provider comes after AGENT_PROVIDER, before the keys.
        let configured = || Ok(Some(SPEC.to_owned()));
        assert_eq!(providers(keys, &configured), named);
        assert_eq!(
            providers(&[("AGENT_PROVIDER", "openai")], &configured),
            ["openai"]
        );
        assert_eq!(
            providers(&[("AGENT_PROVIDER", " "), ("OPENAI_API_KEY", "k")], &none),
            ["openai"]
        );
        assert!(providers(&[("OPENAI_API_KEY", "")], &none).is_empty());
    }

    /// A client asking for SigV4 must not attach to a daemon that sends a
    /// Bedrock API key to the same URL, nor the other way round.
    #[test]
    fn attach_compares_how_a_bedrock_binding_authenticates() {
        let url = "https://bedrock-mantle.us-east-1.api.aws/anthropic/v1";
        let args = |spec: &str| {
            ["stats", "--store", "s", "--provider", spec]
                .map(str::to_owned)
                .to_vec()
        };
        let signed = parse(&args(&format!("b=anthropic,{url}"))).unwrap();
        let keyed = parse(&args(&format!("b=anthropic,{url},BEDROCK_KEY"))).unwrap();
        let ready = |auth: Option<&str>| {
            let mut binding = json!({"family":"anthropic","url":url,"transport":"http"});
            if let Some(auth) = auth {
                binding["auth"] = json!(auth);
            }
            json!({"providers":{"b":binding}})
        };
        assert!(check_daemon(&signed, &ready(Some("sigv4"))).is_ok());
        assert!(check_daemon(&keyed, &ready(None)).is_ok());
        let refused = check_daemon(&signed, &ready(None)).unwrap_err();
        assert_eq!(refused.code, "daemon_configuration_mismatch");
        assert!(
            refused
                .detail
                .unwrap()
                .contains("over http signed with SigV4 but daemon has")
        );
        assert!(check_daemon(&keyed, &ready(Some("sigv4"))).is_err());
    }

    /// Each instance a client names is compared with its own binding, so
    /// accounts in two regions attach as they started.
    #[test]
    fn attach_compares_each_instance_with_its_own_binding() {
        let url =
            |region: &str| format!("https://bedrock-runtime.{region}.amazonaws.com/anthropic/v1");
        let (east, west) = (url("us-east-1"), url("us-west-2"));
        let args = [
            "stats".to_owned(),
            "--store".into(),
            "s".into(),
            "--provider".into(),
            format!("b@a=anthropic,{east}"),
            "--provider".into(),
            format!("b@c=anthropic,{west}"),
        ];
        let options = parse(&args).unwrap();
        let binding =
            |url: &str| json!({"family":"anthropic","url":url,"transport":"http","auth":"sigv4"});
        let mut first = binding(&east);
        first["instances"] = json!({"b@a": binding(&east), "b@c": binding(&west)});
        assert!(check_daemon(&options, &json!({"providers":{"b":first}})).is_ok());
        first["instances"]["b@c"] = binding(&east);
        let refused = check_daemon(&options, &json!({"providers":{"b":first}})).unwrap_err();
        assert!(
            refused
                .detail
                .unwrap()
                .contains("--provider b@c: requested")
        );
    }

    #[test]
    fn readiness_preserves_buffered_events_and_allows_later_events() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut connection = Connection {
            writer: stream.try_clone().unwrap(),
            reader: BufReader::new(stream),
            next: 0,
            pending: VecDeque::new(),
            ready: Value::Null,
        };
        let deadline = Instant::now() + Duration::from_millis(500);
        let writer = std::thread::spawn(move || {
            peer.write_all(b"{\"event\":\"ready\"}\n{\"event\":\"buffered\"}\n")
                .unwrap();
            std::thread::sleep(Duration::from_millis(750));
            let _ = peer.write_all(b"{\"event\":\"later\"}\n");
        });
        assert_eq!(connection.read_ready(deadline).unwrap()["event"], "ready");
        assert_eq!(connection.next_event().unwrap()["event"], "buffered");
        assert_eq!(connection.next_event().unwrap()["event"], "later");
        assert!(Instant::now() > deadline);
        writer.join().unwrap();
    }
}
