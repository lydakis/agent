//! `sonny tool-host`: the daemon's companion that answers the tools Sonny
//! gives its agents (`served`): starting tasks, memory, the commons,
//! and `exec`, whose MCP servers it keeps up between calls. One a store,
//! apart from the lookout, which only watches and tells: a tool that runs
//! long, crashes or grows does so here, never in the news a lead hears.

use agent_client::Client;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::lookout::{beside, hold, identity, replace};
use crate::served::Server;

pub(crate) mod closes;
mod startup;
pub(crate) use startup::Pages;
use startup::{Passed, Pending, histories, refresh};
#[cfg(test)]
mod startup_tests;

/// What the daemon and this companion call it.
pub const NAME: &str = "tool-host";

const USAGE: &str = "usage: sonny tool-host [--store PATH] [--socket PATH]";

/// How long the daemon may be gone before the host is too: the client
/// that starts the next daemon starts its host.
const GONE_AFTER: Duration = Duration::from_secs(30);

/// The events that tell the host a call waits, that a turn whose calls
/// it runs ended, that a script it runs is asked to yield, that a turn
/// started, whose task's worktree it makes again if it was removed, that
/// an agent was made, which it has read its own secrets, that
/// an agent was closed, whose open questions it withdraws, whose own
/// secrets it removes and whose follows it ends, that one was deleted, whose own secrets it
/// removes too, or that an
/// agent made another, whose maker it has follow it. The calls themselves
/// it reads from the daemon.
const KINDS: [&str; 10] = [
    "created",
    "forked",
    "accepted",
    "tool_started",
    "turn_finished",
    "call_lifted",
    "lifted_ended",
    "yield_asked",
    "closed",
    "deleted",
];

/// How often the host's place in the stream is saved, when it moved: every
/// tool call of every agent moves it, so saving each would write a file a
/// call. The calls waiting are read from the daemon whenever the host
/// starts, so starting again a moment back only reads a few events twice.
const SAVE_EVERY: Duration = Duration::from_secs(1);

/// `sonny tool-host`: one tool host for the store's daemon.
pub fn run(args: &[String]) -> Result<(), String> {
    let (mut store, mut socket) = (None, None);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().cloned().ok_or(USAGE);
        match arg.as_str() {
            "--store" => store = Some(PathBuf::from(value()?)),
            "--socket" => socket = Some(PathBuf::from(value()?)),
            _ => return Err(USAGE.into()),
        }
    }
    let (store, socket) = crate::daemon_paths(store, socket)?;
    // Sonny's tools it answers in its own process find their daemon as an
    // agent's shell does, which is this one's.
    // SAFETY: the host is still one thread, before its runtime starts.
    unsafe {
        std::env::set_var("AGENT_STORE", &store);
        std::env::set_var("AGENT_SOCKET", &socket);
    }
    let lock = beside(&store, &format!(".{NAME}.lock"));
    let held = match hold(&lock)? {
        Some(held) => Some(held),
        None => replace(&store, NAME)?,
    };
    let Some(_held) = held else {
        say(json!({"event": "already_serving"}));
        return Ok(());
    };
    let _ = std::fs::write(beside(&store, &format!(".{NAME}.sonny")), identity());
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?
        .block_on(serve(store, socket))
}

/// Whether a tool host serves `store`'s daemon: one holds its lock.
pub fn running(store: &Path) -> bool {
    crate::lookout::held(&beside(store, &format!(".{NAME}.lock")))
}

/// The lookout's line on `/background`, told too when no tool host answers
/// the tools Sonny gives its agents, which then wait.
pub fn with_status(lookout: String, store: &Path) -> String {
    match (running(store), lookout.is_empty()) {
        (true, _) => lookout,
        (false, true) => "Tools · not answered".to_owned(),
        (false, false) => format!("{lookout} · tools not answered"),
    }
}

