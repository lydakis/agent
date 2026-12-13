//! Links: this machine's browser, MCP servers and opens, used by the agents
//! of a host over SSH, as `[sonny.links.NAME]` says. The linked machine
//! dials: its tool host keeps `ssh HOST sonny link serve MACHINE` running
//! and answers what comes down it, so the host needs no port, no
//! forwarding and no setting of its sshd, and nothing of the link is left
//! there when the machine sleeps.
//!
//! There, `sonny link serve` listens on `~/.agent/links/MACHINE.sock` for
//! that machine's tool host and window. An agent's sandbox reaches Unix
//! sockets once it reaches the network, so the socket alone proves
//! nothing: each connection first writes a file the server names into
//! `~/.agent/links/.proof`, which no sandboxed command writes, so only
//! the person's own programs send calls, and every call goes through its
//! agent's gate there. What a call asks to confirm comes back up the link
//! to that gate.
//!
//! Each side speaks frames ([`codec`]): JSON, or JSON and the raw bytes
//! it carries, a file, a picture or audio, as they are.
//! Down the SSH session, each call carries the number the server gave it.
mod codec;
pub mod voice;

use crate::exec::Steps;
use codec::{EncodedFrame, Frame, Payload};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

/// What the two ends of a link speak: one that speaks another is refused,
/// so both run a Sonny built from the same commit, or near it.
pub const PROTOCOL: u64 = 2;

/// A decoded link message: JSON metadata plus an optional raw binary
/// attachment carried without base64 on the wire.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Message {
    pub(crate) value: Value,
    pub(crate) bin: Vec<u8>,
}

impl Message {
    pub(crate) fn json(value: Value) -> Self {
        Self {
            value,
            bin: Vec::new(),
        }
    }

    pub(crate) fn with_bin(value: Value, bin: Vec<u8>) -> Self {
        Self { value, bin }
    }
}

impl From<Value> for Message {
    fn from(value: Value) -> Self {
        Self::json(value)
    }
}

/// How long a machine has to take a call before it counts as not
/// connected, and a connection to prove itself.
const ACK: Duration = Duration::from_secs(3);
/// How often the lender says it is there, and how long the other end
/// waits without a word before it lets go: a machine asleep never says so.
const PING: Duration = Duration::from_secs(15);
const SILENT: Duration = Duration::from_secs(45);
/// The waits between dials, doubled from the first while each fails soon,
/// started over after a link that held.
const BACKOFF: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(60);
const HEALTHY: Duration = Duration::from_secs(60);
/// The largest frame either end reads: a file opened there, with its JSON.
pub(crate) const LINE_BYTES: usize = 48 << 20;
/// The most bytes of payloads either end holds queued to send: the
/// longest frame. Frames up to `SMALL` go ahead of them, whatever waits.
const QUEUED_BYTES: usize = LINE_BYTES;
const SMALL: usize = 64 << 10;
/// Room for two maximum-sized transfers in each direction. A forwarded
/// local reply holds only its encoded capacity while its caller reads.
const BULK_BYTES: usize = 2 * LINE_BYTES;
/// How many calls of the host's agents a machine runs at once unless its
/// link says, for each of its CPUs.
const CALLS_PER_CPU: usize = 4;
/// The largest file opened on another machine.
const OPEN_BYTES: usize = 32 << 20;
/// The files opened on another machine: what a viewer shows, never what
/// runs.
const VIEWED: [&str; 14] = [
    "png", "jpg", "jpeg", "gif", "webp", "heic", "bmp", "tiff", "pdf", "txt", "md", "csv", "log",
    "json",
];

/// The codes a call's error may carry back, as typed here.
const CODES: [&str; 15] = [
    "tool_refused",
    "voice_refused",
    "browser_refused",
    "desktop_refused",
    "exec_refused",
    "open_refused",
    "file_refused",
    "timed_out",
    "not_connected",
    "no_machine",
    "link_refused",
    "caller_unknown",
    "escalation_refused",
    "link_busy",
    "tool_outcome_unknown",
];

type Failed = (&'static str, String);

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// Where the machines linked here keep their sockets and what they lend.
pub(crate) fn here() -> Option<PathBuf> {
    Some(home()?.join(".agent/links"))
}

/// Where this machine's own links say how they stand.
fn mine() -> Option<PathBuf> {
    Some(home()?.join(".agent/sonny/links"))
}

/// `dir`, made if need be, that only the person reads.
pub(crate) fn private(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Writes `text` to `path` whole, through a file beside it.
fn replace(path: &Path, text: &str) -> std::io::Result<()> {
    let partial = path.with_extension(format!("{}.partial", std::process::id()));
    std::fs::write(&partial, text)?;
    std::fs::rename(&partial, path)
}

/// A machine linked here, as it last said what it lends.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Machine {
    pub name: String,
    /// What it calls itself whatever its name, when it says.
    pub id: Option<String>,
    /// Whether its browser runs commands sent here.
    pub browser: bool,
    /// Whether that browser takes the files of an `upload` sent with the
    /// call, which a Sonny from before it did refuses as outside a folder.
    pub uploads: bool,
    /// Whether that browser starts on a profile kept for the person there.
    pub signed_in: bool,
    /// Whether that profile takes the person's own sign-ins as it starts,
    /// rather than keeping those made in it.
    pub copies_signins: bool,
    /// Whether its desktop runs commands sent here.
    pub desktop: bool,
    /// Whether it opens links and files sent to it.
    pub open: bool,
    /// Whether it hands over a file dropped from it and its clipboard's
    /// picture, for the person at it whose window is here.
    pub files: bool,
    /// Whether it lends its mic and speaker to `/voice` in a window here
    /// of the person at it: Sonny's voice helper is there.
    pub voice: bool,
    /// The address its link's SSH session comes from, as this machine sees
    /// it.
    pub from: Option<String>,
    /// Its MCP servers, by name.
    pub servers: BTreeMap<String, Lent>,
    /// The Sonny it runs ([`build`]); null for one from before they said.
    pub build: Value,
    /// Whether it upgrades to match this machine, as its link says.
    pub upgrade: bool,
    /// Whether it runs the agents' shell and file tools sent here, and
    /// how: none while Agent is not there.
    pub shell: Option<Shell>,
}

/// How a machine runs the shell and file tools of the agents linked to
/// it: in its sandbox, writing only `writable`, from the first of them
/// (else its home, `start`), reaching the network when `network`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Shell {
    pub writable: Vec<String>,
    pub start: String,
    pub network: bool,
}

/// An MCP server of another machine: what it says of itself, and its tools
/// as it last listed them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Lent {
    pub description: Option<String>,
    pub tools: Vec<Value>,
}

impl Machine {
    fn of(name: &str, said: &Value) -> Machine {
        let servers = (said["servers"].as_object().into_iter().flatten())
            .map(|(server, lent)| {
                let lent = Lent {
                    description: lent["description"].as_str().map(str::to_owned),
                    tools: lent["tools"].as_array().cloned().unwrap_or_default(),
                };
                (server.clone(), lent)
            })
            .collect();
        Machine {
            name: name.to_owned(),
            id: said["id"].as_str().map(str::to_owned),
            browser: said["browser"] == true,
            uploads: said["uploads"] == true,
            signed_in: said["signed_in"] == true,
            copies_signins: said["signins"] == "copied",
            desktop: said["desktop"] == true,
            open: said["open"] == true,
            files: said["files"] == true,
            voice: said["voice"] == true,
            from: said["from"].as_str().map(str::to_owned),
            servers,
            build: said["build"].clone(),
            upgrade: said["upgrade"] == true,
            shell: said["shell"].is_object().then(|| Shell {
                writable: (said["shell"]["writable"].as_array().into_iter().flatten())
                    .filter_map(|folder| folder.as_str().map(str::to_owned))
                    .collect(),
                start: said["shell"]["start"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                network: said["shell"]["network"] == true,
            }),
        }
    }
}

/// The machines linked here, by name: each stays, with what it lends, while
/// it is away, so its agents' tools stay as they are.
pub fn machines() -> Vec<Machine> {
    here().map_or_else(Vec::new, |dir| machines_in(&dir))
}

/// [`machines`], kept in `dir`.
fn machines_in(dir: &Path) -> Vec<Machine> {
    let mut machines: Vec<Machine> = (std::fs::read_dir(dir).into_iter().flatten().flatten())
        .filter_map(|entry| {
            let name = entry
                .file_name()
                .to_str()?
                .strip_suffix(".json")?
                .to_owned();
            agent_client::config::named(&name).then_some(())?;
            let said: Value = serde_json::from_slice(&std::fs::read(entry.path()).ok()?).ok()?;
            Some(Machine::of(&name, &said))
        })
        .collect();
    machines.sort_by(|a, b| a.name.cmp(&b.name));
    machines
}

/// When `machine` last said a word here, in milliseconds.
fn seen(machine: &str) -> Option<u64> {
    seen_in(&here()?, machine)
}

/// [`seen`], kept in `dir`.
fn seen_in(dir: &Path, machine: &str) -> Option<u64> {
    let text = std::fs::read_to_string(dir.join(format!("{machine}.seen"))).ok()?;
    text.trim().parse().ok()
}

/// Whether `machine` is connected: its session is serving here, and has
/// heard from it lately. A session ends by removing its socket, so one
/// just ended is not connected however lately it heard, and one just
/// started is not until it hears, so a session refused at once
/// ([`refuse`]) never is.
fn up(machine: &str) -> bool {
    here().is_some_and(|dir| up_in(&dir, machine))
}

/// [`up`], kept in `dir`: when the session serving it started, while it
/// is connected.
fn up_in(dir: &Path, machine: &str) -> bool {
    since_in(dir, machine).is_some()
}

/// When the session serving `machine` in `dir` started, in milliseconds,
/// while it is connected.
fn since_in(dir: &Path, machine: &str) -> Option<u64> {
    let socket = std::fs::metadata(dir.join(format!("{machine}.sock"))).ok()?;
    let heard = seen_in(dir, machine)?;
    let started = socket
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis() as u64;
    (heard >= started && now_ms().saturating_sub(heard) < SILENT.as_millis() as u64)
        .then_some(started)
}

/// What `machine`'s record `kind` in `dir` says: null while there is none.
fn said_in(dir: &Path, machine: &str, kind: &str) -> Value {
    (std::fs::read(dir.join(format!("{machine}.{kind}"))).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Why a session ends that hears nothing from its machine for too long.
fn quiet_why() -> String {
    format!("nothing came from it for {} s", SILENT.as_secs())
}

/// Why the session that served `machine` in `dir` ended, while it is not
/// connected: as the session said as it ended, or, while its socket is
/// still there, its silence, which ends it within seconds.
fn why_down(dir: &Path, machine: &str) -> Option<String> {
    let ended = said_in(dir, machine, "ended");
    // One that ended before the session last heard ended another session.
    if ended["heard"].as_u64() == seen_in(dir, machine)
        && let Some(why) = ended["why"].as_str()
    {
        return Some(why.to_owned());
    }
    dir.join(format!("{machine}.sock")).exists().then(quiet_why)
}

/// Why a machine whose hello says link protocol `there`, or none, is
/// refused here.
fn apart(there: Option<u64>) -> String {
    let which = match there {
        Some(there) if there < PROTOCOL => "an older",
        Some(_) => "a newer",
        None => "another",
    };
    let there = there.map_or("none".to_owned(), |there| there.to_string());
    format!(
        "it runs {which} Sonny (link protocol {there}, here {PROTOCOL}): run the same Sonny on both"
    )
}

/// Say that the session serving `machine` in `dir` on the socket `ours`
/// was refused, and why: it never counted as connected, so when the
/// machine was last heard is put back as it was before the session,
/// `prior`. Once another session took its place, that one speaks.
fn refuse(dir: &Path, machine: &str, ours: Option<u64>, prior: Option<u64>, why: &str) {
    use std::os::unix::fs::MetadataExt;
    let socket = std::fs::metadata(dir.join(format!("{machine}.sock")));
    if socket.map(|m| m.ino()).ok() != ours {
        return;
    }
    let ended = json!({"at": now_ms(), "heard": prior, "why": why});
    let _ = replace(&dir.join(format!("{machine}.ended")), &ended.to_string());
    let seen = dir.join(format!("{machine}.seen"));
    let _ = match prior {
        Some(ms) => replace(&seen, &ms.to_string()),
        None => std::fs::remove_file(&seen),
    };
}

/// What `machine` said in `dir` as it last came back, and why the session
/// before ended here, each when: none when it never said.
fn back_in(dir: &Path, machine: &str) -> Option<String> {
    let away = said_in(dir, machine, "away");
    let back = away["back"].as_u64()?;
    let mut said = String::new();
    let ended = said_in(dir, machine, "ended");
    if let (Some(at), Some(why)) = (ended["at"].as_u64(), ended["why"].as_str()) {
        said = format!("ended {}: {why} · ", ago(at));
    }
    said += &format!(
        "back {} after {} away; its last dial said: {}",
        ago(back),
        span(back.saturating_sub(away["since"].as_u64().unwrap_or(back))),
        away["error"].as_str().unwrap_or("nothing")
    );
    Some(said)
}

/// What Sonny's own `links` source says since its last look: a line for
/// each machine linked here that came or went, the machine its topic.
/// `cursor` is the source's own folder, where how each machine stood is
/// kept; the first look tells none, so a new store is not told the past.
pub fn news(cursor: &Path) -> crate::lookout::sources::News {
    here().map_or_else(Default::default, |dir| news_in(&dir, cursor))
}

fn news_in(dir: &Path, cursor: &Path) -> crate::lookout::sources::News {
    let path = cursor.join("read.json");
    let first = !path.exists();
    let had: serde_json::Map<String, Value> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    let mut now = serde_json::Map::new();
    let mut lines = Vec::new();
    for machine in machines_in(dir) {
        let name = machine.name;
        let since = since_in(dir, &name);
        let state = if since.is_some() { "up" } else { "down" };
        let was = had.get(&name);
        let was_state = was.and_then(|was| was["state"].as_str());
        // Each change of state is counted, so a machine that comes back on
        // the same connection is news again, and a look told again before
        // the lookout keeps it gives the same ID.
        let changes = was.and_then(|was| was["changes"].as_u64()).unwrap_or(0);
        if was_state == Some(state) {
            now.insert(name, json!({"state": state, "changes": changes}));
            continue;
        }
        let changes = changes + 1;
        now.insert(name.clone(), json!({"state": state, "changes": changes}));
        // A machine first linked, or linked again after it was forgotten,
        // tells that it came, never that it is away.
        let new = was_state.is_none_or(|was| was == "gone");
        if first || (new && state == "down") {
            continue;
        }
        let id = format!("{name}/{state}/{changes}");
        let line = match since {
            Some(_) => json!({"id": id, "topic": name, "text": "connected", "state": "up"}),
            None => {
                let mut text = seen_in(dir, &name).map_or_else(
                    || "not connected".to_owned(),
                    |ms| format!("not connected, last heard {}", ago(ms)),
                );
                if let Some(why) = why_down(dir, &name) {
                    text = format!("{text}: {why}");
                }
                json!({"id": id, "topic": name, "text": text, "state": "down"})
            }
        };
        lines.push(line.to_string());
    }
    // A machine forgotten or renamed while connected tells that it went.
    // The cursor keeps its count as gone, so linked again under the name
    // its events never take an ID one of its past ones had.
    for (name, was) in &had {
        if now.contains_key(name) || first {
            continue;
        }
        // Only a record surely gone: one unread this look keeps its state.
        let gone = std::fs::metadata(dir.join(format!("{name}.json")))
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
        if !gone {
            now.insert(name.clone(), was.clone());
            continue;
        }
        let changes = was["changes"].as_u64().unwrap_or(0);
        if was["state"] != "up" {
            now.insert(name.clone(), json!({"state": "gone", "changes": changes}));
            continue;
        }
        let changes = changes + 1;
        now.insert(name.clone(), json!({"state": "gone", "changes": changes}));
        lines.push(
            json!({"id": format!("{name}/down/{changes}"), "topic": name,
                "text": "no longer linked", "state": "down"})
            .to_string(),
        );
    }
    let changed = first || now != had;
    crate::lookout::sources::News {
        lines,
        read: changed.then_some((path, now)),
    }
}

/// How long ago `ms` was, in a few words.
fn ago(ms: u64) -> String {
    match now_ms().saturating_sub(ms) {
        0..60_000 => "just now".into(),
        past => format!("{} ago", span(past)),
    }
}

/// `ms` milliseconds, in a few words.
fn span(ms: u64) -> String {
    let secs = ms / 1000;
    match secs {
        0..60 => format!("{secs} s"),
        60..3600 => format!("{} min", secs / 60),
        3600..86400 => format!("{} h", secs / 3600),
        _ => format!("{} days", secs / 86400),
    }
}

/// `machine`, linked in `dir`, is not connected: why, once it is down,
/// and when it last was.
fn not_connected(dir: &Path, machine: &str) -> Failed {
    let why = match up_in(dir, machine) {
        false => why_down(dir, machine).map_or_else(String::new, |why| format!(": {why}")),
        true => String::new(),
    };
    let last = match seen_in(dir, machine) {
        Some(ms) => format!("; it was last connected {}", ago(ms)),
        None => String::new(),
    };
    (
        "not_connected",
        format!("{machine} is not connected{why}{last}"),
    )
}

/// A call sent to `machine` whose end never came back: it may have run,
/// in part or whole, or not at all.
fn unknown(machine: &str, how: &str) -> Failed {
    (
        "tool_outcome_unknown",
        format!(
            "{machine} {how}: whether the call ran is not known, so see whether it took effect before making it again"
        ),
    )
}

/// One JSON message from `reader`, at most `max` bytes; none at its end.
/// `heard`, when given, is set to when the last of its bytes came, so a
/// frame that takes long to come still says the other end is there.
async fn line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max: usize,
    heard: Option<&AtomicU64>,
) -> std::io::Result<Option<Value>> {
    Ok(receive(reader, max, heard)
        .await?
        .map(|(msg, _slot)| msg.value))
}

async fn receive<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max: usize,
    heard: Option<&AtomicU64>,
) -> std::io::Result<Option<Received>> {
    match read_frame(reader, max, heard, &INCOMING, None).await? {
        Some(wire) => wire.decode(heard).await.map(Some),
        None => Ok(None),
    }
}

// Reserve a bulk input slot before growing past SMALL. If a decode is
// cancelled its worker keeps the reservation until it drops the bytes.
pub(crate) type BulkSlot = tokio::sync::SemaphorePermit<'static>;
pub(crate) type Received = (Message, Option<BulkSlot>);
// A relay must be able to drain SSH replies even while local uploads
// wait to be forwarded in the other direction.
static INCOMING: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(BULK_BYTES);
static LOCAL_CALLS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(BULK_BYTES);

/// A frame as read: its JSON not yet parsed.
struct WireFrame {
    meta: Vec<u8>,
    /// The bytes of a binary frame; none for a JSON frame.
    body: Vec<u8>,
    slot: Option<BulkSlot>,
}

async fn acquire_slot(
    slots: &'static tokio::sync::Semaphore,
    bytes: usize,
    heard: Option<&AtomicU64>,
) -> BulkSlot {
    if let Some(heard) = heard {
        heard.store(u64::MAX, Ordering::Relaxed);
    }
    let permit = slots
        .acquire_many(bytes.clamp(1, LINE_BYTES) as u32)
        .await
        .unwrap();
    if let Some(heard) = heard {
        heard.store(now_ms(), Ordering::Relaxed);
    }
    permit
}

impl WireFrame {
    /// The frame's message: its JSON parsed, on a codec worker when long.
    async fn decode(self, heard: Option<&AtomicU64>) -> std::io::Result<Received> {
        let Self { meta, body, slot } = self;
        let long = meta.len() > SMALL;
        let parse = move || {
            Ok((
                Message::with_bin(serde_json::from_slice(&meta)?, body),
                slot,
            ))
        };
        if !long {
            return parse();
        }
        if let Some(heard) = heard {
            heard.store(u64::MAX, Ordering::Relaxed);
        }
        let result = codec::work(parse).await;
        if let Some(heard) = heard {
            heard.store(now_ms(), Ordering::Relaxed);
        }
        result
    }
}

async fn read_exact_paced<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut [u8],
    heard: Option<&AtomicU64>,
    idle: Option<Duration>,
    eof_at_start: bool,
) -> std::io::Result<bool> {
    let mut got = 0;
    let mut since_yield = 0;
    while got < buf.len() {
        let available = match idle {
            Some(idle) => tokio::time::timeout(idle, reader.fill_buf()).await??,
            None => reader.fill_buf().await?,
        };
        if let Some(heard) = heard {
            heard.store(now_ms(), Ordering::Relaxed);
        }
        if available.is_empty() {
            return match eof_at_start && got == 0 {
                true => Ok(false),
                false => Err(std::io::ErrorKind::UnexpectedEof.into()),
            };
        }
        let take = available.len().min(buf.len() - got).min(SMALL);
        buf[got..got + take].copy_from_slice(&available[..take]);
        reader.consume(take);
        got += take;
        since_yield += take;
        if since_yield >= 256 << 10 {
            tokio::task::yield_now().await;
            since_yield = 0;
        }
    }
    Ok(true)
}

async fn read_frame<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max: usize,
    heard: Option<&AtomicU64>,
    slots: &'static tokio::sync::Semaphore,
    idle: Option<Duration>,
) -> std::io::Result<Option<WireFrame>> {
    let mut header = [0u8; codec::HEADER_BYTES];
    if !read_exact_paced(reader, &mut header, heard, idle, true).await? {
        return Ok(None);
    }
    let kind = header[0];
    if kind > codec::FLAG_BINARY {
        // Protocol 1 sent a JSON object a line.
        return Err(match kind {
            b'{' => std::io::Error::new(std::io::ErrorKind::InvalidData, codec::OtherProtocol(1)),
            _ => codec::invalid_frame("unknown link frame kind"),
        });
    }
    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len > max.saturating_sub(codec::HEADER_BYTES) {
        return Err(codec::too_long());
    }
    let wire_len = codec::HEADER_BYTES + len;
    let slot = if wire_len > SMALL {
        Some(acquire_slot(slots, wire_len, heard).await)
    } else {
        None
    };
    let (meta_len, body_len) = match kind {
        codec::FLAG_JSON => (len, 0),
        _ => {
            let Some(rest) = len.checked_sub(codec::META_LEN_BYTES) else {
                return Err(codec::invalid_frame("truncated binary link frame header"));
            };
            let mut meta_len = [0u8; codec::META_LEN_BYTES];
            read_exact_paced(reader, &mut meta_len, heard, idle, false).await?;
            let meta_len = u32::from_be_bytes(meta_len) as usize;
            let Some(body_len) = rest.checked_sub(meta_len) else {
                return Err(codec::invalid_frame(
                    "binary link frame metadata exceeds payload length",
                ));
            };
            (meta_len, body_len)
        }
    };
    let mut meta = vec![0u8; meta_len];
    read_exact_paced(reader, &mut meta, heard, idle, false).await?;
    let mut body = vec![0u8; body_len];
    read_exact_paced(reader, &mut body, heard, idle, false).await?;
    Ok(Some(WireFrame { meta, body, slot }))
}

