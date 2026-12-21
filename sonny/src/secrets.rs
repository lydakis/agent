//! Secrets the person gives an agent without its conversation holding
//! them, as T3 Code's `request_secret` with its `file` delivery: the
//! agent calls [`TOOL`], Sonny shows a card where the person types the
//! value hidden, and saves it to a file of the person's alone. The agent
//! hears where it went, or that they declined, as their next message; the
//! value never goes to the daemon, so no history, log or store holds it.
//!
//! As they save, the person chooses who reads it ([`Scope`]): the agent
//! that asked, whose secrets go when it is closed ([`forget`]), or every
//! agent in its project, whose stay until the person removes them
//! ([`remove`]). Each is kept in its own folder under [`root`], which the
//! daemon keeps from every agent's sandbox; each agent reads its own
//! folder and its project's again by its `readable` setting
//! ([`let_read`]). A new request with the same label replaces what an
//! earlier one saved there.
use ratatui::{
    style::{Color, Stylize},
    text::{Line, Span},
};
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use unicode_width::UnicodeWidthStr;

/// The name of the tool an agent asks with.
pub const TOOL: &str = "request_secret";
/// The kind of the relation the person's answer carries about the call:
/// its body says whether they saved or declined ([`Outcome`]).
pub const ANSWERED: &str = "secret";
/// The kind of the relation a request's call carries as it is shown,
/// raising [`FLAG`].
pub const ASKED: &str = "secret_asked";
/// The flag a request's call carries while it waits on the person:
/// raised as it is shown, lowered by the answer, so a window finds those
/// waiting however far back they were asked ([`waiting`]).
pub const FLAG: &str = "sonny.secret";
/// The most values one card asks for, as T3 Code's.
const FIELDS: usize = 8;
/// The file in a secrets folder that keeps each secret's label by its
/// name, for [`saved`].
const LABELS: &str = ".labels";

/// What an agent asked for.
#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    /// The call that asked, as [`id`] names it.
    pub id: String,
    /// The card's title, which names the file.
    pub label: String,
    /// What it is for and where to get it, as the agent wrote it.
    pub reason: String,
    /// The page where the person gets it, http or https.
    pub url: Option<String>,
    /// Several values in one card, a file each; none for one value.
    pub fields: Vec<Field>,
}

/// One of several values a card asks for.
#[derive(Clone, Debug, PartialEq)]
pub struct Field {
    /// Its file's name.
    pub name: String,
    /// What the person types there.
    pub label: String,
}

/// Who reads a secret: the agent that asked, or every agent in its
/// project.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Scope {
    #[default]
    Agent,
    Project,
}

impl Scope {
    /// The other one, as `tab` turns to it.
    pub fn other(self) -> Self {
        match self {
            Scope::Agent => Scope::Project,
            Scope::Project => Scope::Agent,
        }
    }
}

/// What the person did with a card.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Outcome {
    Saved(Scope),
    Declined,
}

/// A request's identity, `secret:TURN/CALL`, as an ask's is
/// ([`crate::asks::id`]).
pub fn id(turn: i64, call: &str) -> String {
    format!("secret:{turn}/{call}")
}

/// The turn and call request `id` names, as [`id`] wrote it.
pub fn named(id: &str) -> Option<(i64, &str)> {
    let (turn, call) = id.strip_prefix("secret:")?.split_once('/')?;
    (!call.is_empty()).then_some((turn.parse().ok()?, call))
}

/// The tool as Sonny declares it on an agent, answered by its tool host.
pub fn tool() -> Value {
    json!({
        "name": TOOL,
        "description": "Ask the person for a value only they have, such as an API key, a password \
            or a webhook secret, in a card where they type it hidden. Sonny saves it to a file \
            only this machine's user can read, which your commands can read, and your \
            conversation keeps only where it went. Their answer comes as their next message: \
            the file, or a file for each field, or that they declined. A request with the same \
            label replaces the file an earlier one saved.",
        "parameters": {
            "type": "object",
            "properties": {
                "label": {"type": "string",
                    "description": "The card's title, such as \"Payments test key\", which names the file."},
                "reason": {"type": "string",
                    "description": "What it is for and where to get it, shown as you write it."},
                "url": {"type": "string",
                    "description": "The page where they get or set it up, http or https, shown as the full address."},
                "fields": {"type": "array", "minItems": 1, "maxItems": FIELDS,
                    "description": "Several values in one card, such as a user and a password.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": {"type": "string", "pattern": "^[A-Za-z][A-Za-z0-9_]{0,31}$",
                                "description": "Its file's name."},
                            "label": {"type": "string", "description": "What they type there."}
                        },
                        "required": ["name", "label"],
                        "additionalProperties": false
                    }}
            },
            "required": ["label", "reason"],
            "additionalProperties": false
        },
        "answered_by": crate::served::TAG
    })
}

/// The request a call with `arguments` made, as request `id`, or what is
/// wrong with it.
pub fn call(id: &str, arguments: &Value) -> Result<Request, String> {
    let text = |value: &Value| value.as_str().map(str::trim).unwrap_or_default().to_owned();
    let label = text(&arguments["label"]);
    if name(&label).is_empty() {
        return Err("invalid_arguments: label, with a letter or a digit".into());
    }
    let reason = text(&arguments["reason"]);
    if reason.is_empty() {
        return Err("invalid_arguments: what it is for, in reason".into());
    }
    let web =
        |url: &str| url::Url::parse(url).is_ok_and(|url| ["http", "https"].contains(&url.scheme()));
    let url = match arguments["url"].as_str().map(str::trim) {
        None if arguments["url"].is_null() => None,
        Some(url) if web(url) => Some(url.to_owned()),
        _ => return Err("invalid_arguments: url is an http or https address".into()),
    };
    let mut fields: Vec<Field> = Vec::new();
    for field in arguments["fields"].as_array().into_iter().flatten() {
        let (name, label) = (text(&field["name"]), text(&field["label"]));
        let named = (name.len() <= 32)
            && name.starts_with(|c: char| c.is_ascii_alphabetic())
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !named || label.is_empty() || fields.iter().any(|f| f.name == name) {
            return Err(
                "invalid_arguments: each field has its own name, a letter then letters, digits \
                 or _, and a label"
                    .into(),
            );
        }
        fields.push(Field { name, label });
    }
    if fields.len() > FIELDS {
        return Err(format!("invalid_arguments: at most {FIELDS} fields"));
    }
    Ok(Request {
        id: id.to_owned(),
        label,
        reason,
        url,
        fields,
    })
}

/// The tool host's answer to a call: the request is checked and shown;
/// the person's answer comes later, as their message.
pub fn served(arguments: &Value, turn: i64, call: &str) -> Result<String, String> {
    let request = self::call(&id(turn, call), arguments)?;
    Ok(json!({"id": request.id,
        "next": "Shown to the person. Their answer comes as their next message."})
    .to_string())
}

