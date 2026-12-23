//! Registered tools share an execution budget; no per-bot worker or shell exists.
//! Tools run with the caller's OS permissions inside the bot workspace path,
//! confined by the bot's sandbox when it has one (see `sandbox`).
use crate::{
    Error, Result,
    codec::{Family, ToolSchema},
    fail, fail_with,
    sandbox::{Daemon, Policy},
    store::Retained,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use serde_json::value::RawValue;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::{Semaphore, watch},
};

mod fetch;
mod files;
mod patch;
mod picture;
mod schema;
#[cfg(unix)]
mod terminal;
pub use patch::Patch;
/// The daemon's tools a script may run as daemon steps (`run_step`): every
/// one but those [`Tool::direct_only`] keeps for the model's own calls.
pub const STEP_TOOLS: [&str; 16] = [
    "shell",
    "echo",
    "read",
    "write",
    "edit",
    "apply_patch",
    "web_fetch",
    "write_stdin",
    "send_message",
    "list_agents",
    "pause_agents",
    "spawn_agent",
    "close_agent",
    "interrupt_agent",
    "history",
    "wait",
];
/// The step tools a bot's `steps_only` entry `"*"` stands for: its shell
/// and file tools, which code mode keeps for scripts. Its agent tools,
/// steps too, stay shown as direct calls, as Codex's multi-agent tools
/// stay direct when its code mode reaches them
/// (`multi_agent_tools_in_code_mode`).
pub const STAR_TOOLS: [&str; 8] = [
    "shell",
    "echo",
    "read",
    "write",
    "edit",
    "apply_patch",
    "web_fetch",
    "write_stdin",
];
#[cfg(unix)]
pub use terminal::POLL_YIELD_MS;

/// Rows of the audit trail one history call reads.
const AUDIT_ROWS: usize = 50;
/// Model-facing text per tool result stream.
pub const PREVIEW_BYTES: usize = 64 * 1024;
/// The most a history tool page holds; it shrinks to fit context.
pub const HISTORY_PAGE_BYTES: usize = 64 * 1024;
/// Retained output per stream. Past this a stream keeps its first and last
/// `KEPT_END` bytes and the command runs on.
pub const ARTIFACT_BYTES: usize = 1024 * 1024;
/// Each end kept of a stream past `ARTIFACT_BYTES`, leaving room for the
/// marker that counts the dropped middle.
const KEPT_END: usize = (ARTIFACT_BYTES - 256) / 2;
/// The most of one stream a file in a bot's outputs folder holds, written
/// as the command runs: a sanity bound on one that writes without end.
pub const SPILL_BYTES: u64 = 1 << 30;
/// A foreground command's timeout_ms when its call names none.
const DEFAULT_SHELL_TIMEOUT_MS: u64 = 120_000;
/// The longest a foreground command holds its turn, whatever its
/// timeout_ms, before it moves to the background and keeps running, as
/// Codex's unified exec yields one within 30 s: a message for the turn
/// waits no longer behind it. No clock kills a command its call did not
/// bound.
pub const MAX_FOREGROUND_MS: u64 = MAX_YIELD_MS;
const MAX_WAIT_TIMEOUT_MS: u64 = 86_400_000;
/// A command, foreground or background, may be bounded for as long as a
/// `wait` on it may last.
const MAX_SHELL_TIMEOUT_MS: u64 = MAX_WAIT_TIMEOUT_MS;
/// Simultaneously running child processes, foreground or background.
pub const DEFAULT_PROCESS_BUDGET: usize = 64;
/// The background commands of an agent's that a prune spares at most:
/// those it started or waited on most recently, as Codex spares 8 of a
/// session's 64; under a bound of 8, the bound, so one agent past a small
/// bound is pruned rather than refused, while one waiting for a slot
/// behind another's is not ([`Registry::own`]).
const PRUNE_SPARES: usize = 8;
/// Processes that outlive their call, terminals and detached commands,
/// running at once daemon-wide unless configured: four per logical CPU,
/// which keeps their descriptors well inside a default 256-descriptor
/// limit on a laptop.
pub fn default_lasting() -> usize {
    4 * std::thread::available_parallelism().map_or(4, |n| n.get())
}
/// How long a terminal's start waits for output by default, and how long
/// it or a write waits at most.
const START_YIELD_MS: u64 = 1_000;
const MAX_YIELD_MS: u64 = 30_000;

/// Why `name`, one of the daemon's tools, runs only as a direct call and
/// never as a step of a script; `None` for a step or a name that is none.
pub fn direct_only(name: &str) -> Option<&'static str> {
    Tool::parse(name).and_then(Tool::direct_only)
}

/// Whether `name` is one of the daemon's own tools.
pub fn is_daemon_tool(name: &str) -> bool {
    Tool::parse(name).is_some()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tool {
    Echo,
    Shell,
    Read,
    Write,
    Edit,
    ApplyPatch,
    Wait,
    History,
    WebSearch,
    WebFetch,
    WriteStdin,
    SendMessage,
    ListAgents,
    PauseAgents,
    SpawnAgent,
    CloseAgent,
    InterruptAgent,
}
impl Tool {
    /// Why the tool is a direct call only and never a step of a script:
    /// only one its provider runs inside the model call, which no script
    /// can reach. Every other tool is a step, the agent tools, `history`
    /// and `wait` too (protocol 112): a script reaches all a direct call
    /// does.
    fn direct_only(self) -> Option<&'static str> {
        match self {
            Tool::WebSearch => Some("hosted: its provider runs it inside the model call"),
            Tool::SendMessage
            | Tool::ListAgents
            | Tool::PauseAgents
            | Tool::SpawnAgent
            | Tool::CloseAgent
            | Tool::InterruptAgent
            | Tool::History
            | Tool::Wait
            | Tool::Echo
            | Tool::Shell
            | Tool::Read
            | Tool::Write
            | Tool::Edit
            | Tool::ApplyPatch
            | Tool::WebFetch
            | Tool::WriteStdin => None,
        }
    }
    fn parse(name: &str) -> Option<Tool> {
        Some(match name {
            "echo" => Tool::Echo,
            "shell" => Tool::Shell,
            "read" => Tool::Read,
            "write" => Tool::Write,
            "edit" => Tool::Edit,
            "apply_patch" => Tool::ApplyPatch,
            "wait" => Tool::Wait,
            "history" => Tool::History,
            "web_search" => Tool::WebSearch,
            "web_fetch" => Tool::WebFetch,
            "write_stdin" => Tool::WriteStdin,
            "send_message" => Tool::SendMessage,
            "list_agents" => Tool::ListAgents,
            "pause_agents" => Tool::PauseAgents,
            "spawn_agent" => Tool::SpawnAgent,
            "close_agent" => Tool::CloseAgent,
            "interrupt_agent" => Tool::InterruptAgent,
            _ => return None,
        })
    }
    fn name(self) -> &'static str {
        match self {
            Tool::Echo => "echo",
            Tool::Shell => "shell",
            Tool::Read => "read",
            Tool::Write => "write",
            Tool::Edit => "edit",
            Tool::ApplyPatch => "apply_patch",
            Tool::Wait => "wait",
            Tool::History => "history",
            Tool::WebSearch => "web_search",
            Tool::WebFetch => "web_fetch",
            Tool::WriteStdin => "write_stdin",
            Tool::SendMessage => "send_message",
            Tool::ListAgents => "list_agents",
            Tool::PauseAgents => "pause_agents",
            Tool::SpawnAgent => "spawn_agent",
            Tool::CloseAgent => "close_agent",
            Tool::InterruptAgent => "interrupt_agent",
        }
    }
    fn schema(self) -> ToolSchema {
        let (description, parameters) = match self {
            Tool::Echo => (
                "Return the supplied text unchanged.",
                json!({"type":"object",
                "properties":{"text":{"type":"string"}},"required":["text"],"additionalProperties":false}),
            ),
            Tool::Shell => (
                "Run a noninteractive bash command (sh where bash is not installed) in the workspace, or in workdir when given (relative to the workspace unless absolute). stdout and stderr are returned separately; each is truncated to a head and tail beyond 64 KiB, and retained whole in a file the result names under files, up to 1 GiB, or, where there is no such file, up to 1 MiB: past that, its first and last 512 KiB. The command keeps running. Past timeout_ms (default and at most 30 s) a command moves to the background and keeps running: the result is its proc handle, yielded=true and its last lines. With background=true only timeout_ms ends it, killed with timed_out. Every result reports wall_time_ms. Commands run with no terminal: TERM=dumb, NO_COLOR=1, and cat as the pager; AI_AGENT=agent tells tools an agent runs them. When the command returns, every process it started is killed, so `cmd &` does not outlive it. With background=true the command is started and a proc handle is returned immediately; collect its result later with wait. If no wait collects it, its end comes as a message once no turn of yours runs: {\"finished\":{\"proc:N\":{how it ended}}}; wait on the handle reads the output. A message that arrives while a command runs is taken once it ends or yields. A background command runs until it exits, its timeout_ms passes, kill=true on its handle stops it, or the daemon stops; once the daemon's background commands fill its process bound, starting one more kills a command of the agent holding the most: the one it started or waited on least recently, never one of its 8 most recent (a smaller bound's number). With detach=true it starts in its own session and returns a proc handle and pid at once; it outlives the turn and the daemon until it exits, a pause or kill=true, its output discarded unless redirected, its end told as a background command's. With tty=true it runs in a terminal, for a REPL or a program that prompts: the result is what it wrote within yield_time_ms (default 1000) and, while it runs, a proc handle for write_stdin.",
                json!({"type":"object","properties":{"command":{"type":"string"},
                "workdir":{"type":"string"},
                "timeout_ms":{"type":"integer","minimum":1,"maximum":MAX_SHELL_TIMEOUT_MS},
                "background":{"type":"boolean"},"detach":{"type":"boolean"},"tty":{"type":"boolean"},
                "yield_time_ms":{"type":"integer","minimum":0,"maximum":MAX_YIELD_MS}},
                "required":["command"],"additionalProperties":false}),
            ),
            Tool::Read => (
                "Read UTF-8 text with line numbers, or see a picture: a PNG, JPEG, GIF or WebP file comes back as the image itself, scaled down when large (any other binary file is refused, naming its kind). A file by path (relative to the workspace unless absolute), or a retained tool output by artifact reference: 'TURN/CALL_ID/STREAM' as listed in a truncated result's artifacts, or 'result/NODE' as an elided result names it, whose lines longer than 4 KiB are split into numbered pieces. Use offset (1-based line) and limit (lines, default 500) to page.",
                json!({"type":"object","properties":{"path":{"type":"string"},"artifact":{"type":"string"},
                "offset":{"type":"integer","minimum":1},"limit":{"type":"integer","minimum":1,"maximum":5000}},
                "additionalProperties":false}),
            ),
            Tool::Write => (
                "Create or overwrite a file with the given content, creating parent directories.",
                json!({"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},
                "required":["path","content"],"additionalProperties":false}),
            ),
            Tool::Edit => (
                "Replace an exact string in a file. old must occur exactly once unless replace_all is true. Include enough surrounding text to make old unique.",
                json!({"type":"object","properties":{"path":{"type":"string"},"old":{"type":"string"},
                "new":{"type":"string"},"replace_all":{"type":"boolean"}},
                "required":["path","old","new"],"additionalProperties":false}),
            ),
            Tool::ApplyPatch => (
                "Edit files with a patch: add, update, move and delete any number of files in one call. The patch is checked against every file first, so one that does not apply changes nothing. Format: `*** Begin Patch`, then for each file `*** Add File: PATH` followed by its lines each starting with +, or `*** Delete File: PATH`, or `*** Update File: PATH` with an optional `*** Move to: NEW_PATH` and chunks of lines starting with a space (kept), - (removed) or + (added); an `@@ LINE` before a chunk names a line above it, such as a function's, to place it, and `*** End of File` after a chunk anchors it at the end. Show about three kept lines around each change. Finish with `*** End Patch`. Paths are relative to the workspace unless absolute.",
                json!({"type":"object","properties":{"input":{"type":"string","description":"The whole patch, from *** Begin Patch to *** End Patch."}},
                "required":["input"],"additionalProperties":false}),
            ),
            Tool::History => (
                "Read a conversation turn: one of yours the context left out (numbered from 1; see the context note), or with bot, another agent's, as it stands, including one still running. With bot and no turn, lists that agent's newest turns, newest first: each one's number, handle, status and prompt. Or give handle alone, a message's number as run, wait and the listing give it (BOT/N), to read the turn that took that message in. Returns provider items as JSONL, omitting only encrypted_content from reasoning items; summaries remain. Pages contain at most 64 KiB and may shrink to fit context. Start at offset 0; use next_offset until done. Offsets count UTF-8 bytes of the filtered view. Pages may split records; concatenate text before decoding. With query instead of turn, searches your earlier turns (or with bot, that agent's) for that literal text, ignoring ASCII case, newest first: up to 20 matches, each with its turn, item type, and the JSON text around it; read a turn for all of its matches. When done is false, pass next_before as before to search older turns. With query, bot may also be a pattern of * ? and [...], case-sensitive, such as * for every agent or proj.* for some: it searches every agent it matches at once, newest first; each match then names its bot and its handle. With audit instead, reads the audit trail: every agent's tool calls and their steps, or with bot one agent's, newest first, each with its time, turn, call, tool, kind, place, who approved it, access, outcome and the start of its arguments, and, for a command whose network goes through the domains proxy, the hosts it reached or was refused; audit's fields filter it, and next_before passed as before pages older rows.",
                json!({"type":"object","properties":{"bot":{"type":"string","minLength":1,"maxLength":128},
                "turn":{"type":"integer","minimum":1},"handle":{"type":"string","minLength":1,"maxLength":256},"offset":{"type":"integer","minimum":0},
                "query":{"type":"string","minLength":1,"maxLength":256},"before":{"type":"integer","minimum":1},
                "audit":{"type":"object","properties":{"kind":{"enum":crate::store::audit::KINDS},
                "place":{"enum":crate::store::audit::PLACES},"approved":{"enum":crate::store::audit::APPROVERS},
                "access":{"enum":crate::store::audit::ACCESS},"outcome":{"enum":crate::store::audit::OUTCOMES},
                "tool":{"type":"string","minLength":1,"maxLength":512},"since_ms":{"type":"integer","minimum":0}},
                "additionalProperties":false}},
                "additionalProperties":false}),
            ),
            // What a model is shown is its provider's: Codex's `web.run`,
            // or the provider's own hosted tool (see provider::Search).
            Tool::WebSearch => (
                include_str!("tools/web_run.md"),
                serde_json::from_str(include_str!("tools/web_run.json")).expect("web.run schema"),
            ),
            Tool::WebFetch => (
                "Fetch a public http or https URL and return its text: an HTML page as Markdown, with its title and links resolved to absolute URLs; other text as it is. The result names the final URL after redirects and the HTTP status. Text past 64 KiB is cut to its start and end, with the whole kept as an artifact to page with read. Use it to read a page you were given or found; it does not run the page's scripts or sign in.",
                json!({"type":"object","properties":{"url":{"type":"string","minLength":1,"maxLength":8192}},
                "required":["url"],"additionalProperties":false}),
            ),
            Tool::WriteStdin => (
                "Type into a terminal that shell started with tty=true, and return what it wrote since the last read, stdout and stderr together, which echoes what was typed. A terminal runs until it exits or is killed, across turns; wait on its handle reports how it ended. chars is typed as it is: end a line with \\n, and send a control key as its character, such as \\u0003 for Ctrl-C or \\u0004 for Ctrl-D; empty chars only reads. It waits yield_time_ms for output, 250 by default after typing and 5000 when only reading, at most 30000; a command that ends sooner returns at once with its exit_code. kill=true ends the command and every process it started; on a background or detached command's proc handle, or a call a message moved to the background while it waited for approval or an answer, kill=true stops it (a call still waiting never runs).",
                json!({"type":"object","properties":{"handle":{"type":"string"},
                "chars":{"type":"string"},
                "yield_time_ms":{"type":"integer","minimum":0,"maximum":MAX_YIELD_MS},"kill":{"type":"boolean"}},
                "required":["handle"],"additionalProperties":false}),
            ),
            // An agent's own requests to the daemon, made as that agent
            // ([`Agents`]): what its shell's `agent` would send, held to
            // what the bot's own socket allows.
            Tool::SendMessage => (
                "Send a message to another bot, by its whole name, as this turn: the daemon records this bot and turn as its sender. The message joins the bot's running turn at its next step, or starts a turn when none runs. quote lists the messages, one or several, whose words the daemon copies after the message in that order, each with who wrote them: BOT/N for the message turn N took in, BOT/N:reply for the reply that turn ended with, such as [\"shop.lead/12\",\"shop.lead/15\"]. replaces, the handle BOT/N of a message this bot sent to the same bot, withdraws that message if it still waits in line and sends this one in its place (the result says replaced: BOT/N), or, once that message was taken in, sends this one after it (the result says taken: BOT/N, with taken_turn, the turn that took it in). A request_id sent again starts nothing new; without one, the call's own is used. schema, a JSON Schema object, makes the reply of the turn the message starts JSON that follows it, as the provider's structured output; such a message starts a turn of its own after any running one, rather than joining it. Returns the message's handle, BOT/N, which wait and history take, its status (running: it started a turn; queued: it waits or joins one).",
                json!({"type":"object","properties":{
                "to":{"type":"string","minLength":1,"maxLength":128},
                "message":{"type":"string","minLength":1},
                "schema":{"type":"object","description":"JSON Schema the reply of the turn this message starts follows"},
                "quote":{"type":"array","items":{"type":"string","minLength":3,"maxLength":256},"maxItems":16},
                "replaces":{"type":"string","minLength":3,"maxLength":256},
                "request_id":{"type":"string","minLength":1,"maxLength":128}},
                "required":["to","message"],"additionalProperties":false}),
            ),
            Tool::ListAgents => (
                "List bots by name: each one's status, running turn, what it waits on, how long the model has sent none of its output on a call in flight (silent_ms), what it is writing in that call (writing: text, thinking or tool_call) and the bytes it has written so far (written_bytes), workspace, model, the bot that made it (created_by), the profile it was made in (profile), its metadata, the keys and values its client keeps on it (metadata), and how its last turn ended. name is a pattern where * is any run of characters and ? any one, such as *.lead or shop.*; without one, the bots in this one's namespace, the group its client puts it in (shop.* for an agent in namespace shop), or every bot when it has none. running=true lists only those with a turn running. metadata, one key and its value such as {\"app.team\":\"billing\"}, lists only those whose metadata holds it. approvals=true lists instead the calls of those bots waiting on a gate, each with its bot, turn, tool, the start of its arguments, the tags it waits on, and the handle of one that waits on in the background. Pages hold up to limit (default 50, at most 256); pass next_after as after for the next. Agents closed with close_agent are left out unless closed=true, which lists them too, each with closed_ms. record=true lists each one with its record too: its tools, those its client declared by name, its approval gates, budget and tokens spent, fallback, summarizer model and settings, with the variables of its env by name alone; not its instructions. usage=true sums instead the tokens spent by the turns of those bots that started at or after since_ms (Unix ms), and before until_ms when given: in all, by bot (the limit that spent most, the rest summed as other_bots), and by model and speed, with what each wrote to the provider's cache.",
                json!({"type":"object","properties":{
                "name":{"type":"string","minLength":1,"maxLength":256},
                "running":{"type":"boolean"},
                "closed":{"type":"boolean"},
                "approvals":{"type":"boolean"},
                "record":{"type":"boolean"},
                "usage":{"type":"boolean"},
                "metadata":{"type":"object","minProperties":1,"maxProperties":1},
                "since_ms":{"type":"integer","minimum":0},
                "until_ms":{"type":"integer","minimum":0},
                "after":{"type":["string","integer"]},
                "limit":{"type":"integer","minimum":1,"maximum":256}},
                "additionalProperties":false}),
            ),
            Tool::PauseAgents => (
                "Pause the daemon: every running turn, this one included, parks where it is, and nothing starts until the daemon is resumed, which this bot cannot do. reason is recorded with the pause, with this bot as the one that paused it.",
                json!({"type":"object","properties":{
                "reason":{"type":"string","minLength":1,"maxLength":4096}},
                "required":["reason"],"additionalProperties":false}),
            ),
            Tool::SpawnAgent => (
                "Start a new agent, made by this one, on work of its own: it works in this agent's folder, in its sandbox and under its approval gates, never more loosely, with this agent's tools, and the message is its first. name is the new agent's whole name, or, with no dot, a name in this agent's namespace, the group its client puts it in: review from shop.lead, in namespace shop, names shop.review. It starts fresh, told the preamble every new agent is told and the folder's AGENTS.md files, skills and memory; with profile, those in the role its file .agents/agents/PROFILE.md describes, in the folder or the home folder, with the role's model, tools and sandbox; or with instructions, exactly that text instead, which takes no profile. model (PROVIDER/MODEL) and effort default to this agent's, or to the profile's model. metadata, keys of 1 to 64 of A-Z a-z 0-9 . _ - and their values, up to 4096 bytes in all, is kept on the new agent and listed with it. With fork=true it starts instead from a copy of this agent's conversation so far, with its instructions, tools, model and metadata, and takes no instructions, profile, model, effort or metadata. A request_id sent again starts nothing new; without one, the call's own is used. schema, a JSON Schema object, makes the reply of its first turn JSON that follows it, as the provider's structured output. Returns the new agent's name and the handle of its first message, BOT/N, which wait and history take; close it with close_agent once its work is done.",
                json!({"type":"object","properties":{
                "name":{"type":"string","minLength":1,"maxLength":128},
                "message":{"type":"string","minLength":1},
                "instructions":{"type":"string","minLength":1},
                "profile":{"type":"string","minLength":1,"maxLength":128},
                "model":{"type":"string","minLength":1,"maxLength":256},
                "effort":{"type":"string","minLength":1,"maxLength":32},
                "fork":{"type":"boolean"},
                "checkpoint":{"type":"integer","minimum":1,"description":"With fork: copy the conversation up to this node, not all of it"},
                "expire_ms":{"type":"integer","minimum":1000,"maximum":crate::store::HOLD_MAX_MS,"description":"With fork: delete the copy once idle this long"},
                "workspace":{"type":"string","minLength":1,"description":"Its folder, within what this agent may reach; default this turn's folder"},
                "settings":{"type":"object","description":"Its settings over this agent's own, never looser: sandbox, writable, network, unix_sockets, domains, approval_policy, speed, cache_ttl, context_bytes, context_items, note_turns, compact_at, compact_keep, compact_tokens, post_turn_compact_percent, usable_window_percent, keep_turns, max_rounds, max_drops, max_output_tokens, approval_hold_ms, hold_ms, outputs, trailer, quiet_background, rules, env"},
                "budget_tokens":{"type":"integer","minimum":1,"description":"Its lifetime token budget"},
                "budget_counts":{"type":"string","enum":["tokens","work"]},
                "turn_budget_tokens":{"type":"integer","minimum":1,"description":"The first message's turn's token cap"},
                "compaction_instructions":{"type":"string","description":"How it summarizes when it compacts; empty: it never compacts"},
                "compaction_model":{"type":"string","minLength":1,"maxLength":256},
                "fallback":{"type":"string","minLength":1,"maxLength":256,"description":"PROVIDER/MODEL answering a request a safety classifier declined"},
                "approve":{"type":"array","items":{"type":"string"},"maxItems":64,"description":"Tools whose calls wait for approver's verdict, beside the gates it keeps from this agent"},
                "approver":{"type":"string","minLength":1,"maxLength":128},
                "approve_expire_ms":{"type":"integer","minimum":1,"maximum":86400000},
                "metadata":{"type":"object"},
                "quote":{"type":"array","items":{"type":"string","minLength":3,"maxLength":256},"maxItems":16,"description":"Messages copied after the first message, as send_message's quote"},
                "schema":{"type":"object","description":"JSON Schema the reply of its first turn follows"},
                "request_id":{"type":"string","minLength":1,"maxLength":128}},
                "required":["name","message"],"additionalProperties":false}),
            ),
            Tool::CloseAgent => (
                "Close an agent by its whole name; several by names; or, with name a pattern where * is any run of characters and ? any one, such as shop.*, every open agent it names, with no_turn_since_ms (Unix ms) only those running no turn and with none since: a turn one is running stops. It may close any agent in its tree, every agent made from the same first agent, one making the next, except that first agent. Close this agent itself by its own name alone: as the round's only call, that ends the turn; beside others, the turn runs on to its end. list_agents leaves a closed agent out unless asked for closed agents, and its history stays whole. A message sent to it later, or one already waiting in line for it, opens it again. Returns closed, each with its name (bot), whether it was open and the turn stopped, if any, and refused, each with why. A pattern closes a page of up to limit (default 64, at most 256) in name order; pass next_after as after for the next.",
                json!({"type":"object","properties":{
                "name":{"type":"string","minLength":1,"maxLength":256},
                "names":{"type":"array","items":{"type":"string","minLength":1,"maxLength":128},"minItems":1,"maxItems":256},
                "no_turn_since_ms":{"type":"integer","minimum":0},
                "after":{"type":"string","minLength":1,"maxLength":128},
                "limit":{"type":"integer","minimum":1,"maximum":256}},
                "additionalProperties":false}),
            ),
            Tool::InterruptAgent => (
                "Stop the turn another agent is running, if any. It may stop any agent in its tree, every agent made from the same first agent, one making the next, except that first agent. It stays open and keeps its history, and a message starts it again. Not this agent itself: to stop, end the turn. Returns its name, its status before (idle, running, waiting or paced), the turn it was running, if any, and whether that turn was stopped.",
                json!({"type":"object","properties":{
                "name":{"type":"string","minLength":1,"maxLength":128}},
                "required":["name"],"additionalProperties":false}),
            ),
            Tool::Wait => (
                "Suspend until every handle resolves, without holding any execution capacity. Handles are 'BOT/N' (a message sent to a peer agent, numbered as run gives it) or 'proc:N' (a background or detached shell, a command or call that yielded, or a call a message moved to the background while it waited on its approval). Each result reports the outcome: for a message that opened a turn, that turn's status and final text, with before_steer, the last text it wrote before it was steered, when it ended on a reply to a steer; for one another turn took in, status taken and that turn's number, to wait on in turn; or a process's output and exit code.
 With timeout_ms, unresolved handles are reported as pending and stay valid for a later wait; 0 polls without waiting. A wait only on calls that yielded returns after 10 s when given no timeout_ms. With any: true, the first resolved handle ends the wait and the rest are reported pending. With terminate: true, every handle, each a proc:N, is stopped first, as write_stdin with kill=true stops it, and the wait returns how each ended. A steer ends the wait at once with steered=true (a wait only on calls that yielded ends so only for the person's message): unresolved handles are reported pending and stay valid, so wait again to keep waiting.",
                json!({"type":"object","properties":{"handles":{"type":"array","items":{"type":"string"},"minItems":1,"maxItems":64},
                "timeout_ms":{"type":"integer","minimum":0,"maximum":MAX_WAIT_TIMEOUT_MS},"any":{"type":"boolean"},"terminate":{"type":"boolean"}},
                "required":["handles"],"additionalProperties":false}),
            ),
        };
        ToolSchema {
            name: self.name().into(),
            description: description.into(),
            parameters,
            grammar: (self == Tool::ApplyPatch).then_some(patch::GRAMMAR.into()),
        }
    }
}

