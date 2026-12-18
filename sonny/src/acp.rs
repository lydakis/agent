//! `sonny acp`: Sonny as an agent of the Agent Client Protocol, version 2
//! (`schema-v2.0.0-beta.4`), for T3 Code, which runs it as a provider
//! ("Local command"), a process for each thread. A thread in a folder is
//! that folder's lead, as `sonny` there finds or makes it, set up the same
//! way: its rules and skills, its tools, its permissions row, and the
//! lookout. Each task the lead starts opens as a thread through T3 Code's
//! tools, the lead thread's child while the person's prompt runs, and that
//! thread is the task's.
//!
//! Any other client, such as a bridge from a chat app, is served the same
//! way: it picks the lead behind a session with the Agent option, finds
//! the leads to reopen with `session/list`, and sees each task the lead
//! starts as the protocol's subagent of the lead's session.
//!
//! A prompt is answered once the daemon has taken it in, and the work it
//! starts ends with an idle `state_update`; the turns a bot takes on its
//! own, as when the lookout wakes a lead because a task finished, reach
//! the session between the person's prompts, as work the agent started.
use crate::{approvals, asks, lookout, plan, project, reactions, t3};
use agent_client::{Client, Events};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{Mutex as AsyncMutex, OnceCell, mpsc, oneshot};

pub const VERB: &str = "acp";

/// The protocol version Sonny speaks, the only one.
const VERSION: i64 = 2;

/// The most of a call's output a thread is shown.
const OUTPUT_BYTES: usize = 8 * 1024;

/// The longest the person's work waits for its tasks' threads to open.
const OPENING: std::time::Duration = std::time::Duration::from_secs(30);

/// The longest a thread's start waits for the providers to list models.
const LISTING: std::time::Duration = std::time::Duration::from_secs(5);

/// JSON-RPC's codes, and the protocol's, for what Sonny refuses.
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const FAILED: i64 = -32603;
const SESSION_NOT_FOUND: i64 = -32002;
const UNSUPPORTED_VERSION: i64 = -32022;
const REQUEST_CANCELLED: i64 = -32800;
/// Sonny's extension for reactions, both ways: a client reacts to one of
/// the bot's replies, and is told when the bot reacts.
const REACT: &str = "_sonny/react";

/// The model, effort and speed pickers' first choice: what the thread's
/// bot runs, or what Sonny gives a new lead.
const DEFAULT: &str = "default";

/// The option that picks the lead behind a thread.
const AGENT: &str = "agent";

/// `sonny acp [--store PATH] [--socket PATH]`.
pub fn run(args: &[String]) -> Result<(), String> {
    let (mut store, mut socket) = (None, None);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .cloned()
                .ok_or("usage: sonny acp [--store PATH] [--socket PATH]")
        };
        match arg.as_str() {
            "--store" => store = Some(PathBuf::from(value()?)),
            "--socket" => socket = Some(PathBuf::from(value()?)),
            _ => return Err("usage: sonny acp [--store PATH] [--socket PATH]".into()),
        }
    }
    let (store, socket) = crate::daemon_paths(store, socket)?;
    let t3 = t3::T3::from_env();
    for name in t3::T3::VARS {
        // SAFETY: nothing else runs yet: no thread is started before this.
        unsafe { std::env::remove_var(name) };
    }
    let agent = Agent::new(store, socket, t3);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?
        .block_on(agent.serve())
}

/// Bound the burst behind a slow pipe. A queue of full-size tool output
/// excerpts holds 1 MiB of excerpt text. Other messages vary in size.
const PENDING_OUTPUT: usize = (1 << 20) / OUTPUT_BYTES;

/// Keep only live text in pieces until the writer drains the queue. Replayed
/// messages, requests, replies and every other update are hard boundaries.
#[derive(Debug)]
enum Frame {
    Json(Value),
    Delta {
        session: String,
        message: String,
        kind: &'static str,
        text: String,
    },
}

impl From<Value> for Frame {
    fn from(value: Value) -> Self {
        Self::Json(value)
    }
}

impl Frame {
    fn session(&self) -> Option<&str> {
        match self {
            Self::Json(value) => value["params"]["sessionId"].as_str(),
            Self::Delta { session, .. } => Some(session),
        }
    }

    /// Message ids include the turn and part. Joining up to 8 KiB limits
    /// even fully escaped text to 48 KiB of JSON. Never split a single delta.
    fn append(&mut self, next: &Self) -> bool {
        const JOIN_BYTES: usize = 8 * 1024;
        if let Self::Delta {
            session,
            message,
            kind,
            text,
        } = self
            && let Self::Delta {
                session: s,
                message: m,
                kind: k,
                text: more,
            } = next
            && session == s
            && message == m
            && kind == k
            && text.len() + more.len() <= JOIN_BYTES
        {
            text.push_str(more);
            return true;
        }
        false
    }

    fn into_json(self) -> Value {
        match self {
            Self::Json(value) => value,
            Self::Delta {
                session,
                message,
                kind,
                text,
            } => json!({
                "jsonrpc": "2.0", "method": "session/update",
                "params": {"sessionId": session, "update": {
                    "sessionUpdate": kind, "messageId": message,
                    "content": {"type": "text", "text": text}
                }}
            }),
        }
    }

    fn write(self, out: &mut impl Write) -> std::io::Result<()> {
        serde_json::to_writer(&mut *out, &self.into_json()).map_err(std::io::Error::other)?;
        out.write_all(b"\n")
    }
}

/// The only thread that writes JSON-RPC output. Flush whenever the queue
/// drains so a single interactive delta doesn't wait for another message.
struct Writer {
    tx: Mutex<Option<mpsc::Sender<Frame>>>,
    thread: Mutex<Option<std::thread::JoinHandle<std::io::Result<()>>>>,
}

impl Writer {
    fn to_writer<W: Write + Send + 'static>(out: W) -> Self {
        let (tx, rx) = mpsc::channel(PENDING_OUTPUT);
        let thread = std::thread::spawn(move || write_loop(rx, out));
        Self {
            tx: Mutex::new(Some(tx)),
            thread: Mutex::new(Some(thread)),
        }
    }

    fn send(&self, message: impl Into<Frame>) {
        use mpsc::error::TrySendError;
        let Some(tx) = self.tx.lock().unwrap().clone() else {
            return;
        };
        if let Err(TrySendError::Full(message)) = tx.try_send(message.into()) {
            // Only the producer waits. Hand its runtime work to another
            // worker first, without holding the sender lock or spawning
            // an unbounded queue of tasks. A disconnect means the writer
            // failed, reported by finish.
            let _ = tokio::task::block_in_place(|| tx.blocking_send(message));
        }
    }

    fn finish(&self) -> std::io::Result<()> {
        self.tx.lock().unwrap().take();
        if let Some(thread) = self.thread.lock().unwrap().take() {
            thread
                .join()
                .map_err(|_| std::io::Error::other("ACP writer panicked"))??;
        }
        Ok(())
    }
}

fn write_loop<W: Write>(mut rx: mpsc::Receiver<Frame>, out: W) -> std::io::Result<()> {
    let mut out = std::io::BufWriter::with_capacity(64 * 1024, out);
    while let Some(first) = rx.blocking_recv() {
        // A quiet pipe gets its first frame immediately. Only join work
        // already queued behind it, never wait for a second piece of text.
        first.write(&mut out)?;
        out.flush()?;
        while let Ok(mut frame) = rx.try_recv() {
            // Flush regularly even when producers keep the queue full.
            for _ in 1..PENDING_OUTPUT {
                let Ok(next) = rx.try_recv() else { break };
                if !frame.append(&next) {
                    frame.write(&mut out)?;
                    frame = next;
                }
            }
            frame.write(&mut out)?;
            out.flush()?;
        }
    }
    Ok(())
}

/// The client's side of the line: what Sonny writes, and the answers to
/// what it asked.
struct Out {
    #[cfg(not(test))]
    writer: Writer,
    #[cfg(test)]
    writer: Option<Writer>,
    next: AtomicI64,
    waiting: Mutex<HashMap<i64, oneshot::Sender<Value>>>,
    /// Sessions whose history is being replayed, with what else was sent
    /// for them meanwhile: it waits until the replay is over, as the
    /// protocol has it, requests too.
    held: Mutex<HashMap<String, VecDeque<Frame>>>,
    /// What a test's agent wrote, in order, in place of stdout.
    #[cfg(test)]
    written: Mutex<Vec<Value>>,
}

impl Default for Out {
    fn default() -> Self {
        Self {
            #[cfg(not(test))]
            writer: Writer::to_writer(std::io::stdout()),
            #[cfg(test)]
            writer: None,
            next: AtomicI64::new(0),
            waiting: Mutex::new(HashMap::new()),
            held: Mutex::new(HashMap::new()),
            #[cfg(test)]
            written: Mutex::new(Vec::new()),
        }
    }
}

impl Out {
    /// Send `message`, or keep it while its session's history replays.
    /// A task's session is kept with its lead's, in the order sent, so a
    /// subagent is announced before anything comes under its id.
    fn send(&self, message: impl Into<Frame>) {
        let message = message.into();
        if let Some(session) = message.session()
            && let Ok(mut held) = self.held.lock()
            && let Some(kept) = (held.iter_mut())
                .find(|(lead, _)| {
                    session == lead.as_str()
                        || (session.strip_prefix(lead.as_str())).is_some_and(|r| r.starts_with('/'))
                })
                .map(|(_, kept)| kept)
        {
            if !kept.back_mut().is_some_and(|last| last.append(&message)) {
                kept.push_back(message);
            }
            return;
        }
        self.write(message);
    }

    fn write(&self, message: impl Into<Frame>) {
        #[cfg(test)]
        {
            if let Some(writer) = &self.writer {
                writer.send(message);
            } else if let Ok(mut written) = self.written.lock() {
                written.push(message.into().into_json());
            }
        }
        #[cfg(not(test))]
        self.writer.send(message);
    }