/// The file or folder a request labeled `label` saves to: its letters and
/// digits, lowercased, the rest one `-` between them. Empty when it has
/// none.
pub fn name(label: &str) -> String {
    let lower = label.to_ascii_lowercase();
    let words: Vec<&str> = (lower.split(|c: char| !c.is_ascii_alphanumeric()))
        .filter(|word| !word.is_empty())
        .collect();
    let mut name = words.join("-");
    name.truncate(64);
    name.trim_end_matches('-').to_owned()
}

/// Where secrets are kept: `~/.agent/sonny/secrets`, kept from agents
/// ([`agent_client::hidden`]).
pub fn root() -> Option<PathBuf> {
    agent_client::config::secrets()
}

/// The upgrade step that has every open agent made before this build read
/// its own secrets and its project's ([`let_all_read`]), once a store.
pub const READABLE: &str = "secrets-readable";

/// The folders under `root` the agent `bot` reads, as its `readable`
/// setting names them: its own, and its project's when it is one of the
/// project's ([`of_project`]).
pub fn readable(root: &Path, bot: &str, of_project: bool) -> Vec<String> {
    let scopes: &[Scope] = match of_project {
        true => &[Scope::Agent, Scope::Project],
        false => &[Scope::Agent],
    };
    (scopes.iter())
        .filter_map(|&scope| place(root, bot, scope))
        .map(|dir| dir.to_string_lossy().into_owned())
        .collect()
}

/// Give `bot` its `readable` setting ([`readable`]), as it is made: one
/// made by another reads none of its maker's, and an agent's folder left
/// by one before it of the same name is removed first ([`stale`]).
/// Whether it came through.
pub async fn let_read(client: &agent_client::Client, bot: &str) -> bool {
    let Some(root) = root() else {
        return true;
    };
    match client.request("inspect", json!({"bot": bot})).await {
        Ok(record) => read_as(client, &root, bot, record).await,
        Err(error) => error.code == "bot_not_found",
    }
}

/// [`let_read`], for the agent `record` describes, as the daemon lists or
/// inspects it.
async fn read_as(client: &agent_client::Client, root: &Path, bot: &str, record: Value) -> bool {
    let (dir, id) = (place(root, bot, Scope::Agent), record["bot_id"].as_i64());
    let store = client.identity().unwrap_or_default();
    if let Some(dir) = dir.filter(|dir| stale(dir, store, id)) {
        let _ = tokio::task::spawn_blocking(move || remove_path(&dir)).await;
    }
    let of_project = of_project(client, record, &crate::served::project_of(bot)).await;
    let settings = json!({"readable": readable(root, bot, of_project)});
    match client
        .request("configure", json!({"bot": bot, "settings": settings}))
        .await
    {
        Ok(_) => true,
        Err(error) => error.code == "bot_not_found",
    }
}

/// Whether the agent `record` describes is one of `project`'s: the first
/// of its makers, the one a person made, is of that project by its name.
/// Its name alone says nothing, as an agent names the ones it makes.
async fn of_project(client: &agent_client::Client, mut record: Value, project: &str) -> bool {
    loop {
        let (Some(maker), Some(id)) = (
            record["created_by"].as_str(),
            record["created_by_id"].as_i64(),
        ) else {
            let name = record["name"].as_str().unwrap_or_default();
            return crate::served::project_of(name) == project;
        };
        record = match client.request("inspect", json!({"bot": maker})).await {
            Ok(maker) if maker["bot_id"].as_i64() == Some(id) => maker,
            _ => return false,
        };
    }
}

/// The file in an agent's folder naming the agent it is for: its
/// daemon's store, by identity, on one line, and its id there on the next.
const OWNER: &str = ".owner";

/// The id of the agent the folder `dir` is for, as `store` has it: none
/// for a folder that names no agent, and for one of another store's
/// agents, `Err`, as only its own daemon's host may judge it gone.
fn owner(dir: &Path, store: &str) -> Result<Option<i64>, ()> {
    let Ok(text) = std::fs::read_to_string(dir.join(OWNER)) else {
        return Ok(None);
    };
    match text.split_once('\n') {
        Some((of, id)) if of == store => Ok(id.trim().parse().ok()),
        _ => Err(()),
    }
}

/// Whether the agent folder `dir` is there for another agent of `store`
/// than the one with id `id`: one gone before it of the same name.
fn stale(dir: &Path, store: &str, id: Option<i64>) -> bool {
    dir.exists() && owner(dir, store).is_ok_and(|owner| owner != id)
}

/// The agent folder `dir` made for the agent of `store` with id `id`, and
/// what one before it of the same name kept there removed.
fn own(dir: &Path, store: &str, id: i64) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    if stale(dir, store, Some(id)) {
        remove_path(dir)?;
    }
    made(dir)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(dir.join(OWNER))?;
    file.write_all(format!("{store}\n{id}").as_bytes())
}

/// [`let_read`] for every open agent, a page of the daemon's listing at a
/// time. Whether every page came and every agent was given it.
pub async fn let_all_read(client: &agent_client::Client) -> bool {
    let Some(root) = root() else {
        return true;
    };
    let mut pages = crate::tool_host::Pages::filtered(json!({"open": true}));
    let mut whole = true;
    loop {
        match pages.next(client, None).await {
            // Each as its row lists it: no agent is read again.
            Ok(Some(rows)) => {
                for row in rows {
                    if let Some(name) = row["name"].as_str().map(str::to_owned) {
                        whole &= read_as(client, &root, &name, row).await;
                    }
                }
            }
            Ok(None) => return whole,
            Err(()) => return false,
        }
    }
}

/// The folder under `root` holding what `scope` lets read, for the agent
/// `bot`: `agents/BOT`, or `projects/PROJECT` for its project. None for a
/// name that is not one folder's.
pub fn place(root: &Path, bot: &str, scope: Scope) -> Option<PathBuf> {
    let (kind, name) = match scope {
        Scope::Agent => ("agents", bot.to_owned()),
        Scope::Project => ("projects", crate::served::project_of(bot)),
    };
    let one = !name.is_empty() && !name.contains('/') && !name.bytes().all(|b| b == b'.');
    one.then(|| root.join(kind).join(name))
}

