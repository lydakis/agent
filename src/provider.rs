//! Streaming model calls. One shared HTTP transport; per-family request
//! encoding and SSE parsing. History items are streamed by reference.
use crate::{Error, Result, codec::Family, fail, fail_with, sse::Decoder};
use bytes::Bytes;
use futures_util::{Stream, StreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};
use std::borrow::Cow;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::{future::Future, sync::Arc, time::Duration};
use tokio::sync::Semaphore;

mod anthropic;
pub mod aws;
mod instances;
pub mod persistent;
pub use instances::Moved;
pub mod login;
mod models;
pub use models::Listed;
pub mod pace;
mod responses;
mod search;
mod socket;
pub use search::{RUN_NAME, RUN_NAMESPACE, Search};

pub use pace::Report;
pub use socket::Sockets;

/// Bytes one event of a response may take: an SSE frame, or a WebSocket
/// message. Each is held whole until it ends, so it is bounded, at what
/// Codex keeps for a WebSocket message (tungstenite's default). A whole
/// response has no bound of its own, as in Codex and Pi: the model's output
/// cap ends a long reply, which comes back as [`cut_short`] says, and a
/// stream that stops sending content stalls out. Nothing downstream needs a
/// reply in one event: events carry previews of calls, and a history read
/// answers `item_too_large` for an item past a line.
pub const EVENT_BYTES: usize = 64 * 1024 * 1024;

/// What an output item writes, and as a cut reply names it: `text`,
/// `reasoning`, or the tool it calls. A few fields of the item's opening,
/// read once.
fn writing(item: &str) -> Option<(Writing, String)> {
    #[derive(serde::Deserialize)]
    struct Item<'a> {
        #[serde(rename = "type", borrow)]
        kind: Cow<'a, str>,
        #[serde(borrow)]
        name: Option<Cow<'a, str>>,
    }
    let item: Item<'_> = serde_json::from_str(item).ok()?;
    let writing = match &*item.kind {
        "message" => Writing::Text,
        "reasoning" => Writing::Thinking,
        _ => Writing::ToolCall,
    };
    Some((writing, writes(&item.kind, item.name.as_deref())))
}

/// What an output item of `kind`, calling `name` if a call, writes.
pub(crate) fn writes(kind: &str, name: Option<&str>) -> String {
    match (kind, name) {
        (_, Some(name)) => name,
        ("message", None) => "text",
        (kind, None) => kind,
    }
    .to_owned()
}

/// The model's own output cap cut its reply short (`detail` names the cap as
/// the provider does): the facts the reply is marked with, and a turn or a
/// summary that ends on it names. `in`: what the reply was writing, when the
/// stream said.
pub(crate) fn cut_short(detail: &str, output_tokens: u64, writing: Option<String>) -> Error {
    let mut facts = json!({"limit":"max_tokens","output_tokens":output_tokens});
    if let Some(writing) = writing {
        facts["in"] = json!(writing);
    }
    Error::with("provider_incomplete", detail).facts(facts)
}

/// How far a declined request's answer had got: `mid_stream` once the
/// model began a block or item of it, and `written_tokens`, the output the
/// provider counted (not `output_tokens`, which a turn's own view counts).
pub(crate) fn refused_at(
    facts: &mut serde_json::Map<String, Value>,
    begun: bool,
    written_tokens: u64,
) {
    facts.insert("mid_stream".into(), json!(begun));
    facts.insert("written_tokens".into(), json!(written_tokens));
}

/// The category of a policy stop that a Responses provider (OpenAI's own,
/// Bedrock's Mantle and Runtime) names by its error code, as Codex types
/// each one apart (openai/codex 396cf6b, `parse_terminal_provider_error` in
/// codex-api/src/error.rs): the code without its policy suffix, as Anthropic
/// names a refusal's `stop_details.category` (`cyber`, `bio`). A response
/// stopped by the content filter (`incomplete_details.reason`) is
/// `content_filter` (Codex's `ApiError::ContentFilter`). `invalid_prompt`
/// names no policy, and Codex reads it as an invalid request.
pub(crate) fn policy(code: &str) -> Option<&'static str> {
    match code {
        "cyber_policy" => Some("cyber"),
        "bio_policy" => Some("bio"),
        "content_policy_violation" => Some("content_policy"),
        "misalignment_policy_violation" => Some("misalignment"),
        "content_filter" => Some("content_filter"),
        _ => None,
    }
}

/// A request a provider declined on a policy it names: a refusal as
/// Anthropic's are, with its category, the provider's words on why, and
/// how far the answer had got.
pub(crate) fn policy_refusal(
    category: &str,
    why: Option<String>,
    begun: bool,
    written_tokens: u64,
) -> Error {
    let mut facts = serde_json::Map::new();
    facts.insert("category".into(), category.into());
    if let Some(why) = why {
        facts.insert("explanation".into(), crate::output::bounded(why).into());
    }
    refused_at(&mut facts, begun, written_tokens);
    Error::with("provider_refusal", format!("category {category}")).facts(Value::Object(facts))
}

/// Whether a declined request's answer had begun.
pub fn refused_mid_stream(error: &Error) -> bool {
    error.code == "provider_refusal"
        && (error.facts.as_ref()).is_some_and(|facts| facts.get("mid_stream") == Some(&json!(true)))
}

/// Whether a reply was cut short by the model's own output cap. Other
/// incomplete answers carry facts too (the provider's request id) without
/// `limit`, so it is looked up, not indexed.
pub fn was_cut_short(error: &Error) -> bool {
    error.code == "provider_incomplete"
        && (error.facts.as_ref()).is_some_and(|facts| {
            facts
                .get("limit")
                .is_some_and(|limit| limit == "max_tokens")
        })
}

/// What a cut reply's facts keep beside it, of what its items leave out to
/// stay sendable: the exact text of each call's arguments that did not
/// parse (`arguments`, by call id), and the thinking a cut ended before it
/// was signed (`thinking`). Nothing of the reply is lost.
pub(crate) fn cut_facts(
    error: &mut Error,
    arguments: serde_json::Map<String, Value>,
    thinking: Option<String>,
) {
    let facts = error.facts.get_or_insert_with(Default::default);
    if !arguments.is_empty() {
        facts.insert("arguments".into(), Value::Object(arguments));
    }
    if let Some(thinking) = thinking {
        facts.insert("thinking".into(), json!(thinking));
    }
}

/// The object a call's arguments the output cap cut partway hold, closed
/// as written so far, as Pi salvages them: an open string, array or object
/// is closed, and a member or element the cut left without a whole value
/// is left out. `{}` when nothing of it reads as an object.
pub(crate) fn salvage(partial: &str) -> Value {
    // Where a member or element ends or a container opens, outside a
    // string: the text before it closes as a whole value. The latest few,
    // each with what is open there.
    const KEPT: usize = 8;
    let mut open: Vec<u8> = Vec::new();
    let mut ends: std::collections::VecDeque<(usize, Vec<u8>)> = Default::default();
    let (mut string, mut escaped) = (false, false);
    for (at, byte) in partial.bytes().enumerate() {
        if string {
            match (escaped, byte) {
                (true, _) => escaped = false,
                (false, b'\\') => escaped = true,
                (false, b'"') => string = false,
                _ => {}
            }
            continue;
        }
        let end = match byte {
            b'"' => {
                string = true;
                None
            }
            b'{' | b'[' => {
                open.push(if byte == b'{' { b'}' } else { b']' });
                Some(at + 1)
            }
            b'}' | b']' => {
                open.pop();
                None
            }
            b',' => Some(at),
            _ => None,
        };
        if let Some(end) = end {
            if ends.len() == KEPT {
                ends.pop_front();
            }
            ends.push_back((end, open.clone()));
        }
    }
    let closed = |text: &str, open: &[u8]| -> Option<Value> {
        let mut whole = String::with_capacity(text.len() + open.len());
        whole.push_str(text);
        whole.extend(open.iter().rev().map(|&b| b as char));
        serde_json::from_str::<Value>(&whole)
            .ok()
            .filter(Value::is_object)
    };
    // All of it, an open string closed: what was left of an escape goes.
    let mut whole = partial.to_owned();
    if string {
        if let Some(at) = whole.rfind('\\').filter(|&at| whole.len() - at <= 6) {
            let tail = &whole[at + 1..];
            if tail.is_empty() || (tail.starts_with('u') && tail.len() < 5) {
                whole.truncate(at);
            }
        }
        whole.push('"');
    }
    closed(&whole, &open)
        .or_else(|| {
            ends.iter()
                .rev()
                .find_map(|(end, open)| closed(&partial[..*end], open))
        })
        .unwrap_or_else(|| json!({}))
}

/// The code every provider's refusal of a request past the model's context
/// window maps to, so a turn compacts and sends it once more (as Pi Durable
/// does) and the bot's next call compacts first (as Codex marks the window
/// full). Only typed signals map to it, never a message's words: OpenAI's
/// `context_length_exceeded` (a 400, or a failed stream or socket event, as
/// Codex reads it in `codex-api/src/error.rs`), Anthropic's
/// `model_context_window_exceeded` stop, and HTTP 413, a request past the
/// endpoint's size limit (Anthropic's `request_too_large`), which a smaller
/// history also fits. Anthropic's and Bedrock's input-too-long refusal is an
/// untyped 400 told apart only by its message, so it stays `provider_http_400`.
pub const CONTEXT_FULL: &str = "provider_context_full";

/// A provider error code that means the request does not fit the model's
/// context window: OpenAI's, which Bedrock's OpenAI endpoint shares.
pub(crate) fn context_full(code: &str) -> bool {
    code == "context_length_exceeded"
}

/// JSON-encoded bytes one tool call id may take. Real ids run tens of bytes;
/// the bound keeps every call listable and answerable: its approval entry
/// and answer fit a 1 MiB line, and the printed `agent answer` command
/// passes it as one argument under Linux's 128 KiB limit.
pub const MAX_CALL_ID: usize = 64 * 1024;

/// Whether a provider's tool call id can name its call everywhere: not
/// empty, within `MAX_CALL_ID`, and free of NUL, which no command-line
/// argument can carry, so a printed `agent answer` command would name a
/// different call cut short at it.
pub(crate) fn valid_call_id(id: &str) -> bool {
    !id.is_empty() && !id.contains('\0') && encoded_len(id) <= MAX_CALL_ID
}

/// A provider's frame or item that would not parse: serde's words and how
/// it began, so the shape that broke it shows without the whole of it.
pub(crate) fn unparsed(error: serde_json::Error, frame: &[u8]) -> Error {
    const HEAD: usize = 512;
    let mut error = Error::from(error);
    let head = String::from_utf8_lossy(&frame[..frame.len().min(HEAD)]);
    let head: String = head
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let more = if frame.len() > HEAD { "…" } else { "" };
    let said = error.detail.take().unwrap_or_default();
    error.detail = Some(format!("{said}; it began {head}{more}"));
    error
}

/// The bytes `text` takes as a JSON string body, as serde_json escapes it.
/// Decoded text can grow up to sixfold when encoded, so output bounds count
/// this rather than the decoded length.
pub(crate) fn encoded_len(text: &str) -> usize {
    text.len()
        + text
            .bytes()
            .map(|b| match b {
                b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0c => 1,
                0..=0x1f => 5,
                _ => 0,
            })
            .sum::<usize>()
}

/// Concurrent streams one HTTP/2 connection may carry, as both current
/// providers advertise in SETTINGS_MAX_CONCURRENT_STREAMS. Requests beyond
/// it on the same connection queue in the HTTP layer, so a fleet needs
/// several connections per provider to actually run in parallel.
/// Both providers advertise 100; using fewer per connection bounds how many
/// turns one reset connection takes with it.
pub const STREAMS_PER_CONNECTION: usize = 64;

/// Default bound on time between pieces of the model's output on an
/// established stream: text, thinking, or a tool call's arguments.
/// Keepalives, status and metadata do not count: a provider that sends only
/// those is stalled once this passes. A stream that sends no bytes at all
/// fails sooner, on the transport's read bound (`IDLE_READ`). Five minutes,
/// as Codex bounds a stream with nothing arriving and Pi an HTTP body that
/// sends nothing.
pub const STALL_TIMEOUT: Duration = Duration::from_secs(300);
/// How long an established connection may send nothing at all, keepalives
/// included, before the read fails: a dead connection is found well inside
/// the stall bound, since both Anthropic and Bedrock ping every few seconds.
const IDLE_READ: Duration = Duration::from_secs(120);

/// The ChatGPT Codex endpoint's sticky-routing header; see `Request::route`.
const TURN_STATE: &str = "x-codex-turn-state";

/// Betas every Anthropic API request opts into: the thinking-binding check,
/// dropping rather than failing on a mismatch (the drops are reported);
/// fallback credit, which a refusal mints so a retry on another model is
/// priced as if it had run there all along; and server-side fallbacks, whose
/// blocks a history from before the daemon retried on its own may still
/// hold. No request asks for a server-side fallback: it sticks to the
/// fallback model for later requests. Fast mode, which only a request
/// naming `speed` uses. Bedrock takes only the first.
const ANTHROPIC_BETAS: &str = "thinking-binding-controls-2026-08-01,fallback-credit-2026-07-01,server-side-fallback-2026-07-01,fast-mode-2026-02-01";
const BEDROCK_BETAS: &str = "thinking-binding-controls-2026-08-01";
/// The beta a Claude request opts into when its messages change the effort
/// inside the conversation ([`Provider::effort_mark`]).
const EFFORT_BETA: &str = "mid-conversation-output-config-2026-07-01";

/// How fast a bot's calls are served, each faster tier at a higher price.
/// The Claude API serves `fast` (fast mode) and OpenAI `fast` (its
/// priority tier) and `ultrafast`, each on some models only; Bedrock serves
/// Claude at standard speed only and two GPT models `ultrafast`. Which
/// models serve which tier is the catalog's below, or a bot's `speeds`:
/// a call sends a tier only to a model that serves it, as Codex sends one
/// only where its model catalog lists it, and runs at standard otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Speed {
    Standard,
    Fast,
    Ultrafast,
}
impl Speed {
    pub fn name(self) -> &'static str {
        match self {
            Speed::Standard => "standard",
            Speed::Fast => "fast",
            Speed::Ultrafast => "ultrafast",
        }
    }
    pub fn named(name: &str) -> Option<Self> {
        [Speed::Standard, Speed::Fast, Speed::Ultrafast]
            .into_iter()
            .find(|speed| speed.name() == name)
    }
    fn bit(self) -> u8 {
        match self {
            Speed::Standard => 0,
            Speed::Fast => 1,
            Speed::Ultrafast => 2,
        }
    }
}

/// Which of its provider's prices a call's input put it at: standard, or
/// long context once its input is past its model's [`LongContext`]
/// threshold.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextTier {
    #[default]
    Standard,
    Long,
}
impl ContextTier {
    pub fn name(self) -> &'static str {
        match self {
            ContextTier::Standard => "standard",
            ContextTier::Long => "long",
        }
    }
    fn is_standard(&self) -> bool {
        *self == ContextTier::Standard
    }
}

/// The tiers faster than standard a model serves; every model serves
/// standard.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tiers(u8);
impl Tiers {
    pub const NONE: Tiers = Tiers(0);
    const FAST: Tiers = Tiers(1);
    const ULTRAFAST: Tiers = Tiers(2);
    const BOTH: Tiers = Tiers(3);
    pub fn of(speeds: impl IntoIterator<Item = Speed>) -> Self {
        Tiers(speeds.into_iter().fold(0, |bits, speed| bits | speed.bit()))
    }
    pub fn serves(self, speed: Speed) -> bool {
        speed == Speed::Standard || self.0 & speed.bit() != 0
    }
    /// The faster tiers by name, fastest last.
    pub fn names(self) -> Vec<&'static str> {
        [Speed::Fast, Speed::Ultrafast]
            .into_iter()
            .filter(|speed| self.serves(*speed))
            .map(Speed::name)
            .collect()
    }
}

/// The models each kind of endpoint serves faster than standard, by exact
/// model id: never read from a model's name, so a model not here serves
/// standard only until a bot's `speeds` or the provider's listing names it.
/// A listing entry that names `service_tiers` goes over these lists, as
/// Codex reads its catalog's (`Provider::tiers`); they hold until a
/// listing answers, and where none names tiers: Claude's and Bedrock's
/// listings never do, nor OpenAI's on a key. Each list claims only what its
/// endpoint and sign-in are documented to serve.
/// - The Claude API's fast mode: Fable 5.2, Mythos 5.2 and Opus 5.5, and
///   Opus 5 in research preview, under the beta every Claude API request
///   names (platform.claude.com fast-mode guide, read 2026-11-10). Opus
///   4.8's fast mode is left out: Anthropic retires it on 2026-11-30, after
///   which a fast call to it errors. Bedrock serves Claude at standard
///   speed only.
/// - OpenAI on an API key: priority on every model Codex's bundled catalog
///   gives it (openai/codex 551fc71, models.json), ultrafast on GPT-6.1 Sol
///   and GPT-6 Astra (OpenAI's pricing page), and both on GPT-6.2 Astra and
///   Sol (OpenAI's fast and ultrafast mode guides, read 2026-11-22).
///   `priority` still asks for fast, which OpenAI renamed `fast`.
/// - The ChatGPT sign-in: what Codex's bundled catalog lists for it,
///   priority on those models and no ultrafast (openai/codex 5228d94,
///   models.json), until the plan's own listing says its models' tiers.
/// - Bedrock: ultrafast on GPT-6.2 Astra, GPT-6.1 Sol and GPT-6 Astra
///   alone, never priority, through their `us.` and `global.` profiles on
///   runtime, and under their bare ids on Mantle in us-east-1 only, the one
///   region Bedrock documents ultrafast in, though Codex's Mantle catalog
///   claims them in every Mantle region. Bedrock's model cards (read
///   2026-11-30) give these three an Ultrafast tier and every other GPT
///   model Standard alone, Priority and Flex included.
const CLAUDE_API: [(&str, Tiers); 4] = [
    ("claude-fable-5-2", Tiers::FAST),
    ("claude-mythos-5-2", Tiers::FAST),
    ("claude-opus-5-5", Tiers::FAST),
    ("claude-opus-5", Tiers::FAST),
];
const OPENROUTER_RESPONSES: &str = "https://openrouter.ai/api/v1/responses";
const OPENAI: [(&str, Tiers); 12] = [
    ("gpt-6.3-astra", Tiers::FAST),
    ("gpt-6.2-astra", Tiers::BOTH),
    ("gpt-6.2-sol", Tiers::BOTH),
    ("gpt-6.1-sol", Tiers::BOTH),
    ("gpt-6-astra", Tiers::BOTH),
    ("gpt-6.1-terra", Tiers::FAST),
    ("gpt-6-sol", Tiers::FAST),
    ("gpt-6-luna", Tiers::FAST),
    ("gpt-5.6-sol", Tiers::FAST),
    ("gpt-5.6-terra", Tiers::FAST),
    ("gpt-5.6-luna", Tiers::FAST),
    ("gpt-5.5", Tiers::FAST),
];
const CHATGPT: [(&str, Tiers); 9] = [
    ("gpt-6.1-sol", Tiers::FAST),
    ("gpt-6-astra", Tiers::FAST),
    ("gpt-6.1-terra", Tiers::FAST),
    ("gpt-6-sol", Tiers::FAST),
    ("gpt-6-luna", Tiers::FAST),
    ("gpt-5.6-sol", Tiers::FAST),
    ("gpt-5.6-terra", Tiers::FAST),
    ("gpt-5.6-luna", Tiers::FAST),
    ("gpt-5.5", Tiers::FAST),
];
/// Bedrock's cross-region profiles, in any region.
const BEDROCK_PROFILES: [(&str, Tiers); 6] = [
    ("us.openai.gpt-6.2-astra", Tiers::ULTRAFAST),
    ("global.openai.gpt-6.2-astra", Tiers::ULTRAFAST),
    ("us.openai.gpt-6.1-sol", Tiers::ULTRAFAST),
    ("global.openai.gpt-6.1-sol", Tiers::ULTRAFAST),
    ("us.openai.gpt-6-astra", Tiers::ULTRAFAST),
    ("global.openai.gpt-6-astra", Tiers::ULTRAFAST),
];
/// Bedrock Mantle in us-east-1: the profiles and the bare ids.
const BEDROCK_MANTLE_US_EAST_1: [(&str, Tiers); 9] = [
    ("openai.gpt-6.2-astra", Tiers::ULTRAFAST),
    ("us.openai.gpt-6.2-astra", Tiers::ULTRAFAST),
    ("global.openai.gpt-6.2-astra", Tiers::ULTRAFAST),
    ("openai.gpt-6.1-sol", Tiers::ULTRAFAST),
    ("us.openai.gpt-6.1-sol", Tiers::ULTRAFAST),
    ("global.openai.gpt-6.1-sol", Tiers::ULTRAFAST),
    ("openai.gpt-6-astra", Tiers::ULTRAFAST),
    ("us.openai.gpt-6-astra", Tiers::ULTRAFAST),
    ("global.openai.gpt-6-astra", Tiers::ULTRAFAST),
];

/// The effort that runs a turn in persistent mode: the model keeps working
/// on a long task, with a day's budget renewed while it works, as Codex
/// runs GPT-6.3 Astra at its `persistent` effort. Codex keeps the name in
/// its settings and sends the Responses API `disabled` for it
/// (openai/codex 2c8b08b, protocol/src/openai_models/reasoning_effort.rs).
pub const PERSISTENT: &str = "persistent";
/// The models whose listing in Codex's catalog names the persistent effort
/// (openai/codex 2c8b08b, models-manager/models.json), by exact id. Codex
/// takes it away on Bedrock, which does not serve `disabled`
/// (model-provider/src/capabilities.rs), and so does every Bedrock route
/// here until AWS lists it.
const PERSISTENT_MODELS: [&str; 1] = ["gpt-6.3-astra"];
/// A Responses model's effort levels where it serves persistent mode.
const PERSISTENT_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max", PERSISTENT];

/// An effort level as the Responses API names it.
fn wire_effort(level: &str) -> &str {
    match level {
        PERSISTENT => "disabled",
        level => level,
    }
}

/// The TLS client setup every connection the daemon makes shares: TLS 1.2
/// and 1.3, the platform's verifier and its root certificates, loaded once,
/// and `alpn` offered in that order. A clone shares the verifier.
pub(crate) fn tls_config(alpn: &[&[u8]]) -> Result<rustls::ClientConfig> {
    use rustls_platform_verifier::BuilderVerifierExt;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .and_then(|builder| builder.with_platform_verifier())
        .map_err(|_| Error::new("http_client_init"))?
        .with_no_client_auth();
    tls.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    Ok(tls)
}

/// HTTP connections and the startup-admission budget shared by every
/// provider. Each shard is its own client, so its own pooled HTTP/2
/// connection per host; a request takes the least-loaded shard and holds it
/// for the life of its stream. Shards are built as load needs them: one at
/// start, and another only once every built one carries
/// [`STREAMS_PER_CONNECTION`] requests, up to `connections`.
pub struct Transport {
    /// Built shards first; a shard is never dropped once built.
    shards: Box<[OnceLock<Shard>]>,
    /// The TLS setup each new shard's client shares.
    tls: rustls::ClientConfig,
    starting: Semaphore,
    /// Bytes of model listings kept across every provider on it.
    listed: AtomicUsize,
    /// The daemon's way to resume a parked turn now, which a pool uses to
    /// wake a turn parked on its full ramp when a place frees.
    wake: OnceLock<pace::Wake>,
}
struct Shard {
    client: reqwest::Client,
    in_flight: AtomicUsize,
}
/// Holds a shard's in-flight count until the request, stream included, ends.
struct Lease<'a>(&'a AtomicUsize);
impl Drop for Lease<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}
/// A shard's client. No total deadline: long generations are legitimate.
/// Idle reads are bounded so a stalled stream cannot hold a turn.
fn client(tls: &rustls::ClientConfig) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("agent-runtime/", env!("CARGO_PKG_VERSION")))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        // reqwest's own TCP keepalive (15 s) stays on, as Anthropic advises
        // for networks that drop idle ones.
        .read_timeout(IDLE_READ)
        .pool_idle_timeout(Duration::from_secs(60))
        .pool_max_idle_per_host(1024)
        .use_preconfigured_tls(tls.clone())
        .build()
        .map_err(|_| Error::new("http_client_init"))
}
impl Transport {
    /// `max_connecting` bounds requests awaiting response headers; zero means
    /// no bound beyond the operating system. `connections` is the most
    /// shards it builds, at least one.
    pub fn new(max_connecting: usize, connections: usize) -> Result<Arc<Self>> {
        // One TLS setup for every shard: building each client's own loaded
        // the system's root certificates once per shard.
        let tls = tls_config(&[b"h2", b"http/1.1"])?;
        let shards: Box<[OnceLock<Shard>]> =
            (0..connections.max(1)).map(|_| OnceLock::new()).collect();
        let _ = shards[0].set(Shard {
            client: client(&tls)?,
            in_flight: AtomicUsize::new(0),
        });
        Ok(Arc::new(Self {
            shards,
            tls,
            listed: AtomicUsize::new(0),
            wake: OnceLock::new(),
            starting: Semaphore::new(if max_connecting == 0 {
                Semaphore::MAX_PERMITS
            } else {
                max_connecting.min(Semaphore::MAX_PERMITS)
            }),
        }))
    }
    pub fn connections(&self) -> usize {
        self.shards.len()
    }
    /// Let pools wake turns parked on them, by `wake`. Set once.
    pub fn set_wake(&self, wake: pace::Wake) {
        let _ = self.wake.set(wake);
    }
    fn built(&self) -> impl Iterator<Item = &Shard> {
        self.shards.iter().map_while(OnceLock::get)
    }
    /// The least-loaded shard, or a new one when that one is full and the
    /// cap allows. The counts are advisory: a concurrent lease may pick the
    /// same shard, which only costs balance, never correctness. Two leases
    /// that both build a shard keep the first, and drop the other's client.
    fn lease(&self) -> (&reqwest::Client, Lease<'_>) {
        let load = |shard: &Shard| shard.in_flight.load(Ordering::Relaxed);
        let mut shard = self
            .built()
            .min_by_key(|s| load(s))
            .expect("one shard is built at start");
        if load(shard) >= STREAMS_PER_CONNECTION
            && let Some(next) = self.shards.get(self.built().count())
            && let Ok(client) = client(&self.tls)
        {
            shard = next.get_or_init(|| Shard {
                client,
                in_flight: AtomicUsize::new(0),
            });
        }
        shard.in_flight.fetch_add(1, Ordering::Relaxed);
        (&shard.client, Lease(&shard.in_flight))
    }
    /// In-flight requests per built shard across all providers, for `stats`.
    pub fn loads(&self) -> Vec<usize> {
        self.built()
            .map(|shard| shard.in_flight.load(Ordering::Relaxed))
            .collect()
    }
}

#[derive(Clone)]
pub struct Provider {
    transport: Arc<Transport>,
    /// One pace per model behind this provider, shared by every clone.
    pools: Arc<pace::Pools>,
    family: Family,
    url: reqwest::Url,
    key: Option<String>,
    /// A ChatGPT login re-read from its file, in place of a fixed key.
    login: Option<Arc<login::Login>>,
    /// Why every call fails before it starts: the key variable the spec
    /// names was not set when the daemon started.
    unkeyed: Option<Box<Error>>,
    max_output_tokens: Option<u32>,
    stall_timeout: Duration,
    /// Ask Anthropic to cache for an hour instead of five minutes.
    cache_hour: bool,
    /// Ask OpenAI to cache for twelve hours instead of thirty minutes.
    cache_half_day: bool,
    /// A faster tier than standard, sent to the models that serve it.
    speed: Option<Speed>,
    /// The models this endpoint, in its region and on its sign-in, serves
    /// faster than standard.
    catalog: &'static [(&'static str, Tiers)],
    /// Responses over WebSocket, one connection per bot, instead of HTTP.
    sockets: Option<Arc<Sockets>>,
    /// Bedrock signs every request with SigV4 instead of sending a key.
    aws: Option<Arc<aws::Aws>>,
    /// A Bedrock endpoint, however it authenticates: it takes no fallback
    /// credit and serves no WebSocket.
    bedrock: bool,
    /// Bedrock Mantle, the one Bedrock endpoint that hosts server-side tools.
    mantle: bool,
    /// The models this provider last listed, shared by every clone.
    listing: Arc<models::Listing>,
    /// The name this provider is bound to, which model paths start with.
    name: Option<Arc<str>>,
    /// The tiers a bot's `speeds` setting says models serve, over the
    /// catalog's, by model path: a bot's own, as its settings shape it.
    speeds: Option<Speeds>,
    /// The faster tiers capacity refused lately, by model, shared by every
    /// clone: calls go at standard until each cools down.
    cooling: Arc<Cooling>,
    /// The instances its name spreads bots over, when there are several,
    /// and which of them this one calls on.
    instances: Option<Arc<instances::Instances>>,
    at: usize,
    /// How request bodies are compressed: as the provider documents, for
    /// its own endpoint only.
    encoding: Option<Encoding>,
}

/// A request body compression a provider accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Encoding {
    /// OpenAI's Responses endpoint (developers.openai.com production best
    /// practices, read 2026-12-10), as Codex sends it.
    Zstd,
    /// Anthropic's Messages endpoint, which takes gzip and no other.
    Gzip,
}

impl Encoding {
    /// Its endpoint's own: Bedrock, OpenRouter and any other URL take the
    /// body as it is.
    fn of(family: Family, url: &reqwest::Url) -> Option<Self> {
        match (family, url.host_str()?) {
            (Family::Responses, "api.openai.com") => Some(Self::Zstd),
            (Family::Anthropic, "api.anthropic.com") => Some(Self::Gzip),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Zstd => "zstd",
            Self::Gzip => "gzip",
        }
    }
}

/// A body shorter than this is sent as it is: compressing it saves less
/// than it costs.
const COMPRESS_MIN_BYTES: usize = 2048;
/// zstd's and gzip's level: fast, as Codex's.
const COMPRESS_LEVEL: i32 = 3;

/// Faster tiers cooling down after the provider refused them for capacity,
/// by model: until when, and how many refusals in a row climbed the ladder
/// its cooldown is read from. Kept in memory only, as the pools are.
#[derive(Default)]
pub struct Cooling(std::sync::Mutex<std::collections::HashMap<String, [Cool; 2]>>);

#[derive(Clone, Copy, Default)]
struct Cool {
    until: Option<tokio::time::Instant>,
    /// Refusals since the tier last served a call.
    streak: u32,
}

impl Cooling {
    fn slot(speed: Speed) -> Option<usize> {
        match speed {
            Speed::Standard => None,
            Speed::Fast => Some(0),
            Speed::Ultrafast => Some(1),
        }
    }
    /// How much longer `speed` cools down for `model`, if it does.
    fn left(&self, model: &str, speed: Speed) -> Option<Duration> {
        let slot = Self::slot(speed)?;
        let map = self.0.lock().unwrap();
        let until = map.get(model)?[slot].until?;
        Some(until.saturating_duration_since(tokio::time::Instant::now()))
            .filter(|left| !left.is_zero())
    }
    /// Capacity refused `speed` for `model`: it cools down for `named`, the
    /// delay the provider gave, else for the ladder's delay at the
    /// refusal's place in the run. A refusal that arrives while the tier
    /// already cools, of a call sent before, is the same shortage: it
    /// extends the cooldown to its own delay and climbs no rung. Returns
    /// how long the tier now cools.
    fn cool(
        &self,
        model: &str,
        speed: Speed,
        named: Option<Duration>,
        ladder: impl FnOnce(u32) -> Duration,
    ) -> Duration {
        let Some(slot) = Self::slot(speed) else {
            return Duration::ZERO;
        };
        let now = tokio::time::Instant::now();
        let mut map = self.0.lock().unwrap();
        let cool = &mut map.entry(model.to_owned()).or_default()[slot];
        if cool.until.is_none_or(|until| until <= now) {
            cool.streak = cool.streak.saturating_add(1);
        }
        let until = now + named.unwrap_or_else(|| ladder(cool.streak));
        let until = cool.until.map_or(until, |was| was.max(until));
        cool.until = Some(until);
        until - now
    }
    /// `speed` served a call to `model`: its next refusal starts the ladder
    /// again. A cooldown that a refusal began while the call ran still
    /// holds.
    fn served(&self, model: &str, speed: Speed) {
        let Some(slot) = Self::slot(speed) else {
            return;
        };
        let now = tokio::time::Instant::now();
        let mut map = self.0.lock().unwrap();
        let Some(cools) = map.get_mut(model) else {
            return;
        };
        let cool = &mut cools[slot];
        cool.streak = 0;
        cool.until = cool.until.filter(|until| *until > now);
        if cools
            .iter()
            .all(|cool| cool.streak == 0 && cool.until.is_none())
        {
            map.remove(model);
        }
    }
}