/// The frames from `reader`, each at most `max` bytes, read by a task of
/// their own: a frame half read is never lost to a `select!` that took
/// another branch. They end at the reader's end or its first fault.
fn lines<R: AsyncBufRead + Unpin + Send + 'static>(
    mut reader: R,
    max: usize,
    heard: Option<Arc<AtomicU64>>,
) -> mpsc::Receiver<std::io::Result<Received>> {
    let (tx, rx) = mpsc::channel(4);
    tokio::spawn(async move {
        loop {
            let read = receive(&mut reader, max, heard.as_deref()).await;
            let ended = !matches!(read, Ok(Some(_)));
            let sent = match read {
                Ok(Some(value)) => tx.send(Ok(value)).await,
                Ok(None) => return,
                Err(e) => tx.send(Err(e)).await,
            };
            if ended || sent.is_err() {
                return;
            }
        }
    });
    rx
}

/// What one end sends down the link. Frames of `SMALL` bytes or fewer, the
/// pings, asks, verdicts and cancels, go first; longer ones, calls and
/// their answers, wait for room once `QUEUED_BYTES` are queued, so a slow
/// link holds what is queued for it to that, and its pings and cancels
/// wait behind at most the one frame being written.
///
/// A long call keeps its place behind the long frames before it, so its
/// cancel, which would go ahead of it, takes it out of the queue instead
/// while it waits there.
#[derive(Clone)]
struct Out {
    small: mpsc::UnboundedSender<Short>,
    large: mpsc::UnboundedSender<Long>,
    room: Arc<tokio::sync::Semaphore>,
    encoding: Arc<tokio::sync::Mutex<()>>,
    /// The long calls queued, by number, and whether each was let go.
    held: Held,
}

/// A short frame queued, the gate it waits at, if a call's, and the count
/// of a stream's bytes not yet written, if a stream's, which it leaves once
/// it is written.
type Short = (EncodedFrame, Option<Gate>, Option<Queued>);
/// A stream's bytes queued and not yet written.
type Queued = Arc<std::sync::atomic::AtomicUsize>;
/// A long frame queued: the call it is, if one, the room it holds, and the
/// gate it waits at.
type Long = (
    Option<u64>,
    EncodedFrame,
    tokio::sync::OwnedSemaphorePermit,
    Option<Gate>,
);

/// What a call's frame waits on before it is written, so that whoever made
/// the call hears it may be sent before it may be read at the other end:
/// asked with a sender for the go-ahead, the frame is written only on a
/// yes, and `written` is told once it is.
struct Gate {
    ready: oneshot::Sender<oneshot::Sender<bool>>,
    written: oneshot::Sender<()>,
}

/// The call's side of its gate: asked for the go-ahead, then told the
/// frame is written.
struct Gated {
    ready: oneshot::Receiver<oneshot::Sender<bool>>,
    written: oneshot::Receiver<()>,
}
type Held = Arc<Mutex<HashMap<u64, bool>>>;

impl Out {
    /// An `Out`, and the task that writes what it is given to `writer`.
    fn to<W: AsyncWrite + Unpin + Send + 'static>(
        writer: W,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let (small, smalls) = mpsc::unbounded_channel();
        let (large, larges) = mpsc::unbounded_channel();
        let room = Arc::new(tokio::sync::Semaphore::new(QUEUED_BYTES));
        let held: Held = Arc::default();
        let writing = tokio::spawn(write_out(writer, smalls, larges, held.clone()));
        let out = Self {
            small,
            large,
            room,
            encoding: Arc::default(),
            held,
        };
        (out, writing)
    }

    /// Send `msg`: at once when small, else once there is room.
    async fn send(&self, msg: impl Into<Message>) -> std::io::Result<()> {
        self.queue(None, Payload::Owned(msg.into()), None).await
    }

    /// Send call `id`, `msg`, as `send` does, for `cancel` to take back
    /// while it waits: its gate, which asks before the frame is written and
    /// tells once it is.
    #[cfg(test)]
    async fn call(&self, id: u64, msg: impl Into<Message>) -> std::io::Result<Gated> {
        self.call_payload(id, Payload::Owned(msg.into()), None)
            .await
    }

    async fn call_payload(
        &self,
        id: u64,
        payload: Payload,
        slot: Option<BulkSlot>,
    ) -> std::io::Result<Gated> {
        let (ready, asked) = oneshot::channel();
        let (written, told) = oneshot::channel();
        let gate = Gate { ready, written };
        self.queue(Some((id, gate)), payload, slot).await?;
        Ok(Gated {
            ready: asked,
            written: told,
        })
    }

    async fn queue(
        &self,
        call: Option<(u64, Gate)>,
        payload: Payload,
        slot: Option<BulkSlot>,
    ) -> std::io::Result<()> {
        let (id, gate) = call.unzip();
        match Frame::prepare(payload)? {
            Frame::Small(frame) => {
                self.small
                    .send((frame, gate, None))
                    .map_err(|_| std::io::ErrorKind::BrokenPipe)?;
            }
            Frame::ReadyLarge(frame) => {
                let _order = self.encoding.lock().await;
                let need = frame.capacity().min(QUEUED_BYTES);
                let room = self
                    .room
                    .clone()
                    .acquire_many_owned(need as u32)
                    .await
                    .unwrap();
                drop(slot);
                if let Some(id) = id {
                    self.held.lock().unwrap().insert(id, false);
                }
                if self.large.send((id, frame, room, gate)).is_err() {
                    if let Some(id) = id {
                        self.held.lock().unwrap().remove(&id);
                    }
                    return Err(std::io::ErrorKind::BrokenPipe.into());
                }
            }
            Frame::Large {
                payload,
                initial,
                reserve,
            } => {
                // FIFO per link until enqueue. The worker owns both its byte
                // reservation and CPU permit if its caller goes away.
                let _order = self.encoding.lock().await;
                let room = self
                    .room
                    .clone()
                    .acquire_many_owned(reserve as u32)
                    .await
                    .unwrap();
                let (frame, (mut room, _slot)) =
                    codec::large(payload, initial, reserve, (room, slot)).await?;
                drop(room.split(reserve.saturating_sub(frame.capacity())));
                if let Some(id) = id {
                    self.held.lock().unwrap().insert(id, false);
                }
                if self.large.send((id, frame, room, gate)).is_err() {
                    if let Some(id) = id {
                        self.held.lock().unwrap().remove(&id);
                    }
                    return Err(std::io::ErrorKind::BrokenPipe.into());
                }
            }
        }
        Ok(())
    }

    /// Let call `id` go: out of the queue while it waits there, else by
    /// telling the other end, after the call itself.
    fn cancel(&self, id: u64) {
        if let Some(let_go) = self.held.lock().unwrap().get_mut(&id) {
            *let_go = true;
            return;
        }
        self.tell(&json!({"id": id, "cancel": true}));
    }

    /// A fixed-size control message goes ahead of queued payloads.
    fn tell(&self, value: &Value) {
        let _ = self.small.send((codec::encode_control(value), None, None));
    }

    /// Send a frame of a live stream, such as a mic's audio, ahead of
    /// payloads as a small frame goes, unless the stream already has `most`
    /// bytes queued and not yet written: then it is dropped, as live audio
    /// that falls behind is, and `false` said.
    fn stream(&self, msg: Message, queued: &Queued, most: usize) -> std::io::Result<bool> {
        use std::sync::atomic::Ordering::Relaxed;
        let frame = codec::encode_inline(msg)?;
        let bytes = frame.wire_len();
        if queued.load(Relaxed) + bytes > most {
            return Ok(false);
        }
        queued.fetch_add(bytes, Relaxed);
        (self.small)
            .send((frame, None, Some(queued.clone())))
            .map_err(|_| std::io::ErrorKind::BrokenPipe)?;
        Ok(true)
    }

    /// Tell the other end what this machine lends, and, as it comes back,
    /// how long it was away and the last its dials said ([`redial`]). The
    /// hello is kept for comparison without copying its schemas.
    async fn tell_lends(&self, lends: Value, away: Option<&Value>) -> Result<Arc<Value>, String> {
        let mut hello = json!({"hello": {"protocol": PROTOCOL}});
        hello["hello"]["lends"] = lends;
        if let Some(away) = away {
            hello["hello"]["away"] = away.clone();
        }
        let hello = Arc::new(hello);
        self.queue(None, Payload::Shared(hello.clone()), None)
            .await
            .map_err(|e| e.to_string())?;
        Ok(hello)
    }
}

/// Write the frames given, the small ones first, until the writer fails.
async fn write_out<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut smalls: mpsc::UnboundedReceiver<Short>,
    mut larges: mpsc::UnboundedReceiver<Long>,
    held: Held,
) {
    loop {
        // The room a long frame holds is given back once it is written.
        let (frame, _room, written, queued) = tokio::select! {
            biased;
            Some((frame, written, queued)) = smalls.recv() => (frame, None, written, queued),
            Some((call, frame, room, written)) = larges.recv() => {
                let let_go = call.is_some_and(|id| held.lock().unwrap().remove(&id) == Some(true));
                if let_go {
                    continue;
                }
                (frame, Some(room), written, None)
            }
            else => return,
        };
        // A call goes only once its caller has heard it may: one let go
        // meanwhile never does.
        let gate = match written {
            Some(Gate { ready, written }) => {
                let (go, going) = oneshot::channel();
                if ready.send(go).is_err() || going.await != Ok(true) {
                    continue;
                }
                Some(written)
            }
            None => None,
        };
        let bytes = frame.wire_len();
        if write_frame(&mut writer, &frame).await.is_err() {
            return;
        }
        if let Some(queued) = queued {
            queued.fetch_sub(bytes, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some(written) = gate {
            let _ = written.send(());
        }
    }
}

async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &EncodedFrame,
) -> std::io::Result<()> {
    writer.write_all(&frame.head).await?;
    if !frame.body.is_empty() {
        writer.write_all(&frame.body).await?;
    }
    writer.flush().await
}

async fn send<W: AsyncWrite + Unpin>(
    writer: &mut W,
    msg: impl Into<Message>,
) -> std::io::Result<()> {
    let (frame, _slot) = socket_frame(Payload::Owned(msg.into()), None).await?;
    write_frame(writer, &frame).await
}

static OUTGOING: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(BULK_BYTES);

pub(crate) async fn output_slot(bytes: usize) -> BulkSlot {
    OUTGOING
        .acquire_many(bytes.clamp(1, LINE_BYTES) as u32)
        .await
        .unwrap()
}

/// Permit(s) held for an encoded frame written to a local socket: a
/// forwarded input permit (or an outgoing permit when none was forwarded),
/// plus an outgoing top-up whenever re-encoding expands capacity past the
/// forwarded input permit (e.g. JSON escaping or added fields).
struct BulkHold {
    primary: BulkSlot,
    extra: Option<BulkSlot>,
}

impl BulkHold {
    async fn cover(
        slot: Option<BulkSlot>,
        need: usize,
        outgoing: &'static tokio::sync::Semaphore,
    ) -> Self {
        let need = need.clamp(1, LINE_BYTES);
        match slot {
            Some(primary) => {
                let extra = need
                    .checked_sub(primary.num_permits())
                    .filter(|&n| n > 0)
                    .map(|n| outgoing.acquire_many(n as u32));
                let extra = match extra {
                    Some(fut) => Some(fut.await.unwrap()),
                    None => None,
                };
                Self { primary, extra }
            }
            None => Self {
                primary: outgoing.acquire_many(need as u32).await.unwrap(),
                extra: None,
            },
        }
    }

    fn trim(&mut self, keep: usize) {
        let keep = keep.clamp(1, LINE_BYTES);
        let mut surplus = self.num_permits().saturating_sub(keep);
        if surplus == 0 {
            return;
        }
        if let Some(extra) = self.extra.as_mut() {
            let take = surplus.min(extra.num_permits());
            drop(extra.split(take));
            surplus -= take;
            if extra.num_permits() == 0 {
                self.extra = None;
            }
        }
        if surplus > 0 {
            let take = surplus.min(self.primary.num_permits());
            drop(self.primary.split(take));
        }
    }

    fn num_permits(&self) -> usize {
        self.primary.num_permits() + self.extra.as_ref().map_or(0, BulkSlot::num_permits)
    }
}

async fn socket_frame(
    payload: Payload,
    slot: Option<BulkSlot>,
) -> std::io::Result<(EncodedFrame, Option<BulkHold>)> {
    socket_frame_on(payload, slot, &OUTGOING).await
}

async fn socket_frame_on(
    payload: Payload,
    slot: Option<BulkSlot>,
    outgoing: &'static tokio::sync::Semaphore,
) -> std::io::Result<(EncodedFrame, Option<BulkHold>)> {
    match Frame::prepare(payload)? {
        Frame::Small(frame) => Ok((frame, None)),
        Frame::ReadyLarge(frame) => {
            let need = frame.capacity();
            let mut hold = BulkHold::cover(slot, need, outgoing).await;
            hold.trim(need);
            Ok((frame, Some(hold)))
        }
        Frame::Large {
            payload,
            initial,
            reserve,
        } => {
            let hold = BulkHold::cover(slot, reserve, outgoing).await;
            let (frame, mut hold) = codec::large(payload, initial, reserve, hold).await?;
            hold.trim(frame.capacity());
            Ok((frame, Some(hold)))
        }
    }
}

/// 32 hex digits no one can guess.
fn nonce() -> String {
    use std::io::Read;
    let mut bytes = [0u8; 16];
    if let Ok(mut random) = std::fs::File::open("/dev/urandom") {
        let _ = random.read_exact(&mut bytes);
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// This machine, to the hosts it links to, whatever name it goes by
/// there: 32 hex digits made once and kept beside its links, so a host
/// knows a new name for it is a rename, not another machine. Read each
/// time, so every tool host of this home says what the file says.
fn this_id() -> Option<String> {
    let dir = mine()?;
    private(&dir).ok()?;
    id_in(&dir.join("id"))
}

/// The id kept in `file`, made there if there is none yet.
fn id_in(file: &Path) -> Option<String> {
    let read = || {
        let text = std::fs::read_to_string(file).ok()?;
        let id = text.trim();
        (id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())).then(|| id.to_owned())
    };
    if let Some(id) = read() {
        return Some(id);
    }
    // Made once: written aside and linked into place, which leaves one
    // there alone, so of two tool hosts making one at once the first wins
    // and both read it. One that is not an id, as a file cut short, is
    // replaced whole; any host that made another then reads this one.
    let partial = file.with_extension(format!("{}.partial", std::process::id()));
    std::fs::write(&partial, nonce()).ok()?;
    if std::fs::hard_link(&partial, file).is_err() && read().is_none() {
        let _ = std::fs::rename(&partial, file);
    }
    let _ = std::fs::remove_file(&partial);
    read()
}

/// A call's end as the link carries it.
fn done(answer: Result<Message, Failed>) -> Message {
    let mut reply = json!({});
    match answer {
        Ok(Message { value, bin }) => {
            reply["done"]["output"] = value;
            Message::with_bin(reply, bin)
        }
        Err((code, detail)) => {
            reply["done"]["error"] = json!({"code": code});
            reply["done"]["error"]["detail"] = Value::String(detail);
            Message::json(reply)
        }
    }
}

/// The answer to a call past the `most` that `machine` runs at once.
fn busy(machine: &str, most: u64) -> Failed {
    (
        "link_busy",
        format!(
            "{machine} is running {most} calls of this host's agents, as many as it takes at once: call again when one ends"
        ),
    )
}

/// A call's end as the link carried it.
fn ended(done: &mut Value) -> Result<Value, Failed> {
    match done.get_mut("error") {
        None => Ok(done.get_mut("output").map(Value::take).unwrap_or_default()),
        Some(error) => {
            let said = error["code"].as_str().unwrap_or_default();
            let code = CODES
                .iter()
                .find(|&&c| c == said)
                .copied()
                .unwrap_or("link_refused");
            Err((
                code,
                match error.get_mut("detail").map(Value::take) {
                    Some(Value::String(detail)) => detail,
                    _ => String::new(),
                },
            ))
        }
    }
}

/// Call `tool` of `machine` with `payload`, putting what it asks to
/// confirm to `steps`: its answer, as that machine gave it.
pub async fn call(
    machine: &str,
    tool: &str,
    payload: Value,
    steps: Option<&Steps>,
) -> Result<Value, Failed> {
    Ok(
        call_admitted(machine, tool, Message::json(payload), steps, None)
            .await?
            .0
            .value,
    )
}

pub(crate) async fn call_admitted(
    machine: &str,
    tool: &str,
    payload: Message,
    steps: Option<&Steps>,
    slot: Option<BulkSlot>,
) -> Result<Received, Failed> {
    let dir = here().ok_or(("no_machine", "HOME is not set".to_owned()))?;
    call_in(&dir, machine, tool, payload, steps, slot).await
}

/// `call`, with the machines linked here kept in `dir`.
async fn call_in(
    dir: &Path,
    machine: &str,
    tool: &str,
    payload: Message,
    steps: Option<&Steps>,
    slot: Option<BulkSlot>,
) -> Result<Received, Failed> {
    let (mut read, mut write) = connect(dir, machine, tool, payload, slot).await?;
    let gone = |_| not_connected(dir, machine);
    // Queued at once while the machine is there, however long the call
    // then takes to carry, and behind whatever else is on its way.
    let first = tokio::time::timeout(ACK, receive(&mut read, LINE_BYTES, None)).await;
    let mut next = Some(
        first
            .map_err(|_| not_connected(dir, machine))?
            .map_err(gone)?,
    );
    // How far the call went: one never sent down the link never ran there,
    // so a link gone before then is a machine not connected; after, the
    // call may have run.
    let mut sent = false;
    let mut taken = false;
    loop {
        let said = match next.take() {
            Some(said) => Ok(said),
            None => receive(&mut read, LINE_BYTES, None).await,
        };
        let Ok(Some((mut said, slot))) = said else {
            return Err(match (sent, taken) {
                (false, _) => not_connected(dir, machine),
                (true, false) => unknown(
                    machine,
                    "may have been sent the call, and its link closed before it took it",
                ),
                (true, true) => unknown(
                    machine,
                    "took the call, then its link closed before the call ended",
                ),
            });
        };
        sent |= said.value.get("sent").is_some();
        if said.value.get("ack").is_some() {
            (sent, taken) = (true, true);
        }
        if said.value.get("done").is_some() {
            return Ok((
                Message::with_bin(ended(&mut said.value["done"])?, said.bin),
                slot,
            ));
        }
        drop(slot); // An approval can wait indefinitely.
        if let Some(asked) = said.value.get_mut("ask") {
            let verdict = match steps {
                Some(steps) => {
                    let parameters = asked
                        .get_mut("parameters")
                        .filter(|p| p.is_object())
                        .map(|p| Arc::new(p.take()));
                    let arguments = asked
                        .get_mut("arguments")
                        .map(Value::take)
                        .unwrap_or_default();
                    let tool = asked["tool"].as_str().unwrap_or_default();
                    let called = asked["called"].as_str().unwrap_or(tool);
                    let facts = crate::exec::Facts::of(asked);
                    let asks = asked["record"] != true;
                    (steps.ask_checked(tool, called, arguments, parameters, facts, asks)).await
                }
                None => Err(format!("{tool} asks no approval")),
            };
            let mut answer = json!({});
            answer["seq"] = said
                .value
                .get_mut("seq")
                .map(Value::take)
                .unwrap_or_default();
            match verdict {
                Ok(step) => answer["verdict"]["allowed"] = Value::String(step),
                Err(why) => answer["verdict"]["refused"] = Value::String(why),
            }
            // A link gone meanwhile ends the next read, which says how.
            let _ = send(&mut write, answer).await;
        }
        if let (Some(ran), Some(steps)) = (said.value.get("ran"), steps)
            && let Some(step) = ran["step"].as_str()
        {
            steps.ran(step.to_owned(), ran["failed"] == true).await;
        }
    }
}

/// A connection to the session serving `machine`, proved, with the call
/// of `tool` with `payload` written down it: what comes back is read from
/// the first half, and what else goes with the call written to the second.
async fn connect(
    dir: &Path,
    machine: &str,
    tool: &str,
    payload: Message,
    slot: Option<BulkSlot>,
) -> Result<
    (
        BufReader<tokio::net::unix::OwnedReadHalf>,
        tokio::net::unix::OwnedWriteHalf,
    ),
    Failed,
> {
    if !agent_client::config::named(machine) || !dir.join(format!("{machine}.json")).exists() {
        let linked: Vec<String> = machines_in(dir).into_iter().map(|m| m.name).collect();
        return Err((
            "no_machine",
            match linked.is_empty() {
                true => format!("no machine {machine} is linked here"),
                false => format!(
                    "no machine {machine} is linked here, only {}",
                    linked.join(", ")
                ),
            },
        ));
    }
    // Do not start the local proof/read deadlines while waiting for a worker
    // or an output slot. Once connected, this caller has its full frame.
    let mut called = json!({"call": {"tool": tool}});
    called["call"]["payload"] = payload.value;
    let frame = socket_frame(Payload::Owned(Message::with_bin(called, payload.bin)), slot)
        .await
        .map_err(|e| ("link_refused", e.to_string()))?;
    let socket = dir.join(format!("{machine}.sock"));
    let stream = (tokio::net::UnixStream::connect(&socket).await)
        .map_err(|_| not_connected(dir, machine))?;
    let (read, mut write) = stream.into_split();
    let mut read = BufReader::new(read);
    let gone = |_| not_connected(dir, machine);
    // Proved: a file only the person's programs write.
    let challenge = tokio::time::timeout(ACK, line(&mut read, 1024, None)).await;
    let challenge = challenge
        .map_err(|_| not_connected(dir, machine))?
        .map_err(gone)?;
    let challenge = challenge.as_ref().and_then(|c| c["challenge"].as_str());
    let challenge = challenge
        .filter(|c| c.len() == 32 && c.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| not_connected(dir, machine))?
        .to_owned();
    let proofs = dir.join(".proof");
    private(&proofs).map_err(|e| ("link_refused", e.to_string()))?;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(proofs.join(&challenge))
        .map_err(|e| ("link_refused", format!("{}: {e}", proofs.display())))?;
    write_frame(
        &mut write,
        &codec::encode_control(&json!({"proof": challenge})),
    )
    .await
    .map_err(gone)?;
    write_frame(&mut write, &frame.0).await.map_err(gone)?;
    drop(frame);
    Ok((read, write))
}

/// Open `target`, a web address or a file here, on a machine linked here
/// that is connected: the machine's name, or why none did, as the window
/// says it. That one is not connected is all it says: why is the link's
/// state, not this click's.
pub fn open(target: &str) -> Result<String, String> {
    open_in(&here().unwrap_or_default(), target)
}

/// [`open`], with the machines linked here kept in `dir`.
fn open_in(dir: &Path, target: &str) -> Result<String, String> {
    // Those heard from lately, each tried in turn while one is not there.
    let connected: Vec<Machine> = (machines_in(dir).into_iter())
        .filter(|machine| machine.open && up_in(dir, &machine.name))
        .collect();
    if connected.is_empty() {
        return Err("no machine linked here is connected".into());
    }
    let payload = match target.starts_with("https://") || target.starts_with("http://") {
        true => Message::json(json!({"url": target})),
        false => {
            let path = Path::new(target.strip_prefix("file://").unwrap_or(target));
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or("not a file")?;
            if !viewed(name) {
                return Err(format!("{name} is not a file a viewer opens"));
            }
            // At most one byte more than may go, however large the file.
            use std::io::Read;
            let mut bytes = Vec::new();
            (std::fs::File::open(path).map_err(|e| e.to_string())?)
                .take(OPEN_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(|e| e.to_string())?;
            if bytes.len() > OPEN_BYTES {
                return Err(format!("{name} is more than {} MB", OPEN_BYTES >> 20));
            }
            Message::with_bin(json!({"file": {"name": name}}), bytes)
        }
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let dir = dir.to_owned();
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(e) => {
                let _ = tx.send(Err(e.to_string()));
                return;
            }
        };
        let mut why = String::new();
        let total = connected.len();
        let mut payload = Some(payload);
        for (idx, machine) in connected.into_iter().enumerate() {
            // Which it is going to, for a window that stops waiting.
            let _ = tx.send(Ok(Err(machine.name.clone())));
            let msg = if idx + 1 == total {
                payload.take().unwrap()
            } else {
                payload.as_ref().unwrap().clone()
            };
            match runtime.block_on(call_in(&dir, &machine.name, "open", msg, None, None)) {
                Ok(_) => {
                    let _ = tx.send(Ok(Ok(machine.name)));
                    return;
                }
                Err(("not_connected", _)) => why = format!("{} is not connected", machine.name),
                Err((_, detail)) => {
                    let _ = tx.send(Err(detail));
                    return;
                }
            }
        }
        let _ = tx.send(Err(why));
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut going = String::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(Ok(Ok(name))) => return Ok(name),
            Ok(Ok(Err(name))) => going = name,
            Ok(Err(error)) => return Err(error),
            // Still on its way, which a large file over a slow link may be:
            // it opens when it gets there, and this window does not wait.
            Err(_) => {
                return Err(format!(
                    "still sending it to {going}; it opens there when it arrives"
                ));
            }
        }
    }
}

fn viewed(name: &str) -> bool {
    let extension = name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase());
    extension.is_some_and(|ext| VIEWED.contains(&ext.as_str()))
}