/// Save `values`, one for each of `request`'s fields or the one value, in
/// the folder `dir` ([`place`]): a file of the person's alone, or a
/// folder of files, one a field, in place of what an earlier request with
/// the same label saved. Each is written whole beside it first, then
/// moved in, so a command never reads half of one. The paths, in the
/// order of the values.
pub fn save(dir: &Path, request: &Request, values: &[String]) -> std::io::Result<Vec<PathBuf>> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let wanted = request.fields.len().max(1);
    if values.len() != wanted || values.iter().any(String::is_empty) {
        return Err(std::io::Error::other(format!("{wanted} values to save")));
    }
    made(dir)?;
    let name = name(&request.label);
    let partial = dir.join(format!(".{name}.{}", std::process::id()));
    remove_path(&partial)?;
    let write = |path: &Path, value: &str| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(value.as_bytes())?;
        file.sync_all()
    };
    let at = dir.join(&name);
    let paths = match request.fields.is_empty() {
        true => {
            write(&partial, &values[0])?;
            vec![at.clone()]
        }
        false => {
            std::fs::DirBuilder::new().mode(0o700).create(&partial)?;
            for (field, value) in request.fields.iter().zip(values) {
                write(&partial.join(&field.name), value)?;
            }
            (request.fields.iter())
                .map(|field| at.join(&field.name))
                .collect()
        }
    };
    // A folder takes no other's place, so what was there goes first.
    remove_path(&at)?;
    std::fs::rename(&partial, &at)?;
    let mut labels = labels(dir);
    labels.insert(name, Value::from(request.label.clone()));
    write_labels(dir, &labels)?;
    Ok(paths)
}

