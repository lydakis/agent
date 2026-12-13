//! The person's reactions to a bot's replies. Each is a relation in the
//! bot's history about the reply ([`KIND`]), so every window, a fork and
//! a replay draw it under that reply, and picking it again takes it off.
//! One put on is also attached to the bot's next model call, so it starts
//! no turn: to the bot's last reply as the emoji alone, to an older one
//! quoting that reply's first line, so the bot can tell which it answers.
//!
//! A bot reacts too, with the `react` tool Sonny declares on it: the
//! daemon records the call and Sonny draws it under the person's message.
//! A lead reacts to the person's newest message in one of its tasks by
//! naming the task: Sonny's tool host, answering the call, keeps that
//! reaction in the task's [`Picked`] file, which the task's window draws.
use agent_client::Client;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Whose reactions a file holds: the bot by its store-wide id, which a
/// later bot of the same name never takes, in the store by its canonical
/// path, so two stores' bots never share one.
pub fn key(store: &Path, bot_id: i64) -> String {
    // FNV-1a: the same on every run and every machine.
    let hash = store
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
        });
    format!("{hash:016x}-{bot_id}")
}

/// The kind of relation the person's reaction to a reply is: written
/// with the `relate` op at the reply, about the reply, its body the emoji
/// put on (`{"key": "👍"}`) or taken off (`{"key": "👍", "off": true}`).
pub const KIND: &str = "reaction";

/// The `relate` request that puts `emoji` on the reply at `node` of
/// `bot`, or takes it off.
pub fn relate(bot: &str, node: i64, emoji: &str, on: bool, request_id: String) -> Value {
    let mut body = json!({"key": emoji});
    if !on {
        body["off"] = json!(true);
    }
    json!({"bot": bot, "at": node, "request_id": request_id, "kind": KIND,
        "target": {"node": node}, "body": body})
}

/// What a bot's replies are reacted with, by node: the fold of the
/// reaction relations read, in the order they were written, the latest
/// of each emoji standing, with the window's own writes still out on top.
#[derive(Default)]
pub struct Reactions {
    /// The relations read, by the reply's node, then by relation id.
    read: BTreeMap<i64, BTreeMap<i64, (String, bool)>>,
    /// Writes still out, by the reply's node: each emoji on or off, in
    /// the order asked, by a number [`Reactions::want`] gave.
    wanted: BTreeMap<i64, Vec<(u64, String, bool)>>,
    next: u64,
    on: BTreeMap<i64, Vec<String>>,
}

impl Reactions {
    pub fn on(&self, node: i64) -> &[String] {
        self.on.get(&node).map_or(&[], Vec::as_slice)
    }

    /// Whether a reply older than `node` has `emoji` on it.
    pub fn before(&self, node: i64, emoji: &str) -> bool {
        (self.on.range(..node)).any(|(_, on)| on.iter().any(|e| e == emoji))
    }

    /// Takes in `relation`, when it is a reaction: the reply's node, when
    /// what is on the reply changed. One read again changes nothing.
    pub fn read(&mut self, relation: &Value) -> Option<i64> {
        let node = self.take(relation)?;
        self.folded(node).then_some(node)
    }

    fn take(&mut self, relation: &Value) -> Option<i64> {
        let (KIND, Some(node), Some(id), Some(key)) = (
            relation["kind"].as_str()?,
            relation["node"].as_i64(),
            relation["id"].as_i64(),
            relation["body"]["key"].as_str(),
        ) else {
            return None;
        };
        let off = relation["body"]["off"] == true;
        let read = self.read.entry(node).or_default();
        read.insert(id, (key.to_owned(), off))
            .is_none()
            .then_some(node)
    }

    /// `emoji` on the reply at `node`, or off, until the write of it
    /// comes back ([`Reactions::written`]): the number that names it.
    pub fn want(&mut self, node: i64, emoji: &str, on: bool) -> u64 {
        self.next += 1;
        let wanted = self.wanted.entry(node).or_default();
        wanted.push((self.next, emoji.to_owned(), on));
        self.folded(node);
        self.next
    }