// ---- `sonny link serve`: the end on the machine that borrows ----

/// The calls in flight down the link, by number, each to its connection.
type Waiting = Arc<Mutex<HashMap<u64, mpsc::UnboundedSender<Received>>>>;

/// `sonny link serve MACHINE`, run by the lender's SSH session: listen for
/// this machine's calls to `machine` until the session ends or goes quiet.
async fn serve(machine: String) -> Result<(), String> {
    if !agent_client::config::named(&machine) {
        return Err(format!(
            "{machine}: a machine is 1 to 64 letters, digits, _ or -"
        ));
    }
    let dir = here().ok_or("HOME is not set")?;
    private(&dir).map_err(|e| e.to_string())?;
    private(&dir.join(".proof")).map_err(|e| e.to_string())?;
    // The program this session runs, so one installed over it is seen.
    crate::update::note_started();
    session(&dir, &machine, tokio::io::stdin(), tokio::io::stdout()).await
}

/// The session serving `machine` in `dir`, the machine's frames coming in
/// on `input` and this machine's going out on `output`.
async fn session(
    dir: &Path,
    machine: &str,
    input: impl tokio::io::AsyncRead + Unpin + Send + 'static,
    output: impl AsyncWrite + Unpin + Send + 'static,
) -> Result<(), String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let path = dir.join(format!("{machine}.sock"));
    // One left by a session that ended unseen.
    let _ = std::fs::remove_file(&path);
    let listener = tokio::net::UnixListener::bind(&path).map_err(|e| e.to_string())?;
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    let mut ours = std::fs::metadata(&path).map(|m| m.ino()).ok();
    // When the machine was last heard before this session, put back should
    // the session be refused.
    let prior = seen_in(dir, machine);
    // Refused for another link protocol: never counted as connected, and
    // a caller already let in is refused too.
    let refused = Arc::new(AtomicBool::new(false));
    let (out, _writing) = Out::to(output);
    out.tell(&json!({"hello": {"protocol": PROTOCOL, "build": build()}}));
    // How many calls the machine takes at once, as it says.
    let calls = Arc::new(AtomicU64::new(u64::MAX));
    let waiting: Waiting = Arc::default();
    let next = Arc::new(AtomicU64::new(1));
    // When the lender last sent a byte: a ping a `PING`, or a frame long
    // in coming.
    let heard = Arc::new(AtomicU64::new(now_ms()));
    let mut stdin = lines(BufReader::new(input), LINE_BYTES, Some(heard.clone()));
    let mut told: Option<Instant> = None;
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    let why = loop {
        tokio::select! {
            said = stdin.recv() => {
                let (mut said, slot) = match said {
                    Some(Ok(said)) => said,
                    Some(Err(e)) => match e.get_ref().and_then(|e| e.downcast_ref::<codec::OtherProtocol>()) {
                        // Protocol 1's first frame: its frames are not ours.
                        Some(&codec::OtherProtocol(there)) => {
                            let why = apart(Some(there));
                            refuse(dir, machine, ours, prior, &why);
                            refused.store(true, Ordering::Relaxed);
                            break why;
                        }
                        None => break format!("its SSH session ended: {e}"),
                    },
                    None => break "its SSH session ended".to_owned(),
                };
                // The protocol its hello says, or its ping, from its first
                // word: one that says none is of this protocol before pings
                // said it.
                let there = match said.value.get("hello") {
                    Some(hello) => Some(hello["protocol"].as_u64()),
                    None => said.value.get("ping").and(said.value.get("protocol")).map(Value::as_u64),
                };
                // Kept on, so the machine still learns the build here and
                // upgrades to it, but with no socket to call it by.
                if let Some(there) = there
                    && there != Some(PROTOCOL)
                    && !refused.load(Ordering::Relaxed)
                {
                    refuse(dir, machine, ours, prior, &apart(there));
                    refused.store(true, Ordering::Relaxed);
                    if std::fs::metadata(&path).map(|m| m.ino()).ok() == ours {
                        let _ = std::fs::remove_file(&path);
                    }
                    ours = None;
                }
                let shut = refused.load(Ordering::Relaxed);
                if !shut && crate::scheduler::due(told, Duration::from_secs(10)) {
                    told = Some(Instant::now());
                    let _ = replace(&dir.join(format!("{machine}.seen")), &now_ms().to_string());
                }
                if let Some(hello) = said.value.get_mut("hello") {
                    if !shut {
                        if let Some(most) = hello["lends"]["calls"].as_u64() {
                            calls.store(most, Ordering::Relaxed);
                        }
                        // Where its SSH session comes from, for a window
                        // reached over SSH from the same place to know it
                        // is the machine the person is at.
                        let mut lent = hello.get_mut("lends").map(Value::take).unwrap_or_default();
                        let away = hello.get_mut("away").map(Value::take);
                        let (dir, machine) = (dir.to_owned(), machine.to_owned());
                        codec::work(move || {
                            let _slot = slot;
                            if let Some(mut away) = away {
                                away["back"] = now_ms().into();
                                let _ = replace(&dir.join(format!("{machine}.away")), &away.to_string());
                            }
                            if let (Some(lent), Some(from)) = (lent.as_object_mut(), ssh_client()) {
                                lent.insert("from".into(), Value::String(from));
                            }
                            let file = dir.join(format!("{machine}.json"));
                            let text = lent.to_string();
                            if std::fs::read_to_string(&file).ok().as_deref() != Some(text.as_str()) {
                                let _ = replace(&file, &text);
                            }
                            if let Some(id) = lent["id"].as_str() { renamed(&dir, &machine, id); }
                            Ok(())
                        }).await.map_err(|e| e.to_string())?;
                    }
                    continue;
                }
                let Some(id) = said.value["id"].as_u64() else { continue };
                let to = waiting.lock().unwrap().get(&id).cloned();
                if let Some(to) = to {
                    said.value.as_object_mut().map(|meta| meta.remove("id"));
                    let _ = to.send((said, slot));
                }
            }
            accepted = listener.accept() => {
                if let Ok((stream, _)) = accepted {
                    let (out, waiting, next, dir, heard, machine, calls, refused) = (
                        out.clone(), waiting.clone(), next.clone(), dir.to_owned(),
                        heard.clone(), machine.to_owned(), calls.clone(), refused.clone(),
                    );
                    tokio::spawn(async move {
                        let link = Session { machine: &machine, dir: &dir, out, waiting, next, heard, calls, refused };
                        let _ = borrow(stream, link).await;
                    });
                }
            }
            _ = tick.tick() => {
                // Quiet too long, as a lender asleep; another session's
                // socket in this one's place; or another Sonny installed
                // here since, however (`brew upgrade` by hand too), which
                // the machine dials again onto, saying the build it runs.
                let quiet = now_ms().saturating_sub(heard.load(Ordering::Relaxed));
                if quiet >= SILENT.as_millis() as u64 {
                    break quiet_why();
                }
                if std::fs::metadata(&path).map(|m| m.ino()).ok() != ours {
                    break "a new session of it took this one's place".to_owned();
                }
                if crate::update::installed_since().is_some() {
                    break "Sonny was upgraded here".to_owned();
                }
            }
        }
    };
    // When it was last heard, which a session ended by its silence is not,
    // and why it ended, said first, so it is there once it is not connected.
    // A refused one said so as it was refused.
    let owned = std::fs::metadata(&path).map(|m| m.ino()).ok() == ours;
    if !refused.load(Ordering::Relaxed) {
        let last = heard.load(Ordering::Relaxed).min(now_ms());
        let ended = json!({"at": now_ms(), "heard": last, "why": why});
        let _ = replace(&dir.join(format!("{machine}.ended")), &ended.to_string());
        // A session that took this one's place may have heard it since:
        // when it was last heard is never put back past that.
        if owned || seen_in(dir, machine) < Some(last) {
            let _ = replace(&dir.join(format!("{machine}.seen")), &last.to_string());
        }
    }
    if owned {
        let _ = std::fs::remove_file(&path);
    }
    Ok(())
}

/// `machine`, whose id is `id`, known here by another name before: that
/// name forgotten, and a session still serving it ended, so a machine
/// renamed in its config is listed once, by its new name.
fn renamed(dir: &Path, machine: &str, id: &str) {
    for other in machines_in(dir) {
        if other.name == machine || other.id.as_deref() != Some(id) {
            continue;
        }
        // Its session sees its socket gone and ends.
        for suffix in ["json", "seen", "sock", "ended", "away"] {
            let _ = std::fs::remove_file(dir.join(format!("{}.{suffix}", other.name)));
        }
    }
}

/// The session, as a connection to it sees it.
struct Session<'a> {
    machine: &'a str,
    dir: &'a Path,
    out: Out,
    waiting: Waiting,
    next: Arc<AtomicU64>,
    heard: Arc<AtomicU64>,
    calls: Arc<AtomicU64>,
    refused: Arc<AtomicBool>,
}

/// One connection from this machine's own programs: proved, then its call
/// sent down the link and what comes back sent to it, until it ends.
async fn borrow(stream: tokio::net::UnixStream, link: Session<'_>) -> std::io::Result<()> {
    let Session {
        machine,
        dir,
        out,
        waiting,
        next,
        heard,
        calls,
        refused,
    } = link;
    let (read, mut write) = stream.into_split();
    let mut read = BufReader::new(read);
    let challenge = nonce();
    write_frame(
        &mut write,
        &codec::encode_control(&json!({"challenge": challenge})),
    )
    .await?;
    let proof = tokio::time::timeout(ACK, line(&mut read, 1024, None)).await;
    let proved = matches!(&proof, Ok(Ok(Some(said))) if said["proof"] == challenge.as_str())
        && proved(&dir.join(".proof").join(&challenge));
    if !proved {
        return Ok(());
    }
    let quiet = now_ms().saturating_sub(heard.load(Ordering::Relaxed));
    let id = next.fetch_add(1, Ordering::SeqCst);
    let (to, mut from) = mpsc::unbounded_channel();
    let most = calls.load(Ordering::Relaxed);
    let refused = {
        let mut waiting = waiting.lock().unwrap();
        if refused.load(Ordering::Relaxed) || quiet > (PING + ACK).as_millis() as u64 {
            Some(not_connected(dir, machine))
        } else if waiting.len() as u64 >= most {
            Some(busy(machine, most))
        } else {
            waiting.insert(id, to);
            None
        }
    };
    if let Some(why) = refused {
        send(&mut write, done(Err(why))).await?;
        // A caller writes its request before reading the refusal. Drain it
        // without allocating a payload or cutting the socket out from under it.
        let drain = async {
            let mut header = [0u8; codec::HEADER_BYTES];
            tokio::io::AsyncReadExt::read_exact(&mut read, &mut header).await?;
            let mut left = (u32::from_be_bytes([header[1], header[2], header[3], header[4]])
                as usize)
                .min(LINE_BYTES);
            while left > 0 {
                let buf = read.fill_buf().await?;
                if buf.is_empty() {
                    break;
                }
                let n = left.min(buf.len());
                read.consume(n);
                left -= n;
            }
            std::io::Result::Ok(())
        };
        let _ = tokio::time::timeout(ACK, drain).await;
        return Ok(());
    }
    // Acknowledge local admission before waiting for input capacity. Only
    // time waiting for the caller's bytes counts against its read deadline.
    let bytes = async {
        write_frame(&mut write, &codec::encode_control(&json!({"queued": true}))).await?;
        read_frame(&mut read, LINE_BYTES, None, &LOCAL_CALLS, Some(ACK)).await
    }
    .await;
    let bytes = match bytes {
        Ok(Some(bytes)) => bytes,
        other => {
            waiting.lock().unwrap().remove(&id);
            return other.map(|_| ());
        }
    };
    let mut read = lines(read, LINE_BYTES, None);
    let mut queued = true;
    let mut early = Vec::new();
    let mut gated = None;
    {
        let sending = async {
            let (mut called, slot) = bytes.decode(None).await?;
            let mut call = json!({"id": id});
            call["call"] = called
                .value
                .get_mut("call")
                .map(Value::take)
                .unwrap_or_default();
            called.value = call;
            out.call_payload(id, Payload::Owned(called), slot).await
        };
        tokio::pin!(sending);
        loop {
            tokio::select! {
                gate = &mut sending => {
                    match gate {
                        Ok(gate) => gated = Some(gate),
                        Err(e) => {
                            waiting.lock().unwrap().remove(&id);
                            return send(&mut write, done(Err(("link_refused", e.to_string())))).await;
                        }
                    }
                    break;
                }
                said = read.recv() => match said {
                    Some(Ok(said)) => early.push(said),
                    _ => {
                        queued = false;
                        break;
                    }
                },
            }
        }
    }
    if !queued {
        waiting.lock().unwrap().remove(&id);
        return Ok(());
    }
    for (mut said, slot) in early {
        said.value["id"] = json!(id);
        if out.queue(None, Payload::Owned(said), slot).await.is_err() {
            waiting.lock().unwrap().remove(&id);
            out.cancel(id);
            return Ok(());
        }
    }
    // From here the call is the link's: whatever ends this connection,
    // its entry goes and, unless it finished, the other end hears to stop.
    // Before it is written its caller hears it may be sent, so a link gone
    // after is never taken for one the call never left by. Once written,
    // it is the machine's to take, and a machine that then says nothing
    // for `ACK`, neither taking it nor carrying anything else, has gone
    // quiet with the call. Whether it ran is then not known, and the
    // caller hears that, not to call again.
    let (mut ready, mut written) = match gated {
        Some(Gated { ready, written }) => (Some(ready), Some(written)),
        None => (None, None),
    };
    let mut sent: Option<u64> = None;
    let mut taken = false;
    let ended = loop {
        let quiet_by = match (sent, taken) {
            (Some(at), false) => {
                let last = at.max(heard.load(Ordering::Relaxed));
                Some(ACK.saturating_sub(Duration::from_millis(now_ms().saturating_sub(last))))
            }
            _ => None,
        };
        tokio::select! {
            asked = async { ready.as_mut().unwrap().await }, if ready.is_some() => {
                ready = None;
                if let Ok(go) = asked {
                    let told = write_frame(&mut write, &codec::encode_control(&json!({"sent": true}))).await.is_ok();
                    let _ = go.send(told);
                    if !told {
                        break false;
                    }
                }
            }
            went = async { written.as_mut().unwrap().await }, if written.is_some() => {
                written = None;
                if went.is_ok() {
                    sent.get_or_insert_with(now_ms);
                }
            }
            () = tokio::time::sleep(quiet_by.unwrap_or_default()), if quiet_by.is_some() => {
                let last = sent.unwrap_or_default().max(heard.load(Ordering::Relaxed));
                if now_ms().saturating_sub(last) >= ACK.as_millis() as u64 {
                    let lost = done(Err(unknown(machine, "was sent the call and went quiet before taking it")));
                    let _ = send(&mut write, lost).await;
                    break false;
                }
            }
            said = from.recv() => {
                let Some((said, slot)) = said else { break false };
                let finished = said.value.get("done").is_some();
                if said.value.get("ack").is_some() || finished {
                    taken = true;
                    sent.get_or_insert_with(now_ms);
                }
                // Move the input reservation through encoding. A stalled local
                // reader holds only its wire bytes, leaving room for replies
                // and approvals going to other callers.
                let Ok((frame, _room)) = socket_frame(Payload::Owned(said), slot).await else { break false };
                if write_frame(&mut write, &frame).await.is_err() {
                    break false;
                }
                if finished {
                    break true;
                }
            }
            said = read.recv() => {
                match said {
                    Some(Ok((mut said, slot))) => {
                        said.value["id"] = json!(id);
                        if out.queue(None, Payload::Owned(said), slot).await.is_err() { break false; }
                    }
                    _ => break false,
                }
            }
        }
    };
    waiting.lock().unwrap().remove(&id);
    if !ended {
        out.cancel(id);
    }
    Ok(())
}

/// Whether the proof file is there, a file of this user's, taken away as
/// it is read.
fn proved(file: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid takes nothing and cannot fail.
    let me = unsafe { libc::geteuid() };
    let found =
        std::fs::symlink_metadata(file).is_ok_and(|meta| meta.is_file() && meta.uid() == me);
    let _ = std::fs::remove_file(file);
    found
}

// ---- the lender: this machine's tool host, dialing ----

/// What the lender's answer to a call waits on: its verdicts, by call and
/// question.
type Verdicts = Arc<Mutex<HashMap<(u64, u64), oneshot::Sender<Value>>>>;

/// The steps of a call made over a link: each question goes back up it, to
/// the gate of the agent that made the call.
pub struct Asker {
    id: u64,
    out: Out,
    verdicts: Verdicts,
    seq: AtomicU64,
}

impl Asker {
    pub async fn ask(
        &self,
        tool: &str,
        called: &str,
        arguments: Value,
        parameters: Option<std::sync::Arc<Value>>,
        facts: crate::exec::Facts,
        asks: bool,
    ) -> Result<String, String> {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let (tx, rx) = oneshot::channel();
        self.verdicts.lock().unwrap().insert((self.id, seq), tx);
        let mut step = json!({"tool": tool, "called": called, "record": !asks});
        step["arguments"] = arguments;
        if let Some(parameters) = parameters.filter(|_| asks) {
            step["parameters"] = Arc::unwrap_or_clone(parameters);
        }
        facts.into(&mut step);
        let mut asked = json!({"id": self.id, "seq": seq});
        asked["ask"] = step;
        let verdict = match self.out.send(asked).await {
            Ok(()) => rx
                .await
                .map_err(|_| format!("{called} could not be approved: the link closed")),
            Err(e) => Err(e.to_string()),
        };
        self.verdicts.lock().unwrap().remove(&(self.id, seq));
        let verdict = verdict?;
        match (verdict.get("refused"), verdict["allowed"].as_str()) {
            (Some(why), _) => Err(why.as_str().unwrap_or("denied").to_owned()),
            (None, Some(step)) => Ok(step.to_owned()),
            (None, None) => Err(format!("{called} could not be recorded: no step came back")),
        }
    }

    pub async fn ran(&self, step: String, failed: bool) {
        let _ = (self.out)
            .send(json!({"id": self.id, "ran": {"step": step, "failed": failed}}))
            .await;
    }
}

