//! The daemon's socket protocol for human-facing clients: one session,
//! JSONL requests correlated by `id`, notifications forwarded on a channel.
//! Shared by Sonny and the CLI; nothing here depends on the runtime crate.
pub mod approver;
pub mod aws;
pub mod clock;
pub mod config;
pub mod env_file;
pub mod files;
pub mod hidden;
pub mod judge;
pub mod memory;
pub mod models;
pub mod policy;
pub mod process;
pub mod project;
pub mod rules;
pub mod socket;
pub mod test_home;
pub mod watch;

#[cfg(test)]
test_home!();

use serde_json::{Value, json};
use std::{collections::HashMap, os::fd::AsRawFd, path::Path, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixStream, unix::OwnedWriteHalf},
    sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc, oneshot},
};

#[derive(Debug, Clone)]
pub struct Error {
    pub code: String,
    pub detail: Option<String>,
    /// Facts the daemon sent beside `detail`, such as `running_turn` and
    /// `fork_point` on `bot_busy`, so a caller need not parse the detail or
    /// ask again.
    pub facts: Option<Box<serde_json::Map<String, Value>>>,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.detail {
            Some(detail) => write!(f, "{} ({detail})", self.code),
            None => f.write_str(&self.code),
        }
    }
}
impl Error {
    pub fn new(code: &str) -> Self {
        Self {
            code: code.to_owned(),
            detail: None,
            facts: None,
        }
    }
    pub fn with(code: &str, detail: &str) -> Self {
        Self {
            detail: Some(detail.to_owned()),
            ..Self::new(code)
        }
    }
}
impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::with("io", &error.to_string())
    }
}
impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::with("invalid_json", &error.to_string())
    }
}
pub type Result<T> = std::result::Result<T, Error>;

/// Whether `text` is blank as a text block a request sends: only what
/// JavaScript's `String.prototype.trim` takes, the test Pi leaves blank
/// text out by. Anthropic and Bedrock refuse such a block ("text content
/// blocks must contain non-whitespace text"). A zero-width space (U+200B)
/// is text.
pub fn blank_text(text: &str) -> bool {
    text.chars().all(|c| {
        matches!(
            c,
            '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
                ..='\u{200a}'
                    | '\u{2028}'
                    | '\u{2029}'
                    | '\u{202f}'
                    | '\u{205f}'
                    | '\u{3000}'
                    | '\u{feff}'
        )
    })
}

/// A new bot's tools when its client names none: the daemon's own, with
/// the file editor its model family is trained on, Codex's `apply_patch`
/// for a Responses model and Claude Code's `edit` for an Anthropic one.
/// `providers` is `ready.providers`; a model whose provider it does not
/// name gets `edit`. Web search comes too where the provider offers it,
/// unless `search` is the person's `web_search = "disabled"`, as Codex
/// turns it on, or `off` (their `web_search_off`) names the model.
pub fn default_tools(
    providers: &Value,
    model: &str,
    search: config::WebSearch,
    off: &[String],
) -> Vec<&'static str> {
    let provider = model
        .split_once('/')
        .map_or(model, |(provider, _)| provider);
    let editor = match providers[provider]["family"].as_str() {
        Some("responses") => "apply_patch",
        _ => "edit",
    };
    let mut tools = vec![
        "shell",
        "write_stdin",
        "read",
        "write",
        editor,
        "wait",
        "history",
        "send_message",
        "list_agents",
        "pause_agents",
        "spawn_agent",
        "close_agent",
    ];
    if search == config::WebSearch::Live {
        // Search is the provider's to offer; the daemon fetches a page
        // for any.
        if providers[provider]["web_search"] == true
            && !off.iter().any(|pattern| config::matches(pattern, model))
        {
            tools.push("web_search");
        }
        tools.push("web_fetch");
    }
    tools
}

/// The socket protocol's version in `ready`. The daemon and its clients ship
/// together, so a client refuses a daemon of any other version.
pub const PROTOCOL: u64 = 125;
/// The most bytes a prompt's words may have in one `submit`: 1 MiB, as
/// Codex bounds a person's input (`MAX_USER_INPUT_TEXT_CHARS`), so a
/// reviewer's prompt can hold a large change whole (protocol 99).
pub const PROMPT_BYTES: usize = 1024 * 1024;
static PROGRAM: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
/// Name this process's connections as `program` (such as `window` or
/// `reviewer`): each later [`Client::connect`] says it in its first line,
/// and the daemon's `stats` counts its requests under it. The first name
/// set stays.
pub fn name_program(program: &'static str) {
    let _ = PROGRAM.set(program);
}
static LABEL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
/// The id of a connection's `hello`, whose answer no one waits for.
const HELLO: u64 = u64::MAX;
/// The `hello` naming this process's connections, once it has a program:
/// with its label once [`Client::label`] gave one.
fn hello() -> Option<Vec<u8>> {
    let program = PROGRAM.get()?;
    let mut hello = json!({"id": HELLO, "op": "hello", "program": program});
    if let Some(label) = LABEL.get() {
        hello["label"] = json!(label);
    }
    let mut line = hello.to_string().into_bytes();
    line.push(b'\n');
    Some(line)
}
/// How long the daemon holds a turn on a cause a person can fix before it
/// fails with it, for a bot that sets no `hold_ms`: five days, as mail is
/// retried (RFC 5321 suggests four to five) before it is returned.
pub const HOLD_MS: u64 = 5 * 86_400_000;

/// Variables naming the terminal a daemon was started in: a terminal
/// multiplexer's place. A client starting the daemon leaves them out of its
/// tool shells (`--shell-exclude`), as a command that used one would land
/// in that terminal, not the bot's.
pub const TERMINAL_PLACES: [&str; 12] = [
    "REX_SESSION",
    "REX_BLOCK",
    "TMUX",
    "TMUX_PANE",
    "HERDR_ENV",
    "HERDR_WORKSPACE_ID",
    "HERDR_TAB_ID",
    "HERDR_PANE_ID",
    "CMUX_WORKSPACE_ID",
    "CMUX_SURFACE_ID",
    "CMUX_TAB_ID",
    "CMUX_PANEL_ID",
];

/// Folders at the top of a bot's writable folders that stay read-only and,
/// when missing, may not be made, as Codex keeps its own metadata: what git
/// runs (hooks, config), and what agents trust as the project's settings.
/// A client starting the daemon passes them (`--protect`).
pub const PROTECTED: [&str; 3] = [".git", ".agents", ".codex"];

/// Folders kept read-only where they exist (`--protect-existing`): AWS
/// profiles, which can name a program to run for credentials.
pub const PROTECTED_EXISTING: [&str; 1] = [".aws"];

/// System folders a Linux sandbox shows from a copy the person owns
/// (`--own-copy`): its user namespace maps the person alone, so root's
/// files show as nobody's, and ssh refuses each file an `Include` names
/// that way ("Bad owner or permissions"). Debian's ssh_config includes
/// the first, so no sandboxed command could ssh; Codex has the same bug
/// open (openai/codex#9286). Fedora's, RHEL's and Amazon Linux's include
/// the second's `openssh.config` too, a link into `/usr/share`, whose
/// file the copy holds.
pub const OWN_COPIES: [&str; 2] = ["/etc/ssh/ssh_config.d", "/etc/crypto-policies/back-ends"];

/// The person's ssh config, `~/.ssh/config`, which a Linux sandbox shows
/// from a copy with [`SSH_CONFIG_FIRST`] before it (`--own-copy-file`):
/// with `ControlMaster auto` and no master open, ssh would make its socket
/// in `~/.ssh`, read-only to every sandboxed command, and fail, so would
/// every git push and fetch over ssh.
pub fn ssh_config() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".ssh/config"))
}

/// What a sandbox's copy of the person's ssh config says before the
/// config. ssh takes the first value it reads for each option, so this
/// one stands for every host: with `ControlMaster auto`, ssh with no
/// master open makes its control socket at `ControlPath`, usually in
/// `~/.ssh`, and exits 255 when it can't (`unix_listener: cannot bind ...
/// Read-only file system`). With `no`, it joins a master the person has
/// open there, and connects on its own when none is.
pub const SSH_CONFIG_FIRST: &str = "\
# The agent sandbox shows this copy of the ssh config: ssh in a sandboxed
# command joins a master the person has open and connects on its own when
# none is, as its control socket would go in a folder it can't write.
ControlMaster no

";

/// The files a daemon this CLI starts shows in every Linux sandbox from a
/// copy with text before it (`--own-copy-file FILE=FIRST`): the person's
/// ssh config, with [`SSH_CONFIG_FIRST`].
pub fn own_copy_files() -> Vec<(std::path::PathBuf, String)> {
    ssh_config()
        .map(|config| (config, SSH_CONFIG_FIRST.to_owned()))
        .into_iter()
        .collect()
}

/// Start `command` in a session of its own, for a service that outlives the
/// terminal it was started from: closing a Herdr pane, or stopping Herdr,
/// ends every process in the pane's session, not only its foreground job.
pub fn own_session(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: setsid is async-signal-safe and touches no parent state.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

// No await occurs while this lock is held. Synchronous removal makes dropping
// a request release its registration immediately, without a cleanup task.
/// Each reply goes to its request as its line, read there: the reader
/// only routes it, and a request that wants a few of a reply's fields
/// ([`Client::request_as`]) never builds the rest.
type Pending = Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<String>>>>;
struct PendingRequest<'a> {
    pending: &'a Pending,
    id: u64,
}
impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        self.pending.lock().unwrap().remove(&self.id);
    }
}