/// Who asks for a call.
#[derive(Clone, Copy, Debug)]
pub enum Asker<'a> {
    /// Waits in line for a place on its pool's full ramp.
    Waits,
    /// A turn's own call, by bot and turn: on a full ramp it parks, and is
    /// woken when a place frees. The count is how many times the call was
    /// sent before and failed.
    Turn(&'a str, i64, u32),
    /// A call beside a turn's own (its summary): on a full ramp it gives
    /// up for now rather than wait behind its own turn.
    Beside,
}

/// Streamed text or thinking, with the index of the response's output item
/// it belongs to: deltas of one item are one message, or one block of
/// thinking, as the response keeps them.
#[derive(Debug)]
pub enum Delta {
    Text(usize, String),
    Thinking(usize, String),
}
/// What one decoded event carried. Only the model's own output, `Delta` or
/// `Output`, renews the stall bound.
#[derive(Debug)]
enum Frame {
    /// Text or thinking to publish as it streams.
    Delta(Delta),
    /// Output with nothing to publish, such as a tool call's arguments: what
    /// the model writes, when the event says, and the bytes it wrote.
    Output(Option<Writing>, usize),
    /// Anything else: status, metadata, keepalives and events of a type
    /// the parser does not know.
    Quiet,
}
/// What the model is writing: a kind, never the content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Writing {
    Text = 1,
    Thinking,
    ToolCall,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
    /// Input tokens written to the provider's prompt cache, which Anthropic
    /// and OpenAI (GPT-5.6 and later) bill above the base input rate. Part
    /// of `input_tokens`, like cache reads; zero for providers that do not
    /// bill writes.
    #[serde(skip_serializing_if = "is_zero")]
    pub cache_write_tokens: u64,
    /// The part of `cache_write_tokens` written for the longer lifetime a
    /// bot's `cache_ttl` asks for: an hour on Claude, which Anthropic bills
    /// at twice the input rate, or twelve hours on OpenAI, at 2.5 times.
    #[serde(skip_serializing_if = "is_zero")]
    pub cache_write_1h_tokens: u64,
    /// When the request was sent, in milliseconds since the Unix epoch, so
    /// a cache miss can be set against the time since the call before it.
    /// Set by the caller that knows it; zero when unknown.
    #[serde(skip_serializing_if = "is_zero")]
    pub sent_ms: u64,
    /// The billed attempts, when a provider-side fallback ran more than one
    /// model for the call, or the summarizer's model on a compaction call,
    /// so each can be priced at its model's rates. The totals above are
    /// their sum.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ModelTokens>,
    /// The model the provider named in its response, which can differ from
    /// the one requested (a dated snapshot, a reroute, a fallback), so the
    /// record shows what served the call. After a fallback it is the last
    /// attempt's; `models` names each. Empty when the provider named none.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub served_model: String,
    /// The model's context window in tokens, so a client can say how full
    /// the conversation is. Set by the turn that knows it; zero when unknown.
    #[serde(skip_serializing_if = "is_zero")]
    pub context_window: u64,
    /// What the call took from its send to the end of the model's answer,
    /// and to the start of its output, in milliseconds; and how long the
    /// daemon itself took before the send, since the turn's work resumed or
    /// the model's last answer in it, less the calls it ran and pacing.
    /// Set by the turn that times them; zero when untimed.
    #[serde(skip_serializing_if = "is_zero")]
    pub model_ms: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub first_token_ms: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub daemon_ms: u64,
    /// Of `daemon_ms`, from the last result of the round before landing
    /// to this call's start: steers taken, compaction checked, the
    /// context read. What these three leave of it ran from the model's
    /// last answer to its calls starting.
    #[serde(skip_serializing_if = "is_zero")]
    pub after_calls_ms: u64,
    /// Of `daemon_ms`, from this attempt's start to its request handed to
    /// the provider.
    #[serde(skip_serializing_if = "is_zero")]
    pub build_ms: u64,
    /// Of `daemon_ms`, from the request handed to the provider to its
    /// send, less pacing.
    #[serde(skip_serializing_if = "is_zero")]
    pub send_ms: u64,
    /// The instance the call went to, `NAME@ACCOUNT`, when its provider
    /// has several. Set by the turn that knows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance: Option<Box<str>>,
    /// The tier that served the call: the one the provider says (Claude's
    /// `usage.speed`, OpenAI's `service_tier`), which can be standard
    /// though a faster one was asked, else the one the call asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed: Option<Speed>,
    /// The call's tier by its input, as its bot's `long_context` puts it,
    /// for the model that served it: set where it is recorded. After a
    /// fallback or on a summary, each of `models` has its own.
    #[serde(skip_serializing_if = "ContextTier::is_standard")]
    pub tier: ContextTier,
}
impl Usage {
    /// The output of the attempt that answered, which `model_ms` times:
    /// the last of `models` after a fallback, else the whole call's.
    pub fn timed_output_tokens(&self) -> u64 {
        self.models
            .last()
            .map_or(self.output_tokens, |m| m.output_tokens)
    }
    /// What the next call reads before anything new: the input of the
    /// attempt that answered and what it wrote, not every billed attempt's.
    pub fn context_after(&self) -> u64 {
        match self.models.last() {
            Some(last) => last.input_tokens + last.output_tokens,
            None => self.input_tokens + self.output_tokens,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelTokens {
    pub model: String,
    /// The provider binding that ran it, when that may not be the turn's:
    /// set on summarizer calls, which can use another provider.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub cache_write_tokens: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub cache_write_1h_tokens: u64,
    /// This attempt's tier by its own input.
    #[serde(skip_serializing_if = "ContextTier::is_standard")]
    pub tier: ContextTier,
}
fn is_zero(n: &u64) -> bool {
    *n == 0
}
#[derive(Debug)]
pub struct Completion {
    pub items: Vec<Bytes>,
    pub calls: Vec<ToolCall>,
    pub usage: Option<Usage>,
    /// Replayed thinking blocks the provider dropped because the history
    /// before them changed. The runtime avoids this, so any is a bug.
    pub thinking_dropped: usize,
    /// Each model switch a fallback made, as (from, to): one a history from
    /// before the daemon retried on its own still holds, or the daemon's.
    pub fallbacks: Vec<(Option<String>, String)>,
    /// The provider paused a long run of its own tools (Anthropic's
    /// `pause_turn`): sending the history again, reply included, resumes it.
    pub paused: bool,
    /// The model's own output cap cut the reply short, as Pi's `length`
    /// stop: `items` hold what of it each provider takes back, and `calls`
    /// its calls, which never run. The error is the one the reply ends a
    /// call that cannot keep it (a summary) with, as [`cut_short`] makes
    /// it; its facts name what was left out of `items` to keep them
    /// sendable (see [`cut_facts`]).
    pub cut: Option<Error>,
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct ToolCall {
    pub name: String,
    pub call_id: String,
    /// A JSON object. A custom tool's call carries its free-form input as
    /// `{"input": ...}`, so every tool reads its arguments one way.
    pub arguments: String,
    /// A Responses custom tool's call (`custom_tool_call`), answered with a
    /// `custom_tool_call_output`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub custom: bool,
    /// The links its paths pass, as the daemon read them before the round
    /// judged it ([`crate::sandbox::learn`]); kept with a call that parks.
    #[serde(default, skip_serializing_if = "crate::sandbox::Links::unread")]
    pub links: crate::sandbox::Links,
}
pub type ItemStream = futures_util::stream::BoxStream<'static, std::io::Result<Bytes>>;
/// The conversation items of a request: pre-encoded, comma-separated items
/// of known total length, read as a stream so the body is never assembled in
/// memory. Each stream reads them from the start, so a signer that digests
/// the body can read it once before it is sent.
pub struct Items {
    /// Exact byte length every stream yields.
    pub bytes: usize,
    /// What the items weigh as input: their length, with pictures counted
    /// at their token cost rather than their size.
    pub weight: usize,
    open: Box<dyn Fn() -> ItemStream + Send + Sync>,
}
impl Items {
    pub fn new(bytes: usize, open: impl Fn() -> ItemStream + Send + Sync + 'static) -> Items {
        Items::weighing(bytes, bytes, open)
    }
    /// Items of `bytes` that weigh `weight`.
    pub fn weighing(
        bytes: usize,
        weight: usize,
        open: impl Fn() -> ItemStream + Send + Sync + 'static,
    ) -> Items {
        Items {
            bytes,
            weight,
            open: Box::new(open),
        }
    }
    pub fn empty() -> Items {
        Items::new(0, || stream::empty().boxed())
    }
    pub fn stream(&self) -> ItemStream {
        (self.open)()
    }
}
pub struct Request<'a> {
    pub model: &'a str,
    pub instructions: &'a str,
    pub reasoning: Option<&'a str>,
    /// The bot's tools, encoded for this family; `[]` when it has none.
    pub tools: &'a RawValue,
    /// Keep schemas needed to interpret history while disabling new calls.
    pub allow_tool_calls: bool,
    /// A JSON Schema the reply's text must follow, which the provider
    /// enforces as it writes: its structured output. Tool calls still go.
    pub output_schema: Option<&'a RawValue>,
    /// Offer the provider's web search beside `tools`, as it declares it.
    pub web_search: bool,
    /// The credit a refusal minted, sent with this retry of the refused
    /// request on another model. Bedrock takes none.
    pub fallback_credit: Option<&'a str>,
    /// Whether the items hold effort changes ([`Provider::effort_mark`]),
    /// which a Claude request opts into with a beta.
    pub effort_marks: bool,
    /// Groups calls that share a prefix for the Responses prompt cache. All
    /// bots share their leading instructions, so without a key their calls
    /// route by that prefix alone, pile onto the same cache machines and
    /// spill; the Messages API has no such field.
    pub cache_key: Option<&'a str>,
    pub items: Items,
    /// Which bot is asking, and where the items sit in its history, so a
    /// socket provider can send only what the server has not seen.
    pub chain: Option<Chain<'a>>,
    /// Who asks for the call, which decides what it does when its pool's
    /// ramp is full.
    pub asker: Asker<'a>,
    /// The turn's sticky-routing token, one slot per turn. The ChatGPT Codex
    /// endpoint returns it on a turn's first response and routes each later
    /// request carrying it to the server that holds the turn's cache; the
    /// token must not cross into another turn (openai/codex aa38089,
    /// core/src/client.rs). HTTP only.
    pub route: Option<&'a OnceLock<String>>,
    /// When the request was last sent, where its prompt cache's lifetime
    /// starts, for the call's usage record.
    pub sent: Option<&'a Sent>,
}

/// When a request was last sent: a socket continuation the server forgot is
/// sent again in full, and that send is the one that reads the cache and
/// is billed. And when the model began its output in answer to that send.
#[derive(Debug, Default)]
pub struct Sent {
    times: std::sync::Mutex<(Option<tokio::time::Instant>, Option<tokio::time::Instant>)>,
    /// Its own unless [`Sent::watched`] shares one.
    pub progress: Arc<Progress>,
}

/// How far the model is with a call in flight, for whoever watches it. Its
/// one writer sets it as the call streams, without locks or allocation.
#[derive(Debug, Default)]
pub struct Progress {
    /// When the model last showed progress, in epoch milliseconds: the
    /// call's send, then each piece of its output. 0 while none is in flight.
    at: AtomicU64,
    /// The [`Writing`] of the newest output, 0 before any.
    writing: AtomicU8,
    /// The bytes of text, thinking and tool arguments streamed since the send.
    bytes: AtomicU64,
}
impl Progress {
    fn sent(&self) {
        self.writing.store(0, Ordering::Relaxed);
        self.bytes.store(0, Ordering::Relaxed);
        self.touch();
    }
    fn touch(&self) {
        self.at.store(epoch_ms(), Ordering::Relaxed);
    }
    fn wrote(&self, frame: &Frame) {
        let (writing, bytes) = match frame {
            Frame::Delta(Delta::Text(_, text)) => (Some(Writing::Text), text.len()),
            Frame::Delta(Delta::Thinking(_, text)) => (Some(Writing::Thinking), text.len()),
            Frame::Output(writing, bytes) => (*writing, *bytes),
            Frame::Quiet => return,
        };
        if let Some(writing) = writing {
            self.writing.store(writing as u8, Ordering::Relaxed);
        }
        self.bytes.fetch_add(bytes as u64, Ordering::Relaxed);
    }
    fn writing(&self) -> Option<&'static str> {
        match self.writing.load(Ordering::Relaxed) {
            1 => Some("text"),
            2 => Some("thinking"),
            3 => Some("tool_call"),
            _ => None,
        }
    }
    /// The call in flight, as `bots` lists it: `silent_ms`, `written_bytes`,
    /// and `writing` once the model has begun. `None` while there is none.
    pub fn in_flight(&self) -> Option<Value> {
        let at = self.at.load(Ordering::Relaxed);
        if at == 0 {
            return None;
        }
        let mut call = json!({"silent_ms":epoch_ms().saturating_sub(at),
            "written_bytes":self.bytes.load(Ordering::Relaxed)});
        if let Some(writing) = self.writing() {
            call["writing"] = json!(writing);
        }
        Some(call)
    }
    /// The call in flight ended: what it was writing and how much it had
    /// written, for the record of one that did not complete. `None` when the
    /// model had not begun, or no call was in flight.
    pub fn end(&self) -> Option<Value> {
        let sent = self.at.swap(0, Ordering::Relaxed) != 0;
        let writing = self.writing().filter(|_| sent)?;
        Some(json!({"writing":writing,"written_bytes":self.bytes.load(Ordering::Relaxed)}))
    }
}

impl Sent {
    /// One whose send and output set `progress`.
    pub fn watched(progress: Arc<Progress>) -> Self {
        Self {
            progress,
            ..Self::default()
        }
    }
    fn mark(&self) {
        *self.times.lock().unwrap() = (Some(tokio::time::Instant::now()), None);
        self.progress.sent();
    }
    fn began(&self, at: Option<tokio::time::Instant>) {
        self.times.lock().unwrap().1 = at;
    }
    pub fn get(&self) -> Option<tokio::time::Instant> {
        self.times.lock().unwrap().0
    }
    /// What the model's answer to the last send took: in all, and until
    /// its output began, if it did.
    pub fn timing(&self) -> Option<(Duration, Option<Duration>)> {
        let (sent, began) = *self.times.lock().unwrap();
        let sent = sent?;
        Some((
            sent.elapsed(),
            began.map(|at| at.saturating_duration_since(sent)),
        ))
    }
}

fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// A request's place in its bot's history. `items` is the whole input; when
/// the server already holds the previous response, only `tail(n)`, the
/// items after the first `n` window ids, is sent instead.
pub struct Chain<'a> {
    pub bot: &'a str,
    /// Context bytes ahead of the window items (summary and notes), the
    /// elision floor the items are read under, and the window's node ids;
    /// `None` for a request that is not a window, such as a summary over a
    /// span.
    pub window: Option<(&'a [u8], i64, &'a [i64])>,
    pub tail: Box<dyn FnOnce(usize) -> Items + Send + 'a>,
}

/// Read a streamed body into `parser`, publishing each delta, until it ends.
/// `frames` counts the frames it held; while it named no content type
/// (`unnamed`) and held none, `preview` keeps its first bytes. `sent`
/// hears of each piece of the model's output.
#[allow(clippy::too_many_arguments)]
async fn read_body<F, Fut>(
    stream: impl Stream<Item = Result<Bytes>>,
    stall_timeout: Duration,
    parser: &mut Parser,
    delta: &mut F,
    unnamed: bool,
    frames: &mut usize,
    preview: &mut Vec<u8>,
    sent: Option<&Sent>,
) -> Result<()>
where
    F: FnMut(Delta) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let mut stream = std::pin::pin!(stream);
    let mut decoder = Decoder::default();
    // Only the model's output renews the stall deadline. The client's read
    // timeout restarts on any byte, so pings alone never trip it.
    let stall = tokio::time::sleep(stall_timeout);
    tokio::pin!(stall);
    // Events since the model's last output, which a stall names.
    let mut quiet = 0usize;
    loop {
        let chunk = tokio::select! {
            chunk = stream.next() => chunk,
            () = &mut stall => return Err(stalled(stall_timeout, quiet)),
        };
        let Some(chunk) = chunk else { break };
        let chunk = chunk?;
        if unnamed && *frames == 0 && preview.len() < 4096 {
            let room = 4096 - preview.len();
            preview.extend_from_slice(&chunk[..chunk.len().min(room)]);
        }
        let mut progressed = false;
        for byte in chunk {
            let Some(frame) = decoder.byte(byte)? else {
                continue;
            };
            if unnamed && *frames == 0 {
                // A completed frame rules out the no-frame diagnostic.
                // Release its bounded preview for the rest of the stream.
                *preview = Vec::new();
            }
            *frames += 1;
            if frame == b"[DONE]" {
                continue;
            }
            let frame = parser.frame(&frame)?;
            if let Some(sent) = sent {
                sent.progress.wrote(&frame);
            }
            match frame {
                Frame::Delta(part) => delta(part).await?,
                Frame::Output(..) => {}
                Frame::Quiet => {
                    quiet += 1;
                    continue;
                }
            }
            progressed = true;
        }
        // Renewed after publishing, so a slow consumer is not a stall.
        if progressed {
            quiet = 0;
            if let Some(sent) = sent {
                sent.progress.touch();
            }
            stall
                .as_mut()
                .reset(tokio::time::Instant::now() + stall_timeout);
        }
    }
    if !decoder.is_empty() {
        return fail("truncated_sse_frame");
    }
    Ok(())
}

/// A stream that sent none of the model's output for `bound`, and how many
/// other events it sent meanwhile, such as status or keepalives.
fn stalled(bound: Duration, events: usize) -> Error {
    let secs = bound.as_secs();
    Error::with(
        "provider_stream_stalled",
        match events {
            0 => format!("nothing came for {secs} s"),
            _ => format!("no model output for {secs} s (other events: {events})"),
        },
    )
}

enum Parser {
    Responses(Box<responses::State>),
    Anthropic(Box<anthropic::State>),
}
impl Parser {
    fn frame(&mut self, frame: &[u8]) -> Result<Frame> {
        match self {
            Parser::Responses(state) => state.frame(frame),
            Parser::Anthropic(state) => state.frame(frame),
        }
    }
    fn usage(&self) -> Option<Usage> {
        match self {
            Parser::Responses(state) => state.usage(),
            Parser::Anthropic(state) => state.usage(),
        }
    }
    fn first_output(&self) -> Option<tokio::time::Instant> {
        match self {
            Parser::Responses(state) => state.first_output(),
            Parser::Anthropic(state) => state.first_output(),
        }
    }
    fn finish(self) -> Result<Completion> {
        match self {
            Parser::Responses(state) => state.finish(),
            Parser::Anthropic(state) => state.finish(),
        }
    }
}

