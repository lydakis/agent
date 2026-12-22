//! The MCP servers in `[sonny.mcp_servers]`, which agents reach through
//! their scripts: the tool host keeps one connection per server for every
//! agent, started by the first call and stopped after ten idle minutes, as
//! Codex and Pi keep theirs beside the agent loop rather than in its
//! sandbox. Each server's tools are kept on disk once listed, so they are
//! known without starting it, with the events it offers, when it offers
//! the MCP events extension: those are a lookout source, `mcp.NAME`,
//! which `sonny mcp events NAME` reads ([`crate::mcp_events`]).
use agent_client::config::McpServer;
use rmcp::model::{
    CallToolRequestParams, ClientConfig, ClientJsonRpcMessage, ClientRequest, CustomRequest,
    ErrorCode, ErrorData, JsonRpcMessage, ProtocolVersion, RequestId, ServerJsonRpcMessage,
    ServerResult,
};
use rmcp::service::{ClientLifecycleMode, ClientServiceExt, RoleClient, RunningService};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{IntoTransport, StreamableHttpClientTransport, TokioChildProcess, Transport};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long a server no call has used stays up.
pub const IDLE: Duration = Duration::from_secs(600);
/// How long a server has to start and list its tools, and a call to end,
/// unless its config says otherwise.
const START: Duration = Duration::from_secs(30);
const CALL: Duration = Duration::from_secs(60);
/// How long a stdio server has to end once its stdin is closed before it
/// is killed.
const GRACE: Duration = Duration::from_secs(2);
/// The last lines a stdio server wrote to stderr, for when it fails, and
/// the bytes of each kept: a server that writes megabytes with no newline
/// costs no more than one that writes a line.
const STDERR_LINES: usize = 20;
const STDERR_LINE: usize = 1024;
/// The bytes a tool's result may hold, as rmcp bounds each message it
/// reads over stdio and in an HTTP server's event stream: a result held in
/// the tool host is outside every script's memory cap.
pub const RESULT_BYTES: usize = 16 << 20;

pub type Servers = BTreeMap<String, McpServer>;

/// The MCP events extension (SEP-3415): a server that offers it tells
/// what happens on it, as events its clients subscribe to.
pub const EVENTS: &str = "io.modelcontextprotocol/events";

/// What an MCP server's events are as a lookout source: `mcp.NAME`, a
/// name no source the person sets up can take, as theirs hold no dot.
pub const SOURCE: &str = "mcp.";

/// The servers, each connected while used.
#[derive(Clone)]
pub struct Hub(Arc<Inner>);

struct Inner {
    slots: Mutex<HashMap<String, Arc<Slot>>>,
    cache: Option<PathBuf>,
    /// The tools `exec` last gave scripts, built from these servers'
    /// listings and reused while they hold.
    catalogs: Mutex<Vec<Arc<crate::exec::Catalog>>>,
    /// Which write of the config file the servers were last read from.
    config: Mutex<Option<Option<Stamp>>>,
    /// Whether a stdio server runs in a process group of its own, stopped
    /// with it, or in this process's, stopping with it.
    grouped: bool,
}

struct Slot {
    name: String,
    config: McpServer,
    live: tokio::sync::Mutex<Option<Live>>,
    /// What a live connection reported, mirrored under a short sync lock so
    /// `known()` and `listing()` never stall behind a slow server startup.
    reported: Mutex<Option<Known>>,
    used: Mutex<Instant>,
    /// Calls in flight, which keep it up.
    busy: AtomicUsize,
    /// Its last listing on disk as last read, and which file that was, so
    /// a script reads it again only once it was written again.
    kept: Mutex<Option<(Stamp, Option<Known>)>>,
}

/// Which write of a file was read: a write puts a new file in its place,
/// or changes its time.
type Stamp = (u64, i64, i64, u64);

/// `path`'s stamp, or none while there is no file.
fn stamp(path: &Path) -> Option<Stamp> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.ino(), meta.mtime(), meta.mtime_nsec(), meta.len()))
}

struct Live {
    client: RunningService<RoleClient, ClientConfig>,
    tools: Arc<[Value]>,
    /// The events it offers, as `events/list` gives them.
    events: Arc<[Value]>,
    instructions: Option<String>,
    /// What ends a stdio server: its process group, or its process alone
    /// when it runs in its command's group.
    group: Option<Target>,
}

/// What is known of a server: its tools and instructions, from its last
/// listing, and why it last failed to start.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Known {
    /// Shared, not copied, by whoever reads them, so a listing that did
    /// not change is the same one.
    pub tools: Arc<[Value]>,
    /// The events it offers, as `events/list` gives them: each with its
    /// `name`, `description`, `delivery`, `inputSchema` and `payloadSchema`.
    pub events: Arc<[Value]>,
    pub instructions: Option<String>,
    pub error: Option<String>,
    pub live: bool,
}

impl Hub {
    /// No servers yet; listings are kept in `cache` when there is one.
    pub fn new(cache: Option<PathBuf>) -> Hub {
        Hub(Arc::new(Inner {
            slots: Mutex::default(),
            cache,
            catalogs: Mutex::default(),
            config: Mutex::default(),
            grouped: true,
        }))
    }

    /// The person's servers for a command, `sonny mcp exec`: each stdio
    /// server in the command's own process group, so whatever stops the
    /// command stops them, as a source's command is stopped by its group;
    /// and the command, ending, stops each it started.
    pub fn for_command() -> Hub {
        Hub::in_command(cache_dir())
    }

    /// `for_command`, its listings kept in `cache`.
    pub(crate) fn in_command(cache: Option<PathBuf>) -> Hub {
        Hub(Arc::new(Inner {
            slots: Mutex::default(),
            cache,
            catalogs: Mutex::default(),
            config: Mutex::default(),
            grouped: false,
        }))
    }

    /// The person's servers, their listings kept in `cache_dir`.
    pub fn for_person() -> Hub {
        Hub::new(cache_dir())
    }

    /// Serve `servers` from now on: one removed, turned off or changed
    /// stops, and is started again as it now reads by its next call.
    pub async fn configure(&self, servers: &Servers) {
        let gone: Vec<Arc<Slot>> = {
            let mut slots = self.0.slots.lock().unwrap();
            let gone = slots
                .extract_if(|name, slot| {
                    servers
                        .get(name)
                        .is_none_or(|config| *config != slot.config || !config.enabled)
                })
                .map(|(_, slot)| slot)
                .collect();
            for (name, config) in servers.iter().filter(|(_, c)| c.enabled) {
                slots.entry(name.clone()).or_insert_with(|| {
                    Arc::new(Slot {
                        name: name.clone(),
                        config: config.clone(),
                        live: tokio::sync::Mutex::default(),
                        reported: Mutex::default(),
                        used: Mutex::new(Instant::now()),
                        busy: AtomicUsize::new(0),
                        kept: Mutex::default(),
                    })
                });
            }
            gone
        };
        for slot in gone {
            slot.stop().await;
        }
    }