/// A tool a client declares on a bot: shown to the model beside the
/// daemon's own, never run. A call that fits its parameters is recorded
/// with `result` at once, or, when a client answers the tool, with the
/// answer that client gives; what it means is the client's, which reads
/// the call from events and history.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Declared {
    pub name: String,
    pub description: String,
    /// Shown in place of `description` to a bot whose commands run in a
    /// sandbox, as the daemon's own `shell` reads differently there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_sandboxed: Option<String>,
    /// A JSON Schema object for the call's arguments.
    pub parameters: serde_json::Value,
    /// A Lark grammar the call's input follows, for a tool whose input is
    /// free-form text: declared as a custom tool where the provider has
    /// them, and as a function of that text as `input` elsewhere, so
    /// `parameters` must take `input` as a string. Either way the call's
    /// arguments are `{"input": TEXT}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grammar: Option<String>,
    /// What the model reads as the call's result.
    #[serde(default = "declared_result")]
    pub result: String,
    /// The tag of the client that answers a call, as a gate names its
    /// approver: the call waits for its `tool_result` instead of taking
    /// `result`. The daemon never reads the tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_by: Option<String>,
    /// How long an answered call waits for its answer, from its start,
    /// before it ends `tool_unserved`; `ANSWER_EXPIRE_MS` when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expire_ms: Option<u64>,
    /// Which bots this one creates take the tool too: every generation
    /// (`true`), none (`false`, the declaring bot's own), or that many.
    #[serde(default, skip_serializing_if = "Inherit::is_all")]
    pub inherit: Inherit,
    /// Whether a gate that names the tool judges the steps its client puts
    /// to it with `approve_step` instead of the call as a whole: a script
    /// whose nested calls are each approved, as in Codex's code mode.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub steps: bool,
    /// Whether a gate that names the tool also judges the daemon steps of
    /// its calls (`run_step`), beside the gates that name each step's own
    /// tool. Left out, a `shell` step is judged as `shell` and nothing
    /// more, as a script tool whose gate judges only its client's steps
    /// wants.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gate_daemon_steps: bool,
    /// Whether its client may hand a call still waiting for its answer
    /// back to the model, with its output so far (`yield_call`), as
    /// Codex's exec yields: for a tool whose calls may run long, a script
    /// say. A person's steer asks its client to yield a call still waiting
    /// for its answer (`yield_asked`), as Codex's exec yields once the
    /// person's input comes; another agent's message or a client's note
    /// does not. A steer is taken once the call is answered or yielded and
    /// never moves a running call of any other tool, as Codex takes a
    /// message once the running tool returns; it lifts one while a step of
    /// it waits on a gate.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub yields: bool,
    /// What kind of tool it is, one of the audit trail's kinds, which its
    /// calls' rows there name; none when its client says nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Whether its `result` carries the end mark ([`Outcome::ends_turn`]):
    /// a round whose every result carries it ends the turn, as Pi's
    /// `terminate` does. Only for a tool the daemon answers with `result`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ends_turn: bool,
}
/// A command that asks to leave its sandbox with no gate to let it.
pub fn escalation_refused() -> Error {
    Error::with(
        "escalation_refused",
        "no approval lets this bot run a command outside its sandbox; \
             run it without sandbox_permissions",
    )
}
fn declared_result() -> String {
    "ok".into()
}
impl Declared {
    /// Until when a call that started at `started_ms` waits for its
    /// answer, for a tool a client answers.
    pub fn answer_by(&self, started_ms: u64) -> Option<u64> {
        self.answered_by.as_ref()?;
        Some(started_ms + self.expire_ms.unwrap_or(ANSWER_EXPIRE_MS))
    }
}
/// How far down the bots a bot creates a declared tool goes: to every
/// generation, the default, or to `Generations(n)`, each bot that takes it
/// passing it on one generation fewer, as a packet's hop count does. On the
/// wire it is `true`, `false` (no generation) or the count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Inherit {
    #[default]
    All,
    Generations(u32),
}
impl Inherit {
    fn is_all(&self) -> bool {
        *self == Inherit::All
    }
    /// Whether a bot this one creates takes the tool.
    pub fn passes(self) -> bool {
        self != Inherit::Generations(0)
    }
    /// Whether the tool goes no further down than `bound` lets it.
    pub fn within(self, bound: Inherit) -> bool {
        match (self, bound) {
            (_, Inherit::All) => true,
            (Inherit::All, Inherit::Generations(_)) => false,
            (Inherit::Generations(n), Inherit::Generations(most)) => n <= most,
        }
    }
    /// What a bot this one creates takes with the tool.
    pub fn passed(self) -> Inherit {
        match self {
            Inherit::All => Inherit::All,
            Inherit::Generations(n) => Inherit::Generations(n.saturating_sub(1)),
        }
    }
}
impl Serialize for Inherit {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Inherit::All => serializer.serialize_bool(true),
            Inherit::Generations(0) => serializer.serialize_bool(false),
            Inherit::Generations(n) => serializer.serialize_u32(*n),
        }
    }
}
impl<'de> Deserialize<'de> for Inherit {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Every(bool),
            Count(u32),
        }
        Ok(
            match Wire::deserialize(deserializer).map_err(|_| {
                serde::de::Error::custom("inherit is true, false or a whole number of generations")
            })? {
                Wire::Every(true) => Inherit::All,
                Wire::Every(false) => Inherit::Generations(0),
                Wire::Count(n) => Inherit::Generations(n),
            },
        )
    }
}
/// A bot's declared tools: one list, stored once by the digest of its
/// bytes and shared by every bot, fork and record that refers to it. A
/// list never changes, so a digest names the same tools for as long as
/// it is known. The empty list has no digest and costs nothing.
#[derive(Debug, Clone, Default)]
pub struct ToolList(Option<Arc<Listed>>);
#[derive(Debug)]
struct Listed {
    digest: Box<str>,
    /// The bytes the digest is of, as the store keeps them.
    json: Box<str>,
    tools: Vec<Declared>,
}
/// Every list in use in this process, by digest: one parsed copy for all
/// its holders. A list no one holds is dropped from it as it grows.
type Lists = std::sync::Mutex<(HashMap<Box<str>, std::sync::Weak<Listed>>, usize)>;
static LISTS: std::sync::LazyLock<Lists> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new((HashMap::new(), 64)));
impl ToolList {
    /// The list of `tools`, by its digest: the copy in use if there is one.
    pub fn new(tools: Vec<Declared>) -> Result<Self> {
        if tools.is_empty() {
            return Ok(Self(None));
        }
        let json = serde_json::to_string(&tools)?;
        let digest = digest_of(&json);
        Self::interned(digest, || Ok((json, tools)))
    }
    /// The list the store keeps as `json` under `digest`, parsed only
    /// when no copy is in use.
    pub fn stored(digest: &str, json: impl FnOnce() -> Result<String>) -> Result<Self> {
        Self::interned(digest.into(), || {
            let json = json()?;
            let tools = serde_json::from_str(&json)?;
            Ok((json, tools))
        })
    }
    /// The copy of the list `digest` names in use in this process, if any.
    pub fn in_use(digest: &str) -> Option<Self> {
        let lists = LISTS.lock().unwrap();
        lists
            .0
            .get(digest)?
            .upgrade()
            .map(|listed| Self(Some(listed)))
    }
    fn interned(
        digest: Box<str>,
        make: impl FnOnce() -> Result<(String, Vec<Declared>)>,
    ) -> Result<Self> {
        if let Some(found) = Self::in_use(&digest) {
            return Ok(found);
        }
        let (json, tools) = make()?;
        let listed = Arc::new(Listed {
            digest,
            json: json.into(),
            tools,
        });
        let mut lists = LISTS.lock().unwrap();
        let (map, bound) = &mut *lists;
        // Another holder may have made it meanwhile: keep theirs.
        if let Some(found) = map.get(&listed.digest).and_then(std::sync::Weak::upgrade) {
            return Ok(Self(Some(found)));
        }
        if map.len() >= *bound {
            map.retain(|_, listed| listed.strong_count() > 0);
            *bound = (map.len() * 2).max(64);
        }
        map.insert(listed.digest.clone(), Arc::downgrade(&listed));
        Ok(Self(Some(listed)))
    }
    /// What a bot made by the bot holding it as its own list takes of
    /// it: each tool that passes on, one generation fewer.
    pub fn passed_on(&self) -> Result<Self> {
        // Tools every generation takes pass on as they are: the same list.
        if self.iter().all(|tool| tool.inherit == Inherit::All) {
            return Ok(self.clone());
        }
        let mut passed = self.to_vec();
        passed.retain(|tool| tool.inherit.passes());
        for tool in &mut passed {
            tool.inherit = tool.inherit.passed();
        }
        Self::new(passed)
    }
    /// The digest that names the list; `None` for the empty one.
    pub fn digest(&self) -> Option<&str> {
        self.0.as_ref().map(|listed| &*listed.digest)
    }
    /// The bytes the store keeps for the list.
    pub fn json(&self) -> Option<&str> {
        self.0.as_ref().map(|listed| &*listed.json)
    }
}
impl std::ops::Deref for ToolList {
    type Target = [Declared];
    fn deref(&self) -> &[Declared] {
        self.0.as_ref().map_or(&[], |listed| &listed.tools)
    }
}
impl PartialEq for ToolList {
    fn eq(&self, other: &Self) -> bool {
        self.digest() == other.digest()
    }
}
impl Serialize for ToolList {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        (**self).serialize(serializer)
    }
}
/// The digest that names a list's bytes: SHA-256, in hex.
pub fn digest_of(json: &str) -> Box<str> {
    let hash = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, json.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in hash.as_ref() {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02x}");
    }
    hex.into()
}
/// What a client declares on a bot: the tools, or the digest of a list
/// the daemon already holds, which sends a list once however many bots
/// take it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Declare {
    Digest(String),
    Tools(Vec<Declared>),
    /// The list the daemon found for either, checked; shown as its tools.
    #[serde(skip_deserializing)]
    Held(ToolList),
}
impl Declare {
    /// The list declared, checked: `Held` as it is, tools once checked.
    /// A digest must have been found first (`tool_list_unknown`).
    pub fn into_list(self) -> Result<ToolList> {
        match self {
            Self::Held(list) => Ok(list),
            Self::Tools(tools) => {
                validate_declared(&tools)?;
                ToolList::new(tools)
            }
            Self::Digest(digest) => match ToolList::in_use(&digest) {
                Some(list) => Ok(list),
                None => fail_with("tool_list_unknown", digest),
            },
        }
    }
    /// The tools declared, once found.
    pub fn tools(&self) -> &[Declared] {
        match self {
            Self::Held(list) => list,
            Self::Tools(tools) => tools,
            Self::Digest(_) => &[],
        }
    }
}
/// Whether `text` could be a list's digest: 64 lowercase hex digits.
pub fn is_digest(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A tool set: a list of tool definitions a client declares once under a
/// name (`declare_set`), which every bot that names it follows. Stored by
/// the list's digest, as a bot's own list is, and whether a bot made by
/// one that follows it follows it too.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSet {
    pub tools: ToolList,
    pub inherit: bool,
}
/// Every tool set the daemon holds, by name.
#[derive(Debug, Clone, Default)]
pub struct Sets(pub HashMap<Box<str>, ToolSet>);
impl Sets {
    pub fn get(&self, name: &str) -> Option<&ToolSet> {
        self.0.get(name)
    }
    /// The bytes of every set's tools and name, as a record shows them:
    /// at most what a bot that follows them all shows of them.
    pub fn bytes(&self) -> usize {
        self.0
            .iter()
            .map(|(name, set)| name.len() + 3 + set.tools.json().map_or(0, str::len))
            .sum()
    }
}
/// Which of the client tools it could have a bot takes: every one, as
/// when it names none; all but those named (`{"remove": [...]}`); or
/// exactly those named (`[...]`), so tools added later do not reach it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Select {
    Only(Vec<String>),
    Remove(Removed),
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Removed {
    pub remove: Vec<String>,
}
impl Select {
    /// Whether it lets the bot have the tool named `name`.
    pub fn takes(&self, name: &str) -> bool {
        match self {
            Select::Only(names) => names.iter().any(|n| n == name),
            Select::Remove(Removed { remove }) => !remove.iter().any(|n| n == name),
        }
    }
}
/// What a bot's client chose of the client tools: the sets it follows, by
/// name and in order, and which of what those and its own list give it
/// it takes. Kept on the bot by name, resolved against the sets each time
/// the bot is read, so a set's change reaches it with no write to it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Choice {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sets: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub select: Option<Select>,
}
impl Choice {
    /// It names no set and selects nothing: the bot has its own list.
    pub fn is_empty(&self) -> bool {
        self.sets.is_empty() && self.select.is_none()
    }
    /// What a bot made by the bot that chose it takes of it: the sets it
    /// follows but those whose followers do not pass them on, and its
    /// selection.
    pub fn passed_on(mut self, sets: &Sets) -> Self {
        self.sets
            .retain(|name| sets.get(name).is_none_or(|set| set.inherit));
        self
    }
    /// The client tools a bot made by the bot that chose it, with `own`
    /// as its own list, may have before its own selection, by name, in
    /// the order [`Choice::resolve`] gives them: those of the sets it
    /// passes on, then its own that pass on.
    pub fn passed_names(&self, sets: &Sets, own: &ToolList) -> Vec<String> {
        let from_sets = (self.sets.iter())
            .filter_map(|name| sets.get(name))
            .filter(|set| set.inherit)
            .flat_map(|set| set.tools.iter());
        let mut names: Vec<String> = Vec::new();
        for tool in from_sets.chain(own.iter().filter(|tool| tool.inherit.passes())) {
            if !names.contains(&tool.name) {
                names.push(tool.name.clone());
            }
        }
        names
    }
    /// As the store keeps it: nothing for none.
    pub fn stored(&self) -> Result<Option<String>> {
        Ok((!self.is_empty())
            .then(|| serde_json::to_string(self))
            .transpose()?)
    }
    pub fn from_stored(stored: Option<&str>) -> Result<Self> {
        match stored {
            None => Ok(Self::default()),
            Some(text) => serde_json::from_str(text).map_err(|_| Error::new("store_corrupt")),
        }
    }
    /// The names it gives are names: a set's as `declare_set` takes it and
    /// a tool's as `declare` takes it. Whether any exists is not asked: a
    /// name is kept, and gives nothing until it does. Together they take
    /// at most `DECLARED_BYTES`, as a declared list does, so the bot's
    /// record and events stay small.
    pub fn validate(&self) -> Result<()> {
        if serde_json::to_vec(self)?.len() > DECLARED_BYTES {
            return fail_with(
                "invalid_choice",
                format!("a choice's sets and selection may take up to {DECLARED_BYTES} bytes"),
            );
        }
        for set in &self.sets {
            set_name(set)?;
        }
        if self
            .sets
            .iter()
            .enumerate()
            .any(|(i, set)| self.sets[..i].contains(set))
        {
            return fail_with("invalid_choice", "a set is named twice");
        }
        let names = match &self.select {
            None => return Ok(()),
            Some(Select::Only(names)) => names,
            Some(Select::Remove(Removed { remove })) => remove,
        };
        for name in names {
            if !tool_name(name) {
                return fail_with(
                    "invalid_choice",
                    format!("{name:?}: a name is 1 to 64 letters, digits, _ or -"),
                );
            }
        }
        Ok(())
    }
    /// The digests its resolution depends on, with its own list's and its
    /// selection: equal keys resolve to the same tools, whenever read.
    fn key(&self, sets: &Sets, own: &ToolList) -> String {
        let mut key = String::new();
        for name in &self.sets {
            key.push_str(
                sets.get(name)
                    .and_then(|set| set.tools.digest())
                    .unwrap_or("-"),
            );
            key.push(',');
        }
        key.push_str(own.digest().unwrap_or("-"));
        if let Some(select) = &self.select {
            key.push_str(&serde_json::to_string(select).unwrap_or_default());
        }
        key
    }
    /// The sets it names that the daemon holds none of now.
    pub fn missing(&self, sets: &Sets) -> Vec<String> {
        (self.sets.iter())
            .filter(|name| sets.get(name).is_none())
            .cloned()
            .collect()
    }
    /// The client tools a bot with this choice and `own`, its own list,
    /// has: each named set's tools in order, then its own, a later tool
    /// of the same name replacing an earlier one where it stood, then its
    /// selection. A set it names that is not held gives nothing. `memo`
    /// keeps what each key resolved to.
    pub fn resolve(
        &self,
        sets: &Sets,
        own: &ToolList,
        memo: &std::sync::Mutex<HashMap<Box<str>, ToolList>>,
    ) -> Result<ToolList> {
        if self.is_empty() {
            return Ok(own.clone());
        }
        let key = self.key(sets, own);
        if let Some(found) = memo.lock().unwrap_or_else(|e| e.into_inner()).get(&*key) {
            return Ok(found.clone());
        }
        let mut tools: Vec<Declared> = Vec::new();
        let named = (self.sets.iter())
            .filter_map(|name| sets.get(name))
            .flat_map(|set| set.tools.iter());
        for tool in named.chain(own.iter()) {
            match tools.iter_mut().find(|held| held.name == tool.name) {
                Some(held) => *held = tool.clone(),
                None => tools.push(tool.clone()),
            }
        }
        if let Some(select) = &self.select {
            tools.retain(|tool| select.takes(&tool.name));
        }
        let list = ToolList::new(tools)?;
        let mut memo = memo.lock().unwrap_or_else(|e| e.into_inner());
        if memo.len() >= RESOLVED {
            memo.clear();
        }
        memo.insert(key.into(), list.clone());
        Ok(list)
    }
}
/// The most resolved lists kept: each is a pointer to a list in use, so a
/// fleet of a few choices resolves each once.
const RESOLVED: usize = 4096;
/// Whether `name` is a tool's name: 1 to 64 letters, digits, `_` or `-`.
pub fn tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}
/// A set's name: 1 to 64 letters, digits, `_`, `-` or `.`.
pub fn set_name(name: &str) -> Result<()> {
    let named = !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
    if !named {
        return fail_with(
            "invalid_choice",
            format!("{name:?}: a set's name is 1 to 64 letters, digits, _, - or ."),
        );
    }
    Ok(())
}

/// A set's tools pass on as the set does, by its `inherit`: none carries
/// a count of its own, which a set followed by every generation could not
/// keep.
pub fn set_tools(tools: &ToolList) -> Result<()> {
    if let Some(tool) = tools.iter().find(|tool| !tool.inherit.is_all()) {
        return fail_with(
            "invalid_declare",
            format!(
                "{}: a set's tools pass on as the set does (its inherit), not each by its own",
                tool.name
            ),
        );
    }
    Ok(())
}
/// The most tools a bot may have declared, and the most bytes they take.
pub const MAX_DECLARED: usize = 32;
pub const DECLARED_BYTES: usize = 64 * 1024;
/// How long an answered call waits by default, and at most: as long as a
/// hold, since a call waiting on its answer parks holding nothing.
pub const ANSWER_EXPIRE_MS: u64 = 60_000;
pub const MAX_ANSWER_EXPIRE_MS: u64 = crate::store::HOLD_MAX_MS;

/// A bot's declared tools must be few, small, named apart from each other
/// and from the daemon's own tools, and take an object of arguments.
pub fn validate_declared(declared: &[Declared]) -> Result<()> {
    if declared.len() > MAX_DECLARED {
        return fail_with(
            "invalid_declare",
            format!("at most {MAX_DECLARED} declared tools"),
        );
    }
    if serde_json::to_vec(declared)?.len() > DECLARED_BYTES {
        return fail_with(
            "invalid_declare",
            format!("declared tools may take up to {DECLARED_BYTES} bytes"),
        );
    }
    for (index, tool) in declared.iter().enumerate() {
        let name = tool.name.as_str();
        let named = !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if !named {
            return fail_with(
                "invalid_declare",
                format!("{name:?}: a name is 1 to 64 letters, digits, _ or -"),
            );
        }
        if Tool::parse(name).is_some() {
            return fail_with(
                "invalid_declare",
                format!("{name} is one of the daemon's own tools"),
            );
        }
        if declared[..index].iter().any(|other| other.name == name) {
            return fail_with("invalid_declare", format!("{name} is declared twice"));
        }
        if let Some(kind) = &tool.kind
            && !crate::store::audit::KINDS.contains(&kind.as_str())
        {
            return fail_with(
                "invalid_declare",
                format!(
                    "{name}: kind is one of {}",
                    crate::store::audit::KINDS.join(", ")
                ),
            );
        }
        if tool.parameters["type"] != "object" {
            return fail_with(
                "invalid_declare",
                format!("{name}: parameters must be an object schema"),
            );
        }
        if let Some(grammar) = &tool.grammar {
            let input = &tool.parameters["properties"]["input"];
            // Its call is the text alone, so nothing else may be required.
            let required = tool.parameters["required"]
                .as_array()
                .is_some_and(|fields| fields.len() == 1 && fields[0] == "input");
            if grammar.is_empty() || input["type"] != "string" || !required {
                return fail_with(
                    "invalid_declare",
                    format!(
                        "{name}: a tool with a grammar takes its text as `input`, a string and its only required field"
                    ),
                );
            }
        }
        match &tool.answered_by {
            Some(tag) => {
                let named = !tag.is_empty()
                    && tag.len() <= 64
                    && tag
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
                if !named {
                    return fail_with(
                        "invalid_declare",
                        format!("{name}: answered_by is 1 to 64 letters, digits, _, - or ."),
                    );
                }
                if tool.result != declared_result() {
                    return fail_with(
                        "invalid_declare",
                        format!("{name}: an answered tool takes its client's answer, not a result"),
                    );
                }
                if tool
                    .expire_ms
                    .is_some_and(|ms| ms == 0 || ms > MAX_ANSWER_EXPIRE_MS)
                {
                    return fail_with(
                        "invalid_declare",
                        format!("{name}: expire_ms must be 1 to {MAX_ANSWER_EXPIRE_MS}"),
                    );
                }
            }
            None if tool.expire_ms.is_some() || tool.steps || tool.yields => {
                return fail_with(
                    "invalid_declare",
                    format!("{name}: expire_ms, steps and yields go with answered_by"),
                );
            }
            None => {}
        }
        if tool.ends_turn && tool.answered_by.is_some() {
            return fail_with(
                "invalid_declare",
                format!("{name}: ends_turn marks the result the daemon gives, not an answer"),
            );
        }
    }
    Ok(())
}

/// The most JSON text an answered call's arguments may take: its client
/// reads the call whole from a `tool_calls` page, one line of at most
/// 1 MiB beside its id (`MAX_CALL_ID`) and the rest. A model's reply has no
/// bound but its own, so a longer call is refused at once, the model told.
pub const ANSWERED_ARGUMENTS: usize = 768 * 1024;

/// A declared tool's call checked against its parameters, the JSON Schema
/// it declared, as far as [`schema`] knows that language: what it cannot
/// judge passes. Every call meets this first, before any gate, rule or
/// sandbox decides it, so a call that can never run fails at once.
pub fn check_declared(tool: &Declared, arguments: &str) -> Result<()> {
    let invalid = |detail: String| Error::with("invalid_arguments", detail);
    if tool.answered_by.is_some() && arguments.len() > ANSWERED_ARGUMENTS {
        return Err(invalid(format!(
            "{}: arguments take {} bytes, past the {ANSWERED_ARGUMENTS} its client is sent",
            tool.name,
            arguments.len()
        )));
    }
    let arguments: serde_json::Value = serde_json::from_str(arguments)
        .map_err(|_| invalid(format!("{}: arguments are not JSON", tool.name)))?;
    if !arguments.is_object() {
        return Err(invalid(format!(
            "{}: arguments are not an object",
            tool.name
        )));
    }
    check_schema(&tool.parameters, &arguments)
        .map_err(|detail| invalid(format!("{}: {detail}", tool.name)))
}

/// `arguments` checked against `schema`, a JSON Schema, as [`check_declared`]
/// checks a declared tool's: why they do not fit, or nothing.
pub fn check_schema(
    schema: &serde_json::Value,
    arguments: &serde_json::Value,
) -> std::result::Result<(), String> {
    schema::check(schema, arguments).map_err(|misfit| misfit.to_string())
}

/// Whether a call of the daemon's own tool `name` has arguments it takes,
/// read as the call would be and without running anything; `Ok` for a name
/// that is none of its tools.
pub fn check_arguments(name: &str, arguments: &str) -> Result<()> {
    match Tool::parse(name) {
        Some(tool) => Registry::prepare_tool(tool, arguments).map(drop),
        None => Ok(()),
    }
}

#[derive(Clone)]
pub struct Registry {
    tools: Vec<Tool>,
    /// The models spawn_agent's description names, as the person noted
    /// them: read once, as the daemon starts.
    spawn_models: Arc<str>,
    slots: Arc<Semaphore>,
    /// The running bound, also the bound on background commands accepted but
    /// not yet started; zero means neither is bounded.
    budget: usize,
    /// Background commands accepted and waiting for a slot. The operating
    /// system never sees these, so only this count can bound them.
    pending: Arc<std::sync::atomic::AtomicUsize>,
    /// Foreground commands holding a slot now; background ones are the
    /// store's to count, as their results are recorded there.
    foreground: Arc<std::sync::atomic::AtomicUsize>,
    /// Processes that outlive their call, as a systemd slice holds a
    /// service's: a permit stays with each terminal until its session is
    /// gone and with each detached child until its wait completes.
    lasting_slots: Arc<Semaphore>,
    lasting_budget: usize,
    /// Detached commands found again past a bound lowered since they
    /// started, each in line for a lasting slot ahead of any new one.
    lasting_owed: Arc<std::sync::atomic::AtomicUsize>,
    /// Whether the machine's load lets a new command start, as make's
    /// `-l`; see `admits`. None is no gate.
    load: Option<watch::Receiver<bool>>,
    /// Set when a turn parks on the load gate, so the daemon looks for
    /// parked turns to wake only while some may be there.
    load_parked: Arc<std::sync::atomic::AtomicBool>,
    /// The line of background commands waiting at the load gate, in the
    /// order they came: a fair lock its first holds while it waits, so a
    /// later one never takes a slot ahead of it.
    load_line: Arc<tokio::sync::Mutex<()>>,
    /// Running terminals, by proc handle, each its bot's own.
    #[cfg(unix)]
    terminals: terminal::Terminals,
    /// Set once as the daemon stops: background commands still running
    /// end then rather than outlive it.
    stopping: Arc<watch::Sender<bool>>,
    /// The ends of background commands being recorded, which the daemon's
    /// stop waits for: see [`Registry::recording`].
    recording: Arc<Recording>,
    /// Background commands running, by proc handle, each with what stops
    /// it when its agent kills it, and whose it is once it counts toward
    /// its bot's share.
    stops: Arc<std::sync::Mutex<Stops>>,
    /// Counts pulls of the cord: background commands running or waiting
    /// for a slot at one end then.
    pulls: Arc<watch::Sender<u64>>,
    credentials: Credentials,
    environment: Arc<Vec<(String, String)>>,
    /// What the daemon keeps that a sandbox leaves alone or lets through.
    daemon: Arc<Daemon>,
    /// Request encodings per (family, selection); see `encoded`.
    encodings: Encodings,
    /// Bytes of tool output being made into results off the runtime at
    /// once; see `off_runtime`.
    heavy: Arc<Semaphore>,
    /// How a bot's own tools reach the daemon, as that bot ([`Agents`]).
    requests: Option<Requests>,
}
/// A request made of the daemon as bot `bot_id`, answered as a request on
/// that bot's own socket is: the answer, or the daemon's refusal.
pub type Requests = Arc<
    dyn Fn(
            i64,
            serde_json::Value,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<serde_json::Value>> + Send>>
        + Send
        + Sync,
>;
type Encodings = Arc<std::sync::Mutex<HashMap<(Family, String), Arc<RawValue>>>>;
/// What a file that is not text holds, named by its first bytes, as `file`
/// would: a NUL in its first 8 KiB marks one as binary, as git decides.
fn binary(bytes: &[u8]) -> Option<&'static str> {
    const KINDS: [(&[u8], &str); 6] = [
        (b"\x89PNG", "a PNG image"),
        (b"\xff\xd8\xff", "a JPEG image"),
        (b"GIF8", "a GIF image"),
        (b"%PDF", "a PDF"),
        (b"PK\x03\x04", "a zip archive"),
        (b"\x7fELF", "an executable"),
    ];
    if let Some((_, kind)) = KINDS.iter().find(|(magic, _)| bytes.starts_with(magic)) {
        return Some(kind);
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        return Some("a WebP image");
    }
    bytes[..bytes.len().min(8192)]
        .contains(&0)
        .then_some("a binary file")
}

/// A process slot, held while a command or a sandbox's helper runs.
pub type Slot = tokio::sync::OwnedSemaphorePermit;