impl Provider {
    pub fn new(
        transport: Arc<Transport>,
        family: Family,
        base_url: &str,
        key: Option<String>,
    ) -> Result<Self> {
        let mut url = reqwest::Url::parse(base_url)
            .map_err(|_| Error::with("invalid_provider_url", "the base URL does not parse"))?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return fail_with(
                "invalid_provider_url",
                "the base URL is http or https, with no credentials, query or fragment",
            );
        }
        let route = match family {
            Family::Responses => "responses",
            Family::Anthropic => "messages",
        };
        url.set_path(&format!("{}/{route}", url.path().trim_end_matches('/')));
        let endpoint = aws::endpoint(&url);
        let bedrock = endpoint.is_some();
        let mantle = endpoint
            .as_ref()
            .is_some_and(|(_, service)| *service == "bedrock-mantle");
        let at = endpoint
            .as_ref()
            .map(|(region, service)| (region.as_str(), *service));
        let catalog: &'static [(&'static str, Tiers)] = match (family, at) {
            (Family::Anthropic, None) => &CLAUDE_API,
            (Family::Anthropic, Some(_)) => &[],
            (Family::Responses, None) => &OPENAI,
            (Family::Responses, Some(("us-east-1", "bedrock-mantle"))) => &BEDROCK_MANTLE_US_EAST_1,
            (Family::Responses, Some(_)) => &BEDROCK_PROFILES,
        };
        let encoding = Encoding::of(family, &url);
        Ok(Self {
            transport,
            pools: Arc::new(pace::Pools::default()),
            family,
            url,
            key,
            login: None,
            unkeyed: None,
            max_output_tokens: None,
            stall_timeout: STALL_TIMEOUT,
            cache_hour: false,
            cache_half_day: false,
            speed: None,
            catalog,
            sockets: None,
            aws: None,
            bedrock,
            mantle,
            listing: Arc::default(),
            name: None,
            speeds: None,
            cooling: Arc::default(),
            instances: None,
            at: 0,
            encoding,
        })
    }
    /// The name this provider is bound to, which the model paths a bot's
    /// `speeds` names start with.
    pub fn with_name(mut self, name: &str) -> Self {
        self.name = Some(name.into());
        self
    }
    /// Model pool levels behind this provider, for `stats`: each
    /// instance's, by name, when it has several.
    pub fn status(&self) -> serde_json::Value {
        self.instances_status().unwrap_or_else(|| self.own_status())
    }
    fn own_status(&self) -> serde_json::Value {
        let mut status = serde_json::json!({
            "pools": self.pools.status(),
        });
        if let Some(sockets) = &self.sockets {
            status["sockets"] = sockets.open().into();
        }
        status
    }

    /// Carry Responses calls over WebSocket, keeping one connection per bot
    /// so a call can continue from the bot's previous response.
    pub fn with_socket(mut self) -> Result<Self> {
        // Bedrock serves Responses over HTTP only.
        if self.family != Family::Responses || self.bedrock {
            return fail("invalid_provider_transport");
        }
        self.sockets = Some(Sockets::new()?);
        Ok(self)
    }

    /// The bot was deleted; close its connections.
    pub fn forget(&self, bot: &str) {
        for instance in self.each_instance() {
            if let Some(sockets) = &instance.sockets {
                sockets.forget(bot);
            }
        }
        self.forget_instance(bot);
    }

    /// The bot recorded the response it was just given as these node ids.
    /// Its next window can then continue from that response, on the
    /// instance whose connection holds it.
    pub fn recorded(&self, bot: &str, ids: &[i64]) {
        for instance in self.each_instance() {
            if let Some(sockets) = &instance.sockets {
                sockets.recorded(bot, ids);
            }
        }
    }
    /// Whether the endpoint takes OpenAI's custom tools, whose call is
    /// free-form text a grammar shapes: OpenAI's own API, on a key or the
    /// ChatGPT plan. Other Responses endpoints may serve OpenAI's models
    /// but refuse the tool for others (Grok on Bedrock, 2026-11-07), so
    /// there a grammar tool is a function taking its text.
    pub fn grammars(&self) -> bool {
        self.family == Family::Responses && self.url.host_str() == Some("api.openai.com")
    }
    pub fn family(&self) -> Family {
        self.family
    }
    /// The endpoint requests go to.
    pub fn url(&self) -> &reqwest::Url {
        &self.url
    }

    /// Planning estimate only: tokens do not bound encoded JSON bytes.
    /// An unset Responses cap is unknown, not an invented output limit.
    pub fn output_byte_estimate(&self, model: &str) -> Option<usize> {
        match self.family {
            Family::Responses => self.max_output_tokens,
            Family::Anthropic => Some(self.anthropic_max_tokens(model)),
        }
        .map(|tokens| (tokens as usize).saturating_mul(4))
    }
    /// Anthropic's `max_tokens`: `--max-output-tokens` when set, else the
    /// model's full output limit.
    fn anthropic_max_tokens(&self, model: &str) -> u32 {
        self.max_output_tokens
            .unwrap_or_else(|| anthropic_max_tokens(model))
    }
    /// How much longer this model's pool is closed by a rate limit, if it is.
    pub fn blocked_for(&self, model: &str) -> Option<std::time::Duration> {
        self.pools.get(&self.pool_key(model)).blocked_for()
    }
    /// A call to `model` stalled, counted in its pool's `stats`.
    pub fn stalled(&self, model: &str) {
        self.pools.get(&self.pool_key(model)).stalled();
    }

    /// The quota calls to `model` draw on: Claude's fast mode has a rate
    /// limit of its own, and OpenAI counts every tier against the model's.
    fn pool_key(&self, model: &str) -> String {
        let key = self.family.pool_key(model);
        match (self.family, self.speed_for(model)) {
            (Family::Anthropic, Some(speed)) => format!("{key} {}", speed.name()),
            _ => key,
        }
    }

    /// The rate-limit headers calls to `model` teach its pool.
    fn limits(&self, model: &str) -> pace::Limits {
        match (self.family, self.speed_for(model)) {
            (Family::Anthropic, Some(_)) => pace::Limits::AnthropicFast,
            (family, _) => family.into(),
        }
    }

    /// The tiers `model` serves here: the bot's `speeds` for its path when
    /// one matches, else what the provider's listing says of it, else the
    /// catalog's, else none.
    pub fn tiers(&self, model: &str) -> Tiers {
        if let (Some(name), Some(speeds)) = (&self.name, &self.speeds)
            && let Some(tiers) = speeds.get(&format!("{name}/{model}"))
        {
            return tiers;
        }
        if let Some(tiers) = self.listed_tiers(model) {
            return tiers;
        }
        (self.catalog.iter())
            .find(|(id, _)| *id == model)
            .map_or(Tiers::NONE, |(_, tiers)| *tiers)
    }

    /// Whether `model` here takes the persistent effort: on every instance,
    /// when there are several.
    pub fn takes_persistent(&self, model: &str) -> bool {
        match self.instances {
            Some(_) => {
                (self.bound_instances().into_iter()).all(|(_, one)| one.serves_persistent(model))
            }
            None => self.serves_persistent(model),
        }
    }

    fn serves_persistent(&self, model: &str) -> bool {
        self.family == Family::Responses && !self.bedrock && PERSISTENT_MODELS.contains(&model)
    }

    /// The models that take the persistent effort here, as the daemon
    /// announces them.
    pub fn persistent(&self) -> Vec<&'static str> {
        (PERSISTENT_MODELS.into_iter())
            .filter(|model| self.takes_persistent(model))
            .collect()
    }

    /// The effort levels `model` takes here: its family's, and persistent
    /// where it serves that.
    pub fn efforts(&self, model: &str) -> &'static [&'static str] {
        match self.takes_persistent(model) {
            true => PERSISTENT_EFFORTS,
            false => self.family.efforts(),
        }
    }

    /// Refuse a level `model` does not take here, naming the ones it does.
    pub fn check_effort(&self, model: &str, level: &str) -> Result<()> {
        Family::check_effort_in(self.efforts(model), level)
    }

    /// The models with their faster tiers, as the daemon announces them:
    /// the catalog's, with what the provider's listing says over them; a
    /// bot's `speeds` go over both.
    pub fn speeds(&self) -> Value {
        self.speeds_over(self.listed_speeds())
    }

    /// The catalog's models with `listed` tiers over them.
    fn speeds_over(&self, listed: impl IntoIterator<Item = (String, Tiers)>) -> Value {
        let mut speeds: serde_json::Map<String, Value> = (self.catalog.iter())
            .map(|(model, tiers)| ((*model).to_owned(), json!(tiers.names())))
            .collect();
        for (model, tiers) in listed {
            speeds.insert(model, json!(tiers.names()));
        }
        Value::Object(speeds)
    }

    /// The tier a call to `model` is sent at: the bot's speed where the
    /// model serves it; standard, which sends none, otherwise.
    pub fn speed_for(&self, model: &str) -> Option<Speed> {
        self.speed.filter(|speed| self.tiers(model).serves(*speed))
    }

    /// How much longer the tier a call to `model` would ask for cools down
    /// after capacity refused it, if it does: until then its calls go at
    /// standard.
    pub fn cooling(&self, model: &str) -> Option<Duration> {
        self.cooling.left(model, self.speed_for(model)?)
    }

    /// Capacity refused the tier a call to `model` asked for: it cools down
    /// for `named`, else for `ladder`'s delay at its refusals in a row, for
    /// every clone of this provider. How long, or none at standard.
    pub fn cool(
        &self,
        model: &str,
        named: Option<Duration>,
        ladder: impl FnOnce(u32) -> Duration,
    ) -> Option<Duration> {
        let speed = self.speed_for(model)?;
        Some(self.cooling.cool(model, speed, named, ladder))
    }

    /// The tier a call to `model` asked for served it: its ladder starts
    /// over.
    pub fn served_at_speed(&self, model: &str) {
        if let Some(speed) = self.speed_for(model) {
            self.cooling.served(model, speed);
        }
    }

    /// This provider at standard speed, for the calls a cooling tier's
    /// would have been; its pools and cooldowns are this one's.
    pub fn at_standard(&self) -> Self {
        self.clone().with_speed(None)
    }

    /// The value `speed` is sent as: Claude's `speed`, or OpenAI's
    /// `service_tier`, where fast is the priority tier, by the name every
    /// model that has one takes.
    fn tier(&self, speed: Speed) -> &'static str {
        match (self.family, speed) {
            (Family::Responses, Speed::Fast) => "priority",
            _ => speed.name(),
        }
    }

    /// A call refused for the tier it asked for, as the provider says when
    /// its 400 names the field or the value sent: a typed error naming the
    /// provider, model, region and speed, so the person can pick another.
    /// Never retried at standard and never run there in its place.
    fn speed_refused(&self, model: &str, asked: Speed, error: Error) -> Error {
        let Some(said) = error.detail.as_deref() else {
            return error;
        };
        if asked == Speed::Standard || error.code != "provider_http_400" {
            return error;
        }
        let tier = self.tier(asked);
        let lower = said.to_ascii_lowercase();
        let names = ["service_tier", "service tier", "speed"]
            .iter()
            .any(|field| lower.contains(field))
            || [format!("'{tier}'"), format!("\"{tier}\"")]
                .iter()
                .any(|value| lower.contains(value.as_str()));
        if !names {
            return error;
        }
        let provider = match &self.name {
            Some(name) => name.to_string(),
            None => self.url.host_str().unwrap_or_default().to_owned(),
        };
        let region = aws::endpoint(&self.url).map(|(region, _)| region);
        let at = region
            .as_deref()
            .map_or(String::new(), |region| format!(" in {region}"));
        let speed = asked.name();
        Error::with(
            "provider_speed_refused",
            format!("{provider} refused {speed} for {model}{at}: {said}"),
        )
        .facts(json!({"provider": provider, "model": model, "region": region, "speed": speed}))
    }

    /// Ask for `speed` on every call to a model that serves it; standard
    /// sends none.
    pub fn with_speed(mut self, speed: Option<Speed>) -> Self {
        self.speed = speed.filter(|speed| *speed != Speed::Standard);
        self
    }

    /// Bound generated tokens, reasoning included. Anthropic calls send it
    /// as `max_tokens` in place of the model's full output limit, and need room for a thinking
    /// budget of at least 1,024 tokens beside the answer. Bedrock deducts
    /// input plus this bound from quota when a call starts, so a bound near
    /// real output is throughput there.
    pub fn with_max_output_tokens(mut self, limit: u32) -> Result<Self> {
        let least = if self.family == Family::Anthropic {
            2048
        } else {
            1
        };
        if limit < least {
            return Err(Error::with(
                "invalid_output_token_limit",
                format!("the output token limit is at least {least} on this provider"),
            )
            .facts(json!({"least":least})));
        }
        self.max_output_tokens = Some(limit);
        Ok(self)
    }

    /// Send a ChatGPT plan login's current token on every request,
    /// refreshed when it nears expiry or the endpoint refuses it.
    pub fn with_login(mut self, login: Arc<login::Login>) -> Result<Self> {
        if self.family != Family::Responses {
            return fail("invalid_provider_account");
        }
        self.login = Some(login);
        self.catalog = &CHATGPT;
        Ok(self)
    }

    /// Fail every call with `error` before it is paced, admitted or its body
    /// read, as Codex fails a request whose key variable is unset: the key
    /// variable the spec names was not set when the daemon started. The
    /// daemon starts all the same, and its other providers serve.
    pub fn without_key(mut self, error: Error) -> Self {
        self.unkeyed = Some(Box::new(error));
        self
    }

    /// Refuses a call on a provider bound [`without_key`](Self::without_key).
    fn keyed(&self) -> Result<()> {
        match &self.unkeyed {
            Some(error) => Err((**error).clone()),
            None => Ok(()),
        }
    }

    /// Sign every request for this Bedrock endpoint with SigV4, in place of
    /// a key; the URL must be an https Bedrock host of the same region and
    /// service, since the signature and session token travel with it.
    pub fn with_aws(mut self, aws: Arc<aws::Aws>) -> Result<Self> {
        if aws::endpoint(&self.url) != Some((aws.region().to_owned(), aws.service()))
            || self.url.scheme() != "https"
            || self.key.is_some()
            || self.login.is_some()
        {
            return fail("invalid_provider_auth");
        }
        self.aws = Some(aws);
        Ok(self)
    }

    /// Bound the time an established stream may go without the model's
    /// output: more than zero, at most a day.
    pub fn with_stall_timeout(mut self, bound: Duration) -> Result<Self> {
        if bound.is_zero() || bound > Duration::from_secs(86_400) {
            return Err(Error::with(
                "invalid_stall_timeout",
                "stall_timeout is more than 0 and at most a day",
            ));
        }
        self.stall_timeout = bound;
        Ok(self)
    }

    /// Ask Anthropic to keep prompt caches for an hour: each write bills
    /// twice the input rate instead of 1.25 times, and lasts across a gap
    /// under an hour. The Responses family takes no lifetime.
    pub fn with_cache_hour(mut self, hour: bool) -> Self {
        self.cache_hour = hour && self.family == Family::Anthropic;
        self
    }

    /// Whether a call to `model` asks for the hour-long cache. Bedrock takes
    /// it from Claude 4.5 on and may refuse a request that asks older Claude
    /// for it (its prompt-caching guide, read 2026-10-28), so those calls keep
    /// five minutes whatever the bot's setting, including after a switch to
    /// such a model.
    fn cache_hour_for(&self, model: &str) -> bool {
        self.cache_hour && self.takes_cache_hour(model)
    }

    /// The bytes that put a cache breakpoint on a Claude block, with this
    /// call's lifetime; `None` for Responses, which caches any prefix.
    pub fn cache_mark(&self, model: &str) -> Option<Bytes> {
        (self.family == Family::Anthropic).then(|| {
            let cache = crate::codec::cache_control(self.cache_hour_for(model));
            format!(",\"cache_control\":{cache}").into()
        })
    }

    /// Whether a call to `model` here may ask for the hour-long cache at
    /// all, whatever a bot's setting.
    pub fn takes_cache_hour(&self, model: &str) -> bool {
        self.family == Family::Anthropic && !(self.bedrock && five_minute_cache(model))
    }

    /// Ask OpenAI to keep prompt caches for twelve hours: each write bills
    /// 2.5 times the input rate instead of 1.25 times, and lasts across a
    /// gap under twelve hours (its prompt caching guide, read 2026-11-22).
    /// Only OpenAI's own API offers it, on a key: Bedrock caches for thirty
    /// minutes only, and the ChatGPT plan is not documented to take it.
    pub fn with_cache_half_day(mut self, half_day: bool) -> Self {
        self.cache_half_day = half_day && self.takes_cache_half_day();
        self
    }

    /// Whether a call to `model` here takes a change of effort as an item
    /// in its history ([`Self::effort_mark`]), so a turn at another effort
    /// than the bot's keeps the request's own and its cache. Claude takes
    /// it on the models Anthropic lists (its effort guide, read
    /// 2026-12-23); OpenAI's API from GPT-6 on (its reasoning guide, read
    /// 2026-11-22). Bedrock is left out: Anthropic lists the beta there,
    /// but Mantle refuses a beta it does not take with a 400, and this one
    /// has not been tried there (docs/BEDROCK.md). Neither Bedrock's OpenAI
    /// models nor the ChatGPT plan are documented to take it.
    pub fn takes_effort_marks(&self, model: &str) -> bool {
        if self.bedrock {
            return false;
        }
        match self.family {
            Family::Anthropic => [
                "claude-fable-5-2",
                "claude-mythos-5-2",
                "claude-fable-5-1",
                "claude-mythos-5-1",
                "claude-opus-5-6",
                "claude-opus-5-5",
                "claude-opus-5",
                "claude-sonnet-5-6",
                "claude-sonnet-5-5",
                "claude-haiku-5-5",
            ]
            .iter()
            .any(|name| names(claude_model(model), name)),
            Family::Responses => self.login.is_none() && model.starts_with("gpt-6"),
        }
    }

    /// The item that sets the effort from where it sits in a history on:
    /// Claude's system message with its own output config, or OpenAI's
    /// configuration update. The request's own effort stays as it was.
    /// The most bytes an effort mark takes, at any level either family
    /// takes: what a window holds back for each one it may send.
    pub const EFFORT_MARK_MOST: usize = 66;

    pub fn effort_mark(&self, level: &str) -> Result<Bytes> {
        let item = match self.family {
            Family::Anthropic => {
                json!({"role":"system","content":[],"output_config":{"effort":level}})
            }
            Family::Responses => {
                json!({"type":"configuration_update","reasoning":{"effort":wire_effort(level)}})
            }
        };
        Ok(serde_json::to_vec(&item)?.into())
    }

    /// Whether this endpoint offers the twelve-hour cache at all.
    fn takes_cache_half_day(&self) -> bool {
        self.family == Family::Responses && !self.bedrock && self.login.is_none()
    }

    /// Whether a call to `model` asks for the twelve-hour cache: GPT-5.6
    /// and later take `prompt_cache_options`; earlier models refuse it and
    /// keep their own retention.
    fn cache_half_day_for(&self, model: &str) -> bool {
        self.cache_half_day && (model.starts_with("gpt-5.6") || model.starts_with("gpt-6"))
    }

    /// This provider with one bot's output bound, cache lifetime (an hour
    /// on Claude, twelve hours on OpenAI), speed and the tiers its `speeds`
    /// say models serve; borrowed, with no copy, when they are its own. The
    /// tiers count only with a speed.
    pub fn shaped(
        &self,
        max_output_tokens: Option<u32>,
        cache_hour: bool,
        cache_half_day: bool,
        speed: Option<Speed>,
        speeds: &Speeds,
    ) -> Result<std::borrow::Cow<'_, Self>> {
        let cache_hour = cache_hour && self.family == Family::Anthropic;
        let cache_half_day = cache_half_day && self.takes_cache_half_day();
        let speed = speed.filter(|speed| *speed != Speed::Standard);
        let speeds = (speed.is_some() && !speeds.is_empty()).then_some(speeds);
        if (max_output_tokens, cache_hour, cache_half_day, speed)
            == (
                self.max_output_tokens,
                self.cache_hour,
                self.cache_half_day,
                self.speed,
            )
            && speeds == self.speeds.as_ref()
        {
            return Ok(std::borrow::Cow::Borrowed(self));
        }
        let mut shaped = (self.clone().with_cache_hour(cache_hour))
            .with_cache_half_day(cache_half_day)
            .with_speed(speed);
        shaped.speeds = speeds.cloned();
        shaped.max_output_tokens = None;
        if let Some(limit) = max_output_tokens {
            shaped = shaped.with_max_output_tokens(limit)?;
        }
        Ok(std::borrow::Cow::Owned(shaped))
    }

    /// Everything before the history array, ending with `[`.
    fn prefix(&self, request: &Request<'_>) -> Result<Vec<u8>> {
        // Refused before the call on a route or model that does not serve
        // it, such as Bedrock's, rather than sent as an effort it refuses
        // or one it does not mean.
        if request.reasoning == Some(PERSISTENT) && !self.serves_persistent(request.model) {
            self.check_effort(request.model, PERSISTENT)?;
        }
        #[derive(Serialize)]
        struct Responses<'a> {
            model: &'a str,
            /// Absent over a socket, where the create event takes no `stream`.
            #[serde(skip_serializing_if = "Option::is_none")]
            stream: Option<bool>,
            store: bool,
            include: [&'static str; 1],
            #[serde(skip_serializing_if = "Option::is_none")]
            max_output_tokens: Option<u32>,
            tools: &'a RawValue,
            #[serde(skip_serializing_if = "Option::is_none")]
            tool_choice: Option<&'static str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            reasoning: Option<Value>,
            /// The reply's structured output, when the turn asks for one.
            #[serde(skip_serializing_if = "Option::is_none")]
            text: Option<Value>,
            #[serde(skip_serializing_if = "Option::is_none")]
            prompt_cache_key: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            prompt_cache_options: Option<Value>,
            #[serde(skip_serializing_if = "Option::is_none")]
            service_tier: Option<&'static str>,
        }
        #[derive(Serialize)]
        struct ToolChoice {
            r#type: &'static str,
        }
        #[derive(Serialize)]
        struct Anthropic<'a> {
            model: &'a str,
            max_tokens: u32,
            #[serde(skip_serializing_if = "Option::is_none")]
            system: Option<Value>,
            stream: bool,
            /// Automatic caching: the API places a breakpoint on the last
            /// cacheable block and moves it forward as the history grows.
            cache_control: Value,
            #[serde(skip_serializing_if = "Option::is_none")]
            tools: Option<&'a RawValue>,
            #[serde(skip_serializing_if = "Option::is_none")]
            tool_choice: Option<ToolChoice>,
            #[serde(skip_serializing_if = "Option::is_none")]
            thinking: Option<Value>,
            #[serde(skip_serializing_if = "Option::is_none")]
            output_config: Option<Value>,
            #[serde(skip_serializing_if = "Option::is_none")]
            fallback_credit_token: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            speed: Option<&'static str>,
        }
        let search = request
            .web_search
            .then(|| self.search(request.model).entry(self.family))
            .flatten();
        let max_tokens = self.anthropic_max_tokens(request.model);
        // Every marker takes the same lifetime, the pinned blocks' among
        // them: a longer one may not follow a shorter one.
        let cache = crate::codec::cache_control(self.cache_hour_for(request.model));
        // The ChatGPT plan takes function tools only grouped in a namespace
        // (OpenAI's preview limitations, read 2026-10-20); a call comes back
        // naming it, and its item is replayed as it came. Search is its own
        // namespace beside it.
        let joined;
        let tools = match (self.login.as_ref(), search) {
            (None, None) => request.tools,
            (login, search) => {
                let mut grouped = match login {
                    Some(_) if request.tools.get() != "[]" => format!(
                        r#"[{{"type":"namespace","name":"{PLAN_NAMESPACE}","description":"Tools","tools":{}}}]"#,
                        request.tools.get()
                    ),
                    _ => request.tools.get().to_owned(),
                };
                if let Some(entry) = search {
                    grouped.pop();
                    if grouped != "[" {
                        grouped.push(',');
                    }
                    grouped.push_str(entry);
                    grouped.push(']');
                }
                joined = RawValue::from_string(grouped)?;
                &*joined
            }
        };
        let disable_tools = !request.allow_tool_calls && tools.get() != "[]";
        let (mut bytes, field) = match self.family {
            Family::Responses => (
                serde_json::to_vec(&Responses {
                    model: request.model,
                    stream: self.sockets.is_none().then_some(true),
                    store: false,
                    // Request opaque reasoning for stateless continuation across endpoints.
                    include: ["reasoning.encrypted_content"],
                    // The ChatGPT plan refuses an output cap (OpenAI's
                    // preview limitations, read 2026-10-20).
                    max_output_tokens: self.max_output_tokens.filter(|_| self.login.is_none()),
                    tools,
                    tool_choice: disable_tools.then_some("none"),
                    reasoning: request
                        .reasoning
                        .map(|effort| json!({"effort":wire_effort(effort),"summary":"auto"})),
                    // Strict, as Codex sends a turn's output schema: the
                    // reply follows the schema exactly.
                    text: request.output_schema.map(|schema| {
                        json!({"format":{"type":"json_schema","name":"output",
                            "schema":schema,"strict":true}})
                    }),
                    prompt_cache_key: request.cache_key,
                    prompt_cache_options: self
                        .cache_half_day_for(request.model)
                        .then(|| json!({"ttl":"12h"})),
                    service_tier: self.speed_for(request.model).map(|speed| self.tier(speed)),
                })?,
                &b",\"input\":["[..],
            ),
            Family::Anthropic => (
                serde_json::to_vec(&Anthropic {
                    model: request.model,
                    max_tokens,
                    // An explicit breakpoint after the static prefix (tools
                    // and instructions) guarantees a read point for it.
                    system: (!request.instructions.is_empty()).then(|| {
                        json!([{"type":"text","text":request.instructions,
                            "cache_control":cache}])
                    }),
                    stream: true,
                    cache_control: cache.clone(),
                    tools: (tools.get() != "[]").then_some(tools),
                    tool_choice: disable_tools.then_some(ToolChoice { r#type: "none" }),
                    // Current Claude models take adaptive thinking with an
                    // effort level and reject budgets; Haiku 4.5 and older
                    // models still need an explicit budget.
                    thinking: request.reasoning.map(|level| {
                        if legacy_thinking(request.model) {
                            let budget = match level {
                                "low" => 2048,
                                "medium" => 8192,
                                _ => 16384,
                            }
                            .min(max_tokens - 1024);
                            json!({"type":"enabled","budget_tokens":budget,
                                "block_binding":{"prefix_mismatch_behavior":"drop_block"}})
                        } else {
                            json!({"type":"adaptive","display":"summarized",
                                "block_binding":{"prefix_mismatch_behavior":"drop_block"}})
                        }
                    }),
                    // Effort, where the model takes it, and the reply's
                    // structured output, when the turn asks for one.
                    output_config: {
                        let mut config = serde_json::Map::new();
                        if let Some(level) =
                            (request.reasoning).filter(|_| !legacy_thinking(request.model))
                        {
                            config.insert("effort".into(), json!(level));
                        }
                        if let Some(schema) = request.output_schema {
                            config.insert(
                                "format".into(),
                                json!({"type":"json_schema","schema":schema}),
                            );
                        }
                        (!config.is_empty()).then_some(Value::Object(config))
                    },
                    fallback_credit_token: request.fallback_credit.filter(|_| !self.bedrock),
                    speed: self.speed_for(request.model).map(|speed| self.tier(speed)),
                })?,
                &b",\"messages\":["[..],
            ),
        };
        bytes.pop(); // Replace the closing brace with the streamed array field.
        bytes.extend_from_slice(field);
        Ok(bytes)
    }

    /// The input's first item on Responses: the bot's instructions as a
    /// developer message, with the comma before the items that follow.
    /// OpenAI places the top-level `instructions` field after the input from
    /// GPT-6.2 on, outside every cached prefix, and says to send stable
    /// instructions as the first developer message instead (its latest-model
    /// guide, read 2026-11-22), as Codex does on its GPT-5.6 path. One
    /// convention for every Responses model and endpoint. A socket call that
    /// continues a response sends it no more: the server holds it.
    fn lead(&self, request: &Request<'_>) -> Result<Vec<u8>> {
        if self.family != Family::Responses || request.instructions.is_empty() {
            return Ok(Vec::new());
        }
        let mut lead = serde_json::to_vec(&json!({"role":"developer",
            "content":[{"type":"input_text","text":request.instructions}]}))?;
        if request.items.bytes > 0 {
            lead.push(b',');
        }
        Ok(lead)
    }

    /// Whether this endpoint's input limits count prompt-cache reads.
    /// Anthropic counts only uncached input and cache writes for its current
    /// models, and Bedrock leaves cache reads out of its input quota for
    /// both families (its prompt caching guide and OpenAI caching post, read
    /// 2026-11-22); OpenAI says cached input counts toward its limits.
    fn counts_cache_reads(&self) -> bool {
        self.family == Family::Responses && !self.bedrock
    }

    /// Content-Length avoids requiring provider support for chunked uploads;
    /// the items stream through without a whole-body copy.
    fn body(&self, prefix: Bytes, items: &Items) -> (reqwest::Body, usize) {
        let len = prefix.len() + items.bytes + 2;
        (reqwest::Body::wrap_stream(framed(prefix, items)), len)
    }

    /// The body to send, its length, and its encoding: compressed when the
    /// provider takes that and it is long enough to be worth it, else as
    /// [`Self::body`].
    async fn encoded_body(
        &self,
        prefix: Bytes,
        items: &Items,
    ) -> Result<(reqwest::Body, usize, Option<Encoding>)> {
        let raw = prefix.len() + items.bytes + 2;
        match self.encoding.filter(|_| raw >= COMPRESS_MIN_BYTES) {
            Some(encoding) => {
                let bytes = compressed(encoding, framed(prefix, items)).await?;
                let len = bytes.len();
                Ok((reqwest::Body::from(bytes), len, Some(encoding)))
            }
            None => {
                let (body, len) = self.body(prefix, items);
                Ok((body, len, None))
            }
        }
    }

    /// The input a request of `bytes` reserves beside `output`: about a
    /// token per four bytes, or for a provider that leaves cache reads out
    /// of its limits, the share of that its model's calls have been counting.
    fn input_estimate(&self, pace: &pace::Pace, bytes: usize, output: u64) -> u64 {
        let input = (bytes / 4) as u64;
        if self.counts_cache_reads() {
            input
        } else {
            pace.input_estimate(input, output)
        }
    }

    /// Version, betas, and key for an Anthropic request; `effort_marks` as
    /// the request's.
    fn anthropic_headers(
        &self,
        http: reqwest::RequestBuilder,
        key: Option<&String>,
        effort_marks: bool,
    ) -> reqwest::RequestBuilder {
        let betas = match self.bedrock {
            true => BEDROCK_BETAS,
            false => ANTHROPIC_BETAS,
        };
        let http = http.header("anthropic-version", "2023-06-01").header(
            "anthropic-beta",
            match effort_marks {
                true => format!("{betas},{EFFORT_BETA}"),
                false => betas.to_owned(),
            },
        );
        match key {
            // Runtime takes a Bedrock API key as a bearer token, as AWS
            // documents for its calls; Mantle takes Anthropic's header.
            Some(key) if matches!(aws::endpoint(&self.url), Some((_, "bedrock"))) => {
                http.bearer_auth(key)
            }
            Some(key) => http.header("x-api-key", key),
            None => http,
        }
    }

    pub async fn complete<F, Fut>(&self, request: Request<'_>, delta: F) -> Result<Completion>
    where
        F: FnMut(Delta) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        self.complete_accounted(request, delta, &mut Report::default())
            .await
    }

    /// Also return provider-reported usage when a stream or completion fails.
    /// Successful callers still commit usage with their accepted transcript.
    pub async fn complete_accounted<F, Fut>(
        &self,
        request: Request<'_>,
        delta: F,
        report: &mut Report,
    ) -> Result<Completion>
    where
        F: FnMut(Delta) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        *report = Report::default();
        let mut session = None;
        let model = request.model;
        let asked = self.speed_for(model).unwrap_or(Speed::Standard);
        let result = self
            .complete_inner(request, delta, report, &mut session)
            .await
            .map(|mut completion| {
                if let Some(usage) = &mut completion.usage {
                    usage.speed.get_or_insert(asked);
                }
                completion
            });
        if let Some(usage) = &mut report.usage {
            usage.speed.get_or_insert(asked);
        }
        let key = session
            .as_ref()
            .map(|s| s.token.as_str())
            .or(self.key.as_deref());
        result.map_err(|error| {
            let error = sanitize_error(self.speed_refused(model, asked, error), key);
            self.on_instance(error)
        })
    }

    /// Whether a refusal with `code` closes this provider's pool: one for
    /// its load, and with several instances an allowance spent too, so its
    /// bots move to another while it lasts.
    fn closes_pool(&self, code: &str) -> bool {
        match self.instances {
            Some(_) => closes(code),
            None => paced(code),
        }
    }

    /// A failure of a call to one of several instances names it: its
    /// detail leads with the instance, and a refusal that closed its pool
    /// is kept as why its bots move.
    fn on_instance(&self, mut error: Error) -> Error {
        let Some(name) = self.instance_name() else {
            return error;
        };
        if closes(&error.code) {
            self.closed_by(&error.code);
        }
        error.detail = Some(match error.detail.take() {
            Some(detail) => format!("{name}: {detail}"),
            None => name.to_owned(),
        });
        error
            .facts
            .get_or_insert_default()
            .insert("instance".into(), json!(name));
        error
    }

    async fn complete_inner<F, Fut>(
        &self,
        request: Request<'_>,
        mut delta: F,
        report: &mut Report,
        session: &mut Option<login::Session>,
    ) -> Result<Completion>
    where
        F: FnMut(Delta) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        // Pace first: the provider's allowance is the scarce resource. The
        // estimate is input bytes over four plus the output cap, or 512 when
        // none is configured; that is an estimate to reserve against, not a
        // ceiling on what the provider generates or bills, and the usage the
        // response reports corrects it.
        // A key variable the daemon started without, or keys the AWS CLI
        // cannot resolve, fail the turn here, before it reserves pace,
        // takes admission or reads the body.
        self.keyed()?;
        if let Some(aws) = &self.aws {
            aws.current().await?;
        }
        let pace = self.pools.get(&self.pool_key(request.model));
        let limits = self.limits(request.model);
        // A socket call that continues a response leaves the lead out, so
        // it travels apart there; over HTTP it is part of the prefix.
        let (prefix, lead) = {
            let (mut prefix, lead) = (self.prefix(&request)?, self.lead(&request)?);
            match &self.sockets {
                Some(_) => (Bytes::from(prefix), Bytes::from(lead)),
                None => {
                    prefix.extend_from_slice(&lead);
                    (Bytes::from(prefix), Bytes::new())
                }
            }
        };
        // Anthropic counts output as it is written, not the cap a request
        // asks for: reserve what this model's calls have been writing.
        // OpenAI counts the cap, so it is reserved whole.
        let output = match self.family {
            Family::Anthropic => pace.output_estimate(
                u64::from(self.max_output_tokens.unwrap_or(512)),
                u64::from(self.anthropic_max_tokens(request.model)),
            ),
            Family::Responses => u64::from(self.max_output_tokens.unwrap_or(512)),
        };
        let estimate = pace::Cost {
            input: self.input_estimate(
                &pace,
                prefix.len() + lead.len() + request.items.weight,
                output,
            ),
            output,
        };
        let waiter = match (request.asker, self.transport.wake.get()) {
            (Asker::Turn(bot, turn, tries), Some(wake)) => Some(pace::Waiter {
                bot: bot.to_owned(),
                turn,
                tries,
                wake: wake.clone(),
            }),
            _ => None,
        };
        let ask = match (request.asker, &waiter) {
            (_, Some(waiter)) => pace::Ask::Parks(waiter),
            (Asker::Beside, None) => pace::Ask::Defers,
            _ => pace::Ask::Waits,
        };
        let mut reservation = pace.acquire_asked(estimate, report, ask).await?;
        // Bound request startup until response headers arrive; release before
        // reading SSE so established streams are not capped at this limit.
        let admission = self.admit().await?;
        // Keys again after the waits, and before the body is hashed, so a
        // refusal costs no read of it.
        let signer = match &self.aws {
            Some(aws) => Some((aws, aws.current().await?)),
            None => None,
        };
        // Bedrock Runtime signs the body's digest, so its items are read once
        // to hash them and again as they stream; Mantle takes the body
        // unsigned over TLS and reads it once. Hashed under admission, which
        // already covers sending the body, so the extra read is bounded too.
        let payload = match &self.aws {
            Some(aws) if aws::signs_payload(aws) => {
                Some(aws::payload(framed(prefix.clone(), &request.items)).await?)
            }
            _ => None,
        };
        if let Some(sockets) = &self.sockets {
            // Read after pacing and admission, as on HTTP; only a new
            // connection sends it.
            if let Some(login) = &self.login {
                *session = Some(login.current(self.transport.lease().0).await?);
            }
            return self
                .complete_socket(
                    sockets,
                    request,
                    (prefix, lead),
                    delta,
                    report,
                    (&pace, reservation, estimate),
                    (admission, session.as_ref()),
                )
                .await;
        }
        let (cache_key, route, sent) = (request.cache_key, request.route, request.sent);
        let effort_marks = request.effort_marks;
        let (body, len, encoding) = self.encoded_body(prefix, &request.items).await?;
        // The lease lives until this function returns, stream included.
        let (client, _lease) = self.transport.lease();
        // A token can expire while pacing or waiting for admission. Read it
        // only now, before building the headers that will carry it.
        if let Some(login) = &self.login {
            *session = Some(login.current(client).await?);
        }
        let key = session.as_ref().map(|s| &s.token).or(self.key.as_ref());
        let mut http = client
            .post(self.url.clone())
            .header("content-type", "application/json")
            .header("content-length", len)
            .header("accept", "text/event-stream")
            .body(body);
        if let Some(encoding) = encoding {
            http = http.header("content-encoding", encoding.name());
        }
        http = match (self.family, key) {
            (Family::Responses, Some(key)) => http.bearer_auth(key),
            (Family::Anthropic, key) => self.anthropic_headers(http, key, effort_marks),
            (Family::Responses, None) => http,
        };
        // The ChatGPT Codex endpoint takes cache affinity from this header, not
        // from prompt_cache_key (openai/codex 53446f9, core/src/client.rs).
        if let (Family::Responses, Some(key)) = (self.family, cache_key) {
            http = http.header("session-id", key);
        }
        if let (Family::Responses, Some(state)) = (self.family, route.and_then(OnceLock::get)) {
            http = http.header(TURN_STATE, state);
        }
        // Signed last, at send time: the signature covers the moment it is made.
        let signed_at = std::time::SystemTime::now();
        if let Some((aws, keys)) = &signer {
            let payload = payload.as_deref().unwrap_or(aws::UNSIGNED_PAYLOAD);
            for (name, value) in aws.sign(keys, "POST", &self.url, signed_at, payload) {
                http = http.header(name, value);
            }
        }
        reservation.dispatch();
        report.dispatched = true;
        if let Some(sent) = sent {
            sent.mark();
        }
        let response = match http.send().await {
            Ok(response) => response,
            Err(error) => {
                reservation.settle(0);
                return Err(connection_error(error));
            }
        };
        drop(admission);
        // The provider's name for this request, which its support asks
        // for: kept with any failure it ends in.
        let request_id = request_id(response.headers());
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let headers = response.headers().clone();
            let body = error_body(response).await.unwrap_or_default();
            if status == 401
                && let (Some(login), Some(session)) = (&self.login, session.as_ref())
            {
                reservation.settle(0);
                let refused = login_refused(client, login, session, body.detail).await?;
                return Err(with_request(refused, request_id.as_ref()));
            }
            // Expired or replaced AWS keys are re-resolved once, as a login is.
            if matches!(status, 401 | 403)
                && let Some((aws, keys)) = &signer
                && aws.reload(keys).await?
            {
                reservation.settle(0);
                return Err(with_request(
                    Error::with(
                        "provider_login_refreshed",
                        body.detail.unwrap_or_else(|| format!("HTTP {status}")),
                    ),
                    request_id.as_ref(),
                ));
            }
            // A signature refused for its time is made again on the retry,
            // as AWS's SDKs retry their clock-skew codes.
            if matches!(status, 401 | 403)
                && signer.is_some()
                && aws::clock_skewed(&headers, signed_at)
            {
                reservation.settle(0);
                return Err(with_request(
                    Error::with(
                        "provider_signature_expired",
                        body.detail.unwrap_or_else(|| format!("HTTP {status}")),
                    ),
                    request_id.as_ref(),
                ));
            }
            let quota = status == 429 && body.quota;
            if !quota {
                reservation.learn(&headers, limits);
            }
            // A spent allowance closes the pool only where another
            // instance can take its bots meanwhile.
            if status == 429 && body.ramp {
                pace.ramp_limited(retry_after(&headers));
            } else if matches!(status, 429 | 529) && (!quota || self.instances.is_some()) {
                refused(&pace, status != 429, retry_after(&headers));
            }
            reservation.settle(0);
            // A policy that declined the request before any output is a
            // refusal over HTTP as inside a stream (Codex reads
            // `content_policy_violation` from a 400 as from a stream).
            if status == 400
                && let Some(category) = body.policy
            {
                let refusal = policy_refusal(category, body.detail, false, 0);
                return Err(with_request(waits(refusal, &headers), request_id.as_ref()));
            }
            let code = if quota {
                "provider_quota_exhausted".to_owned()
            } else if status == 413 || (status == 400 && body.context_full) {
                CONTEXT_FULL.to_owned()
            } else if self.family == Family::Responses && matches!(status, 400 | 422) && body.effort
            {
                "provider_effort_refused".to_owned()
            } else {
                format!("provider_http_{status}")
            };
            return Err(with_request(
                waits(
                    Error {
                        code,
                        detail: body.detail,
                        facts: None,
                    },
                    &headers,
                ),
                request_id.as_ref(),
            ));
        }
        reservation.learn(response.headers(), limits);
        if self.family == Family::Responses
            && let Some(route) = route
            && let Some(state) = response.headers().get(TURN_STATE)
            && let Ok(state) = state.to_str()
        {
            // The first token of the turn holds; a later one is ignored.
            let _ = route.set(state.to_owned());
        }
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        // The ChatGPT Codex endpoint streams without naming a content type, so
        // only a named non-stream type is refused; an unnamed body is decoded
        // and fails as a truncated or incomplete stream if it is not one.
        if let Some(content_type) = content_type
            .as_deref()
            .filter(|v| v.split(';').next() != Some("text/event-stream"))
        {
            // Name what came instead, and the message it carried when the
            // body is a short error, so a gateway's refusal is diagnosable.
            let body = error_body(response).await.and_then(|body| body.detail);
            let detail = [
                Some(format!("HTTP {status}, content-type {content_type}")),
                body,
            ];
            return Err(with_request(
                Error::with(
                    "provider_expected_sse",
                    detail.into_iter().flatten().collect::<Vec<_>>().join(": "),
                ),
                request_id.as_ref(),
            ));
        }
        let mut parser = match self.family {
            Family::Responses => Parser::Responses(Box::default()),
            Family::Anthropic => Parser::Anthropic(Box::new(anthropic::State::new(
                self.cache_hour_for(request.model),
            ))),
        };
        let unnamed = content_type.is_none();
        let mut frames = 0usize;
        let mut preview = Vec::new();
        // A read that waited out its bound is a stall like any other.
        let body = response.bytes_stream().map(|chunk| {
            chunk.map_err(|error| match error.is_timeout() {
                true => stalled(IDLE_READ, 0),
                false => Error::new("provider_stream_failed"),
            })
        });
        let result = read_body(
            body,
            self.stall_timeout,
            &mut parser,
            &mut delta,
            unnamed,
            &mut frames,
            &mut preview,
            sent,
        )
        .await;
        // A success that named no content type and carried no SSE frame was
        // not a stream: say so, with the short message it held, instead of
        // reporting a truncated or incomplete stream.
        let no_stream = unnamed
            && frames == 0
            && match &result {
                Ok(()) => true,
                Err(error) => {
                    error.code == "truncated_sse_frame" && !looks_like_sse_prefix(&preview)
                }
            };
        let result = if no_stream {
            let detail = parse_error_body(&preview, false).and_then(|body| body.detail);
            Err(Error::with(
                "provider_expected_sse",
                [Some(format!("HTTP {status}, no content-type")), detail]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(": "),
            ))
        } else {
            result
        };
        report.usage = parser.usage();
        if let Some(sent) = sent {
            sent.began(parser.first_output());
        }
        reservation.settle_usage(report.usage.as_ref(), estimate, self.counts_cache_reads());
        // A refusal inside the stream tells the pool what the same refusal
        // before it would.
        if let Err(error) = &result
            && self.closes_pool(&error.code)
        {
            refused(
                &pace,
                overload(&error.code),
                error.detail.as_deref().and_then(pace::named_delay),
            );
        }
        result.map_err(|error| with_request(error, request_id.as_ref()))?;
        // Only a completed stream ends a refusal streak: a 200 can still end
        // in an in-stream rate limit.
        parser
            .finish()
            .inspect(|_| pace.accepted())
            .inspect_err(|error| {
                if self.closes_pool(&error.code) {
                    refused(
                        &pace,
                        overload(&error.code),
                        error.detail.as_deref().and_then(pace::named_delay),
                    );
                }
            })
            .map_err(|error| with_request(error, request_id.as_ref()))
    }
}