/// `dir` made for the person alone, as are the folders made above it. One
/// that is no folder of its own, such as a link to another, is refused: a
/// save replaces what is in it.
fn made(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    if !std::fs::symlink_metadata(dir)?.is_dir() {
        return Err(std::io::Error::other(format!(
            "{} is not a folder",
            dir.display()
        )));
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

/// The labels of the secrets in `dir`, by name.
fn labels(dir: &Path) -> serde_json::Map<String, Value> {
    (std::fs::read(dir.join(LABELS)).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// `labels` kept in `dir`, written whole beside it first.
fn write_labels(dir: &Path, labels: &serde_json::Map<String, Value>) -> std::io::Result<()> {
    let partial = dir.join(format!("{LABELS}.{}", std::process::id()));
    std::fs::write(&partial, Value::Object(labels.clone()).to_string())?;
    std::fs::rename(&partial, dir.join(LABELS))
}

/// Take away `path`, a file, a link or a folder with what is in it, if
/// there is one.
fn remove_path(path: &Path) -> std::io::Result<()> {
    let removed = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) => Err(e),
    };
    match removed {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

/// A saved secret: who reads it, an agent or a project, by name; its own
/// name and label; how many fields one saved as a folder has; and when it
/// was saved.
#[derive(Clone, Debug, PartialEq)]
pub struct Saved {
    pub scope: Scope,
    pub owner: String,
    pub name: String,
    pub label: String,
    pub fields: usize,
    pub at: Option<std::time::SystemTime>,
}

/// The folders' entries that are not a partial save or the labels.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = (std::fs::read_dir(dir).into_iter().flatten().flatten())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.'))
        .collect();
    names.sort();
    names
}

/// The secrets saved under `root`, a project's, then an agent's, each by
/// name.
pub fn saved(root: &Path) -> Vec<Saved> {
    let mut all = Vec::new();
    for (scope, kind) in [(Scope::Project, "projects"), (Scope::Agent, "agents")] {
        for owner in names(&root.join(kind)) {
            let dir = root.join(kind).join(&owner);
            let labels = labels(&dir);
            for name in names(&dir) {
                let meta = std::fs::symlink_metadata(dir.join(&name)).ok();
                all.push(Saved {
                    scope,
                    owner: owner.clone(),
                    label: (labels.get(&name).and_then(Value::as_str))
                        .unwrap_or(&name)
                        .to_owned(),
                    fields: match meta.as_ref().is_some_and(|meta| meta.is_dir()) {
                        true => names(&dir.join(&name)).len(),
                        false => 0,
                    },
                    at: meta.and_then(|meta| meta.modified().ok()),
                    name,
                });
            }
        }
    }
    all
}

/// Remove `secret`, as [`saved`] lists it, from under `root`.
pub fn remove(root: &Path, secret: &Saved) -> std::io::Result<()> {
    let kind = match secret.scope {
        Scope::Agent => "agents",
        Scope::Project => "projects",
    };
    let dir = root.join(kind).join(&secret.owner);
    remove_path(&dir.join(&secret.name))?;
    let mut labels = labels(&dir);
    if labels.remove(&secret.name).is_some() {
        write_labels(&dir, &labels)?;
    }
    Ok(())
}

/// The secrets of the agent `bot` alone, removed once it is closed: its
/// project's stay.
pub fn forget(root: &Path, bot: &str) -> std::io::Result<()> {
    match place(root, bot, Scope::Agent) {
        Some(dir) => remove_path(&dir),
        None => Ok(()),
    }
}

/// The agents with secrets of their own under `root`, as [`forget`]
/// takes them.
pub fn agents(root: &Path) -> Vec<String> {
    names(&root.join("agents"))
}

/// [`forget`] for `bot`, as the tool host hears it was closed or
/// deleted, unless it is open again by now: the same agent, not another
/// made since with its name ([`stale`]). Nothing is asked of the daemon
/// for one with no secrets of its own, and nothing is done with those of
/// another store's agent, which its own daemon's host judges.
pub async fn forget_closed(client: &agent_client::Client, bot: &str) {
    let Some(root) = root() else {
        return;
    };
    if !agents(&root).iter().any(|own| own == bot) {
        return;
    }
    let dir = root.join("agents").join(bot);
    let store = client.identity().unwrap_or_default();
    if owner(&dir, store).is_err() {
        return;
    }
    match client.request("inspect", json!({"bot": bot})).await {
        Ok(record)
            if record["closed_ms"].is_null() && !stale(&dir, store, record["bot_id"].as_i64()) =>
        {
            return;
        }
        Ok(_) => {}
        Err(error) if error.code == "bot_not_found" => {}
        Err(_) => return,
    }
    let bot = bot.to_owned();
    let _ = tokio::task::spawn_blocking(move || forget(&root, &bot)).await;
}

/// [`forget_closed`] for every agent with secrets of its own: at each
/// connect of the tool host, for a close it missed.
pub async fn forget_all_closed(client: &agent_client::Client) {
    for bot in root().map(|root| agents(&root)).unwrap_or_default() {
        forget_closed(client, &bot).await;
    }
}

/// The person's message answering `request`: where its values went, or
/// that they declined.
pub fn answer(request: &Request, saved: Option<&[PathBuf]>) -> String {
    let what = match saved {
        Some(paths) => {
            let paths: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
            format!("saved to {}", paths.join(", "))
        }
        None => "declined".to_owned(),
    };
    format!("You asked for {} ({}): {what}.", request.label, request.id)
}

/// The relation the person's answer carries about the call at `node`
/// that asked `request`.
pub fn relation(request: &Request, node: i64, outcome: Outcome) -> Value {
    let call = request.id.split_once('/').map_or("", |(_, call)| call);
    let body = match outcome {
        Outcome::Saved(Scope::Agent) => json!({"outcome": "saved", "for": "agent"}),
        Outcome::Saved(Scope::Project) => json!({"outcome": "saved", "for": "project"}),
        Outcome::Declined => json!({"outcome": "declined"}),
    };
    json!({"kind": ANSWERED, "target": {"node": node, "call_id": call}, "body": body,
        "lower": FLAG})
}

/// The requests of `bot` still waiting on the person, oldest first,
/// however far back they were asked: those whose call carries [`FLAG`].
/// None unless every page came.
pub async fn waiting(client: &agent_client::Client, bot: &str) -> Option<Vec<Request>> {
    let mut waiting = Vec::new();
    let mut after = Value::Null;
    loop {
        let asked = json!({"bot": bot, "flag": FLAG, "after": after, "limit": 1024});
        let page = client.request("flagged", asked).await.ok()?;
        for flagged in page["flagged"].as_array().into_iter().flatten() {
            let (Some(node), Some(call), Some(turn)) = (
                flagged["node"].as_i64(),
                flagged["call_id"].as_str(),
                flagged["relation"]["by"]["from"]["turn"].as_i64(),
            ) else {
                continue;
            };
            let read = json!({"bot": bot, "nodes": [node]});
            let items = client.request("history_items", read).await.ok()?;
            let made = (items["items"].as_array().into_iter().flatten())
                .flat_map(|entry| crate::responses(&entry["item"]))
                .find(|item| item["type"] == "function_call" && item["call_id"] == call);
            let arguments = made
                .and_then(|made| serde_json::from_str::<Value>(made["arguments"].as_str()?).ok());
            if let Some(Ok(request)) =
                arguments.map(|arguments| self::call(&id(turn, call), &arguments))
            {
                waiting.push(request);
            }
        }
        after = page["next_after"].clone();
        if after.is_null() {
            return Some(waiting);
        }
    }
}

/// What the person did with a request, as `relation`, one a history
/// or a live event carries, says it: none for another kind.
pub fn outcome(relation: &Value) -> Option<Outcome> {
    if relation["kind"] != ANSWERED {
        return None;
    }
    let body = &relation["body"];
    match (body["outcome"].as_str()?, body["for"].as_str()) {
        ("saved", Some("project")) => Some(Outcome::Saved(Scope::Project)),
        ("saved", _) => Some(Outcome::Saved(Scope::Agent)),
        ("declined", _) => Some(Outcome::Declined),
        _ => None,
    }
}

/// Give `bot` the person's answer to `request`: with `values`, saved for
/// `scope` under `root` first, then the message saying where; with none,
/// that they declined. Sent once, whichever window sends it, as an ask's
/// answer is ([`crate::submit_once`]). One another window answered first
/// keeps that answer, and nothing here is saved: the outcome that stands.
pub async fn give(
    client: &agent_client::Client,
    bot: &str,
    request: &Request,
    root: PathBuf,
    scope: Scope,
    values: Option<Vec<String>>,
) -> Result<Outcome, String> {
    const LOST: &str = "could not find that request; nothing was saved";
    let entry = call_entry(client, bot, &request.id).await.ok_or(LOST)?;
    if let Some(outcome) = answered(&entry, &request.id) {
        return Ok(outcome);
    }
    let node = entry["node"].as_i64().ok_or(LOST)?;
    let saved = match values {
        Some(values) => {
            let dir = place(&root, bot, scope).ok_or("no folder to save it in")?;
            // An agent's own folder names it, so one made later with its
            // name reads none of it.
            let owner = match scope {
                Scope::Agent => Some(bot_id(client, bot).await.ok_or(LOST)?),
                Scope::Project => None,
            };
            let request = request.clone();
            let store = client.identity().unwrap_or_default().to_owned();
            let saved = tokio::task::spawn_blocking(move || {
                owner.map_or(Ok(()), |owner| own(&dir, &store, owner))?;
                save(&dir, &request, &values)
            })
            .await
            .map_err(|e| e.to_string())?;
            Some(saved.map_err(|e| format!("could not save it: {e}"))?)
        }
        None => None,
    };
    let outcome = match saved {
        Some(_) => Outcome::Saved(scope),
        None => Outcome::Declined,
    };
    let submitted = json!({"bot": bot, "prompt": answer(request, saved.as_deref()),
        "delivery": "steer", "relates_to": relation(request, node, outcome)});
    match crate::submit_once(client, &request.id, submitted).await {
        Ok(_) => Ok(outcome),
        Err(error) if error.code == "idempotency_conflict" => {
            answered_now(client, bot, &request.id)
                .await
                .ok_or_else(|| "that request was answered already".to_owned())
        }
        Err(error) => Err(error.to_string()),
    }
}

/// The id of the agent named `bot` now.
async fn bot_id(client: &agent_client::Client, bot: &str) -> Option<i64> {
    let record = client.request("inspect", json!({"bot": bot})).await.ok()?;
    record["bot_id"].as_i64()
}

/// The entry of `bot`'s history holding the call that made request `id`.
async fn call_entry(client: &agent_client::Client, bot: &str, id: &str) -> Option<Value> {
    let (turn, call) = named(id)?;
    crate::asks::call_entry(client, bot, &crate::asks::id(turn, call)).await
}

/// The person's answer to request `id` the call's `entry` carries, if
/// one came: an entry holds every call of a reply, so another request of
/// the same reply has its own.
fn answered(entry: &Value, id: &str) -> Option<Outcome> {
    let (_, call) = named(id)?;
    (entry["relations"].as_array()?.iter())
        .filter(|relation| relation["call_id"] == call)
        .find_map(outcome)
}

/// The person's answer to request `id`, as `bot`'s history holds it now:
/// for a window that was away while another answered it.
pub async fn answered_now(client: &agent_client::Client, bot: &str, id: &str) -> Option<Outcome> {
    answered(&call_entry(client, bot, id).await?, id)
}

/// Where a card stands, as it is drawn.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Stands {
    /// It waits on the person.
    Open,
    Saved(Scope),
    Declined,
    /// The agent stopped, or took it back, before an answer.
    Gone,
}

impl From<Outcome> for Stands {
    fn from(outcome: Outcome) -> Self {
        match outcome {
            Outcome::Saved(scope) => Stands::Saved(scope),
            Outcome::Declined => Stands::Declined,
        }
    }
}

/// What the person typed for a request in the composer: the values of
/// its fields given so far, the one being typed, and who they chose to
/// read it. Nothing else holds the values until they are saved, and
/// nothing prints them.
#[derive(Default)]
pub struct Typing {
    /// The request typed for, by id.
    pub id: String,
    pub given: Vec<String>,
    pub typed: String,
    pub scope: Scope,
}

impl Typing {
    /// The counts of the values given, as the card's field rows say them.
    pub fn counts(&self) -> Vec<String> {
        self.given.iter().map(|value| count(value)).collect()
    }
}

/// The dots the field draws, whatever was typed: the count says how much.
const DOTS: usize = 8;

/// How much was typed or pasted, as the field and a field's row say it,
/// with nothing else of it: `32 characters`, `1,704 characters, 28 lines`.
pub fn count(value: &str) -> String {
    let n = value.chars().count();
    let chars = match n {
        1 => "1 character".to_owned(),
        n => format!("{} characters", thousands(n)),
    };
    match value.lines().count() {
        lines if lines > 1 => format!("{chars}, {} lines", thousands(lines)),
        _ => chars,
    }
}

/// `n` with a comma between each three digits.
fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// Text pasted into the field as a file holds it: a terminal's carriage
/// returns are line ends.
pub fn pasted(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Who asked and where: the agent as the card names it, and its project.
pub struct Asker<'a> {
    pub name: &'a str,
    pub project: &'a str,
}

/// The row that says who reads it, `scope` as chosen: `Only halves` or
/// `Every agent in tally` in the text's weight, how long muted.
fn readers(asker: &Asker, scope: Scope) -> Line<'static> {
    let (who, rest) = match scope {
        Scope::Agent => (
            format!("Only {}", asker.name),
            " can read it, until it is done.",
        ),
        Scope::Project => (
            format!("Every agent in {}", asker.project),
            " can read it, until you remove it.",
        ),
    };
    Line::from(vec![Span::raw(who), Span::raw(rest).dim()])
}

/// `request`'s card in `width` columns, asked by `asker`: open, its head,
/// the agent's why, the setup link whole, a row for each field, `given`
/// the counts of those given and the next one being typed, and who reads
/// it as `scope` says; settled, one row. No value is ever drawn.
pub fn card(
    request: &Request,
    stands: Stands,
    asker: &Asker,
    given: &[String],
    scope: Scope,
    width: usize,
) -> Vec<Line<'static>> {
    let width = width.min(crate::measure());
    let label = request.label.clone();
    match stands {
        Stands::Saved(scope) => {
            let whom = match scope {
                Scope::Agent => asker.name.to_owned(),
                Scope::Project => format!("all of {}", asker.project),
            };
            return vec![Line::from(vec![
                Span::raw("✓ ").fg(Color::Green),
                Span::raw(format!("{label} saved for {whom}")),
            ])];
        }
        Stands::Declined => {
            return vec![Line::from(vec![
                Span::raw("✗ ").fg(Color::Red),
                Span::raw(format!("You declined {label}")),
            ])];
        }
        Stands::Gone => {
            return vec![Line::from(format!("– The request for {label} went away")).dim()];
        }
        Stands::Open => {}
    }
    let bar = || Line::from(Span::raw(crate::asks::BAR).dim());
    let wrapped = |line: Line<'static>, first: Line<'static>| {
        crate::transcript::wrap_lines(line, width, first, bar())
    };
    let mut rows = wrapped(
        Line::from(format!("Secret for {}: {label}", asker.name)).bold(),
        Line::from(Span::raw("? ").fg(Color::Yellow).bold()),
    );
    for line in request
        .reason
        .lines()
        .filter(|line| !line.trim().is_empty())
    {
        rows.extend(wrapped(Line::from(line.trim().to_owned()), bar()));
    }
    if let Some(url) = &request.url {
        rows.extend(wrapped(Line::from(url.clone()), bar()));
    }
    let wide = (request.fields.iter())
        .map(|field| field.label.width())
        .max()
        .unwrap_or(0);
    for (at, field) in request.fields.iter().enumerate() {
        let mark = match at.cmp(&given.len()) {
            std::cmp::Ordering::Less => Span::raw("✓ ").fg(Color::Green),
            std::cmp::Ordering::Equal => Span::raw("→ ").fg(Color::Cyan),
            std::cmp::Ordering::Greater => Span::raw("□ ").dim(),
        };
        let mut spans = vec![mark, Span::raw(field.label.clone())];
        if let Some(count) = given.get(at) {
            let pad = wide - field.label.width() + 3;
            spans.push(Span::raw(format!("{}{count}", " ".repeat(pad))).dim());
        }
        rows.extend(wrapped(Line::from(spans), bar()));
    }
    rows.extend(wrapped(readers(asker, scope), bar()));
    rows
}