/// Keep this machine's links up while its tool host runs, each dialed
/// again as it drops, and the links the config adds or takes away dialed
/// or let go within seconds.
pub async fn keep(hub: crate::mcp::Hub) {
    let mut running: HashMap<String, (agent_client::config::Link, tokio::task::JoinHandle<()>)> =
        HashMap::new();
    loop {
        // A config that does not load, say while it is being edited, keeps
        // the links as they are; `sonny link` says what is wrong with it.
        let Ok(config) = agent_client::config::load() else {
            tokio::time::sleep(Duration::from_secs(5)).await;
            continue;
        };
        let links = config.sonny.links;
        running.retain(|key, (link, job)| {
            let kept = links.get(key) == Some(link) && !job.is_finished();
            if !kept {
                job.abort();
            }
            kept
        });
        for (key, link) in links {
            if let std::collections::hash_map::Entry::Vacant(slot) = running.entry(key.clone()) {
                let (job_link, hub) = (link.clone(), hub.clone());
                let job = tokio::spawn(async move { redial(key, job_link, hub).await });
                slot.insert((link, job));
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// Dial `link` over and over, waiting longer each time it fails soon:
/// once this is the one tool host of this home that holds it, since the
/// host keeps one session of each machine, and a second would put the
/// first out.
async fn redial(key: String, link: agent_client::config::Link, hub: crate::mcp::Hub) {
    let _held = loop {
        let lock = format!("{key}.lock");
        let held = tokio::task::spawn_blocking(move || {
            let dir = mine().filter(|dir| private(dir).is_ok())?;
            crate::lookout::hold(&dir.join(lock)).ok().flatten()
        });
        match held.await {
            Ok(Some(file)) => break file,
            _ => tokio::time::sleep(Duration::from_secs(5)).await,
        }
    };
    let mut wait = BACKOFF;
    // Since when this machine has been away from the host and the last its
    // dials said, told to the host as it comes back.
    let mut away: Option<Value> = None;
    loop {
        let started = Instant::now();
        let ended = dial(&key, &link, &hub, &mut away).await;
        let gone = away.get_or_insert_with(|| json!({"since": now_ms()}));
        gone["error"] = ended.err().into();
        stood(&key, &link, Some(gone), None);
        if started.elapsed() >= HEALTHY {
            wait = BACKOFF;
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(BACKOFF_MAX);
    }
}

/// Say how `key` stands, for `sonny link`: connected, or `away` since
/// when and why; with the build the host last said it runs, `there`, or
/// the one said before.
fn stood(
    key: &str,
    link: &agent_client::config::Link,
    away: Option<&Value>,
    there: Option<&Value>,
) {
    let Some(dir) = mine() else {
        return;
    };
    if private(&dir).is_err() {
        return;
    }
    let file = dir.join(format!("{key}.json"));
    let there = there.cloned().unwrap_or_else(|| {
        (std::fs::read(&file).ok())
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .map_or(Value::Null, |said| said["there"].clone())
    });
    let said = json!({"host": link.host, "machine": machine_of(link), "connected": away.is_none(),
        "at": now_ms(), "error": away.map(|away| &away["error"]),
        "since": away.map(|away| &away["since"]), "there": there});
    let _ = replace(&file, &said.to_string());
}

// ---- one release on both ends ----

/// What each end of a link says of its build: its release, the commit it
/// was built from when it knows, and how it was installed
/// ([`crate::update::installed`]).
pub(crate) fn build() -> Value {
    static INSTALLED: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "commit": option_env!("SONNY_COMMIT"),
        "installed": INSTALLED.get_or_init(crate::update::installed),
    })
}

/// A build as the person reads it: its release, and for a build from main,
/// which all say 0.0.0, its commit.
fn shown(build: &Value) -> String {
    let version = build["version"].as_str().unwrap_or("an older Sonny");
    match (version, build["commit"].as_str()) {
        ("0.0.0", Some(commit)) => format!("{version} ({commit})"),
        _ => version.to_owned(),
    }
}

/// Which end of a link runs behind the other.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Behind {
    Neither,
    Here,
    There,
    /// Two builds from main, told apart by their commits only: each brings
    /// itself to the latest, which leaves the one there alone.
    Both,
}

/// Which end runs behind, by the builds `here` and `there` say. A Sonny
/// that says none is from before the ends said them, so older. A build
/// `sonny upgrade` leaves to how it was built, at either end, leaves both
/// as they are, as does a release it cannot read.
fn behind(here: &Value, there: &Value) -> Behind {
    let Some(theirs) = there["version"].as_str() else {
        return match here["installed"] == "other" {
            true => Behind::Neither,
            false => Behind::There,
        };
    };
    if here["installed"] == "other" || there["installed"] == "other" {
        return Behind::Neither;
    }
    let ours = here["version"]
        .as_str()
        .and_then(crate::update::parse_version);
    let (Some(ours), Some(theirs)) = (ours, crate::update::parse_version(theirs)) else {
        return Behind::Neither;
    };
    match ours.cmp(&theirs) {
        std::cmp::Ordering::Less => Behind::Here,
        std::cmp::Ordering::Greater => Behind::There,
        std::cmp::Ordering::Equal
            if ours == (0, 0, 0)
                && (here["commit"].is_null() || here["commit"] != there["commit"]) =>
        {
            Behind::Both
        }
        std::cmp::Ordering::Equal => Behind::Neither,
    }
}

/// How long a pair of builds that are still apart after an upgrade waits
/// to be tried again: a release the host has but Homebrew does not yet,
/// which it has minutes later.
const AGAIN: Duration = Duration::from_secs(5 * 60);

/// Whether to upgrade for the builds `here` and `there` now, after what
/// was `tried` last: always for another pair; for the same pair, never
/// once it failed, as T3 Code never installs again on its own a version
/// that did not apply, else [`AGAIN`] after the last try.
fn due(tried: &Value, here: &Value, there: &Value, now: u64) -> bool {
    if tried["here"] != *here || tried["there"] != *there {
        return true;
    }
    let at = tried["at"].as_u64().unwrap_or(0);
    tried["ended"] != "failed" && now.saturating_sub(at) >= AGAIN.as_millis() as u64
}

/// The links whose upgrade runs now, by key: one at a time each.
static UPGRADING: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// The host of `link`, `key`, said it runs `there`: the end behind
/// upgraded, unless the link says not to, its last try says to wait, or
/// one runs already. What it does is kept in `KEY.upgrade.json` and its
/// output in `KEY.upgrade.log`, which `sonny link` names.
fn upgrade_behind(key: &str, link: &agent_client::config::Link, there: &Value) {
    if !link.upgrade {
        return;
    }
    let here = build();
    let which = behind(&here, there);
    if which == Behind::Neither {
        return;
    }
    let Some(dir) = mine().filter(|dir| private(dir).is_ok()) else {
        return;
    };
    let file = dir.join(format!("{key}.upgrade.json"));
    let tried: Value = (std::fs::read(&file).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    if !due(&tried, &here, there, now_ms()) {
        return;
    }
    {
        let mut upgrading = UPGRADING.lock().unwrap();
        if upgrading.iter().any(|running| running == key) {
            return;
        }
        upgrading.push(key.to_owned());
    }
    let side = match which {
        Behind::Here => "here",
        Behind::There => "there",
        _ => "both",
    };
    let there = there.clone();
    let state = move |ended: &str, detail: Option<String>| {
        json!({"here": here, "there": there, "side": side, "at": now_ms(),
            "ended": ended, "detail": detail})
    };
    let _ = replace(&file, &state("running", None).to_string());
    let (key, link) = (key.to_owned(), link.clone());
    let log = dir.join(format!("{key}.upgrade.log"));
    // Apart from the dial: an upgrade there ends the session it was
    // started from, which must not end the upgrade.
    tokio::spawn(async move {
        let ended = upgrading(&link, which, &log).await;
        let state = match ended {
            Ok(()) => state("ok", None),
            Err(detail) => state("failed", Some(detail)),
        };
        let _ = replace(&file, &state.to_string());
        UPGRADING.lock().unwrap().retain(|running| *running != key);
    });
}

/// `sonny upgrade` where `which` says, there first, its output in `log`.
/// This machine's runs in a process group of its own, since it replaces
/// the daemon and its tool host, which this runs in, and must outlive
/// them.
async fn upgrading(
    link: &agent_client::config::Link,
    which: Behind,
    log: &Path,
) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut out = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(log)
        .map_err(|e| format!("{}: {e}", log.display()))?;
    let pipe = |out: &std::fs::File| -> Result<std::process::Stdio, String> {
        out.try_clone().map(Into::into).map_err(|e| e.to_string())
    };
    if matches!(which, Behind::There | Behind::Both) {
        let _ = writeln!(out, "{}: sonny upgrade", link.host);
        let sonny = link.command.as_deref().unwrap_or("sonny");
        let status = agent_client::process::status_tokio(
            (ssh(link).arg(format!("{} upgrade", quoted(sonny))))
                .stdin(std::process::Stdio::null())
                .stdout(pipe(&out)?)
                .stderr(pipe(&out)?),
        )
        .await
        .map_err(|e| format!("ssh could not start: {e}"))?;
        if !status.success() {
            return Err(last_line(log).unwrap_or_else(|| format!("exited with {status}")));
        }
    }
    if matches!(which, Behind::Here | Behind::Both) {
        let _ = writeln!(out, "this machine: sonny upgrade");
        let me = (crate::skills::sonny_path())
            .or_else(|| crate::named::me().ok())
            .ok_or("this Sonny's program is not found")?;
        let status = agent_client::process::status_tokio(
            tokio::process::Command::new(me)
                .arg("upgrade")
                .current_dir("/")
                .env_remove("AGENT_COMPANION")
                .stdin(std::process::Stdio::null())
                .stdout(pipe(&out)?)
                .stderr(pipe(&out)?)
                .process_group(0),
        )
        .await
        .map_err(|e| format!("sonny upgrade could not start: {e}"))?;
        if !status.success() {
            return Err(last_line(log).unwrap_or_else(|| format!("exited with {status}")));
        }
    }
    Ok(())
}

/// The last line `log` holds, as a reason.
fn last_line(log: &Path) -> Option<String> {
    let text = std::fs::read_to_string(log).ok()?;
    let line = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    Some(line.chars().take(300).collect())
}

/// After this machine's Sonny was upgraded: each machine linked here dials
/// again, since a session started before runs the Sonny it started on, and
/// each link of this machine's matches the host. A line for each.
pub(crate) fn upgraded() -> Vec<String> {
    let mut said = Vec::new();
    if let Some(dir) = here() {
        said.extend(reconnected_in(&dir, &build()));
    }
    let links = agent_client::config::load()
        .map(|c| c.sonny.links)
        .unwrap_or_default();
    for (key, link) in links {
        said.push(match link.upgrade {
            true => format!(
                "Link {key}: {} upgrades to match if it runs behind, as the link connects again (`sonny link` says how it went)",
                link.host
            ),
            false => format!("Link {key}: {} keeps its release (upgrade = false)", link.host),
        });
    }
    said
}

/// [`upgraded`] for the machines linked here, kept in `dir`, this machine
/// now running `mine`: each session ended by taking its socket away,
/// which it notices within seconds, and the machine dials again.
fn reconnected_in(dir: &Path, mine: &Value) -> Vec<String> {
    machines_in(dir)
        .into_iter()
        .map(|machine| {
            let name = &machine.name;
            let connected = up_in(dir, name);
            let _ = std::fs::remove_file(dir.join(format!("{name}.sock")));
            if machine.build.is_null() {
                return format!(
                    "Linked machine {name} runs a Sonny from before linked machines upgraded together: run `sonny upgrade` there once"
                );
            }
            let theirs = shown(&machine.build);
            match (behind(mine, &machine.build), machine.upgrade, connected) {
                (Behind::There | Behind::Both, true, true) => {
                    format!("Linked machine {name} ({theirs}) connects again and upgrades to match")
                }
                (Behind::There | Behind::Both, true, false) => {
                    format!("Linked machine {name} ({theirs}) upgrades to match when it next connects")
                }
                (Behind::There | Behind::Both, false, _) => {
                    format!("Linked machine {name} stays on {theirs}: its link says upgrade = false")
                }
                (_, _, true) => format!("Linked machine {name} ({theirs}) connects again"),
                (_, _, false) => format!("Linked machine {name} runs {theirs}"),
            }
        })
        .collect()
}

/// What the agents over `link` call this machine: its own `machine`, else
/// [`this_machine`].
pub fn machine_of(link: &agent_client::config::Link) -> String {
    match link.machine.is_empty() {
        true => this_machine(),
        false => link.machine.clone(),
    }
}

/// This machine's name, made a name: its first word, lowercase, as
/// `laptop` of `Laptop.local`. On macOS the computer's own local name, as
/// Sharing settings show it, since its hostname follows the network it is
/// on; elsewhere its hostname.
pub fn this_machine() -> String {
    name_of(&own_name().to_lowercase())
}

#[cfg(target_os = "macos")]
fn own_name() -> String {
    // Asked once: `machine_of` asks as often as a link says how it stands.
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        agent_client::process::output(
            std::process::Command::new("/usr/sbin/scutil").args(["--get", "LocalHostName"]),
        )
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(hostname)
    })
    .clone()
}

#[cfg(not(target_os = "macos"))]
fn own_name() -> String {
    hostname()
}

fn hostname() -> String {
    let mut bytes = [0u8; 256];
    // SAFETY: the buffer is as long as said, and gethostname writes within it.
    let read = unsafe { libc::gethostname(bytes.as_mut_ptr().cast(), bytes.len()) };
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    match read {
        0 => String::from_utf8_lossy(&bytes[..end]).into_owned(),
        _ => String::new(),
    }
}

/// The words of a remote command, each quoted for the shell there.
fn quoted(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

/// The SSH session of one dial: options that keep it to itself and notice a
/// network gone within a minute.
fn ssh(link: &agent_client::config::Link) -> tokio::process::Command {
    let program = std::env::var_os("SONNY_LINK_SSH").unwrap_or_else(|| "ssh".into());
    let mut command = tokio::process::Command::new(program);
    command.args([
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "ServerAliveInterval=15",
        "-o",
        "ServerAliveCountMax=3",
        "-o",
        "ConnectTimeout=20",
        "-o",
        "ControlMaster=no",
        "-o",
        "ControlPath=none",
        "-o",
        "ForwardAgent=no",
        "--",
        &link.host,
    ]);
    command
}

/// One SSH session to `link`: what comes down it answered, until it ends.
/// The host is told how long this machine was `away`, which is then over.
async fn dial(
    key: &str,
    link: &agent_client::config::Link,
    hub: &crate::mcp::Hub,
    away: &mut Option<Value>,
) -> Result<(), String> {
    let sonny = link.command.as_deref().unwrap_or("sonny");
    let remote = format!("{} link serve {}", quoted(sonny), quoted(&machine_of(link)));
    let mut child = agent_client::process::spawn_tokio(
        ssh(link)
            .arg(remote)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true),
    )
    .map_err(|e| format!("ssh could not start: {e}"))?;
    let (Some(stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err("ssh has no pipes".into());
    };
    let complaint = tokio::spawn(async move {
        let mut last = String::new();
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(said)) = lines.next_line().await {
            if !notice(&said) {
                last = said.chars().take(300).collect();
            }
        }
        last
    });
    let (out, writer) = Out::to(stdin);
    let most = link.calls.unwrap_or_else(|| {
        CALLS_PER_CPU * std::thread::available_parallelism().map_or(1, |n| n.get())
    });
    let verdicts: Verdicts = Arc::default();
    // The calls in flight, ended with the dial however it ends: dropped
    // with it, they are aborted too.
    let mut running = tokio::task::JoinSet::new();
    let mut calls: HashMap<u64, tokio::task::AbortHandle> = HashMap::new();
    // What else comes down with a call that runs while it streams, as the
    // voice call does, by its number.
    let mut streams: HashMap<u64, mpsc::UnboundedSender<Message>> = HashMap::new();
    let mut stdout = lines(BufReader::new(stdout), LINE_BYTES, None);
    let mut ping = tokio::time::interval(PING);
    let mut refused = None;
    // The build the host said it runs, once it has.
    let mut there: Option<Value> = None;
    // What the host was last told this machine has, told again as it
    // changes: a server added or taken away, agent-browser installed. Read
    // apart from the calls, since a server starting holds what it knows.
    let mut told: Option<Arc<Value>> = None;
    let (fresh, mut freshened) = mpsc::channel::<Value>(1);
    let refresher = {
        let (link, hub) = (link.clone(), hub.clone());
        tokio::spawn(async move {
            let mut every = tokio::time::interval(PING);
            loop {
                every.tick().await;
                if fresh.send(lends(&link, &hub, most).await).await.is_err() {
                    return;
                }
            }
        })
    };
    // Aborted however the dial ends, dropped included.
    let _refresher = AbortOnDrop(refresher);
    // What this machine lends, being gathered for the host's hello.
    let mut gathering: Option<AbortOnDrop<Value>> = None;
    loop {
        tokio::select! {
            said = stdout.recv() => {
                let Some(Ok((mut said, slot))) = said else { break };
                if let Some(hello) = said.value.get("hello") {
                    if hello["protocol"].as_u64() != Some(PROTOCOL) {
                        refused = Some(format!(
                            "{} runs another Sonny (link protocol {}, here {PROTOCOL}): run the same Sonny on both",
                            link.host, hello["protocol"]
                        ));
                    }
                    // Whatever the protocols: ends apart are what an
                    // upgrade brings together.
                    upgrade_behind(key, link, &hello["build"]);
                    there = Some(hello["build"].clone());
                    // What this machine lends is gathered beside the
                    // session, which pings on meanwhile: a server another
                    // call is starting can hold its listing past the
                    // host's patience for a machine that says nothing.
                    let (link, hub) = (link.clone(), hub.clone());
                    gathering = Some(AbortOnDrop(tokio::spawn(async move { lends(&link, &hub, most).await })));
                    continue;
                }
                let Some(id) = said.value["id"].as_u64() else { continue };
                if let Some(called) = said.value.get_mut("call") {
                    while running.try_join_next().is_some() {}
                    calls.retain(|_, job| !job.is_finished());
                    streams.retain(|_, stream| !stream.is_closed());
                    // Those let go count no more, though their tasks may
                    // not have ended yet.
                    if calls.len() >= most {
                        let (out, busy) = (out.clone(), busy(&machine_of(link), most as u64));
                        tokio::spawn(async move {
                            let mut reply = done(Err(busy));
                            reply.value["id"] = id.into();
                            let _ = out.send(reply).await;
                        });
                        continue;
                    }
                    let asker = Asker {
                        id,
                        out: out.clone(),
                        verdicts: verdicts.clone(),
                        seq: AtomicU64::new(0),
                    };
                    // Taken, not copied: it may carry a file's whole bytes.
                    let (called, bin, link, hub, out, key) = (
                        called.take(),
                        said.bin,
                        link.clone(),
                        hub.clone(),
                        out.clone(),
                        key.to_owned(),
                    );
                    let stream = (called["tool"] == voice::NAME).then(|| {
                        let (to, from) = mpsc::unbounded_channel();
                        streams.insert(id, to);
                        from
                    });
                    let job = running.spawn(async move {
                        out.tell(&json!({"id": id, "ack": true}));
                        let answer = match stream {
                            Some(down) => voice::lend(id, &called["payload"], down, &out)
                                .await
                                .map(|value| (Message::json(value), None)),
                            None => lend(&key, &link, &hub, called, bin, asker, slot).await,
                        };
                        let (answer, slot) = match answer {
                            Ok((msg, slot)) => (Ok(msg), slot),
                            Err(error) => (Err(error), None),
                        };
                        let mut reply = done(answer);
                        reply.value["id"] = id.into();
                        if let Err(e) = out.queue(None, Payload::Owned(reply), slot).await {
                            let mut failed = done(Err(("link_refused", e.to_string())));
                            failed.value["id"] = id.into();
                            let _ = out.send(failed).await;
                        }
                    });
                    calls.insert(id, job);
                } else if said.value.get("cancel").is_some() {
                    streams.remove(&id);
                    if let Some(job) = calls.remove(&id) {
                        job.abort();
                    }
                } else if said.value.get("audio").is_some() {
                    if let Some(stream) = streams.get(&id) {
                        let _ = stream.send(said);
                    }
                } else if let Some(seq) = said.value["seq"].as_u64()
                    && let Some(verdict) = said.value.get_mut("verdict")
                    && let Some(waiting) = verdicts.lock().unwrap().remove(&(id, seq))
                {
                    let _ = waiting.send(verdict.take());
                }
            }
            _ = ping.tick() => {
                // With its protocol, so a host on another refuses it at
                // once instead of counting it connected until its hello.
                out.tell(&json!({"ping": true, "protocol": PROTOCOL}));
                // Said again while the session is up, so how the link
                // stands follows the session whatever wrote it last.
                if told.is_some() && refused.is_none() {
                    stood(key, link, None, None);
                }
                // Looked at again while the session lasts, which it may for
                // days: a pair still apart is tried again when it is due.
                if let Some(there) = &there {
                    upgrade_behind(key, link, there);
                }
            }
            gathered = async { (&mut gathering.as_mut().unwrap().0).await }, if gathering.is_some() => {
                gathering = None;
                let Ok(lends) = gathered else { break };
                let back = away.as_ref().filter(|_| refused.is_none());
                told = Some(out.tell_lends(lends, back).await?);
                match &refused {
                    None => *away = None,
                    Some(refused) => {
                        let gone = away.get_or_insert_with(|| json!({"since": now_ms()}));
                        gone["error"] = refused.clone().into();
                    }
                }
                stood(key, link, away.as_ref(), there.as_ref());
            }
            Some(lends) = freshened.recv() => {
                if refused.is_none() && told.as_ref().is_some_and(|hello| hello["hello"]["lends"] != lends) {
                    told = Some(out.tell_lends(lends, None).await?);
                }
            }
        }
    }
    running.abort_all();
    writer.abort();
    let _ = child.kill().await;
    let said = complaint.await.unwrap_or_default();
    Err(refused.unwrap_or(match said.is_empty() {
        true => "the link closed".into(),
        false => said,
    }))
}

/// Whether ssh's line `said` says nothing of why a session ended: blank,
/// or one of the notices it heads with `**`, as of a key exchange, which
/// it prints on sessions that go on to work.
fn notice(said: &str) -> bool {
    let said = said.trim();
    said.is_empty() || said.starts_with("**")
}

/// A task aborted when this is dropped.
struct AbortOnDrop<T = ()>(tokio::task::JoinHandle<T>);
impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// What this machine lends over `link`: its browser, while agent-browser
/// is here, its desktop, while agents here can use it, its MCP servers as
/// last listed, and opens; and how many calls it takes at once.
async fn lends(link: &agent_client::config::Link, hub: &crate::mcp::Hub, calls: usize) -> Value {
    let config = agent_client::config::load().unwrap_or_default();
    hub.configure(&config.sonny.mcp_servers).await;
    let mut servers = serde_json::Map::new();
    for (name, server) in config.sonny.mcp_servers.iter().filter(|(_, s)| s.enabled) {
        let known = hub.known(name).await.unwrap_or_default();
        let tools: Vec<Value> = (known.tools.iter())
            .filter(|tool| crate::mcp::allowed(server, tool["name"].as_str().unwrap_or_default()))
            .cloned()
            .collect();
        let description = server.description.clone().or(known.instructions);
        servers.insert(
            name.clone(),
            json!({"description": description, "tools": tools}),
        );
    }
    json!({
        "id": this_id(),
        "browser": crate::trusted::here("agent-browser"),
        "uploads": true,
        "signed_in": !link.browser_profile.is_empty(),
        "signins": match copies_signins(link) {
            true => "copied",
            false => "own",
        },
        "calls": calls,
        "desktop": crate::desktop::here(),
        "open": true,
        "files": true,
        "voice": crate::voice::helper().is_some(),
        "servers": servers,
        "build": build(),
        "upgrade": link.upgrade,
        "shell": crate::agent_at(&crate::agent_places_here()).ok().map(|_| {
            let (writable, start) = lent_folders(link);
            // The network goes with folders to write, as a sandbox's does.
            let network = link.network && !writable.is_empty();
            json!({"writable": writable, "start": start, "network": network})
        }),
    })
}

/// The folders `link`'s agents write here, each by its full path, and the
/// one their relative paths start from: the first, else the home folder.
fn lent_folders(link: &agent_client::config::Link) -> (Vec<String>, String) {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/".to_owned());
    let writable: Vec<String> = (link.writable.iter())
        .map(|folder| match folder.strip_prefix("~/") {
            Some(rest) => format!("{home}/{rest}"),
            None if folder == "~" => home.clone(),
            None => folder.clone(),
        })
        .collect();
    let start = writable.first().cloned().unwrap_or(home);
    (writable, start)
}

/// The name a call of the agents' own shell and file tools goes down a
/// link under.
pub const TOOL: &str = "tool";

/// The agents' own tools a machine runs for another's agents.
pub const LENT_TOOLS: [&str; 5] = ["shell", "read", "write", "edit", "apply_patch"];

/// Run one call of `link`'s agents' own shell or file tool here, with
/// `agent`'s `agent tool`: in this machine's sandbox, writing only the
/// folders the link names, within `left`. Its result as a step's reply
/// gives it: `{"output", "failed", "parts"?}`.
async fn lent_tool(
    agent: &Path,
    link: &agent_client::config::Link,
    payload: &Value,
    left: Duration,
) -> Result<Value, Failed> {
    let name = payload["name"].as_str().unwrap_or_default();
    if !LENT_TOOLS.contains(&name) {
        return Err(("tool_refused", format!("{name} is not lent here")));
    }
    let (writable, start) = lent_folders(link);
    let mut command = tokio::process::Command::new(agent);
    command.arg("tool");
    for folder in &writable {
        command.arg("--writable").arg(folder);
    }
    if link.network && !writable.is_empty() {
        command.arg("--network");
    }
    // It runs while its stdin is open: a call stopped here, or this
    // process gone, closes it, and the call's commands stop with it, as
    // the daemon stops them, where a kill would leave them running.
    command
        .arg("--held")
        .arg("--workdir")
        .arg(&start)
        .arg(name)
        // On stdin, as a file's whole content may pass what one argument
        // of a command holds.
        .arg("-")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = agent_client::process::spawn_tokio(&mut command)
        .map_err(|e| ("tool_refused", e.to_string()))?;
    let mut held = child.stdin.take();
    if let Some(stdin) = &mut held {
        use tokio::io::AsyncWriteExt;
        let line = format!("{}\n", payload["arguments"]);
        if let Err(error) = stdin.write_all(line.as_bytes()).await {
            return Err(("tool_refused", error.to_string()));
        }
    }
    let ran = match tokio::time::timeout(left, child.wait_with_output()).await {
        Ok(ran) => ran.map_err(|e| ("tool_refused", e.to_string()))?,
        Err(_) => return Err(("timed_out", format!("{name} ran out of time"))),
    };
    match serde_json::from_slice::<Value>(&ran.stdout) {
        Ok(answer) if ran.status.success() && answer.get("output").is_some() => Ok(answer),
        _ => Err((
            "tool_refused",
            String::from_utf8_lossy(&ran.stderr).trim().to_owned(),
        )),
    }
}