// Dropping write_all may leave a partial JSONL frame on the socket. Shut down
// both halves before releasing the writer lock, so nobody appends a new frame
// to that prefix and the reader releases other pending requests.
struct FrameWrite<'a> {
    fd: std::os::fd::RawFd,
    closed: &'a std::sync::atomic::AtomicBool,
    complete: bool,
}
impl Drop for FrameWrite<'_> {
    fn drop(&mut self) {
        if !self.complete {
            self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
            // SAFETY: request holds the client and writer lock until after this
            // guard drops, so fd still names this socket. shutdown does not close fd.
            unsafe { libc::shutdown(self.fd, libc::SHUT_RDWR) };
        }
    }
}

/// Notifications queued ahead of the UI before the session is let go.
/// Larger than any replay page, so a normal attach never trips it.
const QUEUE: usize = 4096;
/// The bytes of notifications, as sent, queued ahead of the UI. A caller
/// that keeps notifications past this queue carries the same budget on
/// with [`Events::recv_sized`].
pub const QUEUE_BYTES: usize = 8 * 1024 * 1024;

struct Notification {
    encoded: String,
    _bytes: Option<OwnedSemaphorePermit>,
}

/// Encoded notifications share an 8 MiB budget, released as callers drain them.
/// Keeping the wire representation also bounds allocations for nested JSON,
/// and each notification is built once, when it is taken.
pub struct Events(mpsc::Receiver<Notification>);
impl Events {
    pub async fn recv(&mut self) -> Option<Value> {
        loop {
            if let Some(event) = self.0.recv().await?.decode() {
                return Some(event);
            }
        }
    }
    pub fn try_recv(&mut self) -> std::result::Result<Value, mpsc::error::TryRecvError> {
        loop {
            if let Some(event) = self.0.try_recv()?.decode() {
                return Ok(event);
            }
        }
    }
    /// The next notification with its size as sent, which it held of
    /// [`QUEUE_BYTES`]: a caller that queues it again charges that much
    /// to a budget of its own, so the bound holds past this queue.
    pub async fn recv_sized(&mut self) -> Option<(Value, usize)> {
        loop {
            let notification = self.0.recv().await?;
            let size = notification.encoded.len();
            if let Some(event) = notification.decode() {
                return Some((event, size));
            }
        }
    }
    pub fn try_recv_sized(
        &mut self,
    ) -> std::result::Result<(Value, usize), mpsc::error::TryRecvError> {
        loop {
            let notification = self.0.try_recv()?;
            let size = notification.encoded.len();
            if let Some(event) = notification.decode() {
                return Ok((event, size));
            }
        }
    }
}
impl Notification {
    /// The notification, or nothing for a line the reader routed by its
    /// envelope that is not JSON a value can hold, as the reader passes by
    /// a line it cannot read.
    fn decode(&self) -> Option<Value> {
        serde_json::from_str(&self.encoded).ok()
    }
}

/// Socket reader buffer size: larger than `BufReader`'s 8 KiB default to
/// cut `read()` syscalls on large history pages and event bursts.
const READER_CAPACITY: usize = 64 * 1024;

/// Fast dispatch for the socket reader: O(1) prefix extraction for canonical
/// daemon replies (`{"id":<u64>,"result":...}` or `{"id":<u64>,"error":...}`)
/// so the reader does not rescan megabyte reply payloads before the waiting
/// request parses them; falls back to the full structural [`route_line`]
/// scanner for events, non-canonical key order, escaped keys, and malformed lines.
fn dispatch_line(line: &str) -> Option<Option<u64>> {
    if let Some(id) = fast_reply_id(line) {
        return Some(Some(id));
    }
    route_line(line)
}

/// Extract the top-level `id` in O(1) when `line` has the canonical daemon
/// reply prefix `{"id":<u64>,"result":` or `{"id":<u64>,"error":` and ends
/// with `}`.
fn fast_reply_id(line: &str) -> Option<u64> {
    let bytes = line.as_bytes();
    if !bytes.starts_with(b"{\"id\":") || bytes.last() != Some(&b'}') {
        return None;
    }
    let start = b"{\"id\":".len();
    let mut i = start;
    match *bytes.get(i)? {
        b'0' => i += 1,
        b'1'..=b'9' => {
            i += 1;
            while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
        }
        _ => return None,
    }
    let rest = &bytes[i..];
    if !(rest.starts_with(b",\"result\":") || rest.starts_with(b",\"error\":")) {
        return None;
    }
    line[start..i].parse::<u64>().ok()
}

/// What the reader reads of a line to route it: the id of the request it
/// answers, when it is one. A single zero-allocation byte scan finds the
/// top-level `id` and checks structural framing without building or decoding
/// the payload, so each reply or notification is parsed by `serde_json` once,
/// by whoever takes it. A line is a response when it is a JSON object whose
/// last top-level `id` is a whole number fitting in `u64`; any other valid
/// JSON line is a notification (`Some(None)`); structurally malformed lines
/// return `None` and are skipped.
fn route_line(line: &str) -> Option<Option<u64>> {
    let mut scan = LineScanner::new(line);
    scan.skip_ws();
    let id = match scan.peek()? {
        b'{' => scan.parse_root_object()?,
        _ => {
            scan.skip_value()?;
            None
        }
    };
    scan.skip_ws();
    (scan.pos == scan.bytes.len()).then_some(id)
}

struct LineScanner<'a> {
    text: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> LineScanner<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            bytes: text.as_bytes(),
            pos: 0,
        }
    }

    #[inline]
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    #[inline]
    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_root_object(&mut self) -> Option<Option<u64>> {
        self.pos += 1; // '{'
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Some(None);
        }
        // As a parsed object would, the last top-level `id` counts.
        let mut id = None;
        loop {
            if self.peek() != Some(b'"') {
                return None;
            }
            let is_id = self.scan_key_is_id()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return None;
            }
            self.pos += 1;
            self.skip_ws();
            if is_id {
                id = self.parse_id_value()?;
            } else {
                self.skip_value()?;
            }
            self.skip_ws();
            match self.peek()? {
                b',' => {
                    self.pos += 1;
                    self.skip_ws();
                }
                b'}' => {
                    self.pos += 1;
                    return Some(id);
                }
                _ => return None,
            }
        }
    }

    fn scan_key_is_id(&mut self) -> Option<bool> {
        let start = self.pos;
        let (end, has_escape) = self.scan_string_end()?;
        if !has_escape {
            Some(&self.bytes[start + 1..end - 1] == b"id")
        } else {
            let key: String = serde_json::from_str(&self.text[start..end]).ok()?;
            Some(key == "id")
        }
    }

    fn parse_id_value(&mut self) -> Option<Option<u64>> {
        match self.peek()? {
            b'0'..=b'9' => {
                let start = self.pos;
                let is_uint = self.scan_number()?;
                if !is_uint {
                    return Some(None);
                }
                // Numbers above u64::MAX deserialize as f64 in serde_json, so
                // `Value::as_u64()` yields `None`.
                Some(self.text[start..self.pos].parse::<u64>().ok())
            }
            b'-' => {
                self.scan_number()?;
                Some(None)
            }
            _ => {
                self.skip_value()?;
                Some(None)
            }
        }
    }

    /// Scan a JSON string starting at the opening `"`. Returns `(end_pos, has_escape)`.
    #[inline]
    fn scan_string_end(&mut self) -> Option<(usize, bool)> {
        let (end, has_escape) = scan_string_bytes(self.bytes, self.pos)?;
        self.pos = end;
        Some((end, has_escape))
    }

    /// Scan a JSON number per RFC 8259. Returns `Some(true)` if it is a
    /// non-negative integer (no `-`, `.`, `e`/`E`), `Some(false)` for any
    /// other valid JSON number, and `None` if malformed.
    fn scan_number(&mut self) -> Option<bool> {
        let negative = self.peek() == Some(b'-');
        if negative {
            self.pos += 1;
        }
        match self.peek()? {
            b'0' => self.pos += 1,
            b'1'..=b'9' => {
                self.pos += 1;
                while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    self.pos += 1;
                }
            }
            _ => return None,
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if !self.peek().is_some_and(|b| b.is_ascii_digit()) {
                return None;
            }
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !self.peek().is_some_and(|b| b.is_ascii_digit()) {
                return None;
            }
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        Some(!negative && !is_float)
    }

    fn skip_value(&mut self) -> Option<()> {
        match self.peek()? {
            b'"' => {
                self.scan_string_end()?;
                Some(())
            }
            b'{' | b'[' => self.skip_container(),
            b't' => self.bytes[self.pos..].starts_with(b"true").then(|| {
                self.pos += 4;
            }),
            b'f' => self.bytes[self.pos..].starts_with(b"false").then(|| {
                self.pos += 5;
            }),
            b'n' => self.bytes[self.pos..].starts_with(b"null").then(|| {
                self.pos += 4;
            }),
            b'-' | b'0'..=b'9' => {
                self.scan_number()?;
                Some(())
            }
            _ => None,
        }
    }

    /// Skip a `{...}` or `[...]` container non-recursively, verifying string
    /// literals and balanced container delimiters. Keeps depths 1..=64 in a
    /// single `u64` shift register (zero allocation) and spills deeper nesting
    /// to an overflow stack.
    fn skip_container(&mut self) -> Option<()> {
        let bytes = self.bytes;
        let len = bytes.len();
        let mut i = self.pos;
        let mut stack: u64 = u64::from(bytes[i] == b'[');
        let mut depth: usize = 1;
        let mut overflow: Vec<u8> = Vec::new();
        i += 1;

        while i < len {
            match bytes[i] {
                b'"' => {
                    let (end, _) = scan_string_bytes(bytes, i)?;
                    i = end;
                }
                b'{' => {
                    if depth < 64 {
                        stack <<= 1;
                    } else {
                        overflow.push(0);
                    }
                    depth += 1;
                    i += 1;
                }
                b'[' => {
                    if depth < 64 {
                        stack = (stack << 1) | 1;
                    } else {
                        overflow.push(1);
                    }
                    depth += 1;
                    i += 1;
                }
                b'}' => {
                    if depth > 64 {
                        if overflow.pop()? != 0 {
                            return None;
                        }
                        depth -= 1;
                    } else {
                        if stack & 1 != 0 {
                            return None;
                        }
                        stack >>= 1;
                        depth -= 1;
                        if depth == 0 {
                            self.pos = i + 1;
                            return Some(());
                        }
                    }
                    i += 1;
                }
                b']' => {
                    if depth > 64 {
                        if overflow.pop()? != 1 {
                            return None;
                        }
                        depth -= 1;
                    } else {
                        if stack & 1 == 0 {
                            return None;
                        }
                        stack >>= 1;
                        depth -= 1;
                        if depth == 0 {
                            self.pos = i + 1;
                            return Some(());
                        }
                    }
                    i += 1;
                }
                _ => {
                    i += 1;
                }
            }
        }
        None
    }
}