/// The empty composer's hint while `request` waits, its `at`th field
/// next: `Secret “Stripe test key”: paste or type · esc decline`, with
/// ` · Password (2 of 2)` after the label for several. `esc` goes back a
/// field past the first. Short of room the label shortens, then goes;
/// then which field; the keys stay.
pub fn hint(request: &Request, at: usize, width: usize) -> Vec<Span<'static>> {
    let esc = match at {
        0 => crate::hint::Esc::Decline,
        _ => crate::hint::Esc::Back,
    };
    let keys = crate::hint::Keys::new().esc(esc).text();
    let mut which = match request.fields.get(at) {
        Some(field) => format!(
            " · {} ({} of {})",
            field.label,
            at + 1,
            request.fields.len()
        ),
        None => String::new(),
    };
    let rest = |which: &str| {
        "Secret".width() + which.width() + ": paste or type · ".width() + keys.width()
    };
    if rest(&which) > width {
        which = String::new();
    }
    let room = width.saturating_sub(rest(&which) + " “”".width());
    let label = match &request.label {
        label if label.width() <= room => format!(" “{label}”"),
        label if room >= 4 => format!(" “{}”", crate::transcript::cut(label, room)),
        _ => String::new(),
    };
    let mut spans = vec![
        Span::raw(format!("Secret{label}{which}: paste or type")).dim(),
        Span::raw(" · ").dim(),
    ];
    spans.extend(crate::hint::spans(&keys));
    spans
}

/// The row over what is typed for `request`'s `at`th field, keys only:
/// `tab all of tally · enter save · esc clear`, `tab halves only` once
/// widened, and `enter next` before the last field. For several, the
/// field leads: `Password (2 of 2) · …`, its count going short of room,
/// then the keys giving way as every row of keys does, `esc` last.
pub fn keys_row(
    request: &Request,
    at: usize,
    asker: &Asker,
    scope: Scope,
    width: usize,
) -> Line<'static> {
    let enter = match at + 1 >= request.fields.len() {
        true => "save",
        false => "next",
    };
    let tab = match scope {
        Scope::Agent => format!("all of {}", asker.project),
        Scope::Project => format!("{} only", asker.name),
    };
    let keys = format!("tab {tab} · enter {enter} · esc clear");
    let width = width.saturating_sub(2);
    let field = request.fields.get(at).map(|field| {
        let counted = format!("{} ({} of {})", field.label, at + 1, request.fields.len());
        match counted.width() + " · ".width() + keys.width() <= width {
            true => counted,
            false => field.label.clone(),
        }
    });
    let mut spans = vec![Span::raw("  ")];
    if let Some(field) = field {
        let room = width.saturating_sub(field.width() + " · ".width());
        spans.push(Span::raw(field));
        spans.push(Span::raw(" · ").dim());
        spans.extend(crate::hint::spans(&crate::hint::fit(&keys, room)));
    } else {
        spans.extend(crate::hint::spans(&crate::hint::fit(&keys, width)));
    }
    Line::from(spans)
}