impl Provider {
    /// A startup permit: held until the provider answers, so at most
    /// `--max-connecting` requests await their first response at once.
    async fn admit(&self) -> Result<tokio::sync::SemaphorePermit<'_>> {
        tokio::time::timeout(Duration::from_secs(60), self.transport.starting.acquire())
            .await
            .map_err(|_| Error::new("provider_admission_timeout"))?
            .map_err(|_| Error::new("provider_admission_closed"))
    }

    /// One call over the bot's socket. A continuation that the server no
    /// longer holds is sent again in full on the same connection; everything
    /// else fails as the HTTP path would.
    #[allow(clippy::too_many_arguments)]
    async fn complete_socket<F, Fut>(
        &self,
        sockets: &Sockets,
        request: Request<'_>,
        (prefix, lead): (Bytes, Bytes),
        mut delta: F,
        report: &mut Report,
        (pace, mut reservation, estimate): (&pace::Pace, pace::Reservation<'_>, pace::Cost),
        (admission, login): (tokio::sync::SemaphorePermit<'_>, Option<&login::Session>),
    ) -> Result<Completion>
    where
        F: FnMut(Delta) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let limits = self.limits(request.model);
        let Request {
            items,
            chain,
            cache_key,
            sent,
            ..
        } = request;
        let (bot, window, tail) = match chain {
            Some(Chain { bot, window, tail }) => (Some(bot), window, Some(tail)),
            None => (None, None, None),
        };
        let key = window.map_or_else(
            || socket::key(&prefix, &lead, &[], 0),
            |(head, elided, _)| socket::key(&prefix, &lead, head, elided),
        );
        let ids = window.map(|(_, _, ids)| ids);
        // A connection opened under an older login would present its token
        // until it closes; open a new one instead, as Codex does.
        let auth = login.map_or(0, |s| {
            use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
            BuildHasherDefault::<DefaultHasher>::default().hash_one(&s.token)
        });
        let reused = bot
            .and_then(|bot| sockets.take(bot))
            .filter(|session| session.auth == auth);
        let mut session = match reused {
            Some(session) => session,
            None => {
                let mut headers = Vec::with_capacity(3);
                let key = login.map(|s| &s.token).or(self.key.as_ref());
                let bearer = key.map(|key| format!("Bearer {key}"));
                if let Some(bearer) = &bearer {
                    headers.push(("authorization", bearer.as_str()));
                }
                // Cache affinity, as on HTTP; the connection is the bot's own.
                if let Some(key) = cache_key {
                    headers.push(("session-id", key));
                }
                match sockets.connect(&self.url, &headers).await {
                    // The upgrade's headers predate this call, so they
                    // teach the pool without settling its reservation.
                    Ok((mut session, response)) => {
                        pace.seed(&response, limits);
                        session.auth = auth;
                        session
                    }
                    // A connection that never opened sent no request, and the
                    // reservation is refunded as it drops. A refused upgrade
                    // reached the provider: charge it nothing, but learn from
                    // its headers and honor a rate limit, as on HTTP.
                    Err(failure) => {
                        if failure.refused {
                            reservation.dispatch();
                            report.dispatched = true;
                            if let Some(sent) = sent {
                                sent.mark();
                            }
                            if let Some(headers) = &failure.headers {
                                reservation.learn(headers, limits);
                            }
                            limit(pace, &failure, self.closes_pool(&failure.error.code));
                            reservation.settle(0);
                        }
                        if failure.status == Some(401)
                            && let (Some(login), Some(session)) = (&self.login, login)
                        {
                            let client = self.transport.lease().0;
                            return Err(login_refused(
                                client,
                                login,
                                session,
                                failure.error.detail,
                            )
                            .await?);
                        }
                        return Err(failure.error);
                    }
                }
            }
        };
        let mut admission = Some(admission);
        let mut plan = session.plan(key, ids);
        let (mut items, mut tail) = (Some(items), tail);
        let mut parser = responses::State::default();
        let outcome = loop {
            let input = match (&plan.previous, tail.take()) {
                (Some(_), Some(tail)) => tail(plan.skip),
                _ => items.take().expect("the full input is sent at most once"),
            };
            // Each send holds its own undispatched reservation, refunded if
            // the input cannot be assembled.
            let text = create(&prefix, &lead, plan.previous.as_deref(), input).await?;
            reservation.dispatch();
            report.dispatched = true;
            if let Some(sent) = sent {
                sent.mark();
            }
            match session
                .exchange(
                    text,
                    &mut parser,
                    &mut delta,
                    self.stall_timeout,
                    &mut admission,
                    sent,
                )
                .await
            {
                Err(failure)
                    if failure.error.code == "provider_previous_response_not_found"
                        && plan.previous.is_some()
                        && items.is_some() =>
                {
                    plan = socket::Plan {
                        previous: None,
                        skip: 0,
                    };
                    session.completed(None, key, ids);
                    parser = responses::State::default();
                    // The refused continuation ran no inference, but it was
                    // a request, so the full send is paced as another. It
                    // awaits a first event under a fresh startup permit.
                    reservation.settle(0);
                    let paced = report.paced_ms;
                    reservation = pace.acquire_reported(estimate, report).await?;
                    report.paced_ms += paced;
                    admission = Some(self.admit().await?);
                }
                outcome => break outcome,
            }
        };
        report.usage = parser.usage();
        if let Some(sent) = sent {
            sent.began(parser.first_output());
        }
        let mut keep = bot.is_some();
        let completed = match outcome {
            Ok(()) => {
                session.completed(parser.id(), key, ids);
                reservation.settle_usage(
                    report.usage.as_ref(),
                    estimate,
                    self.counts_cache_reads(),
                );
                parser.finish().inspect(|_| pace.accepted())
            }
            Err(failure) => {
                if let Some(headers) = failure.headers.as_deref() {
                    reservation.learn(headers, limits);
                }
                limit(pace, &failure, self.closes_pool(&failure.error.code));
                session.failed(&failure);
                keep &= !failure.dead;
                // A refusal ran no inference; anything else may have.
                if failure.refused && report.usage.is_none() {
                    reservation.settle(0);
                } else {
                    reservation.settle_usage(
                        report.usage.as_ref(),
                        estimate,
                        self.counts_cache_reads(),
                    );
                }
                match (failure.status, &self.login, login) {
                    // The connection presents the refused login; a retry
                    // opens another with the login as re-read.
                    (Some(401), Some(refused), Some(login)) => {
                        keep = false;
                        let client = self.transport.lease().0;
                        Err(login_refused(client, refused, login, failure.error.detail).await?)
                    }
                    _ => Err(failure.error),
                }
            }
        };
        if let Some(bot) = bot.filter(|_| keep) {
            sockets.put(bot, session);
        }
        completed
    }
}

/// A login the endpoint refused with a 401: retryable once another token
/// is held (refreshed, or signed in again), else final and names the file.
async fn login_refused(
    client: &reqwest::Client,
    login: &login::Login,
    session: &login::Session,
    detail: Option<String>,
) -> Result<Error> {
    let refused = detail.unwrap_or_else(|| "HTTP 401".to_owned());
    Ok(match login.reload(client, session).await? {
        true => Error::with("provider_login_refreshed", refused),
        false => Error::with(
            "provider_login_rejected",
            format!(
                "{refused}; {} holds the refused token, run agent login chatgpt to sign in again",
                login.path().display()
            ),
        ),
    })
}

/// A refusal that closes the pool it was refused from where the provider
/// has several instances: one for its load, or for an allowance spent.
pub fn closes(code: &str) -> bool {
    paced(code) || code == "provider_quota_exhausted"
}

/// A refusal for the provider's load, which holds its whole pool.
pub fn paced(code: &str) -> bool {
    matches!(
        code,
        "provider_rate_limited" | "provider_overloaded" | "provider_http_429" | "provider_http_529"
    )
}

/// A refusal with the wait its response asks for, as the fact
/// `retry_after_ms`, so a retry of a server error can honour it as the
/// providers' SDKs do.
/// Facts the error already carries are kept.
pub(crate) fn waits(mut error: Error, headers: &reqwest::header::HeaderMap) -> Error {
    if let Some(after) = retry_after(headers) {
        error
            .facts
            .get_or_insert_default()
            .insert("retry_after_ms".into(), json!(after.as_millis() as u64));
    }
    error
}

/// The id a provider gives the request in its response's headers:
/// Anthropic's `request-id`, OpenAI's `x-request-id`, Bedrock's
/// `x-amzn-requestid`. Its value shares the response's buffer, so keeping
/// it costs no copy until a failure names it.
fn request_id(headers: &reqwest::header::HeaderMap) -> Option<reqwest::header::HeaderValue> {
    ["request-id", "x-request-id", "x-amzn-requestid"]
        .into_iter()
        .find_map(|name| headers.get(name))
        .cloned()
}

/// `error` with the provider's id for the request that ended in it, as
/// Codex keeps `upstream_request_id`: the fact a support case asks for.
/// Not `request_id`, which is a client's key for its submission.
fn with_request(mut error: Error, id: Option<&reqwest::header::HeaderValue>) -> Error {
    if let Some(id) = id.and_then(|id| id.to_str().ok()) {
        error
            .facts
            .get_or_insert_default()
            .insert("provider_request_id".into(), json!(id));
    }
    error
}

/// Whether a paced refusal is an overload rather than a rate limit.
pub fn overload(code: &str) -> bool {
    matches!(code, "provider_overloaded" | "provider_http_529")
}

/// Tell the model's pool a call was refused: an overload, which closes it
/// only when it names a delay or overloads cluster, or a rate limit.
fn refused(pace: &pace::Pace, overload: bool, after: Option<Duration>) {
    if overload {
        pace.overloaded(after);
    } else {
        pace.limited(after);
    }
}

/// How long a response asks to be left alone: `retry-after-ms`, which
/// OpenAI and Anthropic send beside `retry-after` and both SDKs read first,
/// else `retry-after` in seconds.
pub fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let number = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<f64>().ok())
    };
    // A number no `Duration` holds (negative, not finite) names no delay,
    // and the other header is read; one past the longest is the longest.
    let delay = |seconds: f64| {
        let delay = Duration::try_from_secs_f64(seconds).ok()?;
        Some(delay.min(pace::LONGEST_DELAY))
    };
    number("retry-after-ms")
        .and_then(|ms| delay(ms / 1000.0))
        .or_else(|| number("retry-after").and_then(delay))
}

/// Tell the model's pool of a refusal a socket reported: a 429 or 529
/// status with its `retry-after`, as on HTTP, or an in-stream refusal that
/// `closes` it (`Provider::closes_pool`) with the delay it names.
fn limit(pace: &pace::Pace, failure: &socket::Failure, closes: bool) {
    if matches!(failure.status, Some(429 | 529)) || closes {
        let after = failure
            .headers
            .as_deref()
            .and_then(retry_after)
            .or_else(|| failure.error.detail.as_deref().and_then(pace::named_delay));
        let overload = failure.status == Some(529)
            || (failure.status != Some(429) && overload(&failure.error.code));
        refused(pace, overload, after);
    }
}

/// A request body as it is sent: the prefix, the items and the close. Empty
/// chunks (an empty context prefix, a batch of thinking-only items) are
/// dropped: each would be an empty HTTP/2 DATA frame, which Bedrock answers
/// with GOAWAY FRAME_SIZE_ERROR.
fn framed(
    prefix: Bytes,
    items: &Items,
) -> impl Stream<Item = std::io::Result<Bytes>> + Send + 'static {
    stream::iter([Ok(prefix)])
        .chain(items.stream())
        .chain(stream::iter([Ok(Bytes::from_static(b"]}"))]))
        .filter(|chunk| std::future::ready(!matches!(chunk, Ok(bytes) if bytes.is_empty())))
}

/// Writes each chunk as it comes into `encoder`.
fn feed(
    encoder: &mut impl std::io::Write,
    chunks: &mut tokio::sync::mpsc::Receiver<Bytes>,
) -> std::io::Result<()> {
    while let Some(chunk) = chunks.blocking_recv() {
        encoder.write_all(&chunk)?;
    }
    Ok(())
}

/// `body` compressed with `encoding` on the blocking pool, so the
/// runtime's thread never waits on it.
async fn compressed(
    encoding: Encoding,
    body: impl Stream<Item = std::io::Result<Bytes>>,
) -> Result<Vec<u8>> {
    let failed = |e: std::io::Error| Error::with("provider_compress_failed", e.to_string());
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Bytes>(8);
    let work = tokio::task::spawn_blocking(move || match encoding {
        Encoding::Zstd => {
            let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), COMPRESS_LEVEL)?;
            feed(&mut encoder, &mut rx).and_then(|()| encoder.finish())
        }
        Encoding::Gzip => {
            let level = flate2::Compression::new(COMPRESS_LEVEL as u32);
            let mut encoder = flate2::write::GzEncoder::new(Vec::new(), level);
            feed(&mut encoder, &mut rx).and_then(|()| encoder.finish())
        }
    });
    let mut body = std::pin::pin!(body);
    while let Some(chunk) = body.next().await {
        // A send fails only when the work failed: its error says why.
        if tx.send(chunk.map_err(failed)?).await.is_err() {
            break;
        }
    }
    drop(tx);
    work.await
        .map_err(|e| Error::with("provider_compress_failed", e.to_string()))?
        .map_err(failed)
}

/// A `response.create` event: the request fields, the continuation if any,
/// and the input: the lead, unless the call continues a response that
/// already holds it, then the items. A socket message is whole, so the
/// input is assembled here.
async fn create(
    prefix: &[u8],
    lead: &[u8],
    previous: Option<&str>,
    items: Items,
) -> Result<String> {
    let mut text = Vec::with_capacity(prefix.len() + lead.len() + items.bytes + 96);
    text.extend_from_slice(br#"{"type":"response.create","#);
    if let Some(previous) = previous {
        text.extend_from_slice(br#""previous_response_id":"#);
        serde_json::to_writer(&mut text, previous)?;
        text.push(b',');
    }
    text.extend_from_slice(&prefix[1..]);
    if previous.is_none() {
        text.extend_from_slice(lead);
    }
    let mut stream = items.stream();
    while let Some(chunk) = stream.next().await {
        text.extend_from_slice(&chunk.map_err(|error| Error::new(&error.to_string()))?);
    }
    text.extend_from_slice(b"]}");
    String::from_utf8(text).map_err(|_| Error::new("invalid_item_encoding"))
}

pub(crate) use agent_client::models::claude_model;

/// Values a person set by model path, `PROVIDER/MODEL` with `*` and `?`
/// wildcards: the most specific pattern a path matches wins. An exact path
/// beats every wildcard (a `*` can match nothing, so `a/*b` counts as many
/// literal characters as `a/b`), then the one with the most characters
/// that are not wildcards, then the first by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ByModel<T>(Arc<[(String, T)]>);

impl<T> Default for ByModel<T> {
    fn default() -> Self {
        Self(Arc::from([]))
    }
}

/// Context windows by model path, as OpenCode sets a model's
/// `limit.context` and Codex its `model_context_window`: for a model a
/// provider does not list, or lists wrong, or to hold a bot under its
/// model's full window. A bot's `context_windows` setting, which its
/// client sends from the person's `[context_windows]`.
pub type Windows = ByModel<u64>;

/// The tiers faster than standard models serve by model path, as a custom
/// Codex catalog lists a model's service tiers: for a model the built-in
/// catalog does not name, or to take a tier from one that does. A bot's
/// `speeds` setting, which its client sends from the person's `[speeds]`.
pub type Speeds = ByModel<Tiers>;

/// The input tokens past which each model's provider prices a whole request
/// at its long-context rates, by model path: GPT-5.4 and later past 272,000
/// on OpenAI and Bedrock, Claude Haiku 5.5 past 100,000. A call whose input,
/// cache reads and writes included, is past its model's is filed under
/// [`ContextTier::Long`], so a client prices it apart, as Pi's model cost
/// tiers do (`inputTokensAbove`). A bot's `long_context` setting, which its
/// client sends from the person's price sheet.
pub type LongContext = ByModel<Above>;

/// A [`LongContext`] threshold, in input tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Above(pub u64);

/// The model a request a safety classifier declined goes to, by the
/// declined model's path, for a bot that names none of its own: a person's
/// `[fallbacks]`, read by the daemon as it starts and again with its
/// providers when their config file changes, so an entry reaches every bot,
/// also one made before it, from its next turn.
pub type Fallbacks = ByModel<String>;

/// The least window a pattern may set: the least compaction threshold.
pub const MIN_WINDOW: u64 = 1024;

/// Whether `pattern` names model paths: `PROVIDER/MODEL`, with no spaces.
fn names_paths(pattern: &str) -> bool {
    pattern.contains('/') && !pattern.chars().any(char::is_whitespace)
}

impl<T> ByModel<T> {
    /// `set` most specific first.
    fn ranked(mut set: Vec<(String, T)>) -> Self {
        let wild = |c: char| matches!(c, '*' | '?');
        let rank = |pattern: &str| {
            let literal = pattern.chars().filter(|c| !wild(*c)).count();
            (pattern.chars().any(wild), std::cmp::Reverse(literal))
        };
        set.sort_by(|(a, _), (b, _)| rank(a).cmp(&rank(b)).then_with(|| a.cmp(b)));
        Self(set.into())
    }
    /// `PATTERN=VALUE` specs for `flag`, each pattern once, `value`
    /// reading each value; `shape` says what the flag takes.
    fn parse_with<'a>(
        specs: impl IntoIterator<Item = &'a str>,
        flag: &str,
        shape: &str,
        value: impl Fn(&str) -> Option<T>,
    ) -> Result<Self> {
        let mut set: Vec<(String, T)> = Vec::new();
        for spec in specs {
            let parsed = spec.rsplit_once('=').and_then(|(pattern, given)| {
                let given = value(given)?;
                names_paths(pattern).then(|| (pattern.to_owned(), given))
            });
            let Some((pattern, given)) = parsed else {
                return fail_with("usage", format!("{flag} takes {shape}, not {spec}"));
            };
            if set.iter().any(|(named, _)| *named == pattern) {
                return fail_with("usage", format!("{flag} {pattern} is given twice"));
            }
            set.push((pattern, given));
        }
        Ok(Self::ranked(set))
    }
    /// A setting's `{PATTERN: VALUE}` map, `value` reading each value;
    /// `setting` and `shape` say what it takes when one is wrong.
    fn from_map<'de, D, V>(
        deserializer: D,
        setting: &str,
        shape: &str,
        value: impl Fn(V) -> Option<T>,
    ) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
        V: Deserialize<'de>,
    {
        let map = std::collections::BTreeMap::<String, V>::deserialize(deserializer)?;
        let mut set = Vec::with_capacity(map.len());
        for (pattern, given) in map {
            let given = names_paths(&pattern).then(|| value(given)).flatten();
            let Some(given) = given else {
                return Err(serde::de::Error::custom(format!(
                    "{setting}.{pattern}: {setting} takes {shape}"
                )));
            };
            set.push((pattern, given));
        }
        Ok(Self::ranked(set))
    }
    /// Whether none is set, so a lookup can skip naming the path.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    /// The value set for `path`, `PROVIDER/MODEL`.
    fn find(&self, path: &str) -> Option<&T> {
        if self.is_empty() {
            return None;
        }
        (self.0.iter())
            .find(|(pattern, _)| crate::tools::name_matches(pattern, path))
            .map(|(_, value)| value)
    }
}

impl Windows {
    /// The window set for `path`, `PROVIDER/MODEL`.
    pub fn get(&self, path: &str) -> Option<u64> {
        self.find(path).copied()
    }
}

/// `{PATTERN: TOKENS}`, as the setting is given and kept.
impl Serialize for Windows {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.iter().map(|(pattern, tokens)| (pattern, tokens)))
    }
}

impl<'de> Deserialize<'de> for Windows {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        Self::from_map(
            deserializer,
            "context_windows",
            &format!(
                "PROVIDER/MODEL patterns, * and ? wildcards, each at least {MIN_WINDOW} tokens"
            ),
            |tokens: u64| (tokens >= MIN_WINDOW).then_some(tokens),
        )
    }
}

impl Fallbacks {
    /// `PATTERN=PROVIDER/MODEL`, each pattern once.
    pub fn parse<'a>(specs: impl IntoIterator<Item = &'a str>) -> Result<Self> {
        Self::parse_with(
            specs,
            "--fallbacks",
            "PROVIDER/MODEL=PROVIDER/MODEL, * and ? wildcards in the first",
            |model| {
                let (provider, name) = model.split_once('/')?;
                (!provider.is_empty() && !name.is_empty() && !model.contains(['*', '?']))
                    .then(|| model.to_owned())
            },
        )
    }
    /// The fallback set for `path`, `PROVIDER/MODEL`.
    pub fn get(&self, path: &str) -> Option<&str> {
        self.find(path).map(String::as_str)
    }
    /// The entries whose fallback is on one of `providers`.
    pub fn on(&self, providers: &[String]) -> serde_json::Map<String, Value> {
        (self.0.iter())
            .filter(|(_, model)| {
                (model.split_once('/'))
                    .is_some_and(|(provider, _)| providers.iter().any(|p| p == provider))
            })
            .map(|(pattern, model)| (pattern.clone(), json!(model)))
            .collect()
    }
    /// Each pattern and its fallback, as the daemon announces them.
    pub fn json(&self) -> Value {
        Value::Object(
            (self.0.iter())
                .map(|(pattern, model)| (pattern.clone(), json!(model)))
                .collect(),
        )
    }
}

impl LongContext {
    /// The tier a call on `path`, `PROVIDER/MODEL`, falls in by its
    /// `input` tokens.
    pub fn tier(&self, path: &str, input: u64) -> ContextTier {
        match self.find(path) {
            Some(Above(above)) if input > *above => ContextTier::Long,
            _ => ContextTier::Standard,
        }
    }
}

/// `{PATTERN: TOKENS}`, as the setting is given and kept.
impl Serialize for LongContext {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_map(
            self.0
                .iter()
                .map(|(pattern, Above(tokens))| (pattern, tokens)),
        )
    }
}

impl<'de> Deserialize<'de> for LongContext {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        Self::from_map(
            deserializer,
            "long_context",
            "PROVIDER/MODEL patterns, * and ? wildcards, each a number of input tokens",
            |tokens: u64| Some(Above(tokens)),
        )
    }
}

impl Speeds {
    /// The tiers set for `path`, `PROVIDER/MODEL`.
    pub fn get(&self, path: &str) -> Option<Tiers> {
        self.find(path).copied()
    }
}

/// `{PATTERN: [TIER, ...]}`, the faster tiers by name, `[]` for standard
/// only, as the setting is given and kept.
impl Serialize for Speeds {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_map(
            self.0
                .iter()
                .map(|(pattern, tiers)| (pattern, tiers.names())),
        )
    }
}

impl<'de> Deserialize<'de> for Speeds {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        Self::from_map(
            deserializer,
            "speeds",
            "PROVIDER/MODEL patterns, * and ? wildcards, each a list of fast and ultrafast, [] for standard only",
            |names: Vec<String>| {
                let mut speeds = Vec::with_capacity(names.len());
                for name in names {
                    speeds.push(Speed::named(&name).filter(|s| *s != Speed::Standard)?);
                }
                Some(Tiers::of(speeds))
            },
        )
    }
}

/// The model's context window in tokens: the window a bot's `windows`
/// set for it, else what the provider's listing says, else the window Anthropic
/// publishes for a Claude model (1M from Claude 5 on, 200K before), else
/// 200K, the smallest a current model has.
pub fn context_window(provider: &Provider, windows: &Windows, model: &str) -> u64 {
    if let Some(name) = &provider.name
        && let Some(tokens) = windows.get(&format!("{name}/{model}"))
    {
        return tokens;
    }
    if let Some(tokens) = provider.listed_window(model) {
        return tokens;
    }
    agent_client::models::unlisted_window(model)
}

/// The model's full output limit. A lower cap fails any answer that runs
/// past it, and Anthropic counts only generated tokens against output rate
/// limits, so the full limit costs nothing until it is used.
/// https://platform.claude.com/docs/en/about-claude/models/overview
/// Bedrock ids are read for the Claude model they name.
fn anthropic_max_tokens(model: &str) -> u32 {
    let model = claude_model(model);
    const LIMITS: [(&str, u32); 12] = [
        ("claude-haiku-4-5", 64_000),
        ("claude-opus-4-5", 64_000),
        ("claude-sonnet-4-5", 64_000),
        ("claude-sonnet-4-0", 64_000),
        ("claude-sonnet-4-2025", 64_000),
        ("claude-3-7-sonnet", 64_000),
        ("claude-opus-4-1", 32_000),
        ("claude-opus-4-0", 32_000),
        ("claude-opus-4-2025", 32_000),
        ("claude-3-5-", 8_192),
        // Every other Claude 3 and Claude 2 model; order matters above.
        ("claude-3-", 4_096),
        ("claude-2", 4_096),
    ];
    // Claude 4.6 and every later model generate up to 128,000 tokens.
    LIMITS
        .iter()
        .find(|(prefix, _)| model.starts_with(prefix))
        .map_or(128_000, |&(_, limit)| limit)
}

/// Claude that Bedrock caches for five minutes only.
fn five_minute_cache(model: &str) -> bool {
    let model = claude_model(model);
    [
        "claude-3-",
        "claude-opus-4-0",
        "claude-opus-4-1",
        "claude-opus-4-2025",
        "claude-sonnet-4-0",
        "claude-sonnet-4-2025",
    ]
    .iter()
    .any(|prefix| model.starts_with(prefix))
}

/// Whether Claude model id `model` is `name` itself, dated, versioned on
/// Bedrock or with a context suffix, rather than a later point release of
/// it (`claude-opus-5-5` is not `claude-opus-5`).
fn names(model: &str, name: &str) -> bool {
    let Some(rest) = model.strip_prefix(name) else {
        return false;
    };
    match rest.strip_prefix('-') {
        Some(rest) => {
            let part = rest.split('-').next().unwrap_or_default();
            !(part.len() == 1 && part.bytes().all(|b| b.is_ascii_digit()))
        }
        None => rest.is_empty() || rest.starts_with('['),
    }
}

/// Model ids that predate adaptive thinking and still require a token budget.
fn legacy_thinking(model: &str) -> bool {
    let model = claude_model(model);
    [
        "claude-haiku-4-5",
        "claude-sonnet-4-5",
        "claude-opus-4-5",
        "claude-opus-4-1",
        "claude-sonnet-4-",
        "claude-opus-4-0",
        "claude-3-",
    ]
    .iter()
    .any(|prefix| model.starts_with(prefix))
        && !model.starts_with("claude-sonnet-4-6")
        && !model.starts_with("claude-opus-4-6")
}

// The code says a timeout or the numeric OS code. Reqwest's Display strings,
// which can include URLs, are kept as the detail only, never for a timeout.
/// Classify a transport failure and keep its cause chain as the detail. The
/// chain names the URL and the HTTP, TLS, or socket layer that failed, never a
/// header, so it is safe once the caller's key redaction has run.
fn connection_error(error: reqwest::Error) -> Error {
    if error.is_timeout() {
        return Error::new("provider_connection_timeout");
    }
    let mut chain = error.to_string();
    let mut os_code = None;
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        chain.push_str(": ");
        chain.push_str(&cause.to_string());
        if os_code.is_none() {
            os_code = cause
                .downcast_ref::<std::io::Error>()
                .and_then(|e| e.raw_os_error());
        }
        source = cause.source();
    }
    match os_code {
        Some(code) => Error::with(&format!("provider_connection_os_{code}"), chain),
        None => Error::with("provider_connection_failed", chain),
    }
}

/// Capture only a complete, bounded error body. A partial body may end in a
/// credential, so never publish it as a fallback diagnostic.
#[derive(Default)]
struct ErrorBody {
    detail: Option<String>,
    quota: bool,
    /// A refusal for traffic that grew too fast, which Anthropic names
    /// `ramp_limit_exceeded` in `details.error_code`.
    ramp: bool,
    /// A request past the model's context window, by its code.
    context_full: bool,
    /// The provider rejected reasoning.effort, not the replayed history.
    effort: bool,
    /// The category of a policy that declined the request, by its code.
    policy: Option<&'static str>,
}

