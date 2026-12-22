//! `exec`, the one tool through which agents reach the MCP servers in
//! `[sonny.mcp_servers]`: the model writes JavaScript, the tool host runs it
//! in QuickJS with each server's tools as `tools.mcp__SERVER__TOOL`, and
//! only what the script passes to `text()` or `image()` comes back. The
//! contract is Codex's code mode, word for word where it fits, since the
//! models already write it; Pi's code mode keeps the same names. As in
//! Codex, the script is not approved as a whole: each call of a tool that
//! its server's `approval_mode` says asks first goes to the agent's gate,
//! and the script's time stops while it waits. A script the tool host
//! was running when it stopped runs on from where it was once a host takes
//! its call again, as Pi Durable's code mode does (`journal`).
pub mod journal;
/// The daemon's own check of a call's arguments, compiled here from its
/// file, so a script's call is refused by the rules, and in the words, a
/// direct one is.
#[path = "../../src/tools/schema.rs"]
mod schema;

use crate::config_file::McpServer;
use crate::mcp::{Hub, Known, Servers};
use agent_client::Client;
use journal::{Claim, Given, Journal};
use rquickjs::{Context, Function, Runtime};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const NAME: &str = "exec";

/// Codex's grammar for `exec`: the source, after an optional options line.
const GRAMMAR: &str = r#"start: pragma_source | plain_source
pragma_source: PRAGMA_LINE NEWLINE SOURCE
plain_source: SOURCE

PRAGMA_LINE: /[ \t]*\/\/ @exec:[^\r\n]*/
NEWLINE: /\r?\n/
SOURCE: /[\s\S]+/
"#;

const PRAGMA: &str = "// @exec:";

/// A script's memory, and the time its JavaScript may run unless its
/// options line says less.
const MEMORY: usize = 256 << 20;
pub const TIMEOUT: Duration = Duration::from_secs(600);
/// How long a script runs before `exec` hands it back still running,
/// unless its options line says otherwise: Codex's
/// `DEFAULT_CODE_MODE_EXEC_YIELD_TIME_MS`.
const YIELD_TIME: Duration = Duration::from_secs(30);
/// Past any call's own time: a bound on one that has none.
const CALL_BOUND: Duration = Duration::from_secs(24 * 3600);
/// The fewest scripts alive at once in the tool host, running or waiting:
/// Codex's `MAX_ACTIVE_CELLS`, its host's one bound, shared by every agent.
const LIVE: usize = 2_048;
/// What a waiting script holds: about 220 KiB measured, rounded up.
const SCRIPT_COST: usize = 256 << 10;
/// Scripts alive at once: as many as an eighth of the machine's memory
/// holds at [`SCRIPT_COST`], as Linux bounds its threads by their stacks
/// (`set_max_threads`), at least [`LIVE`], and at most half the files the
/// host may hold open, since each keeps its journal open. One past it is
/// refused at once, as Codex's is, never kept waiting.
static ALIVE: std::sync::LazyLock<tokio::sync::Semaphore> =
    std::sync::LazyLock::new(|| tokio::sync::Semaphore::new(live(memory(), open_files())));

fn live(memory: usize, open_files: usize) -> usize {
    (memory / 8 / SCRIPT_COST).min(open_files / 2).max(LIVE)
}

/// The machine's physical memory in bytes.
fn memory() -> usize {
    // SAFETY: sysconf reads system constants.
    let (pages, size) = unsafe {
        (
            libc::sysconf(libc::_SC_PHYS_PAGES),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    usize::try_from(pages)
        .unwrap_or(0)
        .saturating_mul(usize::try_from(size).unwrap_or(0))
}

/// How many files this process may hold open.
fn open_files() -> usize {
    // SAFETY: a zeroed rlimit is valid; getrlimit fills it.
    let mut limit: libc::rlimit = unsafe { std::mem::zeroed() };
    // SAFETY: a valid pointer to an rlimit this function owns.
    match unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } {
        0 => usize::try_from(limit.rlim_cur).unwrap_or(usize::MAX),
        _ => 0,
    }
}
/// What a script past [`ALIVE`]'s bound answers: Codex's words, of its cells.
const TOO_MANY: &str = "code-mode host has too many active scripts";

/// A script's place among those alive, or [`TOO_MANY`] at once.
fn admit(
    alive: &'static tokio::sync::Semaphore,
) -> Result<tokio::sync::SemaphorePermit<'static>, String> {
    alive.try_acquire().map_err(|_| TOO_MANY.to_owned())
}
/// The longest pause between two of a script's interrupt checks that is
/// still one stretch of running JavaScript.
const RUNNING_GAP: Duration = Duration::from_millis(50);
/// The output a script returns, in tokens of about four bytes, unless its
/// options line says otherwise.
const OUTPUT_TOKENS: usize = 10_000;
/// The most bytes of output a script keeps in memory while it runs,
/// outside its memory cap, whatever its budget: past them, its first and
/// last halves, as Codex keeps a command's. The whole goes to a file.
const OUTPUT_BYTES: usize = 1 << 20;
/// A script's tool calls in flight at once; the rest wait their turn, so
/// the results held outside its memory cap are at most these many of
/// `RESULT_BYTES`.
const CALLS: usize = 8;
/// The bytes of servers' own words and tool declarations the description
/// holds, about 3,000 tokens as Pi's code mode allows; the rest are found
/// from the script. Bounded whole, since the daemon caps an agent's
/// declared tools and a description past it leaves the agent without them.
pub const DECLARATIONS: usize = 12_000;

/// The most of one server's own words the description holds, so one
/// server's long instructions leave room for the others'.
const ABOUT: usize = 1_500;

const DESCRIPTION: &str = r#"Run JavaScript code to orchestrate/compose MCP tool calls
- Evaluates the provided JavaScript code in a fresh QuickJS context as the body of an async function, so `await` works at the top level.
- The tools of the MCP servers below are on the global `tools` object, as `await tools.mcp__<server>__<tool>(args)`. Tool names are exposed as normalized JavaScript identifiers.
- A tool takes an object of arguments and resolves to its MCP `CallToolResult`; a call that fails rejects with an `Error` saying why. Run independent calls together with `Promise.all`.
- Runs raw JavaScript -- no Node, no file system, no network access, no console.
- Accepts raw JavaScript source text, not JSON, quoted strings, or markdown code fences.
- Only what the script passes to `text()` and `image()` is returned to you.
- You may optionally start the tool input with a first-line pragma like `// @exec: {"yield_time_ms": 10000, "max_output_tokens": 1000}`.
- `yield_time_ms` asks `exec` to yield early if the script is still running. Defaults to 30000 ms.
- `max_output_tokens` sets the token budget for `exec` results. Defaults to 10000 tokens; longer output keeps its start and end, and is saved whole to a file the result names. Print data you want on disk, then decode or move that file with the shell.
- `timeout_ms` ends the script once its JavaScript has run that many milliseconds; time spent awaiting a tool does not count. Defaults to 600000, the most it may run.
- A script still running when it yields answers with its `proc:N` handle and its output so far, and runs on. `wait` on the handle for its whole result when it ends, work on something else meanwhile, or `wait` with `terminate: true` to stop it.
- When the JS code is fully evaluated, its context ends and unawaited promises are silently discarded.

- Global helpers:
- `exit()`: Immediately ends the current script successfully (like an early return from the top level).
- `text(value: string | number | boolean | undefined | null)`: Appends a text item. Non-string values are stringified with `JSON.stringify(...)` when possible.
- `image(imageUrlOrItem: string | { image_url: string } | ImageContent)`: Appends an image item, which you see in order with the text. `image_url` should be a base64-encoded `data:` URL of a PNG, JPEG, GIF or WebP. To forward an MCP tool image, pass an individual `ImageContent` block from `result.content`, for example `image(result.content[0])`. A result holds up to 20 images, 5 MB together; one larger than 1568 pixels on its longest side is scaled down.
- `store(key: string, value: any)`: stores a serializable value under a string key for later `exec` calls by the same agent.
- `load(key: string)`: returns the stored value for a string key, or `undefined` if it is missing.
- `setTimeout(callback: () => void, delayMs?: number)`: schedules a callback to run later and returns a timeout id. Pending timeouts do not keep `exec` alive by themselves; await an explicit promise if you need to wait for one.
- `clearTimeout(timeoutId?: number)`: cancels a timeout created by `setTimeout`.
- `ALL_TOOLS`: metadata for the enabled nested tools as `{ name, description }` entries.
- `yield_control()`: yields the accumulated output to the model immediately while the script keeps running.

Some nested tools may be omitted from this description. They are still available on the global `tools` object and listed in `ALL_TOOLS`.

Use `await tools.tool_search({query: "...", limit: 8})` for BM25-ranked discovery of tools, a tool named exactly first (up to `limit` matches; 8 by default). It returns `{tools: [{name, description}]}` with callable names and full TypeScript declarations. Print results with `text()` and inspect unfamiliar declarations before calling `tools[result.name](arguments)` in a later execution."#;

/// In code mode, the agent's own tools on `tools`: its shell and file
/// tools, which its model is shown only here, and its agent tools, which
/// it keeps as direct calls too unless the person keeps them for scripts
/// (`{AGENTS_ONLY}`, `{AGENTS_SAME}`). The daemon runs each call as a step of
/// the `exec` call, decided and recorded as the same call from the model
/// would be.
const DAEMON_TOOLS: &str = r#"# This agent's own tools
Your shell and file tools are on `tools` too, and only there: `tools.shell`, `tools.write_stdin`, `tools.read`, `tools.write`, `tools.edit`, `tools.apply_patch` and `tools.web_fetch`, as far as you have them. Each runs as its own call would, in your folder, under the same rules, sandbox and approvals, and resolves to what the tool returns, as its declaration says: `tools.shell` to how its command ended, each stream whole: one too large for the reply is `null`, and `stdout_file` or `stderr_file` names the file that holds it, or `stdout_artifact` or `stderr_artifact` its copy for `tools.read`'s `artifact`, with `stdout_dropped` or `stderr_dropped` counting the bytes none holds; `tools.read`, `tools.write`, `tools.edit` and `tools.apply_patch` to their text, and a picture `tools.read` reads to a `CallToolResult` whose image block `image()` takes. A call that fails, not approved or with an error of the tool's, rejects with an `Error` saying why; a command that exits non-zero still resolves, with its `exit_code`. A command runs until it exits, unless its `timeout_ms` ends it, and the script's time stops meanwhile; one runs at a time. With `background: true` it starts apart and resolves at once with its `proc:N` `handle`, which you `wait` on as a direct call's: hand the handle back with `text()`. With `detach: true` it resolves at once with its `handle` and `pid`, and outlives your turn. With `tty: true` it runs in a terminal and resolves with what it wrote within `yield_time_ms`, its `output`, and its `handle` while it runs, which `tools.write_stdin` types into, reads or kills. `ALL_TOOLS` has their full declarations and descriptions.
Your agent tools are on `tools` too{AGENTS_ONLY}: `tools.send_message`, `tools.list_agents`, `tools.pause_agents`, `tools.spawn_agent`, `tools.close_agent` and `tools.interrupt_agent`, as far as you have them, each resolving to the object it returns. {AGENTS_SAME}
```ts
declare const tools: {
  {SHELL}
  write_stdin(args: { handle: string; chars?: string; yield_time_ms?: number; kill?: boolean }): Promise<{TERMINAL}>;
  read(args: { path: string; offset?: number; limit?: number }): Promise<string | CallToolResult>;
  write(args: { path: string; content: string }): Promise<string>;
  edit(args: { path: string; old: string; new: string; replace_all?: boolean }): Promise<string>;
  apply_patch(args: { input: string }): Promise<string>;
  web_fetch(args: { url: string }): Promise<{FETCHED}>;
  send_message(args: { to: string; message: string; schema?: { [key: string]: unknown }; quote?: string[]; replaces?: string; request_id?: string }): Promise<{AGENT}>;
  list_agents(args: { name?: string; running?: boolean; closed?: boolean; approvals?: boolean; record?: boolean; usage?: boolean; since_ms?: number; until_ms?: number; after?: string | number; limit?: number }): Promise<{AGENT}>;
  pause_agents(args: { reason: string }): Promise<{AGENT}>;
  spawn_agent(args: { name: string; message: string; instructions?: string; profile?: string; model?: string; effort?: string; fork?: boolean; checkpoint?: number; expire_ms?: number; workspace?: string; settings?: { [key: string]: unknown }; budget_tokens?: number; budget_counts?: "tokens" | "work"; turn_budget_tokens?: number; compaction_instructions?: string; compaction_model?: string; fallback?: string; approve?: string[]; approver?: string; approve_expire_ms?: number; quote?: string[]; schema?: { [key: string]: unknown }; request_id?: string }): Promise<{AGENT}>;
  close_agent(args: { name?: string; names?: string[]; no_turn_since_ms?: number; after?: string; limit?: number }): Promise<{AGENT}>;
  interrupt_agent(args: { name: string }): Promise<{AGENT}>;
};
```"#;

/// `tools.shell` in [`DAEMON_TOOLS`], for an agent that works in a sandbox
/// and one that doesn't.
const SHELL: &str = "shell(args: { command: string; workdir?: string; timeout_ms?: number; background?: boolean; detach?: boolean; tty?: boolean; yield_time_ms?: number }): Promise<{SHELL_RESULT}>;";

/// `tools.shell` for an agent in a sandbox, with the fields that ask to
/// leave it, in Codex's words, as its daemon declares them on the same
/// call made directly.
const SHELL_ESCALATING: &str = r#"shell(args: {
    command: string;
    workdir?: string;
    timeout_ms?: number;
    background?: boolean;
    detach?: boolean;
    tty?: boolean;
    yield_time_ms?: number;
    // Sandbox permissions for the command. Set to "require_escalated" to request running without sandbox restrictions; defaults to "use_default".
    sandbox_permissions?: "use_default" | "require_escalated";
    // Only set if sandbox_permissions is "require_escalated". Request approval from the user to run this command outside the sandbox. Phrased as a simple question that summarizes the purpose of the command as it relates to the task at hand - e.g. 'Do you want to fetch and pull the latest version of this git branch?'
    justification?: string;
    // Reusable approval prefix for `command`, only with `sandbox_permissions: "require_escalated"`; for example ["git", "pull"].
    prefix_rule?: string[];
  }): Promise<{SHELL_RESULT}>;"#;

/// What a script's call of the agent's own tool `name` resolves to, as
/// its declaration says: the object it answers, as Codex declares a
/// tool's output schema, or its text; `unknown` for one whose answer has
/// no one shape, as Codex declares a tool with no output schema.
fn resolves_to(name: &str) -> &'static str {
    match name {
        "shell" => SHELL_RESULT,
        "write_stdin" => TERMINAL,
        "read" => "string | CallToolResult",
        "write" | "edit" | "apply_patch" => "string",
        "web_fetch" => FETCHED,
        "send_message" | "list_agents" | "pause_agents" | "spawn_agent" | "close_agent"
        | "interrupt_agent" => AGENT,
        _ => "unknown",
    }
}

/// How a command `tools.shell` ran ended, or, started apart, its handle.
const SHELL_RESULT: &str = "{ stdout?: string | null; stderr?: string | null; exit_code?: number | null; success?: boolean; timed_out?: boolean; wall_time_ms?: number; stdout_file?: string; stderr_file?: string; stdout_artifact?: string; stderr_artifact?: string; stdout_dropped?: number; stderr_dropped?: number; handle?: string; pid?: number; output?: string; running?: boolean }";

/// What a terminal wrote, and its handle while it runs or how it ended.
const TERMINAL: &str = "{ output?: string; handle?: string; running?: boolean; exit_code?: number | null; [key: string]: unknown }";

/// A fetched page.
const FETCHED: &str = "{ url: string; status: number; content_type: string; text: string; title?: string; cut?: string }";

/// What an agent tool answers, as its description says.
const AGENT: &str = "{ [key: string]: unknown }";

/// Sonny's tools that code mode keeps for scripts, as Codex nests a
/// client's tools in `exec`: what an agent keeps, finds and does beside
/// the conversation. Shown still are those that reach the person or other
/// agents (`ask`, the agent and task tools) and end a turn, as Codex keeps
/// `request_user_input` and its multi-agent tools direct. In the order
/// `exec` declares them in full while [`SONNYS`] holds them: the small
/// ones called most first.
pub const NESTED: [&str; 12] = [
    crate::reactions::TOOL,
    crate::plan::TOOL,
    crate::served::MEMORY,
    crate::live::TOOL,
    crate::served::SHOW,
    crate::problems::TOOL,
    crate::margin::TOOL,
    crate::served::AUTOMATIONS,
    crate::served::FOLLOWS,
    crate::served::COMMONS,
    crate::served::BROWSER,
    crate::served::DESKTOP,
];

/// The agent and task tools `[sonny] agent_tools_in_scripts` keeps for
/// scripts too, as Codex's `multi_agent_tools_in_code_mode` does its
/// multi-agent tools.
pub const AGENT_TOOLS: [&str; 11] = [
    "send_message",
    "list_agents",
    "pause_agents",
    "spawn_agent",
    "close_agent",
    "interrupt_agent",
    crate::served::START,
    crate::served::REMOVE,
    crate::served::WORKFLOW,
    crate::served::PROJECT,
    crate::asks::CLOSE,
];

/// The `steps_only` setting `config` gives Sonny's agents: in code mode,
/// the daemon's shell and file tools and [`NESTED`], kept for `exec`, and
/// [`AGENT_TOOLS`] when the person keeps those for scripts too; otherwise
/// none, so an agent made by one in code mode shows its tools again.
pub fn steps_only(config: &crate::config_file::Config) -> Value {
    json!(nested(config))
}

/// The tools `config` keeps for scripts, `"*"` for the daemon's shell and
/// file tools: those [`steps_only`] names.
pub fn nested(config: &crate::config_file::Config) -> Vec<&'static str> {
    if !config.sonny.code_mode {
        return Vec::new();
    }
    let agents = config.sonny.agent_tools_in_scripts;
    (["*"].into_iter())
        .chain(NESTED)
        .chain(AGENT_TOOLS.into_iter().filter(|_| agents))
        .collect()
}

/// The MCP result types the declarations name, after Codex's.
const TYPES: &str = r#"Shared MCP Types:
```ts
type TextContent = { type: "text"; text: string; };
type ImageContent = { type: "image"; data: string; mimeType: string; };
type AudioContent = { type: "audio"; data: string; mimeType: string; };
type ResourceLink = { type: "resource_link"; uri: string; name: string; description?: string; mimeType?: string; };
type EmbeddedResource = { type: "resource"; resource: { uri: string; mimeType?: string; text?: string; blob?: string; }; };
type ContentBlock = TextContent | ImageContent | AudioContent | ResourceLink | EmbeddedResource;
type CallToolResult<TStructured = { [key: string]: unknown }> = {
  content: ContentBlock[];
  isError?: boolean;
  structuredContent?: TStructured;
  [key: string]: unknown;
};
```"#;

/// `exec`, declared for every agent while the person has servers on or
/// code mode is, or `None`: its description lists the servers, with the
/// tools they last listed, and in code mode the agent's own tools it
/// reaches only here, of `sonnys`, Sonny's other tools, those [`nested`]
/// names. An agent that `escalates`, one in a sandbox, is shown
/// `tools.shell`'s fields for leaving it, as its daemon shows them on a
/// direct call.
pub fn tool(escalates: bool, sonnys: &[Value]) -> Option<Value> {
    let config = crate::config_file::load().ok()?;
    let nested = nested(&config);
    let code = config.sonny.code_mode.then(|| Code {
        sonnys: (nested.iter())
            .filter_map(|name| sonnys.iter().find(|tool| tool["name"] == *name))
            .collect(),
        agent_tools: config.sonny.agent_tools_in_scripts,
    });
    let servers = config.sonny.mcp_servers;
    let servers: Servers = servers.into_iter().filter(|(_, s)| s.enabled).collect();
    // The machines linked here that lend servers of their own.
    let machines: Vec<crate::link::Machine> = (crate::link::machines().into_iter())
        .filter(|machine| !machine.servers.is_empty())
        .collect();
    let code_mode = code.is_some();
    if servers.is_empty() && machines.is_empty() && !code_mode {
        return None;
    }
    // Those that run the agent's own shell and file tools.
    let shells: Vec<crate::link::Machine> = match code_mode {
        true => (crate::link::machines().into_iter())
            .filter(|machine| machine.shell.is_some())
            .collect(),
        false => Vec::new(),
    };
    let cache = crate::mcp::cache_dir();
    let known: BTreeMap<String, Known> = servers
        .iter()
        .map(|(name, config)| {
            let known = cache
                .as_deref()
                .and_then(|cache| crate::mcp::kept(cache, name, config));
            (name.clone(), known.unwrap_or_default())
        })
        .collect();
    Some(json!({
        "name": NAME,
        "description": description(&servers, &known, &machines, &shells, code.as_ref(), escalates),
        "parameters": {
            "type": "object",
            "properties": {"input": {"type": "string",
                "description": "Raw JavaScript, optionally after a `// @exec:` options line."}},
            "required": ["input"],
            "additionalProperties": false
        },
        "grammar": GRAMMAR,
        "answered_by": crate::served::TAG,
        "expire_ms": TIMEOUT.as_millis() as u64,
        // The agent's gate judges the script's calls, not the script.
        "steps": true,
        // A script may run for minutes: it hands its call back at its
        // yield_time_ms or yield_control(), as Codex's exec yields.
        "yields": true,
    }))
}

/// The tool's description: Codex's, then each server with its tools'
/// declarations while they fit, then each linked machine's.
fn description(
    servers: &Servers,
    known: &BTreeMap<String, Known>,
    machines: &[crate::link::Machine],
    shells: &[crate::link::Machine],
    code: Option<&Code>,
    escalates: bool,
) -> String {
    let mut sections = vec![DESCRIPTION.to_owned(), TYPES.to_owned()];
    if let Some(code) = code {
        let shell = match escalates {
            true => SHELL_ESCALATING,
            false => SHELL,
        };
        let (only, same) = match code.agent_tools {
            true => (
                ", and only there",
                "Each is the same call as its direct one would be.",
            ),
            false => (
                "",
                "Each is the same call as its direct one, which you still have.",
            ),
        };
        sections.push(
            (DAEMON_TOOLS.replace("{SHELL}", shell))
                .replace("{SHELL_RESULT}", SHELL_RESULT)
                .replace("{TERMINAL}", TERMINAL)
                .replace("{FETCHED}", FETCHED)
                .replace("{AGENT}", AGENT)
                .replace("{AGENTS_ONLY}", only)
                .replace("{AGENTS_SAME}", same),
        );
        if !shells.is_empty() {
            sections.push(elsewhere(shells));
        }
        if !code.sonnys.is_empty() {
            sections.push(sonnys(&code.sonnys));
        }
    }
    let mut left = DECLARATIONS;
    let mut omitted = 0;
    let mut collided = Vec::new();
    collided.extend(declare(
        servers,
        known,
        &mut sections,
        &mut left,
        &mut omitted,
    ));
    for machine in machines {
        let name = &machine.name;
        sections.push(format!(
            "# On {name}\nThese servers are on {name}, another machine of the person's: start a script with `// @exec: {{\"machine\": \"{name}\"}}` to run it there, against them alone. A script runs on one machine, and {name} answers only while it is connected."
        ));
        let (servers, known): (Servers, BTreeMap<String, Known>) = (machine.servers.iter())
            .map(|(server, lent)| {
                let config = crate::config_file::McpServer {
                    description: lent.description.clone(),
                    enabled: true,
                    ..Default::default()
                };
                let known = Known {
                    tools: lent.tools.as_slice().into(),
                    ..Known::default()
                };
                ((server.clone(), config), (server.clone(), known))
            })
            .unzip();
        collided.extend(declare(
            &servers,
            &known,
            &mut sections,
            &mut left,
            &mut omitted,
        ));
    }
    if omitted > 0 {
        sections.push(format!("{omitted} more tools are in `ALL_TOOLS`."));
    }
    sections.extend(collided);
    sections.join("\n\n")
}

/// What code mode gives an agent's `exec`: Sonny's tools it reaches only
/// from scripts, and whether its agent tools are among them.
struct Code<'a> {
    sonnys: Vec<&'a Value>,
    agent_tools: bool,
}

/// The bytes of declarations of Sonny's tools kept for scripts that
/// `exec`'s description holds, beside a line for each: with its servers'
/// at their most, both its texts stay within the daemon's bound on a set.
const SONNYS: usize = 6_500;

/// The section on `tools`, Sonny's tools the agent reaches only from
/// scripts, in [`NESTED`]'s order then [`AGENT_TOOLS`]': each one's
/// heading, description and declaration, as Codex writes every nested
/// tool into `exec`'s, while [`SONNYS`] holds them, and a line with the
/// first sentence of what it does for each of the rest.
fn sonnys(tools: &[&Value]) -> String {
    let mut section = "# Your other tools\nThese tools of yours are on `tools` too, and only there, as far as you have them. Each is the same call as its direct one would be, and resolves to what the tool returns: the object it answers, or else its text, or, with pictures, a `CallToolResult` whose image blocks `image()` takes; one that fails rejects with an `Error` saying why. What one shows the person shows as it would from a direct call. `ALL_TOOLS` has the full declarations of those listed here by a line.".to_owned();
    let (mut left, mut declared) = (SONNYS, String::new());
    for tool in tools {
        let Some((name, _, entry)) = own_tool(tool, Runs::Sonny) else {
            continue;
        };
        let text = entry["description"].as_str().unwrap_or_default();
        if text.len() <= left {
            left -= text.len();
            declared.push_str(&format!("\n\n{text}"));
            continue;
        }
        let about = tool["description"].as_str().unwrap_or_default().trim();
        let first = match about.find(". ") {
            Some(end) => &about[..=end],
            None => about.lines().next().unwrap_or_default(),
        };
        section.push_str(&format!("\n- `tools.{name}`: {first}"));
    }
    section + &declared
}

/// What [`DAEMON_TOOLS`] adds for `shells`, the machines linked here that
/// run the agent's own shell and file tools.
fn elsewhere(shells: &[crate::link::Machine]) -> String {
    let mut section = "# On other machines\n`tools.shell`, `tools.read`, `tools.write`, `tools.edit` and `tools.apply_patch` also take `machine`, the name of another machine of the person's, to run the call there: decided here as the same call would be, then run in that machine's sandbox, in the foreground, never leaving it. Paths are that machine's; relative ones start where it says. A machine answers only while it is connected.".to_owned();
    for machine in shells {
        let Some(shell) = &machine.shell else {
            continue;
        };
        let writes = match shell.writable.is_empty() {
            true => "reads only, writing nothing".to_owned(),
            false => format!("writes only {}", shell.writable.join(", ")),
        };
        let network = match shell.network {
            true => "commands reach the network",
            false => "commands reach no network",
        };
        section.push_str(&format!(
            "\n- `{}`: starts in {}, {writes}; {network}.",
            machine.name, shell.start
        ));
    }
    section
}

/// Each of `servers` with its tools' declarations while `left` holds them,
/// added to `sections`; why the tools two would share a name are left out.
fn declare(
    servers: &Servers,
    known: &BTreeMap<String, Known>,
    sections: &mut Vec<String>,
    left: &mut usize,
    omitted: &mut usize,
) -> Vec<String> {
    let collided = collisions(
        known
            .iter()
            .map(|(name, known)| (name.as_str(), &known.tools[..])),
    );
    for (name, config) in servers {
        let known = &known[name];
        let mut section = format!("## {name}");
        if let Some(about) = config
            .description
            .as_deref()
            .or(known.instructions.as_deref())
        {
            let about = cut(about.trim(), ABOUT.min(*left));
            *left -= about.len();
            if !about.is_empty() {
                section.push('\n');
                section.push_str(&about);
            }
        }
        // Not listed yet: one that offers events alone was.
        if known.tools.is_empty() && known.events.is_empty() {
            section.push_str("\nIts tools are listed in `ALL_TOOLS` once it starts.");
        }
        let events = offered(name, &known.events);
        if !events.is_empty() && events.len() <= *left {
            *left -= events.len();
            section.push_str(&events);
        }
        sections.push(section);
        for tool in known.tools.iter() {
            let id = identifier(name, tool["name"].as_str().unwrap_or_default());
            if collided.contains_key(&id) {
                continue;
            }
            let declared = declaration(name, tool);
            if declared.len() > *left {
                *omitted += 1;
                continue;
            }
            *left -= declared.len();
            sections.push(declared);
        }
    }
    collided.into_values().collect()
}

/// What a server's section says of the events it offers: their names,
/// and how an agent hears them; nothing when it offers none.
fn offered(server: &str, events: &[Value]) -> String {
    let names: Vec<&str> = events.iter().filter_map(|e| e["name"].as_str()).collect();
    match names.is_empty() {
        true => String::new(),
        false => format!(
            "\nIts events, heard by following `{source}:EVENT` with the `follows` tool, which \
             says what each takes as `{{\"source\": \"{source}\"}}`: {}.",
            names.join(", "),
            source = format_args!("{}{server}", crate::mcp::SOURCE),
        ),
    }
}

/// `text` within `most` bytes: whole, or cut at a character and marked so.
fn cut(text: &str, most: usize) -> String {
    const MARK: &str = " …";
    if text.len() <= most {
        return text.to_owned();
    }
    let Some(room) = most.checked_sub(MARK.len()) else {
        return String::new();
    };
    let end = (0..=room)
        .rev()
        .find(|&n| text.is_char_boundary(n))
        .unwrap_or(0);
    match end {
        0 => String::new(),
        _ => format!("{}{MARK}", text[..end].trim_end()),
    }
}

/// The identifiers two or more tools of `listings` would share, each with
/// why neither is on `tools`: one would silently take the other's place.
fn collisions<'a>(
    listings: impl Iterator<Item = (&'a str, &'a [Value])>,
) -> BTreeMap<String, String> {
    let mut named: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (server, tools) in listings {
        for tool in tools {
            let name = tool["name"].as_str().unwrap_or_default();
            (named.entry(identifier(server, name)).or_default()).push(format!("{server}'s {name}"));
        }
    }
    (named.into_iter())
        .filter(|(_, tools)| tools.len() > 1)
        .map(|(id, tools)| {
            let why = format!(
                "`{id}` would name {}, so none of them is on `tools`: rename a server or turn a tool off.",
                tools.join(" and ")
            );
            (id, why)
        })
        .collect()
}

/// A tool as the script calls it: `mcp__SERVER__TOOL`, made an identifier.
pub fn identifier(server: &str, tool: &str) -> String {
    let raw = format!("mcp__{server}__{tool}");
    let mut id: String = raw
        .chars()
        .enumerate()
        .map(|(n, c)| match c {
            '_' | '$' => c,
            c if c.is_ascii_alphabetic() || (n > 0 && c.is_ascii_digit()) => c,
            _ => '_',
        })
        .collect();
    if id.is_empty() {
        id.push('_');
    }
    id
}

/// One tool's heading, description and TypeScript declaration, as Codex
/// writes them.
fn declaration(server: &str, tool: &Value) -> String {
    let name = tool["name"].as_str().unwrap_or_default();
    let id = identifier(server, name);
    let mut text = format!("### `{id}`");
    if let Some(about) = tool["description"]
        .as_str()
        .map(str::trim)
        .filter(|d| !d.is_empty())
    {
        text.push('\n');
        text.push_str(about);
    }
    let input = typescript(&tool["inputSchema"]);
    let output = match tool.get("outputSchema") {
        Some(schema) if schema.is_object() => format!("CallToolResult<{}>", typescript(schema)),
        _ => "CallToolResult".to_owned(),
    };
    text.push_str(&format!(
        "\n```ts\ndeclare const tools: {{ {id}(args: {input}): Promise<{output}>; }};\n```"
    ));
    text
}

/// A JSON Schema as a TypeScript type, `unknown` for what it cannot say.
pub fn typescript(schema: &Value) -> String {
    Render {
        root: schema,
        refs: 0,
    }
    .render(schema, 0)
}

struct Render<'a> {
    root: &'a Value,
    /// References followed, bounded against cycles.
    refs: usize,
}

impl Render<'_> {
    fn render(&mut self, schema: &Value, depth: usize) -> String {
        let Some(map) = schema.as_object() else {
            return "unknown".into();
        };
        if depth > 8 {
            return "unknown".into();
        }
        if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
            let target = reference
                .strip_prefix('#')
                .and_then(|pointer| self.root.pointer(pointer));
            return match target {
                Some(target) if self.refs < 32 => {
                    self.refs += 1;
                    self.render(target, depth + 1)
                }
                _ => "unknown".into(),
            };
        }
        if let Some(value) = map.get("const") {
            return value.to_string();
        }
        if let Some(values) = map.get("enum").and_then(Value::as_array) {
            return union(values.iter().map(Value::to_string).collect());
        }
        for key in ["anyOf", "oneOf"] {
            if let Some(schemas) = map.get(key).and_then(Value::as_array) {
                return union(schemas.iter().map(|s| self.render(s, depth + 1)).collect());
            }
        }
        if let Some(schemas) = map.get("allOf").and_then(Value::as_array) {
            let parts: Vec<String> = schemas.iter().map(|s| self.render(s, depth + 1)).collect();
            return match parts.len() {
                1 => parts.into_iter().next().unwrap_or_default(),
                _ => parts
                    .iter()
                    .map(|p| format!("({p})"))
                    .collect::<Vec<_>>()
                    .join(" & "),
            };
        }
        match &map.get("type") {
            Some(Value::Array(types)) => union(
                types
                    .iter()
                    .map(|t| {
                        let mut one = map.clone();
                        one.insert("type".into(), t.clone());
                        self.render(&Value::Object(one), depth)
                    })
                    .collect(),
            ),
            Some(Value::String(kind)) => match kind.as_str() {
                "string" => "string".into(),
                "number" | "integer" => "number".into(),
                "boolean" => "boolean".into(),
                "null" => "null".into(),
                "array" => match map.get("items") {
                    Some(items) => format!("Array<{}>", self.render(items, depth + 1)),
                    None => "unknown[]".into(),
                },
                "object" => self.object(map, depth),
                _ => "unknown".into(),
            },
            _ if map.contains_key("properties") => self.object(map, depth),
            _ => "unknown".into(),
        }
    }

    fn object(&mut self, map: &Map<String, Value>, depth: usize) -> String {
        let required: Vec<&str> = (map.get("required").and_then(Value::as_array).into_iter())
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let empty = Map::new();
        let properties = map
            .get("properties")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let described = properties.values().any(|p| p["description"].is_string());
        let mut lines = Vec::new();
        for (name, property) in properties {
            if described {
                for line in property["description"].as_str().unwrap_or_default().lines() {
                    let line = line.trim();
                    if !line.is_empty() {
                        lines.push(format!("// {line}"));
                    }
                }
            }
            let optional = if required.contains(&name.as_str()) {
                ""
            } else {
                "?"
            };
            let key = match is_identifier(name) {
                true => name.clone(),
                false => Value::from(name.as_str()).to_string(),
            };
            lines.push(format!(
                "{key}{optional}: {};",
                self.render(property, depth + 1)
            ));
        }
        match map.get("additionalProperties") {
            Some(Value::Bool(false)) => {}
            Some(Value::Bool(true)) | None if properties.is_empty() => {
                lines.push("[key: string]: unknown;".into())
            }
            Some(extra @ Value::Object(_)) => {
                lines.push(format!("[key: string]: {};", self.render(extra, depth + 1)))
            }
            _ => {}
        }
        match (lines.is_empty(), described) {
            (true, _) => "{}".into(),
            (false, false) => format!("{{ {} }}", lines.join(" ")),
            (false, true) => {
                let pad = "  ".repeat(depth + 1);
                let body: Vec<String> = lines.iter().map(|l| format!("{pad}{l}")).collect();
                format!("{{\n{}\n{}}}", body.join("\n"), "  ".repeat(depth))
            }
        }
    }
}

fn union(parts: Vec<String>) -> String {
    let mut seen: Vec<String> = Vec::new();
    for part in parts {
        if !seen.contains(&part) {
            seen.push(part);
        }
    }
    match seen.len() {
        0 => "never".into(),
        _ => seen.join(" | "),
    }
}

fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c == '_' || c == '$' || c.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c == '$' || c.is_ascii_alphanumeric())
}

/// A script and what its options line asked for.
#[derive(Debug, PartialEq)]
pub struct Script {
    pub code: String,
    pub max_output_tokens: Option<usize>,
    pub timeout_ms: Option<u64>,
    pub yield_time_ms: Option<u64>,
    /// The machine it runs on, over a link, when not this one.
    pub machine: Option<String>,
    /// Shown only the MCP tools whose server marks them `readOnlyHint`:
    /// `sonny mcp exec --read-only`.
    pub read_only: bool,
}

/// The source of an `exec` call, with its options line read off, as
/// Codex reads it.
pub fn parse(input: &str) -> Result<Script, String> {
    if input.trim().is_empty() {
        return Err(
            "exec expects raw JavaScript source text (non-empty). Provide JS only, \
            optionally with first-line `// @exec: {\"yield_time_ms\": 10000, \"max_output_tokens\": 1000}`."
                .into(),
        );
    }
    let (first, rest) = input.split_once('\n').unwrap_or((input, ""));
    let Some(options) = first.trim_start().strip_prefix(PRAGMA) else {
        return Ok(Script {
            code: input.to_owned(),
            max_output_tokens: None,
            timeout_ms: None,
            yield_time_ms: None,
            machine: None,
            read_only: false,
        });
    };
    if rest.trim().is_empty() {
        return Err("exec pragma must be followed by JavaScript source on subsequent lines".into());
    }
    let fields = "supported fields `yield_time_ms`, `max_output_tokens`, `timeout_ms`, `machine` and `read_only`";
    let options: Value = serde_json::from_str(options.trim())
        .map_err(|e| format!("exec pragma must be valid JSON with {fields}: {e}"))?;
    let options = options
        .as_object()
        .ok_or_else(|| format!("exec pragma must be a JSON object with {fields}"))?;
    let mut script = Script {
        code: rest.to_owned(),
        max_output_tokens: None,
        timeout_ms: None,
        yield_time_ms: None,
        machine: None,
        read_only: false,
    };
    for (key, value) in options {
        let number = || {
            value
                .as_u64()
                .ok_or_else(|| format!("exec pragma field `{key}` must be a non-negative integer"))
        };
        match key.as_str() {
            "max_output_tokens" => script.max_output_tokens = Some(number()? as usize),
            "timeout_ms" => script.timeout_ms = Some(number()?),
            "yield_time_ms" => script.yield_time_ms = Some(number()?),
            "machine" => {
                let machine = value
                    .as_str()
                    .ok_or("exec pragma field `machine` must be a machine's name")?;
                script.machine = Some(machine.to_owned());
            }
            "read_only" => {
                script.read_only = value
                    .as_bool()
                    .ok_or("exec pragma field `read_only` must be true or false")?;
            }
            _ => return Err(format!("exec pragma only supports {fields}; got `{key}`")),
        }
    }
    Ok(script)
}

/// `schema`, one of the agent's own tools', as a call of it on another
/// machine takes it: with `machine`, that machine's name, too.
fn on_a_machine(schema: &Value) -> Value {
    let mut schema = schema.clone();
    if let Some(fields) = schema.as_object_mut() {
        let properties = fields.entry("properties").or_insert_with(|| json!({}));
        if let Some(properties) = properties.as_object_mut() {
            properties.insert("machine".into(), json!({"type": "string"}));
        }
    }
    schema
}

/// Where a script's stored values and whole outputs are kept.
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".agent/sonny/exec"))
}

/// A tool the script may call.
#[derive(Clone)]
struct Nested {
    server: String,
    tool: String,
    description: String,
    /// Whether a call of it asks the agent's gate first.
    asks: bool,
    /// What its row in the agent's audit trail says it is.
    facts: Facts,
    /// Who runs it.
    runs: Runs,
    /// The JSON Schema its server declares for its arguments, which the
    /// agent's daemon checks a step against before its gate: for one of
    /// the agent's own tools, the daemon's, which a call of it on another
    /// machine is checked by, `machine` added.
    schema: Option<Arc<Value>>,
}

/// Who runs a script's call of a tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Runs {
    /// Its MCP server, the call told to the agent's daemon first.
    Server,
    /// The agent's daemon, one of its own tools, as a step of the `exec`
    /// call (`run_step`), deciding and recording it itself.
    Daemon,
    /// Sonny, one of the tools it answers for the agent: its daemon
    /// decides and records it as a step of the `exec` call, as the same
    /// call from the model would be, and Sonny runs it as it runs that
    /// call ([`Own`]).
    Sonny,
}

/// Arguments sent with a step that is only recorded: whole up to
/// [`RECORD_BYTES`], as the agent's history keeps them, else
/// `{"cut": FIRST}`, the first characters the audit trail keeps of them,
/// well inside what the daemon takes of a step's.
const RECORD_BYTES: usize = 512 * 1024;
/// The most of what a script read of a step that goes with its end, for
/// the agent's history: the rest is cut, well inside what the daemon takes.
const STEP_OUTPUT: usize = 512 * 1024;
/// `text`, cut to at most `most` bytes at a character's edge.
fn cut_to(mut text: String, most: usize) -> String {
    if text.len() > most {
        let mut end = most;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}
fn recorded(arguments: Value) -> Value {
    let text = arguments.to_string();
    if text.len() <= RECORD_BYTES {
        return arguments;
    }
    json!({"cut": text.chars().take(256).collect::<String>()})
}

/// What a step is, for its row in its agent's audit trail: only what its
/// tool declares. `kind` is the trail's word for the tool; `place` where
/// it runs (on this machine outside any sandbox, or at a service
/// elsewhere); `access` whether it reads or writes, where the tool says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Facts {
    pub kind: &'static str,
    pub place: Option<&'static str>,
    pub access: Option<&'static str>,
}

impl Facts {
    /// Its fields, beside a step's others.
    pub fn into(self, step: &mut Value) {
        step["kind"] = json!(self.kind);
        if let Some(place) = self.place {
            step["place"] = json!(place);
        }
        if let Some(access) = self.access {
            step["access"] = json!(access);
        }
    }

    /// As a step's fields give it, from a machine linked here, or as a
    /// tool's declaration gives its kind.
    pub fn of(step: &Value) -> Facts {
        let word = |field: &str, words: &[&'static str]| {
            step[field]
                .as_str()
                .and_then(|given| words.iter().copied().find(|word| *word == given))
        };
        Facts {
            kind: word("kind", &KINDS).unwrap_or("mcp"),
            place: word("place", &["sandbox", "outside", "external"]),
            access: word("access", &["read", "write", "unknown"]),
        }
    }
}

/// The audit trail's kinds of tool.
const KINDS: [&str; 7] = [
    "shell", "file", "mcp", "browser", "desktop", "agents", "web",
];

/// Where an MCP server's tools run: a server Sonny starts runs on this
/// machine, one it reaches by address elsewhere.
fn mcp_place(server: &crate::config_file::McpServer) -> &'static str {
    match server.url.is_some() {
        true => "external",
        false => "outside",
    }
}

/// What an MCP tool's annotations say it does: reads by `readOnlyHint`,
/// writes when that hint says it doesn't only read or `destructiveHint`
/// says it destroys, and nothing said otherwise.
fn mcp_access(annotations: &Value) -> Option<&'static str> {
    match annotations["readOnlyHint"].as_bool() {
        Some(true) => Some("read"),
        Some(false) => Some("write"),
        None if annotations["destructiveHint"] == true => Some("write"),
        None => None,
    }
}

/// How a step of `name` the daemon answered with `reply` ended: its
/// reply, `{"output", "failed", "parts"?}`, or, refused by its gates or by
/// what ended it first, how and after how long, as a step put to the gate
/// first says.
fn step_ended(name: &str, reply: Value, began: Instant) -> Result<Value, String> {
    match reply["decision"] == "deny" {
        true => Err(not_approved(&format!("tools.{name}"), &reply, began)),
        false => Ok(reply),
    }
}

/// What a script's call of the agent's own tool `name` settles with, from
/// its step's `reply`, as Codex's code mode hands a tool's result: the
/// value it resolves to, as JSON, the object the tool answers or else its
/// text, or, with pictures, a `CallToolResult` holding them as `image()`
/// takes them; or why it rejects, an error the tool answered. How a command
/// ended, `exit_code` and all, is no error, whatever ended it: one that
/// exits non-zero, or that a daemon's stop cut off, with what it wrote; nor
/// is a page that answers 404.
fn settled(name: &str, reply: &Value) -> Result<String, String> {
    let output = reply["output"].as_str().unwrap_or_default();
    // Checked whole without building it: a command's streams run to
    // megabytes, handed on as they came.
    let json =
        output.starts_with('{') && serde_json::from_str::<serde::de::IgnoredAny>(output).is_ok();
    if reply["failed"] == true
        && let Some(error) = error_of(output, json)
    {
        return Err(format!("tools.{name}: {error}"));
    }
    if let Some(parts) = reply["parts"].as_array().filter(|parts| !parts.is_empty()) {
        let text = (!output.is_empty()).then(|| json!({"type": "text", "text": output}));
        let content: Vec<Value> = text.into_iter().chain(parts.iter().map(mcp_part)).collect();
        return Ok(json!({"content": content, "isError": false}).to_string());
    }
    Ok(match json {
        true => output.to_owned(),
        false => Value::from(output).to_string(),
    })
}

/// The error a failed answer of the agent's own tool says: `ERROR:
/// DETAIL` of a JSON one, the text of one that is no JSON. How a command
/// ended, which has its `exit_code`, says none.
fn error_of(output: &str, json: bool) -> Option<String> {
    if !json {
        return Some(output.to_owned());
    }
    let answer: Value = serde_json::from_str(output).ok()?;
    let error = answer["error"]
        .as_str()
        .filter(|_| answer.get("exit_code").is_none())?;
    Some(match answer["detail"].as_str() {
        Some(detail) => format!("{error}: {detail}"),
        None => error.to_owned(),
    })
}

/// Whether a step that answered `ran` failed, and the words a script
/// read of it: its text, a line each, as its step is kept in the agent's
/// history. Pictures are left out.
fn ended(ran: &Result<Value, String>) -> (bool, String) {
    let reply = match ran {
        Ok(reply) => reply,
        Err(error) => return (true, error.clone()),
    };
    let output = reply["output"].as_str().filter(|output| !output.is_empty());
    let texts = (reply["parts"].as_array().into_iter().flatten())
        .filter(|part| part["type"] == "text")
        .filter_map(|part| part["text"].as_str());
    let words: Vec<&str> = output.into_iter().chain(texts).collect();
    (reply["failed"] == true, words.join("\n"))
}

/// Whether a server's call that answered `called` failed, and the words
/// a script read of it: its text blocks, a line each, as its step is kept
/// in the agent's history. Pictures are left out.
fn server_ended(called: &Result<crate::mcp::Called, String>) -> (bool, String) {
    let called = match called {
        Ok(called) => called,
        Err(error) => return (true, error.clone()),
    };
    let Ok(result) = serde_json::from_str::<Value>(&called.json) else {
        return (called.is_error, called.json.clone());
    };
    let texts = (result["content"].as_array().into_iter().flatten())
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str());
    (called.is_error, texts.collect::<Vec<_>>().join("\n"))
}

/// A part of an answer, text or a picture as the daemon gives it, as an
/// MCP content block.
fn mcp_part(part: &Value) -> Value {
    match part["type"].as_str() {
        Some("image") => json!({"type": "image", "data": part["data"],
            "mimeType": part["media_type"]}),
        _ => json!({"type": "text", "text": part["text"]}),
    }
}

/// How long a step took to be decided or ended, from when it was asked.
fn after(began: Instant) -> String {
    format!("after {} s", began.elapsed().as_secs())
}

/// What a step refused says: `called` was not approved, after how long,
/// and the daemon's reason, its gate's verdict or what ended it first.
fn not_approved(called: &str, reply: &Value, began: Instant) -> String {
    format!(
        "{called} was not approved {}: {}",
        after(began),
        reply["reason"].as_str().unwrap_or("denied")
    )
}

/// Whether a step of `tool` runs beside the call's other steps: a command
/// or a read, as Codex runs its commands together and every other tool
/// alone, and as the daemon runs a round's commands and reads together.
/// The rest, a change to files among them, wait for the call's steps in
/// flight to end, and those asked after wait for them.
fn overlaps(tool: &str) -> bool {
    matches!(tool, "shell" | "read")
}

/// Calls answered in this process, so two answerings of one call differ.
static ANSWERINGS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The `exec` call a script answers, whose steps its calls are: where a
/// call that asks first is put to the agent's gate.
pub struct Steps {
    via: Via,
    /// This answering of the call, so its steps' ids are its own: a tool
    /// host that restarts and answers the same call again never repeats
    /// one, which the agent's judge would take as reviewed already.
    run: String,
    next: std::sync::atomic::AtomicU64,
    /// The call's steps in flight: those that overlap share it, any other
    /// holds it alone ([`overlaps`]).
    flying: tokio::sync::RwLock<()>,
    /// A call a command made, through `sonny mcp exec`: its script is
    /// shown the MCP tools alone and is never handed back.
    commanded: bool,
    /// Sonny's own tools the agent has, which its script calls as steps.
    own: Option<Own>,
    /// Its script's journal, which keeps the id of each step a call runs
    /// as: the host runs the script again when the daemon goes away or
    /// holds its work, and a step cut short so is rejoined, or run, then.
    journal: Option<Arc<Journal>>,
}