/// A background command's admission: a slot taken at once when one was
/// free, otherwise a counted place in line released when it gets a slot
/// or is dropped before starting.
pub struct Queued {
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
    pending: Option<Arc<std::sync::atomic::AtomicUsize>>,
}
/// A foreground command's place in the running count: taken when it
/// starts and given up once, when it ends or when [`lift`](Self::lift)
/// moves it to the background, whichever comes first. A place lifted
/// before its command starts is never taken.
#[derive(Clone)]
pub struct Place {
    /// `WAITING`, then `COUNTED` while it holds its place, then `LEFT`.
    state: Arc<std::sync::atomic::AtomicU8>,
    count: Arc<std::sync::atomic::AtomicUsize>,
    /// The command's newest output, which a client may look at once it
    /// yields to the background.
    peek: Peek,
}
const WAITING: u8 = 0;
const COUNTED: u8 = 1;
const LEFT: u8 = 2;
impl Place {
    /// The command's newest output, as it writes it.
    pub fn peek(&self) -> Peek {
        self.peek.clone()
    }
    /// The command now runs as a background process, which the store counts.
    pub fn lift(&self) {
        if self.state.swap(LEFT, std::sync::atomic::Ordering::AcqRel) == COUNTED {
            self.count
                .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    fn take(&self) -> Taken {
        use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed};
        if (self
            .state
            .compare_exchange(WAITING, COUNTED, AcqRel, Acquire))
        .is_ok()
        {
            self.count.fetch_add(1, Relaxed);
        }
        Taken(self.clone())
    }
}
/// A taken [`Place`], given up when dropped unless lifted first.
struct Taken(Place);
impl Drop for Taken {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed};
        let place = &self.0;
        if (place.state.compare_exchange(COUNTED, LEFT, AcqRel, Acquire)).is_ok() {
            place.count.fetch_sub(1, Relaxed);
        }
    }
}
impl Drop for Queued {
    fn drop(&mut self) {
        if let Some(pending) = &self.pending {
            pending.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}
/// Variables that never reach a shell's environment: the daemon's own
/// keys and configuration, and what `[shell_environment_policy]` excludes.
/// Shared, so a provider bound while the daemon runs withholds its key's
/// variable from then on. What a command prints is shown as it printed it,
/// as Codex shows a command's output.
#[derive(Clone, Default)]
pub struct Credentials(Arc<std::sync::RwLock<Vec<String>>>);

/// Whether a variable's `name` matches `pattern`: `*` any run of
/// characters and `?` any one, in any ASCII case, as Codex matches its
/// shell environment excludes.
pub fn name_matches(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().map(|c| c.to_ascii_lowercase()).collect();
    let name: Vec<char> = name.chars().map(|c| c.to_ascii_lowercase()).collect();
    let (mut p, mut n) = (0, 0);
    // The last `*` seen, and where in the name its run ends so far.
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        match pattern.get(p) {
            Some('*') => {
                star = Some((p, n));
                p += 1;
            }
            Some(&c) if c == '?' || c == name[n] => {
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
    pattern[p..].iter().all(|c| *c == '*')
}

impl Credentials {
    /// Keep the variable `name` out of shell environments.
    pub fn withhold(&self, name: &str) {
        let mut names = self.0.write().unwrap_or_else(|e| e.into_inner());
        if !names.iter().any(|existing| existing == name) {
            names.push(name.to_owned());
        }
    }
    pub fn names(&self) -> Vec<String> {
        self.0.read().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// A stream decoded piece by piece exactly as it would be decoded whole: a
/// character cut at a piece's end waits for the rest of it, so how the
/// stream is cut never changes what is read.
#[derive(Default)]
pub struct Decoding {
    /// Read and not yet decoded.
    held: Vec<u8>,
}

impl Decoding {
    /// `bytes`, the stream's next, and what before them was held: as much
    /// as can be told now, as text.
    pub fn feed(&mut self, bytes: &[u8]) -> String {
        self.held.extend_from_slice(bytes);
        let whole = self.held.len() - unfinished_char(&self.held);
        let rest = self.held.split_off(whole);
        text_of(std::mem::replace(&mut self.held, rest))
    }

    /// As `feed`, taking `bytes` to tell in place when nothing was held
    /// before them, as is usual: no copy of them is made.
    pub fn feed_owned(&mut self, mut bytes: Vec<u8>) -> String {
        if !self.held.is_empty() {
            return self.feed(&bytes);
        }
        let whole = bytes.len() - unfinished_char(&bytes);
        self.held.extend_from_slice(&bytes[whole..]);
        bytes.truncate(whole);
        text_of(bytes)
    }

    /// Begin again after a gap in the stream: what was held no longer
    /// bears on what comes next.
    pub fn restart(&mut self) {
        self.held.clear();
    }

    /// What is still held, at the stream's end, as text.
    pub fn finish(self) -> String {
        text_of(self.held)
    }
}

/// `bytes` as text, any byte that is no UTF-8 shown as U+FFFD.
fn text_of(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned())
}

/// How many of `bytes`' last bytes begin a UTF-8 character that more
/// bytes would finish.
fn unfinished_char(bytes: &[u8]) -> usize {
    for back in 1..=bytes.len().min(3) {
        let lead = bytes[bytes.len() - back];
        if lead & 0xC0 == 0x80 {
            continue;
        }
        let needs = match lead {
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            _ => return 0,
        };
        let begun = std::str::from_utf8(&bytes[bytes.len() - back..])
            .err()
            .is_some_and(|error| error.error_len().is_none());
        return if needs > back && begun { back } else { 0 };
    }
    0
}

/// What the daemon writes in place of a provider's key in an error's
/// detail it reports: named as its own, so no one reads it as the
/// provider masking what it sent.
pub const REDACTED: &str = "[redacted by agent]";

/// What an agent asks of the daemon with its own tools: what its shell's
/// `agent` would send, made as that agent and held to what the bot's own
/// socket allows it.
#[derive(Debug, Clone, PartialEq)]
pub enum Agents {
    /// A message to `to`.
    Send {
        to: String,
        message: String,
        /// `{"bot","message","reply"?}`, as `submit` takes them.
        quotes: Vec<serde_json::Value>,
        /// The number of a message this bot sent `to` that this one
        /// replaces.
        replaces: Option<i64>,
        /// The JSON Schema the reply of the turn it starts follows.
        schema: Option<serde_json::Value>,
        request_id: Option<String>,
    },
    /// Agents by name, their records, the tokens their turns spent, or
    /// the calls waiting on an approval.
    List {
        name: Option<String>,
        running: bool,
        /// Closed agents too.
        closed: bool,
        approvals: bool,
        /// Each agent's record.
        record: bool,
        /// The tokens spent by turns started in this window, in Unix ms.
        usage: Option<(i64, Option<i64>)>,
        /// Only agents whose metadata holds this one key with this value.
        metadata: Option<serde_json::Map<String, serde_json::Value>>,
        after: serde_json::Value,
        limit: usize,
    },
    /// Pull the cord on every agent.
    Pause { reason: String },
    /// A new agent this one makes, sent `message` as its first.
    Spawn {
        name: String,
        message: String,
        /// Its instructions, as given; else composed for its folder: the
        /// preamble, the folder's AGENTS.md files, skills and memory.
        instructions: Option<String>,
        /// The role those are composed in.
        profile: Option<String>,
        model: Option<String>,
        effort: Option<String>,
        /// From a copy of this agent's conversation, rather than fresh.
        fork: bool,
        /// The rest of what `create` (or, with `fork`, `fork`) takes, by
        /// its names, as the model gave them: the daemon checks each.
        made: serde_json::Map<String, serde_json::Value>,
        /// Settings over this agent's own.
        settings: Option<serde_json::Map<String, serde_json::Value>>,
        /// Copied after the first message.
        quotes: Vec<serde_json::Value>,
        /// The first turn's token cap.
        turn_budget_tokens: Option<u64>,
        /// The JSON Schema the reply of its first turn follows.
        schema: Option<serde_json::Value>,
        request_id: Option<String>,
    },
    /// Close agents of this one's tree: by name, by names, or a pattern's.
    Close {
        name: Option<String>,
        names: Option<Vec<String>>,
        no_turn_since_ms: Option<i64>,
        after: Option<String>,
        limit: Option<usize>,
    },
    /// Stop the turn another agent of this one's tree runs, if any.
    Interrupt { name: String },
}

/// A quote's handle, `BOT/N` or `BOT/N:reply`, as `submit` takes it.
fn quote(handle: &str) -> Result<serde_json::Value> {
    let (handle, reply) = match handle.strip_suffix(":reply") {
        Some(handle) => (handle, true),
        None => (handle, false),
    };
    let parsed = handle.rsplit_once('/').and_then(|(bot, message)| {
        let message = message.parse::<i64>().ok().filter(|message| *message > 0)?;
        (!bot.is_empty() && !bot.contains(':')).then_some((bot, message))
    });
    let Some((bot, message)) = parsed else {
        return fail_with(
            "invalid_tool_arguments",
            format!("{handle:?} is no BOT/N or BOT/N:reply"),
        );
    };
    let mut quote = json!({"bot":bot,"message":message});
    if reply {
        quote["reply"] = json!(true);
    }
    Ok(quote)
}

pub enum Prepared {
    Echo(String),
    /// Each command runs in `workdir` when its call names one, read
    /// against the turn's folder ([`Prepared::folder`]), as Codex's do.
    Shell {
        command: String,
        /// `None` runs it until it exits: a background command given no
        /// `timeout_ms`, as Codex's unified exec runs one.
        timeout_ms: Option<u64>,
        background: bool,
        workdir: Option<String>,
    },
    /// A command in its own session that outlives the turn and the
    /// daemon, on a proc handle. Resolved by the runtime; the registry
    /// starts one untracked.
    Detach {
        command: String,
        workdir: Option<String>,
    },
    /// A command in a terminal its bot types into, on a proc handle.
    /// Resolved by the runtime, never by the registry.
    Terminal {
        command: String,
        yield_ms: u64,
        workdir: Option<String>,
    },
    /// Input for a bot's terminal, or its end. Resolved by the runtime,
    /// never by the registry.
    WriteStdin {
        handle: i64,
        chars: String,
        yield_ms: Option<u64>,
        kill: bool,
    },
    /// Resolved by the runtime, never by the registry.
    History {
        /// Another agent's, or the caller's own when `None`.
        bot: Option<String>,
        /// `None` lists the agent's newest turns.
        turn: Option<i64>,
        /// A message handle, `BOT/N`, in place of `bot` and `turn`: the
        /// turn that took that message in.
        handle: Option<String>,
        offset: u64,
    },
    /// The audit trail, every agent's or `query.bot`'s. Resolved by the
    /// runtime, never by the registry.
    HistoryAudit(crate::store::audit::Query),
    /// Resolved by the runtime, never by the registry.
    HistorySearch {
        /// Another agent's, or the caller's own when `None`.
        bot: Option<String>,
        query: String,
        /// Search the turns before this one.
        before: Option<i64>,
    },
    /// A request the bot makes of the daemon as itself. Resolved by the
    /// runtime, never by the registry.
    Agents(Agents),
    /// Resolved by the runtime, never by the registry.
    Wait {
        handles: Vec<String>,
        timeout_ms: Option<u64>,
        any: bool,
        /// Each `proc:N` handle is stopped first, as `write_stdin` with
        /// `kill` stops it, and the wait returns how it ended.
        terminate: bool,
    },
    /// A page the daemon fetches.
    WebFetch(reqwest::Url),
    /// A `web.run` call's commands, which the bot's provider answers.
    /// Resolved by the runtime, never by the registry.
    WebSearch(String),
    /// A client's declared tool, whose call that fits gets this result.
    /// Resolved by the runtime, never by the registry.
    Declared(String),
    Read {
        source: ReadSource,
        offset: usize,
        limit: usize,
    },
    Write {
        path: String,
        content: String,
    },
    ApplyPatch(Patch),
    Edit {
        path: String,
        old: String,
        new: String,
        replace_all: bool,
    },
}

impl Prepared {
    /// The folder a command runs in: `workdir` read against the turn's
    /// `folder`, or that folder.
    pub fn folder(folder: &Path, workdir: Option<&str>) -> PathBuf {
        workdir.map_or_else(|| folder.to_path_buf(), |workdir| folder.join(workdir))
    }
}

/// What a `read` call reads: a workspace file, or a retained tool output
/// that only the runtime can fetch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadSource {
    Path(String),
    Artifact {
        turn: i64,
        call_id: String,
        stream: String,
    },
    /// A recorded tool result, whole: what an elided result's stub names.
    Result {
        node: i64,
    },
}
impl ReadSource {
    /// `TURN/CALL_ID/STREAM`, the reference a truncated result lists, or
    /// `result/NODE`, the one an elided result gives.
    pub fn parse_artifact(text: &str) -> Result<ReadSource> {
        if let Some(node) = text.strip_prefix("result/")
            && let Ok(node) = node.parse::<i64>()
            && node > 0
        {
            return Ok(ReadSource::Result { node });
        }
        // A daemon step's call id is `CALL/STEP`: the stream is the last
        // part, the turn the first.
        if let Some((turn, rest)) = text.split_once('/')
            && let Some((call_id, stream)) = rest.rsplit_once('/')
            && let Ok(turn) = turn.parse::<i64>()
            && turn > 0
            && !call_id.is_empty()
            && matches!(stream, "stdout" | "stderr" | "text")
        {
            return Ok(ReadSource::Artifact {
                turn,
                call_id: call_id.into(),
                stream: stream.into(),
            });
        }
        crate::fail_with("invalid_artifact_reference", text)
    }
}

/// Files in a bot's outputs folder that hold an outcome's cut streams
/// whole: each stream's name and the file's path. Until the store records
/// them they are the outcome's own and go with it, as a temporary file goes
/// unless it is kept: an outcome dropped before its record, by a stopped
/// turn or a write that failed, removes them, wherever it waited. Copies
/// share them; the last one dropped unrecorded removes them. None, the
/// usual case, allocates nothing.
#[derive(Debug, Default, Clone)]
pub struct Files(Option<std::sync::Arc<Owned>>);
#[derive(Debug)]
struct Owned {
    files: Vec<(&'static str, String)>,
    recorded: std::sync::atomic::AtomicBool,
}
impl Files {
    pub fn new(files: Vec<(&'static str, String)>) -> Self {
        Self((!files.is_empty()).then(|| {
            std::sync::Arc::new(Owned {
                files,
                recorded: Default::default(),
            })
        }))
    }
    /// These and `other`'s, as one: the files removed together unless the
    /// store records them.
    pub fn join(self, other: Files) -> Files {
        match (self.0, other.0) {
            (None, files) | (files, None) => Files(files),
            (Some(first), Some(second)) => {
                let files = (first.files.iter().chain(&second.files).cloned()).collect();
                // Their removal is the joined set's now.
                for owned in [&first, &second] {
                    owned
                        .recorded
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                }
                Files::new(files)
            }
        }
    }
    /// The store's record names them now: they last as it does.
    pub fn recorded(&self) {
        if let Some(owned) = &self.0 {
            owned
                .recorded
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
}
impl std::ops::Deref for Files {
    type Target = [(&'static str, String)];
    fn deref(&self) -> &Self::Target {
        self.0.as_deref().map_or(&[], |owned| &owned.files)
    }
}
impl Drop for Owned {
    // Dropped wherever its outcome goes, the runtime thread too, so the
    // removal runs on a blocking worker when there is one.
    fn drop(&mut self) {
        if *self.recorded.get_mut() {
            return;
        }
        let files: Vec<String> = self.files.drain(..).map(|(_, file)| file).collect();
        let remove = move || {
            for file in &files {
                let _ = std::fs::remove_file(file);
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(remove)),
            Err(_) => remove(),
        }
    }
}

/// Model-facing result text plus any full outputs that were truncated.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub output: String,
    pub artifacts: Vec<(&'static str, crate::store::Retained)>,
    /// Retained streams written whole to a file in the bot's outputs
    /// folder, in place of a copy in the store: each one's path.
    pub files: Files,
    /// What follows the output, in order: an image file read's picture, or
    /// the pictures, and the words between them, a client answered with.
    pub parts: Vec<crate::codec::Part>,
    /// The call failed: an error, or a command that did not succeed. Set by
    /// whoever ran it, never read back from the output's text.
    pub failed: bool,
    /// Retained streams that no copy holds whole: each one's name and how
    /// many of its bytes none holds. Not recorded: what it says is for the
    /// call's own reply.
    pub dropped: Vec<(&'static str, u64)>,
    /// The result carries the end mark, as Pi's `terminate`: a round whose
    /// every result carries it ends the turn with no further model call.
    /// Only a result that did not fail carries it.
    pub ends_turn: bool,
    /// What the daemon measured of the call, kept with its end's event.
    pub metrics: Option<Metrics>,
}

/// What the daemon measured of a call, for whoever weighs where the time
/// goes: kept on the event its end writes, never part of its result.
#[derive(Debug, Clone, Copy)]
pub enum Metrics {
    /// A command: how long it waited for a process slot (its sandbox's
    /// hold and a script's line included), how long its spawn and cleanup
    /// around the run took, how long it ran, and when it ended, so its
    /// event says how long its result took to reach the store.
    Command {
        queued: Duration,
        start: Duration,
        run: Duration,
        ended: std::time::Instant,
    },
    /// A wait: how many of its handles were commands and messages, and
    /// what ended it: `resolved`, `first` (with `any`), `terminate`,
    /// `steer`, `timeout`, or `yield` (the 10 s of a wait given no time
    /// on calls that yielded).
    Wait {
        procs: usize,
        messages: usize,
        ended: &'static str,
    },
}
impl Metrics {
    /// As its event keeps it, as of now.
    pub fn to_json(self) -> serde_json::Value {
        let ms = |time: Duration| time.as_millis() as u64;
        match self {
            Metrics::Command {
                queued,
                start,
                run,
                ended,
            } => json!({"queued_ms":ms(queued),"start_ms":ms(start),"run_ms":ms(run),
                "write_ms":ms(ended.elapsed())}),
            Metrics::Wait {
                procs,
                messages,
                ended,
            } => json!({"procs":procs,"messages":messages,"ended":ended}),
        }
    }
}
impl Outcome {
    /// The pictures among its parts.
    pub fn images(&self) -> impl Iterator<Item = &crate::codec::Image> {
        self.parts.iter().filter_map(crate::codec::Part::image)
    }
    /// All its words: the output, then each text part on its own line.
    pub fn words(&self) -> std::borrow::Cow<'_, str> {
        let mut words = std::borrow::Cow::Borrowed(self.output.as_str());
        for part in &self.parts {
            if let crate::codec::Part::Text { text } = part {
                let joined = words.to_mut();
                if !joined.is_empty() {
                    joined.push('\n');
                }
                joined.push_str(text);
            }
        }
        words
    }
    pub fn text(output: String) -> Self {
        Self {
            output,
            artifacts: Vec::new(),
            files: Files::default(),
            parts: Vec::new(),
            failed: false,
            dropped: Vec::new(),
            ends_turn: false,
            metrics: None,
        }
    }
}

/// The shell's fields for leaving the sandbox, as Codex describes them,
/// shown only to a bot that has one.
fn escalation(parameters: &mut serde_json::Value) {
    let properties = &mut parameters["properties"];
    properties["sandbox_permissions"] = json!({"type":"string",
        "enum":["use_default","require_escalated"],
        "description":"Sandbox permissions for the command. Set to \"require_escalated\" to request running without sandbox restrictions; defaults to \"use_default\"."});
    properties["justification"] = json!({"type":"string",
        "description":"Only set if sandbox_permissions is \"require_escalated\". Request approval from the user to run this command outside the sandbox. Phrased as a simple question that summarizes the purpose of the command as it relates to the task at hand - e.g. 'Do you want to fetch and pull the latest version of this git branch?'"});
    // Codex's field; when to propose one and how broad is the client's to say.
    properties["prefix_rule"] = json!({"type":"array","items":{"type":"string"},
        "description":"Reusable approval prefix for `command`, only with `sandbox_permissions: \"require_escalated\"`; for example [\"git\", \"pull\"]."});
}

impl Registry {
    /// Every tool this build knows: what a daemon registers at start. Which
    /// of them a bot may call is the bot's own, chosen at creation.
    pub fn all() -> Result<Self> {
        Self::new(if cfg!(unix) {
            "echo,shell,read,write,edit,apply_patch,wait,history,web_search,web_fetch,write_stdin,send_message,list_agents,pause_agents,spawn_agent,close_agent,interrupt_agent"
        } else {
            "echo,read,write,edit,apply_patch,wait,history,web_search,web_fetch,send_message,list_agents,pause_agents,spawn_agent,close_agent,interrupt_agent"
        })
    }
    pub fn new(names: &str) -> Result<Self> {
        let mut tools = Vec::new();
        for name in names.split(',') {
            let tool = Tool::parse(name).ok_or(Error::new("unsupported_tool_set"))?;
            if tools.contains(&tool) {
                return fail("unsupported_tool_set");
            }
            if matches!(tool, Tool::Shell | Tool::WriteStdin) && !cfg!(unix) {
                return fail("shell_platform_unsupported");
            }
            tools.push(tool);
        }
        Ok(Self {
            tools,
            slots: Arc::new(Semaphore::new(DEFAULT_PROCESS_BUDGET)),
            budget: DEFAULT_PROCESS_BUDGET,
            load: None,
            load_parked: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            load_line: Arc::default(),
            pending: Arc::default(),
            foreground: Arc::default(),
            lasting_slots: Arc::new(Semaphore::new(default_lasting())),
            lasting_budget: default_lasting(),
            lasting_owed: Arc::default(),
            #[cfg(unix)]
            terminals: Arc::default(),
            stopping: Arc::new(watch::Sender::new(false)),
            recording: Arc::default(),
            stops: Arc::default(),
            pulls: Arc::new(watch::Sender::new(0)),
            credentials: Credentials::default(),
            environment: Arc::new(Vec::new()),
            daemon: Arc::default(),
            encodings: Arc::default(),
            heavy: Arc::new(Semaphore::new(heavy_bytes())),
            requests: None,
            spawn_models: Arc::from(""),
        })
    }
    /// A bot's selection must name registered tools, each once.
    pub fn validate(&self, names: &[String]) -> Result<()> {
        for (index, name) in names.iter().enumerate() {
            let tool =
                Tool::parse(name).ok_or_else(|| Error::with("unsupported_tool_set", name))?;
            if !self.tools.contains(&tool) || names[..index].contains(name) {
                return fail_with("unsupported_tool_set", name);
            }
        }
        Ok(())
    }
    /// The request encoding of a bot's tools for one family, its declared
    /// tools after the daemon's, shared by every bot with the same
    /// selection: definitions live once in the registry and encodings once
    /// per distinct selection, never per bot or turn.
    pub fn encoded(
        &self,
        family: Family,
        grammars: bool,
        names: &[String],
        declared: &ToolList,
        hidden: &[String],
        sandboxed: bool,
    ) -> Result<Arc<RawValue>> {
        let mut key = (family, names.join(","));
        if grammars {
            key.1.push_str("\0grammars");
        }
        if sandboxed {
            key.1.push_str("\0sandboxed");
        }
        // A list by its digest: one encoding for every bot that holds it,
        // and nothing serialized to find it.
        if let Some(digest) = declared.digest() {
            key.1.push('\0');
            key.1.push_str(digest);
        }
        // Declared tools its model is not shown, callable only as steps.
        if !hidden.is_empty() {
            key.1.push_str("\0hidden:");
            key.1.push_str(&hidden.join(","));
        }
        if let Some(found) = self.encodings.lock().unwrap().get(&key) {
            return Ok(found.clone());
        }
        let schemas: Vec<ToolSchema> = names
            .iter()
            .filter_map(|name| Tool::parse(name))
            // Search is declared by the provider, as it offers it.
            .filter(|tool| self.tools.contains(tool) && *tool != Tool::WebSearch)
            .map(|tool| self.schema_of(tool))
            .map(|mut schema| {
                if sandboxed && schema.name == "shell" {
                    escalation(&mut schema.parameters);
                }
                schema
            })
            .chain(
                (declared.iter())
                    .filter(|tool| !hidden.contains(&tool.name))
                    .map(|tool| ToolSchema {
                        name: tool.name.clone().into(),
                        description: match &tool.description_sandboxed {
                            Some(text) if sandboxed => text.clone().into(),
                            _ => tool.description.clone().into(),
                        },
                        parameters: tool.parameters.clone(),
                        grammar: tool.grammar.clone().map(Into::into),
                    }),
            )
            .collect();
        let encoded: Arc<RawValue> = Arc::from(RawValue::from_string(serde_json::to_string(
            &family.tools(&schemas, grammars),
        )?)?);
        let mut encodings = self.encodings.lock().unwrap();
        // Fleets share a few selections; a flood of distinct ones is served
        // without being remembered.
        if encodings.len() < 256 {
            encodings.insert(key, encoded.clone());
        }
        Ok(encoded)
    }
    /// Bound on terminals and detached commands still running, together,
    /// daemon-wide; ended ones stop counting. Zero removes the bound.
    pub fn with_lasting_budget(mut self, budget: usize) -> Self {
        self.lasting_budget = budget.min(Semaphore::MAX_PERMITS);
        // Unbounded, every one still holds a permit, so `stats` counts them.
        self.lasting_slots = Arc::new(Semaphore::new(match self.lasting_budget {
            0 => Semaphore::MAX_PERMITS,
            budget => budget,
        }));
        self
    }
    /// A lasting process's permit, or `lasting_limit` naming what holds
    /// them all. Nothing waits for one: a turn is never left in a line.
    fn lasting(&self) -> Result<Option<tokio::sync::OwnedSemaphorePermit>> {
        self.lasting_slots.clone().try_acquire_owned().map(Some).map_err(|_| {
            let (held, terminals) = (self.lasting_running(), self.terminals_running());
            Error::with(
                "lasting_limit",
                format!(
                    "{held} lasting processes are running, the daemon's bound (--max-lasting {}): {terminals} terminals and {} detached commands; end one first",
                    self.lasting_budget,
                    held.saturating_sub(terminals)
                ),
            )
        })
    }
    /// The lasting slot of a detached command found again: a free one, or
    /// with none free, its place in line for the next one freed, which it
    /// takes before any new command can, counted as running meanwhile. A
    /// bound lowered while it ran so holds new ones back until enough end.
    #[cfg(unix)]
    fn lasting_found(&self) -> Box<dyn Send> {
        if let Ok(permit) = self.lasting_slots.clone().try_acquire_owned() {
            return Box::new(permit);
        }
        struct Owed(Arc<std::sync::atomic::AtomicUsize>);
        impl Drop for Owed {
            fn drop(&mut self) {
                self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        struct Waiting(tokio::task::JoinHandle<()>);
        impl Drop for Waiting {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        self.lasting_owed
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (slots, owed) = (self.lasting_slots.clone(), Owed(self.lasting_owed.clone()));
        Box::new(Waiting(tokio::spawn(async move {
            let permit = slots.acquire_owned().await;
            drop(owed);
            // Held until the command ends, which aborts this.
            let _permit = permit;
            std::future::pending::<()>().await;
        })))
    }
    /// Bound on simultaneously running child processes. Waiting never counts.
    /// Zero removes the bound; the operating system is then the only limit.
    pub fn with_process_budget(mut self, budget: usize) -> Self {
        self.budget = budget.min(Semaphore::MAX_PERMITS);
        self.slots = Arc::new(Semaphore::new(if budget == 0 {
            Semaphore::MAX_PERMITS
        } else {
            self.budget
        }));
        self
    }
    /// Hold new commands back while the 1-minute load average is at
    /// `limit` or over it and one of the daemon's commands is running, as
    /// make's `-l` holds jobs: never while none is, so a busy machine
    /// slows the fleet and never stops it, and the process budget stays
    /// the bound behind it. One thread reads the load each second for
    /// every waiter, which holds nothing as it waits. Zero is no gate.
    pub fn with_load_gate(mut self, limit: f64) -> Self {
        if !(limit > 0.0 && limit.is_finite()) {
            self.load = None;
            return self;
        }
        let (gate, open) = watch::channel(true);
        let started = std::thread::Builder::new()
            .name("load-gate".into())
            .spawn(move || {
                // Every waiter is woken each second the gate is shut, to
                // look again at whether a command is still running.
                while !gate.is_closed() {
                    std::thread::sleep(Duration::from_secs(1));
                    let below = load_average().is_none_or(|load| load < limit);
                    gate.send_modify(|open| *open = below);
                }
            });
        self.load = started.is_ok().then_some(open);
        self
    }
    /// The load gate, read from `readings` instead of its own thread: the
    /// same gate, for a caller that reads the load itself.
    pub fn with_load_readings(mut self, readings: watch::Receiver<bool>) -> Self {
        self.load = Some(readings);
        self
    }
    /// Terminals and detached commands running now, together: the lasting
    /// slots in use, whatever `--max-lasting` bounds them at.
    pub fn lasting_running(&self) -> usize {
        let bound = match self.lasting_budget {
            0 => Semaphore::MAX_PERMITS,
            budget => budget,
        };
        bound.saturating_sub(self.lasting_slots.available_permits())
            + self.lasting_owed.load(std::sync::atomic::Ordering::Relaxed)
    }
    /// Terminals running now, of the lasting slots in use.
    pub fn terminals_running(&self) -> usize {
        #[cfg(unix)]
        return self
            .terminals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        #[cfg(not(unix))]
        0
    }
    /// Whether the load gate is shut, the load at its limit or over it, as
    /// last read; none without a gate. Shut, it holds new commands back
    /// only while one of the daemon's runs.
    pub fn load_shut(&self) -> Option<bool> {
        self.load.as_ref().map(|open| !*open.borrow())
    }
    /// Commands of the daemon's running now.
    pub fn running(&self) -> usize {
        let bound = match self.budget {
            0 => Semaphore::MAX_PERMITS,
            budget => budget,
        };
        bound.saturating_sub(self.slots.available_permits())
    }
    /// Whether the load gate lets a command start now, beside `holding`
    /// of the daemon's commands that are this one's own slots.
    pub fn admits(&self) -> bool {
        self.admits_beside(0)
    }
    fn admits_beside(&self, holding: usize) -> bool {
        self.load
            .as_ref()
            .is_none_or(|open| *open.borrow() || self.running() <= holding)
    }
    /// The load gate's readings, one a second while it is set: `true`
    /// while the load is under its limit. None is no gate.
    pub fn load_gate(&self) -> Option<watch::Receiver<bool>> {
        self.load.clone()
    }
    /// A turn parked on the load gate: the daemon looks for it at the
    /// gate's next reading that lets one start.
    pub fn note_load_park(&self) {
        self.load_parked
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
    /// Whether a turn may have parked on the load gate since the last look,
    /// clearing the mark; a daemon starts with it set, for parks from
    /// before a restart.
    pub fn take_load_parked(&self) -> bool {
        self.load_parked
            .swap(false, std::sync::atomic::Ordering::Relaxed)
    }
    /// Wait until the load gate lets a command start, then take a process
    /// slot, and look again with the slot held: one that waited for its
    /// slot while the gate shut gives it back and waits again. Waiters go
    /// in the order they came, one at a time at the gate. A background
    /// command waits here holding no turn; a turn's foreground command
    /// parks before it gets here instead.
    async fn admitted_slot(
        &self,
    ) -> std::result::Result<tokio::sync::OwnedSemaphorePermit, tokio::sync::AcquireError> {
        let Some(open) = &self.load else {
            return self.slots.clone().acquire_owned().await;
        };
        let mut open = open.clone();
        let _first = self.load_line.lock().await;
        loop {
            while !*open.borrow_and_update() && self.running() > 0 {
                // A gate that stopped reading lets everything through.
                if open.changed().await.is_err() {
                    return self.slots.clone().acquire_owned().await;
                }
            }
            let slot = self.slots.clone().acquire_owned().await?;
            if self.admits_beside(1) {
                return Ok(slot);
            }
        }
    }
    /// How many of one bot's calls may run together: `cap` at most, and
    /// no more than half the process budget, so one bot's wide round
    /// leaves room for the others.
    pub fn wide(&self, cap: usize) -> usize {
        match self.budget {
            0 => cap,
            budget => cap.min(budget / 2).max(1),
        }
    }
    /// A process slot now, when one is free, for a caller that keeps its
    /// own line and hands the slot to the command it starts.
    pub fn try_slot(&self) -> Option<Slot> {
        self.slots.clone().try_acquire_owned().ok()
    }
    /// A process slot once one is free, waiting in the semaphore's fair
    /// line beside the turns' own commands; none once it is closed.
    pub fn slot(&self) -> impl Future<Output = Option<Slot>> + Send + 'static {
        let slots = self.slots.clone();
        async move { slots.acquire_owned().await.ok() }
    }
    /// Take a place in line for a background command, or refuse when as many
    /// are already waiting as may run: a counter and a comparison, so a fleet
    /// cannot accumulate an invisible backlog behind the process bound.
    pub fn queue(&self) -> Result<Queued> {
        use std::sync::atomic::Ordering::Relaxed;
        // A free slot is taken here, not in the task, so the line counts
        // only commands that truly wait; the semaphore is fair, and none
        // waits at the load gate, so this never overtakes a waiter.
        if let Ok(_line) = self.load_line.try_lock()
            && self.admits()
            && let Ok(permit) = self.slots.clone().try_acquire_owned()
        {
            return Ok(Queued {
                permit: Some(permit),
                pending: None,
            });
        }
        if self.budget != 0 && self.pending.load(Relaxed) >= self.budget {
            return fail("capacity_exhausted");
        }
        self.pending.fetch_add(1, Relaxed);
        Ok(Queued {
            permit: None,
            pending: Some(self.pending.clone()),
        })
    }
    /// Background commands accepted but not yet running, for `stats`.
    pub fn pending(&self) -> usize {
        self.pending.load(std::sync::atomic::Ordering::Relaxed)
    }
    /// Foreground commands running now, each holding a process slot; one
    /// moved to the background has left this count for the store's.
    pub fn foreground_running(&self) -> usize {
        self.foreground.load(std::sync::atomic::Ordering::Relaxed)
    }
    /// A foreground command's place in
    /// [`foreground_running`](Self::foreground_running), handed to
    /// [`foreground`](Self::foreground).
    pub fn place(&self) -> Place {
        Place {
            state: Arc::default(),
            count: self.foreground.clone(),
            peek: Peek::default(),
        }
    }
    /// Variables added to every shell child, such as the store and binary
    /// paths a bot needs to delegate through the same daemon.
    pub fn with_environment(mut self, environment: Vec<(String, String)>) -> Self {
        self.environment = Arc::new(environment);
        self
    }
    /// Share a set of withheld variables that others may add to later, such
    /// as a provider bound while the daemon runs: the named variables are
    /// removed from shell environments.
    pub fn with_credentials(mut self, credentials: Credentials) -> Self {
        self.credentials = credentials;
        self
    }
    /// The daemon's store and socket, which its bots' sandboxes keep
    /// read-only and reachable.
    pub fn with_daemon(mut self, daemon: Daemon) -> Self {
        self.daemon = Arc::new(daemon);
        self
    }
    pub fn daemon(&self) -> &Daemon {
        &self.daemon
    }
    /// The models spawn_agent's model parameter names, one line each, as
    /// the person noted them; empty names none.
    pub fn with_spawn_models(mut self, models: &str) -> Self {
        self.spawn_models = Arc::from(models);
        self.encodings.lock().unwrap().clear();
        self
    }
    /// A tool's definition as this daemon shows it: spawn_agent's names
    /// the person's models.
    fn schema_of(&self, tool: Tool) -> ToolSchema {
        let mut schema = tool.schema();
        if tool == Tool::SpawnAgent && !self.spawn_models.is_empty() {
            let models = format!("The person's models:\n{}", self.spawn_models);
            schema.parameters["properties"]["model"]["description"] = json!(models);
        }
        schema
    }
    /// How bots' own tools reach the daemon ([`Agents`]).
    pub fn with_requests(mut self, requests: Requests) -> Self {
        self.requests = Some(requests);
        self
    }
    /// Make `request` of the daemon as bot `bot_id`; `agents_unavailable`
    /// in a daemon that serves no requests.
    pub async fn request(
        &self,
        bot_id: i64,
        request: serde_json::Value,
    ) -> Result<serde_json::Value> {
        match &self.requests {
            Some(requests) => requests(bot_id, request).await,
            None => fail("agents_unavailable"),
        }
    }
    pub fn names(&self) -> Vec<&'static str> {
        self.tools.iter().map(|t| t.name()).collect()
    }
    /// How many tools this registry holds: the most any selection can name.
    pub fn tool_count(&self) -> usize {
        self.tools.len()
    }
    pub fn schemas(&self) -> Vec<ToolSchema> {
        self.tools.iter().map(|t| self.schema_of(*t)).collect()
    }
    // Full access to this configured registry, within caller host permissions.
    // Validate arguments before recording intent so invalid calls never dispatch.
    pub fn prepare(&self, name: &str, args: &str) -> Result<Prepared> {
        let tool = Tool::parse(name)
            .filter(|tool| self.tools.contains(tool))
            .ok_or(Error::new("unsupported_tool"))?;
        Self::prepare_tool(tool, args)
    }

    /// A call of `tool` read as it would run, with no registry: the same
    /// for whoever reads it. Kept out of line: inlined at each caller, its
    /// size added some 650 KiB to the daemon.
    #[inline(never)]
    fn prepare_tool(tool: Tool, args: &str) -> Result<Prepared> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Echo {
            text: String,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Shell {
            command: String,
            workdir: Option<String>,
            timeout_ms: Option<u64>,
            #[serde(default)]
            background: bool,
            #[serde(default)]
            detach: bool,
            #[serde(default)]
            tty: bool,
            yield_time_ms: Option<u64>,
            /// Whether a sandboxed bot's command asks to leave its sandbox;
            /// decided before the call runs, through its gate.
            sandbox_permissions: Option<String>,
            justification: Option<String>,
            /// The command prefix the bot proposes its approver allow for
            /// good, as Codex's: the daemon only keeps it with the call.
            prefix_rule: Option<Vec<String>>,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct HistoryArgs {
            bot: Option<String>,
            turn: Option<i64>,
            handle: Option<String>,
            #[serde(default)]
            offset: u64,
            query: Option<String>,
            before: Option<i64>,
            audit: Option<AuditArgs>,
        }
        impl HistoryArgs {
            /// The paging arguments given, which a search or an audit
            /// read refuses.
            fn paging(&self) -> Vec<&'static str> {
                [
                    ("turn", self.turn.is_some()),
                    ("handle", self.handle.is_some()),
                    ("offset", self.offset != 0),
                ]
                .into_iter()
                .filter_map(|(name, given)| given.then_some(name))
                .collect()
            }
        }
        /// `a`, `a or b`, `a, b or c`.
        fn or_list(names: &[&str]) -> String {
            match names.split_last() {
                Some((last, [])) => (*last).to_owned(),
                Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
                None => String::new(),
            }
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct AuditArgs {
            kind: Option<String>,
            place: Option<String>,
            approved: Option<String>,
            access: Option<String>,
            outcome: Option<String>,
            tool: Option<String>,
            since_ms: Option<i64>,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wait {
            handles: Vec<String>,
            timeout_ms: Option<u64>,
            #[serde(default)]
            any: bool,
            #[serde(default)]
            terminate: bool,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Read {
            path: Option<String>,
            artifact: Option<String>,
            #[serde(default = "one")]
            offset: usize,
            #[serde(default = "default_limit")]
            limit: usize,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Write {
            path: String,
            content: String,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct ApplyPatch {
            input: String,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Edit {
            path: String,
            old: String,
            new: String,
            #[serde(default)]
            replace_all: bool,
        }
        fn one() -> usize {
            1
        }
        fn default_limit() -> usize {
            500
        }
        fn path(value: &str) -> Result<()> {
            if value.is_empty() || value.len() > 4096 || value.contains('\0') {
                return fail("invalid_path");
            }
            Ok(())
        }
        let invalid = |_| Error::new("invalid_tool_arguments");
        Ok(match tool {
            Tool::Echo => {
                let args: Echo = serde_json::from_str(args).map_err(invalid)?;
                if args.text.len() > PREVIEW_BYTES {
                    return fail("tool_output_limit");
                }
                Prepared::Echo(args.text)
            }
            Tool::Shell => {
                let args: Shell = serde_json::from_str(args).map_err(invalid)?;
                let invalid = if args.command.is_empty() {
                    Some("command is empty".to_owned())
                } else if args.command.contains('\0') {
                    Some("command contains a NUL byte".to_owned())
                } else if (args.workdir.as_deref())
                    .is_some_and(|workdir| workdir.len() > 4096 || workdir.contains('\0'))
                {
                    Some("workdir is a path of up to 4096 bytes, with no NUL byte".to_owned())
                } else if let Some(timeout_ms) =
                    (args.timeout_ms).filter(|t| !(1..=MAX_SHELL_TIMEOUT_MS).contains(t))
                {
                    Some(format!(
                        "timeout_ms is {timeout_ms}; it runs from 1 to {MAX_SHELL_TIMEOUT_MS}"
                    ))
                } else if args.detach && args.background {
                    Some("detach and background cannot both be set".to_owned())
                } else if args.tty && (args.detach || args.background || args.timeout_ms.is_some())
                {
                    Some(
                        "a terminal runs until it exits or is killed: tty takes no detach, background or timeout_ms"
                            .to_owned(),
                    )
                } else if args.tty
                    && args.sandbox_permissions.as_deref() == Some("require_escalated")
                {
                    // Input typed into an escaped terminal would run unjudged.
                    Some(
                        "a terminal runs in the sandbox: tty takes no require_escalated".to_owned(),
                    )
                } else if !args.tty && args.yield_time_ms.is_some() {
                    Some("yield_time_ms is for a terminal, with tty".to_owned())
                } else if args.yield_time_ms.is_some_and(|y| y > MAX_YIELD_MS) {
                    Some(format!("yield_time_ms runs from 0 to {MAX_YIELD_MS}"))
                } else if args
                    .sandbox_permissions
                    .as_deref()
                    .is_some_and(|value| !matches!(value, "use_default" | "require_escalated"))
                {
                    Some("sandbox_permissions is use_default or require_escalated".to_owned())
                } else if args.justification.is_some()
                    && args.sandbox_permissions.as_deref() != Some("require_escalated")
                {
                    Some(
                        "justification is only for sandbox_permissions require_escalated"
                            .to_owned(),
                    )
                } else if args.prefix_rule.is_some()
                    && args.sandbox_permissions.as_deref() != Some("require_escalated")
                {
                    Some("prefix_rule is only for sandbox_permissions require_escalated".to_owned())
                } else {
                    None
                };
                if let Some(detail) = invalid {
                    return fail_with("invalid_shell_arguments", detail);
                }
                // An empty one is the turn's folder, as Codex takes it.
                let workdir = args.workdir.filter(|workdir| !workdir.is_empty());
                if args.detach {
                    return Ok(Prepared::Detach {
                        command: args.command,
                        workdir,
                    });
                }
                if args.tty {
                    return Ok(Prepared::Terminal {
                        command: args.command,
                        yield_ms: args.yield_time_ms.unwrap_or(START_YIELD_MS),
                        workdir,
                    });
                }
                Prepared::Shell {
                    command: args.command,
                    // A background command holds no turn, so only a timeout
                    // its call names ends it, as Codex's unified exec does;
                    // a foreground one's moves it to the background.
                    timeout_ms: match args.background {
                        true => args.timeout_ms,
                        false => Some(args.timeout_ms.unwrap_or(DEFAULT_SHELL_TIMEOUT_MS)),
                    },
                    background: args.background,
                    workdir,
                }
            }
            Tool::History => {
                let args: HistoryArgs = serde_json::from_str(args).map_err(invalid)?;
                if args
                    .bot
                    .as_ref()
                    .is_some_and(|bot| bot.is_empty() || bot.len() > 128)
                {
                    return fail("invalid_tool_arguments");
                }
                let given = args.paging();
                if let Some(audit) = args.audit {
                    let mut given = given;
                    if args.query.is_some() {
                        given.push("query");
                    }
                    if !given.is_empty() {
                        return fail_with(
                            "invalid_tool_arguments",
                            format!("audit takes no {}", or_list(&given)),
                        );
                    }
                    if args.before.is_some_and(|before| before < 1) {
                        return fail_with("invalid_tool_arguments", "before is 1 or more");
                    }
                    let query = crate::store::audit::Query {
                        before: args.before,
                        since_ms: audit.since_ms,
                        bot: args.bot,
                        kind: audit.kind,
                        place: audit.place,
                        approved: audit.approved,
                        access: audit.access,
                        outcome: audit.outcome,
                        tool: audit.tool,
                        limit: Some(AUDIT_ROWS),
                        ..Default::default()
                    };
                    query.check()?;
                    return Ok(Prepared::HistoryAudit(query));
                }
                if let Some(query) = args.query {
                    // A search names no turn to page; the store checks the
                    // query's length.
                    if !given.is_empty() {
                        return fail_with(
                            "invalid_tool_arguments",
                            format!("query takes no {}", or_list(&given)),
                        );
                    }
                    if args.before.is_some_and(|before| before < 1) {
                        return fail_with("invalid_tool_arguments", "before is 1 or more");
                    }
                    return Ok(Prepared::HistorySearch {
                        bot: args.bot,
                        query,
                        before: args.before,
                    });
                }
                let refused = match (&args.handle, &args.bot, args.turn) {
                    _ if args.before.is_some() => Some("before is for query or audit"),
                    (Some(_), Some(_), Some(_)) => Some("handle takes no bot or turn"),
                    (Some(_), Some(_), None) => Some("handle takes no bot"),
                    (Some(_), None, Some(_)) => Some("handle takes no turn"),
                    (Some(handle), ..) if handle.len() > 256 => Some("handle is at most 256 bytes"),
                    (.., Some(..1)) => Some("turn is 1 or more"),
                    // Only another agent's turns are listed: a bot's own are in
                    // its context, and the context note numbers those left out.
                    (None, None, None) => Some("history takes a turn, bot, handle, query or audit"),
                    _ => None,
                };
                if let Some(detail) = refused {
                    return fail_with("invalid_tool_arguments", detail);
                }
                Prepared::History {
                    bot: args.bot,
                    turn: args.turn,
                    handle: args.handle,
                    offset: args.offset,
                }
            }
            Tool::WebSearch => {
                let commands: serde_json::Value = serde_json::from_str(args).map_err(invalid)?;
                if !commands.is_object() {
                    return fail("invalid_tool_arguments");
                }
                Prepared::WebSearch(args.to_owned())
            }
            Tool::WebFetch => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct WebFetch {
                    url: String,
                }
                let args: WebFetch = serde_json::from_str(args).map_err(invalid)?;
                Prepared::WebFetch(fetch::parse(&args.url)?)
            }
            Tool::WriteStdin => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct WriteStdin {
                    handle: String,
                    #[serde(default)]
                    chars: String,
                    yield_time_ms: Option<u64>,
                    #[serde(default)]
                    kill: bool,
                }
                let args: WriteStdin = serde_json::from_str(args).map_err(invalid)?;
                let handle = args
                    .handle
                    .strip_prefix("proc:")
                    .and_then(|id| id.parse::<i64>().ok())
                    .filter(|id| *id > 0 && args.handle == format!("proc:{id}"));
                let invalid = match handle {
                    None => Some(format!("{:?} is no proc handle", args.handle)),
                    Some(_) if args.kill && !args.chars.is_empty() => {
                        Some("kill takes no chars".to_owned())
                    }
                    Some(_) if args.yield_time_ms.is_some_and(|y| y > MAX_YIELD_MS) => {
                        Some(format!("yield_time_ms runs from 0 to {MAX_YIELD_MS}"))
                    }
                    Some(_) => None,
                };
                match (invalid, handle) {
                    (None, Some(handle)) => Prepared::WriteStdin {
                        handle,
                        chars: args.chars,
                        yield_ms: args.yield_time_ms,
                        kill: args.kill,
                    },
                    (detail, _) => {
                        return fail_with("invalid_tool_arguments", detail.unwrap_or_default());
                    }
                }
            }
            Tool::SendMessage => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Send {
                    to: String,
                    message: String,
                    #[serde(default)]
                    quote: Vec<String>,
                    replaces: Option<String>,
                    schema: Option<serde_json::Value>,
                    request_id: Option<String>,
                }
                let args: Send = serde_json::from_str(args).map_err(invalid)?;
                if args.to.is_empty() || args.to.len() > 128 || args.message.is_empty() {
                    return fail_with("invalid_tool_arguments", "to and message are needed");
                }
                if args.quote.len() > 16 {
                    return fail_with("invalid_tool_arguments", "at most 16 quotes");
                }
                // Only a message sent to the same bot; the daemon checks
                // this bot sent it.
                let replaces = match args.replaces.as_deref() {
                    None => None,
                    Some(handle) => match handle.rsplit_once('/') {
                        Some((bot, message)) if bot == args.to => {
                            match message.parse::<i64>().ok().filter(|m| *m > 0) {
                                Some(message) => Some(message),
                                None => {
                                    return fail_with(
                                        "invalid_tool_arguments",
                                        format!("replaces {handle:?} is no BOT/N"),
                                    );
                                }
                            }
                        }
                        _ => {
                            return fail_with(
                                "invalid_tool_arguments",
                                format!(
                                    "replaces names a message sent to {}, as {}/N, not {handle:?}",
                                    args.to, args.to
                                ),
                            );
                        }
                    },
                };
                Prepared::Agents(Agents::Send {
                    to: args.to,
                    message: args.message,
                    quotes: args.quote.iter().map(|q| quote(q)).collect::<Result<_>>()?,
                    replaces,
                    schema: args.schema,
                    request_id: args.request_id,
                })
            }
            Tool::ListAgents => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct List {
                    name: Option<String>,
                    #[serde(default)]
                    running: bool,
                    #[serde(default)]
                    closed: bool,
                    #[serde(default)]
                    approvals: bool,
                    #[serde(default)]
                    record: bool,
                    #[serde(default)]
                    usage: bool,
                    since_ms: Option<i64>,
                    until_ms: Option<i64>,
                    metadata: Option<serde_json::Map<String, serde_json::Value>>,
                    #[serde(default)]
                    after: serde_json::Value,
                    limit: Option<usize>,
                }
                let args: List = serde_json::from_str(args).map_err(invalid)?;
                if args.metadata.is_some() && (args.approvals || args.usage) {
                    return fail_with(
                        "invalid_tool_arguments",
                        "metadata finds agents to list, not their approvals or usage",
                    );
                }
                let limit = args.limit.unwrap_or(50);
                if !(1..=256).contains(&limit)
                    || args
                        .name
                        .as_ref()
                        .is_some_and(|n| n.is_empty() || n.len() > 256)
                    || (args.running && args.approvals)
                    || [args.approvals, args.record, args.usage]
                        .iter()
                        .filter(|mode| **mode)
                        .count()
                        > 1
                {
                    return fail_with(
                        "invalid_tool_arguments",
                        "limit is 1 to 256, name 1 to 256 bytes, running and approvals don't mix, and approvals, record and usage are one at a time",
                    );
                }
                let usage = match (args.usage, args.since_ms) {
                    (false, None) if args.until_ms.is_none() => None,
                    (true, Some(since))
                        if !args.running
                            && !args.closed
                            && args.after.is_null()
                            && args.until_ms.is_none_or(|until| until >= since) =>
                    {
                        Some((since, args.until_ms))
                    }
                    _ => {
                        return fail_with(
                            "invalid_tool_arguments",
                            "usage takes a since_ms, and until_ms no earlier, which nothing else takes; it takes no running, closed or after",
                        );
                    }
                };
                Prepared::Agents(Agents::List {
                    name: args.name,
                    running: args.running,
                    closed: args.closed,
                    approvals: args.approvals,
                    record: args.record,
                    usage,
                    metadata: args.metadata,
                    after: args.after,
                    limit,
                })
            }
            Tool::PauseAgents => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Pause {
                    reason: String,
                }
                let args: Pause = serde_json::from_str(args).map_err(invalid)?;
                Prepared::Agents(Agents::Pause {
                    reason: args.reason,
                })
            }
            Tool::SpawnAgent => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Spawn {
                    name: String,
                    message: String,
                    instructions: Option<String>,
                    profile: Option<String>,
                    model: Option<String>,
                    effort: Option<String>,
                    #[serde(default)]
                    fork: bool,
                    checkpoint: Option<i64>,
                    expire_ms: Option<u64>,
                    workspace: Option<String>,
                    settings: Option<serde_json::Map<String, serde_json::Value>>,
                    budget_tokens: Option<u64>,
                    budget_counts: Option<String>,
                    turn_budget_tokens: Option<u64>,
                    compaction_instructions: Option<String>,
                    compaction_model: Option<String>,
                    fallback: Option<String>,
                    approve: Option<Vec<String>>,
                    approver: Option<String>,
                    approve_expire_ms: Option<u64>,
                    metadata: Option<serde_json::Map<String, serde_json::Value>>,
                    #[serde(default)]
                    quote: Vec<String>,
                    schema: Option<serde_json::Value>,
                    request_id: Option<String>,
                }
                let args: Spawn = serde_json::from_str(args).map_err(invalid)?;
                let name = args.name.trim().to_owned();
                if name.is_empty() || name.len() > 128 || args.message.trim().is_empty() {
                    return fail_with(
                        "invalid_tool_arguments",
                        "name (up to 128 bytes) and message are needed",
                    );
                }
                let instructions = args.instructions.filter(|i| !i.trim().is_empty());
                let profile = args.profile.filter(|p| !p.trim().is_empty());
                if args.fork
                    && (instructions.is_some()
                        || profile.is_some()
                        || args.model.is_some()
                        || args.effort.is_some())
                {
                    return fail_with(
                        "invalid_tool_arguments",
                        "a fork keeps this agent's instructions, model and effort: give it no instructions, profile, model or effort",
                    );
                }
                if instructions.is_some() && profile.is_some() {
                    return fail_with(
                        "invalid_tool_arguments",
                        "a profile composes instructions; instructions sets them",
                    );
                }
                // A fork keeps its source's settings and compaction; a fresh
                // agent has no conversation to copy part of.
                let fresh_only = args.settings.is_some()
                    || args.compaction_instructions.is_some()
                    || args.compaction_model.is_some()
                    || args.fallback.is_some()
                    || args.metadata.is_some();
                if args.fork && fresh_only {
                    return fail_with(
                        "invalid_tool_arguments",
                        "a fork keeps this agent's settings, compaction and metadata",
                    );
                }
                if !args.fork && (args.checkpoint.is_some() || args.expire_ms.is_some()) {
                    return fail_with(
                        "invalid_tool_arguments",
                        "checkpoint and expire_ms are for a fork",
                    );
                }
                if args.quote.len() > 16 {
                    return fail_with("invalid_tool_arguments", "at most 16 quotes");
                }
                let mut made = serde_json::Map::new();
                let mut put = |key: &str, value: serde_json::Value| {
                    if !value.is_null() {
                        made.insert(key.to_owned(), value);
                    }
                };
                put("checkpoint", json!(args.checkpoint));
                put("expire_ms", json!(args.expire_ms));
                put("workspace", json!(args.workspace));
                put("budget_tokens", json!(args.budget_tokens));
                put("budget_counts", json!(args.budget_counts));
                put(
                    "compaction_instructions",
                    json!(args.compaction_instructions),
                );
                put("compaction_model", json!(args.compaction_model));
                put("fallback", json!(args.fallback));
                put("approve", json!(args.approve));
                put("approver", json!(args.approver));
                put("approve_expire_ms", json!(args.approve_expire_ms));
                put("metadata", json!(args.metadata));
                Prepared::Agents(Agents::Spawn {
                    name,
                    message: args.message,
                    instructions,
                    profile,
                    model: args.model.filter(|m| !m.trim().is_empty()),
                    effort: args.effort.filter(|e| !e.trim().is_empty()),
                    fork: args.fork,
                    made,
                    settings: args.settings,
                    quotes: args.quote.iter().map(|q| quote(q)).collect::<Result<_>>()?,
                    turn_budget_tokens: args.turn_budget_tokens,
                    schema: args.schema,
                    request_id: args.request_id,
                })
            }
            Tool::CloseAgent => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Close {
                    name: Option<String>,
                    names: Option<Vec<String>>,
                    no_turn_since_ms: Option<i64>,
                    after: Option<String>,
                    limit: Option<usize>,
                }
                let args: Close = serde_json::from_str(args).map_err(invalid)?;
                if args.name.is_some() == args.names.is_some() {
                    return fail_with("invalid_tool_arguments", "close takes name or names");
                }
                Prepared::Agents(Agents::Close {
                    name: args.name,
                    names: args.names,
                    no_turn_since_ms: args.no_turn_since_ms,
                    after: args.after,
                    limit: args.limit,
                })
            }
            Tool::InterruptAgent => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Interrupt {
                    name: String,
                }
                let args: Interrupt = serde_json::from_str(args).map_err(invalid)?;
                Prepared::Agents(Agents::Interrupt { name: args.name })
            }
            Tool::Wait => {
                let args: Wait = serde_json::from_str(args).map_err(invalid)?;
                if args.handles.is_empty()
                    || args.handles.len() > 64
                    || args.handles.iter().any(|h| h.len() > 256)
                    || args.timeout_ms.is_some_and(|t| t > MAX_WAIT_TIMEOUT_MS)
                {
                    return fail("invalid_tool_arguments");
                }
                Prepared::Wait {
                    handles: args.handles,
                    timeout_ms: args.timeout_ms,
                    any: args.any,
                    terminate: args.terminate,
                }
            }
            Tool::Read => {
                let args: Read = serde_json::from_str(args).map_err(invalid)?;
                if args.offset == 0 || !(1..=5000).contains(&args.limit) {
                    return fail("invalid_tool_arguments");
                }
                let source = match (args.path, args.artifact) {
                    (Some(file), None) => {
                        path(&file)?;
                        ReadSource::Path(file)
                    }
                    (None, Some(reference)) => ReadSource::parse_artifact(&reference)?,
                    _ => return fail("invalid_tool_arguments"),
                };
                Prepared::Read {
                    source,
                    offset: args.offset,
                    limit: args.limit,
                }
            }
            Tool::Write => {
                let args: Write = serde_json::from_str(args).map_err(invalid)?;
                path(&args.path)?;
                Prepared::Write {
                    path: args.path,
                    content: args.content,
                }
            }
            Tool::ApplyPatch => {
                let args: ApplyPatch = serde_json::from_str(args).map_err(invalid)?;
                let patch = Patch::parse(&args.input)?;
                for target in patch.paths() {
                    path(target)?;
                }
                Prepared::ApplyPatch(patch)
            }
            Tool::Edit => {
                let args: Edit = serde_json::from_str(args).map_err(invalid)?;
                path(&args.path)?;
                if args.old.is_empty() {
                    return fail("invalid_tool_arguments");
                }
                Prepared::Edit {
                    path: args.path,
                    old: args.old,
                    new: args.new,
                    replace_all: args.replace_all,
                }
            }
        })
    }

    /// `environment` is what the running turn adds for its children, such
    /// as its own model for peers it delegates to. `sandbox` confines a
    /// command, a write or an edit; `None` runs it unconfined.
    pub async fn execute(
        &self,
        tool: Prepared,
        workspace: &Path,
        environment: &[(String, String)],
        sandbox: Option<Arc<Policy>>,
    ) -> Result<Outcome> {
        self.execute_holding(tool, workspace, environment, sandbox, None)
            .await
    }

    /// [`execute`](Self::execute) with a process slot the caller took for
    /// a confined write, which then waits for none.
    pub async fn execute_holding(
        &self,
        tool: Prepared,
        workspace: &Path,
        environment: &[(String, String)],
        sandbox: Option<Arc<Policy>>,
        mut slot: Option<Slot>,
    ) -> Result<Outcome> {
        match tool {
            Prepared::Echo(text) => Ok(Outcome::text(text)),
            Prepared::Shell {
                background: true, ..
            } => fail("background_requires_runtime"),
            // Untracked: what a runtime starts has a proc handle, from
            // `detached`.
            Prepared::Detach { command, workdir } => {
                let folder = Prepared::folder(workspace, workdir.as_deref());
                let Detached { pid, .. } = detach(
                    self.cord(),
                    &command,
                    &folder,
                    self,
                    environment,
                    sandbox,
                    None,
                )
                .await?;
                Ok(Outcome::text(
                    json!({"detached":true,"pid":pid}).to_string(),
                ))
            }
            Prepared::Wait { .. } => fail("wait_requires_runtime"),
            Prepared::Agents(_) => fail("agents_require_runtime"),
            Prepared::Terminal { .. } | Prepared::WriteStdin { .. } => {
                fail("terminal_requires_runtime")
            }
            Prepared::History { .. }
            | Prepared::HistorySearch { .. }
            | Prepared::HistoryAudit(_) => fail("history_requires_runtime"),
            Prepared::Declared(_) => fail("declared_requires_runtime"),
            Prepared::WebSearch(_) => fail("web_search_requires_runtime"),
            Prepared::WebFetch(url) => {
                let none = Default::default();
                let domains = sandbox.as_deref().map_or(&none, |policy| &policy.domains);
                let page = fetch::fetch(url, domains).await?;
                self.off_runtime(page.text.len(), move |registry| registry.fetched(page))
                    .await
            }
            Prepared::Shell {
                command,
                timeout_ms,
                background: false,
                workdir,
            } => {
                self.foreground(
                    command,
                    Prepared::folder(workspace, workdir.as_deref()),
                    timeout_ms,
                    environment.to_vec(),
                    sandbox,
                    self.place(),
                    tokio::sync::oneshot::channel().0,
                    None,
                )
                .await
            }
            Prepared::Read {
                source: ReadSource::Artifact { .. } | ReadSource::Result { .. },
                ..
            } => fail("artifact_requires_runtime"),
            Prepared::Read {
                source: ReadSource::Path(path),
                offset,
                limit,
            } => {
                let file = resolve(workspace, &path);
                // What a sandboxed bot may not read, checked on the file
                // opened, as the daemon reads it outside the sandbox.
                let (hidden, seen) = sandbox
                    .as_ref()
                    .map_or((&[][..], &[][..]), |policy| policy.kept());
                // Paged a line at a time on a blocking worker, as Pi's read
                // streams a file: only the page is held, however long the
                // file is.
                let opened = files::open_std(&file, hidden, seen).await?;
                let paged = tokio::task::spawn_blocking(move || page_text(opened, offset, limit))
                    .await
                    .map_err(|_| Error::new("io_error"))??;
                let (kind, size, picture) = match paged {
                    Paged::Text(page) => return Ok(Outcome::text(page)),
                    Paged::Binary {
                        kind,
                        size,
                        picture,
                    } => (kind, size, picture),
                };
                // A picture goes to the model as one, after a line on it;
                // the file is read whole only in its turn.
                if picture
                    && let Some((image, line)) =
                        picture::read_apart(files::read_whole(&file, hidden, seen)).await?
                {
                    return Ok(Outcome {
                        parts: vec![crate::codec::Part::Image(image)],
                        ..Outcome::text(format!("{path}: {line}"))
                    });
                }
                fail_with(
                    "file_not_text",
                    format!("{kind} of {size} bytes; read returns text"),
                )
            }
            Prepared::Write { path, content } => {
                let target = resolve(workspace, &path);
                writable(sandbox.clone(), &target, &path).await?;
                let mut held = crate::sandbox::hold_for(sandbox.as_deref()).await;
                let _slot = self.helper_slot(&sandbox, &mut slot).await?;
                files::write(&target, content.as_bytes(), sandbox, held.as_mut()).await?;
                Ok(Outcome::text(format!(
                    "wrote {} bytes to {}",
                    content.len(),
                    path
                )))
            }
            Prepared::ApplyPatch(patch) => {
                for path in patch.paths() {
                    writable(sandbox.clone(), &resolve(workspace, path), path).await?;
                }
                // The name removed, a link too, must be one the bot may
                // write: said before anything runs, as the sandbox would
                // refuse it there.
                for path in patch.removed() {
                    removable(sandbox.clone(), &resolve(workspace, path), path).await?;
                }
                let hidden = sandbox
                    .as_ref()
                    .map_or(&[][..], |policy| &policy.unreadable);
                let staged = patch.stage(workspace, hidden).await?;
                // A process slot only while the sandbox's helper runs.
                let mut held = crate::sandbox::hold_for(sandbox.as_deref()).await;
                let _slot = match staged.writes() {
                    true => self.helper_slot(&sandbox, &mut slot).await?,
                    false => None,
                };
                Ok(Outcome::text(staged.commit(sandbox, held.as_mut()).await?))
            }
            Prepared::Edit {
                path,
                old,
                new,
                replace_all,
            } => {
                let target = resolve(workspace, &path);
                writable(sandbox.clone(), &target, &path).await?;
                let hidden = sandbox
                    .as_ref()
                    .map_or(&[][..], |policy| &policy.unreadable);
                let mut opened = files::open_std(&target, hidden, &[]).await?;
                // Reading, matching and replacing grow with the file: in
                // one job off the runtime's thread, as a patch's matching is.
                let (count, updated) = tokio::task::spawn_blocking(move || {
                    let bytes = files::read_std(&mut opened)?;
                    let text = String::from_utf8(bytes).map_err(|_| Error::new("file_not_utf8"))?;
                    let count = text.matches(&old).count();
                    if count == 0 {
                        return fail("edit_target_not_found");
                    }
                    if count > 1 && !replace_all {
                        return Err(Error::with(
                            "edit_target_ambiguous",
                            format!("{count} occurrences; add context or set replace_all"),
                        ));
                    }
                    let updated = if replace_all {
                        text.replace(&old, &new)
                    } else {
                        text.replacen(&old, &new, 1)
                    };
                    Ok((count, updated))
                })
                .await
                .map_err(|_| Error::new("io_error"))??;
                let mut held = crate::sandbox::hold_for(sandbox.as_deref()).await;
                let _slot = self.helper_slot(&sandbox, &mut slot).await?;
                files::write(&target, updated.as_bytes(), sandbox, held.as_mut()).await?;
                Ok(Outcome::text(format!(
                    "replaced {count} occurrence{} in {path}",
                    if count == 1 { "" } else { "s" }
                )))
            }
        }
    }
}

impl Registry {
    /// A fetched page's result: its text up to the preview, the whole of
    /// it kept as the `text` artifact past that.
    fn fetched(&self, page: fetch::Page) -> Outcome {
        let mut artifacts = Vec::new();
        let mut text = page.text;
        // Kept as a shell stream is: at most its first and last `KEPT_END`.
        let mut dropped = 0;
        if text.len() > ARTIFACT_BYTES {
            let head = boundary(&text, KEPT_END);
            let tail = boundary(&text, text.len() - KEPT_END);
            dropped = (tail - head) as u64;
            text = format!(
                "{}\n[... {dropped} bytes dropped: past 1 MiB only the first and last {KEPT_END} bytes of this page are kept ...]\n{}",
                &text[..head],
                &text[tail..]
            );
        }
        let shown = if text.len() <= PREVIEW_BYTES {
            text
        } else {
            let shown = truncate(&text, dropped);
            artifacts.push(("text", Retained::Whole(text.into_bytes())));
            shown
        };
        let success = (200..300).contains(&page.status);
        let mut output = json!({"url":page.url,"status":page.status,
            "content_type":page.content_type,"text":shown});
        if let Some(title) = page.title {
            output["title"] = json!(title);
        }
        if page.cut {
            output["cut"] = json!("the page ends past 4 MiB; only its start was read");
        }
        Outcome {
            artifacts,
            failed: !success,
            ..Outcome::text(output.to_string())
        }
    }

    fn shell_outcome(
        &self,
        stdout: Captured,
        stderr: Captured,
        exit: Exit,
        elapsed: Duration,
    ) -> Outcome {
        let mut artifacts = Vec::new();
        let mut files = Files::default();
        let mut lost = Vec::new();
        let mut preview = |name: &'static str, mut captured: Captured| {
            let spilled = captured.spilled.take();
            let total = captured.len() as u64 + captured.dropped;
            let (bytes, dropped) = captured.finish(spilled.is_some());
            let unkept = match &spilled {
                Some(spilled) => total.saturating_sub(spilled.saved),
                None => dropped,
            };
            if unkept > 0 {
                lost.push((name, unkept));
            }
            // Reuse the pipe buffer for ordinary UTF-8 output. Invalid
            // bytes still get the same lossy decoding as before.
            let text = String::from_utf8(bytes)
                .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned());
            let mut text = text;
            // Written whole to a file as it ran: the file is the stream's
            // retained copy, and the bytes here only what the model sees.
            if let Some(spilled) = spilled {
                let retained = match total.saturating_sub(spilled.saved) {
                    0 => "the full output is retained".to_owned(),
                    short => format!(
                        "its first {} bytes are retained, and the {short} after them were not, past the {} GiB a retained stream holds",
                        spilled.saved,
                        SPILL_BYTES >> 30
                    ),
                };
                files = std::mem::take(&mut files).join(spilled.files);
                return truncated(&text, &retained);
            }
            if text.len() <= PREVIEW_BYTES {
                return text;
            }
            let shown = truncate(&text, dropped);
            // read_to_end may have reserved beyond the output length.
            // Do not retain that spare capacity while storage catches up.
            text.shrink_to_fit();
            artifacts.push((name, Retained::Whole(text.into_bytes())));
            shown
        };
        let (stdout, stderr) = (preview("stdout", stdout), preview("stderr", stderr));
        let elapsed_ms = elapsed.as_millis() as u64;
        let (output, success) = match exit {
            Exit::Status(status) => (
                json!({"stdout":stdout,"stderr":stderr,
                    "exit_code":status.code(),"success":status.success(),"wall_time_ms":elapsed_ms}),
                status.success(),
            ),
            // The output up to the kill is what a long command has to show.
            Exit::TimedOut => (
                json!({"stdout":stdout,"stderr":stderr,
                    "exit_code":null,"success":false,"timed_out":true,"wall_time_ms":elapsed_ms}),
                false,
            ),
            // So is a command the daemon's stop ended: what it wrote, and
            // why it ended, as a call the stop cut off says.
            Exit::Stopped => {
                let stopped = stopped_by_shutdown();
                (
                    json!({"stdout":stdout,"stderr":stderr,
                        "exit_code":null,"success":false,"error":stopped.code,
                        "detail":stopped.detail,"wall_time_ms":elapsed_ms}),
                    false,
                )
            }
        };
        Outcome {
            artifacts,
            files,
            failed: !success,
            dropped: lost,
            ..Outcome::text(output.to_string())
        }
    }

    /// A process slot for a confined write, which runs as a process of
    /// its own and so waits its turn as a command does: `held` when the
    /// caller took one for it.
    async fn helper_slot(
        &self,
        sandbox: &Option<Arc<Policy>>,
        held: &mut Option<Slot>,
    ) -> Result<Option<Slot>> {
        match sandbox {
            Some(_) => match held.take() {
                Some(slot) => Ok(Some(slot)),
                None => Ok(Some(
                    self.slots
                        .clone()
                        .acquire_owned()
                        .await
                        .map_err(|_| Error::new("tool_scheduler_closed"))?,
                )),
            },
            None => Ok(None),
        }
    }

    /// A foreground command, owning everything it uses so a running one
    /// can be moved to a task of its own. Dropping it kills the command.
    /// `started` fires once it holds a process slot: only then is it
    /// running, and only then may it move.
    #[allow(clippy::too_many_arguments)]
    pub fn foreground(
        &self,
        command: String,
        workspace: PathBuf,
        timeout_ms: Option<u64>,
        environment: Vec<(String, String)>,
        sandbox: Option<Arc<Policy>>,
        place: Place,
        started: tokio::sync::oneshot::Sender<()>,
        spill: Option<Spill>,
    ) -> impl Future<Output = Result<Outcome>> + Send + 'static {
        self.foreground_holding(
            command,
            workspace,
            timeout_ms,
            environment,
            sandbox,
            place,
            started,
            spill,
            None,
        )
    }

    /// [`foreground`](Self::foreground) with a process slot the caller
    /// took for it, `held`, which then waits for none.
    #[allow(clippy::too_many_arguments)]
    pub fn foreground_holding(
        &self,
        command: String,
        workspace: PathBuf,
        timeout_ms: Option<u64>,
        environment: Vec<(String, String)>,
        sandbox: Option<Arc<Policy>>,
        place: Place,
        started: tokio::sync::oneshot::Sender<()>,
        spill: Option<Spill>,
        held: Option<Slot>,
    ) -> impl Future<Output = Result<Outcome>> + Send + 'static {
        let registry = self.clone();
        async move {
            let asked = std::time::Instant::now();
            let (mut stdout, mut stderr, exit, run, queued) = {
                // Held until the command and the sandbox around it are
                // gone, and taken before the slot, so no slot waits on it.
                let mut hold = crate::sandbox::hold_for(sandbox.as_deref()).await;
                let slot = match held {
                    Some(slot) => slot,
                    None => registry
                        .slots
                        .clone()
                        .acquire_owned()
                        .await
                        .map_err(|_| Error::new("tool_scheduler_closed"))?,
                };
                let queued = asked.elapsed();
                let _place = place.take();
                let _ = started.send(());
                let (stdout, stderr, exit, run) = shell(
                    &command,
                    &workspace,
                    timeout_ms.map(Duration::from_millis),
                    &registry,
                    &environment,
                    sandbox.as_deref(),
                    hold.as_mut(),
                    spill.as_ref(),
                    Some(&place.peek),
                    slot,
                )
                .await?;
                (stdout, stderr, exit, run, queued)
            };
            let ended = std::time::Instant::now();
            let start = (ended - asked).saturating_sub(queued + run);
            // The streams' files are finished with no process slot held.
            tokio::join!(stdout.settle(), stderr.settle());
            let bytes = stdout.len() + stderr.len();
            let mut outcome = registry
                .off_runtime(bytes, move |registry| {
                    registry.shell_outcome(stdout, stderr, exit, run)
                })
                .await?;
            outcome.metrics = Some(Metrics::Command {
                queued,
                start,
                run,
                ended,
            });
            Ok(outcome)
        }
    }

    /// Start a command whose result is delivered later. The process budget is
    /// acquired inside the task, so starting never blocks the caller; the
    /// result carries the same bounded preview and artifacts as a foreground
    /// command, or the error a foreground command would have returned.
    /// `timeout_ms` bounds the command's running time, and `None` leaves it
    /// running until it exits, is killed or the daemon stops; the place in
    /// line is bounded by `queue`, not by the clock.
    #[allow(clippy::too_many_arguments)]
    pub fn background(
        &self,
        cord: Cord,
        stopper: Stopper,
        owner: i64,
        command: String,
        workspace: PathBuf,
        timeout_ms: Option<u64>,
        environment: Vec<(String, String)>,
        sandbox: Option<Arc<Policy>>,
        queued: Queued,
        done: tokio::sync::oneshot::Sender<Result<Outcome>>,
        spill: Option<Spill>,
    ) {
        let registry = self.clone();
        let mut queued = queued;
        // The cord as it was when the command was asked for: a pause since
        // then ends it, or keeps it from starting.
        let Cord(mut pulls, mut stopping) = cord;
        self.own(&stopper, owner);
        let peek = Peek::default();
        self.watch(stopper.listed.id, peek.clone());
        let Stopper { stop, listed } = stopper;
        tokio::spawn(async move {
            let _listed = listed;
            let result = async {
                // The daemon's stop before a slot came: it never starts.
                let slot = match queued.permit.take() {
                    Some(permit) => Ok(permit),
                    None => tokio::select! {
                        biased;
                        true = said(&mut stopping) => {
                            return Err(not_started_by_shutdown());
                        }
                        slot = registry.admitted_slot() => slot,
                    },
                };
                drop(queued);
                // The slot and the sandbox's hold go once the command is
                // done.
                let (mut stdout, mut stderr, exit, elapsed) = {
                    let slot = slot.map_err(|_| Error::new("tool_scheduler_closed"))?;
                    let mut held = crate::sandbox::hold_for(sandbox.as_deref()).await;
                    shell(
                        &command,
                        &workspace,
                        timeout_ms.map(Duration::from_millis),
                        &registry,
                        &environment,
                        sandbox.as_deref(),
                        held.as_mut(),
                        spill.as_ref(),
                        Some(&peek),
                        slot,
                    )
                    .await?
                };
                // The streams' files are finished with no process slot held.
                tokio::join!(stdout.settle(), stderr.settle());
                let bytes = stdout.len() + stderr.len();
                registry
                    .off_runtime(bytes, move |registry| {
                        registry.shell_outcome(stdout, stderr, exit, elapsed)
                    })
                    .await
            };
            // Its agent killed it: dropped, which kills its group. A kill
            // that came before it began wins, so it never starts.
            tokio::select! {
                biased;
                Ok(kill) = stop => {
                    let _ = done.send(Err(stopped(kill)));
                }
                // The cord pulled: dropped the same way, its handle saying
                // why.
                Ok(()) = pulls.changed() => {
                    let _ = done.send(Err(stopped_by_pause()));
                }
                // A command still running as the daemon stops ends with
                // what it wrote, its handle saying the stop ended it.
                result = result => {
                    let _ = done.send(result);
                }
            }
        });
    }

    /// What stops background command `id` when its agent kills it, from
    /// now until it is dropped, however its run ends: taken before the
    /// command is readied, so a kill while it is finds it.
    pub fn stopper(&self, id: i64) -> Stopper {
        let (sender, stop) = tokio::sync::oneshot::channel();
        let entry = Stop {
            sender,
            owner: None,
            used: 0,
            peek: None,
        };
        self.stops.lock().unwrap().running.insert(id, entry);
        let listed = Stoppable {
            stops: self.stops.clone(),
            id,
        };
        Stopper { stop, listed }
    }

    /// `run`, a command that yielded to the background, ended when its
    /// agent kills it by `stopper`'s handle, as one started there is.
    pub fn until_stopped<F>(
        &self,
        stopper: Stopper,
        run: F,
    ) -> impl Future<Output = Result<Outcome>> + use<F>
    where
        F: Future<Output = Result<Outcome>>,
    {
        let Stopper { stop, listed } = stopper;
        async move {
            let _listed = listed;
            // A kill that came before it began wins, so it never starts.
            tokio::select! {
                biased;
                Ok(kill) = stop => Err(stopped(kill)),
                result = run => result,
            }
        }
    }

    /// Kill background command `id`, dropping it, which kills its group:
    /// false when none of that handle runs. Whose it is, the caller checks.
    /// Keep `peek` as background command `id`'s newest output, for
    /// [`Self::output`], for as long as it runs.
    pub fn watch(&self, id: i64, peek: Peek) {
        if let Some(stop) = self.stops.lock().unwrap().running.get_mut(&id) {
            stop.peek = Some(peek);
        }
    }

    /// Where command or terminal `id` runs and the last `count` lines it
    /// wrote, while it runs, with no lines for one whose output
    /// goes nowhere (a detached one); None once it has ended, or for one
    /// an earlier daemon started, whose folder is not known here.
    pub fn output(&self, id: i64, count: usize) -> Option<(Option<PathBuf>, Option<Vec<String>>)> {
        let peek = (self.stops.lock().unwrap().running.get(&id))
            .and_then(|stop| stop.peek.clone())
            .or_else(|| terminal::peek(&self.terminals, id))?;
        let discarded = peek.0.lock().unwrap_or_else(|e| e.into_inner()).discarded;
        let lines = (!discarded).then(|| peek.lines(count));
        Some((peek.folder(), lines))
    }

    pub fn stop(&self, id: i64) -> bool {
        let stop = self.stops.lock().unwrap().running.remove(&id);
        stop.is_some_and(|stop| stop.sender.send(Kill::Agent).is_ok())
    }

    /// Count `stopper`'s command as bot `owner`'s, as just used. No agent
    /// has a share of its own: once the daemon's background commands are
    /// past its process bound, the agent holding the most loses the one it
    /// used least recently, sparing its [`PRUNE_SPARES`] most recent (the
    /// bound's number, under 8), as Codex prunes a session's processes. So
    /// an agent that loses track of
    /// what it started cannot crowd out the rest of the fleet, and one
    /// that needs many keeps them while there is room. A command that ended
    /// holds no place here, so none is left to prune first. With no bound,
    /// nothing is pruned.
    pub fn own(&self, stopper: &Stopper, owner: i64) {
        let pruned = {
            let mut stops = self.stops.lock().unwrap();
            let used = stops.tick();
            let Some(entry) = stops.running.get_mut(&stopper.listed.id) else {
                return;
            };
            (entry.owner, entry.used) = (Some(owner), used);
            // Counted in place: grouped by agent only past the bound.
            let owned = (stops.running.values())
                .filter(|stop| stop.owner.is_some())
                .count();
            let least = match self.budget > 0 && owned > self.budget {
                // The most held, a tie going to the agent whose oldest
                // command is oldest.
                true => {
                    let mut held: HashMap<i64, Vec<(u64, i64)>> = HashMap::new();
                    for (id, stop) in &stops.running {
                        if let Some(owner) = stop.owner {
                            held.entry(owner).or_default().push((stop.used, *id));
                        }
                    }
                    let spares = PRUNE_SPARES.min(self.budget);
                    (held.into_values())
                        .filter(|commands| commands.len() > spares)
                        .max_by_key(|commands| {
                            let oldest = commands.iter().map(|(used, _)| *used).min();
                            (commands.len(), std::cmp::Reverse(oldest))
                        })
                        .and_then(|commands| commands.into_iter().min())
                        .map(|(_, id)| id)
                }
                false => None,
            };
            least.and_then(|id| stops.running.remove(&id))
        };
        if let Some(pruned) = pruned {
            let _ = pruned.sender.send(Kill::Pruned);
        }
    }

    /// Background commands `ids` were just used: a wait named them.
    pub fn used(&self, ids: &[i64]) {
        let mut stops = self.stops.lock().unwrap();
        for id in ids {
            let used = stops.tick();
            if let Some(entry) = stops.running.get_mut(id) {
                entry.used = used;
            }
        }
    }

    /// Start detached command `command` in `workspace` as background
    /// command `id`, whose `stopper` stops it: it outlives turns and the
    /// daemon, and its end goes to `done` once nothing it left in its
    /// group runs, if this daemon still does. One that does not start
    /// sends its error there too.
    #[allow(clippy::too_many_arguments)]
    pub async fn detached(
        &self,
        cord: Cord,
        stopper: Stopper,
        command: &str,
        workspace: &Path,
        environment: &[(String, String)],
        sandbox: Option<Arc<Policy>>,
        done: tokio::sync::oneshot::Sender<Result<Outcome>>,
    ) -> Result<Detached> {
        // Where it runs is kept; what it writes goes nowhere.
        let peek = Peek::discarded();
        peek.runs_in(workspace);
        self.watch(stopper.listed.id, peek);
        let tracked = Tracked { stopper, done };
        detach(
            cord,
            command,
            workspace,
            self,
            environment,
            sandbox,
            Some(tracked),
        )
        .await
    }

    /// Watch again detached command `detached`, which an earlier daemon
    /// started, by its `stopper`, as `detached` watches one it starts: its
    /// lasting slot is taken again when one is free, as it runs either way.
    /// One that no longer runs has its end sent to `done` now, with the
    /// exit status its shell recorded, if it did.
    #[cfg(unix)]
    pub async fn adopt(
        &self,
        stopper: Stopper,
        detached: Detached,
        sandboxed: bool,
        elapsed: Duration,
        done: tokio::sync::oneshot::Sender<Result<Outcome>>,
    ) {
        let exit = self.exit_file(stopper.listed.id);
        let runs = tokio::task::spawn_blocking(move || still_runs(detached))
            .await
            .unwrap_or(false);
        // Adopted only with its start known, which identifies its leader.
        let (true, Some(since)) = (runs, detached.since) else {
            let _ = done.send(Ok(ended_unwatched(recorded_exit(exit).await)));
            return;
        };
        let permit = self.lasting_found();
        let started = std::time::Instant::now()
            .checked_sub(elapsed)
            .unwrap_or_else(std::time::Instant::now);
        tokio::spawn(watch_detached(
            self.pulls.subscribe(),
            Leader::Found { since, exit },
            detached.pid,
            sandboxed,
            started,
            Some(Tracked { stopper, done }),
            permit,
        ));
    }
    #[cfg(not(unix))]
    pub async fn adopt(
        &self,
        _: Stopper,
        _: Detached,
        _: bool,
        _: Duration,
        done: tokio::sync::oneshot::Sender<Result<Outcome>>,
    ) {
        let _ = done.send(Ok(ended_unwatched(None)));
    }

    /// Where detached command `id`'s shell records how it exited, beside
    /// the store that records the command; none without a store.
    pub fn exit_file(&self, id: i64) -> Option<PathBuf> {
        let store = self.daemon.store.as_deref()?;
        Some(crate::sandbox::exits(store).join(id.to_string()))
    }

    /// `run`, a command that yielded to the background, ended as the pull
    /// cord is pulled, as one started there is.
    pub fn until_pulled<F>(&self, run: F) -> impl Future<Output = Result<Outcome>> + use<F>
    where
        F: Future<Output = Result<Outcome>>,
    {
        let mut pulls = self.pulls.subscribe();
        async move {
            tokio::select! {
                biased;
                Ok(()) = pulls.changed() => Err(stopped_by_pause()),
                result = run => result,
            }
        }
    }

    /// The pull cord as it is now, for a start decided now that runs
    /// later: one the cord was pulled before does not start.
    pub fn cord(&self) -> Cord {
        Cord(self.pulls.subscribe(), self.stopping.subscribe())
    }

    /// End every background command, terminal and detached command this
    /// daemon started now, as the pull cord stops the line.
    pub fn end_running(&self) {
        self.pulls.send_modify(|pulls| *pulls += 1);
        self.end_terminals();
    }

    /// Resolves once the daemon stops.
    pub fn until_stopping(&self) -> impl Future<Output = ()> + use<> {
        let mut stopping = self.stopping.subscribe();
        async move {
            let _ = stopping.wait_for(|stopping| *stopping).await;
        }
    }

    /// End every background command still running, as the daemon stops.
    pub fn end_background(&self) {
        self.stopping.send_replace(true);
    }

    /// Held while a background command's end is on its way to the store:
    /// from before it can end until its end is recorded.
    pub fn recording(&self) -> Recorded {
        self.recording
            .count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Recorded(self.recording.clone())
    }

    /// Wait, up to `within`, until every background command's end is
    /// recorded: as the daemon stops, once each was told to end.
    pub async fn recorded(&self, within: Duration) {
        let recording = &self.recording;
        let _ = tokio::time::timeout(within, async {
            loop {
                let idle = recording.idle.notified();
                if recording.count.load(std::sync::atomic::Ordering::Relaxed) == 0 {
                    return;
                }
                idle.await;
            }
        })
        .await;
    }
}

/// Background commands whose ends are on their way to the store.
#[derive(Default)]
struct Recording {
    count: std::sync::atomic::AtomicUsize,
    idle: tokio::sync::Notify,
}

/// One background command's end on its way to the store, until dropped.
pub struct Recorded(Arc<Recording>);

impl Drop for Recorded {
    fn drop(&mut self) {
        if self
            .0
            .count
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed)
            == 1
        {
            self.0.idle.notify_waiters();
        }
    }
}

/// How a background command that was killed answers: by its agent, or
/// pruned as the daemon's process bound filled while its agent held the
/// most.
fn stopped(kill: Kill) -> Error {
    Error::with(
        "stopped",
        match kill {
            Kill::Agent => {
                "its agent killed this command before it finished, so it may have had effects"
            }
            Kill::Pruned => {
                "the daemon's background commands filled its process bound while its agent held the most of them, so this one, the one its agent used least recently, was killed before it finished; it may have had effects"
            }
        },
    )
}

/// Why a background command was killed.
#[derive(Clone, Copy, Debug)]
enum Kill {
    /// Its agent killed it by its handle.
    Agent,
    /// The daemon's bound filled while its agent held the most, and it was
    /// the one that agent used least recently.
    Pruned,
}

/// The background commands running, by proc handle.
#[derive(Default)]
struct Stops {
    running: HashMap<i64, Stop>,
    /// Orders uses: each start and each wait takes the next.
    ticks: u64,
}

impl Stops {
    fn tick(&mut self) -> u64 {
        self.ticks += 1;
        self.ticks
    }
}

/// What kills one background command, whose bot it counts for once its
/// command runs, and when that bot last used it.
struct Stop {
    sender: tokio::sync::oneshot::Sender<Kill>,
    owner: Option<i64>,
    used: u64,
    /// Its newest output, once [`Registry::watch`] names it.
    peek: Option<Peek>,
}

/// The most of a command's newest output kept for a client to look at
/// while it runs (`process_output`), both streams as they come.
pub const PEEK_BYTES: usize = 16 * 1024;

/// A running command's newest output, at most [`PEEK_BYTES`], kept beside
/// what its result keeps so a client may look while it runs: nothing is
/// taken from it, and it goes with the command.
#[derive(Clone, Default)]
pub struct Peek(Arc<std::sync::Mutex<PeekRing>>);

#[derive(Default)]
struct PeekRing {
    /// Where the command runs.
    folder: Option<PathBuf>,
    bytes: std::collections::VecDeque<u8>,
    /// Whether older output was let go, so the first line kept may be a
    /// line's end.
    cut: bool,
    /// Whether the command's output goes nowhere, as a detached one's.
    discarded: bool,
}

impl Peek {
    /// One for a command whose output goes nowhere: only where it runs.
    pub fn discarded() -> Peek {
        let peek = Peek::default();
        peek.0.lock().unwrap_or_else(|e| e.into_inner()).discarded = true;
        peek
    }

    /// The command runs in `folder`.
    pub fn runs_in(&self, folder: &Path) {
        let mut ring = self.0.lock().unwrap_or_else(|e| e.into_inner());
        ring.folder = Some(folder.to_path_buf());
    }

    /// Where the command runs, once it started.
    pub fn folder(&self) -> Option<PathBuf> {
        let ring = self.0.lock().unwrap_or_else(|e| e.into_inner());
        ring.folder.clone()
    }

    /// Keep `bytes`, the command's next output: only the newest
    /// [`PEEK_BYTES`].
    pub fn feed(&self, bytes: &[u8]) {
        let bytes = &bytes[bytes.len().saturating_sub(PEEK_BYTES)..];
        let mut ring = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let over = (ring.bytes.len() + bytes.len()).saturating_sub(PEEK_BYTES);
        if over > 0 {
            let over = over.min(ring.bytes.len());
            ring.bytes.drain(..over);
            ring.cut = true;
        }
        ring.bytes.extend(bytes);
    }

    /// Its last `count` lines that hold anything, oldest first, as text:
    /// escape sequences and control characters left out, a line a
    /// carriage return rewrote as it ended. A line cut where older output
    /// was let go is left out.
    pub fn lines(&self, count: usize) -> Vec<String> {
        let (bytes, cut) = {
            let ring = self.0.lock().unwrap_or_else(|e| e.into_inner());
            (ring.bytes.iter().copied().collect::<Vec<u8>>(), ring.cut)
        };
        let text = plain_output(&bytes);
        let mut lines: Vec<&str> = text.split('\n').collect();
        if cut && !lines.is_empty() {
            lines.remove(0);
        }
        let mut kept: Vec<String> = (lines.iter().rev())
            .map(|line| {
                line.rsplit('\r')
                    .find(|part| !part.trim().is_empty())
                    .unwrap_or("")
            })
            .map(|line| line.trim_end().to_owned())
            .filter(|line| !line.is_empty())
            .take(count)
            .collect();
        kept.reverse();
        kept
    }
}

/// `bytes` as text with terminal escape sequences (CSI, OSC and the two
/// byte kind) and control characters other than line ends and tabs left
/// out; tabs become spaces.
fn plain_output(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                // CSI: parameters, then one final byte in @..~.
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC: up to BEL or ST.
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' {
                            break;
                        }
                        if c == '\u{1b}' {
                            chars.next_if_eq(&'\\');
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\n' | '\r' => out.push(c),
            '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// How a command its agent killed before it started answers.
fn stopped_before_start() -> Error {
    Error::with(
        "stopped",
        "its agent killed this command before it started, so it did not run",
    )
}

/// What lets its agent kill a background command by its handle.
pub struct Stopper {
    stop: tokio::sync::oneshot::Receiver<Kill>,
    listed: Stoppable,
}

impl Stopper {
    /// Refuse a start its agent killed before.
    pub fn check(&mut self) -> Result<()> {
        match self.stop.try_recv() {
            Ok(_) => Err(stopped_before_start()),
            Err(_) => Ok(()),
        }
    }

    /// Give up the place once the command can be killed another way:
    /// whether a kill came first, which the caller then carries out. A
    /// kill after finds the other way, or no place and says so.
    pub fn hand_over(self) -> bool {
        let Stopper { mut stop, listed } = self;
        drop(listed);
        stop.close();
        stop.try_recv().is_ok()
    }
}

/// A background command's place among those its agent can kill, given
/// up when dropped: a run a pause or the daemon's stop drops leaves none
/// behind.
struct Stoppable {
    stops: Arc<std::sync::Mutex<Stops>>,
    id: i64,
}

impl Drop for Stoppable {
    fn drop(&mut self) {
        self.stops.lock().unwrap().running.remove(&self.id);
    }
}

/// The pull cord as it was when a start was decided, and whether the
/// daemon is stopping.
#[derive(Clone)]
pub struct Cord(watch::Receiver<u64>, watch::Receiver<bool>);

impl Cord {
    /// Whether the cord was pulled since.
    pub fn pulled(&self) -> bool {
        self.0.has_changed().unwrap_or(true)
    }

    /// Refuse a start the cord was pulled before, or the daemon's stop
    /// came before.
    pub fn check(&self) -> Result<()> {
        if self.pulled() {
            return Err(Error::with(
                "daemon_paused",
                "the pause came before this command started, so it did not run; nothing has run it since. Work has since resumed",
            ));
        }
        match *self.1.borrow() {
            true => Err(not_started_by_shutdown()),
            false => Ok(()),
        }
    }

    /// `run`, not begun when the cord was pulled or the daemon's stop came
    /// before, and ended as either comes, as a background command is.
    pub async fn until_pulled<T, F>(mut self, run: F) -> Result<T>
    where
        F: Future<Output = Result<T>>,
    {
        self.check()?;
        tokio::select! {
            biased;
            Ok(()) = self.0.changed() => Err(stopped_by_pause()),
            Ok(_) = self.1.wait_for(|stopping| *stopping) => Err(stopped_by_shutdown()),
            result = run => result,
        }
    }

    /// [`until_pulled`](Self::until_pulled), but the daemon's stop, once
    /// begun, is `run`'s to end: a command ends itself with what it wrote.
    pub async fn until_paused<T, F>(mut self, run: F) -> Result<T>
    where
        F: Future<Output = Result<T>>,
    {
        self.check()?;
        tokio::select! {
            biased;
            Ok(()) = self.0.changed() => Err(stopped_by_pause()),
            result = run => result,
        }
    }
}

/// How a command the daemon's stop came before answers.
pub(crate) fn not_started_by_shutdown() -> Error {
    Error::with(
        "daemon_shutdown",
        "the daemon was stopping before this command started, so it did not run",
    )
}

/// How a command the daemon's stop ended answers.
fn stopped_by_shutdown() -> Error {
    Error::with(
        "daemon_shutdown",
        "the daemon stopped this command before it finished, so it may have had effects; nothing has run it again",
    )
}

/// How a command the pull cord ended answers. Nothing reruns it; the agent
/// reads this only once work has resumed, so it says so.
fn stopped_by_pause() -> Error {
    Error::with(
        "daemon_paused",
        "the pause stopped this command before it finished, so it may have had effects; nothing has run it again. Work has since resumed",
    )
}

/// Number lines from a 1-based offset within the page budget. A single line
/// beyond the budget is an explicit error rather than a silent cut.
pub fn page_lines(text: &str, offset: usize, limit: usize) -> Result<String> {
    page(text.lines(), offset, limit, PREVIEW_BYTES, false)
}

/// `page_lines` of a retained stream's file, read a line at a time up to
/// the page and counted past it, so a file of a gigabyte is never held
/// whole. None when it is gone or no longer a file; links are not followed.
#[cfg(unix)]
pub fn page_file(file: &str, offset: usize, limit: usize) -> Result<Option<String>> {
    use std::os::unix::fs::OpenOptionsExt;
    let Ok(opened) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(file)
    else {
        return Ok(None);
    };
    let found = opened.metadata()?;
    if !found.is_file() {
        return Ok(None);
    }
    // One that is larger was not written here; one that grows after is
    // read only as far as it was.
    if found.len() > FILE_RETAINED_BYTES {
        return fail("storage_error");
    }
    let reader =
        std::io::BufReader::with_capacity(256 << 10, std::io::Read::take(opened, found.len()));
    page_reader(reader, offset, limit).map(Some)
}

/// What `read` makes of a file: a page of its text, or the kind of binary
/// file it is ([`binary`]), its size, and whether its header says it is a
/// picture.
enum Paged {
    Text(String),
    Binary {
        kind: &'static str,
        size: u64,
        picture: bool,
    },
}

/// A file `read` pages, opened: told apart from a binary
/// one by its first bytes, then paged a line at a time as [`page_file`]
/// pages, never held whole. A file that says it is empty, as procfs files
/// do, is read to its end; any other, as far as it was when opened.
fn page_text(mut file: std::fs::File, offset: usize, limit: usize) -> Result<Paged> {
    use std::io::{Read, Seek};
    let size = file.metadata()?.len();
    let mut head = Vec::with_capacity(8192);
    (&mut file).take(8192).read_to_end(&mut head)?;
    if let Some(kind) = binary(&head) {
        let picture = picture::kind(&head).is_some();
        return Ok(Paged::Binary {
            kind,
            size,
            picture,
        });
    }
    file.rewind()?;
    let bound = if size == 0 { u64::MAX } else { size };
    let reader = std::io::BufReader::with_capacity(256 << 10, file.take(bound));
    page_reader(reader, offset, limit).map(Paged::Text)
}

/// `page_lines` of what `reader` reads, a line at a time up to the page
/// and counted past it.
fn page_reader(mut reader: impl std::io::BufRead, offset: usize, limit: usize) -> Result<String> {
    // The page's lines, as `str::lines` reads them; each kept to just past
    // the page's bound, which is all `page` needs to refuse a longer one,
    // and none kept once the page is full.
    let first = offset - 1;
    let (mut window, mut kept) = (Vec::<String>::new(), 0);
    let (mut total, mut line, mut partial) = (0usize, Vec::new(), false);
    let shown =
        |total: usize, kept: usize| total >= first && total < first + limit && kept < PREVIEW_BYTES;
    let ended =
        |line: &mut Vec<u8>, total: &mut usize, kept: &mut usize, window: &mut Vec<String>| {
            if shown(*total, *kept) {
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                let text = String::from_utf8_lossy(line).into_owned();
                *kept += text.len();
                window.push(text);
            }
            line.clear();
            *total += 1;
        };
    loop {
        let read = reader.fill_buf()?;
        if read.is_empty() {
            break;
        }
        let (end, newline) = match read.iter().position(|&b| b == b'\n') {
            Some(at) => (at, true),
            None => (read.len(), false),
        };
        if shown(total, kept) {
            let room = (PREVIEW_BYTES + 1).saturating_sub(line.len());
            line.extend_from_slice(&read[..end.min(room)]);
        }
        reader.consume(end + usize::from(newline));
        partial = !newline;
        if newline {
            ended(&mut line, &mut total, &mut kept, &mut window);
        }
    }
    if partial {
        ended(&mut line, &mut total, &mut kept, &mut window);
    }
    let lines = (0..total).map(|index| {
        (index.checked_sub(first))
            .and_then(|at| window.get(at))
            .map_or("", String::as_str)
    });
    page(lines, offset, limit, PREVIEW_BYTES, false)
}

/// The widest piece `page_pieces` numbers as a line.
pub const PIECE_BYTES: usize = 4096;

/// `page_lines` with every line longer than `PIECE_BYTES` split at
/// character boundaries into numbered pieces, so a text with no byte-level
/// reader, such as one stored tool result on a single line, pages whole.
/// A page stays within `max_bytes` as well as the preview bound; a piece
/// wider than that shows in part, keeping its number, since numbers sized
/// to the room would name other text on the next read.
pub fn page_pieces(text: &str, offset: usize, limit: usize, max_bytes: usize) -> Result<String> {
    page(
        text.lines().flat_map(pieces),
        offset,
        limit,
        max_bytes,
        true,
    )
}

fn pieces(line: &str) -> impl Iterator<Item = &str> + Clone {
    let mut rest = Some(line);
    std::iter::from_fn(move || {
        let line = rest?;
        if line.len() <= PIECE_BYTES {
            rest = None;
            return Some(line);
        }
        let (piece, tail) = line.split_at(boundary(line, PIECE_BYTES));
        rest = Some(tail);
        Some(piece)
    })
}

fn page<'a>(
    lines: impl Iterator<Item = &'a str> + Clone,
    offset: usize,
    limit: usize,
    max_bytes: usize,
    partial: bool,
) -> Result<String> {
    let total = lines.clone().count();
    let budget = max_bytes.min(PREVIEW_BYTES).saturating_sub(128);
    let mut output = String::new();
    let mut shown = 0;
    for (index, line) in lines.enumerate().skip(offset - 1).take(limit) {
        // Reserve space for continuation/line-count notices. Check
        // lengths before copying a potentially multi-megabyte line.
        let prefix = format!("{:>6}\t", index + 1);
        let entry_bytes = prefix.len() + line.len() + 1;
        if output.len() + entry_bytes > budget {
            let part = boundary(line, budget.saturating_sub(prefix.len() + 1));
            if shown == 0 && partial && part > 0 {
                output.push_str(&prefix);
                output.push_str(&line[..part]);
                output.push('\n');
                output.push_str(&format!(
                    "[line {} of {total} shown in part ({part} of {} bytes); read offset={} again when the turn has more room]\n",
                    index + 1,
                    line.len(),
                    index + 1
                ));
                return Ok(output);
            }
            if shown == 0 {
                return crate::fail_with(
                    "read_line_too_long",
                    format!(
                        "line {} exceeds the read page budget; use a byte-oriented tool to inspect it",
                        index + 1
                    ),
                );
            }
            output.push_str(&format!(
                "[truncated at line {}; continue with offset={}]\n",
                index + 1,
                index + 1
            ));
            break;
        }
        output.push_str(&prefix);
        output.push_str(line);
        output.push('\n');
        shown += 1;
    }
    if offset > total && total > 0 {
        output = format!("[offset {offset} is past the last line {total}]\n");
    } else if shown < total - (offset - 1).min(total) {
        output.push_str(&format!(
            "[showing lines {offset}-{} of {total}]\n",
            offset + shown - 1
        ));
    }
    Ok(output)
}

fn resolve(workspace: &Path, path: &str) -> PathBuf {
    workspace.join(path)
}

/// Refuse a confined write or edit of what its sandbox keeps, as a
/// command in it would be refused. Resolving the target reads the
/// filesystem, so it runs off the runtime thread.
async fn writable(sandbox: Option<Arc<Policy>>, target: &Path, path: &str) -> Result<()> {
    allowed(sandbox, target, path, Policy::can_write).await
}

/// [`writable`], for removing `target` itself rather than writing through it.
async fn removable(sandbox: Option<Arc<Policy>>, target: &Path, path: &str) -> Result<()> {
    allowed(sandbox, target, path, Policy::can_remove).await
}

async fn allowed(
    sandbox: Option<Arc<Policy>>,
    target: &Path,
    path: &str,
    check: fn(&Policy, &Path) -> bool,
) -> Result<()> {
    let Some(policy) = sandbox else {
        return Ok(());
    };
    let target = target.to_owned();
    let allowed = tokio::task::spawn_blocking(move || check(&policy, &target))
        .await
        .unwrap_or(false);
    match allowed {
        false => fail_with(
            "write_denied",
            format!(
                "{path} is outside the folders this bot may write, or kept read-only in one; \
                 ask to escalate to write it"
            ),
        ),
        true => Ok(()),
    }
}

fn boundary(text: &str, mut index: usize) -> usize {
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// Head and tail of an oversized output, with the omission stated.
/// `dropped` counts the bytes the retained text itself left out.
fn truncate(text: &str, dropped: u64) -> String {
    let retained = if dropped == 0 {
        "the full output is retained".to_owned()
    } else {
        format!(
            "{dropped} more past 1 MiB were not kept, and its first and last {KEPT_END} bytes are retained"
        )
    };
    truncated(text, &retained)
}

/// Head and tail of an oversized output, saying what is `retained`. One
/// within a preview is shown whole, with the same word.
fn truncated(text: &str, retained: &str) -> String {
    if text.len() <= PREVIEW_BYTES {
        return format!(
            "{text}\n[... {retained}: see this result's artifacts and read them with the read tool ...]"
        );
    }
    let half = PREVIEW_BYTES / 2;
    let head = &text[..boundary(text, half)];
    let tail_start = boundary(text, text.len() - half);
    let omitted = text.len() - head.len() - (text.len() - tail_start);
    format!(
        "{head}\n[... {omitted} bytes omitted; {retained}: see this result's artifacts and read them with the read tool ...]\n{}",
        &text[tail_start..]
    )
}

/// The machine's 1-minute load average, as uptime reports it.
fn load_average() -> Option<f64> {
    let mut load = [0.0f64; 1];
    // SAFETY: getloadavg writes at most the one sample asked for.
    let read = unsafe { libc::getloadavg(load.as_mut_ptr(), 1) };
    (read == 1).then_some(load[0])
}

/// Output up to this many bytes becomes a result on the runtime's thread.
/// Past it, decoding and copying the streams runs on a blocking thread: a
/// MiB of invalid UTF-8 takes most of a millisecond to decode.
const INLINE_BYTES: usize = 64 * 1024;

/// Bytes of output worked on by blocking threads at once: a few of the
/// largest results for each logical CPU, so a burst of large outputs waits
/// its turn rather than taking every blocking thread.
fn heavy_bytes() -> usize {
    let cpus = std::thread::available_parallelism().map_or(4, |n| n.get());
    (cpus * 2 * (ARTIFACT_BYTES + PREVIEW_BYTES)).min(u32::MAX as usize)
}

impl Registry {
    /// Run `work` over `bytes` of output: here when they are few, or else on
    /// a blocking thread once the bytes being worked on there leave room,
    /// as Tokio's `spawn_blocking` is meant for CPU-bound work.
    async fn off_runtime<T: Send + 'static>(
        &self,
        bytes: usize,
        work: impl FnOnce(&Registry) -> T + Send + 'static,
    ) -> Result<T> {
        if bytes <= INLINE_BYTES {
            return Ok(work(self));
        }
        let wanted = bytes.min(heavy_bytes()) as u32;
        let permit = self
            .heavy
            .clone()
            .acquire_many_owned(wanted)
            .await
            .map_err(|_| Error::new("tool_scheduler_closed"))?;
        let registry = self.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            work(&registry)
        })
        .await
        .map_err(|_| Error::new("tool_outcome_failed"))
    }
}

/// What a stream wrote, bounded: all of it up to `ARTIFACT_BYTES`, past
/// that its first and last `KEPT_END` bytes and a count of the rest. With
/// a [`Spill`], a stream is written whole to a file as it is read once it
/// passes the bound, or once its command has run `STREAM_AFTER` still
/// writing, and these bytes are only what the model is shown.
#[derive(Default)]
struct Captured {
    head: Vec<u8>,
    tail: std::collections::VecDeque<u8>,
    dropped: u64,
    /// Where the whole stream goes once it passes the bound, and the
    /// stream's name.
    spill: Option<(Spill, &'static str)>,
    /// When its command has run `STREAM_AFTER`, for a stream with a
    /// spill: from then it goes to its file as it is read, so a daemon
    /// that stops or dies leaves what the command wrote. One that ends
    /// sooner never touches the disk.
    mark: Option<tokio::time::Instant>,
    /// Within the bound, how much of what was read its writer was handed:
    /// the rest waits here, and goes by `due` or once a batch waits.
    sent: usize,
    /// When what waits here goes to the writer, within the bound.
    due: Option<tokio::time::Instant>,
    /// What writes it there, once it has passed.
    writer: Option<Writer>,
    /// How many of a command's streams are waiting for their writer to
    /// take what they read: waiting on the disk, not on the pipe.
    waiting: Arc<std::sync::atomic::AtomicUsize>,
    /// The file that holds it, once its writer is done.
    spilled: Option<Spilled>,
    /// Where its newest output is kept for a client to look at.
    peek: Option<Peek>,
}

/// The most a retained stream's file holds: `SPILL_BYTES` of output, each
/// invalid byte made at most three, as a stored copy's are.
pub const FILE_RETAINED_BYTES: u64 = 3 * SPILL_BYTES;

/// How long a command runs before its streams go to their files as they
/// are read, as Pi persists a running call's output within a second.
const STREAM_AFTER: Duration = Duration::from_secs(1);

/// The longest a stream's output waits in memory, once it goes to its
/// file, before it is written there: what a daemon killed outright can
/// lose of it. A stream that writes slowly costs one write a second.
const FLUSH_WITHIN: Duration = Duration::from_secs(1);

/// A write's worth of a stream's output: once this much waits, it is
/// written without waiting out `FLUSH_WITHIN`.
const BATCH_BYTES: usize = 256 * 1024;

/// Where a command's streams go whole as it runs, once one passes
/// `ARTIFACT_BYTES` or the command has run `STREAM_AFTER`: a file each,
/// `FOLDER/NAME-STREAM`, in the bot's outputs folder. What a command that
/// ends within that time writes within the bound never reaches it.
#[derive(Clone)]
pub struct Spill {
    pub folder: PathBuf,
    pub name: String,
    /// Whether the folder may hold them, asked on a blocking worker as a
    /// stream first goes there: not while the bot's commands may write
    /// there, since one could put a link there for the daemon.
    pub usable: Arc<dyn Fn() -> bool + Send + Sync>,
}

/// A stream's writer: what was read goes to it in pieces, written in
/// batches on blocking workers, so the runtime's thread never waits on the
/// disk. Past the bound, a full line of pieces makes the reader wait, and
/// the command with it; within it, what was read waits with the rest of
/// the stream's kept bytes instead, and goes once there is room.
struct Writer {
    /// Closed once the writer stops taking more: at its bound, or failed.
    pieces: Option<tokio::sync::mpsc::Sender<Vec<u8>>>,
    /// Read and not yet taken by the writer: kept here while the reader
    /// waits, so a wait cut short loses none of it.
    pending: Option<Vec<u8>>,
    done: tokio::task::JoinHandle<Option<Spilled>>,
}

impl Writer {
    /// Hand the pending piece to the writer once it has room, counted in
    /// `waiting` meanwhile. Cut short, the piece stays pending.
    async fn hand(&mut self, waiting: &std::sync::atomic::AtomicUsize) {
        use std::sync::atomic::Ordering;
        struct Waiting<'a>(&'a std::sync::atomic::AtomicUsize);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Relaxed);
            }
        }
        let (Some(pieces), Some(_)) = (&self.pieces, &self.pending) else {
            return;
        };
        waiting.fetch_add(1, Ordering::Relaxed);
        let _waiting = Waiting(waiting);
        let closed = match pieces.reserve().await {
            Ok(room) => {
                room.send(self.pending.take().unwrap_or_default());
                false
            }
            Err(_) => true,
        };
        if closed {
            self.pieces = None;
            self.pending = None;
        }
    }
}