    /// Serve the servers the person's config names now, its file read
    /// again only once it was written again: every script asks.
    pub async fn follow_config(&self) -> Result<(), String> {
        match agent_client::config::path() {
            Some(path) => self.follow(&path).await,
            None => {
                self.configure(&Servers::new()).await;
                Ok(())
            }
        }
    }

    async fn follow(&self, path: &Path) -> Result<(), String> {
        let now = stamp(path);
        if self.0.config.lock().unwrap().as_ref() == Some(&now) {
            return Ok(());
        }
        let servers = agent_client::config::read(path)?.sonny.mcp_servers;
        self.configure(&servers).await;
        *self.0.config.lock().unwrap() = Some(now);
        Ok(())
    }

    /// The servers served, by name.
    pub fn servers(&self) -> Servers {
        let slots = self.0.slots.lock().unwrap();
        (slots.iter())
            .map(|(name, slot)| (name.clone(), slot.config.clone()))
            .collect()
    }

    fn slot(&self, server: &str) -> Result<Arc<Slot>, String> {
        let slots = self.0.slots.lock().unwrap();
        slots
            .get(server)
            .cloned()
            .ok_or_else(|| format!("no MCP server {server}"))
    }

    /// What is known of `server` without starting it: what it said while
    /// up, else its last listing on disk, if made with the same config.
    pub async fn known(&self, server: &str) -> Result<Known, String> {
        let slot = self.slot(server)?;
        if let Some(live) = slot.reported.lock().unwrap().clone() {
            return Ok(live);
        }
        Ok(self.cached(&slot).unwrap_or_default())
    }

    /// The tools `exec` last gave scripts, which it keeps here.
    pub(crate) fn catalogs(&self) -> &Mutex<Vec<Arc<crate::exec::Catalog>>> {
        &self.0.catalogs
    }

    /// `server`'s tools, started to list them when no listing is kept.
    pub async fn tools(&self, server: &str) -> Result<Arc<[Value]>, String> {
        let known = self.known(server).await?;
        if known.live || !known.tools.is_empty() {
            return Ok(known.tools);
        }
        let slot = self.slot(server)?;
        let mut live = slot.live.lock().await;
        let tools = self.start(&slot, &mut live).await?.tools.clone();
        *slot.used.lock().unwrap() = Instant::now();
        Ok(tools)
    }

    /// `server`'s tools for a script's catalog: what is known of it, the
    /// server started only when nothing is. A server whose last start on
    /// this config failed is known by that failure, so a script that may
    /// never call it does not wait on it again; a call of one of its tools,
    /// `sonny mcp list` or `sonny mcp add`, or a changed config starts it
    /// again. One listed with no tools has none to start it for.
    pub async fn listing(&self, server: &str) -> Result<Arc<[Value]>, String> {
        let slot = self.slot(server)?;
        if let Some(live) = slot.reported.lock().unwrap().as_ref() {
            return Ok(live.tools.clone());
        }
        match self.cached(&slot) {
            Some(Known {
                tools,
                error: Some(error),
                ..
            }) if tools.is_empty() => Err(error),
            Some(known) => Ok(known.tools),
            None => self.tools(server).await,
        }
    }

    /// Call `tool` of `server`, starting it if need be: its whole
    /// `CallToolResult`, or why there is none.
    pub async fn call(&self, server: &str, tool: &str, arguments: Value) -> Result<Called, String> {
        let slot = self.slot(server)?;
        if !allowed(&slot.config, tool) {
            return Err(format!("{server} has no tool {tool}"));
        }
        let arguments = match arguments {
            Value::Object(arguments) => arguments,
            Value::Null => serde_json::Map::new(),
            _ => return Err(format!("{server}.{tool} takes an object of arguments")),
        };
        slot.busy.fetch_add(1, Ordering::SeqCst);
        let _done = Busy(&slot);
        let peer = {
            let mut live = slot.live.lock().await;
            self.start(&slot, &mut live).await?.client.peer().clone()
        };
        let timeout = seconds(slot.config.tool_timeout_sec).unwrap_or(CALL);
        let call =
            peer.call_tool(CallToolRequestParams::new(tool.to_owned()).with_arguments(arguments));
        let result = tokio::time::timeout(timeout, call).await;
        *slot.used.lock().unwrap() = Instant::now();
        match result {
            Err(_) => Err(format!(
                "{server}.{tool} did not answer in {}s",
                timeout.as_secs()
            )),
            Ok(Err(error)) => {
                // A server whose connection broke starts again next time.
                if peer.is_transport_closed() {
                    slot.stop().await;
                }
                Err(format!("{server}.{tool}: {error}"))
            }
            Ok(Ok(result)) => {
                let json = serde_json::to_string(&result).map_err(|e| e.to_string())?;
                if json.len() > RESULT_BYTES {
                    return Err(format!(
                        "{server}.{tool} returned {} MB, more than the {} MB a result may hold",
                        json.len() >> 20,
                        RESULT_BYTES >> 20
                    ));
                }
                Ok(Called {
                    json,
                    is_error: result.is_error == Some(true),
                })
            }
        }
    }

    /// Stop the servers no call has used for `idle`.
    pub async fn reap(&self, idle: Duration) {
        let slots: Vec<Arc<Slot>> = self.0.slots.lock().unwrap().values().cloned().collect();
        for slot in slots {
            let quiet = slot.busy.load(Ordering::SeqCst) == 0
                && slot.used.lock().unwrap().elapsed() >= idle;
            if quiet {
                slot.stop().await;
            }
        }
    }

    /// Stop every server, all at once: each has its grace together.
    pub async fn stop(&self) {
        let slots: Vec<Arc<Slot>> = self.0.slots.lock().unwrap().values().cloned().collect();
        let mut stopping = tokio::task::JoinSet::new();
        for slot in slots {
            stopping.spawn(async move { slot.stop().await });
        }
        while stopping.join_next().await.is_some() {}
    }