#[inline(always)]
fn string_special_mask(word: u64) -> u64 {
    const ONES: u64 = u64::from_le_bytes([1; 8]);
    const HIGH: u64 = u64::from_le_bytes([0x80; 8]);
    const QUOTE: u64 = ONES * b'"' as u64;
    const SLASH: u64 = ONES * b'\\' as u64;
    const CTRL: u64 = ONES * 0x20;
    let q = word ^ QUOTE;
    let s = word ^ SLASH;
    ((word.wrapping_sub(CTRL) & !word) | (q.wrapping_sub(ONES) & !q) | (s.wrapping_sub(ONES) & !s))
        & HIGH
}

/// Scan a JSON string starting at `bytes[open] == b'"'`, returning
/// `(index_after_closing_quote, has_escape)`.
#[inline]
fn scan_string_bytes(bytes: &[u8], open: usize) -> Option<(usize, bool)> {
    let len = bytes.len();
    let mut i = open + 1;
    let mut has_escape = false;
    loop {
        'scan: {
            // Check one 8-byte word first so short JSON keys finish without
            // computing a second word mask.
            if i + 8 <= len {
                let lo =
                    string_special_mask(u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap()));
                if lo != 0 {
                    i += lo.trailing_zeros() as usize / 8;
                    break 'scan;
                }
                i += 8;
            }
            while i + 16 <= len {
                let lo =
                    string_special_mask(u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap()));
                let hi = string_special_mask(u64::from_le_bytes(
                    bytes[i + 8..i + 16].try_into().unwrap(),
                ));
                if lo | hi != 0 {
                    i += if lo != 0 {
                        lo.trailing_zeros() as usize / 8
                    } else {
                        8 + hi.trailing_zeros() as usize / 8
                    };
                    break 'scan;
                }
                i += 16;
            }
            if i + 8 <= len {
                let lo =
                    string_special_mask(u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap()));
                if lo != 0 {
                    i += lo.trailing_zeros() as usize / 8;
                    break 'scan;
                }
                i += 8;
            }
            while i < len {
                let b = bytes[i];
                if b < 0x20 || b == b'"' || b == b'\\' {
                    break 'scan;
                }
                i += 1;
            }
            return None;
        }
        match bytes[i] {
            b'"' => return Some((i + 1, has_escape)),
            b'\\' => {
                has_escape = true;
                let esc = *bytes.get(i + 1)?;
                match esc {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => i += 2,
                    b'u' => {
                        let hex = bytes.get(i + 2..i + 6)?;
                        if !hex.iter().all(u8::is_ascii_hexdigit) {
                            return None;
                        }
                        i += 6;
                    }
                    _ => return None,
                }
            }
            _ => return None, // unescaped control char (< 0x20)
        }
    }
}

pub struct Client {
    writer: Mutex<OwnedWriteHalf>,
    pending: Pending,
    next: std::sync::atomic::AtomicU64,
    /// Set by the reader on its way out. A request made after it can still
    /// be written, but nothing would ever answer; it fails here instead.
    closed: Arc<std::sync::atomic::AtomicBool>,
    /// The store's lineage from `ready`: drawn when the store was made and
    /// kept by a copy, whichever socket its daemon listens on.
    store: Option<String>,
    /// The store's identity from `ready`: its lineage in this very file,
    /// which a replaced or copied file does not keep.
    identity: Option<String>,
    /// `ready.providers`: each binding's family and the efforts it takes.
    providers: Value,
    paused: Value,
    /// `ready.version`: the daemon's release.
    version: Option<String>,
    /// `ready.limits.depth`: the most generations below the bot that
    /// starts its line a bot may be made at; `None` for no bound.
    max_depth: Option<u64>,
    /// Requests this client keeps in flight at once, when bounded.
    in_flight: std::sync::OnceLock<Semaphore>,
}

/// The tiers faster than standard the model at `path`, `PROVIDER/MODEL`,
/// serves for a bot whose `speeds` setting is `set`, as the daemon decides
/// it: the most specific pattern there that matches, else `announced`, the
/// provider's `speeds` as `ready` or a `provider_models` answer last gave
/// them.
pub fn speeds_for(set: &[(String, Vec<String>)], announced: &Value, path: &str) -> Vec<String> {
    if let Some((_, tiers)) = (set.iter()).find(|(pattern, _)| config::matches(pattern, path)) {
        return tiers.clone();
    }
    let model = path.split_once('/').map_or(path, |(_, model)| model);
    names(&announced[model])
}

/// A bot's `speeds` setting, as `inspect` gives it, by pattern, most
/// specific first, for [`Client::speeds`].
pub fn speeds_set(settings: &Value) -> Vec<(String, Vec<String>)> {
    config::ranked(
        (settings["speeds"].as_object().into_iter().flatten())
            .map(|(pattern, tiers)| (pattern.clone(), names(tiers)))
            .collect(),
    )
}

/// A JSON list of names, as `ready` gives a model's tiers.
fn names(list: &Value) -> Vec<String> {
    (list.as_array().into_iter().flatten())
        .filter_map(|name| name.as_str().map(str::to_owned))
        .collect()
}

impl Client {
    /// Connect and wait for the daemon's `ready` line. Notifications (lines
    /// without an `id`) go to the returned receiver; a closed receiver means
    /// the daemon hung up.
    ///
    /// The reader never waits for the UI: a response the UI is awaiting must
    /// not sit behind notifications it has not drained, or both deadlock.
    /// The queue is bounded all the same, so a UI slower than the fleet
    /// cannot grow it without limit. When it fills, the reader does what the
    /// daemon does to a lagging follower: it drops the session and tells the
    /// UI `follow_lagged`, and the UI attaches again from its cursor.
    pub async fn connect(socket: &Path) -> Result<(Arc<Self>, Events)> {
        Self::connected(socket, false).await
    }

    /// Connect as [`Client::connect`] does, but when the queue fills the
    /// reader stops reading the socket until the caller takes events, as
    /// TCP holds a sender back, rather than let the session go. The daemon
    /// is held back in turn: a replay pages only as fast as the caller
    /// takes it, and live delivery that outruns the caller is the daemon's
    /// to end, as it ends any follower that falls behind.
    ///
    /// Replies come in order behind the events, so a caller must go on
    /// taking events while it awaits a reply on this connection: one that
    /// awaits a request where it takes them waits for itself.
    pub async fn connect_paced(socket: &Path) -> Result<(Arc<Self>, Events)> {
        Self::connected(socket, true).await
    }