/// What Sonny answers a call of one of its tools with: the call's output,
/// or its error's code and detail, as the daemon carries them.
pub type Answered = Result<Value, (&'static str, String)>;

/// Run a call of one of Sonny's tools, `{bot, turn, call_id, name,
/// arguments, expires_ms}`, as its tool host runs the model's own.
pub type OwnRun = Arc<
    dyn Fn(Value) -> std::pin::Pin<Box<dyn std::future::Future<Output = Answered> + Send>>
        + Send
        + Sync,
>;

/// Sonny's own tools an agent has, as a script of its `exec` call calls
/// them: each a step of the call, decided by its daemon as the same call
/// from the model would be, then run as that call is.
#[derive(Clone)]
pub struct Own {
    /// The digest of the agent's declared tools these were read from, so
    /// a catalog made with them serves the scripts of every agent that
    /// declared the same.
    pub digest: Option<String>,
    /// Those a script calls, as the agent declared them.
    pub tools: Arc<[Value]>,
    /// Those it has that run only as the model's own call, and why
    /// ([`crate::served::direct_only`]).
    pub held: Arc<[(String, &'static str)]>,
    pub run: OwnRun,
}

/// The time Sonny has to answer a call of a tool that names none, as the
/// daemon gives it (`ANSWER_EXPIRE_MS`).
const ANSWER_EXPIRE: Duration = Duration::from_secs(60);

/// Where a step is put: this machine's daemon, or the gate of the agent of
/// another machine whose call this answers over a link.
enum Via {
    Daemon {
        client: Arc<Client>,
        bot: String,
        turn: i64,
        call_id: String,
    },
    Link(crate::link::Asker),
}

impl Steps {
    pub fn new(client: Arc<Client>, bot: String, turn: i64, call_id: String) -> Self {
        Self::via(Via::Daemon {
            client,
            bot,
            turn,
            call_id,
        })
    }

    /// The steps of a call a command made: none of them the agent's own
    /// tools, which its command is one of already.
    pub fn of_command(mut self) -> Self {
        self.commanded = true;
        self
    }

    /// These steps, with Sonny's own tools the agent has among them.
    pub fn with_own(mut self, own: Own) -> Self {
        self.own = Some(own);
        self
    }

    /// Sonny's own tools a script of this call calls: none for a call a
    /// command made, whose command is one of the agent's tools already,
    /// or one made over a link, which runs on the other machine.
    fn own(&self) -> Option<&Own> {
        (matches!(self.via, Via::Daemon { .. }) && !self.commanded)
            .then_some(self.own.as_ref())
            .flatten()
    }

    /// The agent whose call ran these steps, on this machine's daemon.
    fn bot(&self) -> Option<&str> {
        match &self.via {
            Via::Daemon { bot, .. } => Some(bot),
            Via::Link(_) => None,
        }
    }

    /// The steps of a call made over a link, put to its agent's gate there.
    pub fn over(asker: crate::link::Asker) -> Self {
        Self::via(Via::Link(asker))
    }

    fn via(via: Via) -> Self {
        Self {
            via,
            run: format!(
                "{:x}{:x}{:x}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos(),
                std::process::id(),
                ANSWERINGS.fetch_add(1, Ordering::Relaxed)
            ),
            next: Default::default(),
            flying: Default::default(),
            commanded: false,
            own: None,
            journal: None,
        }
    }

    /// Tell the agent's daemon of the call of `tool`, which the agent
    /// knows as `called`, before it runs: put to the agent's gate when it
    /// `asks`, else only recorded in its audit trail with `facts`. The
    /// step's name to say how it ended once it ran, or why it may not run.
    pub async fn ask(
        &self,
        tool: &str,
        called: &str,
        arguments: Value,
        facts: Facts,
        asks: bool,
    ) -> Result<String, String> {
        self.ask_checked(tool, called, arguments, None, facts, asks)
            .await
    }

    /// As [`Steps::ask`], with `parameters`, the JSON Schema `tool`
    /// declares: the daemon checks a step it asks about against it before
    /// anything else, and refuses one that does not fit, never asking.
    pub async fn ask_checked(
        &self,
        tool: &str,
        called: &str,
        arguments: Value,
        parameters: Option<Arc<Value>>,
        facts: Facts,
        asks: bool,
    ) -> Result<String, String> {
        let (client, bot, turn, call_id) = match &self.via {
            Via::Daemon {
                client,
                bot,
                turn,
                call_id,
            } => (client, bot, turn, call_id),
            Via::Link(asker) => {
                return (asker.ask(tool, called, arguments, parameters, facts, asks)).await;
            }
        };
        let step = format!(
            "{}.{}",
            self.run,
            self.next.fetch_add(1, Ordering::SeqCst) + 1
        );
        // A step only recorded is kept as its arguments' first characters:
        // past a few KiB it sends just those, so a call whose arguments a
        // gate could not take still runs, and nothing large is copied.
        let arguments = match asks {
            true => arguments,
            false => recorded(arguments),
        };
        let mut asked = json!({"bot": bot, "turn": turn, "call_id": call_id,
            "step": step, "name": tool, "arguments": arguments, "record": !asks});
        if let Some(parameters) = parameters.filter(|_| asks) {
            asked["parameters"] = Value::clone(&parameters);
        }
        facts.into(&mut asked);
        let began = Instant::now();
        match client.request("approve_step", asked).await {
            Ok(reply) if reply["decision"] == "allow" => Ok(step),
            Ok(reply) => Err(not_approved(called, &reply, began)),
            Err(error) if asks => Err(format!(
                "{called} could not be approved {}: {error}",
                after(began)
            )),
            Err(error) => Err(format!("{called} could not be recorded: {error}")),
        }
    }

    /// Run the agent's own tool `name` as a step of this call: its daemon
    /// decides it as the same call from the model, runs it and records it,
    /// and its reply comes back, as [`step_ended`] gives it. Commands and
    /// reads run beside the call's others; any other step runs alone, in
    /// the order the script asked ([`overlaps`]). The journal keeps
    /// the step's id as the script's call `n` before it is sent, so a host
    /// that runs the script again can rejoin it ([`Steps::rejoin`]).
    pub async fn run(&self, n: u64, name: &str, arguments: Value) -> Result<Value, String> {
        let Via::Daemon {
            client,
            bot,
            turn,
            call_id,
        } = &self.via
        else {
            return Err(format!("tools.{name} runs only on this machine"));
        };
        let (_beside, _alone);
        match overlaps(name) {
            true => _beside = self.flying.read().await,
            false => _alone = self.flying.write().await,
        }
        let step = format!(
            "{}.{}",
            self.run,
            self.next.fetch_add(1, Ordering::SeqCst) + 1
        );
        if let Some(journal) = &self.journal {
            journal.step(n, &step);
        }
        let asked = json!({"bot": bot, "turn": turn, "call_id": call_id,
            "step": step, "name": name, "arguments": arguments});
        let began = Instant::now();
        let reply = (self.answer("run_step", client, asked).await)
            .map_err(|error| format!("tools.{name} did not run {}: {error}", after(began)))?;
        step_ended(name, reply, began)
    }

    /// The daemon's answer to step request `op`: none at all, for a script
    /// kept in a journal, when the daemon went away, stops or is paused, as
    /// its host then stops the script and runs it again later.
    async fn answer(
        &self,
        op: &str,
        client: &Client,
        asked: Value,
    ) -> Result<Value, agent_client::Error> {
        match client.request(op, asked).await {
            Err(error)
                if self.journal.is_some()
                    && matches!(
                        error.code.as_str(),
                        "daemon_disconnected" | "daemon_draining" | "daemon_paused"
                    ) =>
            {
                std::future::pending().await
            }
            answered => answered,
        }
    }

    /// Rejoin `step`, which ran `name` for this call when the host that
    /// answered it before this one stopped: the daemon keeps a step
    /// running while its call waits, or keeps its end, and tells it here
    /// as [`Steps::run`] would have. None when the daemon never started
    /// it, which may run now; an error when it started and its end is lost.
    pub async fn rejoin(&self, step: &str, name: &str) -> Result<Option<Value>, String> {
        let Via::Daemon {
            client,
            bot,
            turn,
            call_id,
        } = &self.via
        else {
            return Err(format!("tools.{name} runs only on this machine"));
        };
        let (_beside, _alone);
        match overlaps(name) {
            true => _beside = self.flying.read().await,
            false => _alone = self.flying.write().await,
        }
        let asked = json!({"bot": bot, "turn": turn, "call_id": call_id, "step": step});
        let began = Instant::now();
        let reply = match self.answer("rejoin_step", client, asked).await {
            Err(error) if error.code == "step_not_started" => return Ok(None),
            reply => reply.map_err(|e| e.to_string())?,
        };
        step_ended(name, reply, began).map(Some)
    }

    /// Why the agent's daemon refuses `name` as a step of this call, in
    /// its own words: one of its tools that runs only as the model's call.
    /// None when it does not refuse it so.
    async fn refused(&self, name: &str) -> Option<String> {
        let Via::Daemon {
            client,
            bot,
            turn,
            call_id,
        } = &self.via
        else {
            return None;
        };
        let step = format!(
            "{}.{}",
            self.run,
            self.next.fetch_add(1, Ordering::SeqCst) + 1
        );
        let asked = json!({"bot": bot, "turn": turn, "call_id": call_id,
            "step": step, "name": name, "arguments": {}});
        match client.request("run_step", asked).await {
            Err(error) if error.code == "invalid_step" => error.detail,
            _ => None,
        }
    }

    /// Run the agent's own tool `name` on `machine`, another of the
    /// person's linked here: put to the agent's gate as the same call on
    /// this machine would be, then run there, in its sandbox, and told
    /// how it ended. Only a call of this machine's daemon goes.
    /// `parameters` is the schema the daemon declares for `name`.
    pub async fn run_on(
        &self,
        machine: &str,
        name: &str,
        arguments: Value,
        parameters: Option<&Value>,
    ) -> Result<Value, String> {
        if !matches!(self.via, Via::Daemon { .. }) {
            return Err(format!(
                "tools.{name} runs on another machine only from this one"
            ));
        }
        if !crate::link::LENT_TOOLS.contains(&name) {
            return Err(format!(
                "tools.{name} runs only here: {} run on another machine",
                crate::link::LENT_TOOLS.join(", ")
            ));
        }
        let facts = Facts {
            kind: if name == "shell" { "shell" } else { "file" },
            place: Some("external"),
            access: Some(if name == "read" { "read" } else { "write" }),
        };
        // The gate sees where it runs; the machine's tool, only the call.
        // The daemon checks the call as the agent made it, `machine` and
        // all, by the schema it was made by: the tool's own, which takes
        // `machine` too here.
        let parameters = parameters.map(|schema| Arc::new(on_a_machine(schema)));
        let called = format!("tools.{name}");
        let step =
            (self.ask_checked(name, &called, arguments.clone(), parameters, facts, true)).await?;
        let mut arguments = arguments;
        if let Some(fields) = arguments.as_object_mut() {
            fields.remove("machine");
        }
        // A command with a time of its own ends there by then; one with
        // none runs to its end, as here.
        let left = (arguments["timeout_ms"].as_u64()).map_or(CALL_BOUND, |ms| {
            Duration::from_millis(ms) + Duration::from_secs(60)
        });
        let payload = json!({"name": name, "arguments": arguments,
            "timeout_ms": left.as_millis() as u64});
        let ran = crate::link::call(machine, crate::link::TOOL, payload, None).await;
        let ran =
            ran.map_err(|(code, detail)| format!("tools.{name} on {machine}: {code}: {detail}"));
        let (failed, read) = ended(&ran);
        self.ran_saying(step, failed, Some(read), None).await;
        ran
    }

    /// Run Sonny's own tool `name`, a step of this call its daemon has
    /// allowed, as Sonny runs the model's own call of it, within the time
    /// the tool declares for its answer: its output, or its error as the
    /// daemon gives a call's to the model, as a step's reply.
    ///
    /// Its call is the step, `CALL/STEP`, as the agent's history keeps it,
    /// so what the person's window draws of it (a question, a note) is
    /// the step's own; one that takes steps of its own runs as its script's
    /// call, whose steps they are.
    async fn run_own(&self, name: &str, step: &str, arguments: Value) -> Result<Value, String> {
        let (
            Some(own),
            Via::Daemon {
                bot, turn, call_id, ..
            },
        ) = (self.own(), &self.via)
        else {
            return Err(format!("tools.{name} runs only for the agent's own calls"));
        };
        let declared = own.tools.iter().find(|tool| tool["name"] == name);
        // One the daemon answers with a fixed result answers the script so.
        if let Some(result) = declared
            .filter(|tool| tool["answered_by"].is_null())
            .and_then(|tool| tool["result"].as_str())
        {
            return Ok(json!({"output": result, "failed": false}));
        }
        let expire = (declared.and_then(|tool| tool["expire_ms"].as_u64()))
            .unwrap_or(ANSWER_EXPIRE.as_millis() as u64);
        let id = match declared.is_some_and(|tool| tool["steps"] == true) {
            true => call_id.clone(),
            false => format!("{call_id}/{step}"),
        };
        let call = json!({"bot": bot, "turn": turn, "call_id": id, "name": name,
            "arguments": arguments, "expires_ms": now_ms() + expire});
        Ok(match (own.run)(call).await {
            Ok(Value::String(text)) => json!({"output": text, "failed": false}),
            // Text and pictures, as a browser's or the desktop's
            // screenshot answers: each a part of its own.
            Ok(Value::Array(parts)) => json!({"output": "", "failed": false, "parts": parts}),
            Ok(output) => json!({"output": output.to_string(), "failed": false}),
            Err((code, detail)) => {
                json!({"output": json!({"error": code, "detail": detail}).to_string(),
                "failed": true})
            }
        })
    }

    /// Hand the call back to the agent's model with `output`, what the
    /// script said so far, while the script runs on: its daemon answers
    /// the call with a handle the model can `wait` on, and the script's
    /// answer, once it ends, is its result. Only a call of this machine's
    /// daemon yields. Whether the daemon took it.
    pub async fn yield_call(&self, output: Value) -> bool {
        let Via::Daemon {
            client,
            bot,
            turn,
            call_id,
        } = &self.via
        else {
            return false;
        };
        let asked = json!({"bot": bot, "turn": turn, "call_id": call_id, "output": output});
        client.request("yield_call", asked).await.is_ok()
    }

    /// Whether a script answering this call can yield it.
    fn yields(&self) -> bool {
        matches!(self.via, Via::Daemon { .. }) && !self.commanded
    }

    /// The call these steps are of, by its turn and ID, on this machine's
    /// daemon.
    fn call(&self) -> Option<(i64, String)> {
        match &self.via {
            Via::Daemon { turn, call_id, .. } => Some((*turn, call_id.clone())),
            Via::Link(_) => None,
        }
    }

    /// Tell the agent how an allowed step ended, so its judge counts it
    /// among the calls done. Its turn may be gone by then: nothing to tell.
    pub async fn ran(&self, step: String, failed: bool) {
        self.ran_saying(step, failed, None, None).await
    }

    /// [`Steps::ran`], with what the script read of the step, which its
    /// daemon keeps with the step in the agent's history, and, unless it
    /// failed, what the step, a call of `called` (a tool and its
    /// arguments), says ([`crate::asks::relation`],
    /// [`crate::margin::relation`]). A step run for another machine's
    /// agent tells only how it ended.
    pub async fn ran_saying(
        &self,
        step: String,
        failed: bool,
        said: Option<String>,
        called: Option<(String, Value)>,
    ) {
        match &self.via {
            Via::Daemon {
                client,
                bot,
                turn,
                call_id,
            } => {
                let mut ran = json!({"bot": bot, "turn": turn, "call_id": call_id,
                    "step": step, "failed": failed});
                if let Some(said) = said {
                    ran["output"] = json!(cut_to(said, STEP_OUTPUT));
                }
                // A refusal says nothing of the ask, or the margin.
                if let Some((name, arguments)) =
                    called.filter(|_| !failed && !crate::reactions::refused(&ran))
                    && let Some(relation) = match name == crate::margin::TOOL {
                        true => Some(crate::margin::relation(&arguments)),
                        false => crate::asks::relation(client, bot, &name, &arguments).await,
                    }
                {
                    ran["relates_to"] = relation;
                }
                let _ = client.request("step_result", ran).await;
            }
            Via::Link(asker) => asker.ran(step, failed).await,
        }
    }
}

/// Answer `bot`'s `exec` call: run the script against `hub`'s servers
/// within `left`, and return what it printed, headed by how it ended.
/// Dropping the answer, as an interrupted turn does, stops the script.
pub async fn answer(
    hub: &Hub,
    bot: &str,
    input: &str,
    left: Duration,
    steps: Option<Steps>,
    journal: Option<Journal>,
) -> Result<Value, String> {
    hub.follow_config().await?;
    let dir = home_dir();
    let whole = Whole::Saved(dir.as_deref());
    run_keeping(
        hub,
        dir.as_deref(),
        &whole,
        bot,
        input,
        left,
        steps,
        journal,
    )
    .await
}

/// Where the whole of an output cut to its budget goes.
pub enum Whole<'a> {
    /// Saved in this folder's `output`, when there is one.
    Saved(Option<&'a Path>),
    /// Handed back to the machine that called over a link, under the name
    /// of the file there it is saved to.
    Sent(&'a Path, &'a Mutex<Option<String>>),
    /// Printed to stdout, each `text()` a line as it is said, for
    /// `sonny mcp exec`: nothing is cut, nothing kept.
    Printed,
    /// Sent, each `text()` a line as it is said, to the command that made
    /// the call, through `sonny mcp exec`: nothing is cut, nothing kept.
    /// A line waits for room; one the command no longer takes fails.
    Streamed(std::sync::mpsc::SyncSender<String>),
}

/// Answer the `exec` call `bot` of another machine made over a link, as
/// `answer` does, with the whole of an output cut to its budget handed
/// back with the answer, for that machine to save as `named`, since no
/// file here is that agent's. What it stores is kept under `space`, a
/// folder of its own apart from this machine's agents.
pub async fn lent(
    hub: &Hub,
    bot: &str,
    input: &str,
    left: Duration,
    steps: Steps,
    named: Option<&Path>,
    space: &Path,
) -> Result<Value, String> {
    hub.follow_config().await?;
    let cut = Mutex::new(None);
    let whole = match named {
        Some(named) => Whole::Sent(named, &cut),
        None => Whole::Saved(None),
    };
    let dir = home_dir().map(|dir| dir.join("linked").join(space));
    let answer = run_keeping(
        hub,
        dir.as_deref(),
        &whole,
        bot,
        input,
        left,
        Some(steps),
        None,
    )
    .await?;
    Ok(json!({"answer": answer, "whole": cut.into_inner().unwrap()}))
}

/// A file for the whole of a cut output, here, for a machine linked here
/// to name: what it hands back is saved to it.
pub fn whole_file() -> Option<PathBuf> {
    let dir = home_dir()?.join("output");
    Some(fresh(&dir).ok()?.join(format!("{}.txt", stamp())))
}

/// Save `text`, the whole of an output a machine linked here handed back,
/// to `file`, as `whole_file` named it.
pub fn save_whole(file: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(file)?
        .write_all(text.as_bytes())
}

/// What `sonny mcp exec` runs a script as.
const PRINTING: &str = "mcp-exec";

/// `sonny mcp exec`: run `input`, a script as `exec` takes one, against
/// the servers `hub` serves, outside any agent: each `text()` printed to
/// stdout as a line as it is said, and the script's failure its error.
/// The process's one connection to each server carries every call of the
/// script, so a server that keeps state per session, as a cursor it gave,
/// is asked within that session, as a source that pages one is.
pub async fn printed(hub: &Hub, input: &str) -> Result<(), String> {
    hub.follow_config().await?;
    let answer = run_keeping(
        hub,
        None,
        &Whole::Printed,
        PRINTING,
        input,
        TIMEOUT,
        None,
        None,
    )
    .await?;
    let said = match &answer {
        Value::String(text) => text.as_str(),
        parts => parts[0]["text"].as_str().unwrap_or_default(),
    };
    match said.starts_with("Script completed") {
        true => Ok(()),
        false => Err(said.trim_end().to_owned()),
    }
}

/// `input` shown only the tools a server marks read-only: its options
/// line says `read_only`, added to the one it has or as one of its own.
pub fn read_only(input: &str) -> Result<String, String> {
    let (first, rest) = input.split_once('\n').unwrap_or((input, ""));
    let Some(options) = first.trim_start().strip_prefix(PRAGMA) else {
        return Ok(format!("{PRAGMA} {{\"read_only\": true}}\n{input}"));
    };
    let mut options: Map<String, Value> = serde_json::from_str(options.trim())
        .map_err(|e| format!("exec pragma must be valid JSON: {e}"))?;
    options.insert("read_only".into(), Value::Bool(true));
    Ok(format!("{PRAGMA} {}\n{rest}", Value::Object(options)))
}

/// `sonny mcp exec` in a command its agent's sandbox runs in the
/// foreground of a call: `input` run as the agent's own `exec`, through
/// its daemon, each line the script says printed to stdout as it comes,
/// and how the script ended. `None` when the command runs in no call's
/// foreground, or reaches no daemon: then it runs the servers itself.
/// A slow reader of stdout holds the script back, and one gone stops it.
pub async fn through_agent(input: &str) -> Option<Result<(), String>> {
    std::env::var_os(agent_client::socket::HANDED)?;
    let socket = PathBuf::from(std::env::var_os("AGENT_SOCKET")?);
    let (client, mut events) = Client::connect_paced(&socket).await.ok()?;
    let asked = client.request("call", json!({"tool": NAME, "arguments": {"input": input}}));
    tokio::pin!(asked);
    let mut broken: Option<String> = None;
    let print = |event: Value, broken: &mut Option<String>| {
        use std::io::Write;
        if event["event"] != "call_output" || broken.is_some() {
            return;
        }
        let text = event["text"].as_str().unwrap_or_default();
        let mut out = std::io::stdout().lock();
        if let Err(error) = writeln!(out, "{text}").and_then(|_| out.flush()) {
            *broken = Some(format!("its output could not be written: {error}"));
        }
    };
    let mut open = true;
    let answered = loop {
        tokio::select! {
            biased;
            event = events.recv(), if open => match event {
                Some(event) => print(event, &mut broken),
                None => open = false,
            },
            answered = &mut asked => break answered,
        }
        // Stdout gone: the call goes with the command's session.
        if let Some(broken) = broken.take() {
            client.close().await;
            return Some(Err(broken));
        }
    };
    // Every line came before the answer.
    while let Ok(event) = events.try_recv() {
        print(event, &mut broken);
    }
    if let Some(broken) = broken {
        return Some(Err(broken));
    }
    let said = match answered {
        Err(error) if error.code == "no_call" => return None,
        Err(error) => return Some(Err(error.to_string())),
        Ok(answered) => answered,
    };
    let output = said["output"].as_str().unwrap_or_default();
    Some(match said["failed"] == true {
        true => Err(match serde_json::from_str::<Value>(output) {
            Ok(error) if error["error"].is_string() => format!(
                "{}: {}",
                error["error"].as_str().unwrap_or_default(),
                error["detail"].as_str().unwrap_or_default()
            ),
            _ => output.trim_end().to_owned(),
        }),
        false if output.starts_with("Script completed") => Ok(()),
        false => Err(output.trim_end().to_owned()),
    })
}

/// Answer a call a command made through `sonny mcp exec`, as `answer`
/// answers the agent's own: `input` against `hub`'s servers, each MCP
/// call a step of the call, put to the agent's gate. Each `text()` goes
/// to `lines` as it is said, waiting for room; nothing is cut or kept,
/// and the call is never handed back. Dropping the answer stops it.
pub async fn streamed(
    hub: &Hub,
    bot: &str,
    input: &str,
    left: Duration,
    steps: Steps,
    lines: std::sync::mpsc::SyncSender<String>,
) -> Result<Value, String> {
    hub.follow_config().await?;
    let dir = home_dir();
    let whole = Whole::Streamed(lines);
    run_keeping(
        hub,
        dir.as_deref(),
        &whole,
        bot,
        input,
        left,
        Some(steps),
        None,
    )
    .await
}

/// Run a script against the servers `hub` serves, keeping what it saves
/// under `dir`.
#[cfg(test)]
pub(crate) async fn run(
    hub: &Hub,
    dir: Option<&Path>,
    bot: &str,
    input: &str,
    left: Duration,
    steps: Option<Steps>,
) -> Result<Value, String> {
    run_keeping(hub, dir, &Whole::Saved(dir), bot, input, left, steps, None).await
}

/// `run`, with the whole of an output cut to its budget going to `whole`,
/// and what the script is given recorded in `journal`.
#[allow(clippy::too_many_arguments)]
async fn run_keeping(
    hub: &Hub,
    dir: Option<&Path>,
    whole: &Whole<'_>,
    bot: &str,
    input: &str,
    left: Duration,
    steps: Option<Steps>,
    journal: Option<Journal>,
) -> Result<Value, String> {
    let journal = journal.map(Arc::new);
    // A script that ended before the host stopped, its answer not handed
    // in: that answer, without running it again.
    if let Some(end) = (journal.as_ref()).and_then(|j| j.replay.lock().unwrap().end.clone()) {
        return Ok(end);
    }
    let script = parse(input)?;
    let started = Instant::now();
    let alive = admit(&ALIVE)?;
    // Its own time and its call's from here: listing the servers' tools
    // spends them as its JavaScript does.
    let timeout = script
        .timeout_ms
        .map_or(TIMEOUT, Duration::from_millis)
        .min(TIMEOUT);
    // A call handed back to the model before the host stopped has no
    // deadline of its own any more, only its script's time.
    let handed_back = (journal.as_ref()).is_some_and(|j| j.replay.lock().unwrap().yielded);
    let deadline = started
        + if handed_back {
            timeout
        } else {
            timeout.min(left)
        };
    let readied = tokio::time::timeout_at(
        deadline.into(),
        catalog(hub, steps.as_ref(), script.read_only),
    )
    .await;
    let budget = script.max_output_tokens.unwrap_or(OUTPUT_TOKENS);
    let catalog = match readied {
        Ok(catalog) => catalog,
        Err(_) => {
            let ended = Ended::Terminated("it ran out of time before it started".into());
            let output = Output::new(budget, whole);
            return Ok(Value::String(
                said(&ended, started, &BTreeMap::new(), output).0,
            ));
        }
    };
    let nested = Arc::clone(&catalog.nested);
    // What the script begins with: the tools it is shown, its clock and
    // its seed; as the journal recorded them for a script run again.
    let begun = journal
        .as_ref()
        .and_then(|j| j.replay.lock().unwrap().start.clone());
    let (listed, shown, now, seed, yielded) = match &begun {
        Some(start) => {
            let shown = (journal.as_ref())
                .and_then(|j| shown_tools(j, start))
                .ok_or("the tools it was shown are no longer kept")?;
            let yielded = journal.as_ref().unwrap().replay.lock().unwrap().yielded;
            let (now, seed) = (start["now_ms"].as_u64(), start["seed"].as_u64());
            (
                Arc::from(shown.0),
                shown.1,
                now.unwrap_or(0),
                seed.unwrap_or(0) as u32,
                yielded,
            )
        }
        None => {
            // Read once: the time recorded is the time the script sees.
            let now = now_ms();
            let seed = (now as u32)
                ^ std::process::id()
                ^ (ANSWERINGS.fetch_add(1, Ordering::Relaxed) as u32);
            if let Some(journal) = &journal {
                let _sweeping = journal::sweeping();
                let kept = kept_shown(journal, &catalog);
                journal.start(json!({"t": "start", "v": journal::VERSION, "input": input,
                    "now_ms": now, "seed": seed, "tools": kept}));
            }
            let listed = Arc::clone(&catalog.listed);
            (listed, Arc::clone(&nested), now, seed, false)
        }
    };
    let run = Run {
        hub: hub.clone(),
        host: tokio::runtime::Handle::current(),
        nested,
        shown,
        failed: Arc::clone(&catalog.failed),
        direct: Arc::clone(&catalog.direct),
        listed,
        store: dir.map(|dir| dir.join("store").join(format!("{bot}.json"))),
        said: Arc::new(Mutex::new(Output::new(budget, whole))),
        pictures: Arc::default(),
        calls: Arc::default(),
        halt: Arc::default(),
        steps: steps.map(|mut steps| {
            steps.journal = journal.clone();
            Arc::new(steps)
        }),
        clock: Clock::new(started + timeout, started + left.min(CALL_BOUND)),
        yielding: Arc::default(),
        at_once: Arc::new(tokio::sync::Semaphore::new(CALLS)),
        journal: journal.clone(),
        shared: Arc::new(Shared {
            made: Mutex::default(),
            count: AtomicU64::new(0),
            timed: Mutex::default(),
            now_ms: AtomicU64::new(now),
            seed,
            ended: Mutex::default(),
        }),
    };
    // A call handed back to the model before the host stopped has no
    // deadline now, and is not handed back again.
    if yielded {
        run.clock.yielded();
    }
    // Still running at its yield time, or once it calls `yield_control()`,
    // the script hands its call back with what it said so far, as Codex's
    // `exec` yields, and runs on to its answer.
    let yielder = (run.steps.clone())
        .filter(|steps| steps.yields() && !yielded)
        .map(|steps| {
            let wait = (script.yield_time_ms).map_or(YIELD_TIME, Duration::from_millis);
            let (said, pictures) = (Arc::clone(&run.said), Arc::clone(&run.pictures));
            let (clock, now) = (Arc::clone(&run.clock), Arc::clone(&run.yielding));
            let journal = journal.clone();
            let asked = steps.call().map(|call| Asked::new(call, &now));
            Abort(tokio::spawn(async move {
                let _asked = asked;
                tokio::select! {
                    // Tokio holds a time too far for an instant to hold
                    // (macOS's ends sooner than Linux's) as far off.
                    _ = tokio::time::sleep(wait.saturating_sub(started.elapsed())) => {}
                    _ = now.notified() => {}
                }
                // One run again yields what it said once it has said it.
                if let Some(journal) = &journal {
                    journal.replayed().await;
                }
                let text = running(started) + &said.lock().unwrap().so_far();
                let pictures = pictures.lock().unwrap().clone();
                if steps.yield_call(parts(text, pictures)).await {
                    clock.yielded();
                    if let Some(journal) = &journal {
                        journal.yielded();
                    }
                }
            }))
        });
    let _stop = Stop(Arc::clone(&run.halt));
    let (output, calls, pictures) = (
        Arc::clone(&run.said),
        Arc::clone(&run.calls),
        Arc::clone(&run.pictures),
    );
    let ended = run.drive(script.code, alive).await?;
    drop(yielder);
    let calls = calls.lock().unwrap().clone();
    let blank = || Output::new(0, &Whole::Saved(None));
    // A script that ended at its call's time may still hold its output on
    // a worker, writing it or waiting for its command to read a line: wait
    // for it off the runtime, which hands those lines on.
    let taken = (output.try_lock().ok()).map(|mut held| std::mem::replace(&mut *held, blank()));
    let output = match taken {
        Some(output) => output,
        None => tokio::task::spawn_blocking(move || {
            std::mem::replace(&mut *output.lock().unwrap(), blank())
        })
        .await
        .map_err(|e| e.to_string())?,
    };
    let (text, sent) = if output.needs_io() {
        tokio::task::spawn_blocking(move || said(&ended, started, &calls, output))
            .await
            .map_err(|e| e.to_string())?
    } else {
        said(&ended, started, &calls, output)
    };
    if let (Whole::Sent(_, cut), Some(sent)) = (whole, sent) {
        *cut.lock().unwrap() = Some(sent);
    }
    let pictures = std::mem::take(&mut *pictures.lock().unwrap());
    let answer = parts(text, pictures);
    if let Some(journal) = &journal {
        journal.end(&answer);
    }
    Ok(answer)
}

/// Keep the tools a script is shown, by their hash, in its journal's
/// folder: their listing, and what `tool_search` looks through. Their
/// hash, or none when they could not be kept, which no host replays.
fn kept_shown(journal: &Journal, catalog: &Catalog) -> Option<String> {
    let folder = journal.path().parent()?;
    journal::keep_tools(folder, &catalog.hash, &catalog.kept).then(|| catalog.hash.clone())
}

/// The tools a script run again was shown when it began: their listing,
/// and what `tool_search` looks through.
fn shown_tools(
    journal: &Journal,
    start: &Value,
) -> Option<(String, Arc<BTreeMap<String, Nested>>)> {
    let tools = journal::kept_tools(journal.path().parent()?, start["tools"].as_str()?)?;
    let tools: Value = serde_json::from_str(&tools).ok()?;
    let mut shown = BTreeMap::new();
    for name in tools["names"].as_array()? {
        let text = |at: usize| name[at].as_str().map(str::to_owned);
        shown.insert(
            text(0)?,
            Nested {
                server: text(1)?,
                tool: text(2)?,
                description: text(3)?,
                asks: false,
                facts: Facts {
                    kind: "mcp",
                    place: None,
                    access: None,
                },
                runs: Runs::Server,
                schema: None,
            },
        );
    }
    Some((tools["listed"].as_str()?.to_owned(), Arc::new(shown)))
}

/// What a host that finds `call`, an `exec` call of the daemon of `store`,
/// taken already does: run its script again from its journal, which it
/// holds from now on; leave it to the host that still runs it; or answer
/// that its outcome is unknown.
pub enum Again {
    Replay,
    Elsewhere,
    Unknown,
}

/// What makes each script that may yield yield now, by its call (turn and
/// ID), for its daemon to ask it; none for a call asked before a script
/// of it listened, which yields as soon as one does.
static ASKED: std::sync::LazyLock<Mutex<Asks>> = std::sync::LazyLock::new(Mutex::default);

/// [`ASKED`]'s map.
type Asks = HashMap<(i64, String), Option<Yielding>>;

/// What a script waits on to yield now.
type Yielding = Arc<tokio::sync::Notify>;

/// A script's place in [`ASKED`], held while it may yield.
struct Asked((i64, String), Yielding);

impl Asked {
    fn new(call: (i64, String), now: &Yielding) -> Self {
        let early = ASKED
            .lock()
            .unwrap()
            .insert(call.clone(), Some(Arc::clone(now)));
        // Asked while it started: it yields once it can.
        if matches!(early, Some(None)) {
            now.notify_one();
        }
        Self(call, Arc::clone(now))
    }
}

impl Drop for Asked {
    fn drop(&mut self) {
        let mut asked = ASKED.lock().unwrap_or_else(|e| e.into_inner());
        // Its call run again by a later script is that one's now.
        if let Some(Some(now)) = asked.get(&self.0)
            && Arc::ptr_eq(now, &self.1)
        {
            asked.remove(&self.0);
        }
    }
}

/// Have the script answering `call` yield now, as `yield_control()` does:
/// its daemon asks once a person's message joins the turn, as Codex's
/// `exec` yields once the person's input comes. A script of the call not
/// listening yet, as it starts, yields once it does.
pub fn yield_now(call: &(i64, String)) {
    match ASKED.lock().unwrap().entry(call.clone()) {
        std::collections::hash_map::Entry::Occupied(asked) => {
            if let Some(now) = asked.get() {
                now.notify_one();
            }
        }
        std::collections::hash_map::Entry::Vacant(early) => {
            early.insert(None);
        }
    }
}

/// Let go of `call`'s ask once its host lets the call go: answered,
/// stopped, its turn ended, or dropped to be taken again. A script of it
/// still on its way out no longer hears an ask meant for the next one.
pub fn unask(call: &(i64, String)) {
    ASKED.lock().unwrap().remove(call);
}

/// Whether `call` was asked to yield before a script of it listened.
#[cfg(test)]
pub fn asked_early(call: &(i64, String)) -> bool {
    ASKED.lock().unwrap().get(call).is_some_and(Option::is_none)
}

/// Await `answer`, that of a script `steps` lent to another machine,
/// yielding its call once its daemon asks ([`yield_now`]) with what this
/// machine has of its output so far: none, as the script's output comes
/// back with its answer. Its answer, once it ends, is the call's result,
/// as a script yielded here has.
pub async fn yield_lent<T>(steps: &Steps, answer: impl std::future::Future<Output = T>) -> T {
    let (now, started) = (Arc::new(tokio::sync::Notify::new()), Instant::now());
    let _asked = steps.call().map(|call| Asked::new(call, &now));
    tokio::pin!(answer);
    tokio::select! {
        answer = &mut answer => return answer,
        () = now.notified() => {}
    }
    steps.yield_call(Value::String(running(started))).await;
    answer.await
}

/// How a script yielded `started` on says it runs on, ahead of its output
/// so far.
fn running(started: Instant) -> String {
    let wall = started.elapsed().as_secs_f64();
    format!("Script running\nWall time {wall:.1} seconds\nOutput:\n")
}

/// The journals taken to run their scripts again, until the call's answer
/// opens them.
static TAKEN: std::sync::LazyLock<Mutex<HashMap<PathBuf, Journal>>> =
    std::sync::LazyLock::new(Mutex::default);

/// The folder the journals of the scripts of the daemon of `store` are
/// kept in, beside its store file.
pub fn journals(store: &Path) -> PathBuf {
    journal::folder(store)
}

/// Where the journal of `call` is kept, in `journals`.
fn journal_path(journals: &Path, call: &Value) -> PathBuf {
    journal::path(
        journals,
        call["turn"].as_i64().unwrap_or(0),
        call["call_id"].as_str().unwrap_or_default(),
    )
}

/// Take the journal of `call`, in `journals`, found taken.
pub async fn again(journals: &Path, call: &Value) -> Again {
    let input = call["arguments"]["input"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let path = journal_path(journals, call);
    let claimed = tokio::task::spawn_blocking(move || match Journal::claim(&path) {
        Claim::Taken(journal) => {
            // Run again only as it began: the same script, shown the same
            // tools.
            let start = journal.replay.lock().unwrap().start.clone();
            let shown = start
                .as_ref()
                .and_then(|start| shown_tools(&journal, start));
            if start.is_none_or(|start| start["input"] != input.as_str()) || shown.is_none() {
                return Again::Unknown;
            }
            TAKEN.lock().unwrap().insert(path, *journal);
            Again::Replay
        }
        Claim::Held => Again::Elsewhere,
        Claim::None => Again::Unknown,
    })
    .await;
    claimed.unwrap_or(Again::Unknown)
}

/// The journal of `call`, in `journals`, taken to run its script again,
/// if it was.
pub fn retaken(journals: &Path, call: &Value) -> Option<Journal> {
    TAKEN.lock().unwrap().remove(&journal_path(journals, call))
}

/// A new journal for `call`'s script, in `journals`.
pub fn begun(journals: &Path, call: &Value) -> Option<Journal> {
    Journal::begin(journal_path(journals, call))
}

/// Let go of the journal of the call `call_id` of `turn`, in `journals`,
/// once its answer is handed in or the call wants none.
pub fn forget(journals: &Path, (turn, call_id): &(i64, String)) {
    journal::forget(&journal::path(journals, *turn, call_id));
}

/// Remove the journals in `journals` whose calls no longer wait, those
/// `waiting` does not hold, that no host has open.
pub fn sweep(journals: PathBuf, waiting: std::collections::HashSet<(i64, String)>) {
    std::thread::spawn(move || journal::sweep(&journals, &waiting));
}

/// A place among a script's calls in flight, held until its result is the
/// script's.
type Place = tokio::sync::OwnedSemaphorePermit;

/// Mark where an `image()` call's picture goes in the output, opening and
/// closing its number: characters of the private use area, taken out of
/// the text a script prints, so no output can name a picture. Two of them,
/// so a mark the output's budget cut in half leaves the others whole.
const OPEN: char = '\u{E000}';
const CLOSE: char = '\u{E001}';

/// The most pictures one result holds, and their bytes together, as the
/// daemon takes them: a prompt's.
pub const PICTURES: usize = 20;
pub const PICTURE_BYTES: usize = crate::attach::MOST_BYTES;

/// A picture a script passed to `image()`, as the daemon takes it.
#[derive(Clone)]
struct Picture {
    media_type: &'static str,
    /// Base64.
    data: String,
    /// Decoded.
    bytes: usize,
}

/// What `exec` answers: its text alone, or, once the script showed
/// pictures, its text and pictures in the order it gave them. A picture
/// whose mark the output's budget cut is left out with it.
fn parts(text: String, pictures: Vec<Picture>) -> Value {
    if pictures.is_empty() {
        return Value::String(text);
    }
    let mut parts = Vec::new();
    let mut words = String::new();
    let said = |words: &mut String, parts: &mut Vec<Value>| {
        words.retain(|c| c != CLOSE);
        let kept = words.trim_matches('\n');
        // Blank words, as the daemon leaves them out of a request, are
        // not sent: the API refuses a text block of only whitespace.
        if !agent_client::blank_text(kept) {
            parts.push(json!({"type": "text", "text": kept}));
        }
        words.clear();
    };
    let mut rest = text.as_str();
    while let Some(open) = rest.find(OPEN) {
        words.push_str(&rest[..open]);
        rest = &rest[open + OPEN.len_utf8()..];
        // A whole mark is digits closed before the next mark opens; any
        // other is half of one the budget cut, and is dropped.
        let close = rest.find(CLOSE).filter(|&at| !rest[..at].contains(OPEN));
        let picture = close
            .and_then(|at| rest[..at].parse::<usize>().ok())
            .and_then(|n| pictures.get(n));
        if let (Some(picture), Some(at)) = (picture, close) {
            said(&mut words, &mut parts);
            parts.push(json!({"type": "image", "media_type": picture.media_type,
                "data": picture.data}));
            rest = &rest[at + CLOSE.len_utf8()..];
        }
    }
    words.push_str(rest);
    said(&mut words, &mut parts);
    Value::Array(parts)
}

/// The tools scripts are given: built once from the servers' listings
/// and the agent's own tools, and kept in the hub for every script after,
/// until a listing changes, as Codex keeps its catalog across cells
/// (#61846). Each script built and copied them again, a cost that grew
/// with the tools while most scripts call one or two.
pub(crate) struct Catalog {
    /// What it was built from.
    from: Vec<Listed>,
    /// Whether the agent's own tools are in it.
    own: bool,
    /// The digest of the agent's declared tools Sonny's in it were read
    /// from ([`Own::digest`]), when they are in it.
    sonny: Option<Option<String>>,
    /// The agent's own tools that run only as its model's own call, as its
    /// daemon lists them.
    direct: Arc<[String]>,
    /// Each tool by the identifier a script calls it by.
    nested: Arc<BTreeMap<String, Nested>>,
    /// `ALL_TOOLS`, as JSON.
    listed: Arc<str>,
    /// Why any server's tools are missing: its own failure, or tools whose
    /// identifiers collide.
    failed: Arc<Vec<String>>,
    /// What a journal keeps of it, and that text's hash.
    kept: String,
    hash: String,
}

/// A server, as configured, with its listing or why it has none.
type Listed = (String, McpServer, Result<Arc<[Value]>, String>);

/// The catalog for the hub's servers as they list now, and the agent's own
/// tools when `steps` reach its daemon: the one kept when nothing it was
/// built from changed, else a new one, kept in its place. `read_only`
/// keeps only the tools a server marks `readOnlyHint`, in a catalog of its
/// own, never kept: an unmarked tool may write, as the MCP default says
/// and Codex reads it.
async fn catalog(hub: &Hub, steps: Option<&Steps>, read_only: bool) -> Arc<Catalog> {
    let servers = hub.servers();
    let mut listing = tokio::task::JoinSet::new();
    for server in servers.keys() {
        let (hub, server) = (hub.clone(), server.clone());
        listing.spawn(async move {
            let tools = hub.listing(&server).await;
            (server, tools)
        });
    }
    let mut lists = BTreeMap::new();
    while let Some(Ok((server, tools))) = listing.join_next().await {
        lists.insert(server, tools);
    }
    let listed = daemon_listed(steps).await;
    let own = listed.map(|listed| &listed.steps[..]);
    let direct = listed.map_or(&[][..], |listed| &listed.direct[..]);
    let sonny = steps.and_then(Steps::own);
    let from: Vec<_> = (servers.into_iter())
        .filter_map(|(server, config)| {
            let tools = lists.remove(&server)?;
            Some((server, config, tools))
        })
        .collect();
    if read_only {
        let reads = |tools: Arc<[Value]>| -> Arc<[Value]> {
            (tools.iter())
                .filter(|tool| tool["annotations"]["readOnlyHint"] == true)
                .cloned()
                .collect()
        };
        let from = (from.into_iter())
            .map(|(server, config, tools)| (server, config, tools.map(reads)))
            .collect();
        return Arc::new(build(from, own, direct, sonny));
    }
    let key = sonny.map(|sonny| sonny.digest.clone());
    let same = |kept: &Catalog| {
        kept.own == own.is_some() && kept.sonny == key && same_listings(&kept.from, &from)
    };
    if let Some(kept) = hub
        .catalogs()
        .lock()
        .unwrap()
        .iter()
        .find(|kept| same(kept))
    {
        return Arc::clone(kept);
    }
    let built = Arc::new(build(from, own, direct, sonny));
    // One kept for each set of the agent's own tools, of the servers as
    // they list now: a lead's scripts and its tasks' each find theirs.
    let mut kept = hub.catalogs().lock().unwrap();
    kept.retain(|kept| {
        (kept.own != built.own || kept.sonny != built.sonny)
            && same_listings(&kept.from, &built.from)
    });
    kept.push(Arc::clone(&built));
    built
}

/// Whether two catalogs were built from the same servers' listings: the
/// same configuration, and the very listing each kept, or the same
/// failure.
fn same_listings(a: &[Listed], b: &[Listed]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(a, b)| {
            a.0 == b.0
                && a.1 == b.1
                && match (&a.2, &b.2) {
                    (Ok(a), Ok(b)) => Arc::ptr_eq(a, b),
                    (Err(a), Err(b)) => a == b,
                    _ => false,
                }
        })
}

/// A catalog of `from`'s tools, the agent's `own` first under their own
/// names, then `sonny`'s, the tools Sonny answers for it; `direct` names
/// the agent's own that run only as its model's call.
fn build(
    from: Vec<Listed>,
    own: Option<&[Value]>,
    direct: &[String],
    sonny: Option<&Own>,
) -> Catalog {
    let mut failed: Vec<String> = (from.iter())
        .filter_map(|(_, _, tools)| tools.as_ref().err().cloned())
        .collect();
    let collided = collisions(
        from.iter()
            .filter_map(|(server, _, tools)| Some((server.as_str(), &tools.as_ref().ok()?[..]))),
    );
    failed.extend(collided.values().cloned());
    let mut nested = BTreeMap::new();
    let mut listed = Vec::new();
    for tool in own.unwrap_or_default() {
        let Some((name, tool, entry)) = own_tool(tool, Runs::Daemon) else {
            continue;
        };
        nested.insert(name, tool);
        listed.push(entry);
    }
    for tool in sonny.map_or(&[][..], |sonny| &sonny.tools[..]) {
        let Some((name, tool, entry)) = own_tool(tool, Runs::Sonny) else {
            continue;
        };
        if nested.contains_key(&name) {
            continue;
        }
        nested.insert(name, tool);
        listed.push(entry);
    }
    for (server, config, tools) in &from {
        let Ok(tools) = tools else {
            continue;
        };
        for tool in tools.iter() {
            let name = tool["name"].as_str().unwrap_or_default();
            let id = identifier(server, name);
            if collided.contains_key(&id) {
                continue;
            }
            let description = declaration(server, tool);
            listed.push(json!({"name": id, "description": description}));
            let asks = config.approval_mode(name).asks(&tool["annotations"]);
            // The agent's own tools keep their names.
            nested.entry(id).or_insert_with(|| Nested {
                server: server.clone(),
                tool: name.to_owned(),
                description,
                asks,
                facts: Facts {
                    kind: "mcp",
                    place: Some(mcp_place(config)),
                    access: mcp_access(&tool["annotations"]),
                },
                runs: Runs::Server,
                schema: (asks && tool["inputSchema"].is_object())
                    .then(|| Arc::new(tool["inputSchema"].clone())),
            });
        }
    }
    let listed = Value::Array(listed).to_string();
    let names: Vec<Value> = (nested.iter())
        .map(|(id, tool)| json!([id, tool.server, tool.tool, tool.description]))
        .collect();
    let kept = json!({"listed": listed, "names": names}).to_string();
    Catalog {
        own: own.is_some(),
        sonny: sonny.map(|sonny| sonny.digest.clone()),
        direct: direct.into(),
        from,
        nested: Arc::new(nested),
        listed: Arc::from(listed),
        failed: Arc::new(failed),
        hash: journal::hash(&kept),
        kept,
    }
}

/// The agent's own tools a script calls, as its daemon's `tools` lists
/// those that run as steps; none for a call made over a link. Whatever
/// the setting says now: an agent's turn keeps the tools it began with,
/// and its daemon gates each step as it would the same call made directly.
async fn daemon_listed(steps: Option<&Steps>) -> Option<&'static DaemonTools> {
    let Some(Via::Daemon { client, .. }) = steps.filter(|s| !s.commanded).map(|steps| &steps.via)
    else {
        return None;
    };
    // The daemon's tools are its build's, so they are asked once.
    static LISTED: tokio::sync::OnceCell<DaemonTools> = tokio::sync::OnceCell::const_new();
    let asked = LISTED.get_or_try_init(|| async {
        let listed = client.request("tools", json!({})).await.map_err(|_| ())?;
        let tools = listed["tools"].as_array().ok_or(())?;
        let (steps, direct): (Vec<&Value>, Vec<&Value>) =
            tools.iter().partition(|tool| tool["step"] == true);
        Ok::<_, ()>(DaemonTools {
            steps: steps.into_iter().cloned().collect(),
            direct: (direct.iter())
                .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
                .collect(),
        })
    });
    asked.await.ok()
}

/// The agent's own tools, as its daemon lists them: those that run as
/// steps, and the names of those that run only as its model's call.
struct DaemonTools {
    steps: Vec<Value>,
    direct: Vec<String>,
}

/// One of the agent's own tools, which `runs` runs, with its declaration.
fn own_tool(tool: &Value, runs: Runs) -> Option<(String, Nested, Value)> {
    let name = tool["name"].as_str()?.to_owned();
    let mut text = format!("### `{name}`");
    if let Some(about) = tool["description"].as_str().map(str::trim) {
        text.push('\n');
        text.push_str(about);
    }
    let input = typescript(&tool["parameters"]);
    let output = match runs {
        Runs::Daemon => resolves_to(&name),
        _ => "unknown",
    };
    text.push_str(&format!(
        "\n```ts\ndeclare const tools: {{ {name}(args: {input}): Promise<{output}>; }};\n```"
    ));
    let nested = Nested {
        server: String::new(),
        tool: name.clone(),
        description: text.clone(),
        asks: false,
        facts: Facts {
            kind: "daemon",
            place: None,
            access: None,
        },
        runs,
        schema: (tool["parameters"].is_object()).then(|| Arc::new(tool["parameters"].clone())),
    };
    Some((
        name.clone(),
        nested,
        json!({"name": name, "description": text}),
    ))
}

/// What `exec` answers: how the script ended, its time and calls, then
/// what it printed within `budget`.
fn said(
    ended: &Ended,
    started: Instant,
    calls: &BTreeMap<String, usize>,
    mut output: Output,
) -> (String, Option<String>) {
    let status = match ended {
        // A script that caught the error of a line it could not print
        // still failed: what it said did not all go out.
        Ended::Completed if output.broken.is_some() => "Script failed".to_owned(),
        Ended::Completed => "Script completed".to_owned(),
        Ended::Failed(_) => "Script failed".to_owned(),
        Ended::Terminated(why) => format!("Script terminated: {why}"),
    };
    let mut head = format!(
        "{status}\nWall time {:.1} seconds\n",
        started.elapsed().as_secs_f64()
    );
    if !calls.is_empty() {
        let each: Vec<String> = calls
            .iter()
            .map(|(server, n)| format!("{server} {n}"))
            .collect();
        head.push_str(&format!("Calls: {}\n", each.join(", ")));
    }
    head.push_str("Output:\n");
    if let (Ended::Completed, Some(broken)) = (ended, &output.broken) {
        head.push_str(&format!("Script error:\n{broken}"));
    } else if let (Ended::Failed(error), Sink::Printed | Sink::Streamed(_)) = (ended, &output.sink)
    {
        head.push_str(&format!("Script error:\n{error}"));
    } else if let Ended::Failed(error) = ended {
        if output.total > 0 {
            output.add("\n");
        }
        output.add(&format!("Script error:\n{error}"));
    }
    let (shown, sent) = output.finish();
    (head + &shown, sent)
}

/// What a script printed, a line for each `text()`. It keeps in memory
/// the bytes the model is shown, its budget at most `OUTPUT_BYTES`: past
/// them, its first half and its latest. The whole of it goes to its
/// [`Sink`] as it is printed, once it passes them, so the file the result
/// names holds every byte, never a cut copy.
struct Output {
    /// The bytes shown: the budget, at most `OUTPUT_BYTES`.
    window: usize,
    head: String,
    /// The latest output once the head is full, up to the window, so that
    /// it is cut once per half rather than on every line.
    tail: String,
    lines: usize,
    /// Why what is said can no longer be printed: stdout closed or full.
    broken: Option<String>,
    /// Every byte printed.
    total: u64,
    sink: Sink,
}

/// Where the whole of an output past its window goes.
enum Sink {
    /// Nowhere: there is no home to save it in.
    Dropped,
    /// To a file of its own in this folder, opened when the output first
    /// passes its window and written as the script prints, or why it could
    /// not be opened.
    File(PathBuf, Option<Result<Saving, String>>),
    /// Kept to hand back to the machine that called over a link, under the
    /// name of its file there, up to `LENT_BYTES`, and whether it reached
    /// that bound: past it nothing more is kept, so the kept bytes stay the
    /// output's start.
    Sent(PathBuf, Option<String>, bool),
    /// To stdout as it is said, a line for each `text()`.
    Printed,
    /// To the command that made the call, a line for each `text()`.
    Streamed(std::sync::mpsc::SyncSender<String>),
}

/// The most of an output a saved file holds: a sanity bound on a script
/// that prints without end, far past anything a model reads.
const SAVED_BYTES: u64 = 1 << 30;

/// The most of an output a machine that lends `exec` hands back over the
/// link, within what one line of it carries, escaped, beside the answer.
const LENT_BYTES: usize = 4 << 20;

/// A file an output is being saved to.
struct Saving {
    path: PathBuf,
    /// Closed once it is full or a write failed.
    file: Option<std::io::BufWriter<std::fs::File>>,
    /// Why it holds less than the whole: its bound, or the failure.
    short: Option<String>,
}

impl Saving {
    fn open(dir: &Path) -> Result<Saving, String> {
        use std::os::unix::fs::OpenOptionsExt;
        let dir = fresh(dir)?;
        let path = dir.join(format!("{}.txt", stamp()));
        // Its owner's alone: what a script prints may be private.
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| e.to_string())?;
        Ok(Saving {
            path,
            file: Some(std::io::BufWriter::with_capacity(64 << 10, file)),
            short: None,
        })
    }

    /// Append `text`, at `at` bytes into the output.
    fn write(&mut self, text: &str, at: u64) {
        use std::io::Write;
        let Some(file) = &mut self.file else {
            return;
        };
        let room = SAVED_BYTES.saturating_sub(at) as usize;
        let fits = match text.len() <= room {
            true => text.len(),
            false => floor(text, room),
        };
        if let Err(error) = file.write_all(&text.as_bytes()[..fits]) {
            self.close(Some(error.to_string()));
        } else if fits < text.len() {
            self.close(Some(format!(
                "past the {} GB a saved output holds",
                SAVED_BYTES >> 30
            )));
        }
    }

    /// Flush and close it, saying why it holds no more when it is cut short.
    fn close(&mut self, short: Option<String>) {
        use std::io::Write;
        if let Some(mut file) = self.file.take()
            && let Err(error) = file.flush()
        {
            self.short.get_or_insert(error.to_string());
        }
        if let Some(short) = short {
            self.short.get_or_insert(short);
        }
    }

    /// What the cut says of it: where the whole is, or how much of it.
    fn said(mut self, total: u64) -> String {
        self.close(None);
        let path = self.path.display();
        match self.short {
            None => format!("; the whole output is in {path}"),
            Some(why) => {
                let saved = std::fs::metadata(&self.path).map_or(0, |m| m.len());
                format!(
                    "; its first {saved} of {total} bytes are in {path}, the rest not saved: {why}"
                )
            }
        }
    }
}

impl Output {
    /// An output shown within `tokens`, of about four bytes each, its
    /// whole going to `whole`.
    fn new(tokens: usize, whole: &Whole<'_>) -> Self {
        let sink = match whole {
            Whole::Saved(Some(dir)) => Sink::File(dir.join("output"), None),
            Whole::Saved(None) => Sink::Dropped,
            Whole::Sent(named, _) => Sink::Sent(named.to_path_buf(), None, false),
            Whole::Printed => Sink::Printed,
            Whole::Streamed(lines) => Sink::Streamed(lines.clone()),
        };
        Output {
            window: tokens.saturating_mul(4).min(OUTPUT_BYTES),
            head: String::new(),
            tail: String::new(),
            lines: 0,
            broken: None,
            total: 0,
            sink,
        }
    }

    fn push(&mut self, text: &str) {
        if let Sink::Streamed(lines) = &self.sink {
            if text.starts_with(OPEN) || self.broken.is_some() {
                return;
            }
            // Waits while the command reads what came before, on a worker
            // of its own; fails at once when the command is gone or its
            // call stopped.
            let sent = match lines.try_send(text.to_owned()) {
                Err(std::sync::mpsc::TrySendError::Full(line)) => {
                    JS_POOL.blocking(|| lines.send(line).is_ok())
                }
                sent => sent.is_ok(),
            };
            if !sent {
                self.broken = Some("its command no longer reads its output".into());
                return;
            }
            self.lines += 1;
            self.total += text.len() as u64 + 1;
            return;
        }
        if let Sink::Printed = self.sink {
            // An image has nowhere to go on stdout: its mark prints nothing.
            if text.starts_with(OPEN) {
                return;
            }
            use std::io::Write;
            if self.broken.is_some() {
                return;
            }
            let mut out = std::io::stdout().lock();
            if let Err(error) = writeln!(out, "{text}").and_then(|_| out.flush()) {
                self.broken = Some(format!("its output could not be written: {error}"));
                return;
            }
            self.lines += 1;
            self.total += text.len() as u64 + 1;
            return;
        }
        if self.lines > 0 {
            self.add("\n");
        }
        self.lines += 1;
        self.add(text);
    }

    fn add(&mut self, mut text: &str) {
        let at = self.total;
        self.total += text.len() as u64;
        let half = self.window / 2;
        if at as usize == self.head.len() {
            // Nothing past the window yet: all of it is in the head.
            if self.head.len() + text.len() <= self.window {
                self.head.push_str(text);
                return;
            }
            self.spill();
            self.save(text, at);
            // Past the window: the head is the first half of the output,
            // whether the output so far fills it or this text does.
            if self.head.len() > half {
                let cut = floor(&self.head, half);
                self.tail = self.head.split_off(cut);
            } else {
                let fill = floor(text, half - self.head.len());
                self.head.push_str(&text[..fill]);
                text = &text[fill..];
            }
        } else {
            self.save(text, at);
        }
        let keep = text.len().min(2 * half);
        let start = ceil(text, text.len() - keep);
        self.tail.push_str(&text[start..]);
        if self.tail.len() > 2 * half {
            let cut = ceil(&self.tail, self.tail.len() - half);
            self.tail.drain(..cut);
        }
    }

    /// Start the whole with what is in the head, all of the output so far,
    /// as the output first passes the window.
    fn spill(&mut self) {
        let head = self.head.as_str();
        match &mut self.sink {
            Sink::Dropped => {}
            Sink::File(dir, saving) => {
                // A folder or a file that cannot be made leaves the output
                // unsaved, as no home does, and says so.
                // Files, which may stall: on a worker handed on meanwhile.
                *saving = Some(JS_POOL.blocking(|| {
                    let mut opened = Saving::open(dir);
                    if let Ok(saving) = &mut opened {
                        saving.write(head, 0);
                    }
                    opened
                }));
            }
            Sink::Sent(_, whole, _) => *whole = Some(head.to_owned()),
            Sink::Printed | Sink::Streamed(_) => {}
        }
    }

    fn save(&mut self, text: &str, at: u64) {
        match &mut self.sink {
            Sink::Dropped => {}
            Sink::File(_, Some(Ok(saving))) => JS_POOL.blocking(|| saving.write(text, at)),
            Sink::File(..) => {}
            Sink::Sent(_, Some(whole), full @ false) => {
                let room = LENT_BYTES.saturating_sub(whole.len());
                if room < text.len() {
                    *full = true;
                }
                whole.push_str(&text[..floor(text, room.min(text.len()))]);
            }
            Sink::Sent(..) | Sink::Printed | Sink::Streamed(_) => {}
        }
    }

    /// What the model is shown of the output so far, while the script
    /// runs: the bytes cut from between its halves counted.
    fn so_far(&self) -> String {
        if self.total as usize == self.head.len() {
            return self.head.clone();
        }
        let half = self.window / 2;
        let tail = &self.tail[ceil(&self.tail, self.tail.len().saturating_sub(half))..];
        let cut = (self.total - (self.head.len() + tail.len()) as u64).div_ceil(4);
        format!("{}\n…{cut} tokens truncated…\n{tail}", self.head)
    }

    /// Whether [`Output::finish`] needs blocking file I/O to flush and close a
    /// spilled output file.
    fn needs_io(&self) -> bool {
        self.total as usize != self.head.len() && matches!(self.sink, Sink::File(_, Some(Ok(_))))
    }

    /// What the model is shown, the bytes cut from between its halves
    /// counted and where the whole of it is named, and the whole to hand
    /// back over a link, once it passed the window.
    fn finish(self) -> (String, Option<String>) {
        let Output {
            window,
            head,
            mut tail,
            total,
            sink,
            ..
        } = self;
        // Printed as it was said, it holds nothing more to show.
        if total as usize == head.len() || matches!(sink, Sink::Printed | Sink::Streamed(_)) {
            return (head, None);
        }
        let half = window / 2;
        if tail.len() > half {
            let cut = ceil(&tail, tail.len() - half);
            tail.drain(..cut);
        }
        let cut = (total - (head.len() + tail.len()) as u64).div_ceil(4);
        let (whole, sent) = match sink {
            Sink::Dropped | Sink::Printed | Sink::Streamed(_) => (String::new(), None),
            Sink::File(_, Some(Ok(saving))) => (saving.said(total), None),
            Sink::File(_, Some(Err(error))) => (format!("; it could not be saved: {error}"), None),
            Sink::File(_, None) => (String::new(), None),
            Sink::Sent(named, whole, _) => {
                let whole = whole.unwrap_or_default();
                let named = named.display();
                let said = match whole.len() as u64 == total {
                    true => format!("; the whole output is in {named}"),
                    false => format!(
                        "; its first {} of {total} bytes are in {named}, the rest not sent: past the {} MB a linked machine sends back",
                        whole.len(),
                        LENT_BYTES >> 20
                    ),
                };
                (said, Some(whole))
            }
        };
        (
            format!("{head}\n…{cut} tokens truncated{whole}…\n{tail}"),
            sent,
        )
    }
}

/// The last char boundary of `text` at or before `at`.
fn floor(text: &str, mut at: usize) -> usize {
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// The first char boundary of `text` at or after `at`.
fn ceil(text: &str, mut at: usize) -> usize {
    while !text.is_char_boundary(at) {
        at += 1;
    }
    at
}

/// Halts the script when the answer is dropped or done.
struct Stop(Arc<Halt>);
impl Drop for Stop {
    fn drop(&mut self) {
        self.0.stop();
    }
}

/// Whether a script was stopped, its answer dropped as an interrupted or
/// paused turn drops it: from then on it makes no call and stores nothing,
/// whatever its JavaScript does before the interrupt ends it, and its run
/// ends at once rather than at the next look.
#[derive(Default)]
struct Halt {
    stopped: AtomicBool,
    woken: tokio::sync::Notify,
}

impl Halt {
    fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.woken.notify_waiters();
    }

    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    /// Done once the script is stopped.
    async fn stopped(&self) {
        loop {
            // Made before the look, so a stop between the two still wakes it.
            let woken = self.woken.notified();
            if self.is_stopped() {
                return;
            }
            woken.await;
        }
    }

    /// The refusal of what a stopped script asks for.
    fn refuse(&self, what: &str) -> Result<(), String> {
        match self.is_stopped() {
            true => Err(format!("{what} refused: its turn ended")),
            false => Ok(()),
        }
    }
}

/// How long the outputs scripts save are kept.
const KEPT: Duration = Duration::from_secs(7 * 24 * 3600);

/// Remove files in `dir` older than [`KEPT`].
fn prune_old(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let old = (entry.metadata().and_then(|m| m.modified()).ok())
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > KEPT);
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Make the output folder and prune it off the runtime thread. A
/// spill in a script need not wait for the scan of earlier outputs.
fn fresh(dir: &Path) -> Result<&Path, String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let dir = dir.to_path_buf();
        handle.spawn_blocking(move || prune_old(&dir));
    } else {
        prune_old(dir);
    }
    Ok(dir)
}