    async fn start<'a>(&self, slot: &Slot, live: &'a mut Option<Live>) -> Result<&'a Live, String> {
        if live.as_ref().is_some_and(|live| live.client.is_closed())
            && let Some(gone) = live.take()
        {
            *slot.reported.lock().unwrap() = None;
            gone.stop().await;
        }
        if live.is_none() {
            let timeout = start_timeout(&slot.config);
            let mut started = tokio::time::timeout(timeout, connect(&slot.config, self.0.grouped))
                .await
                .unwrap_or_else(|_| Err(format!("did not start in {}s", timeout.as_secs())));
            // Its events, when it offers them, listed in a time of their
            // own: a listing that fails or stalls leaves its tools working,
            // and its events as last listed on this config.
            if let Ok(live) = &mut started
                && offers_events(live.client.peer())
            {
                live.events =
                    match tokio::time::timeout(timeout, list_events(live.client.peer())).await {
                        Ok(Ok(events)) => events.into(),
                        _ => self
                            .cached(slot)
                            .map(|kept| kept.events)
                            .unwrap_or_default(),
                    };
            }
            match started {
                Ok(started) => {
                    let listed = (&started.tools[..], &started.events[..]);
                    self.keep(slot, listed, &started.instructions, None);
                    *slot.reported.lock().unwrap() = Some(Known {
                        tools: started.tools.clone(),
                        events: started.events.clone(),
                        instructions: started.instructions.clone(),
                        error: None,
                        live: true,
                    });
                    *live = Some(started);
                }
                Err(error) => {
                    let error = format!("{} did not start: {error}", slot.name);
                    let kept = self.cached(slot).unwrap_or_default();
                    let listed = (&kept.tools[..], &kept.events[..]);
                    self.keep(slot, listed, &kept.instructions, Some(&error));
                    return Err(error);
                }
            }
        }
        Ok(live.as_ref().expect("started"))
    }

    fn file(&self, slot: &Slot) -> Option<PathBuf> {
        Some(self.0.cache.as_ref()?.join(format!("{}.json", slot.name)))
    }

    /// The slot's last listing on disk, read again only when its file
    /// was written again since: a script asks for it each time it runs.
    fn cached(&self, slot: &Slot) -> Option<Known> {
        use std::io::Read;
        use std::os::unix::fs::MetadataExt;
        let mut file = std::fs::File::open(self.file(slot)?).ok()?;
        let meta = file.metadata().ok()?;
        let read = (meta.ino(), meta.mtime(), meta.mtime_nsec(), meta.len());
        let mut kept = slot.kept.lock().unwrap();
        if let Some((was, known)) = kept.as_ref()
            && *was == read
        {
            return known.clone();
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        file.read_to_end(&mut bytes).ok()?;
        let known = parse_kept(&bytes, &slot.config);
        *kept = Some((read, known.clone()));
        known
    }

    fn keep(
        &self,
        slot: &Slot,
        (tools, events): (&[Value], &[Value]),
        instructions: &Option<String>,
        error: Option<&str>,
    ) {
        let Some(file) = self.file(slot) else {
            return;
        };
        let kept = json!({"config": fingerprint(&slot.config), "tools": tools,
            "events": events, "instructions": instructions, "error": error});
        let _ = write(&file, &kept.to_string());
    }
}

/// What a call returned: its `CallToolResult` as JSON, and whether that
/// says the call failed.
pub struct Called {
    pub json: String,
    pub is_error: bool,
}

/// Lowers a server's count of calls in flight however the call ends.
struct Busy<'a>(&'a Slot);
impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.busy.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Slot {
    async fn stop(&self) {
        if let Some(live) = self.live.lock().await.take() {
            *self.reported.lock().unwrap() = None;
            live.stop().await;
        }
    }
}

impl Live {
    /// Close its stdin and give it `GRACE` to end, as the MCP spec stops a
    /// stdio server, then kill it.
    async fn stop(self) {
        let ended = tokio::time::timeout(GRACE, self.client.cancel())
            .await
            .is_ok();
        if let Some(target) = self.group {
            GROUPS.lock().unwrap().retain(|g| *g != target);
            // A group goes whole, so what a wrapper such as npx started goes
            // with it. A process alone goes only while it runs: one that
            // ended was waited for, and its number may be another's now.
            if target.0 < 0 || !ended {
                kill(target);
            }
        }
    }
}

/// Where the person's servers' listings are kept: `~/.agent/sonny/mcp`.
pub fn cache_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".agent/sonny/mcp"))
}

/// What `server`'s last listing in `cache` says, if it was made with
/// `config`.
pub fn kept(cache: &Path, server: &str, config: &McpServer) -> Option<Known> {
    let file = cache.join(format!("{server}.json"));
    parse_kept(&std::fs::read(file).ok()?, config)
}

fn parse_kept(bytes: &[u8], config: &McpServer) -> Option<Known> {
    let kept: Value = serde_json::from_slice(bytes).ok()?;
    let listed = |key: &str| -> Arc<[Value]> {
        (kept[key].as_array()).map_or_else(Arc::default, |listed| listed.as_slice().into())
    };
    (kept["config"] == fingerprint(config)).then(|| Known {
        tools: listed("tools"),
        events: listed("events"),
        instructions: kept["instructions"].as_str().map(str::to_owned),
        error: kept["error"].as_str().map(str::to_owned),
        live: false,
    })
}

/// What ends a stdio server, as `kill` takes it: its process group's
/// number negated, or its process's own.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Target(libc::pid_t);

/// The stdio servers running, which `kill_all` ends.
static GROUPS: Mutex<Vec<Target>> = Mutex::new(Vec::new());

/// Stop every stdio server at once, as a tool host that exits does.
pub fn kill_all() {
    for target in std::mem::take(&mut *GROUPS.lock().unwrap()) {
        kill(target);
    }
}

fn kill(target: Target) {
    // SAFETY: a signal to a server's process group, or its process.
    unsafe {
        libc::kill(target.0, libc::SIGKILL);
    }
}

/// Whether `tool` is one the config lets agents call.
pub fn allowed(config: &McpServer, tool: &str) -> bool {
    config
        .enabled_tools
        .as_ref()
        .is_none_or(|enabled| enabled.iter().any(|t| t == tool))
        && !config.disabled_tools.iter().any(|t| t == tool)
}

/// How long a server may take to start: its `startup_timeout_sec`, else
/// `START`.
pub(crate) fn start_timeout(config: &McpServer) -> Duration {
    seconds(config.startup_timeout_sec).unwrap_or(START)
}

fn seconds(value: Option<f64>) -> Option<Duration> {
    value.map(Duration::from_secs_f64)
}

/// What a listing was made with, so a changed config lists again: a
/// digest, since the config holds the server's env and headers, secrets
/// among them.
/// How the events command names the config it is run on: the start of
/// its fingerprint.
pub(crate) fn config_named(config: &McpServer) -> String {
    fingerprint(config)[..16].to_owned()
}

fn fingerprint(config: &McpServer) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(format!("{config:?}"));
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `text` as `file`, which only the person may read: a server's tools and
/// instructions are its own.
fn write(file: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    if let Some(dir) = file.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    let staged = file.with_extension(format!("json.{}", std::process::id()));
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&staged)?;
    out.write_all(text.as_bytes())?;
    std::fs::rename(&staged, file)
}

/// Who Sonny is to a server, and that it takes the events extension; and,
/// to a server of the older protocols, which open with `initialize`, the
/// newest of those.
pub(crate) fn client_info() -> ClientConfig {
    let mut info = ClientConfig::default();
    info.protocol_version = ProtocolVersion::LATEST_WITH_INITIALIZE;
    info.client_info.name = "sonny".into();
    info.client_info.version = env!("CARGO_PKG_VERSION").into();
    info.capabilities.extensions = Some(BTreeMap::from([(EVENTS.to_owned(), Default::default())]));
    info
}