    /// The write `wanted` names came back, with the relations it wrote
    /// (none when it failed): what is on the reply at `node` now.
    pub fn written(&mut self, node: i64, wanted: u64, related: &[Value]) {
        if let Some(out) = self.wanted.get_mut(&node) {
            out.retain(|(number, ..)| *number != wanted);
            if out.is_empty() {
                self.wanted.remove(&node);
            }
        }
        for relation in related {
            self.take(relation);
        }
        self.folded(node);
    }

    /// What is on the reply at `node` folded again: whether it changed.
    fn folded(&mut self, node: i64) -> bool {
        let mut on: Vec<String> = Vec::new();
        let read = (self.read.get(&node).into_iter().flat_map(BTreeMap::values))
            .map(|(key, off)| (key, !off));
        let wanted = (self.wanted.get(&node).into_iter().flatten()).map(|(_, key, on)| (key, *on));
        for (key, put) in read.chain(wanted) {
            on.retain(|e| e != key);
            if put {
                on.push(key.clone());
            }
        }
        let was = self.on.get(&node).map_or(&[][..], Vec::as_slice);
        if was == on.as_slice() {
            return false;
        }
        match on.is_empty() {
            true => self.on.remove(&node),
            false => self.on.insert(node, on),
        };
        true
    }
}

/// The relations on the reply at `node` of `bot`, read from the daemon:
/// its reactions among them.
pub async fn of_reply(client: &Client, bot: &str, node: i64) -> Result<Vec<Value>, String> {
    let read = (crate::history_items(client, json!({"bot": bot, "nodes": [node]})).await)
        .map_err(|e| e.to_string())?;
    Ok(read["items"][0]["relations"]
        .as_array()
        .cloned()
        .unwrap_or_default())
}

/// Every reaction `bot`'s history holds.
pub async fn listed(client: &Client, bot: &str) -> Result<Vec<Value>, String> {
    let (mut listed, mut before) = (Vec::new(), Value::Null);
    loop {
        let page = client
            .request(
                "relations",
                json!({"bot": bot, "kinds": [KIND], "before": before, "limit": 256}),
            )
            .await
            .map_err(|e| e.to_string())?;
        listed.extend(page["relations"].as_array().into_iter().flatten().cloned());
        before = page["next_before"].clone();
        if before.is_null() {
            return Ok(listed);
        }
    }
}

/// The record, beside the store, that says the reactions the windows
/// kept in files before they were relations are written as relations.
pub const RELATED: &str = "reaction-relations";

/// The person's reactions the windows kept in files under `home`, one
/// per bot of `store` (its canonical path), written as relations about
/// the replies they are on, each once: whether every bot's were.
pub async fn backfill(client: &Client, home: &Path, store: &Path) -> bool {
    let (bots, mut whole) = crate::lookout::listed(client).await;
    for bot in bots {
        let (Some(name), Some(id)) = (bot["name"].as_str(), bot["bot_id"].as_i64()) else {
            continue;
        };
        let file = home.join(format!(".agent/sonny/reactions/{}.json", key(store, id)));
        let kept = match std::fs::read(&file) {
            Ok(kept) => kept,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            // Read again on the next start.
            Err(error) => {
                crate::lookout::say(json!({"event": "reaction_import_failed", "bot": name,
                    "file": file, "error": error.to_string()}));
                whole = false;
                continue;
            }
        };
        // A file that does not parse never will: said once, not read again.
        let kept: BTreeMap<i64, Vec<String>> = match serde_json::from_slice(&kept) {
            Ok(kept) => kept,
            Err(error) => {
                crate::lookout::say(json!({"event": "reaction_import_failed", "bot": name,
                    "file": file, "error": error.to_string()}));
                continue;
            }
        };
        for (node, on) in kept {
            for emoji in on {
                // FNV-1a of the emoji: its request ID says what it puts on.
                let hash = (emoji.bytes()).fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
                    (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
                });
                let request = relate(
                    name,
                    node,
                    &emoji,
                    true,
                    format!("backfill.{KIND}.{node}.{hash:016x}"),
                );
                match client.request("relate", request).await {
                    Ok(_) => {}
                    // A reply the history no longer holds, or an agent
                    // deleted since: nothing to put it on.
                    Err(error)
                        if matches!(
                            error.code.as_str(),
                            "item_not_in_bot_history" | "invalid_relation" | "unknown_bot"
                        ) => {}
                    Err(_) => whole = false,
                }
            }
        }
    }
    whole
}