/// A stream written to its file: `saved` bytes of it, all of it unless
/// it passed `SPILL_BYTES`.
struct Spilled {
    files: Files,
    saved: u64,
}

/// Pieces of a stream waiting for its writer: a few reads' worth.
const SPILL_PIECES: usize = 16;

impl Captured {
    fn spilling(
        spill: Option<&Spill>,
        stream: &'static str,
        waiting: &Arc<std::sync::atomic::AtomicUsize>,
        peek: Option<&Peek>,
        started: tokio::time::Instant,
    ) -> Self {
        Captured {
            spill: spill.map(|spill| (spill.clone(), stream)),
            mark: spill.map(|_| started + STREAM_AFTER),
            waiting: waiting.clone(),
            peek: peek.cloned(),
            ..Captured::default()
        }
    }

    /// Hand `bytes`, just read, to the writer, starting it with all read
    /// before when they take the stream past the bound or come past its
    /// mark. Within the bound they are only kept, and go with the rest at
    /// `flush`: the reader never waits for the disk, and nothing is copied
    /// for each read.
    async fn spill(&mut self, bytes: &[u8]) {
        let within = self.dropped == 0 && self.len() + bytes.len() <= ARTIFACT_BYTES;
        if self.writer.is_none() {
            let marked = self
                .mark
                .is_some_and(|mark| tokio::time::Instant::now() >= mark);
            if within && !marked {
                return;
            }
            self.stream(within);
        }
        if within {
            if self.due.is_none() {
                self.due = Some(tokio::time::Instant::now() + FLUSH_WITHIN);
            }
            return;
        }
        // Past the bound what was not handed yet goes first, before the
        // tail drops any of it, and the reader waits for room.
        let unsent = self.unsent();
        self.sent = self.len();
        let Some(writer) = &mut self.writer else {
            return;
        };
        if writer.pieces.is_none() {
            return;
        }
        let pending = writer.pending.get_or_insert_with(Vec::new);
        if let Some(unsent) = unsent {
            pending.extend_from_slice(&unsent);
        }
        pending.extend_from_slice(bytes);
        writer.hand(&self.waiting).await;
    }