    async fn finish(self: &Arc<Self>) -> Result<(), String> {
        #[cfg(not(test))]
        {
            let out = Arc::clone(self);
            tokio::task::spawn_blocking(move || out.writer.finish())
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn answer(&self, id: &Value, result: Value) {
        self.write(json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    fn fail(&self, id: &Value, code: i64, message: &str, data: Option<Value>) {
        let mut error = json!({"code": code, "message": message});
        if let Some(data) = data {
            error["data"] = data;
        }
        self.write(json!({"jsonrpc": "2.0", "id": id, "error": error}));
    }

    fn update(&self, session: &str, update: Value) {
        self.send(json!({"jsonrpc": "2.0", "method": "session/update",
            "params": {"sessionId": session, "update": update}}));
    }

    /// Hold what is sent for `session` from now until [`Out::release`].
    fn hold(&self, session: &str) {
        if let Ok(mut held) = self.held.lock() {
            held.insert(session.to_owned(), VecDeque::new());
        }
    }

    /// A replayed update of a held session, sent ahead of what is held.
    fn replayed(&self, session: &str, update: Value) {
        self.write(json!({"jsonrpc": "2.0", "method": "session/update",
            "params": {"sessionId": session, "update": update}}));
    }

    /// Send what was held for `session`, in order, and stop holding: while
    /// it goes, nothing else for the session overtakes it.
    async fn release(&self, session: &str) {
        #[cfg(not(test))]
        let Some(tx) = self.writer.tx.lock().unwrap().clone() else {
            return;
        };
        loop {
            // Leave each request available to withdraw until there is
            // room to send it. Never wait on the pipe under the lock.
            #[cfg(not(test))]
            let Ok(slot) = tx.reserve().await else {
                return;
            };
            let mut held = self.held.lock().unwrap();
            let Some(message) = held.get_mut(session).and_then(VecDeque::pop_front) else {
                held.remove(session);
                return;
            };
            #[cfg(not(test))]
            slot.send(message);
            #[cfg(test)]
            self.write(message);
        }
    }

    /// Whether request `id` still waits on the client's answer.
    fn waits(&self, id: i64) -> bool {
        self.waiting.lock().is_ok_and(|w| w.contains_key(&id))
    }

    /// An id for a request to the client, and where its answer comes.
    fn reserve(&self) -> (i64, oneshot::Receiver<Value>) {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        if let Ok(mut waiting) = self.waiting.lock() {
            waiting.insert(id, tx);
        }
        (id, rx)
    }

    fn request(&self, id: i64, method: &str, params: Value) {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
    }

    /// Take back request `id`: the client is told to dismiss it, and
    /// whatever waits on its answer gets none.
    fn withdraw(&self, id: i64) {
        let waiting = self.waiting.lock().ok().and_then(|mut w| w.remove(&id));
        drop(waiting);
        // One still held was never sent: it is dropped, not taken back.
        if let Ok(mut held) = self.held.lock() {
            for kept in held.values_mut() {
                let unsent = |frame: &Frame| matches!(frame, Frame::Json(m) if m["id"] == id && m.get("method").is_some());
                if let Some(at) = kept.iter().position(unsent) {
                    kept.remove(at);
                    return;
                }
            }
        }
        self.write(json!({"jsonrpc": "2.0", "method": "$/cancel_request",
            "params": {"requestId": id}}));
    }

    /// The client's answer to what [`Out::asking`] asked.
    async fn answer_to(asked: oneshot::Receiver<Value>) -> Option<Value> {
        asked.await.ok()?.get("result").cloned()
    }

    fn answered(&self, message: Value) {
        let Some(id) = message["id"].as_i64() else {
            return;
        };
        let waiting = self.waiting.lock().ok().and_then(|mut w| w.remove(&id));
        if let Some(tx) = waiting {
            let _ = tx.send(message);
        }
    }
}

struct Agent {
    out: Arc<Out>,
    options: crate::Options,
    t3: Option<t3::T3>,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    /// The daemon, reached once, with Sonny's skills installed first. A
    /// failure is not kept: the next thread tries again, so a daemon
    /// restarted under a running T3 is reached without restarting T3.
    ready: OnceCell<()>,
    /// The models the providers list, and the daemon's providers.
    offer: Mutex<Offer>,
    /// Whether the client said `initialize`, which comes first.
    initialized: AtomicBool,
    /// Whether the client fills in forms (`elicitation/create`), which
    /// put the lead's questions to the person.
    forms: AtomicBool,
}

impl Agent {
    /// Sonny's agent for the daemon at `store` and `socket`, run by T3
    /// Code when `t3` reaches it.
    fn new(store: PathBuf, socket: PathBuf, t3: Option<t3::T3>) -> Arc<Self> {
        let options = crate::Options {
            store,
            socket,
            bot: None,
            new: false,
            model: None,
            workspace: None,
            layout: false,
            rex_host: None,
            sound: false,
            side: None,
            embedded: false,
            window_place: None,
            lead: project::Pick::Last,
            send: None,
            draft: None,
            reopened: false,
            updated_from: None,
            land: false,
            land_ask: None,
            turn: None,
            before: None,
            by_setting: false,
        };
        Arc::new(Agent {
            out: Arc::new(Out::default()),
            options,
            t3,
            sessions: Mutex::new(HashMap::new()),
            ready: OnceCell::new(),
            offer: Mutex::new(Offer::default()),
            initialized: AtomicBool::new(false),
            forms: AtomicBool::new(false),
        })
    }

    async fn serve(self: Arc<Self>) -> Result<(), String> {
        let (tx, mut lines) = tokio::sync::mpsc::unbounded_channel::<String>();
        // Stdin is read on a thread of its own: tokio's stdin is too.
        std::thread::spawn(move || {
            for line in std::io::stdin().lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        while let Some(line) = lines.recv().await {
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                if !line.trim().is_empty() {
                    self.out.send(json!({"jsonrpc": "2.0", "id": null,
                        "error": {"code": -32700, "message": "not JSON"}}));
                }
                continue;
            };
            match (message.get("method"), message.get("id")) {
                (Some(_), Some(_)) => {
                    let agent = self.clone();
                    tokio::spawn(async move { agent.request(message).await });
                }
                (Some(_), None) => self.notified(&message).await,
                (None, Some(_)) => self.out.answered(message),
                (None, None) => {}
            }
        }
        self.out.finish().await
    }

    async fn request(self: Arc<Self>, message: Value) {
        let id = &message["id"];
        let params = &message["params"];
        let method = message["method"].as_str().unwrap_or("");
        let answered = match method {
            "initialize" => self.initialize(params),
            _ if !self.initialized.load(Ordering::Relaxed) => {
                Err((INVALID_REQUEST, "initialize comes first".into()))
            }
            "session/new" => self.open(params, None).await,
            "session/resume" => match params["sessionId"].as_str() {
                Some(session) => self.open(params, Some(session)).await,
                None => Err((INVALID_PARAMS, "sessionId is missing".into())),
            },
            "session/prompt" => match self.session(params) {
                Ok(session) => session.prompt(&self, params).await,
                Err(error) => Err(error),
            },
            "session/list" => self.listed(params).await,
            REACT => match self.session(params) {
                Ok(session) => session.react(params).await,
                Err(error) => Err(error),
            },
            "session/set_config_option" => match self.session(params) {
                Ok(session) => session.set_option(&self, params).await,
                Err(error) => Err(error),
            },
            "session/close" => self.close(params),
            other => Err((
                METHOD_NOT_FOUND,
                format!("{other} is not a method Sonny has"),
            )),
        };
        match answered {
            Ok(result) => self.out.answer(id, result),
            Err((code, message)) => {
                // The data each of these codes carries, from what was asked.
                let data = match code {
                    SESSION_NOT_FOUND => Some(json!({"sessionId": params["sessionId"]})),
                    UNSUPPORTED_VERSION => Some(json!({"requested": params["protocolVersion"],
                        "supported": [VERSION]})),
                    _ => None,
                };
                self.out.fail(id, code, &message, data)
            }
        }
    }

    async fn notified(&self, message: &Value) {
        // A subagent's session is cancelled as any other: it says it may be.
        if message["method"] == "session/cancel"
            && let Some(session) = self.find(&message["params"])
        {
            session.cancel(&self.out).await;
        }
    }

    fn find(&self, params: &Value) -> Option<Arc<Session>> {
        let id = params["sessionId"].as_str()?;
        self.sessions.lock().ok()?.get(id).cloned()
    }

    /// The session a request names, which the client may ask things of: a
    /// subagent's it only watches and may cancel.
    fn session(&self, params: &Value) -> Result<Arc<Session>, (i64, String)> {
        let session = self
            .find(params)
            .ok_or((SESSION_NOT_FOUND, "no such session".to_owned()))?;
        if session.parent.is_some() {
            return Err((
                INVALID_PARAMS,
                "a task's session is its lead's subagent: it takes only session/cancel".into(),
            ));
        }
        Ok(session)
    }

    /// The protocol's handshake: version 2 or none.
    fn initialize(&self, params: &Value) -> Reply {
        let asked = params["protocolVersion"]
            .as_i64()
            .filter(|version| (0..=65535).contains(version))
            .ok_or((
                INVALID_PARAMS,
                "protocolVersion must be a whole number from 0 to 65535".to_owned(),
            ))?;
        if asked < VERSION {
            return Err((UNSUPPORTED_VERSION, "Unsupported protocol version".into()));
        }
        let forms = !params["capabilities"]["elicitation"]["form"].is_null();
        self.forms.store(forms, Ordering::Relaxed);
        self.initialized.store(true, Ordering::Relaxed);
        // The `mcpServers` a client gives a session are not used, so no
        // transport is offered; T3 Code gives its own anyway, which Sonny
        // reaches through the endpoint it names in the environment.
        Ok(json!({
            "protocolVersion": VERSION,
            "info": {"name": "sonny", "title": "Sonny", "version": env!("CARGO_PKG_VERSION")},
            "capabilities": {"session": {"prompt": {"image": {}, "embeddedContext": {}}}},
            "authMethods": []
        }))
    }

    /// Stop following a task's session, which its lead's no longer lists.
    fn forget(&self, child: &str) {
        let removed = self.sessions.lock().ok().and_then(|mut s| s.remove(child));
        let Some(removed) = removed else { return };
        if let Some((parent, _)) = &removed.parent
            && let Some(parent) = self
                .sessions
                .lock()
                .ok()
                .and_then(|s| s.get(parent).cloned())
            && let Ok(mut children) = parent.children.lock()
        {
            children.remove(child);
        }
        removed.stop(&self.out);
    }

    /// `session/close`: Sonny stops following the session's bot, and its
    /// subagents', and withdraws what it asked there. The bots work on, as
    /// when a window of Sonny's closes. One unknown is closed already.
    fn close(&self, params: &Value) -> Reply {
        let id = params["sessionId"]
            .as_str()
            .ok_or((INVALID_PARAMS, "sessionId is missing".to_owned()))?;
        let Ok(mut sessions) = self.sessions.lock() else {
            return Ok(json!({}));
        };
        match sessions.get(id) {
            None => return Ok(json!({})),
            Some(session) if session.parent.is_some() => {
                return Err((
                    INVALID_PARAMS,
                    "a task's session closes with its lead's".into(),
                ));
            }
            Some(_) => {}
        }
        let closed: Vec<Arc<Session>> = sessions
            .values()
            .filter(|session| {
                session.id == id || session.parent.as_ref().is_some_and(|(p, _)| p == id)
            })
            .cloned()
            .collect();
        for session in &closed {
            sessions.remove(&session.id);
        }
        drop(sessions);
        for session in closed {
            session.stop(&self.out);
        }
        Ok(json!({}))
    }

    /// A thread's options: its model, picked from what the providers list
    /// as `/model` lists it, with the model list's notes and the models
    /// only it names, its effort and its speed. Sonny's own choice is first
    /// in each. A bot's thread offers only its family's models, since a bot
    /// changes model only within it, and its family's efforts; `bound` is
    /// the model the bot runs and the daemon's providers. `tiers` are the
    /// speeds faster than standard the picked model serves, or every one
    /// before there is a bot.
    fn options(
        &self,
        model: &str,
        effort: &str,
        speed: &str,
        tiers: Option<Vec<String>>,
        bound: Option<(&str, &Value)>,
    ) -> Value {
        let offer = self
            .offer
            .lock()
            .map(|offer| offer.clone())
            .unwrap_or_default();
        let providers = bound.map_or(&offer.providers, |(_, providers)| providers);
        let mut models = vec![json!({"value": DEFAULT, "name": "Default",
            "description": "The model the lead or task runs, or the one Sonny gives a new lead"})];
        for listed in offer.models {
            if let Some((current, _)) = bound
                && family(providers, &listed.id) != family(providers, current)
            {
                continue;
            }
            models.push(choice(
                &listed.id,
                listed.name.as_deref(),
                listed.note.as_deref(),
            ));
        }
        if !models.iter().any(|choice| choice["value"] == model) {
            models.push(choice(model, None, None));
        }
        // A bot's family's efforts; before there is one, the picked
        // model's, or every family's.
        let of = bound
            .map(|(current, _)| current)
            .or(Some(model).filter(|model| *model != DEFAULT));
        let mut efforts = vec![json!({"value": DEFAULT, "name": "Default",
            "description": "The effort the lead or task runs at, or the one Sonny gives a new lead"})];
        for level in levels(providers, of) {
            efforts.push(json!({"value": level, "name": level}));
        }
        if !efforts.iter().any(|choice| choice["value"] == effort) {
            efforts.push(json!({"value": effort, "name": effort}));
        }
        let mut speeds = vec![json!({"value": DEFAULT, "name": "Default",
            "description": "The speed the lead or task runs at, or the one Sonny gives a new lead"})];
        let tiers = tiers.unwrap_or_else(|| {
            (agent_client::config::SPEEDS.iter())
                .filter(|tier| **tier != "standard")
                .map(|tier| (*tier).to_owned())
                .collect()
        });
        for tier in std::iter::once("standard").chain(tiers.iter().map(String::as_str)) {
            speeds.push(json!({"value": tier, "name": tier}));
        }
        if !speeds.iter().any(|choice| choice["value"] == speed) {
            speeds.push(json!({"value": speed, "name": speed}));
        }
        json!([{"configId": "model", "name": "Model", "category": "model",
            "type": "select", "currentValue": model, "options": models},
        {"configId": "effort", "name": "Effort", "category": "thought_level",
            "type": "select", "currentValue": effort, "options": efforts},
        {"configId": "speed", "name": "Speed", "category": "speed",
            "type": "select", "currentValue": speed, "options": speeds}])
    }

    /// What the providers list now, as `/model` asks them, with what
    /// the model list says of them and the models only it names. A
    /// listing that does not come in time leaves the file's.
    async fn list(&self, client: Option<&Client>) {
        let path = agent_client::models::path();
        let file = path
            .as_deref()
            .and_then(|path| agent_client::models::read(path).ok())
            .unwrap_or_default();
        let hidden = path
            .as_deref()
            .map(agent_client::models::hidden)
            .unwrap_or_default();
        let mut offer = Offer::default();
        if let Some(client) = client {
            offer.providers = client.providers().clone();
            let listing =
                tokio::time::timeout(LISTING, client.request("provider_models", json!({}))).await;
            if let Ok(Ok(listing)) = listing
                && let Some(providers) = listing["providers"].as_object()
            {
                let mut names: Vec<&String> = providers.keys().collect();
                names.sort();
                for name in names {
                    for model in providers[name]["models"].as_array().into_iter().flatten() {
                        if let Some(id) = model["id"].as_str()
                            && !hidden.contains(&format!("{name}/{id}"))
                        {
                            offer.models.push(Listed {
                                id: format!("{name}/{id}"),
                                name: model["name"].as_str().map(str::to_owned),
                                note: None,
                            });
                        }
                    }
                }
            }
        }
        for model in file {
            match offer.models.iter_mut().find(|listed| listed.id == model.id) {
                Some(listed) => listed.note = model.note,
                None => offer.models.push(Listed {
                    id: model.id,
                    name: None,
                    note: model.note,
                }),
            }
        }
        if let Ok(mut kept) = self.offer.lock() {
            *kept = offer;
        }
    }

    /// The daemon, started as `sonny` starts it, with Sonny's skills
    /// installed before any lead is made, so its instructions list them.
    async fn ready(&self) -> Result<(), String> {
        self.ready
            .get_or_try_init(|| async {
                crate::skills::install_own();
                crate::trigger::at_start();
                crate::connect(&self.options, crate::Asking::AtStart)
                    .await
                    .map(drop)
            })
            .await
            .map(drop)
    }

    /// A thread starts (`session/new`) or comes back (`session/resume`).
    /// A new one is not a bot yet: its first prompt says whether it is a
    /// task's thread or its folder's lead. One that comes back is the bot
    /// it was, its history replayed first when the client asks, then where
    /// it stands now.
    async fn open(self: &Arc<Self>, params: &Value, resumed: Option<&str>) -> Reply {
        let cwd = params["cwd"]
            .as_str()
            .map(PathBuf::from)
            .filter(|cwd| cwd.is_absolute())
            .ok_or((INVALID_PARAMS, "cwd must be an absolute path".to_owned()))?;
        // Only from the start: Sonny keeps no other cursor.
        let replay = match &params["replayFrom"] {
            Value::Null => false,
            from if resumed.is_some() && from["type"] == "start" => true,
            _ if resumed.is_none() => false,
            _ => return Err((INVALID_PARAMS, "Sonny replays from the start only".into())),
        };
        // A listed id names a lead; a task shows as its lead's subagent.
        let listed = resumed.and_then(listed_bot);
        if let Some(pinned) = &listed
            && !project::is_lead(&pinned.bot)
        {
            return Err((
                INVALID_PARAMS,
                format!("{} is a task: it shows as its lead's subagent", pinned.bot),
            ));
        }
        if let Some(id) = resumed
            && (self.sessions.lock().ok())
                .is_some_and(|s| s.get(id).is_some_and(|s| s.parent.is_some()))
        {
            return Err((INVALID_PARAMS, "a task's session is not resumed".into()));
        }
        self.ready().await.map_err(|e| (FAILED, e))?;
        // One connection for what the thread's pickers list.
        let lister = Client::connect(&self.options.socket).await.ok();
        let lister = lister.as_ref().map(|(client, _)| client.as_ref());
        self.list(lister).await;
        let leads = match lister {
            Some(client) if self.t3.is_none() => folder_leads(client, &cwd).await,
            _ => Vec::new(),
        };
        if let Some(client) = lister {
            client.close().await;
        }
        let id = match resumed {
            Some(id) => id.to_owned(),
            None => crate::unique("sonny"),
        };
        let session = Arc::new(Session {
            id: id.clone(),
            cwd,
            parent: None,
            state: AsyncMutex::new(State {
                leads,
                replaying: replay,
                ..State::default()
            }),
            follower: Mutex::new(None),
            switching: AsyncMutex::new(()),
            children: Mutex::new(BTreeMap::new()),
        });
        // What the session's bot does is held while its history replays.
        if resumed.is_some() {
            self.out.hold(&id);
        }
        // Open before it follows its bot; one it replaces stops following.
        let replaced = self
            .sessions
            .lock()
            .ok()
            .and_then(|mut sessions| sessions.insert(id.clone(), session.clone()));
        if let Some(old) = replaced {
            old.drop_children(self);
            old.stop(&self.out);
        }
        // A thread comes back as the bot it was, or not at all.
        let bound = match resumed {
            // A listed id names its lead itself, whatever the session was
            // moved to since.
            Some(id) => match listed.or_else(|| t3::recall(id)) {
                Some(pinned) => session.bind(self, Some(pinned), &project::Pick::Last).await,
                None => Err(format!("Sonny does not know thread {id}")),
            },
            None => Ok(()),
        };
        if let Err(error) = bound {
            if let Ok(mut sessions) = self.sessions.lock() {
                sessions.remove(&id);
            }
            self.out.release(&id).await;
            return Err((FAILED, error));
        }
        if resumed.is_some() {
            if replay {
                if let Err(error) = session.replay(&self.out).await {
                    if let Ok(mut sessions) = self.sessions.lock() {
                        sessions.remove(&id);
                    }
                    session.drop_children(self);
                    session.stop(&self.out);
                    self.out.release(&id).await;
                    return Err((FAILED, format!("its history could not be read: {error}")));
                }
                self.out
                    .replayed(&id, json!({"sessionUpdate": "replay_complete"}));
            }
            self.out.release(&id).await;
            session.current(self).await;
        }
        let options = session.options(self).await;
        Ok(match resumed {
            Some(_) => json!({"configOptions": options}),
            None => json!({"sessionId": id, "configOptions": options}),
        })
    }

    /// `session/list`: the leads Sonny can open a session on, the one
    /// folder's when the client names a `cwd`, else every project's, a
    /// page at a time. Each is listed by an id `session/resume` takes,
    /// which names the bot and its identity, so one removed and made again
    /// under its name is not the one reopened. Tasks are their leads'
    /// subagents, not sessions of their own.
    async fn listed(&self, params: &Value) -> Reply {
        self.ready().await.map_err(|e| (FAILED, e))?;
        let (client, _events) = Client::connect(&self.options.socket)
            .await
            .map_err(|e| (FAILED, e.to_string()))?;
        let cwd = params["cwd"].as_str().map(PathBuf::from);
        let listing = match &cwd {
            Some(cwd) if !cwd.is_absolute() => {
                Err((INVALID_PARAMS, "cwd must be an absolute path".to_owned()))
            }
            Some(cwd) => match project::folder_project(cwd) {
                Ok((project, dir)) => project::leads(&client, &project, &dir)
                    .await
                    .map(|leads| (leads, None))
                    .map_err(|e| (FAILED, e)),
                // A folder no lead can work in has none.
                Err(_) => Ok((Vec::new(), None)),
            },
            None => project::every_lead(&client, params["cursor"].as_str())
                .await
                .map_err(|e| (FAILED, e)),
        };
        let store = client.store().map(str::to_owned);
        client.close().await;
        let (bots, next) = listing?;
        let sessions: Vec<Value> = bots
            .iter()
            .filter_map(|bot| {
                let (name, bot_id) = (bot["name"].as_str()?, bot["bot_id"].as_i64()?);
                Some(
                    json!({"sessionId": lead_session(name, bot_id, store.as_deref()),
                    "cwd": bot["workspace"], "title": name}),
                )
            })
            .collect();
        let mut listed = json!({"sessions": sessions});
        if let Some(next) = next {
            listed["nextCursor"] = json!(next);
        }
        Ok(listed)
    }
}

/// The agent picker: the folder's leads, after `default`, the lead the
/// thread's first prompt opens as `sonny` opens one there. `current` is
/// the thread's bot, or the lead picked for it, which is listed whatever
/// folder it works in.
fn agent_option(leads: &[String], current: &str) -> Value {
    let mut choices = vec![json!({"value": DEFAULT, "name": "Default",
        "description": "A new lead named after your first words, or the folder's first lead when it has none"})];
    for lead in leads {
        choices.push(json!({"value": lead, "name": lead}));
    }
    if current != DEFAULT && !leads.iter().any(|lead| lead == current) {
        choices.push(json!({"value": current, "name": current}));
    }
    json!({"configId": AGENT, "name": "Agent",
        "description": "The lead behind this thread", "type": "select",
        "currentValue": current, "options": choices})
}

/// Who a client says sent a prompt or chose for a call, by its
/// `_meta.person`: a name as the daemon takes a prompt's `person`, 1 to
/// 128 of `A-Z a-z 0-9 . _ -`. The daemon shows the model who wrote it,
/// and none of it is the daemon's own person's consent.
fn person(params: &Value) -> Result<Option<&str>, String> {
    match &params["_meta"]["person"] {
        Value::Null => Ok(None),
        Value::String(name)
            if (1..=128).contains(&name.len())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)) =>
        {
            Ok(Some(name))
        }
        _ => Err("_meta.person must be 1 to 128 of A-Z a-z 0-9 . _ -".into()),
    }
}

/// The id `session/list` gives a lead or a task: its name, its identity,
/// and the lineage of the store it is in, since identities are a store's
/// own.
fn lead_session(bot: &str, bot_id: i64, store: Option<&str>) -> String {
    match store {
        Some(store) => format!("{bot}#{bot_id}@{store}"),
        None => format!("{bot}#{bot_id}"),
    }
}

/// The bot a listed session id names, as `session/resume` reopens it:
/// that bot of that store, or none. A lead's, or one `a_task` takes.
fn listed_bot(session: &str) -> Option<t3::Pinned> {
    let (listed, store) = match session.rsplit_once('@') {
        Some((listed, store)) => (listed, Some(store.to_owned())),
        None => (session, None),
    };
    let (bot, bot_id) = listed.rsplit_once('#')?;
    (!bot.is_empty()).then_some(())?;
    Some(t3::Pinned {
        bot: bot.to_owned(),
        bot_id: Some(bot_id.parse().ok()?),
        store,
    })
}

/// Whether `record`, a bot as `bots` or `inspect` gives it, is a task a
/// lead started.
fn task(record: &Value) -> bool {
    let (name, maker) = (record["name"].as_str(), record["created_by"].as_str());
    name.is_some_and(|name| !project::is_lead(name))
        && maker.is_some_and(project::is_lead)
        && crate::side_copy(record).is_none()
}

/// The tasks the lead `lead_id` started, every one, by name.
async fn tasks_of(client: &Client, lead_id: i64) -> Result<Vec<Value>, String> {
    let mut found = Vec::new();
    let mut after = Value::Null;
    loop {
        let page = client
            .request(
                "bots",
                json!({"created_by_id": lead_id, "limit": 256, "after": after}),
            )
            .await
            .map_err(|e| e.to_string())?;
        found.extend(
            (page["bots"].as_array().into_iter().flatten())
                .filter(|bot| task(bot))
                .cloned(),
        );
        after = page["next_after"].clone();
        if after.is_null() {
            return Ok(found);
        }
    }
}

/// The bot a lead's `start_task` call names, as `start_task` names it.
fn task_bot(project: &str, arguments: &Value) -> Option<String> {
    let short = arguments["name"].as_str()?.trim();
    Some(match short.strip_prefix(&format!("{project}.")) {
        Some(_) => short.to_owned(),
        None => format!("{project}.{short}"),
    })
}

/// The leads working in the folder `cwd` reaches, by name, first one
/// first: what the agent picker offers.
async fn folder_leads(client: &Client, cwd: &Path) -> Vec<String> {
    let Ok((project, dir)) = project::folder_project(cwd) else {
        return Vec::new();
    };
    (project::leads(client, &project, &dir)
        .await
        .unwrap_or_default())
    .iter()
    .filter_map(|lead| lead["name"].as_str().map(str::to_owned))
    .collect()
}

type Reply = Result<Value, (i64, String)>;

/// A thread: the bot it is, once its first prompt says, and where its
/// work stands.
struct Session {
    id: String,
    cwd: PathBuf,
    /// For a task's session, the lead's whose subagent it is, by session
    /// and by bot.
    parent: Option<(String, String)>,
    state: AsyncMutex<State>,
    /// What follows its bot, stopped when the thread closes.
    follower: Mutex<Option<tokio::task::AbortHandle>>,
    /// Held while the bot's model changes: one change at a time.
    switching: AsyncMutex<()>,
    /// The subagents of a lead's session, by session, each with the state
    /// it last reported.
    children: Mutex<BTreeMap<String, Value>>,
}

impl Session {
    /// Stop following the bot, and take back what was asked for it.
    fn stop(self: &Arc<Self>, out: &Arc<Out>) {
        if let Some(follower) = self.follower.lock().ok().and_then(|mut f| f.take()) {
            follower.abort();
        }
        let withdraw = |state: &mut State| {
            state.stopped = true;
            for (request, _) in state.asking.drain() {
                out.withdraw(request);
            }
            for form in state
                .forms
                .drain()
                .map(|(form, _)| form)
                .filter(|form| out.waits(*form))
            {
                out.withdraw(form);
            }
        };
        match self.state.try_lock() {
            Ok(mut state) => withdraw(&mut state),
            // The follower holds it until its abort lands: what it asked
            // is taken back once it lets go.
            Err(_) => {
                if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                    let (session, out) = (self.clone(), out.clone());
                    runtime.spawn(async move {
                        let mut state = session.state.lock().await;
                        state.stopped = true;
                        for (request, _) in state.asking.drain() {
                            out.withdraw(request);
                        }
                        for form in state
                            .forms
                            .drain()
                            .map(|(form, _)| form)
                            .filter(|form| out.waits(*form))
                        {
                            out.withdraw(form);
                        }
                    });
                }
            }
        }
    }
}

/// A choice put to the person and not made yet: the call it is about, by
/// turn and id, and the turn it holds up, none once a message lifted the
/// call out of its turn, which then waits as background work.
#[derive(Debug)]
struct Waiting {
    holds: Option<i64>,
    call: (Option<i64>, String),
}

/// What the live follow hears while a bind reads the lead's open
/// questions, which the read then counts.
#[derive(Default)]
struct Heard {
    /// Questions settled, by node and call: not put.
    settled: Vec<(i64, String)>,
    /// Answers that left the line, by message, and whether read: the
    /// question of one taken back unread is put, of one read is not.
    left: HashMap<i64, bool>,
}

#[derive(Default)]
struct State {
    bound: Option<Bound>,
    /// The turn running.
    running: Option<i64>,
    /// Words since the last call, by kind, and the part of the turn they
    /// are in: a new message after each call.
    part: u32,
    /// The running turn's calls so far, each of which ends a reply: the
    /// bot's words after one are its next.
    parted: HashSet<String>,
    /// The forms put to the person here, by request, each with the ask it
    /// puts: those still open are taken back when the session stops, or
    /// when their question is closed.
    forms: HashMap<i64, String>,
    /// The lead's questions put here, by ask, each with the call that put
    /// it when heard live: one whose answer was taken back unread is put
    /// again, as its card in a window opens again.
    put: HashMap<String, (asks::Ask, Option<String>)>,
    /// The person's answers waiting in the bot's line, by message, with
    /// the questions each answers: answered, not read yet. And each as
    /// heard, for the questions a bind reads after it came.
    unread: HashMap<i64, Vec<String>>,
    in_line: HashMap<i64, asks::InLine>,
    /// What the live follow hears while a bind reads the lead's open
    /// questions.
    heard: Option<Heard>,
    /// The words of this part sent as they streamed.
    streamed: String,
    /// The calls shown running, by turn and call: a later turn may use a
    /// lifted call's id again.
    calls: HashMap<(Option<i64>, String), (String, Value)>,
    /// The calls a message lifted from their turn, which end later, as
    /// `lifted_ended` says: kept past their turn's end, as the session's
    /// background work.
    lifted: HashSet<(Option<i64>, String)>,
    /// Calls waiting on a gate, by turn and call, with the node that
    /// planned them: one a message lifts gets no `tool_started`, so it is
    /// known from here once it is allowed.
    gated: HashMap<(Option<i64>, String), i64>,
    /// Calls put to the person, by call and request, and the lead's
    /// questions, by ask.
    asked: HashSet<String>,
    /// The person's choices asked for and not made, by request.
    asking: HashMap<i64, Waiting>,
    /// Stopped: closed or replaced, it asks the person nothing more.
    stopped: bool,
    /// This session's messages no turn has taken in yet: a cancel takes
    /// them back.
    queued: HashSet<i64>,
    /// Whether the session replays its history once it is bound, and the
    /// bot's newest node when its follow began, the last one the replay
    /// shows: what comes after shows live.
    replaying: bool,
    upto: Option<i64>,
    /// The last of the bot's kept events this thread handled, to follow on
    /// from when its stream drops.
    cursor: i64,
    /// Prompts being sent, and whether the person stopped one meanwhile.
    sending: usize,
    cancelled: bool,
    /// Messages shown already whose other sighting is still to come: one
    /// this session sent and showed, until its turn takes it in or it
    /// ends in line.
    sent: HashSet<i64>,
    /// Messages a turn took in while prompts were being sent, shown
    /// then: the prompt whose answer names one does not show it again.
    early: HashSet<i64>,
    /// Messages that ended in line while prompts were being sent, with
    /// how: the prompt whose answer names one ends its work so.
    ended_early: HashMap<i64, Value>,
    /// The state last reported, as `state_update` has it.
    reported: Option<Value>,
    /// The model, effort and speed the person picked, which the bot takes
    /// when it is next idle; a new lead starts on the model.
    picked: Option<String>,
    effort: Option<String>,
    speed: Option<String>,
    /// The lead the client picked for a thread that is no bot yet, which
    /// its first prompt opens.
    agent: Option<String>,
    /// The leads of the thread's folder, as the agent picker lists them.
    leads: Vec<String>,
    /// Tasks whose threads are opening in T3 Code, as children of the work
    /// running, and the end of that work, held until they are open.
    opening: usize,
    held: Vec<Value>,
    /// The bot's replies this thread showed, newest last, each by its
    /// `messageId` with the bot's identity, its node and first line: what
    /// a client reacts to, while the thread is still that bot.
    replies: VecDeque<(String, Option<i64>, i64, String)>,
}

/// How many of the bot's latest replies a client may react to.
const REPLIES: usize = 64;

impl State {
    /// Put question `ask` to the person as a form, as one of this
    /// session's.
    fn form(&mut self, out: &Out, ask: &str, params: Value) -> oneshot::Receiver<Value> {
        self.forms.retain(|id, _| out.waits(*id));
        let (id, answer) = out.reserve();
        self.forms.insert(id, ask.to_owned());
        out.request(id, "elicitation/create", params);
        answer
    }

    /// Take back the forms that put question `ask`, closed: it waits on
    /// the person no more, as its card in a window shows it settled. It
    /// is never put again: the lead's open questions read beside the live
    /// follow may have read it before it closed.
    fn take_back(&mut self, out: &Out, ask: &str) {
        self.asked.insert(ask.to_owned());
        self.forms.retain(|id, of| {
            let closed = of == ask;
            if closed && out.waits(*id) {
                out.withdraw(*id);
            }
            !closed && out.waits(*id)
        });
    }

    /// The questions put here that a relation, or an answer in line,
    /// about call `call` at `node` is about ([`asks::about`]).
    fn about(&self, node: i64, call: &str) -> Vec<String> {
        (self.put.iter())
            .filter(|(_, (ask, _))| asks::about(ask, node, call))
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Call `call` of `turn` was announced: started, lifted or ended,
    /// denied ones too. Of the running turn, the bot's next words are a
    /// reply of their own, as a replay counts the turn's calls.
    fn parted(&mut self, turn: Option<i64>, call: &str) {
        if turn.is_some() && turn == self.running && self.parted.insert(call.to_owned()) {
            self.part += 1;
            self.streamed.clear();
        }
    }

    /// Whether message `message`, which a turn took in, is still to be
    /// shown: not when this session showed it as it sent it.
    fn unseen(&mut self, message: i64) -> bool {
        if self.sent.remove(&message) {
            return false;
        }
        if self.sending > 0 {
            self.early.insert(message);
        }
        true
    }

    /// Take back what this session asked the person about `call`, whose
    /// gate is decided: whether it asked anything.
    fn settle_asks(&mut self, out: &Out, call: &(Option<i64>, String)) -> bool {
        let moot: Vec<i64> = (self.asking.iter())
            .filter(|(_, waiting)| waiting.call == *call)
            .map(|(request, _)| *request)
            .collect();
        for request in &moot {
            self.asking.remove(request);
            out.withdraw(*request);
        }
        !moot.is_empty()
    }

    /// A turn's calls are over with it, but for those a message lifted:
    /// each still shown running ends as `ended` says, `failed` or
    /// `cancelled`, or is let go of unsaid.
    fn end_calls(&mut self, out: &Out, session: &str, ended: Option<&str>) {
        let lifted = &self.lifted;
        let over: Vec<_> = (self.calls.keys())
            .filter(|call| !lifted.contains(*call))
            .cloned()
            .collect();
        for (turn, call) in over {
            self.calls.remove(&(turn, call.clone()));
            if let Some(status) = ended {
                out.update(
                    session,
                    json!({"sessionUpdate": "tool_call_update",
                    "toolCallId": shown_id(turn, &call), "status": status}),
                );
            }
        }
    }

    /// The session's state as `state_update` reports it: idle, running, or
    /// waiting on the person, with its background work: the calls a
    /// message lifted, shown, and the subagents at work.
    fn snapshot(&self, children: &BTreeMap<String, Value>) -> Value {
        let phase = match self.running {
            // A prompt of the session's still in line is work not done
            // yet: the session runs on to it.
            None if !self.queued.is_empty() => "running",
            None => "idle",
            Some(turn) if self.asking.values().any(|w| w.holds == Some(turn)) => "requires_action",
            Some(_) => "running",
        };
        let mut background: Vec<Value> = (self.lifted.iter())
            .filter(|call| self.calls.contains_key(*call) || self.gated.contains_key(*call))
            .map(|(turn, call)| json!({"type": "tool_call", "toolCallId": shown_id(*turn, call)}))
            .collect();
        background.sort_by(|a, b| a["toolCallId"].as_str().cmp(&b["toolCallId"].as_str()));
        background.extend(
            children
                .iter()
                .filter(|(_, child)| {
                    matches!(
                        child["state"]["state"].as_str(),
                        Some("running" | "requires_action")
                    )
                })
                .map(|(child, _)| json!({"type": "subagent", "sessionId": child})),
        );
        json!({"state": phase, "background": background})
    }
}

struct Bound {
    bot: String,
    /// Its identity, which every prompt names: one sent after the bot was
    /// removed and another made under its name reaches neither.
    bot_id: Option<i64>,
    client: Arc<Client>,
    /// The lead's project, for a lead's thread.
    project: Option<String>,
    workspace: String,
    /// The folder a moved lead comes back to with its next turn.
    moving: Option<String>,
    /// `provider/model`, as the daemon names it, its effort and speed,
    /// and the tiers its `speeds` setting gives models.
    model: String,
    effort: Option<String>,
    speed: Option<String>,
    speeds: Vec<(String, Vec<String>)>,
}

/// What a thread may pick from: the models listed, and the daemon's
/// providers, whose families and efforts they are.
#[derive(Clone, Default)]
struct Offer {
    models: Vec<Listed>,
    providers: Value,
}

/// A model a thread may pick: `provider/model`, the name its provider's
/// listing gives it, and the model list's note.
#[derive(Clone)]
struct Listed {
    id: String,
    name: Option<String>,
    note: Option<String>,
}

/// A model picker's choice for `provider/model`: shown by the name its
/// provider lists, else the model's own id, beside its provider, since an
/// id such as Bedrock's `global.anthropic.…` is too long to read in the
/// picker. The full id is in its description, after the file's note.
fn choice(id: &str, name: Option<&str>, note: Option<&str>) -> Value {
    // The provider's own name for it, else the one Sonny gives it.
    let label = match (name, crate::models::provider(id)) {
        (Some(name), Some(provider)) => format!("{name} · {provider}"),
        (Some(name), None) => name.to_owned(),
        (None, _) => crate::models::named(id),
    };
    let description = match note {
        Some(note) => format!("{note} ({id})"),
        None => id.to_owned(),
    };
    json!({"value": id, "name": label, "description": description})
}

impl Session {
    /// Snapshot the session's state without cloning the subagents map.
    fn snapshot(&self, state: &State) -> Value {
        match self.children.lock() {
            Ok(children) => state.snapshot(&children),
            Err(_) => state.snapshot(&BTreeMap::new()),
        }
    }

    /// Report the session's state, if it changed.
    fn report(&self, agent: &Arc<Agent>, state: &mut State) {
        let now = self.snapshot(state);
        if state.reported.as_ref() != Some(&now) {
            self.say_state(agent, state, now);
        }
    }

    /// Report `now`, which may say how the work ended: on the session, and
    /// for a task, as its subagent's state on its lead's session. An end
    /// waits while tasks' threads open in T3 Code, as children of the work.
    fn say_state(&self, agent: &Arc<Agent>, state: &mut State, now: Value) {
        let mut plain = now.clone();
        if let Value::Object(fields) = &mut plain {
            fields.remove("stopReason");
            fields.remove("error");
        }
        state.reported = Some(plain);
        let mut update = now.clone();
        update["sessionUpdate"] = json!("state_update");
        // Held from the work's end, and after it, in order, so what came
        // later is not overtaken by it.
        if state.opening > 0 && (now["state"] == "idle" || !state.held.is_empty()) {
            state.held.push(update);
        } else {
            agent.out.update(&self.id, update);
        }
        if let Some((parent, _)) = &self.parent {
            self.mirror(agent, parent, now);
        }
    }

    /// A subagent's state, on its lead's session too, whose background
    /// work it is while it works.
    fn mirror(&self, agent: &Arc<Agent>, parent: &str, now: Value) {
        agent.out.update(
            parent,
            json!({"sessionUpdate": "subagent_update", "sessionId": self.id, "state": now}),
        );
        let parent = (agent.sessions.lock().ok()).and_then(|s| s.get(parent).cloned());
        let Some(parent) = parent else { return };
        if let Ok(mut children) = parent.children.lock()
            && let Some(child) = children.get_mut(&self.id)
        {
            child["state"] = now;
        }
        let agent = agent.clone();
        tokio::spawn(async move {
            let mut state = parent.state.lock().await;
            parent.report(&agent, &mut state);
        });
    }

    /// Where the session stands, once it comes back: each piece of
    /// background work as it is now, then its state.
    async fn current(&self, agent: &Arc<Agent>) {
        let mut state = self.state.lock().await;
        let mut lifted: Vec<_> = state.lifted.iter().cloned().collect();
        lifted.sort();
        for key in lifted {
            if let Some((name, arguments)) = state.calls.get(&key) {
                let shown = shown_id(key.0, &key.1);
                (agent.out).update(&self.id, tool_call(&shown, name, arguments, "in_progress"));
            }
        }
        let children: Vec<Value> = self
            .children
            .lock()
            .map(|c| c.values().cloned().collect())
            .unwrap_or_default();
        for mut update in children {
            update["sessionUpdate"] = json!("subagent_update");
            agent.out.update(&self.id, update);
        }
        let now = self.snapshot(&state);
        self.say_state(agent, &mut state, now);
    }

    /// Let go of the session's subagents: they stop being followed here.
    fn drop_children(&self, agent: &Agent) {
        let ids: Vec<String> = self
            .children
            .lock()
            .map(|mut c| std::mem::take(&mut *c).into_keys().collect())
            .unwrap_or_default();
        let dropped: Vec<Arc<Session>> = match agent.sessions.lock() {
            Ok(mut sessions) => ids.iter().filter_map(|id| sessions.remove(id)).collect(),
            Err(_) => Vec::new(),
        };
        for child in dropped {
            child.stop(&agent.out);
        }
    }

    /// Make this thread `bot`'s, or its folder's lead's, and follow it.
    /// With no bot, `pick` picks which of the folder's leads. A bot pinned
    /// to its identity and store is that one or none.
    async fn bind(
        self: &Arc<Self>,
        agent: &Arc<Agent>,
        bot: Option<t3::Pinned>,
        pick: &project::Pick,
    ) -> Result<(), String> {
        // The subagents of the lead it was are not this one's.
        self.drop_children(agent);
        let (client, mut events) = Client::connect(&agent.options.socket)
            .await
            .map_err(|e| e.to_string())?;
        // A pick made before the thread had a bot is for a lead Sonny
        // makes: T3 Code puts its last pick to every thread it opens, and
        // the folder's lead that is there already, every other thread's
        // too, keeps its own.
        let (bot, expected, project, moving, made) = match bot {
            Some(t3::Pinned { bot, bot_id, store }) => {
                if let Some(store) = store
                    && client.store() != Some(store.as_str())
                {
                    return Err(format!(
                        "this thread was {bot} of another store than this daemon's"
                    ));
                }
                if bot_id.is_some() {
                    client
                        .request("inspect", json!({"bot": bot, "bot_id": bot_id}))
                        .await
                        .map_err(|e| format!("this thread's {bot} is gone: {e}"))?;
                }
                let project = project::lead_project(&bot).map(str::to_owned);
                services(agent, &client, &bot, project.as_deref()).await?;
                (bot, bot_id, project, None, false)
            }
            None => {
                let picked = self.state.lock().await.picked.clone();
                let lead = project::open(&client, &self.cwd, picked.as_deref(), pick).await?;
                let moving = lead.moving.as_ref().map(|dir| dir.display().to_string());
                setup_lead(agent, &self.id, &client, &lead, moving.as_deref()).await?;
                (lead.bot, None, Some(lead.project), moving, lead.new)
            }
        };
        if self.state.lock().await.replaying {
            let newest = client
                .request("history_nodes", json!({"bot": bot, "limit": 1}))
                .await
                .map_err(|e| e.to_string())?;
            self.state.lock().await.upto = Some(newest["nodes"][0]["node"].as_i64().unwrap_or(0));
        }
        // From the start of the oldest work still open, not the bot's
        // first event: what ended before it leaves nothing to settle.
        let (since, in_line) = replay_from(&client, &bot).await?;
        client
            .request("follow", json!({"bot": bot, "since_ms": since}))
            .await
            .map_err(|e| e.to_string())?;
        // Calls started before this thread came and not done yet: a task a
        // lead is starting still opens its thread when it is done.
        let (mut started, mut lifted) = (HashMap::new(), HashSet::new());
        let (mut gated, mut answering) = (HashMap::new(), HashSet::new());
        // Each history node is written with an event naming it, so the
        // newest node the events before the live cursor name is where the
        // replay ends and the live follow takes over.
        let mut written = None;
        // The turn running at the live cursor, where the replay ends: one
        // that ends after it ends in the events that follow.
        let mut open = None;
        // That turn's calls so far, as the live follow counts them: each
        // ends a reply. An ended turn's are not kept.
        let mut parts: HashSet<String> = HashSet::new();
        // The messages it holds as still in line that left the line in
        // the events before the cursor: taken in, or ended.
        // And those that came into line there, from whoever sent them.
        let waiting = self.state.lock().await.queued.clone();
        // What was in line before the replay starts came into it there.
        let (mut joined, mut left) = (in_line, HashSet::new());
        let cursor = live(&mut events, |event| {
            let data = &event["data"];
            written = written.max(data["node"].as_i64());
            line_seen(&event, &waiting, &mut joined, &mut left);
            let was = open;
            open = turn_open(open, &event);
            if open != was {
                parts.clear();
            }
            if let (Some(turn), Some(call)) = (event["turn"].as_i64(), data["call_id"].as_str())
                && open == Some(turn)
                && matches!(
                    event["event"].as_str(),
                    Some("tool_started" | "tool_completed" | "call_lifted")
                )
            {
                parts.insert(call.to_owned());
            }
            let call = (
                event["turn"].as_i64(),
                data["call_id"].as_str().unwrap_or("").to_owned(),
            );
            match event["event"].as_str() {
                Some("approval_requested") => {
                    gated.extend(planned(&event));
                }
                Some("tool_started") => {
                    gated.remove(&call);
                    started.insert(call, data.clone());
                }
                Some("call_lifted") if started.contains_key(&call) || gated.contains_key(&call) => {
                    lifted.insert(call);
                }
                Some("tool_completed") if !lifted.contains(&call) => {
                    gated.remove(&call);
                    started.remove(&call);
                }
                // Lifted while it waited on its gate and allowed: it
                // started with no `tool_started`, and its answer ends it.
                Some("lifted_ended") if data["waits_for"] == "answer" => {
                    if data["outcome"] == "allowed" && !started.contains_key(&call) {
                        answering.insert(call);
                    }
                }
                Some("lifted_ended") => {
                    lifted.remove(&call);
                    started.remove(&call);
                    gated.remove(&call);
                    answering.remove(&call);
                }
                _ => {}
            }
            async {}
        })
        .await;
        {
            let mut state = self.state.lock().await;
            if state.replaying {
                state.upto = state.upto.max(written);
            }
        }
        let record = client
            .request("inspect", json!({"bot": bot, "bot_id": expected}))
            .await
            .map_err(|e| e.to_string())?;
        let bot_id = record["bot_id"].as_i64();
        let workspace = record["workspace"].as_str().unwrap_or_default().to_owned();
        // The turn the replay leaves running, as the events up to the live
        // cursor say; the inspection's only when they say none.
        let running = open.or(record["running_turn"].as_i64());
        // The turn a thread coming now finds newest, read before the
        // person's words that bring it start one of their own: the
        // questions still open that it and the turns before it put are
        // put to it, and a later turn's come with their calls.
        let newest = newest_turn(&client, &bot).await;
        let model = format!(
            "{}/{}",
            record["provider"].as_str().unwrap_or(""),
            record["model"].as_str().unwrap_or("")
        );
        let effort = record["effort"].as_str().map(str::to_owned);
        let speed = record["settings"]["speed"].as_str().map(str::to_owned);
        let speeds = agent_client::speeds_set(&record["settings"]);
        let mut calls = HashMap::new();
        for (key, data) in started {
            if (running.is_some() && key.0 == running) || lifted.contains(&key) {
                let (call, name, arguments) = started_call(&client, &bot, &data).await;
                if name != reactions::TOOL && name != plan::TOOL {
                    calls.insert((key.0, call), (name, arguments));
                }
            }
        }
        for key in answering {
            if let Some(node) = gated.remove(&key)
                && let Some((name, arguments)) = planned_call(&client, &bot, node, &key.1).await
                && name != reactions::TOOL
                && name != plan::TOOL
            {
                calls.insert(key, (name, arguments));
            }
        }
        lifted.retain(|call| calls.contains_key(call) || gated.contains_key(call));
        let pinned = t3::Pinned {
            bot: bot.clone(),
            bot_id,
            store: client.store().map(str::to_owned),
        };
        // A thread T3 Code may resume; a task's session is its lead's.
        if self.parent.is_none() {
            t3::remember(&self.id, &pinned);
        }
        // A lead made just now joins the picker's list.
        let leads = match agent.t3 {
            None => Some(folder_leads(&client, &self.cwd).await),
            Some(_) => None,
        };
        {
            let mut state = self.state.lock().await;
            if let Some(leads) = leads {
                state.leads = leads;
                state.agent = None;
            }
            state.running = running;
            state.queued.extend(joined);
            state.queued.retain(|message| !left.contains(message));
            state.parted = match running == open {
                true => parts,
                false => HashSet::new(),
            };
            state.part = state.parted.len() as u32;
            state.calls = calls;
            state.lifted = lifted;
            state.gated = gated;
            state.cursor = cursor;
            // A task keeps the model its lead gave it, whatever T3 Code
            // picked for the thread it opened.
            if !made || state.picked.as_ref() == Some(&model) {
                state.picked = None;
            }
            if !made || state.effort == effort {
                state.effort = None;
            }
            if !made || state.speed == speed {
                state.speed = None;
            }
            state.bound = Some(Bound {
                bot,
                bot_id,
                client,
                project,
                workspace,
                moving,
                model,
                effort,
                speed,
                speeds,
            });
        }
        // A task's model is its lead's to pick: its session offers none.
        if self.parent.is_none() {
            self.show_options(agent).await;
        }
        let (session, agent) = (self.clone(), agent.clone());
        // Calls already waiting for the person, whose events were before
        // this thread came, are put to it too.
        let waiting = {
            let state = self.state.lock().await;
            (state.bound.as_ref()).map(|b| (b.client.clone(), b.bot.clone(), state.running))
        };
        let follower = self.clone();
        // A lead's tasks are its subagents, for a client that shows them:
        // T3 Code shows each task in a thread of its own.
        let lead = match &waiting {
            Some((_, bot, _)) if agent.t3.is_none() && project::is_lead(bot) => bot_id,
            _ => None,
        };
        let handle = tokio::spawn(async move {
            let mut asking = None;
            if let Some((client, bot, turn)) = &waiting {
                // With no turn running too: calls a message lifted wait
                // past theirs.
                follower.approvals(&agent, client, bot, *turn).await;
                if agent.forms.load(Ordering::Relaxed)
                    && let Some(newest) = newest
                {
                    asking = Some((client.clone(), bot.clone(), newest));
                }
            }
            // The lead's open questions are read beside the live follow,
            // not ahead of it: a long-lived lead's week of history takes
            // a while to read, and what the person's words start is not
            // held behind it. One the live follow puts first is put once.
            let asker = follower.clone();
            if asking.is_some() {
                asker.state.lock().await.heard = Some(Heard::default());
            }
            let questions = async {
                if let Some((client, bot, newest)) = &asking {
                    asker.questions(&agent, client, bot, *newest).await;
                }
            };
            // A partial task list can be retried beside live delivery.
            let tasks = async {
                if let (Some(lead), Some((client, _, _))) = (lead, &waiting)
                    && !asker.adopt_tasks(&agent, client, lead).await
                    && !client.is_closed()
                {
                    tokio::time::sleep(crate::STATUS_AGAIN).await;
                    asker.adopt_tasks(&agent, client, lead).await;
                }
            };
            tokio::join!(questions, tasks, follower.follow(&agent, events));
        });
        if let Ok(mut old) = session.follower.lock()
            && let Some(old) = old.replace(handle.abort_handle())
        {
            old.abort();
        }
        Ok(())
    }

    /// The thread's options as they are now.
    async fn options(&self, agent: &Agent) -> Value {
        let state = self.state.lock().await;
        let bound = state.bound.as_ref();
        let model = (state.picked.as_deref())
            .or(bound.map(|bound| bound.model.as_str()))
            .unwrap_or(DEFAULT);
        let effort = (state.effort.as_deref())
            .or(bound.and_then(|bound| bound.effort.as_deref()))
            .unwrap_or(DEFAULT);
        let speed = (state.speed.as_deref())
            .or(bound.and_then(|bound| bound.speed.as_deref()))
            .unwrap_or(DEFAULT);
        let tiers = bound.map(|bound| bound.client.speeds(&bound.speeds, model));
        let mut options = agent.options(
            model,
            effort,
            speed,
            tiers,
            bound.map(|bound| (bound.model.as_str(), bound.client.providers())),
        );
        // T3 Code carries a thread's option picks over to the next thread
        // it opens, which would put every new thread on one lead: there,
        // `/switch` picks.
        if agent.t3.is_none()
            && let Value::Array(options) = &mut options
        {
            let current = (bound.map(|bound| bound.bot.as_str()))
                .or(state.agent.as_deref())
                .unwrap_or(DEFAULT);
            options.push(agent_option(&state.leads, current));
        }
        options
    }

    async fn show_options(&self, agent: &Agent) {
        let options = self.options(agent).await;
        agent.out.update(
            &self.id,
            json!({"sessionUpdate": "config_option_update", "configOptions": options}),
        );
    }

    /// A client's reaction to one of the bot's replies, by its
    /// `messageId`: attached to the bot's next model call, as a reaction
    /// in Sonny's window is, so it starts no turn. Without a person named
    /// it is the person's own, a relation about the reply that every
    /// window draws, and taking it off takes it off there; the bot is told
    /// only of one added.
    async fn react(&self, params: &Value) -> Reply {
        let person = person(params).map_err(|error| (INVALID_PARAMS, error))?;
        let emoji = params["emoji"].as_str().map(str::trim).unwrap_or("");
        if crate::transcript::reaction(emoji) != Some(emoji) {
            return Err((INVALID_PARAMS, "emoji must be one emoji".into()));
        }
        let remove = params["remove"] == true;
        let (client, bot, bot_id, node, first, last) = {
            let state = self.state.lock().await;
            let Some(bound) = &state.bound else {
                return Err((INVALID_PARAMS, "the thread has no bot yet".into()));
            };
            let message = params["messageId"].as_str().unwrap_or("");
            // Only the replies of the bot the thread is now.
            let replies: Vec<_> = (state.replies.iter())
                .filter(|(_, by, ..)| *by == bound.bot_id)
                .collect();
            let Some(at) = replies.iter().rposition(|(id, ..)| id == message) else {
                return Err((
                    INVALID_PARAMS,
                    "messageId is none of the latest replies this thread showed".into(),
                ));
            };
            let (_, _, node, first) = replies[at].clone();
            let last = at + 1 == replies.len();
            (
                bound.client.clone(),
                bound.bot.clone(),
                bound.bot_id,
                node,
                first,
                last,
            )
        };
        let failed = |error: agent_client::Error| (FAILED, error.to_string());
        // The person's own: a relation about the reply, unless it is so
        // already.
        let own = person.is_none();
        if own {
            let mut kept = reactions::Reactions::default();
            let read = reactions::of_reply(&client, &bot, node).await;
            for relation in read.map_err(|error| (FAILED, error))? {
                kept.read(&relation);
            }
            if kept.on(node).iter().any(|on| on == emoji) != remove {
                return Ok(json!({}));
            }
            let relate = reactions::relate(&bot, node, emoji, !remove, crate::unique("acp"));
            client.request("relate", relate).await.map_err(failed)?;
        }
        if remove {
            return Ok(json!({}));
        }
        let told = reactions::message(emoji, (!last).then_some(first.as_str()));
        let mut submitted = json!({"bot": bot, "bot_id": bot_id, "request_id": crate::unique("acp"),
            "prompt": told, "delivery": "attach"});
        if let Some(person) = person {
            submitted["person"] = json!(person);
        }
        if let Err(error) = client.request("submit", submitted).await {
            if own {
                let off = reactions::relate(&bot, node, emoji, false, crate::unique("acp"));
                let _ = client.request("relate", off).await;
            }
            return Err(failed(error));
        }
        Ok(json!({}))
    }

    /// The person picks a model, an effort or a speed. A bot's thread takes a
    /// model of its family only, at once when the bot is idle and with its
    /// next turn when it is not; a thread that is no bot yet keeps it for
    /// the lead it makes.
    async fn set_option(self: &Arc<Self>, agent: &Arc<Agent>, params: &Value) -> Reply {
        let option = &params["configId"];
        let (Some(value), "id") = (
            params["value"].as_str(),
            params["type"].as_str().unwrap_or(""),
        ) else {
            return Err((
                INVALID_PARAMS,
                "an option is picked by its value's id (type `id`)".into(),
            ));
        };
        let _one = self.switching.lock().await;
        if option == AGENT && agent.t3.is_none() {
            self.pick_agent(agent, value).await?;
            return Ok(json!({"configOptions": self.options(agent).await}));
        }
        if option == "effort" {
            let mut state = self.state.lock().await;
            state.effort = match &state.bound {
                Some(bound) if value != DEFAULT && Some(value) != bound.effort.as_deref() => {
                    let of = state.picked.as_deref().unwrap_or(&bound.model);
                    if !levels(bound.client.providers(), Some(of)).contains(&value) {
                        return Err((INVALID_PARAMS, format!("{of} has no effort {value}")));
                    }
                    Some(value.to_owned())
                }
                Some(_) => None,
                None => (value != DEFAULT).then(|| value.to_owned()),
            };
        } else if option == "speed" {
            if value != DEFAULT && !agent_client::config::SPEEDS.contains(&value) {
                return Err((INVALID_PARAMS, format!("Sonny has no speed {value}")));
            }
            let mut state = self.state.lock().await;
            state.speed = match &state.bound {
                Some(bound) if value != DEFAULT && Some(value) != bound.speed.as_deref() => {
                    let of = state.picked.as_deref().unwrap_or(&bound.model);
                    let tiers = bound.client.speeds(&bound.speeds, of);
                    if value != "standard" && !tiers.iter().any(|tier| tier == value) {
                        return Err((INVALID_PARAMS, format!("{of} serves no {value} speed")));
                    }
                    Some(value.to_owned())
                }
                Some(_) => None,
                None => (value != DEFAULT).then(|| value.to_owned()),
            };
        } else if option != "model" {
            return Err((INVALID_PARAMS, format!("Sonny has no option {option}")));
        } else {
            let mut state = self.state.lock().await;
            let picked = match &state.bound {
                Some(bound) if value != DEFAULT && value != bound.model => {
                    let providers = bound.client.providers();
                    let wanted = family(providers, value);
                    if wanted.is_null() {
                        return Err((INVALID_PARAMS, format!("no provider serves {value}")));
                    }
                    if wanted != family(providers, &bound.model) {
                        return Err((
                            INVALID_PARAMS,
                            format!(
                                "{} stays in {}'s family: its history is in that family's shape",
                                bound.bot, bound.model
                            ),
                        ));
                    }
                    Some(value.to_owned())
                }
                Some(_) => None,
                None => (value != DEFAULT).then(|| value.to_owned()),
            };
            state.picked = picked;
        }
        self.switch(agent)
            .await
            .map_err(|error| (INVALID_PARAMS, error))?;
        Ok(json!({"configOptions": self.options(agent).await}))
    }

    /// The client picks the lead behind the thread: one of its folder's,
    /// or `default`, the lead its first prompt opens as `sonny` would. A
    /// thread that is no bot yet keeps the pick for its first prompt; a
    /// lead's thread moves to the lead picked, once its prompt is answered.
    /// The caller holds `switching`.
    async fn pick_agent(
        self: &Arc<Self>,
        agent: &Arc<Agent>,
        value: &str,
    ) -> Result<(), (i64, String)> {
        let mut state = self.state.lock().await;
        let known = state.leads.iter().any(|lead| lead == value);
        if value != DEFAULT && !known && state.bound.as_ref().is_none_or(|b| b.bot != value) {
            return Err((
                INVALID_PARAMS,
                format!("{value} is not a lead of this folder"),
            ));
        }
        let Some(bound) = &state.bound else {
            state.agent = (value != DEFAULT).then(|| value.to_owned());
            return Ok(());
        };
        if value == DEFAULT || value == bound.bot {
            return Ok(());
        }
        // Nor while a message sent here waits in line: its work is this
        // lead's to show and to stop.
        if state.running.is_some() || state.sending > 0 || !state.queued.is_empty() {
            return Err((
                INVALID_PARAMS,
                format!("{} is answering; pick another lead once it has", bound.bot),
            ));
        }
        drop(state);
        let pick = project::Pick::Named(project::lead_short(value).to_owned());
        self.bind(agent, None, &pick)
            .await
            .map_err(|error| (FAILED, error))
    }

    /// Once the bot is idle, as before a prompt's turn or after a turn:
    /// the model the person picked meanwhile, and the model it runs, as
    /// another client may have changed it.
    async fn settle(&self, agent: &Agent) {
        let _one = self.switching.lock().await;
        if let Err(error) = self.switch(agent).await {
            agent.out.update(
                &self.id,
                json!({"sessionUpdate": "notice", "severity": "warning",
                "title": "Sonny kept the model", "description": error}),
            );
        }
        let Some((client, bot)) = (self.state.lock().await.bound.as_ref())
            .map(|bound| (bound.client.clone(), bound.bot.clone()))
        else {
            return;
        };
        let Ok(record) = client.request("inspect", json!({"bot": bot})).await else {
            return;
        };
        let model = format!(
            "{}/{}",
            record["provider"].as_str().unwrap_or(""),
            record["model"].as_str().unwrap_or("")
        );
        let effort = record["effort"].as_str().map(str::to_owned);
        let speed = record["settings"]["speed"].as_str().map(str::to_owned);
        let speeds = agent_client::speeds_set(&record["settings"]);
        let changed = {
            let mut state = self.state.lock().await;
            match &mut state.bound {
                Some(bound)
                    if bound.bot == bot
                        && (bound.model != model
                            || bound.effort != effort
                            || bound.speed != speed
                            || bound.speeds != speeds) =>
                {
                    bound.model = model;
                    bound.effort = effort;
                    bound.speed = speed;
                    bound.speeds = speeds;
                    true
                }
                _ => false,
            }
        };
        if changed {
            self.show_options(agent).await;
        }
    }

    /// Give an idle bot the model, effort and speed the person picked.
    /// The caller holds `switching`.
    async fn switch(&self, agent: &Agent) -> Result<(), String> {
        let (client, asked, moved, speed) = {
            let state = self.state.lock().await;
            let (Some(bound), None) = (&state.bound, state.running) else {
                return Ok(());
            };
            if state.picked.is_none() && state.effort.is_none() && state.speed.is_none() {
                return Ok(());
            }
            // Only what was picked here is sent, so what another client
            // set since stays: a model and effort go together, as the
            // daemon takes an effort only with its model, and a speed alone.
            let moved = (state.picked.is_some() || state.effort.is_some()).then(|| {
                let model = state.picked.clone().unwrap_or_else(|| bound.model.clone());
                // The bot's effort goes on only where the model takes it, as
                // persistent on a model that does not serve it.
                let kept = (bound.effort.clone()).filter(|effort| {
                    levels(bound.client.providers(), Some(&model)).contains(&effort.as_str())
                });
                let effort = state.effort.clone().or(kept);
                (model, effort)
            });
            let speed = state.speed.clone();
            let mut asked = json!({"bot": bound.bot});
            if let Some((model, effort)) = &moved {
                asked["model"] = json!(model);
                asked["effort"] = json!(effort);
            }
            if let Some(speed) = &speed {
                asked["settings"] = json!({"speed": speed});
            }
            (bound.client.clone(), asked, moved, speed)
        };
        let answer = client.request("configure", asked).await;
        let mut state = self.state.lock().await;
        match answer {
            Ok(_) => {
                state.picked = None;
                state.effort = None;
                state.speed = None;
                if let Some(bound) = &mut state.bound {
                    if let Some((model, effort)) = moved {
                        bound.model = model;
                        bound.effort = effort;
                    }
                    if speed.is_some() {
                        bound.speed = speed;
                    }
                }
                drop(state);
                self.show_options(agent).await;
                Ok(())
            }
            // It took a turn meanwhile: the pick waits for the next.
            Err(error) if error.code == "bot_busy" => Ok(()),
            Err(error) => {
                state.picked = None;
                state.effort = None;
                state.speed = None;
                drop(state);
                self.show_options(agent).await;
                Err(error.to_string())
            }
        }
    }

    /// The person's prompt, answered with its message's id once the bot has
    /// it: the work it starts or joins is reported as the session's state.
    async fn prompt(self: &Arc<Self>, agent: &Arc<Agent>, params: &Value) -> Reply {
        let person = person(params).map_err(|error| (INVALID_PARAMS, error))?;
        let key = idempotency(params).map_err(|error| (INVALID_PARAMS, error))?;
        let shown = &params["prompt"];
        accepted_blocks(shown).map_err(|error| (INVALID_PARAMS, error))?;
        let (text, images) = words(shown);
        // T3 Code's note that a child thread ended starts nothing: the lead
        // hears of its tasks from the lookout.
        if agent.t3.is_some() && images.is_empty() && t3::is_completion(&text) {
            return Ok(self.handled(agent, shown, None).await);
        }
        let bound = {
            let mut state = self.state.lock().await;
            state.cancelled = false;
            state.bound.as_ref().map(|bound| bound.bot.clone())
        };
        // The person wrote: they are here, and back for the agent they
        // wrote to, if it was told they were away.
        crate::away::here(bound.as_deref());
        if bound.is_none() {
            // The first prompt of a thread T3 Code opened for a task is
            // that task's brief.
            let claimed = t3::claim(&text, &self.cwd);
            let task = claimed.is_some();
            // A new thread is a new lead of its folder, named after these
            // words, unless they are `/switch NAME`, which opens one there,
            // or `/new [NAME]`, which makes one so named.
            let chosen = lead_asked(&text);
            let picked = self.state.lock().await.agent.clone();
            let pick = match (&chosen, picked) {
                (Some(chosen), _) => chosen.clone(),
                (None, Some(lead)) => project::Pick::Named(project::lead_short(&lead).to_owned()),
                (None, None) => project::Pick::Thread(text.clone()),
            };
            let claimed = claimed.map(t3::Pinned::named);
            self.state.lock().await.sending += 1;
            let bound = self.bind(agent, claimed, &pick).await;
            let cancelled = {
                let mut state = self.state.lock().await;
                state.sending -= 1;
                std::mem::take(&mut state.cancelled)
            };
            bound.map_err(|error| (FAILED, error))?;
            // The agent they wrote to, now that the thread has one.
            let bot = (self.state.lock().await.bound.as_ref()).map(|b| b.bot.clone());
            crate::away::here(bot.as_deref());
            if chosen.is_some() {
                let said = format!("This thread is {}.", bot.unwrap_or_default());
                return Ok(self.handled(agent, shown, Some(&said)).await);
            }
            if task {
                return self.claimed(agent, shown).await;
            }
            if cancelled {
                return Err((
                    REQUEST_CANCELLED,
                    "the prompt was cancelled before it was sent".into(),
                ));
            }
        }
        // A model, effort or speed picked while the bot worked: the bot takes it
        // before this turn.
        self.settle(agent).await;
        let mut state = self.state.lock().await;
        if std::mem::take(&mut state.cancelled) {
            return Err((
                REQUEST_CANCELLED,
                "the prompt was cancelled before it was sent".into(),
            ));
        }
        let Some(bound) = &state.bound else {
            return Err((FAILED, "the thread has no bot".into()));
        };
        // As in Sonny's window: a steer, joining the running turn or one
        // started meanwhile, else starting one; a move needs a turn of its
        // own, which a steer may not be, so a prompt that moves the lead
        // queues.
        let steer = state.running.is_some();
        // A key the client sends again with its prompt names the message
        // it sent first: the daemon takes one message for one request id,
        // sent as it was first, the move it made too.
        let request = match &key {
            Some(key) => keyed(key),
            None => crate::unique("acp"),
        };
        let moving = (!steer).then_some(bound.moving.clone()).flatten();
        let mut asked = json!({"bot": bound.bot, "bot_id": bound.bot_id,
            "request_id": request,
            "prompt": text,
            "delivery": if moving.is_some() { "queue" } else { "steer" },
            "images": if images.is_empty() { Value::Null } else { json!(images) }});
        if let Some(person) = person {
            asked["person"] = json!(person);
        }
        if let Some(dir) = &moving {
            asked["workspace"] = json!(dir);
        }
        let (client, bot) = (bound.client.clone(), bound.bot.clone());
        // The lead its folder opens next in Sonny.
        project::wrote_to(bound.client.store(), &bound.workspace, &bound.bot);
        state.sending += 1;
        drop(state);
        let reply = submit_again(&client, asked, key.is_some()).await;
        let mut state = self.state.lock().await;
        state.sending -= 1;
        let reply = match reply {
            Ok(reply) => reply,
            Err(error) if error.code == "idempotency_conflict" => {
                return Err((INVALID_PARAMS, error.to_string()));
            }
            Err(error) => return Err((FAILED, error.to_string())),
        };
        // Moved by this message: the next goes where it went.
        if let Some(bound) = &mut state.bound
            && moving.is_some()
            && reply["duplicate"] != true
        {
            bound.moving = None;
        }
        let message = reply["message"].as_i64();
        // Stopped while it was being sent: it is in, so it is answered,
        // and its work stopped after state is updated and unlocked.
        let interrupt = std::mem::take(&mut state.cancelled)
            .then(|| {
                state
                    .bound
                    .as_ref()
                    .zip(message)
                    .map(|(bound, turn)| (bound.client.clone(), bound.bot.clone(), turn))
            })
            .flatten();
        let inserted = user_id(&bot, message);
        // Shown already when its turn took it before the daemon answered.
        let fresh = message.is_none_or(|message| !state.early.remove(&message));
        // Ended in line before the daemon answered, as when another client
        // withdrew it.
        let ended = message.and_then(|message| state.ended_early.remove(&message));
        if state.sending == 0 {
            // No prompt in flight is left to name the others.
            state.early.clear();
            state.ended_early.clear();
        }
        let duplicate = reply["duplicate"] == true;
        // A prompt sent again, as after a resume, is in line still when
        // the daemon says so: the session's work, shown already.
        let waiting = matches!(reply["status"].as_str(), Some("queued" | "ready"));
        if fresh
            && (!duplicate || waiting)
            && ended.is_none()
            && let Some(message) = message
        {
            state.queued.insert(message);
            state.sent.insert(message);
        }
        if fresh && !duplicate {
            agent.out.update(
                &self.id,
                json!({"sessionUpdate": "user_message", "messageId": inserted, "content": shown}),
            );
        }
        let mut now = self.snapshot(&state);
        match ended {
            Some(data) if now["state"] == "idle" => {
                ended_in_line(&mut now, &data);
                self.say_state(agent, &mut state, now);
            }
            // In line, it is the session's work from now.
            _ => self.report(agent, &mut state),
        }
        drop(state);
        if let Some((client, bot, turn)) = interrupt {
            let _ = client
                .request("interrupt", json!({"bot": bot, "turn": turn}))
                .await;
        }
        Ok(json!({"messageId": inserted}))
    }

    /// A message Sonny takes in itself, as a command it answers: shown,
    /// with what Sonny says to it, as work of its own when the bot is idle.
    async fn handled(&self, agent: &Arc<Agent>, content: &Value, said: Option<&str>) -> Value {
        let message = crate::unique(&format!("{}-said", self.id));
        let mut state = self.state.lock().await;
        let out = &agent.out;
        out.update(
            &self.id,
            json!({"sessionUpdate": "user_message", "messageId": message, "content": content}),
        );
        let idle = state.running.is_none();
        if idle {
            out.update(
                &self.id,
                json!({"sessionUpdate": "state_update", "state": "running",
                "background": self.snapshot(&state)["background"]}),
            );
        }
        if let Some(said) = said {
            out.update(
                &self.id,
                json!({"sessionUpdate": "agent_message_chunk",
                "messageId": format!("{message}-reply"), "content": {"type": "text", "text": said}}),
            );
        }
        if idle {
            let mut now = self.snapshot(&state);
            now["stopReason"] = json!("end_turn");
            self.say_state(agent, &mut state, now);
        }
        json!({"messageId": message})
    }

    /// The first prompt of the thread T3 Code opened for a task: its
    /// brief, which the task's first turn took in already. It is that
    /// message, and its work is that turn's.
    async fn claimed(&self, agent: &Arc<Agent>, shown: &Value) -> Reply {
        let (client, bot) = {
            let state = self.state.lock().await;
            let bound = state
                .bound
                .as_ref()
                .ok_or((FAILED, "the thread has no bot".to_owned()))?;
            (bound.client.clone(), bound.bot.clone())
        };
        let first = client
            .request("messages", json!({"bot": bot, "after": 0, "limit": 1}))
            .await
            .ok()
            .and_then(|page| page["messages"][0]["message"].as_i64());
        let message = user_id(&bot, first);
        let mut state = self.state.lock().await;
        if let Some(first) = first {
            state.sent.insert(first);
        }
        agent.out.update(
            &self.id,
            json!({"sessionUpdate": "user_message", "messageId": message, "content": shown}),
        );
        if state.running.is_some() {
            self.report(agent, &mut state);
        } else {
            // Its turn ended before the thread came: its reply, as the
            // work this prompt stands for.
            let mut now = self.snapshot(&state);
            now["state"] = json!("running");
            self.say_state(agent, &mut state, now);
            drop(state);
            self.say_last(agent).await;
            let mut state = self.state.lock().await;
            let mut now = self.snapshot(&state);
            now["stopReason"] = json!("end_turn");
            self.say_state(agent, &mut state, now);
        }
        Ok(json!({"messageId": message}))
    }

    /// `session/cancel`: the work running stops, and with it what it asks
    /// of the person; a prompt still being sent stops once it is in.
    async fn cancel(&self, out: &Out) {
        let mut state = self.state.lock().await;
        let running = state.running;
        let stopped: Vec<i64> = (state.asking.iter())
            .filter(|(_, w)| w.holds.is_some() && w.holds == running)
            .map(|(request, _)| *request)
            .collect();
        for request in stopped {
            state.asking.remove(&request);
            out.withdraw(request);
        }
        if state.sending > 0 {
            state.cancelled = true;
        }
        // The turn running, and the session's messages waiting in line,
        // each stopped by its number, which a turn takes from its opener.
        // They leave the line as they end, which reports the work so.
        let stopping: Vec<i64> = running
            .into_iter()
            .chain(state.queued.iter().copied())
            .collect();
        let target = state
            .bound
            .as_ref()
            .map(|bound| (bound.client.clone(), bound.bot.clone()));
        drop(state);
        if let Some((client, bot)) = target {
            for turn in stopping {
                let _ = client
                    .request("interrupt", json!({"bot": bot, "turn": turn}))
                    .await;
            }
        }
    }

    /// The bot's last reply, for a task's thread that came after its turn.
    async fn say_last(&self, agent: &Agent) {
        let (client, bot, bot_id) = {
            let state = self.state.lock().await;
            let Some(bound) = &state.bound else { return };
            (bound.client.clone(), bound.bot.clone(), bound.bot_id)
        };
        let Ok(page) = client
            .request("history_nodes", json!({"bot": bot, "limit": 64}))
            .await
        else {
            return;
        };
        let nodes: Vec<i64> = page["nodes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|node| node["node"].as_i64())
            .collect();
        let Ok(read) = client
            .request("history_items", json!({"bot": bot, "nodes": nodes}))
            .await
        else {
            return;
        };
        // Newest first, as the nodes were asked for.
        let reply = (read["items"].as_array().into_iter().flatten())
            .filter_map(|entry| Some((entry["node"].as_i64()?, crate::responses(&entry["item"]))))
            .flat_map(|(node, items)| items.into_iter().map(move |item| (node, item)))
            .filter(|(_, item)| item["role"] == "assistant")
            .map(|(node, item)| (node, crate::text(&item)))
            .find(|(_, text)| !text.is_empty());
        if let Some((node, reply)) = reply {
            let message = format!("{bot}-last");
            agent.out.update(
                &self.id,
                json!({"sessionUpdate": "agent_message_chunk",
                "messageId": message, "content": {"type": "text", "text": reply}}),
            );
            // A client reacts to it as to any reply it was shown.
            let mut state = self.state.lock().await;
            if state.replies.len() == REPLIES {
                state.replies.pop_front();
            }
            (state.replies).push_back((message, bot_id, node, first_line(&reply)));
        }
    }

    /// The bot's events, as this thread's updates, until it is closed.
    async fn follow(self: Arc<Self>, agent: &Arc<Agent>, mut events: Events) {
        let open = || {
            agent
                .sessions
                .lock()
                .is_ok_and(|s| s.contains_key(&self.id))
        };
        loop {
            while let Some(event) = events.recv().await {
                if !open() {
                    return;
                }
                // The daemon let this stream go, as when it fell behind.
                if event["event"] == "follow_lagged" {
                    break;
                }
                self.on(agent, &event).await;
                if event["event"] == "turn_finished" {
                    self.settle(agent).await;
                }
            }
            let mut lost = false;
            events = loop {
                if !open() {
                    return;
                }
                match self.reattach(agent).await {
                    Ok(events) => break events,
                    Err(_) => {
                        // While the daemon comes back, the session's work
                        // is not known: said once, not left as running.
                        if !lost {
                            let mut state = self.state.lock().await;
                            let mut now = self.snapshot(&state);
                            now["state"] = json!("unknown");
                            self.say_state(agent, &mut state, now);
                        }
                        lost = true;
                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    }
                }
            };
        }
    }

    /// Follow the bot again on a new connection, and settle what happened
    /// while this thread was not following: a turn that ended, calls that
    /// wait for the person.
    async fn reattach(&self, agent: &Arc<Agent>) -> Result<Events, String> {
        let bot = (self.state.lock().await.bound.as_ref())
            .map(|b| b.bot.clone())
            .ok_or("the thread has no bot")?;
        let (client, mut events) = Client::connect(&agent.options.socket)
            .await
            .map_err(|e| e.to_string())?;
        let after = {
            let mut state = self.state.lock().await;
            if let Some(bound) = &mut state.bound {
                bound.client = client.clone();
            }
            state.cursor
        };
        client
            .request("follow", json!({"bot": bot, "after": after}))
            .await
            .map_err(|e| e.to_string())?;
        // What was kept while the thread was away is handled as it would
        // have been: a task started then still opens its thread.
        let cursor = live(
            &mut events,
            |event| async move { self.on(agent, &event).await },
        )
        .await;
        let record = client
            .request("inspect", json!({"bot": bot}))
            .await
            .map_err(|e| e.to_string())?;
        let running = record["running_turn"].as_i64();
        {
            let mut state = self.state.lock().await;
            state.cursor = state.cursor.max(cursor);
            // The replay ended what it saw end; a turn it could not show
            // (its events gone) ended if the daemon runs another, how is
            // not known.
            let was = state.running;
            if was.is_some() && running != was {
                state.end_calls(&agent.out, &self.id, Some("failed"));
                state.running = None;
                let mut now = self.snapshot(&state);
                now["stopReason"] = Value::Null;
                self.say_state(agent, &mut state, now);
            }
            state.running = running;
            // Where it stands now, which was not known while it was away.
            state.reported = None;
            self.report(agent, &mut state);
        }
        self.approvals(agent, &client, &bot, running).await;
        Ok(events)
    }

    async fn on(&self, agent: &Arc<Agent>, event: &Value) {
        let mut state = self.state.lock().await;
        let Some(bound) = &state.bound else { return };
        if event["bot"] != bound.bot.as_str() {
            return;
        }
        let (client, bot) = (bound.client.clone(), bound.bot.clone());
        let workspace = bound.workspace.clone();
        if let Some(cursor) = event["cursor"].as_i64() {
            state.cursor = state.cursor.max(cursor);
        }
        let turn = event["turn"].as_i64();
        let data = &event["data"];
        let out = &agent.out;
        let id = self.id.as_str();
        match event["event"].as_str().unwrap_or("") {
            "accepted" => {
                // A steer joins the running turn, whose calls go on.
                if state.running != turn {
                    state.part = 0;
                    state.parted.clear();
                    state.streamed.clear();
                    state.end_calls(out, id, None);
                }
                state.running = turn;
                if let Some(turn) = turn {
                    state.queued.remove(&turn);
                    self.left_line(agent, &mut state, turn, true);
                }
                // The folder this turn runs in, which its calls' paths are
                // in: a lead moves with the turn that takes it there.
                if let (Some(bound), Some(folder)) = (&mut state.bound, data["workspace"].as_str())
                {
                    bound.workspace = folder.to_owned();
                }
                self.report(agent, &mut state);
                // A turn the bot took on its own, as one the lookout woke
                // it for: what started it, as the thread's next message.
                // Shown once: a prompt of this session's, whose answer is
                // still on its way, is not shown again.
                let show = turn
                    .filter(|&message| state.unseen(message))
                    .and_then(|message| data["node"].as_i64().map(|node| (message, node)));
                drop(state);
                if let Some((message, node)) = show
                    && let Some(answered) =
                        (self.show_message(out, &client, &bot, message, node, data)).await
                {
                    self.state.lock().await.take_back(out, &answered);
                }
            }
            // In line, whoever sent it: work the session has until it is
            // taken in or ends.
            "queued" => {
                if let Some(message) = event["message"].as_i64() {
                    state.queued.insert(message);
                    self.report(agent, &mut state);
                    // The person's answer, in line: its question is
                    // answered, not read yet, and waits on no pick here.
                    if let Some(answer) = asks::InLine::of(message, &data["relates_to"]) {
                        let answered = state.about(answer.node, &answer.call);
                        for ask in &answered {
                            state.take_back(out, ask);
                        }
                        state.unread.entry(message).or_default().extend(answered);
                        state.in_line.insert(message, answer);
                    }
                }
            }
            // Where a question stands, related on its call: answered or
            // closed, by the person, its agent or the lead above it, as
            // every window reads it.
            "related" => {
                if asks::state_of(data).is_some()
                    && let (Some(node), Some(call)) =
                        (data["node"].as_i64(), data["call_id"].as_str())
                {
                    let settled = state.about(node, call);
                    if let Some(heard) = &mut state.heard {
                        heard.settled.push((node, call.to_owned()));
                    }
                    for ask in settled {
                        state.take_back(out, &ask);
                        state.put.remove(&ask);
                    }
                }
            }
            "steered" => {
                if let Some(message) = data["message"].as_i64() {
                    state.queued.remove(&message);
                    self.left_line(agent, &mut state, message, true);
                }
                // A message the running turn took in from elsewhere, as
                // from another window: the thread's next message too.
                let show = (data["attached"] != true)
                    .then(|| data["message"].as_i64())
                    .flatten()
                    .filter(|&message| state.unseen(message))
                    .and_then(|message| data["node"].as_i64().map(|node| (message, node)));
                drop(state);
                if let Some((message, node)) = show
                    && let Some(answered) =
                        (self.show_message(out, &client, &bot, message, node, data)).await
                {
                    self.state.lock().await.take_back(out, &answered);
                }
            }
            "text_delta" | "thinking_delta" => {
                let text = event["text"].as_str().unwrap_or("");
                let mut message = message_id(&bot, turn, state.part);
                let kind = if event["event"] == "text_delta" {
                    state.streamed.push_str(text);
                    "agent_message_chunk"
                } else {
                    message.push_str("-thought");
                    "agent_thought_chunk"
                };
                out.send(Frame::Delta {
                    session: id.to_owned(),
                    message,
                    kind,
                    text: text.to_owned(),
                });
            }
            // Words that did not stream, as from a thread that came late or
            // whose stream dropped partway: what was not sent yet.
            "message" => {
                // Only the assistant's words settle what streamed: a
                // reasoning item before them leaves it as it is.
                let Some(node) = data["node"].as_i64() else {
                    return;
                };
                drop(state);
                let Some(item) = items(&client, &bot, &[node]).await.into_iter().next() else {
                    return;
                };
                let text = crate::text(&item);
                if item["role"] != "assistant" || text.is_empty() {
                    return;
                }
                let mut state = self.state.lock().await;
                let streamed = std::mem::take(&mut state.streamed);
                let message = message_id(&bot, turn, state.part);
                if let Some(rest) = text.strip_prefix(streamed.as_str())
                    && !rest.is_empty()
                {
                    out.update(
                        id,
                        json!({"sessionUpdate": "agent_message_chunk",
                        "messageId": message, "content": {"type": "text", "text": rest}}),
                    );
                }
                if state.replies.len() == REPLIES {
                    state.replies.pop_front();
                }
                let by = state.bound.as_ref().and_then(|bound| bound.bot_id);
                state
                    .replies
                    .push_back((message, by, node, first_line(&text)));
            }
            // A call a command made shows as its command does: its own
            // lines go to that command.
            "tool_started" | "tool_completed" if data["parent"].is_string() => {}
            "tool_started" => {
                let (call, name, arguments) = if data["arguments_truncated"] == true {
                    drop(state);
                    let started = started_call(&client, &bot, data).await;
                    state = self.state.lock().await;
                    started
                } else {
                    started_call(&client, &bot, data).await
                };
                state.parted(turn, &call);
                // The bot's reaction to the person's newest message here, as
                // a client may show it; one in another bot is that bot's.
                if name == reactions::TOOL {
                    if agent.t3.is_none()
                        && reactions::target(&arguments).is_none()
                        && let Some((emoji, remove)) = reactions::call(&arguments)
                    {
                        out.send(json!({"jsonrpc": "2.0", "method": REACT,
                            "params": {"sessionId": id, "emoji": emoji, "remove": remove}}));
                    }
                    return;
                }
                if name == plan::TOOL {
                    out.update(id, plan_update(&bot, &arguments));
                    return;
                }
                out.update(
                    id,
                    tool_call(&shown_id(turn, &call), &name, &arguments, "in_progress"),
                );
                state.gated.remove(&(turn, call.clone()));
                // Allowed elsewhere: what this session asked is moot.
                state.settle_asks(out, &(turn, call.clone()));
                self.report(agent, &mut state);
                state.calls.insert((turn, call), (name, arguments));
            }
            // A call a message lifted goes on in the background: its
            // turn's answer to it is its handle, and it ends later.
            "call_lifted" => {
                let key = (turn, data["call_id"].as_str().unwrap_or("").to_owned());
                state.parted(turn, &key.1);
                // Its question to the person, if any, waits on with it.
                for waiting in state.asking.values_mut() {
                    if waiting.call == key {
                        waiting.holds = None;
                    }
                }
                if state.calls.contains_key(&key) || state.gated.contains_key(&key) {
                    state.lifted.insert(key);
                }
                self.report(agent, &mut state);
            }
            "tool_completed" | "lifted_ended" => {
                let call = data["call_id"].as_str().unwrap_or("").to_owned();
                state.parted(turn, &call);
                let key = (turn, call.clone());
                let lifted = event["event"] == "lifted_ended";
                if !lifted && state.lifted.contains(&key) {
                    return;
                }
                // What its script did that a client shows, as the same
                // calls made directly: its plans and its reactions.
                if data["stepped"] == true
                    && let Some(turn) = turn
                {
                    drop(state);
                    let names = [reactions::TOOL, plan::TOOL];
                    let steps = crate::needs::steps_of(&client, &bot, turn, &call, &names).await;
                    stepped(out, id, &bot, agent.t3.is_none(), &steps);
                    state = self.state.lock().await;
                }
                let gated = state.gated.remove(&key);
                // Decided, here or elsewhere: what this session asked is
                // moot.
                if state.settle_asks(out, &key) {
                    self.report(agent, &mut state);
                }
                // Its approval is decided: a call of a later turn under the
                // same id is put to the person afresh.
                let prompted = asked_key(turn, &call, "");
                state.asked.retain(|asked| !asked.starts_with(&prompted));
                match lifted {
                    // Allowed, one its client answers waits on for that
                    // answer. One lifted while it waited on its gate had
                    // no `tool_started`: it starts here, and its answer
                    // ends it as any call's does.
                    true if data["waits_for"] == "answer" => {
                        if data["outcome"] == "allowed"
                            && !state.calls.contains_key(&key)
                            && let Some(node) = gated
                        {
                            drop(state);
                            let planned = planned_call(&client, &bot, node, &call).await;
                            let mut state = self.state.lock().await;
                            if let Some((name, arguments)) = planned
                                && name != reactions::TOOL
                                && name != plan::TOOL
                            {
                                let shown = shown_id(turn, &call);
                                out.update(id, tool_call(&shown, &name, &arguments, "in_progress"));
                                state.calls.insert(key, (name, arguments));
                            }
                            self.report(agent, &mut state);
                            return;
                        }
                        self.report(agent, &mut state);
                        return;
                    }
                    true if !state.lifted.remove(&key) => return,
                    _ => {}
                }
                // One denied at its gate, or whose turn stopped while it
                // waited there, never started: it ends here, as a replay or
                // a client that saw it ask shows it.
                let unstarted = !lifted && !state.calls.contains_key(&key);
                let stopped = data["denied"] == true || data["cancelled"] == true;
                let ended = match (state.calls.remove(&key), gated) {
                    (Some(known), _) => Some(known),
                    (None, Some(node)) if unstarted && stopped => {
                        drop(state);
                        let found = planned_call(&client, &bot, node, &call)
                            .await
                            .filter(|(name, _)| name != reactions::TOOL && name != plan::TOOL);
                        state = self.state.lock().await;
                        found
                    }
                    _ => None,
                };
                let Some((name, arguments)) = ended else {
                    if lifted {
                        self.report(agent, &mut state);
                    }
                    return;
                };
                let project = state.bound.as_ref().and_then(|b| b.project.clone());
                let lead_id = state.bound.as_ref().and_then(|b| b.bot_id);
                drop(state);
                // The client knows the call by its turn too: a later turn's
                // call of the same id is another.
                let shown_call = shown_id(turn, &call);
                let (mut shown, mut failed) = (String::new(), data["failed"] == true);
                let mut result = None;
                if lifted {
                    // Allowed and run as a background command, its end is
                    // the bot's to hear: the call's own part is over.
                    let ended = &data["result"];
                    shown = (ended["answer"].as_str())
                        .or(ended["output"].as_str())
                        .or(ended["detail"].as_str())
                        .unwrap_or_default()
                        .to_owned();
                } else if let Some(node) = data["node"].as_i64()
                    && let Some(item) = items(&client, &bot, &[node])
                        .await
                        .into_iter()
                        .find(|item| item["call_id"] == call.as_str())
                {
                    (shown, failed) = crate::output(&item);
                    failed |= data["failed"] == true;
                    result = Some(item);
                }
                if stopped {
                    failed = true;
                }
                let status = if failed { "failed" } else { "completed" };
                let ran = Ran {
                    call: &shown_call,
                    name: &name,
                    arguments: &arguments,
                    shown: &shown,
                    result: result.as_ref(),
                    failed,
                    workspace: &workspace,
                };
                let content = ended_content(out, id, &ran, true);
                let mut update = match unstarted {
                    // Named in full: the client may know it from nowhere else.
                    true => tool_call(&shown_call, &name, &arguments, status),
                    false => json!({"sessionUpdate": "tool_call_update",
                        "toolCallId": shown_call, "status": status}),
                };
                update["content"] = json!(content);
                out.update(id, update);
                if lifted {
                    let mut state = self.state.lock().await;
                    self.report(agent, &mut state);
                }
                // A question the lead put, taken: put to the person as a
                // form, where the client fills them in, with what its
                // result says happens meanwhile.
                if name == asks::TOOL
                    && !failed
                    && !reactions::refused_text(&shown)
                    && agent.forms.load(Ordering::Relaxed)
                    && let Some(turn) = turn
                    && let Some(ask) = asks::call(&asks::id(turn, &call), &arguments)
                {
                    // At its call, so what relates to it is told from
                    // another turn's call of the same id.
                    let mut ask = asks::settled(ask, &shown);
                    ask.node = asks::call_node(&client, &bot, &ask.id).await;
                    let mut state = self.state.lock().await;
                    self.put(agent, &mut state, ask, Some(shown_call));
                    return;
                }
                let started =
                    name == crate::served::START && !failed && shown.starts_with("Started ");
                let this = (agent.sessions.lock().ok())
                    .and_then(|sessions| sessions.get(&self.id).cloned());
                // A task the lead started: the lead session's subagent, for
                // a client that shows them.
                if started
                    && agent.t3.is_none()
                    && let Some(project) = &project
                    && let Some(task) = task_bot(project, &arguments)
                    && let Some(lead) = this
                {
                    let agent = agent.clone();
                    let linked = Some((shown_call, cut(&shown)));
                    tokio::spawn(async move { lead.adopt(&agent, &client, &task, linked).await });
                    return;
                }
                // A task of the lead's it woke with a message: its
                // subagent too, if it is not one yet.
                if name == "send_message"
                    && !failed
                    && agent.t3.is_none()
                    && self.parent.is_none()
                    && let Some(to) = (arguments["to"].as_str())
                        .map(str::trim)
                        .filter(|to| !project::is_lead(to))
                    && let Some(lead) = this.clone()
                    && let Some(lead_id) = lead_id
                {
                    let (agent, client, to) = (agent.clone(), client.clone(), to.to_owned());
                    tokio::spawn(async move {
                        if let Ok(record) = client.request("inspect", json!({"bot": to})).await
                            && record["created_by_id"].as_i64() == Some(lead_id)
                            && task(&record)
                        {
                            lead.adopt(&agent, &client, &to, None).await;
                        }
                    });
                }
                // A task the lead started opens as a thread of its own.
                if started
                    && let Some(project) = project
                    && agent.t3.is_some()
                    && let Some(session) = this
                {
                    self.state.lock().await.opening += 1;
                    let agent = agent.clone();
                    tokio::spawn(async move {
                        let (opener, thread) = (agent.clone(), session.cwd.clone());
                        let session_id = session.id.clone();
                        let opening = tokio::spawn(async move {
                            let at = Where {
                                project: &project,
                                workspace: &workspace,
                                thread: &thread,
                            };
                            let session = &session_id;
                            let call = &shown_call;
                            open_task(&opener, session, &client, &at, &arguments, call).await;
                        });
                        // The work waits for its tasks' threads, not for
                        // ever: one still opening opens on its own.
                        let _ = tokio::time::timeout(OPENING, opening).await;
                        let mut state = session.state.lock().await;
                        state.opening -= 1;
                        if state.opening == 0 {
                            for update in std::mem::take(&mut state.held) {
                                agent.out.update(&session.id, update);
                            }
                        }
                    });
                }
            }
            "approval_requested" | "approval_asked" => {
                if event["event"] == "approval_requested" {
                    state.gated.extend(planned(event));
                }
                // Calls announced only for the reviewer, as in auto mode,
                // wait on no person: nothing to list.
                if event["event"] == "approval_requested"
                    && !(data["calls"].as_array().into_iter().flatten()).any(for_person)
                {
                    return;
                }
                drop(state);
                self.approvals(agent, &client, &bot, turn).await;
            }
            "turn_finished" => {
                if state.running.is_some() && state.running != turn {
                    return;
                }
                let (reason, error) = stop_reason(data);
                let unfinished = if reason == "cancelled" {
                    "cancelled"
                } else {
                    "failed"
                };
                state.end_calls(out, id, Some(unfinished));
                // What the work asked of the person and was not answered
                // is taken back with it.
                let stale: Vec<i64> = (state.asking.iter())
                    .filter(|(_, w)| w.holds.is_some() && w.holds == turn)
                    .map(|(request, _)| *request)
                    .collect();
                for request in stale {
                    state.asking.remove(&request);
                    out.withdraw(request);
                }
                state.running = None;
                let mut now = self.snapshot(&state);
                // With a prompt in line it runs on: that prompt's turn's
                // end is the one it reports.
                if now["state"] == "idle" {
                    now["stopReason"] = json!(reason);
                    if let Some(error) = error {
                        now["error"] = error;
                    }
                }
                self.say_state(agent, &mut state, now);
            }
            "message_ended" => {
                // A message this session sent that ended in line, withdrawn
                // or failed before any turn took it in: the work it was
                // to start ended so. One queued behind a running turn is
                // that turn's to end.
                let ended = event["message"].as_i64();
                let mut was_work = false;
                if let Some(ended) = ended {
                    self.left_line(agent, &mut state, ended, false);
                    // In line, whoever sent it: a task's follow-up the
                    // session found waiting is its work as much as its own
                    // prompts.
                    was_work |= state.queued.remove(&ended);
                    // Perhaps one of the prompts still being sent: its
                    // answer ends its work so, and reports it.
                    if !state.sent.contains(&ended) && state.sending > 0 {
                        state.ended_early.insert(ended, data.clone());
                        was_work = false;
                    }
                    was_work |= state.sent.remove(&ended);
                }
                if was_work && state.running.is_none() {
                    let mut now = self.snapshot(&state);
                    // Unless another of its prompts is still in line.
                    if now["state"] == "idle" {
                        ended_in_line(&mut now, data);
                    }
                    self.say_state(agent, &mut state, now);
                }
            }
            "deleted" => {
                let gone = format!("{bot} was deleted");
                if state.running.take().is_some() {
                    state.end_calls(out, id, Some("failed"));
                    let mut now = self.snapshot(&state);
                    now["stopReason"] = json!("error");
                    now["error"] = json!({"code": FAILED, "message": gone});
                    self.say_state(agent, &mut state, now);
                } else {
                    out.update(
                        id,
                        json!({"sessionUpdate": "notice", "severity": "warning", "title": gone}),
                    );
                }
                // A task removed is done: its session is not followed on,
                // so another bot made under its name is not taken for it.
                if self.parent.is_some() {
                    let (agent, child) = (agent.clone(), self.id.clone());
                    tokio::spawn(async move { agent.forget(&child) });
                }
            }
            _ => {}
        }
    }

    /// A message the session did not send, by its number and node: from
    /// the lead, for a task's session, as the lead's message to it; else
    /// as the session's next message, as one the lookout sent. The
    /// question it answers, when it is the person's answer to one
    /// ([`asks::answer_of`]), as every window reads it: a pick in a window
    /// or another client.
    async fn show_message(
        &self,
        out: &Out,
        client: &Client,
        bot: &str,
        message: i64,
        node: i64,
        data: &Value,
    ) -> Option<String> {
        let item = items(client, bot, &[node]).await.into_iter().next()?;
        let text = crate::text(&item);
        let answers = asks::answer_of(&text, item["from"].as_str()).map(str::to_owned);
        if reactions::is_reaction(&text) {
            return answers;
        }
        let Some(content) = said(&item, text) else {
            return answers;
        };
        let messaged = user_id(bot, Some(message));
        let update = match &self.parent {
            Some((parent, lead)) if data["from"]["bot"] == lead.as_str() => {
                json!({"sessionUpdate": "session_message", "messageId": messaged,
                    "senderSessionId": parent, "content": content})
            }
            _ => {
                json!({"sessionUpdate": "user_message", "messageId": messaged, "content": content})
            }
        };
        out.update(&self.id, update);
        answers
    }

    /// The calls of `turn` waiting for the person, and those a message
    /// lifted past their turn (listed with a handle, as their steps are),
    /// each put to them once: the gate it waits on is the person's
    /// (`ask`), or the judge handed it over (`auto`).
    async fn approvals(
        &self,
        agent: &Arc<Agent>,
        client: &Arc<Client>,
        bot: &str,
        turn: Option<i64>,
    ) {
        // Every page: a round's calls are listed together, and the later
        // ones are not announced again.
        let mut listed = Vec::new();
        let mut after = 0;
        loop {
            let Ok(mut page) = client
                .request(
                    "approvals",
                    json!({"bot": bot, "after": after, "limit": 64}),
                )
                .await
            else {
                break;
            };
            if let Value::Array(calls) = page["approvals"].take() {
                listed.extend(calls);
            }
            match page["next_after"].as_i64() {
                Some(next) => after = next,
                None => break,
            }
        }
        for call in &listed {
            let lifted = call["handle"].is_string();
            if (call["turn"].as_i64() != turn && !lifted) || !for_person(call) {
                continue;
            }
            let key = asked_key(
                call["turn"].as_i64(),
                call["call_id"].as_str().unwrap_or(""),
                &call["request"].to_string(),
            );
            if !self.state.lock().await.asked.insert(key) {
                continue;
            }
            let Some(session) = (agent.sessions.lock().ok()).and_then(|s| s.get(&self.id).cloned())
            else {
                return;
            };
            let (agent, client, bot, call) =
                (agent.clone(), client.clone(), bot.to_owned(), call.clone());
            tokio::spawn(async move { ask(&agent, &session, &client, &bot, &call).await });
        }
    }
}

impl Session {
    /// The lead's questions from before this thread followed it, put up
    /// to its turn `newest` and still open, each put to the person as a
    /// form, the oldest first, once a session. A client that comes late,
    /// after the lead went on to other turns, is put every question still
    /// waiting on the person, however old, as Sonny's windows show them.
    async fn questions(&self, agent: &Arc<Agent>, client: &Arc<Client>, bot: &str, newest: i64) {
        let Some((mut open, mut unread)) = open_asks(client, bot, newest).await else {
            self.state.lock().await.heard = None;
            return;
        };
        let mut state = self.state.lock().await;
        // What the live follow heard while they were read: one settled
        // meanwhile is not put, and one answered meanwhile waits on that
        // answer as the rest answered in line do.
        let heard = state.heard.take().unwrap_or_default();
        // One whose answer left the line meanwhile is open again if taken
        // back unread, and answered if read.
        unread.retain(|(message, ask)| match heard.left.get(message) {
            Some(read) => {
                if !read {
                    open.push(ask.clone());
                }
                false
            }
            None => true,
        });
        open.retain(|ask| {
            let answer = (state.in_line.values()).find(|answer| answer.answers(ask));
            if let Some(answer) = answer {
                unread.push((answer.message, ask.clone()));
            }
            answer.is_none()
        });
        let settled = |ask: &asks::Ask| {
            (heard.settled.iter()).any(|(node, call)| asks::about(ask, *node, call))
        };
        open.retain(|ask| !settled(ask));
        unread.retain(|(_, ask)| !settled(ask));
        // Those answered and not read yet wait on that answer: put should
        // it be taken back unread.
        for (message, ask) in unread {
            if state.asked.insert(ask.id.clone()) {
                state
                    .unread
                    .entry(message)
                    .or_default()
                    .push(ask.id.clone());
                state.put.insert(ask.id.clone(), (ask, None));
            }
        }
        for ask in open {
            self.put(agent, &mut state, ask, None);
        }
    }

    /// Put question `ask`, the bound lead's, to the person as a form, once
    /// a session, `call` the call it came in when heard live, and send
    /// their answer to that lead.
    fn put(&self, agent: &Arc<Agent>, state: &mut State, ask: asks::Ask, call: Option<String>) {
        if state.stopped || !state.asked.insert(ask.id.clone()) {
            return;
        }
        let Some(lead) = (state.bound.as_ref()).map(|b| (b.bot.clone(), b.bot_id)) else {
            return;
        };
        let asked = state.form(&agent.out, &ask.id, form(&self.id, &ask, call.as_deref()));
        state.put.insert(ask.id.clone(), (ask.clone(), call));
        let (agent, session) = (agent.clone(), self.id.clone());
        tokio::spawn(async move { elicit(asked, &agent, &session, lead, &ask).await });
    }

    /// The person's answers that left the line in `message`: `read` by a
    /// turn, their questions are answered; taken back unread, each is put
    /// again, as its card in a window opens again.
    fn left_line(&self, agent: &Arc<Agent>, state: &mut State, message: i64, read: bool) {
        state.in_line.remove(&message);
        if let Some(heard) = &mut state.heard {
            heard.left.entry(message).or_insert(read);
        }
        let Some(asked) = state.unread.remove(&message) else {
            return;
        };
        for id in asked {
            let Some((ask, call)) = state.put.remove(&id) else {
                continue;
            };
            if !read {
                state.asked.remove(&id);
                self.put(agent, state, ask, call);
            }
        }
    }
}

impl Session {
    /// The lead's tasks that still matter when its session comes, as its
    /// subagents: each running, or with a question open however long it
    /// has been idle.
    async fn adopt_tasks(
        self: &Arc<Self>,
        agent: &Arc<Agent>,
        client: &Client,
        lead_id: i64,
    ) -> bool {
        let Ok(tasks) = tasks_of(client, lead_id).await else {
            return false;
        };
        let lead = (self.state.lock().await.bound.as_ref()).map(|b| b.bot.clone());
        let project = lead.as_deref().and_then(project::lead_project);
        // Those with a message still in line, as a new task's brief
        // waiting for room: they run once the daemon takes it in.
        let waiting = match project {
            Some(project) => in_line(client, &format!("{}.*", glob_literal(project))).await,
            None => InLine::default(),
        };
        // Those idle with a question open, every one however old, as the
        // window counts them: one read of the project's.
        let idle = |task: &Value| task["running_turn"].is_null();
        let names: HashSet<&str> = (tasks.iter())
            .filter(|task| idle(task))
            .filter_map(|task| task["name"].as_str())
            .collect();
        let asking = match project {
            Some(project) if !names.is_empty() => {
                let pattern = format!("{}.*", glob_literal(project));
                crate::needs::scan_all(client, &pattern, |bot| names.contains(bot)).await
            }
            _ => None,
        };
        let mut complete = true;
        let mut asking = asking;
        for task in &tasks {
            let Some(name) = task["name"].as_str() else {
                continue;
            };
            let queued = task["bot_id"]
                .as_i64()
                .is_some_and(|id| waiting.bots.contains(&id));
            let running = !idle(task) || queued;
            // One closed, by itself or its lead, with no turn since, is
            // done: it has nothing open.
            if crate::resolved::done(crate::resolved::closed(task), running) {
                continue;
            }
            if !running {
                match asking.as_mut().and_then(|batch| batch.take(name)) {
                    None => {
                        complete = false;
                        continue;
                    }
                    Some(read) if read.asks.is_empty() => continue,
                    Some(_) => {}
                }
            }
            self.adopt(agent, client, name, None).await;
        }
        complete
    }

    /// Show `task`, a task the lead started, as the lead session's
    /// subagent: announced, its brief as the lead's message to it, then
    /// followed in a session of its own, which takes only `session/cancel`
    /// and answers to what Sonny asks there. `call`, the lead's
    /// `start_task` call that started it, with what it said, links to it.
    async fn adopt(
        self: &Arc<Self>,
        agent: &Arc<Agent>,
        client: &Client,
        task: &str,
        call: Option<(String, String)>,
    ) {
        let Ok(record) = client.request("inspect", json!({"bot": task})).await else {
            return;
        };
        let Some(bot_id) = record["bot_id"].as_i64() else {
            return;
        };
        if !(agent.sessions.lock())
            .is_ok_and(|s| s.get(&self.id).is_some_and(|o| Arc::ptr_eq(o, self)))
        {
            return;
        }
        // Its own under this session: another session on the same lead
        // follows the task in a session of its own.
        let child = format!("{}/{}", self.id, lead_session(task, bot_id, client.store()));
        let workspace = record["workspace"].as_str().unwrap_or_default().to_owned();
        let Some(lead) = (self.state.lock().await.bound.as_ref()).map(|b| b.bot.clone()) else {
            return;
        };
        let known = self
            .children
            .lock()
            .map_or(true, |c| c.contains_key(&child));
        let out = &agent.out;
        if !known {
            let cwd = Some(&workspace).filter(|w| Path::new(w).is_absolute());
            let announced = json!({"sessionId": child, "title": task, "cwd": cwd,
                "capabilities": {"cancel": {}}});
            if let Ok(mut children) = self.children.lock() {
                children.insert(child.clone(), announced.clone());
            }
            let mut update = announced;
            update["sessionUpdate"] = json!("subagent_update");
            out.update(&self.id, update);
        }
        if let Some((call, said)) = call {
            out.update(
                &self.id,
                json!({"sessionUpdate": "tool_call_update", "toolCallId": call,
                "content": [text_content(&said), {"type": "session", "sessionId": child}]}),
            );
        }
        if known {
            return;
        }
        let session = Arc::new(Session {
            id: child.clone(),
            cwd: PathBuf::from(&workspace),
            parent: Some((self.id.clone(), lead)),
            state: AsyncMutex::new(State::default()),
            follower: Mutex::new(None),
            switching: AsyncMutex::new(()),
            children: Mutex::new(BTreeMap::new()),
        });
        // Only while this session is open: one closed or replaced since
        // has no subagents.
        let registered = agent.sessions.lock().is_ok_and(|mut sessions| {
            let open = (sessions.get(&self.id)).is_some_and(|open| Arc::ptr_eq(open, self));
            if open {
                sessions.insert(child.clone(), session.clone());
            }
            open
        });
        if !registered {
            return;
        }
        // What it was sent that is still in line, its brief or a later
        // message, is the subagent's to take back on cancel.
        let waiting = in_line(client, task).await;
        session.state.lock().await.queued.extend(waiting.messages);
        // Its brief, the first message it was sent, as the lead's to it.
        if let Some((first, brief)) = brief(client, task).await {
            session.state.lock().await.sent.insert(first);
            out.update(
                &child,
                json!({"sessionUpdate": "session_message", "messageId": user_id(task, Some(first)),
                "senderSessionId": self.id, "content": [{"type": "text", "text": brief}]}),
            );
        }
        let pinned = t3::Pinned {
            bot: task.to_owned(),
            bot_id: Some(bot_id),
            store: client.store().map(str::to_owned),
        };
        if bind_task(session.clone(), agent.clone(), pinned)
            .await
            .is_err()
        {
            // Not followed: its state is not known.
            let mut state = session.state.lock().await;
            let mut now = state.snapshot(&BTreeMap::new());
            now["state"] = json!("unknown");
            session.say_state(agent, &mut state, now);
            return;
        }
        // One that worked before it was shown: its last reply.
        if session.state.lock().await.running.is_none() {
            session.say_last(agent).await;
        }
        let mut state = session.state.lock().await;
        session.report(agent, &mut state);
    }

    /// Replay the bot's history, from its start, as the session's: the
    /// messages, the bot's replies and its calls as they ended. What only
    /// described its state then (its states, notices, options) is not
    /// history.
    /// What could not be read fails the replay: a transcript cut short
    /// is not shown as whole.
    async fn replay(&self, out: &Out) -> Result<(), String> {
        let (client, bot) = {
            let state = self.state.lock().await;
            let Some(bound) = &state.bound else {
                return Ok(());
            };
            (bound.client.clone(), bound.bot.clone())
        };
        // Its nodes up to where the live follow took over, newest first as
        // the daemon lists them: only their ids are kept, and the items
        // are read a page at a time, oldest first.
        let upto = self.state.lock().await.upto;
        let mut nodes: Vec<(i64, i64)> = Vec::new();
        // The folder each turn ran in: a lead that moved, or a fork's
        // inherited turns, ran elsewhere than the bot is now.
        let mut folders: HashMap<i64, String> = HashMap::new();
        let mut from = Value::Null;
        loop {
            let page = client
                .request(
                    "history_nodes",
                    json!({"bot": bot, "from": from, "limit": 200}),
                )
                .await
                .map_err(|e| e.to_string())?;
            nodes.extend(
                (page["nodes"].as_array().into_iter().flatten())
                    .filter_map(|n| Some((n["node"].as_i64()?, n["turn"].as_i64()?)))
                    .filter(|(node, _)| upto.is_none_or(|upto| *node <= upto)),
            );
            for listed in page["workspaces"].as_array().into_iter().flatten() {
                let Some(folder) = listed["folder"].as_str() else {
                    continue;
                };
                for turn in listed["turns"].as_array().into_iter().flatten() {
                    if let Some(turn) = turn.as_i64() {
                        folders.insert(turn, folder.to_owned());
                    }
                }
            }
            from = page["next_from"].clone();
            if from.is_null() {
                break;
            }
        }
        nodes.reverse();
        let turns: HashMap<i64, i64> = nodes.iter().copied().collect();
        let workspace = (self.state.lock().await.bound.as_ref())
            .map(|b| b.workspace.clone())
            .unwrap_or_default();
        let mut history = History {
            out,
            session: &self.id,
            bot: &bot,
            workspace: &workspace,
            folders: &folders,
            calls: HashMap::new(),
            parts: HashMap::new(),
            replies: VecDeque::new(),
        };
        let mut next = 0;
        while next < nodes.len() {
            let chunk: Vec<i64> = (nodes[next..(next + 100).min(nodes.len())].iter())
                .map(|(node, _)| *node)
                .collect();
            let read = client
                .request("history_items", json!({"bot": bot, "nodes": chunk}))
                .await
                .map_err(|e| e.to_string())?;
            // Fewer than asked when they are large.
            let Some(items) = read["items"].as_array().filter(|items| !items.is_empty()) else {
                return Err("the history read came back empty".into());
            };
            next += items.len();
            // The plans its scripts made, as the same calls made directly.
            let (mut steps, _) = crate::needs::read_entries_steps(&client, &bot, items).await;
            for entry in items {
                let Some(node) = entry["node"].as_i64() else {
                    continue;
                };
                for step in steps.remove(&node).unwrap_or_default() {
                    if step["type"] == "function_call" && step["name"] == plan::TOOL {
                        let arguments = (step["arguments"].as_str())
                            .and_then(|a| serde_json::from_str(a).ok())
                            .unwrap_or(Value::Null);
                        out.replayed(&self.id, plan_update(&bot, &arguments));
                    }
                }
                let Some(turn) = turns.get(&node) else {
                    continue;
                };
                let Some(raw) = entry.get("item") else {
                    if entry["error"] == "item_too_large" {
                        out.replayed(
                            &self.id,
                            json!({"sessionUpdate": "notice", "severity": "warning",
                            "title": crate::oversized_history_notice(node)}),
                        );
                    }
                    continue;
                };
                // The message it holds by its handle, the bot it was sent
                // to and its number: a fork's history keeps its source's.
                let handle = entry["handle"].as_str();
                for item in crate::responses(raw) {
                    history.item(*turn, node, &item, handle);
                }
            }
        }
        // Older than any the live follow showed meanwhile.
        let mut state = self.state.lock().await;
        let by = state.bound.as_ref().and_then(|bound| bound.bot_id);
        let live: Vec<_> = state.replies.drain(..).collect();
        let replayed = (history.replies.into_iter()).map(|(id, node, first)| (id, by, node, first));
        for reply in replayed.chain(live) {
            if state.replies.len() == REPLIES {
                state.replies.pop_front();
            }
            state.replies.push_back(reply);
        }
        Ok(())
    }
}

/// A message's content as the client is shown it: its words, with the
/// pictures they do not name labeled as the window labels them
/// (`[Image #1]`), since history keeps no picture's bytes. None for one
/// with neither.
fn said(item: &Value, text: String) -> Option<Value> {
    let text = crate::attach::labeled(&text, crate::attach::pictures_in(item));
    (!text.is_empty()).then(|| json!([{"type": "text", "text": text}]))
}

/// A task's session bound to its task, behind a box: a lead's session
/// that binds adopts its tasks, whose sessions bind.
fn bind_task(
    session: Arc<Session>,
    agent: Arc<Agent>,
    task: t3::Pinned,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>> {
    Box::pin(async move { session.bind(&agent, Some(task), &project::Pick::Last).await })
}

/// A bot's history as it is replayed: its calls not ended yet, and the
/// part of each turn its words are in.
struct History<'a> {
    out: &'a Out,
    session: &'a str,
    bot: &'a str,
    /// The bot's folder now, for a turn whose own is not known.
    workspace: &'a str,
    /// The folder each turn ran in.
    folders: &'a HashMap<i64, String>,
    calls: HashMap<String, (i64, String, Value)>,
    parts: HashMap<i64, u32>,
    /// The bot's latest replies shown, at most [`REPLIES`], oldest first,
    /// by id, node and first line: a client may react to them as to live
    /// ones.
    replies: VecDeque<(String, i64, String)>,
}

impl History<'_> {
    fn item(&mut self, turn: i64, node: i64, item: &Value, message: Option<&str>) {
        let part = *self.parts.get(&turn).unwrap_or(&0);
        match item["type"].as_str() {
            Some("function_call") => {
                self.parts.insert(turn, part + 1);
                let (Some(call), Some(name)) = (item["call_id"].as_str(), item["name"].as_str())
                else {
                    return;
                };
                let arguments = (item["arguments"].as_str())
                    .and_then(|arguments| serde_json::from_str(arguments).ok())
                    .unwrap_or(Value::Null);
                if name == reactions::TOOL {
                    return;
                }
                if name == plan::TOOL {
                    self.out
                        .replayed(self.session, plan_update(self.bot, &arguments));
                    return;
                }
                let shown = shown_id(Some(turn), call);
                self.out.replayed(
                    self.session,
                    tool_call(&shown, name, &arguments, "in_progress"),
                );
                self.calls
                    .insert(call.to_owned(), (turn, name.to_owned(), arguments));
            }
            Some("function_call_output") => {
                let Some(call) = item["call_id"].as_str() else {
                    return;
                };
                let Some((turn, name, arguments)) = self.calls.remove(call) else {
                    return;
                };
                let (shown, failed) = crate::output(item);
                let shown_call = shown_id(Some(turn), call);
                let ran = Ran {
                    call: &shown_call,
                    name: &name,
                    arguments: &arguments,
                    shown: &shown,
                    result: Some(item),
                    failed,
                    workspace: (self.folders.get(&turn)).map_or(self.workspace, String::as_str),
                };
                // The file as it is now is not the one the call left: an
                // edit replays as what it said.
                let content = ended_content(self.out, self.session, &ran, false);
                let status = if failed { "failed" } else { "completed" };
                self.out.replayed(
                    self.session,
                    json!({"sessionUpdate": "tool_call_update", "toolCallId": shown_call,
                    "status": status, "content": content}),
                );
            }
            _ if item["role"] == "user" => {
                let text = crate::text(item);
                if reactions::is_reaction(&text) {
                    return;
                }
                let Some(content) = said(item, text) else {
                    return;
                };
                let Some(message) = message else { return };
                self.out.replayed(
                    self.session,
                    json!({"sessionUpdate": "user_message",
                    "messageId": message, "content": content}),
                );
            }
            _ if item["role"] == "assistant" => {
                let text = crate::text(item);
                if text.is_empty() {
                    return;
                }
                let id = message_id(self.bot, Some(turn), part);
                self.out.replayed(
                    self.session,
                    json!({"sessionUpdate": "agent_message",
                    "messageId": id, "content": [{"type": "text", "text": text}]}),
                );
                if self.replies.len() == REPLIES {
                    self.replies.pop_front();
                }
                self.replies.push_back((id, node, first_line(&text)));
            }
            _ => {}
        }
    }
}

/// The questions `bot` put in its turns up to `upto` that still wait on
/// the person, the oldest first, as they were asked, and apart those
/// answered whose answer waits unread in its line: every one, however
/// old, as the shared reader reads them for Sonny's windows. A later
/// turn's asks are left to the live follow, which puts each with the call
/// it came in.
async fn open_asks(
    client: &Client,
    bot: &str,
    upto: i64,
) -> Option<(Vec<asks::Ask>, Vec<(i64, asks::Ask)>)> {
    let read = crate::needs::scan_recover(client, bot).await?;
    let in_line = read.in_line.unwrap_or_default();
    let (mut open, mut unread) = (Vec::new(), Vec::new());
    let asked = (read.seen.asks.into_iter())
        .filter(|ask| asks::turn_of(&ask.id).is_none_or(|turn| turn <= upto));
    for ask in asked {
        match in_line.iter().find(|answer| answer.answers(&ask)) {
            Some(answer) => unread.push((answer.message, ask)),
            None => open.push(ask),
        }
    }
    Some((open, unread))
}

/// The turn of `bot`'s newest history node: the one running, or the
/// last it ran. None with no history, or none read.
async fn newest_turn(client: &Client, bot: &str) -> Option<i64> {
    let newest = client
        .request("history_nodes", json!({"bot": bot, "limit": 1}))
        .await
        .ok()?;
    newest["nodes"][0]["turn"].as_i64()
}

/// Where a thread binding `bot` starts its replay, in Unix ms, and the
/// messages in line as it starts. The replay settles the work still open
/// that the thread shows: the running turn and its calls, calls lifted
/// out of earlier turns that still wait on a verdict or an answer, and
/// the line. So it starts where the oldest of that work started, read
/// from the daemon now, as a Kubernetes client lists what exists and then
/// watches from there rather than from the start of the log; with none
/// open, from now. The line before that start is read whole. A bot's
/// first event would replay all it ever did, which for a long-lived lead
/// takes longer than the bind waits for.
///
/// A command an ended turn left running, background, terminal or
/// detached (a lifted call its gate allowed runs as one too), is not
/// work the thread shows: its call ended with its handle, and its end
/// is the bot's to hear, never an event of that call. So its turn does
/// not set the start, however old: a lead's standing loop would replay
/// every day it has run.
async fn replay_from(client: &Client, bot: &str) -> Result<(i64, HashSet<i64>), String> {
    // Read first: what starts after this is in the replay however it ends.
    let now = now_ms();
    let record = client
        .request("inspect", json!({"bot": bot}))
        .await
        .map_err(|e| e.to_string())?;
    let mut open: HashSet<i64> = record["running_turn"].as_i64().into_iter().collect();
    let mut after = Value::Null;
    loop {
        let page = client
            .request("processes", json!({"bot": bot, "after": after}))
            .await
            .map_err(|e| e.to_string())?;
        let processes = page["processes"].as_array().into_iter().flatten();
        open.extend(
            processes
                .filter(|process| shown_open(process))
                .filter_map(|process| process["turn"].as_i64()),
        );
        after = page["next_after"].clone();
        if after.is_null() {
            break;
        }
    }
    let mut since = now;
    for turn in open {
        let page = client
            .request("turns", json!({"bot": bot, "after": turn - 1, "limit": 1}))
            .await
            .map_err(|e| e.to_string())?;
        let started = (page["turns"].as_array().into_iter().flatten())
            .find(|listed| listed["message"].as_i64() == Some(turn))
            .and_then(|listed| listed["started_ms"].as_i64());
        // A turn open with no start known: all of the bot's events.
        since = since.min(started.unwrap_or(0));
    }
    let mut in_line = HashSet::new();
    let mut after = 0;
    loop {
        let page = client
            .request(
                "messages",
                json!({"bot": bot, "waiting": true, "after": after, "limit": 256}),
            )
            .await
            .map_err(|e| e.to_string())?;
        let messages = page["messages"].as_array().into_iter().flatten();
        in_line.extend(messages.filter_map(|message| message["message"].as_i64()));
        match page["next_after"].as_i64() {
            Some(next) => after = next,
            None => break,
        }
    }
    Ok((since, in_line))
}

/// Whether `process`, as the daemon's `processes` lists it, is work a
/// thread shows open: a call a message lifted that still waits on its
/// verdict or its client's answer (`kind` `call`). A command running,
/// background, terminal or detached, is not.
fn shown_open(process: &Value) -> bool {
    process["kind"].as_str().unwrap_or("call") == "call"
}

/// Submit `asked`; a keyed one sent again that differs from its first
/// only in what Sonny chose for it, how it goes or the folder it moves to,
/// goes again as the first went, so the daemon checks the rest and
/// answers with the message the key sent. A retry naming no folder goes
/// where the first went; a delivery is one of two.
async fn submit_again(
    client: &Client,
    mut asked: Value,
    keyed: bool,
) -> Result<Value, agent_client::Error> {
    for _ in 0..2 {
        let error = match client.request("submit", asked.clone()).await {
            Err(error) if keyed && error.code == "idempotency_conflict" => error,
            other => return other,
        };
        let field = (error.facts.as_deref())
            .and_then(|facts| facts.get("field"))
            .and_then(Value::as_str);
        match field {
            Some("workspace") => {
                if let Some(asked) = asked.as_object_mut() {
                    asked.remove("workspace");
                }
            }
            Some("delivery") => {
                let other = if asked["delivery"] == "queue" {
                    "steer"
                } else {
                    "queue"
                };
                asked["delivery"] = json!(other);
            }
            _ => return Err(error),
        }
    }
    client.request("submit", asked).await
}

/// How work a message was to start ended when the message ended in line
/// (`message_ended`'s `data`): withdrawn, or failed.
fn ended_in_line(now: &mut Value, data: &Value) {
    match data["status"].as_str() {
        Some("withdrawn") => now["stopReason"] = json!("cancelled"),
        _ => {
            now["stopReason"] = json!("error");
            now["error"] = json!({"code": FAILED,
                "message": data["error"].as_str().unwrap_or("the message failed")});
        }
    }
}

/// The message `event` takes out of line: one a turn took in, as its
/// own or a steer, or one that ended before any did.
fn out_of_line(event: &Value) -> Option<i64> {
    match event["event"].as_str() {
        Some("accepted") => event["turn"].as_i64(),
        Some("steered") => event["data"]["message"].as_i64(),
        Some("message_ended") => event["message"].as_i64(),
        _ => None,
    }
}

/// The line as `event` leaves it, from the events before the live
/// cursor: what came into it there and is in it still (`joined`), and
/// which of the messages known `waiting` left it (`left`). Only what is
/// in line is kept, however many came and went before.
fn line_seen(
    event: &Value,
    waiting: &HashSet<i64>,
    joined: &mut HashSet<i64>,
    left: &mut HashSet<i64>,
) {
    if event["event"] == "queued"
        && let Some(message) = event["message"].as_i64()
    {
        joined.insert(message);
    }
    if let Some(message) = out_of_line(event) {
        joined.remove(&message);
        if waiting.contains(&message) {
            left.insert(message);
        }
    }
}

/// The turn running after `event`, a bot's, when `open` ran before it.
fn turn_open(open: Option<i64>, event: &Value) -> Option<i64> {
    let turn = event["turn"].as_i64();
    match event["event"].as_str() {
        Some("accepted") if turn.is_some() => turn,
        Some("turn_finished") if turn == open => None,
        _ => open,
    }
}

/// The messages still in line, queued or ready to run once the daemon
/// has room, and the bots they wait for, by id.
#[derive(Default)]
struct InLine {
    messages: HashSet<i64>,
    bots: HashSet<i64>,
}

/// The messages still in line for `bots`, a bot's name or a GLOB pattern.
async fn in_line(client: &Client, bots: &str) -> InLine {
    let mut found = InLine::default();
    let mut after = 0;
    loop {
        let asked = json!({"bot": bots, "after": after, "limit": 256, "waiting": true});
        let Ok(page) = client.request("messages", asked).await else {
            return found;
        };
        for row in page["messages"].as_array().into_iter().flatten() {
            found.messages.extend(row["message"].as_i64());
            found.bots.extend(row["bot_id"].as_i64());
        }
        match page["next_after"].as_i64() {
            Some(next) => after = next,
            None => return found,
        }
    }
}

/// `text` as a GLOB pattern that matches it alone.
fn glob_literal(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '*' | '?' | '[' => format!("[{c}]"),
            c => c.to_string(),
        })
        .collect()
}

fn now_ms() -> i64 {
    (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH))
        .map_or(0, |d| d.as_millis() as i64)
}

