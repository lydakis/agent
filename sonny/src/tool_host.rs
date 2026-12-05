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
use crate::served::{Role, Server};

/// What the daemon and this companion call it.
pub const NAME: &str = "tool-host";

const USAGE: &str = "usage: sonny tool-host [--store PATH] [--socket PATH]";

/// How long the daemon may be gone before the host is too: the client
/// that starts the next daemon starts its host.
const GONE_AFTER: Duration = Duration::from_secs(30);

/// The events that tell the host a call waits, that a turn whose calls
/// it runs ended, or that a turn started, whose task's worktree it makes
/// again if it was removed. The calls themselves it reads from the daemon.
const KINDS: [&str; 5] = [
    "accepted",
    "tool_started",
    "turn_finished",
    "call_lifted",
    "lifted_ended",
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
    let mut started = true;
    let mut gone: Option<Instant> = None;
    loop {
        if let Ok((client, mut events)) = Client::connect(&socket).await {
            gone = None;
            server.connected(&client);
            // For as long as this connection lasts. Every bot's tools only
            // once a host: a connection dropped and made again changes none.
            let following =
                tokio::spawn(follow_config(client.clone(), std::mem::take(&mut started)));
            let follow = json!({"bot": "*", "after": cursor, "kinds": KINDS});
            match client.request("follow", follow).await {
                Ok(_) => {
                    let mut tick = tokio::time::interval(SAVE_EVERY);
                    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    loop {
                        tokio::select! {
                            event = events.recv() => {
                                let Some(event) = event else { break };
                                server.event(&event);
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

/// How long an agent found at work waits to be asked again for this
/// build's tools, and how many times in all it is asked: each minute, for
/// an hour.
const REFRESH_AGAIN: Duration = Duration::from_secs(60);
const REFRESH_ROUNDS: usize = 60;

/// What the daemon says of `bot`, as listed; none when it says nothing.
async fn inspect(client: &Client, bot: &Value) -> Option<Value> {
    let mut record = client
        .request(
            "inspect",
            json!({"bot": bot["name"], "bot_id": bot["bot_id"]}),
        )
        .await
        .ok()?;
    record["name"] = bot["name"].clone();
    record["bot_id"] = bot["bot_id"].clone();
    Some(record)
}

/// The bots `bots` lists, by name: the maker of a bot one lists, to find
/// its lead as [`crate::declared::lead_by`] does.
type Listed = std::collections::HashMap<String, Value>;

fn listed(bots: &[Value]) -> Listed {
    (bots.iter())
        .filter_map(|bot| Some((bot["name"].as_str()?.to_owned(), bot.clone())))
        .collect()
}

/// What came of bringing one agent up to Sonny's tools, or to what the
/// config gives it.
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
    read: usize,
    refreshed: usize,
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

/// Bring the agent `record` describes, listed as `bot`, up to this build's
/// tools, `built`, when Sonny declared on it, as opening its window would,
/// so one no one opens after an upgrade, such as a task out of sight, gets
/// a tool added since; its lead is found among those `listed`.
async fn refresh(
    client: &Client,
    bot: &Value,
    record: &Value,
    listed: &Listed,
    built: &crate::declared::Built,
) -> Done {
    let maker = |at: &Value| listed.get(at["created_by"].as_str()?).cloned();
    let fields = match crate::declared::refresh(record, &maker, built) {
        Ok(Some(fields)) => fields,
        Ok(None) => return Done::Had,
        // Said, not skipped in silence: the agent goes on without the
        // tools added since.
        Err(why) => {
            say(
                json!({"event": "tools_refresh_failed", "bot": bot["name"], "error": "tools_too_large", "why": why}),
            );
            return Done::Failed;
        }
    };
    match client.request("configure", Value::Object(fields)).await {
        Ok(_) => {
            say(json!({"event": "tools_refreshed", "bot": bot["name"]}));
            Done::Configured
        }
        Err(error) if error.code == "bot_busy" => Done::Busy,
        Err(error) => {
            say(json!({"event": "tools_refresh_failed", "bot": bot["name"], "error": error.code}));
            Done::Failed
        }
    }
}

/// Ask the agents found at work for this build's tools again each minute,
/// for the rest of the hour: Sonny's tools built again each round, once
/// for all of them.
async fn refresh_again(client: Arc<Client>, mut busy: Vec<Value>, listed: Listed) {
    for _ in 1..REFRESH_ROUNDS {
        if busy.is_empty() {
            return;
        }
        tokio::time::sleep(REFRESH_AGAIN).await;
        let built = crate::declared::Built::default();
        let mut left = Vec::new();
        for bot in busy {
            if let Some(record) = inspect(&client, &bot).await
                && refresh(&client, &bot, &record, &listed, &built).await == Done::Busy
            {
                left.push(bot);
            }
        }
        busy = left;
    }
}

/// How often the host looks at `config.toml`, and asks a busy agent
/// again: an agent takes a change at the first idle point after, and the
/// command rules at its next round.
const CONFIG_EVERY: Duration = Duration::from_secs(5);

/// Keep Sonny's agents on what `config.toml` gives an agent when it is
/// made: each model's fallback, the tiers and context windows models
/// have, the price sheet's long-context thresholds, and whether senders
/// are named, and on the command rules in `~/.agent/rules`. Read at first
/// and whenever any of them changes. The daemon takes the rules alone from an agent at work, for
/// its next round; the rest it is asked again until it is idle, since
/// `configure` otherwise waits for the turn to end.
///
/// With `tools`, and whenever Sonny's tools come out otherwise than the
/// last pass built them (what linked machines lend, code mode, an MCP
/// server's tools), every agent is brought up to them too, on the same
/// read of it: one `inspect` an agent for both. A file rewritten to say
/// what its agents' tools don't show starts none.
async fn follow_config(client: Arc<Client>, tools: bool) {
    let stamp = |path: Option<PathBuf>| {
        let found = path.and_then(|path| std::fs::metadata(path).ok());
        found.map(|found| (found.len(), found.modified().ok()))
    };
    // The price sheet the config read last names, whose change is the
    // config's too: its thresholds go to every agent.
    let mut sheet: Option<PathBuf> = None;
    let mut seen = None;
    let mut waiting: Vec<Value> = Vec::new();
    let mut live = std::collections::HashSet::new();
    let mut tools = tools;
    // Sonny's tools as every agent was last brought up to them, in the
    // role that has them all, as any other role's differ from them only
    // by role; built again to compare whenever a file they are built from
    // changes.
    let mut declared = crate::declared::tools(Role::ALL);
    let mut read = inputs();
    loop {
        let now_read = inputs();
        if now_read != read {
            read = now_read;
            let now_declared = crate::declared::tools(Role::ALL);
            if now_declared != declared {
                declared = now_declared;
                tools = true;
            }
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
        let passing = changed || tools;
        if passing {
            waiting = crate::lookout::all_bots(&client).await;
            live = (waiting.iter())
                .filter_map(|bot| bot["bot_id"].as_i64())
                .collect();
        }
        let bots = waiting.len();
        if !waiting.is_empty() {
            let config = agent_client::config::load();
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
            let given = config.as_ref().ok().map(|config| Given {
                config,
                prices: prices.as_deref(),
                rules: rules.as_ref(),
                live: &live,
            });
            // Built once for every agent of the pass, from what was read
            // above: a change since starts the next.
            let built = tools.then(|| crate::declared::Built::with_all(declared.clone()));
            let mut busy = Vec::new();
            let listed = match tools {
                true => listed(&waiting),
                false => Listed::new(),
            };
            let mut tally = Tally::default();
            waiting = match (&given, &built) {
                (None, None) => Vec::new(),
                _ => {
                    let refreshing = (built.as_ref()).map(|built| Refreshing {
                        busy: &mut busy,
                        listed: &listed,
                        built,
                    });
                    apply_config(&client, given.as_ref(), waiting, refreshing, &mut tally).await
                }
            };
            if passing {
                say(
                    json!({"event": "pass", "tools": tools, "config": changed, "bots": bots,
                    "read": tally.read, "refreshed": tally.refreshed,
                    "configured": tally.configured, "busy": tally.busy, "failed": tally.failed,
                    "ms": started.elapsed().as_millis() as u64}),
                );
            }
            if !busy.is_empty() {
                tokio::spawn(refresh_again(client.clone(), busy, listed));
            }
        }
        tools = false;
        tokio::time::sleep(CONFIG_EVERY).await;
    }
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
    config: &'a agent_client::config::Config,
    /// The price sheet, as read with `config`; none when it could not be,
    /// so each agent keeps the thresholds it has.
    prices: Option<&'a [(String, agent_client::config::Prices)]>,
    rules: Option<&'a agent_client::rules::Policy>,
    /// The bots there are, by id: one whose creator is among them goes by
    /// that creator's rules.
    live: &'a std::collections::HashSet<i64>,
}

/// A pass's bringing every agent up to Sonny's tools, `built` once for
/// all: the agents found at work go in `busy`, and each one's lead is
/// found among those `listed`.
struct Refreshing<'a> {
    busy: &'a mut Vec<Value>,
    listed: &'a Listed,
    built: &'a crate::declared::Built,
}

/// Read each of `bots` once, and configure each that `given` would make
/// otherwise and, with `tools`, each this build's tools would; those at
/// work, to ask again: the config's returned, the tools' put in `tools`.
/// What came of each goes in `tally`. The next agent is read while this
/// one's `configure`s are out, and both go out at once, as two passes
/// apart kept two requests out.
async fn apply_config(
    client: &Client,
    given: Option<&Given<'_>>,
    bots: Vec<Value>,
    mut tools: Option<Refreshing<'_>>,
    tally: &mut Tally,
) -> Vec<Value> {
    let mut busy = Vec::new();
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
        let refreshing = tools.as_ref().map(|tools| (tools.listed, tools.built));
        let ((refreshed, applied), after) = tokio::join!(
            async {
                let Some(record) = &record else {
                    return (Done::Had, Done::Had);
                };
                tokio::join!(
                    async {
                        match refreshing {
                            Some((listed, built)) => {
                                refresh(client, &bot, record, listed, built).await
                            }
                            None => Done::Had,
                        }
                    },
                    async {
                        match given {
                            Some(given) => apply(client, given, &bot, record).await,
                            None => Done::Had,
                        }
                    },
                )
            },
            async {
                match &next {
                    Some(next) => inspect(client, next).await,
                    None => None,
                }
            },
        );
        tally.read += usize::from(record.is_some());
        tally.add(refreshed, |tally| &mut tally.refreshed);
        tally.add(applied, |tally| &mut tally.configured);
        read = next.map(|next| (next, after));
        if refreshed == Done::Busy
            && let Some(tools) = tools.as_mut()
        {
            tools.busy.push(bot.clone());
        }
        if applied == Done::Busy {
            busy.push(bot);
        }
    }
    busy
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
/// while that creator is there.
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

    /// `[speeds]` and `[context_windows]` go to every agent as they
    /// change, for its next turn, and come off when the file drops them.
    #[test]
    fn an_agent_follows_the_config_s_speeds_and_windows() {
        static NONE: LazyLock<HashSet<i64>> = LazyLock::new(HashSet::new);
        let mut config = agent_client::config::Config::default();
        let agent = |settings: Value| {
            let mut settings = settings;
            settings["trailer"] = json!(["sender", "time"]);
            settings["steps_only"] = json!(["*"]);
            json!({"provider": "openai", "model": "gpt-6.2-astra", "settings": settings,
                "declared": [{"name": "start_task", "answered_by": crate::served::TAG}]})
        };
        fn given(config: &agent_client::config::Config) -> Given<'_> {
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
        let config = agent_client::config::Config::default();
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
        let config = agent_client::config::Config::default();
        let agent = |settings: Value| {
            let mut settings = settings;
            settings["trailer"] = json!(["sender", "time"]);
            settings["steps_only"] = json!(["*"]);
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
            config: &'a agent_client::config::Config,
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
        let mut config = agent_client::config::Config::default();
        let (both, sender) = (json!(["sender", "time"]), json!(["sender"]));
        let agent = |fallback: Value, trailer: &Value| {
            json!({"provider": "anthropic", "model": "claude", "fallback": fallback,
                "settings": {"trailer": trailer, "steps_only": ["*"]},
                "declared": [{"name": "start_task", "answered_by": crate::served::TAG}]})
        };
        fn given(config: &agent_client::config::Config) -> Given<'_> {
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
        let config = agent_client::config::Config::default();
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
        let mut config = agent_client::config::Config {
            trailer: Some(vec!["time".into()]),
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
        let mut config = agent_client::config::Config::default();
        // Code mode, on by default, keeps the agent's own tools for `exec`;
        // off, they are shown again.
        let mut direct = agent(Value::Null, &both);
        direct["settings"]["steps_only"] = Value::Null;
        assert_eq!(
            configured(&direct, &given(&config)).map(Value::Object),
            Some(json!({"settings": {"steps_only": ["*"]}}))
        );
        config.sonny.code_mode = false;
        assert_eq!(
            configured(&agent(Value::Null, &both), &given(&config)).map(Value::Object),
            Some(json!({"settings": {"steps_only": []}}))
        );
        let config = agent_client::config::Config::default();
        // Another client's bot is its own.
        let mut other = agent(json!("x/y"), &sender);
        other["declared"] = json!([]);
        assert_eq!(configured(&other, &given(&config)), None);
    }

    #[test]
    fn an_agent_follows_the_rules_and_one_made_by_another_its_creators() {
        let config = agent_client::config::Config::default();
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
                "settings": {"rules": rules, "trailer": ["sender", "time"], "steps_only": ["*"]},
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