/// The HTTP servers, by origin, found to speak only the older protocols:
/// Sonny opens those with `initialize` straight, as the protocol has a
/// client keep what it found of an origin, until such an opening fails.
static OLDER: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// Open a connection on `transport` as protocol 2026-07-28 has a client
/// that speaks it and the older ones do: `server/discover` first, and
/// unless the answer says the server speaks 2026-07-28, by a discovery
/// naming it or an error only that protocol has, `initialize` on the same
/// connection (`Probed`). A refusal of the version that names only older
/// protocols says the server does not speak it. A server silent for 10
/// seconds is of the older protocols too. An HTTP server's `origin` found to
/// speak those is opened with `initialize` straight from then on (`OLDER`).
async fn serve<H, T, E, A>(
    handler: H,
    transport: T,
    origin: Option<&str>,
) -> Result<RunningService<RoleClient, H>, String>
where
    H: rmcp::ClientHandler,
    T: IntoTransport<RoleClient, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    let older = origin.is_some_and(|origin| OLDER.lock().unwrap().contains(origin));
    let lifecycle = match older {
        true => ClientLifecycleMode::Initialize,
        false => ClientLifecycleMode::Auto {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            legacy_version: None,
        },
    };
    let transport = Probed {
        inner: transport.into_transport(),
        probe: None,
    };
    let served = handler.serve_with_lifecycle(transport, lifecycle).await;
    if let Some(origin) = origin {
        let mut found = OLDER.lock().unwrap();
        match served.as_ref().ok().and_then(|client| client.peer_info()) {
            Some(info) if info.protocol_version.has_initialize() => found.insert(origin.to_owned()),
            _ => found.remove(origin),
        };
    }
    served.map_err(|error| error.to_string())
}

/// A transport that reads the answer to `server/discover` as the protocol
/// does: only a discovery naming 2026-07-28 says the server speaks it. Any
/// other result, an empty one from a server that answers every method it
/// does not know so, or a discovery naming only older protocols, says it
/// does not, as an error would. So does the error that refuses a protocol
/// version when it names, of those the server speaks, only ones that open
/// with `initialize`. Either way the connection goes on to `initialize`.
struct Probed<T> {
    inner: T,
    /// The `server/discover` sent, until it is answered.
    probe: Option<RequestId>,
}

impl<T: Transport<RoleClient>> Transport<RoleClient> for Probed<T> {
    type Error = T::Error;

    fn send(
        &mut self,
        item: ClientJsonRpcMessage,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        if let JsonRpcMessage::Request(sent) = &item
            && matches!(sent.request, ClientRequest::DiscoverRequest(_))
        {
            self.probe = Some(sent.id.clone());
        }
        self.inner.send(item)
    }

    async fn receive(&mut self) -> Option<ServerJsonRpcMessage> {
        let message = self.inner.receive().await?;
        let Some(probe) = &self.probe else {
            return Some(message);
        };
        let (id, keep) = match &message {
            JsonRpcMessage::Response(answer) => (
                Some(&answer.id),
                matches!(&answer.result, ServerResult::DiscoverResult(found)
                    if found.supported_versions.contains(&ProtocolVersion::V_2026_07_28)),
            ),
            JsonRpcMessage::Error(refused) => {
                let supported: Vec<ProtocolVersion> = (refused.error.data.as_ref())
                    .and_then(|data| serde_json::from_value(data["supported"].clone()).ok())
                    .unwrap_or_default();
                let older = refused.error.code == ErrorCode::UNSUPPORTED_PROTOCOL_VERSION
                    && !supported.contains(&ProtocolVersion::V_2026_07_28)
                    && supported.iter().any(ProtocolVersion::has_initialize);
                (refused.id.as_ref(), !older)
            }
            _ => return Some(message),
        };
        // An error without an id answers the request too, as rmcp reads it.
        if id.is_some_and(|id| id != probe) {
            return Some(message);
        }
        let probe = self.probe.take();
        match keep {
            true => Some(message),
            false => Some(ServerJsonRpcMessage::error(
                ErrorData::invalid_request("server/discover: no discovery of 2026-07-28", None),
                probe,
            )),
        }
    }

    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.inner.close()
    }
}

/// A running connection to a server, as `handler` hears it: the stdio
/// server's process group while it starts, and its last stderr lines.
type Opened<H> = (
    RunningService<RoleClient, H>,
    Group,
    Arc<Mutex<VecDeque<String>>>,
);

/// Connect to the server `config` names, `handler` hearing what it says
/// unasked. A stdio server runs in a process group of its own, stopped
/// with it, unless `grouped` is false: then it is in the caller's, and
/// stops with the caller's, as a source's command is.
pub(crate) async fn open<H: rmcp::ClientHandler>(
    config: &McpServer,
    handler: H,
    grouped: bool,
) -> Result<Opened<H>, String> {
    match (&config.command, &config.url) {
        (Some(command), _) => {
            let mut process = tokio::process::Command::new(command);
            // Under the server's own env, ~/.agent/keys/env as it is now, where
            // `sonny mcp import` puts the secrets other agents' files held.
            let kept = agent_client::env_file::path()
                .and_then(|file| agent_client::env_file::read(&file).ok())
                .unwrap_or_default();
            process.args(&config.args).envs(kept).envs(&config.env);
            if grouped {
                process.process_group(0);
            }
            if let Some(cwd) = config.cwd.as_ref().map(|cwd| home_relative(cwd)) {
                process.current_dir(cwd);
            }
            let started = {
                let _held = agent_client::process::held();
                TokioChildProcess::builder(process)
                    .stderr(std::process::Stdio::piped())
                    // `grouped` says whose group it is in, and `Group` stops it.
                    .process_tree_cleanup(false)
                    .spawn()
            };
            let (transport, stderr) = started.map_err(|e| format!("{command}: {e}"))?;
            let group = Group::of(transport.id(), grouped);
            let tail = Arc::new(Mutex::new(VecDeque::new()));
            if let Some(stderr) = stderr {
                tokio::spawn(collect(stderr, Arc::clone(&tail)));
            }
            match serve(handler, transport, None).await {
                Ok(client) => Ok((client, group, tail)),
                Err(error) => {
                    drop(group);
                    // Its last words, if it said why.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    let said: Vec<String> = tail.lock().unwrap().iter().cloned().collect();
                    Err(match said.is_empty() {
                        true => error,
                        false => format!("{error}: {}", said.join(" / ")),
                    })
                }
            }
        }
        (None, Some(url)) => {
            let mut transport = StreamableHttpClientTransportConfig::with_uri(url.as_str());
            if let Some(name) = &config.bearer_token_env_var {
                let token = agent_client::env_file::var(name)
                    .ok_or_else(|| format!("{name} is not set"))?;
                transport.auth_header = Some(token);
            }
            for (name, value) in &config.http_headers {
                let name = name
                    .parse()
                    .map_err(|_| format!("bad header name {name}"))?;
                let value = value.parse().map_err(|_| "bad header value".to_owned())?;
                transport.custom_headers.insert(name, value);
            }
            let http = crate::sigv4::Http::new(config.sigv4.as_ref())?;
            let transport = StreamableHttpClientTransport::with_client(http, transport);
            let origin = reqwest::Url::parse(url).map(|url| url.origin().ascii_serialization());
            let client = serve(handler, transport, origin.ok().as_deref()).await?;
            Ok((client, Group(None), Arc::default()))
        }
        (None, None) => Err("no command or url".into()),
    }
}