async fn serve(store: PathBuf, socket: PathBuf) -> Result<(), String> {
    say(json!({"event": "serving", "pid": std::process::id()}));
    // Asked to give way, as by another build's host: the calls it still
    // answers stop first. They were taken, so that one answers that their
    // outcome is unknown and never runs them again.
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::spawn(async move {
            term.recv().await;
            crate::served::stop();
            std::process::exit(0);
        });
    }
    let server = Server::start(store.clone(), socket.clone());
    let mut cursor = saved(&store);
    let mut kept = cursor;
    let mut gone: Option<Instant> = None;
    // The agents made whose readable folders are not set yet, kept across
    // connections: one is let go only once it is set.
    let made = Arc::new(Made::default());
    loop {
        if let Ok((client, mut events)) = Client::connect(&socket).await {
            gone = None;
            server.connected(&client);
            // For as long as this connection lasts: a daemon met again is
            // told Sonny's sets again, which changes nothing it holds.
            let following = tokio::spawn(follow_config(client.clone(), store.clone()));
            // Each agent made reads its own secrets and its project's, none
            // of its maker's: one at a time, as a store's start may follow
            // the making of every agent it holds.
            let reading = tokio::spawn(made.clone().read(client.clone()));
            let follow = json!({"bot": "*", "after": cursor, "kinds": KINDS});
            match client.request("follow", follow).await {
                Ok(_) => {
                    let mut live = false;
                    let mut tick = tokio::time::interval(SAVE_EVERY);
                    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    loop {
                        tokio::select! {
                            event = events.recv() => {
                                let Some(event) = event else { break };
                                server.event(&event);
                                // Closes from before now, as the daemon
                                // lists them.
                                if event["event"] == "follow_live" {
                                    live = true;
                                    let (client, store) = (client.clone(), store.clone());
                                    tokio::spawn(async move {
                                        closes::all(&client, store).await;
                                    });
                                }
                                if live
                                    && event["event"] == "closed"
                                    && let Some(bot) = event["bot"].as_str()
                                    && let Some(at_ms) = event["data"]["closed_ms"].as_i64()
                                {
                                    let (client, store) = (client.clone(), store.clone());
                                    let bot = bot.to_owned();
                                    tokio::spawn(async move {
                                        closes::closed(&client, store, bot, at_ms).await;
                                    });
                                }
                                // One cut short is withdrawn at the next
                                // connect.
                                if event["event"] == "closed"
                                    && let Some(bot) = event["bot"].as_str()
                                {
                                    let (client, bot) = (client.clone(), bot.to_owned());
                                    tokio::spawn(async move {
                                        crate::asks::withdraw_closed(&client, &bot).await;
                                        crate::secrets::forget_closed(&client, &bot).await;
                                    });
                                }
                                if event["event"] == "deleted"
                                    && let Some(bot) = event["bot"].as_str()
                                {
                                    let (client, bot) = (client.clone(), bot.to_owned());
                                    tokio::spawn(async move {
                                        crate::secrets::forget_closed(&client, &bot).await
                                    });
                                }
                                if let ("created" | "forked", Some(bot)) =
                                    (event["event"].as_str().unwrap_or_default(), event["bot"].as_str())
                                {
                                    made.push(bot);
                                }
                                if let Some(maker) = maker(&event) {
                                    let store = store.clone();
                                    tokio::task::spawn_blocking(move || {
                                        let sub = crate::lookout::subs::Sub::maker(&maker);
                                        crate::lookout::subs::ensure(&store, &maker, sub)
                                    });
                                }
                                if let Some(at) = event["cursor"].as_i64()
                                    && at > cursor
                                {
                                    cursor = at;
                                }
                            }
                            _ = tick.tick() => keep(&store, cursor, &mut kept),
                        }
                    }
                    keep(&store, cursor, &mut kept);
                    say(json!({"event": "disconnected", "cursor": cursor}));
                }
                Err(error) => {
                    say(json!({"event": "follow_refused", "error": error.code, "after": cursor}))
                }
            }
            server.disconnected();
            following.abort();
            reading.abort();
        }
        if gone.get_or_insert_with(Instant::now).elapsed() >= GONE_AFTER {
            say(json!({"event": "daemon_gone"}));
            // As when asked to give way: no call or MCP server goes on
            // behind a host that has left.
            crate::served::stop();
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// The agent that made the bot an event says was made, to follow it as
/// a lead follows its tasks: none for a side chat, which is no one's task,
/// or a workflow's worker, whose run tells its caller once.
fn maker(event: &Value) -> Option<String> {
    let (Some("created" | "forked"), Some(bot)) = (event["event"].as_str(), event["bot"].as_str())
    else {
        return None;
    };
    made_by(bot, &event["data"])
}

/// Who made `bot`, by the event that made it or the daemon's row of it,
/// for [`maker`].
fn made_by(bot: &str, record: &Value) -> Option<String> {
    let maker = record["created_by"].as_str()?;
    (record["expire_ms"].is_null() && !crate::workflow::is_worker(bot)).then(|| maker.to_owned())
}

/// The one-time step that has each agent that made another before this
/// build follow what it made ([`follow_made`]), once a store. 0.12.15's
/// step, `maker-follows`, had every maker's follow outlive its close, so a
/// store that ran it runs this one too.
pub const MAKERS_FOLLOW: &str = "maker-follows-close";

/// Has every agent the daemon lists as another's maker follow it, as the
/// host has each new maker since, reading the list a page at a time: a
/// follow 0.12.15 wrote to outlive a close that isn't a lead's
/// ([`Sub::maker`]) is written again to end at it, or ends now if its
/// agent is closed, as the close would have ended it. Whether every page
/// came and every follow was written.
///
/// [`Sub::maker`]: crate::lookout::subs::Sub::maker
async fn follow_made(client: &Client, store: PathBuf) -> bool {
    use crate::lookout::subs::{Sub, end, ensure, put};
    let mut makers = std::collections::BTreeSet::new();
    let mut closed = std::collections::HashSet::new();
    let mut pages = Pages::default();
    loop {
        match pages.next(client, None).await {
            Ok(Some(rows)) => {
                for bot in &rows {
                    let Some(name) = bot["name"].as_str() else {
                        continue;
                    };
                    makers.extend(made_by(name, bot));
                    if !bot["closed_ms"].is_null() {
                        closed.insert(name.to_owned());
                    }
                }
            }
            Ok(None) => break,
            Err(()) => return false,
        }
    }
    let written = tokio::task::spawn_blocking(move || {
        (makers.iter()).all(|maker| {
            let sub = Sub::maker(maker);
            let written = match (sub.outlives_close, closed.contains(maker)) {
                (true, _) => ensure(&store, maker, sub),
                (false, false) => put(&store, maker, sub),
                (false, true) => end(
                    &store,
                    maker,
                    &Sub {
                        outlives_close: true,
                        ..sub
                    },
                ),
            };
            written.is_ok()
        })
    });
    matches!(written.await, Ok(true))
}

/// Flag questions after importing their relations. A closed agent's
/// unanswered questions still need withdrawing on every reconnect.
async fn settle_asks(client: &Client, record: &Path, imported: bool) {
    let started = Instant::now();
    if imported || !crate::upgrade::done(record, crate::asks::FLAGGED) {
        if !crate::asks::raise_open(client).await {
            return;
        }
        if let Err(error) =
            crate::upgrade::record_steps(record, vec![crate::asks::FLAGGED.to_owned()]).await
        {
            say(json!({"event":"migration_unwritten","error":error}));
            return;
        }
        say(json!({"event": "asks_flagged",
            "ms": started.elapsed().as_millis() as u64}));
    }
    crate::asks::withdraw_all_closed(client).await;
    crate::secrets::forget_all_closed(client).await;
}

/// Where the host's stream starts again: after the last event it saw, or,
/// the first time, where the lookout's does, so it never reads the whole
/// log. The calls waiting meanwhile it reads from the daemon either way.
fn saved(store: &Path) -> i64 {
    let read = |suffix: &str| -> Option<i64> {
        (std::fs::read_to_string(beside(store, suffix)).ok())?
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    };
    read(&format!(".{NAME}.cursor"))
        .or_else(|| read(".lookout.cursor"))
        .unwrap_or(0)
}

/// Save `cursor` unless it is what was `kept` last.
fn keep(store: &Path, cursor: i64, kept: &mut i64) {
    if cursor != *kept {
        save(store, cursor);
        *kept = cursor;
    }
}

fn save(store: &Path, cursor: i64) {
    let path = beside(store, &format!(".{NAME}.cursor"));
    let partial = path.with_extension(format!("cursor.{}.partial", std::process::id()));
    if std::fs::write(&partial, cursor.to_string()).is_ok() {
        let _ = std::fs::rename(&partial, &path);
    }
}

/// Read the incarnation listed, never a later agent of the same name.
async fn inspect(client: &Client, bot: &Value) -> agent_client::Result<Value> {
    let mut record = client
        .request(
            "inspect",
            json!({"bot": bot["name"], "bot_id": bot["bot_id"]}),
        )
        .await?;
    record["name"] = bot["name"].clone();
    record["bot_id"] = bot["bot_id"].clone();
    Ok(record)
}

/// What came of bringing one agent up to what the config gives it.
#[derive(Clone, Copy, PartialEq)]
enum Done {
    /// It had them already.
    Had,
    Configured,
    /// It was at work: to ask again.
    Busy,
    Failed,
}

/// What a pass over the agents did, for its line in the log.
#[derive(Default)]
struct Tally {
    bots: usize,
    incomplete: bool,
    read: usize,
    configured: usize,
    busy: usize,
    failed: usize,
}

impl Tally {
    fn add(&mut self, done: Done, configured: fn(&mut Tally) -> &mut usize) {
        match done {
            Done::Had => {}
            Done::Configured => *configured(self) += 1,
            Done::Busy => self.busy += 1,
            Done::Failed => self.failed += 1,
        }
    }
}

/// How often the host looks at `config.toml`, and asks a busy agent
/// again: an agent takes a change at the first idle point after, and the
/// command rules at its next round.
const CONFIG_EVERY: Duration = Duration::from_secs(5);

/// Keep Sonny's agents on what `config.toml` gives an agent when it is
/// made: each model's fallback, the tiers and context windows models
/// have, the price sheet's long-context thresholds, and whether senders
/// are named, and on the command rules in `~/.sonny/rules`. Read at first
/// and whenever any of them changes. The daemon takes the rules alone from an agent at work, for
/// its next round; the rest it is asked again until it is idle, since
/// `configure` otherwise waits for the turn to end.
///
/// First, and whenever Sonny's tools come out otherwise than they were
/// last declared (what linked machines lend, code mode, an MCP server's
/// tools, the commons), Sonny's sets are declared: six requests, whatever
/// the fleet's size, a set unchanged changing nothing. Once they are, the
/// agents Sonny declared on before this build are moved onto them, once a
/// store ([`crate::declared::move_onto`]).
/// The agents made that are yet to be given their readable folders, oldest
/// first ([`crate::secrets::let_read`]).
#[derive(Default)]
struct Made {
    bots: std::sync::Mutex<std::collections::VecDeque<String>>,
    pushed: tokio::sync::Notify,
}

impl Made {
    fn push(&self, bot: &str) {
        (self.bots.lock().unwrap_or_else(|e| e.into_inner())).push_back(bot.to_owned());
        self.pushed.notify_one();
    }

    /// Give each its folders over `client`, one at a time. One cut short
    /// by the connection's end stays first, for the next connection.
    async fn read(self: Arc<Self>, client: Arc<Client>) {
        loop {
            let next = (self.bots.lock().unwrap_or_else(|e| e.into_inner()))
                .front()
                .cloned();
            let Some(bot) = next else {
                self.pushed.notified().await;
                continue;
            };
            if !crate::secrets::let_read(&client, &bot).await && client.is_closed() {
                return;
            }
            (self.bots.lock().unwrap_or_else(|e| e.into_inner())).pop_front();
        }
    }
}

async fn follow_config(client: Arc<Client>, store: PathBuf) {
    let sets = crate::declared::sets();
    let declared = publish(&client, &sets).await;
    let record = beside(&store, ".sonny-migrated");
    let passed = beside(&store, ".sonny-configured");
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if !crate::upgrade::done(&record, crate::QUESTION_READS_GONE)
        && crate::forget_question_reads(&store)
        && let Err(error) =
            crate::upgrade::record_steps(&record, vec![crate::QUESTION_READS_GONE.to_owned()]).await
    {
        say(json!({"event":"migration_unwritten","error":error}));
    }
    let store = std::fs::canonicalize(&store).unwrap_or(store);
    // Disconnect cancels both. History imports and flag reconciliation
    // must neither delay current rules nor run beside a later connection.
    tokio::join!(
        histories(&client, &record, home.as_deref(), &store),
        watch(&client, &record, &passed, sets, declared),
        // The agents open before this build read their own secrets and
        // their project's, once.
        async {
            if !crate::upgrade::done(&record, crate::secrets::READABLE)
                && crate::secrets::let_all_read(&client).await
                && let Err(error) =
                    crate::upgrade::record_steps(&record, vec![crate::secrets::READABLE.to_owned()])
                        .await
            {
                say(json!({"event":"migration_unwritten","error":error}));
            }
        },
        // The agents that made others before this build follow them, once.
        async {
            if !crate::upgrade::done(&record, MAKERS_FOLLOW)
                && follow_made(&client, store.clone()).await
                && let Err(error) =
                    crate::upgrade::record_steps(&record, vec![MAKERS_FOLLOW.to_owned()]).await
            {
                say(json!({"event":"migration_unwritten","error":error}));
            }
        },
    );
}

async fn watch(
    client: &Client,
    record: &Path,
    passed: &Path,
    mut sets: Vec<crate::declared::Set>,
    mut declared: bool,
) {
    let stamp = |path: Option<PathBuf>| {
        let found = path.and_then(|path| std::fs::metadata(path).ok());
        found.map(|found| (found.len(), found.modified().ok()))
    };
    // The price sheet the config read last names, whose change is the
    // config's too: its thresholds go to every agent.
    let mut sheet: Option<PathBuf> = None;
    let mut seen = None;
    let mut pending = Pending::default();
    // The pass under way, until every agent has what it gives.
    let mut pass: Option<Passed> = None;
    let mut moved = false;
    let mut read = inputs();
    loop {
        let now_read = inputs();
        if now_read != read {
            read = now_read;
            let now = crate::declared::sets();
            if now != sets {
                sets = now;
                declared = false;
            }
        }
        if !declared {
            declared = publish(client, &sets).await;
        }
        if declared && !moved {
            let started = Instant::now();
            moved = crate::upgrade::done(record, crate::declared::ONTO_SETS)
                || (crate::declared::move_onto(client, &sets, record).await && {
                    say(json!({"event": "moved_onto_sets",
                        "ms": started.elapsed().as_millis() as u64}));
                    true
                });
        }
        // Never configure a prefix from incomplete declaration facts.
        if !moved {
            tokio::time::sleep(CONFIG_EVERY).await;
            continue;
        }
        let rules = crate::rules::given();
        let now = (
            [stamp(agent_client::config::path()), stamp(sheet.clone())],
            rules.clone(),
        );
        let changed = seen.as_ref() != Some(&now);
        if changed {
            seen = Some(now);
        }
        let started = Instant::now();
        if changed || pending.rescan || !pending.busy.is_empty() {
            if changed {
                pending = Pending::default();
            }
            let config = crate::config_file::load();
            // Its next change is read again.
            if let Err(error) = &config {
                say(json!({"event": "config_unread", "error": error}));
            }
            let prices = config.as_ref().ok().and_then(|config| {
                sheet = agent_client::config::prices_path(config);
                agent_client::config::prices(config)
                    .inspect_err(|error| say(json!({"event": "prices_unread", "error": error})))
                    .ok()
            });
            // The sheet as just read is the one seen, so naming it starts
            // no pass of its own.
            if let Some((stamps, _)) = &mut seen {
                stamps[1] = stamp(sheet.clone());
            }
            if let Ok(config) = &config {
                let mut tally = Tally::default();
                let sweep = changed || pending.rescan;
                let since = match sweep {
                    true => {
                        let begun =
                            Passed::begins(client, config, prices.as_deref(), rules.as_ref());
                        let since = begun.since(passed);
                        pass = Some(begun);
                        since
                    }
                    false => None,
                };
                refresh(
                    client,
                    config,
                    prices.as_deref(),
                    rules.as_ref(),
                    since,
                    &mut pending,
                    &mut tally,
                )
                .await;
                // A `configure` refused is tried again only by a host
                // started again, which so looks at every agent.
                if tally.failed > 0 && !pending.rescan {
                    pass = None;
                    let _ = std::fs::remove_file(passed);
                }
                if pending.busy.is_empty()
                    && !pending.rescan
                    && let Some(pass) = pass.take()
                {
                    pass.keep(passed);
                }
                if sweep {
                    let event = if tally.incomplete {
                        "pass_incomplete"
                    } else {
                        "pass"
                    };
                    say(json!({"event": event, "config": changed, "since": since,
                        "bots": tally.bots,
                        "read": tally.read, "configured": tally.configured,
                        "busy": tally.busy, "failed": tally.failed,
                        "ms": started.elapsed().as_millis() as u64}));
                }
            } else {
                // Do not spin on an invalid file. Its next stamp starts
                // the next full pass.
                pending = Pending::default();
            }
        }
        tokio::time::sleep(CONFIG_EVERY).await;
    }
}

/// Declare Sonny's `sets` on the daemon, one request each. Whether the
/// daemon took every one; one it refused is said, and all are asked
/// again at the next look.
async fn publish(client: &Client, sets: &[crate::declared::Set]) -> bool {
    let started = Instant::now();
    let mut all = true;
    let mut changed = Vec::new();
    for (set, answer) in declare(client, sets).await {
        match answer {
            Ok(true) => changed.push(set),
            Ok(false) => {}
            Err(error) => {
                all = false;
                say(
                    json!({"event": "set_refused", "set": set, "error": error.code,
                    "why": error.detail}),
                );
            }
        }
    }
    say(json!({"event": "sets_declared", "changed": changed,
        "ms": started.elapsed().as_millis() as u64}));
    all
}

/// Declare each of `sets` on the daemon, one request each: whether it
/// changed, or why the daemon refused it.
pub async fn declare(
    client: &Client,
    sets: &[crate::declared::Set],
) -> Vec<(&'static str, agent_client::Result<bool>)> {
    let mut answers = Vec::with_capacity(sets.len());
    for set in sets {
        let asked = json!({"set": set.name, "tools": set.tools, "inherit": set.inherit});
        let answer =
            (client.request("declare_set", asked).await).map(|answer| answer["changed"] == true);
        answers.push((set.name, answer));
    }
    answers
}

/// The files Sonny's tools are built from, each by its size and time: the
/// config, the person's models, what each linked machine lends and each
/// MCP server's last listing. A host at rest reads these, not the files.
fn inputs() -> Vec<(PathBuf, u64, Option<std::time::SystemTime>)> {
    let stamp = |path: PathBuf| {
        let found = std::fs::metadata(&path).ok();
        let (len, at) = found.map_or((0, None), |found| (found.len(), found.modified().ok()));
        (path, len, at)
    };
    let mut files: Vec<PathBuf> = [agent_client::config::path(), agent_client::models::path()]
        .into_iter()
        .flatten()
        .collect();
    for dir in [crate::link::here(), crate::mcp::cache_dir()]
        .into_iter()
        .flatten()
    {
        let mut each: Vec<PathBuf> = (std::fs::read_dir(dir).into_iter().flatten().flatten())
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .collect();
        each.sort();
        files.extend(each);
    }
    files.into_iter().map(stamp).collect()
}

/// One line of the host's log on its output, with when it happened, as
/// the lookout's.
fn say(line: Value) {
    crate::lookout::say(line);
}

/// What Sonny gives an agent it makes, that the agent follows after.
struct Given<'a> {
    config: &'a crate::config_file::Config,
    /// The price sheet, as read with `config`; none when it could not be,
    /// so each agent keeps the thresholds it has.
    prices: Option<&'a [(String, agent_client::config::Prices)]>,
    rules: Option<&'a agent_client::rules::Policy>,
    /// Identities known present for this page, including its makers.
    live: &'a std::collections::HashSet<i64>,
}

/// Read each of `bots` once, and configure each that `given` would make
/// otherwise; keep busy identities to ask again. What came of each
/// goes in `tally`. The next agent is read while this one's
/// `configure` is out.
async fn apply_config(
    client: &Client,
    given: &Given<'_>,
    bots: Vec<Value>,
    tally: &mut Tally,
    pending: &mut Pending,
) {
    let mut bots = bots.into_iter();
    let mut read = match bots.next() {
        Some(bot) => {
            let record = inspect(client, &bot).await;
            Some((bot, record))
        }
        None => None,
    };
    while let Some((bot, record)) = read.take() {
        let next = bots.next();
        let (applied, after) = tokio::join!(
            async {
                match &record {
                    Ok(record) => apply(client, given, &bot, record).await,
                    Err(error) if error.code == "bot_not_found" => Done::Had,
                    Err(_) => Done::Failed,
                }
            },
            async {
                let next = next?;
                let read = inspect(client, &next).await;
                Some((next, read))
            },
        );
        tally.read += usize::from(record.is_ok());
        tally.add(applied, |tally| &mut tally.configured);
        read = after;
        if applied == Done::Busy || applied == Done::Failed && record.is_err() {
            pending.retry(&bot);
        }
    }
}

/// Configure the agent `record` describes, listed as `bot`, to what
/// `given` gives it, when that is not what it has.
async fn apply(client: &Client, given: &Given<'_>, bot: &Value, record: &Value) -> Done {
    let Some(mut fields) = configured(record, given) else {
        return Done::Had;
    };
    fields.insert("bot".into(), bot["name"].clone());
    fields.insert("bot_id".into(), bot["bot_id"].clone());
    let rules = (fields.get("settings"))
        .and_then(|settings| settings.get("rules"))
        .cloned();
    match client.request("configure", Value::Object(fields)).await {
        Ok(answer) => {
            say(
                json!({"event": "config_applied", "bot": bot["name"], "changed": answer["changed"]}),
            );
            Done::Configured
        }
        Err(error) if error.code == "bot_busy" => {
            // The rules alone reach an agent at work, at its next round;
            // the rest waits for it to be idle.
            if let Some(rules) = rules {
                let alone = json!({"bot": bot["name"], "bot_id": bot["bot_id"],
                    "settings": {"rules": rules}});
                if let Ok(answer) = client.request("configure", alone).await {
                    say(json!({"event": "config_applied", "bot": bot["name"],
                        "changed": answer["changed"]}));
                }
            }
            Done::Busy
        }
        Err(error) => {
            say(json!({"event": "config_failed", "bot": bot["name"], "error": error.code}));
            Done::Failed
        }
    }
}

/// The `configure` fields that bring one of Sonny's agents, as `inspect`
/// gives it, to what `given` gives an agent on its model when it is made
/// ([`crate::made`]); none when it is there, or isn't Sonny's. An agent
/// made by another goes by its creator's rules, which the daemon keeps,
/// while that creator is there. Giving anything new here bumps
/// [`startup::PASSED`], or the agents done keep what they had.
fn configured(record: &Value, given: &Given<'_>) -> Option<serde_json::Map<String, Value>> {
    // Compared with what the agent will be once the daemon takes what it
    // keeps for its turn's end, so a file that undoes a kept change says so.
    let kept;
    let record = match record["configure_pending"].as_object() {
        Some(pending) => {
            kept = taken(record, pending);
            &kept
        }
        None => record,
    };
    let declared = record["declared"].as_array()?;
    if !declared
        .iter()
        .any(|tool| tool["answered_by"] == crate::served::TAG)
    {
        return None;
    }
    let mut fields = serde_json::Map::new();
    let mut settings = serde_json::Map::new();
    // The daemon gives every agent that names no fallback the person's
    // `[fallbacks]` entry for its model, so none of Sonny's names its own:
    // one an older Sonny copied in goes, and the entry reaches it again.
    if !record["fallback"].is_null() {
        fields.insert("fallback".into(), Value::Null);
    }
    let trailer = json!(crate::stamp::trailer(given.config));
    if record["settings"]["trailer"] != trailer {
        settings.insert("trailer".into(), trailer);
    }
    // The tiers and windows the person says models have, and the price
    // sheet's long-context thresholds, for its next turn.
    settings.extend(agent_client::config::model_tables_changed(
        given.config,
        given.prices,
        &record["settings"],
    ));
    // Code mode on or off, as the config says.
    let steps_only = crate::exec::steps_only(given.config);
    if record["settings"]["steps_only"] != steps_only {
        settings.insert("steps_only".into(), steps_only);
    }
    // As long as the config says, or the daemon's own when it says none.
    let hold = given.config.hold_ms.unwrap_or(agent_client::HOLD_MS);
    // None is the daemon's own: a reset kept for the turn's end, say.
    let held = record["settings"]["hold_ms"].as_u64();
    if held.unwrap_or(agent_client::HOLD_MS) != hold {
        settings.insert("hold_ms".into(), json!(given.config.hold_ms));
    }
    // One whose maker is gone goes by the person's rules too, but is let
    // out of its sandbox by none it didn't have from its maker.
    let creator = record["created_by_id"].as_i64();
    let rules = match creator {
        Some(_) => json!(orphan_rules(given.rules, &record["settings"]["rules"])),
        None => json!(given.rules),
    };
    let own = creator.is_none_or(|creator| !given.live.contains(&creator));
    if own && record["settings"]["rules"] != rules {
        settings.insert("rules".into(), rules);
    }
    if !settings.is_empty() {
        fields.insert("settings".into(), Value::Object(settings));
    }
    (!fields.is_empty()).then_some(fields)
}

/// The command rules of an agent another agent made, once that maker is
/// gone: the person's, `given`, with only the `allow` rules it `had`
/// already, as its maker's, by their words, and only the program paths
/// it had pinned. So it never runs outside its sandbox what its maker
/// could not, while the rules that ask or refuse, and any `allow` or path
/// the person takes back, still reach it.
fn orphan_rules(
    given: Option<&agent_client::rules::Policy>,
    had: &Value,
) -> Option<agent_client::rules::Policy> {
    use agent_client::rules::{Decision, Policy};
    let had: Policy = serde_json::from_value(had.clone()).unwrap_or_default();
    let mut rules = given?.clone();
    rules.prefix_rules.retain(|rule| {
        rule.decision != Decision::Allow
            || (had.prefix_rules.iter())
                .any(|old| old.decision == Decision::Allow && old.pattern == rule.pattern)
    });
    // A path pinned since lets the name's `allow` rules out by it, so only
    // the paths it had stay; a name left with none is unpinned, where its
    // rules may still ask or refuse but never allow.
    rules.host_executables.retain(|name, paths| {
        let old = had.host_executables.get(name);
        paths.retain(|path| old.is_some_and(|old| old.contains(path)));
        !paths.is_empty()
    });
    Some(rules).filter(|rules| *rules != Policy::default())
}

/// `record` with the `configure` the daemon keeps for its turn's end laid
/// over it, as the daemon lays it: `settings` key by key, the rest whole.
fn taken(record: &Value, pending: &serde_json::Map<String, Value>) -> Value {
    let mut taken = record.clone();
    for (key, value) in pending {
        match (key.as_str(), value) {
            ("settings", Value::Object(settings)) => {
                for (name, value) in settings {
                    taken["settings"][name] = value.clone();
                }
            }
            ("model", Value::String(model)) => {
                if let Some((provider, model)) = model.split_once('/') {
                    taken["provider"] = json!(provider);
                    taken["model"] = json!(model);
                }
            }
            // What `configure` declares, `inspect` reads as declared.
            ("declare", _) => taken["declared"] = value.clone(),
            _ => taken[key] = value.clone(),
        }
    }
    taken
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::LazyLock;

    /// An agent made keeps its place until its folders are set: a
    /// connection that ends first leaves it for the next one, which sets
    /// it, and only then is it let go.
    #[tokio::test]
    async fn an_agent_made_waits_for_its_folders_across_connections() {
        let made = Arc::new(Made::default());
        made.push("shop.fix");
        let gone = crate::tests::daemon_answering(|_| json!({})).await;
        gone.close().await;
        while !gone.is_closed() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        made.clone().read(gone).await;
        assert_eq!(made.bots.lock().unwrap().len(), 1, "kept for the next");
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let heard = asked.clone();
        let client = crate::tests::daemon_answering(move |request| {
            heard.lock().unwrap().push(request["op"].clone());
            match request["op"].as_str() {
                Some("inspect") => json!({"name": "shop.fix", "bot_id": 2}),
                _ => json!({}),
            }
        })
        .await;
        let reading = tokio::spawn(made.clone().read(client));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !made.bots.lock().unwrap().is_empty() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        reading.abort();
        assert!(made.bots.lock().unwrap().is_empty());
        assert!(asked.lock().unwrap().contains(&json!("configure")));
    }

    #[test]
    fn an_agent_that_makes_another_follows_it_but_a_side_chat_s_or_a_worker_s_maker() {
        let made = |kind: &str, bot: &str, data: Value| {
            maker(&json!({"event": kind, "bot": bot, "data": data}))
        };
        let by = json!({"created_by": "shop.fix"});
        assert_eq!(
            made("created", "shop.reader", by.clone()).as_deref(),
            Some("shop.fix")
        );
        assert_eq!(
            made("forked", "shop.fix-2", by.clone()).as_deref(),
            Some("shop.fix")
        );
        assert_eq!(
            made("created", "shop.wf-18097bfc-8dc30c0d0fb6", by.clone()),
            None
        );
        assert_eq!(
            made(
                "forked",
                "shop.side",
                json!({"created_by": "shop.fix", "expire_ms": 60_000})
            ),
            None
        );
        assert_eq!(made("created", "shop.lead", json!({})), None);
        assert_eq!(made("closed", "shop.reader", by), None);
        // A lead's is its own `tasks` follow; anyone else's hears only what
        // it made, and ends when it closes.
        let fix = crate::lookout::subs::Sub::maker("shop.fix");
        assert_eq!(
            (fix.tasks_of, fix.agents, fix.outlives_close),
            (vec!["shop.fix".to_owned()], vec![], false)
        );
        let lead = crate::lookout::subs::Sub::lead("shop.lead", "shop");
        assert_eq!(crate::lookout::subs::Sub::maker("shop.lead"), lead);
    }

    /// A close whose withdrawal was cut short, its event long past, is
    /// withdrawn at the next connect, the store's steps done before: once,
    /// its flag lowered, and a connect after writes nothing more.
    #[tokio::test]
    async fn a_connect_withdraws_what_a_missed_close_left_open() {
        let relates = Arc::new(std::sync::Mutex::new(Vec::new()));
        let heard = relates.clone();
        let flags = std::sync::Mutex::new(vec![(3, "c1")]);
        let client = crate::tests::daemon_answering(move |request| {
            match request["op"].as_str().unwrap_or_default() {
                "flagged" => {
                    let flagged: Vec<Value> = (flags.lock().unwrap().iter())
                        .map(|(node, call)| {
                            json!({"bot": "calc.fork", "node": node, "call_id": call,
                                "relation": {"by": {"from": {"turn": 1}}}})
                        })
                        .collect();
                    json!({"flagged": flagged, "next_after": null})
                }
                "relations" => json!({"relations": [], "next_before": null}),
                "inspect" => json!({"name": "calc.fork", "head": 9, "closed_ms": 1_000}),
                "relate" => {
                    flags.lock().unwrap().clear();
                    heard.lock().unwrap().push(request.clone());
                    json!({"relation": {}})
                }
                _ => json!({}),
            }
        })
        .await;
        let dir = std::env::temp_dir().join(crate::unique("settle-asks"));
        std::fs::create_dir_all(&dir).unwrap();
        let record = dir.join("state.sqlite.sonny-migrated");
        let steps = [
            crate::asks::RELATED.to_owned(),
            crate::asks::FLAGGED.to_owned(),
        ];
        crate::upgrade::add(&record, &steps);
        settle_asks(&client, &record, false).await;
        {
            let relates = relates.lock().unwrap();
            assert_eq!(relates.len(), 1, "{relates:?}");
            assert_eq!(relates[0]["target"]["call_id"], "c1");
            assert_eq!(relates[0]["lower"], crate::asks::FLAG);
        }
        settle_asks(&client, &record, false).await;
        assert_eq!(relates.lock().unwrap().len(), 1, "nothing more");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `[speeds]` and `[context_windows]` go to every agent as they
    /// change, for its next turn, and come off when the file drops them.
    #[test]
    fn an_agent_follows_the_config_s_speeds_and_windows() {
        static NONE: LazyLock<HashSet<i64>> = LazyLock::new(HashSet::new);
        let mut config = crate::config_file::Config::default();
        let agent = |settings: Value| {
            let mut settings = settings;
            settings["trailer"] = json!(["sender", "time"]);
            settings["steps_only"] = crate::exec::steps_only(&Default::default());
            json!({"provider": "openai", "model": "gpt-6.2-astra", "settings": settings,
                "declared": [{"name": "start_task", "answered_by": crate::served::TAG}]})
        };
        fn given(config: &crate::config_file::Config) -> Given<'_> {
            Given {
                config,
                prices: None,
                rules: None,
                live: &NONE,
            }
        }
        assert_eq!(configured(&agent(json!({})), &given(&config)), None);
        // As `inspect` gives a table none set.
        let unset = json!({"speeds": {}, "context_windows": {}});
        assert_eq!(configured(&agent(unset), &given(&config)), None);
        config.speeds.insert(
            "openai/gpt-6.2-*".into(),
            vec!["ultrafast".into(), "fast".into()],
        );
        config.context_windows.insert("openai/*".into(), 400_000);
        let sent = json!({"speeds": {"openai/gpt-6.2-*": ["fast", "ultrafast"]},
            "context_windows": {"openai/*": 400_000}});
        assert_eq!(
            configured(&agent(json!({})), &given(&config)).map(Value::Object),
            Some(json!({"settings": sent}))
        );
        // Once it has them, nothing; its own order is the daemon's.
        assert_eq!(configured(&agent(sent.clone()), &given(&config)), None);
        // One table changed, that one alone.
        config.context_windows.insert("openai/*".into(), 272_000);
        assert_eq!(
            configured(&agent(sent.clone()), &given(&config)).map(Value::Object),
            Some(json!({"settings": {"context_windows": {"openai/*": 272_000}}}))
        );
        // Dropped from the file, taken off.
        let config = crate::config_file::Config::default();
        assert_eq!(
            configured(&agent(sent), &given(&config)).map(Value::Object),
            Some(json!({"settings": {"speeds": null, "context_windows": null}}))
        );
    }

    /// The price sheet's long-context thresholds go to every agent as
    /// they change, and come off when the sheet drops them; a sheet that
    /// could not be read leaves each agent's as they are.
    #[test]
    fn an_agent_follows_the_price_sheet_s_long_context_thresholds() {
        static NONE: LazyLock<HashSet<i64>> = LazyLock::new(HashSet::new);
        let config = crate::config_file::Config::default();
        let agent = |settings: Value| {
            let mut settings = settings;
            settings["trailer"] = json!(["sender", "time"]);
            settings["steps_only"] = crate::exec::steps_only(&Default::default());
            json!({"provider": "bedrock", "model": "us.openai.gpt-6.1-sol", "settings": settings,
                "declared": [{"name": "start_task", "answered_by": crate::served::TAG}]})
        };
        let price = agent_client::config::Price {
            input: 1.0,
            cached: 1.0,
            cache_write: 1.0,
            cache_write_1h: 1.0,
            output: 1.0,
        };
        let sheet = vec![(
            "bedrock/*gpt-6.1-sol".to_owned(),
            agent_client::config::Prices {
                standard: price,
                fast: None,
                ultrafast: None,
                long: Some(agent_client::config::Long {
                    above: 272_000,
                    standard: price,
                    fast: None,
                    ultrafast: None,
                }),
            },
        )];
        fn given<'a>(
            config: &'a crate::config_file::Config,
            prices: Option<&'a [(String, agent_client::config::Prices)]>,
        ) -> Given<'a> {
            Given {
                config,
                prices,
                rules: None,
                live: &NONE,
            }
        }
        let sent = json!({"long_context": {"bedrock/*gpt-6.1-sol": 272_000}});
        assert_eq!(
            configured(&agent(json!({})), &given(&config, Some(sheet.as_slice())))
                .map(Value::Object),
            Some(json!({"settings": sent}))
        );
        assert_eq!(
            configured(
                &agent(sent.clone()),
                &given(&config, Some(sheet.as_slice()))
            ),
            None
        );
        // Unread, kept; dropped from the sheet, taken off.
        assert_eq!(
            configured(&agent(sent.clone()), &given(&config, None)),
            None
        );
        assert_eq!(
            configured(&agent(sent), &given(&config, Some(&[][..]))).map(Value::Object),
            Some(json!({"settings": {"long_context": null}}))
        );
    }

    #[test]
    fn an_agent_follows_what_config_gives_its_model() {
        let mut config = crate::config_file::Config::default();
        let (both, sender) = (json!(["sender", "time"]), json!(["sender"]));
        let agent = |fallback: Value, trailer: &Value| {
            json!({"provider": "anthropic", "model": "claude", "fallback": fallback,
                "settings": {"trailer": trailer,
                    "steps_only": crate::exec::steps_only(&Default::default())},
                "declared": [{"name": "start_task", "answered_by": crate::served::TAG}]})
        };
        fn given(config: &crate::config_file::Config) -> Given<'_> {
            static NONE: LazyLock<HashSet<i64>> = LazyLock::new(HashSet::new);
            Given {
                config,
                prices: None,
                rules: None,
                live: &NONE,
            }
        }
        // Sonny's agents name who sent each message and when.
        assert_eq!(
            configured(&agent(Value::Null, &both), &given(&config)),
            None
        );
        assert_eq!(
            configured(&agent(Value::Null, &sender), &given(&config)).map(Value::Object),
            Some(json!({"settings": {"trailer": both}}))
        );
        // The daemon gives the config's fallback, so the agent keeps none.
        config
            .fallbacks
            .insert("anthropic/claude".into(), "anthropic/other".into());
        config.trailer = Some(Vec::new());
        assert_eq!(
            configured(&agent(Value::Null, &both), &given(&config)).map(Value::Object),
            Some(json!({"settings": {"trailer": []}}))
        );
        assert_eq!(
            configured(&agent(Value::Null, &json!([])), &given(&config)),
            None
        );
        // One an older Sonny copied in goes, whatever the config says.
        assert_eq!(
            configured(
                &agent(json!("anthropic/other"), &json!([])),
                &given(&config)
            )
            .map(Value::Object),
            Some(json!({"fallback": null}))
        );
        let config = crate::config_file::Config::default();
        assert_eq!(
            configured(
                &agent(json!("anthropic/other"), &json!([])),
                &given(&config)
            )
            .map(Value::Object),
            Some(json!({"fallback": null, "settings": {"trailer": both}}))
        );
        // A change the daemon keeps for the turn's end counts as made: a
        // file that takes it back asks again, and one that matches it
        // asks nothing.
        let mut busy = agent(Value::Null, &both);
        busy["configure_pending"] = json!({"settings": {"trailer": ["time"]}});
        assert_eq!(
            configured(&busy, &given(&config)).map(Value::Object),
            Some(json!({"settings": {"trailer": both}}))
        );
        let mut config = crate::config_file::Config {
            agent: agent_client::config::Config {
                trailer: Some(vec!["time".into()]),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(configured(&busy, &given(&config)), None);
        // A hold reset kept for the turn's end, and then a hold of its own
        // in the file: the file's goes over the reset.
        let mut held = agent(Value::Null, &json!(["time"]));
        held["settings"]["hold_ms"] = json!(agent_client::HOLD_MS);
        held["configure_pending"] = json!({"settings": {"hold_ms": null}});
        config.hold_ms = Some(5);
        assert_eq!(
            configured(&held, &given(&config)).map(Value::Object),
            Some(json!({"settings": {"hold_ms": 5}}))
        );
        let mut config = crate::config_file::Config::default();
        // Code mode, on by default, keeps the agent's own tools for `exec`;
        // off, they are shown again.
        let mut direct = agent(Value::Null, &both);
        direct["settings"]["steps_only"] = Value::Null;
        assert_eq!(
            configured(&direct, &given(&config)).map(Value::Object),
            Some(json!({"settings": {"steps_only": crate::exec::steps_only(&config)}}))
        );
        config.sonny.code_mode = false;
        assert_eq!(
            configured(&agent(Value::Null, &both), &given(&config)).map(Value::Object),
            Some(json!({"settings": {"steps_only": []}}))
        );
        let config = crate::config_file::Config::default();
        // Another client's bot is its own.
        let mut other = agent(json!("x/y"), &sender);
        other["declared"] = json!([]);
        assert_eq!(configured(&other, &given(&config)), None);
    }

    #[test]
    fn an_agent_follows_the_rules_and_one_made_by_another_its_creators() {
        let config = crate::config_file::Config::default();
        let policy: agent_client::rules::Policy = serde_json::from_value(json!({
            "prefix_rules": [{"pattern": ["git", "push"], "decision": "prompt",
                "source": "default.rules:1"}]
        }))
        .unwrap();
        let live = HashSet::from([7]);
        let ruled = Given {
            config: &config,
            prices: None,
            rules: Some(&policy),
            live: &live,
        };
        let unruled = Given {
            config: &config,
            prices: None,
            rules: None,
            live: &live,
        };
        let agent = |rules: Value, creator: Value| {
            json!({"provider": "anthropic", "model": "claude", "fallback": null,
                "settings": {"rules": rules, "trailer": ["sender", "time"],
                    "steps_only": crate::exec::steps_only(&Default::default())},
                "created_by_id": creator,
                "declared": [{"name": "start_task", "answered_by": crate::served::TAG}]})
        };
        assert_eq!(
            configured(&agent(Value::Null, Value::Null), &ruled).map(Value::Object),
            Some(json!({"settings": {"rules": policy}}))
        );
        assert_eq!(configured(&agent(json!(policy), Value::Null), &ruled), None);
        // Taken out of the folder, they go from the agent too.
        assert_eq!(
            configured(&agent(json!(policy), Value::Null), &unruled).map(Value::Object),
            Some(json!({"settings": {"rules": null}}))
        );
        // One made by another takes its creator's, which the daemon keeps,
        // and once that creator is gone, Sonny's.
        assert_eq!(configured(&agent(Value::Null, json!(7)), &ruled), None);
        assert_eq!(
            configured(&agent(Value::Null, json!(8)), &ruled).map(Value::Object),
            Some(json!({"settings": {"rules": policy}}))
        );
        // The person's `allow` rules reach it only if its maker had them:
        // the rules that ask or refuse it takes, the ones that let a
        // command out of its sandbox only as it had them already.
        let allowing: agent_client::rules::Policy = serde_json::from_value(json!({
            "prefix_rules": [
                {"pattern": ["git", "push"], "decision": "prompt", "source": "default.rules:1"},
                {"pattern": ["cargo", "test"], "decision": "allow", "source": "default.rules:2"}
            ]
        }))
        .unwrap();
        let allowed = Given {
            rules: Some(&allowing),
            ..ruled
        };
        assert_eq!(
            configured(&agent(Value::Null, json!(8)), &allowed).map(Value::Object),
            Some(json!({"settings": {"rules": policy}}))
        );
        assert_eq!(
            configured(&agent(json!(allowing), json!(8)), &allowed),
            None
        );
        // A root agent is the person's own, and takes them all.
        assert_eq!(
            configured(&agent(Value::Null, Value::Null), &allowed).map(Value::Object),
            Some(json!({"settings": {"rules": allowing}}))
        );
        // A program path the person pins since lets none of its maker's
        // `allow` rules out by it; one it had pinned still does.
        let pinning: agent_client::rules::Policy = serde_json::from_value(json!({
            "prefix_rules": [{"pattern": ["cargo", "test"], "decision": "allow"}],
            "host_executables": {"cargo": ["/opt/bin/cargo", "/usr/bin/cargo"]}
        }))
        .unwrap();
        let pinned = Given {
            rules: Some(&pinning),
            ..ruled
        };
        let had = json!({
            "prefix_rules": [{"pattern": ["cargo", "test"], "decision": "allow"}],
            "host_executables": {"cargo": ["/usr/bin/cargo"]}
        });
        assert_eq!(configured(&agent(had, json!(8)), &pinned), None);
        let unpinned = json!({
            "prefix_rules": [{"pattern": ["cargo", "test"], "decision": "allow"}]
        });
        assert_eq!(configured(&agent(unpinned, json!(8)), &pinned), None);
    }

    #[test]
    fn the_host_starts_where_it_stopped_or_else_where_the_lookout_did() {
        let dir = std::env::temp_dir().join(format!("tool-host-cursor-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("state.sqlite");
        assert_eq!(saved(&store), 0);
        std::fs::write(beside(&store, ".lookout.cursor"), "40 12").unwrap();
        assert_eq!(saved(&store), 40);
        save(&store, 90);
        assert_eq!(saved(&store), 90);
        // Saved only when it moved.
        let mut kept = 90;
        std::fs::remove_file(beside(&store, &format!(".{NAME}.cursor"))).unwrap();
        keep(&store, 90, &mut kept);
        assert_eq!(saved(&store), 40);
        keep(&store, 95, &mut kept);
        assert_eq!((saved(&store), kept), (95, 95));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