/// What the bot is told: the emoji, after the first line of the reply it
/// answers when that is not the bot's last.
pub fn message(emoji: &str, older: Option<&str>) -> String {
    match older {
        Some(first) => format!("> {first}\n\n{emoji}"),
        None => emoji.to_owned(),
    }
}

/// Whether a message of the person's is a reaction [`message`] made,
/// which the reply's own row shows instead.
pub fn is_reaction(text: &str) -> bool {
    parse(text).is_some()
}

/// A reaction [`message`] made: the first line of the reply it answers
/// when that was not the bot's last, and the emoji.
pub fn parse(text: &str) -> Option<(Option<&str>, &str)> {
    let (first, reaction) = match text.strip_prefix("> ") {
        Some(quoted) => match quoted.split_once("\n\n") {
            Some((first, rest)) if !first.contains('\n') => (Some(first), rest),
            _ => return None,
        },
        None => (None, text),
    };
    crate::transcript::reaction(reaction)
        .is_some()
        .then_some((first, reaction))
}

/// The name of the tool a bot reacts with.
pub const TOOL: &str = "react";

/// The `react` tool as Sonny declares it on a bot.
pub fn tool() -> Value {
    json!({
        "name": TOOL,
        "description": "React with one emoji to the person's newest message, as a colleague would in a chat, \
            such as to acknowledge it, to show you are looking into it, or for good news. A reaction never \
            replaces an answer: when the person asked something, answer in words. When a reaction is all \
            their message needs, react and end your turn without words. `remove` takes off a reaction you \
            added, such as a looking-into-it one once you have answered. React only to \
            the person, never to another agent's messages. With `agent`, it reacts to the person's newest \
            message in that agent instead, such as what they wrote in one of your tasks that you picked up.",
        "parameters": {
            "type": "object",
            "properties": {
                "emoji": {"type": "string", "description": "One emoji, such as 👍."},
                "remove": {"type": "boolean", "description": "Take this reaction off instead."},
                "agent": {"type": "string", "minLength": 1,
                    "description": "Another agent, to react to the person's newest message there."}
            },
            "required": ["emoji"],
            "additionalProperties": false
        },
        "answered_by": crate::served::TAG
    })
}

/// What a `react` call asks: an emoji, and whether it comes off.
pub fn call(arguments: &Value) -> Option<(String, bool)> {
    let emoji = arguments["emoji"].as_str().map(str::trim)?;
    (!emoji.is_empty()).then(|| (emoji.to_owned(), arguments["remove"] == true))
}

/// The other agent a `react` call names, whose person's message it is for
/// rather than the caller's own.
pub fn target(arguments: &Value) -> Option<&str> {
    arguments["agent"]
        .as_str()
        .map(str::trim)
        .filter(|bot| !bot.is_empty())
}

type PickedMap = BTreeMap<i64, Vec<(String, String)>>;
type PickedCheck = std::sync::mpsc::Receiver<Option<(std::time::SystemTime, PickedMap)>>;

/// What other agents reacted with to the person's messages in one bot,
/// by node, each with who reacted, in a file beside the bot's own
/// reactions: Sonny's answer to the call writes it ([`answer`]), and the
/// bot's window draws it.
#[derive(Default)]
pub struct Picked {
    file: Option<PathBuf>,
    on: PickedMap,
    read: Option<std::time::SystemTime>,
    pending: Option<PickedCheck>,
}

impl Picked {
    fn path(key: &str) -> Option<PathBuf> {
        let home = std::env::var_os("HOME")?;
        Some(PathBuf::from(home).join(format!(".agent/sonny/reactions/{key}.by.json")))
    }

    /// The reactions kept for the bot under `key`, its [`key`].
    pub fn load(key: Option<&str>) -> Self {
        let mut picked = Picked {
            file: key.and_then(Self::path),
            ..Picked::default()
        };
        picked.refresh();
        picked
    }

    /// `by`'s reaction to the person's message at `node` kept, or taken
    /// off, as [`answer`]'s write would.
    #[cfg(test)]
    pub fn set(&mut self, node: i64, by: &str, emoji: &str, remove: bool) {
        let at = self.on.entry(node).or_default();
        at.retain(|(b, e)| !(b == by && e == emoji));
        if !remove {
            at.push((by.to_owned(), emoji.to_owned()));
        }
    }