async fn connect(config: &McpServer, grouped: bool) -> Result<Live, String> {
    let (client, group, stderr) = open(config, client_info(), grouped).await?;
    drop(stderr);
    let instructions = client
        .peer_info()
        .and_then(|info| info.instructions.clone());
    // A server that says it has no tools, one that offers only events,
    // say, and will not list them, has none.
    let says_tools = (client.peer_info()).is_some_and(|info| info.capabilities.tools.is_some());
    let listed = client.list_all_tools().await;
    let tools = match listed {
        Ok(tools) => tools,
        Err(_) if !says_tools => Vec::new(),
        Err(error) => {
            let live = Live {
                client,
                tools: Arc::default(),
                events: Arc::default(),
                instructions: None,
                group: group.keep(),
            };
            live.stop().await;
            return Err(format!("listing its tools: {error}"));
        }
    };
    let tools = (tools.iter())
        .filter(|tool| allowed(config, &tool.name))
        .filter_map(|tool| serde_json::to_value(tool).ok())
        .collect();
    Ok(Live {
        client,
        tools,
        events: Arc::default(),
        instructions,
        group: group.keep(),
    })
}

/// Whether the server says it offers the events extension.
pub(crate) fn offers_events(peer: &rmcp::Peer<RoleClient>) -> bool {
    (peer.peer_info())
        .and_then(|info| info.capabilities.extensions.clone())
        .is_some_and(|extensions| extensions.contains_key(EVENTS))
}

/// Ask the server `method` of the events extension with `params`, which
/// say that Sonny takes the extension, as each request of it does: its
/// result as JSON.
pub(crate) async fn ask(
    peer: &rmcp::Peer<RoleClient>,
    method: &str,
    params: Value,
) -> Result<Value, rmcp::ServiceError> {
    let request = CustomRequest::new(method, Some(with_meta(params)));
    result(
        peer.send_request(ClientRequest::CustomRequest(request))
            .await?,
    )
}

/// A result of the events extension's as JSON: one read as another kind
/// of result first says the same as JSON.
pub(crate) fn result(result: ServerResult) -> Result<Value, rmcp::ServiceError> {
    match result {
        ServerResult::CustomResult(result) => Ok(result.0),
        other => serde_json::to_value(other).map_err(|_| rmcp::ServiceError::UnexpectedResponse),
    }
}

/// `params` with the `_meta` that says Sonny takes the events extension.
pub(crate) fn with_meta(mut params: Value) -> Value {
    params["_meta"]["io.modelcontextprotocol/clientCapabilities"] =
        json!({"extensions": {EVENTS: {}}});
    params
}

/// Every event the server offers, page by page.
pub(crate) async fn list_events(peer: &rmcp::Peer<RoleClient>) -> Result<Vec<Value>, String> {
    let mut events = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let params = match &cursor {
            Some(cursor) => json!({"cursor": cursor}),
            None => json!({}),
        };
        let page = (ask(peer, "events/list", params).await)
            .map_err(|error| format!("events/list: {error}"))?;
        events.extend(page["events"].as_array().cloned().unwrap_or_default());
        match page["nextCursor"].as_str() {
            // A server that names the page it gave again ends the listing.
            Some(next) if cursor.as_deref() != Some(next) => cursor = Some(next.to_owned()),
            _ => return Ok(events),
        }
    }
}

/// The lookout sources the person's servers make: `mcp.NAME` for each one
/// on whose last listing events are offered, read by `sonny mcp events
/// NAME`, which subscribes to what its follows name (`wants`).
pub fn sources(servers: &Servers) -> Vec<agent_client::config::Source> {
    let Some(cache) = cache_dir() else {
        return Vec::new();
    };
    let sonny = std::env::current_exe()
        .map(|exe| exe.display().to_string())
        .unwrap_or_else(|_| "sonny".into());
    (servers.iter())
        .filter(|(_, config)| config.enabled)
        .filter(|(name, config)| {
            kept(&cache, name, config).is_some_and(|known| !known.events.is_empty())
        })
        // The config it runs on is named in its command, so a server
        // configured anew is a changed source the lookout starts again.
        .map(|(name, config)| agent_client::config::Source {
            name: format!("{SOURCE}{name}"),
            command: format!(
                "{} mcp events {name} {}",
                shlex::try_quote(&sonny).unwrap_or_default(),
                config_named(config)
            ),
            every: None,
            digest: None,
            steer: None,
            watch: Vec::new(),
            icon: None,
            wants: Some("topic".into()),
        })
        .collect()
}

/// A stdio server while it starts, killed if it never does: when it
/// fails, and when its start is given up, as a script whose time runs out
/// gives it up. Its process group when it leads one of its own, else its
/// process alone.
pub(crate) struct Group(Option<Target>);

impl Group {
    fn of(process: Option<u32>, grouped: bool) -> Group {
        let target = process.map(|process| match grouped {
            true => Target(-(process as libc::pid_t)),
            false => Target(process as libc::pid_t),
        });
        if let Some(target) = target {
            GROUPS.lock().unwrap().push(target);
        }
        Group(target)
    }

    /// Started: the server's, stopped with it.
    fn keep(mut self) -> Option<Target> {
        self.0.take()
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(target) = self.0.take() {
            GROUPS.lock().unwrap().retain(|g| *g != target);
            kill(target);
        }
    }
}