    /// What was read within the bound and not handed to the writer yet.
    fn unsent(&self) -> Option<Vec<u8>> {
        if self.dropped > 0 || self.sent >= self.len() {
            return None;
        }
        let mut unsent = Vec::with_capacity(self.len() - self.sent);
        match self.head.len().checked_sub(self.sent) {
            Some(_) => {
                unsent.extend_from_slice(&self.head[self.sent..]);
                unsent.extend(self.tail.iter());
            }
            None => unsent.extend(self.tail.range(self.sent - self.head.len()..)),
        }
        Some(unsent)
    }

    /// Hand the writer what waits within the bound, once it is `due`, a
    /// batch of it waits, or `now`: when it has room, else a second later.
    fn flush(&mut self, now: bool) {
        use tokio::sync::mpsc::error::TrySendError;
        let waits = self.len().saturating_sub(self.sent);
        if self.dropped > 0 || waits == 0 {
            return;
        }
        let at = tokio::time::Instant::now();
        if !now && waits < BATCH_BYTES && self.due.is_some_and(|due| at < due) {
            return;
        }
        let Some(pieces) = self
            .writer
            .as_ref()
            .and_then(|writer| writer.pieces.as_ref())
        else {
            return;
        };
        let handed = match pieces.try_reserve() {
            Ok(room) => {
                room.send(self.unsent().unwrap_or_default());
                Ok(())
            }
            Err(TrySendError::Full(())) => Err(false),
            Err(TrySendError::Closed(())) => Err(true),
        };
        match handed {
            Ok(()) => {
                self.sent = self.len();
                self.due = None;
            }
            Err(false) => self.due = Some(at + FLUSH_WITHIN),
            Err(true) => {
                if let Some(writer) = &mut self.writer {
                    writer.pieces = None;
                }
            }
        }
    }

    /// When the stream next has something to do without a read: go to
    /// its file at its mark, or hand its writer what waits.
    fn deadline(&self) -> Option<tokio::time::Instant> {
        if self.awaits_mark() {
            return self.mark;
        }
        let writing = self
            .writer
            .as_ref()
            .is_some_and(|writer| writer.pieces.is_some());
        (writing && self.dropped == 0 && self.sent < self.len())
            .then_some(self.due)
            .flatten()
    }

    /// Start the stream's writer with all read so far: `marked` when its
    /// command's time, not the bound, sent it there.
    fn stream(&mut self, marked: bool) {
        let Some((spill, stream)) = self.spill.take() else {
            return;
        };
        self.mark = None;
        // Short of the bound nothing was dropped yet: the head and tail
        // are all of it so far.
        let mut first = Vec::with_capacity(self.len());
        first.extend_from_slice(&self.head);
        first.extend(self.tail.iter());
        self.sent = self.len();
        self.due = None;
        let (pieces, received) = tokio::sync::mpsc::channel(SPILL_PIECES);
        let done = tokio::spawn(spill_stream(spill, stream, first, received, marked));
        self.writer = Some(Writer {
            pieces: Some(pieces),
            pending: None,
            done,
        });
    }

    /// Whether it waits for its mark: it has a file to go to, and output
    /// that is not there yet.
    fn awaits_mark(&self) -> bool {
        self.writer.is_none() && self.spill.is_some() && self.len() > 0
    }

    /// Wait for the writer, when the stream had one, to take what it was
    /// still to be handed and finish its file.
    async fn settle(&mut self) {
        let unsent = self.unsent();
        self.sent = self.len();
        if let Some(mut writer) = self.writer.take() {
            if let (Some(unsent), Some(_)) = (unsent, &writer.pieces) {
                writer
                    .pending
                    .get_or_insert_with(Vec::new)
                    .extend_from_slice(&unsent);
            }
            writer.hand(&self.waiting).await;
            drop(writer.pieces);
            self.spilled = writer.done.await.ok().flatten();
        }
    }