    async fn connected(socket: &Path, paced: bool) -> Result<(Arc<Self>, Events)> {
        let unavailable = |error: std::io::Error| {
            Error::with(
                "daemon_unavailable",
                &format!("{}: {error}", socket.display()),
            )
        };
        // Only a sandbox broker (Linux, or macOS for a command run for a
        // call) can require a blocking read.
        let handed = if cfg!(any(target_os = "linux", target_os = "macos"))
            && std::env::var_os(socket::HANDED).is_some()
        {
            let path = socket.to_owned();
            tokio::task::spawn_blocking(move || socket::handed(&path))
                .await
                .map_err(|_| Error::new("daemon_unavailable"))?
                .map_err(unavailable)?
        } else {
            None
        };
        let stream = match handed {
            Some(stream) => {
                stream.set_nonblocking(true).map_err(unavailable)?;
                UnixStream::from_std(stream).map_err(unavailable)?
            }
            None => tokio::time::timeout(Duration::from_secs(5), UnixStream::connect(socket))
                .await
                .map_err(|_| Error::new("daemon_connect_timeout"))?
                .map_err(unavailable)?,
        };
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::with_capacity(READER_CAPACITY, read).lines();
        // A daemon opening its store says it starts, every few seconds,
        // until it is ready: each line gives it the wait again.
        let ready = loop {
            let greeting = match tokio::time::timeout(Duration::from_secs(5), lines.next_line())
                .await
                .map_err(|_| Error::new("daemon_ready_timeout"))??
            {
                Some(line) => serde_json::from_str::<Value>(&line)?,
                None => return Err(Error::new("daemon_disconnected")),
            };
            if greeting["event"] != "starting" {
                break greeting;
            }
        };
        if ready["event"] != "ready" {
            // Not a daemon's greeting, so nothing it says about itself counts.
            return Err(Error::with(
                "daemon_greeting_invalid",
                &format!("{} did not greet as a daemon", socket.display()),
            ));
        }
        if ready["protocol"].as_u64() != Some(PROTOCOL) {
            // What the daemon announced, so a client that starts daemons can
            // tell an older one it may replace from a newer one it must not.
            let mut error = Error::with(
                "daemon_protocol_mismatch",
                &format!(
                    "the daemon speaks protocol {}, this client {PROTOCOL}",
                    ready["protocol"]
                ),
            );
            let facts = ["protocol", "pid"]
                .into_iter()
                .filter_map(|key| Some((key.to_owned(), ready.get(key)?.clone())));
            error.facts = Some(Box::new(facts.collect()));
            return Err(error);
        }
        // Named before its first request, unanswered: the reader drops the
        // reply, as no request waits under its id.
        if let Some(line) = hello() {
            write
                .write_all(&line)
                .await
                .map_err(|_| Error::new("daemon_disconnected"))?;
        }
        let store = ready["store"]["lineage"].as_str().map(str::to_owned);
        let identity = ready["store"]["identity"].as_str().map(str::to_owned);
        let providers = ready["providers"].clone();
        let paused = ready["paused"].clone();
        let version = ready["version"].as_str().map(str::to_owned);
        let max_depth = ready["limits"]["depth"].as_u64();
        let pending: Pending = Arc::default();
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (events, receiver) = mpsc::channel(QUEUE);
        let budget = Arc::new(Semaphore::new(QUEUE_BYTES));
        let routed = pending.clone();
        let gone = closed.clone();
        tokio::spawn(async move {
            let mut lagged = false;
            while let Ok(Some(line)) = lines.next_line().await {
                let Some(id) = dispatch_line(&line) else {
                    continue;
                };
                match id {
                    Some(id) => {
                        let waiting = routed.lock().unwrap().remove(&id);
                        if let Some(sender) = waiting {
                            let _ = sender.send(line);
                        }
                    }
                    // One line larger than the whole budget never fits,
                    // waited for or not.
                    None if line.len() > QUEUE_BYTES => {
                        lagged = true;
                        break;
                    }
                    None if paced => {
                        let size = line.len() as u32;
                        let Ok(bytes) = budget.clone().acquire_many_owned(size).await else {
                            break;
                        };
                        let notification = Notification {
                            encoded: line,
                            _bytes: Some(bytes),
                        };
                        if events.send(notification).await.is_err() {
                            break;
                        }
                    }
                    None => {
                        let size = line.len() as u32;
                        let Ok(bytes) = budget.clone().try_acquire_many_owned(size) else {
                            lagged = true;
                            break;
                        };
                        match events.try_send(Notification {
                            encoded: line,
                            _bytes: Some(bytes),
                        }) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Closed(_)) => break,
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                lagged = true;
                                break;
                            }
                        }
                    }
                }
            }
            // The socket is gone, or we let go of it: every request still
            // waiting fails with `daemon_disconnected` now, and every later
            // one fails as it is made. The flag is set under the lock a
            // request registers under, so none slips between. A lag is
            // announced after the queue drains, then the receiver closes.
            {
                let mut waiting = routed.lock().unwrap();
                gone.store(true, std::sync::atomic::Ordering::SeqCst);
                waiting.clear();
            }
            drop(lines);
            if lagged {
                let _ = events
                    .send(Notification { encoded: json!({"event": "follow_lagged", "durable": false, "reason": "client_lagged"}).to_string(), _bytes: None })
                    .await;
            }
        });
        Ok((
            Arc::new(Self {
                writer: Mutex::new(write),
                pending,
                next: std::sync::atomic::AtomicU64::new(0),
                closed,
                store,
                identity,
                providers,
                paused,
                version,
                max_depth,
                in_flight: std::sync::OnceLock::new(),
            }),
            Events(receiver),
        ))
    }

    /// Let the daemon go: the write half shuts down, the daemon sees the end
    /// of the stream and closes its side, the reader ends, and whoever is
    /// waiting on the notifications sees them close.
    pub async fn close(&self) {
        let _ = self.writer.lock().await.shutdown().await;
    }

    /// Whether the connection is gone: the daemon closed it, or this
    /// client let go of it for falling behind. Every request fails from
    /// then on, and what the events held is from before it.
    pub fn is_closed(&self) -> bool {
        self.closed.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Say which one of its program this process is, such as the agent a
    /// window shows, on this connection now and on each one it makes
    /// later, so the daemon's `stats` tells its connections from others
    /// of the program. The first label given stays. Unanswered, as the
    /// first `hello` is; nothing is said for a process with no program.
    pub async fn label(&self, label: &str) -> Result<()> {
        let _ = LABEL.set(label.to_owned());
        let Some(line) = hello() else { return Ok(()) };
        let mut writer = self.writer.lock().await;
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(Error::new("daemon_disconnected"));
        }
        let mut frame = FrameWrite {
            fd: writer.as_ref().as_raw_fd(),
            closed: &self.closed,
            complete: false,
        };
        writer.write_all(&line).await?;
        frame.complete = true;
        Ok(())
    }

    /// The lineage of the daemon's store, which a client keeps to know the
    /// same store again, also once its file was replaced.
    pub fn store(&self) -> Option<&str> {
        self.store.as_deref()
    }

    /// The daemon's release, as its `ready` line names it.
    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }

    /// The identity of the daemon's store file.
    pub fn identity(&self) -> Option<&str> {
        self.identity.as_deref()
    }

    /// The daemon's provider bindings as `ready` announced them.
    pub fn providers(&self) -> &Value {
        &self.providers
    }

    /// The tiers faster than standard the model at `path`,
    /// `PROVIDER/MODEL`, serves for a bot whose `speeds` setting is `set`
    /// ([`speeds_set`]), as the daemon decides it: the most specific
    /// pattern there that matches, else the list its provider announced.
    /// A bot's speed reaches only these; on any other model its calls run
    /// at standard.
    pub fn speeds(&self, set: &[(String, Vec<String>)], path: &str) -> Vec<String> {
        let provider = path.split_once('/').map_or("", |(provider, _)| provider);
        speeds_for(set, &self.providers[provider]["speeds"], path)
    }

    /// The most generations below the bot that starts its line the daemon
    /// makes a bot at, as `ready` announced it; `None` for no bound.
    pub fn max_depth(&self) -> Option<u64> {
        self.max_depth
    }

    /// The pause that held the daemon as this client connected, or null;
    /// `paused` and `resumed` events tell of later ones.
    pub fn paused(&self) -> &Value {
        &self.paused
    }

    /// Keep at most `requests` in flight from now on, as an HTTP/2
    /// connection caps its streams, so a client with thousands of requests
    /// to make queues them here and not in the socket. A `wait` holds no
    /// work at the daemon and a lease renewal is control, like a PING, so
    /// neither waits for room: a renewal is written behind at most this
    /// many requests. The first bound set stays.
    pub fn bound(&self, requests: usize) {
        let _ = self.in_flight.set(Semaphore::new(requests));
    }

    pub async fn request(&self, op: &str, params: Value) -> Result<Value> {
        let line = self.exchange(op, params).await?;
        let message =
            serde_json::from_str::<Value>(&line).map_err(|_| Error::new("daemon_disconnected"))?;
        answer(message)
    }

    /// [`Client::request`], its result read as `T`: only the fields `T`
    /// takes are built, so a listing whose rows hold more than a caller
    /// reads costs only what it reads.
    pub async fn request_as<T: serde::de::DeserializeOwned>(
        &self,
        op: &str,
        params: Value,
    ) -> Result<T> {
        #[derive(serde::Deserialize)]
        struct Answer<T> {
            error: Option<serde::de::IgnoredAny>,
            result: Option<T>,
        }
        let line = self.exchange(op, params).await?;
        match serde_json::from_str::<Answer<T>>(&line) {
            Ok(Answer {
                error: None,
                result: Some(result),
            }) => Ok(result),
            // An error, or a result `T` does not read: as `request` says it.
            _ => {
                let message = serde_json::from_str::<Value>(&line)
                    .map_err(|_| Error::new("daemon_disconnected"))?;
                Ok(serde_json::from_value(answer(message)?)?)
            }
        }
    }

    /// Send `op` with `params` and wait for its reply's line.
    async fn exchange(&self, op: &str, mut params: Value) -> Result<String> {
        if !(params.is_object() || params.is_null()) {
            return Err(Error::with(
                "invalid_request",
                "expected an object of request parameters",
            ));
        }
        let _room = match self.in_flight.get() {
            Some(room) if !matches!(op, "wait" | "renew_approvals") => Some(
                room.acquire()
                    .await
                    .map_err(|_| Error::new("daemon_disconnected"))?,
            ),
            _ => None,
        };
        let id = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        params["id"] = json!(id);
        params["op"] = json!(op);
        let (sender, receiver) = oneshot::channel();
        {
            let mut pending = self.pending.lock().unwrap();
            if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(Error::new("daemon_disconnected"));
            }
            pending.insert(id, sender);
        }
        let _registration = PendingRequest {
            pending: &self.pending,
            id,
        };
        let mut line = serde_json::to_vec(&params)?;
        line.push(b'\n');
        {
            let mut writer = self.writer.lock().await;
            if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(Error::new("daemon_disconnected"));
            }
            let mut frame = FrameWrite {
                fd: writer.as_ref().as_raw_fd(),
                closed: &self.closed,
                complete: false,
            };
            writer.write_all(&line).await?;
            frame.complete = true;
        }
        receiver
            .await
            .map_err(|_| Error::new("daemon_disconnected"))
    }
}