/// Answer `called`, a call of the agents over `link`, with `asker` putting
/// to their gate what it asks to confirm.
async fn lend(
    key: &str,
    link: &agent_client::config::Link,
    hub: &crate::mcp::Hub,
    mut called: Value,
    bin: Vec<u8>,
    asker: Asker,
    slot: Option<BulkSlot>,
) -> Result<Received, Failed> {
    let mut payload = called["payload"].take();
    let steps = Steps::over(asker);
    let left = Duration::from_millis(payload["timeout_ms"].as_u64().unwrap_or(600_000));
    // Browser uploads keep their input slot through staging. An ordinary
    // tool may wait on its agent's approval, which holds no codec capacity.
    let slot = slot.filter(|_| called["tool"] == crate::browser::NAME);
    let answer = match called["tool"].as_str() {
        Some(crate::browser::NAME) => {
            let browsed = crate::browser::lent(
                &mut payload,
                bin,
                key,
                &link.host,
                &link.browser_profile,
                link.browser_signins,
                &steps,
                slot,
            );
            return match tokio::time::timeout(left.min(crate::browser::TIMEOUT), browsed).await {
                Ok(answer) => answer,
                Err(_) => Err(("timed_out", "the browser's commands ran out of time".into())),
            };
        }
        Some(crate::desktop::NAME) => {
            let driven = crate::desktop::lent(&payload, &steps);
            match tokio::time::timeout(left.min(crate::desktop::TIMEOUT), driven).await {
                Ok(answer) => answer.map(Message::json),
                Err(_) => Err(("timed_out", "the desktop's commands ran out of time".into())),
            }
        }
        Some(crate::exec::NAME) => {
            let input = payload["input"].as_str().unwrap_or_default();
            let bot = match lent_agent(key, &payload) {
                Ok(bot) => bot,
                Err(e) => return Err(("exec_refused", e)),
            };
            let named = payload["whole"].as_str().map(Path::new);
            // Kept apart from this machine's agents, and by the store there
            // too, since two stores may each have an agent of one name.
            // By a digest of the store's path: a name for a folder, one to
            // a store.
            use sha2::Digest;
            let store = payload["store"].as_str().unwrap_or_default();
            let digest = sha2::Sha256::digest(store.as_bytes());
            let store: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
            let space = Path::new(key).join(store);
            crate::exec::lent(hub, &bot, input, left, steps, named, &space)
                .await
                .map(Message::json)
                .map_err(|e| ("exec_refused", e))
        }
        Some(TOOL) => match crate::agent_at(&crate::agent_places_here()) {
            Ok(agent) => lent_tool(&agent, link, &payload, left)
                .await
                .map(Message::json),
            Err(missing) => Err(("tool_refused", missing)),
        },
        // Its writing and marking block, so off the runtime the link's
        // other calls and pings run on.
        Some("open") => match tokio::task::spawn_blocking(move || opened(&payload, &bin)).await {
            Ok(opened) => opened
                .map(|s| Message::json(Value::String(s)))
                .map_err(|e| ("open_refused", e)),
            Err(e) => Err(("open_refused", e.to_string())),
        },
        // Reading and converting block, as opening does.
        Some("file") => match tokio::task::spawn_blocking(move || handed(&payload)).await {
            Ok(handed) => handed.map_err(|e| ("file_refused", e)),
            Err(e) => Err(("file_refused", e.to_string())),
        },
        other => Err((
            "link_refused",
            format!("{} is not lent here", other.unwrap_or("that")),
        )),
    }?;
    Ok((answer, None))
}

/// The name the exec of `payload`'s agent keeps its state under here, by
/// the machine `key` that lent it: one file name, never a path, whatever
/// that machine sent.
fn lent_agent(key: &str, payload: &Value) -> Result<String, String> {
    let agent = payload["bot"].as_str().unwrap_or_default();
    if agent.contains(['/', '\0']) {
        return Err(format!("{agent:?} is not an agent's name"));
    }
    Ok(format!("{key}.{agent}"))
}

/// What the window of a machine this one links to asks of the person at
/// this one: a file they dropped from here (`path`, the picture in it with
/// `picture`), or the picture on the clipboard (`clipboard`). The person's
/// own window asks, as a drop or Ctrl-V: what an agent there could already
/// see through the desktop it is lent, so no gate asks again. `missing`
/// says the file is not here, for the next machine to be asked.
fn handed(payload: &Value) -> Result<Message, String> {
    if payload["clipboard"] == true {
        return Ok(match crate::attach::clipboard()? {
            Some(picture) => {
                let (meta, bin) = crate::attach::to_link(picture);
                Message::with_bin(json!({"picture": meta}), bin)
            }
            None => Message::json(json!({"none": true})),
        });
    }
    let path = Path::new(payload["path"].as_str().unwrap_or_default());
    if !path.is_absolute() {
        return Err("only a whole path is handed over".into());
    }
    let found = match std::fs::metadata(path) {
        Ok(found) => found,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Message::json(json!({"missing": true})));
        }
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    if !found.is_file() {
        return Err(format!("{} is not a file", path.display()));
    }
    if payload["picture"] == true {
        let picture = crate::attach::load(path)?;
        let (meta, bin) = crate::attach::to_link(picture);
        return Ok(Message::with_bin(json!({"picture": meta}), bin));
    }
    let name = path.display();
    if found.len() > OPEN_BYTES as u64 {
        return Err(format!("{name} is more than {} MB", OPEN_BYTES >> 20));
    }
    use std::io::Read;
    let mut bytes = Vec::with_capacity(found.len() as usize);
    (std::fs::File::open(path).map_err(|e| format!("{name}: {e}"))?)
        .take(OPEN_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{name}: {e}"))?;
    if bytes.len() > OPEN_BYTES {
        return Err(format!("{name} is more than {} MB", OPEN_BYTES >> 20));
    }
    Ok(Message::with_bin(json!({"file": true}), bytes))
}

/// Whether a machine linked here that hands over files is connected.
pub fn handing() -> bool {
    machines()
        .iter()
        .any(|machine| machine.files && up(&machine.name))
}

/// The address this process's SSH session comes from, when it has one.
fn ssh_client() -> Option<String> {
    let session = std::env::var("SSH_CONNECTION").ok()?;
    session.split_whitespace().next().map(str::to_owned)
}

/// The connected machines that hand over files, in the order to ask them:
/// those whose link comes from where this window's SSH session does, the
/// machine the person is at, first; with `only_theirs`, them alone while
/// any is.
fn handers(only_theirs: bool) -> Vec<String> {
    let lenders = (machines().into_iter()).filter(|machine| machine.files && up(&machine.name));
    in_turn(lenders.collect(), ssh_client().as_deref(), only_theirs)
}

/// The names of `machines` in the order [`handers`] asks them, for a
/// window whose SSH session comes from `client`.
fn in_turn(machines: Vec<Machine>, client: Option<&str>, only_theirs: bool) -> Vec<String> {
    let (theirs, others): (Vec<Machine>, Vec<Machine>) = (machines.into_iter())
        .partition(|machine| client.is_some() && machine.from.as_deref() == client);
    let others = match only_theirs && !theirs.is_empty() {
        true => Vec::new(),
        false => others,
    };
    (theirs.into_iter().chain(others))
        .map(|machine| machine.name)
        .collect()
}

/// How long a call waits for a machine whose calls are all taken
/// (`link_busy`) to take it, asked again every [`BUSY_AGAIN`].
const BUSY_WAIT: Duration = Duration::from_secs(60);
const BUSY_AGAIN: Duration = Duration::from_millis(250);

/// Why the machines linked here handed over nothing.
#[derive(Debug, PartialEq)]
enum Unhanded {
    /// None of these has the file, or none of them is connected.
    Nowhere(Vec<String>),
    /// Why it could not be had.
    Failed(String),
}

impl Unhanded {
    /// Said of the file dropped from `path`: where it was not found, or
    /// why it could not be had.
    fn dropped(self, path: &str) -> String {
        let name = (Path::new(path).file_name()).map_or(path.into(), |name| name.to_string_lossy());
        match self {
            Unhanded::Nowhere(asked) => format!(
                "{name} was not found on this machine or on {}",
                asked.join(" or ")
            ),
            Unhanded::Failed(why) => format!("{name}: {why}"),
        }
    }
}

/// What `payload` asks of the machines in `asked`, each in turn until one
/// has it: its answer, or why none did. A machine whose calls are all
/// taken is asked again until one frees. Blocks while it waits, on a
/// thread of its own.
fn hand(payload: Value, asked: Vec<String>) -> Result<Message, Unhanded> {
    if asked.is_empty() {
        return Err(Unhanded::Failed(
            "no machine linked here is connected".into(),
        ));
    }
    let answered = std::thread::spawn(move || {
        let runtime = (tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build())
        .map_err(|e| Unhanded::Failed(e.to_string()))?;
        for machine in &asked {
            let until = Instant::now() + BUSY_WAIT;
            loop {
                match runtime.block_on(call_admitted(
                    machine,
                    "file",
                    Message::json(payload.clone()),
                    None,
                    None,
                )) {
                    Ok((answer, _slot)) if answer.value["missing"] == true => break,
                    Ok((answer, _slot)) => return Ok(answer),
                    Err(("not_connected", _)) => break,
                    Err(("link_busy", _)) if Instant::now() < until => {
                        std::thread::sleep(BUSY_AGAIN)
                    }
                    Err((_, why)) => return Err(Unhanded::Failed(why)),
                }
            }
        }
        Err(Unhanded::Nowhere(asked))
    });
    answered
        .join()
        .map_err(|_| Unhanded::Failed("the link's thread failed".to_owned()))?
}

/// The picture in a file dropped from a machine linked here, at `path`
/// there, converted there when it is one models do not take as it is; or
/// why not, said of the file.
pub fn picture(path: &str) -> Result<crate::attach::Picture, String> {
    let asked = json!({"path": path, "picture": true});
    let answer = hand(asked, handers(false)).map_err(|why| why.dropped(path))?;
    crate::attach::from_link(&answer.value["picture"], answer.bin)
        .map_err(|why| Unhanded::Failed(why).dropped(path))
}

/// The picture on the clipboard of a machine linked here, if it holds one.
pub fn clipboard() -> Result<Option<crate::attach::Picture>, String> {
    // The clipboard of the machine the person is at: every machine has
    // one, so another is asked only when none is known to be theirs.
    let answer = hand(json!({"clipboard": true}), handers(true)).map_err(|why| match why {
        Unhanded::Nowhere(asked) => format!("not on {}", asked.join(" or ")),
        Unhanded::Failed(why) => why,
    })?;
    match answer.value["none"] == true {
        true => Ok(None),
        false => crate::attach::from_link(&answer.value["picture"], answer.bin).map(Some),
    }
}

/// A file dropped from a machine linked here, at `path` there, copied to
/// `to` here for the agent to read; or why not, said of the file.
pub fn copy(path: &str, to: &Path) -> Result<(), String> {
    let failed = |why: String| Unhanded::Failed(why).dropped(path);
    let answer = hand(json!({"path": path}), handers(false)).map_err(|why| why.dropped(path))?;
    if let Some(dir) = to.parent() {
        private(dir).map_err(|e| failed(e.to_string()))?;
    }
    std::fs::write(to, answer.bin).map_err(|e| failed(format!("{}: {e}", to.display())))
}

/// Where a file dropped from another machine is kept here, by its name
/// there: `~/.agent/sonny/dropped`, each under a name of its own.
pub fn kept_as(path: &str) -> Option<PathBuf> {
    let name = Path::new(path).file_name()?.to_str()?;
    let name: String = (name.chars())
        .map(|c| match c.is_alphanumeric() || "._- ()".contains(c) {
            true => c,
            false => '_',
        })
        .collect();
    let name = name.trim_start_matches('.');
    let name = if name.is_empty() { "file" } else { name };
    let nonce = crate::attach::nonce();
    let name = bounded(name, NAME_BYTES - nonce[..8].len() - 1);
    Some(
        mine()?
            .parent()?
            .join("dropped")
            .join(format!("{}-{name}", &nonce[..8])),
    )
}

/// The most bytes a file's name may have on the file systems Sonny runs on.
const NAME_BYTES: usize = 255;

/// `name` in at most `most` bytes: the end of what comes before its
/// extension cut, at a character's edge, to keep the extension.
fn bounded(name: &str, most: usize) -> String {
    if name.len() <= most {
        return name.to_owned();
    }
    let extension = match name.rfind('.') {
        Some(dot) if name.len() - dot <= 16 => &name[dot..],
        _ => "",
    };
    let mut cut = most - extension.len();
    while !name.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}{extension}", &name[..cut])
}

/// Open what another machine sent: a web address in the browser, or a file
/// a viewer shows, kept in Sonny's folder and marked as downloaded.
fn opened(payload: &Value, bytes: &[u8]) -> Result<String, String> {
    if let Some(url) = payload["url"].as_str() {
        if !url.starts_with("https://") && !url.starts_with("http://") {
            return Err("only web addresses open here".into());
        }
        {
            let _held = agent_client::process::held();
            open::that_detached(url)
        }
        .map_err(|e| e.to_string())?;
        return Ok(format!("opened {url}"));
    }
    let name = payload["file"]["name"].as_str().unwrap_or_default();
    let name: String = (name.chars())
        .map(|c| match c.is_alphanumeric() || "._- ".contains(c) {
            true => c,
            false => '_',
        })
        .collect();
    let name = name.trim_start_matches('.').to_owned();
    if name.is_empty() || !viewed(&name) {
        return Err(format!("{name} is not a file a viewer opens"));
    }
    if bytes.len() > OPEN_BYTES {
        return Err(format!("{name} is more than {} MB", OPEN_BYTES >> 20));
    }
    let dir = mine().ok_or("HOME is not set")?.join("opened");
    private(&dir).map_err(|e| e.to_string())?;
    let file = dir.join(format!("{}-{name}", &nonce()[..8]));
    std::fs::write(&file, bytes).map_err(|e| e.to_string())?;
    if cfg!(target_os = "macos") {
        // As a browser marks what it downloads, so Gatekeeper asks first.
        let mark = format!("0081;{:x};Sonny;", now_ms() / 1000);
        let _ = agent_client::process::status(
            std::process::Command::new("/usr/bin/xattr")
                .args(["-w", "com.apple.quarantine", &mark])
                .arg(&file),
        );
    }
    {
        let _held = agent_client::process::held();
        open::that_detached(&file)
    }
    .map_err(|e| e.to_string())?;
    Ok(format!("opened {name}"))
}

// ---- `sonny link` ----

const USAGE: &str = "usage:
  sonny link HOST [--machine NAME] [--name NAME]   link this machine to HOST, for its agents to use
  sonny link browser [NAME] [URL]                  open the link's browser here, to sign in for its agents
  sonny link off NAME                              take the link away
  sonny link forget MACHINE                        on a host: forget a machine linked to it
  sonny link                                       the links, and the machines linked here";

/// `sonny link ...`.
pub fn cli(args: &[String]) -> Result<(), String> {
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())
    };
    match args {
        [] => {
            list();
            Ok(())
        }
        [serve, machine] if serve == "serve" => runtime()?.block_on(serve_machine(machine.clone())),
        // Run by the voice helper as its audio half, not by the person.
        [lent, machine] if lent == voice::NAME => runtime()?.block_on(voice::borrow(machine)),
        [forget, machine] if forget == "forget" => forget_machine(machine),
        [off, name] if off == "off" => off_link(name),
        [browser, rest @ ..] if browser == "browser" && rest.len() <= 2 => {
            runtime()?.block_on(show_browser(rest))
        }
        [first, rest @ ..]
            if !first.starts_with('-')
                && !matches!(first.as_str(), "off" | "serve" | "forget" | "browser") =>
        {
            setup(first, rest)
        }
        _ => Err(USAGE.into()),
    }
}

/// Whether the link's agents' browser takes the person's sign-ins as it
/// starts: copied from a profile of theirs, as `browser_signins` says.
fn copies_signins(link: &agent_client::config::Link) -> bool {
    link.browser_signins == agent_client::config::BrowserSignins::Copied
        && !link.browser_profile.is_empty()
        && !crate::browser::is_folder(&link.browser_profile)
}

/// `sonny link browser [NAME] [URL]`: the browser the agents of the link
/// `NAME` share, the only one when it is not named, opened in a window
/// here at `URL`, for the person to sign in there for them.
async fn show_browser(args: &[String]) -> Result<(), String> {
    let path = agent_client::config::path().ok_or("HOME is not set")?;
    let config = agent_client::config::read(&path)?;
    let links = &config.sonny.links;
    let named =
        |word: &String| (links.iter()).find(|(key, link)| *key == word || link.host == *word);
    let (found, url) = match args {
        [name, url] => (named(name).ok_or(format!("no link {name}"))?, Some(url)),
        [word] => match named(word) {
            Some(found) => (found, None),
            None => (only(links)?, Some(word)),
        },
        _ => (only(links)?, None),
    };
    let (key, link) = found;
    let url = url.map_or("about:blank", String::as_str);
    let dir =
        crate::browser::show_link_browser(key, &link.browser_profile, link.browser_signins, url)
            .await?;
    println!(
        "{key}'s browser is open on {}: sign in there, and its agents use it at their next call; \
         what you sign in to stays with it",
        dir.display()
    );
    Ok(())
}

/// The one link of `links`, when there is one.
fn only(
    links: &BTreeMap<String, agent_client::config::Link>,
) -> Result<(&String, &agent_client::config::Link), String> {
    let mut all = links.iter();
    match (all.next(), all.next()) {
        (Some(only), None) => Ok(only),
        (None, _) => Err("no link here: `sonny link HOST` makes one".into()),
        _ => Err(format!(
            "which link? {}",
            links.keys().cloned().collect::<Vec<_>>().join(", ")
        )),
    }
}

async fn serve_machine(machine: String) -> Result<(), String> {
    serve(machine).await
}

/// The name a host's link goes by: its first word, as `box` of
/// `me@box.example.com`.
fn name_of(host: &str) -> String {
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    let first = host.split(['.', ':']).next().unwrap_or(host);
    let name: String = (first.chars())
        .map(
            |c| match c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                true => c,
                false => '-',
            },
        )
        .take(64)
        .collect();
    match name.is_empty() {
        true => "link".into(),
        false => name,
    }
}