async fn error_body(response: reqwest::Response) -> Option<ErrorBody> {
    let expects_json = response
        .headers()
        .get("content-type")
        .and_then(|header| header.to_str().ok())
        .is_some_and(|header| {
            let mime = header
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            mime == "application/json" || mime.ends_with("+json")
        });
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.ok()?;
        if chunk.len() > 4096 - body.len() {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    parse_error_body(&body, expects_json)
}

/// Recognize a partial event stream before treating an unnamed body as a
/// non-stream provider message. Called only after a frame-free clean EOF.
fn looks_like_sse_prefix(body: &[u8]) -> bool {
    body.split(|byte| *byte == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .find(|line| !line.is_empty())
        .is_some_and(|line| {
            line.starts_with(b"data:")
                || line.starts_with(b"event:")
                || line.starts_with(b"id:")
                || line.starts_with(b"retry:")
                || line.starts_with(b":")
        })
}

/// An error code that means the account's allowance is spent, not that the
/// pace is too fast: an API key's quota, a ChatGPT plan's usage limit, which
/// OpenAI says not to retry or guess a reset for, or Anthropic's spend cap,
/// which refuses every retry until the next month.
pub(crate) fn quota(code: &str) -> bool {
    matches!(
        code,
        "insufficient_quota"
            | "subscription_sharing_usage_limit_exceeded"
            | "enforced_spend_limit_reached"
    )
}

/// A failed response's error code that says the request itself cannot be
/// served, so asking again gets the same answer: Codex's terminal provider
/// errors (openai/codex 2026-11-28, `parse_terminal_provider_error` in
/// codex-api/src/error.rs) that no code of ours names already. Any other
/// failed response is the provider's and is retried, as Codex retries it.
pub(crate) fn terminal(code: &str) -> bool {
    matches!(
        code,
        "credit_balance_exhausted"
            | "usage_not_included"
            | "invalid_prompt"
            | "api_key_spend_limit_exceeded"
            | "project_spend_limit_exceeded"
            | "organization_spend_limit_exceeded"
            | "inference_hook_denied"
            | "invalid_access_program"
            | "unsupported_access_program"
            | "access_program_not_enabled"
            | "budget_reached"
            | "audio_too_large"
            | "audio_too_short"
            | "invalid_audio"
            | "invalid_audio_data"
            | "invalid_audio_format"
            | "missing_audio_sample_rate"
            | "flex_unavailable"
            | "model_not_found"
    )
}

/// The namespace a ChatGPT plan request groups the bot's tools under.
const PLAN_NAMESPACE: &str = "agent";

/// A ChatGPT plan's usage service briefly unable to serve, which OpenAI says
/// to retry with a bounded backoff, also after a stream has started.
pub(crate) fn plan_unavailable(code: &str) -> bool {
    matches!(
        code,
        "subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable"
    )
}

/// A short provider message from a bounded body, or nothing safe to show.
fn parse_error_body(body: &[u8], expects_json: bool) -> Option<ErrorBody> {
    let text = std::str::from_utf8(body).ok()?.trim();
    if text.is_empty() {
        return None;
    }
    match serde_json::from_str::<Value>(text) {
        Ok(value) => Some(ErrorBody {
            // Anthropic's spend cap is a `rate_limit_error` told apart only
            // by `details.error_code`, as its ramp limit is.
            quota: [
                &value["error"]["code"],
                &value["error"]["type"],
                &value["error"]["details"]["error_code"],
            ]
            .iter()
            .any(|field| field.as_str().is_some_and(quota)),
            ramp: [
                &value["error"]["code"],
                &value["error"]["details"]["error_code"],
            ]
            .iter()
            .any(|field| field.as_str() == Some("ramp_limit_exceeded")),
            context_full: value["error"]["code"].as_str().is_some_and(context_full),
            policy: value["error"]["code"].as_str().and_then(policy),
            effort: effort_param(&value["error"]) || effort_param(&value),
            detail: value
                .as_str()
                .or_else(|| value["error"]["message"].as_str())
                .or_else(|| value["error"].as_str())
                .or_else(|| value["message"].as_str())
                // The ChatGPT plan route's admission refusals.
                .or_else(|| value["detail"].as_str())
                .map(str::to_owned),
        }),
        // Never fall back to a serialized JSON representation: alternate
        // escapes could conceal a credential from exact text redaction.
        Err(_) if expects_json || text.starts_with(['{', '[', '"']) => None,
        Err(_) => Some(ErrorBody {
            detail: Some(text.to_owned()),
            ..ErrorBody::default()
        }),
    }
}

// A refusal that identifies the setting is final. In particular it is
// not a generic 400 to try again without the history's encrypted items.
fn effort_param(error: &Value) -> bool {
    matches!(error["param"].as_str(), Some("reasoning.effort" | "effort"))
}

pub(crate) fn detail_of(value: &Value) -> Option<String> {
    value["error"]["message"]
        .as_str()
        .or_else(|| value["message"].as_str())
        .map(str::to_owned)
}

/// Provider-origin details must cross this boundary before any caller can
/// display or persist them. Decode/extract first, redact next, truncate last.
fn sanitize_error(mut error: Error, key: Option<&str>) -> Error {
    if let Some(mut detail) = error.detail.take() {
        if let Some(key) = key.filter(|key| !key.is_empty()) {
            if detail.contains(key) {
                detail = detail.replace(key, crate::tools::REDACTED);
            }
            // Plain-text and decoded provider messages may themselves quote
            // the standard JSON representation of a credential.
            if let Ok(encoded) = serde_json::to_string(key) {
                let escaped = &encoded[1..encoded.len() - 1];
                if escaped != key && detail.contains(escaped) {
                    detail = detail.replace(escaped, crate::tools::REDACTED);
                }
            }
        }
        let trimmed = detail.trim();
        if !trimmed.is_empty() {
            error.detail = Some(trimmed.chars().take(512).collect());
        }
    }
    error
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::Family;
    fn none() -> Box<RawValue> {
        RawValue::from_string("[]".into()).unwrap()
    }

    #[test]
    fn connections_offer_h2_then_http1() {
        let tls = tls_config(&[b"h2", b"http/1.1"]).unwrap();
        assert_eq!(tls.alpn_protocols, [b"h2".to_vec(), b"http/1.1".to_vec()]);
    }

    #[test]
    fn retry_after_reads_milliseconds_first_then_seconds() {
        use reqwest::header::{HeaderMap, HeaderValue};
        let mut headers = HeaderMap::new();
        assert_eq!(super::retry_after(&headers), None);
        headers.insert("retry-after", HeaderValue::from_static("2"));
        assert_eq!(super::retry_after(&headers), Some(Duration::from_secs(2)));
        headers.insert("retry-after-ms", HeaderValue::from_static("1500"));
        assert_eq!(
            super::retry_after(&headers),
            Some(Duration::from_millis(1500))
        );
        headers.insert("retry-after-ms", HeaderValue::from_static("soon"));
        assert_eq!(super::retry_after(&headers), Some(Duration::from_secs(2)));
        // A number that names no delay leaves the other header to be read.
        headers.insert("retry-after-ms", HeaderValue::from_static("-1"));
        assert_eq!(super::retry_after(&headers), Some(Duration::from_secs(2)));
        // One no clock could add is the longest a provider can name.
        headers.insert("retry-after-ms", HeaderValue::from_static("1e21"));
        assert_eq!(
            super::retry_after(&headers),
            Some(super::pace::LONGEST_DELAY)
        );
        let pace = super::pace::Pace::default();
        pace.limited(super::retry_after(&headers));
    }
    #[tokio::test]
    async fn an_unlisted_window_is_the_one_anthropic_publishes_else_200k() {
        let transport = Transport::new(64, 1).unwrap();
        let provider =
            Provider::new(transport, Family::Anthropic, "http://127.0.0.1:1/v1", None).unwrap();
        for (model, window) in [
            ("claude-opus-5-5", 1_000_000),
            ("us.anthropic.claude-sonnet-5-5-v1:0", 1_000_000),
            ("anthropic.claude-sonnet-4-5-20250929-v1:0", 200_000),
            ("claude-opus-4-6", 200_000),
            ("gpt-6-luna", 200_000),
        ] {
            assert_eq!(
                context_window(&provider, &Windows::default(), model),
                window,
                "{model}"
            );
        }
    }

    #[tokio::test]
    async fn a_window_a_bot_set_beats_the_listing_most_specific_first() {
        let transport = Transport::new(64, 1).unwrap();
        let windows: Windows = serde_json::from_value(json!({
            "bedrock/*": 400000,
            "bedrock/*openai.*": 1000000,
            "bedrock/us.anthropic.claude-opus-5-5-v1:0": 150000,
            "anthropic/*": 300000,
        }))
        .unwrap();
        let bedrock = Provider::new(
            transport.clone(),
            Family::Responses,
            "http://127.0.0.1:1/v1",
            None,
        )
        .unwrap()
        .with_name("bedrock");
        for (model, window) in [
            ("openai.gpt-6-sol", 1_000_000),
            ("us.anthropic.claude-opus-5-5-v1:0", 150_000),
            ("us.anthropic.claude-sonnet-5-5-v1:0", 400_000),
            ("meta.llama-5", 400_000),
        ] {
            assert_eq!(context_window(&bedrock, &windows, model), window, "{model}");
        }
        // A pattern for every provider's Claude, lower than its own window
        // on purpose (the runtime test sets one under a listing).
        let anthropic = Provider::new(
            transport.clone(),
            Family::Anthropic,
            "http://127.0.0.1:1/v1",
            None,
        )
        .unwrap()
        .with_name("anthropic");
        assert_eq!(
            context_window(&anthropic, &windows, "claude-opus-5-5"),
            300_000
        );
        // A provider no pattern names keeps its own windows, and so does a
        // bot that sets none.
        let other = Provider::new(transport, Family::Anthropic, "http://127.0.0.1:1/v1", None)
            .unwrap()
            .with_name("work");
        assert_eq!(
            context_window(&other, &windows, "claude-opus-5-5"),
            1_000_000
        );
        assert_eq!(context_window(&other, &windows, "gpt-6-luna"), 200_000);
        let none = Windows::default();
        assert_eq!(
            context_window(&anthropic, &none, "claude-opus-5-5"),
            1_000_000
        );
        for wrong in [
            json!({"bedrock": 1000000}),
            json!({"bedrock/*": 1000}),
            json!({"bedrock/*": "lots"}),
            json!({"a b/c": 2000}),
            json!(["a/b"]),
        ] {
            assert!(
                serde_json::from_value::<Windows>(wrong.clone()).is_err(),
                "{wrong}"
            );
        }
        // Kept as given.
        assert_eq!(
            serde_json::to_value(&windows).unwrap()["bedrock/*openai.*"],
            1_000_000
        );
    }

    #[test]
    fn an_exact_window_beats_a_wildcard_that_matches_nothing() {
        // `provider/*model` has as many literal characters as the exact
        // path and sorts first by name; its `*` matches nothing here.
        let parse = |set: Value| serde_json::from_value::<Windows>(set).unwrap();
        let windows = parse(json!({"provider/*model": 1000000, "provider/model": 200000}));
        assert_eq!(windows.get("provider/model"), Some(200_000));
        assert_eq!(windows.get("provider/big-model"), Some(1_000_000));
        let windows = parse(json!({"a/b?": 3000, "a/b": 2000, "a/*": 4000}));
        assert_eq!(windows.get("a/b"), Some(2_000));
        assert_eq!(windows.get("a/bc"), Some(3_000));
        assert_eq!(windows.get("a/c"), Some(4_000));
    }

    #[test]
    fn encoded_len_matches_serde_escaping() {
        let text: String = (0u8..0x80)
            .map(char::from)
            .chain("é\u{2028}😀".chars())
            .collect();
        assert_eq!(
            encoded_len(&text),
            serde_json::to_string(&text).unwrap().len() - 2
        );
    }

    #[test]
    fn anthropic_requests_ask_for_the_models_full_output_limit() {
        for (model, limit) in [
            ("claude-sonnet-5", 128_000),
            ("claude-opus-5-5", 128_000),
            ("claude-sonnet-4-6", 128_000),
            ("claude-opus-4-6", 128_000),
            ("claude-haiku-4-5-20251001", 64_000),
            ("claude-sonnet-4-5-20250929", 64_000),
            ("claude-opus-4-5", 64_000),
            ("claude-sonnet-4-20250514", 64_000),
            ("claude-opus-4-1-20250805", 32_000),
            ("claude-opus-4-20250514", 32_000),
            ("claude-3-7-sonnet-20250219", 64_000),
            ("claude-3-5-haiku-20241022", 8_192),
            ("claude-3-haiku-20240307", 4_096),
            ("claude-3-sonnet-20240229", 4_096),
            ("claude-3-opus-20240229", 4_096),
            ("claude-2.1", 4_096),
            // Bedrock ids name the same models.
            ("anthropic.claude-haiku-4-5-20251001-v1:0", 64_000),
            ("us.anthropic.claude-sonnet-4-5-20250929-v1:0", 64_000),
            ("global.anthropic.claude-sonnet-5", 128_000),
            ("anthropic.claude-3-haiku-20240307-v1:0", 4_096),
        ] {
            assert_eq!(anthropic_max_tokens(model), limit, "{model}");
        }
        let provider = Provider::new(
            Transport::new(64, 1).unwrap(),
            Family::Anthropic,
            "https://api.example.test",
            None,
        )
        .unwrap();
        assert_eq!(
            provider.output_byte_estimate("claude-sonnet-5"),
            Some(512_000)
        );
        // A budget must stay below max_tokens on small legacy models.
        let mut prefix = provider
            .prefix(&Request {
                model: "claude-3-5-haiku-20241022",
                instructions: "",
                reasoning: Some("high"),
                tools: &none(),
                allow_tool_calls: true,
                output_schema: None,
                web_search: false,
                fallback_credit: None,
                effort_marks: false,
                asker: Asker::Waits,
                cache_key: None,
                items: Items::empty(),
                chain: None,
                route: None,
                sent: None,
            })
            .unwrap();
        prefix.extend_from_slice(b"]}");
        let body: Value = serde_json::from_slice(&prefix).unwrap();
        assert_eq!(body["max_tokens"], 8192);
        assert_eq!(body["thinking"]["budget_tokens"], 7168);
    }

    #[test]
    fn request_prefix_streams_history_after_family_specific_fields() {
        let transport = Transport::new(64, 1).unwrap();
        let provider = Provider::new(
            transport.clone(),
            Family::Anthropic,
            "https://api.example.test",
            None,
        )
        .unwrap();
        let prefix = provider
            .prefix(&Request {
                model: "m",
                instructions: "i",
                reasoning: Some("low"),
                tools: &none(),
                allow_tool_calls: true,
                output_schema: None,
                web_search: false,
                fallback_credit: Some("credit"),
                effort_marks: false,
                asker: Asker::Waits,
                cache_key: Some("k"),
                items: Items::empty(),
                chain: None,
                route: None,
                sent: None,
            })
            .unwrap();
        let text = String::from_utf8(prefix).unwrap();
        assert!(!text.contains("prompt_cache_key"));
        assert!(text.ends_with(",\"messages\":["));
        assert!(text.contains("\"type\":\"adaptive\""));
        assert!(text.contains("\"block_binding\":{\"prefix_mismatch_behavior\":\"drop_block\"}"));
        // A retry on another model redeems the refusal's credit; no request
        // asks for a server-side fallback, which would stick to its model.
        assert!(text.contains("\"fallback_credit_token\":\"credit\""));
        assert!(!text.contains("fallbacks"), "{text}");
        let plain = String::from_utf8(
            provider
                .prefix(&Request {
                    model: "claude-sonnet-5",
                    instructions: "",
                    reasoning: None,
                    tools: &none(),
                    allow_tool_calls: true,
                    output_schema: None,
                    web_search: false,
                    fallback_credit: None,
                    effort_marks: false,
                    asker: Asker::Waits,
                    cache_key: None,
                    items: Items::empty(),
                    chain: None,
                    route: None,
                    sent: None,
                })
                .unwrap(),
        )
        .unwrap();
        assert!(!plain.contains("fallback"), "{plain}");
        assert_eq!(text.matches("\"cache_control\"").count(), 2);
        assert!(text.contains("\"effort\":\"low\""));
        let legacy = provider
            .prefix(&Request {
                model: "claude-haiku-4-5-20251001",
                instructions: "i",
                reasoning: Some("low"),
                tools: &none(),
                allow_tool_calls: true,
                output_schema: None,
                web_search: false,
                fallback_credit: None,
                effort_marks: false,
                asker: Asker::Waits,
                cache_key: None,
                items: Items::empty(),
                chain: None,
                route: None,
                sent: None,
            })
            .unwrap();
        let legacy = String::from_utf8(legacy).unwrap();
        assert!(legacy.contains("\"budget_tokens\":2048"));
        assert!(legacy.contains("\"max_tokens\":64000"));
        assert!(text.contains("\"max_tokens\":128000"));
        assert!(legacy.contains("\"prefix_mismatch_behavior\":\"drop_block\""));
        assert!(!legacy.contains("output_config"));
        assert!(!text.contains("budget_tokens"));
        let mut empty_prefix = provider
            .prefix(&Request {
                model: "m",
                instructions: "",
                reasoning: None,
                tools: &none(),
                allow_tool_calls: true,
                output_schema: None,
                web_search: false,
                fallback_credit: None,
                effort_marks: false,
                asker: Asker::Waits,
                cache_key: None,
                items: Items::empty(),
                chain: None,
                route: None,
                sent: None,
            })
            .unwrap();
        empty_prefix.extend_from_slice(b"]}");
        let empty: Value = serde_json::from_slice(&empty_prefix).unwrap();
        assert!(empty.get("system").is_none());
        assert_eq!(empty["cache_control"], json!({"type":"ephemeral"}));
        assert!(!text.contains("\"tools\""));
        assert_eq!(provider.url.path(), "/messages");
        let responses = Provider::new(transport, Family::Responses, "http://h/v1/", None).unwrap();
        assert_eq!(responses.url.path(), "/v1/responses");
        assert!(responses.clone().with_max_output_tokens(0).is_err());
        assert!(provider.clone().with_max_output_tokens(2047).is_err());
        let responses = responses.with_max_output_tokens(2048).unwrap();
        let mut prefix = responses
            .prefix(&Request {
                model: "m",
                instructions: "i",
                reasoning: None,
                tools: &none(),
                allow_tool_calls: true,
                output_schema: None,
                web_search: false,
                fallback_credit: None,
                effort_marks: false,
                asker: Asker::Waits,
                cache_key: Some("k"),
                items: Items::empty(),
                chain: None,
                route: None,
                sent: None,
            })
            .unwrap();
        prefix.extend_from_slice(b"]}");
        let body: Value = serde_json::from_slice(&prefix).unwrap();
        assert_eq!(body["max_output_tokens"], 2048);
        assert_eq!(body["prompt_cache_key"], "k");
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(body["store"], false);
        // The instructions open the input as a developer message, never the
        // top-level field GPT-6.2 sends after the input, uncached.
        assert!(body.get("instructions").is_none());
        let lead = |instructions, items: Items| {
            let request = Request {
                model: "m",
                instructions,
                reasoning: None,
                tools: &none(),
                allow_tool_calls: true,
                output_schema: None,
                web_search: false,
                fallback_credit: None,
                effort_marks: false,
                asker: Asker::Waits,
                cache_key: None,
                items,
                chain: None,
                route: None,
                sent: None,
            };
            String::from_utf8(responses.lead(&request).unwrap()).unwrap()
        };
        let item = || Items::new(3, || stream::once(async { Ok(Bytes::from("{})")) }).boxed());
        assert_eq!(
            lead("i", item()),
            r#"{"content":[{"text":"i","type":"input_text"}],"role":"developer"},"#
        );
        assert_eq!(
            lead("i", Items::empty()),
            r#"{"content":[{"text":"i","type":"input_text"}],"role":"developer"}"#
        );
        assert_eq!(lead("", item()), "");
        assert_eq!(
            String::from_utf8(
                provider
                    .lead(&Request {
                        model: "m",
                        instructions: "i",
                        reasoning: None,
                        tools: &none(),
                        allow_tool_calls: true,
                        output_schema: None,
                        web_search: false,
                        fallback_credit: None,
                        effort_marks: false,
                        asker: Asker::Waits,
                        cache_key: None,
                        items: item(),
                        chain: None,
                        route: None,
                        sent: None,
                    })
                    .unwrap()
            )
            .unwrap(),
            "",
            "Anthropic keeps its instructions in `system`"
        );
        // The twelve-hour cache goes to GPT-5.6 and later on OpenAI's API.
        let half_day = responses.clone().with_cache_half_day(true);
        let options = |provider: &Provider, model| {
            let mut prefix = provider
                .prefix(&Request {
                    model,
                    instructions: "",
                    reasoning: None,
                    tools: &none(),
                    allow_tool_calls: true,
                    output_schema: None,
                    web_search: false,
                    fallback_credit: None,
                    effort_marks: false,
                    asker: Asker::Waits,
                    cache_key: None,
                    items: Items::empty(),
                    chain: None,
                    route: None,
                    sent: None,
                })
                .unwrap();
            prefix.extend_from_slice(b"]}");
            serde_json::from_slice::<Value>(&prefix).unwrap()["prompt_cache_options"].clone()
        };
        assert_eq!(options(&half_day, "gpt-6.2-sol"), json!({"ttl":"12h"}));
        assert_eq!(options(&half_day, "gpt-5.6-luna"), json!({"ttl":"12h"}));
        assert_eq!(options(&half_day, "gpt-5.5"), Value::Null);
        assert_eq!(options(&responses, "gpt-6.2-sol"), Value::Null);
        let mantle = Provider::new(
            Transport::new(64, 1).unwrap(),
            Family::Responses,
            "https://bedrock-mantle.us-east-1.api.aws/openai/v1",
            Some("k".into()),
        )
        .unwrap()
        .with_cache_half_day(true);
        assert_eq!(options(&mantle, "openai.gpt-6.1-sol"), Value::Null);
        // Bedrock leaves cache reads out of its input quota; OpenAI counts them.
        assert!(responses.counts_cache_reads());
        assert!(!mantle.counts_cache_reads());
        assert!(!provider.counts_cache_reads());
        assert!(!provider.clone().with_cache_half_day(true).cache_half_day);
    }

    #[test]
    fn tool_call_policy_preserves_schemas_and_uses_family_wire_format() {
        let transport = Transport::new(64, 1).unwrap();
        for family in [Family::Anthropic, Family::Responses] {
            let provider =
                Provider::new(transport.clone(), family, "http://example.test", None).unwrap();
            let schemas = crate::tools::Registry::all()
                .unwrap()
                .encoded(
                    family,
                    false,
                    &["echo".into()],
                    &Default::default(),
                    &[],
                    false,
                )
                .unwrap();
            for allow in [true, false] {
                for tools in [&*schemas, &*none()] {
                    let mut prefix = provider
                        .prefix(&Request {
                            model: "m",
                            instructions: "i",
                            reasoning: None,
                            tools,
                            allow_tool_calls: allow,
                            output_schema: None,
                            web_search: false,
                            fallback_credit: None,
                            effort_marks: false,
                            asker: Asker::Waits,
                            cache_key: None,
                            items: Items::empty(),
                            chain: None,
                            route: None,
                            sent: None,
                        })
                        .unwrap();
                    prefix.extend_from_slice(b"]}");
                    let request: Value = serde_json::from_slice(&prefix).unwrap();
                    if tools.get() != "[]" {
                        assert_eq!(
                            request["tools"],
                            serde_json::from_str::<Value>(tools.get()).unwrap()
                        );
                    }
                    if allow || tools.get() == "[]" {
                        assert!(request.get("tool_choice").is_none());
                    } else {
                        assert_eq!(
                            request["tool_choice"],
                            match family {
                                Family::Anthropic => json!({"type":"none"}),
                                Family::Responses => json!("none"),
                            }
                        );
                    }
                }
            }
        }
    }

    /// A turn's output schema goes as each family's structured output,
    /// beside the effort and the tools; without one the request is as
    /// before.
    #[test]
    fn an_output_schema_is_each_familys_structured_output() {
        let transport = Transport::new(64, 1).unwrap();
        let schema = RawValue::from_string(
            r#"{"type":"object","additionalProperties":false,"required":["a"],"properties":{"a":{"type":"string"}}}"#
                .into(),
        )
        .unwrap();
        let parsed: Value = serde_json::from_str(schema.get()).unwrap();
        let tools = crate::tools::Registry::all().unwrap();
        for family in [Family::Anthropic, Family::Responses] {
            let provider =
                Provider::new(transport.clone(), family, "http://example.test", None).unwrap();
            let schemas = tools
                .encoded(
                    family,
                    false,
                    &["echo".into()],
                    &Default::default(),
                    &[],
                    false,
                )
                .unwrap();
            let body = |output_schema, reasoning| {
                let mut prefix = provider
                    .prefix(&Request {
                        model: "claude-sonnet-5",
                        instructions: "i",
                        reasoning,
                        tools: &schemas,
                        allow_tool_calls: true,
                        output_schema,
                        web_search: false,
                        fallback_credit: None,
                        effort_marks: false,
                        asker: Asker::Waits,
                        cache_key: None,
                        items: Items::empty(),
                        chain: None,
                        route: None,
                        sent: None,
                    })
                    .unwrap();
                prefix.extend_from_slice(b"]}");
                serde_json::from_slice::<Value>(&prefix).unwrap()
            };
            let asked = body(Some(&*schema), Some("low"));
            // The tools stay callable: the schema holds the reply's text.
            assert!(asked.get("tool_choice").is_none());
            assert!(asked["tools"].is_array());
            let plain = body(None, Some("low"));
            match family {
                Family::Anthropic => {
                    assert_eq!(
                        asked["output_config"],
                        json!({"effort":"low","format":{"type":"json_schema","schema":parsed}})
                    );
                    assert_eq!(
                        body(Some(&*schema), None)["output_config"],
                        json!({"format":{"type":"json_schema","schema":parsed}})
                    );
                    assert_eq!(plain["output_config"], json!({"effort":"low"}));
                }
                Family::Responses => {
                    assert_eq!(
                        asked["text"],
                        json!({"format":{"type":"json_schema","name":"output",
                            "schema":parsed,"strict":true}})
                    );
                    assert!(plain.get("text").is_none());
                }
            }
        }
    }

    /// Bedrock ids name Claude models under a vendor prefix and, on runtime,
    /// a geographic or global profile; capability rules read the model.
    #[test]
    fn bedrock_model_ids_follow_the_claude_model_they_name() {
        for (id, legacy) in [
            ("anthropic.claude-haiku-4-5", true),
            ("us.anthropic.claude-haiku-4-5-20251001-v1:0", true),
            ("global.anthropic.claude-sonnet-4-5-20250929-v1:0", true),
            ("us-gov.anthropic.claude-3-7-sonnet-20250219-v1:0", true),
            ("anthropic.claude-opus-5", false),
            ("global.anthropic.claude-opus-5", false),
            ("eu.anthropic.claude-sonnet-4-6", false),
            ("claude-haiku-4-5", true),
            ("claude-opus-5", false),
        ] {
            assert_eq!(legacy_thinking(id), legacy, "{id}");
        }
        assert_eq!(claude_model("openai.gpt-6-sol"), "openai.gpt-6-sol");
        assert_eq!(
            claude_model("US.anthropic.claude-x"),
            "US.anthropic.claude-x"
        );
    }

    /// An output cap reaches Anthropic calls as `max_tokens`, and a legacy
    /// thinking budget stays inside it with room for the answer.
    #[test]
    fn anthropic_output_cap_bounds_max_tokens_and_thinking_budget() {
        let transport = Transport::new(64, 1).unwrap();
        let provider = Provider::new(
            transport,
            Family::Anthropic,
            "https://bedrock-mantle.us-east-1.api.aws/anthropic/v1",
            None,
        )
        .unwrap()
        .with_max_output_tokens(4096)
        .unwrap();
        assert_eq!(
            provider.output_byte_estimate("claude-sonnet-5"),
            Some(4096 * 4)
        );
        let body = |model: &str| {
            let mut prefix = provider
                .prefix(&Request {
                    model,
                    instructions: "i",
                    reasoning: Some("high"),
                    tools: &none(),
                    allow_tool_calls: true,
                    output_schema: None,
                    web_search: false,
                    fallback_credit: None,
                    effort_marks: false,
                    asker: Asker::Waits,
                    cache_key: None,
                    items: Items::empty(),
                    chain: None,
                    route: None,
                    sent: None,
                })
                .unwrap();
            prefix.extend_from_slice(b"]}");
            serde_json::from_slice::<Value>(&prefix).unwrap()
        };
        let legacy = body("us.anthropic.claude-haiku-4-5-20251001-v1:0");
        assert_eq!(legacy["max_tokens"], 4096);
        assert_eq!(legacy["thinking"]["budget_tokens"], 3072);
        let current = body("anthropic.claude-opus-5");
        assert_eq!(current["max_tokens"], 4096);
        assert_eq!(current["thinking"]["type"], "adaptive");
    }

    #[test]
    fn bedrock_bindings_refuse_websocket_cleartext_and_mismatched_signers() {
        let transport = Transport::new(64, 1).unwrap();
        let mantle = "https://bedrock-mantle.us-east-1.api.aws/openai/v1";
        let bedrock = || Provider::new(transport.clone(), Family::Responses, mantle, None).unwrap();
        assert!(bedrock().with_socket().is_err());
        let keys = || aws::Keys::new("AKIDEXAMPLE".into(), "secret".into(), None);
        let signer = |region: &str, service| Arc::new(aws::Aws::fixed(region, service, keys()));
        assert!(
            bedrock()
                .with_aws(signer("us-east-1", "bedrock-mantle"))
                .is_ok()
        );
        assert!(
            bedrock()
                .with_aws(signer("us-west-2", "bedrock-mantle"))
                .is_err()
        );
        assert!(bedrock().with_aws(signer("us-east-1", "bedrock")).is_err());
        let cleartext = Provider::new(
            transport.clone(),
            Family::Responses,
            "http://bedrock-mantle.us-east-1.api.aws/openai/v1",
            None,
        )
        .unwrap();
        assert!(
            cleartext
                .with_aws(signer("us-east-1", "bedrock-mantle"))
                .is_err()
        );
        let keyed = Provider::new(
            transport.clone(),
            Family::Responses,
            mantle,
            Some("k".into()),
        )
        .unwrap();
        assert!(
            keyed
                .with_aws(signer("us-east-1", "bedrock-mantle"))
                .is_err()
        );
        let first_party = Provider::new(
            transport.clone(),
            Family::Responses,
            "https://api.openai.com/v1",
            None,
        )
        .unwrap();
        assert!(
            first_party
                .with_aws(signer("us-east-1", "bedrock-mantle"))
                .is_err()
        );
    }

    /// Claude takes a change of effort inside the conversation on the
    /// models Anthropic lists, not yet on Bedrock; OpenAI from GPT-6 on, on
    /// its own API with a key. The change is an item of its own.
    #[test]
    fn effort_marks_go_where_a_model_takes_them() {
        let transport = Transport::new(64, 1).unwrap();
        let provider =
            |family, url: &str| Provider::new(transport.clone(), family, url, None).unwrap();
        let claude = provider(Family::Anthropic, "https://api.anthropic.com/v1");
        let bedrock = provider(
            Family::Anthropic,
            "https://bedrock-runtime.us-east-1.amazonaws.com/anthropic/v1",
        );
        for (model, takes) in [
            ("claude-opus-5-6", true),
            ("claude-opus-5-5", true),
            ("claude-opus-5-5[1m]", true),
            ("us.anthropic.claude-opus-5-5-v1:0", true),
            ("claude-opus-5", true),
            ("claude-opus-5-20260301", true),
            ("claude-fable-5-2", true),
            ("claude-fable-5-1", true),
            ("claude-mythos-5-2", true),
            ("claude-mythos-5-1", true),
            ("claude-sonnet-5-6", true),
            ("claude-sonnet-5-5", true),
            ("claude-haiku-5-5", true),
            ("claude-fable-5", false),
            ("claude-opus-4-8", false),
            ("claude-sonnet-4-6", false),
            ("synthetic-claude", false),
        ] {
            assert_eq!(claude.takes_effort_marks(model), takes, "{model}");
            assert!(!bedrock.takes_effort_marks(model), "{model}");
        }
        let openai = provider(Family::Responses, "https://api.openai.com/v1");
        assert!(openai.takes_effort_marks("gpt-6-sol"));
        assert!(openai.takes_effort_marks("gpt-6.2-astra"));
        assert!(!openai.takes_effort_marks("gpt-5.6-luna"));
        let mantle = provider(
            Family::Responses,
            "https://bedrock-mantle.us-east-1.api.aws/openai/v1",
        );
        assert!(!mantle.takes_effort_marks("gpt-6-sol"));
        assert_eq!(
            &claude.effort_mark("max").unwrap()[..],
            br#"{"content":[],"output_config":{"effort":"max"},"role":"system"}"#
        );
        assert_eq!(
            &openai.effort_mark("xhigh").unwrap()[..],
            br#"{"reasoning":{"effort":"xhigh"},"type":"configuration_update"}"#
        );
        for provider in [&claude, &openai] {
            for level in provider.family.efforts() {
                let mark = provider.effort_mark(level).unwrap();
                assert!(mark.len() <= Provider::EFFORT_MARK_MOST, "{level}");
            }
        }
    }

    /// Bedrock takes no fallback credit, so a retry there redeems none,
    /// whichever endpoint and however it authenticates.
    #[test]
    fn bedrock_requests_redeem_no_fallback_credit() {
        let transport = Transport::new(64, 1).unwrap();
        for (url, key) in [
            (
                "https://bedrock-mantle.us-east-1.api.aws/anthropic/v1",
                None,
            ),
            (
                "https://bedrock-runtime.us-east-1.amazonaws.com/anthropic/v1",
                Some("k".to_owned()),
            ),
        ] {
            let provider = Provider::new(transport.clone(), Family::Anthropic, url, key).unwrap();
            let prefix = provider
                .prefix(&Request {
                    model: "anthropic.claude-sonnet-5",
                    instructions: "i",
                    reasoning: Some("high"),
                    tools: &none(),
                    allow_tool_calls: true,
                    output_schema: None,
                    web_search: false,
                    fallback_credit: Some("credit"),
                    effort_marks: false,
                    asker: Asker::Waits,
                    cache_key: None,
                    items: Items::empty(),
                    chain: None,
                    route: None,
                    sent: None,
                })
                .unwrap();
            let text = String::from_utf8(prefix).unwrap();
            assert!(!text.contains("fallback"), "{text}");
            assert!(text.contains("\"block_binding\""), "{text}");
        }
    }

    /// An hour-long cache marks both breakpoints alike, since a longer
    /// lifetime may not follow a shorter one.
    #[test]
    fn an_hour_long_cache_marks_both_breakpoints() {
        let transport = Transport::new(64, 1).unwrap();
        let provider = Provider::new(
            transport.clone(),
            Family::Anthropic,
            "https://api.anthropic.com/v1",
            None,
        )
        .unwrap()
        .with_cache_hour(true);
        let tools = none();
        let request = Request {
            model: "claude-sonnet-5",
            instructions: "i",
            reasoning: None,
            tools: &tools,
            allow_tool_calls: true,
            output_schema: None,
            web_search: false,
            fallback_credit: None,
            effort_marks: false,
            asker: Asker::Waits,
            cache_key: None,
            items: Items::empty(),
            chain: None,
            route: None,
            sent: None,
        };
        let mut bytes = provider.prefix(&request).unwrap();
        bytes.extend_from_slice(b"]}");
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let hour = json!({"type":"ephemeral","ttl":"1h"});
        assert_eq!(body["cache_control"], hour);
        assert_eq!(body["system"][0]["cache_control"], hour);
        let responses = Provider::new(transport, Family::Responses, "https://h/v1", None)
            .unwrap()
            .with_cache_hour(true);
        assert!(!responses.cache_hour);
    }

    /// Bedrock asks for the hour only where it takes one: Claude before 4.5
    /// keeps five minutes there, also on a bot set to an hour.
    #[test]
    fn bedrock_asks_older_claude_for_five_minutes_whatever_the_setting() {
        let transport = Transport::new(64, 1).unwrap();
        let bedrock = Provider::new(
            transport.clone(),
            Family::Anthropic,
            "https://bedrock-runtime.us-east-1.amazonaws.com/anthropic/v1",
            None,
        )
        .unwrap()
        .with_cache_hour(true);
        let anthropic = Provider::new(
            transport,
            Family::Anthropic,
            "https://api.anthropic.com/v1",
            None,
        )
        .unwrap()
        .with_cache_hour(true);
        for (provider, model, hour) in [
            (&bedrock, "us.anthropic.claude-opus-5-5-v1:0", true),
            (
                &bedrock,
                "global.anthropic.claude-sonnet-4-5-20250929-v1:0",
                true,
            ),
            (&bedrock, "anthropic.claude-haiku-4-5-20251001-v1:0", true),
            (&bedrock, "anthropic.claude-3-7-sonnet-20250219-v1:0", false),
            (&bedrock, "us.anthropic.claude-opus-4-20250514-v1:0", false),
            (
                &bedrock,
                "us.anthropic.claude-opus-4-1-20250805-v1:0",
                false,
            ),
            (&bedrock, "anthropic.claude-sonnet-4-20250514-v1:0", false),
            (&anthropic, "claude-3-7-sonnet-20250219", true),
        ] {
            let tools = none();
            let request = Request {
                model,
                instructions: "i",
                reasoning: None,
                tools: &tools,
                allow_tool_calls: true,
                output_schema: None,
                web_search: false,
                fallback_credit: None,
                effort_marks: false,
                asker: Asker::Waits,
                cache_key: None,
                items: Items::empty(),
                chain: None,
                route: None,
                sent: None,
            };
            let mut bytes = provider.prefix(&request).unwrap();
            bytes.extend_from_slice(b"]}");
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            let ttl = body["cache_control"]["ttl"].as_str();
            assert_eq!(ttl, hour.then_some("1h"), "{model}");
            assert_eq!(body["system"][0]["cache_control"], body["cache_control"]);
        }
    }

    /// A bot's own call settings shape a copy of the shared provider; one
    /// that keeps the defaults borrows it.
    #[test]
    fn a_bot_shapes_its_own_copy_and_defaults_borrow_the_shared_provider() {
        let transport = Transport::new(64, 1).unwrap();
        let anthropic = Provider::new(
            transport.clone(),
            Family::Anthropic,
            "https://api.anthropic.com/v1",
            None,
        )
        .unwrap();
        let same = anthropic
            .shaped(None, false, false, None, &Speeds::default())
            .unwrap();
        assert!(matches!(same, std::borrow::Cow::Borrowed(_)));
        let own = (anthropic.shaped(Some(4096), true, false, None, &Speeds::default())).unwrap();
        assert_eq!((own.max_output_tokens, own.cache_hour), (Some(4096), true));
        assert_eq!(anthropic.anthropic_max_tokens("claude-sonnet-5"), 128_000);
        assert_eq!(own.anthropic_max_tokens("claude-sonnet-5"), 4096);
        // Its family's own rules still hold.
        assert_eq!(
            anthropic
                .shaped(Some(1024), false, false, None, &Speeds::default())
                .err()
                .unwrap()
                .code,
            "invalid_output_token_limit"
        );
        // Responses keeps no cache lifetime, so an hour asks for nothing.
        let responses = Provider::new(transport, Family::Responses, "https://h/v1", None).unwrap();
        let hour = responses
            .shaped(None, true, false, None, &Speeds::default())
            .unwrap();
        assert!(matches!(hour, std::borrow::Cow::Borrowed(_)));
    }

    /// Bedrock serves both wire families this runtime already speaks, on two
    /// endpoints with independent quotas, so each is an ordinary provider
    /// binding: a base URL and the family's own key header. Nothing about the
    /// four routes needs its own encoder.
    #[test]
    fn bedrock_routes_are_ordinary_base_urls_for_the_families_we_speak() {
        let transport = Transport::new(64, 1).unwrap();
        let route = |family, base: String| {
            Provider::new(transport.clone(), family, &base, None)
                .unwrap()
                .url
                .to_string()
        };
        for host in [
            "https://bedrock-mantle.us-east-1.api.aws",
            "https://bedrock-runtime.us-east-1.amazonaws.com",
        ] {
            assert_eq!(
                route(Family::Anthropic, format!("{host}/anthropic/v1")),
                format!("{host}/anthropic/v1/messages")
            );
            assert_eq!(
                route(Family::Responses, format!("{host}/openai/v1")),
                format!("{host}/openai/v1/responses")
            );
        }
    }

    /// A Bedrock API key goes as a bearer token to runtime and in
    /// Anthropic's own header everywhere else.
    #[test]
    fn bedrock_api_keys_go_the_way_each_endpoint_takes_them() {
        let transport = Transport::new(64, 1).unwrap();
        let key = "k".to_owned();
        for (base, header, value) in [
            (
                "https://bedrock-runtime.us-east-1.amazonaws.com/anthropic/v1",
                "authorization",
                "Bearer k",
            ),
            (
                "https://bedrock-mantle.us-east-1.api.aws/anthropic/v1",
                "x-api-key",
                "k",
            ),
            ("https://api.anthropic.com/v1", "x-api-key", "k"),
        ] {
            let provider = Provider::new(
                transport.clone(),
                Family::Anthropic,
                base,
                Some(key.clone()),
            )
            .unwrap();
            let request = provider
                .anthropic_headers(reqwest::Client::new().post(base), Some(&key), false)
                .build()
                .unwrap();
            assert_eq!(request.headers()[header], value, "{base}");
        }
    }

    /// Keys the AWS CLI cannot resolve refuse the turn before its body is
    /// read, even on Runtime, which hashes the body to sign it.
    #[tokio::test]
    async fn unresolved_bedrock_keys_refuse_before_the_body_is_read() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let transport = Transport::new(64, 1).unwrap();
        let mut keys = aws::Keys::new("A".into(), "S".into(), None);
        keys.expires = Some(std::time::UNIX_EPOCH);
        let provider = Provider::new(
            transport,
            Family::Anthropic,
            "https://bedrock-runtime.us-east-1.amazonaws.com/anthropic/v1",
            None,
        )
        .unwrap()
        .with_aws(Arc::new(aws::Aws::fixed("us-east-1", "bedrock", keys)))
        .unwrap();
        let opened = Arc::new(AtomicUsize::new(0));
        let counter = opened.clone();
        let items = Items::new(2, move || {
            counter.fetch_add(1, Ordering::Relaxed);
            stream::iter([Ok(Bytes::from_static(b"{}"))]).boxed()
        });
        let refused = provider
            .complete(
                Request {
                    model: "anthropic.claude-sonnet-5",
                    instructions: "i",
                    reasoning: None,
                    tools: &none(),
                    allow_tool_calls: true,
                    output_schema: None,
                    web_search: false,
                    fallback_credit: None,
                    effort_marks: false,
                    asker: Asker::Waits,
                    cache_key: None,
                    items,
                    chain: None,
                    route: None,
                    sent: None,
                },
                |_| async { Ok(()) },
            )
            .await
            .unwrap_err();
        assert_eq!(refused.code, "provider_aws_credentials_expired");
        assert_eq!(opened.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn leases_take_the_least_loaded_shard_and_build_one_only_when_all_are_full() {
        let transport = Transport::new(64, 2).unwrap();
        assert_eq!(transport.connections(), 2);
        let full: Vec<_> = (0..STREAMS_PER_CONNECTION)
            .map(|_| transport.lease().1)
            .collect();
        assert_eq!(transport.loads(), [STREAMS_PER_CONNECTION]);
        let a = transport.lease().1;
        let b = transport.lease().1;
        assert_eq!(transport.loads(), [STREAMS_PER_CONNECTION, 2]);
        drop(full);
        let c = transport.lease().1;
        assert_eq!(transport.loads(), [1, 2]);
        drop((a, b, c));
        assert_eq!(transport.loads(), [0, 0]);

        // At the cap, a full shard takes more.
        let one = Transport::new(64, 1).unwrap();
        let over: Vec<_> = (0..=STREAMS_PER_CONNECTION)
            .map(|_| one.lease().1)
            .collect();
        assert_eq!(one.loads(), [over.len()]);
        assert_eq!(Transport::new(0, 0).unwrap().connections(), 1);
    }

    /// An SSE body: text deltas `gap` apart with a ping and a comment
    /// keepalive between them, then only keepalives, forever.
    fn pings(deltas: usize, gap: Duration) -> impl Stream<Item = Bytes> {
        fn frame(data: &str) -> String {
            format!("data: {data}\n\n")
        }
        stream::unfold(0usize, move |step| async move {
            let mut out = String::new();
            if step == 0 {
                out += &frame(r#"{"type":"message_start","message":{"usage":{"input_tokens":1}}}"#);
                out += &frame(
                    r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
                );
            } else {
                // A ping a quarter of the way to the next delta.
                let wait = if step % 2 == 1 { gap / 4 } else { gap * 3 / 4 };
                tokio::time::sleep(wait).await;
            }
            let n = step / 2;
            if step % 2 == 0 && n < deltas {
                out += &frame(&format!(
                    r#"{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"{n}"}}}}"#
                ));
            }
            out += &frame(r#"{"type":"ping"}"#);
            out += ": keepalive\n\n";
            Some((Bytes::from(out), step + 1))
        })
    }

    /// Serve `pings` as one SSE response.
    async fn pinging(deltas: usize, gap: Duration) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            // A server answers once it has the request: a reply that comes
            // before the request is written is refused by the client.
            let mut request = Vec::new();
            let mut buffer = [0; 4096];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = socket.read(&mut buffer).await.unwrap();
                request.extend_from_slice(&buffer[..n]);
            }
            let head =
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
            if socket.write_all(head.as_bytes()).await.is_err() {
                return;
            }
            let mut body = std::pin::pin!(pings(deltas, gap));
            while let Some(chunk) = body.next().await {
                if socket.write_all(&chunk).await.is_err() {
                    return;
                }
            }
        });
        url
    }

    /// On the runtime's own clock, which moves only when every task waits,
    /// so where the stall falls is exact however loaded the machine is.
    #[tokio::test(start_paused = true)]
    async fn a_stream_that_only_pings_stalls_after_its_last_content() {
        let gap = Duration::from_millis(100);
        let bound = Duration::from_millis(300);
        let body = pings(6, gap).map(Ok::<_, Error>);
        let mut parser = Parser::Anthropic(Box::new(anthropic::State::new(false)));
        let mut text = String::new();
        let mut delta = |delta| {
            if let Delta::Text(_, part) = delta {
                text.push_str(&part);
            }
            async { Ok(()) }
        };
        let (mut frames, mut preview) = (0, Vec::new());
        let sent = Sent::default();
        let started = tokio::time::Instant::now();
        let error = read_body(
            body,
            bound,
            &mut parser,
            &mut delta,
            false,
            &mut frames,
            &mut preview,
            Some(&sent),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "provider_stream_stalled");
        // The stall says the stream still sent pings, and the watcher heard
        // of the model's output.
        let detail = error.detail.unwrap();
        assert!(
            detail.starts_with("no model output for 0 s (other events:"),
            "{detail}"
        );
        assert_eq!(
            sent.progress.end(),
            Some(json!({"writing":"text","written_bytes":6}))
        );
        // Content kept the stream alive past the bound; pings did not.
        assert_eq!(text, "012345");
        let stalled = started.elapsed();
        assert!(stalled >= gap * 5 + bound, "{stalled:?}");
        assert!(stalled < gap * 5 + bound + gap / 4, "{stalled:?}");
    }

    /// A tool call in each wire family: its opening events, one piece of its
    /// arguments, and its last event.
    fn tool_call(family: Family) -> [&'static str; 4] {
        match family {
            Family::Responses => [
                r#"{"type":"response.created","response":{"id":"r"}}"#,
                r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c","name":"f","arguments":""}}"#,
                r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":" "}"#,
                r#"{"type":"response.completed","response":{"id":"r","status":"completed","output":[{"type":"function_call","call_id":"c","name":"f","arguments":"{}"}],"usage":{"input_tokens":1,"output_tokens":1}}}"#,
            ],
            Family::Anthropic => [
                r#"{"type":"message_start","message":{"usage":{"input_tokens":1}}}"#,
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t","name":"f","input":{}}}"#,
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":" "}}"#,
                r#"{"type":"message_stop"}"#,
            ],
        }
    }

    /// `call`'s opening events, then `beat` every `gap`, `beats` times or
    /// forever, then its last event.
    fn beating(
        call: [&'static str; 4],
        beat: &'static str,
        beats: Option<usize>,
        gap: Duration,
    ) -> impl Stream<Item = &'static str> + Send + 'static {
        let beat = stream::unfold(0, move |n| async move {
            if beats == Some(n) {
                return None;
            }
            tokio::time::sleep(gap).await;
            Some((beat, n + 1))
        });
        stream::iter([call[0], call[1]])
            .chain(beat)
            .chain(stream::iter([call[3]]))
    }

    /// Only the model's own output renews the bound, in both wire families:
    /// status, metadata and events of unknown types sent forever stall, while
    /// a tool call's arguments streaming for longer than the bound read whole.
    #[tokio::test(start_paused = true)]
    async fn only_the_models_output_renews_the_stall_bound() {
        let gap = Duration::from_millis(100);
        let bound = Duration::from_millis(300);
        let quiet = [
            (
                Family::Responses,
                r#"{"type":"response.in_progress","response":{"id":"r"}}"#,
            ),
            (Family::Responses, r#"{"type":"response.unknown"}"#),
            (
                Family::Anthropic,
                r#"{"type":"message_delta","delta":{},"usage":{"output_tokens":1}}"#,
            ),
            (Family::Anthropic, r#"{"type":"unknown"}"#),
        ]
        .map(|(family, event)| (family, event, None));
        let arguments = [Family::Responses, Family::Anthropic]
            .map(|family| (family, tool_call(family)[2], Some(10)));
        for (family, beat, beats) in quiet.into_iter().chain(arguments) {
            let call = tool_call(family);
            let body = beating(call, beat, beats, gap)
                .map(|event| Ok::<_, Error>(Bytes::from(format!("data: {event}\n\n"))));
            let mut parser = match family {
                Family::Responses => Parser::Responses(Box::default()),
                Family::Anthropic => Parser::Anthropic(Box::new(anthropic::State::new(false))),
            };
            let (mut frames, mut preview) = (0, Vec::new());
            let started = tokio::time::Instant::now();
            let mut delta = |_| async { Ok(()) };
            let read = read_body(
                body,
                bound,
                &mut parser,
                &mut delta,
                false,
                &mut frames,
                &mut preview,
                None,
            );
            let read = tokio::time::timeout(bound * 10, read)
                .await
                .expect("the stall guard ends the read");
            match beats {
                Some(_) => read.unwrap(),
                None => {
                    assert_eq!(read.unwrap_err().code, "provider_stream_stalled", "{beat}");
                    assert_eq!(started.elapsed(), bound, "{beat}");
                }
            }
        }
    }

    /// An event, what the model is writing after it, and the bytes it adds.
    type Write = (&'static str, &'static str, u64);
    /// Everything a model streams, in each wire family. Status, pings and
    /// what the provider itself writes add nothing.
    const WRITES: [(Family, &[Write]); 2] = [
        (
            Family::Responses,
            &[
                (
                    r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning"}}"#,
                    "thinking",
                    0,
                ),
                (
                    r#"{"type":"response.reasoning_text.delta","output_index":0,"delta":"héh"}"#,
                    "thinking",
                    4,
                ),
                (
                    r#"{"type":"response.in_progress","response":{"id":"r"}}"#,
                    "thinking",
                    0,
                ),
                (
                    r#"{"type":"response.reasoning_summary_text.delta","output_index":0,"delta":"hm"}"#,
                    "thinking",
                    2,
                ),
                (
                    r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning"}}"#,
                    "thinking",
                    0,
                ),
                (
                    r#"{"type":"response.output_item.added","output_index":1,"item":{"type":"message"}}"#,
                    "text",
                    0,
                ),
                (
                    r#"{"type":"response.output_text.delta","output_index":1,"delta":"hello"}"#,
                    "text",
                    5,
                ),
                (
                    r#"{"type":"response.output_item.added","output_index":2,"item":{"type":"function_call","name":"text"}}"#,
                    "tool_call",
                    0,
                ),
                (
                    r#"{"type":"response.function_call_arguments.delta","output_index":2,"delta":"{\"a\":"}"#,
                    "tool_call",
                    5,
                ),
                (
                    r#"{"type":"response.custom_tool_call_input.delta","output_index":2,"delta":"x"}"#,
                    "tool_call",
                    1,
                ),
                (r#"{"type":"response.unknown","delta":"x"}"#, "tool_call", 0),
            ],
        ),
        (
            Family::Anthropic,
            &[
                (
                    r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking"}}"#,
                    "thinking",
                    0,
                ),
                (
                    r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"héh"}}"#,
                    "thinking",
                    4,
                ),
                (r#"{"type":"ping"}"#, "thinking", 0),
                (
                    r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}"#,
                    "thinking",
                    3,
                ),
                (
                    r#"{"type":"content_block_start","index":1,"content_block":{"type":"text"}}"#,
                    "text",
                    0,
                ),
                (
                    r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"hello"}}"#,
                    "text",
                    5,
                ),
                (
                    r#"{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"t","name":"text"}}"#,
                    "tool_call",
                    0,
                ),
                (
                    r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"a\":"}}"#,
                    "tool_call",
                    5,
                ),
                (
                    r#"{"type":"content_block_start","index":3,"content_block":{"type":"web_search_tool_result","content":[]}}"#,
                    "tool_call",
                    0,
                ),
                (
                    r#"{"type":"message_delta","delta":{},"usage":{"output_tokens":9}}"#,
                    "tool_call",
                    0,
                ),
            ],
        ),
    ];

    /// A watched call says what the model is writing and how much it has
    /// written, event by event, from nothing at each send.
    #[tokio::test]
    async fn a_watched_call_says_what_it_writes_and_how_much() {
        for (family, writes) in WRITES {
            let sent = Sent::default();
            assert_eq!(sent.progress.in_flight(), None);
            // A send after another starts over.
            for _ in 0..2 {
                sent.mark();
                let shown = |writing: Option<&str>, bytes: u64| {
                    let call = sent.progress.in_flight().unwrap();
                    assert!(call["silent_ms"].is_u64(), "{call}");
                    assert_eq!(call["writing"].as_str(), writing, "{call}");
                    assert_eq!(call["written_bytes"], bytes, "{call}");
                };
                // Each event is read once the one before it is counted.
                let (mut before, mut total) = (None, 0);
                let body = stream::iter(writes).map(|(event, writing, bytes)| {
                    shown(before, total);
                    (before, total) = (Some(*writing), total + bytes);
                    Ok::<_, Error>(Bytes::from(format!("data: {event}\n\n")))
                });
                let mut parser = match family {
                    Family::Responses => Parser::Responses(Box::default()),
                    Family::Anthropic => Parser::Anthropic(Box::new(anthropic::State::new(false))),
                };
                let (mut frames, mut preview) = (0, Vec::new());
                read_body(
                    body,
                    Duration::from_secs(10),
                    &mut parser,
                    &mut |_| async { Ok(()) },
                    false,
                    &mut frames,
                    &mut preview,
                    Some(&sent),
                )
                .await
                .unwrap();
                shown(before, total);
            }
            // Ended, it says so once; a call that wrote nothing says nothing.
            let bytes: u64 = writes.iter().map(|(_, _, bytes)| bytes).sum();
            let wrote = json!({"writing":"tool_call","written_bytes":bytes});
            assert_eq!(sent.progress.end(), Some(wrote));
            assert_eq!(sent.progress.in_flight(), None);
            assert_eq!(sent.progress.end(), None);
            sent.mark();
            assert_eq!(sent.progress.end(), None);
        }
    }

    /// The same over a WebSocket, which the provider closes partway.
    #[tokio::test]
    async fn a_watched_socket_call_says_what_it_writes_and_how_much() {
        use futures_util::SinkExt;
        use tokio_tungstenite::tungstenite::Message;
        let (_, writes) = WRITES[0];
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            socket.next().await.unwrap().unwrap();
            for (event, ..) in writes {
                socket.send(Message::text(*event)).await.unwrap();
            }
            socket.close(None).await.unwrap();
        });
        let provider = Provider::new(Transport::new(0, 1).unwrap(), Family::Responses, &url, None)
            .unwrap()
            .with_socket()
            .unwrap();
        let (tools, sent) = (none(), Sent::default());
        let request = Request {
            model: "m",
            instructions: "",
            reasoning: None,
            tools: &tools,
            allow_tool_calls: true,
            output_schema: None,
            web_search: false,
            fallback_credit: None,
            effort_marks: false,
            asker: Asker::Waits,
            cache_key: None,
            items: Items::empty(),
            chain: Some(Chain {
                bot: "b",
                window: None,
                tail: Box::new(|_| Items::empty()),
            }),
            route: None,
            sent: Some(&sent),
        };
        let error = provider.complete(request, |_| async { Ok(()) }).await;
        assert_eq!(error.unwrap_err().code, "provider_stream_failed");
        let bytes: u64 = writes.iter().map(|(_, _, bytes)| bytes).sum();
        let wrote = json!({"writing":"tool_call","written_bytes":bytes});
        assert_eq!(sent.progress.end(), Some(wrote));
    }

    /// The same over a WebSocket: status sent forever ends the call as
    /// stalled, and a tool call's arguments keep it going past the bound.
    #[tokio::test]
    async fn a_socket_call_stalls_on_anything_but_the_models_output() {
        use futures_util::SinkExt;
        use tokio_tungstenite::tungstenite::Message;
        let call = tool_call(Family::Responses);
        let status = r#"{"type":"response.in_progress","response":{"id":"r"}}"#;
        for (beat, beats) in [(status, None), (call[2], Some(10))] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let Some(Ok(Message::Text(_))) = socket.next().await else {
                    return;
                };
                let mut events =
                    std::pin::pin!(beating(call, beat, beats, Duration::from_millis(50)));
                while let Some(event) = events.next().await {
                    if socket.send(Message::text(event)).await.is_err() {
                        return;
                    }
                }
                while socket.next().await.is_some() {}
            });
            let provider =
                Provider::new(Transport::new(0, 1).unwrap(), Family::Responses, &url, None)
                    .unwrap()
                    .with_socket()
                    .unwrap()
                    .with_stall_timeout(Duration::from_millis(200))
                    .unwrap();
            let tools = none();
            let request = Request {
                model: "m",
                instructions: "",
                reasoning: None,
                tools: &tools,
                allow_tool_calls: true,
                output_schema: None,
                web_search: false,
                fallback_credit: None,
                effort_marks: false,
                asker: Asker::Waits,
                cache_key: None,
                items: Items::empty(),
                chain: Some(Chain {
                    bot: "b",
                    window: None,
                    tail: Box::new(|_| Items::empty()),
                }),
                route: None,
                sent: None,
            };
            let call = provider.complete(request, |_| async { Ok(()) });
            let result = tokio::time::timeout(Duration::from_secs(10), call)
                .await
                .expect("the stall guard ends the call");
            match beats {
                Some(_) => drop(result.unwrap()),
                None => assert_eq!(result.unwrap_err().code, "provider_stream_stalled"),
            }
        }
    }

    /// A whole response has no bound, as in Codex and Pi: a stream longer
    /// than one event's bound reads to its end, each event under it.
    #[tokio::test]
    async fn a_response_longer_than_an_event_reads_whole() {
        let piece = "x".repeat(1024 * 1024);
        let pieces = EVENT_BYTES / piece.len() + 2;
        let opening = concat!(
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1}}}\n\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        );
        let delta = format!(
            "data: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"{piece}\"}}}}\n\n"
        );
        let body = stream::iter(
            std::iter::once(Bytes::from_static(opening.as_bytes()))
                .chain(std::iter::repeat_n(Bytes::from(delta), pieces))
                .map(Ok::<_, Error>),
        );
        let mut parser = Parser::Anthropic(Box::new(anthropic::State::new(false)));
        let mut read = 0usize;
        let mut delta = |delta| {
            if let Delta::Text(_, part) = delta {
                read += part.len();
            }
            async { Ok(()) }
        };
        let (mut frames, mut preview) = (0, Vec::new());
        read_body(
            body,
            Duration::from_secs(60),
            &mut parser,
            &mut delta,
            false,
            &mut frames,
            &mut preview,
            None,
        )
        .await
        .unwrap();
        assert_eq!(read, pieces * piece.len());
        assert!(read > EVENT_BYTES);
    }

    /// Over HTTP, keepalives arrive well inside the bound, so only the
    /// guard can end this call; the client's read timeout never fires.
    #[tokio::test]
    async fn a_provider_that_only_pings_is_ended_by_the_stall_guard() {
        let bound = Duration::from_millis(300);
        let url = pinging(1, Duration::from_millis(100)).await;
        let provider = Provider::new(Transport::new(0, 1).unwrap(), Family::Anthropic, &url, None)
            .unwrap()
            .with_stall_timeout(bound)
            .unwrap();
        let tools = none();
        let mut text = String::new();
        let started = tokio::time::Instant::now();
        let call = provider.complete(
            Request {
                model: "m",
                instructions: "",
                reasoning: None,
                tools: &tools,
                allow_tool_calls: true,
                output_schema: None,
                web_search: false,
                fallback_credit: None,
                effort_marks: false,
                asker: Asker::Waits,
                cache_key: None,
                items: Items::empty(),
                chain: None,
                route: None,
                sent: None,
            },
            |delta| {
                if let Delta::Text(_, part) = delta {
                    text.push_str(&part);
                }
                async { Ok(()) }
            },
        );
        let error = tokio::time::timeout(Duration::from_secs(10), call)
            .await
            .expect("the stall guard ends a stream that only pings")
            .unwrap_err();
        assert_eq!(error.code, "provider_stream_stalled");
        assert_eq!(text, "0");
        assert!(started.elapsed() >= bound);
        assert!(
            Provider::new(Transport::new(0, 1).unwrap(), Family::Anthropic, &url, None)
                .unwrap()
                .with_stall_timeout(Duration::ZERO)
                .is_err()
        );
    }

    /// A 200 whose stream ends in a rate limit is a refusal, not an accepted
    /// call, so refusals of that kind still escalate the pool's block.
    #[tokio::test]
    async fn in_stream_refusals_escalate_although_the_status_was_200() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 4096];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = socket.read(&mut buffer).await.unwrap();
                    request.extend_from_slice(&buffer[..n]);
                }
                let _ = socket
                    .write_all(concat!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
                        "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":",
                        "{\"error\":{\"code\":\"rate_limit_exceeded\",\"message\":\"Slow down.\"}}}\n\n",
                    ).as_bytes())
                    .await;
            }
        });
        let provider =
            Provider::new(Transport::new(0, 1).unwrap(), Family::Responses, &url, None).unwrap();
        let tools = none();
        for expected in [1, 2] {
            let request = Request {
                model: "m",
                instructions: "",
                reasoning: None,
                tools: &tools,
                allow_tool_calls: true,
                output_schema: None,
                web_search: false,
                fallback_credit: None,
                effort_marks: false,
                asker: Asker::Waits,
                cache_key: None,
                items: Items::empty(),
                chain: None,
                route: None,
                sent: None,
            };
            let error = provider
                .complete(request, |_| async { Ok(()) })
                .await
                .unwrap_err();
            assert_eq!(error.code, "provider_rate_limited");
            let left = provider.blocked_for("m").unwrap();
            let seconds = left.as_secs_f64();
            assert!(
                seconds > expected as f64 - 0.5 && seconds <= expected as f64,
                "{seconds}"
            );
            // Called while closed, the pool refuses without asking; after it
            // reopens, the next refusal is the next step of the streak.
            if expected == 1 {
                tokio::time::sleep(left + Duration::from_millis(20)).await;
            }
        }
    }

    /// The provider's id for a request is kept with the failure it ended
    /// in: a refusal inside a 200's stream, an HTTP error, a 200 that is not
    /// a stream, and a stream that ends incomplete. That last one's facts
    /// hold the id but no `limit`, and telling whether the output cap cut it
    /// must not take `limit` as given: 0.9.4's daemon panicked on it.
    #[tokio::test]
    async fn a_failure_keeps_the_provider_s_request_id() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let replies = [
                concat!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n",
                    "request-id: req_011\r\nconnection: close\r\n\r\n",
                    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":",
                    "{\"stop_reason\":\"refusal\",\"stop_details\":{\"type\":\"refusal\",",
                    "\"category\":\"cyber\",\"explanation\":\"Declined.\"}},",
                    "\"usage\":{\"output_tokens\":0}}\n\n",
                    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                ),
                concat!(
                    "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\n",
                    "request-id: req_012\r\ncontent-length: 60\r\nconnection: close\r\n\r\n",
                    "{\"type\":\"error\",\"error\":{\"message\":\"bad request body.\"}}",
                ),
                concat!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n",
                    "x-request-id: req_013\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
                ),
                concat!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n",
                    "request-id: req_014\r\nconnection: close\r\n\r\n",
                    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":",
                    "{\"stop_reason\":\"a_new_stop\"},",
                    "\"usage\":{\"output_tokens\":0}}\n\n",
                    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                ),
            ];
            for reply in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 4096];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = socket.read(&mut buffer).await.unwrap();
                    request.extend_from_slice(&buffer[..n]);
                }
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        let provider =
            Provider::new(Transport::new(0, 1).unwrap(), Family::Anthropic, &url, None).unwrap();
        let tools = none();
        let mut errors = Vec::new();
        for _ in 0..4 {
            let request = Request {
                model: "m",
                instructions: "",
                reasoning: None,
                tools: &tools,
                allow_tool_calls: true,
                output_schema: None,
                web_search: false,
                fallback_credit: None,
                effort_marks: false,
                asker: Asker::Waits,
                cache_key: None,
                items: Items::empty(),
                chain: None,
                route: None,
                sent: None,
            };
            let error = provider
                .complete(request, |_| async { Ok(()) })
                .await
                .unwrap_err();
            errors.push(error);
        }
        assert_eq!(errors[0].code, "provider_refusal");
        assert_eq!(
            Value::Object(*errors[0].facts.clone().unwrap()),
            json!({"category":"cyber","explanation":"Declined.","mid_stream":false,
                "written_tokens":0,"provider_request_id":"req_011"})
        );
        assert_eq!(errors[1].code, "provider_http_400");
        assert_eq!(
            errors[1].facts.as_ref().unwrap()["provider_request_id"],
            "req_012"
        );
        // A gateway's 200 that is not a stream, by OpenAI's header name.
        assert_eq!(errors[2].code, "provider_expected_sse");
        assert_eq!(
            errors[2].facts.as_ref().unwrap()["provider_request_id"],
            "req_013"
        );
        assert_eq!(errors[3].code, "provider_incomplete");
        assert_eq!(
            Value::Object(*errors[3].facts.clone().unwrap()),
            json!({"provider_request_id":"req_014"})
        );
        assert!(!was_cut_short(&errors[3]));
        // The output cap's own cut keeps its id and still reads as one.
        let capped = with_request(
            cut_short("max_tokens", 9, None),
            Some(&reqwest::header::HeaderValue::from_static("req_015")),
        );
        assert!(was_cut_short(&capped));
    }

    /// A Responses provider's policy stop is a refusal with its category
    /// whichever way it arrives over HTTP: a 400 before any output, a
    /// failed stream, or a stream the content filter stopped.
    #[tokio::test]
    async fn a_policy_stop_over_http_is_a_refusal_with_its_category() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let declined = r#"{"error":{"message":"Declined.","type":"invalid_request_error","code":"content_policy_violation"}}"#;
            let stream = |event: &str| {
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: {event}\n\n"
                )
            };
            let replies = [
                format!(
                    "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{declined}",
                    declined.len()
                ),
                stream(
                    r#"{"type":"response.failed","response":{"status":"failed","error":{"code":"bio_policy","message":"Flagged."}}}"#,
                ),
                stream(
                    r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"content_filter"}}}"#,
                ),
            ];
            for reply in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 4096];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = socket.read(&mut buffer).await.unwrap();
                    request.extend_from_slice(&buffer[..n]);
                }
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        let provider = Provider::new(
            Transport::new(0, 1).unwrap(),
            Family::Responses,
            &url,
            Some("k".into()),
        )
        .unwrap();
        let tools = none();
        let mut errors = Vec::new();
        for _ in 0..3 {
            let request = Request {
                model: "m",
                instructions: "",
                reasoning: None,
                tools: &tools,
                allow_tool_calls: true,
                output_schema: None,
                web_search: false,
                fallback_credit: None,
                effort_marks: false,
                asker: Asker::Waits,
                cache_key: None,
                items: Items::empty(),
                chain: None,
                route: None,
                sent: None,
            };
            let error = provider
                .complete(request, |_| async { Ok(()) })
                .await
                .unwrap_err();
            errors.push(error);
        }
        let facts = |error: &Error| Value::Object(*error.facts.clone().unwrap());
        assert_eq!(errors[0].code, "provider_refusal");
        assert_eq!(errors[0].detail.as_deref(), Some("category content_policy"));
        assert_eq!(
            facts(&errors[0]),
            json!({"category":"content_policy","explanation":"Declined.","mid_stream":false,
                "written_tokens":0})
        );
        assert_eq!(errors[1].code, "provider_refusal");
        assert_eq!(
            facts(&errors[1]),
            json!({"category":"bio","explanation":"Flagged.","mid_stream":false,
                "written_tokens":0})
        );
        assert_eq!(errors[2].code, "provider_refusal");
        assert_eq!(
            facts(&errors[2]),
            json!({"category":"content_filter","mid_stream":false,"written_tokens":0})
        );
    }

    #[test]
    fn arguments_the_cap_cut_close_as_written_so_far() {
        for (partial, salvaged) in [
            (
                r#"{"path":"a.txt","content":"par"#,
                json!({"path":"a.txt","content":"par"}),
            ),
            (r#"{"path":"a.txt","cont"#, json!({"path":"a.txt"})),
            (r#"{"path":"a.txt","content":"#, json!({"path":"a.txt"})),
            (r#"{"n":12"#, json!({"n":12})),
            (r#"{"ok":tru"#, json!({})),
            (r#"{"a":[1,2,{"b":"c"#, json!({"a":[1,2,{"b":"c"}]})),
            (r#"{"a":[1,2,"#, json!({"a":[1,2]})),
            (r#"{"text":"line\"#, json!({"text":"line"})),
            (r#"{"text":"\u00e"#, json!({"text":""})),
            (r#"{"text":"q\"uote"#, json!({"text":"q\"uote"})),
            (r#"{"#, json!({})),
            ("", json!({})),
            ("[1,2", json!({})),
        ] {
            assert_eq!(salvage(partial), salvaged, "{partial}");
        }
    }

    #[test]
    fn an_error_body_keeps_a_top_level_detail() {
        let body = parse_error_body(br#"{"detail":"Unsupported region."}"#, true).unwrap();
        assert_eq!(body.detail.as_deref(), Some("Unsupported region."));
    }

    #[test]
    fn a_window_refusal_reads_from_its_code_never_its_words() {
        let openai = br#"{"error":{"message":"Your input exceeds the context window of this model.","type":"invalid_request_error","param":"input","code":"context_length_exceeded"}}"#;
        assert!(parse_error_body(openai, true).unwrap().context_full);
        // Anthropic's names no code: its words alone are not read.
        let anthropic = br#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 213462 tokens > 200000 maximum"}}"#;
        assert!(!parse_error_body(anthropic, true).unwrap().context_full);
        assert!(
            !parse_error_body(b"context_length_exceeded", false)
                .unwrap()
                .context_full
        );
    }

    #[test]
    fn a_ramp_limit_reads_from_the_code_or_its_details() {
        let nested = br#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down","details":{"error_code":"ramp_limit_exceeded"}}}"#;
        assert!(parse_error_body(nested, true).unwrap().ramp);
        let top = br#"{"error":{"code":"ramp_limit_exceeded","message":"slow down"}}"#;
        assert!(parse_error_body(top, true).unwrap().ramp);
        let plain =
            br#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#;
        assert!(!parse_error_body(plain, true).unwrap().ramp);
    }

    #[tokio::test]
    async fn a_login_sends_its_token_on_every_request_and_no_output_cap() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = login::tests::temp("login-headers");
        let path = dir.join("chatgpt.json");
        login::tests::save(&path, "synthetic-token");
        let login = Arc::new(login::Login::open(&path).unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (seen, head) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 4096];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = socket.read(&mut buffer).await.unwrap();
                request.extend_from_slice(&buffer[..n]);
            }
            let _ = seen.send(String::from_utf8_lossy(&request).to_lowercase());
            let _ = socket
                .write_all(b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                .await;
        });
        let provider = Provider::new(Transport::new(0, 1).unwrap(), Family::Responses, &url, None)
            .unwrap()
            .with_login(login.clone())
            .unwrap()
            .with_max_output_tokens(4096)
            .unwrap();
        let tools = none();
        let request = Request {
            model: "m",
            instructions: "",
            reasoning: None,
            tools: &tools,
            allow_tool_calls: true,
            output_schema: None,
            web_search: false,
            fallback_credit: None,
            effort_marks: false,
            asker: Asker::Waits,
            cache_key: None,
            items: Items::empty(),
            chain: None,
            route: None,
            sent: None,
        };
        // The plan refuses an output cap; the bot's own still paces the call.
        let prefix = String::from_utf8(provider.prefix(&request).unwrap()).unwrap();
        assert!(!prefix.contains("max_output_tokens"), "{prefix}");
        // Its tools go in a namespace; none means no namespace.
        assert!(prefix.contains(r#""tools":[]"#), "{prefix}");
        let echo = RawValue::from_string(r#"[{"type":"function","name":"echo"}]"#.into()).unwrap();
        let prefix = provider
            .prefix(&Request {
                tools: &echo,
                items: Items::empty(),
                chain: None,
                ..request
            })
            .unwrap();
        let body: Value = serde_json::from_slice(&[&prefix[..], b"]}"].concat()).unwrap();
        assert_eq!(
            body["tools"],
            json!([{"type":"namespace","name":"agent","description":"Tools",
                "tools":[{"type":"function","name":"echo"}]}])
        );
        let _ = provider
            .complete(
                Request {
                    cache_key: Some("synthetic-key"),
                    ..request
                },
                |_| async { Ok(()) },
            )
            .await;
        let head = head.await.unwrap();
        assert!(head.contains("\r\nsession-id: synthetic-key\r\n"), "{head}");
        assert!(head.starts_with("post /responses "), "{head}");
        assert!(
            head.contains("\r\nauthorization: bearer synthetic-token\r\n"),
            "{head}"
        );
        assert!(!head.contains("chatgpt-account-id"), "{head}");
        assert!(head.contains("\r\naccept: text/event-stream\r\n"), "{head}");
        assert!(head.contains("\r\nuser-agent: agent-runtime/"), "{head}");
        let anthropic = Provider::new(Transport::new(0, 1).unwrap(), Family::Anthropic, &url, None);
        assert!(anthropic.unwrap().with_login(login).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_success_without_a_stream_names_what_came_instead() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = socket.read(&mut [0; 4096]).await;
            let body = r#"{"detail":"x","error":{"message":"Unsupported client"}}"#;
            let _ = socket
                .write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes())
                .await;
        });
        let provider =
            Provider::new(Transport::new(0, 1).unwrap(), Family::Responses, &url, None).unwrap();
        let tools = none();
        let request = Request {
            model: "m",
            instructions: "",
            reasoning: None,
            tools: &tools,
            allow_tool_calls: true,
            output_schema: None,
            web_search: false,
            fallback_credit: None,
            effort_marks: false,
            asker: Asker::Waits,
            cache_key: None,
            items: Items::empty(),
            chain: None,
            route: None,
            sent: None,
        };
        let error = provider
            .complete(request, |_| async { Ok(()) })
            .await
            .unwrap_err();
        assert_eq!(error.code, "provider_expected_sse");
        assert_eq!(
            error.detail.as_deref(),
            Some("HTTP 200, content-type application/json: Unsupported client")
        );
    }

    /// Answer every connection: 401 unless the bearer is `accepted`, then a
    /// minimal Responses stream without a content type.
    async fn gated(accepted: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 4096];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = socket.read(&mut buffer).await.unwrap();
                    request.extend_from_slice(&buffer[..n]);
                }
                let head = String::from_utf8_lossy(&request).to_lowercase();
                let response = if head.contains(&format!("authorization: bearer {accepted}\r\n")) {
                    let body = concat!(
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",",
                        "\"output\":[{\"type\":\"message\",\"role\":\"assistant\",",
                        "\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}],",
                        "\"usage\":{\"input_tokens\":10,\"output_tokens\":2}}}\n\n",
                    );
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else {
                    let body = r#"{"error":{"message":"token expired"}}"#;
                    format!(
                        "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        url
    }

    #[tokio::test]
    async fn a_socket_opens_with_the_login_and_refreshes_it_when_refused() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = login::tests::temp("socket-login");
        let path = dir.join("chatgpt.json");
        login::tests::save(&path, "stale");
        let (token_url, _bodies) = login::tests::token_server(vec![(
            200,
            r#"{"access_token":"fresh","refresh_token":"r2","expires_in":3600}"#.into(),
        )])
        .await;
        let login = Arc::new(
            login::Login::open(&path)
                .unwrap()
                .with_token_url(&token_url)
                .unwrap(),
        );
        // Refuse every upgrade, as the endpoint does an expired token.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (seen, mut heads) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            for _ in 0..3 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 4096];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = socket.read(&mut buffer).await.unwrap();
                    request.extend_from_slice(&buffer[..n]);
                }
                let _ = seen.send(String::from_utf8_lossy(&request).to_lowercase());
                let _ = socket
                    .write_all(b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                    .await;
            }
        });
        let provider = Provider::new(Transport::new(0, 1).unwrap(), Family::Responses, &url, None)
            .unwrap()
            .with_login(login)
            .unwrap()
            .with_socket()
            .unwrap();
        let tools = none();
        let request = || Request {
            model: "m",
            instructions: "",
            reasoning: None,
            tools: &tools,
            allow_tool_calls: true,
            output_schema: None,
            web_search: false,
            fallback_credit: None,
            effort_marks: false,
            asker: Asker::Waits,
            cache_key: None,
            items: Items::empty(),
            chain: Some(Chain {
                bot: "b",
                window: None,
                tail: Box::new(|_| Items::empty()),
            }),
            route: None,
            sent: None,
        };
        // Refused: refreshed, retryable, and the next upgrade carries it.
        let error = provider
            .complete(request(), |_| async { Ok(()) })
            .await
            .unwrap_err();
        assert_eq!(error.code, "provider_login_refreshed");
        let head = heads.recv().await.unwrap();
        assert!(
            head.contains("\r\nauthorization: bearer stale\r\n"),
            "{head}"
        );
        assert!(!head.contains("chatgpt-account-id"), "{head}");
        // The refreshed token refused too: final, and names the file.
        let error = provider
            .complete(request(), |_| async { Ok(()) })
            .await
            .unwrap_err();
        assert_eq!(error.code, "provider_login_rejected");
        assert!(error.detail.unwrap().contains("chatgpt.json"));
        let head = heads.recv().await.unwrap();
        assert!(
            head.contains("\r\nauthorization: bearer fresh\r\n"),
            "{head}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_socket_opened_under_an_older_login_is_not_reused() {
        use futures_util::SinkExt;
        use tokio_tungstenite::tungstenite::{Message, handshake::server};
        let dir = login::tests::temp("socket-relogin");
        let path = dir.join("chatgpt.json");
        login::tests::save(&path, "first");
        let login = Arc::new(login::Login::open(&path).unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (seen, mut upgrades) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let seen = seen.clone();
                tokio::spawn(async move {
                    #[allow(clippy::result_large_err)] // The handshake callback's own signature.
                    let record = |request: &server::Request, response| {
                        let bearer = request.headers().get("authorization").cloned();
                        let _ = seen.send(bearer.unwrap().to_str().unwrap().to_owned());
                        Ok(response)
                    };
                    let mut socket = tokio_tungstenite::accept_hdr_async(stream, record)
                        .await
                        .unwrap();
                    while let Some(Ok(Message::Text(_))) = socket.next().await {
                        let event = concat!(
                            "{\"type\":\"response.completed\",\"response\":{\"id\":\"r\",",
                            "\"status\":\"completed\",\"output\":[],",
                            "\"usage\":{\"input_tokens\":10,\"output_tokens\":2}}}",
                        );
                        socket.send(Message::text(event)).await.unwrap();
                    }
                });
            }
        });
        let provider = Provider::new(Transport::new(0, 1).unwrap(), Family::Responses, &url, None)
            .unwrap()
            .with_login(login.clone())
            .unwrap()
            .with_socket()
            .unwrap();
        let tools = none();
        let request = || Request {
            model: "m",
            instructions: "",
            reasoning: None,
            tools: &tools,
            allow_tool_calls: true,
            output_schema: None,
            web_search: false,
            fallback_credit: None,
            effort_marks: false,
            asker: Asker::Waits,
            cache_key: None,
            items: Items::empty(),
            chain: Some(Chain {
                bot: "b",
                window: None,
                tail: Box::new(|_| Items::empty()),
            }),
            route: None,
            sent: None,
        };
        for _ in 0..2 {
            provider
                .complete(request(), |_| async { Ok(()) })
                .await
                .unwrap();
        }
        // The upgrade precedes each call's response, so it is already queued.
        assert_eq!(upgrades.try_recv().unwrap(), "Bearer first");
        assert!(upgrades.try_recv().is_err());
        // Signed in again; the next call takes it and opens a new connection.
        login::tests::save(&path, "second");
        login.expire_now();
        provider
            .complete(request(), |_| async { Ok(()) })
            .await
            .unwrap();
        assert_eq!(upgrades.try_recv().unwrap(), "Bearer second");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One socket per bot per instance: a bot that moves closes the one it
    /// leaves and opens one on the next, signed as that account.
    #[tokio::test]
    async fn a_bot_that_moves_closes_its_socket_and_opens_one_on_the_next() {
        use futures_util::SinkExt;
        use tokio_tungstenite::tungstenite::{Message, handshake::server};
        let dir = login::tests::temp("socket-instances");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (seen, mut upgrades) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let seen = seen.clone();
                tokio::spawn(async move {
                    #[allow(clippy::result_large_err)] // The handshake callback's own signature.
                    let record = |request: &server::Request, response| {
                        let bearer = request.headers().get("authorization").cloned();
                        let _ = seen.send(bearer.unwrap().to_str().unwrap().to_owned());
                        Ok(response)
                    };
                    let mut socket = tokio_tungstenite::accept_hdr_async(stream, record)
                        .await
                        .unwrap();
                    while let Some(Ok(Message::Text(_))) = socket.next().await {
                        let event = concat!(
                            "{\"type\":\"response.completed\",\"response\":{\"id\":\"r\",",
                            "\"status\":\"completed\",\"output\":[],",
                            "\"usage\":{\"input_tokens\":10,\"output_tokens\":2}}}",
                        );
                        socket.send(Message::text(event)).await.unwrap();
                    }
                });
            }
        });
        let each = ["a", "b"].map(|account| {
            let path = dir.join(format!("chatgpt@{account}.json"));
            login::tests::save(&path, account);
            let login = Arc::new(login::Login::open(&path).unwrap());
            let provider =
                Provider::new(Transport::new(0, 1).unwrap(), Family::Responses, &url, None)
                    .unwrap()
                    .with_login(login)
                    .unwrap()
                    .with_socket()
                    .unwrap();
            (format!("chatgpt@{account}"), provider)
        });
        let pooled = Provider::over(each.into()).unwrap();
        let tools = none();
        let request = || Request {
            model: "m",
            instructions: "",
            reasoning: None,
            tools: &tools,
            allow_tool_calls: true,
            output_schema: None,
            web_search: false,
            fallback_credit: None,
            effort_marks: false,
            asker: Asker::Waits,
            cache_key: None,
            items: Items::empty(),
            chain: Some(Chain {
                bot: "b",
                window: None,
                tail: Box::new(|_| Items::empty()),
            }),
            route: None,
            sent: None,
        };
        let open = |name: &str| {
            let (_, one) = (pooled.bound_instances().into_iter())
                .find(|(bound, _)| *bound == name)
                .unwrap();
            one.sockets.as_ref().unwrap().open()
        };
        let (home, _) = pooled.instance("b", "k", "m");
        let home_name = home.instance_name().unwrap().to_owned();
        home.complete(request(), |_| async { Ok(()) })
            .await
            .unwrap();
        let home_bearer = upgrades.try_recv().unwrap();
        assert_eq!(
            home_bearer,
            format!("Bearer {}", &home_name["chatgpt@".len()..])
        );
        assert_eq!(open(&home_name), 1);
        // Home closes: the bot moves, its socket there closes, and the next
        // call opens one as the other account.
        home.pools
            .get(&pooled.pool_key("m"))
            .limited(Some(Duration::from_secs(30)));
        let (next, moved) = pooled.instance("b", "k", "m");
        let next_name = next.instance_name().unwrap().to_owned();
        assert_eq!(moved.unwrap().to.as_ref(), next_name);
        assert_eq!(open(&home_name), 0);
        next.complete(request(), |_| async { Ok(()) })
            .await
            .unwrap();
        assert_eq!(
            upgrades.try_recv().unwrap(),
            format!("Bearer {}", &next_name["chatgpt@".len()..])
        );
        assert_eq!(open(&next_name), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Over a socket too, a whole response has no bound: messages that
    /// add up past one message's bound read to the response's end.
    #[tokio::test]
    async fn a_socket_response_longer_than_a_message_reads_whole() {
        use futures_util::SinkExt;
        use tokio_tungstenite::tungstenite::Message;
        let dir = login::tests::temp("socket-long");
        let path = dir.join("chatgpt.json");
        login::tests::save(&path, "token");
        let login = Arc::new(login::Login::open(&path).unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let piece = "x".repeat(1024 * 1024);
        let pieces = EVENT_BYTES / piece.len() + 2;
        let delta = format!(
            r#"{{"type":"response.reasoning_summary_text.delta","output_index":0,"delta":"{piece}"}}"#
        );
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            if let Some(Ok(Message::Text(_))) = socket.next().await {
                for _ in 0..pieces {
                    socket.send(Message::text(delta.clone())).await.unwrap();
                }
                let event = concat!(
                    "{\"type\":\"response.completed\",\"response\":{\"id\":\"r\",",
                    "\"status\":\"completed\",\"output\":[],",
                    "\"usage\":{\"input_tokens\":10,\"output_tokens\":2}}}",
                );
                socket.send(Message::text(event)).await.unwrap();
            }
        });
        let provider = Provider::new(Transport::new(0, 1).unwrap(), Family::Responses, &url, None)
            .unwrap()
            .with_login(login)
            .unwrap()
            .with_socket()
            .unwrap();
        let tools = none();
        let request = Request {
            model: "m",
            instructions: "",
            reasoning: None,
            tools: &tools,
            allow_tool_calls: true,
            output_schema: None,
            web_search: false,
            fallback_credit: None,
            effort_marks: false,
            asker: Asker::Waits,
            cache_key: None,
            items: Items::empty(),
            chain: Some(Chain {
                bot: "b",
                window: None,
                tail: Box::new(|_| Items::empty()),
            }),
            route: None,
            sent: None,
        };
        let read = std::sync::atomic::AtomicUsize::new(0);
        provider
            .complete(request, |delta| {
                if let Delta::Thinking(_, part) = delta {
                    read.fetch_add(part.len(), std::sync::atomic::Ordering::Relaxed);
                }
                async { Ok(()) }
            })
            .await
            .unwrap();
        let read = read.into_inner();
        assert_eq!(read, pieces * piece.len());
        assert!(read > EVENT_BYTES);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_turn_keeps_the_first_routing_token_it_is_given() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (seen, mut heads) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            for n in 1..=4 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 4096];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = socket.read(&mut buffer).await.unwrap();
                    request.extend_from_slice(&buffer[..n]);
                }
                let _ = seen.send(String::from_utf8_lossy(&request).to_lowercase());
                let body = concat!(
                    "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",",
                    "\"output\":[],\"usage\":{\"input_tokens\":10,\"output_tokens\":2}}}\n\n",
                );
                let response = format!(
                    "HTTP/1.1 200 OK\r\nx-codex-turn-state: t{n}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        let provider =
            Provider::new(Transport::new(0, 1).unwrap(), Family::Responses, &url, None).unwrap();
        let tools = none();
        let route = OnceLock::new();
        let request = |route| Request {
            model: "m",
            instructions: "",
            reasoning: None,
            tools: &tools,
            allow_tool_calls: true,
            output_schema: None,
            web_search: false,
            fallback_credit: None,
            effort_marks: false,
            asker: Asker::Waits,
            cache_key: None,
            items: Items::empty(),
            chain: None,
            route,
            sent: None,
        };
        let mut sent = Vec::new();
        for slot in [Some(&route), Some(&route), Some(&route), None] {
            provider
                .complete(request(slot), |_| async { Ok(()) })
                .await
                .unwrap();
            let head = heads.recv().await.unwrap();
            sent.push(
                head.split("\r\n")
                    .find_map(|line| line.strip_prefix("x-codex-turn-state: "))
                    .map(str::to_owned),
            );
        }
        // Later tokens are ignored, and a call outside the turn sends none.
        let t1 = Some("t1".to_owned());
        assert_eq!(sent, [None, t1.clone(), t1, None]);
        assert_eq!(route.get().map(String::as_str), Some("t1"));
    }

    #[tokio::test]
    async fn a_refused_login_that_cannot_refresh_waits_for_a_new_sign_in() {
        let dir = login::tests::temp("relogin");
        let path = dir.join("chatgpt.json");
        login::tests::save(&path, "stale");
        let (token_url, _bodies) =
            login::tests::token_server(vec![(400, r#"{"error":"invalid_grant"}"#.into())]).await;
        let login = Arc::new(
            login::Login::open(&path)
                .unwrap()
                .with_token_url(&token_url)
                .unwrap(),
        );
        let url = gated("fresh").await;
        let provider = Provider::new(Transport::new(0, 1).unwrap(), Family::Responses, &url, None)
            .unwrap()
            .with_login(login)
            .unwrap();
        let tools = none();
        let request = || Request {
            model: "m",
            instructions: "",
            reasoning: None,
            tools: &tools,
            allow_tool_calls: true,
            output_schema: None,
            web_search: false,
            fallback_credit: None,
            effort_marks: false,
            asker: Asker::Waits,
            items: Items::empty(),
            chain: None,
            route: None,
            sent: None,
            cache_key: None,
        };
        // Refused, and the refresh refused too: final, and the detail names
        // the file and what to run, never the token.
        let error = provider
            .complete(request(), |_| async { Ok(()) })
            .await
            .unwrap_err();
        assert_eq!(error.code, "provider_login_expired");
        let detail = error.detail.unwrap();
        assert!(
            detail.contains("chatgpt.json") && detail.contains("agent login chatgpt"),
            "{detail}"
        );
        assert!(!detail.contains("stale"));
        // Signed in again: the refusal becomes a retryable error, and the
        // retry carries the new token.
        login::tests::save(&path, "fresh");
        let error = provider
            .complete(request(), |_| async { Ok(()) })
            .await
            .unwrap_err();
        assert_eq!(error.code, "provider_login_refreshed");
        assert_eq!(error.detail.as_deref(), Some("token expired"));
        let completion = provider
            .complete(request(), |_| async { Ok(()) })
            .await
            .unwrap();
        assert_eq!(completion.items.len(), 1);
        assert!(
            Provider::new(Transport::new(0, 1).unwrap(), Family::Anthropic, &url, None)
                .unwrap()
                .with_login(Arc::new(login::Login::open(&path).unwrap()))
                .is_err()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_login_is_checked_after_startup_admission() {
        let dir = login::tests::temp("admission-login");
        let path = dir.join("chatgpt.json");
        login::tests::save(&path, "stale");
        let login = Arc::new(login::Login::open(&path).unwrap());
        let transport = Transport::new(1, 1).unwrap();
        let admission = transport.starting.acquire().await.unwrap();
        let url = gated("fresh").await;
        let provider = Provider::new(transport.clone(), Family::Responses, &url, None)
            .unwrap()
            .with_login(login.clone())
            .unwrap();
        let tools = none();
        let request = Request {
            model: "m",
            instructions: "",
            reasoning: None,
            tools: &tools,
            allow_tool_calls: true,
            output_schema: None,
            web_search: false,
            fallback_credit: None,
            effort_marks: false,
            asker: Asker::Waits,
            items: Items::empty(),
            chain: None,
            route: None,
            sent: None,
            cache_key: None,
        };
        let call = provider.complete(request, |_| async { Ok(()) });
        tokio::pin!(call);
        std::future::poll_fn(|cx| {
            assert!(call.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        login::tests::save(&path, "fresh");
        login.expire_now();
        drop(admission);
        assert_eq!(call.await.unwrap().items.len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_success_without_a_content_type_or_a_stream_names_what_it_held() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = socket.read(&mut [0; 4096]).await;
            let body = r#"{"error":{"message":"Unsupported client"}}"#;
            let _ = socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await;
        });
        let provider =
            Provider::new(Transport::new(0, 1).unwrap(), Family::Responses, &url, None).unwrap();
        let tools = none();
        let request = Request {
            model: "m",
            instructions: "",
            reasoning: None,
            tools: &tools,
            allow_tool_calls: true,
            output_schema: None,
            web_search: false,
            fallback_credit: None,
            effort_marks: false,
            asker: Asker::Waits,
            items: Items::empty(),
            chain: None,
            route: None,
            sent: None,
            cache_key: None,
        };
        let error = provider
            .complete(request, |_| async { Ok(()) })
            .await
            .unwrap_err();
        assert_eq!(error.code, "provider_expected_sse");
        assert_eq!(
            error.detail.as_deref(),
            Some("HTTP 200, no content-type: Unsupported client")
        );
    }

    #[tokio::test]
    async fn an_unnamed_stream_failure_before_the_first_frame_stays_retryable() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (headers, expected) in [
            ("content-length: 100\r\n", "provider_stream_failed"),
            ("", "truncated_sse_frame"),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let _ = socket.read(&mut [0; 4096]).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\n{headers}connection: close\r\n\r\ndata: incomplete"
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
            let provider =
                Provider::new(Transport::new(0, 1).unwrap(), Family::Responses, &url, None)
                    .unwrap();
            let tools = none();
            let request = Request {
                model: "m",
                instructions: "",
                reasoning: None,
                tools: &tools,
                allow_tool_calls: true,
                output_schema: None,
                web_search: false,
                fallback_credit: None,
                effort_marks: false,
                asker: Asker::Waits,
                items: Items::empty(),
                chain: None,
                route: None,
                sent: None,
                cache_key: None,
            };
            let error = provider
                .complete(request, |_| async { Ok(()) })
                .await
                .unwrap_err();
            assert_eq!(error.code, expected);
        }
    }

    #[tokio::test]
    async fn an_empty_unnamed_success_is_not_an_incomplete_model_response() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = socket.read(&mut [0; 4096]).await;
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                .await;
        });
        let provider =
            Provider::new(Transport::new(0, 1).unwrap(), Family::Responses, &url, None).unwrap();
        let tools = none();
        let request = Request {
            model: "m",
            instructions: "",
            reasoning: None,
            tools: &tools,
            allow_tool_calls: true,
            output_schema: None,
            web_search: false,
            fallback_credit: None,
            effort_marks: false,
            asker: Asker::Waits,
            items: Items::empty(),
            chain: None,
            route: None,
            sent: None,
            cache_key: None,
        };
        let error = provider
            .complete(request, |_| async { Ok(()) })
            .await
            .unwrap_err();
        assert_eq!(error.code, "provider_expected_sse");
    }

    #[tokio::test]
    async fn a_stream_that_names_no_content_type_is_still_read() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = socket.read(&mut [0; 4096]).await;
            let body = concat!(
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",",
                "\"output\":[{\"type\":\"message\",\"role\":\"assistant\",",
                "\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}],",
                "\"usage\":{\"input_tokens\":10,\"output_tokens\":2}}}\n\n",
            );
            let _ = socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await;
        });
        let provider =
            Provider::new(Transport::new(0, 1).unwrap(), Family::Responses, &url, None).unwrap();
        let tools = none();
        let request = Request {
            model: "m",
            instructions: "",
            reasoning: None,
            tools: &tools,
            allow_tool_calls: true,
            output_schema: None,
            web_search: false,
            fallback_credit: None,
            effort_marks: false,
            asker: Asker::Waits,
            cache_key: None,
            items: Items::empty(),
            chain: None,
            route: None,
            sent: None,
        };
        let completion = provider
            .complete(request, |_| async { Ok(()) })
            .await
            .unwrap();
        assert_eq!(completion.items.len(), 1);
    }

    #[test]
    fn body_length_counts_prefix_items_separators_and_close() {
        let transport = Transport::new(64, 1).unwrap();
        let provider = Provider::new(transport, Family::Responses, "http://h/v1/", None).unwrap();
        let items: Vec<Bytes> = (0..3)
            .map(|n| Bytes::from(Family::Responses.user_item(&format!("m{n}")).unwrap()))
            .collect();
        let joined = items.iter().map(Bytes::len).sum::<usize>() + items.len() - 1;
        let prefix = Bytes::from_static(b"{\"input\":[");
        let (_, len) = provider.body(
            prefix.clone(),
            &Items::new(joined, || stream::empty().boxed()),
        );
        assert_eq!(len, prefix.len() + joined + 2);
    }

    /// An empty chunk would go out as an empty HTTP/2 DATA frame, which
    /// Bedrock answers by closing the connection. Every stream of the same
    /// items reads the same bytes, so a digest matches the body sent.
    #[tokio::test]
    async fn bodies_carry_no_empty_chunk_and_read_the_same_every_time() {
        let items = Items::new(9, || {
            stream::iter(
                ["", "{\"a\":1}", "", ",", ""].map(|c| Ok(Bytes::from_static(c.as_bytes()))),
            )
            .boxed()
        });
        for _ in 0..2 {
            let chunks: Vec<Bytes> = framed(Bytes::from_static(b"{\"input\":["), &items)
                .map(|chunk| chunk.unwrap())
                .collect()
                .await;
            assert!(chunks.iter().all(|c| !c.is_empty()), "{chunks:?}");
            assert_eq!(chunks.concat(), b"{\"input\":[{\"a\":1},]}");
        }
        let chunks: Vec<Bytes> = framed(Bytes::new(), &Items::empty())
            .map(|chunk| chunk.unwrap())
            .collect()
            .await;
        assert_eq!(chunks, [Bytes::from_static(b"]}")]);
    }

    /// A faster tier capacity refused cools down for the provider's delay,
    /// else the ladder's at its refusals in a row, for every clone of the
    /// provider: its calls go at standard meanwhile, the bot's speed kept.
    /// A refusal during the cooldown climbs no rung; one after it does; a
    /// call the tier serves starts the ladder over.
    #[tokio::test(start_paused = true)]
    async fn a_refused_tier_cools_down_and_comes_back() {
        let transport = Transport::new(64, 1).unwrap();
        let provider = Provider::new(
            transport,
            Family::Anthropic,
            "https://api.example.test",
            None,
        )
        .unwrap();
        let fast = provider.clone().with_speed(Some(Speed::Fast));
        let opus = "claude-opus-5-5";
        let ladder = |streak: u32| Duration::from_secs(u64::from(streak) * 10);
        assert_eq!(fast.cooling(opus), None);
        // Standard has no tier to cool, nor a model with no faster tier.
        assert_eq!(provider.cool(opus, None, ladder), None);
        assert_eq!(fast.cool("claude-haiku-4-5", None, ladder), None);
        assert_eq!(fast.cool(opus, None, ladder), Some(Duration::from_secs(10)));
        // Another bot's clone sees it; at standard it asks for no tier.
        let other = provider.clone().with_speed(Some(Speed::Fast));
        assert_eq!(other.cooling(opus), Some(Duration::from_secs(10)));
        assert_eq!(fast.at_standard().speed_for(opus), None);
        assert_eq!(fast.at_standard().cooling(opus), None);
        assert_eq!(fast.speed_for(opus), Some(Speed::Fast));
        // A refusal of a call sent before is the same shortage: it climbs
        // no rung, and extends the cooldown to its own delay, never less.
        tokio::time::advance(Duration::from_secs(4)).await;
        assert_eq!(fast.cool(opus, None, ladder), Some(Duration::from_secs(10)));
        assert_eq!(
            fast.cool(opus, Some(Duration::from_secs(2)), ladder),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            fast.cool(opus, Some(Duration::from_secs(12)), ladder),
            Some(Duration::from_secs(12))
        );
        tokio::time::advance(Duration::from_secs(12)).await;
        assert_eq!(fast.cooling(opus), None);
        // Refused again after it came back: the next rung.
        assert_eq!(fast.cool(opus, None, ladder), Some(Duration::from_secs(20)));
        // A call sent before that the tier still served leaves the
        // cooldown as it is, and starts the ladder over.
        tokio::time::advance(Duration::from_secs(5)).await;
        fast.served_at_speed(opus);
        assert_eq!(fast.cooling(opus), Some(Duration::from_secs(15)));
        tokio::time::advance(Duration::from_secs(15)).await;
        assert_eq!(fast.cooling(opus), None);
        assert_eq!(fast.cool(opus, None, ladder), Some(Duration::from_secs(10)));
        tokio::time::advance(Duration::from_secs(10)).await;
        // Served after it cools, the ladder starts over too.
        assert_eq!(fast.cool(opus, None, ladder), Some(Duration::from_secs(20)));
        tokio::time::advance(Duration::from_secs(20)).await;
        fast.served_at_speed(opus);
        assert_eq!(fast.cool(opus, None, ladder), Some(Duration::from_secs(10)));
        // Each tier cools apart.
        let sol = "gpt-6.1-sol";
        let responses = Provider::new(
            Transport::new(64, 1).unwrap(),
            Family::Responses,
            "https://api.openai.example.test/v1",
            None,
        )
        .unwrap();
        let (fast, ultra) = (
            responses.clone().with_speed(Some(Speed::Fast)),
            responses.clone().with_speed(Some(Speed::Ultrafast)),
        );
        assert!(ultra.cool(sol, None, ladder).is_some());
        assert_eq!(fast.cooling(sol), None);
        assert!(ultra.cooling(sol).is_some());
    }

    /// A bot's speed is sent in its family's field to the models that
    /// serve it, and to no other: a model the catalog does not name runs
    /// at standard, as Codex sends a tier only where its catalog lists it.
    /// Bedrock serves Claude at standard speed only and two GPT models
    /// ultrafast alone. Claude's fast mode draws on its own pool. The
    /// bot's `speeds` beat the catalog, most specific first.
    #[test]
    fn speed_is_sent_to_the_models_that_serve_it() {
        let transport = Transport::new(64, 1).unwrap();
        let encoded = |provider: &Provider, model: &str| {
            let mut prefix = provider
                .prefix(&Request {
                    model,
                    instructions: "i",
                    reasoning: None,
                    tools: &none(),
                    allow_tool_calls: true,
                    output_schema: None,
                    web_search: false,
                    fallback_credit: None,
                    effort_marks: false,
                    asker: Asker::Waits,
                    cache_key: None,
                    items: Items::empty(),
                    chain: None,
                    route: None,
                    sent: None,
                })
                .unwrap();
            prefix.extend_from_slice(b"]}");
            serde_json::from_slice::<Value>(&prefix).unwrap()
        };
        let at = |family, url: &str, speed| {
            Provider::new(transport.clone(), family, url, None)
                .unwrap()
                .shaped(None, false, false, speed, &Speeds::default())
                .unwrap()
                .into_owned()
        };
        let claude = "https://api.example.test";
        let opus = "claude-opus-5-5";
        let fast = at(Family::Anthropic, claude, Some(Speed::Fast));
        assert_eq!(encoded(&fast, opus)["speed"], "fast");
        assert!(
            ANTHROPIC_BETAS
                .split(',')
                .any(|beta| beta == "fast-mode-2026-02-01")
        );
        assert_ne!(fast.pool_key(opus), Family::Anthropic.pool_key(opus));
        assert_eq!(fast.limits(opus), pace::Limits::AnthropicFast);
        // A model fast mode does not serve runs at standard, in the
        // standard pool.
        let haiku = "claude-haiku-4-5";
        assert!(encoded(&fast, haiku).get("speed").is_none());
        assert_eq!(fast.pool_key(haiku), Family::Anthropic.pool_key(haiku));
        assert_eq!(fast.speed_for(haiku), None);
        // Nor does Opus 4.8, whose fast mode Anthropic retires on
        // 2026-11-30: its calls go at standard, in the standard pool.
        let retired = "claude-opus-4-8";
        assert!(encoded(&fast, retired).get("speed").is_none());
        assert_eq!(fast.pool_key(retired), Family::Anthropic.pool_key(retired));
        assert_eq!(fast.speed_for(retired), None);
        assert!(fast.speeds().get(retired).is_none());
        let standard = at(Family::Anthropic, claude, Some(Speed::Standard));
        assert!(encoded(&standard, opus).get("speed").is_none());
        assert_eq!(standard.pool_key(opus), Family::Anthropic.pool_key(opus));
        let ultra = at(Family::Anthropic, claude, Some(Speed::Ultrafast));
        assert!(encoded(&ultra, opus).get("speed").is_none());
        let bedrock = "https://bedrock-mantle.us-east-1.api.aws/anthropic/v1";
        let fast = at(Family::Anthropic, bedrock, Some(Speed::Fast));
        assert!(
            encoded(&fast, "anthropic.claude-opus-5-5")
                .get("speed")
                .is_none()
        );

        let openai = "https://api.openai.example.test/v1";
        let sol = "gpt-6.1-sol";
        let fast = at(Family::Responses, openai, Some(Speed::Fast));
        assert_eq!(encoded(&fast, sol)["service_tier"], "priority");
        assert_eq!(encoded(&fast, "gpt-6.1-terra")["service_tier"], "priority");
        // Every tier counts against the model's own limit.
        assert_eq!(fast.pool_key(sol), Family::Responses.pool_key(sol));
        let ultra = at(Family::Responses, openai, Some(Speed::Ultrafast));
        assert_eq!(encoded(&ultra, sol)["service_tier"], "ultrafast");
        assert!(
            encoded(&ultra, "gpt-6.1-terra")
                .get("service_tier")
                .is_none()
        );
        assert!(
            encoded(&ultra, "gpt-6.1-sol-mini")
                .get("service_tier")
                .is_none()
        );
        let standard = at(Family::Responses, openai, None);
        assert!(encoded(&standard, sol).get("service_tier").is_none());

        // Bedrock: ultrafast on GPT-6.2 Astra, GPT-6.1 Sol and GPT-6 Astra
        // alone, never priority; GPT-6.2 Sol and Grok on the same binding
        // run at standard.
        let runtime = "https://bedrock-runtime.us-east-1.amazonaws.com/openai/v1";
        let ultra = at(Family::Responses, runtime, Some(Speed::Ultrafast));
        assert_eq!(
            encoded(&ultra, "us.openai.gpt-6.1-sol")["service_tier"],
            "ultrafast"
        );
        assert_eq!(
            encoded(&ultra, "global.openai.gpt-6-astra")["service_tier"],
            "ultrafast"
        );
        for astra in ["us.openai.gpt-6.2-astra", "global.openai.gpt-6.2-astra"] {
            assert_eq!(encoded(&ultra, astra)["service_tier"], "ultrafast");
        }
        assert!(
            encoded(&ultra, "global.openai.gpt-6.2-sol")
                .get("service_tier")
                .is_none()
        );
        assert!(
            encoded(&ultra, "us.xai.grok-4.7")
                .get("service_tier")
                .is_none()
        );
        let fast = at(Family::Responses, runtime, Some(Speed::Fast));
        assert!(
            encoded(&fast, "us.openai.gpt-6.1-sol")
                .get("service_tier")
                .is_none()
        );
        assert_eq!(
            ultra.speeds()["us.openai.gpt-6.1-sol"],
            json!(["ultrafast"])
        );
        assert!(ultra.speeds().get("us.xai.grok-4.7").is_none());

        // A bot's speeds beat the catalog: one adds a model, another takes
        // a tier from one the catalog names.
        let speeds: Speeds = serde_json::from_value(json!({
            "work/*grok*": ["ultrafast"],
            "work/us.openai.gpt-6.1-sol": [],
            "work/*": ["fast"],
        }))
        .unwrap();
        let set = (ultra.clone().with_name("work"))
            .shaped(None, false, false, Some(Speed::Ultrafast), &speeds)
            .unwrap()
            .into_owned();
        assert_eq!(
            encoded(&set, "us.xai.grok-4.7")["service_tier"],
            "ultrafast"
        );
        assert!(
            encoded(&set, "us.openai.gpt-6.1-sol")
                .get("service_tier")
                .is_none()
        );
        assert_eq!(set.tiers("other"), Tiers::FAST);
        // A pattern under another provider's name leaves this one's catalog.
        let other = (ultra.with_name("home"))
            .shaped(None, false, false, Some(Speed::Ultrafast), &speeds)
            .unwrap()
            .into_owned();
        assert_eq!(
            encoded(&other, "us.openai.gpt-6.1-sol")["service_tier"],
            "ultrafast"
        );
    }

    #[test]
    fn astra_max_reaches_responses_including_both_bedrock_routes() {
        let transport = Transport::new(64, 1).unwrap();
        Family::Responses.check_effort("max").unwrap();
        for (url, id) in [
            ("https://api.openai.com/v1", "gpt-6.3-astra"),
            ("https://openrouter.ai/api/v1", "openai/gpt-6.3-astra"),
            (
                "https://bedrock-mantle.us-east-1.api.aws/openai/v1",
                "openai.gpt-6.3-astra",
            ),
            (
                "https://bedrock-runtime.us-west-2.amazonaws.com/openai/v1",
                "us.openai.gpt-6.3-astra",
            ),
            (
                "https://bedrock-runtime.us-west-2.amazonaws.com/openai/v1",
                "global.openai.gpt-6.3-astra",
            ),
        ] {
            let provider = Provider::new(transport.clone(), Family::Responses, url, None)
                .unwrap()
                .with_speed(Some(Speed::Fast));
            let mut prefix = provider
                .prefix(&Request {
                    model: id,
                    instructions: "test",
                    reasoning: Some("max"),
                    tools: &none(),
                    allow_tool_calls: true,
                    output_schema: None,
                    web_search: false,
                    fallback_credit: None,
                    effort_marks: false,
                    asker: Asker::Waits,
                    cache_key: None,
                    items: Items::empty(),
                    chain: None,
                    route: None,
                    sent: None,
                })
                .unwrap();
            prefix.extend_from_slice(b"]}");
            let sent: Value = serde_json::from_slice(&prefix).unwrap();
            assert_eq!(sent["model"], id);
            assert_eq!(sent["stream"], true);
            assert_eq!(sent["store"], false);
            assert_eq!(sent["reasoning"], json!({"effort":"max","summary":"auto"}));
            assert_eq!(
                sent["service_tier"].as_str(),
                (id == "gpt-6.3-astra").then_some("priority")
            );
            if provider.bedrock {
                assert!(!provider.takes_effort_marks(id));
                assert_eq!(provider.tiers(id), Tiers::NONE);
                assert!(provider.clone().with_socket().is_err());
            }
        }
    }

    /// Persistent goes to GPT-6.3 Astra on OpenAI and the ChatGPT sign-in
    /// as `disabled`, in the request and in an effort mark, as Codex sends
    /// it; every other route and model refuses it before the call.
    #[test]
    fn persistent_reaches_astra_on_openai_and_chatgpt_alone() {
        const ASTRA_6_3: &str = "gpt-6.3-astra";
        let transport = Transport::new(64, 1).unwrap();
        let sent = |provider: &Provider, model: &str| -> Result<Value> {
            let mut prefix = provider.prefix(&Request {
                model,
                instructions: "test",
                reasoning: Some(PERSISTENT),
                tools: &none(),
                allow_tool_calls: true,
                output_schema: None,
                web_search: false,
                fallback_credit: None,
                effort_marks: false,
                asker: Asker::Waits,
                cache_key: None,
                items: Items::empty(),
                chain: None,
                route: None,
                sent: None,
            })?;
            prefix.extend_from_slice(b"]}");
            Ok(serde_json::from_slice(&prefix).unwrap())
        };
        let route = |url| Provider::new(transport.clone(), Family::Responses, url, None).unwrap();
        let openai = route("https://api.openai.com/v1");
        let dir = login::tests::temp("chatgpt-persistent");
        let path = dir.join("chatgpt.json");
        login::tests::save(&path, "synthetic-token");
        let chatgpt = (openai.clone())
            .with_login(Arc::new(login::Login::open(&path).unwrap()))
            .unwrap();
        let _ = std::fs::remove_dir_all(dir);
        for provider in [&openai, &chatgpt] {
            let body = sent(provider, ASTRA_6_3).unwrap();
            assert_eq!(
                body["reasoning"],
                json!({"effort":"disabled","summary":"auto"})
            );
            assert_eq!(provider.efforts(ASTRA_6_3).last(), Some(&PERSISTENT));
            assert_eq!(provider.persistent(), [ASTRA_6_3]);
            provider.check_effort(ASTRA_6_3, PERSISTENT).unwrap();
        }
        assert_eq!(
            &openai.effort_mark(PERSISTENT).unwrap()[..],
            br#"{"reasoning":{"effort":"disabled"},"type":"configuration_update"}"#
        );
        // The family lets it through to the provider, which knows the model.
        Family::Responses.check_effort(PERSISTENT).unwrap();
        assert!(Family::Anthropic.check_effort(PERSISTENT).is_err());
        for (url, id) in [
            ("https://api.openai.com/v1", "gpt-6.2-astra"),
            ("https://openrouter.ai/api/v1", "openai/gpt-6.3-astra"),
            (
                "https://bedrock-mantle.us-east-1.api.aws/openai/v1",
                "openai.gpt-6.3-astra",
            ),
            (
                "https://bedrock-runtime.us-west-2.amazonaws.com/openai/v1",
                "us.openai.gpt-6.3-astra",
            ),
            (
                "https://bedrock-runtime.us-west-2.amazonaws.com/openai/v1",
                "global.openai.gpt-6.3-astra",
            ),
            // Bedrock under OpenAI's own id still refuses it.
            (
                "https://bedrock-runtime.us-west-2.amazonaws.com/openai/v1",
                ASTRA_6_3,
            ),
        ] {
            let provider = route(url);
            let error = sent(&provider, id).unwrap_err();
            assert_eq!(error.code, "invalid_effort", "{url} {id}");
            assert_eq!(
                error.detail.as_deref(),
                Some("persistent is not one of low, medium, high, xhigh, max")
            );
            assert!(provider.check_effort(id, PERSISTENT).is_err());
            assert_eq!(provider.efforts(id), Family::Responses.efforts());
        }
        assert!(
            route("https://bedrock-mantle.us-east-1.api.aws/openai/v1")
                .persistent()
                .is_empty()
        );
        // Several instances take it only where every one does.
        let mixed = Provider::over(vec![
            ("a@one".into(), openai.clone()),
            (
                "a@two".into(),
                route("https://bedrock-mantle.us-east-1.api.aws/openai/v1"),
            ),
        ])
        .unwrap();
        assert!(!mixed.takes_persistent(ASTRA_6_3));
        assert!(mixed.persistent().is_empty());
    }

    /// Bedrock claims ultrafast where it is documented alone: the `us.` and
    /// `global.` profiles in any region, the bare ids on Mantle in
    /// us-east-1 only. An API key and the ChatGPT sign-in each have their
    /// own list: the sign-in's is Codex's, priority and no ultrafast.
    #[test]
    fn each_endpoint_region_and_sign_in_claims_only_what_it_serves() {
        let transport = Transport::new(64, 1).unwrap();
        let tiers = |url: &str, model: &str| {
            Provider::new(transport.clone(), Family::Responses, url, None)
                .unwrap()
                .tiers(model)
        };
        let (sol, astra) = ("openai.gpt-6.1-sol", "openai.gpt-6-astra");
        let astra_2 = "openai.gpt-6.2-astra";
        let mantle = "https://bedrock-mantle.us-east-1.api.aws/openai/v1";
        assert_eq!(tiers(mantle, sol), Tiers::ULTRAFAST);
        assert_eq!(tiers(mantle, astra), Tiers::ULTRAFAST);
        assert_eq!(tiers(mantle, astra_2), Tiers::ULTRAFAST);
        assert_eq!(tiers(mantle, "openai.gpt-6.2-sol"), Tiers::NONE);
        assert_eq!(tiers(mantle, "us.openai.gpt-6.1-sol"), Tiers::ULTRAFAST);
        for elsewhere in [
            "https://bedrock-mantle.us-west-2.api.aws/openai/v1",
            "https://bedrock-mantle.eu-west-1.api.aws/openai/v1",
            "https://bedrock-runtime.us-east-1.amazonaws.com/openai/v1",
            "https://bedrock-runtime.eu-west-1.amazonaws.com/openai/v1",
        ] {
            assert_eq!(tiers(elsewhere, sol), Tiers::NONE, "{elsewhere}");
            assert_eq!(tiers(elsewhere, astra), Tiers::NONE, "{elsewhere}");
            assert_eq!(tiers(elsewhere, astra_2), Tiers::NONE, "{elsewhere}");
            assert_eq!(tiers(elsewhere, "us.openai.gpt-6.1-sol"), Tiers::ULTRAFAST);
            assert_eq!(
                tiers(elsewhere, "global.openai.gpt-6.2-astra"),
                Tiers::ULTRAFAST
            );
            assert_eq!(tiers(elsewhere, "global.openai.gpt-6.2-sol"), Tiers::NONE);
            assert_eq!(
                tiers(elsewhere, "global.openai.gpt-6-astra"),
                Tiers::ULTRAFAST
            );
        }

        let dir = login::tests::temp("chatgpt-tiers");
        let path = dir.join("chatgpt.json");
        login::tests::save(&path, "token");
        let url = "https://chatgpt.com/backend-api/codex";
        let key = tiers(url, "gpt-6.1-sol");
        let chatgpt = Provider::new(transport.clone(), Family::Responses, url, None)
            .unwrap()
            .with_login(Arc::new(login::Login::open(&path).unwrap()))
            .unwrap();
        assert_eq!(key, Tiers::BOTH);
        assert_eq!(chatgpt.tiers("gpt-6.1-sol"), Tiers::FAST);
        assert_eq!(chatgpt.tiers("gpt-6-astra"), Tiers::FAST);
        assert_eq!(chatgpt.tiers("gpt-5.5"), Tiers::FAST);
        assert_eq!(chatgpt.speeds()["gpt-6.1-sol"], json!(["fast"]));
        let none = Speeds::default();
        let ultra = (chatgpt.shaped(None, false, false, Some(Speed::Ultrafast), &none)).unwrap();
        assert_eq!(ultra.speed_for("gpt-6.1-sol"), None);
        let fast = chatgpt
            .shaped(None, false, false, Some(Speed::Fast), &none)
            .unwrap();
        assert_eq!(fast.speed_for("gpt-6.1-sol"), Some(Speed::Fast));
        // A bot can still claim it for the person's plan.
        let speeds: Speeds =
            serde_json::from_value(json!({"chatgpt/gpt-6.1-sol": ["fast", "ultrafast"]})).unwrap();
        let set = (chatgpt.clone().with_name("chatgpt"))
            .shaped(None, false, false, Some(Speed::Ultrafast), &speeds)
            .unwrap()
            .into_owned();
        assert_eq!(set.speed_for("gpt-6.1-sol"), Some(Speed::Ultrafast));
        // Its speeds count only with a speed: standard borrows the provider.
        let named = chatgpt.with_name("chatgpt");
        let standard = named.shaped(None, false, false, None, &speeds).unwrap();
        assert!(matches!(standard, std::borrow::Cow::Borrowed(_)));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A 400 that names the tier sent fails as `provider_speed_refused`,
    /// naming the provider, model, region and speed; any other 400 stays
    /// what it was, and nothing is retried at standard.
    #[tokio::test]
    async fn a_refused_speed_is_a_typed_error_naming_where_and_what() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = calls.clone();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let mut request = Vec::new();
                let mut buffer = [0; 4096];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = socket.read(&mut buffer).await.unwrap();
                    request.extend_from_slice(&buffer[..n]);
                }
                let body = r#"{"error":{"message":"Invalid value: 'ultrafast'. Supported values are: 'auto', 'default', 'flex', and 'priority'.","type":"invalid_request_error","param":"service_tier","code":"invalid_value"}}"#;
                let response = format!(
                    "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        let speeds: Speeds = serde_json::from_value(json!({"gateway/*": ["ultrafast"]})).unwrap();
        let provider = Provider::new(Transport::new(0, 1).unwrap(), Family::Responses, &url, None)
            .unwrap()
            .with_name("gateway")
            .shaped(None, false, false, Some(Speed::Ultrafast), &speeds)
            .unwrap()
            .into_owned();
        let tools = none();
        let request = Request {
            model: "gpt-6.1-sol",
            instructions: "i",
            reasoning: None,
            tools: &tools,
            allow_tool_calls: true,
            output_schema: None,
            web_search: false,
            fallback_credit: None,
            effort_marks: false,
            asker: Asker::Waits,
            cache_key: None,
            items: Items::empty(),
            chain: None,
            route: None,
            sent: None,
        };
        let error = provider
            .complete(request, |_| async { Ok(()) })
            .await
            .unwrap_err();
        assert_eq!(error.code, "provider_speed_refused");
        let detail = error.detail.as_deref().unwrap();
        assert!(
            detail.starts_with("gateway refused ultrafast for gpt-6.1-sol: Invalid value"),
            "{detail}"
        );
        assert_eq!(
            Value::Object(*error.facts.unwrap()),
            json!({"provider":"gateway","model":"gpt-6.1-sol","region":null,"speed":"ultrafast"})
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);

        // Bedrock names its region; a 400 about anything else, or one at
        // standard, stays the provider's own.
        let mantle = Provider::new(
            Transport::new(0, 1).unwrap(),
            Family::Responses,
            "https://bedrock-mantle.eu-west-1.api.aws/openai/v1",
            None,
        )
        .unwrap()
        .with_name("bedrock");
        let refused = |detail: &str| Error::with("provider_http_400", detail);
        let said = "Invalid value: 'ultrafast'.";
        let typed = mantle.speed_refused("openai.gpt-6.1-sol", Speed::Ultrafast, refused(said));
        assert_eq!(typed.code, "provider_speed_refused");
        assert_eq!(
            typed.detail.as_deref(),
            Some(
                "bedrock refused ultrafast for openai.gpt-6.1-sol in eu-west-1: Invalid value: 'ultrafast'."
            )
        );
        assert_eq!(typed.facts.unwrap()["region"], "eu-west-1");
        let other = mantle.speed_refused("m", Speed::Ultrafast, refused("Invalid input."));
        assert_eq!(other.code, "provider_http_400");
        let standard = mantle.speed_refused("m", Speed::Standard, refused(said));
        assert_eq!(standard.code, "provider_http_400");
        let server = Error::with("provider_http_500", said);
        assert_eq!(
            mantle.speed_refused("m", Speed::Ultrafast, server).code,
            "provider_http_500"
        );
        // Claude names its own field, sent as `fast`.
        let claude = Provider::new(
            Transport::new(0, 1).unwrap(),
            Family::Anthropic,
            "https://api.anthropic.com/v1",
            None,
        )
        .unwrap();
        let typed = claude.speed_refused(
            "claude-opus-5",
            Speed::Fast,
            refused("speed: fast mode is not available for this model"),
        );
        assert_eq!(typed.code, "provider_speed_refused");
        assert_eq!(typed.facts.unwrap()["provider"], "api.anthropic.com");
    }

    #[test]
    fn speeds_take_known_tiers_by_model_path() {
        let given = json!({"a/*": ["fast", "ultrafast"], "a/b": [], "a/c": ["ultrafast"]});
        let speeds: Speeds = serde_json::from_value(given.clone()).unwrap();
        assert_eq!(speeds.get("a/b"), Some(Tiers::NONE));
        assert_eq!(speeds.get("a/c").map(Tiers::names), Some(vec!["ultrafast"]));
        assert_eq!(
            speeds.get("a/d").map(Tiers::names),
            Some(vec!["fast", "ultrafast"])
        );
        assert_eq!(serde_json::to_value(&speeds).unwrap(), given);
        for wrong in [
            json!({"a/b": ["standard"]}),
            json!({"a/b": ["slow"]}),
            json!({"ab": ["fast"]}),
            json!({"a/b": "fast"}),
        ] {
            assert!(
                serde_json::from_value::<Speeds>(wrong.clone()).is_err(),
                "{wrong}"
            );
        }
    }

    #[test]
    fn fallbacks_name_one_model_by_model_path() {
        let fallbacks = Fallbacks::parse([
            "anthropic/claude-opus-5*=anthropic/claude-opus-4-8",
            "a/b=c/d",
        ])
        .unwrap();
        assert_eq!(
            fallbacks.get("anthropic/claude-opus-5-5"),
            Some("anthropic/claude-opus-4-8")
        );
        assert_eq!(fallbacks.get("a/b"), Some("c/d"));
        assert_eq!(fallbacks.get("a/c"), None);
        assert_eq!(fallbacks.json()["a/b"], "c/d");
        assert_eq!(Fallbacks::default().get("a/b"), None);
        for wrong in ["a/b=c", "a/b=c/*", "ab=c/d", "a/b", "a/b=/d"] {
            assert_eq!(
                Fallbacks::parse([wrong]).unwrap_err().code,
                "usage",
                "{wrong}"
            );
        }
    }

    #[test]
    fn only_openai_and_anthropic_endpoints_take_compressed_bodies() {
        let transport = Transport::new(64, 1).unwrap();
        for (family, url, encoding) in [
            // OpenAI keys and Sign in with ChatGPT both call this endpoint.
            (
                Family::Responses,
                "https://api.openai.com/v1",
                Some(Encoding::Zstd),
            ),
            (
                Family::Anthropic,
                "https://api.anthropic.com/v1",
                Some(Encoding::Gzip),
            ),
            (
                Family::Anthropic,
                "https://bedrock-runtime.us-east-1.amazonaws.com/anthropic/v1",
                None,
            ),
            (
                Family::Responses,
                "https://bedrock-runtime.us-east-1.amazonaws.com/openai/v1",
                None,
            ),
            (
                Family::Responses,
                "https://bedrock-mantle.us-east-1.api.aws/openai/v1",
                None,
            ),
            (Family::Responses, "https://openrouter.ai/api/v1", None),
            (Family::Responses, "https://gateway.example.test/v1", None),
            (Family::Anthropic, "http://127.0.0.1:8080/v1", None),
        ] {
            let provider = Provider::new(transport.clone(), family, url, None).unwrap();
            assert_eq!(provider.encoding, encoding, "{url}");
        }
    }

    #[tokio::test]
    async fn long_bodies_go_compressed() {
        use std::io::Read;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn spawn_capture_server(
            family: Family,
        ) -> (String, tokio::sync::oneshot::Receiver<(String, Vec<u8>)>) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (tx, rx) = tokio::sync::oneshot::channel();
            tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let header_end = loop {
                    let mut tmp = [0u8; 4096];
                    let n = socket.read(&mut tmp).await.unwrap();
                    assert!(n > 0);
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                let content_length: usize = head
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse().unwrap())
                    })
                    .expect("content-length header");
                let mut body = buf[header_end..].to_vec();
                while body.len() < content_length {
                    let mut tmp = [0u8; 4096];
                    let n = socket.read(&mut tmp).await.unwrap();
                    assert!(n > 0);
                    body.extend_from_slice(&tmp[..n]);
                }
                body.truncate(content_length);
                let _ = tx.send((head, body));
                let sse = match family {
                    Family::Responses => concat!(
                        "event: response.output_text.delta\n",
                        "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"ok\"}\n\n",
                        "event: response.completed\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",",
                        "\"output\":[{\"type\":\"message\",\"role\":\"assistant\",",
                        "\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}],",
                        "\"usage\":{\"input_tokens\":10,\"output_tokens\":2}}}\n\n",
                    ),
                    Family::Anthropic => concat!(
                        "event: message_start\n",
                        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"role\":\"assistant\",",
                        "\"content\":[],\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
                        "event: content_block_start\n",
                        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                        "event: content_block_delta\n",
                        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
                        "event: content_block_stop\n",
                        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                        "event: message_delta\n",
                        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
                        "event: message_stop\n",
                        "data: {\"type\":\"message_stop\"}\n\n",
                    ),
                };
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            });
            (format!("http://{addr}/v1"), rx)
        }

        let header = |head: &str, name: &str| -> Option<String> {
            head.lines().find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.eq_ignore_ascii_case(name).then(|| v.trim().to_owned())
            })
        };

        let tools = none();
        let make_request = |family: Family, text: &str| -> Request<'_> {
            let item = Bytes::from(family.user_item(text).unwrap());
            let len = item.len();
            Request {
                model: "m",
                instructions: "test",
                reasoning: None,
                tools: &tools,
                allow_tool_calls: true,
                output_schema: None,
                web_search: false,
                fallback_credit: None,
                effort_marks: false,
                asker: Asker::Waits,
                cache_key: None,
                items: Items::new(len, move || stream::iter([Ok(item.clone())]).boxed()),
                chain: None,
                route: None,
                sent: None,
            }
        };

        let transport = Transport::new(64, 1).unwrap();

        // The body arrives compressed and whole, as the provider reads it.
        for (family, encoding) in [
            (Family::Responses, Encoding::Zstd),
            (Family::Anthropic, Encoding::Gzip),
        ] {
            let text = "a compressible history ".repeat(1000);
            let (url, rx) = spawn_capture_server(family).await;
            let mut provider =
                Provider::new(transport.clone(), family, &url, Some("k".into())).unwrap();
            provider.encoding = Some(encoding);
            let completion = provider
                .complete(make_request(family, &text), |_| async { Ok(()) })
                .await
                .unwrap();
            assert_eq!(completion.items.len(), 1);
            let (head, wire) = rx.await.unwrap();
            assert_eq!(
                header(&head, "content-encoding").as_deref(),
                Some(encoding.name())
            );
            let mut decoded = Vec::new();
            match encoding {
                Encoding::Zstd => decoded = zstd::stream::decode_all(&wire[..]).unwrap(),
                Encoding::Gzip => {
                    flate2::read::GzDecoder::new(&wire[..])
                        .read_to_end(&mut decoded)
                        .unwrap();
                }
            }
            assert!(wire.len() * 10 < decoded.len());
            let parsed: Value = serde_json::from_slice(&decoded).unwrap();
            let said = match family {
                Family::Responses => &parsed["input"][1]["content"][0]["text"],
                Family::Anthropic => &parsed["messages"][0]["content"][0]["text"],
            };
            assert_eq!(said, &Value::String(text));
        }

        // A short body is sent as it is.
        {
            let (url, rx) = spawn_capture_server(Family::Responses).await;
            let mut provider =
                Provider::new(transport.clone(), Family::Responses, &url, Some("k".into()))
                    .unwrap();
            provider.encoding = Some(Encoding::Zstd);
            provider
                .complete(make_request(Family::Responses, "short"), |_| async {
                    Ok(())
                })
                .await
                .unwrap();
            let (head, wire) = rx.await.unwrap();
            assert_eq!(header(&head, "content-encoding"), None);
            let parsed: Value = serde_json::from_slice(&wire).unwrap();
            assert_eq!(parsed["input"][1]["content"][0]["text"], "short");
        }
    }

    #[tokio::test]
    async fn a_gzipped_event_stream_is_read_event_by_event() {
        use std::io::Write;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (got_first_tx, got_first_rx) = tokio::sync::oneshot::channel::<()>();
        let (accept_tx, accept_rx) = tokio::sync::oneshot::channel::<String>();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let header_end = loop {
                let mut tmp = [0u8; 4096];
                let n = socket.read(&mut tmp).await.unwrap();
                assert!(n > 0);
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
            let _ = accept_tx.send(head);

            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\n\
                      content-type: text/event-stream\r\n\
                      content-encoding: gzip\r\n\
                      transfer-encoding: chunked\r\n\
                      connection: close\r\n\r\n",
                )
                .await
                .unwrap();

            let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            gz.write_all(
                b"event: response.output_text.delta\n\
                  data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"first\"}\n\n",
            )
            .unwrap();
            gz.flush().unwrap();
            let chunk1 = std::mem::take(gz.get_mut());
            assert!(!chunk1.is_empty());
            socket
                .write_all(format!("{:x}\r\n", chunk1.len()).as_bytes())
                .await
                .unwrap();
            socket.write_all(&chunk1).await.unwrap();
            socket.write_all(b"\r\n").await.unwrap();
            socket.flush().await.unwrap();

            // Do NOT send event #2 until the client proves it already decoded
            // and delivered event #1 from the compressed stream.
            tokio::time::timeout(Duration::from_secs(5), got_first_rx)
                .await
                .expect("first SSE event must arrive before server sends second event")
                .unwrap();

            gz.write_all(
                b"event: response.output_text.delta\n\
                  data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"second\"}\n\n\
                  event: response.completed\n\
                  data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r_gz\",\"status\":\"completed\",\
                  \"output\":[{\"type\":\"message\",\"role\":\"assistant\",\
                  \"content\":[{\"type\":\"output_text\",\"text\":\"firstsecond\"}]}],\
                  \"usage\":{\"input_tokens\":5,\"output_tokens\":2}}}\n\n",
            )
            .unwrap();
            let chunk2 = gz.finish().unwrap();
            socket
                .write_all(format!("{:x}\r\n", chunk2.len()).as_bytes())
                .await
                .unwrap();
            socket.write_all(&chunk2).await.unwrap();
            socket.write_all(b"\r\n0\r\n\r\n").await.unwrap();
            socket.flush().await.unwrap();
        });

        let transport = Transport::new(64, 1).unwrap();
        let provider = Provider::new(
            transport,
            Family::Responses,
            &format!("http://{addr}/v1"),
            None,
        )
        .unwrap();
        let tools = none();
        let request = Request {
            model: "m",
            instructions: "",
            reasoning: None,
            tools: &tools,
            allow_tool_calls: true,
            output_schema: None,
            web_search: false,
            fallback_credit: None,
            effort_marks: false,
            asker: Asker::Waits,
            cache_key: None,
            items: Items::empty(),
            chain: None,
            route: None,
            sent: None,
        };
        let mut notify = Some(got_first_tx);
        let mut seen = Vec::new();
        let completion = provider
            .complete(request, |delta| {
                if let Delta::Text(_, text) = delta {
                    if text == "first"
                        && let Some(tx) = notify.take()
                    {
                        let _ = tx.send(());
                    }
                    seen.push(text);
                }
                async { Ok(()) }
            })
            .await
            .unwrap();
        assert_eq!(seen, vec!["first", "second"]);
        assert_eq!(completion.items.len(), 1);
        let item: Value = serde_json::from_slice(&completion.items[0]).unwrap();
        assert_eq!(item["content"][0]["text"], "firstsecond");

        let head = accept_rx.await.unwrap().to_ascii_lowercase();
        let accept_encoding = head
            .lines()
            .find_map(|l| l.strip_prefix("accept-encoding:"))
            .expect("client must advertise Accept-Encoding");
        assert!(accept_encoding.contains("gzip"), "{accept_encoding}");
        assert!(accept_encoding.contains("zstd"), "{accept_encoding}");
    }
}