/// A name no other file of this lookout's takes.
fn stamp() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("{now}-{}-{n}", std::process::id())
}

enum Ended {
    Completed,
    Failed(String),
    Terminated(String),
}

/// One script's run: what it reaches and what it said.
struct Run {
    hub: Hub,
    /// The tool host's runtime, where the servers' connections live.
    host: tokio::runtime::Handle,
    nested: Arc<BTreeMap<String, Nested>>,
    /// The tools `tool_search` looks through: those the script was shown
    /// when it began, which a script run again is shown again.
    shown: Arc<BTreeMap<String, Nested>>,
    failed: Arc<Vec<String>>,
    /// The agent's own tools that run only as its model's call.
    direct: Arc<[String]>,
    /// `ALL_TOOLS`, as JSON, parsed only by a script that reads it.
    listed: Arc<str>,
    store: Option<PathBuf>,
    said: Arc<Mutex<Output>>,
    pictures: Arc<Mutex<Vec<Picture>>>,
    calls: Arc<Mutex<BTreeMap<String, usize>>>,
    halt: Arc<Halt>,
    steps: Option<Arc<Steps>>,
    clock: Arc<Clock>,
    /// Woken by `yield_control()`.
    yielding: Arc<tokio::sync::Notify>,
    /// Places for the script's calls in flight.
    at_once: Arc<tokio::sync::Semaphore>,
    /// Where what the script is given is recorded, and what an earlier
    /// run of it was given is read back; none when it could not be made.
    journal: Option<Arc<Journal>>,
    /// What the script's JavaScript and its host share.
    shared: Arc<Shared>,
}

/// What a script's JavaScript asks of the host as it runs, which the host
/// acts on once it waits again; and what it sees of time and chance.
struct Shared {
    /// The calls it made since the host last looked: number, tool and
    /// arguments.
    made: Mutex<Vec<(u64, String, String)>>,
    /// The calls it made in all.
    count: AtomicU64,
    /// The timers it set and cleared since the host last looked, in order.
    timed: Mutex<Vec<Timing>>,
    /// Its clock, in ms since the epoch: when it began, then when it was
    /// last given a result, never going back.
    now_ms: AtomicU64,
    /// What seeds its `Math.random()`.
    seed: u32,
    /// How it ended, once it did: an error, or none.
    ended: Mutex<Option<Option<String>>>,
}

/// A timer a script set, with its delay and when, or one it cleared.
enum Timing {
    Set { id: u64, delay: u64, at_ms: u64 },
    Clear(u64),
}

/// Now, in ms since the epoch.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// A script's two times. Its own, which only its JavaScript spends: it
/// stops while any of its calls waits, for a server, a step or a gate.
/// Its call's, as the daemon counts the call's time: it stops only while a
/// step runs or a call waits for the agent's gate, and it ends once the
/// call yields, since a yielded call has no deadline.
struct Clock {
    times: Mutex<Times>,
    resumed: tokio::sync::Notify,
}

struct Times {
    script: Meter,
    /// None once the call yielded.
    call: Option<Meter>,
}

/// One of a script's times: its deadline, moved later by as long as it
/// was stopped less the JavaScript that ran meanwhile.
struct Meter {
    deadline: Instant,
    /// The calls holding it, since when, and how long JavaScript has run
    /// since.
    waiting: usize,
    since: Instant,
    ran: Duration,
    /// The last interrupt check while calls hold it.
    checked: Option<Instant>,
}

impl Meter {
    fn new(deadline: Instant) -> Self {
        Meter {
            deadline,
            waiting: 0,
            since: Instant::now(),
            ran: Duration::ZERO,
            checked: None,
        }
    }

    fn out(&self, now: Instant) -> bool {
        match self.waiting {
            0 => now >= self.deadline,
            _ => self.ran >= self.deadline.saturating_duration_since(self.since),
        }
    }

    /// An interrupt check, which comes only while JavaScript runs: checks
    /// close together while calls hold the time are a stretch of it, and
    /// spend the time they span.
    fn check(&mut self, now: Instant) {
        if self.waiting == 0 {
            return;
        }
        if let Some(checked) = self.checked
            && now - checked <= RUNNING_GAP
        {
            self.ran += now - checked;
        }
        self.checked = Some(now);
    }

    fn stop(&mut self) {
        if self.waiting == 0 {
            self.since = Instant::now();
            self.ran = Duration::ZERO;
            self.checked = None;
        }
        self.waiting += 1;
    }

    /// Whether it runs again.
    fn resume(&mut self) -> bool {
        self.waiting -= 1;
        if self.waiting > 0 {
            return false;
        }
        self.deadline += self.since.elapsed().saturating_sub(self.ran);
        true
    }

    /// When it runs out, while nothing holds it.
    fn running_until(&self) -> Option<Instant> {
        (self.waiting == 0).then_some(self.deadline)
    }
}

impl Times {
    fn out(&self, now: Instant) -> bool {
        self.script.out(now) || self.call.as_ref().is_some_and(|call| call.out(now))
    }
}

impl Clock {
    fn new(script: Instant, call: Instant) -> Arc<Self> {
        Arc::new(Self {
            times: Mutex::new(Times {
                script: Meter::new(script),
                call: Some(Meter::new(call)),
            }),
            resumed: tokio::sync::Notify::new(),
        })
    }

    fn out(&self) -> bool {
        self.times.lock().unwrap().out(Instant::now())
    }

    /// Whether the time ran out, from the script's interrupt checks.
    fn check(&self) -> bool {
        let now = Instant::now();
        let mut times = self.times.lock().unwrap();
        times.script.check(now);
        if let Some(call) = &mut times.call {
            call.check(now);
        }
        let out = times.out(now);
        drop(times);
        if out {
            self.resumed.notify_waiters();
        }
        out
    }

    /// Stop the script's own time until the guard is dropped, while a
    /// server's tool runs.
    fn wait(self: &Arc<Self>) -> Stopped {
        self.times.lock().unwrap().script.stop();
        Stopped(Arc::clone(self), false)
    }

    /// Stop both times until the guard is dropped, while a step runs or a
    /// call waits on the agent's gate.
    fn stop(self: &Arc<Self>) -> Stopped {
        let mut times = self.times.lock().unwrap();
        times.script.stop();
        if let Some(call) = &mut times.call {
            call.stop();
        }
        Stopped(Arc::clone(self), true)
    }

    /// The call yielded: it has no deadline now, so only the script's own
    /// time bounds it.
    fn yielded(&self) {
        self.times.lock().unwrap().call = None;
        self.resumed.notify_waiters();
    }

    /// Once the time has run out.
    async fn run_out(&self) {
        loop {
            let resumed = self.resumed.notified();
            tokio::pin!(resumed);
            resumed.as_mut().enable();
            let until = {
                let times = self.times.lock().unwrap();
                if times.out(Instant::now()) {
                    return;
                }
                let call = times.call.as_ref().and_then(Meter::running_until);
                match (times.script.running_until(), call) {
                    (Some(script), Some(call)) => Some(script.min(call)),
                    (script, call) => script.or(call),
                }
            };
            match until {
                Some(until) => tokio::select! {
                    _ = tokio::time::sleep_until(until.into()) => {}
                    _ = resumed => {}
                },
                None => resumed.await,
            }
        }
    }
}

/// A stopped time, which runs again once no call holds it; the call's too
/// when it `stops` that.
struct Stopped(Arc<Clock>, bool);

impl Drop for Stopped {
    fn drop(&mut self) {
        let mut times = self.0.times.lock().unwrap();
        let mut resumed = times.script.resume();
        if self.1
            && let Some(call) = &mut times.call
        {
            resumed |= call.resume();
        }
        drop(times);
        if resumed {
            self.0.resumed.notify_waiters();
        }
    }
}

/// The globals the script sees, made from the host's `__` functions. A
/// tool's call is a promise the host settles once it has its result
/// (`__deliver`); `Date` reads the script's clock, and `Math.random()` its
/// seed, so a script run again with the same results makes the same calls
/// (`journal`); and nothing the collector decides reaches it, as Pi's code
/// mode leaves out `WeakRef`.
const PRELUDE: &str = r#"(() => {
  const host = { start: __start, search: __search, text: __text, image: __image, store: __store, load: __load, yield: __yield, now: __now, seed: __seed, tools: __tools, timer: __timer, clear: __clear };
  for (const name of ["__start", "__search", "__text", "__image", "__store", "__load", "__yield", "__now", "__seed", "__tools", "__timer", "__clear"]) delete globalThis[name];
  // `ALL_TOOLS` is made the first time it is read, as Codex's catalog
  // globals are (#61845): most scripts never read it. Once read or set,
  // it is a plain property, as any global the script writes.
  const plain = (value) => Object.defineProperty(globalThis, "ALL_TOOLS", { value, writable: true, enumerable: true, configurable: true });
  Object.defineProperty(globalThis, "ALL_TOOLS", { get() { const all = JSON.parse(host.tools()); plain(all); return all; }, set: plain, enumerable: true, configurable: true });
  const EXIT = globalThis.__exit;
  delete globalThis.__exit;
  delete globalThis.WeakRef;
  delete globalThis.FinalizationRegistry;
  const said = (raw) => { const said = JSON.parse(raw); if ("error" in said) throw new Error(said.error); return said.ok; };
  const show = (value) => typeof value === "string" ? value : (JSON.stringify(value) ?? String(value));
  const waiting = new Map();
  Object.defineProperty(globalThis, "__deliver", { value: (n, raw) => {
    const settle = waiting.get(n);
    if (settle !== undefined) { waiting.delete(n); settle(raw); }
  } });
  const call = (key, args) => new Promise((settle) => { waiting.set(host.start(key, args), settle); });
  const named = {
    tool_search: async (args) => said(host.search(JSON.stringify(args ?? {}))),
  };
  globalThis.tools = new Proxy(named, {
    get(target, key) {
      if (key in target) return target[key];
      if (typeof key !== "string" || key === "then") return undefined;
      return async (args) => said(await call(key, JSON.stringify(args ?? {})));
    },
  });
  globalThis.text = (value) => { const broken = host.text(show(value)); if (broken != null) throw new Error(broken); };
  globalThis.image = (item) => { said(host.image(JSON.stringify(item))); };
  globalThis.store = (key, value) => { said(host.store(String(key), JSON.stringify(value) ?? "null")); };
  globalThis.load = (key) => { const kept = host.load(String(key)); return kept == null ? undefined : JSON.parse(kept); };
  globalThis.exit = () => { throw EXIT; };
  globalThis.yield_control = () => { host.yield(); };
  // Timers as Codex's: a delay that is no positive finite number is 0,
  // and the host fires each through `__fire` once it is due; an error in
  // a callback ends the script, as one in its body does.
  const timers = new Map();
  const trunc = Math.trunc;
  let timer = 0;
  globalThis.setTimeout = (callback, delayMs) => {
    if (typeof callback !== "function") throw new TypeError("setTimeout expects a function callback");
    const delay = +delayMs;
    const id = ++timer;
    timers.set(id, callback);
    host.timer(id, delay > 0 && delay !== Infinity ? trunc(delay) : 0);
    return id;
  };
  globalThis.clearTimeout = (timeoutId) => {
    const id = trunc(+timeoutId);
    if (timers.delete(id)) host.clear(id);
  };
  Object.defineProperty(globalThis, "__fire", { value: (id) => {
    const callback = timers.get(id);
    timers.delete(id);
    try { callback(); } catch (e) { __ended_with(__ended(e)); }
  } });
  const RealDate = Date;
  function ScriptDate(...args) {
    if (new.target === undefined) return new RealDate(host.now()).toString();
    return args.length === 0 ? new RealDate(host.now()) : new RealDate(...args);
  }
  ScriptDate.prototype = RealDate.prototype;
  ScriptDate.now = () => host.now();
  ScriptDate.parse = RealDate.parse;
  ScriptDate.UTC = RealDate.UTC;
  Object.defineProperty(RealDate.prototype, "constructor", { value: ScriptDate, writable: true, configurable: true });
  globalThis.Date = ScriptDate;
  let seed = host.seed() >>> 0;
  Math.random = () => {
    seed = (seed + 0x6d2b79f5) | 0;
    let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
  globalThis.__ended = (e) => e === EXIT ? null : (e instanceof Error ? `${e}${e.stack ? "\n" + e.stack.trimEnd() : ""}` : show(e));
})();"#;

/// The prelude, compiled once a process and loaded into each script's
/// context as bytecode: parsing it anew took about 170 µs of every
/// script's start, loading it about 30.
static PRELUDE_CODE: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| {
    let runtime = Runtime::new().expect("a runtime for the prelude");
    let context = Context::full(&runtime).expect("a context for the prelude");
    context.with(|ctx| {
        let module =
            rquickjs::Module::declare(ctx, "prelude", PRELUDE).expect("the prelude compiles");
        module
            .write(rquickjs::module::WriteOptions::default())
            .expect("the prelude is written")
    })
});

/// Run the prelude in `ctx`, whose globals hold the host's functions.
fn prelude(ctx: &rquickjs::Ctx<'_>) -> rquickjs::Result<()> {
    // SAFETY: the bytecode is the prelude's, written above by this
    // process's own QuickJS.
    let module = unsafe { rquickjs::Module::load(ctx.clone(), &PRELUDE_CODE) }?;
    module.eval()?.1.finish()
}

/// What a script that was run again after the host restarted says when it
/// took another path than the first time.
fn diverged(at: &str) -> Ended {
    Ended::Terminated(format!(
        "it ran again after Sonny's tool host restarted, took another path at {at}, and was \
         stopped there; each call before that ran once"
    ))
}

/// What a call cut off when the host stopped answers, as the daemon tells
/// a model of a call a crash cut off.
fn cut_off(tool: &str) -> String {
    json!({"error": format!(
        "tools.{tool} was cut off when Sonny's tool host restarted: it may have done its \
         work, and was not run again"
    )})
    .to_string()
}

/// How a script's evaluation failed, read off its context.
fn caught(ctx: &rquickjs::Ctx<'_>, error: rquickjs::Error) -> Ended {
    told(ctx.catch(), error)
}

/// How a queued job failed: the runtime keeps its exception aside.
fn job_failed(ctx: &rquickjs::Ctx<'_>, failed: &rquickjs::JobError) -> Ended {
    match failed.into_value(ctx) {
        Ok(thrown) => told(thrown, rquickjs::Error::Exception),
        Err(error) => Ended::Failed(error.to_string()),
    }
}

/// How a script failed, from what it threw.
fn told(thrown: rquickjs::Value<'_>, error: rquickjs::Error) -> Ended {
    let text = match thrown.as_exception() {
        Some(exception) => {
            let message = exception.message().unwrap_or_default();
            let name: String = exception.get("name").unwrap_or_else(|_| "Error".into());
            match exception.stack() {
                Some(stack) if !stack.trim().is_empty() => {
                    format!("{name}: {message}\n{}", stack.trim_end())
                }
                _ => format!("{name}: {message}"),
            }
        }
        None => match error {
            rquickjs::Error::Exception => format!("{thrown:?}"),
            error => error.to_string(),
        },
    };
    Ended::Failed(text)
}

/// The threads every `exec` script's JavaScript runs on: a few for the
/// whole tool host, where each script held a thread and a runtime of its
/// own. A script's runtime waits in `cells` between its turns, and each
/// turn runs on whichever thread is free, so no script waits behind
/// another that holds the thread it ran on before.
struct JsPool {
    jobs: std::sync::mpsc::Sender<Job>,
    taken: Arc<Mutex<std::sync::mpsc::Receiver<Job>>>,
    cells: Mutex<HashMap<u64, JsCell>>,
    next_id: AtomicU64,
    #[cfg(test)]
    workers: usize,
}

/// What a worker needs to make one script's runtime.
struct CellInit {
    listed: Arc<str>,
    shown: Arc<BTreeMap<String, Nested>>,
    store: Option<PathBuf>,
    said: Arc<Mutex<Output>>,
    pictures: Arc<Mutex<Vec<Picture>>>,
    halt: Arc<Halt>,
    clock: Arc<Clock>,
    yielding: Arc<tokio::sync::Notify>,
    journal: Option<Arc<Journal>>,
    shared: Arc<Shared>,
    alive: tokio::sync::SemaphorePermit<'static>,
}

/// A script's runtime between its turns.
struct JsCell {
    // `context` goes before `_runtime`, and `_alive` last, so the script's
    // place among those alive is given up once QuickJS's memory is freed.
    context: Context,
    _runtime: Runtime,
    shared: Arc<Shared>,
    halt: Arc<Halt>,
    clock: Arc<Clock>,
    _alive: tokio::sync::SemaphorePermit<'static>,
}

/// How a turn of a script's JavaScript ended.
enum Turn {
    /// The script waits on a call; its runtime is kept for the next turn.
    Suspended,
    /// The script ended; its runtime is gone.
    Ended(Ended),
}

enum Job {
    Init {
        id: u64,
        init: Box<CellInit>,
        code: String,
        /// The script's time stands while the job waits for a worker.
        queued: Stopped,
        reply: tokio::sync::oneshot::Sender<Result<Turn, String>>,
    },
    /// A call's result, or a timer due (`timer`, `call` its id).
    Deliver {
        id: u64,
        call: u64,
        timer: bool,
        raw: String,
        queued: Stopped,
        reply: tokio::sync::oneshot::Sender<Turn>,
    },
    Drop(u64),
}

static JS_POOL: std::sync::LazyLock<JsPool> = std::sync::LazyLock::new(JsPool::new);

thread_local! {
    /// On a pool worker: whether it gave its place to a new worker, having
    /// blocked in its job, and leaves once that job is done.
    static WORKER: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

impl JsPool {
    fn new() -> Self {
        let workers = std::thread::available_parallelism()
            .map_or(2, |n| n.get())
            .clamp(2, 8);
        let (jobs, taken) = std::sync::mpsc::channel::<Job>();
        let taken = Arc::new(Mutex::new(taken));
        for _ in 0..workers {
            Self::worker(Arc::clone(&taken));
        }
        Self {
            jobs,
            taken,
            cells: Mutex::default(),
            next_id: AtomicU64::new(1),
            #[cfg(test)]
            workers,
        }
    }

    fn worker(taken: Arc<Mutex<std::sync::mpsc::Receiver<Job>>>) {
        std::thread::Builder::new()
            .name("exec-js".into())
            .spawn(move || {
                WORKER.set(Some(false));
                loop {
                    let job = taken.lock().unwrap().recv();
                    match job {
                        Ok(job) => JS_POOL.run(job),
                        Err(_) => return,
                    }
                    if WORKER.get() == Some(true) {
                        return;
                    }
                }
            })
            .expect("spawn exec QuickJS worker");
    }

    /// Run `f`, which may block for long outside JavaScript (a file, or a
    /// command that reads slowly): on a worker, a new worker takes the
    /// queue first and this one leaves once its job is done, as Go's
    /// scheduler hands a thread's work on when it blocks in a system call.
    /// One handoff covers the rest of the job.
    fn blocking<T>(&self, f: impl FnOnce() -> T) -> T {
        if WORKER.get() == Some(false) {
            WORKER.set(Some(true));
            Self::worker(Arc::clone(&self.taken));
        }
        f()
    }

    fn send(&self, job: Job) {
        // The workers live as long as the process.
        let _ = self.jobs.send(job);
    }

    fn run(&self, job: Job) {
        match job {
            Job::Init {
                id,
                init,
                code,
                queued,
                reply,
            } => {
                drop(queued);
                let _ = reply.send(self.begin(id, *init, &code));
            }
            Job::Deliver {
                id,
                call,
                timer,
                raw,
                queued,
                reply,
            } => {
                drop(queued);
                let _ = reply.send(self.deliver(id, call, timer, raw));
            }
            Job::Drop(id) => {
                let cell = self.cells.lock().unwrap().remove(&id);
                drop(cell);
            }
        }
    }

    /// Keep a script's runtime for its next turn, unless the script was
    /// let go while this turn ran: that drop came before, and found none.
    fn keep(&self, id: u64, cell: JsCell) {
        let mut cells = self.cells.lock().unwrap();
        if !cell.halt.is_stopped() {
            cells.insert(id, cell);
        }
    }

    fn begin(&self, id: u64, init: CellInit, code: &str) -> Result<Turn, String> {
        if init.halt.is_stopped() {
            return Ok(Turn::Ended(Ended::Terminated("its turn ended".into())));
        }
        if init.clock.out() {
            return Ok(Turn::Ended(Ended::Terminated("it ran out of time".into())));
        }
        let runtime = Runtime::new().map_err(|e| e.to_string())?;
        runtime.set_memory_limit(MEMORY);
        let (halt, clock) = (Arc::clone(&init.halt), Arc::clone(&init.clock));
        runtime.set_interrupt_handler(Some(Box::new(move || halt.is_stopped() || clock.check())));
        let context = Context::full(&runtime).map_err(|e| e.to_string())?;
        let begun = context.with(|ctx| {
            install_globals(&init, &ctx)
                .and_then(|()| prelude(&ctx))
                .map_err(|error| caught(&ctx, error))?;
            // The script on the wrapper's first line, so its line numbers hold.
            let wrapped = format!(
                "(async () => {{{code}\n}})().then(() => __ended_with(null), (e) => __ended_with(__ended(e)))"
            );
            ctx.eval::<(), _>(wrapped)
                .map_err(|error| caught(&ctx, error))?;
            ctx.drain_jobs().map_err(|failed| job_failed(&ctx, &failed))
        });
        if let Some(ended) = finish_turn(begun, &init.shared, &init.halt, &init.clock) {
            return Ok(Turn::Ended(ended));
        }
        let cell = JsCell {
            context,
            _runtime: runtime,
            shared: init.shared,
            halt: init.halt,
            clock: init.clock,
            _alive: init.alive,
        };
        self.keep(id, cell);
        Ok(Turn::Suspended)
    }

    fn deliver(&self, id: u64, call: u64, timer: bool, raw: String) -> Turn {
        let cell = self.cells.lock().unwrap().remove(&id);
        let Some(cell) = cell else {
            return Turn::Ended(Ended::Terminated("its turn ended".into()));
        };
        if cell.halt.is_stopped() {
            return Turn::Ended(Ended::Terminated("its turn ended".into()));
        }
        if cell.clock.out() {
            return Turn::Ended(Ended::Terminated("it ran out of time".into()));
        }
        let step = cell.context.with(|ctx| {
            let handed = match timer {
                true => (ctx.globals().get::<_, Function>("__fire"))
                    .and_then(|fire| fire.call::<_, ()>((call as f64,))),
                false => (ctx.globals().get::<_, Function>("__deliver"))
                    .and_then(|deliver| deliver.call::<_, ()>((call as f64, raw))),
            };
            handed.map_err(|error| caught(&ctx, error))?;
            ctx.drain_jobs().map_err(|failed| job_failed(&ctx, &failed))
        });
        match finish_turn(step, &cell.shared, &cell.halt, &cell.clock) {
            Some(ended) => Turn::Ended(ended),
            None => {
                self.keep(id, cell);
                Turn::Suspended
            }
        }
    }

    #[cfg(test)]
    fn live_cells(&self) -> usize {
        self.cells.lock().unwrap().len()
    }
}

/// Lets go of a script's runtime however its drive ends, a dropped
/// future included.
struct CellGuard {
    id: u64,
    halt: Arc<Halt>,
    /// The runtime ended with the script's last turn: nothing to let go.
    ended: bool,
}

impl Drop for CellGuard {
    fn drop(&mut self) {
        // Stopped first, so a turn running now does not keep the runtime.
        self.halt.stop();
        if !self.ended {
            JS_POOL.send(Job::Drop(self.id));
        }
    }
}

fn finish_turn(
    step: Result<(), Ended>,
    shared: &Shared,
    halt: &Halt,
    clock: &Clock,
) -> Option<Ended> {
    let ended = match step {
        Err(ended) => ended,
        Ok(()) => match shared.ended.lock().unwrap().take() {
            Some(None) => Ended::Completed,
            Some(Some(error)) => Ended::Failed(error),
            None => return None,
        },
    };
    Some(match ended {
        // An interrupt ends the evaluation as an uncatchable error.
        Ended::Failed(_) if halt.is_stopped() => Ended::Terminated("its turn ended".into()),
        Ended::Failed(_) if clock.out() => Ended::Terminated("it ran out of time".into()),
        ended => ended,
    })
}

/// Journal work, off the tool host's runtime: a record can hold a whole
/// result.
async fn journaled<T: Send + 'static>(
    journal: &Arc<Journal>,
    work: impl FnOnce(&Journal) -> T + Send + 'static,
) -> T {
    let journal = Arc::clone(journal);
    match tokio::task::spawn_blocking(move || work(&journal)).await {
        Ok(done) => done,
        Err(failed) => std::panic::resume_unwind(failed.into_panic()),
    }
}

fn install_globals<'js>(init: &CellInit, ctx: &rquickjs::Ctx<'js>) -> rquickjs::Result<()> {
    let globals = ctx.globals();
    let exit = rquickjs::Object::new(ctx.clone())?;
    globals.set("__exit", exit)?;
    let listed = Arc::clone(&init.listed);
    globals.set(
        "__tools",
        Function::new(ctx.clone(), move || listed.to_string())?,
    )?;
    let shared = Arc::clone(&init.shared);
    globals.set(
        "__ended_with",
        Function::new(ctx.clone(), move |error: Option<String>| {
            // The first way it ended holds: a timer's error, before
            // the body it let on ends too.
            shared.ended.lock().unwrap().get_or_insert(error);
        })?,
    )?;
    let said = Arc::clone(&init.said);
    globals.set(
        "__text",
        Function::new(ctx.clone(), move |text: String| {
            let mut said = said.lock().unwrap();
            said.push(&text.replace([OPEN, CLOSE], ""));
            // Said where it cannot go: the script stops on it.
            said.broken.clone()
        })?,
    )?;
    let shared = Arc::clone(&init.shared);
    globals.set(
        "__start",
        Function::new(ctx.clone(), move |id: String, arguments: String| -> f64 {
            let n = shared.count.fetch_add(1, Ordering::SeqCst) + 1;
            shared.made.lock().unwrap().push((n, id, arguments));
            n as f64
        })?,
    )?;
    let shown = Arc::clone(&init.shown);
    globals.set(
        "__search",
        Function::new(ctx.clone(), move |arguments: String| {
            search(&shown, &arguments).to_string()
        })?,
    )?;
    let shared = Arc::clone(&init.shared);
    globals.set(
        "__now",
        Function::new(ctx.clone(), move || {
            shared.now_ms.load(Ordering::SeqCst) as f64
        })?,
    )?;
    let shared = Arc::clone(&init.shared);
    globals.set(
        "__timer",
        Function::new(ctx.clone(), move |id: f64, delay: f64| {
            let (id, delay, at_ms) = (id as u64, delay as u64, now_ms());
            (shared.timed.lock().unwrap()).push(Timing::Set { id, delay, at_ms });
        })?,
    )?;
    let shared = Arc::clone(&init.shared);
    globals.set(
        "__clear",
        Function::new(ctx.clone(), move |id: f64| {
            shared.timed.lock().unwrap().push(Timing::Clear(id as u64));
        })?,
    )?;
    let seed = init.shared.seed;
    globals.set("__seed", Function::new(ctx.clone(), move || seed as f64)?)?;
    let (said, pictures) = (Arc::clone(&init.said), Arc::clone(&init.pictures));
    globals.set(
        "__image",
        Function::new(ctx.clone(), move |item: String| {
            said_of(image(&item).and_then(|picture| {
                let mut pictures = pictures.lock().unwrap();
                let bytes: usize = pictures.iter().map(|p| p.bytes).sum();
                if pictures.len() == PICTURES || bytes + picture.bytes > PICTURE_BYTES {
                    return Err(format!(
                        "image() refused: a result holds up to {PICTURES} images, {} MB together",
                        PICTURE_BYTES >> 20
                    ));
                }
                let mark = format!("{OPEN}{}{CLOSE}", pictures.len());
                pictures.push(picture);
                said.lock().unwrap().push(&mark);
                Ok("shown".to_owned())
            }))
        })?,
    )?;
    // What `store()` said is recorded, and a script run again is told
    // it without writing again: a later script may have changed the key.
    let (store, halt, journal) = (
        init.store.clone(),
        Arc::clone(&init.halt),
        init.journal.clone(),
    );
    globals.set(
        "__store",
        Function::new(ctx.clone(), move |key: String, value: String| {
            if let Some(journal) = &journal
                && let Some(said) = journal.replay.lock().unwrap().stores.pop_front()
            {
                return said;
            }
            // Files, which may stall: on a worker handed on meanwhile.
            JS_POOL.blocking(|| {
                let said = said_of(
                    (halt.refuse("store()"))
                        .and_then(|()| store.as_deref().ok_or("no HOME".into()))
                        .and_then(|file| keep(file, &key, &value))
                        .map(|()| "stored".to_owned()),
                );
                if let Some(journal) = &journal {
                    journal.stored(&said);
                }
                said
            })
        })?,
    )?;
    let yielding = Arc::clone(&init.yielding);
    globals.set(
        "__yield",
        Function::new(ctx.clone(), move || yielding.notify_one())?,
    )?;
    // What `load()` read is recorded, as nothing else keeps it: a script
    // run again reads what it read the first time.
    let (store, journal) = (init.store.clone(), init.journal.clone());
    globals.set(
        "__load",
        Function::new(ctx.clone(), move |key: String| -> Option<String> {
            if let Some(journal) = &journal
                && let Some(read) = journal.replay.lock().unwrap().loads.pop_front()
            {
                return read;
            }
            JS_POOL.blocking(|| {
                let read = store
                    .as_deref()
                    .and_then(|store| kept(store).get(&key).map(Value::to_string));
                if let Some(journal) = &journal {
                    journal.load(&read);
                }
                read
            })
        })?,
    )?;
    Ok(())
}