/// `sonny link HOST`: find Sonny there, installing this version when it is
/// not, then keep the link in the config, which the tool host dials.
fn setup(host: &str, rest: &[String]) -> Result<(), String> {
    let (mut machine, mut name) = (None, None);
    let mut rest = rest.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--machine" => machine = rest.next().cloned(),
            "--name" => name = rest.next().cloned(),
            _ => return Err(USAGE.into()),
        }
    }
    let name = name.unwrap_or_else(|| name_of(host));
    let path = agent_client::config::path().ok_or("HOME is not set")?;
    let kept = (std::fs::read_to_string(&path).ok())
        .and_then(|text| text.parse::<toml::Table>().ok())
        .and_then(|whole| {
            let kept = whole.get("sonny")?.get("links")?.get(name.as_str())?;
            kept.as_table().cloned()
        });
    // Linked again, it keeps the name its agents know it by.
    let machine = machine
        .or_else(|| Some(kept.as_ref()?.get("machine")?.as_str()?.to_owned()))
        .unwrap_or_else(this_machine);
    if !agent_client::config::named(&name) || !agent_client::config::named(&machine) {
        return Err("a name is 1 to 64 letters, digits, _ or -".into());
    }
    if host.starts_with('-') || host.contains(char::is_whitespace) {
        return Err(format!("{host} is not a host ssh dials"));
    }
    println!("Looking for Sonny on {host}…");
    let found = |host: &str| -> Result<Option<String>, String> {
        let out = agent_client::process::output(std::process::Command::new("ssh")
            .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=20", "--", host])
            .arg("sh -lc 'command -v sonny || { test -x \"$HOME/.local/bin/sonny\" && echo \"$HOME/.local/bin/sonny\"; }'"))
            .map_err(|e| format!("ssh could not start: {e}"))?;
        match out.status.code() {
            Some(255) => Err(format!(
                "ssh could not reach {host}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )),
            _ => Ok(String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(str::trim)
                .find(|line| line.starts_with('/'))
                .map(str::to_owned)),
        }
    };
    let command = match found(host)? {
        Some(command) => command,
        None => {
            // This release there; a build from main (0.0.0) is no release,
            // so the latest one.
            let (shown, pinned) = match env!("CARGO_PKG_VERSION") {
                "0.0.0" => ("the latest release".to_owned(), String::new()),
                version => (version.to_owned(), format!("SONNY_VERSION={version} ")),
            };
            println!("Sonny is not on {host}; installing {shown} there…");
            let install = format!(
                "curl -fsSL https://raw.githubusercontent.com/lydakis/agent/main/install.sh | {pinned}sh"
            );
            let status = agent_client::process::status(
                std::process::Command::new("ssh").args(["-t", "--", host, &install]),
            )
            .map_err(|e| format!("ssh could not start: {e}"))?;
            if !status.success() {
                return Err(format!("installing Sonny on {host} failed"));
            }
            found(host)?.ok_or(format!("Sonny is still not found on {host}"))?
        }
    };
    let there = agent_client::process::output(std::process::Command::new("ssh").args([
        "-o",
        "BatchMode=yes",
        "--",
        host,
        &format!("{} --version", quoted(&command)),
    ]))
    .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
    .unwrap_or_default();
    // What the person set on this link besides stays when it is linked
    // again to the same host: its browser profile above all, which would
    // otherwise fall back to their signed-in one.
    let mut table = (kept)
        .filter(|kept| kept.get("host").and_then(toml::Value::as_str) == Some(host))
        .unwrap_or_default();
    table.insert("host".into(), toml::Value::String(host.to_owned()));
    table.insert("machine".into(), toml::Value::String(machine.clone()));
    table.insert("command".into(), toml::Value::String(command.clone()));
    // Written, so the person sees what happens and where to turn it off.
    let upgrade = (table.entry("upgrade"))
        .or_insert(toml::Value::Boolean(true))
        .as_bool()
        .unwrap_or(true);
    agent_client::config::set_table(&path, &format!("sonny.links.{name}"), Some(&table))?;
    println!("{host} runs {there}");
    println!(
        "Linked. While this machine's daemon runs, {host}'s agents can use its browser, its MCP servers and opens, as the machine `{machine}`."
    );
    if upgrade {
        println!(
            "Upgrading either machine upgrades the other: as the link connects, the one behind runs `sonny upgrade` (upgrade = false under [sonny.links.{name}] turns it off)."
        );
    }
    if !crate::boot::on() {
        agent_client::config::write(
            &path,
            &[("sonny.start_at_boot", Some(toml::Value::Boolean(true)))],
        )?;
        println!(
            "The daemon now {}, so the link comes back by itself.",
            crate::boot::apply(true)?
        );
    }
    Ok(())
}

/// `sonny link off NAME`: the link let go, and the machine it reached told
/// to forget this one.
fn off_link(name: &str) -> Result<(), String> {
    let path = agent_client::config::path().ok_or("HOME is not set")?;
    let config = agent_client::config::read(&path)?;
    let Some((key, link)) =
        (config.sonny.links.iter()).find(|(key, link)| *key == name || link.host == name)
    else {
        // A machine linked to this one is forgotten here, not taken off.
        return Err(
            match machines().iter().any(|machine| machine.name == name) {
                true => format!(
                    "{name} is a machine linked here, not a link of this machine's: \
                 `sonny link forget {name}` forgets it"
                ),
                false => format!("no link {name}"),
            },
        );
    };
    agent_client::config::set_table(&path, &format!("sonny.links.{key}"), None)?;
    let sonny = link.command.as_deref().unwrap_or("sonny");
    let machine = machine_of(link);
    let forget = format!("{} link forget {}", quoted(sonny), quoted(&machine));
    let told = agent_client::process::status(std::process::Command::new("ssh").args([
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=20",
        "--",
        &link.host,
        &forget,
    ]))
    .is_ok_and(|status| status.success());
    if let Some(dir) = mine() {
        let _ = std::fs::remove_file(dir.join(format!("{key}.json")));
    }
    match told {
        true => println!(
            "{key} is off; {}'s agents no longer see {machine}",
            link.host
        ),
        false => println!(
            "{key} is off; {} was not reached, so its agents see {machine} until it is: `sonny link forget {machine}` there",
            link.host
        ),
    }
    Ok(())
}

/// `sonny link forget MACHINE`: a machine linked here taken out of its
/// agents' tools. One not linked here is gone already, which `sonny link
/// off` on that machine counts on.
fn forget_machine(machine: &str) -> Result<(), String> {
    let dir = here().ok_or("HOME is not set")?;
    println!("{}", forget_in(&dir, machine));
    Ok(())
}

/// [`forget_machine`], with the machines linked here kept in `dir`: what
/// it did.
fn forget_in(dir: &Path, machine: &str) -> String {
    if !agent_client::config::named(machine) || !dir.join(format!("{machine}.json")).exists() {
        let linked: Vec<String> = machines_in(dir).into_iter().map(|m| m.name).collect();
        return match linked.is_empty() {
            true => format!("No machine {machine} is linked here."),
            false => format!(
                "No machine {machine} is linked here, only {}.",
                linked.join(", ")
            ),
        };
    }
    for suffix in ["json", "seen", "ended", "away"] {
        let _ = std::fs::remove_file(dir.join(format!("{machine}.{suffix}")));
    }
    format!("{machine} is forgotten here, until it connects again.")
}

/// What `sonny link` says of the releases at the ends of `link`, `key`,
/// whose host last said it runs `there`: nothing while they match, else
/// both, and how the upgrade that brings them together went.
fn releases(key: &str, link: &agent_client::config::Link, there: &Value) -> String {
    let here = build();
    if there.is_null() || behind(&here, there) == Behind::Neither {
        return String::new();
    }
    let mut said = format!(
        " · {} runs {}, this machine {}",
        link.host,
        shown(there),
        shown(&here)
    );
    if !link.upgrade {
        return said + " (upgrade = false)";
    }
    let Some(dir) = mine() else {
        return said;
    };
    let tried: Value = (std::fs::read(dir.join(format!("{key}.upgrade.json"))).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    // What was tried for another pair of builds says nothing of these.
    if tried["here"] != here || tried["there"] != *there {
        return said;
    }
    let log = crate::tilde(&dir.join(format!("{key}.upgrade.log")).to_string_lossy());
    let at = ago(tried["at"].as_u64().unwrap_or(0));
    said += &match tried["ended"].as_str() {
        Some("running") => format!(" · upgrading to match, started {at} (output: {log})"),
        Some("failed") => format!(
            " · the upgrade to match failed {at}: {}; `sonny upgrade` on the end behind tries again (output: {log})",
            tried["detail"].as_str().unwrap_or("no reason given")
        ),
        _ => format!(
            " · upgraded {at}, still apart; tried again within five minutes (output: {log})"
        ),
    };
    said
}

/// `sonny link`: this machine's links, and the machines linked here.
fn list() {
    let (config, loaded) = match agent_client::config::load() {
        Ok(config) => (config, true),
        Err(error) => {
            println!("This machine's links are unknown while its config does not load: {error}");
            (agent_client::config::Config::default(), false)
        }
    };
    for (key, link) in &config.sonny.links {
        let said: Value = (mine()
            .and_then(|dir| std::fs::read(dir.join(format!("{key}.json"))).ok()))
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
        let how = match (said["connected"].as_bool(), said["error"].as_str()) {
            (Some(true), _) => "connected".to_owned(),
            (_, Some(error)) => {
                let since = said["since"].as_u64().unwrap_or_default();
                format!(
                    "not connected for {}: {error}",
                    span(now_ms().saturating_sub(since))
                )
            }
            _ => "not connected yet".to_owned(),
        };
        // As the link in use names it, which a config just changed, or a
        // tool host that has not read it, may not yet.
        let named = machine_of(link);
        let name = match said["machine"].as_str() {
            Some(live) if live != named => {
                format!("{live} (the config says {named}, not yet in use)")
            }
            _ => named,
        };
        println!(
            "{key}  this machine, linked to {} as {name} · {how}{}",
            link.host,
            releases(key, link, &said["there"])
        );
    }
    let dir = here();
    for machine in machines() {
        let why = || {
            (dir.as_deref())
                .and_then(|dir| why_down(dir, &machine.name))
                .map_or_else(String::new, |why| format!(": {why}"))
        };
        let connected = up(&machine.name);
        let how = match seen(&machine.name) {
            _ if connected => "connected".to_owned(),
            Some(ms) => format!("last connected {}{}", ago(ms), why()),
            None => format!("not connected yet{}", why()),
        };
        let mut lends = Vec::new();
        if machine.browser {
            lends.push("browser".to_owned());
        }
        if machine.desktop {
            lends.push("desktop".to_owned());
        }
        if !machine.servers.is_empty() {
            lends.push(format!("{} MCP servers", machine.servers.len()));
        }
        if machine.open {
            lends.push("opens".to_owned());
        }
        let runs = match machine.build.is_null() {
            true => String::new(),
            false => format!(" · runs {}", shown(&machine.build)),
        };
        println!(
            "{}  linked here · {how} · {}{runs}",
            machine.name,
            lends.join(", ")
        );
        // How it last came back: where a link that went and came back while
        // no one looked says why.
        if connected && let Some(back) = dir.as_deref().and_then(|dir| back_in(dir, &machine.name))
        {
            println!("    {back}");
        }
    }
    if loaded && config.sonny.links.is_empty() && machines().is_empty() {
        println!("No links. {USAGE}");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_lent_agents_name_is_one_file_name() {
        let named = |bot: &str| super::lent_agent("box", &serde_json::json!({"bot": bot}));
        assert_eq!(named("calc.lead").unwrap(), "box.calc.lead");
        for bad in ["../../x", "a/b", "a\0b"] {
            assert!(named(bad).is_err(), "{bad:?}");
        }
    }

    use super::*;

    #[test]
    fn a_host_s_link_is_named_by_its_first_word() {
        assert!(agent_client::config::named(&this_machine()));
        assert_eq!(name_of("box"), "box");
        assert_eq!(name_of("me@devbox.example.com"), "devbox");
        assert_eq!(name_of("me@10.0.0.2"), "10");
        assert_eq!(name_of("we_ird!"), "we_ird-");
    }

    #[test]
    fn a_machine_that_comes_or_goes_is_one_event_and_the_past_is_not_told() {
        let dir = scratch("news");
        let cursor = dir.join("cursor");
        std::fs::write(dir.join("laptop.json"), "{}").unwrap();
        let said = |news: &crate::lookout::sources::News| -> Vec<Value> {
            news.lines
                .iter()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        };
        // Away at the first look: nothing told, as nothing changed.
        let first = news_in(&dir, &cursor);
        assert!(first.lines.is_empty());
        assert!(first.mark_read());
        // It dials in.
        std::fs::write(dir.join("laptop.sock"), "").unwrap();
        std::fs::write(dir.join("laptop.seen"), now_ms().to_string()).unwrap();
        let came = news_in(&dir, &cursor);
        let lines = said(&came);
        assert_eq!(lines.len(), 1);
        assert_eq!(
            (&lines[0]["topic"], &lines[0]["text"], &lines[0]["state"]),
            (&json!("laptop"), &json!("connected"), &json!("up"))
        );
        // Read again before it is kept, it is the same event.
        assert_eq!(said(&news_in(&dir, &cursor))[0]["id"], lines[0]["id"]);
        assert!(came.mark_read());
        assert!(news_in(&dir, &cursor).lines.is_empty());
        // It goes quiet, as a machine asleep does.
        let quiet = now_ms() - SILENT.as_millis() as u64 - 60_000;
        std::fs::write(dir.join("laptop.seen"), quiet.to_string()).unwrap();
        let went = said(&news_in(&dir, &cursor));
        assert_eq!(went.len(), 1);
        assert_eq!(
            (&went[0]["state"], &went[0]["text"]),
            (
                &json!("down"),
                &json!("not connected, last heard 1 min ago: nothing came from it for 45 s")
            )
        );
        // A machine linked for the first time tells only that it came.
        std::fs::write(dir.join("desk.json"), "{}").unwrap();
        let gone = news_in(&dir, &cursor);
        let told = said(&gone);
        assert_eq!(
            told.iter().map(|l| &l["topic"]).collect::<Vec<_>>(),
            [&json!("laptop")]
        );
        assert!(gone.mark_read());
        // Heard again on the same connection, as a long answer arriving
        // does: news again, under an ID of its own.
        std::fs::write(dir.join("laptop.seen"), now_ms().to_string()).unwrap();
        let back = said(&news_in(&dir, &cursor));
        assert_eq!(back.len(), 1);
        assert_eq!(back[0]["state"], "up");
        assert_ne!(back[0]["id"], lines[0]["id"]);
        // Forgotten while connected: it went, once.
        let kept = news_in(&dir, &cursor);
        assert!(kept.mark_read());
        std::fs::remove_file(dir.join("laptop.json")).unwrap();
        let forgot = news_in(&dir, &cursor);
        let unlinked = said(&forgot);
        assert_eq!(
            (unlinked.len(), &unlinked[0]["state"], &unlinked[0]["text"]),
            (1, &json!("down"), &json!("no longer linked"))
        );
        assert!(forgot.mark_read());
        assert!(news_in(&dir, &cursor).lines.is_empty());
        // Linked again under the name: news under an ID none before had.
        std::fs::write(dir.join("laptop.json"), "{}").unwrap();
        let again = said(&news_in(&dir, &cursor));
        assert_eq!(again.len(), 1);
        assert_eq!(again[0]["state"], "up");
        let ids = [
            &lines[0]["id"],
            &went[0]["id"],
            &back[0]["id"],
            &unlinked[0]["id"],
        ];
        assert!(!ids.contains(&&again[0]["id"]), "{ids:?}");
    }

    #[test]
    fn a_machine_that_went_says_why_its_session_ended() {
        let dir = scratch("why");
        let cursor = dir.join("cursor");
        std::fs::write(dir.join("laptop.json"), "{}").unwrap();
        std::fs::write(dir.join("laptop.sock"), "").unwrap();
        std::fs::write(dir.join("laptop.seen"), now_ms().to_string()).unwrap();
        assert!(news_in(&dir, &cursor).mark_read());
        let down = |dir: &Path| -> Value {
            let news = news_in(dir, &cursor);
            let line = serde_json::from_str(&news.lines[0]).unwrap();
            assert!(news.mark_read());
            line
        };
        // Quiet with its session still there: its silence, which ends it.
        let quiet = now_ms() - SILENT.as_millis() as u64 - 60_000;
        std::fs::write(dir.join("laptop.seen"), quiet.to_string()).unwrap();
        assert_eq!(
            down(&dir)["text"],
            "not connected, last heard 1 min ago: nothing came from it for 45 s"
        );
        // Back, then its session ends as it says.
        std::fs::write(dir.join("laptop.seen"), now_ms().to_string()).unwrap();
        assert!(news_in(&dir, &cursor).mark_read());
        let heard = now_ms() - 120_000;
        let ended = json!({"at": now_ms(), "heard": heard, "why": "its SSH session ended"});
        std::fs::write(dir.join("laptop.ended"), ended.to_string()).unwrap();
        std::fs::write(dir.join("laptop.seen"), heard.to_string()).unwrap();
        std::fs::remove_file(dir.join("laptop.sock")).unwrap();
        assert_eq!(
            down(&dir)["text"],
            "not connected, last heard 2 min ago: its SSH session ended"
        );
        // A session that ended unseen says nothing of the one before it.
        let older = now_ms() - 300_000;
        std::fs::write(dir.join("laptop.seen"), older.to_string()).unwrap();
        assert_eq!(why_down(&dir, "laptop"), None);
    }

    /// A session serving machine `m` in `dir`, and the machine's two ends of
    /// it: what it writes, and the frames it reads.
    fn dialed(
        dir: &Path,
    ) -> (
        tokio::task::JoinHandle<Result<(), String>>,
        tokio::io::DuplexStream,
        mpsc::Receiver<std::io::Result<Received>>,
    ) {
        let (writes, input) = tokio::io::duplex(1 << 16);
        let (output, reads) = tokio::io::duplex(1 << 16);
        let dir = dir.to_owned();
        let session = tokio::spawn(async move { session(&dir, "m", input, output).await });
        (
            session,
            writes,
            lines(BufReader::new(reads), LINE_BYTES, None),
        )
    }

    async fn until(what: impl Fn() -> bool) {
        let started = Instant::now();
        while !what() {
            assert!(started.elapsed() < Duration::from_secs(10), "never came");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn a_machine_on_link_protocol_1_never_reads_connected_and_its_refusal_says_why() {
        let dir = scratch("protocol-1");
        let cursor = dir.join("cursor");
        std::fs::write(dir.join("m.json"), "{}").unwrap();
        // Last heard a moment ago, by a session that ended as Sonny was
        // upgraded here.
        let heard = now_ms() - 1000;
        std::fs::write(dir.join("m.seen"), heard.to_string()).unwrap();
        assert!(news_in(&dir, &cursor).mark_read());
        let why = "it runs an older Sonny (link protocol 1, here 2): run the same Sonny on both";
        for _ in 0..3 {
            let (session, mut writes, mut reads) = dialed(&dir);
            // This end still says its hello, the build an upgrade matches.
            let hello = reads.recv().await.unwrap().unwrap().0;
            assert_eq!(hello.value["hello"]["protocol"], PROTOCOL);
            assert!(hello.value["hello"].get("build").is_some());
            // Serving, but not heard: not connected.
            assert!(dir.join("m.sock").exists());
            assert!(!up_in(&dir, "m"));
            assert!(news_in(&dir, &cursor).lines.is_empty());
            // Protocol 1 says a JSON object a line, its ping first.
            writes.write_all(b"{\"ping\":true}\n").await.unwrap();
            let ended = tokio::time::timeout(Duration::from_secs(10), session).await;
            ended.unwrap().unwrap().unwrap();
            assert!(!dir.join("m.sock").exists());
            assert!(news_in(&dir, &cursor).lines.is_empty());
            // When it was last connected stays as it was.
            assert_eq!(seen_in(&dir, "m"), Some(heard));
            assert_eq!(why_down(&dir, "m").as_deref(), Some(why));
            let (code, detail) = not_connected(&dir, "m");
            assert_eq!(code, "not_connected");
            assert_eq!(
                detail,
                format!("m is not connected: {why}; it was last connected just now")
            );
        }
    }

    #[tokio::test]
    async fn a_session_refused_after_another_took_its_place_leaves_that_one_be() {
        let dir = scratch("refused-replaced");
        std::fs::write(dir.join("m.json"), "{}").unwrap();
        let (old, mut old_writes, mut old_reads) = dialed(&dir);
        old_reads.recv().await.unwrap().unwrap();
        // The machine, upgraded, dials again before the old session read a word.
        let (new, writes, mut reads) = dialed(&dir);
        reads.recv().await.unwrap().unwrap();
        let (out, writing) = Out::to(writes);
        out.tell(&json!({"ping": true, "protocol": PROTOCOL}));
        until(|| up_in(&dir, "m")).await;
        let seen = seen_in(&dir, "m");
        old_writes.write_all(b"{\"ping\":true}\n").await.unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(10), old).await;
        ended.unwrap().unwrap().unwrap();
        assert!(up_in(&dir, "m"));
        assert_eq!(seen_in(&dir, "m"), seen);
        drop((out, writing));
        let ended = tokio::time::timeout(Duration::from_secs(10), new).await;
        ended.unwrap().unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_machine_whose_hello_says_another_protocol_is_kept_on_but_never_connected() {
        let dir = scratch("protocol-3");
        let cursor = dir.join("cursor");
        std::fs::write(dir.join("m.json"), "{}").unwrap();
        assert!(news_in(&dir, &cursor).mark_read());
        let (session, writes, mut reads) = dialed(&dir);
        let (out, _writing) = Out::to(writes);
        let hello = reads.recv().await.unwrap().unwrap().0;
        assert_eq!(hello.value["hello"]["protocol"], PROTOCOL);
        // A caller let in before the hello, proved after it.
        let early = tokio::net::UnixStream::connect(dir.join("m.sock"))
            .await
            .unwrap();
        let (early, mut calling) = early.into_split();
        let mut early = BufReader::new(early);
        let challenge = line(&mut early, 1024, None).await.unwrap().unwrap();
        let challenge = challenge["challenge"].as_str().unwrap().to_owned();
        out.tell(&json!({"ping": true}));
        out.tell(&json!({"hello": {"protocol": PROTOCOL + 1, "lends": {"browser": true}}}));
        until(|| !dir.join("m.sock").exists()).await;
        private(&dir.join(".proof")).unwrap();
        std::fs::File::create(dir.join(".proof").join(&challenge)).unwrap();
        let proof = codec::encode_control(&json!({"proof": challenge}));
        write_frame(&mut calling, &proof).await.unwrap();
        let called = json!({"call": {"tool": crate::browser::NAME, "payload": {}}});
        write_frame(&mut calling, &codec::encode_control(&called))
            .await
            .unwrap();
        let refused = receive(&mut early, LINE_BYTES, None)
            .await
            .unwrap()
            .unwrap()
            .0;
        assert_eq!(refused.value["done"]["error"]["code"], "not_connected");
        assert!(!session.is_finished(), "kept on");
        // Never heard here before, and still not.
        assert_eq!(seen_in(&dir, "m"), None);
        assert!(!up_in(&dir, "m"));
        assert!(news_in(&dir, &cursor).lines.is_empty());
        // What it said it lends is not taken.
        assert_eq!(std::fs::read_to_string(dir.join("m.json")).unwrap(), "{}");
        let why = "it runs a newer Sonny (link protocol 3, here 2): run the same Sonny on both";
        let called = call_in(
            &dir,
            "m",
            crate::browser::NAME,
            Message::json(json!({})),
            None,
            None,
        );
        let (code, detail) = called.await.unwrap_err();
        assert_eq!(code, "not_connected");
        assert_eq!(detail, format!("m is not connected: {why}"));
        // Its pings keep it on, and say nothing of it here.
        out.tell(&json!({"ping": true}));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(seen_in(&dir, "m"), None);
        // Ended, it is still down for that reason.
        drop(out);
        drop(_writing);
        let ended = tokio::time::timeout(Duration::from_secs(10), session).await;
        ended.unwrap().unwrap().unwrap();
        assert_eq!(why_down(&dir, "m").as_deref(), Some(why));
        assert!(news_in(&dir, &cursor).lines.is_empty());
    }

    #[tokio::test]
    async fn a_ping_on_another_protocol_is_refused_before_its_hello() {
        let dir = scratch("ping-protocol");
        let cursor = dir.join("cursor");
        std::fs::write(dir.join("m.json"), "{}").unwrap();
        assert!(news_in(&dir, &cursor).mark_read());
        let (session, writes, mut reads) = dialed(&dir);
        let (out, writing) = Out::to(writes);
        reads.recv().await.unwrap().unwrap();
        out.tell(&json!({"ping": true, "protocol": PROTOCOL + 1}));
        until(|| !dir.join("m.sock").exists()).await;
        // Never up, and nothing told, before its hello or after.
        assert!(!up_in(&dir, "m") && seen_in(&dir, "m").is_none());
        assert!(news_in(&dir, &cursor).lines.is_empty());
        out.tell(&json!({"hello": {"protocol": PROTOCOL + 1, "lends": {"browser": true}}}));
        out.tell(&json!({"ping": true, "protocol": PROTOCOL + 1}));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!up_in(&dir, "m") && seen_in(&dir, "m").is_none());
        assert!(news_in(&dir, &cursor).lines.is_empty());
        assert_eq!(
            why_down(&dir, "m").as_deref(),
            Some("it runs a newer Sonny (link protocol 3, here 2): run the same Sonny on both")
        );
        drop((out, writing));
        let ended = tokio::time::timeout(Duration::from_secs(10), session).await;
        ended.unwrap().unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_machine_on_this_protocol_is_connected_once_heard() {
        let dir = scratch("protocol-same");
        let cursor = dir.join("cursor");
        std::fs::write(dir.join("m.json"), "{}").unwrap();
        assert!(news_in(&dir, &cursor).mark_read());
        let (session, writes, mut reads) = dialed(&dir);
        let (out, writing) = Out::to(writes);
        reads.recv().await.unwrap().unwrap();
        out.tell(&json!({"ping": true, "protocol": PROTOCOL}));
        until(|| up_in(&dir, "m")).await;
        out.tell(&json!({"hello": {"protocol": PROTOCOL, "lends": {"browser": true}}}));
        until(|| std::fs::read_to_string(dir.join("m.json")).unwrap() != "{}").await;
        let came = news_in(&dir, &cursor);
        let line: Value = serde_json::from_str(&came.lines[0]).unwrap();
        assert_eq!(
            (&line["text"], &line["state"]),
            (&json!("connected"), &json!("up"))
        );
        assert!(came.mark_read());
        // Its last word marked heard in a later millisecond than the
        // session read it: the session still serving says when it heard.
        std::fs::write(dir.join("m.seen"), (now_ms() + 5000).to_string()).unwrap();
        drop((out, writing));
        let ended = tokio::time::timeout(Duration::from_secs(10), session).await;
        ended.unwrap().unwrap().unwrap();
        assert!(!up_in(&dir, "m"));
        assert_eq!(
            why_down(&dir, "m").as_deref(),
            Some("its SSH session ended")
        );
        let (_, detail) = not_connected(&dir, "m");
        assert_eq!(
            detail,
            "m is not connected: its SSH session ended; it was last connected just now"
        );
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sonny-link-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_machine_s_id_is_made_once_and_kept() {
        let dir = scratch("id");
        let file = dir.join("id");
        let id = id_in(&file).unwrap();
        assert_eq!(id.len(), 32);
        assert_eq!(id_in(&file).unwrap(), id);
        // One cut short is made again.
        std::fs::write(&file, "abc").unwrap();
        let again = id_in(&file).unwrap();
        assert_ne!(again, id);
        assert_eq!(id_in(&file).unwrap(), again);
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            1,
            "no partial left"
        );
    }

    #[test]
    fn a_machine_renamed_is_listed_once_by_its_new_name() {
        let dir = scratch("renamed");
        let lends = |id: &str| json!({"id": id, "browser": true}).to_string();
        std::fs::write(dir.join("laptop.json"), lends("aa")).unwrap();
        std::fs::write(dir.join("laptop.seen"), "1").unwrap();
        std::fs::write(dir.join("laptop.sock"), "").unwrap();
        std::fs::write(dir.join("other.json"), lends("bb")).unwrap();
        std::fs::write(dir.join("old.json"), json!({"browser": true}).to_string()).unwrap();
        std::fs::write(dir.join("mac.json"), lends("aa")).unwrap();
        renamed(&dir, "mac", "aa");
        let names: Vec<String> = machines_in(&dir).into_iter().map(|m| m.name).collect();
        // Another machine, and one that never said its id, stay.
        assert_eq!(names, ["mac", "old", "other"]);
        assert!(!dir.join("laptop.seen").exists());
        assert!(!dir.join("laptop.sock").exists());
        assert_eq!(machines_in(&dir)[0].id.as_deref(), Some("aa"));
        // A name an id never replaced (one listed before ids, 0.9.0) is
        // forgotten by hand, and only one linked here.
        assert_eq!(
            forget_in(&dir, "old"),
            "old is forgotten here, until it connects again."
        );
        assert!(!dir.join("old.json").exists());
        assert_eq!(
            forget_in(&dir, "old"),
            "No machine old is linked here, only mac, other."
        );
        assert_eq!(
            forget_in(&dir, "../x"),
            "No machine ../x is linked here, only mac, other."
        );
    }

    #[test]
    fn a_file_dropped_from_here_is_handed_over_whole_and_one_not_here_is_missing() {
        let dir = scratch("handed");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("report final.pdf");
        std::fs::write(&file, b"%PDF").unwrap();
        let handed_over = handed(&json!({"path": file.to_str().unwrap()})).unwrap();
        assert_eq!(handed_over.value, json!({"file": true}));
        assert_eq!(handed_over.bin, b"%PDF");
        let png = resvg::tiny_skia::Pixmap::new(3, 3)
            .unwrap()
            .encode_png()
            .unwrap();
        let shot = dir.join("shot.png");
        std::fs::write(&shot, &png).unwrap();
        let picture = handed(&json!({"path": shot.to_str().unwrap(), "picture": true})).unwrap();
        assert_eq!(
            crate::attach::from_link(&picture.value["picture"], picture.bin)
                .unwrap()
                .data,
            png
        );
        // Not here: the next machine is asked.
        let gone = dir.join("gone.pdf");
        let missing = handed(&json!({"path": gone.to_str().unwrap()})).unwrap();
        assert_eq!(missing.value, json!({"missing": true}));
        assert!(missing.bin.is_empty());
        // Only a whole path, and only a file.
        assert!(handed(&json!({"path": "report final.pdf"})).is_err());
        assert!(handed(&json!({"path": dir.to_str().unwrap()})).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_machine_a_window_is_reached_from_is_asked_first_and_alone_for_its_clipboard() {
        let machine = |name: &str, from: Option<&str>| Machine {
            name: name.into(),
            from: from.map(str::to_owned),
            ..Machine::default()
        };
        let linked = || {
            vec![
                machine("desk", Some("10.0.0.2")),
                machine("laptop", Some("10.0.0.7")),
                machine("old", None),
            ]
        };
        assert_eq!(
            in_turn(linked(), Some("10.0.0.7"), false),
            ["laptop", "desk", "old"]
        );
        assert_eq!(in_turn(linked(), Some("10.0.0.7"), true), ["laptop"]);
        // Reached from somewhere no machine links from, or not over SSH:
        // every machine, in the order they are linked.
        assert_eq!(
            in_turn(linked(), Some("10.0.0.9"), true),
            ["desk", "laptop", "old"]
        );
        assert_eq!(in_turn(linked(), None, true), ["desk", "laptop", "old"]);
    }

    /// A dropped file no machine linked here has is said by its name,
    /// with the machines asked; any other failure by its name and why.
    #[test]
    fn a_dropped_file_none_here_has_says_where_it_is_not() {
        let nowhere = Unhanded::Nowhere(vec!["mini".into(), "desk".into()]);
        assert_eq!(
            nowhere.dropped("/Users/someone/Desktop/shot 1.png"),
            "shot 1.png was not found on this machine or on mini or desk"
        );
        let failed = Unhanded::Failed("Operation not permitted".into());
        assert_eq!(failed.dropped("/a/b.png"), "b.png: Operation not permitted");
    }

    #[test]
    fn a_file_from_elsewhere_is_kept_under_a_name_of_its_own() {
        let kept = kept_as("/Users/someone/Downloads/report (1).pdf").unwrap();
        let name = kept.file_name().unwrap().to_str().unwrap();
        assert!(name.ends_with("-report (1).pdf"), "{name}");
        assert!(kept.parent().unwrap().ends_with(".agent/sonny/dropped"));
        let hidden = kept_as("/tmp/.env").unwrap();
        assert!(
            hidden
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .ends_with("-env")
        );
        assert_ne!(
            kept,
            kept_as("/Users/someone/Downloads/report (1).pdf").unwrap()
        );
        // A name as long as a file's may be still is one with the nonce.
        let long = format!("/Users/someone/{}é.pdf", "a".repeat(248));
        let kept = kept_as(&long).unwrap();
        let name = kept.file_name().unwrap().to_str().unwrap();
        assert!(
            name.len() <= NAME_BYTES && name.ends_with("a.pdf"),
            "{name}"
        );
    }

    #[test]
    fn only_what_a_viewer_shows_is_opened() {
        assert!(viewed("chart.PNG"));
        assert!(viewed("plan.pdf"));
        assert!(!viewed("run.command"));
        assert!(!viewed("app.html"));
        assert!(!viewed("noext"));
        assert!(opened(&json!({"url": "file:///etc/passwd"}), &[]).is_err());
        assert!(opened(&json!({"url": "javascript:alert(1)"}), &[]).is_err());
        assert!(opened(&json!({"file": {"name": "x.sh"}}), &[]).is_err());
    }

    #[test]
    fn a_remote_word_is_quoted_whatever_it_holds() {
        assert_eq!(quoted("sonny"), "'sonny'");
        assert_eq!(quoted("a'b; rm"), "'a'\\''b; rm'");
    }

    #[test]
    fn an_error_comes_back_with_its_code_or_one_of_ours() {
        assert_eq!(
            ended(&mut done(Err(("timed_out", "slow".into()))).value["done"]),
            Err(("timed_out", "slow".into()))
        );
        let mut made_up = json!({"error": {"code": "anything", "detail": "x"}});
        assert_eq!(ended(&mut made_up), Err(("link_refused", "x".into())));
        assert_eq!(
            ended(&mut done(Ok(Message::json(json!("hi")))).value["done"]),
            Ok(json!("hi"))
        );
    }

    #[tokio::test]
    async fn a_line_that_comes_in_pieces_is_read_whole_whatever_else_wakes() {
        let (mut write, read) = tokio::io::duplex(64);
        let mut said = lines(BufReader::new(read), 1024, None);
        let wire = codec::encode_control(&json!({"a": 1})).to_bytes();
        tokio::spawn(async move {
            write.write_all(&wire[..7]).await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            write.write_all(&wire[7..]).await.unwrap();
        });
        let mut tick = tokio::time::interval(Duration::from_millis(5));
        let got = loop {
            tokio::select! {
                got = said.recv() => break got,
                _ = tick.tick() => {}
            }
        };
        assert_eq!(got.unwrap().unwrap().0.value, json!({"a": 1}));
        assert!(said.recv().await.is_none());
    }

    #[tokio::test]
    async fn small_lines_go_ahead_of_long_ones_and_long_ones_wait_for_room() {
        let (write, read) = tokio::io::duplex(1024);
        let (out, _writing) = Out::to(write);
        let blob = vec![b'x'; QUEUED_BYTES * 2 / 3];
        let long = |n: usize| {
            Message::with_bin(
                json!({"id": n, "done": {"output": {"file": true}}}),
                blob.clone(),
            )
        };
        // Hold the writer at a gate until both lanes have frames to choose from.
        let gate = out
            .call(0, json!({"id": 0}))
            .await
            .unwrap()
            .ready
            .await
            .unwrap();
        out.send(long(1)).await.unwrap();
        out.send(json!({"id": 9, "ask": {}})).await.unwrap();
        out.tell(&json!({"ping": true}));
        // A second long one finds no room until the first is written.
        let second = {
            let out = out.clone();
            let msg = long(2);
            tokio::spawn(async move { out.send(msg).await })
        };
        gate.send(false).unwrap();
        let mut said = lines(BufReader::new(read), LINE_BYTES, None);
        assert_eq!(said.recv().await.unwrap().unwrap().0.value["id"], 9);
        assert_eq!(
            said.recv().await.unwrap().unwrap().0.value,
            json!({"ping": true})
        );
        assert!(!second.is_finished());
        let first = said.recv().await.unwrap().unwrap().0;
        assert_eq!(first.value["id"], 1);
        assert_eq!(first.bin.len(), blob.len());
        second.await.unwrap().unwrap();
        assert_eq!(said.recv().await.unwrap().unwrap().0.value["id"], 2);
    }

    #[test]
    fn large_socket_and_queued_writes_wait_for_a_worker_while_pings_go_through() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (started, busy) = oneshot::channel();
            let (release, wait) = std::sync::mpsc::channel();
            let worker = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                let _ = wait.recv();
            });
            busy.await.unwrap();
            let (write, read) = tokio::io::duplex(1024);
            let (out, _writing) = Out::to(write);
            let mut read = BufReader::new(read);
            let mut socket = Vec::new();
            let payload = || Value::String("x".repeat(SMALL));
            let direct = send(&mut socket, payload());
            let queued = out.send(payload());
            tokio::pin!(direct, queued);
            tokio::select! {
                biased;
                _ = &mut direct => panic!("the local socket encoded on the runtime"),
                _ = &mut queued => panic!("the link encoded on the runtime"),
                () = std::future::ready(()) => {}
            }
            out.tell(&json!({"ping": true}));
            assert_eq!(
                line(&mut read, SMALL, None).await.unwrap(),
                Some(json!({"ping": true}))
            );
            release.send(()).unwrap();
            worker.await.unwrap();
            direct.await.unwrap();
            queued.await.unwrap();
            assert_eq!(
                line(&mut read, LINE_BYTES, None).await.unwrap(),
                Some(payload())
            );
        });
    }

    #[tokio::test]
    async fn slow_local_readers_hold_only_their_encoded_reply_bytes() {
        static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(BULK_BYTES);
        let mut pending = Vec::new();
        for _ in 0..8 {
            let slot = SLOTS.try_acquire_many(LINE_BYTES as u32).unwrap();
            let (frame, room) = socket_frame(
                Payload::Owned(Message::json(Value::String("x".repeat(SMALL)))),
                Some(slot),
            )
            .await
            .unwrap();
            let room = room.unwrap();
            assert_eq!(room.num_permits(), frame.capacity());
            pending.push((frame, room));
        }
        drop(pending);
        assert_eq!(SLOTS.available_permits(), BULK_BYTES);
    }

    #[tokio::test]
    async fn a_stalled_consumer_bounds_large_reads_while_small_lines_still_pass() {
        const CAP: usize = 2 * (SMALL + 2048);
        static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(CAP);
        let wire = codec::encode_inline(Message::with_bin(
            json!({"file": true}),
            vec![b'x'; SMALL + 1024],
        ))
        .unwrap()
        .to_bytes();
        let small = codec::encode_control(&json!({})).to_bytes();
        let mut held = Vec::new();
        for _ in 0..2 {
            let bytes = read_frame(&mut wire.as_slice(), LINE_BYTES, None, &SLOTS, None)
                .await
                .unwrap()
                .unwrap();
            held.push(bytes.decode(None).await.unwrap());
        }
        // All readers share the same test input. Each pauses before it
        // allocates a full frame while the first two consumers hold theirs.
        let mut reads = Vec::new();
        for _ in 0..64 {
            let mut bytes = wire.as_slice();
            let mut read =
                Box::pin(
                    async move { read_frame(&mut bytes, LINE_BYTES, None, &SLOTS, None).await },
                );
            tokio::select! {
                biased;
                _ = &mut read => panic!("reader grew past SMALL without a slot"),
                () = std::future::ready(()) => {}
            }
            reads.push(read);
        }
        assert!(
            read_frame(&mut small.as_slice(), LINE_BYTES, None, &SLOTS, None)
                .await
                .unwrap()
                .unwrap()
                .slot
                .is_none()
        );
        let next = reads.remove(0);
        drop(reads);
        held.pop();
        drop(next.await.unwrap());
        drop(held);
        assert_eq!(SLOTS.available_permits(), CAP);
    }

    #[tokio::test]
    async fn medium_frames_run_concurrently_within_bulk_bytes_while_ceiling_still_holds() {
        static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(BULK_BYTES);
        let wire_bin = codec::encode_inline(Message::with_bin(
            json!({"file": true}),
            vec![b'x'; 256 << 10],
        ))
        .unwrap()
        .to_bytes();
        let wire_json = codec::encode_inline(Message::json(Value::String("y".repeat(256 << 10))))
            .unwrap()
            .to_bytes();
        let mut held = Vec::new();
        let mut total = 0;
        for wire in std::iter::repeat_n(&wire_bin, 8).chain(std::iter::repeat_n(&wire_json, 8)) {
            let frame = read_frame(&mut wire.as_slice(), LINE_BYTES, None, &SLOTS, None)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(frame.slot.as_ref().unwrap().num_permits(), wire.len());
            total += wire.len();
            held.push(frame);
        }
        assert_eq!(SLOTS.available_permits(), BULK_BYTES - total);

        // A LINE_BYTES frame still waits when fewer than LINE_BYTES permits remain.
        let pressure = SLOTS
            .try_acquire_many((BULK_BYTES - total - (LINE_BYTES - 1)) as u32)
            .unwrap();
        let mut max_header = [0u8; codec::HEADER_BYTES];
        max_header[0] = codec::FLAG_BINARY;
        max_header[1..].copy_from_slice(&((LINE_BYTES - codec::HEADER_BYTES) as u32).to_be_bytes());
        let mut big = Box::pin(async move {
            let mut slice = max_header.as_slice();
            read_frame(&mut slice, LINE_BYTES, None, &SLOTS, None).await
        });
        tokio::select! {
            biased;
            _ = &mut big => panic!("max-sized frame proceeded past BULK_BYTES"),
            () = std::future::ready(()) => {}
        }
        drop(big);
        drop(pressure);
        drop(held);
        assert_eq!(SLOTS.available_permits(), BULK_BYTES);
    }

    #[tokio::test]
    async fn outgoing_socket_frames_acquire_exact_bytes_without_blocking_behind_line_bytes() {
        static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(BULK_BYTES);
        // Hold 49 MiB so fewer than LINE_BYTES (48 MiB) remain free.
        let pressure = SLOTS
            .try_acquire_many((BULK_BYTES - (47 << 20)) as u32)
            .unwrap();
        let mut held = Vec::new();
        for i in 0..16 {
            let msg = match i % 2 {
                0 => Message::with_bin(json!({"file": true}), vec![b'b'; 256 << 10]),
                _ => Message::json(Value::String("j".repeat(256 << 10))),
            };
            let (frame, room) = socket_frame_on(Payload::Owned(msg), None, &SLOTS)
                .await
                .unwrap();
            let room = room.unwrap();
            assert_eq!(room.num_permits(), frame.capacity());
            held.push((frame, room));
        }
        // Still obeys BULK_BYTES when remaining permits are below the frame's capacity.
        let fill = SLOTS
            .try_acquire_many((SLOTS.available_permits() - (128 << 10)) as u32)
            .unwrap();
        let mut blocked = Box::pin(socket_frame_on(
            Payload::Owned(Message::with_bin(
                json!({"file": true}),
                vec![b'z'; 256 << 10],
            )),
            None,
            &SLOTS,
        ));
        tokio::select! {
            biased;
            _ = &mut blocked => panic!("outgoing frame proceeded past BULK_BYTES"),
            () = std::future::ready(()) => {}
        }
        drop(fill);
        let (frame, room) = blocked.await.unwrap();
        assert_eq!(room.unwrap().num_permits(), frame.capacity());
        drop(held);
        drop(pressure);
        assert_eq!(SLOTS.available_permits(), BULK_BYTES);
    }

    #[tokio::test]
    async fn forwarded_escaped_json_frame_tops_up_permits_to_cover_encoded_capacity() {
        static IN_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(BULK_BYTES);
        static OUT_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(BULK_BYTES);
        // Large JSON with escaped newlines: codec::Buffer doubles capacity past the
        // unescaped initial size, exceeding the incoming wire_len reservation.
        let value = json!({"output": "\n".repeat(128 << 10)});
        let wire = codec::encode_control(&value).to_bytes();
        let raw = read_frame(&mut wire.as_slice(), LINE_BYTES, None, &IN_SLOTS, None)
            .await
            .unwrap()
            .unwrap();
        let (msg, slot) = raw.decode(None).await.unwrap();
        let input_permits = slot.as_ref().unwrap().num_permits();
        assert_eq!(input_permits, wire.len());
        let (frame, hold) = socket_frame_on(Payload::Owned(msg), slot, &OUT_SLOTS)
            .await
            .unwrap();
        let hold = hold.unwrap();
        assert!(
            frame.capacity() > input_permits,
            "expected escaped JSON capacity {} > input wire_len {}",
            frame.capacity(),
            input_permits
        );
        assert_eq!(hold.num_permits(), frame.capacity());
        assert_eq!(
            OUT_SLOTS.available_permits(),
            BULK_BYTES - (frame.capacity() - input_permits)
        );
        drop(hold);
        assert_eq!(IN_SLOTS.available_permits(), BULK_BYTES);
        assert_eq!(OUT_SLOTS.available_permits(), BULK_BYTES);
    }

    #[tokio::test]
    async fn a_long_call_let_go_while_queued_never_goes_and_one_gone_is_cancelled_after_it() {
        let (write, read) = tokio::io::duplex(1024);
        let (out, _writing) = Out::to(write);
        let long = |n: u64| json!({"id": n, "call": {"input": "x".repeat(SMALL * 2)}});
        let gate = out
            .call(0, json!({"id": 0}))
            .await
            .unwrap()
            .ready
            .await
            .unwrap();
        out.send(long(1)).await.unwrap();
        let five = out.call(5, long(5)).await.unwrap();
        // Its cancel would go ahead of it: it takes it out instead.
        out.cancel(5);
        let six = out.call(6, json!({"id": 6, "call": {}})).await.unwrap();
        out.cancel(6);
        gate.send(false).unwrap();
        for gated in [five, six] {
            tokio::spawn(async move {
                // One let go never asks.
                if let Ok(go) = gated.ready.await {
                    let _ = go.send(true);
                }
            });
        }
        let mut said = lines(BufReader::new(read), LINE_BYTES, None);
        assert_eq!(
            said.recv().await.unwrap().unwrap().0.value,
            json!({"id": 6, "call": {}})
        );
        assert_eq!(
            said.recv().await.unwrap().unwrap().0.value,
            json!({"id": 6, "cancel": true})
        );
        assert_eq!(said.recv().await.unwrap().unwrap().0.value["id"], 1);
        out.tell(&json!({"ping": true}));
        assert_eq!(
            said.recv().await.unwrap().unwrap().0.value,
            json!({"ping": true})
        );
        assert!(out.held.lock().unwrap().is_empty());
    }

    /// A host's end of a link to machine `m`, in a folder of its own: the
    /// frames its session sends the machine, which take `room` bytes unread,
    /// the calls waiting on the machine, and the session's connection.
    struct Lab {
        dir: PathBuf,
        machine: mpsc::Receiver<std::io::Result<Received>>,
        waiting: Waiting,
        session: tokio::task::JoinHandle<()>,
        out: Out,
        _writing: AbortOnDrop,
    }

    impl Lab {
        /// One whose machine reads what is sent it, or reads nothing.
        fn new(reads: bool) -> Self {
            let dir = std::env::temp_dir().join(format!("sl-{}", &nonce()[..8]));
            private(&dir).unwrap();
            std::fs::write(dir.join("m.json"), "{}").unwrap();
            let listener = tokio::net::UnixListener::bind(dir.join("m.sock")).unwrap();
            let (write, read) = tokio::io::duplex(if reads { 8192 } else { 1 });
            let (out, writing) = Out::to(write);
            let waiting: Waiting = Arc::default();
            let (owned, kept, lent) = (dir.clone(), waiting.clone(), out.clone());
            let session = tokio::spawn(async move {
                let out = lent;
                let (stream, _) = listener.accept().await.unwrap();
                let link = Session {
                    machine: "m",
                    dir: &owned,
                    out,
                    waiting: kept,
                    next: Arc::new(AtomicU64::new(1)),
                    heard: Arc::new(AtomicU64::new(now_ms())),
                    calls: Arc::new(AtomicU64::new(8)),
                    refused: Arc::default(),
                };
                let _ = borrow(stream, link).await;
            });
            let machine = match reads {
                true => lines(BufReader::new(read), LINE_BYTES, None),
                false => {
                    std::mem::forget(read);
                    mpsc::channel(1).1
                }
            };
            Self {
                dir,
                machine,
                waiting,
                session,
                out,
                _writing: AbortOnDrop(writing),
            }
        }

        fn call(&self, payload: Value) -> tokio::task::JoinHandle<Result<Value, Failed>> {
            let dir = self.dir.clone();
            tokio::spawn(async move {
                call_in(
                    &dir,
                    "m",
                    crate::browser::NAME,
                    Message::json(payload),
                    None,
                    None,
                )
                .await
                .map(|reply| reply.0.value)
            })
        }

        fn call_msg(&self, payload: Message) -> tokio::task::JoinHandle<Result<Message, Failed>> {
            let dir = self.dir.clone();
            tokio::spawn(async move {
                call_in(&dir, "m", crate::browser::NAME, payload, None, None)
                    .await
                    .map(|reply| reply.0)
            })
        }
    }

    impl Drop for Lab {
        fn drop(&mut self) {
            self.session.abort();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    async fn ended_by(call: tokio::task::JoinHandle<Result<Value, Failed>>) -> Failed {
        let ended = tokio::time::timeout(Duration::from_secs(10), call).await;
        ended
            .expect("the call ends within seconds")
            .unwrap()
            .unwrap_err()
    }

    #[tokio::test]
    async fn large_payloads_cross_the_local_socket_and_link_in_both_directions() {
        let mut lab = Lab::new(true);
        let data = "é\n\"".repeat(SMALL);
        let call = lab.call_msg(Message::with_bin(
            json!({"uploads": [{"path": "a.txt", "name": "a.txt", "offset": 0, "len": data.len()}]}),
            data.as_bytes().to_vec(),
        ));
        let sent = lab.machine.recv().await.unwrap().unwrap().0;
        assert_eq!(sent.value["call"]["tool"], crate::browser::NAME);
        assert_eq!(sent.bin, data.as_bytes());
        let id = sent.value["id"].as_u64().unwrap();
        let to = lab.waiting.lock().unwrap()[&id].clone();
        let reply_msg = done(Ok(Message::with_bin(
            json!({"files": [{"path": "a.txt", "offset": 0, "len": data.len()}]}),
            data.as_bytes().to_vec(),
        )));
        to.send((Message::with_bin(reply_msg.value, reply_msg.bin), None))
            .unwrap();
        let answer = call.await.unwrap().unwrap();
        assert_eq!(answer.value["files"][0]["path"], "a.txt");
        assert_eq!(answer.bin, data.as_bytes());
    }

    fn frame_of(bytes: &[u8]) -> Vec<u8> {
        let mut frame = (bytes.len() as u32).to_be_bytes().to_vec();
        frame.extend_from_slice(bytes);
        frame
    }

    async fn frame_from<R: tokio::io::AsyncRead + Unpin>(reader: &mut R) -> Vec<u8> {
        use tokio::io::AsyncReadExt;
        let mut len = [0u8; 4];
        reader.read_exact(&mut len).await.unwrap();
        let mut frame = vec![0u8; u32::from_be_bytes(len) as usize];
        reader.read_exact(&mut frame).await.unwrap();
        frame
    }

    #[tokio::test]
    async fn voice_goes_down_the_link_as_lines_and_comes_back_as_frames() {
        let mut lab = Lab::new(true);
        let (mut mic, stdin) = tokio::io::duplex(1 << 16);
        let (stdout, mut speaker) = tokio::io::duplex(1 << 16);
        let dir = lab.dir.clone();
        let borrowed = tokio::spawn(async move {
            voice::borrow_in(
                &dir,
                "m",
                json!({"name": "lead", "microphone": "USB Mic"}),
                stdin,
                stdout,
            )
            .await;
        });
        let sent = lab.machine.recv().await.unwrap().unwrap().0;
        assert_eq!(
            sent.value["call"],
            json!({"tool": "voice", "payload": {"name": "lead", "microphone": "USB Mic"}})
        );
        let id = sent.value["id"].as_u64().unwrap();
        let to = lab.waiting.lock().unwrap()[&id].clone();
        to.send((Message::json(json!({"ack": true})), None))
            .unwrap();
        // The mic's frames go up the link as binary attachments, kind byte and all.
        mic.write_all(&frame_of(&[1, 5, 0])).await.unwrap();
        let up = lab.machine.recv().await.unwrap().unwrap().0;
        assert_eq!(up.value["id"], id);
        assert_eq!(up.value["audio"], true);
        assert_eq!(up.bin, [1, 5, 0]);
        // What the machine says comes back as frames.
        to.send((
            Message::with_bin(json!({"audio": true}), vec![1, 9, 9]),
            None,
        ))
        .unwrap();
        assert_eq!(frame_from(&mut speaker).await, [1, 9, 9]);
        // The machine refusing ends it, said to the helper as the link's.
        let refused = done(Err(("voice_refused", "no helper there".into())));
        to.send((Message::json(refused.value), None)).unwrap();
        let failed = frame_from(&mut speaker).await;
        assert_eq!(failed[0], 0);
        let said: Value = serde_json::from_slice(&failed[1..]).unwrap();
        assert_eq!(
            said,
            json!({"type": "device_error", "code": "link", "detail": "no helper there"})
        );
        tokio::time::timeout(Duration::from_secs(5), borrowed)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_frame_half_read_when_the_machine_speaks_goes_up_whole() {
        let mut lab = Lab::new(true);
        let (mut mic, stdin) = tokio::io::duplex(1 << 16);
        let (stdout, mut speaker) = tokio::io::duplex(1 << 16);
        let dir = lab.dir.clone();
        let _borrowed = tokio::spawn(async move {
            voice::borrow_in(&dir, "m", json!({}), stdin, stdout).await;
        });
        let sent = lab.machine.recv().await.unwrap().unwrap().0;
        let id = sent.value["id"].as_u64().unwrap();
        let to = lab.waiting.lock().unwrap()[&id].clone();
        to.send((Message::json(json!({"ack": true})), None))
            .unwrap();
        // The mic's frame comes in two writes, the machine speaking between.
        let whole = frame_of(&[1, 2, 3, 4, 5, 6]);
        mic.write_all(&whole[..6]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        to.send((Message::with_bin(json!({"audio": true}), vec![1, 9]), None))
            .unwrap();
        assert_eq!(frame_from(&mut speaker).await, [1, 9]);
        mic.write_all(&whole[6..]).await.unwrap();
        let up = lab.machine.recv().await.unwrap().unwrap().0;
        assert_eq!(up.value["audio"], true);
        assert_eq!(up.bin, [1, 2, 3, 4, 5, 6]);
    }

    #[tokio::test]
    async fn a_stream_on_a_slow_link_drops_past_its_bytes_and_goes_on_once_written() {
        use std::sync::atomic::Ordering::Relaxed;
        use tokio::io::AsyncReadExt;
        let (writer, mut far) = tokio::io::duplex(64);
        let (out, _writing) = Out::to(writer);
        let queued: Queued = Arc::default();
        let chunk = vec![b'x'; 200];
        let audio = || Message::with_bin(json!({"id": 1, "audio": true}), chunk.clone());
        let most = 4096;
        let mut sent = 0;
        while out.stream(audio(), &queued, most).unwrap() {
            sent += 1;
            assert!(
                sent < 1000,
                "a stream nobody reads never stops taking frames"
            );
        }
        assert!(queued.load(Relaxed) <= most);
        // Control frames still go, ahead of nothing they wait on.
        out.tell(&json!({"id": 2, "cancel": true}));
        // Once the link catches up, the stream sends again.
        let mut taken = Vec::new();
        let mut buf = [0u8; 1 << 12];
        while queued.load(Relaxed) > 0 {
            let n = far.read(&mut buf).await.unwrap();
            taken.extend_from_slice(&buf[..n]);
        }
        assert!(out.stream(audio(), &queued, most).unwrap());
        let mut cursor = taken.as_slice();
        let mut decoded = 0;
        while let Ok(Some(_)) = receive(&mut cursor, LINE_BYTES, None).await {
            decoded += 1;
        }
        assert!(decoded >= sent, "{decoded} frames written of {sent} sent");
    }

    #[tokio::test]
    async fn voice_from_a_machine_not_linked_says_so_as_the_link_s_failure() {
        let dir = std::env::temp_dir().join(format!("sl-{}", &nonce()[..8]));
        private(&dir).unwrap();
        let (_mic, stdin) = tokio::io::duplex(64);
        let (stdout, mut speaker) = tokio::io::duplex(1 << 12);
        voice::borrow_in(&dir, "laptop", json!({}), stdin, stdout).await;
        let failed = frame_from(&mut speaker).await;
        let said: Value = serde_json::from_slice(&failed[1..]).unwrap();
        assert_eq!(said["code"], "link");
        assert_eq!(said["detail"], "no machine laptop is linked here");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_lent_voice_runs_the_helper_and_carries_its_frames_both_ways() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("sl-{}", &nonce()[..8]));
        private(&dir).unwrap();
        // A helper that says back what it hears, and keeps what it was
        // told to open with.
        let helper = dir.join("sonny-voice");
        std::fs::write(
            &helper,
            "#!/bin/sh\nprintf '%s|%s|%s' \"$SONNY_VOICE_NAME\" \"$SONNY_VOICE_MICROPHONE\" \"$SONNY_VOICE_SPEAKER\" > \"$0.name\"\nexec cat\n",
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (write, read) = tokio::io::duplex(1 << 16);
        let (out, writing) = Out::to(write);
        let _writing = AbortOnDrop(writing);
        let mut up = lines(BufReader::new(read), LINE_BYTES, None);
        let (to, down) = mpsc::unbounded_channel();
        let program = helper.clone();
        let lent = tokio::spawn(async move {
            let payload = json!({"name": "lead", "microphone": "USB Mic"});
            voice::lend_with(&program, 4, &payload, down, &out).await
        });
        to.send(Message::with_bin(
            json!({"id": 4, "audio": true}),
            vec![1, 2, 3],
        ))
        .unwrap();
        let msg = up.recv().await.unwrap().unwrap().0;
        assert_eq!(msg.value, json!({"id": 4, "audio": true}));
        assert_eq!(msg.bin, [1, 2, 3]);
        assert_eq!(
            std::fs::read_to_string(dir.join("sonny-voice.name")).unwrap(),
            "lead|USB Mic|"
        );
        // The call let go here ends it, the helper with it.
        drop(to);
        let ended = tokio::time::timeout(Duration::from_secs(5), lent).await;
        assert_eq!(ended.unwrap().unwrap(), Ok(json!({"ended": true})));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn local_input_admission_does_not_start_the_remote_ack_deadline() {
        let mut lab = Lab::new(true);
        let slots = LOCAL_CALLS.acquire_many(BULK_BYTES as u32).await.unwrap();
        let blob = vec![b'x'; SMALL + 1024];
        let call = lab.call_msg(Message::with_bin(json!({"file": true}), blob));
        tokio::time::timeout(ACK, async {
            while lab.waiting.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        tokio::time::sleep(ACK + Duration::from_millis(100)).await;
        assert!(!call.is_finished());
        drop(slots);
        let (sent, _slot) = lab.machine.recv().await.unwrap().unwrap();
        let id = sent.value["id"].as_u64().unwrap();
        lab.waiting.lock().unwrap()[&id]
            .send((
                Message::json(done(Ok(Message::json(json!("ok")))).value),
                None,
            ))
            .unwrap();
        assert_eq!(call.await.unwrap().unwrap().value, "ok");
    }

    #[tokio::test]
    async fn a_call_sent_to_a_machine_gone_quiet_ends_unknown_within_ack_and_is_let_go() {
        let mut lab = Lab::new(true);
        let call = lab.call(json!({}));
        let sent = lab.machine.recv().await.unwrap().unwrap().0;
        assert_eq!(sent.value["id"], 1);
        let started = Instant::now();
        let (code, detail) = ended_by(call).await;
        assert_eq!(code, "tool_outcome_unknown", "{detail}");
        assert!(detail.contains("went quiet before taking it"), "{detail}");
        assert!(started.elapsed() < ACK + Duration::from_secs(2));
        // Should it reach the machine yet, it is not to run.
        let cancel = lab.machine.recv().await.unwrap().unwrap().0;
        assert_eq!(cancel.value, json!({"id": 1, "cancel": true}));
    }

    #[test]
    fn a_click_on_a_machine_not_connected_says_only_that() {
        let dir = std::env::temp_dir().join(format!("sl-{}", &nonce()[..8]));
        private(&dir).unwrap();
        std::fs::write(dir.join("mac.json"), r#"{"open": true}"#).unwrap();
        assert_eq!(
            open_in(&dir, "https://example.org/"),
            Err("no machine linked here is connected".into())
        );
        // Heard from lately, but nothing serves its socket: why, and when
        // it last was, are the link's to tell, not this click's.
        std::fs::write(dir.join("mac.sock"), "").unwrap();
        std::fs::write(dir.join("mac.seen"), now_ms().to_string()).unwrap();
        let (_, detail) = not_connected(&dir, "mac");
        assert_eq!(
            detail,
            "mac is not connected; it was last connected just now"
        );
        assert_eq!(
            open_in(&dir, "https://example.org/"),
            Err("mac is not connected".into())
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_link_gone_before_the_call_is_sent_is_not_connected_and_after_unknown() {
        // A long call waits for room behind other long frames: never written.
        let lab = Lab::new(true);
        let full = lab.out.room.clone().acquire_many_owned(QUEUED_BYTES as u32);
        let _full = full.await.unwrap();
        let call = lab.call(json!({"file": "x".repeat(SMALL)}));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(lab.waiting.lock().unwrap().len(), 1);
        lab.session.abort();
        let (code, detail) = ended_by(call).await;
        assert_eq!(code, "not_connected", "{detail}");
        // One whose writing began, though the machine has read none of it,
        // may have been sent.
        let lab = Lab::new(false);
        let call = lab.call(json!({}));
        tokio::time::sleep(Duration::from_millis(300)).await;
        lab.session.abort();
        let (code, detail) = ended_by(call).await;
        assert_eq!(code, "tool_outcome_unknown", "{detail}");
    }

    #[tokio::test]
    async fn a_link_gone_after_the_machine_took_the_call_leaves_its_outcome_unknown() {
        let mut lab = Lab::new(true);
        let call = lab.call(json!({}));
        lab.machine.recv().await.unwrap().unwrap();
        let to = lab.waiting.lock().unwrap().get(&1).cloned().unwrap();
        to.send((Message::json(json!({"ack": true})), None))
            .unwrap();
        // Long past `ACK`: a machine that took the call is waited for.
        tokio::time::sleep(ACK + Duration::from_secs(1)).await;
        assert!(!call.is_finished());
        lab.session.abort();
        let (code, detail) = ended_by(call).await;
        assert_eq!(code, "tool_outcome_unknown", "{detail}");
        assert!(detail.contains("took the call"), "{detail}");
    }

    #[test]
    fn ssh_s_notices_are_not_why_a_link_ended() {
        assert!(notice(
            "** WARNING: connection is not using a post-quantum key exchange algorithm."
        ));
        assert!(notice("   "));
        assert!(!notice("Connection closed by 10.0.0.2 port 22"));
    }

    #[tokio::test]
    async fn a_line_too_long_is_refused_and_one_at_its_end_is_none() {
        let short_bytes = codec::encode_control(&json!({"a": 1})).to_bytes();
        let mut short = short_bytes.as_slice();
        assert_eq!(
            line(&mut short, 100, None).await.unwrap(),
            Some(json!({"a": 1}))
        );
        assert_eq!(line(&mut short, 100, None).await.unwrap(), None);
        let long_bytes = codec::encode_control(&json!({"a": "0123456789"})).to_bytes();
        let mut long = long_bytes.as_slice();
        assert!(line(&mut long, 8, None).await.is_err());
    }

    #[tokio::test]
    async fn bytes_go_as_they_are_where_base64_was_a_third_larger() {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD;
        // A file's answer, and a voice frame on the fast lane.
        let file = vec![0x89; 128 << 10];
        let (framed, _) = socket_frame(
            Payload::Owned(done(Ok(Message::with_bin(
                json!({"file": true}),
                file.clone(),
            )))),
            None,
        )
        .await
        .unwrap();
        let pcm = vec![7; 1025];
        let voice = codec::encode_inline(Message::with_bin(
            json!({"id": 1, "audio": true}),
            pcm.clone(),
        ))
        .unwrap();
        for (frame, was, bytes) in [
            (
                framed,
                json!({"done": {"output": {"data": b64.encode(&file)}}}),
                file,
            ),
            (voice, json!({"id": 1, "audio": b64.encode(&pcm)}), pcm),
        ] {
            assert_eq!(frame.flags(), codec::FLAG_BINARY);
            let json = frame.head.len() - codec::HEADER_BYTES - codec::META_LEN_BYTES;
            assert!(json < 40, "only the JSON beside the bytes: {json}");
            assert!(frame.wire_len() * 4 < serde_json::to_vec(&was).unwrap().len() * 3 + 200);
            let wire = frame.to_bytes();
            let (msg, _) = receive(&mut wire.as_slice(), LINE_BYTES, None)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(msg.bin, bytes);
        }
    }

    #[tokio::test]
    async fn malformed_frames_are_refused() {
        for wire in [
            // An unknown kind.
            &[9, 0, 0, 0, 2, b'{', b'}'][..],
            // A binary frame too short for its JSON's length.
            &[codec::FLAG_BINARY, 0, 0, 0, 2, 0, 0],
            // A JSON length past the frame.
            &[codec::FLAG_BINARY, 0, 0, 0, 6, 0, 0, 0, 99, b'{', b'}'],
            // A frame cut short.
            &[codec::FLAG_JSON, 0, 0, 0, 9, b'{', b'}'],
        ] {
            let mut wire = wire;
            assert!(receive(&mut wire, 1024, None).await.is_err());
        }
        // A Sonny of protocol 1 is told apart from noise.
        let mut old = &b"{\"hello\":{\"protocol\":1}}\n"[..];
        let refused = receive(&mut old, 1024, None).await.unwrap_err();
        assert!(refused.to_string().contains("run the same Sonny on both"));
    }

    fn built(version: &str, commit: Option<&str>, installed: &str) -> Value {
        json!({"version": version, "commit": commit, "installed": installed})
    }

    #[test]
    fn the_end_behind_is_the_older_release_and_builds_from_main_both_upgrade() {
        let old = built("0.10.4", None, "brew");
        let new = built("0.10.5", Some("abc"), "tarball");
        assert_eq!(behind(&old, &new), Behind::Here);
        assert_eq!(behind(&new, &old), Behind::There);
        // One release, built from an archive here and a checkout there.
        assert_eq!(
            behind(&built("0.10.5", None, "brew"), &new),
            Behind::Neither
        );
        // A Sonny from before the ends said their builds is older.
        assert_eq!(behind(&new, &Value::Null), Behind::There);
        // Two builds from main: apart by commit, each to the latest.
        let main = |commit| built("0.0.0", Some(commit), "nightly");
        assert_eq!(behind(&main("a"), &main("a")), Behind::Neither);
        assert_eq!(behind(&main("a"), &main("b")), Behind::Both);
        assert_eq!(
            behind(&built("0.0.0", None, "nightly"), &main("b")),
            Behind::Both
        );
        // A build by hand at either end is upgraded the way it was built.
        let by_hand = built("0.0.0", Some("c"), "other");
        assert_eq!(behind(&by_hand, &old), Behind::Neither);
        assert_eq!(behind(&old, &by_hand), Behind::Neither);
        assert_eq!(behind(&by_hand, &Value::Null), Behind::Neither);
        // A release it cannot read is left alone.
        assert_eq!(
            behind(&built("0.11.0-rc.1", None, "brew"), &old),
            Behind::Neither
        );
    }

    #[test]
    fn an_upgrade_is_tried_once_for_a_pair_of_builds_and_again_minutes_on_unless_it_failed() {
        let (here, there) = (
            built("0.10.4", None, "brew"),
            built("0.10.5", None, "tarball"),
        );
        let again = AGAIN.as_millis() as u64;
        assert!(due(&Value::Null, &here, &there, 0));
        let tried =
            |ended: &str| json!({"here": here, "there": there, "at": 1_000, "ended": ended});
        // Running, or done with the builds still apart (Homebrew without
        // the release yet): the same pair again five minutes on.
        assert_eq!(AGAIN, Duration::from_secs(5 * 60));
        for ended in ["running", "ok"] {
            assert!(!due(&tried(ended), &here, &there, 1_000 + again - 1));
            assert!(due(&tried(ended), &here, &there, 1_000 + again));
        }
        // Failed: never again on its own for that pair.
        assert!(!due(&tried("failed"), &here, &there, 1_000 + 100 * again));
        // Another build at either end is another pair.
        assert!(due(
            &tried("failed"),
            &here,
            &built("0.10.6", None, "tarball"),
            2_000
        ));
        assert!(due(
            &tried("failed"),
            &built("0.10.5", None, "brew"),
            &there,
            2_000
        ));
    }

    #[test]
    fn an_upgrade_here_ends_each_link_session_and_says_what_each_machine_does() {
        let dir = scratch("upgraded");
        let mine = built("0.10.5", None, "tarball");
        let lends =
            |build: Value, upgrade: bool| json!({"build": build, "upgrade": upgrade}).to_string();
        std::fs::write(
            dir.join("laptop.json"),
            lends(built("0.10.4", None, "brew"), true),
        )
        .unwrap();
        std::fs::write(
            dir.join("desk.json"),
            lends(built("0.10.4", None, "brew"), false),
        )
        .unwrap();
        std::fs::write(
            dir.join("mini.json"),
            lends(built("0.10.5", None, "brew"), true),
        )
        .unwrap();
        std::fs::write(dir.join("old.json"), "{}").unwrap();
        for up in ["laptop", "mini"] {
            std::fs::write(dir.join(format!("{up}.sock")), "").unwrap();
            std::fs::write(dir.join(format!("{up}.seen")), now_ms().to_string()).unwrap();
        }
        let said = reconnected_in(&dir, &mine);
        assert_eq!(
            said,
            [
                "Linked machine desk stays on 0.10.4: its link says upgrade = false",
                "Linked machine laptop (0.10.4) connects again and upgrades to match",
                "Linked machine mini (0.10.5) connects again",
                "Linked machine old runs a Sonny from before linked machines upgraded together: run `sonny upgrade` there once",
            ]
        );
        // Their sessions see their sockets gone and end, so each dials again.
        assert!(!dir.join("laptop.sock").exists() && !dir.join("mini.sock").exists());
        // Away, a machine behind upgrades when it next connects.
        std::fs::write(dir.join("laptop.seen"), "0").unwrap();
        assert!(reconnected_in(&dir, &mine).contains(
            &"Linked machine laptop (0.10.4) upgrades to match when it next connects".to_owned()
        ));
    }

    #[test]
    fn a_machine_says_how_it_runs_the_agents_shell_and_files() {
        let said = json!({"shell": {"writable": ["/w"], "start": "/w", "network": true}});
        assert_eq!(
            Machine::of("mac", &said).shell,
            Some(Shell {
                writable: vec!["/w".into()],
                start: "/w".into(),
                network: true
            })
        );
        assert_eq!(Machine::of("mac", &json!({})).shell, None);
        let home = std::env::var("HOME").unwrap_or_else(|_| "/".to_owned());
        let link = agent_client::config::Link {
            writable: vec!["~/code".into(), "/srv".into()],
            ..Default::default()
        };
        assert_eq!(
            lent_folders(&link),
            (
                vec![format!("{home}/code"), "/srv".to_owned()],
                format!("{home}/code")
            )
        );
        assert_eq!(lent_folders(&Default::default()), (Vec::new(), home));
    }

    /// Agent's binary built beside these tests, when it runs a sandbox
    /// here, and a folder beside it outside temporary storage.
    fn sandbox_here(name: &str) -> Option<(PathBuf, PathBuf)> {
        let me = std::env::current_exe().ok()?;
        let built = me
            .ancestors()
            .find(|dir| dir.join("agent").is_file())?
            .to_owned();
        let agent = built.join("agent");
        let runs = agent_client::process::status(
            std::process::Command::new(&agent)
                .args(["sandbox", "--", "true"])
                .stderr(std::process::Stdio::null()),
        )
        .is_ok_and(|status| status.success());
        let temporary = std::fs::canonicalize(std::env::temp_dir()).ok()?;
        let built = std::fs::canonicalize(&built).ok()?;
        if !runs || built.starts_with(&temporary) || built.starts_with("/tmp") {
            eprintln!("skipped: no sandbox here, or the build is in temporary storage");
            return None;
        }
        let dir = built.join(format!("sonny-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).ok()?;
        Some((agent, std::fs::canonicalize(&dir).ok()?))
    }

    #[tokio::test]
    async fn a_lent_call_writes_only_the_folders_its_link_names() {
        let Some((agent, dir)) = sandbox_here("lent-tool") else {
            return;
        };
        let (lent, kept) = (dir.join("lent"), dir.join("kept"));
        std::fs::create_dir_all(&lent).unwrap();
        std::fs::create_dir_all(&kept).unwrap();
        let link = agent_client::config::Link {
            writable: vec![lent.display().to_string()],
            ..Default::default()
        };
        let left = Duration::from_secs(30);
        let call = |name: &str, arguments: Value| json!({"name": name, "arguments": arguments});
        let wrote = lent_tool(
            &agent,
            &link,
            &call("write", json!({"path": "a.txt", "content": "hi"})),
            left,
        )
        .await
        .unwrap();
        assert_eq!(
            wrote,
            json!({"output": "wrote 2 bytes to a.txt", "failed": false})
        );
        assert_eq!(std::fs::read_to_string(lent.join("a.txt")).unwrap(), "hi");
        let path = kept.join("b.txt").display().to_string();
        let refused = lent_tool(
            &agent,
            &link,
            &call("write", json!({"path": path, "content": "x"})),
            left,
        )
        .await
        .unwrap();
        assert_eq!(refused["failed"], true);
        assert!(!kept.join("b.txt").exists());
        let shell = lent_tool(
            &agent,
            &link,
            &call("shell", json!({"command": "pwd"})),
            left,
        )
        .await
        .unwrap();
        let ran: Value = serde_json::from_str(shell["output"].as_str().unwrap()).unwrap();
        assert_eq!(ran["stdout"], format!("{}\n", lent.display()));
        // Only the agents' own shell and file tools are lent.
        let other = lent_tool(&agent, &link, &call("spawn_agent", json!({})), left).await;
        assert_eq!(other.unwrap_err().0, "tool_refused");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