    fn len(&self) -> usize {
        self.head.len() + self.tail.len()
    }
    /// `bytes`, just read: the head takes them up to `KEPT_END`, the tail
    /// the rest.
    fn store(&mut self, bytes: &[u8]) {
        let room = match self.tail.is_empty() {
            true => KEPT_END.saturating_sub(self.head.len()).min(bytes.len()),
            false => 0,
        };
        self.head.extend_from_slice(&bytes[..room]);
        if room < bytes.len() {
            self.keep(&bytes[room..]);
        }
    }
    /// Output past the head. Once the whole would pass the bound, the tail
    /// keeps only its last `KEPT_END` bytes.
    fn keep(&mut self, bytes: &[u8]) {
        self.tail.extend(bytes);
        if self.head.len() + self.tail.len() > ARTIFACT_BYTES {
            let cut = self.tail.len() - KEPT_END;
            self.tail.drain(..cut);
            self.dropped += cut as u64;
        }
    }
    /// The kept bytes, with a marker where the middle was dropped, and how
    /// many bytes that was. `filed` says the whole stream is in its file,
    /// where the middle is.
    fn finish(self, filed: bool) -> (Vec<u8>, u64) {
        let Captured {
            mut head,
            mut tail,
            mut dropped,
            ..
        } = self;
        // Output after the last trim can leave a dropped tail long, short of
        // the room the marker needs.
        if dropped > 0 && tail.len() > KEPT_END {
            let cut = tail.len() - KEPT_END;
            tail.drain(..cut);
            dropped += cut as u64;
        }
        if dropped > 0 {
            let marker = match filed {
                true => format!(
                    "\n[... {dropped} bytes not shown here: they are in this stream's file ...]\n"
                ),
                false => format!(
                    "\n[... {dropped} bytes dropped: past 1 MiB only the first and last {KEPT_END} bytes of this stream are kept ...]\n"
                ),
            };
            head.extend_from_slice(marker.as_bytes());
        }
        head.extend(tail);
        (head, dropped)
    }
}

/// Write a stream whole to its file in `spill`'s folder, as text as it
/// goes: `first`, then each piece as it comes, up to `SPILL_BYTES`. None
/// when the folder may not hold it or a write fails, the file removed, and
/// the stream's bounded copy is kept as before. The disk is used only on
/// blocking workers, a batch of pieces at a time, each batch written
/// through to the system so a daemon that dies leaves it: none is held
/// while the command writes nothing, so idle streams never fill the
/// blocking pool. A stream its command's time sent there, `marked`, that
/// ends within a preview's worth has its file removed: its answer shows it
/// whole, as one that ended sooner.
async fn spill_stream(
    spill: Spill,
    stream: &'static str,
    first: Vec<u8>,
    mut pieces: tokio::sync::mpsc::Receiver<Vec<u8>>,
    marked: bool,
) -> Option<Spilled> {
    let folder = spill.folder.clone();
    // Made and given what was read so far in one trip to a worker.
    let (mut file, mut full) = tokio::task::spawn_blocking(move || {
        let mut file = SpillFile::open(&spill, stream)?;
        let full = file.write(vec![first])?;
        Some((file, full))
    })
    .await
    .ok()??;
    // What came after the last write as the stream ended, written as
    // the file is finished, in the same trip.
    let mut last = Vec::new();
    while !full {
        let written = tokio::time::Instant::now();
        let Some(piece) = pieces.recv().await else {
            break;
        };
        // What comes within `FLUSH_WITHIN` of the last write joins this
        // piece, up to a batch, so a stream past the bound is written a
        // batch at a time; one that comes later goes at once.
        let mut bytes = piece.len();
        let mut batch = vec![piece];
        let due = written + FLUSH_WITHIN;
        let mut closed = false;
        while bytes < BATCH_BYTES {
            match tokio::time::timeout_at(due, pieces.recv()).await {
                Ok(Some(piece)) => {
                    bytes += piece.len();
                    batch.push(piece);
                }
                Ok(None) => {
                    closed = true;
                    break;
                }
                Err(_) => break,
            }
        }
        // And what is already waiting, as a disk slower than the stream
        // leaves it: the next write takes all of it.
        while !closed && batch.len() < SPILL_PIECES {
            match pieces.try_recv() {
                Ok(piece) => batch.push(piece),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => closed = true,
            }
        }
        if closed {
            last = batch;
            break;
        }
        (file, full) = tokio::task::spawn_blocking(move || {
            let full = file.write(batch)?;
            Some((file, full))
        })
        .await
        .ok()??;
    }
    // Past the bound the reader stops sending once this end closes.
    pieces.close();
    let (path, saved) = tokio::task::spawn_blocking(move || file.close(&folder, marked, last))
        .await
        .ok()??;
    Some(Spilled {
        files: Files::new(vec![(stream, path.to_str()?.to_owned())]),
        saved,
    })
}

/// Write each of `texts`, in order, in as few writes as the system takes.
fn write_all_of(out: &mut std::fs::File, texts: &[String]) -> std::io::Result<()> {
    use std::io::{IoSlice, Write};
    let mut slices: Vec<IoSlice> = texts
        .iter()
        .filter(|text| !text.is_empty())
        .map(|text| IoSlice::new(text.as_bytes()))
        .collect();
    let mut slices = &mut slices[..];
    while !slices.is_empty() {
        match out.write_vectored(slices) {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(written) => IoSlice::advance_slices(&mut slices, written),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// A stream's file while it is written, used on blocking workers only.
struct SpillFile {
    path: PathBuf,
    out: std::fs::File,
    decoding: Decoding,
    saved: u64,
    /// Bytes of text written for it.
    told: usize,
}

impl SpillFile {
    fn open(spill: &Spill, stream: &'static str) -> Option<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        if !(spill.usable)() {
            return None;
        }
        let path = spill.folder.join(format!("{}-{stream}", spill.name));
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .ok()?;
        Some(SpillFile {
            path,
            out: file,
            decoding: Decoding::default(),
            saved: 0,
            told: 0,
        })
    }

    /// Write `batch`, as text, up to `SPILL_BYTES`, through to the system:
    /// whether that bound was reached, or None, the file removed, when a
    /// write failed.
    fn write(&mut self, batch: Vec<Vec<u8>>) -> Option<bool> {
        let (texts, full) = self.tell(batch);
        if write_all_of(&mut self.out, &texts).is_err() {
            let _ = std::fs::remove_file(&self.path);
            return None;
        }
        Some(full)
    }

    /// `batch` as text, up to `SPILL_BYTES`, counted as written: whether
    /// that bound was reached.
    fn tell(&mut self, batch: Vec<Vec<u8>>) -> (Vec<String>, bool) {
        let mut full = false;
        // Each piece told as text in place, mostly, and the batch written
        // at once: no buffer is kept or made for it.
        let mut texts = Vec::with_capacity(batch.len());
        for mut bytes in batch {
            let fits = (bytes.len() as u64).min(SPILL_BYTES - self.saved) as usize;
            full = fits < bytes.len();
            bytes.truncate(fits);
            self.saved += fits as u64;
            let told = self.decoding.feed_owned(bytes);
            self.told += told.len();
            texts.push(told);
            if full {
                break;
            }
        }
        (texts, full)
    }

    /// Finish the file, on disk with its name in `folder` before the store
    /// records it: its path and how many bytes of the stream it holds.
    /// `last` is written first. One `marked` that holds no more than a
    /// preview is removed instead.
    fn close(mut self, folder: &Path, marked: bool, last: Vec<Vec<u8>>) -> Option<(PathBuf, u64)> {
        let (mut texts, _) = self.tell(last);
        let SpillFile {
            path,
            mut out,
            decoding,
            saved,
            told,
        } = self;
        texts.push(decoding.finish());
        let length = texts.last().map_or(0, String::len);
        // Its answer shows it whole: what was not written yet never is.
        if marked && told + length <= PREVIEW_BYTES {
            drop(out);
            let _ = std::fs::remove_file(&path);
            return None;
        }
        let written = (|| {
            write_all_of(&mut out, &texts)?;
            out.sync_all()?;
            std::fs::File::open(folder)?.sync_all()
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&path);
            return None;
        }
        Some((path, saved))
    }
}

/// What a stream of a command the daemon lost while it ran left in its
/// file, `FOLDER/NAME-STREAM` as [`Spill`] names it: the text a result
/// shows of it, its first and last halves of a preview past one, and the
/// file's path. None where there is no such file the daemon wrote. Read
/// on a blocking worker, never through a link, a page at most.
pub fn retained_stream(
    folder: &Path,
    name: &str,
    stream: &str,
) -> Option<(String, Option<String>)> {
    use std::io::{Read, Seek, SeekFrom};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let path = folder.join(format!("{name}-{stream}"));
    // Never waiting on what is not a file: a pipe put there opens at once.
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .ok()?;
    let found = file.metadata().ok()?;
    // SAFETY: geteuid takes nothing and cannot fail.
    let daemon = unsafe { libc::geteuid() };
    // As the daemon made it: a file of its own with no other name.
    if !found.is_file() || found.nlink() != 1 || found.uid() != daemon {
        return None;
    }
    let length = found.len();
    let text = |bytes: Vec<u8>| text_of(bytes);
    // Within a preview the text is all of it, as a stream within one is
    // shown whole, and names no file.
    if length <= PREVIEW_BYTES as u64 {
        let mut whole = Vec::with_capacity(length as usize);
        file.take(PREVIEW_BYTES as u64)
            .read_to_end(&mut whole)
            .ok()?;
        return Some((text(whole), None));
    }
    let half = PREVIEW_BYTES / 2;
    let mut head = vec![0; half];
    file.read_exact(&mut head).ok()?;
    let mut tail = vec![0; half];
    file.seek(SeekFrom::End(-(half as i64))).ok()?;
    file.read_exact(&mut tail).ok()?;
    // Cut on characters: a head's last unfinished one goes, as does what
    // the tail begins inside one.
    head.truncate(half - unfinished_char(&head));
    let inside = tail
        .iter()
        .take(3)
        .take_while(|&&b| b & 0xC0 == 0x80)
        .count();
    tail.drain(..inside);
    let omitted = length - head.len() as u64 - tail.len() as u64;
    let shown = format!(
        "{}\n[... {omitted} bytes omitted; {LOST_RETAINED}: see this result's artifacts and read them with the read tool ...]\n{}",
        text(head),
        text(tail)
    );
    Some((shown, Some(path.to_str()?.to_owned())))
}

/// What a lost command's file holds, as its result says.
const LOST_RETAINED: &str = "what the daemon read of it before it ended is retained";

/// Append a pipe's output to `captured` until it closes. What arrived stays
/// there if the read is cancelled, as it is at a shell timeout. Output
/// read before the stream's mark goes to its file at the mark, should the
/// command write nothing more by then.
async fn capture(pipe: &mut (impl AsyncRead + Unpin), captured: &mut Captured) -> Result<()> {
    let mut chunk = vec![0; 64 * 1024];
    // Armed only while the stream has a mark or output waiting to go to
    // its file: none for a stream with no file to go to.
    let mut timer = std::pin::pin!(tokio::time::sleep(Duration::ZERO));
    let mut armed = None;
    loop {
        let deadline = captured.deadline();
        if deadline != armed {
            if let Some(deadline) = deadline {
                timer.as_mut().reset(deadline);
            }
            armed = deadline;
        }
        let read = tokio::select! {
            biased;
            read = pipe.read(&mut chunk) => read?,
            () = &mut timer, if armed.is_some() => {
                armed = None;
                match captured.awaits_mark() {
                    true => captured.stream(true),
                    false => captured.flush(true),
                }
                continue;
            }
        };
        if read == 0 {
            return Ok(());
        }
        let bytes = &chunk[..read];
        // Read as it comes, so a client looking sees it at once.
        if let Some(peek) = &captured.peek {
            peek.feed(bytes);
        }
        if captured.spill.is_some() || captured.writer.is_some() {
            captured.spill(bytes).await;
        }
        captured.store(bytes);
        if captured.writer.is_some() {
            captured.flush(false);
        }
        // Past the bound nothing more is shown, so a runaway writer is
        // drained slowly: the daemon's one thread serves every bot, and the
        // writer waits on the full pipe instead of spending it.
        if captured.dropped > 0 {
            tokio::time::sleep(DRAIN_PAUSE).await;
        }
    }
}

/// The pause after each read once a stream has passed `ARTIFACT_BYTES`,
/// which bounds its drain to about 64 MiB/s.
const DRAIN_PAUSE: Duration = Duration::from_millis(1);

/// Resolves true once the daemon's stop is said on `stopping`; never, should
/// no stop be said.
async fn said(stopping: &mut watch::Receiver<bool>) -> bool {
    stopping.wait_for(|stopping| *stopping).await.is_ok()
}

/// How a shell command ended: on its own, killed at its timeout, or
/// ended by the daemon's stop.
pub enum Exit {
    Status(std::process::ExitStatus),
    TimedOut,
    Stopped,
}

/// What ended a running command's wait on it.
#[cfg(unix)]
enum Ended {
    Exited(std::process::ExitStatus),
    TimedOut,
    Stopped,
}

/// bash, as other harnesses run commands, where it is installed; else sh.
#[cfg(unix)]
fn shell_path() -> &'static str {
    static PATH: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    PATH.get_or_init(|| match Path::new("/bin/bash").exists() {
        true => "/bin/bash",
        false => "/bin/sh",
    })
}

/// What a bot's command's environment changes from the daemon's own: the
/// names taken out (the credentials the daemon holds and withholds), then
/// what is set, the later winning: `environment`, the caller's and the
/// bot's, last.
pub fn shell_environment<'a>(
    registry: &'a Registry,
    environment: &'a [(String, String)],
) -> (Vec<String>, impl Iterator<Item = (&'a str, &'a str)>) {
    let mut removed = registry.credentials.names();
    // A set AGENT_PARENT names this bot's creator and nothing else; a root
    // bot must not pass on one the daemon itself was started with. Likewise
    // a set AGENT_EFFORT or AGENT_SPEED is this bot's own.
    removed.extend(
        [
            "AGENT_PARENT",
            "AGENT_PARENT_ID",
            "AGENT_EFFORT",
            "AGENT_SPEED",
        ]
        .map(String::from),
    );
    // No command has a terminal: plain output and no pager, as other
    // harnesses run commands. Text is UTF-8 even when the daemon was
    // started with no language set (launchd, systemd, a bare SSH session),
    // as Codex sets it for every command. AI_AGENT tells tools an agent
    // runs them, as fx sets it. What the caller or bot sets still wins.
    let set = [
        ("AI_AGENT", "agent"),
        ("TERM", "dumb"),
        ("NO_COLOR", "1"),
        ("LANG", "C.UTF-8"),
        ("LC_CTYPE", "C.UTF-8"),
        ("LC_ALL", "C.UTF-8"),
        ("PAGER", "cat"),
        ("GIT_PAGER", "cat"),
        ("GH_PAGER", "cat"),
    ]
    .into_iter()
    .chain(
        (registry.environment.iter().chain(environment))
            .map(|(name, value)| (name.as_str(), value.as_str())),
    );
    (removed, set)
}

/// A bot's command's whole environment: the daemon's own as
/// [`shell_environment`] changes it, for a command run as the bot outside
/// a turn (`lend`). A variable that is not UTF-8 is left out.
pub fn shell_environment_whole(
    registry: &Registry,
    environment: &[(String, String)],
) -> std::collections::BTreeMap<String, String> {
    let (removed, set) = shell_environment(registry, environment);
    let mut whole: std::collections::BTreeMap<String, String> = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .filter(|(name, _)| !removed.contains(name))
        .collect();
    whole.extend(set.map(|(name, value)| (name.to_owned(), value.to_owned())));
    whole
}

/// What a command that could not start in `folder` says: that the folder
/// is not there, when it is not, as a missing `workdir` leaves it, or the
/// system's own words. Looked at only once a start failed.
#[cfg(unix)]
pub(crate) fn not_started(error: std::io::Error, folder: &Path) -> Error {
    // The command has no bound of its own, as in Codex: the system's is
    // the one it meets, on the arguments it passes the shell.
    if error.raw_os_error() == Some(libc::E2BIG) {
        return Error::with(
            "command_too_long",
            "the system refused to start a command this long (E2BIG)",
        );
    }
    if error.kind() == std::io::ErrorKind::NotFound && !folder.is_dir() {
        return Error::with(
            "path_not_found",
            format!("{} is not a folder to run the command in", folder.display()),
        );
    }
    error.into()
}

/// `shell_path() args...` in the workspace, with the registry's
/// environment and none of the credentials the daemon holds, and when its
/// sandbox is gone, for the sandbox's hold to wait for.
#[cfg(unix)]
fn sh(
    args: &[&str],
    workspace: &Path,
    registry: &Registry,
    environment: &[(String, String)],
    sandbox: Option<&Policy>,
    detached: bool,
) -> Result<(
    tokio::process::Command,
    crate::sandbox::Ended,
    crate::sandbox::Handed,
)> {
    let (mut process, ended, handed) = match sandbox {
        Some(policy) => crate::sandbox::command(policy, shell_path(), args, detached)?,
        None => {
            let mut process = tokio::process::Command::new(shell_path());
            process.args(args);
            (
                process,
                crate::sandbox::Ended::none(),
                crate::sandbox::Handed::none(),
            )
        }
    };
    let (removed, set) = shell_environment(registry, environment);
    for name in removed {
        process.env_remove(name);
    }
    for (name, value) in set {
        process.env(name, value);
    }
    if let Some(policy) = sandbox {
        crate::sandbox::through_proxy(policy, &mut process)?;
    }
    // A sandboxed command reaches the daemon through its bot's own socket.
    if let Some(own) = sandbox.and_then(Policy::reach) {
        process.env("AGENT_SOCKET", own);
    }
    process.current_dir(workspace);
    Ok((process, ended, handed))
}

/// A detached command once started: its pid, which leads its session and
/// process group, and what tells that leader from a later process given
/// the same pid, recorded with its handle so a daemon started later can
/// still find it and stop it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Detached {
    pub pid: u32,
    /// When the leader started, as the kernel counts it; none where it
    /// could not be read.
    pub since: Option<u64>,
}

/// What a tracked detached command reports its end to, and what stops it
/// on its handle.
pub struct Tracked {
    pub stopper: Stopper,
    pub done: tokio::sync::oneshot::Sender<Result<Outcome>>,
}

/// Start a command in a new session for a service that must outlive the
/// turn and the daemon. Its output is discarded: a command that wants a log
/// redirects itself.
/// No process slot applies to it; a lasting one does. Tracked, it is a proc
/// handle its agent or a person stops, and its end goes to `done` once
/// nothing it left in its group runs; the pull cord kills it either way. An
/// async waiter reaps it on exit; its lasting slot is released once nothing
/// it left in its group runs either.
#[cfg(unix)]
async fn detach(
    cord: Cord,
    command: &str,
    workspace: &Path,
    registry: &Registry,
    environment: &[(String, String)],
    sandbox: Option<Arc<Policy>>,
    mut tracked: Option<Tracked>,
) -> Result<Detached> {
    // The cord as it was when the start was decided: a pull since, during
    // the setup too, ends the command as soon as its watcher has it.
    let Cord(pulls, _) = cord;
    let stopper = tracked.as_mut().map(|tracked| &mut tracked.stopper);
    let spawned = match Cord(pulls.clone(), registry.stopping.subscribe()).check() {
        Ok(()) => spawn_detached(command, workspace, registry, environment, sandbox, stopper).await,
        Err(error) => Err(error),
    };
    let (child, init, detached, sandboxed, started, held) = match spawned {
        Ok(spawned) => spawned,
        // A command that never started ends here, as its own call says.
        Err(error) => {
            if let Some(tracked) = tracked {
                let _ = tracked.done.send(Err(error.clone()));
            }
            return Err(error);
        }
    };
    // The watcher owns the child from here, before anything is awaited:
    // a caller dropped meanwhile leaves no command that nothing watches.
    let (read, since) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        // Its leader's start, read off the runtime thread as every file is.
        let pid = detached.pid;
        let since = tokio::task::spawn_blocking(move || leader_since(pid))
            .await
            .ok()
            .flatten();
        let _ = read.send(since);
        watch_detached(
            pulls,
            Leader::Child(child, init),
            pid,
            sandboxed,
            started,
            tracked,
            held,
        )
        .await;
    });
    Ok(Detached {
        since: since.await.ok().flatten(),
        ..detached
    })
}

/// A detached command started: its child, what finds its sandbox's init,
/// its pid (its leader's start is read once its watcher owns it), whether
/// a sandbox holds it, when it started, and what it holds while it runs.
#[cfg(unix)]
type Spawned = (
    tokio::process::Child,
    Option<crate::sandbox::Init>,
    Detached,
    bool,
    std::time::Instant,
    Box<dyn Send>,
);

#[cfg(unix)]
async fn spawn_detached(
    command: &str,
    workspace: &Path,
    registry: &Registry,
    environment: &[(String, String)],
    sandbox: Option<Arc<Policy>>,
    stopper: Option<&mut Stopper>,
) -> Result<Spawned> {
    use std::process::Stdio;
    // Tracked, it runs under a shell that records how it exited in a file
    // beside the store, as podman's conmon does: a daemon that finds it
    // again is not its parent, so it learns that only from the file.
    let exit = match stopper
        .as_deref()
        .and_then(|stopper| registry.exit_file(stopper.listed.id))
    {
        Some(file) => (tokio::task::spawn_blocking(move || exit_writer(&file).ok()).await)
            .ok()
            .flatten(),
        None => None,
    };
    let shell = shell_path();
    let args: &[&str] = match exit {
        Some(_) => &["-c", RECORDS_EXIT, shell, command],
        None => &["-c", command],
    };
    let (mut process, ended, handed) = sh(
        args,
        workspace,
        registry,
        environment,
        sandbox.as_deref(),
        true,
    )?;
    process
        .stdin(Stdio::null())
        .stdout(exit.map_or_else(Stdio::null, Stdio::from))
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe and touches no parent state.
    unsafe {
        process.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    // Admission is atomic across concurrent turns. The child and its permit
    // move into one waiter, so no reusable PID is polled after Tokio reaps it.
    let permit = registry.lasting()?;
    // What the sandbox holds in place stays held while the command runs.
    let sandboxed = sandbox.is_some();
    let mut held = crate::sandbox::hold_for(sandbox.as_deref()).await;
    // The bot's socket listens while anything the command left in its
    // group runs, not only while the command itself does.
    let listening = sandbox.as_ref().and_then(|policy| policy.listening.clone());
    // A stop on its handle during the setup: it never runs.
    if let Some(stopper) = stopper {
        stopper.check()?;
    }
    let started = std::time::Instant::now();
    let child = handed
        .spawn(&mut process)
        .map_err(|e| not_started(e, workspace))?;
    // Its sandbox is held until it is gone, not only the command.
    drop(process);
    let init = ended.init();
    if let Some(held) = &mut held {
        held.waits_for(ended);
    }
    let pid = child.id().ok_or(Error::new("shell_spawn_failed"))?;
    let held: Box<dyn Send> = Box::new((permit, held, listening));
    Ok((
        child,
        init,
        Detached { pid, since: None },
        sandboxed,
        started,
        held,
    ))
}

/// The shell a tracked detached command runs under, given the shell as
/// `$0` and the command as `$1`: it runs the command as a shell started
/// for it alone would, writing nowhere, then writes the exit status on
/// its own output, a file beside the store, and exits with it. The status
/// is taken in an and-or list, so an errexit the environment sets
/// (`SHELLOPTS`) ends neither shell before it is written. A SIGTERM that
/// stops the command is caught, not ignored, so the command still gets it
/// and this shell waits for the command to end within its grace.
const RECORDS_EXIT: &str =
    r#"trap : TERM; "$0" -c "$1" >/dev/null && s=0 || s=$?; echo "$s"; exit "$s""#;

/// The file a detached command's shell records how it exited in, made
/// empty, in a folder only the person reads. A link in its place is
/// refused, never followed.
#[cfg(unix)]
fn exit_writer(file: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    if let Some(folder) = file.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(folder)?;
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(file)
}

/// The most bytes an exit record holds: a status and its newline.
#[cfg(unix)]
const RECORD_BOUND: u64 = 16;

/// The exit status a detached command's shell recorded in `file`; none
/// where it recorded none, as for a command an earlier version started or
/// one whose shell was killed first, or where the file holds more than a
/// status would.
#[cfg(unix)]
async fn recorded_exit(file: Option<PathBuf>) -> Option<i32> {
    use std::io::Read;
    let file = file?;
    tokio::task::spawn_blocking(move || {
        let mut text = String::new();
        std::fs::File::open(file)
            .ok()?
            .take(RECORD_BOUND + 1)
            .read_to_string(&mut text)
            .ok()?;
        if text.len() as u64 > RECORD_BOUND {
            return None;
        }
        text.trim().parse().ok()
    })
    .await
    .ok()
    .flatten()
}

/// A command's end with exit status `code`, as `success` says it went.
fn exit_result(code: Option<i32>, success: bool, wall_time_ms: u64) -> Outcome {
    Outcome {
        failed: !success,
        ..Outcome::text(
            json!({"exit_code":code,"success":success,"wall_time_ms":wall_time_ms}).to_string(),
        )
    }
}

/// The end of a detached command found ended, or with its leader ended,
/// as a daemon starts: with the exit status its shell recorded, if any.
fn ended_unwatched(code: Option<i32>) -> Outcome {
    let mut value = json!({"exit_code":code,"detail":"it ended, or its first process did, while no daemon watched it; what it left running is no longer tracked"});
    if let Some(code) = code {
        value["success"] = (code == 0).into();
    }
    Outcome {
        failed: code.is_some_and(|code| code != 0),
        ..Outcome::text(value.to_string())
    }
}

/// The leader of a detached command's group, as its watcher knows it.
#[cfg(unix)]
enum Leader {
    /// This daemon started it: its child, whose exit it waits on, and what
    /// finds the init of its sandbox's pid namespace, where one is.
    Child(tokio::process::Child, Option<crate::sandbox::Init>),
    /// An earlier daemon did: its start time, read once a second while it
    /// runs, one file, never a walk of every process, and the file its
    /// shell records how it exited in.
    Found { since: u64, exit: Option<PathBuf> },
}

/// The init of the pid namespace a sandboxed detached command runs in, on
/// Linux: its pid and when it started. bubblewrap exits once the command
/// has, but its init runs on while anything in the namespace does, and
/// killing the init ends everything in it, whatever left the command's
/// group or session.
#[cfg(unix)]
#[derive(Clone, Copy)]
struct Namespace {
    pid: u32,
    since: u64,
}

#[cfg(unix)]
impl Namespace {
    async fn runs(self) -> bool {
        tokio::task::spawn_blocking(move || leader_runs(self.pid, self.since))
            .await
            .unwrap_or(false)
    }

    /// Send `signal` to the init, or with `group` to the group it leads,
    /// which holds the command, while the init is still the one that
    /// started then.
    async fn signal(self, signal: libc::c_int, group: bool) {
        let target = if group {
            -(self.pid as i32)
        } else {
            self.pid as i32
        };
        let _ = tokio::task::spawn_blocking(move || {
            if leader_runs(self.pid, self.since) {
                // SAFETY: kill only signals the process; it touches no memory.
                unsafe { libc::kill(target, signal) };
            }
        })
        .await;
    }
}

/// The namespace whose init `init` finds, while that init runs.
#[cfg(target_os = "linux")]
async fn namespace_of(init: &Option<Arc<crate::sandbox::Init>>) -> Option<Namespace> {
    let init = init.clone()?;
    tokio::task::spawn_blocking(move || {
        let pid = init.pid()?;
        let since = leader_since(pid)?;
        // Read while the init still ran, so its pid was no other's yet.
        init.runs().then_some(Namespace { pid, since })
    })
    .await
    .ok()
    .flatten()
}
#[cfg(all(unix, not(target_os = "linux")))]
async fn namespace_of(_: &Option<Arc<crate::sandbox::Init>>) -> Option<Namespace> {
    None
}

/// The namespace bubblewrap, the process `pid`, made, while it runs.
#[cfg(target_os = "linux")]
async fn namespace_under(pid: u32) -> Option<Namespace> {
    tokio::task::spawn_blocking(move || {
        children(pid).into_iter().find_map(|init| {
            let init = init as u32;
            let since = leader_since(init)?;
            // Still bubblewrap's child once its start was read: the init.
            (stat(Path::new(&format!("/proc/{init}/stat")))?.parent == pid)
                .then_some(Namespace { pid: init, since })
        })
    })
    .await
    .ok()
    .flatten()
}
#[cfg(all(unix, not(target_os = "linux")))]
async fn namespace_under(_: u32) -> Option<Namespace> {
    None
}

/// Watch detached command `pid` until nothing it left runs: its `leader`,
/// the child this daemon started or one an earlier daemon did, found
/// again, then what it left in its group, or, `sandboxed` on Linux, in its
/// pid namespace. A pull of the cord or a stop on its handle kills the
/// group and the namespace; `held` (its lasting slot, what its sandbox
/// keeps in place) goes with its end, which goes to `tracked`'s `done`.
#[cfg(unix)]
async fn watch_detached(
    mut pulls: watch::Receiver<u64>,
    leader: Leader,
    pid: u32,
    sandboxed: bool,
    started: std::time::Instant,
    tracked: Option<Tracked>,
    held: Box<dyn Send>,
) {
    let group = pid as i32;
    let (mut stop, listed, done) = match tracked {
        Some(Tracked { stopper, done }) => {
            let Stopper { stop, listed } = stopper;
            (Some(stop), Some(listed), Some(done))
        }
        None => (None, None, None),
    };
    // How it ended, once it did: the leader's own status, when this daemon
    // is its parent, and what ended it otherwise.
    let mut ended: Option<Result<Option<std::process::ExitStatus>>> = None;
    let mut exit = None;
    // Its sandbox's pid namespace, once found, and, when this daemon
    // started it, what tells when the namespace's init has exited.
    let mut namespace = None;
    let mut init = None;
    match leader {
        Leader::Found { since, exit: file } => {
            exit = file;
            let runs = move || async move {
                tokio::task::spawn_blocking(move || leader_runs(pid, since))
                    .await
                    .unwrap_or(false)
            };
            while ended.is_none() && runs().await {
                // Found while bubblewrap runs: once it has exited, its
                // init is no longer its child.
                if sandboxed && namespace.is_none() {
                    namespace = namespace_under(pid).await;
                }
                tokio::select! {
                    Ok(()) = pulls.changed() => {
                        end_detached(pid, sandboxed, None, namespace).await;
                        ended = Some(Err(stopped_by_pause()));
                    }
                    kill = stop_sent(&mut stop) => {
                        end_detached(pid, sandboxed, None, namespace).await;
                        ended = Some(Err(stopped(kill)));
                    }
                    () = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
                }
            }
        }
        Leader::Child(mut child, found) => {
            init = found.map(Arc::new);
            ended = tokio::select! {
                // Its end is the group's or the namespace's, below; the
                // leader's status is what it says of how it went.
                status = child.wait() => Some(Ok(status.ok())),
                Ok(()) = pulls.changed() => {
                    let namespace = namespace_of(&init).await;
                    end_detached(pid, sandboxed, Some(&mut child), namespace).await;
                    let _ = child.wait().await;
                    Some(Err(stopped_by_pause()))
                }
                kill = stop_sent(&mut stop) => {
                    let namespace = namespace_of(&init).await;
                    end_detached(pid, sandboxed, Some(&mut child), namespace).await;
                    let _ = child.wait().await;
                    Some(Err(stopped(kill)))
                }
            };
            namespace = namespace_of(&init).await;
        }
    }
    // What it left running, as `cmd &` leaves, is still the pull's or its
    // handle's to end, and still holds the command's place, so a launcher
    // that starts a service and exits does not hand its slot to the next
    // while the service runs: what runs in its pid namespace, sandboxed on
    // Linux, until the init has exited, as its pipe tells, or, found again,
    // looked at each second.
    while let (None | Some(Ok(_)), Some(left)) = (&ended, namespace) {
        if !left.runs().await {
            break;
        }
        let exited = async {
            match &init {
                Some(init) => init.exited().await,
                None => tokio::time::sleep(std::time::Duration::from_secs(1)).await,
            }
        };
        tokio::select! {
            Ok(()) = pulls.changed() => {
                end_detached(pid, sandboxed, None, namespace).await;
                ended = Some(Err(stopped_by_pause()));
            }
            kill = stop_sent(&mut stop) => {
                end_detached(pid, sandboxed, None, namespace).await;
                ended = Some(Err(stopped(kill)));
            }
            () = exited => {}
        }
    }
    // Otherwise what is left in its group, looked for each second until
    // the group is empty. The kernel keeps a group's id from new processes
    // while any member lives, so only that last second could see it reused.
    let members = move || async move {
        tokio::task::spawn_blocking(move || group_members(group))
            .await
            .unwrap_or(Members::Gone)
    };
    // Where only exited members answer, a walk of /proc is no one moment
    // and can miss a member forked while it read: three walks a second
    // apart must agree that nothing runs.
    let mut exited = 0;
    while namespace.is_none() && !matches!(ended, Some(Err(_))) && exited < 3 {
        match members().await {
            Members::Gone => break,
            Members::Running => exited = 0,
            Members::Exited => exited += 1,
        }
        if exited == 3 {
            break;
        }
        tokio::select! {
            Ok(()) = pulls.changed() => {
                end_detached(pid, sandboxed, None, None).await;
                ended = Some(Err(stopped_by_pause()));
            }
            kill = stop_sent(&mut stop) => {
                end_detached(pid, sandboxed, None, None).await;
                ended = Some(Err(stopped(kill)));
            }
            () = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
        }
    }
    drop((held, listed));
    let Some(done) = done else { return };
    let wall_time_ms = started.elapsed().as_millis() as u64;
    let _ = done.send(match ended {
        Some(Err(error)) => Err(error),
        Some(Ok(Some(status))) => Ok(exit_result(status.code(), status.success(), wall_time_ms)),
        // An earlier daemon was its parent: how its leader exited is what
        // its shell recorded.
        _ => Ok(match recorded_exit(exit).await {
            Some(code) => exit_result(Some(code), code == 0, wall_time_ms),
            None => Outcome::text(
                json!({"exit_code":null,"wall_time_ms":wall_time_ms,
                    "detail":"its exit status was not recorded"})
                .to_string(),
            ),
        }),
    });
}

/// Stop detached command `pid`: SIGTERM to its group, or the group its
/// `namespace`'s init leads, then, once its leader has exited, when this
/// daemon started it, its `child`, or `STOP_GRACE` has passed, SIGKILL to
/// its namespace's init, which ends all of it, or else to what is left of
/// its group and, `sandboxed` on Linux, the namespace bubblewrap runs.
#[cfg(unix)]
async fn end_detached(
    pid: u32,
    sandboxed: bool,
    child: Option<&mut tokio::process::Child>,
    namespace: Option<Namespace>,
) {
    let group = pid as i32;
    match namespace {
        Some(namespace) => namespace.signal(libc::SIGTERM, true).await,
        None => terminate(group, sandboxed).await,
    }
    match child {
        Some(child) => {
            let _ = tokio::time::timeout(STOP_GRACE, child.wait()).await;
        }
        None => tokio::time::sleep(STOP_GRACE).await,
    }
    // With its namespace known, killing the init ends all of it, and
    // bubblewrap, the one process of its own group outside, exits with the
    // init; that group may be gone by then and its id another's.
    if let Some(namespace) = namespace {
        return namespace.signal(libc::SIGKILL, false).await;
    }
    if sandboxed {
        end_namespace(pid).await;
    }
    // SAFETY: kill with a negative pid signals the process group setsid
    // made this command lead; it touches no memory.
    unsafe { libc::kill(-group, libc::SIGKILL) };
}

/// Until a stop comes on a detached command's handle; never without one,
/// or once what would send it is gone.
async fn stop_sent(stop: &mut Option<tokio::sync::oneshot::Receiver<Kill>>) -> Kill {
    if let Some(receiver) = stop {
        let got = receiver.await;
        // A finished receiver is never polled again.
        *stop = None;
        if let Ok(kill) = got {
            return kill;
        }
    }
    std::future::pending().await
}

/// When process `pid` started, as the kernel counts it: what tells a
/// detached command's leader from a later process given its pid.
#[cfg(target_os = "linux")]
fn leader_since(pid: u32) -> Option<u64> {
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    let after = &stat[stat.iter().rposition(|&b| b == b')')? + 1..];
    // `starttime` is the stat file's 22nd field, the 20th after comm.
    let field = after
        .split(u8::is_ascii_whitespace)
        .filter(|field| !field.is_empty())
        .nth(19)?;
    std::str::from_utf8(field).ok()?.parse().ok()
}
#[cfg(target_os = "macos")]
fn leader_since(pid: u32) -> Option<u64> {
    // SAFETY: a zeroed proc_bsdinfo is valid; proc_pidinfo fills it.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: the buffer is a proc_bsdinfo of `size` bytes this function owns.
    let read = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    (read == size).then(|| info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
}
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn leader_since(_: u32) -> Option<u64> {
    None
}

/// Whether process `pid`, which started at `since`, still runs: on Linux
/// not a zombie, which an init that does not reap orphans leaves for good,
/// unless another of its threads runs. Elsewhere init reaps orphans.
#[cfg(target_os = "linux")]
fn leader_runs(pid: u32, since: u64) -> bool {
    leader_since(pid) == Some(since)
        && stat(Path::new(&format!("/proc/{pid}/stat")))
            .is_some_and(|info| !exited(info.state) || threads_run(&pid.to_string()))
}
#[cfg(all(unix, not(target_os = "linux")))]
fn leader_runs(pid: u32, since: u64) -> bool {
    leader_since(pid) == Some(since)
}

/// Whether detached command `detached`, which an earlier daemon started,
/// still runs as itself: its leader is the process that started then, by
/// its start time, not a later one given its pid, has not exited, and its
/// group has a member. A group whose leader has gone is not taken for it: while no
/// daemon watched, the group may have ended and its id gone to another,
/// and a stop on the handle would kill that one.
#[cfg(unix)]
fn still_runs(detached: Detached) -> bool {
    let Some(since) = detached.since else {
        return false;
    };
    leader_runs(detached.pid, since) && !matches!(group_members(detached.pid as i32), Members::Gone)
}

/// What is left of a detached command's process group.
#[cfg(unix)]
enum Members {
    /// Nothing answers a signal.
    Gone,
    Running,
    /// Only members that have exited were seen, though something answers.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Exited,
}

/// What is left of a process group. A member that has exited still answers
/// a signal until it is reaped, and an init that does not reap orphans, as
/// some containers run, leaves it so for good: on Linux only a member that
/// is not a zombie runs, and a process whose main thread has exited is a
/// zombie only once its other threads have too. Elsewhere init reaps orphans.
#[cfg(target_os = "linux")]
fn group_members(group: i32) -> Members {
    // SAFETY: kill with a negative pid and signal 0 only checks the group.
    if unsafe { libc::kill(-group, 0) } != 0 {
        return Members::Gone;
    }
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Members::Running;
    };
    let running = entries.flatten().any(|entry| {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .filter(|n| n.bytes().all(|b| b.is_ascii_digit()))
        else {
            return false;
        };
        let Some(info) = stat(&entry.path().join("stat")) else {
            return false;
        };
        info.group == group && (!exited(info.state) || threads_run(pid))
    });
    if running {
        Members::Running
    } else {
        Members::Exited
    }
}
#[cfg(target_os = "linux")]
struct ProcessStat {
    state: u8,
    parent: u32,
    group: i32,
}

/// Read the first fields of a `/proc` stat file, `pid (comm) state
/// ppid pgrp ...`. comm is the process's name, any bytes up to 15 of them:
/// spaces, parens, and UTF-8 the kernel cut short included.
#[cfg(target_os = "linux")]
fn stat(path: &Path) -> Option<ProcessStat> {
    let stat = std::fs::read(path).ok()?;
    let after = &stat[stat.iter().rposition(|&b| b == b')')? + 1..];
    let mut fields = after
        .split(u8::is_ascii_whitespace)
        .filter(|field| !field.is_empty());
    Some(ProcessStat {
        state: *fields.next()?.first()?,
        parent: std::str::from_utf8(fields.next()?).ok()?.parse().ok()?,
        group: std::str::from_utf8(fields.next()?).ok()?.parse().ok()?,
    })
}
#[cfg(target_os = "linux")]
fn exited(state: u8) -> bool {
    matches!(state, b'Z' | b'X')
}
/// Whether any thread of a process whose main thread is a zombie still runs.
#[cfg(target_os = "linux")]
fn threads_run(pid: &str) -> bool {
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return false;
    };
    tasks
        .flatten()
        .any(|task| stat(&task.path().join("stat")).is_some_and(|info| !exited(info.state)))
}
#[cfg(all(unix, not(target_os = "linux")))]
fn group_members(group: i32) -> Members {
    // SAFETY: kill with a negative pid and signal 0 only checks the group.
    if unsafe { libc::kill(-group, 0) == 0 } {
        Members::Running
    } else {
        Members::Gone
    }
}