    /// Who reacted with what to the person's message at `node`.
    pub fn on(&self, node: i64) -> &[(String, String)] {
        self.on.get(&node).map_or(&[], Vec::as_slice)
    }

    /// Reads the file again when it changed since: the reactions it holds
    /// now that it did not, and those it no longer holds, by node, each
    /// with whether it was added.
    pub fn refresh(&mut self) -> Vec<(i64, String, String, bool)> {
        let Some(file) = &self.file else {
            return Vec::new();
        };
        let Some((modified, now)) = read_if_changed(file, self.read) else {
            return Vec::new();
        };
        self.apply_read(modified, now)
    }

    /// Starts an off-thread check of the reactions file if one is not already
    /// running, waking the UI loop via `drawing::ring()` if it changed.
    pub fn kick_refresh(&mut self) {
        if self.pending.is_some() {
            return;
        }
        let Some(file) = self.file.clone() else {
            return;
        };
        let prev = self.read;
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.pending = Some(rx);
        handle.spawn_blocking(move || {
            let changed = read_if_changed(&file, prev);
            let ring = changed.is_some();
            let _ = tx.send(changed);
            if ring {
                crate::drawing::ring();
            }
        });
    }

    /// Applies the result of a completed off-thread refresh check, if ready.
    pub fn take_refreshed(&mut self) -> Vec<(i64, String, String, bool)> {
        let Some(rx) = &self.pending else {
            return Vec::new();
        };
        match rx.try_recv() {
            Ok(Some((modified, now))) => {
                self.pending = None;
                self.apply_read(modified, now)
            }
            Ok(None) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.pending = None;
                Vec::new()
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => Vec::new(),
        }
    }

    fn apply_read(
        &mut self,
        modified: std::time::SystemTime,
        now: PickedMap,
    ) -> Vec<(i64, String, String, bool)> {
        self.read = Some(modified);
        let gone = |from: &PickedMap, to: &PickedMap, added: bool| {
            (from.iter())
                .flat_map(|(node, on)| on.iter().map(move |(by, emoji)| (*node, by, emoji)))
                .filter(|(node, by, emoji)| {
                    !(to.get(node).into_iter().flatten()).any(|(b, e)| b == *by && e == *emoji)
                })
                .map(|(node, by, emoji)| (node, by.clone(), emoji.clone(), added))
                .collect::<Vec<_>>()
        };
        let mut changed = gone(&now, &self.on, true);
        changed.extend(gone(&self.on, &now, false));
        self.on = now;
        changed
    }

    /// Keeps `by`'s reaction to the person's message at `node` in the bot
    /// under `key`, or takes it off.
    pub fn apply(key: &str, node: i64, by: &str, emoji: &str, remove: bool) -> Result<(), String> {
        let file = Self::path(key).ok_or("HOME is not set")?;
        Self::apply_in(&file, node, by, emoji, remove)
    }

    fn apply_in(file: &Path, node: i64, by: &str, emoji: &str, remove: bool) -> Result<(), String> {
        let failed = |e: std::io::Error| format!("{}: {e}", file.display());
        let mut on: BTreeMap<i64, Vec<(String, String)>> = std::fs::read(file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let at = on.entry(node).or_default();
        at.retain(|(b, e)| !(b == by && e == emoji));
        if !remove {
            at.push((by.to_owned(), emoji.to_owned()));
        }
        if at.is_empty() {
            on.remove(&node);
        }
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir).map_err(failed)?;
        }
        let json = serde_json::to_vec(&on).map_err(|e| e.to_string())?;
        let next = file.with_extension("json.next");
        std::fs::write(&next, json).map_err(failed)?;
        std::fs::rename(&next, file).map_err(failed)
    }
}

fn read_if_changed(
    file: &Path,
    prev: Option<std::time::SystemTime>,
) -> Option<(std::time::SystemTime, PickedMap)> {
    let modified = std::fs::metadata(file).and_then(|m| m.modified()).ok()?;
    if Some(modified) == prev {
        return None;
    }
    let now: PickedMap = std::fs::read(file)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    Some((modified, now))
}