impl Run {
    /// Run the script: its JavaScript on the shared [`JsPool`] until it
    /// waits on a call, then the next result given to it, one at a time,
    /// so that what it does depends only on what it is given and in what
    /// order. An earlier run's results come first, from the journal,
    /// checked against the calls it makes again; then those of the calls a
    /// restart cut off, as errors; then the live ones as they come, among
    /// them those of the daemon steps a restart cut off, rejoined.
    async fn drive(
        self,
        code: String,
        alive: tokio::sync::SemaphorePermit<'static>,
    ) -> Result<Ended, String> {
        let id = JS_POOL.next_id.fetch_add(1, Ordering::Relaxed);
        let mut cell = CellGuard {
            id,
            halt: Arc::clone(&self.halt),
            ended: false,
        };
        let init = Box::new(CellInit {
            listed: Arc::clone(&self.listed),
            shown: Arc::clone(&self.shown),
            store: self.store.clone(),
            said: Arc::clone(&self.said),
            pictures: Arc::clone(&self.pictures),
            halt: Arc::clone(&self.halt),
            clock: Arc::clone(&self.clock),
            yielding: Arc::clone(&self.yielding),
            journal: self.journal.clone(),
            shared: Arc::clone(&self.shared),
            alive,
        });
        let (reply, begun) = tokio::sync::oneshot::channel();
        JS_POOL.send(Job::Init {
            id,
            init,
            code,
            queued: self.clock.wait(),
            reply,
        });
        match self.turn(begun).await {
            Ok(Ok(Turn::Suspended)) => {}
            Ok(Ok(Turn::Ended(ended))) => {
                cell.ended = true;
                return Ok(ended);
            }
            // No runtime was made.
            Ok(Err(error)) => {
                cell.ended = true;
                return Err(error);
            }
            Err(ended) => return Ok(ended),
        }
        let (given, mut results) = tokio::sync::mpsc::unbounded_channel();
        let mut flying: HashMap<u64, Abort<()>> = HashMap::new();
        // The calls running when the host stopped, to be told so once the
        // journal is used up.
        let mut cut = VecDeque::new();
        // The place of the call whose result is being handed over, so no
        // more results wait outside the script than calls may fly.
        let mut held: Option<Place> = None;
        // The timers set and not yet fired nor cleared, by when they are
        // due, and while there are any, the script's own time stopped, as
        // for a server's tool: it waits on them.
        let (mut due, mut timers) = (BTreeSet::new(), HashMap::new());
        let mut waiting: Option<Stopped> = None;
        let ended = loop {
            let made = std::mem::take(&mut *self.shared.made.lock().unwrap());
            let (mut fresh, mut rejoined) = (Vec::new(), Vec::new());
            let (mut diverged_at, mut set) = (None, Vec::new());
            {
                let replay = self
                    .journal
                    .as_ref()
                    .map(|journal| journal.replay.lock().unwrap());
                for (n, tool, arguments) in made {
                    let hash = journal::hash(&format!("{tool}\n{arguments}"));
                    let before = replay.as_ref().and_then(|replay| {
                        let call = replay.calls.get(n as usize - 1)?;
                        Some((call, replay.answered.contains(&n)))
                    });
                    match before {
                        Some(((was, hashed), answered)) if *was == tool && *hashed == hash => {
                            let step = replay.as_ref().and_then(|replay| replay.steps.get(&n));
                            match step {
                                _ if answered => {}
                                Some(step) => rejoined.push((n, tool, arguments, step.clone())),
                                None => cut.push_back((n, tool)),
                            }
                        }
                        Some(_) => {
                            diverged_at = Some(format!("tools.{tool}"));
                            break;
                        }
                        None if replay.as_ref().is_some_and(|r| !r.results.is_empty()) => {
                            diverged_at = Some(format!("tools.{tool}"));
                            break;
                        }
                        None => fresh.push((n, tool, arguments, hash)),
                    }
                }
                // A timer run again is due when it first was.
                let timed = std::mem::take(&mut *self.shared.timed.lock().unwrap());
                for timing in timed.into_iter().take_while(|_| diverged_at.is_none()) {
                    let (id, delay, at_ms) = match timing {
                        Timing::Clear(id) => {
                            if let Some(at) = timers.remove(&id) {
                                due.remove(&(at, id));
                            }
                            continue;
                        }
                        Timing::Set { id, delay, at_ms } => (id, delay, at_ms),
                    };
                    let before = replay.as_ref().and_then(|r| r.timers.get(id as usize - 1));
                    let at = match before {
                        Some(&(was, at)) if was == delay => at,
                        Some(_) => {
                            diverged_at = Some("setTimeout".to_owned());
                            break;
                        }
                        None if replay.as_ref().is_some_and(|r| !r.results.is_empty()) => {
                            diverged_at = Some("setTimeout".to_owned());
                            break;
                        }
                        None => {
                            let at = at_ms.saturating_add(delay);
                            set.push((id, delay, at));
                            at
                        }
                    };
                    timers.insert(id, at);
                    due.insert((at, id));
                }
            }
            match due.is_empty() {
                true => waiting = None,
                false => waiting = waiting.or_else(|| Some(self.clock.wait())),
            }
            if let Some(at) = diverged_at {
                break diverged(&at);
            }
            // Recorded before they start or fire, so a host that runs the
            // script again knows every call and timer this one made.
            if let Some(journal) = &self.journal
                && !(fresh.is_empty() && set.is_empty())
            {
                let made: Vec<_> = (fresh.iter())
                    .map(|(n, tool, _, hash)| (*n, tool.clone(), hash.clone()))
                    .collect();
                journaled(journal, move |journal| {
                    for (id, delay, at) in set {
                        journal.timer(id, delay, at);
                    }
                    if !made.is_empty() {
                        journal.calls(&made);
                    }
                })
                .await;
            }
            if !fresh.is_empty() {
                for (n, tool, arguments, _) in fresh {
                    let (caller, given) = (self.caller(), given.clone());
                    let call = self.host.spawn(async move {
                        let (raw, counted, place) = caller.call(n, tool, arguments).await;
                        let _ = given.send((n, raw, counted, place));
                    });
                    flying.insert(n, Abort(call));
                }
            }
            for (n, tool, arguments, step) in rejoined {
                let (caller, given) = (self.caller(), given.clone());
                let call = self.host.spawn(async move {
                    let (raw, counted, place) = caller.rejoin(n, tool, arguments, step).await;
                    let _ = given.send((n, raw, counted, place));
                });
                flying.insert(n, Abort(call));
            }
            let replayed = match &self.journal {
                Some(journal) if !journal.replay.lock().unwrap().results.is_empty() => {
                    journaled(journal, Journal::next_result).await
                }
                _ => None,
            };
            let next = match replayed {
                Some(None) => {
                    break Ended::Terminated(
                        "it ran again after Sonny's tool host restarted, and a result it was given \
                         could not be read back from its journal; each call before that ran once"
                            .into(),
                    );
                }
                Some(Some(given)) if given.timer => {
                    let Some(at) = timers.remove(&given.call) else {
                        break diverged(&format!("its timer {}", given.call));
                    };
                    due.remove(&(at, given.call));
                    given
                }
                Some(Some(given)) => {
                    if given.call > self.shared.count.load(Ordering::SeqCst) {
                        break diverged(&format!("its call {}", given.call));
                    }
                    if let Some(counted) = &given.counted {
                        *self
                            .calls
                            .lock()
                            .unwrap()
                            .entry(counted.clone())
                            .or_default() += 1;
                    }
                    given
                }
                None => {
                    let given = match cut.pop_front() {
                        Some((call, tool)) => Given {
                            call,
                            timer: false,
                            now_ms: now_ms(),
                            raw: cut_off(&tool),
                            counted: None,
                        },
                        None => {
                            if let Some(journal) = &self.journal {
                                journal.caught_up();
                            }
                            let (halt, clock) = (&self.halt, &self.clock);
                            let first = due.first().copied();
                            let wake = first.map_or(0, |(at, _)| at.saturating_sub(now_ms()));
                            tokio::select! {
                                Some((call, raw, counted, place)) = results.recv(), if !flying.is_empty() => {
                                    flying.remove(&call);
                                    held = place;
                                    Given { call, timer: false, now_ms: now_ms(), raw, counted }
                                }
                                _ = tokio::time::sleep(Duration::from_millis(wake)), if first.is_some() => {
                                    let (at, id) = due.pop_first().unwrap();
                                    timers.remove(&id);
                                    // Never sooner than it was due, as its clock says.
                                    let now_ms = now_ms().max(at);
                                    Given { call: id, timer: true, now_ms, raw: String::new(), counted: None }
                                }
                                _ = clock.run_out() => break Ended::Terminated("it ran out of time".into()),
                                _ = halt.stopped() => break Ended::Terminated("its turn ended".into()),
                            }
                        }
                    };
                    // Recorded before the script sees it.
                    match &self.journal {
                        Some(journal) => {
                            journaled(journal, move |journal| {
                                journal.result(&given);
                                given
                            })
                            .await
                        }
                        None => given,
                    }
                }
            };
            self.shared.now_ms.fetch_max(next.now_ms, Ordering::SeqCst);
            let (reply, turn) = tokio::sync::oneshot::channel();
            JS_POOL.send(Job::Deliver {
                id,
                call: next.call,
                timer: next.timer,
                raw: next.raw,
                queued: self.clock.wait(),
                reply,
            });
            let turn = self.turn(turn).await;
            // The script has the result: its place goes to the next call.
            drop(held.take());
            match turn {
                Ok(Turn::Suspended) => {}
                Ok(Turn::Ended(ended)) => {
                    cell.ended = true;
                    break ended;
                }
                Err(ended) => break ended,
            }
        };
        Ok(ended)
    }

    /// A turn handed to the pool, or the script's call running out of time
    /// or its turn ending while it waits for a free worker.
    async fn turn<T>(&self, turn: tokio::sync::oneshot::Receiver<T>) -> Result<T, Ended> {
        tokio::select! {
            biased;
            turn = turn => turn.map_err(|_| Ended::Failed("its worker stopped".into())),
            _ = self.clock.run_out() => Err(Ended::Terminated("it ran out of time".into())),
            _ = self.halt.stopped() => Err(Ended::Terminated("its turn ended".into())),
        }
    }

    fn caller(&self) -> Caller {
        Caller {
            hub: self.hub.clone(),
            host: self.host.clone(),
            nested: Arc::clone(&self.nested),
            failed: Arc::clone(&self.failed),
            direct: Arc::clone(&self.direct),
            calls: Arc::clone(&self.calls),
            steps: self.steps.clone(),
            clock: Arc::clone(&self.clock),
            at_once: Arc::clone(&self.at_once),
            halt: Arc::clone(&self.halt),
        }
    }
}

/// What a host function says to the script: `{ok}` or `{error}`.
fn said_of(result: Result<String, String>) -> String {
    match result {
        Ok(ok) => json!({"ok": ok}),
        Err(error) => json!({"error": error}),
    }
    .to_string()
}

/// A script's way to its tools.
#[derive(Clone)]
struct Caller {
    hub: Hub,
    host: tokio::runtime::Handle,
    nested: Arc<BTreeMap<String, Nested>>,
    failed: Arc<Vec<String>>,
    direct: Arc<[String]>,
    calls: Arc<Mutex<BTreeMap<String, usize>>>,
    steps: Option<Arc<Steps>>,
    clock: Arc<Clock>,
    /// Places for the script's calls in flight.
    at_once: Arc<tokio::sync::Semaphore>,
    halt: Arc<Halt>,
}

impl Caller {
    /// Call the tool `id` names: `{"ok": VALUE}` or `{"error"}`, as JSON
    /// for the script, and what the call counts under among its calls, if
    /// it reached a tool.
    async fn call(
        &self,
        n: u64,
        id: String,
        arguments: String,
    ) -> (String, Option<String>, Option<Place>) {
        let (mut counted, mut place) = (None, None);
        let raw = match self
            .called(n, id, arguments, &mut counted, &mut place)
            .await
        {
            Ok(value) => format!("{{\"ok\":{value}}}"),
            Err(error) => json!({"error": error}).to_string(),
        };
        (raw, counted, place)
    }

    /// Rejoin daemon `step`, which ran call `n` of `tool` when the host
    /// that ran the script before stopped: its result as [`Caller::call`]
    /// gives it. One the daemon never started runs now, with `arguments`;
    /// one whose end it lost is told the line a call cut off by the
    /// restart is.
    async fn rejoin(
        &self,
        n: u64,
        tool: String,
        arguments: String,
        step: String,
    ) -> (String, Option<String>, Option<Place>) {
        let Some(steps) = self.steps.clone() else {
            return (cut_off(&tool), None, None);
        };
        let place = self.place().await.ok();
        let stopped = self.clock.stop();
        let name = tool.clone();
        let rejoined = Abort(
            self.host
                .spawn(async move { steps.rejoin(&step, &name).await }),
        )
        .await;
        drop(stopped);
        match rejoined
            .map_err(|e| e.to_string())
            .and_then(|rejoined| rejoined)
        {
            Ok(Some(reply)) => {
                *self.calls.lock().unwrap().entry(tool.clone()).or_default() += 1;
                let raw = match settled(&tool, &reply) {
                    Ok(value) => format!("{{\"ok\":{value}}}"),
                    Err(error) => json!({"error": error}).to_string(),
                };
                (raw, Some(tool), place)
            }
            Ok(None) => {
                drop(place);
                self.call(n, tool, arguments).await
            }
            Err(_) => (cut_off(&tool), None, place),
        }
    }

    /// A place among the script's calls in flight.
    async fn place(&self) -> Result<Place, String> {
        (Arc::clone(&self.at_once).acquire_owned().await).map_err(|e| e.to_string())
    }

    /// The value the call resolves to, as JSON: a server's
    /// `CallToolResult`, or what [`settled`] makes of the agent's own
    /// tool's answer; or why it rejects.
    async fn called(
        &self,
        n: u64,
        id: String,
        arguments: String,
        counted: &mut Option<String>,
        place: &mut Option<Place>,
    ) -> Result<String, String> {
        let named = format!("tools.{id}");
        self.halt.refuse(&named)?;
        let Some(nested) = self.nested.get(&id).cloned() else {
            return Err(self.missing(&id).await);
        };
        let arguments: Value = serde_json::from_str(&arguments).map_err(|e| e.to_string())?;
        if nested.runs == Runs::Sonny {
            let answered = self.sonny(id.clone(), arguments, counted, place).await?;
            return settled(&id, &answered);
        }
        // The agent's own tool: its daemon decides, runs and records it as
        // a step of this call.
        if nested.runs == Runs::Daemon {
            let steps = self
                .steps
                .clone()
                .ok_or("the agent's own tools run only for its own calls")?;
            *place = Some(self.place().await?);
            self.halt.refuse(&named)?;
            *self.calls.lock().unwrap().entry(id.clone()).or_default() += 1;
            *counted = Some(id.clone());
            let arguments = match arguments {
                Value::Null => json!({}),
                arguments => arguments,
            };
            // The daemon decides it, a person perhaps, and runs it under
            // its own bounds (a command's timeout, the call's stop): the
            // script's time stops meanwhile, as while a server's tool waits
            // on its gate.
            let stopped = self.clock.stop();
            let machine = arguments["machine"].as_str().map(str::to_owned);
            let schema = nested.schema.clone();
            let tool = id.clone();
            let ran = Abort(self.host.spawn(async move {
                match machine {
                    Some(machine) => {
                        (steps.run_on(&machine, &id, arguments, schema.as_deref())).await
                    }
                    None => steps.run(n, &id, arguments).await,
                }
            }))
            .await;
            drop(stopped);
            return settled(&tool, &ran.map_err(|e| e.to_string())??);
        }
        // Told to the agent's daemon first, with the script's time stopped,
        // on the host's runtime, where its connection lives: put to its
        // gate when it asks, else recorded in its audit trail.
        let mut allowed = None;
        if let Some(steps) = self.steps.clone() {
            let asked = match &arguments {
                Value::Null => json!({}),
                arguments => arguments.clone(),
            };
            let stopped = self.clock.stop();
            let asking = Arc::clone(&steps);
            let (facts, asks, schema) = (nested.facts, nested.asks, nested.schema.clone());
            let approval = Abort(self.host.spawn(async move {
                let called = format!("tools.{id}");
                (asking.ask_checked(&id, &called, asked, schema, facts, asks)).await
            }));
            let approved = approval.await;
            // Whatever the verdict, the script runs on from here, its time
            // starting again.
            drop(stopped);
            allowed = Some((steps, approved.map_err(|e| e.to_string())??));
        }
        // A place among the script's calls in flight, held until its
        // result is the script's.
        *place = Some(self.place().await?);
        // The last look before the call reaches its server: a script
        // stopped meanwhile, though its JavaScript runs on until the
        // interrupt ends it, makes none.
        self.halt.refuse(&named)?;
        *self
            .calls
            .lock()
            .unwrap()
            .entry(nested.server.clone())
            .or_default() += 1;
        *counted = Some(nested.server.clone());
        let hub = self.hub.clone();
        // The server's own `tool_timeout_sec` bounds it, and the script's
        // own time stops meanwhile: only its JavaScript spends that.
        let waiting = self.clock.wait();
        let call = Abort(
            self.host
                .spawn(async move { hub.call(&nested.server, &nested.tool, arguments).await }),
        );
        let result = call
            .await
            .map_err(|e| e.to_string())
            .and_then(|called| called);
        if let Some((steps, step)) = allowed {
            self.told(steps, step, server_ended(&result), None).await;
        }
        drop(waiting);
        result.map(|called| called.json)
    }
}

impl Caller {
    /// Why `tools.{id}` is no tool of the script's: one of the agent's own
    /// that runs only as its model's call says so, in its daemon's words
    /// for the daemon's, as a direct call of it is not refused.
    async fn missing(&self, id: &str) -> String {
        let steps = self.steps.as_ref();
        if let Some(steps) = steps.filter(|_| self.direct.iter().any(|name| name == id)) {
            let steps = Arc::clone(steps);
            let id = id.to_owned();
            let refused = Abort(self.host.spawn(async move { steps.refused(&id).await })).await;
            if let Ok(Some(why)) = refused {
                return why;
            }
        }
        let held = (steps.and_then(|steps| steps.own()))
            .and_then(|own| own.held.iter().find(|(name, _)| name == id));
        if let Some((_, why)) = held {
            return format!("tools.{id} runs only as a direct call: {why}");
        }
        let mut error = format!("tools.{id} is not a tool; ALL_TOOLS lists them");
        if !self.failed.is_empty() {
            error.push_str(&format!(" ({})", self.failed.join("; ")));
        }
        error
    }

    /// Call `id`, one of the tools Sonny answers for the agent: a step of
    /// this call its daemon decides as the same call from the model, a
    /// person perhaps, with the script's and the call's time stopped (or,
    /// for one that takes steps of its own, records); then run as Sonny
    /// runs that call, the script's own time stopped, and told how it
    /// ended.
    async fn sonny(
        &self,
        id: String,
        arguments: Value,
        counted: &mut Option<String>,
        place: &mut Option<Place>,
    ) -> Result<Value, String> {
        let named = format!("tools.{id}");
        let steps =
            (self.steps.clone()).ok_or("the agent's own tools run only for its own calls")?;
        let arguments = match arguments {
            Value::Null => json!({}),
            arguments => arguments,
        };
        let declared = (steps.own())
            .and_then(|own| own.tools.iter().find(|tool| tool["name"] == id.as_str()))
            .cloned()
            .unwrap_or_default();
        // Its arguments first, as its direct call's are: one its schema
        // does not take is never asked about, recorded or run.
        schema::check(&declared["parameters"], &arguments)
            .map_err(|misfit| format!("{named}: invalid_arguments: {id}: {misfit}"))?;
        // As its direct call is: one that takes steps of its own runs at
        // once, only recorded, and its steps are judged as they are there;
        // any other is decided by the daemon as the model's call of it, by
        // the facts it keeps for the tool, and the schema it declared.
        let asks = declared["steps"] != true;
        let facts = Facts::of(&declared);
        let stopped = self.clock.stop();
        let called = Some((id.clone(), arguments.clone()));
        let (asking, asked, tool) = (Arc::clone(&steps), arguments.clone(), id.clone());
        let approval = Abort(self.host.spawn(async move {
            let called = format!("tools.{tool}");
            (asking.ask_checked(&tool, &called, asked, None, facts, asks)).await
        }));
        let approved = approval.await;
        drop(stopped);
        let step = approved.map_err(|e| e.to_string())??;
        *place = Some(self.place().await?);
        self.halt.refuse(&named)?;
        *self.calls.lock().unwrap().entry(id.clone()).or_default() += 1;
        *counted = Some(id.clone());
        let waiting = self.clock.wait();
        // A bot's margin calls are answered one at a time, each kept
        // before the next reads the margin, as its direct calls are.
        let serial = match (id == crate::margin::TOOL).then(|| steps.bot()).flatten() {
            Some(bot) => Some(crate::margin::serial(bot).lock_owned().await),
            None => None,
        };
        let (running, ran) = (Arc::clone(&steps), step.clone());
        let call = Abort(
            self.host
                .spawn(async move { running.run_own(&id, &ran, arguments).await }),
        );
        let result = call
            .await
            .map_err(|e| e.to_string())
            .and_then(|called| called);
        self.told(steps, step, ended(&result), called).await;
        drop((serial, waiting));
        result
    }

    /// Tell the daemon how a step ended, whether it failed and what the
    /// script read of it, and wait until it has it, so the script hears
    /// its answer, and its call can end, only once the step's result is
    /// kept. Told on the host's runtime, where its connection lives, so a
    /// script stopped meanwhile still tells it.
    async fn told(
        &self,
        steps: Arc<Steps>,
        step: String,
        (failed, read): (bool, String),
        called: Option<(String, Value)>,
    ) {
        let telling = self
            .host
            .spawn(async move { steps.ran_saying(step, failed, Some(read), called).await });
        let _ = telling.await;
    }
}

/// A call on the host's runtime, stopped when the script no longer
/// waits for it.
struct Abort<T>(tokio::task::JoinHandle<T>);

impl<T> std::future::Future for Abort<T> {
    type Output = Result<T, tokio::task::JoinError>;
    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        std::pin::Pin::new(&mut self.0).poll(cx)
    }
}

impl<T> Drop for Abort<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// `tools.tool_search`: the tools named exactly by the query (a callable
/// name, or a tool's own name on its server, in any case) first, then
/// those BM25 ranks first for it, by their names and descriptions.
fn search(nested: &BTreeMap<String, Nested>, arguments: &str) -> Value {
    let arguments: Value = serde_json::from_str(arguments).unwrap_or_default();
    let Some(query) = arguments["query"].as_str() else {
        return json!({"error": "tool_search takes {query: string, limit?: number}"});
    };
    let limit = arguments["limit"].as_u64().unwrap_or(8) as usize;
    let words = |text: &str| -> Vec<String> {
        text.split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect()
    };
    let documents: Vec<(&String, Vec<String>)> = nested
        .iter()
        .map(|(id, tool)| {
            (
                id,
                words(&format!(
                    "{} {} {}",
                    tool.server, tool.tool, tool.description
                )),
            )
        })
        .collect();
    let count = documents.len() as f64;
    let average = documents.iter().map(|(_, w)| w.len()).sum::<usize>() as f64 / count.max(1.0);
    let mut holding: HashMap<&str, usize> = HashMap::new();
    for (_, document) in &documents {
        let mut seen: Vec<&str> = document.iter().map(String::as_str).collect();
        seen.sort_unstable();
        seen.dedup();
        for word in seen {
            *holding.entry(word).or_default() += 1;
        }
    }
    let (k1, b) = (1.2, 0.75);
    let wanted = query.trim().to_lowercase();
    let named =
        |id: &str, tool: &Nested| id.to_lowercase() == wanted || tool.tool.to_lowercase() == wanted;
    let exact: Vec<&String> = (nested.iter())
        .filter(|(id, tool)| named(id, tool))
        .map(|(id, _)| id)
        .collect();
    let query = words(query);
    let mut ranked: Vec<(f64, &String)> = documents
        .iter()
        .map(|(id, document)| {
            let score = query
                .iter()
                .map(|word| {
                    let n = holding.get(word.as_str()).copied().unwrap_or(0) as f64;
                    let idf = ((count - n + 0.5) / (n + 0.5) + 1.0).ln();
                    let tf = document.iter().filter(|w| *w == word).count() as f64;
                    idf * tf * (k1 + 1.0)
                        / (tf + k1 * (1.0 - b + b * document.len() as f64 / average.max(1.0)))
                })
                .sum();
            (score, *id)
        })
        .filter(|(score, id)| *score > 0.0 && !exact.contains(id))
        .collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    let tools: Vec<Value> = (exact.into_iter())
        .chain(ranked.into_iter().map(|(_, id)| id))
        .take(limit)
        .map(|id| json!({"name": id, "description": nested[id].description}))
        .collect();
    json!({"ok": {"tools": tools}})
}

/// `image()`: the picture an item holds, scaled as `read` scales one.
fn image(item: &str) -> Result<Picture, String> {
    use base64::Engine;
    let item: Value = serde_json::from_str(item).map_err(|e| e.to_string())?;
    let (data, mime) = match &item {
        Value::String(url) => data_url(url)?,
        Value::Object(fields) if fields.get("type") == Some(&json!("image")) => (
            str_of(&item["data"]).to_owned(),
            str_of(&item["mimeType"]).to_owned(),
        ),
        Value::Object(fields) if fields.contains_key("image_url") => {
            data_url(str_of(&item["image_url"]))?
        }
        _ => return Err("image() takes a data: URL, {image_url} or an MCP ImageContent".into()),
    };
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data.trim())
        .map_err(|e| format!("image data is not base64: {e}"))?;
    let (media_type, bytes) = fitted(&bytes).map_err(|e| format!("{mime} image: {e}"))?;
    Ok(Picture {
        media_type,
        bytes: bytes.len(),
        data: base64::engine::general_purpose::STANDARD.encode(bytes),
    })
}

/// The picture file `bytes` hold, as a part of a tool's answer, fitted as
/// a script's picture is.
pub fn picture(bytes: &[u8]) -> Result<Value, String> {
    use base64::Engine;
    let (media_type, bytes) = fitted(bytes)?;
    Ok(json!({"type": "image", "media_type": media_type,
        "data": base64::engine::general_purpose::STANDARD.encode(bytes)}))
}

/// The longest side a picture is sent at, and the most bytes it is sent
/// with as it is, as the daemon's `read` sends an image file
/// (`src/tools/picture.rs`).
const LONGEST: u32 = 1568;
const AS_IS_BYTES: usize = 1 << 20;
/// The most pixels a picture may have to be scaled: decoding takes four
/// bytes a pixel.
const MOST_PIXELS: u64 = 64 << 20;

/// A picture of one of the four kinds providers take, by its own bytes
/// rather than the type it claims, as it is when small enough, else scaled
/// to [`LONGEST`]: a PNG, or a JPEG for a photograph or a PNG still too
/// large.
fn fitted(bytes: &[u8]) -> Result<(&'static str, Vec<u8>), String> {
    use image::{ImageFormat, imageops::FilterType};
    let (format, media_type) = match bytes {
        [0x89, b'P', b'N', b'G', ..] => (ImageFormat::Png, "image/png"),
        [0xff, 0xd8, 0xff, ..] => (ImageFormat::Jpeg, "image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => (ImageFormat::Gif, "image/gif"),
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => (ImageFormat::WebP, "image/webp"),
        _ => return Err("not a PNG, JPEG, GIF or WebP".into()),
    };
    let unreadable = |e: image::ImageError| format!("cannot be read: {e}");
    let reader = || image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
    let (width, height) = reader().into_dimensions().map_err(unreadable)?;
    if width.max(height) <= LONGEST && bytes.len() <= AS_IS_BYTES {
        return Ok((media_type, bytes.to_vec()));
    }
    if u64::from(width) * u64::from(height) > MOST_PIXELS {
        return Err(format!("{width}×{height} is too large to scale"));
    }
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(4 * MOST_PIXELS);
    let mut reader = reader();
    reader.limits(limits);
    let picture = reader.decode().map_err(unreadable)?;
    let scaled = match width.max(height) > LONGEST {
        true => picture.resize(LONGEST, LONGEST, FilterType::CatmullRom),
        false => picture,
    };
    let mut data = Vec::new();
    if format != ImageFormat::Jpeg {
        scaled
            .write_to(&mut std::io::Cursor::new(&mut data), ImageFormat::Png)
            .map_err(unreadable)?;
        if data.len() <= AS_IS_BYTES {
            return Ok(("image/png", data));
        }
        data.clear();
    }
    image::DynamicImage::ImageRgb8(scaled.to_rgb8())
        .write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(
            &mut std::io::Cursor::new(&mut data),
            85,
        ))
        .map_err(unreadable)?;
    Ok(("image/jpeg", data))
}