/// End the pid namespace a sandboxed detached command runs in. bubblewrap,
/// the process `pid`, starts the namespace's init as its child in a session
/// of its own and, for a detached command, does not take it down when it
/// dies; killing that init ends every process in the namespace.
#[cfg(target_os = "linux")]
async fn end_namespace(pid: u32) {
    for init in namespace_inits(pid).await {
        // SAFETY: kill only signals the process; it touches no memory.
        unsafe { libc::kill(init, libc::SIGKILL) };
    }
}
/// sandbox-exec runs the command in its own place: its group is the command's.
#[cfg(all(unix, not(target_os = "linux")))]
async fn end_namespace(_: u32) {}

/// The init of each pid namespace bubblewrap, the process `pid`, started:
/// its children.
#[cfg(target_os = "linux")]
async fn namespace_inits(pid: u32) -> Vec<i32> {
    tokio::task::spawn_blocking(move || children(pid))
        .await
        .unwrap_or_default()
}

/// The children of process `pid`.
#[cfg(target_os = "linux")]
fn children(pid: u32) -> Vec<i32> {
    let path = format!("/proc/{pid}/task/{pid}/children");
    if let Ok(children) = std::fs::read_to_string(path) {
        return children
            .split_whitespace()
            .filter_map(|c| c.parse().ok())
            .collect();
    }
    children_by_parent(pid)
}

/// Linux can be built without CONFIG_PROC_CHILDREN. On those hosts only,
/// find the direct children by their parent field when stopping a command.
#[cfg(target_os = "linux")]
fn children_by_parent(parent: u32) -> Vec<i32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let pid = entry.file_name().to_str()?.parse::<i32>().ok()?;
            (stat(&entry.path().join("stat"))?.parent == parent).then_some(pid)
        })
        .collect()
}

/// How long a stopped command has to end after SIGTERM before SIGKILL ends
/// what is left of its group: Codex's grace for a cancelled command. A
/// command that reaches its timeout gets none, as in Codex.
#[cfg(unix)]
const STOP_GRACE: Duration = Duration::from_millis(50);

/// Ask the command whose process group `group` leads to stop: SIGTERM to
/// its group. Sandboxed on Linux, the group is bubblewrap's, which SIGTERM
/// would end at once and the namespace with it, before the command could
/// act on it; the command runs in the group its namespace's init leads, in
/// a session of its own, and that group is sent it instead. The init,
/// which has no handler for it, ignores it; SIGKILL after still ends it.
#[cfg(unix)]
async fn terminate(group: i32, sandboxed: bool) {
    #[cfg(target_os = "linux")]
    if sandboxed {
        for init in namespace_inits(group as u32).await {
            // SAFETY: kill only signals the group; it touches no memory.
            unsafe { libc::kill(-init, libc::SIGTERM) };
        }
        return;
    }
    let _ = sandboxed;
    // SAFETY: kill only signals the group; it touches no memory.
    unsafe { libc::kill(-group, libc::SIGTERM) };
}

#[cfg(not(unix))]
async fn detach(
    _: Cord,
    _: &str,
    _: &Path,
    _: &Registry,
    _: &[(String, String)],
    _: Option<Arc<Policy>>,
    _: Option<Tracked>,
) -> Result<Detached> {
    fail("shell_platform_unsupported")
}

/// A running command's process group, which a stop ends as Codex ends a
/// cancelled command: dropped with the future that runs it, it is sent
/// SIGTERM, given `STOP_GRACE` to end, and then SIGKILL, by a task of its
/// own, since a drop cannot wait. Its pipes stay open through the grace,
/// read and discarded, so what the command writes as it cleans up neither
/// blocks it nor ends it with SIGPIPE. With no runtime to run that task,
/// or once the task itself is dropped, as the daemon ends, SIGKILL goes at
/// once. Only the group created for this command is signalled; escaped
/// sessions require external isolation.
#[cfg(unix)]
struct ProcessGroup {
    child: Option<tokio::process::Child>,
    stdout: Option<tokio::process::ChildStdout>,
    stderr: Option<tokio::process::ChildStderr>,
    /// 0 once the command has ended and its group was killed.
    group: i32,
    sandboxed: bool,
    /// Whether a drop gives it the grace, or kills it at once.
    grace: bool,
    /// Its process slot, given back once its group is killed, after a
    /// stop's grace too: a command that outlives its call still counts.
    slot: Option<Slot>,
}

#[cfg(unix)]
impl ProcessGroup {
    async fn stop(mut self) {
        terminate(self.group, self.sandboxed).await;
        let drained = async {
            tokio::join!(discard(self.stdout.as_mut()), discard(self.stderr.as_mut()));
            std::future::pending::<()>().await
        };
        if let Some(child) = &mut self.child {
            tokio::select! {
                _ = tokio::time::timeout(STOP_GRACE, child.wait()) => {}
                () = drained => {}
            }
        }
        // What is left of the group, its leader's end within the grace or
        // not, as Codex escalates. Nothing is awaited between the leader's
        // reaping and this.
        // SAFETY: kill takes no pointers; the group is this command's own.
        unsafe {
            libc::kill(-self.group, libc::SIGKILL);
        }
        self.group = 0;
    }
}

/// Read `pipe` to its end, keeping nothing.
#[cfg(unix)]
async fn discard(pipe: Option<&mut (impl AsyncRead + Unpin)>) {
    let Some(pipe) = pipe else { return };
    let mut buffer = [0u8; 8192];
    while matches!(pipe.read(&mut buffer).await, Ok(1..)) {}
}

#[cfg(unix)]
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if self.group <= 1 {
            return;
        }
        if self.grace
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let stopping = ProcessGroup {
                child: self.child.take(),
                stdout: self.stdout.take(),
                stderr: self.stderr.take(),
                group: std::mem::take(&mut self.group),
                sandboxed: self.sandboxed,
                grace: false,
                slot: self.slot.take(),
            };
            drop(runtime.spawn(stopping.stop()));
            return;
        }
        // SAFETY: kill takes no pointers; the group is this command's own.
        unsafe {
            libc::kill(-self.group, libc::SIGKILL);
        }
    }
}

/// How long a command's pipes are read on for their end once its group is
/// killed. Everything the group wrote is read first; only a process that
/// left the group can still hold a pipe open, and it is not waited for.
#[cfg(unix)]
const PIPES_END: Duration = Duration::from_millis(100);

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
async fn shell(
    command: &str,
    workspace: &Path,
    timeout: Option<Duration>,
    registry: &Registry,
    environment: &[(String, String)],
    sandbox: Option<&Policy>,
    held: Option<&mut crate::sandbox::Hold>,
    spill: Option<&Spill>,
    peek: Option<&Peek>,
    slot: Slot,
) -> Result<(Captured, Captured, Exit, Duration)> {
    let run = |sandbox, held, slot| {
        run(
            command,
            workspace,
            timeout,
            registry,
            environment,
            sandbox,
            held,
            spill,
            peek,
            slot,
        )
    };
    // A sandbox that could not start ran nothing: one of the folders it was
    // to show went in the moment after its policy was built, as a
    // repository's `worktrees` folder goes with its last linked worktree.
    // It is built again from the folders as they are now and started once
    // more; one that still can't start fails the call, in bubblewrap's words.
    let (slot, fresh) = match run(sandbox, held, slot).await? {
        Ok(done) => return Ok(done),
        Err((slot, said)) => {
            // Building it reads the folders: off the runtime thread.
            let built = sandbox.cloned();
            let fresh =
                tokio::task::spawn_blocking(move || built.and_then(|built| built.rebuilt()))
                    .await
                    .map_err(|_| Error::new("sandbox_unavailable"))?;
            match fresh {
                Some(fresh) => (slot, fresh?),
                None => return Err(Error::with("sandbox_unavailable", said)),
            }
        }
    };
    let mut held = crate::sandbox::hold(&fresh).await;
    run(Some(&fresh), Some(&mut held), slot)
        .await?
        .map_err(|(_, said)| Error::with("sandbox_unavailable", said))
}

/// One start of a command: done, or its sandbox never started it, with its
/// slot given back and bubblewrap's words on why.
#[cfg(unix)]
type Ran = std::result::Result<(Captured, Captured, Exit, Duration), (Slot, String)>;