/// The form fields a question's pick and the person's own words are in.
const PICK: &str = "pick";
const WORDS: &str = "words";

/// A question the lead put, as a form that says what its card in Sonny's
/// window says, in the card's order ([`asks::says`]): the question, why,
/// what a yes covers and what happens meanwhile, then one pick among its
/// options, each by its number and label as the card shows it, the one
/// recommended marked so. Words answer it too, as typed under the card:
/// beside a pick, or for a step only the person can take, how it went.
fn form(session: &str, ask: &asks::Ask, call: Option<&str>) -> Value {
    let (mut message, mut options) = (String::new(), Vec::new());
    for said in asks::says(ask, now_ms() / 1000) {
        match said {
            asks::Said::Question(question) => message.push_str(question),
            asks::Said::Why(why) if !why.is_empty() => message.push_str(&format!("\n\n{why}")),
            asks::Said::Why(_) => {}
            asks::Said::Covers(covers) => message.push_str(&format!("\n{covers}")),
            asks::Said::Choice {
                at,
                label,
                recommended,
                explanation,
            } => {
                let mark = if recommended { asks::RECOMMENDED } else { "" };
                let mut option = json!({"const": (at + 1).to_string(),
                    "title": format!("{}{label}{mark}", asks::number(at))});
                if !explanation.is_empty() {
                    option["description"] = json!(explanation);
                }
                options.push(option);
            }
            asks::Said::Meanwhile(words) => {
                let words: String = words.into_iter().map(|(text, _)| text).collect();
                message.push_str(&format!("\n\n{words}"));
            }
        }
    }
    let schema = match options.is_empty() {
        true => json!({"type": "object", "required": [WORDS],
            "properties": {WORDS: {"type": "string", "title": "Say how it went"}}}),
        false => json!({"type": "object", "properties": {
            PICK: {"type": "string", "title": "Pick one", "oneOf": options},
            WORDS: {"type": "string", "title": "Or type your answer"}}}),
    };
    let mut params = json!({"sessionId": session, "mode": "form", "message": message,
        "requestedSchema": schema});
    if let Some(call) = call {
        params["toolCallId"] = json!(call);
    }
    params
}