/// `~/x` as the home folder's `x`.
fn home_relative(path: &Path) -> PathBuf {
    match (path.strip_prefix("~"), std::env::var_os("HOME")) {
        (Ok(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => path.to_owned(),
    }
}

/// The last `STDERR_LINES` lines a server writes, each cut at
/// `STDERR_LINE` bytes as it is read.
async fn collect(
    mut stderr: impl tokio::io::AsyncRead + Unpin,
    tail: Arc<Mutex<VecDeque<String>>>,
) {
    use tokio::io::AsyncReadExt;
    let mut chunk = [0u8; 8192];
    let mut line = Vec::new();
    let mut cut = false;
    let end = |line: &mut Vec<u8>, cut: &mut bool| {
        let mut text = String::from_utf8_lossy(line)
            .trim_end_matches('\r')
            .to_owned();
        if std::mem::take(cut) {
            text.push('…');
        }
        line.clear();
        let mut tail = tail.lock().unwrap();
        if tail.len() == STDERR_LINES {
            tail.pop_front();
        }
        tail.push_back(text);
    };
    while let Ok(read @ 1..) = stderr.read(&mut chunk).await {
        for piece in chunk[..read].split_inclusive(|byte| *byte == b'\n') {
            let (body, ended) = match piece.strip_suffix(b"\n") {
                Some(body) => (body, true),
                None => (piece, false),
            };
            let room = STDERR_LINE.saturating_sub(line.len());
            cut |= body.len() > room;
            line.extend_from_slice(&body[..body.len().min(room)]);
            if ended {
                end(&mut line, &mut cut);
            }
        }
    }
    if !line.is_empty() {
        end(&mut line, &mut cut);
    }
}

/// A server as `/mcp` shows it: what its last listing says, which is
/// what agents opened now are told of it.
struct Shown {
    name: String,
    transport: &'static str,
    state: String,
    description: Option<String>,
    error: Option<String>,
    tools: Vec<String>,
}

fn shown() -> Result<Vec<Shown>, String> {
    let servers = agent_client::config::load()?.sonny.mcp_servers;
    Ok(servers
        .iter()
        .map(|(name, config)| {
            let known = (cache_dir().and_then(|cache| kept(&cache, name, config)))
                .filter(|_| config.enabled)
                .unwrap_or_default();
            let tools: Vec<String> = (known.tools.iter())
                .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
                .collect();
            let state = match (config.enabled, &known.error, tools.len()) {
                (false, _, _) => "off".to_owned(),
                (true, Some(_), 0) => "did not start".to_owned(),
                (true, None, 0) => "not started yet".to_owned(),
                (true, _, 1) => "1 tool".to_owned(),
                (true, _, n) => format!("{n} tools"),
            };
            Shown {
                name: name.clone(),
                transport: if config.url.is_some() {
                    "http"
                } else {
                    "stdio"
                },
                state,
                description: config.description.clone(),
                error: known.error,
                tools,
            }
        })
        .collect())
}

/// `/mcp`: the person's servers, their state and tools.
pub fn card() -> Vec<ratatui::text::Line<'static>> {
    use ratatui::style::Stylize;
    use ratatui::text::{Line, Span};
    // Commands in code's hue, as a reply draws them.
    let code = |text: &'static str| Span::raw(text).fg(ratatui::style::Color::Cyan);
    // The person's servers, which every project's agents call.
    let mut lines = vec![Line::from(vec![
        Span::raw(" "),
        Span::raw("every project").bold(),
    ])];
    let servers = match shown() {
        Ok(servers) => servers,
        Err(error) => {
            lines.push(Line::default());
            lines.push(crate::reading::failed("MCP servers", &error));
            return lines;
        }
    };
    if !servers.is_empty() {
        let n = servers.len();
        let count = format!(" · {n} server{}", if n == 1 { "" } else { "s" });
        lines[0].spans.push(Span::raw(count).dim());
    }
    lines.push(Line::default());
    if servers.is_empty() {
        lines.push(Line::from(" No MCP servers."));
        lines.push(Line::from(vec![
            Span::raw(" Add one with ").dim(),
            code("sonny mcp add"),
            Span::raw("; agents call it through exec.").dim(),
        ]));
    }
    for server in servers {
        lines.push(Line::from(vec![
            Span::raw(" "),
            Span::raw(server.name).bold(),
            Span::raw(format!("  {}  {}", server.transport, server.state)).dim(),
        ]));
        if let Some(about) = server.description {
            lines.push(Line::from(format!("   {about}")));
        }
        if let Some(error) = server.error {
            lines.push(Line::from(vec![Span::raw("   ✗ ").red(), Span::raw(error)]));
        }
        if !server.tools.is_empty() {
            lines.push(Line::from(format!("   {}", server.tools.join(", "))).dim());
        }
        lines.push(Line::default());
    }
    lines
}

const USAGE: &str = "sonny mcp list [--json]
sonny mcp add NAME [--env KEY=VALUE]... [--description TEXT] -- COMMAND [ARG]...
sonny mcp add NAME --url URL [--bearer-token-env-var VAR | --sigv4 SERVICE --region REGION [--profile PROFILE]] [--description TEXT]
sonny mcp remove NAME
sonny mcp import [--yes | --json]
sonny mcp tool
sonny mcp exec [--read-only] (SCRIPT | -)
sonny mcp events NAME [CONFIG]";

/// `sonny mcp`: the person's servers, as `codex mcp` keeps Codex's, in
/// `[sonny.mcp_servers]` of ~/.agent/config.toml.
pub fn cli(args: &[String]) -> Result<(), String> {
    if asks_help(args) {
        println!("{USAGE}");
        return Ok(());
    }
    match args {
        // A script against the servers, outside any agent, as a source's
        // command runs one: each server on one connection for the whole
        // script. From stdin when it is `-`. A command its agent's sandbox
        // runs in the foreground of a call runs it as its agent's own
        // `exec` instead, each call put to the agent's gate, with no HOME
        // of its own needed. `--read-only` shows it only the tools a
        // server marks read-only.
        [verb, flag, script] if verb == "exec" && flag == "--read-only" => {
            return exec_cli(script, true);
        }
        [verb, script] if verb == "exec" => return exec_cli(script, false),
        _ => {}
    }
    let path = agent_client::config::path().ok_or("no HOME")?;
    match args.split_first() {
        Some((verb, rest)) if verb == "list" => {
            let json = match rest {
                [] => false,
                [flag] if flag == "--json" => true,
                _ => return Err(USAGE.into()),
            };
            let servers = agent_client::config::read(&path)?.sonny.mcp_servers;
            let listed = listed(&servers)?;
            match json {
                true => println!("{}", Value::Array(listed)),
                false => {
                    for server in &listed {
                        println!("{}", line(server));
                    }
                    if listed.is_empty() {
                        println!("no MCP servers; add one with `sonny mcp add`");
                    }
                }
            }
            Ok(())
        }
        Some((verb, [name, rest @ ..])) if verb == "add" => {
            let keys = added(rest)?;
            agent_client::config::set_table(
                &path,
                &format!("sonny.mcp_servers.{name}"),
                Some(&keys),
            )?;
            // Listed now, so agents opened from here on are told its tools.
            let mut servers = agent_client::config::read(&path)?.sonny.mcp_servers;
            servers.retain(|server, _| server == name);
            for server in listed(&servers)? {
                println!("added {}", line(&server));
            }
            Ok(())
        }
        // Servers Claude Code, Codex, OpenCode and Kiro have, ticked to
        // bring in: `--yes` takes them all, `--json` only says what it found.
        Some((verb, rest)) if verb == "import" => {
            match rest {
                [flag] if flag == "--json" => {
                    println!("{}", crate::mcp_import::json(&crate::mcp_import::here()?));
                    return Ok(());
                }
                [] | [_] if rest.iter().all(|flag| flag == "--yes") => {}
                _ => return Err(USAGE.into()),
            }
            let brought = crate::mcp_import::offer(!rest.is_empty())?;
            if brought.is_empty() {
                println!("no MCP servers brought in from Claude Code, Codex, OpenCode or Kiro");
                return Ok(());
            }
            let mut servers = agent_client::config::read(&path)?.sonny.mcp_servers;
            servers.retain(|server, _| brought.contains(server));
            for server in listed(&servers)? {
                println!("added {}", line(&server));
            }
            Ok(())
        }
        // The `exec` tool as agents opened now in the default row are
        // given it, its description listing each server's tools from the
        // last listing.
        Some((verb, [])) if verb == "tool" => match crate::exec::tool(
            crate::served::Role::LEAD
                .within(&serde_json::json!(crate::approvals::sandbox(
                    crate::approvals::default(),
                    std::path::Path::new("."),
                    None,
                )))
                .escalates,
            &crate::declared::tools(crate::served::Role::LEAD),
        ) {
            Some(tool) => {
                println!("{tool}");
                Ok(())
            }
            None => Err("no MCP servers on, so agents get no exec tool".into()),
        },
        // The events of a server that offers them, as the lookout source
        // `mcp.NAME` runs it.
        Some((verb, [name, config @ ..])) if verb == "events" && config.len() <= 1 => {
            crate::mcp_events::cli(name, config.first().map(String::as_str))
        }
        Some((verb, [name])) if verb == "remove" => {
            let servers = agent_client::config::read(&path)?.sonny.mcp_servers;
            if !servers.contains_key(name) {
                return Err(format!("no MCP server {name}"));
            }
            agent_client::config::set_table(&path, &format!("sonny.mcp_servers.{name}"), None)?;
            println!("removed {name}");
            Ok(())
        }
        _ => Err(USAGE.into()),
    }
}

/// `sonny mcp exec`: `script`, or stdin's when it is `-`, run through the
/// agent's own `exec` when a command of its sandbox asks in the foreground
/// of a call, else against the servers here; shown only the tools a server
/// marks read-only when `read_only`.
fn exec_cli(script: &str, read_only: bool) -> Result<(), String> {
    let script = match script {
        "-" => {
            let mut read = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut read)
                .map_err(|e| format!("reading the script: {e}"))?;
            read
        }
        script => script.to_owned(),
    };
    let script = match read_only {
        true => crate::exec::read_only(&script)?,
        false => script,
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?
        .block_on(async {
            if let Some(ran) = crate::exec::through_agent(&script).await {
                return ran;
            }
            let hub = Hub::for_command();
            let ran = crate::exec::printed(&hub, &script).await;
            hub.stop().await;
            ran
        })
}

/// Whether `args` ask for the usage: `--help` or `-h` before any `--`,
/// after which the words are a server's command and its own.
pub(crate) fn asks_help(args: &[String]) -> bool {
    (args.iter())
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--help" || arg == "-h")
}

/// The keys `sonny mcp add`'s flags name.
fn added(args: &[String]) -> Result<toml::Table, String> {
    let mut keys = toml::Table::new();
    let mut env = toml::Table::new();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let mut value = || {
            rest.next()
                .cloned()
                .ok_or_else(|| format!("{arg} takes a value"))
        };
        match arg.as_str() {
            "--url" => {
                keys.insert("url".into(), value()?.into());
            }
            "--bearer-token-env-var" => {
                keys.insert("bearer_token_env_var".into(), value()?.into());
            }
            "--sigv4" => {
                keys.insert("sigv4".into(), value()?.into());
            }
            "--region" => {
                keys.insert("region".into(), value()?.into());
            }
            "--profile" => {
                keys.insert("profile".into(), value()?.into());
            }
            "--description" => {
                keys.insert("description".into(), value()?.into());
            }
            "--env" => {
                let pair = value()?;
                let (key, value) = pair
                    .split_once('=')
                    .ok_or_else(|| format!("--env takes KEY=VALUE, not {pair}"))?;
                env.insert(key.into(), value.into());
            }
            "--" => {
                let mut command = rest.by_ref().cloned();
                let program = command.next().ok_or("-- takes the server's command")?;
                keys.insert("command".into(), program.into());
                let args: Vec<toml::Value> = command.map(toml::Value::from).collect();
                if !args.is_empty() {
                    keys.insert("args".into(), toml::Value::Array(args));
                }
            }
            _ => return Err(USAGE.into()),
        }
    }
    if !env.is_empty() {
        keys.insert("env".into(), toml::Value::Table(env));
    }
    if keys.contains_key("sigv4") && keys.contains_key("bearer_token_env_var") {
        return Err("--sigv4 signs with AWS keys and --bearer-token-env-var sends a token: one or the other".into());
    }
    Ok(keys)
}