fn str_of(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

/// A base64 `data:` URL's data and type.
fn data_url(url: &str) -> Result<(String, String), String> {
    let refused = || "image() takes a base64-encoded data: URL".to_owned();
    let rest = url.strip_prefix("data:").ok_or_else(refused)?;
    let (head, data) = rest.split_once(',').ok_or_else(refused)?;
    let mime = head.strip_suffix(";base64").ok_or_else(refused)?;
    Ok((data.to_owned(), mime.to_owned()))
}

/// The values an agent stored.
fn kept(file: &Path) -> Map<String, Value> {
    std::fs::read(file)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Store `value`, JSON, under `key` in the agent's `file`.
fn keep(file: &Path, key: &str, value: &str) -> Result<(), String> {
    let value: Value = serde_json::from_str(value).map_err(|e| e.to_string())?;
    let mut values = kept(file);
    values.insert(key.to_owned(), value);
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let staged = file.with_extension(format!("json.{}", stamp()));
    std::fs::write(&staged, Value::Object(values).to_string()).map_err(|e| e.to_string())?;
    std::fs::rename(&staged, file).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_file::McpServer;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn a_recorded_step_sends_only_the_start_of_large_arguments() {
        let small = json!({"text": "hello"});
        assert_eq!(recorded(small.clone()), small);
        // Whole as history keeps them, up to its bound.
        let kept = json!({"content": "x".repeat(64 * 1024)});
        assert_eq!(recorded(kept.clone()), kept);
        let large = json!({"content": "x".repeat(RECORD_BYTES)});
        let sent = recorded(large.clone());
        let cut = sent["cut"].as_str().unwrap();
        assert_eq!(cut.chars().count(), 256);
        assert!(large.to_string().starts_with(cut));
    }

    #[test]
    fn the_options_line_is_codex_s_and_read_off_the_source() {
        let plain = parse("text('hi')").unwrap();
        assert_eq!(
            (plain.code.as_str(), plain.max_output_tokens),
            ("text('hi')", None)
        );
        let options = parse(
            "// @exec: {\"max_output_tokens\": 5, \"yield_time_ms\": 10, \"timeout_ms\": 9}\ntext(1)",
        );
        assert_eq!(
            options.unwrap(),
            Script {
                code: "text(1)".into(),
                max_output_tokens: Some(5),
                timeout_ms: Some(9),
                yield_time_ms: Some(10),
                machine: None,
                read_only: false,
            }
        );
        let there = parse("// @exec: {\"machine\": \"mac\"}\ntext(1)").unwrap();
        assert_eq!(there.machine.as_deref(), Some("mac"));
        assert!(parse("// @exec: {\"machine\": 1}\ntext(1)").is_err());
        assert!(parse("  ").is_err());
        assert!(parse("// @exec: {}\n").is_err());
        assert!(
            parse("// @exec: {\"other\": 1}\ntext(1)")
                .unwrap_err()
                .contains("`other`")
        );
        assert!(parse("// @exec: [1]\ntext(1)").is_err());
    }

    #[test]
    fn schemas_are_declared_as_typescript() {
        let schema = json!({"type": "object", "properties": {
            "query": {"type": "string"}, "limit": {"type": "integer"},
            "state": {"enum": ["open", "closed"]}, "labels": {"type": "array", "items": {"type": "string"}},
            "my-key": {"type": ["string", "null"]}},
            "required": ["query"], "additionalProperties": false});
        assert_eq!(
            typescript(&schema),
            "{ labels?: Array<string>; limit?: number; \"my-key\"?: string | null; query: string; \
             state?: \"open\" | \"closed\"; }"
        );
        let described = json!({"type": "object", "properties": {"q": {"type": "string",
            "description": "What to find."}}});
        assert_eq!(
            typescript(&described),
            "{\n  // What to find.\n  q?: string;\n}"
        );
        let referred = json!({"$defs": {"Id": {"type": "number"}}, "type": "object",
            "properties": {"id": {"$ref": "#/$defs/Id"}}, "required": ["id"]});
        assert_eq!(typescript(&referred), "{ id: number; }");
        // A cycle ends in unknown.
        let cycle = json!({"$defs": {"N": {"type": "object", "properties": {"next": {"$ref": "#/$defs/N"}}}},
            "$ref": "#/$defs/N"});
        assert!(typescript(&cycle).contains("unknown"));
        assert_eq!(
            typescript(&json!({"type": "object"})),
            "{ [key: string]: unknown; }"
        );
        assert_eq!(
            identifier("my-server", "get.item"),
            "mcp__my_server__get_item"
        );
    }

    /// Code mode keeps Sonny's own tools for scripts as Codex nests a
    /// client's, and leaves shown those that reach the person or other
    /// agents; the switch moves the agent and task tools too, and code
    /// mode off shows everything again.
    #[test]
    fn code_mode_keeps_sonny_s_own_tools_for_scripts() {
        let mut config = crate::config_file::Config::default();
        let kept = nested(&config);
        for name in [
            "*",
            "memory",
            "follows",
            "browser",
            "react",
            "plan",
            "show_agent",
        ] {
            assert!(kept.contains(&name), "{name}");
        }
        let shown = [
            "exec",
            "wait",
            "history",
            "web_search",
            "ask",
            "end_turn",
            "send_message",
            "spawn_agent",
            "start_task",
            "close_ask",
            "workflow",
            "new_project",
        ];
        for name in shown {
            assert!(!kept.contains(&name), "{name}");
        }
        config.sonny.agent_tools_in_scripts = true;
        let kept = nested(&config);
        for name in [
            "send_message",
            "spawn_agent",
            "start_task",
            "close_ask",
            "new_project",
        ] {
            assert!(kept.contains(&name), "{name}");
        }
        for name in ["exec", "wait", "history", "web_search", "ask", "end_turn"] {
            assert!(!kept.contains(&name), "{name}");
        }
        config.sonny.code_mode = false;
        assert!(nested(&config).is_empty());
        assert_eq!(steps_only(&config), json!([]));
    }

    /// `exec` describes each of Sonny's tools the agent reaches only from
    /// scripts, as Codex writes its nested tools into `exec`'s, and says
    /// its agent tools are direct calls too only while they are.
    #[test]
    fn exec_describes_the_tools_it_alone_reaches() {
        let memory = json!({"name": "memory", "description": "Keep notes.",
            "parameters": {"type": "object", "properties": {"read": {"type": "string"}}}});
        let code = Code {
            sonnys: vec![&memory],
            agent_tools: false,
        };
        let none = BTreeMap::new();
        let text = description(&Servers::new(), &none, &[], &[], Some(&code), false);
        assert!(text.contains("# Your other tools\n"), "{text}");
        assert!(text.contains("### `memory`\nKeep notes.\n```ts\ndeclare const tools: { memory(args: { read?: string; }): Promise<unknown>; };"));
        // Past what the description holds of them, a line each.
        let long = json!({"name": "follows", "description": format!("Follow sources. {}", "x".repeat(SONNYS)),
            "parameters": {"type": "object"}});
        let code = Code {
            sonnys: vec![&memory, &long],
            agent_tools: false,
        };
        let text = description(&Servers::new(), &none, &[], &[], Some(&code), false);
        assert!(
            text.contains("\n- `tools.follows`: Follow sources.\n"),
            "{text}"
        );
        assert!(!text.contains("### `follows`"));
        assert!(text.contains("### `memory`"));
        assert!(text.contains("which you still have."));
        let code = Code {
            sonnys: Vec::new(),
            agent_tools: true,
        };
        let text = description(&Servers::new(), &none, &[], &[], Some(&code), false);
        assert!(text.contains("Your agent tools are on `tools` too, and only there:"));
        assert!(!text.contains("which you still have"));
        assert!(!text.contains("# Your other tools"));
    }

    /// `exec`, with both its texts, still fits the daemon's bound on a set
    /// (64 KiB) with every tool code mode may keep for scripts described
    /// in it and its servers' declarations at their most.
    #[test]
    fn exec_fits_a_set_with_every_tool_kept_for_scripts() {
        let others: Vec<Value> = (crate::declared::sets().into_iter())
            .filter(|set| set.name != crate::declared::EXEC)
            .flat_map(|set| set.tools)
            .chain([crate::served::commons()])
            // As where agent-browser and agent-desktop are installed.
            .chain([
                json!({"name": "browser", "description": crate::browser::DESCRIPTION,
                    "parameters": {"type": "object"}}),
                json!({"name": "desktop", "description": crate::desktop::DESCRIPTION,
                    "parameters": {"type": "object"}}),
            ])
            .collect();
        let code = Code {
            sonnys: (NESTED.iter().chain(&AGENT_TOOLS))
                .filter_map(|name| others.iter().find(|tool| tool["name"] == *name))
                .collect(),
            agent_tools: true,
        };
        let none = (Servers::new(), BTreeMap::new());
        let open = description(&none.0, &none.1, &[], &[], Some(&code), false);
        let confined = description(&none.0, &none.1, &[], &[], Some(&code), true);
        let size = json!({"name": NAME, "description": open, "description_sandboxed": confined})
            .to_string()
            .len();
        let most = 2 * (DECLARATIONS + 2_000) + size;
        assert!(most < 64 * 1024, "{size} bytes, at most {most}");
    }

    #[test]
    fn the_description_declares_tools_while_they_fit() {
        let servers: Servers = [(
            "test".to_owned(),
            McpServer {
                description: Some("Test tools".into()),
                ..McpServer::default()
            },
        )]
        .into();
        let tool = |n: usize| {
            json!({"name": format!("tool{n}"), "description": "x".repeat(500),
            "inputSchema": {"type": "object"}})
        };
        let known: BTreeMap<String, Known> = [(
            "test".to_owned(),
            Known {
                tools: (0..40).map(tool).collect(),
                ..Known::default()
            },
        )]
        .into();
        let text = description(&servers, &known, &[], &[], None, false);
        assert!(text.contains("## test\nTest tools"));
        assert!(text.contains("declare const tools: { mcp__test__tool0(args: { [key: string]: unknown; }): Promise<CallToolResult>; };"));
        let declared = text.matches("### `mcp__test__").count();
        assert!(declared > 10 && declared < 40, "{declared}");
        assert!(text.ends_with(&format!("{} more tools are in `ALL_TOOLS`.", 40 - declared)));
        // A server not listed yet is still named.
        let unlisted: BTreeMap<String, Known> = [("test".to_owned(), Known::default())].into();
        assert!(description(&servers, &unlisted, &[], &[], None, false).contains("once it starts"));
    }

    /// Code mode with none of Sonny's tools kept for scripts.
    const CODE: Code = Code {
        sonnys: Vec::new(),
        agent_tools: false,
    };

    /// In code mode, `tools.shell` shows the fields for leaving the
    /// sandbox, in Codex's words as the daemon gives them on a direct
    /// call, to an agent in a sandbox, and none to one in none.
    #[test]
    fn only_an_agent_in_a_sandbox_is_shown_the_shell_s_fields_for_leaving_it() {
        let none = (Servers::new(), BTreeMap::new());
        let confined = description(&none.0, &none.1, &[], &[], Some(&CODE), true);
        assert!(confined.contains(r#"sandbox_permissions?: "use_default" | "require_escalated";"#));
        assert!(confined.contains("// Sandbox permissions for the command. Set to \"require_escalated\" to request running without sandbox restrictions; defaults to \"use_default\"."));
        assert!(confined.contains("justification?: string;"));
        assert!(confined.contains("// Only set if sandbox_permissions is \"require_escalated\". Request approval from the user to run this command outside the sandbox."));
        assert!(confined.contains("prefix_rule?: string[];"));
        assert!(confined.contains("// Reusable approval prefix for `command`, only with `sandbox_permissions: \"require_escalated\"`; for example [\"git\", \"pull\"]."));
        let free = description(&none.0, &none.1, &[], &[], Some(&CODE), false);
        assert!(free.contains("shell(args: { command: string; workdir?: string; timeout_ms?: number; background?: boolean; detach?: boolean; tty?: boolean; yield_time_ms?: number }): Promise<{ stdout?: string | null; stderr?: string | null; exit_code?: number | null;"));
        assert!(free.contains("write_stdin(args: { handle: string; chars?: string; yield_time_ms?: number; kill?: boolean }): Promise<{ output?: string;"));
        assert!(free.contains("read(args: { path: string; offset?: number; limit?: number }): Promise<string | CallToolResult>;"));
        assert!(free.contains(
            "interrupt_agent(args: { name: string }): Promise<{ [key: string]: unknown }>;"
        ));
        assert!(!free.contains("{SHELL_RESULT}") && !free.contains("{AGENT}"));
        assert!(
            confined.contains("prefix_rule?: string[];\n  }): Promise<{ stdout?: string | null;")
        );
        for field in ["sandbox_permissions", "justification", "prefix_rule"] {
            assert!(!free.contains(field), "{field}");
        }
        // Out of code mode, no agent's tools are declared there at all.
        assert!(!description(&none.0, &none.1, &[], &[], None, true).contains("tools.shell"));
    }

    /// A machine linked here that runs the agent's own tools is named
    /// among them in code mode, with where it starts and what it writes.
    #[test]
    fn the_machines_that_run_the_agent_s_own_tools_are_named_with_what_they_write() {
        let none = (Servers::new(), BTreeMap::new());
        let shell = |writable: &[&str], network| crate::link::Machine {
            name: "mac".into(),
            shell: Some(crate::link::Shell {
                writable: writable.iter().map(|folder| folder.to_string()).collect(),
                start: writable.first().unwrap_or(&"/Users/me").to_string(),
                network,
            }),
            ..Default::default()
        };
        let writes = description(
            &none.0,
            &none.1,
            &[],
            &[shell(&["/Users/me/code"], true)],
            Some(&CODE),
            false,
        );
        assert!(writes.contains("also take `machine`"), "{writes}");
        assert!(writes.contains("- `mac`: starts in /Users/me/code, writes only /Users/me/code; commands reach the network."));
        let reads = description(
            &none.0,
            &none.1,
            &[],
            &[shell(&[], false)],
            Some(&CODE),
            false,
        );
        assert!(reads.contains(
            "- `mac`: starts in /Users/me, reads only, writing nothing; commands reach no network."
        ));
        assert!(
            !description(&none.0, &none.1, &[], &[], Some(&CODE), false)
                .contains("also take `machine`")
        );
    }

    #[test]
    fn long_server_instructions_stay_within_the_description_budget() {
        // Five servers of a linked machine, each with long instructions
        // and many tools: the description stays bounded however much they
        // say, so the agent's tools fit under the daemon's cap.
        let tool = |n: usize| {
            json!({"name": format!("tool{n}"), "description": "x".repeat(300),
            "inputSchema": {"type": "object"}})
        };
        let servers: BTreeMap<String, crate::link::Lent> = (0..5)
            .map(|n| {
                let lent = crate::link::Lent {
                    description: Some(format!("Server {n}. {}", "y".repeat(8_000))),
                    tools: (0..15).map(tool).collect(),
                };
                (format!("server{n}"), lent)
            })
            .collect();
        let machine = crate::link::Machine {
            name: "mac".into(),
            servers,
            ..Default::default()
        };
        let own: Servers = [(
            "notes".to_owned(),
            McpServer {
                description: Some("é".repeat(5_000)),
                ..McpServer::default()
            },
        )]
        .into();
        let known: BTreeMap<String, Known> = [("notes".to_owned(), Known::default())].into();
        let text = description(
            &own,
            &known,
            std::slice::from_ref(&machine),
            &[],
            None,
            false,
        );
        let fixed = DESCRIPTION.len() + TYPES.len();
        // Headers and the machine's own paragraph are small and fixed.
        assert!(text.len() <= fixed + DECLARATIONS + 2_000, "{}", text.len());
        // Every server is still named, its words cut and marked so.
        for n in 0..5 {
            assert!(text.contains(&format!("## server{n}")), "server{n}");
        }
        assert!(text.contains("## notes\n"));
        assert!(text.contains(" …"));
        assert!(text.contains("more tools are in `ALL_TOOLS`."));
    }

    /// A linked machine's file rewritten with what its agents' tools don't
    /// show, as its address on each reconnect, leaves `exec` as it was, so
    /// the tool host starts no pass over every agent for it; a tool it
    /// lends added changes it.
    #[test]
    fn a_machine_rewritten_with_what_exec_does_not_show_leaves_it_alone() {
        let lent = |tools: usize| -> BTreeMap<String, crate::link::Lent> {
            let tool =
                |n: usize| json!({"name": format!("note_{n}"), "inputSchema": {"type": "object"}});
            let lent = crate::link::Lent {
                description: Some("Notes".into()),
                tools: (0..tools).map(tool).collect(),
            };
            [("notes".to_owned(), lent)].into()
        };
        let machine = |from: &str, build: Value, tools: usize| crate::link::Machine {
            name: "mac".into(),
            id: Some(from.into()),
            from: Some(from.into()),
            build,
            servers: lent(tools),
            ..Default::default()
        };
        let described = |machine: crate::link::Machine| {
            description(
                &Servers::new(),
                &BTreeMap::new(),
                &[machine],
                &[],
                None,
                true,
            )
        };
        let first = described(machine("10.0.0.1", json!({"version": "0.12.1"}), 10));
        assert_eq!(
            described(machine("10.0.0.2", json!({"version": "0.12.2"}), 10)),
            first
        );
        assert_ne!(
            described(machine("10.0.0.1", json!({"version": "0.12.1"}), 11)),
            first
        );
    }

    #[test]
    fn cut_keeps_whole_characters() {
        assert_eq!(cut("short", 10), "short");
        assert_eq!(cut("ééééé", 6), "é …");
        assert_eq!(cut("abc", 2), "");
        assert_eq!(cut("anything", 0), "");
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sonny-exec-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn hub(dir: &Path) -> Hub {
        hub_with(dir, []).await
    }

    /// `hub`, its server started with `env` too.
    async fn hub_with<const N: usize>(dir: &Path, env: [(&str, &Path); N]) -> Hub {
        let server = McpServer {
            command: Some("python3".into()),
            args: vec![concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/mcp_server.py").into()],
            env: [("MCP_STARTS", dir.join("starts").as_path())]
                .into_iter()
                .chain(env)
                .map(|(name, path)| (name.to_owned(), path.display().to_string()))
                .collect(),
            enabled: true,
            ..McpServer::default()
        };
        let hub = Hub::new(Some(dir.join("mcp")));
        hub.configure(&[("test".to_owned(), server)].into()).await;
        hub
    }

    async fn ran(hub: &Hub, dir: &Path, input: &str) -> String {
        match shown(hub, dir, input).await {
            Value::String(text) => text,
            parts => panic!("pictures in {parts}"),
        }
    }

    async fn shown(hub: &Hub, dir: &Path, input: &str) -> Value {
        run(
            hub,
            Some(dir),
            "shop.lead",
            input,
            Duration::from_secs(30),
            None,
        )
        .await
        .unwrap()
    }

    /// A daemon that only greets and answers `approve_step`, with each
    /// request sent on: a step only recorded is allowed at once; of those
    /// put to its gate, `add` is denied, and the rest allowed after
    /// `wait`, or once the test lets one through `go`.
    async fn gate(
        dir: &Path,
        wait: Duration,
        go: Option<Arc<tokio::sync::Semaphore>>,
    ) -> (Arc<Client>, tokio::sync::mpsc::UnboundedReceiver<Value>) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let socket = dir.join("gate.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (asked, steps) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, write) = stream.into_split();
            let write = Arc::new(tokio::sync::Mutex::new(write));
            let ready = json!({"event": "ready", "protocol": agent_client::PROTOCOL});
            write
                .lock()
                .await
                .write_all(format!("{ready}\n").as_bytes())
                .await
                .unwrap();
            let mut lines = tokio::io::BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let request: Value = serde_json::from_str(&line).unwrap();
                asked.send(request.clone()).unwrap();
                let write = Arc::clone(&write);
                let go = go.clone();
                tokio::spawn(async move {
                    // The daemon refuses one of its tools that runs only
                    // as a direct call as a step, in its own words.
                    if request["op"] == "run_step" && request["name"] == "wait" {
                        let reply = json!({"id": request["id"], "error": "invalid_step",
                            "detail": "wait runs only as a direct call: the script tool's second half"});
                        let mut write = write.lock().await;
                        write
                            .write_all(format!("{reply}\n").as_bytes())
                            .await
                            .unwrap();
                        return;
                    }
                    let result = match request["name"].as_str() {
                        _ if request["op"] == "step_result" => json!({}),
                        // The daemon's own tools, and one run as a step.
                        _ if request["op"] == "tools" => json!({"tools": [
                            {"name": "shell", "description": "Run a command.", "step": true,
                                "parameters": {"type": "object", "properties": {"command": {"type": "string"}},
                                    "required": ["command"]}},
                            {"name": "wait", "description": "Wait on handles.", "step": false,
                                "parameters": {"type": "object"}}]}),
                        _ if request["op"] == "run_step" => ran_step(&request["arguments"]),
                        // Recorded only, as the daemon allows it: at once.
                        _ if request["record"] == true => {
                            json!({"decision": "allow", "approvals": []})
                        }
                        Some("mcp__test__add" | "remove_task") => {
                            json!({"decision": "deny", "reason": "no adding"})
                        }
                        _ => {
                            match go {
                                Some(go) => go.acquire().await.unwrap().forget(),
                                None => tokio::time::sleep(wait).await,
                            }
                            json!({"decision": "allow", "approvals": [{"tag": "manual", "allow": true}]})
                        }
                    };
                    let reply = json!({"id": request["id"], "result": result});
                    let mut write = write.lock().await;
                    write
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .unwrap();
                });
            }
        });
        let (client, _events) = Client::connect(&socket).await.unwrap();
        (client, steps)
    }

    /// The daemon's reply to a step of `tools.shell` run with `arguments`:
    /// how its command ended, as the daemon answers; a picture read, an
    /// error of the tool's, or a gate's refusal, as the command asks.
    fn ran_step(arguments: &Value) -> Value {
        let command = arguments["command"].as_str().unwrap_or_default();
        let ended = |code: i32| {
            json!({"stdout": format!("ran {command}\n"), "stderr": "", "exit_code": code,
                "success": code == 0, "wall_time_ms": 3})
            .to_string()
        };
        match command {
            "false" => json!({"failed": true, "output": ended(1)}),
            "broken" => json!({"failed": true,
                "output": json!({"error": "io_error", "detail": "disk full"}).to_string()}),
            "denied" => json!({"decision": "deny", "reason": "not here", "failed": true,
                "output": json!({"error": "approval_denied", "detail": "not here"}).to_string()}),
            "picture" => json!({"failed": false, "output": "shot.png: 1x1 PNG",
                "parts": [{"type": "image", "media_type": "image/png", "data": "AAAA"}]}),
            "words" => json!({"failed": false, "output": "{not json"}),
            _ => json!({"failed": false, "output": ended(0)}),
        }
    }

    /// A daemon that answers each `run_step` once the test lets one through
    /// `go`, with each request sent on as it comes.
    async fn held_steps(
        dir: &Path,
        go: Arc<tokio::sync::Semaphore>,
    ) -> (Arc<Client>, tokio::sync::mpsc::UnboundedReceiver<Value>) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let socket = dir.join("held.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (asked, steps) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, write) = stream.into_split();
            let write = Arc::new(tokio::sync::Mutex::new(write));
            let ready = json!({"event": "ready", "protocol": agent_client::PROTOCOL});
            let ready = format!("{ready}\n");
            write
                .lock()
                .await
                .write_all(ready.as_bytes())
                .await
                .unwrap();
            let mut lines = tokio::io::BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let request: Value = serde_json::from_str(&line).unwrap();
                asked.send(request.clone()).unwrap();
                let (write, go) = (Arc::clone(&write), Arc::clone(&go));
                tokio::spawn(async move {
                    go.acquire().await.unwrap().forget();
                    let result = json!({"failed": false, "output": request["name"]});
                    let reply = format!("{}\n", json!({"id": request["id"], "result": result}));
                    write
                        .lock()
                        .await
                        .write_all(reply.as_bytes())
                        .await
                        .unwrap();
                });
            }
        });
        let (client, _events) = Client::connect(&socket).await.unwrap();
        (client, steps)
    }

    /// A script's commands and reads go to the daemon together; any other
    /// step waits for those in flight, and those asked after it wait for
    /// it, as Codex runs its commands together and a patch alone.
    #[tokio::test]
    async fn a_call_s_commands_and_reads_run_together_and_a_change_to_files_alone() {
        let dir = scratch("together");
        let go = Arc::new(tokio::sync::Semaphore::new(0));
        let (client, mut asked) = held_steps(&dir, Arc::clone(&go)).await;
        let steps = Arc::new(Steps::new(client, "Lead".into(), 1, "c".into()));
        let mut names = Vec::new();
        for name in ["shell", "read", "write", "shell"] {
            let steps = Arc::clone(&steps);
            tokio::spawn(async move { steps.run(0, name, json!({})).await });
            // Each is asked for in the order the script made it.
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let quiet = |asked: &mut tokio::sync::mpsc::UnboundedReceiver<Value>| {
            let mut names = Vec::new();
            while let Ok(request) = asked.try_recv() {
                names.push(request["name"].as_str().unwrap().to_owned());
            }
            names
        };
        names.extend(quiet(&mut asked));
        assert_eq!(names, ["shell", "read"]);
        // Both answered, the change to files goes, alone.
        go.add_permits(2);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(quiet(&mut asked), ["write"]);
        go.add_permits(1);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(quiet(&mut asked), ["shell"]);
        go.add_permits(1);
    }

    /// A yield time too far off for an instant to hold, as a model may
    /// ask, waits as long as any other: the script runs to its end (it
    /// panicked on macOS, whose instants end sooner than Linux's).
    #[tokio::test]
    async fn a_yield_time_past_any_instant_lets_the_script_end() {
        let dir = scratch("far-yield");
        let hub = hub(&dir).await;
        let (client, _asked) = gate(&dir, Duration::ZERO, None).await;
        let steps = Steps::new(client, "shop.lead".into(), 7, "c1".into());
        let script = format!(
            "// @exec: {{\"yield_time_ms\": {}}}\ntext(\"done\")",
            u64::MAX
        );
        let said = run(
            &hub,
            Some(&dir),
            "shop.lead",
            &script,
            Duration::from_secs(30),
            Some(steps),
        )
        .await
        .unwrap();
        let said = said.as_str().unwrap();
        assert!(said.starts_with("Script completed"), "{said}");
        assert!(said.ends_with("Output:\ndone"), "{said}");
    }

    /// A call of the agent's own tool on another machine is put to its
    /// gate as the same call here would be, where it runs, before it
    /// goes; how it ended is told, a machine not linked a failure.
    #[tokio::test]
    async fn a_call_on_another_machine_is_asked_here_first_and_told_how_it_ended() {
        let dir = scratch("elsewhere");
        let (client, mut asked) = gate(&dir, Duration::ZERO, None).await;
        let steps = Steps::new(client, "shop.lead".into(), 7, "c1".into());
        let arguments = json!({"command": "ls", "machine": "nowhere-linked"});
        let shell = json!({"type": "object", "properties": {"command": {"type": "string"}},
            "required": ["command"], "additionalProperties": false});
        let ran = steps
            .run_on("nowhere-linked", "shell", arguments.clone(), Some(&shell))
            .await;
        let Err(error) = ran else {
            panic!("ran on no machine")
        };
        assert!(
            error.contains("tools.shell on nowhere-linked: no_machine"),
            "{error}"
        );
        let approve = asked.recv().await.unwrap();
        assert_eq!(
            (
                &approve["op"],
                &approve["name"],
                &approve["arguments"],
                &approve["record"]
            ),
            (
                &json!("approve_step"),
                &json!("shell"),
                &arguments,
                &json!(false)
            )
        );
        assert_eq!(
            (&approve["kind"], &approve["place"]),
            (&json!("shell"), &json!("external"))
        );
        // Checked by the tool's own schema, which takes `machine` there:
        // read as the tool alone takes it, every such call was refused.
        assert_eq!(
            approve["parameters"],
            json!({"type": "object", "properties": {"command": {"type": "string"},
                "machine": {"type": "string"}}, "required": ["command"],
                "additionalProperties": false})
        );
        let told = asked.recv().await.unwrap();
        assert_eq!(
            (&told["op"], &told["step"], &told["failed"]),
            (&json!("step_result"), &approve["step"], &json!(true))
        );
        // Only the shell and file tools go, asked nothing first.
        let refused = steps
            .run_on(
                "mac",
                "web_fetch",
                json!({"url": "https://example.com"}),
                None,
            )
            .await;
        let Err(error) = refused else {
            panic!("web_fetch went")
        };
        assert!(error.contains("runs only here"), "{error}");
        assert!(asked.try_recv().is_err());
    }

    /// Asked by its daemon, as once a person's message joins its turn while
    /// a step of it waits on a gate, a script yields with what it said so
    /// far, as Codex's `exec` yields once the person's input comes, and its
    /// step waits on.
    #[tokio::test]
    async fn a_script_its_daemon_asks_to_yield_yields_with_what_it_said_so_far() {
        let dir = scratch("asked");
        let hub = hub(&dir).await;
        let mut servers = hub.servers();
        let test = servers.get_mut("test").unwrap();
        test.tools
            .insert("echo".into(), crate::config_file::ApprovalMode::Prompt);
        hub.configure(&servers).await;
        hub.tools("test").await.unwrap();
        let go = Arc::new(tokio::sync::Semaphore::new(0));
        let (client, mut asked) = gate(&dir, Duration::ZERO, Some(go)).await;
        let steps = Steps::new(client, "shop.lead".into(), 7, "c1".into());
        let script = r#"text("sent 1 of 3");
await tools.mcp__test__echo({text: "hi"});
text("sent 2 of 3");"#;
        let running = tokio::spawn({
            let (hub, dir) = (hub.clone(), dir.clone());
            async move {
                let left = Duration::from_secs(30);
                run(&hub, Some(&dir), "shop.lead", script, left, Some(steps)).await
            }
        });
        let next = async |asked: &mut tokio::sync::mpsc::UnboundedReceiver<Value>, op: &str| loop {
            let request = tokio::time::timeout(Duration::from_secs(5), asked.recv())
                .await
                .expect("asked in time")
                .expect("the script runs on");
            if request["op"] == op && request["record"] != true {
                return request;
            }
        };
        next(&mut asked, "approve_step").await;
        // A call no script here answers is not this one.
        yield_now(&(7, "c2".into()));
        unask(&(7, "c2".into()));
        yield_now(&(7, "c1".into()));
        let yielded = next(&mut asked, "yield_call").await;
        let said = yielded["output"].to_string();
        assert!(said.contains("Script running"), "{said}");
        assert!(
            said.contains("sent 1 of 3") && !said.contains("sent 2"),
            "{said}"
        );
        assert!(!running.is_finished());
        running.abort();
    }

    #[tokio::test]
    async fn a_script_lent_to_another_machine_yields_once_its_daemon_asks() {
        let dir = scratch("lent");
        let (client, mut asked) = gate(&dir, Duration::ZERO, None).await;
        // Asked as it starts, before it listens: it yields once it does.
        let call = (8, "lent".to_owned());
        yield_now(&call);
        let steps = Steps::new(client, "shop.lead".into(), call.0, call.1.clone());
        let (end, ended) = tokio::sync::oneshot::channel::<&str>();
        let answering =
            tokio::spawn(async move { yield_lent(&steps, async { ended.await.unwrap() }).await });
        let yielded = loop {
            let request = tokio::time::timeout(Duration::from_secs(5), asked.recv())
                .await
                .expect("yielded in time")
                .expect("the call runs on");
            if request["op"] == "yield_call" {
                break request;
            }
        };
        let said = yielded["output"].as_str().unwrap();
        assert!(
            said.starts_with("Script running") && said.ends_with("Output:\n"),
            "{said}"
        );
        // Its answer, once the other machine sends it, is the call's.
        assert!(!answering.is_finished());
        end.send("done").unwrap();
        assert_eq!(answering.await.unwrap(), "done");
    }

    #[tokio::test]
    async fn a_call_answered_again_names_its_steps_afresh() {
        let dir = scratch("again");
        let (client, _steps) = gate(&dir, Duration::ZERO, None).await;
        let first = Steps::new(client.clone(), "shop.lead".into(), 7, "c1".into());
        let again = Steps::new(client, "shop.lead".into(), 7, "c1".into());
        assert_ne!(first.run, again.run);
    }

    #[tokio::test]
    async fn each_call_that_asks_first_waits_for_the_gate_with_the_script_s_time_stopped() {
        let dir = scratch("steps");
        let hub = hub(&dir).await;
        // Under `writes`, only `echo`, marked read-only, asks nothing.
        let mut servers = hub.servers();
        let test = servers.get_mut("test").unwrap();
        test.default_tools_approval_mode = crate::config_file::ApprovalMode::Writes;
        test.tools
            .insert("fail".into(), crate::config_file::ApprovalMode::Approve);
        hub.configure(&servers).await;
        // Started first, so its start does not spend the script's 300 ms.
        hub.tools("test").await.unwrap();
        let (client, mut steps) = gate(&dir, Duration::from_millis(600), None).await;
        let asker = Steps::new(client, "shop.lead".into(), 7, "c1".into());
        let answering = asker.run.clone();
        // A script with 300 ms whose `slow` waits 600 ms for its verdict.
        let script = r#"// @exec: {"timeout_ms": 300}
text(await tools.mcp__test__echo({text: "hi"}).then(r => r.content[0].text));
try { await tools.mcp__test__add({a: 1, b: 2}); } catch (e) { text(e.message); }
text((await tools.mcp__test__fail({})).isError);
await tools.mcp__test__slow({ms: 10});
text("done");"#;
        let said = run(
            &hub,
            Some(&dir),
            "shop.lead",
            script,
            Duration::from_secs(30),
            Some(asker),
        )
        .await
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned();
        assert!(said.starts_with("Script completed"), "{said}");
        assert!(
            said.ends_with(
                "Output:\nhi\ntools.mcp__test__add was not approved after 0 s: no adding\ntrue\ndone"
            ),
            "{said}"
        );
        // Every call is told to the daemon first: those that ask are put
        // to the gate, the rest only recorded, with what their server says
        // of them. Each that ran is told how it ended, after the call.
        let mut asked = Vec::new();
        while asked.len() < 7 {
            asked.push(steps.recv().await.unwrap());
        }
        let mut ran: Vec<(String, bool)> = (asked.iter())
            .filter(|s| s["op"] == "step_result")
            .map(|s| {
                let step = s["step"].as_str().unwrap().replace(&answering, "RUN");
                (step, s["failed"].as_bool().unwrap())
            })
            .collect();
        ran.sort();
        assert_eq!(
            ran,
            [
                ("RUN.1".into(), false),
                ("RUN.3".into(), true),
                ("RUN.4".into(), false)
            ],
            "{asked:?}"
        );
        asked.retain(|s| s["op"] == "approve_step");
        let seen: Vec<(String, &str, bool, &str, &str, i64, &str)> = asked
            .iter()
            .map(|s| {
                (
                    s["step"].as_str().unwrap().replace(&answering, "RUN"),
                    s["name"].as_str().unwrap(),
                    s["record"].as_bool().unwrap(),
                    s["kind"].as_str().unwrap(),
                    s["place"].as_str().unwrap(),
                    s["turn"].as_i64().unwrap(),
                    s["call_id"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                (
                    "RUN.1".into(),
                    "mcp__test__echo",
                    true,
                    "mcp",
                    "outside",
                    7,
                    "c1"
                ),
                (
                    "RUN.2".into(),
                    "mcp__test__add",
                    false,
                    "mcp",
                    "outside",
                    7,
                    "c1"
                ),
                (
                    "RUN.3".into(),
                    "mcp__test__fail",
                    true,
                    "mcp",
                    "outside",
                    7,
                    "c1"
                ),
                (
                    "RUN.4".into(),
                    "mcp__test__slow",
                    false,
                    "mcp",
                    "outside",
                    7,
                    "c1"
                )
            ]
        );
        assert_eq!(asked[0]["access"], "read", "echo says it only reads");
        assert_eq!(asked[3]["arguments"], json!({"ms": 10}));
        // A step put to the gate carries its server's schema, which the
        // daemon checks it against first; one only recorded carries none.
        assert_eq!(
            asked[1]["parameters"],
            json!({"type": "object", "properties": {"a": {"type": "number"}, "b": {"type": "number"}},
                "required": ["a", "b"]})
        );
        assert!(asked[0].get("parameters").is_none(), "{:?}", asked[0]);
        // With no gate to ask, every call runs. Its time is not what this
        // run checks: 300 ms can go waiting for one of the tool host's
        // script slots, shared with every other test running at once.
        let roomy = script.replace("\"timeout_ms\": 300", "\"timeout_ms\": 30000");
        let said = run(
            &hub,
            Some(&dir),
            "shop.lead",
            &roomy,
            Duration::from_secs(30),
            None,
        )
        .await
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned();
        assert!(said.ends_with("Output:\nhi\ntrue\ndone"), "{said}");
    }

    /// Sonny's own tools as an agent declared them, as a script calls
    /// them: `memory`, `follows`, `start_task`, `remove_task` and `ask`,
    /// with `exec` run only as the model's call. Each call it is
    /// run with is sent on, and answered with its name, or refused for a
    /// follow of `nothing`.
    fn sonny_own(ran: tokio::sync::mpsc::UnboundedSender<Value>) -> Own {
        let tool = |name: &str| {
            json!({"name": name, "description": format!("The {name} tool."),
                "parameters": {"type": "object", "properties": {"save": {"type": "string"}}},
                "answered_by": crate::served::TAG})
        };
        let mut start = tool(crate::served::START);
        start["expire_ms"] = json!(20 * 60 * 1000);
        // Recorded, its own steps judged, as Sonny declares it.
        let mut follows = tool(crate::served::FOLLOWS);
        follows["steps"] = json!(true);
        follows["kind"] = json!("agents");
        Own {
            digest: Some("d1".into()),
            tools: vec![
                tool(crate::served::MEMORY),
                follows,
                start,
                tool(crate::served::REMOVE),
                tool(crate::asks::TOOL),
            ]
            .into(),
            held: [crate::served::EXEC]
                .map(|name| (name.to_owned(), crate::served::direct_only(name).unwrap()))
                .into(),
            run: Arc::new(move |call: Value| {
                let ran = ran.clone();
                Box::pin(async move {
                    ran.send(call.clone()).unwrap();
                    if call["arguments"]["save"] == "picture" {
                        return Ok(json!([{"type": "text", "text": "shot"},
                            {"type": "image", "media_type": "image/png", "data": "AAAA"}]));
                    }
                    match call["arguments"]["add"].as_str() {
                        Some("nothing") => Err(("follow_refused", "nothing to follow".to_owned())),
                        _ => Ok(Value::String(format!(
                            "did {}",
                            call["name"].as_str().unwrap()
                        ))),
                    }
                })
            }),
        }
    }

    #[tokio::test]
    async fn a_script_calls_sonny_s_own_tools_as_steps_of_its_call() {
        let dir = scratch("sonny-tools");
        let hub = hub(&dir).await;
        let (client, mut steps) = gate(&dir, Duration::ZERO, None).await;
        let (ran, mut runs) = tokio::sync::mpsc::unbounded_channel();
        let asker = Steps::new(client, "shop.lead".into(), 7, "c1".into()).with_own(sonny_own(ran));
        let script = r#"text(await tools.memory({save: "the build is make"}));
text(await tools.follows({add: "ci"}));
text(await tools.follows({add: "nothing"}).catch((e) => `threw ${e.message}`));
text(["memory", "follows", "ask", "exec"].map(n => ALL_TOOLS.some(t => t.name === n)).join(","));"#;
        let said = run(
            &hub,
            Some(&dir),
            "shop.lead",
            script,
            Duration::from_secs(30),
            Some(asker),
        )
        .await
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned();
        assert!(
            said.ends_with(
                "Output:\ndid memory\ndid follows\n\
                 threw tools.follows: follow_refused: nothing to follow\n\
                 true,true,true,false"
            ),
            "{said}"
        );
        assert!(said.contains("Calls: follows 2, memory 1\n"), "{said}");
        // Each run as the model's own call of it would be, by the call the
        // script answers, within the time its tool declares.
        let mut called = Vec::new();
        while let Ok(call) = runs.try_recv() {
            called.push(call);
        }
        assert_eq!(called.len(), 3, "{called:?}");
        assert_eq!(
            (
                &called[0]["bot"],
                &called[0]["turn"],
                &called[0]["name"],
                &called[0]["arguments"]
            ),
            (
                &json!("shop.lead"),
                &json!(7),
                &json!("memory"),
                &json!({"save": "the build is make"})
            )
        );
        // The call is the step, as the agent's history keeps it; one that
        // takes steps of its own runs as the script's call, whose steps
        // they are.
        let memory = called[0]["call_id"].as_str().unwrap();
        assert!(memory.starts_with("c1/"), "{memory}");
        assert_eq!(called[1]["call_id"], "c1");
        let left = called[0]["expires_ms"]
            .as_u64()
            .unwrap()
            .saturating_sub(now_ms());
        assert!(left > 50_000 && left <= 60_000, "{left}");
        // Each told to the daemon first, then how it ended: one decided as
        // the same call from the model (record false, checked by the
        // schema the daemon holds for it); one that takes steps of its own
        // only recorded, as its direct call is, under the kind it declares.
        // How each ended is told after its result is the script's.
        let mut told: Vec<Value> = Vec::new();
        while told.iter().filter(|s| s["op"] == "step_result").count() < 3 {
            let step = tokio::time::timeout(Duration::from_secs(10), steps.recv());
            told.push(step.await.unwrap().unwrap());
        }
        let asked: Vec<&Value> = (told.iter())
            .filter(|s| s["op"] == "approve_step")
            .collect();
        let names: Vec<(&str, &Value)> = (asked.iter())
            .map(|s| (s["name"].as_str().unwrap(), &s["record"]))
            .collect();
        assert_eq!(
            names,
            [
                ("memory", &json!(false)),
                ("follows", &json!(true)),
                ("follows", &json!(true))
            ],
            "{told:?}"
        );
        for step in &asked {
            assert_eq!(
                (&step["bot"], &step["turn"], &step["call_id"]),
                (&json!("shop.lead"), &json!(7), &json!("c1")),
                "{step}"
            );
            assert!(step.get("parameters").is_none(), "{step}");
        }
        assert_eq!(asked[0]["arguments"], json!({"save": "the build is make"}));
        assert_eq!(asked[1]["kind"], "agents");
        let ended: Vec<(&Value, &Value)> = (told.iter())
            .filter(|s| s["op"] == "step_result")
            .map(|s| (&s["step"], &s["failed"]))
            .collect();
        let steps_of: Vec<&Value> = asked.iter().map(|s| &s["step"]).collect();
        assert_eq!(
            ended,
            [
                (steps_of[0], &json!(false)),
                (steps_of[1], &json!(false)),
                (steps_of[2], &json!(true))
            ]
        );
        // With what the script read of it, which the agent's history keeps.
        let read: Vec<&Value> = (told.iter())
            .filter(|s| s["op"] == "step_result")
            .map(|s| &s["output"])
            .collect();
        assert_eq!(
            read,
            [
                &json!("did memory"),
                &json!("did follows"),
                &json!("{\"detail\":\"nothing to follow\",\"error\":\"follow_refused\"}")
            ]
        );
        hub.stop().await;
    }

    /// Arguments a tool's schema does not take are refused in the daemon's
    /// words for the model's own call, whether the tool is judged whole or
    /// by its steps, before the daemon or Sonny hears of the call.
    #[tokio::test]
    async fn a_sonny_tool_s_wrong_arguments_are_refused_before_anything_else() {
        let dir = scratch("sonny-wrong");
        let hub = hub(&dir).await;
        let (client, mut steps) = gate(&dir, Duration::ZERO, None).await;
        let (ran, mut runs) = tokio::sync::mpsc::unbounded_channel();
        let asker = Steps::new(client, "shop.lead".into(), 7, "c1".into()).with_own(sonny_own(ran));
        let script = r#"for (const name of ["memory", "follows"]) {
  try { await tools[name]({save: {name: "x"}}); text("ran"); } catch (e) { text(e.message); }
}"#;
        let left = Duration::from_secs(30);
        let said = run(&hub, Some(&dir), "shop.lead", script, left, Some(asker))
            .await
            .unwrap();
        assert!(
            said.as_str().unwrap().ends_with(
                "Output:\ntools.memory: invalid_arguments: memory: save: must be a string\n\
                 tools.follows: invalid_arguments: follows: save: must be a string"
            ),
            "{said}"
        );
        assert!(runs.try_recv().is_err());
        assert!(steps.try_recv().is_err());
        hub.stop().await;
    }

    #[tokio::test]
    async fn a_sonny_tool_s_pictures_reach_the_script_as_image_blocks() {
        let dir = scratch("sonny-pictures");
        let hub = hub(&dir).await;
        let (client, _steps) = gate(&dir, Duration::ZERO, None).await;
        let (ran, _runs) = tokio::sync::mpsc::unbounded_channel();
        let asker = Steps::new(client, "shop.lead".into(), 7, "c1".into()).with_own(sonny_own(ran));
        let script = r#"const r = await tools.memory({save: "picture"});
text(r.content.map(c => c.type === "image" ? `${c.type} ${c.mimeType} ${c.data}` : c.text).join(", "));"#;
        let said = run(
            &hub,
            Some(&dir),
            "shop.lead",
            script,
            Duration::from_secs(30),
            Some(asker),
        )
        .await
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned();
        assert!(
            said.ends_with("Output:\nshot, image image/png AAAA"),
            "{said}"
        );
        hub.stop().await;
    }

    #[tokio::test]
    async fn a_script_inside_a_script_and_the_daemon_s_direct_tools_stay_out() {
        let dir = scratch("sonny-direct");
        let hub = hub(&dir).await;
        let (client, mut steps) = gate(&dir, Duration::ZERO, None).await;
        let (ran, mut runs) = tokio::sync::mpsc::unbounded_channel();
        let asker = Steps::new(client, "shop.lead".into(), 7, "c1".into()).with_own(sonny_own(ran));
        let script = r#"for (const name of ["exec", "wait", "plan"]) {
  try { await tools[name]({}); text(`${name} ran`); } catch (e) { text(e.message); }
}"#;
        let said = run(
            &hub,
            Some(&dir),
            "shop.lead",
            script,
            Duration::from_secs(30),
            Some(asker),
        )
        .await
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned();
        let output = said.split_once("Output:\n").unwrap().1;
        assert_eq!(
            output.lines().collect::<Vec<_>>(),
            [
                "tools.exec runs only as a direct call: a script runs no script inside it; \
                 do that work in this one",
                // The daemon's own words for its own.
                "wait runs only as a direct call: the script tool's second half",
                // Not declared by this agent: none of its tools.
                "tools.plan is not a tool; ALL_TOOLS lists them",
            ],
            "{said}"
        );
        assert!(runs.try_recv().is_err());
        while let Ok(step) = steps.try_recv() {
            assert_ne!(step["op"], "approve_step", "{step}");
        }
        hub.stop().await;
    }

    /// Margin calls a script makes at once are answered one at a time,
    /// each told before the next reads the margin, as direct ones are.
    #[tokio::test]
    async fn a_script_s_margin_calls_are_answered_one_at_a_time() {
        let dir = scratch("sonny-margin");
        let hub = hub(&dir).await;
        let (client, _steps) = gate(&dir, Duration::ZERO, None).await;
        let (ran, _runs) = tokio::sync::mpsc::unbounded_channel();
        let running = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let most = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (now, highest) = (Arc::clone(&running), Arc::clone(&most));
        let mut own = sonny_own(ran);
        own.tools = vec![
            json!({"name": crate::margin::TOOL, "description": "The margin.",
            "parameters": {"type": "object"}, "answered_by": crate::served::TAG}),
        ]
        .into();
        own.run = Arc::new(move |_call: Value| {
            let (now, highest) = (Arc::clone(&now), Arc::clone(&highest));
            Box::pin(async move {
                let at = now.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                highest.fetch_max(at, std::sync::atomic::Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(50)).await;
                now.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                Ok(Value::String("In the margin.".into()))
            })
        });
        let asker = Steps::new(client, "shop.lead".into(), 7, "c1".into()).with_own(own);
        let script = r#"const notes = ["a", "b", "c"].map(id => tools.margin({kind: "pinned", id, markdown: id}));
text((await Promise.all(notes)).join(","));"#;
        let said = run(
            &hub,
            Some(&dir),
            "shop.lead",
            script,
            Duration::from_secs(30),
            Some(asker),
        )
        .await
        .unwrap();
        assert!(
            said.as_str()
                .unwrap()
                .contains("In the margin.,In the margin.,In the margin."),
            "{said}"
        );
        assert_eq!(most.load(std::sync::atomic::Ordering::SeqCst), 1);
        hub.stop().await;
    }

    #[tokio::test]
    async fn a_gated_sonny_tool_in_a_script_waits_for_its_verdict() {
        let dir = scratch("sonny-gated");
        let hub = hub(&dir).await;
        let go = Arc::new(tokio::sync::Semaphore::new(0));
        let (client, mut steps) = gate(&dir, Duration::ZERO, Some(Arc::clone(&go))).await;
        let (ran, mut runs) = tokio::sync::mpsc::unbounded_channel();
        let asker = Steps::new(client, "shop.lead".into(), 7, "c1".into()).with_own(sonny_own(ran));
        let script = r#"try { await tools.remove_task({name: "fix"}); } catch (e) { text(e.message); }
text(await tools.start_task({name: "fix"}));"#;
        let (hub2, dir2) = (hub.clone(), dir.clone());
        let running = tokio::spawn(async move {
            run(
                &hub2,
                Some(&dir2),
                "shop.lead",
                script,
                Duration::from_secs(30),
                Some(asker),
            )
            .await
        });
        // Waiting on its gate, it has not run.
        loop {
            let step = steps.recv().await.unwrap();
            if step["op"] == "approve_step" && step["name"] == crate::served::START {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(runs.try_recv().is_err());
        assert!(!running.is_finished());
        go.add_permits(1);
        let said = running.await.unwrap().unwrap();
        let said = said.as_str().unwrap();
        assert!(
            said.ends_with(
                "Output:\ntools.remove_task was not approved after 0 s: no adding\ndid start_task"
            ),
            "{said}"
        );
        // Refused, the removal never ran; the start ran once allowed,
        // within the twenty minutes its tool declares.
        let started = runs.try_recv().unwrap();
        assert_eq!(started["name"], crate::served::START);
        let left = started["expires_ms"]
            .as_u64()
            .unwrap()
            .saturating_sub(now_ms());
        assert!(left > 19 * 60 * 1000, "{left}");
        assert!(runs.try_recv().is_err());
        hub.stop().await;
    }

    #[tokio::test]
    async fn code_mode_runs_the_agent_s_own_tools_as_steps_of_its_call() {
        let dir = scratch("own-tools");
        let hub = hub(&dir).await;
        let (client, mut steps) = gate(&dir, Duration::ZERO, None).await;
        let asker = Steps::new(client, "shop.lead".into(), 7, "c1".into());
        // Each resolves to what the tool answers, as Codex's code mode
        // hands a tool's result: how a command ended, read directly, one
        // that exits non-zero too; text that is no JSON as text; pictures
        // as a `CallToolResult`. An error the tool answered, or its gate's
        // refusal, rejects, caught or ending the script.
        let script = r#"const r = await tools.shell({command: "ls"});
text(`${r.stdout.trim()} ${r.exit_code} ${r.success}`);
const failed = await tools.shell({command: "false"});
text(`${failed.stdout.trim()} ${failed.exit_code}`);
text(await tools.shell({command: "words"}));
const shot = await tools.shell({command: "picture"});
text(shot.content.map((c) => c.type === "image" ? c.mimeType : c.text).join(", "));
for (const command of ["denied", "broken"]) {
  try { await tools.shell({command}); } catch (e) { text(`threw ${e.message}`); }
}
text(ALL_TOOLS.some(t => t.name === "wait"));
text(ALL_TOOLS.find(t => t.name === "shell").description.includes("Promise<{ stdout?: string | null;"));
await tools.shell({command: "broken"});
text("never");"#;
        let said = run(
            &hub,
            Some(&dir),
            "shop.lead",
            script,
            Duration::from_secs(30),
            Some(asker),
        )
        .await
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned();
        assert!(said.starts_with("Script failed"), "{said}");
        assert!(
            said.contains(
                "Output:\nran ls 0 true\nran false 1\n{not json\nshot.png: 1x1 PNG, image/png\n\
                 threw tools.shell was not approved after 0 s: not here\n\
                 threw tools.shell: io_error: disk full\nfalse\ntrue\n\
                 Script error:\nError: tools.shell: io_error: disk full"
            ),
            "{said}"
        );
        assert!(!said.contains("never"), "{said}");
        // Run by the daemon as a step of the call, asking no gate itself.
        let mut told = Vec::new();
        while let Ok(step) = steps.try_recv() {
            told.push(step);
        }
        let ran: Vec<&Value> = told.iter().filter(|s| s["op"] == "run_step").collect();
        assert_eq!(ran.len(), 7, "{told:?}");
        let ran = ran[0];
        assert_eq!(
            (
                &ran["bot"],
                &ran["turn"],
                &ran["call_id"],
                &ran["name"],
                &ran["arguments"]
            ),
            (
                &json!("shop.lead"),
                &json!(7),
                &json!("c1"),
                &json!("shell"),
                &json!({"command": "ls"})
            )
        );
        assert!(told.iter().all(|s| s["op"] != "approve_step"), "{told:?}");
    }

    #[tokio::test]
    async fn a_script_runs_at_once_beside_many_waiting_for_verdicts() {
        let dir = scratch("steps-places");
        let hub = hub(&dir).await;
        let mut servers = hub.servers();
        servers.get_mut("test").unwrap().default_tools_approval_mode =
            crate::config_file::ApprovalMode::Prompt;
        hub.configure(&servers).await;
        let (client, _steps) = gate(&dir, Duration::from_secs(3), None).await;
        let waiting: Vec<_> = (0..32)
            .map(|n| {
                let (hub, dir) = (hub.clone(), dir.clone());
                let asker = Steps::new(client.clone(), "shop.lead".into(), 7, format!("c{n}"));
                tokio::spawn(async move {
                    let script = "await tools.mcp__test__slow({ms: 1}); text('approved');";
                    run(
                        &hub,
                        Some(&dir),
                        "shop.lead",
                        script,
                        Duration::from_secs(30),
                        Some(asker),
                    )
                    .await
                })
            })
            .collect();
        // Twice the old host's whole room waits on verdicts: another runs.
        let said = ran(&hub, &dir, "text('meanwhile');").await;
        assert!(said.ends_with("Output:\nmeanwhile"), "{said}");
        assert!(waiting.iter().all(|script| !script.is_finished()));
        for script in waiting {
            let said = script.await.unwrap().unwrap().as_str().unwrap().to_owned();
            assert!(said.ends_with("Output:\napproved"), "{said}");
        }
    }

    #[test]
    fn a_script_past_those_alive_is_refused_at_once() {
        assert_eq!(LIVE, 2_048);
        const GIB: usize = 1 << 30;
        assert_eq!(live(16 * GIB, 1 << 20), 8_192);
        assert_eq!(live(64 * GIB, 1 << 20), 32_768);
        assert_eq!(live(256 * GIB, 1 << 20), 131_072);
        assert_eq!(live(4 * GIB, 1 << 20), LIVE);
        assert_eq!(live(256 * GIB, 61_440), 30_720);
        assert_eq!(live(256 * GIB, 256), LIVE);
        let alive: &'static tokio::sync::Semaphore =
            Box::leak(Box::new(tokio::sync::Semaphore::new(2)));
        let held = (admit(alive).unwrap(), admit(alive).unwrap());
        assert_eq!(admit(alive).unwrap_err(), TOO_MANY);
        drop(held);
        let _again = admit(alive).unwrap();
    }

    #[tokio::test]
    async fn javascript_running_beside_a_waiting_call_spends_the_script_s_time() {
        let dir = scratch("steps-busy");
        let hub = hub(&dir).await;
        let mut servers = hub.servers();
        let test = servers.get_mut("test").unwrap();
        test.default_tools_approval_mode = crate::config_file::ApprovalMode::Prompt;
        test.tools
            .insert("echo".into(), crate::config_file::ApprovalMode::Approve);
        hub.configure(&servers).await;
        // No verdict ever comes: only the time the spinning spends ends it.
        let go = Arc::new(tokio::sync::Semaphore::new(0));
        let (client, _steps) = gate(&dir, Duration::ZERO, Some(go)).await;
        let asker = Steps::new(client, "shop.lead".into(), 7, "c1".into());
        // `slow` waits for its verdict while the other branch spins.
        let script = r#"// @exec: {"timeout_ms": 300}
await Promise.all([
  tools.mcp__test__slow({ms: 1}),
  tools.mcp__test__echo({text: "x"}).then(() => { for (;;) {} }),
]);"#;
        let said = run(
            &hub,
            Some(&dir),
            "shop.lead",
            script,
            Duration::from_secs(30),
            Some(asker),
        )
        .await
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned();
        assert!(
            said.starts_with("Script terminated: it ran out of time"),
            "{said}"
        );
        hub.stop().await;
    }

    #[tokio::test]
    async fn a_script_calls_tools_together_and_returns_only_what_it_prints() {
        let dir = scratch("calls");
        let hub = hub(&dir).await;
        let said = ran(
            &hub,
            &dir,
            r#"const [a, b] = await Promise.all([
  tools.mcp__test__echo({text: "one"}), tools.mcp__test__add({a: 2, b: 3})]);
text(a.content[0].text);
text(b.structuredContent);
text(ALL_TOOLS.map(t => t.name).join(","));"#,
        )
        .await;
        assert!(said.starts_with("Script completed\nWall time "), "{said}");
        assert!(
            said.contains("Calls: test 2\nOutput:\none\n{\"sum\":5}\n"),
            "{said}"
        );
        assert!(said.ends_with("mcp__test__echo,mcp__test__add,mcp__test__fail,mcp__test__slow"));
        // Fan-out runs at once: four calls of 300 ms in well under 1.2 s,
        // by the script's own clock, which starts once it may run.
        let fanned = ran(
            &hub,
            &dir,
            "await Promise.all([1,2,3,4].map(() => tools.mcp__test__slow({ms: 300})));",
        )
        .await;
        let wall: f64 = (fanned.split("Wall time ").nth(1))
            .and_then(|rest| rest.split(' ').next())
            .and_then(|seconds| seconds.parse().ok())
            .unwrap();
        assert!(wall < 1.0, "{fanned}");
        // One server process served every call, kept up between scripts.
        let starts = std::fs::read_to_string(dir.join("starts")).unwrap();
        assert_eq!(starts.lines().count(), 1, "{starts}");
        hub.stop().await;
    }

    #[tokio::test]
    async fn failures_say_why_and_keep_what_was_printed() {
        let dir = scratch("failures");
        let hub = hub(&dir).await;
        let failed = ran(
            &hub,
            &dir,
            "text('before');\nawait tools.mcp__test__nope({});",
        )
        .await;
        assert!(failed.starts_with("Script failed\n"), "{failed}");
        assert!(
            failed.contains(
                "Output:\nbefore\nScript error:\nError: tools.mcp__test__nope is not a tool"
            ),
            "{failed}"
        );
        // A tool's own error comes back as its result, isError set.
        let tool = ran(
            &hub,
            &dir,
            "const r = await tools.mcp__test__fail({}); text(r.isError);",
        )
        .await;
        assert!(tool.ends_with("Output:\ntrue"), "{tool}");
        let syntax = ran(&hub, &dir, "text(").await;
        assert!(syntax.contains("Script error:\nSyntaxError"), "{syntax}");
        let thrown = ran(&hub, &dir, "throw {code: 7};").await;
        assert!(thrown.ends_with("Script error:\n{\"code\":7}"), "{thrown}");
        // A queued job that throws ends the script with what it threw.
        let queued = ran(
            &hub,
            &dir,
            "queueMicrotask(() => { throw new TypeError('queued'); }); await null; text('after');",
        )
        .await;
        assert!(
            queued.starts_with("Script failed")
                && queued.contains("Script error:\nTypeError: queued"),
            "{queued}"
        );
        let exited = ran(&hub, &dir, "text(1); exit(); text(2);").await;
        assert!(
            exited.starts_with("Script completed") && exited.ends_with("Output:\n1"),
            "{exited}"
        );
        hub.stop().await;
    }

    #[tokio::test]
    async fn a_script_ends_on_its_javascript_s_time_its_memory_or_its_turn() {
        let dir = scratch("limits");
        let hub = hub(&dir).await;
        // A script's time counts from its call, so starting the test server
        // and waiting for a place, behind the suite's other scripts, would
        // spend it before the script starts. The server is started first,
        // and the time leaves room for a place.
        hub.tools("test").await.unwrap();
        let spun = ran(
            &hub,
            &dir,
            "// @exec: {\"timeout_ms\": 1000}\ntext('x'); while (true) {}",
        )
        .await;
        assert!(
            spun.starts_with("Script terminated: it ran out of time"),
            "{spun}"
        );
        assert!(spun.ends_with("Output:\nx"), "{spun}");
        // Awaiting a server's tool spends none of its time: only its
        // JavaScript does.
        let waited = ran(
            &hub,
            &dir,
            "// @exec: {\"timeout_ms\": 200}\nawait tools.mcp__test__slow({ms: 600}); text('waited');",
        )
        .await;
        assert!(
            waited.starts_with("Script completed") && waited.ends_with("Output:\nwaited"),
            "{waited}"
        );
        let grew = ran(
            &hub,
            &dir,
            "const a = []; while (true) a.push('x'.repeat(1 << 20));",
        )
        .await;
        assert!(
            grew.starts_with("Script failed") && grew.contains("out of memory"),
            "{grew}"
        );
        // A dropped answer, as an interrupted turn's, stops its script.
        let started = Instant::now();
        let spinning = run(
            &hub,
            Some(&dir),
            "shop.lead",
            "while (true) {}",
            Duration::from_secs(30),
            None,
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(200), spinning)
                .await
                .is_err()
        );
        let after = ran(&hub, &dir, "text('next');").await;
        assert!(after.ends_with("next") && started.elapsed() < Duration::from_secs(5));
        hub.stop().await;
    }

    #[tokio::test]
    async fn scripts_share_one_catalog_until_a_listing_changes() {
        let dir = scratch("catalog");
        let hub = hub(&dir).await;
        let catalog = || Arc::clone(&hub.catalogs().lock().unwrap()[0]);
        assert!(ran(&hub, &dir, "text(1);").await.contains("Output:\n1"));
        let first = catalog();
        ran(&hub, &dir, "text(2);").await;
        assert!(
            Arc::ptr_eq(&first, &catalog()),
            "built again for the same tools"
        );
        // Another server is another catalog, which the next script is given.
        let mut servers = hub.servers();
        let echo = servers["test"].clone();
        servers.insert("other".to_owned(), echo);
        hub.configure(&servers).await;
        let said = ran(
            &hub,
            &dir,
            "text(ALL_TOOLS.some(t => t.name.startsWith('mcp__other__')));",
        )
        .await;
        assert!(said.contains("Output:\ntrue"), "{said}");
        assert!(!Arc::ptr_eq(&first, &catalog()));
        assert_eq!(hub.catalogs().lock().unwrap().len(), 1);
        hub.stop().await;
    }

    #[tokio::test]
    async fn all_tools_is_each_script_s_own_to_change() {
        let dir = scratch("all-tools");
        let hub = hub(&dir).await;
        let said = ran(&hub, &dir, "ALL_TOOLS = 5; text(ALL_TOOLS);").await;
        assert!(said.contains("Output:\n5"), "{said}");
        let said = ran(&hub, &dir, "ALL_TOOLS.length = 0; text(ALL_TOOLS.length);").await;
        assert!(said.contains("Output:\n0"), "{said}");
        let said = ran(
            &hub,
            &dir,
            "text(Array.isArray(ALL_TOOLS) && ALL_TOOLS.length > 0);",
        )
        .await;
        assert!(said.contains("Output:\ntrue"), "{said}");
        hub.stop().await;
    }

    #[tokio::test]
    async fn waiting_and_listing_spend_the_script_s_time() {
        let dir = scratch("deadline");
        let server = McpServer {
            command: Some("python3".into()),
            args: vec![concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/mcp_server.py").into()],
            env: [("MCP_START_MS".to_owned(), "5000".to_owned())].into(),
            enabled: true,
            ..McpServer::default()
        };
        let hub = Hub::new(Some(dir.join("mcp")));
        hub.configure(&[("sleepy".to_owned(), server)].into()).await;
        let started = Instant::now();
        let said = ran(&hub, &dir, "// @exec: {\"timeout_ms\": 300}\ntext('ran');").await;
        assert!(
            said.starts_with("Script terminated: it ran out of time before it started"),
            "{said}"
        );
        assert!(started.elapsed() < Duration::from_secs(2), "{said}");
        hub.stop().await;
    }

    #[tokio::test]
    async fn tools_whose_identifiers_collide_are_refused_not_replaced() {
        let dir = scratch("collide");
        let server = McpServer {
            command: Some("python3".into()),
            args: vec![concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/mcp_server.py").into()],
            enabled: true,
            ..McpServer::default()
        };
        let hub = Hub::new(Some(dir.join("mcp")));
        let servers: Servers = [
            ("my-server".to_owned(), server.clone()),
            ("my_server".to_owned(), server),
        ]
        .into();
        hub.configure(&servers).await;
        let said = ran(
            &hub,
            &dir,
            "text(ALL_TOOLS.length);\ntry { await tools.mcp__my_server__echo({text: 'hi'}); } catch (e) { text(e.message); }",
        )
        .await;
        assert!(said.contains("Output:\n0\n"), "{said}");
        assert!(
            said.contains(
                "`mcp__my_server__echo` would name my-server's echo and my_server's echo"
            ),
            "{said}"
        );
        let known: BTreeMap<String, Known> = ["my-server", "my_server"]
            .into_iter()
            .map(|name| {
                let tools = vec![json!({"name": "echo", "inputSchema": {"type": "object"}})];
                (
                    name.to_owned(),
                    Known {
                        tools: tools.into(),
                        ..Known::default()
                    },
                )
            })
            .collect();
        let described = description(&servers, &known, &[], &[], None, false);
        assert!(
            !described.contains("### `mcp__my_server__echo`"),
            "{described}"
        );
        assert!(described.contains("would name my-server's echo and my_server's echo"));
        hub.stop().await;
    }

    #[tokio::test]
    async fn a_script_s_calls_in_flight_and_output_are_bounded_as_it_runs() {
        let dir = scratch("bounded");
        let hub = hub(&dir).await;
        // Twice as many calls as may be in flight take two of their times.
        let started = Instant::now();
        let fanned = ran(
            &hub,
            &dir,
            &format!(
                "await Promise.all(Array.from({{length: {}}}, () => tools.mcp__test__slow({{ms: 300}}))); text('all');",
                2 * CALLS
            ),
        )
        .await;
        assert!(fanned.ends_with("all"), "{fanned}");
        assert!(started.elapsed() >= Duration::from_millis(600), "{fanned}");
        // Megabytes printed keep their start and end, whatever the budget,
        // and every byte of them is in the file named.
        let printed = ran(
            &hub,
            &dir,
            "// @exec: {\"max_output_tokens\": 100000000}\nfor (let i = 0; i < 4000; i++) text(String(i).padEnd(1000, '.'));",
        )
        .await;
        assert!(printed.len() < OUTPUT_BYTES + 300, "{}", printed.len());
        assert!(printed.contains("Output:\n0...."));
        assert!(printed.ends_with(&format!("3999{}", ".".repeat(996))));
        let file = printed
            .split("; the whole output is in ")
            .nth(1)
            .and_then(|rest| rest.split('…').next())
            .unwrap();
        let whole = std::fs::read_to_string(file).unwrap();
        let lines: Vec<&str> = whole.split('\n').collect();
        assert_eq!(lines.len(), 4000);
        assert!(
            lines
                .iter()
                .enumerate()
                .all(|(i, line)| line.len() == 1000 && line.starts_with(&i.to_string()))
        );
        hub.stop().await;
    }

    /// The whole of an output a saved file holds, read back from the
    /// name its cut gives.
    fn saved(shown: &str) -> String {
        let file = shown
            .split("; the whole output is in ")
            .nth(1)
            .and_then(|rest| rest.split('…').next())
            .unwrap_or_else(|| panic!("no file named: {}", &shown[..shown.len().min(200)]));
        std::fs::read_to_string(file).unwrap()
    }

    #[test]
    fn output_keeps_its_first_and_latest_halves_and_saves_the_whole() {
        let dir = scratch("halves");
        let whole = Whole::Saved(Some(&dir));
        let tokens = OUTPUT_BYTES / 4;
        let mut output = Output::new(tokens, &whole);
        output.push("first");
        assert_eq!(output.finish(), ("first".to_owned(), None));
        // Nothing within the window touches the folder.
        assert!(!dir.join("output").exists());
        let mut output = Output::new(tokens, &whole);
        let line = "é".repeat(1000);
        let mut printed = String::new();
        for n in 0..3000 {
            if n > 0 {
                printed.push('\n');
            }
            printed.push_str(&line);
            output.push(&line);
        }
        printed.push_str("\nlast");
        output.push("last");
        let (shown, sent) = output.finish();
        assert_eq!(sent, None);
        assert!(shown.len() <= OUTPUT_BYTES + 200, "{}", shown.len());
        assert!(shown.starts_with('é') && shown.ends_with("\nlast"));
        // The middle the model is not shown is in the file, every byte.
        assert_eq!(saved(&shown), printed);
        // One text past the window keeps its own start and end.
        let mut output = Output::new(tokens, &whole);
        output.push("before");
        let long = format!("START{}END", "x".repeat(2 * OUTPUT_BYTES));
        output.push(&long);
        let (shown, _) = output.finish();
        assert!(
            shown.starts_with("before\nSTARTxx") && shown.ends_with("xxEND"),
            "{}",
            &shown[..20]
        );
        assert!(shown.len() <= OUTPUT_BYTES + 200, "{}", shown.len());
        assert_eq!(saved(&shown), format!("before\n{long}"));
        // A small budget shows its start and end and saves the rest.
        let mut output = Output::new(10, &whole);
        output.push(&"a".repeat(100));
        output.push("end");
        let (shown, _) = output.finish();
        assert!(
            shown.starts_with("aaaaaaaaaaaaaaaaaaaa\n…")
                && shown.ends_with("aaaaaaaaaaaaaaaa\nend"),
            "{shown}"
        );
        assert!(
            shown.contains("…16 tokens truncated; the whole output is in "),
            "{shown}"
        );
        assert_eq!(saved(&shown), format!("{}\nend", "a".repeat(100)));
    }

    #[test]
    fn an_output_without_a_home_or_past_a_link_says_what_was_kept() {
        let mut output = Output::new(10, &Whole::Saved(None));
        output.push(&"a".repeat(100));
        let (shown, _) = output.finish();
        assert!(shown.contains("…15 tokens truncated…"), "{shown}");
        // Handed back over a link: the whole, up to what a link sends.
        let cut = Mutex::new(None);
        let named = PathBuf::from("/there/out.txt");
        let mut output = Output::new(10, &Whole::Sent(&named, &cut));
        output.push(&"b".repeat(100));
        let (shown, sent) = output.finish();
        assert!(
            shown.contains("; the whole output is in /there/out.txt…"),
            "{shown}"
        );
        assert_eq!(sent, Some("b".repeat(100)));
        let mut output = Output::new(10, &Whole::Sent(&named, &cut));
        output.push(&"c".repeat(LENT_BYTES + 10));
        let (shown, sent) = output.finish();
        assert_eq!(sent.map(|sent| sent.len()), Some(LENT_BYTES));
        assert!(
            shown.contains(&format!(
                "; its first {LENT_BYTES} of {} bytes are in /there/out.txt, the rest not sent",
                LENT_BYTES + 10
            )),
            "{shown}"
        );
        // A bound inside a character keeps nothing after it: what is sent
        // stays the output's start.
        let mut output = Output::new(10, &Whole::Sent(&named, &cut));
        output.push(&"d".repeat(LENT_BYTES - 2));
        output.push("é");
        output.push("Z");
        let (_, sent) = output.finish();
        let sent = sent.unwrap();
        assert!(sent.ends_with("d\n"), "{:?}", &sent[sent.len() - 8..]);
        assert_eq!(sent.matches('\n').count(), 1);
    }

    #[test]
    fn a_saved_output_stops_at_its_bound_and_says_so() {
        let dir = scratch("bound");
        let mut saving = Saving::open(&dir).unwrap();
        let path = saving.path.clone();
        // As though a gigabyte were written already: the next bytes fill
        // what is left of the bound and no more.
        saving.write("abcdef", SAVED_BYTES - 4);
        saving.write("more", SAVED_BYTES + 2);
        let said = saving.said(SAVED_BYTES + 6);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "abcd");
        assert!(
            said.contains(&format!("its first 4 of {} bytes are in", SAVED_BYTES + 6))
                && said.ends_with("the rest not saved: past the 1 GB a saved output holds"),
            "{said}"
        );
        // A folder that cannot be made says so.
        let blocked = dir.join("file");
        std::fs::write(&blocked, "x").unwrap();
        let mut output = Output::new(1, &Whole::Saved(Some(&blocked)));
        output.push("too long");
        let (shown, _) = output.finish();
        assert!(shown.contains("; it could not be saved: "), "{shown}");
    }

    #[tokio::test]
    async fn scripts_run_at_once_however_many() {
        let dir = scratch("running");
        let calls = dir.join("calls");
        let hub = hub_with(&dir, [("MCP_CALLS", calls.as_path())]).await;
        // Each waits in its call until all 16 calls have reached the
        // server: one that waited for another to finish never would.
        let go = dir.join("go");
        let waits = format!(
            "await tools.mcp__test__slow({{until: {}}}); text('done');",
            json!(go.display().to_string())
        );
        let mut running = tokio::task::JoinSet::new();
        for _ in 0..16 {
            let (hub, dir, waits) = (hub.clone(), dir.clone(), waits.clone());
            running.spawn(async move { ran(&hub, &dir, &waits).await });
        }
        let arrived = || std::fs::read_to_string(&calls).map_or(0, |calls| calls.lines().count());
        let started = Instant::now();
        while arrived() < 16 {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "{} of 16 calls in flight at once",
                arrived()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        std::fs::write(&go, "").unwrap();
        let all = running.join_all().await;
        assert!(
            all.iter().all(|said| said.ends_with("Output:\ndone")),
            "{all:?}"
        );
        hub.stop().await;
    }

    #[test]
    fn a_tool_named_exactly_comes_first() {
        let tool = |server: &str, name: &str, description: &str| Nested {
            runs: Runs::Server,
            schema: None,
            server: server.into(),
            tool: name.into(),
            description: description.into(),
            asks: false,
            facts: Facts {
                kind: "mcp",
                place: Some("outside"),
                access: None,
            },
        };
        let nested: BTreeMap<String, Nested> = [
            (
                "mcp__notes__list",
                tool(
                    "notes",
                    "list",
                    "Returns every note in the store with its title, date, tags and body.",
                ),
            ),
            (
                "mcp__notes__search",
                tool(
                    "notes",
                    "search",
                    "Search notes: list notes list notes list matching.",
                ),
            ),
            (
                "mcp__files__read_file",
                tool("files", "read_file", "Read a file."),
            ),
        ]
        .into_iter()
        .map(|(id, tool)| (id.to_owned(), tool))
        .collect();
        let names = |query: &str| -> Vec<String> {
            let found = search(&nested, &json!({"query": query}).to_string());
            (found["ok"]["tools"].as_array().unwrap().iter())
                .map(|tool| tool["name"].as_str().unwrap().to_owned())
                .collect()
        };
        // BM25 alone ranks the search tool first for "list": it says it
        // more often.
        assert_eq!(names("list")[0], "mcp__notes__list");
        assert_eq!(names("mcp__notes__list")[0], "mcp__notes__list");
        assert_eq!(names(" MCP__FILES__READ_FILE ")[0], "mcp__files__read_file");
        assert_eq!(names("read_file"), ["mcp__files__read_file"]);
        // Named once, not again among the ranked.
        assert_eq!(names("list").len(), 2);
    }

    #[tokio::test]
    async fn helpers_keep_values_find_tools_show_images_and_cut_long_output() {
        let dir = scratch("helpers");
        let hub = hub(&dir).await;
        ran(&hub, &dir, "store('seen', {n: 1});").await;
        let loaded = ran(
            &hub,
            &dir,
            "text(load('seen').n); text(String(load('missing')));",
        )
        .await;
        assert!(loaded.ends_with("Output:\n1\nundefined"), "{loaded}");
        let found = ran(&hub, &dir, "const r = await tools.tool_search({query: 'add numbers', limit: 1}); text(r.tools[0].name); text(r.tools[0].description.includes('declare const tools'));").await;
        assert!(found.ends_with("Output:\nmcp__test__add\ntrue"), "{found}");
        let pixel = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNgYGD4DwABBAEAwS2OUAAAAABJRU5ErkJggg==";
        // Words and pictures in the order the script gave them; a mark
        // the script prints itself names none.
        let parts = shown(
            &hub,
            &dir,
            &format!(
                "text('before \\u{{E000}}0\\u{{E001}}'); image({{type: 'image', data: '{pixel}', mimeType: 'image/png'}}); text('between'); image('data:image/png;base64,{pixel}'); text('after');"
            ),
        )
        .await;
        let kinds: Vec<&str> = (parts.as_array().unwrap().iter())
            .map(|part| part["type"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["text", "image", "text", "image", "text"], "{parts}");
        assert!(
            parts[0]["text"]
                .as_str()
                .unwrap()
                .ends_with("Output:\nbefore 0"),
            "{parts}"
        );
        assert_eq!(
            parts[1],
            json!({"type": "image", "media_type": "image/png", "data": pixel})
        );
        assert_eq!(
            (parts[2]["text"].as_str(), parts[4]["text"].as_str()),
            (Some("between"), Some("after"))
        );
        let refused = ran(
            &hub,
            &dir,
            "image({type: 'image', data: 'PHN2Zz4=', mimeType: 'image/svg+xml'});",
        )
        .await;
        assert!(
            refused.contains("not a PNG, JPEG, GIF or WebP"),
            "{refused}"
        );
        let long = ran(
            &hub,
            &dir,
            "// @exec: {\"max_output_tokens\": 100}\ntext('a'.repeat(1000)); text('end');",
        )
        .await;
        assert!(
            long.contains("tokens truncated; the whole output is in ") && long.ends_with("end"),
            "{long}"
        );
        assert!(long.len() < 700, "{}", long.len());
        hub.stop().await;
    }

    #[test]
    fn a_mark_the_budget_cut_leaves_the_pictures_after_it() {
        let picture = |n: u8| Picture {
            media_type: "image/png",
            data: n.to_string(),
            bytes: 1,
        };
        let text = format!("a\n{OPEN}0\n…cut…\n{CLOSE}\nb\n{OPEN}1{CLOSE}\nc");
        let shown = parts(text, vec![picture(0), picture(1)]);
        assert_eq!(
            shown,
            json!([{"type": "text", "text": "a\n0\n…cut…\n\nb"},
                {"type": "image", "media_type": "image/png", "data": "1"},
                {"type": "text", "text": "c"}])
        );
    }

    #[test]
    fn blank_words_between_pictures_are_not_sent() {
        let picture = |n: u8| Picture {
            media_type: "image/png",
            data: n.to_string(),
            bytes: 1,
        };
        let text = format!(" \t\n{OPEN}0{CLOSE}\u{3000}\n{OPEN}1{CLOSE}\u{200b}");
        let shown = parts(text, vec![picture(0), picture(1)]);
        assert_eq!(
            shown,
            json!([{"type": "image", "media_type": "image/png", "data": "0"},
                {"type": "image", "media_type": "image/png", "data": "1"},
                {"type": "text", "text": "\u{200b}"}])
        );
    }

    #[test]
    fn a_large_picture_is_scaled_as_read_scales_one() {
        let png = |width, height| {
            let mut data = Vec::new();
            image::DynamicImage::new_rgb8(width, height)
                .write_to(
                    &mut std::io::Cursor::new(&mut data),
                    image::ImageFormat::Png,
                )
                .unwrap();
            data
        };
        let small = png(40, 30);
        assert_eq!(fitted(&small).unwrap(), ("image/png", small));
        let (media_type, data) = fitted(&png(3000, 2000)).unwrap();
        let scaled = image::load_from_memory(&data).unwrap();
        assert_eq!(
            (media_type, scaled.width(), scaled.height()),
            ("image/png", 1568, 1045)
        );
        assert!(fitted(b"<svg/>").is_err());
    }

    #[test]
    fn saved_outputs_are_kept_a_week() {
        let dir = scratch("kept").join("output");
        std::fs::create_dir_all(&dir).unwrap();
        let (old, new) = (dir.join("old.txt"), dir.join("new.txt"));
        for file in [&old, &new] {
            std::fs::write(file, "x").unwrap();
        }
        let week_ago = std::time::SystemTime::now() - KEPT - Duration::from_secs(60);
        (std::fs::File::options().write(true).open(&old).unwrap())
            .set_modified(week_ago)
            .unwrap();
        let mut output = Output::new(1, &Whole::Saved(dir.parent()));
        output.push(&"y".repeat(100));
        output.finish();
        let left: Vec<String> = (std::fs::read_dir(&dir).unwrap().flatten())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(!left.contains(&"old.txt".to_owned()), "{left:?}");
        assert!(
            left.contains(&"new.txt".to_owned()) && left.len() == 2,
            "{left:?}"
        );
    }

    #[tokio::test]
    async fn an_idle_server_stops_and_the_next_call_starts_it_again() {
        let dir = scratch("idle");
        let hub = hub(&dir).await;
        ran(&hub, &dir, "await tools.mcp__test__echo({text: 'a'});").await;
        let first = std::fs::read_to_string(dir.join("starts")).unwrap();
        let alive = |pid: &str| {
            agent_client::process::status(
                (std::process::Command::new("kill").args(["-0", pid.trim()]))
                    .stderr(std::process::Stdio::null()),
            )
            .unwrap()
            .success()
        };
        assert!(alive(&first));
        // Used within the idle time, it stays.
        hub.reap(Duration::from_secs(60)).await;
        assert!(alive(&first));
        hub.reap(Duration::ZERO).await;
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive(&first) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!alive(&first), "server {first} outlived its idle time");
        ran(&hub, &dir, "await tools.mcp__test__echo({text: 'b'});").await;
        let starts = std::fs::read_to_string(dir.join("starts")).unwrap();
        assert_eq!(starts.lines().count(), 2, "{starts}");
        hub.stop().await;
    }

    /// The test server, with `env`, given `start` seconds to start when
    /// said.
    fn test_server(env: &[(&str, &str)], start: Option<f64>) -> McpServer {
        McpServer {
            command: Some("python3".into()),
            args: vec![concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/mcp_server.py").into()],
            env: (env.iter())
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            startup_timeout_sec: start,
            enabled: true,
            ..McpServer::default()
        }
    }

    /// Whether `pid` runs: there, and not a zombie its parent has yet to
    /// reap.
    fn running(pid: &str) -> bool {
        let stat = agent_client::process::output(std::process::Command::new("ps").args([
            "-o",
            "stat=",
            "-p",
            pid.trim(),
        ]))
        .unwrap();
        let stat = String::from_utf8_lossy(&stat.stdout);
        !stat.trim().is_empty() && !stat.trim().starts_with('Z')
    }

    #[tokio::test]
    async fn a_server_that_did_not_start_is_not_waited_on_again_by_each_script() {
        let dir = scratch("never");
        let starts = dir.join("never-starts").display().to_string();
        let servers: crate::mcp::Servers = [
            ("test".to_owned(), test_server(&[], None)),
            (
                "never".to_owned(),
                test_server(
                    &[("MCP_START_MS", "60000"), ("MCP_STARTS", &starts)],
                    Some(1.0),
                ),
            ),
        ]
        .into();
        let echo = "const r = await tools.mcp__test__echo({text: 'hi'}); text(r.content[0].text);";
        let hub = Hub::new(Some(dir.join("mcp")));
        hub.configure(&servers).await;
        // The first script lists every server, and waits out the start of
        // the one that never answers.
        let started = Instant::now();
        let said = ran(&hub, &dir, echo).await;
        assert!(said.contains("Output:\nhi"), "{said}");
        assert!(started.elapsed() >= Duration::from_secs(1), "{said}");
        // Its failure is known from then on: no script waits on it again,
        // in this host or in a command of its own, as `sonny mcp exec` is,
        // and a call of it says why it is not there.
        let command = Hub::in_command(Some(dir.join("mcp")));
        command.configure(&servers).await;
        for hub in [&hub, &command] {
            let started = Instant::now();
            let said = ran(hub, &dir, echo).await;
            assert!(said.contains("Output:\nhi"), "{said}");
            assert!(started.elapsed() < Duration::from_millis(900), "{said}");
            let said = ran(hub, &dir, "await tools.mcp__never__echo({text: 'x'});").await;
            assert!(
                said.contains("never did not start: did not start in 1s"),
                "{said}"
            );
        }
        command.stop().await;
        let count = || std::fs::read_to_string(&starts).unwrap().lines().count();
        assert_eq!(count(), 1);
        // Listing it as `sonny mcp list` and `add` do starts it again.
        assert!(hub.tools("never").await.is_err());
        assert_eq!(count(), 2);
        hub.stop().await;
    }

    /// `sonny mcp exec`, ending, stops every server it started, all at
    /// once: one that ends when its stdin closes, one that hangs and is
    /// killed after its grace, and one whose start it gave up; none is
    /// left once its runtime is gone, as the command's process is.
    #[test]
    fn a_command_stops_the_servers_it_started_a_hung_one_killed() {
        let dir = scratch("hung");
        let starts = |name: &str| dir.join(format!("{name}-starts")).display().to_string();
        let (test, hung, never) = (starts("test"), starts("hung"), starts("never"));
        let servers: crate::mcp::Servers = [
            (
                "test".to_owned(),
                test_server(&[("MCP_STARTS", &test)], None),
            ),
            (
                "hung".to_owned(),
                test_server(&[("MCP_STARTS", &hung), ("MCP_HANG", "1")], None),
            ),
            (
                "never".to_owned(),
                test_server(
                    &[("MCP_STARTS", &never), ("MCP_START_MS", "60000")],
                    Some(0.5),
                ),
            ),
        ]
        .into();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let stopping = runtime.block_on(async {
            let hub = Hub::in_command(Some(dir.join("mcp")));
            hub.configure(&servers).await;
            let script = "await tools.mcp__test__echo({text: 'a'});
                await tools.mcp__hung__echo({text: 'b'}); text('both');";
            let said = ran(&hub, &dir, script).await;
            assert!(said.contains("Output:\nboth"), "{said}");
            let at = Instant::now();
            hub.stop().await;
            at.elapsed()
        });
        drop(runtime);
        // The servers had their grace together, not one after another.
        assert!(stopping < Duration::from_secs(3), "{stopping:?}");
        let deadline = Instant::now() + Duration::from_secs(1);
        for file in [&test, &hung, &never] {
            let pid = std::fs::read_to_string(file).unwrap();
            while running(&pid) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(!running(&pid), "{file}: {pid} still runs");
        }
    }

    /// Run `input` recording what it is given in the journal at `at`, or,
    /// with `again`, run it again from that journal, as a host that takes
    /// the call after another stopped does.
    async fn journaled(hub: &Hub, dir: &Path, input: &str, at: &Path, again: bool) -> String {
        let journal = match again {
            true => match Journal::claim(at) {
                Claim::Taken(journal) => *journal,
                _ => panic!("the journal is not taken"),
            },
            false => Journal::begin(at.to_owned()).unwrap(),
        };
        let whole = Whole::Saved(Some(dir));
        let said = run_keeping(
            hub,
            Some(dir),
            &whole,
            "shop.lead",
            input,
            Duration::from_secs(30),
            None,
            Some(journal),
        )
        .await
        .unwrap();
        said.as_str().unwrap().to_owned()
    }

    /// A journal's lines, those `keep` keeps written back.
    fn rewrite(at: &Path, keep: impl Fn(&Value) -> Option<Value>) {
        let text = std::fs::read_to_string(at).unwrap();
        let kept: Vec<String> = (text.lines())
            .filter_map(|line| keep(&serde_json::from_str(line).unwrap()))
            .map(|line| line.to_string() + "\n")
            .collect();
        std::fs::write(at, kept.concat()).unwrap();
    }

    /// What a script printed, past its head.
    fn printed(said: &str) -> &str {
        said.split_once("Output:\n").unwrap().1
    }

    #[tokio::test]
    async fn a_script_run_again_from_its_journal_sees_what_it_saw_and_calls_nothing_twice() {
        let dir = scratch("replay");
        let hub = hub(&dir).await;
        let at = journal::path(&dir.join("journals"), 7, "c1");
        let script = r#"text(Math.random());
const a = await tools.mcp__test__echo({text: "one " + Math.random()});
text(a.content[0].text);
const t = Date.now();
store("k", t);
const [b, c] = await Promise.all([tools.mcp__test__add({a: 1, b: 2}), tools.mcp__test__slow({ms: 20})]);
text(b.structuredContent.sum + " " + (load("k") === t) + " " + (Date.now() >= t));
text((await tools.tool_search({query: "echo"})).tools[0].name);"#;
        let first = journaled(&hub, &dir, script, &at, false).await;
        assert!(
            first.starts_with("Script completed") && first.contains("Calls: test 3"),
            "{first}"
        );
        // The host stopped once the script ended, before its answer was
        // handed in: the answer, as it was.
        assert_eq!(journaled(&hub, &dir, script, &at, true).await, first);
        // It stopped before the script ended, with every call answered:
        // the script runs again, its servers down, and says the same.
        rewrite(&at, |line| (line["t"] != "end").then(|| line.clone()));
        // A later script wrote the key since: running again does not
        // write it back.
        let kept_at = dir.join("store").join("shop.lead.json");
        keep(&kept_at, "k", "\"newer\"").unwrap();
        let down = Hub::new(Some(dir.join("none")));
        let again = journaled(&down, &dir, script, &at, true).await;
        assert_eq!(kept(&kept_at)["k"], "newer");
        // The person's alone, as the store is.
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&at), mode(at.parent().unwrap())), (0o600, 0o700));
        assert!(
            again.starts_with("Script completed") && again.contains("Calls: test 3"),
            "{again}"
        );
        assert_eq!(printed(&again), printed(&first));
        assert!(
            printed(&first).ends_with("3 true true\nmcp__test__echo"),
            "{first}"
        );
        hub.stop().await;
    }

    #[tokio::test]
    async fn a_call_running_when_the_host_stopped_is_not_run_again_and_the_script_goes_on() {
        let dir = scratch("replay-cut");
        let hub = hub(&dir).await;
        let at = journal::path(&dir.join("journals"), 7, "c1");
        let script = r#"const a = await tools.mcp__test__echo({text: "one"});
text(a.content[0].text);
try { await tools.mcp__test__slow({ms: 20}); text("slow ran"); } catch (e) { text(e.message); }
text((await tools.mcp__test__add({a: 2, b: 3})).structuredContent.sum);"#;
        let first = journaled(&hub, &dir, script, &at, false).await;
        assert!(printed(&first).ends_with("one\nslow ran\n5"), "{first}");
        // The host stopped while `slow` ran: its result and what came
        // after are not in the journal.
        rewrite(&at, |line| match line["t"].as_str() {
            Some("end") => None,
            Some("result") if line["n"] != 1 => None,
            Some("call") if line["n"] == 3 => None,
            _ => Some(line.clone()),
        });
        let again = journaled(&hub, &dir, script, &at, true).await;
        assert!(again.starts_with("Script completed"), "{again}");
        assert!(
            printed(&again).ends_with(
                "one\ntools.mcp__test__slow was cut off when Sonny's tool host restarted: it may \
                 have done its work, and was not run again\n5"
            ),
            "{again}"
        );
        // Run a third time, the journal has the cut-off and the live call.
        rewrite(&at, |line| (line["t"] != "end").then(|| line.clone()));
        let down = Hub::new(Some(dir.join("none")));
        let third = journaled(&down, &dir, script, &at, true).await;
        assert_eq!(printed(&third), printed(&again));
        hub.stop().await;
    }

    #[tokio::test]
    async fn a_script_that_takes_another_path_when_run_again_stops_there() {
        let dir = scratch("replay-diverged");
        let hub = hub(&dir).await;
        let at = journal::path(&dir.join("journals"), 7, "c1");
        let script = r#"text((await tools.mcp__test__echo({text: "one"})).content[0].text);
text((await tools.mcp__test__echo({text: "two"})).content[0].text);"#;
        journaled(&hub, &dir, script, &at, false).await;
        // The first call, as recorded, had other arguments.
        rewrite(&at, |line| match line["t"].as_str() {
            Some("end") => None,
            Some("call") if line["n"] == 1 => {
                let mut line = line.clone();
                line["args"] = json!("another");
                Some(line)
            }
            _ => Some(line.clone()),
        });
        let again = journaled(&hub, &dir, script, &at, true).await;
        assert!(
            again.starts_with(
                "Script terminated: it ran again after Sonny's tool host restarted, took another \
                 path at tools.mcp__test__echo"
            ),
            "{again}"
        );
        hub.stop().await;
    }

    #[tokio::test]
    async fn timers_fire_in_order_as_codex_s_do_and_never_keep_a_script_alive() {
        let dir = scratch("timers");
        let hub = hub(&dir).await;
        // Codex's: Date.now() sees the delay waited; a cleared timer never
        // fires, and one still pending when the script ends is dropped.
        let said = ran(
            &hub,
            &dir,
            r#"const start = Date.now();
await new Promise((resolve) => setTimeout(resolve, 100));
text(Date.now() - start >= 100);
clearTimeout(setTimeout(() => text("cancelled"), 10));
await new Promise((resolve) => setTimeout(resolve, 30));
text("done");
setTimeout(() => text("late"), 3_600_000);"#,
        )
        .await;
        assert!(
            said.starts_with("Script completed") && said.ends_with("Output:\ntrue\ndone"),
            "{said}"
        );
        // Ids count from 1; a delay that is no positive finite number is
        // 0; equal delays fire in the order set, a shorter one first; a
        // callback may call tools; clearTimeout takes anything.
        let order = ran(
            &hub,
            &dir,
            r#"const ids = [
  setTimeout(() => text("b"), 20),
  setTimeout(() => text("a")),
  setTimeout(() => text("a2"), -5),
  setTimeout(() => text("a3"), NaN),
  setTimeout(() => text("a4"), Infinity),
  setTimeout(async () => text((await tools.mcp__test__echo({text: "c"})).content[0].text), 20.9),
];
text(ids.join(","));
for (const id of [undefined, null, 99, -1, NaN, "x"]) text(String(clearTimeout(id)));
clearTimeout();
clearTimeout(String(ids[0] + 0.5));
await new Promise((resolve) => setTimeout(resolve, 500));"#,
        )
        .await;
        assert!(
            order.ends_with(
                "Output:\n1,2,3,4,5,6\nundefined\nundefined\nundefined\nundefined\nundefined\nundefined\na\na2\na3\na4\nc"
            ),
            "{order}"
        );
        let refused = ran(&hub, &dir, "setTimeout('text(1)', 0);").await;
        assert!(
            refused.contains("Script error:\nTypeError: setTimeout expects a function callback"),
            "{refused}"
        );
        // An error in a callback ends the script, as one in its body does;
        // exit() in one ends it as done.
        let thrown = ran(
            &hub,
            &dir,
            r#"setTimeout(() => { throw new Error("in a timer"); }, 0);
await new Promise((resolve) => setTimeout(resolve, 50)); text("after");"#,
        )
        .await;
        assert!(
            thrown.starts_with("Script failed") && thrown.contains("Error: in a timer"),
            "{thrown}"
        );
        let exited = ran(
            &hub,
            &dir,
            "setTimeout(() => { text(1); exit(); }, 0); await new Promise(() => {});",
        )
        .await;
        assert!(
            exited.starts_with("Script completed") && exited.ends_with("Output:\n1"),
            "{exited}"
        );
        // Awaiting a timer spends none of the script's time, as awaiting a
        // tool does not.
        let waited = ran(
            &hub,
            &dir,
            "// @exec: {\"timeout_ms\": 200}\nawait new Promise((r) => setTimeout(r, 600)); text('waited');",
        )
        .await;
        assert!(
            waited.starts_with("Script completed") && waited.ends_with("Output:\nwaited"),
            "{waited}"
        );
        hub.stop().await;
    }

    #[tokio::test]
    async fn a_timer_run_again_fires_at_once_if_it_had_and_waits_only_what_is_left_if_not() {
        let dir = scratch("replay-timers");
        let hub = hub(&dir).await;
        let at = journal::path(&dir.join("journals"), 7, "c1");
        let script = r#"const start = Date.now();
await new Promise((resolve) => setTimeout(resolve, 1000));
text((await tools.mcp__test__echo({text: "after " + (Date.now() - start >= 1000)})).content[0].text);
setTimeout(() => text("never"), 3_600_000);"#;
        let first = journaled(&hub, &dir, script, &at, false).await;
        assert!(printed(&first).ends_with("after true"), "{first}");
        // The host stopped after the timer fired: it fires at once, as
        // it did, its servers down.
        rewrite(&at, |line| (line["t"] != "end").then(|| line.clone()));
        let down = Hub::new(Some(dir.join("none")));
        let began = Instant::now();
        let again = journaled(&down, &dir, script, &at, true).await;
        assert!(
            began.elapsed() < Duration::from_millis(900),
            "{:?}",
            began.elapsed()
        );
        assert_eq!(printed(&again), printed(&first));
        // It stopped before the timer fired, with 200 ms of it left: the
        // script waits those, not the whole second.
        let left = now_ms() + 200;
        rewrite(&at, |line| match line["t"].as_str() {
            Some("end" | "fired" | "result") => None,
            Some("call") if line["n"] == 1 => None,
            Some("timer") if line["id"] == 2 => None,
            Some("timer") if line["id"] == 1 => {
                let mut line = line.clone();
                line["due_ms"] = json!(left);
                Some(line)
            }
            _ => Some(line.clone()),
        });
        let began = Instant::now();
        let waited = journaled(&hub, &dir, script, &at, true).await;
        let took = began.elapsed();
        assert!(
            now_ms() >= left && took < Duration::from_millis(900),
            "{took:?}"
        );
        assert_eq!(printed(&waited), printed(&first));
        // A timer set with another delay than the first time is another
        // path.
        rewrite(&at, |line| match line["t"].as_str() {
            Some("end") => None,
            Some("timer") if line["id"] == 1 => {
                let mut line = line.clone();
                line["delay"] = json!(5);
                Some(line)
            }
            _ => Some(line.clone()),
        });
        let diverged = journaled(&hub, &dir, script, &at, true).await;
        assert!(
            diverged.contains("took another path at setTimeout"),
            "{diverged}"
        );
        hub.stop().await;
    }

    /// The log server keeps each page's cursor in the session that was
    /// given it, as MCP lets a server keep state per session; started on
    /// a free port, which it prints.
    fn log_server(dir: &Path) -> (std::process::Child, McpServer) {
        use std::io::BufRead;
        let mut child = agent_client::process::spawn(
            std::process::Command::new("python3")
                .arg(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../tests/mcp_http_server.py"
                ))
                .env("MCP_SESSIONS", dir.join("sessions"))
                .stdout(std::process::Stdio::piped()),
        )
        .unwrap();
        let mut port = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut port)
            .unwrap();
        let server = McpServer {
            url: Some(format!("http://127.0.0.1:{}/mcp", port.trim())),
            enabled: true,
            ..McpServer::default()
        };
        (child, server)
    }

    #[tokio::test]
    async fn a_script_pages_a_server_s_cursors_on_one_session_and_so_does_the_next() {
        let dir = scratch("one-session");
        let (mut child, server) = log_server(&dir);
        let hub = Hub::new(Some(dir.join("mcp")));
        hub.configure(&[("log".to_owned(), server)].into()).await;
        let paging = r#"let cursor, pages = [];
do {
  const r = await tools.mcp__log__page(cursor ? {cursor} : {});
  if (r.isError) { text(r.content[0].text); break; }
  pages.push(r.structuredContent.page);
  cursor = r.structuredContent.cursor;
} while (cursor);
text(pages.join(","));"#;
        for _ in 0..2 {
            let said = ran(&hub, &dir, paging).await;
            assert!(said.ends_with("Output:\n1,2,3,4,5"), "{said}");
        }
        // Two scripts at once page too, each its own cursors, on the one
        // session both share.
        let (one, two) = tokio::join!(ran(&hub, &dir, paging), ran(&hub, &dir, paging));
        assert!(one.ends_with("Output:\n1,2,3,4,5"), "{one}");
        assert!(two.ends_with("Output:\n1,2,3,4,5"), "{two}");
        let sessions = std::fs::read_to_string(dir.join("sessions")).unwrap();
        assert_eq!(sessions.lines().count(), 1, "{sessions}");
        hub.stop().await;
        let _ = child.kill();
    }

    #[cfg(target_os = "linux")]
    fn process_threads() -> Option<usize> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        status.lines().find_map(|line| {
            line.strip_prefix("Threads:")
                .and_then(|rest| rest.trim().parse().ok())
        })
    }

    /// Held by the tests that keep the pool's workers busy, so they don't
    /// slow each other's timed scripts.
    static POOL_HEAVY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// `n` scripts that keep a worker each busy until aborted.
    fn spinners(hub: &Hub, dir: &Path, n: usize) -> Vec<tokio::task::JoinHandle<String>> {
        (0..n)
            .map(|_| {
                let (hub, dir) = (hub.clone(), dir.to_owned());
                tokio::spawn(async move {
                    ran(
                        &hub,
                        &dir,
                        "// @exec: {\"timeout_ms\": 5000}\nwhile (true) {}",
                    )
                    .await
                })
            })
            .collect()
    }

    #[tokio::test]
    async fn a_waiting_script_resumes_on_any_free_worker() {
        let _heavy = POOL_HEAVY.lock().await;
        let dir = scratch("pool-resume");
        let hub = Hub::new(Some(dir.join("mcp")));
        let (client, _steps) = gate(&dir, Duration::ZERO, None).await;
        let parked = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(tokio::sync::Notify::new());
        let (parked_cb, release_cb) = (Arc::clone(&parked), Arc::clone(&release));
        let own = Own {
            digest: Some("pool-resume".into()),
            tools: vec![json!({
                "name": "park",
                "description": "Wait until released.",
                "parameters": {"type": "object", "properties": {}},
                "answered_by": crate::served::TAG,
                "steps": true,
            })]
            .into(),
            held: Vec::new().into(),
            run: Arc::new(move |_call: Value| {
                let (parked, release) = (Arc::clone(&parked_cb), Arc::clone(&release_cb));
                Box::pin(async move {
                    let wait = release.notified();
                    tokio::pin!(wait);
                    wait.as_mut().enable();
                    parked.fetch_add(1, Ordering::AcqRel);
                    wait.await;
                    Ok(Value::String("resumed".into()))
                })
            }),
        };
        let steps = Steps::new(client, "shop.lead".into(), 1, "a".into()).with_own(own);
        let waiting = {
            let (hub, dir) = (hub.clone(), dir.clone());
            tokio::spawn(async move {
                let script = "text(await tools.park({}));";
                run(
                    &hub,
                    Some(&dir),
                    "shop.lead",
                    script,
                    Duration::from_secs(30),
                    Some(steps),
                )
                .await
            })
        };
        while parked.load(Ordering::Acquire) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Every worker but one spins, most likely the one the script ran on.
        let spinning = spinners(&hub, &dir, JS_POOL.workers - 1);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let released = Instant::now();
        release.notify_waiters();
        let said = waiting.await.unwrap().unwrap();
        let said = said.as_str().unwrap();
        assert!(said.ends_with("Output:\nresumed"), "{said}");
        assert!(
            released.elapsed() < Duration::from_secs(2),
            "{:?}",
            released.elapsed()
        );
        for spinner in spinning {
            spinner.abort();
        }
        hub.stop().await;
    }

    #[tokio::test]
    async fn a_script_its_command_stopped_reading_holds_up_no_other() {
        let _heavy = POOL_HEAVY.lock().await;
        let dir = scratch("pool-blocked-output");
        let hub = Hub::new(Some(dir.join("mcp")));
        // As many scripts as workers, each blocked on a command that reads
        // none of its lines past the first.
        let mut unread = Vec::new();
        let mut blocked = Vec::new();
        for _ in 0..JS_POOL.workers {
            let (lines, said) = std::sync::mpsc::sync_channel::<String>(1);
            unread.push(said);
            let (hub, dir) = (hub.clone(), dir.clone());
            blocked.push(tokio::spawn(async move {
                let whole = Whole::Streamed(lines);
                let script = "for (let i = 0; i < 3; i++) text('line');";
                run_keeping(
                    &hub,
                    Some(&dir),
                    &whole,
                    "shop.lead",
                    script,
                    Duration::from_secs(30),
                    None,
                    None,
                )
                .await
            }));
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(blocked.iter().all(|script| !script.is_finished()));
        let said = tokio::time::timeout(
            Duration::from_secs(2),
            ran(&hub, &dir, "text('meanwhile');"),
        )
        .await
        .expect("held up behind scripts whose commands stopped reading");
        assert!(said.ends_with("Output:\nmeanwhile"), "{said}");
        // Read on: each ends, keeping every line, in order.
        for said in &unread {
            for _ in 0..3 {
                assert_eq!(said.recv_timeout(Duration::from_secs(5)).unwrap(), "line");
            }
        }
        for script in blocked {
            script.await.unwrap().unwrap();
        }
        hub.stop().await;
    }

    #[test]
    fn a_script_out_of_time_while_its_command_reads_slowly_leaves_the_host_running() {
        // As the tool host serves `sonny mcp exec`: one thread runs the
        // script's answer and hands its lines on to the command.
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let host = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let said = host.block_on(async {
                let _heavy = POOL_HEAVY.lock().await;
                let dir = scratch("pool-slow-reader");
                let hub = Hub::new(Some(dir.join("mcp")));
                let (lines, said) = std::sync::mpsc::sync_channel::<String>(1);
                let (sender, mut taken) = tokio::sync::mpsc::channel::<String>(1);
                std::thread::spawn(move || {
                    while let Ok(line) = said.recv() {
                        if sender.blocking_send(line).is_err() {
                            break;
                        }
                    }
                });
                let whole = Whole::Streamed(lines);
                let ran = run_keeping(
                    &hub,
                    Some(&dir),
                    &whole,
                    "shop.lead",
                    "for (;;) text('line');",
                    Duration::from_millis(300),
                    None,
                    None,
                );
                // The command reads nothing until well past the call's time.
                let read = async {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    while taken.recv().await.is_some() {}
                    std::future::pending::<()>().await;
                };
                let said = tokio::select! {
                    said = ran => said,
                    () = read => unreachable!(),
                };
                hub.stop().await;
                said
            });
            let _ = done.send(said);
        });
        let said = (finished.recv_timeout(Duration::from_secs(10)))
            .expect("the host's thread stopped")
            .unwrap();
        let said = said.as_str().unwrap();
        assert!(
            said.starts_with("Script terminated: it ran out of time"),
            "{said}"
        );
    }

    #[tokio::test]
    async fn a_script_waiting_for_a_worker_ends_at_its_call_time() {
        let _heavy = POOL_HEAVY.lock().await;
        let dir = scratch("pool-deadline");
        let hub = Hub::new(Some(dir.join("mcp")));
        let spinning = spinners(&hub, &dir, JS_POOL.workers);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let began = Instant::now();
        let said = run(
            &hub,
            Some(&dir),
            "shop.lead",
            "text('late');",
            Duration::from_millis(300),
            None,
        )
        .await
        .unwrap();
        let said = said.as_str().unwrap().to_owned();
        let waited = began.elapsed();
        for spinner in spinning {
            spinner.abort();
        }
        assert!(
            said.starts_with("Script terminated: it ran out of time"),
            "{said}"
        );
        assert!(waited < Duration::from_secs(2), "{waited:?}");
        hub.stop().await;
    }

    #[tokio::test]
    async fn five_hundred_concurrent_yielded_scripts_share_fixed_worker_pool_and_clean_up() {
        let _heavy = POOL_HEAVY.lock().await;
        let dir = scratch("pool-500");
        let hub = Hub::new(Some(dir.join("mcp")));
        let (client, _steps) = gate(&dir, Duration::ZERO, None).await;
        let parked = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(tokio::sync::Notify::new());
        let (parked_cb, release_cb) = (Arc::clone(&parked), Arc::clone(&release));
        let park_tool = json!({
            "name": "park",
            "description": "Wait until released.",
            "parameters": {"type": "object", "properties": {"id": {"type": "number"}}},
            "answered_by": crate::served::TAG,
            "steps": true,
        });
        let own = Own {
            digest: Some("pool-500".into()),
            tools: vec![park_tool].into(),
            held: Vec::new().into(),
            run: Arc::new(move |call: Value| {
                let (parked, release) = (Arc::clone(&parked_cb), Arc::clone(&release_cb));
                Box::pin(async move {
                    let wait = release.notified();
                    tokio::pin!(wait);
                    wait.as_mut().enable();
                    parked.fetch_add(1, Ordering::AcqRel);
                    wait.await;
                    Ok(Value::String(format!(
                        "ok-{}",
                        call["arguments"]["id"].as_u64().unwrap_or(0)
                    )))
                })
            }),
        };

        // Warm the pool once so we measure steady-state thread delta.
        let warmup = ran(&hub, &dir, "text('warm');").await;
        assert!(warmup.ends_with("Output:\nwarm"), "{warmup}");
        assert!(
            (2..=8).contains(&JS_POOL.workers),
            "workers={}",
            JS_POOL.workers
        );
        #[cfg(target_os = "linux")]
        let threads_before = process_threads().unwrap();

        const N: usize = 512;
        let mut running = Vec::with_capacity(N);
        for i in 0..N {
            let hub = hub.clone();
            let dir = dir.clone();
            let steps = Steps::new(client.clone(), "shop.lead".into(), 1, format!("p{i}"))
                .with_own(own.clone());
            let script = format!("yield_control();\ntext(await tools.park({{id: {i}}}));");
            running.push(tokio::spawn(async move {
                run(
                    &hub,
                    Some(&dir),
                    "shop.lead",
                    &script,
                    Duration::from_secs(30),
                    Some(steps),
                )
                .await
            }));
        }

        // Also run 8 scripts that time out and 8 scripts that are cancelled mid-wait.
        let mut timed_out = Vec::new();
        for _ in 0..8 {
            let (hub, dir) = (hub.clone(), dir.clone());
            timed_out.push(tokio::spawn(async move {
                ran(
                    &hub,
                    &dir,
                    "// @exec: {\"timeout_ms\": 150}\nawait new Promise(() => {});",
                )
                .await
            }));
        }
        let mut cancelled = Vec::new();
        for _ in 0..8 {
            let (hub, dir) = (hub.clone(), dir.clone());
            cancelled.push(tokio::spawn(async move {
                let _ = ran(&hub, &dir, "await new Promise(() => {});").await;
            }));
        }

        let deadline = Instant::now() + Duration::from_secs(20);
        while parked.load(Ordering::Acquire) < N {
            assert!(
                Instant::now() < deadline,
                "only {}/{} parked",
                parked.load(Ordering::Acquire),
                N
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // All 512 scripts are concurrently live/suspended on the fixed worker pool.
        assert!(
            JS_POOL.live_cells() >= N,
            "live_cells={}",
            JS_POOL.live_cells()
        );
        #[cfg(target_os = "linux")]
        {
            let threads_now = process_threads().unwrap();
            assert!(
                threads_now.saturating_sub(threads_before) < 64,
                "threads grew from {threads_before} to {threads_now} for {N} concurrent scripts"
            );
        }

        // Cancel the 8 suspended tasks and wait for the 8 timed-out tasks.
        for handle in &cancelled {
            handle.abort();
        }
        for handle in cancelled {
            let _ = handle.await;
        }
        for handle in timed_out {
            let said = handle.await.unwrap();
            assert!(
                said.starts_with("Script terminated: it ran out of time"),
                "{said}"
            );
        }

        // Release all 512 parked scripts and confirm every one finishes cleanly.
        release.notify_waiters();
        for (i, handle) in running.into_iter().enumerate() {
            let said = handle.await.unwrap().unwrap();
            let said = said.as_str().unwrap();
            assert!(
                said.starts_with("Script completed") && said.ends_with(&format!("Output:\nok-{i}")),
                "script {i}: {said}"
            );
        }

        // Fire-and-forget Work::Drop from aborted tasks drains promptly.
        let cleanup_deadline = Instant::now() + Duration::from_secs(5);
        while JS_POOL.live_cells() >= 16 && Instant::now() < cleanup_deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            JS_POOL.live_cells() < 16,
            "cells leaked: {}",
            JS_POOL.live_cells()
        );
        hub.stop().await;
    }

    #[tokio::test]
    async fn infinite_loop_script_hits_timeout_without_hanging_other_scripts() {
        let _heavy = POOL_HEAVY.lock().await;
        let dir = scratch("pool-spin");
        let hub = Hub::new(Some(dir.join("mcp")));
        // Warm the pool first.
        assert!(
            ran(&hub, &dir, "text('ready');")
                .await
                .ends_with("Output:\nready")
        );

        let (hub_spin, dir_spin) = (hub.clone(), dir.clone());
        let spinner = tokio::spawn(async move {
            ran(
                &hub_spin,
                &dir_spin,
                "// @exec: {\"timeout_ms\": 400}\nwhile (true) {}",
            )
            .await
        });

        // Give the spinning script a moment to occupy its shard.
        tokio::time::sleep(Duration::from_millis(30)).await;

        // While the spinning script is still running, other scripts route to
        // idle shard(s) and finish well before the spinner's timeout.
        let fast_start = Instant::now();
        let mut fast = tokio::task::JoinSet::new();
        for i in 0..16 {
            let (hub, dir) = (hub.clone(), dir.clone());
            fast.spawn(async move { ran(&hub, &dir, &format!("text('fast-{i}');")).await });
        }
        let fast_results = fast.join_all().await;
        let fast_elapsed = fast_start.elapsed();
        assert!(
            fast_elapsed < Duration::from_millis(350),
            "fast scripts waited behind spinner: {fast_elapsed:?}"
        );
        for said in fast_results {
            assert!(said.starts_with("Script completed"), "{said}");
        }

        let spun = spinner.await.unwrap();
        assert!(
            spun.starts_with("Script terminated: it ran out of time"),
            "{spun}"
        );
        hub.stop().await;
    }
}