/// Put a question the lead asked to the person as a form, and send their
/// pick to that lead, by its name and identity, as their answer, once,
/// whichever window answers first.
/// A pick by someone the client names is that person's words, as their
/// prompts are: the lead reads it, but it answers nothing in Sonny's
/// windows, where only the person answers.
async fn elicit(
    asked: oneshot::Receiver<Value>,
    agent: &Agent,
    session: &str,
    (bot, bot_id): (String, Option<i64>),
    ask: &asks::Ask,
) {
    let Some(answer) = Out::answer_to(asked).await else {
        return;
    };
    // Declined or dismissed: the question stays open, there and in
    // Sonny's windows.
    if answer["action"] != "accept" {
        return;
    }
    let Some(typed) = typed(ask, &answer["content"]) else {
        return;
    };
    // Someone named by a name the daemon would not take: their pick is
    // nobody's answer, least of all the person's.
    let Ok(person) = person(&answer) else {
        return;
    };
    // Through the thread's connection as it is now: the one the question
    // came on may have dropped while the person chose.
    let session = (agent.sessions.lock().ok()).and_then(|s| s.get(session).cloned());
    let Some(session) = session else { return };
    let Some(client) = (session.state.lock().await.bound.as_ref()).map(|b| b.client.clone()) else {
        return;
    };
    let _ = send_pick(&client, (&bot, bot_id), ask, typed, person).await;
}

/// What a form's `content` answers `ask` with, as the window sends what
/// is typed under its card: the pick, else the words written.
fn typed<'a>(ask: &asks::Ask, content: &'a Value) -> Option<&'a str> {
    let picked = content[PICK]
        .as_str()
        .filter(|picked| asks::picks(ask, picked));
    let words = content[WORDS]
        .as_str()
        .map(str::trim)
        .filter(|words| !words.is_empty());
    picked.or(words)
}

/// The pick or words `typed` of `person` (the person when none) on
/// `bot`'s question `ask`, sent as their answer: whether it went. A form may wait
/// in the client for days, and the person may have answered the question
/// since, in a window or another client: read as it goes, nothing goes to
/// one answered already ([`crate::repick`]). Each goes once, under one
/// request id however often a client sends it: the person's the one every
/// window sends theirs under, anyone else's their own, so another's pick
/// never takes the person's place.
async fn send_pick(
    client: &Client,
    (bot, bot_id): (&str, Option<i64>),
    ask: &asks::Ask,
    typed: &str,
    person: Option<&str>,
) -> Result<bool, String> {
    let ask = match crate::repick::check(client, bot, ask).await {
        crate::repick::Verdict::Send(ask) => *ask,
        _ => return Ok(false),
    };
    let mut submitted = json!({"bot": bot, "bot_id": bot_id, "delivery": "steer",
        "prompt": asks::answer(&ask, typed)});
    match person {
        Some(person) => {
            submitted["person"] = json!(person);
            let key = format!("{} {person}", ask.id);
            asks::relate_answer(client, bot, &ask.id, ask.node, &mut submitted).await?;
            (crate::submit_once(client, &key, submitted).await).map_err(|e| e.to_string())?;
        }
        None => {
            crate::answer_once(client, &ask.id, ask.node, submitted).await?;
        }
    }
    Ok(true)
}

/// Whether `call`, as the daemon lists or announces it, waits on the
/// person: the gate it waits on is theirs, or the reviewer handed it over.
fn for_person(call: &Value) -> bool {
    let asked = match &call["asked"] {
        Value::Array(asked) => !asked.is_empty(),
        asked => !asked.is_null(),
    };
    asked || (call["gates"].as_array()).is_some_and(|gates| gates.iter().any(|g| g == "manual"))
}