/// A `react` call of `by`'s, answered: one naming another agent `bot`
/// is kept under the person's newest message there as the call is made,
/// for `bot`'s window to draw. Which message it is for is a fact of that
/// moment, so it is kept where the call lands, and no one watches the
/// stream for it: Sonny's tool host answers it itself, as it takes it,
/// one at a time. Only within one project, never on itself: a project
/// inside another is one of its own. One on the caller's own messages is
/// the call itself, which its window draws.
pub async fn answer(
    client: &Client,
    store: &Path,
    by: &str,
    arguments: &Value,
) -> Result<String, (&'static str, String)> {
    let (Some((emoji, remove)), Some(bot)) = (call(arguments), target(arguments)) else {
        return Ok("Done.".to_owned());
    };
    // One at a time: each rewrites the file the last one wrote.
    static WRITING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _writing = WRITING.lock().await;
    let Some((id, node)) = picks(client, by, bot)
        .await
        .map_err(|e| ("react_unread", e))?
    else {
        return Err((
            "react_refused",
            format!("{bot} is not another agent of your project with a message of the person's"),
        ));
    };
    let store = std::fs::canonicalize(store).unwrap_or_else(|_| store.to_owned());
    Picked::apply(&key(&store, id), node, by, &emoji, remove).map_err(|e| ("react_unread", e))?;
    Ok("Done.".to_owned())
}

/// What `by`'s reaction naming `bot` lands on: `bot`'s id and the person's
/// newest message there; none when it lands nowhere.
async fn picks(client: &Client, by: &str, bot: &str) -> Result<Option<(i64, i64)>, String> {
    if by == bot {
        return Ok(None);
    }
    let (Some(theirs), Some(ours)) = (project(client, bot).await, project(client, by).await) else {
        return Ok(None);
    };
    if theirs != ours {
        return Ok(None);
    }
    let record = (client.request("inspect", json!({"bot": bot})).await).map_err(|e| e.code)?;
    let Some(id) = record["bot_id"].as_i64() else {
        return Ok(None);
    };
    match newest_said(client, bot).await {
        Ok(node) => Ok(node.map(|node| (id, node))),
        Err(()) => Err(format!("{bot}: its history did not read")),
    }
}

/// The project `bot` is in: the longest start of its name whose lead the
/// daemon has.
async fn project<'a>(client: &Client, bot: &'a str) -> Option<&'a str> {
    for (at, _) in bot.match_indices('.').rev() {
        let start = &bot[..at];
        let lead = json!({"bot": format!("{start}.lead")});
        if client.request("inspect", lead).await.is_ok() {
            return Some(start);
        }
    }
    None
}

/// The person's newest message in `bot`: one no agent or client sent,
/// with words of theirs, not only tool results, and no reaction of theirs.
/// Read newest first, as far back as a long turn of tool calls reaches;
/// an error when the daemon did not answer.
async fn newest_said(client: &Client, bot: &str) -> Result<Option<i64>, ()> {
    const READ: usize = 2000;
    let (mut from, mut read) = (Value::Null, 0);
    while read < READ {
        let page = client
            .request(
                "history_nodes",
                json!({"bot": bot, "from": from, "limit": 200}),
            )
            .await
            .map_err(drop)?;
        let nodes: Vec<i64> = (page["nodes"].as_array().into_iter().flatten())
            .filter_map(|n| n["node"].as_i64())
            .collect();
        read += nodes.len();
        let paged = nodes.is_empty();
        let mut next = 0;
        while next < nodes.len() {
            let wanted = &nodes[next..(next + 100).min(nodes.len())];
            let items = client
                .request("history_items", json!({"bot": bot, "nodes": wanted}))
                .await
                .map_err(drop)?;
            // Fewer than asked when they are large; at least one.
            let items = items["items"].as_array().cloned().unwrap_or_default();
            if items.is_empty() {
                return Ok(None);
            }
            next += items.len();
            if let Some(node) = items.iter().find_map(said_by_person) {
                return Ok(Some(node));
            }
        }
        from = page["next_from"].clone();
        if from.is_null() || paged {
            return Ok(None);
        }
    }
    Ok(None)
}