/// [`shell`] once.
#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
async fn run(
    command: &str,
    workspace: &Path,
    timeout: Option<Duration>,
    registry: &Registry,
    environment: &[(String, String)],
    sandbox: Option<&Policy>,
    held: Option<&mut crate::sandbox::Hold>,
    spill: Option<&Spill>,
    peek: Option<&Peek>,
    slot: Slot,
) -> Result<Ran> {
    use std::process::Stdio;
    if let Some(peek) = peek {
        peek.runs_in(workspace);
    }
    // The daemon's stop ends it, its output kept, as its timeout would; a
    // command the stop came before never starts.
    let mut stopping = registry.stopping.subscribe();
    if *stopping.borrow_and_update() {
        return Err(not_started_by_shutdown());
    }
    let (mut process, mut ended, handed) = sh(
        &["-c", command],
        workspace,
        registry,
        environment,
        sandbox,
        false,
    )?;
    let begun = ended.started();
    process
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    let child = handed
        .spawn(&mut process)
        .map_err(|e| not_started(e, workspace))?;
    // Its sandbox is held until it is gone, not only the command.
    drop(process);
    if let Some(held) = held {
        held.waits_for(ended);
    }
    let started = tokio::time::Instant::now();
    let group = child.id().ok_or(Error::new("shell_spawn_failed"))? as i32;
    let mut child = child;
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let mut owned = ProcessGroup {
        child: Some(child),
        stdout,
        stderr,
        group,
        sandboxed: sandbox.is_some(),
        grace: true,
        slot: Some(slot),
    };
    let stdout = (owned.stdout.as_mut()).ok_or(Error::new("shell_pipe_failed"))?;
    let stderr = (owned.stderr.as_mut()).ok_or(Error::new("shell_pipe_failed"))?;
    let child = owned
        .child
        .as_mut()
        .ok_or(Error::new("shell_spawn_failed"))?;
    let waiting = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (mut out, mut err) = (
        Captured::spilling(spill, "stdout", &waiting, peek, started),
        Captured::spilling(spill, "stderr", &waiting, peek, started),
    );
    let status = {
        let reads =
            async { tokio::try_join!(capture(stdout, &mut out), capture(stderr, &mut err)) };
        tokio::pin!(reads);
        // No timeout arms no timer: the command's own end is all it waits on.
        let deadline = async {
            match timeout {
                Some(timeout) => tokio::time::sleep(timeout).await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(deadline);
        // The command's own return ends it, not its pipes' end: a job it
        // left running holds them open for as long as it runs, and goes
        // with the group below.
        let mut read = false;
        let status = loop {
            tokio::select! {
                done = &mut reads, if !read => {
                    done?;
                    read = true;
                }
                status = child.wait() => break Ended::Exited(status?),
                () = &mut deadline => break Ended::TimedOut,
                true = said(&mut stopping) => {
                    // Asked to end, as a stop by its handle asks, what it
                    // writes meanwhile still read; the rest goes below.
                    terminate(group, sandbox.is_some()).await;
                    let grace = tokio::time::sleep(STOP_GRACE);
                    tokio::pin!(grace);
                    loop {
                        tokio::select! {
                            done = &mut reads, if !read => {
                                done?;
                                read = true;
                            }
                            _ = child.wait() => break,
                            () = &mut grace => break,
                        }
                    }
                    break Ended::Stopped;
                }
            }
        };
        // Finish cleanup before returning: what the command left in its
        // group, or all of it at its timeout, with no grace, as Codex ends
        // a command at its timeout. Drop covers cancellation, a stop.
        // SAFETY: kill takes no pointers; the group is this command's own.
        unsafe {
            libc::kill(-group, libc::SIGKILL);
        }
        let _ = child.wait().await;
        owned.group = 0;
        // What the group wrote before it ended is still in the pipes, and
        // is read whatever the wait: the bound is on their end alone, which
        // a process that left the group may hold off for as long as it runs.
        // A stream waiting for its file to take what it read is waiting on
        // the disk, not on its pipe, and is waited for.
        while !read {
            match tokio::time::timeout(PIPES_END, &mut reads).await {
                Ok(done) => {
                    done?;
                    read = true;
                }
                Err(_) if waiting.load(std::sync::atomic::Ordering::Relaxed) > 0 => {}
                Err(_) => break,
            }
        }
        status
    };
    // Bubblewrap exits 1 when it can't make the sandbox; any other end,
    // a signal's above all, may have come after the command ran.
    if matches!(status, Ended::Exited(status) if status.code() == Some(1))
        && begun.never()
        && let Some(slot) = owned.slot.take()
    {
        let said = String::from_utf8_lossy(&err.head).trim().to_owned();
        return Ok(Err((slot, said)));
    }
    let exit = match status {
        Ended::Exited(status) => Exit::Status(status),
        Ended::TimedOut => Exit::TimedOut,
        Ended::Stopped => Exit::Stopped,
    };
    let elapsed = started.elapsed();
    // A stream's file is finished by its caller, once the command's slot
    // is given back: see `Captured::settle`.
    Ok(Ok((out, err, exit, elapsed)))
}

#[cfg(not(unix))]
async fn shell(
    _: &str,
    _: &Path,
    _: Option<Duration>,
    _: &Registry,
    _: &[(String, String)],
    _: Option<&Policy>,
    _: Option<&mut crate::sandbox::Hold>,
    _: Option<&Spill>,
    _: Option<&Peek>,
    _: Slot,
) -> Result<(Captured, Captured, Exit, Duration)> {
    fail("shell_platform_unsupported")
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    #[test]
    fn a_kernel_without_children_lists_still_identifies_a_commands_children() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let children = children_by_parent(std::process::id());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(children.contains(&(child.id() as i32)));
        assert!(!children.contains(&(std::process::id() as i32)));
    }

    fn defined(name: &str, description: &str) -> Declared {
        serde_json::from_value(json!({"name":name,"description":description,
            "parameters":{"type":"object"}}))
        .unwrap()
    }
    fn held(tools: &[(&str, &str)]) -> ToolList {
        ToolList::new(tools.iter().map(|(n, d)| defined(n, d)).collect()).unwrap()
    }
    fn names(list: &ToolList) -> Vec<(&str, &str)> {
        list.iter()
            .map(|tool| (tool.name.as_str(), tool.description.as_str()))
            .collect()
    }

    #[test]
    fn a_choice_resolves_its_sets_in_order_then_its_own_then_its_selection() {
        let memo = std::sync::Mutex::new(HashMap::new());
        let mut sets = Sets::default();
        for (name, tools) in [
            ("a", &[("x", "a"), ("y", "a")][..]),
            ("b", &[("x", "b"), ("z", "b")]),
        ] {
            sets.0.insert(
                name.into(),
                ToolSet {
                    tools: held(tools),
                    inherit: true,
                },
            );
        }
        let own = held(&[("y", "own"), ("w", "own")]);
        // None chosen: its own list, the same list.
        let none = Choice::default();
        assert_eq!(none.resolve(&sets, &own, &memo).unwrap(), own);
        let choice: Choice = serde_json::from_value(json!({"sets":["a","b","gone"]})).unwrap();
        let all = choice.resolve(&sets, &own, &memo).unwrap();
        assert_eq!(
            names(&all),
            [("x", "b"), ("y", "own"), ("z", "b"), ("w", "own")]
        );
        assert_eq!(choice.missing(&sets), ["gone"]);
        // Kept once per key: the same pointer again.
        assert!(std::ptr::eq(
            &*choice.resolve(&sets, &own, &memo).unwrap(),
            &*all
        ));
        let removed: Choice =
            serde_json::from_value(json!({"sets":["a"],"select":{"remove":["y"]}})).unwrap();
        assert_eq!(
            names(&removed.resolve(&sets, &own, &memo).unwrap()),
            [("x", "a"), ("w", "own")]
        );
        let exact: Choice =
            serde_json::from_value(json!({"sets":["b"],"select":["w","nothing"]})).unwrap();
        assert_eq!(
            names(&exact.resolve(&sets, &own, &memo).unwrap()),
            [("w", "own")]
        );
        // A set's change is a new key, never the old answer.
        sets.0.get_mut("b").unwrap().tools = held(&[("z", "b2")]);
        assert_eq!(
            names(&exact.resolve(&sets, &own, &memo).unwrap()),
            [("w", "own")]
        );
        assert_eq!(
            names(&choice.resolve(&sets, &own, &memo).unwrap()),
            [("x", "a"), ("y", "own"), ("z", "b2"), ("w", "own")]
        );
        // Names are names; whether one is held is not asked.
        for bad in [
            json!({"sets":["a b"]}),
            json!({"sets":["a","a"]}),
            json!({"select":["a b"]}),
        ] {
            let bad: Choice = serde_json::from_value(bad).unwrap();
            assert_eq!(bad.validate().unwrap_err().code, "invalid_choice");
        }
        assert!(serde_json::from_value::<Choice>(json!({"select":{"only":["a"]}})).is_err());
        // Its names together take at most what a declared list may.
        let only = |names: &[String]| Choice {
            sets: Vec::new(),
            select: Some(Select::Only(names.to_vec())),
        };
        let size = |names: &[String]| serde_json::to_vec(&only(names)).unwrap().len();
        let mut names: Vec<String> = Vec::new();
        while size(&names) + 3 + 64 < DECLARED_BYTES {
            names.push(format!("t{:049}", names.len()));
        }
        names.push("x".repeat(DECLARED_BYTES - size(&names) - 3));
        assert_eq!(size(&names), DECLARED_BYTES);
        assert!(only(&names).validate().is_ok());
        names.last_mut().unwrap().push('x');
        assert_eq!(only(&names).validate().unwrap_err().code, "invalid_choice");
    }

    #[test]
    fn every_tool_is_a_step_unless_kept_direct_for_its_class() {
        // Every tool the daemon has: a tool new to it is a step or kept
        // direct, since `direct_only` names each one.
        let every = Registry::all().unwrap().tools;
        for tool in every {
            assert_eq!(
                STEP_TOOLS.contains(&tool.name()),
                tool.direct_only().is_none(),
                "{}",
                tool.name()
            );
        }
        assert!(STEP_TOOLS.iter().all(|name| Tool::parse(name).is_some()));
        // `"*"` stands for steps only, and never the agent tools.
        assert!(STAR_TOOLS.iter().all(|name| STEP_TOOLS.contains(name)));
        for agents in [
            Tool::SendMessage,
            Tool::ListAgents,
            Tool::PauseAgents,
            Tool::SpawnAgent,
            Tool::CloseAgent,
            Tool::InterruptAgent,
        ] {
            assert!(STEP_TOOLS.contains(&agents.name()));
            assert!(!STAR_TOOLS.contains(&agents.name()));
        }
    }

    #[test]
    fn a_sandboxed_shell_offers_codexs_escalation_fields() {
        let mut parameters = Tool::Shell.schema().parameters;
        assert!(parameters["properties"]["prefix_rule"].is_null());
        super::escalation(&mut parameters);
        let properties = &parameters["properties"];
        assert_eq!(
            properties["sandbox_permissions"]["enum"],
            serde_json::json!(["use_default", "require_escalated"])
        );
        assert!(properties["justification"]["description"].is_string());
        assert_eq!(properties["prefix_rule"]["type"], "array");
        assert_eq!(properties["prefix_rule"]["items"]["type"], "string");
    }

    #[test]
    fn a_commands_peek_keeps_its_newest_lines_plain() {
        let feed = |pieces: &[&[u8]]| {
            let peek = Peek::default();
            for piece in pieces {
                peek.feed(piece);
            }
            peek
        };
        let peek = feed(&[
            b"\x1b[1mbuilding\x1b[0m\n\x1b]0;title\x07step 1\rstep 2\r\n",
            b"\n\tkey: sk-fake9fake9fake9fake9\n",
        ]);
        assert_eq!(
            peek.lines(10),
            ["building", "step 2", " key: sk-fake9fake9fake9fake9"]
        );
        assert_eq!(peek.lines(1), [" key: sk-fake9fake9fake9fake9"]);
        // Past the bound, only the newest are kept, and the first line,
        // cut where the older went, is left out.
        let peek = feed(&[&[b'x'; PEEK_BYTES], b"key: sk-fake9fake9fake9fake9\nlast\n"]);
        assert_eq!(peek.lines(10), ["last"]);
        // A character cut across reads reads whole.
        let peek = feed(&[b"caf\xc3", b"\xa9 ok\nnext"]);
        assert_eq!(peek.lines(10), ["café ok", "next"]);
    }

    #[tokio::test]
    async fn a_start_decided_before_a_pull_never_begins_and_one_running_ends() {
        let registry = Registry::new("shell").unwrap();
        let before = registry.cord();
        assert!(before.check().is_ok());
        registry.end_running();
        assert_eq!(before.check().unwrap_err().code, "daemon_paused");
        let begun = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = begun.clone();
        let refused = before
            .until_pulled(async move {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(Outcome::text("ran".into()))
            })
            .await;
        assert_eq!(refused.unwrap_err().code, "daemon_paused");
        assert!(!begun.load(std::sync::atomic::Ordering::SeqCst));
        // One decided after the pull runs, and a later pull ends it.
        let after = registry.cord();
        let running = tokio::spawn(after.until_pulled(std::future::pending::<Result<Outcome>>()));
        tokio::task::yield_now().await;
        registry.end_running();
        let ended = running.await.unwrap().unwrap_err();
        assert_eq!(ended.code, "daemon_paused");
    }
    #[tokio::test]
    async fn the_daemons_stop_refuses_a_start_and_ends_a_run() {
        let registry = Registry::new("shell").unwrap();
        let running = tokio::spawn(
            registry
                .cord()
                .until_pulled(std::future::pending::<Result<Outcome>>()),
        );
        tokio::task::yield_now().await;
        registry.end_background();
        let ended = running.await.unwrap().unwrap_err();
        assert_eq!(ended.code, "daemon_shutdown");
        assert!(
            ended
                .detail
                .as_deref()
                .unwrap_or("")
                .contains("may have had effects")
        );
        let refused = registry.cord().check().unwrap_err();
        assert_eq!(refused.code, "daemon_shutdown");
        assert!(
            refused
                .detail
                .as_deref()
                .unwrap_or("")
                .contains("did not run")
        );
    }
    #[tokio::test]
    async fn a_run_killed_before_it_is_first_polled_never_begins() {
        let registry = Registry::new("shell").unwrap();
        let stopper = registry.stopper(11);
        assert!(registry.stop(11));
        let began = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let run = {
            let began = began.clone();
            async move {
                began.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(Outcome::text("ran".into()))
            }
        };
        let ended = registry.until_stopped(stopper, run).await.unwrap_err();
        assert_eq!(ended.code, "stopped");
        assert!(!began.load(std::sync::atomic::Ordering::SeqCst));
    }
    #[tokio::test]
    async fn a_killable_run_a_pull_drops_leaves_nothing_to_kill() {
        let registry = Registry::new("shell").unwrap();
        let running = tokio::spawn(
            registry
                .cord()
                .until_pulled(registry.until_stopped(registry.stopper(7), std::future::pending())),
        );
        tokio::task::yield_now().await;
        assert!(registry.stops.lock().unwrap().running.contains_key(&7));
        registry.end_running();
        let ended = running.await.unwrap().unwrap_err();
        assert_eq!(ended.code, "daemon_paused");
        assert!(registry.stops.lock().unwrap().running.is_empty());
        assert!(!registry.stop(7));
    }

    /// A folder its sandbox was to show that goes after the policy was
    /// built, before the sandbox starts: bubblewrap can't start it, so the
    /// command runs in one built again from the folders as they are now.
    /// One that can't be built again fails the call in bubblewrap's words,
    /// never as the command's own failure.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_sandbox_whose_folder_went_before_it_started_is_built_again() {
        if crate::sandbox::available().is_err() {
            return;
        }
        let base = std::env::temp_dir().join(format!("agent-gone-{}", std::process::id()));
        std::fs::create_dir_all(base.join("work")).unwrap();
        let base = std::fs::canonicalize(&base).unwrap();
        let (workspace, gone) = (base.join("work"), base.join("gone"));
        let daemon = crate::sandbox::Daemon::default();
        let registry = Registry::new("shell").unwrap();
        let built = || {
            std::fs::create_dir_all(&gone).unwrap();
            let writable = [gone.to_string_lossy().into_owned()];
            let policy = Policy::new(
                Some(crate::sandbox::Mode::WorkspaceWrite),
                Some(&workspace),
                &writable,
                false,
                &daemon,
            )
            .unwrap()
            .unwrap();
            std::fs::remove_dir(&gone).unwrap();
            policy
        };
        let run = async |policy: &Policy| {
            let slot = registry.slot().await.unwrap();
            shell(
                "echo ran",
                &workspace,
                None,
                &registry,
                &[],
                Some(policy),
                None,
                None,
                None,
                slot,
            )
            .await
        };
        let (out, _, exit, _) = run(&built()).await.unwrap();
        assert!(matches!(exit, Exit::Status(status) if status.success()));
        assert_eq!(out.finish(false).0, b"ran\n");
        let unbuilt = Policy {
            rebuild: None,
            ..built()
        };
        let refused = run(&unbuilt).await.err().unwrap();
        assert_eq!(refused.code, "sandbox_unavailable");
        assert!(
            (refused.detail.as_deref()).is_some_and(|said| said.contains(&*gone.to_string_lossy())),
            "{refused:?}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A sandboxed command starts without copying the daemon's memory. A
    /// fork would leave every page the daemon had written shared with the
    /// child, and the daemon would take a page fault writing each again;
    /// posix_spawn shares none, so writing them again takes almost none.
    /// Run alone in a test process of its own: a fork by any other test
    /// would leave these pages shared too.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_sandboxed_command_starts_without_copying_the_daemons_memory() {
        const ALONE: &str = "AGENT_TEST_ALONE";
        const NAME: &str =
            "tools::tests::a_sandboxed_command_starts_without_copying_the_daemons_memory";
        if crate::sandbox::available().is_err() {
            return;
        }
        if std::env::var_os(ALONE).is_none() {
            let ran = std::process::Command::new(std::env::current_exe().unwrap())
                .args([NAME, "--exact", "--test-threads=1"])
                .env(ALONE, "1")
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&ran.stdout);
            assert!(
                ran.status.success() && said.contains("1 passed"),
                "{said}{}",
                String::from_utf8_lossy(&ran.stderr)
            );
            return;
        }
        // SAFETY: sysconf only reads.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        let size = 64 << 20;
        let pages = size / page;
        // SAFETY: a private anonymous map of our own, written only below
        // and unmapped at the end.
        let memory = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(memory, libc::MAP_FAILED);
        // SAFETY: on the map made above; small pages, so one fault a page.
        unsafe { libc::madvise(memory, size, libc::MADV_NOHUGEPAGE) };
        let write = |byte: u8| {
            for at in (0..size).step_by(page) {
                // SAFETY: inside the map made above.
                unsafe { std::ptr::write_volatile((memory as *mut u8).add(at), byte) };
            }
        };
        let faults = || {
            let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
            // SAFETY: getrusage writes the struct it is given.
            let asked = unsafe { libc::getrusage(libc::RUSAGE_THREAD, usage.as_mut_ptr()) };
            assert_eq!(asked, 0);
            // SAFETY: written by the call above.
            unsafe { usage.assume_init() }.ru_minflt
        };
        write(1);
        let workspace = std::env::temp_dir().join(format!("agent-spawn-{}", std::process::id()));
        std::fs::create_dir_all(&workspace).unwrap();
        let workspace = std::fs::canonicalize(&workspace).unwrap();
        let daemon = crate::sandbox::Daemon {
            protected: agent_client::PROTECTED.map(String::from).to_vec(),
            protected_existing: agent_client::PROTECTED_EXISTING.map(String::from).to_vec(),
            ..crate::sandbox::Daemon::default()
        };
        let policy = Policy::new(
            Some(crate::sandbox::Mode::WorkspaceWrite),
            Some(&workspace),
            &[],
            false,
            &daemon,
        )
        .unwrap()
        .unwrap();
        let registry = Registry::new("shell").unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let slot = runtime.block_on(registry.slot()).unwrap();
        let ran = runtime.block_on(shell(
            "true",
            &workspace,
            None,
            &registry,
            &[],
            Some(&policy),
            None,
            None,
            None,
            slot,
        ));
        let before = faults();
        write(2);
        let taken = faults() - before;
        // SAFETY: the map made above, no longer used.
        unsafe { libc::munmap(memory, size) };
        let _ = std::fs::remove_dir_all(&workspace);
        ran.unwrap();
        assert!(
            taken < (pages / 4) as i64,
            "{taken} faults writing {pages} pages again: started by fork"
        );
    }
    #[test]
    fn an_answered_call_past_what_its_client_is_sent_is_refused() {
        let tool: Declared = serde_json::from_value(serde_json::json!({
            "name": "ask", "description": "", "answered_by": "window",
            "parameters": {"type": "object", "properties": {"text": {"type": "string"}}}
        }))
        .unwrap();
        let call = |n: usize| format!(r#"{{"text":"{}"}}"#, "x".repeat(n));
        assert!(check_declared(&tool, &call(ANSWERED_ARGUMENTS - 11)).is_ok());
        let refused = check_declared(&tool, &call(ANSWERED_ARGUMENTS - 10)).unwrap_err();
        assert_eq!(refused.code, "invalid_arguments");
        // A tool no client answers takes it: nothing sends it whole.
        let unanswered = Declared {
            answered_by: None,
            ..tool
        };
        assert!(check_declared(&unanswered, &call(ANSWERED_ARGUMENTS)).is_ok());
    }

    use super::*;
    #[test]
    fn a_name_matches_a_pattern_s_wildcards_in_any_case() {
        assert!(name_matches("*KEY*", "OPENAI_API_KEY"));
        assert!(name_matches("*KEY*", "ssh_key_path"));
        assert!(name_matches("*TOKEN*", "GITHUB_TOKEN"));
        assert!(name_matches("AWS_*", "AWS_PROFILE"));
        assert!(name_matches("A?S_*", "AWS_"));
        assert!(name_matches("*_*_KEY", "OPENAI_API_KEY"));
        assert!(name_matches("*", ""));
        assert!(!name_matches("*KEY*", "PATH"));
        assert!(!name_matches("AWS_*", "MY_AWS_PROFILE"));
        assert!(!name_matches("A?S", "AS"));
        assert!(!name_matches("*_KEY", "OPENAI_API_KEYS"));
    }
    #[tokio::test]
    async fn a_shut_load_gate_holds_new_commands_only_while_one_runs() {
        let (gate, open) = watch::channel(false);
        let mut registry = Registry::new("shell").unwrap().with_process_budget(2);
        registry.load = Some(open);
        // With none running, a command starts however loaded the machine.
        assert!(registry.admits());
        let first = registry.admitted_slot().await.unwrap();
        assert!(!registry.admits());
        // Nor is a background command's slot taken for it at once.
        assert!(registry.queue().unwrap().permit.is_none());
        let waiting = tokio::spawn({
            let registry = registry.clone();
            async move { registry.admitted_slot().await.unwrap() }
        });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        // The running one ends. A command that comes before the next
        // look waits behind the one at the gate, as a line does: then the
        // first goes.
        drop(first);
        assert!(registry.admits());
        assert!(registry.queue().unwrap().permit.is_none());
        gate.send_modify(|_| {});
        let second = tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .unwrap()
            .unwrap();
        // One that took its slot as the gate shut, with another running,
        // gives it back and waits: the budget of two is full, so this one
        // waits for the slot while the gate is open, and the gate shuts
        // before the slot frees.
        gate.send_replace(true);
        let third = registry.admitted_slot().await.unwrap();
        let late = tokio::spawn({
            let registry = registry.clone();
            async move { registry.admitted_slot().await.unwrap() }
        });
        tokio::task::yield_now().await;
        gate.send_replace(false);
        drop(third);
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(!late.is_finished());
        assert_eq!(registry.running(), 1);
        // The load falls: it goes, alongside what runs.
        gate.send_replace(true);
        let _late = tokio::time::timeout(Duration::from_secs(5), late)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(registry.running(), 2);
        drop(second);
    }
    #[tokio::test]
    async fn a_foreground_command_leaves_the_running_count_once() {
        let dir = std::env::temp_dir().join(format!("agent-place-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let registry = Registry::new("shell").unwrap().with_process_budget(1);
        let start = |command: &str, place: Place| {
            let (started, running) = tokio::sync::oneshot::channel();
            let run = tokio::spawn(registry.foreground(
                command.into(),
                dir.clone(),
                Some(60_000),
                Vec::new(),
                None,
                place,
                started,
                None,
            ));
            (run, running)
        };
        // Output past the preview keeps the result in hand after the
        // process ends.
        let lifted = registry.place();
        let (first, running) = start(
            "sleep 0.5; head -c 200000 /dev/zero | tr '\\0' a",
            lifted.clone(),
        );
        running.await.unwrap();
        assert_eq!(registry.foreground_running(), 1);
        lifted.lift();
        assert_eq!(registry.foreground_running(), 0);
        // One waiting for the only slot, lifted before it starts, is never
        // counted, even once it runs.
        let early = registry.place();
        let (second, waiting) = start("sleep 0.5", early.clone());
        early.lift();
        assert!(first.await.unwrap().is_ok());
        waiting.await.unwrap();
        assert_eq!(registry.foreground_running(), 0);
        assert!(second.await.unwrap().is_ok());
        // One that ends where it began gives its place back once, and
        // a lift after its end changes nothing.
        let plain = registry.place();
        let (third, running) = start("sleep 0.2", plain.clone());
        running.await.unwrap();
        assert_eq!(registry.foreground_running(), 1);
        assert!(third.await.unwrap().is_ok());
        assert_eq!(registry.foreground_running(), 0);
        plain.lift();
        assert_eq!(registry.foreground_running(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn a_load_gate_of_zero_is_none() {
        let registry = Registry::new("shell").unwrap().with_load_gate(0.0);
        assert!(registry.load.is_none());
        assert!(load_average().is_some_and(|load| load >= 0.0));
    }
    #[test]
    fn one_bot_runs_at_most_half_the_process_budget_at_once() {
        let wide = |budget| {
            Registry::new("shell")
                .unwrap()
                .with_process_budget(budget)
                .wide(4)
        };
        assert_eq!(
            [wide(0), wide(1), wide(2), wide(4), wide(64)],
            [4, 1, 1, 2, 4]
        );
    }
    #[test]
    fn binary_files_are_named_and_text_passes() {
        assert_eq!(binary(b"\x89PNG\r\n\x1a\n\0\0"), Some("a PNG image"));
        assert_eq!(binary(b"RIFF\0\0\0\0WEBPVP8 "), Some("a WebP image"));
        assert_eq!(binary(b"data\0more"), Some("a binary file"));
        assert_eq!(binary("caf\u{e9}\n".as_bytes()), None);
        assert_eq!(binary(b""), None);
    }
    #[tokio::test]
    async fn read_shows_a_picture_and_refuses_other_binaries_by_kind() {
        let dir = std::env::temp_dir().join(format!("agent-read-image-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut png = Vec::new();
        image::DynamicImage::new_rgb8(4, 3)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        std::fs::write(dir.join("shot.png"), &png).unwrap();
        std::fs::write(dir.join("doc.pdf"), b"%PDF-1.7 and more").unwrap();
        let registry = Registry::new("read").unwrap();
        let read = |path: &str| {
            let prepared = registry
                .prepare("read", &json!({"path": path}).to_string())
                .unwrap();
            registry.execute(prepared, &dir, &[], None)
        };
        let outcome = read("shot.png").await.unwrap();
        assert_eq!(
            outcome.output,
            format!(
                "shot.png: a PNG image, 4×3, {} bytes; it follows",
                png.len()
            )
        );
        let [crate::codec::Part::Image(image)] = &outcome.parts[..] else {
            panic!("one picture: {:?}", outcome.parts);
        };
        assert_eq!(image.media_type, "image/png");
        let error = read("doc.pdf").await.unwrap_err();
        assert_eq!(error.code, "file_not_text");
        assert_eq!(
            error.detail.as_deref(),
            Some("a PDF of 17 bytes; read returns text")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn oversized_output_keeps_head_and_tail_on_char_boundaries() {
        let text = format!(
            "{}é{}",
            "a".repeat(PREVIEW_BYTES),
            "z".repeat(PREVIEW_BYTES)
        );
        let shown = truncate(&text, 0);
        assert!(shown.starts_with("aaaa"));
        assert!(shown.ends_with("zzzz"));
        assert!(shown.contains("bytes omitted; the full output is retained"));
        assert!(shown.len() < text.len());
        assert!(truncate(&text, 9).contains("9 more past 1 MiB were not kept"));
    }
    #[test]
    fn captured_output_keeps_both_ends_past_the_bound() {
        let mut whole = Captured::default();
        whole.head.extend(vec![b'h'; KEPT_END]);
        whole.keep(&vec![b't'; ARTIFACT_BYTES - KEPT_END]);
        let (bytes, dropped) = whole.finish(false);
        assert_eq!((bytes.len(), dropped), (ARTIFACT_BYTES, 0));

        let mut over = Captured::default();
        over.head.extend(vec![b'h'; KEPT_END]);
        for _ in 0..40 {
            over.keep(&vec![b'm'; 64 * 1024]);
        }
        over.keep(b"end");
        let (bytes, dropped) = over.finish(false);
        assert_eq!(dropped, (40 * 64 * 1024 + 3 - KEPT_END) as u64);
        assert!(bytes.len() <= ARTIFACT_BYTES);
        assert!(bytes.starts_with(b"hhhh"));
        assert!(bytes.ends_with(b"mmmend"));
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains(&format!("[... {dropped} bytes dropped")));
    }
    #[test]
    fn registries_reject_unknown_and_duplicate_tools() {
        assert!(Registry::new("echo,read,write,edit").is_ok());
        assert!(Registry::new("echo,echo").is_err());
        assert!(Registry::new("mcp").is_err());
        assert_eq!(Registry::new("read").unwrap().names(), ["read"]);
    }
    /// Only names are withheld, each once, in the order they came.
    #[test]
    fn withheld_names_are_kept_once_in_order() {
        let credentials = Credentials::default();
        for name in ["OPENAI_API_KEY", "AWS_PROFILE", "OPENAI_API_KEY"] {
            credentials.withhold(name);
        }
        assert_eq!(credentials.names(), ["OPENAI_API_KEY", "AWS_PROFILE"]);
    }
    /// No agent has a share of its own: once the daemon's background
    /// commands are past its process bound, the agent holding the most
    /// loses the one it used least recently, a wait counting as a use, and
    /// never one of its 8 most recent, as Codex prunes. Another agent's and
    /// a command no agent owns, such as a detached one, are never taken for
    /// it, and with no bound nothing is pruned.
    #[test]
    fn a_full_bound_prunes_the_agent_holding_the_most() {
        let registry = Registry::new("shell").unwrap().with_process_budget(12);
        let pruned = |stopper: &mut Stopper| matches!(stopper.stop.try_recv(), Ok(Kill::Pruned));
        let start = |id: i64, owner: i64| {
            let stopper = registry.stopper(id);
            registry.own(&stopper, owner);
            stopper
        };
        // One agent may hold most of the bound while there is room.
        let mut big: Vec<Stopper> = (1..=10).map(|id| start(id, 7)).collect();
        let mut small: Vec<Stopper> = (11..=12).map(|id| start(id, 8)).collect();
        let mut unowned = registry.stopper(2000);
        assert!(big.iter_mut().all(|stopper| !pruned(stopper)));
        // Past the bound, the small one's start costs the big one its least
        // recently used: its oldest was waited on since, so the next goes.
        registry.used(&[1]);
        let mut next = start(13, 8);
        assert!(!pruned(&mut big[0]) && pruned(&mut big[1]));
        assert!(big[2..].iter_mut().all(|stopper| !pruned(stopper)));
        assert!(small.iter_mut().all(|stopper| !pruned(stopper)));
        assert!(!pruned(&mut unowned) && !pruned(&mut next));
        // Gone from those its agent can kill: a kill by its handle finds none.
        assert!(!registry.stop(2));
        assert!(registry.stop(3));
        // An agent's 8 most recent are spared: past the bound with no agent
        // holding more than 8, nothing is pruned.
        let spread = Registry::new("shell").unwrap().with_process_budget(64);
        let mut held: Vec<Stopper> = (1..=72)
            .map(|id| {
                let stopper = spread.stopper(id);
                spread.own(&stopper, id % 9);
                stopper
            })
            .collect();
        assert!(held.iter_mut().all(|stopper| !pruned(stopper)));
        // A bound under 8 spares its own number: one agent past it loses
        // its least recent rather than being refused, while agents that
        // each hold no more than it wait for a slot as they would.
        let small = Registry::new("shell").unwrap().with_process_budget(4);
        let mut waiting: Vec<Stopper> = (11..=18)
            .map(|id| {
                let stopper = small.stopper(id);
                small.own(&stopper, id);
                stopper
            })
            .collect();
        assert!(waiting.iter_mut().all(|stopper| !pruned(stopper)));
        let small = Registry::new("shell").unwrap().with_process_budget(4);
        let mut held: Vec<Stopper> = (1..=5)
            .map(|id| {
                let stopper = small.stopper(id);
                small.own(&stopper, 7);
                stopper
            })
            .collect();
        assert!(pruned(&mut held[0]));
        assert!(held[1..].iter_mut().all(|stopper| !pruned(stopper)));
        let unbounded = Registry::new("shell").unwrap().with_process_budget(0);
        let mut first = unbounded.stopper(1);
        unbounded.own(&first, 7);
        let _rest: Vec<Stopper> = (2..=200)
            .map(|id| {
                let stopper = unbounded.stopper(id);
                unbounded.own(&stopper, 7);
                stopper
            })
            .collect();
        assert!(!pruned(&mut first));
    }
    /// A running background command its bot pruned is killed, and says why.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_pruned_background_command_is_killed_and_says_so() {
        let registry = Registry::new("shell").unwrap().with_process_budget(4);
        let (sender, receiver) = tokio::sync::oneshot::channel();
        registry.background(
            registry.cord(),
            registry.stopper(1),
            7,
            "sleep 100".to_owned(),
            std::env::temp_dir(),
            None,
            Vec::new(),
            None,
            registry.queue().unwrap(),
            sender,
            None,
        );
        let _later: Vec<Stopper> = (2..=5)
            .map(|id| {
                let stopper = registry.stopper(id);
                registry.own(&stopper, 7);
                stopper
            })
            .collect();
        let ended = tokio::time::timeout(Duration::from_secs(10), receiver)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert_eq!(ended.code, "stopped");
        assert!(
            ended
                .detail
                .as_deref()
                .unwrap_or("")
                .contains("used least recently"),
            "{ended:?}"
        );
    }
    /// A background command asked for before a pause it is handed to the
    /// registry after never starts: its cord, taken when it was asked for,
    /// was pulled, so it ends stopped by the pause.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_background_command_asked_for_before_a_pause_never_starts() {
        let registry = Registry::new("shell").unwrap();
        let folder =
            std::env::temp_dir().join(format!("agent-paused-before-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let cord = registry.cord();
        registry.end_running();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        registry.background(
            cord,
            registry.stopper(1),
            7,
            "touch ran".to_owned(),
            folder.clone(),
            None,
            Vec::new(),
            None,
            registry.queue().unwrap(),
            sender,
            None,
        );
        let ended = tokio::time::timeout(Duration::from_secs(10), receiver)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert_eq!(ended.code, "daemon_paused", "{ended:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!folder.join("ran").exists());
        std::fs::remove_dir_all(&folder).unwrap();
    }
    /// A background command given no timeout_ms runs until it exits, as
    /// Codex's unified exec runs one: no deadline is armed for it, so a
    /// paused clock, which skips straight to the next deadline whenever the
    /// runtime waits, still sees it finish. One whose call names a
    /// timeout_ms, even a day, is killed at it and says timed_out, and a
    /// foreground command moves to the background at its 120 s default.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn a_background_command_without_a_timeout_runs_until_it_exits() {
        let registry = Registry::new("shell").unwrap();
        let run = |arguments: serde_json::Value, id: i64| {
            let Ok(Prepared::Shell {
                command,
                timeout_ms,
                background: true,
                ..
            }) = registry.prepare("shell", &arguments.to_string())
            else {
                panic!("{arguments} is not a background command");
            };
            let (sender, receiver) = tokio::sync::oneshot::channel();
            registry.background(
                registry.cord(),
                registry.stopper(id),
                1,
                command,
                std::env::temp_dir(),
                timeout_ms,
                Vec::new(),
                None,
                registry.queue().unwrap(),
                sender,
                None,
            );
            async move {
                let outcome = receiver.await.unwrap().unwrap();
                serde_json::from_str::<serde_json::Value>(&outcome.output).unwrap()
            }
        };
        let command = "sleep 0.2; echo done";
        let ran = run(json!({"command":command,"background":true}), 1).await;
        assert_eq!(ran["stdout"], "done\n", "{ran}");
        assert_eq!(ran["exit_code"], 0);
        assert!(ran.get("timed_out").is_none(), "{ran}");
        let bounded =
            json!({"command":command,"background":true,"timeout_ms":MAX_SHELL_TIMEOUT_MS});
        let cut = run(bounded, 2).await;
        assert_eq!(cut["timed_out"], true, "{cut}");
        assert_eq!(cut["success"], false);
        assert!(cut["exit_code"].is_null());
        assert!(matches!(
            registry.prepare("shell", r#"{"command":"true"}"#),
            Ok(Prepared::Shell {
                timeout_ms: Some(DEFAULT_SHELL_TIMEOUT_MS),
                background: false,
                ..
            })
        ));
    }
    #[test]
    fn history_says_which_argument_it_refuses() {
        let history = Registry::new("history").unwrap();
        let detail = |args: &str| match history.prepare("history", args) {
            Err(error) if error.code == "invalid_tool_arguments" => error.detail.unwrap(),
            _ => panic!("{args} was accepted"),
        };
        assert_eq!(
            detail(r#"{"query":"x","turn":2,"offset":5}"#),
            "query takes no turn or offset"
        );
        assert_eq!(detail(r#"{"query":"x","before":0}"#), "before is 1 or more");
        assert_eq!(
            detail(r#"{"audit":{},"query":"x","handle":"h"}"#),
            "audit takes no handle or query"
        );
        let long = format!(r#"{{"handle":"{}"}}"#, "h".repeat(257));
        for (args, refusal) in [
            (r#"{"handle":"Bob/3","bot":"Bob"}"#, "handle takes no bot"),
            (r#"{"handle":"Bob/3","turn":3}"#, "handle takes no turn"),
            (
                r#"{"handle":"Bob/3","bot":"Bob","turn":3}"#,
                "handle takes no bot or turn",
            ),
            (long.as_str(), "handle is at most 256 bytes"),
            (r#"{"bot":"Bob","turn":0}"#, "turn is 1 or more"),
            (
                r#"{"bot":"Bob","before":3}"#,
                "before is for query or audit",
            ),
            (
                r#"{"offset":5}"#,
                "history takes a turn, bot, handle, query or audit",
            ),
        ] {
            assert_eq!(detail(args), refusal, "{args}");
        }
        for args in [
            r#"{"query":"x","before":3}"#,
            r#"{"turn":1}"#,
            r#"{"bot":"Bob"}"#,
            r#"{"bot":"Bob","turn":1}"#,
            r#"{"handle":"Bob/3","offset":5}"#,
        ] {
            assert!(history.prepare("history", args).is_ok(), "{args}");
        }
    }
    #[test]
    fn history_takes_no_limit_in_any_mode() {
        let history = Registry::new("history").unwrap();
        let schema = Tool::History.schema();
        assert!(
            schema.parameters["properties"].get("limit").is_none(),
            "{}",
            schema.parameters
        );
        assert!(
            !schema.description.contains("limit"),
            "{}",
            schema.description
        );
        for args in [
            r#"{"turn":1,"limit":10}"#,
            r#"{"bot":"Bob","turn":1,"offset":4,"limit":65536}"#,
            r#"{"handle":"Bob/3","limit":10}"#,
            r#"{"bot":"Bob","limit":10}"#,
            r#"{"query":"x","limit":10}"#,
            r#"{"audit":{},"limit":10}"#,
        ] {
            assert!(
                matches!(
                    history.prepare("history", args),
                    Err(error) if error.code == "invalid_tool_arguments"
                ),
                "{args} was accepted"
            );
        }
        assert!(matches!(
            history.prepare("history", r#"{"turn":1,"offset":4}"#),
            Ok(Prepared::History {
                turn: Some(1),
                offset: 4,
                ..
            })
        ));
    }
    #[cfg(unix)]
    #[test]
    fn invalid_shell_arguments_say_which() {
        let shell = Registry::new("shell").unwrap();
        let detail = |args: &str| match shell.prepare("shell", args) {
            Err(error) if error.code == "invalid_shell_arguments" => error.detail.unwrap(),
            _ => panic!("{args} was accepted"),
        };
        // A command, foreground or background, may be bounded for as long
        // as a wait on it may last.
        for args in [
            r#"{"command":"true","timeout_ms":3600000}"#,
            r#"{"command":"true","timeout_ms":3600000,"background":true}"#,
        ] {
            assert!(shell.prepare("shell", args).is_ok(), "{args}");
        }
        assert_eq!(
            detail(r#"{"command":"true","timeout_ms":86400001,"background":true}"#),
            "timeout_ms is 86400001; it runs from 1 to 86400000"
        );
        assert_eq!(
            detail(r#"{"command":"true","timeout_ms":0}"#),
            "timeout_ms is 0; it runs from 1 to 86400000"
        );
        assert_eq!(detail(r#"{"command":""}"#), "command is empty");
        assert_eq!(
            detail(r#"{"command":"true","detach":true,"background":true}"#),
            "detach and background cannot both be set"
        );
        assert_eq!(
            detail(r#"{"command":"true","workdir":"a\u0000b"}"#),
            "workdir is a path of up to 4096 bytes, with no NUL byte"
        );
    }
    /// A command runs in its workdir, read against the turn's folder unless
    /// absolute, as Codex's; an empty one is the folder itself, and one
    /// that is not there is named.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_runs_in_its_workdir() {
        let dir = std::env::temp_dir().join(format!("agent-workdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        let registry = Registry::new("shell").unwrap();
        let run = |workdir: &str| {
            let arguments = json!({"command": "realpath .", "workdir": workdir}).to_string();
            let prepared = registry.prepare("shell", &arguments).unwrap();
            registry.execute(prepared, &dir, &[], None)
        };
        let here = |outcome: Outcome| outcome.output.lines().next().unwrap_or_default().to_owned();
        let sub = dir.join("sub").display().to_string();
        assert!(here(run("sub").await.unwrap()).contains(&sub));
        assert!(here(run(&sub).await.unwrap()).contains(&sub));
        let whole = here(run("").await.unwrap());
        assert!(whole.contains(&dir.display().to_string()) && !whole.contains(&sub));
        let error = run("gone").await.unwrap_err();
        assert_eq!(error.code, "path_not_found");
        assert!(error.detail.unwrap().contains("gone"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Text cut anywhere reads as the whole: a character cut at a piece's
    /// end is finished by the next, whatever invalid bytes came before,
    /// each piece told in place or copied.
    #[test]
    fn a_stream_cut_inside_a_character_reads_as_the_whole() {
        let text = b"before\xff after\xc3\xa9 end \xf0\x9f\x98\x80 \xe2\x82";
        let whole = String::from_utf8_lossy(text).into_owned();
        for size in 1..=text.len() {
            // Told in place or copied, alternately or not at all.
            for owned in [0, 1, 2] {
                let mut decoding = Decoding::default();
                let mut out = String::new();
                for (n, piece) in text.chunks(size).enumerate() {
                    out.push_str(&match (n + owned) % 2 == 1 || owned == 2 {
                        true => decoding.feed_owned(piece.to_vec()),
                        false => decoding.feed(piece),
                    });
                }
                out.push_str(&decoding.finish());
                assert_eq!(out, whole, "in pieces of {size}, {owned}");
            }
        }
    }
    /// A piece handed to a stream's writer while it has no room stays
    /// pending when the wait is cut short, and is handed once it has room;
    /// the wait is counted as one on the disk meanwhile.
    #[tokio::test]
    async fn a_piece_waiting_for_its_writer_is_kept_when_the_wait_is_cut() {
        use std::sync::atomic::Ordering;
        let (pieces, mut received) = tokio::sync::mpsc::channel(1);
        pieces.send(b"first".to_vec()).await.unwrap();
        let mut writer = Writer {
            pieces: Some(pieces),
            pending: Some(b"second".to_vec()),
            done: tokio::spawn(async { None }),
        };
        let waiting = std::sync::atomic::AtomicUsize::new(0);
        {
            let hand = writer.hand(&waiting);
            tokio::pin!(hand);
            assert!(
                tokio::time::timeout(Duration::from_millis(20), &mut hand)
                    .await
                    .is_err()
            );
            assert_eq!(waiting.load(Ordering::Relaxed), 1);
        }
        assert_eq!(waiting.load(Ordering::Relaxed), 0);
        assert_eq!(writer.pending.as_deref(), Some(&b"second"[..]));
        assert_eq!(received.recv().await.unwrap(), b"first");
        writer.hand(&waiting).await;
        assert_eq!(writer.pending, None);
        assert_eq!(received.recv().await.unwrap(), b"second");
    }
    #[test]
    fn joined_files_are_removed_together_unless_recorded() {
        let dir = std::env::temp_dir().join(format!("agent-files-join-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str| {
            let path = dir.join(name);
            std::fs::write(&path, "x").unwrap();
            path.to_str().unwrap().to_owned()
        };
        let (a, b) = (file("a"), file("b"));
        let joined =
            Files::new(vec![("stdout", a.clone())]).join(Files::new(vec![("stderr", b.clone())]));
        assert_eq!(joined.len(), 2);
        drop(joined);
        assert!(!Path::new(&a).exists() && !Path::new(&b).exists());
        let (c, d) = (file("c"), file("d"));
        let joined =
            Files::new(vec![("stdout", c.clone())]).join(Files::new(vec![("stderr", d.clone())]));
        joined.recorded();
        drop(joined);
        assert!(Path::new(&c).exists() && Path::new(&d).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
    /// A file's line pages read as a stored copy's, without holding it.
    #[cfg(unix)]
    #[test]
    fn a_file_pages_as_its_text_does() {
        let dir = std::env::temp_dir().join(format!("agent-page-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("out");
        let long = "x".repeat(PREVIEW_BYTES);
        let texts = [
            String::new(),
            "\n".to_owned(),
            "one".to_owned(),
            "one\r\ntwo\n\nfour".to_owned(),
            (1..=3000)
                .map(|n| format!("line {n} {}\n", "é".repeat(n % 40)))
                .collect(),
            format!("a\n{long}\nb\n"),
        ];
        for text in &texts {
            std::fs::write(&file, text).unwrap();
            let path = file.to_str().unwrap();
            for (offset, limit) in [
                (1, 1),
                (1, 5000),
                (2, 2),
                (4, 1),
                (1500, 10),
                (2999, 5),
                (4000, 3),
            ] {
                let want = page_lines(text, offset, limit).map_err(|error| error.code);
                let got = page_file(path, offset, limit).map_err(|error| error.code);
                assert_eq!(
                    got,
                    want.map(Some),
                    "{offset} {limit} of {:?}",
                    &text[..text.len().min(40)]
                );
            }
        }
        assert_eq!(
            page_file(dir.join("gone").to_str().unwrap(), 1, 1).unwrap(),
            None
        );
        // One larger than any retained file was not written here: refused
        // without a read.
        let large = dir.join("large");
        std::fs::File::create(&large)
            .unwrap()
            .set_len(FILE_RETAINED_BYTES + 1)
            .unwrap();
        let refused = page_file(large.to_str().unwrap(), 1, 1).unwrap_err();
        assert_eq!(refused.code, "storage_error");
        std::fs::remove_dir_all(dir).unwrap();
    }
    /// A stream past the bound goes whole to its file in the bot's outputs
    /// folder as the command runs, as it was printed, every byte of its
    /// middle with it; the result names the file and keeps no cut copy. A folder its
    /// commands may write gets nothing, the cut copy kept as before.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_stream_past_the_bound_goes_whole_to_its_file() {
        let dir = std::env::temp_dir().join(format!("agent-spill-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("outputs")).unwrap();
        let registry = Registry::new("shell").unwrap();
        // 3 MiB of numbered lines, a withheld credential's value among
        // them, which is kept as printed, as Codex keeps a command's output.
        registry.credentials.withhold("TOKEN");
        let command = "for i in $(seq 1 30000); do printf 'line %06d %0100d\\n' $i 0; \
            [ $i = 15000 ] && echo tok3n-fake-fake-fake9; done; echo err >&2";
        let spill = |usable: bool| Spill {
            folder: dir.join("outputs"),
            name: format!("7-call{usable}"),
            usable: Arc::new(move || usable),
        };
        let run = |spill: Spill| {
            registry.foreground(
                command.into(),
                dir.clone(),
                Some(60_000),
                Vec::new(),
                None,
                registry.place(),
                tokio::sync::oneshot::channel().0,
                Some(spill),
            )
        };
        let outcome = run(spill(true)).await.unwrap();
        assert!(
            outcome.artifacts.is_empty(),
            "{:?}",
            outcome.artifacts.len()
        );
        let [(stream, file)] = &outcome.files[..] else {
            panic!("{:?}", &outcome.files[..]);
        };
        assert_eq!(*stream, "stdout");
        assert!(file.ends_with("outputs/7-calltrue-stdout"), "{file}");
        let whole = std::fs::read_to_string(file).unwrap();
        let lines: Vec<&str> = whole.lines().collect();
        assert_eq!(lines.len(), 30001);
        assert_eq!(lines[15000], "tok3n-fake-fake-fake9");
        assert!(
            lines[..15000]
                .iter()
                .enumerate()
                .all(|(n, line)| line.starts_with(&format!("line {:06} ", n + 1)))
        );
        let value: serde_json::Value = serde_json::from_str(&outcome.output).unwrap();
        let shown = value["stdout"].as_str().unwrap();
        assert!(
            shown.contains("bytes omitted; the full output is retained"),
            "{}",
            &shown[..200]
        );
        assert!(shown.starts_with("line 000001"));
        assert!(shown.ends_with(&format!("line 030000 {}\n", "0".repeat(100))));
        assert_eq!(value["stderr"], "err\n");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // Unrecorded, the file goes with its outcome.
        let file = file.clone();
        drop(outcome);
        for _ in 0..100 {
            if !Path::new(&file).exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!Path::new(&file).exists());
        // A folder the bot's commands may write holds nothing.
        let outcome = run(spill(false)).await.unwrap();
        assert!(outcome.files.is_empty());
        assert_eq!(outcome.artifacts.len(), 1);
        assert!(outcome.output.contains("more past 1 MiB were not kept"));
        assert_eq!(std::fs::read_dir(dir.join("outputs")).unwrap().count(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }
    /// A command past its first second goes to its file as it runs, what
    /// it wrote before then first, so a daemon that dies leaves it; one
    /// that ends within a preview's worth answers as before, its file gone.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_running_command_goes_to_its_file_after_its_first_second() {
        let dir = std::env::temp_dir().join(format!("agent-marked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("outputs")).unwrap();
        let registry = Registry::new("shell").unwrap();
        let spill = Spill {
            folder: dir.join("outputs"),
            name: "8-call".into(),
            usable: Arc::new(|| true),
        };
        let run = tokio::spawn(registry.foreground(
            "echo first; sleep 1.6; echo second".into(),
            dir.clone(),
            Some(60_000),
            Vec::new(),
            None,
            registry.place(),
            tokio::sync::oneshot::channel().0,
            Some(spill),
        ));
        let file = dir.join("outputs/8-call-stdout");
        tokio::time::sleep(Duration::from_millis(1300)).await;
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "first\n");
        // Nothing was written to stderr: it has no file.
        assert!(!dir.join("outputs/8-call-stderr").exists());
        let outcome = run.await.unwrap().unwrap();
        assert!(outcome.files.is_empty());
        let value: serde_json::Value = serde_json::from_str(&outcome.output).unwrap();
        assert_eq!(value["stdout"], "first\nsecond\n");
        assert!(!file.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The daemon's stop ends a running command with what it wrote, and
    /// says the stop ended it; one the stop came before never starts.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_daemons_stop_ends_a_command_with_its_output() {
        let registry = Registry::new("shell").unwrap();
        let run = tokio::spawn(registry.foreground(
            "echo before; sleep 30; echo after".into(),
            std::env::temp_dir(),
            Some(60_000),
            Vec::new(),
            None,
            registry.place(),
            tokio::sync::oneshot::channel().0,
            None,
        ));
        tokio::time::sleep(Duration::from_millis(300)).await;
        let began = std::time::Instant::now();
        registry.end_background();
        let outcome = run.await.unwrap().unwrap();
        assert!(began.elapsed() < Duration::from_secs(2));
        let value: serde_json::Value = serde_json::from_str(&outcome.output).unwrap();
        assert_eq!(
            (&value["stdout"], &value["error"], &value["exit_code"]),
            (&json!("before\n"), &json!("daemon_shutdown"), &json!(null))
        );
        assert!(outcome.failed);
        let refused = registry
            .foreground(
                "echo never".into(),
                std::env::temp_dir(),
                Some(60_000),
                Vec::new(),
                None,
                registry.place(),
                tokio::sync::oneshot::channel().0,
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(refused.code, "daemon_shutdown");
    }

    /// A lost command's file is read as the daemon wrote it: its ends past
    /// a preview, cut on characters; a file with another name, a link or a
    /// pipe is not read.
    #[cfg(unix)]
    #[test]
    fn a_lost_commands_file_shows_its_ends() {
        let dir = std::env::temp_dir().join(format!("agent-lost-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("9-call-stdout"), "short\n").unwrap();
        assert_eq!(
            retained_stream(&dir, "9-call", "stdout"),
            Some(("short\n".to_owned(), None))
        );
        assert_eq!(retained_stream(&dir, "9-call", "stderr"), None);
        // Three-byte characters, so each half's edge falls inside one.
        let long = "€".repeat(40_000);
        std::fs::write(dir.join("10-call-stdout"), &long).unwrap();
        let (shown, file) = retained_stream(&dir, "10-call", "stdout").unwrap();
        assert_eq!(file.as_deref(), dir.join("10-call-stdout").to_str());
        let (head, rest) = shown.split_once("\n[... ").unwrap();
        let (marker, tail) = rest.split_once(" ...]\n").unwrap();
        assert!(head.chars().all(|c| c == '€') && tail.chars().all(|c| c == '€'));
        assert_eq!((head.len(), tail.len()), (32_766, 32_766));
        let omitted = 120_000 - head.len() - tail.len();
        assert_eq!(
            marker,
            format!(
                "{omitted} bytes omitted; {LOST_RETAINED}: see this result's artifacts and read them with the read tool"
            )
        );
        // A second name, or a link to it, is no file the daemon wrote.
        std::fs::hard_link(dir.join("9-call-stdout"), dir.join("11-call-stdout")).unwrap();
        assert_eq!(retained_stream(&dir, "11-call", "stdout"), None);
        std::os::unix::fs::symlink(dir.join("10-call-stdout"), dir.join("12-call-stdout")).unwrap();
        assert_eq!(retained_stream(&dir, "12-call", "stdout"), None);
        // Nor is a pipe, which is not waited on for a writer.
        let fifo = std::ffi::CString::new(dir.join("13-call-stdout").to_str().unwrap()).unwrap();
        // SAFETY: a valid C string names the pipe to make.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert_eq!(retained_stream(&dir, "13-call", "stdout"), None);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