/// Put one call to the person, and answer it with their choice. While
/// they choose, the work it holds up waits on them (`requires_action`);
/// one a message lifted is background work, which waits on no one.
async fn ask(agent: &Arc<Agent>, session: &Arc<Session>, client: &Client, bot: &str, call: &Value) {
    let id = call["call_id"].as_str().unwrap_or("");
    let name = call["name"].as_str().unwrap_or("tool");
    // A long call is listed cut: the person is shown the whole of it, read
    // from the node that planned it, or may only deny it.
    let listed_whole = call["arguments"].is_object()
        && call["arguments_cut"].as_array().is_none_or(Vec::is_empty)
        && call["arguments_omitted"].as_u64().unwrap_or(0) == 0;
    let arguments = match listed_whole {
        true => Some(call["arguments"].clone()),
        false => client
            .request(
                "history_items",
                json!({"bot": bot, "nodes": [call["node"]]}),
            )
            .await
            .ok()
            .and_then(|read| agent_client::approver::call_arguments(&read["items"][0]["item"], id)),
    };
    let turn = call["turn"].as_i64();
    let shown = shown_id(turn, id);
    let mut update = tool_call(
        &shown,
        name,
        arguments.as_ref().unwrap_or(&Value::Null),
        "pending",
    );
    if let Value::Object(fields) = &mut update {
        fields.remove("sessionUpdate");
    }
    let mut title = update["title"].as_str().unwrap_or(name).to_owned();
    if arguments.is_none() {
        title = format!("{title} (its whole call could not be read, so it can only be denied)")
    }
    // What a yes always allows is read from the whole call, as shown.
    let mut offered = call.clone();
    if let Some(arguments) = &arguments {
        offered["arguments"] = arguments.clone();
    }
    crate::approvals::offer(&mut offered);
    let (options, always) = permission_options(&offered, arguments.is_some());
    let holds = (!call["handle"].is_string()).then_some(turn).flatten();
    let (request, answer) = {
        // Asked and kept under the lock its stop takes, so a session
        // stopped meanwhile asks nothing, and one stopped after takes
        // back what it asked.
        let mut state = session.state.lock().await;
        if state.stopped {
            return;
        }
        let (request, answer) = agent.out.reserve();
        let call = (turn, id.to_owned());
        state.asking.insert(request, Waiting { holds, call });
        session.report(agent, &mut state);
        agent.out.request(
            request,
            "session/request_permission",
            json!({"sessionId": session.id, "title": title,
                "subject": {"type": "tool_call", "toolCall": update}, "options": options}),
        );
        (request, answer)
    };
    let answer = Out::answer_to(answer).await;
    {
        let mut state = session.state.lock().await;
        if state.asking.remove(&request).is_some() {
            session.report(agent, &mut state);
        }
    }
    // The person the client says chose, else the client. Someone named
    // by a name the daemon would not take chose nothing: the call waits,
    // and nothing is kept for it.
    let by = match answer.as_ref().map(person) {
        Some(Err(_)) => return,
        Some(Ok(Some(person))) => person.to_owned(),
        _ => "acp".to_owned(),
    };
    // No choice, as when the client gave up on it or it was taken back:
    // the call waits for an answer from anywhere else.
    let decision = match answer.as_ref().map(|a| &a["outcome"]) {
        Some(outcome) if outcome["outcome"] == "selected" && outcome["optionId"] == "allow" => {
            "allow"
        }
        // Kept first, as the window keeps it: one that could not be kept
        // is said, and the call is put again once it is listed again.
        Some(outcome) if outcome["outcome"] == "selected" && outcome["optionId"] == "always" => {
            let prefix = always.as_deref().unwrap_or_default();
            if let Err(error) = crate::approvals::allow_always(prefix) {
                let shown = crate::approvals::shown(prefix);
                agent.out.update(
                    &session.id,
                    json!({"sessionUpdate": "notice", "severity": "warning",
                        "title": format!("couldn't keep {shown}: {error}")}),
                );
                let key = asked_key(turn, id, &call["request"].to_string());
                session.state.lock().await.asked.remove(&key);
                return;
            }
            "allow"
        }
        Some(outcome) if outcome["outcome"] == "selected" => "deny",
        _ => return,
    };
    // Through the thread's connection as it is now: the one the call was
    // listed on may have dropped while the person chose.
    let client = (session.state.lock().await.bound.as_ref()).map(|b| b.client.clone());
    let sent = match client {
        Some(client) => client
            .request(
                "answer",
                json!({"bot": bot, "turn": call["turn"], "call_id": id, "request": call["request"],
                    "tag": crate::person_gate(call), "decision": decision, "by": by}),
            )
            .await
            .is_ok(),
        None => false,
    };
    // Not delivered: the call is put to the person again once the thread
    // follows its bot again.
    if !sent {
        let key = asked_key(call["turn"].as_i64(), id, &call["request"].to_string());
        session.state.lock().await.asked.remove(&key);
    }
}

/// What the person may choose for `call`, as the window's keys offer it
/// ([`crate::approvals::offer`] read): allow once, always allow the
/// command's prefix where one is offered, or deny; one not `readable`
/// whole may only be denied. With the prefix always allowing keeps.
fn permission_options(call: &Value, readable: bool) -> (Vec<Value>, Option<Vec<String>>) {
    let deny = json!({"optionId": "deny", "name": "Deny", "kind": "reject_once"});
    if !readable {
        return (vec![deny], None);
    }
    let mut options =
        vec![json!({"optionId": "allow", "name": "Allow once", "kind": "allow_once"})];
    let always = crate::approvals::always(call);
    if let Some(prefix) = &always {
        let shown = crate::approvals::shown(prefix);
        options.push(
            json!({"optionId": "always", "name": format!("Always allow {shown}"),
            "kind": "allow_always"}),
        );
    }
    options.push(deny);
    (options, always)
}

/// Handle the events a follow replays, until it is live: the cursor it is
/// live from. A replay cut short, dropped or not live in time, ends at the
/// newest event it handled, as a consumer keeps the offset it read to: the
/// stream goes on after it, not from the bot's first event.
async fn live<F, R>(events: &mut Events, mut each: F) -> i64
where
    F: FnMut(Value) -> R,
    R: std::future::Future<Output = ()>,
{
    let handled = std::sync::atomic::AtomicI64::new(0);
    let replay = async {
        while let Some(event) = events.recv().await {
            if event["event"] == "follow_live" {
                return event["cursor"].as_i64().unwrap_or(0);
            }
            let cursor = event["cursor"].as_i64();
            each(event).await;
            if let Some(cursor) = cursor {
                handled.fetch_max(cursor, std::sync::atomic::Ordering::Relaxed);
            }
        }
        handled.load(std::sync::atomic::Ordering::Relaxed)
    };
    let replayed = tokio::time::timeout(std::time::Duration::from_secs(30), replay).await;
    replayed.unwrap_or_else(|_| handled.load(std::sync::atomic::Ordering::Relaxed))
}

/// What a bot this thread comes back to needs running, as when its lead
/// was set up: the lookout watching the lead's tasks, the tool host
/// answering Sonny's tools, and a judge for an `auto` gate.
async fn services(
    agent: &Agent,
    client: &Client,
    bot: &str,
    project: Option<&str>,
) -> Result<(), String> {
    let record = client
        .request("inspect", json!({"bot": bot}))
        .await
        .map_err(|e| e.to_string())?;
    if let Some(project) = project {
        lookout::subscribe_lead(&agent.options.store, bot, project)?;
    }
    crate::start_companions(client, crate::Companions::Add).await?;
    if approvals::reviews(approvals::mode(&record)) {
        let model = format!(
            "{}/{}",
            record["provider"].as_str().unwrap_or(""),
            record["model"].as_str().unwrap_or("")
        );
        crate::serve_auto(client, &model).await?;
    }
    Ok(())
}

/// Set up the lead a thread is, as `sonny` sets up the lead it opens: the
/// tools Sonny gives it, its folder's rules and skills as they are today,
/// the permissions row a new lead starts in, the lookout watching its tasks,
/// and a judge for its calls.
async fn setup_lead(
    agent: &Agent,
    session: &str,
    client: &Client,
    lead: &project::Lead,
    moving: Option<&str>,
) -> Result<(), String> {
    let record = client
        .request("inspect", json!({"bot": lead.bot}))
        .await
        .map_err(|e| e.to_string())?;
    let workspace = moving
        .or(record["workspace"].as_str())
        .unwrap_or_default()
        .to_owned();
    let mut asked = json!({"bot": lead.bot});
    let mut left_out = Vec::new();
    if let Ok((taken, left)) = project::review(
        Path::new(&workspace),
        record["instructions"].as_str().unwrap_or_default(),
        record["profile"].as_str(),
    ) {
        left_out = left;
        if let Some(text) = taken {
            asked["instructions"] = json!(text);
        }
    }
    // Binding writes nothing of the lead's tools: they are what it
    // follows of Sonny's sets.
    let mode = approvals::mode(&record);
    let state = crate::state::of(&record, &lead.bot);
    let sandbox = |mode| approvals::sandbox(mode, Path::new(&workspace), state.as_deref());
    let mut gating = lead.new.then(approvals::default);
    if gating.is_none()
        && let Some(mode) = mode.filter(|mode| *mode != "full")
        && !approvals::sandboxed_as(&record, &sandbox(mode))
    {
        gating = Some(mode);
    }
    if let (Some(mode), Value::Object(fields)) = (gating, &mut asked) {
        let tools: Vec<String> = record["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        fields.extend(approvals::gate(mode, &tools));
        fields.insert("settings".into(), Value::Object(sandbox(mode)));
    }
    // Its shell names its state folder, in every row.
    if let Some(env) = (state.as_deref()).and_then(|state| crate::state::env(&record, state)) {
        asked["settings"]["env"] = env;
    }
    // A lead at work keeps its setup until the next thread finds it idle.
    if asked.as_object().is_some_and(|fields| fields.len() > 1) {
        match client.request("configure", asked.clone()).await {
            Ok(_) => {}
            Err(error) if error.code == "bot_busy" => {}
            // As in Sonny's window: the lead works as it was, and the
            // thread says why.
            Err(error) => agent.out.update(
                session,
                json!({"sessionUpdate": "notice",
                "severity": "warning", "title": format!("{} kept its setup", lead.bot),
                "description": error.to_string()}),
            ),
        }
    }
    // What it opened without: the thread says so, and the lead is told
    // with its next model call, as in Sonny's window.
    if !left_out.is_empty() {
        agent.out.update(
            session,
            json!({"sessionUpdate": "notice", "severity": "warning",
            "title": format!("{} opened without what it could not use", lead.bot),
            "description": left_out.join("\n")}),
        );
        if let Err(error) = project::tell_warnings(client, &lead.bot, &left_out).await {
            agent.out.update(
                session,
                json!({"sessionUpdate": "notice", "severity": "warning",
                "title": format!("{} was not told what it opened without", lead.bot),
                "description": error}),
            );
        }
    }
    lookout::subscribe_lead(&agent.options.store, &lead.bot, &lead.project)?;
    crate::start_companions(client, crate::Companions::Add).await?;
    if approvals::reviews(gating.or(mode)) {
        let model = format!(
            "{}/{}",
            record["provider"].as_str().unwrap_or(""),
            record["model"].as_str().unwrap_or("")
        );
        crate::serve_auto(client, &model).await?;
    }
    Ok(())
}

/// Where a lead's thread is: its project, the lead's workspace, and the
/// folder T3 Code opened the thread in.
struct Where<'a> {
    project: &'a str,
    workspace: &'a str,
    thread: &'a Path,
}

/// Open the task a lead's `start_task` call started as a thread of its
/// own, with the task's brief as its first message; the thread is the
/// task's when that message reaches it. While the person's prompt runs it
/// is the lead thread's child, which T3 Code opens in the lead's folder;
/// otherwise a thread of its own, where the lead's call says.
async fn open_task(
    agent: &Agent,
    session: &str,
    client: &Client,
    at: &Where<'_>,
    arguments: &Value,
    call: &str,
) {
    let (project, lead_workspace) = (at.project, at.workspace);
    let Some(t3) = &agent.t3 else { return };
    let Some(bot) = task_bot(project, arguments) else {
        return;
    };
    let name = bot.strip_prefix(&format!("{project}.")).unwrap_or(&bot);
    let opened = async {
        let record = client
            .request("inspect", json!({"bot": bot}))
            .await
            .map_err(|e| e.to_string())?;
        let (_, brief) = brief(client, &bot).await.ok_or("the task has no brief")?;
        let workspace = record["workspace"].as_str().unwrap_or_default();
        let message = t3::expect(&bot, &brief, at.thread)?;
        let child = json!({"task": message, "title": name, "clientRequestId": bot});
        // The person's prompt waits for it: not for ever. One that is late
        // may open yet, so its task still waits for it and no other thread
        // is opened for it.
        let delegating = t3.call("delegate_task", child);
        match tokio::time::timeout(OPENING, delegating).await {
            Ok(Ok(delegated)) => return Ok(delegated),
            Ok(Err(_)) => {}
            Err(_) => return Ok(Value::Null),
        }
        let message = t3::expect(&bot, &brief, Path::new(workspace))?;
        let mut launch = json!({"title": name, "message": message, "clientRequestId": bot});
        if workspace != lead_workspace {
            launch["workspaceStrategy"] =
                json!({"type": "existing_worktree", "worktreePath": workspace});
        }
        match t3.call("t3_thread_launch", launch.clone()).await {
            // A folder T3 Code does not take as one of the project's: the
            // thread works in the project's, as the task's still says.
            Err(_) if !launch["workspaceStrategy"].is_null() => {
                let message = t3::expect(&bot, &brief, Path::new(lead_workspace))?;
                let launch = json!({"title": name, "message": message, "clientRequestId": bot});
                t3.call("t3_thread_launch", launch).await
            }
            launched => launched,
        }
    }
    .await;
    match opened {
        Ok(launched) => {
            if let Some(link) = launched["link"].as_str() {
                agent.out.update(
                    session,
                    json!({"sessionUpdate": "tool_call_update", "toolCallId": call,
                    "content": [text_content(&format!("Opened {bot}: {link}"))]}),
                );
            }
        }
        Err(error) => {
            t3::forget(&bot);
            agent.out.update(
                session,
                json!({"sessionUpdate": "notice", "severity": "warning",
                "title": format!("{bot} has no thread"), "description": error}),
            );
        }
    }
}

/// The lead a thread's first words ask for, as Sonny's commands say it:
/// `/switch NAME` one of the folder's, `/new [NAME]` a new one.
fn lead_asked(text: &str) -> Option<project::Pick> {
    let text = text.trim();
    let (command, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let mut words = rest.split_whitespace();
    match (command, words.next(), words.next()) {
        ("/new", name, None) => Some(project::Pick::New(name.map(str::to_owned))),
        ("/switch", Some(name), None) => Some(project::Pick::Named(name.to_owned())),
        _ => None,
    }
}

/// A prompt's words and pictures: text as it is, a file or resource as its
/// path or its text, a picture as the daemon takes one.
fn words(prompt: &Value) -> (String, Vec<Value>) {
    let mut text = String::new();
    let mut images = Vec::new();
    for block in prompt.as_array().into_iter().flatten() {
        match block["type"].as_str().unwrap_or("") {
            // Each block as T3 Code sends it: its wrapper around the person's
            // words, and its note after them, are its own.
            "text" => {
                let block = block["text"].as_str().unwrap_or("");
                if !t3::is_note(block) {
                    text.push_str(t3::request(block));
                }
            }
            "image" => images.push(json!({"media_type": block["mimeType"], "data": block["data"]})),
            "resource_link" => {
                let uri = block["uri"].as_str().unwrap_or("");
                text.push_str(uri.strip_prefix("file://").unwrap_or(uri));
            }
            "resource" => {
                let resource = &block["resource"];
                let uri = resource["uri"].as_str().unwrap_or("");
                let path = uri.strip_prefix("file://").unwrap_or(uri);
                match resource["text"].as_str() {
                    Some(body) => text.push_str(&format!("\n{path}:\n```\n{body}\n```\n")),
                    None => text.push_str(path),
                }
            }
            _ => {}
        }
    }
    (text, images)
}

/// The id a client knows call `call` of `turn` by: a later turn may use
/// the same call id, so the turn is part of it. The daemon is asked by the
/// call's own id.
fn shown_id(turn: Option<i64>, call: &str) -> String {
    match turn {
        Some(turn) => format!("{turn}/{call}"),
        None => call.to_owned(),
    }
}

/// The update that shows a call, created or brought to `status`: what it
/// does, in a few words.
fn tool_call(call: &str, name: &str, arguments: &Value, status: &str) -> Value {
    let path = arguments["path"].as_str();
    let (kind, title) = match name {
        "shell" => (
            "execute",
            arguments["command"]
                .as_str()
                .map(|c| c.lines().next().unwrap_or("").to_owned())
                .unwrap_or_else(|| "shell".into()),
        ),
        "read" => ("read", format!("Read {}", path.unwrap_or(""))),
        "write" | "edit" | "apply_patch" => ("edit", format!("Edit {}", path.unwrap_or("files"))),
        "web_search" => ("fetch", "Search the web".to_owned()),
        "wait" => ("other", "Wait".to_owned()),
        _ => ("other", name.to_owned()),
    };
    let mut update = json!({"sessionUpdate": "tool_call_update", "toolCallId": call,
        "title": title.trim(), "name": name, "kind": kind, "status": status, "rawInput": arguments});
    if let Some(path) = path {
        update["locations"] = json!([{"path": path}]);
    }
    update
}

/// A `plan` call's steps, as the protocol's plan: the bot's one plan,
/// which each call replaces.
/// What the plans and reactions among a script's steps `items` tell a
/// client, as the same calls made directly do: a reaction only once it
/// was taken, and only with no T3 picked, whose page shows its own.
fn stepped(out: &Out, id: &str, bot: &str, reacts: bool, items: &[Value]) {
    let mut called: HashMap<&str, (&str, Value)> = HashMap::new();
    for item in items {
        let step = item["call_id"].as_str().unwrap_or("");
        if item["type"] == "function_call" {
            let arguments = (item["arguments"].as_str())
                .and_then(|a| serde_json::from_str(a).ok())
                .unwrap_or(Value::Null);
            called.insert(step, (item["name"].as_str().unwrap_or(""), arguments));
            continue;
        }
        let Some((name, arguments)) = called.remove(step) else {
            continue;
        };
        if name == plan::TOOL {
            out.update(id, plan_update(bot, &arguments));
        } else if reacts
            && !crate::output(item).1
            && !reactions::refused(item)
            && reactions::target(&arguments).is_none()
            && let Some((emoji, remove)) = reactions::call(&arguments)
        {
            out.send(json!({"jsonrpc": "2.0", "method": REACT,
                "params": {"sessionId": id, "emoji": emoji, "remove": remove}}));
        }
    }
}

fn plan_update(bot: &str, arguments: &Value) -> Value {
    json!({"sessionUpdate": "plan_update", "plan": {"type": "items",
        "planId": format!("{bot}-plan"), "entries": plan_entries(arguments)}})
}

/// A `plan` call's steps, as the protocol's plan entries.
fn plan_entries(arguments: &Value) -> Vec<Value> {
    arguments["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|step| {
            let (status, content) = match step.split_at_checked(4) {
                Some(("[x] ", rest)) => ("completed", rest),
                Some(("[>] ", rest)) => ("in_progress", rest),
                Some(("[ ] ", rest)) => ("pending", rest),
                _ => ("pending", step),
            };
            json!({"content": content, "priority": "medium", "status": status})
        })
        .collect()
}

/// How a turn ended, as the protocol's stop reason, and the error it
/// carries when it failed.
fn stop_reason(data: &Value) -> (&'static str, Option<Value>) {
    match data["status"].as_str().unwrap_or("") {
        "interrupted" | "cancelled" => ("cancelled", None),
        "failed" if data["error"] == "provider_refusal" => ("refusal", None),
        "failed" => {
            let message = (data["detail"].as_str())
                .or(data["error"].as_str())
                .unwrap_or("the turn failed");
            ("error", Some(json!({"code": FAILED, "message": message})))
        }
        _ if data["limit"] == "rounds" => ("max_turn_requests", None),
        _ => ("end_turn", None),
    }
}

/// The id of a message the bot was sent, by its number, as the daemon
/// names it (`BOT/N`): a prompt's, and the same one when it is replayed.
fn user_id(bot: &str, message: Option<i64>) -> String {
    match message {
        Some(message) => format!("{bot}/{message}"),
        None => crate::unique(&format!("{bot}/sent")),
    }
}

/// A prompt's `idempotencyKey`, when it has one: 1 to 255 characters.
fn idempotency(params: &Value) -> Result<Option<&str>, String> {
    match &params["idempotencyKey"] {
        Value::Null => Ok(None),
        Value::String(key) if (1..=255).contains(&key.chars().count()) => Ok(Some(key)),
        _ => Err("idempotencyKey must be 1 to 255 characters".into()),
    }
}

/// The daemon's request id for a prompt's idempotency key: one way, so
/// the key itself is kept nowhere.
fn keyed(key: &str) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(key.as_bytes());
    let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    format!("acp-{hex}")
}

/// Whether a prompt holds only what Sonny takes: words and links, which
/// every agent takes, and the pictures and files it says it takes.
fn accepted_blocks(prompt: &Value) -> Result<(), String> {
    let blocks = prompt.as_array().filter(|blocks| !blocks.is_empty());
    let Some(blocks) = blocks else {
        return Err("prompt must be a list of one or more blocks".into());
    };
    for block in blocks {
        match block["type"].as_str() {
            Some("text" | "resource_link" | "image" | "resource") => {}
            other => {
                return Err(format!(
                    "Sonny takes no {} block",
                    other.unwrap_or("untyped")
                ));
            }
        }
    }
    Ok(())
}

/// A call that ended, as its final update shows it.
struct Ran<'a> {
    /// The id the client knows it by.
    call: &'a str,
    name: &'a str,
    arguments: &'a Value,
    /// What it said, as the person reads it.
    shown: &'a str,
    /// Its result as the bot's history keeps it.
    result: Option<&'a Value>,
    failed: bool,
    /// The bot's folder, which its paths are in.
    workspace: &'a str,
}

/// What an ended call shows: a command that exited as a terminal, with
/// its output and exit status; an edit as the diff it made, read from the
/// file as it is now when `now` says the call is the last to touch it;
/// anything else as what it said.
fn ended_content(out: &Out, session: &str, ran: &Ran<'_>, now: bool) -> Vec<Value> {
    if ran.name == "shell"
        && let Some(exit) = ran.result.and_then(exit_status)
    {
        let command = ran.arguments["command"].as_str();
        let cwd = Path::new(ran.workspace).join(ran.arguments["workdir"].as_str().unwrap_or(""));
        use base64::Engine;
        let data = base64::engine::general_purpose::STANDARD.encode(cut(ran.shown));
        let mut terminal = json!({"sessionUpdate": "terminal_update", "terminalId": ran.call,
            "command": command, "output": {"data": data}, "exitStatus": exit});
        if cwd.is_absolute() {
            terminal["cwd"] = json!(cwd);
        }
        // A replayed one goes with the replay, ahead of what is held.
        match now {
            true => out.update(session, terminal),
            false => out.replayed(session, terminal),
        }
        return vec![json!({"type": "terminal", "terminalId": ran.call})];
    }
    if !ran.failed
        && let Some(diff) = edit_diff(ran.name, ran.arguments, ran.workspace, now)
    {
        return vec![diff];
    }
    vec![text_content(&cut(ran.shown))]
}

/// A command's exit status from its result, when it ran to its end: one
/// still running, or left running in the background, has none yet.
fn exit_status(result: &Value) -> Option<Value> {
    let raw = match &result["output"] {
        Value::String(raw) => raw.clone(),
        _ => return None,
    };
    let ended: Value = serde_json::from_str(&raw).ok()?;
    if ended["running"] == true {
        return None;
    }
    let code = ended.get("exit_code")?;
    Some(json!({"exitCode": code}))
}

/// The diff an edit made, as the protocol's diff: the files it changed,
/// and as `git diff` would show them, every path whole. `now`: the file
/// as it is now is the one the edit left, so the lines it changed are
/// placed in it; else only which files it changed.
fn edit_diff(name: &str, arguments: &Value, workspace: &str, now: bool) -> Option<Value> {
    let whole = |path: &str| Path::new(workspace).join(path).display().to_string();
    match name {
        "edit" => {
            let path = whole(arguments["path"].as_str()?);
            let mut diff = json!({"type": "diff",
                "changes": [{"operation": "modify", "path": path, "fileType": "text"}]});
            // One that replaced every match changed lines the preview
            // does not place: only which file it changed.
            if now && arguments["replace_all"] != true {
                let edit = crate::transcript::edit_lines(arguments, workspace);
                if let Some(start) = edit.start {
                    let (old, new): (Vec<&str>, Vec<&str>) =
                        (edit.old.lines().collect(), edit.new.lines().collect());
                    let quoted = quoted_path(&path);
                    let mut text = format!(
                        "diff --git {quoted} {quoted}\n--- {quoted}\n+++ {quoted}\n@@ -{} +{} @@\n",
                        span(start, old.len()),
                        span(start, new.len())
                    );
                    for line in old {
                        text.push_str(&format!("-{line}\n"));
                    }
                    for line in new {
                        text.push_str(&format!("+{line}\n"));
                    }
                    diff["patch"] = json!({"format": "git_patch", "text": text});
                }
            }
            Some(diff)
        }
        "apply_patch" => {
            let patch = arguments["input"].as_str()?;
            let files = crate::transcript::patch_sections(patch, workspace);
            if files.is_empty() {
                return None;
            }
            let mut changes = Vec::new();
            let mut text = String::new();
            for file in &files {
                let path = whole(&file.path);
                let old = file.moved_from.as_deref().map(whole);
                let mut change = json!({"operation": file.operation(), "path": path});
                if let Some(old) = &old {
                    change["oldPath"] = json!(old);
                }
                changes.push(change);
                let (before, after) = (old.as_deref().unwrap_or(&path), path.as_str());
                let (before, after) = (quoted_path(before), quoted_path(after));
                text.push_str(&format!("diff --git {before} {after}\n"));
                match file.operation() {
                    "add" => text.push_str(&format!(
                        "new file mode 100644\n--- /dev/null\n+++ {after}\n"
                    )),
                    "delete" => text.push_str(&format!(
                        "deleted file mode 100644\n--- {before}\n+++ /dev/null\n"
                    )),
                    "move" => text.push_str(&format!(
                        "rename from {before}\nrename to {after}\n--- {before}\n+++ {after}\n"
                    )),
                    _ => text.push_str(&format!("--- {before}\n+++ {after}\n")),
                }
                text.push_str(&file.hunks);
            }
            let mut diff = json!({"type": "diff", "changes": changes});
            // Its chunks carry no line numbers: placed in the files as they
            // are now, which only the last call to touch them left.
            if now {
                diff["patch"] = json!({"format": "git_patch", "text": text});
            }
            Some(diff)
        }
        _ => None,
    }
}

/// A hunk's side as a unified diff numbers it: `START,COUNT`, an empty
/// side placed after the line before it.
fn span(start: usize, count: usize) -> String {
    match count {
        0 => format!("{},0", start.saturating_sub(1)),
        _ => format!("{start},{count}"),
    }
}

/// A path as Git writes one in a patch: quoted, with C escapes, when it
/// has a quote, a backslash, a control character or a byte past ASCII.
fn quoted_path(path: &str) -> String {
    let plain = path
        .bytes()
        .all(|b| (0x20..0x7f).contains(&b) && b != b'"' && b != b'\\');
    if plain {
        return path.to_owned();
    }
    let mut quoted = String::from("\"");
    for b in path.bytes() {
        match b {
            b'"' => quoted.push_str("\\\""),
            b'\\' => quoted.push_str("\\\\"),
            b'\t' => quoted.push_str("\\t"),
            b'\n' => quoted.push_str("\\n"),
            0x20..0x7f => quoted.push(b as char),
            _ => quoted.push_str(&format!("\\{b:03o}")),
        }
    }
    quoted.push('"');
    quoted
}

/// A task's brief, the first message it was sent, by its number: whether
/// or not a turn has taken it in yet, as a task may wait for room.
async fn brief(client: &Client, bot: &str) -> Option<(i64, String)> {
    let messages = client
        .request("messages", json!({"bot": bot, "after": 0, "limit": 1}))
        .await
        .ok()?;
    let first = messages["messages"][0]["message"].as_i64()?;
    let prompts = client
        .request("prompts", json!({"bot": bot, "turn": first}))
        .await
        .ok()?;
    Some((first, prompts["prompts"][0]["text"].as_str()?.to_owned()))
}

fn text_content(text: &str) -> Value {
    json!({"type": "content", "content": {"type": "text", "text": text}})
}

/// The family a `provider/model` belongs to, as the daemon's providers
/// say: null for a provider it does not serve.
fn family<'a>(providers: &'a Value, model: &str) -> &'a Value {
    let provider = model
        .split_once('/')
        .map_or(model, |(provider, _)| provider);
    &providers[provider]["family"]
}

/// The efforts `model` takes, as the daemon's providers say: its
/// provider's, and persistent where it runs in that mode; with no model,
/// every provider's.
fn levels<'a>(providers: &'a Value, model: Option<&str>) -> Vec<&'a str> {
    let named = model.map(|model| model.split_once('/').unwrap_or((model, "")));
    let mut levels = Vec::new();
    for (name, binding) in providers.as_object().into_iter().flatten() {
        if named.is_some_and(|(named, _)| named != name) {
            continue;
        }
        for level in binding["efforts"].as_array().into_iter().flatten() {
            if let Some(level) = level.as_str()
                && !levels.contains(&level)
            {
                levels.push(level);
            }
        }
        if let Some((_, id)) = named
            && (binding["persistent"].as_array().into_iter().flatten()).any(|model| model == id)
        {
            levels.push("persistent");
        }
    }
    levels
}

/// At most `OUTPUT_BYTES` of a call's output, on a character boundary.
fn cut(text: &str) -> String {
    if text.len() <= OUTPUT_BYTES {
        return text.to_owned();
    }
    let mut end = OUTPUT_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n…", &text[..end])
}

/// A reply's first line, trimmed and cut, as the bot is told which reply
/// a reaction answers.
fn first_line(text: &str) -> String {
    let first = text.lines().find(|line| !line.trim().is_empty());
    crate::transcript::cut(first.unwrap_or("").trim(), crate::QUOTED)
}

fn message_id(bot: &str, turn: Option<i64>, part: u32) -> String {
    format!("{bot}-{}-{part}", turn.unwrap_or(0))
}