/// The field's row: eight dots for anything typed, whatever its length,
/// then the count, muted; the lead is the composer's.
pub fn field(typed: &str) -> Vec<Span<'static>> {
    vec![
        Span::raw("•".repeat(DOTS)),
        Span::raw(format!(" {}", count(typed))).dim(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Modifier;
    use std::os::unix::fs::PermissionsExt;

    fn root() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sonny-secrets-{}-{}",
            std::process::id(),
            crate::unique("t")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn texts(lines: &[Line]) -> Vec<String> {
        (lines.iter())
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect()
    }

    fn stripe() -> Request {
        call(
            "secret:4/c1",
            &json!({"label": "Stripe test key",
                "reason": "To run the checkout tests in Stripe's test mode.",
                "url": "https://dashboard.stripe.com/test/apikeys"}),
        )
        .unwrap()
    }

    fn registry() -> Request {
        call("secret:5/c2", &json!({"label": "Registry sign-in", "reason": "To publish.",
            "fields": [{"name": "user", "label": "Username"}, {"name": "password", "label": "Password"}]}))
        .unwrap()
    }

    /// The span of `line` that reads `text`.
    fn span<'a>(line: &'a Line<'static>, text: &str) -> &'a Span<'static> {
        (line.spans.iter())
            .find(|span| span.content == text)
            .unwrap_or_else(|| panic!("no {text:?} in {line:?}"))
    }

    fn dim(span: &Span) -> bool {
        span.style.add_modifier.contains(Modifier::DIM)
    }

    const HALVES: Asker = Asker {
        name: "halves",
        project: "tally",
    };

    #[test]
    fn a_call_is_checked_as_the_tool_says() {
        let request = stripe();
        assert_eq!(request.label, "Stripe test key");
        assert_eq!(
            request.url.as_deref(),
            Some("https://dashboard.stripe.com/test/apikeys")
        );
        assert!(request.fields.is_empty());
        for (wrong, field) in [
            (json!({"label": "!!", "reason": "x"}), "label"),
            (json!({"label": "Key", "reason": " "}), "reason"),
            (
                json!({"label": "Key", "reason": "x", "url": "file:///etc/passwd"}),
                "url",
            ),
            (
                json!({"label": "Key", "reason": "x", "url": "javascript:alert(1)"}),
                "url",
            ),
            (
                json!({"label": "Key", "reason": "x",
                "fields": [{"name": "user", "label": "User"}, {"name": "user", "label": "Again"}]}),
                "field",
            ),
            (
                json!({"label": "Key", "reason": "x", "fields": [{"name": "../up", "label": "Up"}]}),
                "field",
            ),
        ] {
            let error = call("secret:4/c1", &wrong).unwrap_err();
            assert!(error.contains(field), "{wrong} -> {error}");
        }
        let said: Value = serde_json::from_str(
            &served(&json!({"label": "Key", "reason": "x"}), 4, "c1").unwrap(),
        )
        .unwrap();
        assert_eq!(said["id"], "secret:4/c1");
        // 10. The agent can't ask for its project: there is no such
        // argument, and one given is refused by the schema.
        let tool = tool();
        let properties = tool["parameters"]["properties"].as_object().unwrap();
        assert_eq!(
            properties.keys().collect::<Vec<_>>(),
            ["fields", "label", "reason", "url"]
        );
        assert_eq!(tool["parameters"]["additionalProperties"], false);
    }

    #[test]
    fn a_label_names_one_file() {
        assert_eq!(name("Stripe test key"), "stripe-test-key");
        assert_eq!(name("  GitHub / webhook__secret "), "github-webhook-secret");
        assert_eq!(name("../../etc"), "etc");
        assert_eq!(name("ключ"), "");
        assert!(name(&"a b ".repeat(40)).len() <= 64);
        assert!(!name(&"a b ".repeat(40)).ends_with('-'));
    }

    #[test]
    fn an_agent_s_secrets_and_its_project_s_have_folders_of_their_own() {
        let root = Path::new("/s");
        assert_eq!(
            place(root, "tally.halves", Scope::Agent),
            Some(PathBuf::from("/s/agents/tally.halves"))
        );
        assert_eq!(
            place(root, "tally.halves", Scope::Project),
            Some(PathBuf::from("/s/projects/tally"))
        );
        assert_eq!(
            place(root, "tally.lead", Scope::Project),
            Some(PathBuf::from("/s/projects/tally"))
        );
        assert_eq!(place(root, "..", Scope::Agent), None);
        // What each agent reads again of the folder kept from them all.
        assert_eq!(
            readable(root, "tally.halves", true),
            ["/s/agents/tally.halves", "/s/projects/tally"]
        );
        assert_eq!(
            readable(root, "tally.lead", true),
            ["/s/agents/tally.lead", "/s/projects/tally"]
        );
        // A second agent in the project reads the project's and not
        // another agent's.
        assert!(!readable(root, "tally.lead", true).contains(&"/s/agents/tally.halves".to_owned()));
        assert!(!readable(root, "atlas.maps", true).contains(&"/s/projects/tally".to_owned()));
        // One not of the project its name says reads its own alone.
        assert_eq!(
            readable(root, "tally.steal", false),
            ["/s/agents/tally.steal"]
        );
    }

    /// An agent made by another is of a project only through the agent a
    /// person made first: a name it was given says nothing.
    #[tokio::test]
    async fn only_an_agent_a_person_made_in_a_project_passes_it_on() {
        let client = crate::tests::daemon_answering(|asked| match asked["bot"].as_str() {
            Some("atlas.lead") => json!({"name": "atlas.lead", "bot_id": 1}),
            Some("atlas.maps") => json!({"name": "atlas.maps", "bot_id": 2,
                "created_by": "atlas.lead", "created_by_id": 1}),
            Some("tally.lead") => json!({"name": "tally.lead", "bot_id": 3}),
            _ => json!({}),
        })
        .await;
        let made = |name: &str, maker: &str, id: i64| json!({"name": name, "bot_id": 9, "created_by": maker, "created_by_id": id});
        let person = json!({"name": "tally.halves", "bot_id": 9});
        assert!(of_project(&client, person, "tally").await);
        assert!(of_project(&client, made("atlas.x", "atlas.maps", 2), "atlas").await);
        // An agent of atlas names one it makes for tally.
        assert!(!of_project(&client, made("tally.steal", "atlas.maps", 2), "tally").await);
        // A maker since replaced by another of its name passes on nothing.
        assert!(!of_project(&client, made("tally.x", "tally.lead", 7), "tally").await);
    }

    /// A reply's calls share one entry: an answer is to the request its
    /// call names, not to another of the same reply.
    #[test]
    fn an_answer_is_to_the_request_its_call_names() {
        // As the daemon reads it back: the call by its id, at the entry.
        let entry = json!({"relations": [{"id": 1, "kind": ANSWERED, "node": 8,
            "call_id": "c1", "at": 9, "body": {"outcome": "declined"}}]});
        assert_eq!(answered(&entry, "secret:4/c1"), Some(Outcome::Declined));
        assert_eq!(answered(&entry, "secret:4/c2"), None);
    }

    /// An agent's folder is for the agent it was made for: one made
    /// later with the same name finds it gone.
    #[test]
    fn an_agent_folder_is_for_the_agent_it_was_saved_for() {
        let root = root();
        let dir = place(&root, "tally.halves", Scope::Agent).unwrap();
        assert!(!stale(&dir, "s1", Some(3)), "none yet");
        own(&dir, "s1", 3).unwrap();
        save(&dir, &stripe(), &["made-up one".into()]).unwrap();
        assert!(!stale(&dir, "s1", Some(3)));
        assert!(stale(&dir, "s1", Some(4)));
        // Another store's host leaves it to its own daemon's.
        assert!(!stale(&dir, "s2", Some(4)));
        assert_eq!(owner(&dir, "s2"), Err(()));
        own(&dir, "s1", 4).unwrap();
        assert_eq!(
            names(&dir),
            Vec::<String>::new(),
            "the first agent's is gone"
        );
        assert!(saved(&root).is_empty());
    }

    #[test]
    fn a_value_is_saved_for_the_person_alone_and_replaced_by_the_next() {
        let root = root();
        let dir = place(&root, "tally.halves", Scope::Agent).unwrap();
        let request = stripe();
        let paths = save(&dir, &request, &["made-up one ".into()]).unwrap();
        assert_eq!(paths, vec![dir.join("stripe-test-key")]);
        // Kept as typed: a space in a password is part of it.
        assert_eq!(std::fs::read_to_string(&paths[0]).unwrap(), "made-up one ");
        assert_eq!(mode(&paths[0]), 0o600);
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&root.join("agents")), 0o700);
        save(&dir, &request, &["made-up two".into()]).unwrap();
        assert_eq!(std::fs::read_to_string(&paths[0]).unwrap(), "made-up two");
        // Nothing half-written is left beside it.
        assert_eq!(saved(&root).len(), 1);
        assert!(save(&dir, &request, &[String::new()]).is_err());
        assert!(save(&dir, &request, &["a".into(), "b".into()]).is_err());
    }

    #[test]
    fn fields_are_saved_as_a_folder_listed_and_removed() {
        let root = root();
        let dir = place(&root, "tally.halves", Scope::Project).unwrap();
        let one = call(
            "secret:4/c1",
            &json!({"label": "Registry sign-in", "reason": "x"}),
        )
        .unwrap();
        save(&dir, &one, &["old".into()]).unwrap();
        let paths = save(&dir, &registry(), &["octo".into(), "hunter2".into()]).unwrap();
        let at = dir.join("registry-sign-in");
        assert_eq!(paths, vec![at.join("user"), at.join("password")]);
        assert_eq!(mode(&at), 0o700);
        assert_eq!(
            std::fs::read_to_string(at.join("password")).unwrap(),
            "hunter2"
        );
        assert_eq!(mode(&at.join("password")), 0o600);
        let listed = saved(&root);
        assert_eq!(listed.len(), 1);
        let secret = &listed[0];
        assert_eq!(
            (secret.scope, secret.owner.as_str(), secret.name.as_str()),
            (Scope::Project, "tally", "registry-sign-in")
        );
        assert_eq!(
            (secret.label.as_str(), secret.fields),
            ("Registry sign-in", 2)
        );
        remove(&root, secret).unwrap();
        assert!(saved(&root).is_empty());
    }

    #[test]
    fn a_secrets_folder_that_is_a_link_is_refused() {
        let (root, elsewhere) = (root(), root());
        std::fs::write(elsewhere.join("stripe-test-key"), "keep").unwrap();
        std::fs::create_dir_all(root.join("agents")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.join("agents/tally.halves")).unwrap();
        let dir = place(&root, "tally.halves", Scope::Agent).unwrap();
        assert!(save(&dir, &stripe(), &["sk".into()]).is_err());
        assert_eq!(
            std::fs::read_to_string(elsewhere.join("stripe-test-key")).unwrap(),
            "keep"
        );
    }

    /// Item 9: An agent's secret is gone once the agent is done, and a
    /// project's is not.
    #[test]
    fn an_agent_s_secret_is_gone_once_it_is_done_and_its_project_s_is_not() {
        let root = root();
        let own = place(&root, "tally.halves", Scope::Agent).unwrap();
        let shared = place(&root, "tally.halves", Scope::Project).unwrap();
        save(&own, &stripe(), &["sk_own".into()]).unwrap();
        save(&shared, &registry(), &["octo".into(), "pw".into()]).unwrap();
        let other = place(&root, "tally.split", Scope::Agent).unwrap();
        save(&other, &stripe(), &["sk_other".into()]).unwrap();
        assert_eq!(agents(&root), ["tally.halves", "tally.split"]);
        forget(&root, "tally.halves").unwrap();
        assert!(!own.exists());
        assert!(shared.join("registry-sign-in/password").exists());
        assert!(other.join("stripe-test-key").exists());
        assert_eq!(agents(&root), ["tally.split"]);
        // Forgetting one with none is no error.
        forget(&root, "tally.halves").unwrap();
    }

    #[test]
    fn the_answer_says_where_and_its_relation_how() {
        let request = stripe();
        let path = PathBuf::from("/s/agents/tally.halves/stripe-test-key");
        assert_eq!(
            answer(&request, Some(&[path])),
            "You asked for Stripe test key (secret:4/c1): saved to \
             /s/agents/tally.halves/stripe-test-key."
        );
        assert_eq!(
            answer(&request, None),
            "You asked for Stripe test key (secret:4/c1): declined."
        );
        // An answer never reads as an ask's.
        assert_eq!(crate::asks::answered(&answer(&request, None)), None);
        for outcome in [
            Outcome::Declined,
            Outcome::Saved(Scope::Agent),
            Outcome::Saved(Scope::Project),
        ] {
            let related = relation(&request, 7, outcome);
            assert_eq!(related["target"], json!({"node": 7, "call_id": "c1"}));
            assert_eq!(self::outcome(&related), Some(outcome));
        }
        assert_eq!(
            outcome(&json!({"kind": "answer", "body": {"outcome": "saved"}})),
            None
        );
    }

    /// 1-6. The open card: `?` in the needs-you hue, the head bold, the
    /// why and the link whole in the text's weight, then who reads it with
    /// no empty row before, and never a value.
    #[test]
    fn the_open_card_reads_as_ruled() {
        let rows = card(&stripe(), Stands::Open, &HALVES, &[], Scope::Agent, 100);
        assert_eq!(
            texts(&rows),
            [
                "? Secret for halves: Stripe test key",
                "┃ To run the checkout tests in Stripe's test mode.",
                "┃ https://dashboard.stripe.com/test/apikeys",
                "┃ Only halves can read it, until it is done.",
            ]
        );
        let lead = span(&rows[0], "? ");
        assert_eq!(lead.style.fg, Some(Color::Yellow));
        assert!(lead.style.add_modifier.contains(Modifier::BOLD));
        let head = span(&rows[0], "Secret for halves: Stripe test key");
        assert!(head.style.add_modifier.contains(Modifier::BOLD));
        for row in &rows[1..] {
            assert!(dim(span(row, "┃ ")));
        }
        assert!(!dim(span(
            &rows[1],
            "To run the checkout tests in Stripe's test mode."
        )));
        assert!(!dim(span(
            &rows[2],
            "https://dashboard.stripe.com/test/apikeys"
        )));
        let last = rows.last().unwrap();
        assert!(!dim(span(last, "Only halves")));
        assert!(dim(span(last, " can read it, until it is done.")));
        // 8. Widened to the project.
        let rows = card(&stripe(), Stands::Open, &HALVES, &[], Scope::Project, 100);
        assert_eq!(
            texts(&rows).last().unwrap(),
            "┃ Every agent in tally can read it, until you remove it."
        );
        // 4. The link wraps whole at 30 columns, never cut or shortened.
        let narrow = texts(&card(
            &stripe(),
            Stands::Open,
            &HALVES,
            &[],
            Scope::Agent,
            30,
        ));
        let link: String = (narrow.iter())
            .map(|row| row.trim_start_matches("┃ ").trim_end())
            .collect::<Vec<_>>()
            .concat();
        assert!(link.contains("https://dashboard.stripe.com/test/apikeys"));
        assert!(narrow.iter().all(|row| !row.contains('…')));
    }

    /// 16-19. Settled, one row, with no length and no value.
    #[test]
    fn a_settled_card_is_one_row() {
        let one = |stands| texts(&card(&stripe(), stands, &HALVES, &[], Scope::Agent, 100));
        assert_eq!(
            one(Stands::Saved(Scope::Agent)),
            ["✓ Stripe test key saved for halves"]
        );
        assert_eq!(
            one(Stands::Saved(Scope::Project)),
            ["✓ Stripe test key saved for all of tally"]
        );
        assert_eq!(one(Stands::Declined), ["✗ You declined Stripe test key"]);
        assert_eq!(
            one(Stands::Gone),
            ["– The request for Stripe test key went away"]
        );
    }

    /// Item 20: Several fields: a row each after the link, given ones with
    /// their count, the next live, the rest to come, then who reads it.
    #[test]
    fn several_fields_are_one_card_with_a_row_each() {
        let given = vec![count("octo42")];
        let rows = card(
            &registry(),
            Stands::Open,
            &HALVES,
            &given,
            Scope::Agent,
            100,
        );
        assert_eq!(
            texts(&rows),
            [
                "? Secret for halves: Registry sign-in",
                "┃ To publish.",
                "┃ ✓ Username   6 characters",
                "┃ → Password",
                "┃ Only halves can read it, until it is done.",
            ]
        );
        assert_eq!(span(&rows[2], "✓ ").style.fg, Some(Color::Green));
        assert!(dim(span(&rows[2], "   6 characters")));
        assert_eq!(span(&rows[3], "→ ").style.fg, Some(Color::Cyan));
        let fresh = card(&registry(), Stands::Open, &HALVES, &[], Scope::Agent, 100);
        assert_eq!(texts(&fresh)[3], "┃ □ Password");
        assert!(dim(span(&fresh[3], "□ ")));
    }

    /// Item 11: The empty field's hint.
    #[test]
    fn the_empty_field_says_what_to_do() {
        let text =
            |spans: Vec<Span>| -> String { spans.iter().map(|s| s.content.as_ref()).collect() };
        assert_eq!(
            text(hint(&stripe(), 0, 100)),
            "Secret “Stripe test key”: paste or type · esc decline"
        );
        assert_eq!(
            text(hint(&registry(), 1, 100)),
            "Secret “Registry sign-in” · Password (2 of 2): paste or type · esc back"
        );
        // Short of room the label shortens, then goes, and esc stays.
        assert!(text(hint(&stripe(), 0, 44)).ends_with("esc decline"));
        assert_eq!(
            text(hint(&stripe(), 0, 30)),
            "Secret: paste or type · esc decline"
        );
    }

    /// Item 12, 13, 21: Typed: the keys over the field, eight dots whatever
    /// the length, and the count.
    #[test]
    fn typed_the_field_shows_eight_dots_and_a_count_and_the_keys_over_it() {
        let text =
            |line: Line| -> String { line.spans.iter().map(|s| s.content.as_ref()).collect() };
        let row = keys_row(&stripe(), 0, &HALVES, Scope::Agent, 100);
        assert_eq!(
            text(row.clone()),
            "  tab all of tally · enter save · esc clear"
        );
        assert!(!dim(span(&row, "tab")));
        assert!(dim(span(&row, " all of tally")));
        assert_eq!(
            text(keys_row(&stripe(), 0, &HALVES, Scope::Project, 100)),
            "  tab halves only · enter save · esc clear"
        );
        assert_eq!(
            text(keys_row(&registry(), 0, &HALVES, Scope::Agent, 100)),
            "  Username (1 of 2) · tab all of tally · enter next · esc clear"
        );
        assert_eq!(
            text(keys_row(&registry(), 1, &HALVES, Scope::Agent, 100)),
            "  Password (2 of 2) · tab all of tally · enter save · esc clear"
        );
        assert_eq!(
            text(keys_row(&registry(), 1, &HALVES, Scope::Agent, 60)),
            "  Password · tab all of tally · enter save · esc clear"
        );
        let value = "made-up value, thirty-two chars!";
        for typed in ["q", value, &"x".repeat(1704)] {
            let spans = field(typed);
            assert_eq!(spans[0].content, "••••••••");
            assert!(spans[1].style.add_modifier.contains(Modifier::DIM));
            assert!(!spans.iter().any(|s| s.content.contains(typed)));
        }
        assert_eq!(field(value)[1].content, " 32 characters");
        assert_eq!(count("a"), "1 character");
        let lines = "x".repeat(60) + &"\nx".repeat(27);
        assert_eq!(count(&lines), "114 characters, 28 lines");
        assert_eq!(count(&"y".repeat(1704)), "1,704 characters");
        assert_eq!(pasted("a\r\nb\rc"), "a\nb\nc");
    }
}