fn listed(servers: &Servers) -> Result<Vec<Value>, String> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?
        .block_on(list(servers)))
}

/// Each server started and listed, or why it would not start.
async fn list(servers: &Servers) -> Vec<Value> {
    let hub = Hub::for_person();
    hub.configure(servers).await;
    let mut listed = Vec::new();
    for (name, config) in servers {
        let mut row = json!({"name": name, "enabled": config.enabled,
            "transport": if config.url.is_some() { "http" } else { "stdio" }});
        if config.enabled {
            match hub.tools(name).await {
                Ok(tools) => {
                    let names: Vec<&Value> = tools.iter().map(|tool| &tool["name"]).collect();
                    row["tools"] = json!(names);
                }
                Err(error) => row["error"] = json!(error),
            }
        }
        listed.push(row);
    }
    hub.stop().await;
    listed
}

fn line(server: &Value) -> String {
    let name = server["name"].as_str().unwrap_or_default();
    let transport = server["transport"].as_str().unwrap_or_default();
    if server["enabled"] == false {
        return format!("{name}  {transport}  off");
    }
    match server["tools"].as_array() {
        Some(tools) => {
            let names: Vec<&str> = tools.iter().filter_map(Value::as_str).collect();
            format!(
                "{name}  {transport}  {} tools: {}",
                names.len(),
                names.join(", ")
            )
        }
        None => format!(
            "{name}  {transport}  {}",
            server["error"].as_str().unwrap_or("failed")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// `--sigv4` and `--region` write the keys of their names; a server
    /// signed with AWS keys sends no bearer token besides.
    #[test]
    fn add_signs_with_aws_keys_or_sends_a_token_not_both() {
        let args = |text: &str| text.split(' ').map(str::to_owned).collect::<Vec<_>>();
        let keys = added(&args(
            "--url https://x --sigv4 execute-api --region us-east-1",
        ))
        .unwrap();
        assert_eq!(keys["sigv4"].as_str(), Some("execute-api"));
        assert_eq!(keys["region"].as_str(), Some("us-east-1"));
        let account = added(&args(
            "--url https://x --sigv4 execute-api --region us-east-1 --profile ledger",
        ))
        .unwrap();
        assert_eq!(account["profile"].as_str(), Some("ledger"));
        let both = added(&args(
            "--url https://x --sigv4 execute-api --region us-east-1 --bearer-token-env-var T",
        ));
        assert!(both.unwrap_err().contains("one or the other"));
    }

    /// `--help` or `-h` prints the usage and does nothing else, before a
    /// `--`: after it, the words are a server's command.
    #[test]
    fn help_is_asked_before_any_double_dash_and_does_nothing_else() {
        let words = |text: &str| text.split(' ').map(str::to_owned).collect::<Vec<_>>();
        for asked in [
            "--help",
            "-h",
            "add --help",
            "add -h",
            "exec --help",
            "exec -h",
            "add s --env A=1 --help -- server",
        ] {
            assert!(asks_help(&words(asked)), "{asked}");
        }
        for not in [
            "list",
            "exec -",
            "add s -- server --help",
            "add s -- server -h",
        ] {
            assert!(!asks_help(&words(not)), "{not}");
        }
        // Answered before the config is read, or a script run.
        assert_eq!(cli(&words("add --help")), Ok(()));
        assert_eq!(cli(&words("exec --help")), Ok(()));
        assert_eq!(crate::trigger::cli(&words("list --help")), 0);
        assert_eq!(crate::trigger::cli(&words("remove -h")), 0);
    }

    #[test]
    fn a_listing_is_kept_for_the_person_alone_without_the_config_s_secrets() {
        let dir = std::env::temp_dir().join(format!("sonny-mcp-kept-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = McpServer {
            command: Some("server".into()),
            env: [("TOKEN".to_owned(), "hunter2-secret".to_owned())].into(),
            http_headers: [("X-Key".to_owned(), "header-secret".to_owned())].into(),
            enabled: true,
            ..McpServer::default()
        };
        let hub = Hub::new(Some(dir.join("mcp")));
        let slot = Slot {
            name: "s".into(),
            config: config.clone(),
            live: tokio::sync::Mutex::default(),
            reported: Mutex::default(),
            used: Mutex::new(Instant::now()),
            busy: AtomicUsize::new(0),
            kept: Mutex::default(),
        };
        let events = [json!({"name": "e"})];
        hub.keep(&slot, (&[json!({"name": "t"})], &events), &None, None);
        let file = dir.join("mcp/s.json");
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(!text.contains("secret"), "{text}");
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&file), mode(&dir.join("mcp"))), (0o600, 0o700));
        let known = kept(&dir.join("mcp"), "s", &config).unwrap();
        assert_eq!((known.tools.len(), &known.events[..]), (1, &events[..]));
        // Another secret is another config, listed again.
        let changed = McpServer {
            env: [("TOKEN".to_owned(), "other".to_owned())].into(),
            ..config.clone()
        };
        assert_eq!(kept(&dir.join("mcp"), "s", &changed), None);
        // And its events source's command changes, so the lookout starts
        // it again on the new one, never naming the secret.
        assert_ne!(config_named(&config), config_named(&changed));
        assert!(!config_named(&config).contains("secret"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_config_is_read_again_only_once_written_again() {
        let dir = std::env::temp_dir().join(format!("sonny-mcp-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let hub = Hub::new(None);
        std::fs::write(&path, "[sonny.mcp_servers.a]\ncommand = \"a\"\n").unwrap();
        hub.follow(&path).await.unwrap();
        assert_eq!(hub.servers().into_keys().collect::<Vec<_>>(), ["a"]);
        // Unchanged, it is not read: one it could not read now still serves.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        hub.follow(&path).await.unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&path, "[sonny.mcp_servers.b]\ncommand = \"b\"\n").unwrap();
        hub.follow(&path).await.unwrap();
        assert_eq!(hub.servers().into_keys().collect::<Vec<_>>(), ["b"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_kept_listing_is_read_again_only_once_written_again() {
        let dir = std::env::temp_dir().join(format!("sonny-mcp-reread-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let hub = Hub::new(Some(dir.join("mcp")));
        let slot = Slot {
            name: "s".into(),
            config: McpServer::default(),
            live: tokio::sync::Mutex::default(),
            reported: Mutex::default(),
            used: Mutex::new(Instant::now()),
            busy: AtomicUsize::new(0),
            kept: Mutex::default(),
        };
        assert_eq!(hub.cached(&slot), None);
        hub.keep(&slot, (&[json!({"name": "t"})], &[]), &None, None);
        let (first, again) = (hub.cached(&slot).unwrap(), hub.cached(&slot).unwrap());
        assert!(Arc::ptr_eq(&first.tools, &again.tools));
        // Written again, by this process or another, it is read again.
        hub.keep(
            &slot,
            (&[json!({"name": "t"}), json!({"name": "u"})], &[]),
            &None,
            None,
        );
        assert_eq!(hub.cached(&slot).unwrap().tools.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cached_known_and_listing_do_not_wait_on_a_starting_server() {
        let dir = std::env::temp_dir().join(format!("sonny-mcp-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let hub = Hub::new(Some(dir.join("mcp")));
        let mut servers = Servers::new();
        servers.insert(
            "slow".into(),
            McpServer {
                enabled: true,
                ..McpServer::default()
            },
        );
        hub.configure(&servers).await;
        let slot = hub.slot("slow").unwrap();
        hub.keep(&slot, (&[json!({"name": "ping"})], &[]), &None, None);

        // Hold `slot.live` as a 30s startup does: cached metadata must return immediately.
        let _starting = slot.live.lock().await;
        let known = tokio::time::timeout(Duration::from_millis(200), hub.known("slow"))
            .await
            .expect("known() stalled behind slot.live")
            .unwrap();
        assert!(!known.live);
        assert_eq!(known.tools.len(), 1);
        assert_eq!(known.tools[0]["name"], "ping");

        let tools = tokio::time::timeout(Duration::from_millis(200), hub.listing("slow"))
            .await
            .expect("listing() stalled behind slot.live")
            .unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "ping");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_server_s_stderr_is_kept_by_its_last_lines_each_cut() {
        let mut written = vec![b'x'; 5 << 20];
        written.extend_from_slice(b"\r\n");
        for n in 0..30 {
            written.extend_from_slice(format!("line {n}\n").as_bytes());
        }
        written.extend_from_slice(&[b'y'; 3000]);
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        collect(&written[..], Arc::clone(&tail)).await;
        let tail: Vec<String> = tail.lock().unwrap().iter().cloned().collect();
        assert_eq!(tail.len(), STDERR_LINES);
        assert_eq!(tail[0], "line 11");
        assert_eq!(
            tail[STDERR_LINES - 1],
            format!("{}…", "y".repeat(STDERR_LINE))
        );
        let mut long = vec![b'z'; 3 * STDERR_LINE];
        long.push(b'\n');
        let one = Arc::new(Mutex::new(VecDeque::new()));
        collect(&long[..], Arc::clone(&one)).await;
        assert_eq!(one.lock().unwrap()[0].len(), STDERR_LINE + '…'.len_utf8());
    }
}