async fn items(client: &Client, bot: &str, nodes: &[i64]) -> Vec<Value> {
    match client
        .request("history_items", json!({"bot": bot, "nodes": nodes}))
        .await
    {
        Ok(read) => read["items"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|entry| crate::responses(&entry["item"]))
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// A started call's id, name and arguments, read whole when its event
/// carried only their start.
async fn started_call(client: &Client, bot: &str, data: &Value) -> (String, String, Value) {
    let name = data["name"].as_str().unwrap_or("tool").to_owned();
    let call = data["call_id"].as_str().unwrap_or("").to_owned();
    let arguments = match data["arguments_truncated"] == true {
        true => whole_arguments(client, bot, &call).await,
        false => data["arguments"]
            .as_str()
            .and_then(|a| serde_json::from_str(a).ok())
            .unwrap_or(Value::Null),
    };
    (call, name, arguments)
}

/// The calls an `approval_requested` event puts to their gates, by turn
/// and call, with the node that planned each. A script's steps are not
/// calls a turn planned: they end with `step_decided`, never lifted.
fn planned(event: &Value) -> Vec<((Option<i64>, String), i64)> {
    let turn = event["turn"].as_i64();
    (event["data"]["calls"].as_array().into_iter().flatten())
        .filter(|call| call["step_of"].is_null())
        .filter_map(|call| {
            let id = call["call_id"].as_str()?.to_owned();
            Some(((turn, id), call["node"].as_i64()?))
        })
        .collect()
}

/// Call `id`'s name and arguments, from `node`, which planned it.
async fn planned_call(client: &Client, bot: &str, node: i64, id: &str) -> Option<(String, Value)> {
    let call = items(client, bot, &[node])
        .await
        .into_iter()
        .find(|item| item["type"] == "function_call" && item["call_id"] == id)?;
    let arguments = (call["arguments"].as_str())
        .and_then(|arguments| serde_json::from_str(arguments).ok())
        .unwrap_or(Value::Null);
    Some((call["name"].as_str()?.to_owned(), arguments))
}

/// Call `id`'s whole arguments, from the bot's newest items, for one whose
/// event carried only their start.
async fn whole_arguments(client: &Client, bot: &str, id: &str) -> Value {
    let Ok(page) = client
        .request("history_nodes", json!({"bot": bot, "limit": 64}))
        .await
    else {
        return Value::Null;
    };
    let nodes: Vec<i64> = page["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|node| node["node"].as_i64())
        .collect();
    items(client, bot, &nodes)
        .await
        .into_iter()
        .find(|item| item["type"] == "function_call" && item["call_id"] == id)
        .and_then(|call| serde_json::from_str(call["arguments"].as_str()?).ok())
        .unwrap_or(Value::Null)
}

/// What marks call `call` of `turn`'s approval request `request` as put
/// to the person, and, with no request, every request of that call: a
/// later turn's call of the same id is its own.
fn asked_key(turn: Option<i64>, call: &str, request: &str) -> String {
    let turn = turn.map_or(String::new(), |turn| turn.to_string());
    format!("{turn}/{call}#{request}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persistent_is_an_effort_of_the_models_a_provider_lists_alone() {
        let providers = json!({
            "openai": {"efforts": ["low", "max"], "persistent": ["gpt-6.3-astra"]},
            "bedrock-openai": {"efforts": ["low", "max"], "persistent": []},
        });
        assert_eq!(
            levels(&providers, Some("openai/gpt-6.3-astra")),
            ["low", "max", "persistent"]
        );
        assert_eq!(
            levels(&providers, Some("openai/gpt-6.2-astra")),
            ["low", "max"]
        );
        assert_eq!(
            levels(&providers, Some("bedrock-openai/openai.gpt-6.3-astra")),
            ["low", "max"]
        );
        assert_eq!(levels(&providers, None), ["low", "max"]);
    }

    /// A pick from a client goes once, and never to a question the person
    /// answered already: read as it goes, one answered sends nothing; one
    /// open goes under the id every window sends the person's answer
    /// under, so a second from any surface is refused; someone the client
    /// names goes under one of their own, never taking the person's place.
    #[tokio::test]
    async fn a_pick_goes_once_and_never_to_a_question_answered_already() {
        let ask = asks::call(
            "ask:4/c1",
            &json!({"question": "Ship it?", "why": "w",
            "options": [{"label": "Now"}, {"label": "Later"}]}),
        )
        .unwrap();
        for answered in [true, false] {
            let submitted = Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen = submitted.clone();
            let history = crate::tests::asked_history(answered, false);
            let client = crate::tests::daemon_answering(move |request| {
                if let Some(read) = crate::tests::history_read(&history, request) {
                    return read;
                }
                // Nothing waits in the agent's line.
                if request["op"] == "messages" {
                    return json!({"messages": [], "next_after": null});
                }
                let mut seen = seen.lock().unwrap();
                let again =
                    (seen.iter()).any(|was: &Value| was["request_id"] == request["request_id"]);
                seen.push(request.clone());
                match again {
                    true => json!({"error": "idempotency_conflict", "message": "taken"}),
                    false => json!({"message": 9, "turn": 9}),
                }
            })
            .await;
            let went = send_pick(&client, ("shop.lead", Some(1)), &ask, "2", None).await;
            if answered {
                assert_eq!(went, Ok(false));
                assert!(submitted.lock().unwrap().is_empty());
                continue;
            }
            assert_eq!(went, Ok(true));
            let again = send_pick(&client, ("shop.lead", Some(1)), &ask, "1", None).await;
            assert_eq!(again, Err("that question was answered already".to_owned()));
            let named = send_pick(&client, ("shop.lead", Some(1)), &ask, "1", Some("ana")).await;
            assert_eq!(named, Ok(true));
            let twice = send_pick(&client, ("shop.lead", Some(1)), &ask, "1", Some("ana")).await;
            assert!(twice.is_err());
            let ids: Vec<Value> = (submitted.lock().unwrap().iter())
                .map(|request| request["request_id"].clone())
                .collect();
            let person = json!(asks::request_id("ask:4/c1", 0));
            assert_eq!(ids[..2], [person.clone(), person]);
            assert_ne!(ids[2], ids[0]);
            assert_eq!(ids[3], ids[2]);
        }
    }

    #[tokio::test]
    async fn a_pick_cannot_go_without_a_relation_even_for_a_named_person() {
        let ask = asks::call("ask:4/c1", &json!({"question":"Ship it?"})).unwrap();
        let submitted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sent = submitted.clone();
        let client = crate::tests::daemon_answering(move |request| {
            if request["op"] == "submit" {
                sent.store(true, std::sync::atomic::Ordering::Relaxed);
                return json!({"message": 9});
            }
            json!({"error":"store_busy","detail":"busy"})
        })
        .await;
        for person in [None, Some("ana")] {
            let result = send_pick(&client, ("shop.lead", Some(1)), &ask, "Yes", person).await;
            assert!(result.unwrap_err().contains("answer not sent"));
        }
        assert!(!submitted.load(std::sync::atomic::Ordering::Relaxed));
    }

    /// A named person's pick withdrawn from the queue before the agent
    /// read it delivered nothing: their next goes as the next attempt,
    /// as the person's own does.
    #[tokio::test]
    async fn a_named_pick_taken_back_unread_goes_again() {
        let ask = asks::call(
            "ask:4/c1",
            &json!({"question": "Ship it?", "why": "w",
            "options": [{"label": "Now"}, {"label": "Later"}]}),
        )
        .unwrap();
        let submitted = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let seen = submitted.clone();
        let history = crate::tests::asked_history(false, false);
        let client = crate::tests::daemon_answering(move |request| {
            if let Some(read) = crate::tests::history_read(&history, request) {
                return read;
            }
            match request["op"].as_str().unwrap_or("") {
                "messages" => json!({"messages": [{"message": 9, "status": "withdrawn",
                    "turn": null}]}),
                _ => {
                    let mut seen = seen.lock().unwrap();
                    let again = (seen.iter()).any(|was| was["request_id"] == request["request_id"]);
                    seen.push(request.clone());
                    match again {
                        true => json!({"duplicate": true, "message": 9}),
                        false => json!({"message": 9}),
                    }
                }
            }
        })
        .await;
        for _ in 0..2 {
            let went = send_pick(&client, ("shop.lead", Some(1)), &ask, "1", Some("ana")).await;
            assert_eq!(went, Ok(true));
        }
        let ids: Vec<Value> = (submitted.lock().unwrap().iter())
            .map(|request| request["request_id"].clone())
            .collect();
        let key = "ask:4/c1 ana";
        assert_eq!(
            ids,
            [
                json!(asks::request_id(key, 0)),
                json!(asks::request_id(key, 0)),
                json!(asks::request_id(key, 1)),
            ]
        );
    }

    #[test]
    fn a_later_turns_call_of_the_same_id_is_asked_afresh() {
        let older = asked_key(Some(3), "c1", "1");
        let newer = asked_key(Some(4), "c1", "1");
        assert_ne!(older, newer);
        // Ending turn 3's call lets go of its marks alone.
        assert!(older.starts_with(&asked_key(Some(3), "c1", "")));
        assert!(!newer.starts_with(&asked_key(Some(3), "c1", "")));
        assert!(!asked_key(Some(3), "c10", "1").starts_with(&asked_key(Some(3), "c1", "")));
    }

    #[test]
    fn a_model_shows_by_the_name_its_provider_lists() {
        let id = "bedrock/global.anthropic.claude-opus-5-5";
        assert_eq!(
            choice(id, Some("Global Claude Opus 5.5"), None),
            json!({"value": id, "name": "Global Claude Opus 5.5 · bedrock", "description": id})
        );
        // Unnamed, by its own id; the file's note comes before the full id.
        assert_eq!(
            choice("openai/gpt-6-sol", None, Some("faster")),
            json!({"value": "openai/gpt-6-sol", "name": "GPT 6 Sol · openai",
                "description": "faster (openai/gpt-6-sol)"})
        );
    }

    #[test]
    fn a_prompt_is_words_paths_and_pictures() {
        let prompt = json!([
            {"type": "text", "text": "Look at "},
            {"type": "resource_link", "name": "a.rs", "uri": "file:///src/a.rs"},
            {"type": "resource", "resource": {"uri": "file:///src/b.rs", "text": "fn b() {}"}},
            {"type": "image", "mimeType": "image/png", "data": "AAAA"}
        ]);
        let (text, images) = words(&prompt);
        assert_eq!(text, "Look at /src/a.rs\n/src/b.rs:\n```\nfn b() {}\n```\n");
        assert_eq!(
            images,
            vec![json!({"media_type": "image/png", "data": "AAAA"})]
        );
    }

    #[test]
    fn a_prompt_from_t3_code_is_the_persons_words() {
        // As T3 Code sends every prompt: its instructions around the
        // person's words, then its note as a block of its own.
        let prompt = json!([
            {"type": "text", "text": "<t3_code_instructions>\nUse delegate_task.\n</t3_code_instructions>\n\n<user_request>\nFix the cart.\n</user_request>"},
            {"type": "image", "mimeType": "image/png", "data": "AAAA"},
            {"type": "text", "text": "<runtime_info>In case you're asked: you are running in T3 Code.</runtime_info>\n\n<pull_request_linking>Link PRs.</pull_request_linking>"}
        ]);
        let (text, images) = words(&prompt);
        assert_eq!(text, "Fix the cart.");
        assert_eq!(images.len(), 1);
        // A later prompt carries no instructions, only the note.
        let prompt = json!([
            {"type": "text", "text": "And the tests."},
            {"type": "text", "text": "<runtime_info>In case you're asked.</runtime_info>"}
        ]);
        assert_eq!(words(&prompt).0, "And the tests.");
    }

    #[test]
    fn a_plan_is_the_protocols_plan() {
        let entries =
            plan_entries(&json!({"steps": ["[x] Read", "[>] Write", "[ ] Test", "Ship"]}));
        let status: Vec<&str> = entries
            .iter()
            .map(|e| e["status"].as_str().unwrap())
            .collect();
        assert_eq!(status, ["completed", "in_progress", "pending", "pending"]);
        assert_eq!(entries[1]["content"], "Write");
        assert_eq!(entries[3]["content"], "Ship");
        // The bot's one plan, which each call replaces.
        let update = plan_update("calc.lead", &json!({"steps": ["[x] Read"]}));
        assert_eq!(update["sessionUpdate"], "plan_update");
        assert_eq!(
            (&update["plan"]["type"], &update["plan"]["planId"]),
            (&json!("items"), &json!("calc.lead-plan"))
        );
    }

    #[test]
    fn a_call_says_what_it_does() {
        let shell = tool_call(
            "c1",
            "shell",
            &json!({"command": "cargo test\necho done"}),
            "pending",
        );
        assert_eq!(
            (shell["kind"].as_str(), shell["title"].as_str()),
            (Some("execute"), Some("cargo test"))
        );
        // Version 2 has no `tool_call`: the first update makes the call.
        assert_eq!(
            (&shell["sessionUpdate"], &shell["status"]),
            (&json!("tool_call_update"), &json!("pending"))
        );
        let edit = tool_call("c2", "edit", &json!({"path": "/src/a.rs"}), "in_progress");
        assert_eq!(edit["locations"], json!([{"path": "/src/a.rs"}]));
        assert_eq!(edit["title"], "Edit /src/a.rs");
    }

    #[test]
    fn the_agent_picker_lists_the_folders_leads_and_the_threads_own() {
        let leads = ["calc.lead".to_owned(), "calc.lead.billing".to_owned()];
        let picker = agent_option(&leads, DEFAULT);
        let values: Vec<&str> = (picker["options"].as_array().unwrap().iter())
            .map(|choice| choice["value"].as_str().unwrap())
            .collect();
        assert_eq!(values, ["default", "calc.lead", "calc.lead.billing"]);
        assert_eq!(
            (&picker["configId"], &picker["currentValue"]),
            (&json!("agent"), &json!("default"))
        );
        // A thread on a bot of another folder still names it.
        let picker = agent_option(&leads, "shop.fix-cart");
        assert_eq!(picker["options"].as_array().unwrap().len(), 4);
        assert_eq!(picker["currentValue"], "shop.fix-cart");
    }

    /// The question's card in Sonny's window, as text.
    fn card(ask: &asks::Ask) -> String {
        let card = asks::card(ask, &asks::State::Open, false, 100);
        (card.rows.iter().map(ToString::to_string))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Whether each of `said` is on `card`, in that order.
    fn in_order(card: &str, said: &[&str]) -> bool {
        let mut rest = card;
        said.iter().all(|said| match rest.find(said) {
            Some(at) => {
                rest = &rest[at + said.len()..];
                true
            }
            None => false,
        })
    }

    #[test]
    fn a_question_is_a_form_that_says_what_its_card_says_in_its_order() {
        let mut ask = asks::call(
            "ask:3/c1",
            &json!({"question": "Which database?", "why": "It decides the schema.",
                "options": [{"label": "SQLite", "explanation": "One file."},
                    {"label": "Postgres", "explanation": "A server."}],
                "recommended": 2, "one_way": false,
                "covers": {"action": "migrate", "target": "db", "revision": "3f2a9c1"}}),
        )
        .unwrap();
        ask = asks::settled(
            ask,
            &json!({"if_unanswered": "go_later",
            "deadline_s": now_ms() / 1000 + 600})
            .to_string(),
        );
        let form = form("s1", &ask, Some("c1"));
        let message = form["message"].as_str().unwrap();
        let pick = &form["requestedSchema"]["properties"][PICK];
        let option = |at: usize, key: &str| pick["oneOf"][at][key].as_str().unwrap().to_owned();
        // The question, why, what a yes covers, then the options by number,
        // the one recommended marked as the card marks it, and last what
        // happens meanwhile: under the options on the card, the message's
        // last paragraph in the form, above them.
        let (paragraphs, meanwhile) = message.rsplit_once("\n\n").unwrap();
        assert_eq!(
            paragraphs,
            "Which database?\n\nIt decides the schema.\nCovers: migrate · db · at 3f2a9c1"
        );
        assert!(
            meanwhile.starts_with("Goes with 2 at ") && meanwhile.ends_with(" unless you pick.")
        );
        assert_eq!(option(1, "title"), "2  Postgres · recommended");
        let card = card(&ask);
        assert!(
            in_order(
                &card,
                &[
                    "Which database?",
                    "It decides the schema.",
                    "Covers: migrate · db · at 3f2a9c1",
                    &option(0, "title"),
                    &option(0, "description"),
                    &option(1, "title"),
                    &option(1, "description"),
                    meanwhile,
                ]
            ),
            "{card}\n---\n{form}"
        );
        assert_eq!(
            (&form["sessionId"], &form["toolCallId"]),
            (&json!("s1"), &json!("c1"))
        );
        // Put again once the thread follows anew, it names no call.
        assert!(super::form("s1", &ask, None).get("toolCallId").is_none());
        assert!(asks::answer(&ask, "1").contains("\nCovers: migrate · db · at 3f2a9c1"));
    }

    #[test]
    fn words_answer_a_question_as_typed_under_its_card() {
        let ask = asks::call(
            "ask:3/c1",
            &json!({"question": "Which database?", "why": "w",
                "options": [{"label": "SQLite", "explanation": "e"},
                    {"label": "Postgres", "explanation": "e"}], "one_way": true}),
        )
        .unwrap();
        let schema = &form("s1", &ask, None)["requestedSchema"];
        assert!(schema["properties"][WORDS].is_object() && schema.get("required").is_none());
        // A pick answers; with none, the words written do, as the window
        // sends what is typed: a number is its option.
        assert_eq!(typed(&ask, &json!({PICK: "2", WORDS: "x"})), Some("2"));
        assert_eq!(
            typed(&ask, &json!({WORDS: " Redis instead "})),
            Some("Redis instead")
        );
        assert_eq!(typed(&ask, &json!({PICK: "9", WORDS: " "})), None);
        assert_eq!(
            asks::answer(&ask, typed(&ask, &json!({WORDS: "2"})).unwrap()),
            asks::answer(&ask, "2")
        );
        // A step only the person can take: its card's words, and how it
        // went in their own.
        let step = asks::call(
            "ask:3/c2",
            &json!({"question": "Sign in to AWS?", "why": "Run:\n\n```\naws sso login\n```",
                "one_way": true}),
        )
        .unwrap();
        let form = form("s1", &step, None);
        let message = form["message"].as_str().unwrap();
        assert!(
            message.ends_with("\n\nWaits for you to run it."),
            "{message}"
        );
        let said = [
            "Sign in to AWS?",
            "Run:",
            "aws sso login",
            "Waits for you to run it.",
        ];
        assert!(
            in_order(&card(&step), &said) && in_order(message, &said),
            "{message}"
        );
        assert_eq!(form["requestedSchema"]["required"], json!([WORDS]));
        assert_eq!(
            form["requestedSchema"]["properties"][WORDS]["title"],
            "Say how it went"
        );
        assert!(form["requestedSchema"]["properties"][PICK].is_null());
    }

    #[test]
    fn an_approval_offers_what_the_windows_keys_do() {
        let call = json!({"turn": 1, "call_id": "c1", "name": "shell",
            "arguments": {"command": "git push"}, "always_allow": ["git", "push"]});
        let (options, always) = permission_options(&call, true);
        let named: Vec<_> = options
            .iter()
            .map(|o| o["name"].as_str().unwrap())
            .collect();
        // `y allow once · a always allow git push · n deny`
        assert_eq!(named, ["Allow once", "Always allow git push", "Deny"]);
        assert_eq!(always, Some(vec!["git".to_owned(), "push".to_owned()]));
        assert_eq!(options[1]["kind"], "allow_always");
        // None offered, no always; one not read whole, only deny.
        let plain = json!({"turn": 1, "call_id": "c1", "name": "shell"});
        assert_eq!(permission_options(&plain, true).0.len(), 2);
        assert_eq!(
            permission_options(&call, false),
            (vec![options[2].clone()], None)
        );
    }

    #[test]
    fn a_client_names_the_person_in_a_name_the_daemon_takes() {
        assert_eq!(person(&json!({"prompt": []})), Ok(None));
        assert_eq!(
            person(&json!({"_meta": {"person": "ana.lopez"}})),
            Ok(Some("ana.lopez"))
        );
        for refused in [
            json!(""),
            json!("Ana Lopez"),
            json!("a".repeat(129)),
            json!({"name": "ana"}),
        ] {
            assert!(
                person(&json!({"_meta": {"person": refused}})).is_err(),
                "{refused}"
            );
        }
    }

    #[test]
    fn a_listed_session_names_a_bot_and_its_identity() {
        let id = lead_session("calc.lead.billing", 7, Some("00ab"));
        assert_eq!(id, "calc.lead.billing#7@00ab");
        let pinned = listed_bot(&id).unwrap();
        assert_eq!(
            (pinned.bot.as_str(), pinned.bot_id, pinned.store.as_deref()),
            ("calc.lead.billing", Some(7), Some("00ab"))
        );
        let unstored = listed_bot(&lead_session("calc.lead", 7, None)).unwrap();
        assert_eq!((unstored.bot.as_str(), unstored.store), ("calc.lead", None));
        // A task too, which only `a_task` lets open; only by its identity.
        assert_eq!(listed_bot("calc.fix-cart#7").unwrap().bot, "calc.fix-cart");
        assert!(listed_bot("calc.lead").is_none());
        assert!(listed_bot("calc.lead#x").is_none());
        assert!(listed_bot("#7").is_none());
    }

    #[test]
    fn a_task_is_a_bot_a_lead_started() {
        let bot = |name: &str, by: Option<&str>| json!({"name": name, "created_by": by});
        assert!(task(&bot("calc.fix", Some("calc.lead"))));
        assert!(task(&bot("calc.fix", Some("calc.lead.billing"))));
        // Not a lead, one no lead started, nor a lead's side chat.
        assert!(!task(&bot("calc.lead.billing", Some("calc.lead"))));
        assert!(!task(&bot("calc.check", Some("calc.fix"))));
        assert!(!task(&bot("calc.loose", None)));
        let mut side = bot("calc.lead.side-1a2b", Some("calc.lead"));
        side["expire_ms"] = json!(60_000);
        assert!(!task(&side));
        // Named as `start_task` names it.
        let named = |name: &str| task_bot("calc", &json!({"name": name}));
        assert_eq!(named(" fix ").as_deref(), Some("calc.fix"));
        assert_eq!(named("calc.fix").as_deref(), Some("calc.fix"));
        assert_eq!(task_bot("calc", &json!({})), None);
    }

    #[test]
    fn only_a_call_waiting_on_the_person_is_put_to_them() {
        assert!(for_person(&json!({"gates": ["manual"]})));
        assert!(for_person(
            &json!({"gates": ["auto"], "asked": [{"tag": "auto"}]})
        ));
        assert!(!for_person(&json!({"gates": ["auto"]})));
        assert!(!for_person(&json!({"gates": ["auto"], "asked": []})));
    }

    #[test]
    fn long_output_is_cut_on_a_character() {
        let long = "é".repeat(OUTPUT_BYTES);
        let cut = cut(&long);
        assert!(cut.len() <= OUTPUT_BYTES + 4);
        assert!(cut.ends_with('…'));
    }

    /// An agent for tests, its daemon nowhere: what it writes is kept.
    fn test_agent() -> Arc<Agent> {
        let dir = std::env::temp_dir().join(crate::unique("acp-test"));
        Agent::new(dir.join("store"), dir.join("socket"), None)
    }

    fn written(agent: &Agent) -> Vec<Value> {
        std::mem::take(&mut *agent.out.written.lock().unwrap())
    }

    /// The updates among what was written, each with its session.
    fn updates(written: &[Value]) -> Vec<(String, Value)> {
        (written.iter())
            .filter(|m| m["method"] == "session/update")
            .map(|m| {
                let session = m["params"]["sessionId"].as_str().unwrap_or("").to_owned();
                (session, m["params"]["update"].clone())
            })
            .collect()
    }

    /// A session of `bot`, on `client`, in the agent's list.
    fn bound_session(
        agent: &Agent,
        id: &str,
        client: Arc<Client>,
        bot: &str,
        parent: Option<(&str, &str)>,
    ) -> Arc<Session> {
        let session = Arc::new(Session {
            id: id.to_owned(),
            cwd: PathBuf::from("/w"),
            parent: parent.map(|(s, b)| (s.to_owned(), b.to_owned())),
            state: AsyncMutex::new(State {
                bound: Some(Bound {
                    bot: bot.to_owned(),
                    bot_id: Some(1),
                    client,
                    project: None,
                    workspace: "/w".into(),
                    moving: None,
                    model: "openai/gpt-6".into(),
                    effort: None,
                    speed: None,
                    speeds: Vec::new(),
                }),
                ..State::default()
            }),
            follower: Mutex::new(None),
            switching: AsyncMutex::new(()),
            children: Mutex::new(BTreeMap::new()),
        });
        (agent.sessions.lock().unwrap()).insert(id.to_owned(), session.clone());
        session
    }

    fn event(kind: &str, bot: &str, turn: i64, data: Value) -> Value {
        json!({"event": kind, "bot": bot, "turn": turn, "data": data})
    }

    #[tokio::test]
    async fn the_handshake_is_version_2_or_none() {
        let agent = test_agent();
        let request = |method: &str, params: Value| json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        // Nothing before `initialize`.
        agent
            .clone()
            .request(request("session/list", json!({})))
            .await;
        assert_eq!(written(&agent)[0]["error"]["code"], INVALID_REQUEST);
        // An older version is refused with the versions Sonny speaks.
        agent
            .clone()
            .request(request("initialize", json!({"protocolVersion": 1})))
            .await;
        let refused = &written(&agent)[0]["error"];
        assert_eq!(refused["code"], UNSUPPORTED_VERSION);
        assert_eq!(refused["data"], json!({"requested": 1, "supported": [2]}));
        for bad in [json!("2"), json!(70000), Value::Null] {
            agent
                .clone()
                .request(request("initialize", json!({"protocolVersion": bad})))
                .await;
            assert_eq!(written(&agent)[0]["error"]["code"], INVALID_PARAMS);
        }
        // A newer one gets version 2, in its shape.
        let asked = json!({"protocolVersion": 3, "info": {"name": "c", "version": "1"},
            "capabilities": {"elicitation": {"form": {}}}});
        agent.clone().request(request("initialize", asked)).await;
        let result = written(&agent)[0]["result"].clone();
        assert_eq!(result["protocolVersion"], 2);
        assert_eq!(result["info"]["name"], "sonny");
        assert_eq!(
            result["capabilities"],
            json!({"session": {"prompt": {"image": {}, "embeddedContext": {}}}})
        );
        assert!(agent.forms.load(Ordering::Relaxed));
        // A session not open is the protocol's not-found, naming it; one
        // closed already closes again; an unknown method is not found.
        let prompt = json!({"sessionId": "s9", "prompt": [{"type": "text", "text": "hi"}]});
        agent
            .clone()
            .request(request("session/prompt", prompt))
            .await;
        let missing = &written(&agent)[0]["error"];
        assert_eq!(
            (&missing["code"], &missing["data"]),
            (&json!(SESSION_NOT_FOUND), &json!({"sessionId": "s9"}))
        );
        agent
            .clone()
            .request(request("session/close", json!({"sessionId": "s9"})))
            .await;
        assert_eq!(written(&agent)[0]["result"], json!({}));
        agent
            .clone()
            .request(request("session/load", json!({})))
            .await;
        assert_eq!(written(&agent)[0]["error"]["code"], METHOD_NOT_FOUND);
    }

    #[tokio::test]
    async fn a_tasks_session_takes_only_a_cancel() {
        let agent = test_agent();
        agent.initialized.store(true, Ordering::Relaxed);
        let client = crate::tests::daemon_answering(|_| json!({})).await;
        bound_session(
            &agent,
            "calc.fix#9",
            client,
            "calc.fix",
            Some(("s1", "calc.lead")),
        );
        for method in [
            "session/prompt",
            "session/set_config_option",
            "session/close",
        ] {
            let asked = json!({"jsonrpc": "2.0", "id": 1, "method": method,
                "params": {"sessionId": "calc.fix#9", "prompt": [{"type": "text", "text": "x"}]}});
            agent.clone().request(asked).await;
            assert_eq!(
                written(&agent)[0]["error"]["code"],
                INVALID_PARAMS,
                "{method}"
            );
        }
    }

    #[tokio::test]
    async fn a_scripts_plans_and_reactions_reach_the_client_as_direct_ones_do() {
        let agent = test_agent();
        let plan = json!({"steps": ["[>] Read"]}).to_string();
        let react = json!({"emoji": "eyes"}).to_string();
        let client = crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
            Some("step_calls") => json!({"steps": [
                {"call_id": "c1/1", "name": crate::plan::TOOL, "arguments": plan, "output": "ok"},
                {"call_id": "c1/2", "name": reactions::TOOL, "arguments": react, "output": "ok"},
            ]}),
            _ => json!({}),
        })
        .await;
        let session = bound_session(&agent, "s1", client, "calc.lead", None);
        let bot = "calc.lead";
        session
            .on(&agent, &event("accepted", bot, 7, json!({})))
            .await;
        let started = json!({"call_id": "c1", "name": "exec", "arguments": "{}"});
        session
            .on(&agent, &event("tool_started", bot, 7, started))
            .await;
        written(&agent);
        let done = json!({"call_id": "c1", "node": 6, "stepped": true});
        session
            .on(&agent, &event("tool_completed", bot, 7, done))
            .await;
        let written = written(&agent);
        let plans: Vec<Value> = (updates(&written).into_iter())
            .map(|(_, u)| u)
            .filter(|u| u["sessionUpdate"] == "plan_update")
            .collect();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0]["plan"]["entries"][0]["content"], "Read");
        let reactions: Vec<&Value> = written.iter().filter(|m| m["method"] == REACT).collect();
        assert_eq!(reactions.len(), 1);
        assert_eq!(reactions[0]["params"]["emoji"], "eyes");
    }

    #[tokio::test]
    async fn a_prompt_in_line_is_the_sessions_work_until_it_ends() {
        let agent = test_agent();
        let client = crate::tests::daemon_answering(|asked| match asked["op"].as_str() {
            Some("submit") => json!({"message": 9, "duplicate": false}),
            _ => json!({}),
        })
        .await;
        let session = bound_session(&agent, "s1", client, "calc.lead", None);
        let states = |agent: &Agent| -> Vec<Value> {
            (updates(&written(agent)).into_iter())
                .map(|(_, u)| u)
                .filter(|u| u["sessionUpdate"] == "state_update")
                .map(|u| json!([u["state"], u.get("stopReason")]))
                .collect()
        };
        let params = json!({"sessionId": "s1", "prompt": [{"type": "text", "text": "go"}]});
        // The lead idle but unable to take it yet, as while paused.
        session.prompt(&agent, &params).await.unwrap();
        assert_eq!(states(&agent), [json!(["running", null])]);
        // Withdrawn elsewhere while another prompt's answer was on its way,
        // before this one's came: its answer ends its work so.
        let other = test_agent();
        let client = crate::tests::daemon_answering(|asked| match asked["op"].as_str() {
            Some("submit") => json!({"message": 12, "duplicate": false}),
            _ => json!({}),
        })
        .await;
        let session = bound_session(&other, "s2", client, "calc.lead", None);
        session.state.lock().await.sending = 1;
        let withdrawn = json!({"event": "message_ended", "bot": "calc.lead", "turn": null,
            "message": 12, "data": {"status": "withdrawn"}});
        session.on(&other, &withdrawn).await;
        session.prompt(&other, &params).await.unwrap();
        assert_eq!(states(&other), [json!(["idle", "cancelled"])]);
        assert!(session.state.lock().await.queued.is_empty());
    }

    #[tokio::test]
    async fn a_prompt_sent_again_still_in_line_is_the_sessions_work() {
        let agent = test_agent();
        let client = crate::tests::daemon_answering(|asked| match asked["op"].as_str() {
            Some("submit") => json!({"message": 9, "duplicate": true, "status": "queued"}),
            _ => json!({}),
        })
        .await;
        // Resumed: nothing known of the line yet.
        let session = bound_session(&agent, "s1", client, "calc.lead", None);
        let params = json!({"sessionId": "s1", "idempotencyKey": "k1",
            "prompt": [{"type": "text", "text": "go"}]});
        session.prompt(&agent, &params).await.unwrap();
        let shown: Vec<Value> = (updates(&written(&agent)).into_iter())
            .map(|(_, u)| u)
            .filter(|u| {
                matches!(
                    u["sessionUpdate"].as_str(),
                    Some("state_update" | "user_message")
                )
            })
            .map(|u| json!([u["sessionUpdate"], u.get("state")]))
            .collect();
        // Shown once already, before the connection was lost.
        assert_eq!(shown, [json!(["state_update", "running"])]);
        let state = session.state.lock().await;
        assert!(state.queued.contains(&9) && state.sent.contains(&9));
    }

    #[tokio::test]
    async fn a_follow_up_that_comes_into_line_is_the_sessions_work() {
        let agent = test_agent();
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = asked.clone();
        let client = crate::tests::daemon_answering(move |request| {
            seen.lock().unwrap().push(request.clone());
            json!({})
        })
        .await;
        // A task's session, idle, whose lead sends it more while no turn
        // can start.
        let session = bound_session(&agent, "s1", client, "calc.fix", None);
        written(&agent);
        let queued = json!({"event": "queued", "bot": "calc.fix", "turn": null,
            "message": 6, "data": {"status": "queued"}});
        session.on(&agent, &queued).await;
        let states: Vec<Value> = (updates(&written(&agent)).into_iter())
            .map(|(_, u)| u)
            .filter(|u| u["sessionUpdate"] == "state_update")
            .map(|u| u["state"].clone())
            .collect();
        assert_eq!(states, [json!("running")]);
        // Stopped, it is stopped too.
        session.cancel(&agent.out).await;
        let interrupted: Vec<Value> = (asked.lock().unwrap().iter())
            .filter(|request| request["op"] == "interrupt")
            .map(|request| request["turn"].clone())
            .collect();
        assert_eq!(interrupted, [json!(6)]);
    }

    #[tokio::test]
    async fn a_follow_up_found_in_line_ends_the_work_when_withdrawn() {
        let agent = test_agent();
        let client = crate::tests::daemon_answering(|_| json!({})).await;
        let session = bound_session(&agent, "s1", client, "calc.fix", None);
        // A follow-up the session found waiting when it adopted the task,
        // not one it sent.
        session.state.lock().await.queued.insert(6);
        written(&agent);
        let withdrawn = json!({"event": "message_ended", "bot": "calc.fix", "turn": null,
            "message": 6, "data": {"status": "withdrawn"}});
        session.on(&agent, &withdrawn).await;
        let states: Vec<Value> = (updates(&written(&agent)).into_iter())
            .map(|(_, u)| u)
            .filter(|u| u["sessionUpdate"] == "state_update")
            .map(|u| json!([u["state"], u.get("stopReason")]))
            .collect();
        assert_eq!(states, [json!(["idle", "cancelled"])]);
    }

    #[tokio::test]
    async fn a_live_call_ran_in_its_turns_folder() {
        let agent = test_agent();
        let shell = json!({"stdout": "a\n", "stderr": "", "exit_code": 0, "success": true});
        let history = vec![(
            6,
            7,
            json!({"type": "function_call_output", "call_id": "c1", "output": shell.to_string()}),
        )];
        let client = crate::tests::daemon_answering(move |asked| {
            crate::tests::history_read(&history, asked).unwrap_or(json!({}))
        })
        .await;
        // Bound in /w, and moved to /new by the turn that takes it there.
        let session = bound_session(&agent, "s1", client, "calc.lead", None);
        let bot = "calc.lead";
        session
            .on(
                &agent,
                &event("accepted", bot, 7, json!({"workspace": "/new"})),
            )
            .await;
        let arguments = json!({"command": "ls"}).to_string();
        let started = json!({"call_id": "c1", "name": "shell", "arguments": arguments});
        session
            .on(&agent, &event("tool_started", bot, 7, started))
            .await;
        session
            .on(
                &agent,
                &event(
                    "tool_completed",
                    bot,
                    7,
                    json!({"call_id": "c1", "node": 6}),
                ),
            )
            .await;
        let cwds: Vec<Value> = (updates(&written(&agent)).into_iter())
            .map(|(_, u)| u)
            .filter(|u| u["sessionUpdate"] == "terminal_update")
            .map(|u| u["cwd"].clone())
            .collect();
        assert_eq!(cwds, [json!("/new/")]);
    }

    #[tokio::test]
    async fn a_prompt_waiting_behind_a_turn_ends_with_its_own_turn() {
        let agent = test_agent();
        let client = crate::tests::daemon_answering(|_| json!({})).await;
        let session = bound_session(&agent, "s1", client, "calc.lead", None);
        let bot = "calc.lead";
        session
            .on(&agent, &event("accepted", bot, 7, json!({})))
            .await;
        // Sent while turn 7 ran, and in line for the next.
        session.state.lock().await.queued.insert(8);
        let ended = json!({"status": "completed"});
        let ends = |agent: &Agent| -> Vec<Value> {
            (updates(&written(agent)).into_iter())
                .map(|(_, u)| u)
                .filter(|u| u["sessionUpdate"] == "state_update" && u.get("stopReason").is_some())
                .map(|u| json!([u["state"], u["stopReason"]]))
                .collect()
        };
        written(&agent);
        session
            .on(&agent, &event("turn_finished", bot, 7, ended.clone()))
            .await;
        // Not done: it runs on to the prompt in line, however it is asked.
        assert_eq!(ends(&agent), Vec::<Value>::new());
        let now = session.state.lock().await.snapshot(&BTreeMap::new());
        assert_eq!(now["state"], "running");
        session
            .on(&agent, &event("accepted", bot, 8, json!({})))
            .await;
        session
            .on(&agent, &event("turn_finished", bot, 8, ended))
            .await;
        assert_eq!(ends(&agent), [json!(["idle", "end_turn"])]);
    }

    #[tokio::test]
    async fn a_turn_reports_its_work_as_the_sessions_state() {
        let agent = test_agent();
        let shell = json!({"stdout": "a\n", "stderr": "", "exit_code": 0, "success": true});
        let history = vec![
            (
                6,
                7,
                json!({"type": "function_call_output", "call_id": "c1",
                "output": shell.to_string()}),
            ),
            (
                5,
                7,
                json!({"type": "message", "role": "user",
                "content": [{"type": "input_text", "text": "calc.fix finished"}]}),
            ),
        ];
        let client = crate::tests::daemon_answering(move |asked| {
            crate::tests::history_read(&history, asked).unwrap_or(json!({}))
        })
        .await;
        let session = bound_session(&agent, "s1", client, "calc.lead", None);
        let bot = "calc.lead";
        // A turn the bot took on its own, as the lookout woke it.
        session
            .on(&agent, &event("accepted", bot, 7, json!({"node": 5})))
            .await;
        let arguments = json!({"command": "ls"}).to_string();
        let started = json!({"call_id": "c1", "name": "shell", "arguments": arguments});
        session
            .on(&agent, &event("tool_started", bot, 7, started))
            .await;
        let done = json!({"call_id": "c1", "node": 6});
        session
            .on(&agent, &event("tool_completed", bot, 7, done))
            .await;
        let ended = json!({"status": "completed"});
        session
            .on(&agent, &event("turn_finished", bot, 7, ended))
            .await;
        let updates: Vec<Value> = updates(&written(&agent))
            .into_iter()
            .map(|(_, u)| u)
            .collect();
        assert_eq!(
            updates[0],
            json!({"sessionUpdate": "state_update", "state": "running", "background": []})
        );
        assert_eq!(
            updates[1],
            json!({"sessionUpdate": "user_message", "messageId": "calc.lead/7",
                "content": [{"type": "text", "text": "calc.fix finished"}]})
        );
        assert_eq!(
            (
                &updates[2]["sessionUpdate"],
                &updates[2]["toolCallId"],
                &updates[2]["status"]
            ),
            (
                &json!("tool_call_update"),
                &json!("7/c1"),
                &json!("in_progress")
            )
        );
        // A command that exited is a terminal: its output and exit status.
        assert_eq!(
            updates[3],
            json!({"sessionUpdate": "terminal_update", "terminalId": "7/c1", "command": "ls",
                "cwd": "/w/", "output": {"data": "YQo="}, "exitStatus": {"exitCode": 0}})
        );
        assert_eq!(
            updates[4],
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "7/c1",
                "status": "completed", "content": [{"type": "terminal", "terminalId": "7/c1"}]})
        );
        assert_eq!(
            updates[5],
            json!({"sessionUpdate": "state_update", "state": "idle", "background": [],
                "stopReason": "end_turn"})
        );
        assert_eq!(updates.len(), 6);
    }

    #[tokio::test]
    async fn a_message_the_session_sent_is_not_shown_again() {
        let agent = test_agent();
        let client = crate::tests::daemon_answering(|_| json!({})).await;
        let session = bound_session(&agent, "s1", client, "calc.lead", None);
        session.state.lock().await.sent.insert(7);
        session
            .on(
                &agent,
                &event("accepted", "calc.lead", 7, json!({"node": 5})),
            )
            .await;
        let first = updates(&written(&agent));
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].1["state"], "running");
        // A turn that failed ends with its error; a stopped one cancelled,
        // its calls still shown running with it.
        session.state.lock().await.calls.insert(
            (Some(7), "c2".into()),
            ("read".into(), json!({"path": "a"})),
        );
        let failed = json!({"status": "failed", "error": "provider_error", "detail": "boom"});
        session
            .on(&agent, &event("turn_finished", "calc.lead", 7, failed))
            .await;
        let updates = updates(&written(&agent));
        assert_eq!(
            updates[0].1,
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "7/c2", "status": "failed"})
        );
        assert_eq!(updates[1].1["stopReason"], "error");
        assert_eq!(
            updates[1].1["error"],
            json!({"code": FAILED, "message": "boom"})
        );
    }

    #[tokio::test]
    async fn a_call_a_message_lifted_is_still_asked_after_its_turn() {
        let agent = test_agent();
        let client = crate::tests::daemon_answering(|_| json!({})).await;
        let session = bound_session(&agent, "s1", client, "calc.lead", None);
        {
            let mut state = session.state.lock().await;
            state.running = Some(7);
            state.gated.insert((Some(7), "c1".into()), 4);
            state.asking.insert(
                1,
                Waiting {
                    holds: Some(7),
                    call: (Some(7), "c1".into()),
                },
            );
        }
        let lifted = json!({"call_id": "c1"});
        session
            .on(&agent, &event("call_lifted", "calc.lead", 7, lifted))
            .await;
        session
            .on(
                &agent,
                &event(
                    "turn_finished",
                    "calc.lead",
                    7,
                    json!({"status": "completed"}),
                ),
            )
            .await;
        let state = session.state.lock().await;
        assert_eq!(state.asking[&1].holds, None);
        let said = written(&agent);
        assert!(!said.iter().any(|m| m["method"] == "$/cancel_request"));
        let [.., (_, end)] = &updates(&said)[..] else {
            panic!("no update")
        };
        assert_eq!(end["stopReason"], "end_turn");
        assert_eq!(
            end["background"],
            json!([{"type": "tool_call", "toolCallId": "7/c1"}])
        );
    }

    #[tokio::test]
    async fn a_keyed_prompt_sent_again_is_the_message_it_first_sent() {
        let agent = test_agent();
        let submitted = Arc::new(Mutex::new(Vec::new()));
        let seen = submitted.clone();
        // As the daemon checks a key sent again against the first: field by
        // field, the first that differs named; a folder not named is the
        // first's.
        let client = crate::tests::daemon_answering(move |asked| {
            if asked["op"] != "submit" {
                return json!({});
            }
            let mut sent = seen.lock().unwrap();
            sent.push(asked.clone());
            let Some(first) = sent.first().cloned() else {
                return json!({});
            };
            if sent.len() == 1 {
                return json!({"message": 9, "duplicate": false});
            }
            let differs = ["prompt", "workspace", "delivery", "person"]
                .into_iter()
                .find(|field| {
                    let named = !asked[*field].is_null() || *field != "workspace";
                    named && asked[*field] != first[*field]
                });
            match differs {
                Some(field) => json!({"error": "idempotency_conflict",
                    "detail": format!("{field} differs from the request that sent message 9"),
                    "field": field, "message": 9}),
                None => json!({"message": 9, "duplicate": true}),
            }
        })
        .await;
        let session = bound_session(&agent, "s1", client, "calc.lead", None);
        if let Some(bound) = &mut session.state.lock().await.bound {
            bound.moving = Some("/elsewhere".into());
        }
        let params = json!({"sessionId": "s1", "idempotencyKey": "k1",
            "prompt": [{"type": "text", "text": "go"}]});
        let first = session.prompt(&agent, &params).await.unwrap();
        assert_eq!(first["messageId"], "calc.lead/9");
        assert_eq!(submitted.lock().unwrap()[0]["delivery"], "queue");
        let shown = |agent: &Agent| {
            (updates(&written(agent)).into_iter())
                .filter(|(_, u)| u["sessionUpdate"] == "user_message")
                .count()
        };
        assert_eq!(shown(&agent), 1);
        // Lost on the way and sent again where the lead no longer moves,
        // as after a resume: the same message, shown once.
        if let Some(bound) = &mut session.state.lock().await.bound {
            bound.moving = None;
        }
        let again = session.prompt(&agent, &params).await.unwrap();
        assert_eq!(again["messageId"], "calc.lead/9");
        assert_eq!(shown(&agent), 0);
        // Sent again by someone else, or with other words: another request.
        let ana = json!({"sessionId": "s1", "idempotencyKey": "k1",
            "prompt": [{"type": "text", "text": "go"}], "_meta": {"person": "ana"}});
        let other = json!({"sessionId": "s1", "idempotencyKey": "k1",
            "prompt": [{"type": "text", "text": "stop"}]});
        for refused in [ana, other] {
            assert_eq!(
                session.prompt(&agent, &refused).await.err().map(|e| e.0),
                Some(INVALID_PARAMS)
            );
        }
    }

    #[tokio::test]
    async fn oversized_history_replays_a_notice_between_the_surrounding_messages() {
        let agent = test_agent();
        let session = bound_session(
            &agent,
            "s1",
            crate::tests::oversized_history().await,
            "b",
            None,
        );
        agent.out.hold("s1");
        session.replay(&agent.out).await.unwrap();
        let replay = updates(&written(&agent));
        let visible: Vec<_> = replay
            .iter()
            .map(|(_, update)| {
                (
                    update["sessionUpdate"].as_str(),
                    update["content"][0]["text"]
                        .as_str()
                        .or(update["title"].as_str()),
                )
            })
            .collect();
        assert_eq!(
            visible,
            [
                (Some("agent_message"), Some("Before the gap")),
                (
                    Some("notice"),
                    Some("History item 2 is too large to display.")
                ),
                (Some("agent_message"), Some("After the gap")),
            ]
        );
    }

    #[tokio::test]
    async fn a_replay_that_cannot_read_its_history_fails() {
        let agent = test_agent();
        let client = crate::tests::daemon_answering(|asked| match asked["op"].as_str() {
            Some("history_nodes") => json!({"nodes": [{"node": 3, "turn": 1}], "next_from": null}),
            _ => json!({"error": {"code": "storage_error", "message": "gone"}}),
        })
        .await;
        let session = bound_session(&agent, "s1", client, "calc.lead", None);
        assert!(session.replay(&agent.out).await.is_err());
    }

    #[tokio::test]
    async fn a_request_withdrawn_while_held_is_never_sent() {
        let agent = test_agent();
        agent.out.hold("s1");
        let (id, _answer) = agent.out.reserve();
        agent
            .out
            .request(id, "session/request_permission", json!({"sessionId": "s1"}));
        agent.out.withdraw(id);
        agent.out.release("s1").await;
        assert_eq!(written(&agent), Vec::<Value>::new());
    }

    #[tokio::test]
    async fn a_stopped_session_takes_back_its_open_forms() {
        let agent = test_agent();
        let client = crate::tests::daemon_answering(|_| json!({})).await;
        let session = bound_session(&agent, "s1", client, "calc.lead", None);
        let _answer =
            session
                .state
                .lock()
                .await
                .form(&agent.out, "ask:7/c1", json!({"sessionId": "s1"}));
        written(&agent);
        session.stop(&agent.out);
        let said = written(&agent);
        assert!(said.iter().any(|m| m["method"] == "$/cancel_request"));
        assert!(session.state.lock().await.forms.is_empty());
    }

    #[tokio::test]
    async fn a_stopped_session_asks_nothing_more() {
        let agent = test_agent();
        let client = crate::tests::daemon_answering(|_| json!({})).await;
        let session = bound_session(&agent, "s1", client.clone(), "calc.lead", None);
        session.stop(&agent.out);
        written(&agent);
        // A call whose arguments were still being read when it closed.
        let call = json!({"call_id": "c1", "name": "shell", "turn": 7,
            "arguments": {"command": "ls"}});
        ask(&agent, &session, &client, "calc.lead", &call).await;
        let said = written(&agent);
        assert!(
            !said
                .iter()
                .any(|m| m["method"] == "session/request_permission")
        );
        assert!(session.state.lock().await.asking.is_empty());
    }

    #[tokio::test]
    async fn states_held_while_a_task_thread_opens_keep_their_order() {
        let agent = test_agent();
        let client = crate::tests::daemon_answering(|_| json!({})).await;
        let session = bound_session(&agent, "s1", client, "calc.lead", None);
        let mut state = session.state.lock().await;
        state.opening = 1;
        session.say_state(
            &agent,
            &mut state,
            json!({"state": "idle", "stopReason": "end_turn"}),
        );
        session.say_state(&agent, &mut state, json!({"state": "running"}));
        assert!(written(&agent).is_empty());
        let held: Vec<Value> = state.held.iter().map(|u| u["state"].clone()).collect();
        assert_eq!(held, [json!("idle"), json!("running")]);
    }

    #[tokio::test]
    async fn a_resumed_lead_adopts_a_task_whose_brief_waits_in_line() {
        let agent = test_agent();
        let client = crate::tests::daemon_answering(|asked| match asked["op"].as_str() {
            Some("bots") => json!({"bots": [{"name": "calc.fix", "bot_id": 9,
                "created_by": "calc.lead", "running_turn": null, "last": null}],
                "next_after": null}),
            // The project's tasks, then the task's own: its brief ran, and
            // the lead's next message waits for room.
            Some("messages") if asked["waiting"] == true => match asked["bot"].as_str() {
                Some("calc.*" | "calc.fix") => json!({"messages": [{"bot": "calc.fix",
                        "bot_id": 9, "message": 6, "status": "queued"}], "next_after": null}),
                _ => json!({"messages": [], "next_after": null}),
            },
            Some("messages") => json!({"messages": [{"message": 4, "status": "completed"}]}),
            Some("prompts") => json!({"prompts": [{"text": "Fix it"}]}),
            Some("inspect") => json!({"name": "calc.fix", "bot_id": 9, "workspace": "/w"}),
            _ => json!({}),
        })
        .await;
        let session = bound_session(&agent, "s1", client.clone(), "calc.lead", None);
        session.adopt_tasks(&agent, &client, 3).await;
        let child = {
            let sessions = agent.sessions.lock().unwrap();
            let child = sessions.iter().find(|(id, _)| id.starts_with("s1/"));
            child
                .map(|(_, child)| child.clone())
                .expect("its task is followed")
        };
        // What waits in line is the subagent's to take back on cancel.
        assert!(child.state.lock().await.queued.contains(&6));
    }

    /// A lead's history, newest first: it asked "Old?" in turn 2 and the
    /// person wrote past it in turn 3, leaving it open; it asked "Ship
    /// it?" in turn 4; and, when `moved_on`, the person wrote again in
    /// turn 5.
    fn older_and_newer_asks(moved_on: bool) -> Vec<(i64, i64, Value)> {
        let call = |id: &str, question: &str| {
            let arguments = json!({"question": question, "why": "w",
                "options": [{"label": "Now", "explanation": "e"},
                            {"label": "Later", "explanation": "e"}]});
            json!({"type": "function_call", "name": asks::TOOL, "call_id": id,
                "arguments": arguments.to_string()})
        };
        let taken = |id: &str| {
            json!({"type": "function_call_output", "call_id": id,
                "output": "{\"asked\": true}"})
        };
        let said = |text: &str| {
            json!({"type": "message", "role": "user",
                "content": [{"type": "input_text", "text": text}]})
        };
        let mut history = Vec::new();
        if moved_on {
            history.push((30, 5, said("test")));
        }
        history.extend([
            (21, 4, taken("c1")),
            (20, 4, call("c1", "Ship it?")),
            (15, 3, said("Go on without it")),
            (11, 2, taken("c0")),
            (10, 2, call("c0", "Old?")),
        ]);
        history
    }

    /// A bind replays from the start of the oldest work still open that
    /// the thread shows, the running turn or the turn of a call lifted out
    /// of it that still waits, never from the bot's first event; with none
    /// open, from the moment it looked. A command an older turn left
    /// running, a lead's standing loop, is not that work, however old.
    /// What waits in line is read whole, every page.
    #[tokio::test]
    async fn a_bind_replays_from_the_oldest_work_still_open() {
        let open = |running: Value, processes: bool| {
            crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
                Some("inspect") => json!({"name": "calc.lead", "running_turn": running}),
                Some("processes") if processes => match asked["after"].is_null() {
                    true => json!({"processes": [
                            {"turn": 2, "kind": "detached", "started_ms": 200},
                            {"turn": 30, "kind": "call"}],
                        "next_after": {"bot": "calc.lead", "handle": "proc:9"}}),
                    false => json!({"processes": [
                        {"turn": 12, "kind": "call"},
                        {"turn": 3, "kind": "background", "started_ms": 300},
                        {"turn": 4, "kind": "terminal", "started_ms": 400}]}),
                },
                Some("processes") if running == json!(50) => json!({"processes": [
                    {"turn": 2, "kind": "detached", "started_ms": 200}]}),
                Some("processes") => json!({"processes": []}),
                Some("turns") => {
                    let turn = asked["after"].as_i64().unwrap() + 1;
                    let started = match turn {
                        50 => json!(6000),
                        40 => json!(5000),
                        30 => json!(3000),
                        12 => json!(2000),
                        _ => Value::Null,
                    };
                    json!({"turns": [{"message": turn, "started_ms": started}]})
                }
                Some("messages") if asked["waiting"] == true => match asked["after"].as_i64() {
                    Some(0) => json!({"messages": [{"message": 7}], "next_after": 7}),
                    _ => json!({"messages": [{"message": 9}], "next_after": null}),
                },
                _ => json!({}),
            })
        };
        let client = open(json!(40), true).await;
        let (since, in_line) = replay_from(&client, "calc.lead").await.unwrap();
        assert_eq!(since, 2000);
        assert_eq!(in_line, HashSet::from([7, 9]));
        // Nothing open: from when it looked, which replays nothing older.
        let before = now_ms();
        let client = open(Value::Null, false).await;
        let (since, _) = replay_from(&client, "calc.lead").await.unwrap();
        assert!(since >= before && since <= now_ms());
        // A turn open whose start is not known: the whole history.
        let client = open(json!(41), false).await;
        let (since, _) = replay_from(&client, "calc.lead").await.unwrap();
        assert_eq!(since, 0);
        // A lead whose detached loop has run since its turn 2: a thread on
        // it replays from its running turn, as one on any other lead does.
        let client = open(json!(50), false).await;
        let (since, _) = replay_from(&client, "calc.lead").await.unwrap();
        assert_eq!(since, 6000);
        // And with no turn running, from when it looked.
        let before = now_ms();
        let client = crate::tests::daemon_answering(|asked| match asked["op"].as_str() {
            Some("inspect") => json!({"name": "calc.lead", "running_turn": null}),
            Some("processes") => json!({"processes": [
                {"turn": 2, "kind": "detached", "started_ms": 200}]}),
            Some("turns") => json!({"turns": [{"message": 2, "started_ms": 100}]}),
            _ => json!({}),
        })
        .await;
        let (since, _) = replay_from(&client, "calc.lead").await.unwrap();
        assert!(since >= before && since <= now_ms());
    }

    /// A replay the daemon lets go of before it is live ends at the newest
    /// event handled, so the thread follows on from there, not from the
    /// bot's first event again.
    #[tokio::test]
    async fn a_replay_cut_short_ends_at_the_newest_event_it_handled() {
        use tokio::io::AsyncWriteExt;
        let dir = std::env::temp_dir().join(crate::unique("acp-cut"));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("agent.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let ready = json!({"event": "ready", "protocol": agent_client::PROTOCOL});
            let mut lines = format!("{ready}\n");
            for cursor in [4, 9, 12] {
                let event = json!({"event": "turn_finished", "bot": "calc.lead", "cursor": cursor});
                lines.push_str(&format!("{event}\n"));
            }
            stream.write_all(lines.as_bytes()).await.unwrap();
            // Let go of before `follow_live`, as for falling behind.
        });
        let (_client, mut events) = Client::connect(&socket).await.unwrap();
        let mut handled = Vec::new();
        let cursor = live(&mut events, |event| {
            handled.push(event["cursor"].clone());
            async {}
        })
        .await;
        assert_eq!(handled, [json!(4), json!(9), json!(12)]);
        assert_eq!(cursor, 12);
    }

    /// The forms put to `agent`'s client, by the first line of each.
    fn forms_put(agent: &Agent) -> Vec<String> {
        (written(agent).iter())
            .filter(|m| m["method"] == "elicitation/create")
            .map(|m| m["params"]["message"].as_str().unwrap_or("").to_owned())
            .map(|text| text.lines().next().unwrap_or("").to_owned())
            .collect()
    }

    /// A thread that comes late is put every question its lead put and
    /// still has open, the oldest first, not only its
    /// newest turn's: the lead went on to other turns, a check-in or a
    /// task's report, with them still waiting on the person. Each is put
    /// once a session, and a later turn's is left to the live follow.
    #[tokio::test]
    async fn a_thread_that_comes_is_put_every_open_question_oldest_first() {
        for moved_on in [false, true] {
            let history = older_and_newer_asks(moved_on);
            let client = crate::tests::daemon_answering(move |request| {
                crate::tests::history_read(&history, request).unwrap_or_else(|| json!({}))
            })
            .await;
            let agent = test_agent();
            let session = bound_session(&agent, "s1", client.clone(), "calc.lead", None);
            let newest = newest_turn(&client, "calc.lead").await;
            assert_eq!(newest, Some(if moved_on { 5 } else { 4 }));
            session
                .questions(&agent, &client, "calc.lead", newest.unwrap())
                .await;
            assert_eq!(forms_put(&agent), ["Old?", "Ship it?"]);
            // Put once: the same session coming again puts none.
            session
                .questions(&agent, &client, "calc.lead", newest.unwrap())
                .await;
            assert!(forms_put(&agent).is_empty());
        }
        // Up to the turn the thread found newest: one a later turn put
        // comes with its call.
        let history = older_and_newer_asks(true);
        let client = crate::tests::daemon_answering(move |request| {
            crate::tests::history_read(&history, request).unwrap_or_else(|| json!({}))
        })
        .await;
        let titles = |asks: Vec<asks::Ask>| -> Vec<String> {
            asks.into_iter().map(|ask| ask.question).collect()
        };
        assert_eq!(
            titles(open_asks(&client, "calc.lead", 3).await.unwrap().0),
            ["Old?"]
        );
        assert!(
            open_asks(&client, "calc.lead", 1)
                .await
                .unwrap()
                .0
                .is_empty()
        );
    }

    /// A thread that comes is put each question as its card says it, a
    /// step only the person can take too: read at its call, with what its
    /// result says happens meanwhile.
    #[tokio::test]
    async fn a_thread_that_comes_is_put_its_questions_as_their_cards_say_them() {
        let deadline = now_ms() / 1000 + 3600;
        let history = vec![
            (
                13,
                3,
                json!({"type": "function_call_output", "call_id": "c2",
                "output": json!({"if_unanswered": "wait", "deadline_s": deadline}).to_string()}),
            ),
            (
                12,
                3,
                json!({"type": "function_call", "name": asks::TOOL, "call_id": "c2",
                "arguments": json!({"question": "Sign in?", "why": "Run `aws sso login`.",
                    "one_way": true}).to_string()}),
            ),
            (
                11,
                2,
                json!({"type": "function_call_output", "call_id": "c1",
                "output": json!({"if_unanswered": "go_later", "deadline_s": deadline}).to_string()}),
            ),
            (
                10,
                2,
                json!({"type": "function_call", "name": asks::TOOL, "call_id": "c1",
                "arguments": json!({"question": "Ship it?", "why": "w", "recommended": 1,
                    "one_way": false, "options": [{"label": "Now", "explanation": "e"},
                    {"label": "Later", "explanation": "e"}]}).to_string()}),
            ),
        ];
        let client = crate::tests::daemon_answering(move |request| {
            crate::tests::history_read(&history, request).unwrap_or_else(|| json!({}))
        })
        .await;
        let (open, unread) = open_asks(&client, "calc.lead", 3).await.unwrap();
        assert!(unread.is_empty());
        let read: Vec<_> = (open.iter())
            .map(|ask| (ask.question.as_str(), ask.node, ask.deadline))
            .collect();
        assert_eq!(
            read,
            [
                ("Ship it?", Some(10), Some(deadline)),
                ("Sign in?", Some(12), Some(deadline))
            ]
        );
        for ask in &open {
            let message = form("s1", ask, None)["message"]
                .as_str()
                .unwrap()
                .to_owned();
            let meanwhile = message.rsplit("\n\n").next().unwrap();
            assert!(card(ask).contains(meanwhile), "{message}");
            assert!(meanwhile.contains(" at "), "{message}");
        }
    }

    /// A question answered, or closed by its agent, is not put; one still
    /// open is.
    #[tokio::test]
    async fn a_thread_that_comes_is_not_put_a_question_settled_since() {
        // Answered by a pick in turn 5, then "Tag it?" asked in turn 6.
        let history = crate::tests::asked_history(true, true);
        let client = crate::tests::daemon_answering(move |request| {
            crate::tests::history_read(&history, request).unwrap_or_else(|| json!({}))
        })
        .await;
        let agent = test_agent();
        let session = bound_session(&agent, "s1", client.clone(), "calc.lead", None);
        session.questions(&agent, &client, "calc.lead", 6).await;
        assert_eq!(forms_put(&agent), ["Tag it?"]);
        // "Old?" withdrawn by the lead with close_ask in turn 5.
        let mut history = older_and_newer_asks(false);
        let close = json!({"type": "function_call", "name": asks::CLOSE, "call_id": "k1",
            "arguments": json!({"id": "ask:2/c0", "outcome": "withdrawn",
                "note": "moot"}).to_string()});
        let closed = json!({"type": "function_call_output", "call_id": "k1",
            "output": json!({"closed": "ask:2/c0"}).to_string()});
        history.splice(0..0, [(41, 5, closed), (40, 5, close)]);
        let client = crate::tests::daemon_answering(move |request| {
            crate::tests::history_read(&history, request).unwrap_or_else(|| json!({}))
        })
        .await;
        let agent = test_agent();
        let session = bound_session(&agent, "s1", client.clone(), "calc.lead", None);
        session.questions(&agent, &client, "calc.lead", 5).await;
        assert_eq!(forms_put(&agent), ["Ship it?"]);
        // Closed while the history was read, as the live follow saw it:
        // the read, which found it open, does not put it.
        let history = older_and_newer_asks(false);
        let client = crate::tests::daemon_answering(move |request| {
            crate::tests::history_read(&history, request).unwrap_or_else(|| json!({}))
        })
        .await;
        let agent = test_agent();
        let session = bound_session(&agent, "s1", client.clone(), "calc.lead", None);
        session.state.lock().await.take_back(&agent.out, "ask:2/c0");
        session.questions(&agent, &client, "calc.lead", 4).await;
        assert_eq!(forms_put(&agent), ["Ship it?"]);
    }

    /// What the live follow hears while a bind reads the lead's open
    /// questions counts: one settled meanwhile is not put, and one answered
    /// in line meanwhile is put only should that answer be taken back
    /// unread.
    #[tokio::test]
    async fn a_thread_that_comes_counts_what_was_heard_while_it_read() {
        let history = older_and_newer_asks(false);
        let client = crate::tests::daemon_answering(move |request| {
            crate::tests::history_read(&history, request).unwrap_or_else(|| json!({}))
        })
        .await;
        let agent = test_agent();
        let bot = "calc.lead";
        let session = bound_session(&agent, "s1", client.clone(), bot, None);
        session.state.lock().await.heard = Some(Heard::default());
        let closed = json!({"event": "related", "bot": bot, "data": {"kind": asks::CLOSED,
            "node": 10, "call_id": "c0", "body": {"outcome": "withdrawn"}}});
        session.on(&agent, &closed).await;
        let answered = json!({"event": "queued", "bot": bot, "message": 30,
            "data": {"status": "queued", "relates_to": {"kind": asks::ANSWERED,
            "target": {"node": 20, "call_id": "c1"}, "body": {"words": "Now"}}}});
        session.on(&agent, &answered).await;
        session.questions(&agent, &client, bot, 4).await;
        assert!(forms_put(&agent).is_empty());
        let ended = json!({"event": "message_ended", "bot": bot, "message": 30, "data": {}});
        session.on(&agent, &ended).await;
        assert_eq!(forms_put(&agent), ["Ship it?"]);
    }

    /// An answer the read found in line that left the line before the
    /// read ended: its question is put if the answer was taken back
    /// unread, and not if it was read.
    #[tokio::test]
    async fn a_thread_that_comes_counts_answers_that_left_while_it_read() {
        for read in [false, true] {
            let history = older_and_newer_asks(false);
            let client = crate::tests::daemon_answering(move |request| {
                if request["op"] == "messages" && request["waiting"] == true {
                    let answer = json!({"kind": asks::ANSWERED,
                        "target": {"node": 20, "call_id": "c1"}, "body": {"words": "Now"}});
                    return json!({"messages": [{"bot": "calc.lead", "message": 31,
                        "relates_to": answer}]});
                }
                crate::tests::history_read(&history, request).unwrap_or_else(|| json!({}))
            })
            .await;
            let agent = test_agent();
            let bot = "calc.lead";
            let session = bound_session(&agent, "s1", client.clone(), bot, None);
            session.state.lock().await.heard = Some(Heard::default());
            let left = match read {
                true => json!({"event": "steered", "bot": bot, "data": {"message": 31}}),
                false => json!({"event": "message_ended", "bot": bot, "message": 31, "data": {}}),
            };
            session.on(&agent, &left).await;
            session.questions(&agent, &client, bot, 4).await;
            let put = forms_put(&agent);
            match read {
                true => assert_eq!(put, ["Old?"]),
                false => assert_eq!(put, ["Old?", "Ship it?"]),
            }
            // Answered again in line before the read ended: it waits on
            // that answer.
            if !read {
                let agent = test_agent();
                let session = bound_session(&agent, "s1", client.clone(), bot, None);
                session.state.lock().await.heard = Some(Heard::default());
                session.on(&agent, &left).await;
                let again = json!({"event": "queued", "bot": bot, "message": 32,
                    "data": {"status": "queued", "relates_to": {"kind": asks::ANSWERED,
                    "target": {"node": 20, "call_id": "c1"}, "body": {"words": "Later"}}}});
                session.on(&agent, &again).await;
                session.questions(&agent, &client, bot, 4).await;
                assert_eq!(forms_put(&agent), ["Old?"]);
                let ended =
                    json!({"event": "message_ended", "bot": bot, "message": 32, "data": {}});
                session.on(&agent, &ended).await;
                assert_eq!(forms_put(&agent), ["Ship it?"]);
            }
            // Closed too before the read ended: not put either way.
            let agent = test_agent();
            let session = bound_session(&agent, "s1", client.clone(), bot, None);
            session.state.lock().await.heard = Some(Heard::default());
            session.on(&agent, &left).await;
            let closed = json!({"event": "related", "bot": bot, "data": {"kind": asks::CLOSED,
                "node": 20, "call_id": "c1", "body": {"outcome": "withdrawn"}}});
            session.on(&agent, &closed).await;
            session.questions(&agent, &client, bot, 4).await;
            assert_eq!(forms_put(&agent), ["Old?"]);
        }
    }

    /// An open question is put to a thread that comes however long ago it
    /// was asked, as Sonny's windows show every one open.
    #[tokio::test]
    async fn a_thread_that_comes_is_put_a_question_however_old() {
        let history = older_and_newer_asks(true);
        let now = now_ms();
        // "Old?", turn 2, was written a year ago.
        let written = move |node: i64| match node {
            ..=11 => now - YEAR_MS,
            _ => now - 60_000,
        };
        let client = crate::tests::daemon_answering(move |request| {
            crate::tests::history_read_written(&history, &written, request)
                .unwrap_or_else(|| json!({}))
        })
        .await;
        let agent = test_agent();
        let session = bound_session(&agent, "s1", client.clone(), "calc.lead", None);
        session.questions(&agent, &client, "calc.lead", 5).await;
        assert_eq!(forms_put(&agent), ["Old?", "Ship it?"]);
    }

    const YEAR_MS: i64 = 365 * 24 * 60 * 60 * 1000;

    /// A lead's task idle with a question open from an older turn, the
    /// person's words since, is its subagent when the lead's thread
    /// comes: the question still waits on the person there, however long
    /// the task has been idle.
    #[tokio::test]
    async fn a_task_with_an_older_turns_open_question_is_adopted() {
        for stale in [false, true] {
            let agent = test_agent();
            let history = older_and_newer_asks(true);
            let now = now_ms();
            let ago = if stale { YEAR_MS } else { 60_000 };
            let written = move |_| now - ago;
            let client = crate::tests::daemon_answering(move |asked| {
                if let Some(mut read) =
                    crate::tests::history_read_written(&history, &written, asked)
                {
                    // The project's, read at once, each by the task's name.
                    for relation in read["relations"].as_array_mut().into_iter().flatten() {
                        relation["bot"] = json!("calc.fix");
                    }
                    return read;
                }
                match asked["op"].as_str() {
                    Some("bots") => json!({"bots": [{"name": "calc.fix", "bot_id": 9,
                        "created_by": "calc.lead", "running_turn": null,
                        "last": {"finished_ms": now - ago}}], "next_after": null}),
                    Some("messages") => json!({"messages": [], "next_after": null}),
                    Some("inspect") => json!({"name": "calc.fix", "bot_id": 9, "workspace": "/w"}),
                    _ => json!({}),
                }
            })
            .await;
            let session = bound_session(&agent, "s1", client.clone(), "calc.lead", None);
            session.adopt_tasks(&agent, &client, 3).await;
            let sessions = agent.sessions.lock().unwrap();
            assert!(sessions.keys().any(|id| id.starts_with("s1/")), "{stale}");
        }
    }

    #[test]
    fn a_message_leaves_the_line_once_taken_in_or_ended() {
        let saw = |kind: &str, turn: Value, data: Value, message: Value| {
            out_of_line(&json!({"event": kind, "turn": turn, "data": data, "message": message}))
        };
        assert_eq!(saw("accepted", json!(8), json!({}), Value::Null), Some(8));
        assert_eq!(
            saw("steered", json!(7), json!({"message": 8}), Value::Null),
            Some(8)
        );
        assert_eq!(
            saw("message_ended", Value::Null, json!({}), json!(8)),
            Some(8)
        );
        assert_eq!(saw("queued", Value::Null, json!({}), json!(8)), None);
    }

    #[test]
    fn the_line_at_the_cursor_keeps_only_what_is_in_it() {
        let waiting = HashSet::from([1]);
        let (mut joined, mut left) = (HashSet::new(), HashSet::new());
        let mut see = |kind: &str, message: i64| {
            let event = match kind {
                "accepted" => json!({"event": kind, "turn": message}),
                _ => json!({"event": kind, "message": message}),
            };
            line_seen(&event, &waiting, &mut joined, &mut left);
        };
        // Many that came and went leave nothing behind.
        for message in 2..1000 {
            see("queued", message);
            see("accepted", message);
        }
        see("queued", 1000);
        see("message_ended", 1);
        assert_eq!(joined, HashSet::from([1000]));
        assert_eq!(left, HashSet::from([1]));
    }

    #[test]
    fn the_turn_running_at_the_live_cursor_is_the_events_own() {
        let saw = |events: &[(&str, i64)]| {
            (events.iter()).fold(None, |open, (kind, turn)| {
                turn_open(open, &json!({"event": kind, "turn": turn}))
            })
        };
        // Still running where the replay ends, whatever it is by the time
        // the bot is inspected: its calls end in the events after.
        assert_eq!(saw(&[("accepted", 3), ("tool_started", 3)]), Some(3));
        assert_eq!(saw(&[("accepted", 3), ("turn_finished", 3)]), None);
        // A steer's message ends no turn of its own.
        assert_eq!(saw(&[("accepted", 3), ("turn_finished", 4)]), Some(3));
    }

    #[test]
    fn a_replay_keeps_only_the_latest_replies_to_react_to() {
        let agent = test_agent();
        let mut history = History {
            out: &agent.out,
            session: "s1",
            bot: "calc.lead",
            workspace: "",
            folders: &HashMap::new(),
            calls: HashMap::new(),
            parts: HashMap::new(),
            replies: VecDeque::new(),
        };
        let said = json!({"type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": "ok"}]});
        for turn in 0..(REPLIES as i64 + 5) {
            history.item(turn, turn, &said, None);
        }
        assert_eq!(history.replies.len(), REPLIES);
        assert_eq!(history.replies.front().map(|r| r.1), Some(5));
    }

    #[tokio::test]
    async fn a_replayed_call_ran_in_its_own_turns_folder() {
        let agent = test_agent();
        let shell = json!({"stdout": "a\n", "stderr": "", "exit_code": 0, "success": true});
        let client = crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
            Some("history_nodes") => {
                json!({"nodes": [{"node": 2, "turn": 1}, {"node": 1, "turn": 1}],
                "next_from": null, "workspaces": [{"folder": "/old", "turns": [1]}]})
            }
            _ => {
                let item = match asked["nodes"][0].as_i64() {
                    Some(1) => json!({"type": "function_call", "call_id": "c1", "name": "shell",
                        "arguments": "{\"command\":\"ls\"}"}),
                    _ => json!({"type": "function_call_output", "call_id": "c1",
                        "output": shell.to_string()}),
                };
                json!({"items": [{"node": asked["nodes"][0], "item": item}]})
            }
        })
        .await;
        // The bot is in /w now.
        let session = bound_session(&agent, "s1", client, "calc.lead", None);
        session.replay(&agent.out).await.unwrap();
        let cwds: Vec<Value> = updates(&written(&agent))
            .into_iter()
            .filter(|(_, u)| u["sessionUpdate"] == "terminal_update")
            .map(|(_, u)| u["cwd"].clone())
            .collect();
        assert_eq!(cwds, [json!("/old/")]);
    }

    #[tokio::test]
    async fn a_replay_shows_the_plans_a_script_made() {
        let agent = test_agent();
        let plan = json!({"steps": ["[x] Read"]}).to_string();
        let client = crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
            Some("history_nodes") => json!({"nodes": [{"node": 1, "turn": 1}], "next_from": null}),
            Some("step_calls") => json!({"steps": [
                {"call_id": "c1/1", "name": crate::plan::TOOL, "arguments": plan, "output": "ok"}]}),
            _ => json!({"items": [{"node": 1, "stepped": ["c1"], "item":
                {"type": "function_call", "call_id": "c1", "name": "exec", "arguments": "{}"}}]}),
        })
        .await;
        let session = bound_session(&agent, "s1", client, "calc.lead", None);
        session.replay(&agent.out).await.unwrap();
        let plans: Vec<Value> = (updates(&written(&agent)).into_iter())
            .map(|(_, u)| u)
            .filter(|u| u["sessionUpdate"] == "plan_update")
            .collect();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0]["plan"]["entries"][0]["status"], "completed");
    }

    #[test]
    fn a_message_names_the_pictures_its_words_do_not() {
        let item = json!({"type": "message", "role": "user", "content": [
            {"type": "input_image", "image_url": "data:image/png;base64,", "omitted_bytes": 9},
            {"type": "input_image", "image_url": "data:image/png;base64,", "omitted_bytes": 9}]});
        assert_eq!(
            said(&item, crate::text(&item)),
            Some(json!([{"type": "text", "text": "[Image #1] [Image #2]"}]))
        );
        // Anthropic's form, beside words that name none of them.
        let item = json!({"type": "message", "role": "user", "content": [
            {"type": "input_text", "text": "what is wrong here?"},
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": ""},
                "omitted_bytes": 9}]});
        assert_eq!(
            said(&item, crate::text(&item)),
            Some(json!([{"type": "text", "text": "[Image #1]\n\nwhat is wrong here?"}]))
        );
        let empty = json!({"type": "message", "role": "user", "content": []});
        assert_eq!(said(&empty, String::new()), None);
    }

    #[test]
    fn an_edit_of_every_match_shows_no_lines_it_cannot_place() {
        let dir = std::env::temp_dir().join(format!("acp-all-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "y\nz\ny\n").unwrap();
        let workspace = dir.display().to_string();
        let all = json!({"path": "a.txt", "old": "x", "new": "y", "replace_all": true});
        let diff = edit_diff("edit", &all, &workspace, true).unwrap();
        assert_eq!(diff.get("patch"), None);
        let one = json!({"path": "a.txt", "old": "x", "new": "z"});
        let diff = edit_diff("edit", &one, &workspace, true).unwrap();
        assert!(diff["patch"]["text"].as_str().unwrap().contains("+z"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_glob_matches_a_name_alone() {
        assert_eq!(glob_literal("a*b?[c]"), "a[*]b[?][[]c]");
    }

    #[tokio::test]
    async fn a_closed_session_adopts_no_task() {
        let agent = test_agent();
        let client = crate::tests::daemon_answering(|asked| match asked["op"].as_str() {
            Some("inspect") => json!({"name": "calc.fix", "bot_id": 9, "workspace": "/w"}),
            _ => json!({}),
        })
        .await;
        let session = bound_session(&agent, "s1", client.clone(), "calc.lead", None);
        agent.sessions.lock().unwrap().remove("s1");
        session.adopt(&agent, &client, "calc.fix", None).await;
        assert_eq!(agent.sessions.lock().unwrap().len(), 0);
        assert_eq!(written(&agent), Vec::<Value>::new());
    }

    /// An ask the tool refused put no question: no form is put.
    #[tokio::test]
    async fn a_refused_ask_puts_no_form() {
        let agent = test_agent();
        agent.forms.store(true, Ordering::Relaxed);
        let client = crate::tests::daemon_answering(|asked| {
            let refused = json!({"error": {"code": "ask_refused", "detail": "invalid_arguments"}});
            let item = json!({"type": "function_call_output", "call_id": "c1",
                "output": refused.to_string()});
            json!({"items": [{"node": asked["nodes"][0], "item": item}]})
        })
        .await;
        let bot = "calc.lead";
        let session = bound_session(&agent, "s1", client, bot, None);
        let asked = json!({"question": "SQLite or Redis?", "options": [{"label": "SQLite"}]});
        let started = json!({"call_id": "c1", "name": asks::TOOL, "arguments": asked.to_string()});
        session
            .on(&agent, &event("tool_started", bot, 7, started))
            .await;
        let done = json!({"call_id": "c1", "node": 5});
        session
            .on(&agent, &event("tool_completed", bot, 7, done))
            .await;
        assert!(
            !(written(&agent).iter()).any(|m| m["method"] == "elicitation/create"),
            "no form"
        );
    }

    /// A question settled waits on the person no more: its form is taken
    /// back as the relation on its call comes, as its card in a window
    /// settles on the same relation: closed by its agent, withdrawn by
    /// the lead above it, or answered. A close the tool host refused
    /// relates nothing, and another question's relation leaves it.
    #[tokio::test]
    async fn a_question_settled_by_its_relation_takes_back_its_form() {
        let agent = test_agent();
        agent.forms.store(true, Ordering::Relaxed);
        let client = crate::tests::daemon_answering(|asked| {
            let item = json!({"type": "function_call_output", "call_id": "c1",
                "output": "{\"asked\": true}"});
            json!({"items": [{"node": asked["nodes"][0], "item": item}]})
        })
        .await;
        let bot = "calc.lead";
        let session = bound_session(&agent, "s1", client, bot, None);
        let asked = json!({"question": "SQLite or Redis?", "why": "w",
            "options": [{"label": "SQLite", "explanation": "e"},
                        {"label": "Redis", "explanation": "e"}]});
        let started = json!({"call_id": "c1", "name": asks::TOOL, "arguments": asked.to_string()});
        session
            .on(&agent, &event("tool_started", bot, 7, started))
            .await;
        let done = json!({"call_id": "c1", "node": 5});
        session
            .on(&agent, &event("tool_completed", bot, 7, done))
            .await;
        let form_id = (written(&agent).into_iter())
            .find(|m| m["method"] == "elicitation/create")
            .expect("the question is put as a form")["id"]
            .clone();
        let relation = |call: &str, outcome: &str| {
            json!({"kind": asks::CLOSED, "node": 4, "call_id": call,
                "body": {"outcome": outcome, "note": "n"}})
        };
        // Another question's, or none to read: the form waits on.
        session
            .on(
                &agent,
                &event("related", bot, 8, relation("c9", "withdrawn")),
            )
            .await;
        session
            .on(
                &agent,
                &event("related", bot, 8, json!({"kind": "reaction"})),
            )
            .await;
        assert!(cancels(&written(&agent)).is_empty());
        // Withdrawn, as the window's card reads it: the form is taken back.
        let withdrawn = relation("c1", "withdrawn");
        assert_eq!(
            asks::state_of(&withdrawn),
            Some(asks::State::Withdrawn("n".into()))
        );
        session
            .on(&agent, &event("related", bot, 8, withdrawn))
            .await;
        assert_eq!(cancels(&written(&agent)), [form_id]);
        assert!(session.state.lock().await.forms.is_empty());
    }

    /// The person's answer waiting in the lead's line answers its question,
    /// not read yet, as the window's card folds to say: its form is taken
    /// back. Taken back unread, the question is open again and put again;
    /// read by a turn, it stays answered.
    #[tokio::test]
    async fn an_answer_in_line_takes_back_its_form_until_it_is_taken_back_unread() {
        let agent = test_agent();
        agent.forms.store(true, Ordering::Relaxed);
        let client = crate::tests::daemon_answering(|asked| {
            let item = json!({"type": "function_call_output", "call_id": "c1",
                "output": "{\"asked\": true}"});
            json!({"items": [{"node": asked["nodes"][0], "item": item}]})
        })
        .await;
        let bot = "calc.lead";
        let session = bound_session(&agent, "s1", client, bot, None);
        let asked = json!({"question": "SQLite or Redis?", "why": "w",
            "options": [{"label": "SQLite", "explanation": "e"},
                        {"label": "Redis", "explanation": "e"}]});
        let started = json!({"call_id": "c1", "name": asks::TOOL, "arguments": asked.to_string()});
        session
            .on(&agent, &event("tool_started", bot, 7, started))
            .await;
        let done = json!({"call_id": "c1", "node": 5});
        session
            .on(&agent, &event("tool_completed", bot, 7, done))
            .await;
        let answer = |message: i64| {
            json!({"event": "queued", "bot": bot, "message": message,
                "data": {"status": "queued", "relates_to": {"kind": asks::ANSWERED,
                "target": {"node": 4, "call_id": "c1"}, "body": {"words": "Redis"}}}})
        };
        let ended = |message: i64| json!({"event": "message_ended", "bot": bot, "message": message, "data": {}});
        let first = forms_put(&agent);
        assert_eq!(first, ["SQLite or Redis?"]);
        // In line: answered, not read yet.
        session.on(&agent, &answer(20)).await;
        assert_eq!(cancels(&written(&agent)).len(), 1);
        assert!(session.state.lock().await.forms.is_empty());
        // Taken back unread: put again, as it was.
        session.on(&agent, &ended(20)).await;
        assert_eq!(forms_put(&agent), first);
        // Answered again, and read: it stays answered.
        session.on(&agent, &answer(21)).await;
        assert_eq!(cancels(&written(&agent)).len(), 1);
        let accepted = json!({"event": "accepted", "bot": bot, "turn": 21, "data": {}});
        session.on(&agent, &accepted).await;
        session.on(&agent, &ended(21)).await;
        assert!(forms_put(&agent).is_empty());
    }

    #[tokio::test]
    async fn a_call_denied_at_its_gate_ends_failed() {
        let agent = test_agent();
        let client = crate::tests::daemon_answering(|asked| {
            let item = match asked["nodes"][0].as_i64() {
                Some(4) => json!({"type": "function_call", "call_id": "c1", "name": "shell",
                    "arguments": "{\"command\":\"rm -rf build\"}"}),
                _ => json!({"type": "function_call_output", "call_id": "c1",
                    "output": "{\"error\":\"denied\"}"}),
            };
            json!({"items": [{"node": asked["nodes"][0], "item": item}]})
        })
        .await;
        let session = bound_session(&agent, "s1", client, "calc.lead", None);
        {
            let mut state = session.state.lock().await;
            state.running = Some(7);
            state.gated.insert((Some(7), "c1".into()), 4);
        }
        let denied = json!({"call_id": "c1", "node": 5, "denied": true});
        session
            .on(&agent, &event("tool_completed", "calc.lead", 7, denied))
            .await;
        let ended = (updates(&written(&agent)).into_iter())
            .map(|(_, u)| u)
            .find(|u| u["toolCallId"] == "7/c1")
            .expect("the call ends");
        assert_eq!(ended["status"], "failed");
        assert_eq!(ended["title"], "rm -rf build");
        // Its words after it are its next reply, as a replay counts them.
        assert_eq!(session.state.lock().await.part, 1);
        // One whose turn stopped while it waited at its gate ends so too.
        {
            let mut state = session.state.lock().await;
            state.running = Some(8);
            state.gated.insert((Some(8), "c1".into()), 4);
        }
        let stopped = json!({"call_id": "c1", "node": 5, "cancelled": true});
        session
            .on(&agent, &event("tool_completed", "calc.lead", 8, stopped))
            .await;
        let ended = (updates(&written(&agent)).into_iter())
            .map(|(_, u)| u)
            .find(|u| u["toolCallId"] == "8/c1")
            .expect("the stopped call ends");
        assert_eq!(ended["status"], "failed");
    }

    #[tokio::test]
    async fn a_held_lead_holds_its_tasks_sessions_in_the_order_sent() {
        let agent = test_agent();
        agent.out.hold("s1");
        agent
            .out
            .update("s1", json!({"sessionUpdate": "subagent_update"}));
        agent
            .out
            .update("s1/t#1", json!({"sessionUpdate": "session_message"}));
        agent
            .out
            .update("s10", json!({"sessionUpdate": "agent_message"}));
        let order = |written: Vec<Value>| -> Vec<String> {
            (updates(&written).into_iter())
                .map(|(session, _)| session)
                .collect()
        };
        // Another session whose id only begins the same goes on.
        assert_eq!(order(written(&agent)), ["s10"]);
        agent.out.release("s1").await;
        assert_eq!(order(written(&agent)), ["s1", "s1/t#1"]);
    }

    #[test]
    fn a_message_is_kept_only_until_its_other_sighting() {
        let mut state = State::default();
        // Sent and shown here, then taken in by a turn: shown once, and
        // nothing is kept after.
        state.sent.insert(5);
        assert!(!state.unseen(5));
        assert!(state.sent.is_empty() && state.early.is_empty());
        // Taken in while a prompt is on its way: kept for that prompt's
        // answer to find.
        state.sending = 1;
        assert!(state.unseen(6));
        assert!(state.early.contains(&6));
        // From elsewhere with nothing on its way: shown, nothing kept.
        state.sending = 0;
        state.early.clear();
        assert!(state.unseen(7));
        assert!(state.early.is_empty());
    }

    #[tokio::test]
    async fn a_call_allowed_elsewhere_is_no_longer_asked_here() {
        let agent = test_agent();
        let client = crate::tests::daemon_answering(|_| json!({})).await;
        let session = bound_session(&agent, "s1", client, "calc.lead", None);
        {
            let mut state = session.state.lock().await;
            state.running = Some(7);
            state.asking.insert(
                1,
                Waiting {
                    holds: Some(7),
                    call: (Some(7), "c2".into()),
                },
            );
        }
        let started = json!({"call_id": "c2", "name": "read", "arguments": "{\"path\":\"a\"}"});
        session
            .on(&agent, &event("tool_started", "calc.lead", 7, started))
            .await;
        assert!(session.state.lock().await.asking.is_empty());
        let said = written(&agent);
        assert!(said.iter().any(|m| m["method"] == "$/cancel_request"));
        let states: Vec<Value> = (updates(&said).into_iter())
            .filter(|(_, u)| u["sessionUpdate"] == "state_update")
            .map(|(_, u)| u["state"].clone())
            .collect();
        assert_eq!(states, [json!("running")]);
    }

    #[tokio::test]
    async fn a_tasks_work_shows_on_its_leads_session_too() {
        let agent = test_agent();
        let history = vec![(
            5,
            3,
            json!({"type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "Fix the cart"}]}),
        )];
        let client = crate::tests::daemon_answering(move |asked| {
            crate::tests::history_read(&history, asked).unwrap_or(json!({}))
        })
        .await;
        let lead = bound_session(&agent, "s1", client.clone(), "calc.lead", None);
        (lead.children.lock().unwrap()).insert(
            "calc.fix#9".into(),
            json!({"sessionId": "calc.fix#9", "title": "calc.fix"}),
        );
        let task = bound_session(
            &agent,
            "calc.fix#9",
            client,
            "calc.fix",
            Some(("s1", "calc.lead")),
        );
        let accepted = json!({"node": 5, "from": {"bot": "calc.lead", "turn": 2}});
        task.on(&agent, &event("accepted", "calc.fix", 3, accepted))
            .await;
        // The lead's session's state follows, with the task as its
        // background work.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let updates = updates(&written(&agent));
        let of = |session: &str| -> Vec<Value> {
            (updates.iter())
                .filter(|(s, _)| s == session)
                .map(|(_, u)| u.clone())
                .collect()
        };
        let task = of("calc.fix#9");
        assert_eq!(task[0]["state"], "running");
        // The lead's message to it is the lead's, not the person's.
        assert_eq!(
            task[1],
            json!({"sessionUpdate": "session_message", "messageId": "calc.fix/3",
                "senderSessionId": "s1", "content": [{"type": "text", "text": "Fix the cart"}]})
        );
        assert_eq!(
            of("s1"),
            [
                json!({"sessionUpdate": "subagent_update", "sessionId": "calc.fix#9",
                    "state": {"state": "running", "background": []}}),
                json!({"sessionUpdate": "state_update", "state": "idle",
                    "background": [{"type": "subagent", "sessionId": "calc.fix#9"}]}),
            ]
        );
    }

    #[test]
    fn a_call_waiting_on_the_person_holds_the_work_up() {
        let mut state = State {
            running: Some(7),
            ..State::default()
        };
        let none = BTreeMap::new();
        assert_eq!(state.snapshot(&none)["state"], "running");
        state.asking.insert(
            1,
            Waiting {
                holds: Some(7),
                call: (Some(7), "c0".into()),
            },
        );
        assert_eq!(state.snapshot(&none)["state"], "requires_action");
        // One a message lifted is background work: it holds nothing up,
        // and is listed once it is shown.
        state.asking.clear();
        state.asking.insert(
            2,
            Waiting {
                holds: None,
                call: (Some(6), "c1".into()),
            },
        );
        let lifted = (Some(6), "c1".to_owned());
        state.lifted.insert(lifted.clone());
        state.calls.insert(lifted, ("shell".into(), json!({})));
        state.running = None;
        let children = BTreeMap::from([
            ("t#1".to_owned(), json!({"state": {"state": "running"}})),
            ("t#2".to_owned(), json!({"state": {"state": "idle"}})),
        ]);
        assert_eq!(
            state.snapshot(&children),
            json!({"state": "idle", "background": [
                {"type": "tool_call", "toolCallId": "6/c1"},
                {"type": "subagent", "sessionId": "t#1"}]})
        );
    }

    #[tokio::test]
    async fn a_resumed_session_replays_its_history_as_it_ended() {
        let agent = test_agent();
        let said = |role: &str, text: &str| {
            let kind = if role == "user" {
                "input_text"
            } else {
                "output_text"
            };
            json!({"type": "message", "role": role, "content": [{"type": kind, "text": text}]})
        };
        // Newest first, as the daemon reads it.
        let history = vec![
            (14, 3, said("assistant", "Done")),
            (
                13,
                3,
                json!({"type": "function_call_output", "call_id": "c1", "output": "fn a"}),
            ),
            (
                12,
                3,
                json!({"type": "function_call", "call_id": "c1", "name": "read",
                "arguments": "{\"path\":\"a.rs\"}"}),
            ),
            (11, 3, said("assistant", "On it")),
            (10, 3, said("user", "Fix it")),
            // Forked from another lead: its prompt is that lead's message.
            (9, 2, said("user", "Start")),
        ];
        let client = crate::tests::daemon_answering(move |asked| {
            let mut read = crate::tests::history_read(&history, asked).unwrap_or(json!({}));
            for item in read["items"].as_array_mut().into_iter().flatten() {
                match item["node"].as_i64() {
                    Some(10) => item["handle"] = json!("calc.lead/3"),
                    Some(9) => item["handle"] = json!("calc.old/2"),
                    _ => {}
                }
            }
            read
        })
        .await;
        let session = bound_session(&agent, "s1", client, "calc.lead", None);
        agent.out.hold("s1");
        // Live work meanwhile waits for the replay.
        agent
            .out
            .update("s1", json!({"sessionUpdate": "agent_message_chunk"}));
        session.replay(&agent.out).await.unwrap();
        agent
            .out
            .replayed("s1", json!({"sessionUpdate": "replay_complete"}));
        agent.out.release("s1").await;
        let kinds: Vec<Value> = updates(&written(&agent))
            .into_iter()
            .map(|(_, u)| {
                json!([
                    u["sessionUpdate"],
                    u.get("messageId").or(u.get("toolCallId")),
                    u.get("status")
                ])
            })
            .collect();
        assert_eq!(
            kinds,
            [
                json!(["user_message", "calc.old/2", null]),
                json!(["user_message", "calc.lead/3", null]),
                json!(["agent_message", "calc.lead-3-0", null]),
                json!(["tool_call_update", "3/c1", "in_progress"]),
                json!(["tool_call_update", "3/c1", "completed"]),
                json!(["agent_message", "calc.lead-3-1", null]),
                json!(["replay_complete", null, null]),
                json!(["agent_message_chunk", null, null]),
            ]
        );
        // Its replies may be reacted to, as live ones.
        let replies: Vec<(String, i64)> = (session.state.lock().await.replies.iter())
            .map(|(id, _, node, _)| (id.clone(), *node))
            .collect();
        assert_eq!(
            replies,
            [
                ("calc.lead-3-0".to_owned(), 11),
                ("calc.lead-3-1".to_owned(), 14)
            ]
        );
        // Only up to where the live follow began: what came after is live.
        session.state.lock().await.upto = Some(13);
        session.replay(&agent.out).await.unwrap();
        let last = updates(&written(&agent)).pop().map(|(_, u)| u);
        assert_eq!(last.map(|u| u["status"].clone()), Some(json!("completed")));
    }

    #[test]
    fn a_turn_ends_as_the_protocol_names_it() {
        let ends = |data: Value| stop_reason(&data).0;
        assert_eq!(ends(json!({"status": "completed"})), "end_turn");
        assert_eq!(
            ends(json!({"status": "completed", "limit": "rounds"})),
            "max_turn_requests"
        );
        assert_eq!(ends(json!({"status": "interrupted"})), "cancelled");
        assert_eq!(
            ends(json!({"status": "failed", "error": "provider_refusal"})),
            "refusal"
        );
        let (reason, error) = stop_reason(&json!({"status": "failed", "error": "stale_turn"}));
        assert_eq!(
            (reason, error),
            (
                "error",
                Some(json!({"code": FAILED, "message": "stale_turn"}))
            )
        );
    }

    #[test]
    fn a_prompt_is_checked_before_it_goes() {
        assert_eq!(idempotency(&json!({})), Ok(None));
        assert_eq!(idempotency(&json!({"idempotencyKey": "k"})), Ok(Some("k")));
        for refused in [json!(""), json!("k".repeat(256)), json!(7)] {
            assert!(idempotency(&json!({"idempotencyKey": refused})).is_err());
        }
        // The same key is the same request, and the key is not in it.
        let key = "4f1c-secret";
        assert_eq!(keyed(key), keyed(key));
        assert_ne!(keyed(key), keyed("other"));
        assert!(!keyed(key).contains("secret"));
        assert!(
            accepted_blocks(&json!([{"type": "text", "text": "a"},
            {"type": "resource_link", "uri": "file:///a"}]))
            .is_ok()
        );
        assert!(accepted_blocks(&json!([])).is_err());
        assert!(accepted_blocks(&json!([{"type": "audio", "data": "AA=="}])).is_err());
        assert_eq!(user_id("calc.lead", Some(12)), "calc.lead/12");
    }

    #[test]
    fn a_command_has_an_exit_status_once_it_ended() {
        let result = |output: Value| json!({"output": output.to_string()});
        assert_eq!(
            exit_status(&result(json!({"exit_code": 2, "stdout": ""}))),
            Some(json!({"exitCode": 2}))
        );
        assert_eq!(
            exit_status(&result(json!({"exit_code": null, "timed_out": true}))),
            Some(json!({"exitCode": null}))
        );
        assert_eq!(
            exit_status(&result(json!({"running": true, "output": "x"}))),
            None
        );
        assert_eq!(exit_status(&result(json!({"handle": "proc:3"}))), None);
    }

    #[test]
    fn an_edit_is_the_diff_it_made() {
        let dir = std::env::temp_dir().join(crate::unique("acp-diff"));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.to_str().unwrap();
        std::fs::write(dir.join("a.rs"), "one\ntwo changed\nthree\n").unwrap();
        let edit = json!({"path": "a.rs", "old": "two", "new": "two changed"});
        let diff = edit_diff("edit", &edit, root, true).unwrap();
        let path = format!("{root}/a.rs");
        assert_eq!(
            diff["changes"],
            json!([{"operation": "modify", "path": path, "fileType": "text"}])
        );
        assert_eq!(
            diff["patch"]["text"],
            format!(
                "diff --git {path} {path}\n--- {path}\n+++ {path}\n@@ -2,1 +2,1 @@\n-two\n+two changed\n"
            )
        );
        // Replayed, the file is not the one it left: which file, no lines.
        assert!(edit_diff("edit", &edit, root, false).unwrap()["patch"].is_null());
        std::fs::write(dir.join("b.rs"), "fn b() {}\nfn c() {}\n").unwrap();
        let patch = "*** Begin Patch\n*** Update File: b.rs\n@@\n-fn b() {old}\n+fn b() {}\n fn c() {}\n\
            *** Add File: n.rs\n+new\n*** Delete File: gone.rs\n\
            *** Update File: old.rs\n*** Move to: moved.rs\n@@\n x\n*** End Patch";
        let diff = edit_diff("apply_patch", &json!({"input": patch}), root, true).unwrap();
        assert_eq!(
            diff["changes"],
            json!([{"operation": "modify", "path": format!("{root}/b.rs")},
                {"operation": "add", "path": format!("{root}/n.rs")},
                {"operation": "delete", "path": format!("{root}/gone.rs")},
                {"operation": "move", "path": format!("{root}/moved.rs"),
                    "oldPath": format!("{root}/old.rs")}])
        );
        let text = diff["patch"]["text"].as_str().unwrap();
        assert!(text.starts_with(&format!(
            "diff --git {root}/b.rs {root}/b.rs\n--- {root}/b.rs\n+++ {root}/b.rs\n@@ -1,2 +1,2 @@\n"
        )));
        assert!(text.contains(&format!(
            "new file mode 100644\n--- /dev/null\n+++ {root}/n.rs\n"
        )));
        assert!(text.contains(&format!("--- {root}/gone.rs\n+++ /dev/null\n")));
        assert!(text.contains(&format!(
            "rename from {root}/old.rs\nrename to {root}/moved.rs\n"
        )));
        assert!(!text.contains(" a/") && !text.contains(" b/"));
        assert_eq!(quoted_path("/a b/c.rs"), "/a b/c.rs");
        assert_eq!(quoted_path("/a\"b/é"), "\"/a\\\"b/\\303\\251\"");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The cancels among what was written, by the request each takes back.
    fn cancels(said: &[Value]) -> Vec<Value> {
        (said.iter())
            .filter(|m| m["method"] == "$/cancel_request")
            .map(|m| m["params"]["requestId"].clone())
            .collect()
    }

    /// A daemon whose history holds, by node, the messages `said` names:
    /// each its text and, when another sent it, who.
    async fn said_at(said: Vec<(i64, String, Option<&'static str>)>) -> Arc<Client> {
        crate::tests::daemon_answering(move |asked| {
            let node = asked["nodes"][0].as_i64();
            let Some((node, text, from)) = said.iter().find(|(at, ..)| Some(*at) == node) else {
                return json!({"items": []});
            };
            let mut item = json!({"type": "message", "role": "user",
                "content": [{"type": "input_text", "text": text}]});
            if let Some(from) = from {
                item["from"] = json!(from);
            }
            json!({"items": [{"node": node, "item": item}]})
        })
        .await
    }

    /// The person's answer to a question, picked in a window or another
    /// client, takes back the form that put it here, whether it starts a
    /// turn or joins the running one: the other forms wait on. The same
    /// words from another agent, and the person's own words, answer
    /// nothing, as in every window.
    #[tokio::test]
    async fn the_persons_answer_elsewhere_takes_back_its_form() {
        let agent = test_agent();
        let arguments = json!({"question": "SQLite or Redis?",
            "options": [{"label": "SQLite"}, {"label": "Redis"}]});
        let ask = |call: &str| asks::call(&format!("ask:7/{call}"), &arguments).unwrap();
        let client = said_at(vec![
            (10, asks::answer(&ask("c1"), "Redis"), Some("calc.other")),
            (11, "Redis, I think.".into(), None),
            (12, asks::answer(&ask("c1"), "Redis"), None),
            (13, asks::answer(&ask("c2"), "SQLite"), None),
        ])
        .await;
        let session = bound_session(&agent, "s1", client, "calc.lead", None);
        let (mut forms, mut ids) = (Vec::new(), Vec::new());
        for asked in ["ask:7/c1", "ask:7/c2", "ask:7/c3"] {
            forms.push(session.state.lock().await.form(
                &agent.out,
                asked,
                json!({"sessionId": "s1"}),
            ));
        }
        for m in written(&agent) {
            ids.push(m["id"].clone());
        }
        let bot = "calc.lead";
        // Another agent's words in the answer's frame, and the person's
        // own words: nothing is taken back.
        let steered = |message: i64, node: i64| {
            event("steered", bot, 7, json!({"message": message, "node": node}))
        };
        session.on(&agent, &steered(20, 10)).await;
        session.on(&agent, &steered(21, 11)).await;
        assert!(cancels(&written(&agent)).is_empty());
        assert_eq!(session.state.lock().await.forms.len(), 3);
        // The person's pick, joining the running turn.
        session.on(&agent, &steered(22, 12)).await;
        assert_eq!(cancels(&written(&agent)), [ids[0].clone()]);
        // The person's pick, starting a turn of its own.
        let accepted = event("accepted", bot, 23, json!({"node": 13}));
        session.on(&agent, &accepted).await;
        assert_eq!(cancels(&written(&agent)), [ids[1].clone()]);
        let open: Vec<String> = session.state.lock().await.forms.values().cloned().collect();
        assert_eq!(open, ["ask:7/c3"]);
    }

    /// Two clients on one lead, each with the question's form: the pick
    /// made in one comes to the other as the person's answer, which takes
    /// its form back. The one picked in has none waiting, and cancels
    /// nothing.
    #[tokio::test]
    async fn a_pick_in_one_client_takes_back_the_form_in_another() {
        let agent = test_agent();
        let arguments = json!({"question": "Ship it?", "options": [{"label": "Yes"}]});
        let ask = asks::call("ask:7/c1", &arguments).unwrap();
        let client = said_at(vec![(12, asks::answer(&ask, "Yes"), None)]).await;
        let a = bound_session(&agent, "a", client.clone(), "calc.lead", None);
        let b = bound_session(&agent, "b", client, "calc.lead", None);
        let _picked = a
            .state
            .lock()
            .await
            .form(&agent.out, &ask.id, json!({"sessionId": "a"}));
        let _waits = b
            .state
            .lock()
            .await
            .form(&agent.out, &ask.id, json!({"sessionId": "b"}));
        let put = written(&agent);
        let (in_a, in_b) = (put[0]["id"].clone(), put[1]["id"].clone());
        // Picked in A: its form is answered.
        agent
            .out
            .answered(json!({"id": in_a, "result": {"action": "accept"}}));
        let accepted = event("accepted", "calc.lead", 22, json!({"node": 12}));
        a.on(&agent, &accepted).await;
        b.on(&agent, &accepted).await;
        assert_eq!(cancels(&written(&agent)), [in_b]);
        assert!(a.state.lock().await.forms.is_empty());
        assert!(b.state.lock().await.forms.is_empty());
    }

    /// Feed live events through a session and the real writer. Measure when a
    /// reader on the other end of a socket can use the first and last text.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "see ACP streaming in docs/BENCHMARKS.md"]
    async fn acp_stream_latency() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixStream;
        use std::time::{Duration, Instant};

        let client = crate::tests::daemon_answering(|_| json!({})).await;
        for (chunk, delay) in [
            ("aβ🌱\n", 0),
            ("aβ🌱\n", 50),
            ("aβ🌱\n".repeat(32).as_str(), 0),
        ] {
            let count = 65536 / chunk.len();
            let delta = json!({"event":"text_delta","bot":"shop","turn":7,"text":chunk});
            let mut agent = test_agent();
            let (write, read) = UnixStream::pair().unwrap();
            read.set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let out = Arc::get_mut(&mut Arc::get_mut(&mut agent).unwrap().out).unwrap();
            out.writer = Some(Writer::to_writer(write));
            let session = bound_session(&agent, "s", client.clone(), "shop", None);
            let (ready, wait) = std::sync::mpsc::channel();
            let reader = std::thread::spawn(move || {
                let mut text = String::new();
                let mut bytes = 0;
                let mut frames = 0;
                let mut first = None;
                ready.send(()).unwrap();
                for line in BufReader::new(read).lines() {
                    let line = line.unwrap();
                    let frame: Value = serde_json::from_str(&line).unwrap();
                    let update = &frame["params"]["update"];
                    assert_eq!(frame["params"]["sessionId"], "s");
                    assert_eq!(update["messageId"], "shop-7-0");
                    assert_eq!(update["sessionUpdate"], "agent_message_chunk");
                    text.push_str(update["content"]["text"].as_str().unwrap());
                    first.get_or_insert_with(Instant::now);
                    bytes += line.len() + 1;
                    frames += 1;
                    if delay > 0 {
                        std::thread::sleep(Duration::from_micros(delay));
                    }
                }
                (first.unwrap(), Instant::now(), text, bytes, frames)
            });
            wait.recv().unwrap();
            let start = Instant::now();
            for _ in 0..count {
                session.on(&agent, &delta).await;
            }
            agent.out.writer.as_ref().unwrap().finish().unwrap();
            let (first, end, text, bytes, frames) = reader.join().unwrap();
            assert_eq!(text, chunk.repeat(count));
            eprintln!(
                "acp_stream {} {delay} {frames} {bytes} {} {}",
                chunk.len(),
                (first - start).as_micros(),
                (end - start).as_micros()
            );
        }
    }

    #[test]
    fn the_writer_only_joins_adjacent_text_of_one_session_message_and_kind() {
        let delta = |session: &str, message: &str, kind, text: &str| Frame::Delta {
            session: session.into(),
            message: message.into(),
            kind,
            text: text.into(),
        };
        let say = |s: &str| delta("a", "bot-1-0", "agent_message_chunk", s);
        let (tx, rx) = mpsc::channel(PENDING_OUTPUT);
        let large = "x".repeat(8192);
        let boundaries = [
            json!({"method":"session/update","params":{"update":{"sessionUpdate":"tool_call_update"}}}),
            json!({"id":3,"method":"session/request_permission"}),
            json!({"method":"$/cancel_request","params":{"requestId":3}}),
            json!({"method":"session/update","params":{"update":{"sessionUpdate":"state_update","state":"idle"}}}),
        ];
        for frame in [
            say("first"),
            say("α"),
            say("🌱\n"),
            delta("b", "bot-1-0", "agent_message_chunk", "other session"),
            say("back"),
            delta("a", "bot-1-1", "agent_message_chunk", "next part"),
            delta("a", "bot-1-1", "agent_thought_chunk", "one"),
            delta("a", "bot-1-1", "agent_thought_chunk", "two"),
            say(&large),
            say("end"),
        ] {
            tx.try_send(frame).unwrap();
        }
        for boundary in &boundaries {
            tx.try_send(Frame::Json(boundary.clone())).unwrap();
            tx.try_send(say("more")).unwrap();
        }
        drop(tx);
        let mut buf = Vec::new();
        write_loop(rx, &mut buf).unwrap();
        let frames: Vec<Value> = String::from_utf8(buf)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let chunks: Vec<_> = frames[..8]
            .iter()
            .map(|frame| {
                frame["params"]["update"]["content"]["text"]
                    .as_str()
                    .unwrap()
            })
            .collect();
        assert_eq!(
            chunks,
            [
                "first",
                "α🌱\n",
                "other session",
                "back",
                "next part",
                "onetwo",
                &large,
                "end"
            ]
        );
        assert_eq!(frames[2]["params"]["sessionId"], "b");
        assert_eq!(frames[4]["params"]["update"]["messageId"], "bot-1-1");
        assert_eq!(
            frames[5]["params"]["update"]["sessionUpdate"],
            "agent_thought_chunk"
        );
        assert_eq!(frames.len(), 8 + 2 * boundaries.len());
        for (pair, boundary) in frames[8..].as_chunks::<2>().0.iter().zip(boundaries) {
            assert_eq!(pair[0], boundary);
            assert_eq!(pair[1], say("more").into_json());
        }
    }

    #[tokio::test]
    async fn live_chunks_held_for_replay_stay_on_their_side_of_a_question() {
        let agent = test_agent();
        let client = crate::tests::daemon_answering(|_| json!({})).await;
        let session = bound_session(&agent, "a", client, "shop", None);
        let out = &agent.out;
        out.hold("a");
        let delta = json!({"event":"text_delta","bot":"shop","turn":2,"text":"hi"});
        session.on(&agent, &delta).await;
        session.on(&agent, &delta).await;
        out.request(5, "elicitation/create", json!({"sessionId":"a"}));
        session.on(&agent, &delta).await;
        assert!(written(&agent).is_empty());
        out.replayed("a", json!({"sessionUpdate":"replay_complete"}));
        out.release("a").await;
        let frames = written(&agent);
        assert_eq!(frames.len(), 4);
        assert_eq!(
            frames[0]["params"]["update"]["sessionUpdate"],
            "replay_complete"
        );
        assert_eq!(frames[1]["params"]["update"]["content"]["text"], "hihi");
        assert_eq!(frames[2]["id"], 5);
        assert_eq!(frames[3]["params"]["update"]["content"]["text"], "hi");
    }

    #[test]
    fn writer_reports_output_failure_at_shutdown() {
        let writer = Writer::to_writer(std::io::Cursor::new([0u8; 1]));
        writer.send(json!({"seq": 0}));
        assert_eq!(
            writer.finish().unwrap_err().kind(),
            std::io::ErrorKind::WriteZero
        );
    }

    #[test]
    fn writer_preserves_order_flushes_single_coalesces_bursts_and_flushes_eof() {
        use std::sync::atomic::AtomicUsize;

        struct Probe {
            buf: Arc<Mutex<Vec<u8>>>,
            flushes: Arc<AtomicUsize>,
            flushed: std::sync::mpsc::Sender<usize>,
            gate: Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
            gated: std::sync::mpsc::Sender<()>,
        }
        impl Write for Probe {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if let Some(rx) = self.gate.lock().unwrap().take() {
                    let _ = self.gated.send(());
                    let _ = rx.recv();
                }
                self.buf.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                let n = self.flushes.fetch_add(1, Ordering::SeqCst) + 1;
                let _ = self.flushed.send(n);
                Ok(())
            }
        }

        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let flushes = Arc::new(AtomicUsize::new(0));
        let (flushed_tx, flushed_rx) = std::sync::mpsc::channel();
        let (gate_tx, gate_rx) = std::sync::mpsc::channel();
        let (gated_tx, gated_rx) = std::sync::mpsc::channel();
        let gate = Arc::new(Mutex::new(None));
        let writer = Writer::to_writer(Probe {
            buf: buf.clone(),
            flushes: flushes.clone(),
            flushed: flushed_tx,
            gate: gate.clone(),
            gated: gated_tx,
        });

        // A single interactive message flushes immediately without waiting for more.
        writer.send(json!({"seq": 0}));
        flushed_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("single message flushed promptly");
        assert_eq!(flushes.load(Ordering::SeqCst), 1);

        // Hold the next write and fill the queue behind it.
        *gate.lock().unwrap() = Some(gate_rx);
        writer.send(json!({"seq": 1}));
        gated_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("writer entered write");
        for i in 2..=PENDING_OUTPUT + 1 {
            writer.send(json!({"seq": i}));
        }
        // One more send must wait for space. On a one-worker runtime,
        // an unrelated task must still make progress.
        let writer = Arc::new(writer);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        let (started, waiting) = oneshot::channel();
        let sender = writer.clone();
        let last = runtime.spawn(async move {
            started.send(()).unwrap();
            sender.send(json!({"seq": PENDING_OUTPUT + 2}));
        });
        runtime.block_on(waiting).unwrap();
        let (ran, worker) = std::sync::mpsc::channel();
        runtime.spawn(async move { ran.send(()).unwrap() });
        let progressed = worker.recv_timeout(std::time::Duration::from_secs(5));
        let blocked = !last.is_finished();
        gate_tx.send(()).unwrap();
        runtime.block_on(last).unwrap();
        writer.finish().unwrap();
        progressed.expect("runtime must keep serving other tasks");
        assert!(blocked, "the extra message must wait for space");

        // Exact FIFO ordering and clean EOF flush, including the last line.
        let text = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        let seqs: Vec<i64> = text
            .lines()
            .map(|line| {
                serde_json::from_str::<Value>(line).unwrap()["seq"]
                    .as_i64()
                    .unwrap()
            })
            .collect();
        assert_eq!(seqs, (0..=PENDING_OUTPUT as i64 + 2).collect::<Vec<_>>());
        // The held burst flushes together, possibly before the last send.
        assert!(
            flushes.load(Ordering::SeqCst) <= 4,
            "expected burst coalescing, got {} flushes",
            flushes.load(Ordering::SeqCst)
        );
    }

    #[tokio::test]
    async fn session_on_releases_state_lock_during_daemon_rpc() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let dir = std::env::temp_dir().join(format!("acp-unlock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("agent.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();

        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let ready = json!({"event": "ready", "protocol": agent_client::PROTOCOL});
            write
                .write_all(format!("{ready}\n").as_bytes())
                .await
                .unwrap();
            let mut lines = BufReader::new(read).lines();
            let mut entered = Some(entered_tx);
            let mut release = Some(release_rx);
            while let Ok(Some(line)) = lines.next_line().await {
                let asked: Value = serde_json::from_str(&line).unwrap();
                if asked["op"] == "history_items" {
                    if let Some(tx) = entered.take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = release.take() {
                        let _ = rx.await;
                    }
                    let reply = json!({
                        "id": asked["id"],
                        "result": {
                            "items": [{
                                "node": 42,
                                "item": {"role": "assistant", "content": [{"type": "output_text", "text": "hello"}]}
                            }]
                        }
                    });
                    let _ = write.write_all(format!("{reply}\n").as_bytes()).await;
                }
            }
        });

        let (client, _events) = Client::connect(&socket).await.unwrap();
        let agent = test_agent();
        let session = bound_session(&agent, "s1", client, "calc.lead", None);
        let msg = event("message", "calc.lead", 1, json!({"node": 42}));
        let handling = {
            let (session, agent) = (session.clone(), agent.clone());
            tokio::spawn(async move { session.on(&agent, &msg).await })
        };
        entered_rx.await.unwrap();
        // While `on()` awaits the daemon `history_items` RPC, `session.state`
        // must be unlocked so cancel/prompt/mirror never stall behind it.
        assert!(
            session.state.try_lock().is_ok(),
            "state lock should be released across daemon RPC"
        );
        let _ = release_tx.send(());
        handling.await.unwrap();
        assert_eq!(session.state.lock().await.replies.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