/// The node of a history entry the person wrote: words of theirs, as an
/// Anthropic tool result is a user message too. The note the daemon
/// leaves after a stopped turn is no one's words.
pub fn said_by_person(entry: &Value) -> Option<i64> {
    let item = &entry["item"];
    let words = crate::responses(item)
        .into_iter()
        .any(|said| said["role"] == "user" && !crate::text(&said).trim().is_empty());
    (entry["from"].is_null()
        && entry["origin"].is_null()
        && entry["person"].is_null()
        && entry["stop_note"] != true
        && words
        && !is_reaction(&crate::text(item)))
    .then(|| entry["node"].as_i64())
    .flatten()
}

/// Whether a call's kept result is the daemon refusing it.
pub fn refused(output: &Value) -> bool {
    output["output"].as_str().is_some_and(refused_text)
}

/// Whether a call's result, as its text, is the daemon refusing it.
pub fn refused_text(output: &str) -> bool {
    serde_json::from_str::<Value>(output).is_ok_and(|result| result.get("error").is_some())
}

/// `on` after a call: the emoji added, or taken off.
pub fn apply(on: &mut Vec<String>, emoji: &str, remove: bool) {
    on.retain(|e| e != emoji);
    if !remove {
        on.push(emoji.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn a_reaction_naming_another_agent_lands_on_the_person_s_newest_words_in_its_project() {
        let ids = [
            ("calc.lead", 1),
            ("calc.speed", 2),
            ("ws.lead", 3),
            ("ws.fix", 4),
            ("ws.web.lead", 5),
            ("ws.web.fix", 6),
        ];
        let client = crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
            Some("inspect") => match ids.iter().find(|(name, _)| asked["bot"] == *name) {
                Some((_, id)) => json!({"bot_id": id}),
                None => json!({"error": "bot_not_found", "detail": "no such bot"}),
            },
            // Newest first: another agent's message, then the person's.
            Some("history_nodes") => json!({"nodes": [{"node": 12}, {"node": 9}], "next_from": null}),
            Some("history_items") => json!({"items": [
                {"node": 12, "from": {"bot": "calc.lead"},
                    "item": {"role": "user", "content": [{"type": "input_text", "text": "go"}]}},
                {"node": 9,
                    "item": {"role": "user", "content": [{"type": "input_text", "text": "add color"}]}}]}),
            _ => json!({"error": {"code": "unexpected", "message": asked.to_string()}}),
        })
        .await;
        assert_eq!(
            picks(&client, "calc.lead", "calc.speed").await,
            Ok(Some((2, 9)))
        );
        // Not on itself, nor outside its project.
        assert_eq!(picks(&client, "calc.lead", "calc.lead").await, Ok(None));
        assert_eq!(picks(&client, "calc.lead", "ws.fix").await, Ok(None));
        // A project inside another is a project of its own.
        assert_eq!(picks(&client, "ws.web.lead", "ws.fix").await, Ok(None));
        assert_eq!(picks(&client, "ws.lead", "ws.web.fix").await, Ok(None));
        assert_eq!(
            picks(&client, "ws.web.lead", "ws.web.fix").await,
            Ok(Some((6, 9)))
        );
        assert_eq!(picks(&client, "ws.lead", "ws.fix").await, Ok(Some((4, 9))));
        // An agent that is gone takes none.
        assert_eq!(picks(&client, "calc.lead", "calc.gone").await.ok(), None);
        // The answer: one on the caller's own messages is the call itself,
        // one that lands nowhere is refused, so the agent knows.
        let store = Path::new("/nonexistent/state.sqlite");
        let own = json!({"emoji": "👀"});
        assert_eq!(
            answer(&client, store, "calc.lead", &own).await,
            Ok("Done.".into())
        );
        let outside = json!({"emoji": "👀", "agent": "ws.fix"});
        let refused = answer(&client, store, "calc.lead", &outside).await;
        assert_eq!(refused.map_err(|e| e.0), Err("react_refused"));
    }

    #[test]
    fn a_lead_s_reaction_lands_on_words_the_person_wrote() {
        let said = |item: Value, extra: Value| {
            let mut entry = json!({"node": 7, "item": item});
            entry
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            said_by_person(&entry)
        };
        let words =
            json!({"role": "user", "content": [{"type": "input_text", "text": "add color"}]});
        assert_eq!(said(words.clone(), json!({})), Some(7));
        // An Anthropic tool result is a user message with no words of theirs.
        let result = json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t1", "content": "ok"}]});
        assert_eq!(said(result, json!({})), None);
        // Another agent's prompt, or a client's, is not the person's.
        assert_eq!(
            said(words.clone(), json!({"from": {"bot": "calc.lead"}})),
            None
        );
        assert_eq!(said(words.clone(), json!({"origin": "lookout"})), None);
        // Nor is the note the daemon leaves after a stopped turn.
        assert_eq!(said(words, json!({"stop_note": true})), None);
        assert_eq!(
            said(
                json!({"role": "assistant", "content": [{"type": "output_text", "text": "hi"}]}),
                json!({})
            ),
            None
        );
    }

    #[tokio::test]
    async fn a_lead_s_reaction_in_a_task_is_kept_by_the_person_s_message_and_read_once() {
        let dir = std::env::temp_dir().join(format!("sonny-picked-{}", std::process::id()));
        let file = dir.join("t.by.json");
        let mut picked = Picked {
            file: Some(file.clone()),
            ..Picked::default()
        };
        assert!(picked.refresh().is_empty());
        Picked::apply_in(&file, 12, "calc.lead", "👀", false).unwrap();
        picked.kick_refresh();
        picked.kick_refresh();
        let changes = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let changes = picked.take_refreshed();
                if picked.pending.is_none() {
                    break changes;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(changes, [(12, "calc.lead".into(), "👀".into(), true)]);
        assert!(picked.refresh().is_empty());
        assert_eq!(picked.on(12), [("calc.lead".into(), "👀".into())]);
        // Taken off again, it is gone, and read as taken back once.
        std::thread::sleep(std::time::Duration::from_millis(5));
        Picked::apply_in(&file, 12, "calc.lead", "👀", true).unwrap();
        assert_eq!(
            picked.refresh(),
            [(12, "calc.lead".into(), "👀".into(), false)]
        );
        assert!(picked.refresh().is_empty());
        assert!(picked.on(12).is_empty());
        let target = |arguments: Value| target(&arguments).map(str::to_owned);
        assert_eq!(
            target(json!({"emoji": "👀", "agent": "calc.tui"})).as_deref(),
            Some("calc.tui")
        );
        assert_eq!(target(json!({"emoji": "👀", "agent": " "})), None);
        assert_eq!(target(json!({"emoji": "👀"})), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn reaction(id: i64, node: i64, key: &str, off: bool) -> Value {
        let mut body = json!({"key": key});
        if off {
            body["off"] = json!(true);
        }
        json!({"id": id, "kind": KIND, "node": node, "at": node, "body": body})
    }

    #[test]
    fn a_reply_holds_the_latest_of_each_emoji_whatever_order_they_are_read_in() {
        let written = [
            reaction(1, 7, "👍", false),
            reaction(2, 7, "🎉", false),
            reaction(3, 9, "👀", false),
            reaction(4, 9, "👀", true),
            reaction(5, 7, "👍", true),
            reaction(6, 7, "👍", false),
        ];
        // Every order of reading folds to what was written last.
        for shift in 0..written.len() {
            let mut kept = Reactions::default();
            for relation in written.iter().cycle().skip(shift).take(written.len() * 2) {
                kept.read(relation);
            }
            assert_eq!(kept.on(7), ["🎉", "👍"], "{shift}");
            assert!(kept.on(9).is_empty());
        }
        let mut kept = Reactions::default();
        assert_eq!(kept.read(&written[0]), Some(7));
        assert_eq!(kept.read(&written[0]), None, "read again, nothing changes");
        assert_eq!(
            kept.read(&json!({"id": 9, "kind": "answer", "node": 7})),
            None
        );
    }

    #[test]
    fn a_write_still_out_shows_until_it_comes_back_or_fails() {
        let mut kept = Reactions::default();
        kept.read(&reaction(1, 7, "👍", false));
        let off = kept.want(7, "👍", false);
        let on = kept.want(7, "🎉", true);
        assert_eq!(kept.on(7), ["🎉"]);
        // Taken off as asked: the relation it wrote stands.
        kept.written(7, off, &[reaction(2, 7, "👍", true)]);
        assert_eq!(kept.on(7), ["🎉"]);
        // Refused: as before it was asked.
        kept.written(7, on, &[]);
        assert!(kept.on(7).is_empty());
        // Put on and then off again when the bot could not be told.
        let told = kept.want(7, "🚀", true);
        kept.written(
            7,
            told,
            &[reaction(3, 7, "🚀", false), reaction(4, 7, "🚀", true)],
        );
        assert!(kept.on(7).is_empty());
    }

    #[tokio::test]
    async fn the_reactions_windows_kept_in_files_are_written_as_relations_once() {
        let home =
            std::env::temp_dir().join(format!("sonny-reactions-backfill-{}", std::process::id()));
        let store = Path::new("/stores/state.sqlite");
        let dir = home.join(".agent/sonny/reactions");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{}.json", key(store, 3))),
            r#"{"4": ["👍", "🎉"], "9": ["👀"]}"#,
        )
        .unwrap();
        // Another store's bot of the same id keeps its own.
        std::fs::write(
            dir.join(format!("{}.json", key(Path::new("/other.sqlite"), 3))),
            r#"{"5": ["🚀"]}"#,
        )
        .unwrap();
        let related = Arc::new(Mutex::new(Vec::new()));
        let seen = related.clone();
        let client = crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
            Some("bots") => json!({"bots": [{"name": "shop.lead", "bot_id": 3},
                {"name": "shop.fix", "bot_id": 4}], "next_after": null}),
            Some("relate") => {
                seen.lock().unwrap().push(asked.clone());
                match asked["at"].as_i64() {
                    // Undone since: the history no longer holds it.
                    Some(9) => {
                        json!({"error": {"code": "item_not_in_bot_history", "message": "no"}})
                    }
                    _ => json!({"relation": {}}),
                }
            }
            _ => json!({}),
        })
        .await;
        assert!(backfill(&client, &home, store).await);
        // The requests, without the number each went under.
        let taken = || -> Vec<Value> {
            let mut taken = std::mem::take(&mut *related.lock().unwrap());
            for request in &mut taken {
                request.as_object_mut().unwrap().remove("id");
            }
            taken
        };
        let first = taken();
        let said: Vec<(&str, i64, &str)> = (first.iter())
            .map(|r| {
                (
                    r["bot"].as_str().unwrap(),
                    r["at"].as_i64().unwrap(),
                    r["body"]["key"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            said,
            [
                ("shop.lead", 4, "👍"),
                ("shop.lead", 4, "🎉"),
                ("shop.lead", 9, "👀")
            ]
        );
        assert_eq!(first[0]["target"], json!({"node": 4}));
        assert_eq!(first[0]["kind"], KIND);
        // Run again, the same requests: the daemon writes nothing new.
        assert!(backfill(&client, &home, store).await);
        assert_eq!(taken(), first);
        // A file that cannot be read is read again on the next start; one
        // that does not parse is said once and counted done.
        let file = dir.join(format!("{}.json", key(store, 4)));
        std::fs::create_dir(&file).unwrap();
        assert!(!backfill(&client, &home, store).await);
        std::fs::remove_dir(&file).unwrap();
        std::fs::write(&file, "{").unwrap();
        assert!(backfill(&client, &home, store).await);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn the_bot_is_told_which_reply_unless_it_is_the_last() {
        assert_eq!(message("👍", None), "👍");
        let older = message("🎉", Some("Merged it."));
        assert_eq!(older, "> Merged it.\n\n🎉");
        assert!(is_reaction("👍") && is_reaction(&older));
        for text in ["> Merged it.\n\nnice", "> a\nb\n\n👍", "ok 👍"] {
            assert!(!is_reaction(text), "{text:?}");
        }
    }

    #[test]
    fn reactions_are_kept_by_store_and_bot_id() {
        let key = key(Path::new("/home/me/.agent/state.sqlite"), 7);
        assert_eq!(
            key,
            super::key(Path::new("/home/me/.agent/state.sqlite"), 7)
        );
        assert!(key.ends_with("-7") && key.len() == 18, "{key}");
        assert_ne!(
            key,
            super::key(Path::new("/home/me/.agent/state.sqlite"), 8)
        );
        assert_ne!(key, super::key(Path::new("/tmp/other.sqlite"), 7));
    }

    #[test]
    fn a_refused_call_is_told_from_a_taken_one() {
        assert!(!refused(&json!({"output": "Done."})));
        assert!(refused(
            &json!({"output": "{\"error\":\"invalid_arguments\"}"})
        ));
    }
}