/// A reply's result, or the error it says.
fn answer(message: Value) -> Result<Value> {
    let Some(code) = message.get("error").and_then(Value::as_str) else {
        // Taken, not copied: a page of history runs to megabytes.
        return Ok(match message {
            Value::Object(mut reply) => reply.remove("result").unwrap_or(Value::Null),
            _ => Value::Null,
        });
    };
    let mut error = Error::new(code);
    error.detail = message["detail"].as_str().map(str::to_owned);
    if let Value::Object(mut facts) = message {
        for key in ["id", "error", "detail"] {
            facts.remove(key);
        }
        error.facts = (!facts.is_empty()).then(|| Box::new(facts));
    }
    Err(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_routed_by_its_id_as_a_parsed_object_would_be() {
        let routed = route_line;
        let parsed = |line: &str| {
            serde_json::from_str::<Value>(line)
                .ok()
                .map(|v| v.get("id").and_then(Value::as_u64))
        };
        let nested_ok = format!(
            "{{\"event\":\"delta\",\"nested\":{}{},\"tail\":\"ok\"}}",
            "[".repeat(60),
            "]".repeat(60)
        );
        let nested_with_id = format!(
            "{{\"nested\":{}1{},\"id\":42}}",
            "{ \"id\": 99, \"a\": ".repeat(60),
            "}".repeat(60)
        );
        let long_escaped_payload = format!(
            "{{\"event\":\"text\",\"data\":\"{}\",\"nested\":{{\"id\":88}}}}",
            r#"prefix \"id\": 123, \"result\": {\"id\": 456} \u0069d "#.repeat(40)
        );
        let long_reply_trailing_id = format!(
            "{{\"result\":{{\"text\":\"{}\",\"id\":999}},\"id\":77}}",
            "abcdefghij\\\"id\\\":12345".repeat(200)
        );
        for line in [
            r#"{"id":7,"result":{"id":9}}"#,
            r#"{"result":{"id":9},"id":7}"#,
            r#"{"event":"text_delta","bot":"b","data":{"id":3,"text":"x"}}"#,
            r#"{"event":"text_delta","text":"\"id\":99,\"other\":\"}\""}"#,
            r#"{"error":"bot_busy","detail":"busy \"id\": 1","id":11,"running_turn":3}"#,
            r#"{"id":"7","error":"x"}"#,
            r#"{"id":0}"#,
            r#"{"id":18446744073709551615}"#,
            r#"{"id":18446744073709551616}"#,
            r#"{"id":-0}"#,
            r#"{"id":-1}"#,
            r#"{"id":1.5}"#,
            r#"{"id":1.0}"#,
            r#"{"id":1e2}"#,
            r#"{"id":null}"#,
            r#"{"id":true}"#,
            r#"{"id":false}"#,
            r#"{"id":[1],"x":{"y":[true,null]}}"#,
            r#"{"id":1,"id":2}"#,
            r#"{"id":1,"id":"two"}"#,
            r#"{"id":1,"id":null}"#,
            r#"{"\u0069d":4}"#,
            r#"{"i\u0064":5,"other":"\"id\":6"}"#,
            r#"{}"#,
            r#"   { "id" : 12 , "result" : "ok" }   "#,
            r#"[{"id":1}]"#,
            r#"7"#,
            r#""id""#,
            r#"true"#,
            r#"false"#,
            r#"null"#,
            r#"{"id":1"#,
            r#"{"id":1} x"#,
            r#"{"id":1,}"#,
            r#"{"id":01}"#,
            r#"{"id":1,"x":[1,2}}"#,
            r#"{"id":1,"x":"unterminated"#,
            r#"{"id":1,"x":"\q"}"#,
            r#"{"id":1,"x":"\u12"}"#,
            "{\"id\":1,\"x\":\"raw\nnewline\"}",
            r#""#,
            nested_ok.as_str(),
            nested_with_id.as_str(),
            long_escaped_payload.as_str(),
            long_reply_trailing_id.as_str(),
        ] {
            assert_eq!(routed(line), parsed(line), "{line}");
            assert_eq!(dispatch_line(line), parsed(line), "dispatch: {line}");
        }
        // Beyond the 256-level inline bitstack (and beyond serde_json's 128-level default
        // recursion limit), the scanner spills to its overflow stack without losing accuracy.
        let deep_event = format!(
            "{{\"event\":\"delta\",\"nested\":{}{},\"tail\":\"ok\"}}",
            "[".repeat(300),
            "]".repeat(300)
        );
        let deep_reply = format!(
            "{{\"nested\":{}1{},\"id\":42}}",
            "{ \"id\": 99, \"a\": ".repeat(300),
            "}".repeat(300)
        );
        let deep_bad = format!(
            "{{\"nested\":{}{},\"id\":42}}",
            "[".repeat(300),
            "]".repeat(299)
        );
        assert_eq!(routed(&deep_event), Some(None));
        assert_eq!(routed(&deep_reply), Some(Some(42)));
        assert_eq!(routed(&deep_bad), None);
    }

    /// A daemon that greets, and answers a client's `stats` only after
    /// `count` notifications, numbered, as a replay ahead of a reply.
    async fn flooding(count: usize) -> std::path::PathBuf {
        let path =
            std::env::temp_dir().join(format!("agent-flood-{}-{count}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let ready = json!({"event": "ready", "protocol": PROTOCOL});
            write
                .write_all(format!("{ready}\n").as_bytes())
                .await
                .unwrap();
            let mut lines = BufReader::new(read).lines();
            let id = loop {
                let line = lines.next_line().await.unwrap().unwrap();
                let asked: Value = serde_json::from_str(&line).unwrap();
                if asked["op"] == "stats" {
                    break asked["id"].clone();
                }
            };
            for n in 0..count {
                let event = json!({"event": "tool_started", "n": n, "durable": true});
                if write
                    .write_all(format!("{event}\n").as_bytes())
                    .await
                    .is_err()
                {
                    return;
                }
            }
            let reply = json!({"id": id, "result": {"sent": count}});
            let _ = write.write_all(format!("{reply}\n").as_bytes()).await;
            // The session stays open, as a daemon's does.
            let _held = lines;
            std::future::pending::<()>().await;
        });
        path
    }

    #[tokio::test]
    async fn a_paced_client_holds_the_daemon_back_rather_than_let_go() {
        let count = 2 * QUEUE + 7;
        let path = flooding(count).await;
        let (client, mut events) = Client::connect_paced(&path).await.unwrap();
        let asked = tokio::spawn({
            let client = client.clone();
            async move { client.request("stats", json!({})).await }
        });
        // Nothing is taken until the queue has filled and the reader waits.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!client.is_closed());
        for n in 0..count {
            let event = events.recv().await.unwrap();
            assert_eq!(event["n"], n, "{event}");
        }
        // The reply behind them comes once they are taken.
        assert_eq!(asked.await.unwrap().unwrap()["sent"], count);
        assert!(!client.is_closed());
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn a_client_lets_go_of_a_session_whose_queue_fills() {
        let count = 2 * QUEUE + 7;
        let path = flooding(count).await;
        let (client, mut events) = Client::connect(&path).await.unwrap();
        let asked = client.request("stats", json!({})).await;
        assert_eq!(asked.unwrap_err().code, "daemon_disconnected");
        for n in 0..QUEUE {
            assert_eq!(events.recv().await.unwrap()["n"], n);
        }
        let lagged = events.recv().await.unwrap();
        assert_eq!(lagged["event"], "follow_lagged");
        assert_eq!(lagged["reason"], "client_lagged");
        assert!(events.recv().await.is_none());
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn a_notification_is_taken_as_the_value_it_was_sent_as() {
        let (sender, receiver) = mpsc::channel(4);
        let mut events = Events(receiver);
        let sent = json!({"event": "text_delta", "bot": "b", "data": {"text": "é\n"}});
        for encoded in ["{\"bad\":\"\\ud800\"}".to_owned(), sent.to_string()] {
            sender
                .send(Notification {
                    encoded,
                    _bytes: None,
                })
                .await
                .unwrap();
        }
        // A line no value holds is passed by, as the reader passes one by.
        assert_eq!(events.recv().await.unwrap(), sent);
    }

    #[test]
    fn a_service_leaves_the_session_it_was_started_from() {
        let mut command = std::process::Command::new("sleep");
        command.arg("5");
        own_session(&mut command);
        let mut child = crate::process::spawn(&mut command).unwrap();
        let pid = child.id() as libc::pid_t;
        // SAFETY: getsid only reads the session of a process this test owns.
        let (theirs, ours) = unsafe { (libc::getsid(pid), libc::getsid(0)) };
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(theirs, pid);
        assert_ne!(theirs, ours);
    }

    #[test]
    fn a_new_bot_edits_files_the_way_its_family_is_trained_to() {
        let providers = json!({"chatgpt": {"family": "responses"},
            "anthropic": {"family": "anthropic", "web_search": true}});
        let live = config::WebSearch::Live;
        assert_eq!(
            default_tools(&providers, "chatgpt/gpt-6-sol", live, &[]),
            [
                "shell",
                "write_stdin",
                "read",
                "write",
                "apply_patch",
                "wait",
                "history",
                "send_message",
                "list_agents",
                "pause_agents",
                "spawn_agent",
                "close_agent",
                "web_fetch"
            ]
        );
        // Search comes where the provider offers it, and fetch everywhere,
        // unless turned off.
        assert_eq!(
            default_tools(&providers, "anthropic/claude-opus-5-5", live, &[]),
            [
                "shell",
                "write_stdin",
                "read",
                "write",
                "edit",
                "wait",
                "history",
                "send_message",
                "list_agents",
                "pause_agents",
                "spawn_agent",
                "close_agent",
                "web_search",
                "web_fetch"
            ]
        );
        let off = default_tools(
            &providers,
            "anthropic/claude-opus-5-5",
            config::WebSearch::Disabled,
            &[],
        );
        assert!(!off.contains(&"web_search") && !off.contains(&"web_fetch"));
        // A model the person's web_search_off names keeps fetch alone.
        let named = default_tools(
            &providers,
            "anthropic/claude-opus-5-5",
            live,
            &["Anthropic/claude-*".into()],
        );
        assert!(!named.contains(&"web_search") && named.contains(&"web_fetch"));
        let other = ["anthropic/claude-haiku-*".into()];
        let unnamed = default_tools(&providers, "anthropic/claude-opus-5-5", live, &other);
        assert!(unnamed.contains(&"web_search"));
        assert_eq!(
            default_tools(&providers, "unknown/model", live, &[])[4],
            "edit"
        );
    }

    #[tokio::test]
    async fn a_model_s_speeds_are_the_bot_s_then_its_provider_s() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        let (_, write) = stream.into_split();
        let client = Client {
            writer: Mutex::new(write),
            pending: Arc::default(),
            next: std::sync::atomic::AtomicU64::new(0),
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            store: None,
            identity: None,
            providers: json!({"work": {"speeds": {"us.openai.gpt-6.1-sol": ["ultrafast"]}}}),
            paused: Value::Null,
            version: None,
            max_depth: None,
            in_flight: std::sync::OnceLock::new(),
        };
        let set = speeds_set(&json!({"speeds": {
            "work/*": ["fast"],
            "work/*grok*": ["ultrafast"],
            "work/us.openai.gpt-6.1-sol": [],
        }}));
        assert_eq!(client.speeds(&set, "work/us.xai.grok-4.7"), ["ultrafast"]);
        assert!(client.speeds(&set, "work/us.openai.gpt-6.1-sol").is_empty());
        assert_eq!(client.speeds(&set, "work/other"), ["fast"]);
        // Without a pattern, the provider's own list; else none.
        let none = speeds_set(&json!({}));
        assert!(none.is_empty());
        assert_eq!(
            client.speeds(&none, "work/us.openai.gpt-6.1-sol"),
            ["ultrafast"]
        );
        assert!(client.speeds(&none, "work/us.xai.grok-4.7").is_empty());
        assert!(
            client
                .speeds(&none, "home/us.openai.gpt-6.1-sol")
                .is_empty()
        );
        // A newer `provider_models` answer's speeds read the same way.
        let listed = json!({"us.xai.grok-4.7": ["fast"]});
        assert_eq!(speeds_for(&none, &listed, "work/us.xai.grok-4.7"), ["fast"]);
        assert!(speeds_for(&none, &listed, "work/us.openai.gpt-6.1-sol").is_empty());
        assert_eq!(speeds_for(&set, &listed, "work/other"), ["fast"]);
    }

    #[tokio::test]
    async fn invalid_parameters_and_canceled_waits_leave_the_session_usable() {
        let (stream, peer) = UnixStream::pair().unwrap();
        let (_, write) = stream.into_split();
        let client = Arc::new(Client {
            writer: Mutex::new(write),
            pending: Arc::default(),
            next: std::sync::atomic::AtomicU64::new(0),
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            store: None,
            identity: None,
            providers: Value::Null,
            paused: Value::Null,
            version: None,
            max_depth: None,
            in_flight: std::sync::OnceLock::new(),
        });
        let mut lines = BufReader::new(peer).lines();
        assert_eq!(
            client.request("wait", json!([])).await.unwrap_err().code,
            "invalid_request"
        );
        for _ in 0..20 {
            let request = tokio::spawn({
                let client = client.clone();
                async move { client.request("wait", json!({"handles":["Bob:1"]})).await }
            });
            lines.next_line().await.unwrap().unwrap();
            request.abort();
            let _ = request.await;
            assert!(client.pending.lock().unwrap().is_empty());
            assert!(!client.closed.load(std::sync::atomic::Ordering::SeqCst));
        }
    }

    #[tokio::test]
    async fn a_bounded_client_queues_requests_but_not_a_renewal_or_a_wait() {
        let (stream, peer) = UnixStream::pair().unwrap();
        let (_, write) = stream.into_split();
        let client = Arc::new(Client {
            writer: Mutex::new(write),
            pending: Arc::default(),
            next: std::sync::atomic::AtomicU64::new(0),
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            store: None,
            identity: None,
            providers: Value::Null,
            paused: Value::Null,
            version: None,
            max_depth: None,
            in_flight: std::sync::OnceLock::new(),
        });
        client.bound(1);
        let mut lines = BufReader::new(peer).lines();
        let ask = |op: &'static str| {
            let client = client.clone();
            tokio::spawn(async move { client.request(op, json!({"bot":"Bob"})).await })
        };
        let op = |line: String| serde_json::from_str::<Value>(&line).unwrap()["op"].clone();
        let first = ask("inspect");
        assert_eq!(op(lines.next_line().await.unwrap().unwrap()), "inspect");
        let second = ask("turns");
        let early = tokio::time::timeout(Duration::from_millis(100), lines.next_line()).await;
        assert!(early.is_err(), "a second request went out past the bound");
        // Control and long polls go out at once.
        let renewal = ask("renew_approvals");
        assert_eq!(
            op(lines.next_line().await.unwrap().unwrap()),
            "renew_approvals"
        );
        let wait = ask("wait");
        assert_eq!(op(lines.next_line().await.unwrap().unwrap()), "wait");
        // Room comes back as a request ends, answered or not.
        first.abort();
        assert_eq!(op(lines.next_line().await.unwrap().unwrap()), "turns");
        for task in [second, renewal, wait] {
            task.abort();
        }
    }

    #[tokio::test]
    async fn a_refusal_keeps_the_facts_sent_beside_its_detail() {
        let (stream, peer) = UnixStream::pair().unwrap();
        let (_, write) = stream.into_split();
        let client = Arc::new(Client {
            writer: Mutex::new(write),
            pending: Arc::default(),
            next: std::sync::atomic::AtomicU64::new(0),
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            store: None,
            identity: None,
            providers: Value::Null,
            paused: Value::Null,
            version: None,
            max_depth: None,
            in_flight: std::sync::OnceLock::new(),
        });
        let mut lines = BufReader::new(peer).lines();
        let request = tokio::spawn({
            let client = client.clone();
            async move { client.request("submit", json!({"bot":"Bob"})).await }
        });
        let sent: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        let id = sent["id"].as_u64().unwrap();
        let reply = client.pending.lock().unwrap().remove(&id).unwrap();
        reply
            .send(
                json!({"id":id,"error":"bot_busy","detail":"turn 3 is running",
                "running_turn":3,"fork_point":42})
                .to_string(),
            )
            .unwrap();
        let error = request.await.unwrap().unwrap_err();
        assert_eq!(
            (error.code.as_str(), error.detail.as_deref()),
            ("bot_busy", Some("turn 3 is running"))
        );
        assert_eq!(
            error.facts.map(|facts| Value::Object(*facts)),
            Some(json!({"running_turn":3,"fork_point":42}))
        );
        // Read as a type, a result gives only its fields, and an error is
        // the same error.
        #[derive(Debug, PartialEq, serde::Deserialize)]
        struct Row {
            name: String,
        }
        let mut answers = [
            json!({"result":{"name":"Bob","head":7,"waiting_on":{"call":"x"}}}),
            json!({"error":"bot_not_found","detail":"Bob"}),
        ]
        .into_iter();
        for _ in 0..2 {
            let request = tokio::spawn({
                let client = client.clone();
                async move {
                    client
                        .request_as::<Row>("inspect", json!({"bot":"Bob"}))
                        .await
                }
            });
            let sent: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let id = sent["id"].as_u64().unwrap();
            let reply = client.pending.lock().unwrap().remove(&id).unwrap();
            let mut answer = answers.next().unwrap();
            answer["id"] = json!(id);
            reply.send(answer.to_string()).unwrap();
            match request.await.unwrap() {
                Ok(row) => assert_eq!(row, Row { name: "Bob".into() }),
                Err(error) => assert_eq!(
                    (error.code.as_str(), error.detail.as_deref()),
                    ("bot_not_found", Some("Bob"))
                ),
            }
        }
        assert!(answers.next().is_none());
    }

    #[tokio::test]
    async fn canceling_a_partial_frame_disconnects_instead_of_corrupting_the_next_request() {
        use tokio::io::AsyncReadExt;
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let (_, write) = stream.into_split();
        let client = Arc::new(Client {
            writer: Mutex::new(write),
            pending: Arc::default(),
            next: std::sync::atomic::AtomicU64::new(0),
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            store: None,
            identity: None,
            providers: Value::Null,
            paused: Value::Null,
            version: None,
            max_depth: None,
            in_flight: std::sync::OnceLock::new(),
        });
        let request = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .request("submit", json!({"prompt":"x".repeat(4*1024*1024)}))
                    .await
            }
        });
        peer.read_u8().await.unwrap(); // The request exceeds the socket buffer and is still writing.
        request.abort();
        let _ = request.await;
        let result =
            tokio::time::timeout(Duration::from_secs(1), client.request("bots", json!({}))).await;
        assert_eq!(
            result
                .expect("a partial frame must close the session")
                .unwrap_err()
                .code,
            "daemon_disconnected"
        );
        assert!(client.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn socket_dispatch_routes_replies_errors_events_and_skips_malformed_lines() {
        let path =
            std::env::temp_dir().join(format!("agent-route-dispatch-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let ready = json!({"event": "ready", "protocol": PROTOCOL});
            write
                .write_all(format!("{ready}\n").as_bytes())
                .await
                .unwrap();
            let mut lines = BufReader::new(read).lines();
            let first: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let first_id = first["id"].as_u64().unwrap();
            // Send a malformed line, an event with nested & escaped "id", and then the reply
            // with trailing top-level "id" after a nested "id".
            let frames = [
                "{\"id\":999".to_owned(),
                json!({
                    "event": "text_delta",
                    "data": {"id": first_id, "text": r#"quoted \"id\": 123 and } brace"#}
                })
                .to_string(),
                format!(
                    "{{\"result\":{{\"id\":9999,\"payload\":\"{}\"}},\"id\":{first_id}}}",
                    "x".repeat(8192)
                ),
            ];
            for frame in frames {
                write
                    .write_all(format!("{frame}\n").as_bytes())
                    .await
                    .unwrap();
            }
            // Second request gets an error reply with facts and escaped detail.
            let second: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let second_id = second["id"].as_u64().unwrap();
            let err_frame = json!({
                "error": "bot_busy",
                "detail": "nested \"id\": 77",
                "running_turn": 4,
                "id": second_id
            });
            write
                .write_all(format!("{err_frame}\n").as_bytes())
                .await
                .unwrap();
            let _held = lines;
            std::future::pending::<()>().await;
        });

        let (client, mut events) = Client::connect(&path).await.unwrap();
        let reply = client
            .request("inspect", json!({"bot": "a"}))
            .await
            .unwrap();
        assert_eq!(reply["id"], 9999);
        assert_eq!(reply["payload"].as_str().unwrap().len(), 8192);

        let event = events.recv().await.unwrap();
        assert_eq!(event["event"], "text_delta");
        assert!(event["data"]["text"].as_str().unwrap().contains("brace"));

        let err = client
            .request("submit", json!({"bot": "a"}))
            .await
            .unwrap_err();
        assert_eq!(err.code, "bot_busy");
        assert_eq!(err.detail.as_deref(), Some("nested \"id\": 77"));
        assert_eq!(err.facts.unwrap()["running_turn"], 4);

        let _ = std::fs::remove_file(path);
    }

    /// Release-mode before/after micro-benchmark on synthetic inputs:
    /// `cargo test --release --locked -p agent-client --lib perf_bench_before_after -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn perf_bench_before_after() {
        use std::hint::black_box;
        use std::time::Instant;

        // 1. JSON line routing & dispatch (10,000 synthetic replies/events of 4-32 KiB).
        struct OldEnvelope(Option<u64>);
        impl<'de> serde::Deserialize<'de> for OldEnvelope {
            fn deserialize<D: serde::Deserializer<'de>>(
                deserializer: D,
            ) -> std::result::Result<Self, D::Error> {
                struct OldRouting {
                    object: bool,
                }
                struct OldId(Option<u64>);
                impl<'de> serde::Deserialize<'de> for OldId {
                    fn deserialize<D: serde::Deserializer<'de>>(
                        deserializer: D,
                    ) -> std::result::Result<Self, D::Error> {
                        Ok(Self(
                            deserializer.deserialize_any(OldRouting { object: false })?,
                        ))
                    }
                }
                struct OldIsId(bool);
                impl<'de> serde::Deserialize<'de> for OldIsId {
                    fn deserialize<D: serde::Deserializer<'de>>(
                        deserializer: D,
                    ) -> std::result::Result<Self, D::Error> {
                        struct Key;
                        impl serde::de::Visitor<'_> for Key {
                            type Value = OldIsId;
                            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                                f.write_str("a key")
                            }
                            fn visit_str<E>(self, key: &str) -> std::result::Result<OldIsId, E> {
                                Ok(OldIsId(key == "id"))
                            }
                        }
                        deserializer.deserialize_str(Key)
                    }
                }
                impl<'de> serde::de::Visitor<'de> for OldRouting {
                    type Value = Option<u64>;
                    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                        f.write_str("any JSON value")
                    }
                    fn visit_u64<E>(self, id: u64) -> std::result::Result<Option<u64>, E> {
                        Ok((!self.object).then_some(id))
                    }
                    fn visit_i64<E>(self, id: i64) -> std::result::Result<Option<u64>, E> {
                        Ok(u64::try_from(id).ok().filter(|_| !self.object))
                    }
                    fn visit_f64<E>(self, _: f64) -> std::result::Result<Option<u64>, E> {
                        Ok(None)
                    }
                    fn visit_bool<E>(self, _: bool) -> std::result::Result<Option<u64>, E> {
                        Ok(None)
                    }
                    fn visit_str<E>(self, _: &str) -> std::result::Result<Option<u64>, E> {
                        Ok(None)
                    }
                    fn visit_unit<E>(self) -> std::result::Result<Option<u64>, E> {
                        Ok(None)
                    }
                    fn visit_seq<A: serde::de::SeqAccess<'de>>(
                        self,
                        mut seq: A,
                    ) -> std::result::Result<Option<u64>, A::Error> {
                        while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                        Ok(None)
                    }
                    fn visit_map<A: serde::de::MapAccess<'de>>(
                        self,
                        mut map: A,
                    ) -> std::result::Result<Option<u64>, A::Error> {
                        let mut id = None;
                        while let Some(OldIsId(is_id)) = map.next_key()? {
                            if is_id && self.object {
                                id = map.next_value::<OldId>()?.0;
                            } else {
                                map.next_value::<serde::de::IgnoredAny>()?;
                            }
                        }
                        Ok(id)
                    }
                }
                Ok(Self(
                    deserializer.deserialize_any(OldRouting { object: true })?,
                ))
            }
        }

        let sizes = [4 * 1024usize, 8 * 1024, 16 * 1024, 32 * 1024];
        let mut lines = Vec::with_capacity(sizes.len() * 2);
        for (i, &sz) in sizes.iter().enumerate() {
            let chunk = "alpha beta gamma delta 0123456789 ".repeat(sz / 34 + 1);
            let body = &chunk[..sz];
            lines.push(
                json!({"id": (i as u64) + 1, "result": {"bot": "b", "items": [{"id": 99, "text": body}]}})
                    .to_string(),
            );
            lines.push(
                json!({"event": "text_delta", "bot": "b", "data": {"id": 5, "text": body}})
                    .to_string(),
            );
        }
        let n_lines = 10_000usize;
        let t0 = Instant::now();
        let mut old_ids = 0u64;
        for i in 0..n_lines {
            let line = &lines[i % lines.len()];
            if let Ok(OldEnvelope(Some(id))) = serde_json::from_str::<OldEnvelope>(black_box(line))
            {
                old_ids += id;
            }
        }
        let old_route = t0.elapsed();

        let t0 = Instant::now();
        let mut new_ids = 0u64;
        for i in 0..n_lines {
            let line = &lines[i % lines.len()];
            if let Some(Some(id)) = dispatch_line(black_box(line)) {
                new_ids += id;
            }
        }
        let new_route = t0.elapsed();
        assert_eq!(old_ids, new_ids);

        // End-to-end: route + consumer JSON parse (e.g., request / Value).
        let t0 = Instant::now();
        let mut old_e2e_sum = 0usize;
        for i in 0..n_lines {
            let line = &lines[i % lines.len()];
            let _ = serde_json::from_str::<OldEnvelope>(black_box(line)).unwrap();
            let v: Value = serde_json::from_str(black_box(line)).unwrap();
            old_e2e_sum += usize::from(v.is_object());
        }
        let old_e2e = t0.elapsed();

        let t0 = Instant::now();
        let mut new_e2e_sum = 0usize;
        for i in 0..n_lines {
            let line = &lines[i % lines.len()];
            let _ = dispatch_line(black_box(line)).unwrap();
            let v: Value = serde_json::from_str(black_box(line)).unwrap();
            new_e2e_sum += usize::from(v.is_object());
        }
        let new_e2e = t0.elapsed();
        assert_eq!(old_e2e_sum, new_e2e_sum);
        // Structured JSON pages (nested objects, numbers, booleans, arrays — like `bots`/`history`).
        let mut structured = Vec::with_capacity(4);
        for (i, count) in [25usize, 50, 100, 200].into_iter().enumerate() {
            let rows: Vec<Value> = (0..count)
                .map(|k| {
                    json!({
                        "bot_id": k,
                        "name": format!("worker-{k:03}"),
                        "turn": k * 3 + 1,
                        "input_tokens": 12000 + k * 7,
                        "cached_tokens": 8000 + k * 5,
                        "active": k % 2 == 0,
                        "status": "idle",
                        "tags": ["alpha", "beta", "gamma"]
                    })
                })
                .collect();
            structured.push(json!({"id": (i as u64) + 100, "result": {"bots": rows}}).to_string());
        }
        let t0 = Instant::now();
        let mut old_s_ids = 0u64;
        for i in 0..n_lines {
            let line = &structured[i % structured.len()];
            if let Ok(OldEnvelope(Some(id))) = serde_json::from_str::<OldEnvelope>(black_box(line))
            {
                old_s_ids += id;
            }
        }
        let old_s_route = t0.elapsed();

        let t0 = Instant::now();
        let mut new_s_ids = 0u64;
        for i in 0..n_lines {
            let line = &structured[i % structured.len()];
            if let Some(Some(id)) = dispatch_line(black_box(line)) {
                new_s_ids += id;
            }
        }
        let new_s_route = t0.elapsed();
        assert_eq!(old_s_ids, new_s_ids);

        let t0 = Instant::now();
        let mut new_s_full = 0u64;
        for i in 0..n_lines {
            let line = &structured[i % structured.len()];
            if let Some(Some(id)) = route_line(black_box(line)) {
                new_s_full += id;
            }
        }
        let new_s_full_dur = t0.elapsed();
        assert_eq!(old_s_ids, new_s_full);

        println!(
            "[json_dispatch_replies 10k x 4-32KiB structured] old={:.2}ms new={:.2}ms (full_scan={:.2}ms) speedup={:.1}x",
            old_s_route.as_secs_f64() * 1e3,
            new_s_route.as_secs_f64() * 1e3,
            new_s_full_dur.as_secs_f64() * 1e3,
            old_s_route.as_secs_f64() / new_s_route.as_secs_f64()
        );
        println!(
            "[json_dispatch_mixed 10k x 4-32KiB] old={:.2}ms new={:.2}ms speedup={:.2}x",
            old_route.as_secs_f64() * 1e3,
            new_route.as_secs_f64() * 1e3,
            old_route.as_secs_f64() / new_route.as_secs_f64()
        );
        println!(
            "[json_dispatch_e2e_mixed 10k x 4-32KiB] old={:.2}ms new={:.2}ms speedup={:.2}x",
            old_e2e.as_secs_f64() * 1e3,
            new_e2e.as_secs_f64() * 1e3,
            old_e2e.as_secs_f64() / new_e2e.as_secs_f64()
        );

        // 2. Memory read & search across 200 synthetic memory files.
        let bench_home =
            std::env::temp_dir().join(format!("agent-client-perf-bench-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&bench_home);
        let mem_dir = bench_home.join(".agents/memory");
        std::fs::create_dir_all(&mem_dir).unwrap();
        for i in 0..200usize {
            let name = format!("fact-{i:03}");
            let body = if i % 10 == 0 {
                format!("synthetic needle release notes for item {i}\nsecond line\n")
            } else {
                format!(
                    "synthetic filler content for item {i}\n{}\n",
                    "word ".repeat(80)
                )
            };
            let content = format!(
                "---\nname: {name}\ndescription: Synthetic fact {i}\ntype: project\nsource: bench\nverified: 2026-12-01\n---\n\n{body}"
            );
            std::fs::write(mem_dir.join(format!("{name}.md")), content).unwrap();
        }
        // Baseline old memory read: flock + read .reads + parse + replace_mode (2x fsync).
        let read_iters = 200usize;
        let t0 = Instant::now();
        for i in 0..read_iters {
            let name = format!("fact-{:03}", i % 200);
            let _text = std::fs::read_to_string(mem_dir.join(format!("{name}.md"))).unwrap();
            let lock_file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(mem_dir.join(".lock"))
                .unwrap();
            lock_file.lock().unwrap();
            let mut map: serde_json::Map<String, Value> =
                std::fs::read_to_string(mem_dir.join(".reads"))
                    .ok()
                    .and_then(|t| serde_json::from_str(&t).ok())
                    .unwrap_or_default();
            let count = map
                .get(&name)
                .and_then(|v| v["count"].as_u64())
                .unwrap_or(0)
                + 1;
            map.insert(name, json!({"last": "2026-12-10", "count": count}));
            files::replace_mode(
                &mem_dir.join(".reads"),
                Value::Object(map).to_string().as_bytes(),
                0o600,
            )
            .unwrap();
        }
        let old_mem_read = t0.elapsed();

        let _ = std::fs::remove_file(mem_dir.join(".reads"));
        let t0 = Instant::now();
        for i in 0..read_iters {
            let name = format!("fact-{:03}", i % 200);
            let res = memory::call(
                &bench_home,
                &bench_home,
                &json!({"read": name, "user": true}),
            )
            .unwrap();
            black_box(res);
        }
        let new_mem_read = t0.elapsed();
        println!(
            "[memory_read 200 calls] old={:.2}ms ({:.2}us/op) new={:.2}ms ({:.2}us/op) speedup={:.2}x",
            old_mem_read.as_secs_f64() * 1e3,
            old_mem_read.as_secs_f64() * 1e6 / read_iters as f64,
            new_mem_read.as_secs_f64() * 1e3,
            new_mem_read.as_secs_f64() * 1e6 / read_iters as f64,
            old_mem_read.as_secs_f64() / new_mem_read.as_secs_f64()
        );

        // Baseline old memory search: 2x file reads per fact across 200 files.
        let search_iters = 50usize;
        let t0 = Instant::now();
        let mut old_hits = 0usize;
        for _ in 0..search_iters {
            let mut names = Vec::new();
            for entry in std::fs::read_dir(&mem_dir).unwrap() {
                let entry = entry.unwrap();
                let file = entry.file_name().to_string_lossy().into_owned();
                if file == "MEMORY.md"
                    || file.starts_with('.')
                    || !file.ends_with(".md")
                    || entry.path().is_dir()
                {
                    continue;
                }
                let f = std::fs::File::open(entry.path()).unwrap();
                let _ = f.metadata().unwrap().modified().unwrap();
                let mut text = String::new();
                std::io::Read::read_to_string(
                    &mut std::io::Read::take(f, 16 * 1024 + 1),
                    &mut text,
                )
                .unwrap();
                let _ = black_box(text.split_once("\n---\n"));
                names.push(file);
            }
            names.sort();
            for file in names {
                let text = std::fs::read_to_string(mem_dir.join(file)).unwrap();
                let lower = text.to_lowercase();
                if lower.contains("needle") && lower.contains("release") {
                    old_hits += 1;
                }
            }
        }
        let old_mem_search = t0.elapsed();

        let t0 = Instant::now();
        let mut new_hits = 0usize;
        for _ in 0..search_iters {
            let res = memory::call(
                &bench_home,
                &bench_home,
                &json!({"search": "needle release", "user": true}),
            )
            .unwrap();
            new_hits += res["found"].as_array().unwrap().len();
        }
        let new_mem_search = t0.elapsed();
        assert_eq!(old_hits, new_hits);
        println!(
            "[memory_search 50x200 files] old={:.2}ms ({:.2}ms/search) new={:.2}ms ({:.2}ms/search) speedup={:.2}x",
            old_mem_search.as_secs_f64() * 1e3,
            old_mem_search.as_secs_f64() * 1e3 / search_iters as f64,
            new_mem_search.as_secs_f64() * 1e3,
            new_mem_search.as_secs_f64() * 1e3 / search_iters as f64,
            old_mem_search.as_secs_f64() / new_mem_search.as_secs_f64()
        );
        let _ = std::fs::remove_dir_all(&bench_home);

        // 3. config::matches (old Vec<char> vs new zero-alloc).
        fn old_matches(pattern: &str, path: &str) -> bool {
            let pattern: Vec<char> = pattern.chars().map(|c| c.to_ascii_lowercase()).collect();
            let path: Vec<char> = path.chars().map(|c| c.to_ascii_lowercase()).collect();
            let (mut p, mut n) = (0, 0);
            let mut star: Option<(usize, usize)> = None;
            while n < path.len() {
                match pattern.get(p) {
                    Some('*') => {
                        star = Some((p, n));
                        p += 1;
                    }
                    Some(&c) if c == '?' || c == path[n] => {
                        p += 1;
                        n += 1;
                    }
                    _ => match star {
                        Some((at, end)) => {
                            star = Some((at, end + 1));
                            p = at + 1;
                            n = end + 1;
                        }
                        None => return false,
                    },
                }
            }
            pattern[p..].iter().all(|&c| c == '*')
        }

        let match_cases = [
            ("bedrock/*openai.*", "bedrock/us.openai.gpt-6.1-sol"),
            ("Anthropic/claude-*", "anthropic/claude-opus-5-5"),
            ("*SECRET*", "MY_APP_SECRET_KEY"),
            ("openrouter/openai/gpt-?-*", "openrouter/openai/gpt-6-luna"),
            ("work/*grok*", "work/us.xai.grok-4.7"),
            ("work/*grok*", "work/us.openai.gpt-6.1-sol"),
        ];
        let match_iters = 500_000usize;
        let t0 = Instant::now();
        let mut old_m = 0usize;
        for i in 0..match_iters {
            let (pat, path) = match_cases[i % match_cases.len()];
            old_m += usize::from(old_matches(black_box(pat), black_box(path)));
        }
        let old_match_dur = t0.elapsed();

        let t0 = Instant::now();
        let mut new_m = 0usize;
        for i in 0..match_iters {
            let (pat, path) = match_cases[i % match_cases.len()];
            new_m += usize::from(config::matches(black_box(pat), black_box(path)));
        }
        let new_match_dur = t0.elapsed();
        assert_eq!(old_m, new_m);
        println!(
            "[config::matches 500k calls] old={:.2}ms ({:.1}ns/op) new={:.2}ms ({:.1}ns/op) speedup={:.2}x",
            old_match_dur.as_secs_f64() * 1e3,
            old_match_dur.as_secs_f64() * 1e9 / match_iters as f64,
            new_match_dur.as_secs_f64() * 1e3,
            new_match_dur.as_secs_f64() * 1e9 / match_iters as f64,
            old_match_dur.as_secs_f64() / new_match_dur.as_secs_f64()
        );

        // 4. Policy::matching_words across 500 rules (linear scan vs IndexedPolicy).
        let mut prefix_rules = Vec::with_capacity(500);
        for i in 0..500usize {
            prefix_rules.push(rules::PrefixRule {
                pattern: vec![
                    rules::Word::One(format!("cmd-{i:03}")),
                    rules::Word::Any(vec!["run".into(), "check".into()]),
                ],
                decision: match i % 3 {
                    0 => rules::Decision::Allow,
                    1 => rules::Decision::Prompt,
                    _ => rules::Decision::Forbidden,
                },
                justification: None,
                source: None,
            });
        }
        let policy = rules::Policy {
            prefix_rules,
            host_executables: std::collections::BTreeMap::new(),
            invalid: None,
        };
        let indexed = policy.clone().into_indexed();
        let probes: Vec<Vec<String>> = [
            "cmd-000 run",
            "cmd-250 check",
            "cmd-499 run",
            "cmd-499 miss",
            "unknown arg",
            "timeout 60 cmd-400 run",
        ]
        .into_iter()
        .map(|s| s.split(' ').map(str::to_owned).collect())
        .collect();

        let rule_iters = 50_000usize;
        let t0 = Instant::now();
        let mut old_r = 0usize;
        for i in 0..rule_iters {
            let cmd = &probes[i % probes.len()];
            old_r += policy.matching(black_box(cmd)).len();
        }
        let old_rule_dur = t0.elapsed();

        let t0 = Instant::now();
        let mut new_r = 0usize;
        for i in 0..rule_iters {
            let cmd = &probes[i % probes.len()];
            new_r += indexed.matching(black_box(cmd)).len();
        }
        let new_rule_dur = t0.elapsed();
        assert_eq!(old_r, new_r);
        println!(
            "[Policy::matching 50k x 500 rules] old={:.2}ms ({:.0}ns/op) new={:.2}ms ({:.0}ns/op) speedup={:.2}x",
            old_rule_dur.as_secs_f64() * 1e3,
            old_rule_dur.as_secs_f64() * 1e9 / rule_iters as f64,
            new_rule_dur.as_secs_f64() * 1e3,
            new_rule_dur.as_secs_f64() * 1e9 / rule_iters as f64,
            old_rule_dur.as_secs_f64() / new_rule_dur.as_secs_f64()
        );
    }
}
