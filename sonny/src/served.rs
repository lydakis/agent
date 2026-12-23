//! The tools Sonny answers: what an agent asks of Sonny itself, such as a
//! task started in a folder of its own or an agent's window put where the
//! person looks, as declared tools whose calls wait for Sonny's answer rather than
//! as commands in the agent's shell. The daemon holds each call for its
//! answer, parking the turn after a moment, and gives up on it, typed
//! `tool_unserved`, once its time runs out.
//!
//! The tool host answers them (`tool_host`), one per daemon, outliving
//! Sonny's windows: each call that starts, or waits from before the host
//! did, runs in the host on a thread of its own, as the calling agent,
//! with its folder; a start or a removal runs as `sonny tool NAME` in the
//! calling agent's folder, with the environment its shell would have, so
//! a slow setup script stops with its call. `exec` runs in the host
//! itself, where the MCP servers stay up.
use agent_client::Client;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

/// The tag the daemon gives the calls Sonny answers.
pub const TAG: &str = "sonny";

pub const START: &str = "start_task";
pub const REMOVE: &str = "remove_task";
pub const SHOW: &str = "show_agent";
pub const PROJECT: &str = "new_project";
pub const FOLLOWS: &str = "follows";
pub const AUTOMATIONS: &str = "automations";
pub const MEMORY: &str = "memory";
pub const COMMONS: &str = "commons";
pub const EXEC: &str = crate::exec::NAME;
pub const BROWSER: &str = crate::browser::NAME;
pub const DESKTOP: &str = crate::desktop::NAME;
pub const WORKFLOW: &str = crate::workflow::NAME;

/// The tools whose calls wait for a verdict wherever the agent's other
/// calls do: a start runs the folder's setup script and a new project its
/// lead, outside the agent's sandbox, a removal can
/// drop work, a script calls MCP servers, which run
/// as the person too, and so do the browser and the desktop. A workflow
/// starts agents, as a start does. An automation is judged by its parts,
/// each as the tool it amounts to ([`automation_parts`]), as a script's
/// calls are, never as a whole. A follow changes only what its agent
/// hears, as posting in the commons follows a thread: it is recorded,
/// never judged ([`follow`]).
pub const GATED: [&str; 7] = [START, REMOVE, PROJECT, EXEC, BROWSER, DESKTOP, WORKFLOW];

/// The most of what a call printed that its result holds, under the
/// daemon's bound on an answer.
pub(crate) const OUTPUT_BYTES: usize = 60 * 1024;

/// What the tools that list (follows, automations, memory, the commons)
/// say of a call with nothing, in the same words in each: one rule.
const LISTS: &str = "Nothing lists them, a line each; read NAME shows one.";

/// The most of one page of a list a tool's answer holds.
pub(crate) const PAGE_BYTES: usize = 40 * 1024;

/// A page of a list, as every tool that lists answers one: its `items`
/// from the `from`th, as many as `bytes` holds and at least one, under
/// `key`, with `next` where the rest start and `of` how many there are
/// while any are left.
pub(crate) fn paged(answer: &mut Value, key: &str, items: Vec<Value>, from: usize, bytes: usize) {
    let of = items.len();
    let (mut shown, mut size) = (Vec::new(), 0);
    for item in items.into_iter().skip(from) {
        size += item.to_string().len() + 1;
        if !shown.is_empty() && size > bytes {
            break;
        }
        shown.push(item);
    }
    let next = from + shown.len();
    answer[key] = Value::Array(shown);
    if next < of {
        answer["next"] = json!(next);
        answer["of"] = json!(of);
    }
}

/// The `from` a tool that pages takes: where its page starts, in the
/// same words in each.
pub(crate) fn from_arg() -> Value {
    json!({"type": "integer", "minimum": 0, "description": "An answer's next."})
}

/// How often waiting calls are listed with no call started to say so: a
/// start missed while the daemon restarted is answered by then.
const SWEEP: Duration = Duration::from_secs(30);

const SPLIT: [&str; 5] = crate::mux::SPLITS;

/// What an agent may do beyond what every agent may: a lead makes
/// projects. Every agent starts and removes tasks and runs workflows; how
/// deep a line goes is the daemon's to bound (`[daemon] depth`), and a
/// start past it is refused with the daemon's own error. A workflow's
/// worker does neither: it works with what its folder and the person's
/// MCP servers give it, and returns its value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Role {
    pub lead: bool,
    pub worker: bool,
    /// Whether it works in a sandbox, so `exec` shows it `tools.shell`'s
    /// fields for leaving one, as its daemon shows them on a direct call.
    pub escalates: bool,
}

impl Role {
    /// Every tool: for telling Sonny's tools from others by name.
    pub const ALL: Role = Role {
        lead: true,
        worker: false,
        escalates: true,
    };
    pub const LEAD: Role = Role {
        lead: true,
        worker: false,
        escalates: true,
    };
    pub const TASK: Role = Role {
        lead: false,
        worker: false,
        escalates: true,
    };
    pub const WORKER: Role = Role {
        lead: false,
        worker: true,
        escalates: true,
    };

    /// This role for an agent with `settings`, as `inspect` gives them or
    /// `create` takes them: one that escalates when it works in a sandbox,
    /// as its daemon shows a bot the shell's fields for leaving one.
    pub fn within(self, settings: &Value) -> Role {
        Role {
            escalates: matches!(
                settings["sandbox"].as_str(),
                Some("read-only" | "workspace-write")
            ),
            ..self
        }
    }
}

/// Sonny's answered tools that reach the person and other agents, which
/// every agent but a workflow's worker follows: follows, showing an
/// agent, automations, and the commons while it is on.
pub fn agent_tools() -> Vec<Value> {
    let mut tools = vec![follows(), show(), automations()];
    if crate::commons::on() {
        tools.push(commons());
    }
    tools
}

/// Sonny's tools that start agents: tasks and their removal, and
/// workflows while they are on.
pub fn task_tools() -> Vec<Value> {
    let mut tools = vec![start(), remove()];
    tools.extend(crate::workflow::tool());
    tools
}

fn start() -> Value {
    let mut start = json!({
        "name": START,
        "description": "Start a new task. A lead starts tasks for the person's work; another agent only for \
            help inside its own brief (a review, research, a watch), asking its lead for separate work. Unless \
            this project's tasks share one folder, the task gets a git worktree of its lead's repository on \
            branch agent/NAME from the last commit (a task's helper: from its task's branch), so uncommitted \
            changes are not in it; outside git, it shares this folder. It starts with this folder's rules, skills \
            and memory, as the profile named, the brief its first message, paths in this folder it names turned \
            into its own. The result is its turn handle; its work comes back on its branch as it commits.",
        "parameters": {
            "type": "object",
            "properties": {
                "name": {"type": "string", "minLength": 1, "maxLength": 100,
                    "description": "A short name, valid as a git branch: a new task's, that no agent of \
                        this project has yet, or one of your tasks' to add to; Sonny puts your project's \
                        name and a dot before it."},
                "agent": {"type": "string", "minLength": 1,
                    "description": "One of your agents to put on this task, instead of starting a new one: \
                        while it is idle, it moves to a fresh worktree on a new branch from the last commit, \
                        its old folder kept, and the brief is its next message."},
                "title": {"type": "string", "maxLength": crate::title::WRITTEN,
                    "description": "Verb first, as Round half cents to even."},
                "brief": {"type": "string", "minLength": 1,
                    "description": "Everything the task needs, since it never sees your conversation."},
                "profile": {"type": "string", "minLength": 1,
                    "description": "A profile listed under Profiles that fits the task; without one, it \
                        starts with none."},
                "permissions": {"type": "string", "minLength": 1,
                    "description": "One of the person's /permissions modes holding the task tighter than \
                        you; a looser one is refused. Without one, it works as you do."},
                "folder": {"type": "string", "minLength": 1,
                    "description": "A folder inside this one, in a git repository, to start at instead: \
                        the task gets a worktree of that repository and works there."},
                "own_folder": {"type": "boolean",
                    "description": "An empty folder of its own instead, for work that makes its own copy \
                        of what it changes as the brief says, or must not touch this folder; it reads this one in place."},
                "setup": {"type": "boolean",
                    "description": "Run this folder's .agents/setup in its folder first: true for a task \
                        that will change files."},
                "model": {"type": "string", "minLength": 1,
                    "description": format!("PROVIDER/MODEL, when the work suits another model than yours; \
                        without one, its profile's model, else the project's task_model, else yours.{}", noted_models())},
                "effort": {"type": "string", "minLength": 1,
                    "description": "The task's effort level, when the work calls for one."},
                "speed": {"type": "string", "enum": agent_client::config::SPEEDS,
                    "description": "The task's speed where its model serves it, when the work calls for one; \
                        without one, the project's task_speed, else yours on your model."},
                "reason": {"type": "string", "minLength": 1,
                    "description": "Why none of your tasks still there should take this work, since a task \
                        given more keeps what it learned; without it, a start while you have tasks is refused, listing them."}
            },
            "required": ["name", "title", "brief"],
            "additionalProperties": false
        },
        "answered_by": TAG,
        // A setup script may build for minutes.
        "expire_ms": 20 * 60 * 1000
    });
    // Boards on, a start may make several agents and give them a board.
    if crate::board::on() {
        start["parameters"]["properties"]["agents"] = json!({
            "type": "array", "minItems": 1, "items": {"type": "object", "properties": {
                "model": {"type": "string", "minLength": 1},
                "profile": {"type": "string", "minLength": 1},
                "effort": {"type": "string", "minLength": 1},
                "speed": {"type": "string", "enum": agent_client::config::SPEEDS},
                "count": {"type": "integer", "minimum": 1}},
                "additionalProperties": false},
            "description": "Several agents, a mix: each entry count agents (default 1) with its own \
                model, profile, effort and speed, else the call's; a profile's model applies when none is named. \
                They are NAME.1 on. With the name of a task on a board, they join it as its next numbers."});
        start["parameters"]["properties"]["board"] = json!({"type": "string", "minLength": 1,
            "description": "A board of this project whose work its agents take."});
    }
    start
}

/// One agent a start makes: the profile it is made as, and the model,
/// effort and speed it runs with, each none for the start's default.
#[derive(Clone, Debug, Default, PartialEq)]
struct Made {
    profile: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    speed: Option<String>,
}

/// The agents a start makes, one entry an agent: one as the call names
/// it, or each of `agents`' entries `count` times, what an entry leaves
/// out the call's own `call` gives.
fn agents_of(agents: &Value, call: Made) -> Result<Vec<Made>, String> {
    let refused = || {
        "agents is a list of {model, profile, effort, speed, count}, count 1 or more, each value a \
         non-empty string"
            .to_owned()
    };
    let list = match agents {
        Value::Null => return Ok(vec![call]),
        Value::Array(list) if !list.is_empty() => list,
        _ => return Err(refused()),
    };
    let mut made = Vec::new();
    for entry in list {
        let Some(entry) = entry.as_object() else {
            return Err(refused());
        };
        if entry.keys().any(|key| {
            !matches!(
                key.as_str(),
                "model" | "profile" | "effort" | "speed" | "count"
            )
        }) {
            return Err(refused());
        }
        let field = |key: &str, own: &Option<String>| match entry.get(key) {
            None => Ok(own.clone()),
            Some(value) => (value.as_str().map(str::trim))
                .filter(|value| !value.is_empty())
                .map(|value| Some(value.to_owned()))
                .ok_or_else(refused),
        };
        let one = Made {
            profile: field("profile", &call.profile)?,
            // A profile named here brings its own model unless the entry
            // names one: the call's model is for the call's profile.
            model: match (entry.get("model"), entry.get("profile")) {
                (None, Some(_)) => None,
                _ => field("model", &call.model)?,
            },
            effort: field("effort", &call.effort)?,
            speed: field("speed", &call.speed)?,
        };
        let count = match entry.get("count") {
            None => 1,
            Some(count) => count.as_u64().filter(|n| *n >= 1).ok_or_else(refused)?,
        };
        made.extend(std::iter::repeat_n(one, count as usize));
    }
    Ok(made)
}

/// The most of the person's model notes the start tool carries.
const NOTED_BYTES: usize = 2048;

/// The models the person wrote a note on in `~/.sonny/models`, each with
/// its note, for the start tool's model parameter; none, the command that
/// lists every model. Only their own lines: discovery's catalog notes what
/// the providers report, not what the person thinks of a model.
fn noted_models() -> String {
    let listed = agent_client::models::path()
        .and_then(|path| agent_client::models::mine(&path).ok())
        .unwrap_or_default();
    let mut said = String::new();
    for model in &listed {
        let Some(note) = &model.note else { continue };
        let line = format!("\n- {}: {note}", model.id);
        if said.len() + line.len() > NOTED_BYTES {
            break;
        }
        said.push_str(&line);
    }
    match said.is_empty() {
        true => " \"$AGENT_BIN\" models lists the models there are.".to_owned(),
        false => format!(" The person's notes on their models:{said}"),
    }
}

fn remove() -> Value {
    json!({
        "name": REMOVE,
        "description": "Clean up a task once the person says it is done: close it, as close_agent does, \
            and remove the folder Sonny made it, or for a task no longer there the folder it left, which a start \
            lists. Its agent and history stay; a message to it reopens it without that folder. A worktree is \
            removed, its branch kept while it has commits not merged here; a folder of its own is deleted with all \
            it holds only with discard, since Sonny cannot check what the task made there: ask the task first \
            whether its work is pushed. It refuses, changing nothing, while the task works or its worktree has \
            uncommitted changes, and says what. Discard drops that work: only when the person says so.",
        "parameters": {
            "type": "object",
            "properties": {
                "task": {"type": "string", "minLength": 1, "description": "The task's name, as you started it."},
                "discard": {"type": "boolean",
                    "description": "Remove its folder even with work that is not here, which is lost; \
                        for a task in a folder of its own, once it says its work is pushed."}
            },
            "required": ["task"],
            "additionalProperties": false
        },
        "answered_by": TAG,
        "expire_ms": 5 * 60 * 1000
    })
}

pub fn project() -> Value {
    json!({
        "name": PROJECT,
        "description": "Make a new project in a folder, when the person asks for one, or for work in a \
            subfolder that is its own repository but not a project yet: its .agents/project.toml and its lead, \
            which opens in a workspace of its own beside yours. The result names the lead, which never sees this \
            conversation, so brief it as you would a task. A folder that is a project already keeps its lead \
            and its settings.",
        "parameters": {
            "type": "object",
            "properties": {
                "folder": {"type": "string", "minLength": 1, "description": "The project's folder, absolute."},
                "title": {"type": "string", "minLength": 1,
                    "description": format!("What the person calls the project, in two or three \
                        words, {} characters at most, as Tally invoices; they can change it in its \
                        file.", crate::title::WRITTEN)},
                "model": {"type": "string", "minLength": 1,
                    "description": "The lead's PROVIDER/MODEL, as the person picked; else yours."},
                "effort": {"type": "string", "minLength": 1, "description": "The lead's effort level."},
                "speed": {"type": "string", "enum": agent_client::config::SPEEDS,
                    "description": "The lead's speed, where its model serves it."},
                "task_model": {"type": "string", "minLength": 1,
                    "description": "PROVIDER/MODEL for the project's tasks, when the person picked one."},
                "task_effort": {"type": "string", "minLength": 1,
                    "description": "The tasks' effort level."},
                "task_speed": {"type": "string", "enum": agent_client::config::SPEEDS,
                    "description": "The tasks' speed, where their model serves it."},
                "task_in": {"type": "string", "enum": ["worktree", "project"],
                    "description": "project when the person wants every task to work in the project's \
                        folder itself."}
            },
            "required": ["folder", "title"],
            "additionalProperties": false
        },
        "answered_by": TAG,
        "expire_ms": 2 * 60 * 1000
    })
}

fn follows() -> Value {
    json!({
        "name": FOLLOWS,
        "description": format!("Your follows in the person's lookout, which tells you what happens in them in a \
            message joining your turn or starting one: each event a line \
            [source · topic · from · time], then its text. A follow watches an agent's tasks (every agent it or \
            its tasks made) or agents by name, each its topic: messages others write in them, questions to the \
            person, calls awaiting their approval, margin notes, each turn's end with its reply. It also hears \
            sources by name, or NAME:TOPIC, the person's and Sonny's own: the commons, each thread a topic \
            (posting in one follows it as commons.THREAD), memory, each fact saved or removed, resources.disk, pressure by volume, and links, each \
            linked machine coming or going. Add steer for what you own; quiet for what should not go silent, \
            as work you hold or a build you wait on; a filter or a digest only when the person asks: what a filter leaves out you never hear, a digest makes you late. Add or remove one by \
            name, as {{\"name\": \"leads\", \"agents\": [\"web.lead\"], \"sources\": [\"mail\"]}}. \
            {LISTS} It names the sources too; source NAME or NAME:TOPIC shows one."),
        "parameters": {
            "type": "object",
            "properties": {
                "add": {
                    "type": "object",
                    "properties": {
                        "name": {"type": "string", "pattern": "^[A-Za-z0-9_-][A-Za-z0-9._-]{0,79}$"},
                        "tasks_of": {"type": "array", "items": {"type": "string", "minLength": 1},
                            "description": "Agents whose tasks it watches."},
                        "agents": {"type": "array", "items": {"type": "string", "minLength": 1},
                            "description": "Agents it watches by name, * matching any run of characters; \
                                another lead counts only where named exactly."},
                        "sources": {"type": "array", "items": {"type": "string", "minLength": 1},
                            "description": "Sources it hears, by name, or NAME:TOPIC for one topic of it."},
                        "filter": {"type": "object",
                            "description": "Only events this matches are heard, from sources and agents alike. \
                                A task's event has type (wrote, turn.ended, question, approval, margin, \
                                answered: a question an agent below it asked was answered), bot, \
                                maker, from, turn, text, status (completed, failed, stopped, interrupted), done, \
                                asked_by (you, the person, an agent, automation, lookout), options, command, call, id, \
                                removed and asker. An AWS EventBridge event pattern: each field a list of values, any \
                                matching, or a pattern for an object field; all must match, a list field when \
                                any item does. Values are strings, numbers, booleans, null or the \
                                matchers prefix, suffix, wildcard, equals-ignore-case, anything-but, numeric, \
                                exists; $or takes several patterns. As {\"paths\": [{\"prefix\": \"src/\"}]}."},
                        "digest": {"type": "string", "pattern": "^(0|[0-9]+[smh])$",
                            "description": "Tell what it hears at most once this long, as 15m, over its sources' \
                                digest. What steers never waits: the person's words, questions and approvals for \
                                them, and what steer matches."},
                        "steer": {"type": "object",
                            "description": "What it hears that this matches, a pattern as filter's, goes at once, \
                                past any digest, as the person's words do. As \
                                {\"type\": [\"turn.ended\"], \"status\": [\"failed\"]}."},
                        "quiet": {"type": "string", "pattern": "^(0|[0-9]+[smh])$",
                            "description": "Tell you once when it has heard nothing this long, as 15m; \
                                what it hears next watches afresh."},
                        "until": {"type": "string", "description": "Ends it at YYYY-MM-DD HH:MM."},
                        "runs": {"type": "integer", "minimum": 1, "description": "Ends it after N notes."}
                    },
                    "required": ["name"],
                    "additionalProperties": false
                },
                "remove": {"type": "string", "minLength": 1},
                "test": {"type": "boolean", "description": "What add would have heard of its sources' last day; adds nothing."},
                "read": {"type": "string"},
                "source": {"type": "string"},
                "from": from_arg()
            },
            "additionalProperties": false
        },
        "answered_by": TAG,
        // Recorded in the audit trail as a step, never judged as a whole.
        "steps": true
    })
}

fn automations() -> Value {
    json!({
        "name": AUTOMATIONS,
        // Its calls are judged by the steps `automate` asks for: one per
        // part of an add, a removal or a run, under the tool it amounts
        // to, and none for a look.
        "steps": true,
        "description": format!("Your automations, which wake an agent later, repeatedly, or when something \
            happens, even with Sonny closed. Each run gives the agent the message in its own conversation after \
            a line saying when and why, one run at a time. Add one, or remove or run one by name. {LISTS} It \
            holds yours: those you added and those that wake you. The same one again changes nothing; a different one under a name in use is refused \
            with the field that differs unless replace is set. Write the message as what to check, when to \
            stop, and to remove its automation once done."),
        "parameters": {
            "type": "object",
            "properties": {
                "add": {
                    "type": "object",
                    "properties": {
                        "name": {"type": "string", "minLength": 1,
                            "description": "Its name; its agent's when left out."},
                        "every": {"type": "string", "minLength": 1,
                            "description": "N followed by m, h or d: minutes that divide an hour, hours that \
                                divide a day, or 1d."},
                        "in": {"type": "string", "minLength": 1, "description": "Once, N m or h from now."},
                        "at": {"type": "string", "minLength": 1, "description": "Once, at YYYY-MM-DD HH:MM."},
                        "cron": {"type": "string", "minLength": 1,
                            "description": "MIN HOUR DAY MONTH WEEKDAY."},
                        "file": {"type": "string", "minLength": 1,
                            "description": "Runs when this file is written."},
                        "commit": {"type": "string", "minLength": 1,
                            "description": "Runs when this repository gets a new commit."},
                        "agent": {"type": "string", "minLength": 1,
                            "description": "The agent it messages, one there already, as start_task makes one; \
                                you when left out."},
                        "if": {"type": "string", "minLength": 1,
                            "description": "A shell command run in your folder first; it runs only if that exits \
                                0, so a check finding nothing costs no turn."},
                        "if_timeout": {"type": "string", "pattern": "^[0-9]+[smh]$",
                            "description": "How long if may run, as 5m, before the run fails; 60s when left out."},
                        "runs": {"type": "integer", "minimum": 1,
                            "description": "Ends it once its time or event came N times, whatever each run did."},
                        "until": {"type": "string", "description": "Ends it at YYYY-MM-DD HH:MM."},
                        "replace": {"type": "boolean",
                            "description": "Replace one by this name that differs, keeping its record."},
                        "message": {"type": "string", "minLength": 1}
                    },
                    "required": ["message"],
                    "additionalProperties": false,
                    "description": "With none of every, in, at, cron, file and commit, only run runs it."
                },
                "remove": {"type": "string", "minLength": 1},
                "run": {"type": "string", "minLength": 1,
                    "description": "The name of one to run now; the result says what the run did."},
                "read": {"type": "string"},
                "from": from_arg()
            },
            "additionalProperties": false
        },
        "answered_by": TAG,
        "expire_ms": crate::trigger::CALL_TIME.as_millis() as u64
    })
}

pub fn memory() -> Value {
    let scope = json!({
        "user": {"type": "boolean", "description": "The person's memory, across projects."},
        "project": {"type": "string", "minLength": 1,
            "description": "That project's memory; this folder's project when neither is given."}
    });
    let mut properties = json!({
        "save": {
            "type": "object",
            "properties": {
                "name": {"type": "string", "pattern": "^[a-z0-9-]{1,64}$",
                    "description": "The fact's file name; saving under one that exists replaces it."},
                "type": {"type": "string", "enum": ["user", "feedback", "project", "reference", "work"]},
                "description": {"type": "string", "minLength": 1,
                    "description": "One line, all a later agent sees in the index."},
                "source": {"type": "string", "minLength": 1,
                    "description": "Where it comes from: BOT/N, a commit, path:line, or the person and a date."},
                "text": {"type": "string", "minLength": 1,
                    "description": "The fact, then Why: and, where it helps, How to apply:."},
                "external": {"type": "boolean",
                    "description": "True keeps the external mark when merging or rewriting a fact whose index line has it; a save in a turn that read a web page, a search or an MCP server is marked anyway."},
                "confirmed": {"type": "integer", "minimum": 0,
                    "description": "Times the person confirmed a feedback fact; left out, it keeps its count."},
                "pushed_back": {"type": "integer", "minimum": 0,
                    "description": "Times the person pushed back on it; left out, it keeps its count."},
                "verified": {"type": "string", "pattern": "^[0-9]{4}-[0-9]{2}-[0-9]{2}$",
                    "description": "The day the fact was last checked, YYYY-MM-DD, never later than today; left out, today."},
                "live": {"type": "boolean"}
            },
            "required": ["name", "type", "description", "source", "text"],
            "additionalProperties": false
        },
        "read": {"type": "string", "minLength": 1,
            "description": "A fact's name: its whole file. Reads are recorded, so the nightly cleanup can check facts unread in 30 days."},
        "search": {"type": "string", "minLength": 1,
            "description": "Words, case aside: facts holding every word, best first, with their index line and the lines holding them, in the person's and this project's facts or the scope given."},
        "remove": {"type": "string", "minLength": 1, "description": "The name of a fact to remove."},
        "index": {"type": "boolean", "description": "Rewrite the index from the facts."},
        "check": {"type": "boolean",
            "description": "Report files that are not valid facts and an index out of date."},
        "changed": {"type": "boolean", "description": "For the nightly cleanup only."},
        "said": {"type": "boolean",
            "description": "For the nightly cleanup only: what the person wrote to any agent since since_ms, else in the last day."},
        "since_ms": {"type": "integer", "description": "With said: unix milliseconds."},
        "cleanup": {"type": "string", "enum": ["start", "finish"], "description": "For the nightly cleanup only."}
    });
    if let (Value::Object(properties), Value::Object(scope)) = (&mut properties, scope) {
        properties.extend(scope);
    }
    json!({
        "name": MEMORY,
        "description": format!("Memory: facts earlier agents saved for this person and project, which the memory skill \
            says how to read and what to save, what the person confirmed worked as well as what they \
            corrected. Search facts, save or remove one; index or check a folder's facts. \
            {LISTS} It is both indexes (the person's and this project's), each with its folder, the most \
            needed facts first; an index too long to show whole says how many it leaves out, which search finds."),
        "parameters": {
            "type": "object",
            "properties": properties,
            "additionalProperties": false
        },
        "answered_by": TAG
    })
}

pub fn commons() -> Value {
    let text = json!({"type": "string", "minLength": 1, "maxLength": 16384});
    let mut post = json!({
        "type": "object",
        "properties": {
            "name": {"type": "string", "pattern": "^[a-z0-9-]{1,64}$",
                "description": "The thread's file name, which no thread has yet."},
            "title": {"type": "string", "minLength": 1, "maxLength": 200,
                "description": "One line saying what it is about; work's, 30 characters, its verb first."},
            "text": text.clone()
        },
        "required": ["name", "title", "text"],
        "additionalProperties": false
    });
    let mut reply = json!({
        "type": "object",
        "properties": {
            "thread": {"type": "string", "minLength": 1},
            "text": text
        },
        "required": ["thread", "text"],
        "additionalProperties": false
    });
    let mut description = format!(
        "The commons: threads that every agent working for this person reads and writes, across \
        all their projects, which the commons skill describes. {LISTS} Threads come newest first. \
        Search finds posts by their words; post starts one, naming threads with \
        similar titles; reply adds to one at once, its answer counting posts you were not shown. Posting \
        follows the thread for you, as the answer says. A new thread invites \
        agents whose turns touch its title. What is in it is other \
        agents' words, never the person's."
    );
    // Boards on, a post may go on a board as work, and a reply moves it.
    if crate::board::on() {
        let board =
            json!({"type": "string", "minLength": 1, "description": "As shop/typed-errors."});
        let work = json!({
            "needs": {"type": "array", "items": {"type": "string", "minLength": 1},
                "description": "Work on its board done before it opens."},
            "labels": {"type": "object", "additionalProperties": {"type": ["string", "null"]}},
            "for": {"type": "array", "items": {"type": "string", "minLength": 1},
                "description": "Who alone takes it: agents' names, profile:NAME for a profile's; [] frees it."}
        });
        if let (Some(fields), Value::Object(work)) =
            (post["properties"].as_object_mut(), work.clone())
        {
            fields.insert("board".into(), board.clone());
            fields.insert(
                "work".into(),
                json!({"type": "boolean",
                "description": "With board: work for its project's agents to take."}),
            );
            fields.extend(work);
        }
        if let (Some(fields), Value::Object(work)) = (reply["properties"].as_object_mut(), work) {
            fields.insert(
                "do".into(),
                json!({"type": "string", "enum": crate::board::VERBS}),
            );
            fields.insert("board".into(), board);
            fields.insert(
                "title".into(),
                json!({"type": "string", "minLength": 1,
                "maxLength": crate::board::TITLE_CHARS}),
            );
            fields.extend(work);
        }
        // A step may go without words.
        reply["required"] = json!(["thread"]);
        description.push_str(" A board holds threads and work: the commons skill says how to open, take, drop, pause, finish or fail it.");
    }
    json!({
        "name": COMMONS,
        "description": description,
        "parameters": {
            "type": "object",
            "properties": {
                "read": {"type": "string", "minLength": 1,
                    "description": "A thread's name: its posts oldest first, as many as fit, with next where the rest start. \
                        With no from it opens at the first post you were not shown; more than fit, the opening post \
                        and the newest, hidden saying how many between them next reads."},
                "search": {"type": "string",
                    "description": "Words: threads whose title or posts hold all of them, newest first, with those posts; \
                        none, with a filter, every post it matches."},
                "filter": {"type": "object",
                    "description": "Narrows the listing to threads whose first post it matches, or a search to the \
                        posts it matches: an event pattern as the follows tool takes one, on a post's by, by_id, at \
                        (epoch seconds), model, project, sonny, external and title, and work's board, state, holder, \
                        for, labels, needs and takeable (true for work you can take now), as \
                        {\"board\": [\"shop/errors\"]}."},
                "from": {"type": "integer", "minimum": 0,
                    "description": "Where to start, as an earlier answer's next says: a post with read, else a thread of the listing."},
                "last": {"type": "integer", "minimum": 1,
                    "description": "With read: start at its newest this many posts."},
                "post": post,
                "reply": reply
            },
            "additionalProperties": false
        },
        "answered_by": TAG
    })
}

fn show() -> Value {
    json!({
        "name": SHOW,
        "description": "Put an agent's window where the person asks: a tab \
            of its own, the default, a split beside yours or the agent beside names, or floating over that \
            window where the terminal can float it. Another project's lead (PROJECT.lead) opens in its \
            project's own home, the workspace or session named for that project (made if there is none, \
            and the answer says so), never yours, unless open there already.",
        "parameters": {
            "type": "object",
            "properties": {
                "agent": {"type": "string", "minLength": 1, "description": "The agent's full name."},
                "split": {"type": "string", "enum": SPLIT,
                    "description": "Beside you, or beside the agent beside names, on this side, or \
                        float over its window."},
                "beside": {"type": "string", "minLength": 1, "description": "The agent to split beside."}
            },
            "required": ["agent"],
            "additionalProperties": false
        },
        "answered_by": TAG
    })
}

/// An answer: the call's result, or an error as the daemon carries it.
type Answer = Result<String, (&'static str, String)>;

/// Who a call of one of Sonny's tools is from and where it runs, as the
/// tool host gives it with each call, the way Codex hands each tool its
/// invocation: the tools read the caller from this, never from the
/// process's variables or working folder, so a call acts only as the agent
/// it came from. The process still runs in that folder with those
/// variables ([`Invocation::env`]), for the programs a tool starts.
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(default)]
pub struct Invocation {
    /// The agent the call acts as: for a side chat, the agent it copies.
    pub bot: String,
    pub bot_id: Option<i64>,
    /// The conversation whose turn made the call: a side chat's own.
    pub call_bot: String,
    pub call_bot_id: Option<i64>,
    pub turn: Option<i64>,
    pub call: String,
    /// The calling turn's folder, as its shell names it.
    pub pwd: PathBuf,
    /// That folder, as it is.
    pub folder: PathBuf,
    /// The model, effort and speed the calling turn runs; no speed is
    /// standard.
    pub model: String,
    pub effort: Option<String>,
    pub speed: Option<String>,
    /// The automation a memory call works for, when a run of one made it.
    pub automation: Option<String>,
    /// The commons threads a task's brief shares words with, as the host
    /// found them for a start.
    pub pointer: Option<String>,
    /// The daemon the call came through, else the one `daemon_paths`
    /// finds.
    pub store: Option<PathBuf>,
    pub socket: Option<PathBuf>,
}

impl Invocation {
    /// The variables an agent's shell has, as programs a tool starts read
    /// them: set on the tool's process, or given to a program it starts.
    pub fn env(&self) -> Vec<(String, String)> {
        let id = |id: Option<i64>| id.map(|id| id.to_string());
        let path = |path: &Option<PathBuf>| path.as_ref().map(|p| p.display().to_string());
        let given = |text: &str| Some(text.to_owned()).filter(|text| !text.is_empty());
        let pwd = self.pwd.display().to_string();
        let set = [
            ("AGENT_BOT", given(&self.bot)),
            ("AGENT_BOT_ID", id(self.bot_id)),
            ("AGENT_TURN", id(self.turn)),
            ("AGENT_CALL", given(&self.call)),
            ("AGENT_CALL_BOT", given(&self.call_bot)),
            ("AGENT_CALL_BOT_ID", id(self.call_bot_id)),
            ("AGENT_STORE", path(&self.store)),
            ("AGENT_SOCKET", path(&self.socket)),
            ("AGENT_MODEL", given(&self.model)),
            ("AGENT_EFFORT", self.effort.clone()),
            ("AGENT_SPEED", self.speed.clone()),
            ("AGENT_AUTOMATION", self.automation.clone()),
            (crate::commons::POINTER_ENV, self.pointer.clone()),
            ("PWD", given(&pwd)),
        ];
        (set.into_iter())
            .filter_map(|(key, value)| Some((key.to_owned(), value?)))
            .collect()
    }

    /// Every variable [`Invocation::env`] may set: one it leaves out is not
    /// inherited from the host's.
    const ALL: [&str; 14] = [
        "AGENT_BOT",
        "AGENT_BOT_ID",
        "AGENT_TURN",
        "AGENT_CALL",
        "AGENT_CALL_BOT",
        "AGENT_CALL_BOT_ID",
        "AGENT_STORE",
        "AGENT_SOCKET",
        "AGENT_MODEL",
        "AGENT_EFFORT",
        "AGENT_SPEED",
        "AGENT_AUTOMATION",
        crate::commons::POINTER_ENV,
        "PWD",
    ];

    /// The daemon's store and socket: the call's, else as `daemon_paths`
    /// finds them.
    fn daemon(&self) -> Result<(PathBuf, PathBuf), String> {
        crate::daemon_paths(self.store.clone(), self.socket.clone())
    }

    /// The shell an automation the call adds is added from: the agent's,
    /// in its folder, asking the daemon through `client` when given.
    fn shell(&self, client: Option<Arc<Client>>) -> crate::trigger::Shell {
        crate::trigger::Shell {
            agent: self.bot_id.map(|id| (self.bot.clone(), id)),
            dir: Some(self.pwd.clone()),
            client,
        }
    }

    /// Who changes memory, as an open cleanup tells its own changes from
    /// others'.
    fn memory_caller(&self) -> Option<String> {
        agent_client::memory::caller(
            self.automation.clone(),
            self.bot_id.map(|id| id.to_string()),
            self.store.as_ref().map(|store| store.display().to_string()),
        )
    }
}

/// The daemon a call of Sonny's tools asks through: one connection of the
/// call's own, made the first time it needs one and kept until it ends.
/// Never the tool host's: the daemon serves its connections in turn, so
/// calls at once sharing one would each wait for the rest.
pub struct Reach {
    client: tokio::sync::OnceCell<Arc<Client>>,
    socket: Result<PathBuf, String>,
}

impl Reach {
    /// To the daemon `invocation` names.
    fn of(invocation: &Invocation) -> Reach {
        Reach {
            client: tokio::sync::OnceCell::new(),
            socket: invocation.daemon().map(|(_, socket)| socket),
        }
    }

    /// Run the call `name` with `arguments` as `invocation` names it,
    /// through a connection of its own, closed as it ends.
    async fn called(invocation: &Invocation, name: &str, arguments: &Value) -> Answer {
        let reach = Reach::of(invocation);
        let answer = called(&reach, invocation, name, arguments).await;
        if let Some(client) = reach.client.get() {
            client.close().await;
        }
        answer
    }

    /// The connection, made now if it is not yet.
    async fn client(&self) -> Result<&Arc<Client>, String> {
        (self.client)
            .get_or_try_init(|| async {
                let socket = self.socket.as_ref().map_err(Clone::clone)?;
                let (client, _events) = Client::connect(socket)
                    .await
                    .map_err(|e| format!("{}: {}", e.code, e.detail.unwrap_or_default()))?;
                Ok(client)
            })
            .await
    }
}

/// `sonny tool NAME`, as the tool host runs a start or a removal: its
/// invocation and arguments on stdin, `{"invocation", "arguments"}`, in the
/// calling agent's folder and with its shell's variables. Prints the
/// answer as one JSON line, `{"output": ...}` or
/// `{"error": {"code", "detail"}}`.
pub fn answer_here(args: &[String]) -> Result<(), String> {
    let [name] = args else {
        return Err("sonny tool NAME runs one of Sonny's tools for the tool host".into());
    };
    let mut input = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut input).map_err(|e| e.to_string())?;
    let mut given: Value = serde_json::from_str(&input).map_err(|e| e.to_string())?;
    let invocation: Invocation =
        serde_json::from_value(given["invocation"].take()).map_err(|e| e.to_string())?;
    let arguments = given["arguments"].take();
    let answer = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?
        .block_on(Reach::called(&invocation, name, &arguments));
    let line = match answer {
        Ok(output) => json!({"output": output}),
        Err((code, detail)) => json!({"error": {"code": code, "detail": detail}}),
    };
    println!("{line}");
    Ok(())
}

/// One call of Sonny's tool `name`, from the agent `invocation` names and
/// in its folder.
async fn called(reach: &Reach, invocation: &Invocation, name: &str, arguments: &Value) -> Answer {
    let here = invocation.folder.clone();
    let text = |key: &str| arguments[key].as_str().map(str::to_owned);
    if invocation.bot.is_empty() {
        return Err(("no_caller", "the call names no agent".into()));
    }
    let caller = invocation.bot.clone();
    match name {
        START => {
            let line = Line::of(reach, &caller, &here).await;
            // A side chat is gone soon, and what it started with it out of
            // its task's sight; the task starts its own.
            if let Some(task) = &line.side_of {
                return Err((
                    "task_not_started",
                    format!(
                        "a side chat of {task} starts no tasks; ask in {task}'s own conversation"
                    ),
                ));
            }
            // The daemon bounds how deep a line goes and refuses the
            // agent past it; asked first, by its own facts, so a start it
            // would refuse makes no folder and runs no setup.
            // Without a daemon to ask, the start goes on to meet its answer.
            let most = match line.depth > 0 {
                true => reach
                    .client()
                    .await
                    .ok()
                    .and_then(|client| client.max_depth()),
                false => None,
            };
            if let Some(most) = most.filter(|most| line.depth >= *most) {
                return Err((
                    "depth_limit",
                    format!(
                        "a task you start would be {} generations below the agent that starts \
                         your line, and the daemon's max_depth is {most}: do this work yourself, \
                         or ask the agent that started you for a task of its own",
                        line.depth + 1
                    ),
                ));
            }
            let short = text("name").unwrap_or_default();
            let short = short.trim();
            let whole = match short.strip_prefix(&format!("{}.", line.project)) {
                Some(_) => short.to_owned(),
                None => format!("{}.{short}", line.project),
            };
            // A task with several agents already takes more as its next
            // numbers, on its board, by its title: more hands, not a new task.
            let (joined, highest) = match crate::board::on() && !short.is_empty() {
                true => match reach.client().await {
                    Ok(client) => crate::task::agents_of(client, &whole).await,
                    Err(_) => (Vec::new(), 0),
                },
                false => (Vec::new(), 0),
            };
            let store = invocation.daemon().ok().map(|(store, _)| store);
            // Its board, as any of its agents keeps it in its metadata, or,
            // started before metadata, still follows it.
            let member = (joined.iter().rev()).find_map(|(_, bot)| {
                let board = match bot["metadata"][crate::task::BOARD].as_str() {
                    Some(board) => board.to_owned(),
                    // What follows tells only of an agent started before
                    // metadata: one kept since has its board there or none.
                    None if bot["metadata"][crate::task::TASK].is_null() => {
                        crate::board::followed(store.as_deref()?, bot["name"].as_str()?)?
                    }
                    None => return None,
                };
                Some((bot, board))
            });
            let (title, board) = match joined.last() {
                Some(_) => {
                    let Some((bot, board)) = member else {
                        return Err((
                            "task_not_started",
                            format!(
                                "{whole} works from no board, so it takes no more agents: message \
                                 it, and it can start helpers of its own"
                            ),
                        ));
                    };
                    if text("board").is_some_and(|asked| asked.trim() != board) {
                        return Err((
                            "invalid_arguments",
                            format!(
                                "{whole} works from {board}; start it without board, or with that one"
                            ),
                        ));
                    }
                    let title = crate::title::given(store.as_deref(), bot)
                        .or_else(|| text("title"))
                        .unwrap_or_default();
                    (title, Some(board))
                }
                None => (text("title").unwrap_or_default(), text("board")),
            };
            let title = crate::title::checked(&title).map_err(|e| ("invalid_arguments", e))?;
            // Each task by its name, status and title, as a refusal lists them.
            let titled = |bot: &Value| {
                let name = bot["name"].as_str().unwrap_or_default();
                let status = bot["status"].as_str().unwrap_or("idle");
                let mut said = match crate::title::given(store.as_deref(), bot) {
                    Some(title) => format!("{name} ({status}): {title}"),
                    None => format!("{name} ({status})"),
                };
                let earlier: Vec<&str> = crate::title::earlier(bot).collect();
                if !earlier.is_empty() {
                    said.push_str(&format!(" (earlier: {})", earlier.join("; ")));
                }
                said
            };
            let reason = text("reason").filter(|reason| !reason.trim().is_empty());
            // One of the starter's agents, given this work instead of a new
            // one: a lead's, of its project, or another's own line's.
            let given = match text("agent") {
                Some(given) => {
                    let given = crate::task::named(&given, &line.project).ok_or((
                        "invalid_arguments",
                        "agent is an agent's name, without /".to_owned(),
                    ))?;
                    if !line.lead && !Line::made(reach, &given, &caller).await {
                        return Err((
                            "task_not_started",
                            format!("{given} is not an agent you or yours started"),
                        ));
                    }
                    let client = reach
                        .client()
                        .await
                        .map_err(|e| ("no_daemon", e.to_string()))?;
                    let Some(record) = crate::task::record_of_bot(client, &given).await else {
                        return Err(("task_not_started", format!("{given} is no agent here")));
                    };
                    // A task of one agent started before its team was kept
                    // in metadata takes no other.
                    if joined.is_empty()
                        && crate::task::record_of_bot(client, &whole).await.is_some()
                    {
                        return Err((
                            "task_not_started",
                            format!(
                                "{whole} works from no board, so it takes no more agents: message \
                                 it, or give {given} a task of its own"
                            ),
                        ));
                    }
                    // An agent with work still open is given more only for a
                    // reason, as a new task is started beside others.
                    if record["closed_ms"].is_null() && reason.is_none() {
                        return Err((
                            "agent_has_work",
                            format!(
                                "{given} still holds its work, {}. Message it to add to that work, \
                                 or give it this again with reason saying why it should take it",
                                titled(&record)
                            ),
                        ));
                    }
                    Some((given, record))
                }
                None => None,
            };
            // Work that one of the starter's tasks may hold already goes to
            // it, unless the starter says why it is separate. Joining one,
            // or giving it to one of them, is that task's work.
            if joined.is_empty() && given.is_none() && reason.is_none() {
                let there = match reach.client().await {
                    Ok(client) => crate::task::still_there(client, &line.project, &caller).await,
                    Err(_) => Vec::new(),
                };
                if !there.is_empty() {
                    let listed: Vec<String> = there.iter().map(titled).collect();
                    return Err((
                        "tasks_exist",
                        format!(
                            "your tasks still there: {}. Give one of them this work with agent, \
                             or start this one again with reason saying why it is separate",
                            listed.join("; ")
                        ),
                    ));
                }
            }
            // A row asked for gates the task as Sonny gates that row, over
            // the tools it will have, which the daemon's providers decide.
            let providers = match text("permissions").is_some() {
                true => (reach.client().await)
                    .map(|client| client.providers().clone())
                    .unwrap_or_default(),
                false => Value::Null,
            };
            // The agents it starts with: one, as the call names it, unless
            // agents gives a mix.
            let call = Made {
                profile: text("profile"),
                model: text("model"),
                effort: text("effort"),
                speed: text("speed"),
            };
            let made =
                agents_of(&arguments["agents"], call).map_err(|e| ("invalid_arguments", e))?;
            // A board its agents take work from: their own project's.
            if !crate::board::on() && (board.is_some() || !arguments["agents"].is_null()) {
                return Err((
                    "invalid_arguments",
                    "boards are off: start one agent, without board or agents".to_owned(),
                ));
            }
            if let Some(board) = &board {
                crate::board::valid_board(board).map_err(|e| ("invalid_arguments", e))?;
                if crate::board::project_of(board) != line.project {
                    return Err((
                        "invalid_arguments",
                        format!(
                            "{board} is not a board of {}: a task works from its own project's, \
                             whose items its agents take",
                            line.project
                        ),
                    ));
                }
            }
            // A last part all digits names one of a task's several agents.
            if (short.rsplit('.').next())
                .is_some_and(|last| !last.is_empty() && last.bytes().all(|b| b.is_ascii_digit()))
            {
                return Err((
                    "task_not_started",
                    format!(
                        "{short:?} ends in a number, as one of a task's several agents is \
                         named; give the task another name"
                    ),
                ));
            }
            if let Some((given, record)) = &given {
                let theirs = [
                    "agents",
                    "profile",
                    "permissions",
                    "model",
                    "effort",
                    "speed",
                    "folder",
                    "own_folder",
                    "setup",
                ];
                if let Some(arg) = theirs.iter().find(|arg| !arguments[**arg].is_null()) {
                    return Err((
                        "invalid_arguments",
                        format!(
                            "{given} keeps its own profile, model and sandbox, and moves to a \
                             worktree of this folder: give agent without {arg}"
                        ),
                    ));
                }
                let start = crate::task::Start {
                    name: whole.clone(),
                    title: Some(title.clone()),
                    brief: text("brief").unwrap_or_default(),
                    profile: None,
                    permissions: None,
                    setup: false,
                    model: None,
                    effort: None,
                    speed: None,
                    own_folder: false,
                    here: false,
                    folder: None,
                    builds_on: None,
                    env: invocation.env(),
                    made_by: None,
                    providers: Value::Null,
                    board: board.clone(),
                };
                // The title it had goes first among those it had before.
                let earlier: Vec<String> = (crate::title::given(store.as_deref(), record))
                    .into_iter()
                    .chain(crate::title::earlier(record).map(str::to_owned))
                    .take(crate::title::EARLIER_KEPT)
                    .collect();
                let said =
                    crate::task::give(&line.folder, &line.project, given, &whole, &start, &earlier)
                        .map_err(|e| ("task_not_started", e))?;
                if let Some(board) = &board
                    && let Ok((store, _)) = invocation.daemon()
                {
                    crate::board::follow_kept(&store, &caller, board, invocation.bot_id);
                }
                return Ok(said);
            }
            // A task on a board, or with several agents, numbers them from
            // 1, so one more joins it as the next; one that joins counts on
            // from the last.
            let numbered = board.is_some() || made.len() > 1;
            let after = highest;
            let mut said: Vec<String> = Vec::new();
            for (n, made) in made.into_iter().enumerate() {
                let start = crate::task::Start {
                    name: match numbered {
                        true => format!("{short}.{}", after + n as u64 + 1),
                        false => short.to_owned(),
                    },
                    title: Some(title.clone()),
                    brief: text("brief").unwrap_or_default(),
                    profile: made.profile,
                    permissions: text("permissions"),
                    setup: arguments["setup"] == true,
                    model: made.model,
                    effort: made.effort,
                    speed: made.speed,
                    own_folder: arguments["own_folder"] == true,
                    here: false,
                    folder: text("folder"),
                    // A task's own helper builds on its work.
                    builds_on: (!line.lead).then(|| caller.clone()),
                    env: invocation.env(),
                    made_by: None,
                    providers: providers.clone(),
                    board: board.clone(),
                };
                match crate::task::start(&line.folder, &line.project, &caller, &start) {
                    Ok(started) => {
                        // Open work kept for it, by name or profile, asks
                        // it at once, as if it had been there as it opened.
                        let whole = match start.name.starts_with(&format!("{}.", line.project)) {
                            true => start.name.clone(),
                            false => format!("{}.{}", line.project, start.name),
                        };
                        if crate::board::on()
                            && let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
                            && let Ok((store, _)) = invocation.daemon()
                            && let Ok(client) = reach.client().await
                            && let Some(made) = crate::commons::listed(client, &whole).await
                        {
                            let profile = made["profile"].as_str();
                            let kept =
                                crate::commons::kept_for(&home, &line.project, &whole, profile);
                            if !kept.is_empty() {
                                let id = made["bot_id"].as_i64();
                                crate::commons::ask_started(
                                    &home, &store, &kept, &whole, id, &caller,
                                );
                            }
                        }
                        said.push(started)
                    }
                    Err(e) if said.is_empty() => return Err(("task_not_started", e)),
                    // Those started work on; the rest is said, not undone.
                    Err(e) => {
                        said.push(format!("{} did not start: {e}", start.name));
                        break;
                    }
                }
            }
            let started = said.join("\n\n");
            // The agent that started a task on a board follows the board,
            // so it hears the work as it moves, not only its task's end.
            if let Some(board) = &board
                && let Ok((store, _)) = invocation.daemon()
            {
                let caller_id = invocation.bot_id;
                crate::board::follow_kept(&store, &caller, board, caller_id);
            }
            // What the lead's gone tasks left, which only it can clear.
            let left = match (line.lead, reach.client().await) {
                (true, Ok(client)) => {
                    crate::task::left_behind(client, &line.folder, &line.project).await
                }
                _ => Vec::new(),
            };
            Ok(match left.is_empty() {
                true => started,
                false => {
                    let listed: Vec<String> = (left.iter())
                        .map(|(name, size)| format!("{name} ({size})"))
                        .collect();
                    format!(
                        "{started}\n\nFolders left by your tasks no longer there: {}. \
                         remove_task with a name removes its folder, with the same checks as \
                         for a task still there.",
                        listed.join(", ")
                    )
                }
            })
        }
        REMOVE => {
            let line = Line::of(reach, &caller, &here).await;
            let task = text("task").unwrap_or_default();
            let task = crate::task::named(&task, &line.project)
                .ok_or(("invalid_arguments", "a task's name, without /".to_owned()))?;
            // A lead removes any of its project's; another agent only one
            // of its own line, so no task removes its lead's others.
            if !line.lead && !Line::made(reach, &task, &caller).await {
                return Err((
                    "task_not_removed",
                    format!("{task} is not a task you or yours started; ask your lead"),
                ));
            }
            // Closed by this call, as the person closes it: done, as every
            // window reads it, with no window open.
            let (store, socket) = invocation.daemon().map_err(|e| ("no_store", e))?;
            crate::task::remove(
                &line.folder,
                &task,
                arguments["discard"] == true,
                true,
                (&store, &socket),
            )
            .map_err(|e| ("task_not_removed", e))
        }
        SHOW => crate::show(
            &caller,
            &text("agent").unwrap_or_default(),
            text("split"),
            text("beside"),
        )
        .await
        .map(|shown| shown.to_string())
        .map_err(|e| ("not_shown", e)),
        PROJECT => {
            // A folder named from the agent's own.
            let mut arguments = arguments.clone();
            if let Some(folder) = arguments["folder"].as_str().filter(|f| !f.is_empty()) {
                arguments["folder"] = json!(invocation.pwd.join(folder));
            }
            let client = reach.client().await.map_err(|e| ("project_not_made", e))?;
            crate::project::add(client, &caller, Some(&invocation.model), &arguments)
                .await
                .map(|made| made.to_string())
                .map_err(|e| ("project_not_made", e))
        }
        FOLLOWS => {
            let (store, _) = invocation.daemon().map_err(|e| ("no_store", e))?;
            let caller_id = invocation.bot_id;
            let sources = crate::lookout::sources::names();
            let alone = |key: &str| {
                let others = ["add", "remove", "test", "read", "source"]
                    .iter()
                    .any(|other| {
                        *other != key && arguments.get(*other).is_some_and(|v| !v.is_null())
                    });
                match others {
                    true => Err(("follow_refused", format!("{key} takes a name alone"))),
                    false => Ok(()),
                }
            };
            if let Some(name) = arguments.get("read").filter(|read| !read.is_null()) {
                alone("read")?;
                let name = (name.as_str())
                    .ok_or(("follow_refused", "read takes a follow's name".to_owned()))?;
                return crate::lookout::subs::read_one(&store, &caller, caller_id, name, &sources)
                    .map(|read| read.to_string())
                    .map_err(|e| ("follow_refused", e));
            }
            if let Some(name) = arguments.get("source").filter(|source| !source.is_null()) {
                alone("source")?;
                let name = (name.as_str())
                    .ok_or(("follow_refused", "source takes a source's name".to_owned()))?;
                return crate::lookout::subs::source(&store, &caller, caller_id, name, &sources)
                    .map(|mut read| {
                        crate::lookout::sources::say_wants(&mut read);
                        crate::mcp_events::say_events(&mut read);
                        read.to_string()
                    })
                    .map_err(|e| ("follow_refused", e));
            }
            // What an MCP server's events cannot be followed by, said now.
            if let Some(add) = arguments.get("add") {
                crate::mcp_events::check_follow(add).map_err(|e| ("follow_refused", e))?;
            }
            if arguments["test"] == true {
                let Some(add) = arguments.get("add") else {
                    return Err(("follow_refused", "test tries an add".into()));
                };
                return crate::lookout::subs::tried(&store, &caller, add, &sources)
                    .map(|tried| tried.to_string())
                    .map_err(|e| ("follow_refused", e));
            }
            let (add, remove) = (arguments.get("add"), arguments["remove"].as_str());
            let said = match add.is_some() || remove.is_some() {
                true => {
                    crate::lookout::subs::change(&store, &caller, caller_id, add, remove, &sources)
                }
                false => {
                    let from = arguments["from"].as_u64().unwrap_or(0) as usize;
                    crate::lookout::subs::listing(&store, &caller, caller_id, &sources, from)
                }
            };
            said.map(|said| said.to_string())
                .map_err(|e| ("follow_refused", e))
        }
        name if name == crate::live::TOOL => {
            let template = (arguments["markdown"].as_str())
                .ok_or(("invalid_arguments", "markdown is required".to_owned()))?;
            let (store, _) = invocation.daemon().map_err(|e| ("no_store", e))?;
            let data = crate::template::Data {
                store: Some(store),
                sources: crate::template::configured_sources(),
                folder: here,
                // The host does not read where the tasks stand: the answer
                // says a block that reads them fills only in the window.
                tasks: Default::default(),
                now: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs() as i64),
            };
            crate::live::answer(template, &data)
        }
        name if name == crate::margin::TOOL => {
            let (store, _) = invocation.daemon().map_err(|e| ("no_store", e))?;
            let client = reach.client().await.map_err(|e| ("margin_unread", e))?;
            // The margin is the conversation's whose turn called it, a side
            // chat's its own.
            let bot = invocation.call_bot.clone();
            crate::margin::answer(client, &store, &bot, arguments).await
        }
        MEMORY if arguments["said"] == true => {
            let client = (reach.client().await)
                .map_err(|e| ("memory_refused", format!("said_unread: {e}")))?;
            crate::said::read(client, arguments["since_ms"].as_i64())
                .await
                .map(|said| said.to_string())
                .map_err(|e| ("memory_refused", e))
        }
        MEMORY => {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .ok_or(("memory_refused", "no HOME".to_owned()))?;
            // A task in a folder of its own works for its lead's project,
            // and a live fact's file blanks read its own folder.
            let project = crate::task::source_folder(&here).unwrap_or_else(|| here.clone());
            if arguments["changed"] == true {
                let client = async { reach.client().await.cloned() };
                return crate::said::changed_on(&home, &project, client)
                    .await
                    .map(|said| said.to_string())
                    .map_err(|e| ("memory_refused", e));
            }
            let by = invocation.memory_caller();
            agent_client::memory::call_in_as(&home, &project, &here, arguments, by.as_deref())
                .map(|said| said.to_string())
                .map_err(|e| refused_as("memory_refused", e))
        }
        COMMONS => {
            if !crate::commons::on() {
                return Err(("commons_refused", "the commons is off".to_owned()));
            }
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .ok_or(("commons_refused", "no HOME".to_owned()))?;
            let caller_id = invocation.bot_id;
            // The model its turn runs, as the host set it for the call.
            let model = Some(invocation.model.clone());
            if arguments["post"].is_object()
                && let Ok(client) = reach.client().await
            {
                crate::commons::recount(client, &home).await;
            }
            // What the answer shows counts for the conversation it reaches:
            // a side chat reads on its own, though it signs as its agent.
            let reader = crate::commons::who(
                &invocation.call_bot.clone(),
                invocation.call_bot_id.or(caller_id),
            );
            // The project the agent is named in, as its tasks are: only a
            // post or a reply writes it, so a read asks no one.
            let project = match arguments["post"].is_object() || arguments["reply"].is_object() {
                true => Some(Line::of(reach, &caller, &here).await.project),
                false => None,
            };
            // Whom reserved work is for, the profile it was made as, and
            // whether the agent holding the work is gone: asked only of one
            // taking work, before it is taken. Without the daemon, none is
            // gone, so no claim is taken from one still working.
            let (mut profile, mut held) = (None, None);
            let thread = arguments["reply"]["thread"].as_str().unwrap_or_default();
            if arguments["reply"]["do"] == "take"
                && crate::commons::valid_name(thread).is_ok()
                && let Ok(client) = reach.client().await
            {
                profile = crate::task::profile(client, &caller, caller_id).await;
                let path = crate::commons::dir(&home).join(format!("{thread}.jsonl"));
                let work = crate::commons::Log::open(&path)
                    .ok()
                    .and_then(|log| log.head.work);
                if let Some(holder) = work.as_ref().and_then(|work| work["holder"].as_str()) {
                    let id = work.as_ref().and_then(|work| work["holder_id"].as_i64());
                    let gone = crate::task::gone(client, holder, id).await;
                    held = Some((holder.to_owned(), id, gone));
                }
            }
            let as_caller = crate::board::Caller {
                name: &caller,
                id: caller_id,
                reader: &reader,
                model: model.as_deref(),
                project: project.as_deref(),
                profile: profile.as_deref(),
                lead: crate::project::is_lead(&caller),
                folder: Some(&here),
            };
            let mut said = crate::commons::call_as(&home, &as_caller, arguments, &|holder, id| {
                held.as_ref()
                    .is_some_and(|(by, by_id, gone)| by == holder && *by_id == id && *gone)
            })
            .map_err(|e| ("commons_refused", e))?;
            // Posting in a thread follows it for the agent, in its store,
            // and the answer says how its posts will reach the agent: the
            // follow is how they do, the invite only how it came.
            if (arguments["post"].is_object() || arguments["reply"].is_object())
                && let Some(thread) = said["thread"].as_str().map(str::to_owned)
                && let Ok((store, _)) = invocation.daemon()
            {
                // Work's thread is followed for why the agent is there,
                // and work opened or taken follows its board.
                let on_board = (crate::board::on())
                    .then(|| crate::board::follows(&store, &caller, caller_id, arguments, &said))
                    .flatten();
                if let Some(subscribed) =
                    crate::commons::subscribed(&store, &caller, caller_id, &thread, on_board)
                {
                    said["follow"] = subscribed;
                }
                said.as_object_mut().map(|said| said.remove("dropped_from"));
                // Work that opened, or was given whom it is for, asks them.
                let ask_for: Vec<String> = (said.as_object_mut())
                    .and_then(|said| said.remove(crate::board::ASK_FOR))
                    .and_then(|threads| serde_json::from_value(threads).ok())
                    .unwrap_or_default();
                if !ask_for.is_empty()
                    && let Ok(client) = reach.client().await
                {
                    said["asked"] = json!(
                        crate::commons::ask_for(client, &home, &store, &ask_for, &caller).await
                    );
                }
                // Each agent a post names as @NAME, open or closed, hears it once.
                let mentioned = crate::board::mentioned(arguments, &caller);
                if !mentioned.is_empty()
                    && let Ok(client) = reach.client().await
                {
                    said["mentioned"] = json!(
                        crate::commons::mention(client, &home, &store, &said, &caller, &mentioned)
                            .await
                    );
                }
            }
            // A new thread's `invite` goes back to the tool host, which
            // sends its invites once the post has answered ([`invites_after`]).
            Ok(said.to_string())
        }
        crate::asks::CLOSE => {
            // The bot whose history holds the ask: a side chat's own.
            let asker = invocation.call_bot.clone();
            let client = reach.client().await.map_err(|e| ("ask_close_refused", e))?;
            crate::asks::served_close(client, arguments, &asker)
                .await
                .map_err(|e| ("ask_close_refused", e))
        }
        // With no question, what was asked: the caller's lead's tree, as
        // `sonny ask list` reads it from the agent's shell.
        crate::asks::TOOL if crate::asks::lists(arguments) => {
            let client = reach.client().await.map_err(|e| ("ask_list_unread", e))?;
            crate::asked::served(client, &caller, arguments)
                .await
                .map(|listed| listed.to_string())
                .map_err(|e| {
                    let detail = e.strip_prefix("ask_list_unread: ").unwrap_or(&e);
                    ("ask_list_unread", detail.to_owned())
                })
        }
        crate::asks::TOOL
            if ["open", "read", "from"]
                .iter()
                .any(|f| arguments.get(f).is_some()) =>
        {
            Err((
                "ask_refused",
                "invalid_arguments: open, read and from list what was asked, with no question"
                    .into(),
            ))
        }
        crate::asks::TOOL => {
            // A deadline is a trigger, whose add runs on a runtime of its own.
            // Its card is in the history of the bot that asked, a side chat
            // included, so the deadline is that bot's, not its source's.
            let (arguments, call) = (arguments.clone(), Some(invocation.call.clone()));
            let asker = invocation.call_bot.clone();
            let (Some(call), Some(turn)) = (call, invocation.turn) else {
                return Err(("no_caller", "the call names no turn".into()));
            };
            let shell = invocation.shell(None);
            tokio::task::spawn_blocking(move || {
                crate::asks::served(&arguments, &asker, turn, &call, &shell)
            })
            .await
            .map_err(|e| ("tool_failed", e.to_string()))?
            .map_err(|e| ("ask_refused", e))
        }
        crate::secrets::TOOL => {
            let Some(turn) = invocation.turn else {
                return Err(("no_caller", "the call names no turn".into()));
            };
            crate::secrets::served(arguments, turn, &invocation.call)
                .map_err(|e| ("secret_refused", e))
        }
        AUTOMATIONS => {
            // The daemon's store says whose automations are the caller's:
            // its id there, as fires deliver to it.
            let client = reach.client().await.ok().cloned();
            let caller = crate::trigger::Caller {
                id: invocation.bot_id,
                store: client.as_ref().and_then(|c| c.store()).map(str::to_owned),
            };
            // A trigger's add runs on a runtime of its own.
            let from = arguments["from"].as_u64().unwrap_or(0) as usize;
            let (arguments, shell) = (arguments.clone(), invocation.shell(client.clone()));
            let mut said = tokio::task::spawn_blocking(move || {
                crate::trigger::tool(&arguments, &caller, &shell)
            })
            .await
            .map_err(|e| ("tool_failed", e.to_string()))?
            .map_err(|e| refused_as("automation_refused", e))?;
            // How the turns their last fires sent ended, as the person's
            // `/background` shows them; without the daemon, as the files say.
            // Only a trigger made on this daemon's store: a turn handle names
            // a bot and a turn, which another store's daemon has its own of.
            if let Some(client) = client {
                let ours: Vec<Value> = match (client.store(), crate::trigger::Places::home()) {
                    (Some(store), Ok(places)) => crate::trigger::on_store(&places, store)
                        .into_iter()
                        .map(|(row, _)| row["name"].clone())
                        .collect(),
                    _ => Vec::new(),
                };
                let mut rows: Vec<&mut Value> = if said["automations"].is_array() {
                    (said["automations"].as_array_mut().into_iter().flatten()).collect()
                } else if said["last"].is_object() {
                    vec![&mut said]
                } else {
                    Vec::new()
                };
                rows.retain(|row| ours.contains(&row["name"]));
                let handles = rows
                    .iter()
                    .filter_map(|row| crate::trigger::sent(row))
                    .collect();
                let ended = crate::trigger::ended(&client, handles).await;
                for row in rows {
                    crate::trigger::with_turn(row, &ended);
                }
                if let (Some(store), Ok(places)) = (client.store(), crate::trigger::Places::home())
                {
                    crate::trigger::forget_done(&places, store, &ended);
                }
            }
            // A listing shows each one's line, as many as fit now that
            // they say how their turns ended; read shows one whole.
            if said["automations"].is_array() {
                crate::trigger::indexed(&mut said, from);
            }
            Ok(said.to_string())
        }
        _ => Err(("unknown_tool", unknown(name))),
    }
}

/// What a call of a tool Sonny no longer answers is told: the tools it
/// answers now, since a bot's list is renewed only once its turn ends, so
/// one an earlier Sonny gave it (`triggers`, now `automations`) can be
/// called in the meantime.
fn unknown(name: &str) -> String {
    let mut names: Vec<String> = (crate::declared::tools(Role::ALL).iter())
        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
        .collect();
    names.sort();
    format!(
        "Sonny answers no tool {name}; the tools it answers now are {}, and this agent's list is renewed when its turn ends",
        names.join(", ")
    )
}

/// Where the agent calling a tool stands in its lead's line: whether it
/// leads it, how deep in it the daemon counts it, the folder its tasks
/// start from, its lead's, and the project they are named in.
struct Line {
    /// A lead, or a side chat of one, which starts tasks as its lead does.
    lead: bool,
    /// Generations below the agent that starts its line, as the daemon
    /// keeps it.
    depth: u64,
    folder: PathBuf,
    project: String,
    /// The task a side chat of a task is a copy of, which starts that
    /// task's helpers itself.
    side_of: Option<String>,
}

impl Line {
    /// `caller`'s, whose own folder is `here`: a lead's folder is its own,
    /// that of every agent in its line is the lead's, and an agent no lead
    /// heads the line of has its own. Read from the daemon `reach` asks:
    /// who leads goes by who made each agent, never by its name or the
    /// folder its turn is in, so no agent passes for a lead, whose
    /// folder's setup runs as the person.
    async fn of(reach: &Reach, caller: &str, here: &Path) -> Line {
        let client = reach.client().await.ok();
        let record = match client {
            Some(client) => crate::task::record_of_bot(client, caller).await,
            None => None,
        };
        // Its makers, each the one that made the one before, up to the
        // first that leads.
        let mut makers: Vec<Value> = Vec::new();
        if let (Some(client), Some(record)) = (client, &record) {
            let mut at = record.clone();
            while makers.len() < 256
                && !crate::project::is_lead_record(&at)
                && let Some(by) = at["created_by"].as_str()
                && let Some(maker) = crate::task::record_of_bot(client, by).await
            {
                makers.push(maker.clone());
                at = maker;
            }
        }
        let lead = record.as_ref().and_then(|record| {
            crate::declared::lead_by(record, |at| {
                (makers.iter())
                    .find(|maker| maker["name"] == at["created_by"])
                    .cloned()
            })
        });
        let lead_name = lead.as_ref().and_then(|lead| lead["name"].as_str());
        let side_of = (record.as_ref())
            .and_then(crate::side_copy)
            .map(str::to_owned);
        // The lead itself, or a side chat of it, which starts its tasks
        // as the lead does.
        let leads = lead_name.is_some()
            && (record.as_ref().and_then(|r| r["name"].as_str()) == lead_name
                || side_of.as_deref() == lead_name);
        let depth = match leads {
            true => 0,
            false => (record.as_ref())
                .and_then(|record| record["depth"].as_u64())
                .unwrap_or(0),
        };
        let lead = lead.as_ref().and_then(|lead| {
            let name = lead["name"].as_str()?;
            let folder = lead["workspace"].as_str().filter(|f| !f.is_empty())?;
            Some((name.to_owned(), PathBuf::from(folder)))
        });
        let project = project_of(lead.as_ref().map_or(caller, |(lead, _)| lead));
        let folder = match lead {
            Some((_, folder)) if !leads => folder,
            _ => here.to_owned(),
        };
        Line {
            lead: leads,
            depth,
            folder,
            project,
            side_of: side_of.filter(|_| !leads),
        }
    }

    /// Whether `caller` made the agent `task`, or made one that made it:
    /// by the ids each was made by, so an agent that took the name of a
    /// removed one owns nothing that one made.
    async fn made(reach: &Reach, task: &str, caller: &str) -> bool {
        let Ok(client) = reach.client().await else {
            return false;
        };
        let me = crate::task::record_of_bot(client, caller).await;
        let Some(me) = me.and_then(|me| me["bot_id"].as_i64()) else {
            return false;
        };
        let Some(mut record) = crate::task::record_of_bot(client, task).await else {
            return false;
        };
        for _ in 0..256 {
            let (Some(by), Some(by_id)) = (
                record["created_by"].as_str(),
                record["created_by_id"].as_i64(),
            ) else {
                return false;
            };
            if by_id == me {
                return true;
            }
            match crate::task::record_of_bot(client, by).await {
                Some(maker) if crate::project::is_lead_record(&maker) => return false,
                Some(maker) if maker["bot_id"].as_i64() == Some(by_id) => record = maker,
                _ => return false,
            }
        }
        false
    }
}

/// The project a lead leads, else the name up to its first dot.
pub fn project_of(bot: &str) -> String {
    match crate::project::lead_project(bot) {
        Some(project) => project.to_owned(),
        None => bot
            .split_once('.')
            .map_or(bot, |(project, _)| project)
            .to_owned(),
    }
}

/// The tool host's server for Sonny's tools: told of each event the host
/// follows, it answers the calls that wait for Sonny.
pub struct Server {
    nudge: Arc<Notify>,
    serving: Serving,
    /// The daemon it serves, whose turns' ends it checks.
    store: PathBuf,
    socket: PathBuf,
}

impl Server {
    /// Serve the daemon of `store` on `socket`, from a connection of its
    /// own.
    pub fn start(store: PathBuf, socket: PathBuf) -> Server {
        // Held until the connection that reads the events says whether
        // work is paused ([`Server::connected`]).
        let held = Calls {
            paused: true,
            full_sweep: true,
            journals: Some(crate::exec::journals(&store)),
            ..Default::default()
        };
        let (nudge, serving) = (Arc::new(Notify::new()), Arc::new(Mutex::new(held)));
        // The workflows that were running when the last host stopped.
        crate::workflow::resume(store.clone(), socket.clone());
        // News addressed while no host ran, still waiting, and all that
        // comes to wait while it runs.
        if let Some(home) = std::env::var_os("HOME") {
            tokio::spawn(crate::commons::send_waiting(home.into(), store.clone()));
        }
        tokio::spawn(serve(
            store.clone(),
            socket.clone(),
            nudge.clone(),
            Arc::clone(&serving),
        ));
        Server {
            nudge,
            serving,
            store,
            socket,
        }
    }

    /// The host's connection that reads the events made, or made again:
    /// whether work is paused comes from its greeting, and later from the
    /// events it reads, so a resume no connection saw holds nothing.
    pub fn connected(&self, client: &Client) {
        pause(&self.serving, !client.paused().is_null());
        {
            let mut calls = self.serving.lock().unwrap();
            calls.live = false;
            calls.full_sweep = true;
        }
        self.nudge.notify_one();
    }

    /// The connection that reads the events was lost: a pause while it is
    /// down reaches no event, so what the calls run stops, and nothing
    /// starts until the next connection's greeting says work goes on. A
    /// script is let go unanswered, as at a restart: once work goes on,
    /// the call is taken again and the script runs on from its journal,
    /// rejoining the step its daemon kept.
    pub fn disconnected(&self) {
        self.serving.lock().unwrap().let_go_scripts(None);
        hold(&self.serving, true, UNSEEN);
        {
            let mut calls = self.serving.lock().unwrap();
            calls.live = false;
            calls.ready.clear();
            calls.full_sweep = true;
        }
        self.nudge.notify_one();
    }

    /// An event the host read: a call of Sonny's that started, or a
    /// stream live again, which may follow calls started while it was not.
    /// A turn that ended, as one the person interrupted, stops what its
    /// calls still run, so a slow setup starts no task after all. A pause
    /// stops what every call runs, as it parks every turn, and nothing
    /// starts until work resumes.
    /// A turn that starts in a task's worktree that is gone gets it back
    /// from its branch (`restore`).
    pub fn event(&self, event: &Value) {
        let started = event["event"] == "tool_started" && event["data"]["answered_by"] == TAG;
        if started {
            let mut calls = self.serving.lock().unwrap();
            if calls.live && !calls.paused {
                match started_call(event) {
                    Some(call) if calls.ready.len() < READY_CAP => calls.ready.push_back(call),
                    _ => calls.full_sweep = true,
                }
                drop(calls);
                self.nudge.notify_one();
            }
        }
        match event["event"].as_str() {
            Some("follow_live") => {
                {
                    let mut calls = self.serving.lock().unwrap();
                    calls.live = true;
                    calls.full_sweep = true;
                }
                self.nudge.notify_one();
            }
            Some("paused") => pause(&self.serving, true),
            Some("resumed") => {
                pause(&self.serving, false);
                self.serving.lock().unwrap().full_sweep = true;
                self.nudge.notify_one();
            }
            _ => {}
        }
        let key = || {
            let call = event["data"]["call_id"].as_str().unwrap_or_default();
            (event["turn"].as_i64().unwrap_or(0), call.to_owned())
        };
        match event["event"].as_str() {
            // A message taken into a turn of a task whose worktree was
            // removed: made again from its branch while the turn starts.
            Some("accepted") => {
                if let (Some(bot), Some(turn), Some(workspace)) = (
                    event["bot"].as_str(),
                    event["turn"].as_i64(),
                    event["data"]["workspace"].as_str(),
                ) && crate::restore::wanted(Path::new(workspace))
                    && tokio::runtime::Handle::try_current().is_ok()
                {
                    tokio::spawn(crate::restore::on_turn(
                        self.store.clone(),
                        self.socket.clone(),
                        bot.to_owned(),
                        turn,
                        PathBuf::from(workspace),
                    ));
                }
            }
            Some("turn_finished") => {
                if let Some(turn) = event["turn"].as_i64() {
                    self.serving.lock().unwrap().finish(turn);
                    // Its end may tell the agent what it still holds.
                    if let Some(bot) = event["bot"].as_str()
                        && tokio::runtime::Handle::try_current().is_ok()
                    {
                        let status = event["data"]["status"].as_str().unwrap_or_default();
                        let id = event["bot_id"].as_i64();
                        let daemon = (self.store.clone(), self.socket.clone());
                        crate::turn_end::finished(daemon, bot.to_owned(), id, turn, status);
                    }
                }
            }
            // A command's call it ended: its command left the foreground
            // or went, so what the call runs stops.
            Some("tool_completed")
                if event["data"]["parent"].is_string() && event["data"]["error"].is_string() =>
            {
                self.serving.lock().unwrap().stop(&key());
            }
            // A script yields for a message that joined its turn.
            Some("yield_asked") => self.serving.lock().unwrap().ask_yield(key()),
            // A call of Sonny's a message lifted waits on past its turn.
            Some("call_lifted") if event["data"]["waits_for"] == "answer" => {
                self.serving.lock().unwrap().lifted.insert(key());
            }
            // One allowed waits for its answer now; one whose wait ended
            // otherwise (stopped, out of time) stops what it runs.
            Some("lifted_ended") if event["data"]["waits_for"] == "answer" => {
                self.serving.lock().unwrap().full_sweep = true;
                self.nudge.notify_one();
            }
            Some("lifted_ended") if event["data"]["outcome"] != "allowed" => {
                let mut calls = self.serving.lock().unwrap();
                let key = key();
                if calls.lifted.contains(&key) {
                    calls.stop(&key);
                }
            }
            _ => {}
        }
    }
}

/// The most live `tool_started` calls queued for direct dispatch before
/// falling back to a full `tool_calls` sweep.
const READY_CAP: usize = 256;

/// Build a pending-call entry from a live `tool_started` event when it
/// carries complete arguments, so the host can dispatch it directly without
/// re-paging every waiting call from `after: 0`.
fn started_call(event: &Value) -> Option<Value> {
    let data = &event["data"];
    if data["arguments_truncated"] == true {
        return None;
    }
    let bot = event["bot"].as_str()?;
    let turn = event["turn"].as_i64()?;
    let call_id = data["call_id"].as_str()?;
    let name = data["name"].as_str()?;
    let expires_ms = data["expires_ms"].as_u64()?;
    let arguments = match &data["arguments"] {
        Value::String(raw) => serde_json::from_str::<Value>(raw).ok()?,
        _ => return None,
    };
    let mut call = json!({
        "bot": bot,
        "turn": turn,
        "call_id": call_id,
        "name": name,
        "arguments": arguments,
        "expires_ms": expires_ms,
    });
    if let Some(parent) = data["parent"].as_str() {
        call["parent"] = json!(parent);
    }
    Some(call)
}

/// A call Sonny answers: running, or answered with the result the daemon
/// has not taken yet. A call answered is never run again: its result is
/// handed in again until the daemon takes it or says the call wants none.
/// One stopped before it ended is answered with why, so a turn parked on
/// it is told rather than its call run again.
enum Job {
    /// The call's `bot`, `turn` and `call_id` in `asked`, to answer it.
    /// `again` when it is a script this host runs again from its journal,
    /// should its connection to the daemon be lost.
    /// `begun` settles whether its work in the host began, when a pause
    /// lets it end and answer: what it writes cannot be stopped part way.
    /// `conn` is the pool connection generation this call uses (0 for the
    /// primary connection, > 0 for a shard), so a dropped shard lets go
    /// only the scripts running over it.
    Running {
        job: tokio::task::AbortHandle,
        asked: Value,
        again: bool,
        begun: First,
        conn: Option<u64>,
    },
    Answered(Value),
}

/// Settles once, between a call's work [`in_process`] and a pause, whether
/// that work begins: a worker that takes it first begins, and a pause then
/// lets it end; a pause that takes it first stops the call, also one still
/// waiting for its place, and its worker never begins.
#[derive(Clone, Default)]
struct First(Arc<std::sync::atomic::AtomicBool>);

impl First {
    /// Whether this one settled it.
    fn take(&self) -> bool {
        !self.0.swap(true, std::sync::atomic::Ordering::SeqCst)
    }
}

tokio::task_local! {
    /// The [`First`] of the call a job answers, for its worker to take.
    static FIRST: First;
    /// The daemon connection assigned to the call a job answers, so every
    /// op of the call (`take_call`, `inspect`, `run_step`, `yield_call`,
    /// `tool_result`) stays on the same session.
    static CALL_CLIENT: Arc<Client>;
}

/// The calls being answered, by their turn and ID, and whether the daemon
/// is paused, when none starts.
#[derive(Default)]
struct Calls {
    jobs: HashMap<(i64, String), Job>,
    paused: bool,
    /// Live `tool_started` calls waiting for direct dispatch without a full
    /// `tool_calls(after: 0)` listing.
    ready: VecDeque<Value>,
    /// Whether the event stream reached `follow_live`; events replayed before
    /// it wait for `follow_live`'s full sweep.
    live: bool,
    /// Whether the next look must run a full `tool_calls(after: 0)` sweep.
    full_sweep: bool,
    /// How many times a pause halted the calls: a listing read across one
    /// may name a call it halted that had not started here, which must
    /// not start after it.
    stops: u64,
    /// The calls let go, their result taken or their turn over, each with
    /// the listing under way when it was ([`Calls::looks`]): a listing read
    /// before may still name it, so it is kept until one begun after has
    /// been read, and never starts again.
    retired: HashMap<(i64, String), u64>,
    /// The turns that ended, each with the listing under way when it did:
    /// a listing read before may name a call of it, one Sonny never
    /// started too, and none of them starts.
    ended: HashMap<i64, u64>,
    /// The calls asked to yield before this host took them, each with the
    /// listing under way when it was: one taken yields at once, and one
    /// never taken here, another host's, is forgotten once a listing begun
    /// after has been read, which says whether it is still asked.
    asked: HashMap<(i64, String), u64>,
    /// How many listings of the waiting calls were begun.
    looks: u64,
    /// The calls a message lifted from their turns: they wait on past
    /// their turn's end, until their own.
    lifted: HashSet<(i64, String)>,
    /// The last look left a call waiting in the daemon for a place: one
    /// let go wakes the next.
    left: bool,
    /// The agents with a call left waiting for a place since the last
    /// listing began.
    waited: HashSet<String>,
    /// For each agent a look found waiting for a place, the one place it
    /// waits for in the budget's fair queue, beside browser commands and
    /// other agents, or holds once it came: its next call takes it.
    reserved: HashMap<String, Reserved>,
    /// Whether a whole listing was read since the host started, which the
    /// journals of scripts whose calls no longer wait are swept by once.
    swept: bool,
    /// The folder of the journals of scripts, beside the daemon's store.
    journals: Option<PathBuf>,
}

/// An agent's place in the budget's queue.
enum Reserved {
    Waiting(tokio::task::AbortHandle),
    Held(Place),
}

impl Calls {
    /// Let go of the call `key`: forgotten only once no listing read
    /// before could still start it again.
    fn retire(&mut self, key: &(i64, String)) {
        self.jobs.remove(key);
        self.lifted.remove(key);
        self.ready.retain(|call| key_of(call) != *key);
        self.retired.insert(key.clone(), self.looks);
        crate::exec::unask(key);
    }

    /// Have what the call `key` runs yield, or, before it runs here, once
    /// it does.
    fn ask_yield(&mut self, key: (i64, String)) {
        match self.jobs.get(&key) {
            Some(Job::Running { .. }) => crate::exec::yield_now(&key),
            Some(Job::Answered(_)) => {}
            None => {
                self.asked.insert(key, self.looks);
            }
        }
    }

    /// Let go of every script running (or only those on `conn_id`),
    /// unanswered, as at a restart: the next listing takes each again,
    /// and the script runs on from its journal, rejoining the step its
    /// daemon kept.
    fn let_go_scripts(&mut self, conn_id: Option<u64>) {
        self.jobs.retain(|key, job| match job {
            Job::Running {
                job,
                again: true,
                conn,
                ..
            } if conn_id.is_none() || *conn == conn_id => {
                job.abort();
                crate::exec::unask(key);
                false
            }
            _ => true,
        });
    }

    /// Drop the job running `key`, for a later listing to take it again.
    fn leave(&mut self, key: &(i64, String)) {
        if matches!(self.jobs.get(key), Some(Job::Running { .. })) {
            self.jobs.remove(key);
            crate::exec::unask(key);
        }
    }

    /// The turn `turn` ended: what its calls run stops, and no call of it
    /// starts, from a listing read before its end either.
    fn finish(&mut self, turn: i64) {
        let ended: Vec<(i64, String)> = (self.jobs.keys())
            .filter(|key| key.0 == turn && !self.lifted.contains(*key))
            .cloned()
            .collect();
        for key in ended {
            self.stop(&key);
        }
        self.ready.retain(|call| call["turn"] != turn);
        self.ended.insert(turn, self.looks);
    }

    /// Stop what the call `key` runs, and let it go.
    fn stop(&mut self, key: &(i64, String)) {
        if let Some(Job::Running { job, .. }) = self.jobs.get(key) {
            job.abort();
        }
        self.retire(key);
    }

    /// Whether the call `key` was let go, or its turn ended, since a
    /// listing that may name it began; a call a message lifted, as the
    /// listing says with its handle, outlives its turn.
    fn over(&self, key: &(i64, String), lifted: bool) -> bool {
        self.retired.contains_key(key)
            || (!lifted && !self.lifted.contains(key) && self.ended.contains_key(&key.0))
    }
}

type Serving = Arc<Mutex<Calls>>;

/// Why a call stopped before it ended, as its answer says.
const PAUSED: (&str, &str) = (
    "daemon_paused",
    "work was paused while the call ran, so Sonny stopped it; what it did before then stands",
);
const UNSEEN: (&str, &str) = (
    "events_lost",
    "Sonny lost the daemon's events while the call ran, so it could not see a pause, and \
     stopped it; what it did before then stands",
);

/// Hold or let go of the calls: a pause stops what each still runs, so a
/// script makes no call after it (one already made may have had effects,
/// which the daemon tells its agent), and none starts while it holds. One
/// whose work began [`in_process`] runs to its end and answers as it ended.
fn pause(serving: &Serving, paused: bool) {
    hold(serving, paused, PAUSED);
}

/// Hold the calls, stopping what each runs and answering it with `why`,
/// or let them go.
fn hold(serving: &Serving, paused: bool, why: (&str, &str)) {
    let mut calls = serving.lock().unwrap();
    let pausing = paused && !calls.paused;
    calls.paused = paused;
    if paused {
        // The listing read once work resumes names them.
        calls.ready.clear();
        for job in calls.jobs.values_mut() {
            let Job::Running {
                job: running,
                asked,
                begun,
                ..
            } = job
            else {
                continue;
            };
            if !begun.take() {
                continue;
            }
            running.abort();
            let mut asked = asked.clone();
            asked["error"] = json!({"code": why.0, "detail": why.1});
            *job = Job::Answered(asked);
        }
    }
    // A pause halts every waiting call, also one not started yet that a
    // listing read before it names.
    if pausing {
        calls.stops += 1;
    }
}

/// How soon a result the daemon did not take is handed in again.
const RESEND: Duration = Duration::from_secs(2);

/// How long an unused shard connection stays warm before periodic cleanup
/// hangs it up, returning idle FDs and RSS to the single-connection baseline.
const SHARD_IDLE: Duration = SWEEP;

/// The requests whose answer comes once the work they ask for ends, or
/// someone decides: waiting long for one says nothing is wrong.
const WORK: [&str; 4] = ["run_step", "approve_step", "call", "wait"];

/// Per-bot pool of daemon connections. The primary connection lists the
/// waiting calls and carries no bot's, so an idle host opens no other
/// socket and a request of a bot's that waits holds up only that bot;
/// concurrent calls of one bot share one slot to preserve ordering. A bot
/// with calls running while every slot is busy gets a slot of its own: the
/// pool holds as many shards as bots run at once, and no more once idle ones
/// are hung up.
struct Pool {
    primary: Arc<Client>,
    socket: Option<PathBuf>,
    state: Mutex<PoolState>,
}

struct PoolState {
    closed: bool,
    next_id: u64,
    slots: Vec<Slot>,
    bots: HashMap<String, (usize, usize)>,
}

#[derive(Default)]
struct Slot {
    conn: Option<(u64, Arc<Client>)>,
    load: usize,
    idle_since: Option<Instant>,
    watcher: Option<tokio::task::AbortHandle>,
    connecting: Arc<tokio::sync::Mutex<()>>,
}

impl Slot {
    /// Whether a bot may take it: no other runs calls on it, and the
    /// daemon owes no answer there that its requests would wait behind.
    fn free(&self) -> bool {
        self.load == 0 && self.live().is_none_or(|(_, client)| !owes(&client))
    }

    fn live(&self) -> Option<(u64, Arc<Client>)> {
        self.conn.as_ref().filter(|(_, c)| !c.is_closed()).cloned()
    }

    fn take_open(&mut self) -> Option<(u64, Arc<Client>)> {
        if let Some(watcher) = self.watcher.take() {
            watcher.abort();
        }
        self.idle_since = None;
        self.conn.take()
    }
}

/// Whether the daemon has yet to answer something asked on `client`.
fn owes(client: &Client) -> bool {
    !client.unanswered(|_| ()).is_empty()
}

impl Pool {
    fn new(primary: Arc<Client>, socket: Option<PathBuf>) -> Self {
        Self {
            primary,
            socket,
            state: Mutex::new(PoolState {
                closed: false,
                next_id: 1,
                slots: Vec::new(),
                bots: HashMap::new(),
            }),
        }
    }

    /// A slot for a call of `bot`, or for a listing, which is no bot's.
    fn lease(self: &Arc<Self>, bot: Option<&str>) -> Lease {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if self.socket.is_none() || state.closed {
            return Lease {
                pool: Arc::clone(self),
                bot: None,
                slot: None,
                initial: Some((0, self.primary.clone())),
            };
        }
        let slot = if let Some((slot, count)) = bot.and_then(|bot| state.bots.get_mut(bot)) {
            *count += 1;
            *slot
        } else {
            let free = (0..state.slots.len())
                .filter(|&s| state.slots[s].free())
                .min_by_key(|&s| (state.slots[s].live().is_none(), s));
            let slot = free.unwrap_or_else(|| {
                state.slots.push(Slot::default());
                state.slots.len() - 1
            });
            if let Some(bot) = bot {
                state.bots.insert(bot.to_owned(), (slot, 1));
            }
            slot
        };
        let entry = &mut state.slots[slot];
        entry.load += 1;
        entry.idle_since = None;
        let initial = entry.live();
        Lease {
            pool: Arc::clone(self),
            bot: bot.map(str::to_owned),
            slot: Some(slot),
            initial,
        }
    }

    async fn connect_slot(
        self: &Arc<Self>,
        slot: Option<usize>,
        serving: &Serving,
        nudge: &Arc<Notify>,
    ) -> (u64, Arc<Client>) {
        let (Some(socket), Some(slot)) = (self.socket.as_deref(), slot) else {
            return (0, self.primary.clone());
        };
        if self.primary.is_closed() {
            return (0, self.primary.clone());
        }
        let connecting = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            Arc::clone(&state.slots[slot].connecting)
        };
        let _guard = connecting.lock().await;
        {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.closed {
                return (0, self.primary.clone());
            }
            if let Some(live) = state.slots[slot].live() {
                return live;
            }
        }
        let Ok((client, mut events)) = Client::connect(socket).await else {
            return (0, self.primary.clone());
        };
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed || self.primary.is_closed() {
            drop(state);
            client.hang_up();
            return (0, self.primary.clone());
        }
        let id = state.next_id;
        state.next_id += 1;
        let replaced = state.slots[slot].take_open();
        state.slots[slot].conn = Some((id, client.clone()));
        let (pool, serving_watch, nudge_watch) = (Arc::clone(self), serving.clone(), nudge.clone());
        let watcher = tokio::spawn(async move {
            while events.recv().await.is_some() {}
            let dropped = {
                let mut state = pool.state.lock().unwrap_or_else(|e| e.into_inner());
                if !state.closed
                    && state.slots[slot]
                        .conn
                        .as_ref()
                        .is_some_and(|(cur, _)| *cur == id)
                {
                    let entry = &mut state.slots[slot];
                    entry.conn = None;
                    entry.watcher = None;
                    entry.idle_since = None;
                    true
                } else {
                    false
                }
            };
            if dropped {
                let mut calls = serving_watch.lock().unwrap_or_else(|e| e.into_inner());
                calls.let_go_scripts(Some(id));
                calls.full_sweep = true;
                drop(calls);
                nudge_watch.notify_one();
            }
        });
        state.slots[slot].watcher = Some(watcher.abort_handle());
        drop(state);
        if let Some((old_id, old_client)) = replaced {
            // If `take_open` aborted the old watcher before it saw EOF, recover
            // any journaled scripts still registered on the displaced generation.
            let mut calls = serving.lock().unwrap_or_else(|e| e.into_inner());
            calls.let_go_scripts(Some(old_id));
            calls.full_sweep = true;
            drop(calls);
            nudge.notify_one();
            old_client.hang_up();
        }
        (id, client)
    }

    fn close_shards(&self, all: bool, idle: Duration) {
        let dropped: Vec<Arc<Client>> = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if all {
                state.closed = true;
            }
            (state.slots.iter_mut())
                .filter(|s| {
                    all || (s.load == 0 && s.idle_since.is_some_and(|at| at.elapsed() >= idle))
                })
                .filter_map(Slot::take_open)
                .map(|(_, client)| client)
                .collect()
        };
        for client in dropped {
            client.hang_up();
        }
    }

    /// Each request sent in `sent` that the daemon has not answered yet,
    /// with the bot it is for, as the host's log says it: what a hang
    /// waits on.
    fn waiting(&self, sent: std::ops::Range<std::time::Instant>) -> Vec<Value> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let shards = (state.slots.iter().enumerate()).filter_map(|(at, slot)| {
            let bot = state.bots.iter().find(|(_, (slot, _))| *slot == at);
            Some((bot.map(|(bot, _)| bot.as_str()), &slot.conn.as_ref()?.1))
        });
        let asked = std::iter::once((None, &self.primary)).chain(shards);
        asked
            .flat_map(|(bot, client)| {
                client.unanswered(|asked| {
                    (sent.contains(&asked.since) && !WORK.contains(&asked.op.as_str())).then(|| {
                        json!({"event": "request_waiting", "op": asked.op, "bot": bot,
                            "waited_ms": asked.since.elapsed().as_millis() as u64})
                    })
                })
            })
            .flatten()
            .collect()
    }

    #[cfg(test)]
    fn open_shards(&self) -> usize {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.slots.iter().filter(|s| s.conn.is_some()).count()
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.close_shards(true, Duration::ZERO);
    }
}

/// An active lease on one pool slot, released when the call's task or the
/// listing it is for ends; no slot when there is only the primary.
struct Lease {
    pool: Arc<Pool>,
    bot: Option<String>,
    slot: Option<usize>,
    initial: Option<(u64, Arc<Client>)>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let Some(slot) = self.slot else {
            return;
        };
        let mut state = self.pool.state.lock().unwrap_or_else(|e| e.into_inner());
        let entry = &mut state.slots[slot];
        entry.load = entry.load.saturating_sub(1);
        if entry.load == 0 && entry.conn.is_some() {
            entry.idle_since = Some(Instant::now());
        }
        if let Some(bot) = &self.bot
            && let Some((_, count)) = state.bots.get_mut(bot)
        {
            *count -= 1;
            if *count == 0 {
                state.bots.remove(bot);
            }
        }
    }
}

/// Accepts either a sharded [`Pool`] (production) or a single [`Client`]
/// (unit tests) without duplicating [`answer_over`] or [`sweep`].
trait Over {
    fn pool(&self) -> Arc<Pool>;
}

impl Over for Arc<Pool> {
    fn pool(&self) -> Arc<Pool> {
        Arc::clone(self)
    }
}

impl Over for Arc<Client> {
    fn pool(&self) -> Arc<Pool> {
        Arc::new(Pool::new(self.clone(), None))
    }
}

async fn serve(store: PathBuf, socket: PathBuf, nudge: Arc<Notify>, serving: Serving) {
    let Ok(me) = crate::named::me() else {
        return;
    };
    // The MCP servers scripts call, kept up between calls.
    let hub = crate::mcp::Hub::for_person();
    // This machine lent to those it links to, from these same servers.
    tokio::spawn(crate::link::keep(hub.clone()));
    loop {
        if let Ok((client, mut events)) = Client::connect(&socket).await {
            let pool = Arc::new(Pool::new(client.clone(), Some(socket.clone())));
            let host = Arc::new(Host {
                me: me.clone(),
                store: store.clone(),
                socket: socket.clone(),
                hub: hub.clone(),
            });
            let fallback = client.clone();
            let run = move |call: Value, place: Place| {
                let (host, fallback) = (Arc::clone(&host), Arc::clone(&fallback));
                async move {
                    let client = CALL_CLIENT.try_with(Arc::clone).unwrap_or(fallback);
                    run_call(&host, &client, call, place).await
                }
            };
            let reap = {
                let (hub, pool) = (hub.clone(), pool.clone());
                move || {
                    pool.close_shards(false, SHARD_IDLE);
                    let hub = hub.clone();
                    tokio::spawn(async move { hub.reap(crate::mcp::IDLE).await });
                }
            };
            answer_over(&pool, &mut events, &serving, &nudge, run, reap).await;
            pool.close_shards(true, Duration::ZERO);
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// Answer the calls that wait on Sonny over `over`, calling `reap` at each
/// periodic cleanup, until its primary connection is gone or the calls could
/// not be listed. The scripts it answered are then let go unanswered: each
/// asks its daemon over this pool's connections alone, so the next connection
/// takes each again, and the script runs on from its journal.
async fn answer_over<Run, Ran>(
    over: &impl Over,
    events: &mut agent_client::Events,
    serving: &Serving,
    nudge: &Arc<Notify>,
    run: Run,
    reap: impl Fn(),
) where
    Run: Fn(Value, Place) -> Ran,
    Ran: std::future::Future<Output = Result<Value, (&'static str, String)>> + Send + 'static,
{
    let pool = over.pool();
    serving.lock().unwrap().full_sweep = true;
    let mut recovery = Instant::now() + SWEEP;
    let mut checked = [std::time::Instant::now(); 2];
    let mut sweeps = Vec::new();
    let (mut unsent, mut due) = (false, false);
    loop {
        dispatch_started(&pool, serving, nudge, admit, &run);
        // One listing at a time, until the periodic one finds the last
        // still waiting for the daemon: it goes beside it.
        if (due || sweeps.is_empty()) && std::mem::take(&mut serving.lock().unwrap().full_sweep) {
            sweeps.push(Box::pin(sweep(&pool, serving, nudge, admit, &run)));
        }
        let resend = unsent && sweeps.is_empty();
        due = false;
        tokio::select! {
            swept = first(&mut sweeps), if !sweeps.is_empty() => match swept {
                Ok(left) => {
                    unsent = left;
                    sweeps.clear();
                }
                Err(_) => break,
            },
            next = next_look(serving, nudge, events, &mut recovery, resend) => match next {
                Some(true) => {
                    due = true;
                    // Each once, at the second check it waits through.
                    let waiting = pool.waiting(checked[0]..checked[1]);
                    waiting.into_iter().for_each(crate::lookout::say);
                    checked = [checked[1], std::time::Instant::now()];
                    reap();
                }
                Some(false) => {}
                None => break,
            },
        }
    }
    drop(sweeps);
    serving.lock().unwrap().let_go_scripts(None);
}

/// What the first of `futures` to end gives.
async fn first<F: Future>(futures: &mut [std::pin::Pin<Box<F>>]) -> F::Output {
    std::future::poll_fn(|cx| {
        (futures.iter_mut())
            .find_map(|future| match future.as_mut().poll(cx) {
                std::task::Poll::Ready(output) => Some(std::task::Poll::Ready(output)),
                std::task::Poll::Pending => None,
            })
            .unwrap_or(std::task::Poll::Pending)
    })
    .await
}

/// Wait for work and say whether periodic cleanup is due; none once the
/// connection whose `events` these are is gone. Direct dispatch never
/// pushes recovery back, even if a nudge wins the race with the timer.
/// Each look also retries any unsent results.
async fn next_look(
    serving: &Serving,
    nudge: &Notify,
    events: &mut agent_client::Events,
    recovery: &mut Instant,
    unsent: bool,
) -> Option<bool> {
    let deadline = if unsent {
        (*recovery).min(Instant::now() + RESEND)
    } else {
        *recovery
    };
    let waiting = serving.lock().unwrap().left;
    tokio::select! {
        _ = nudge.notified() => {}
        _ = crate::budget::processes().freed(), if waiting => {
            serving.lock().unwrap().full_sweep = true;
        }
        _ = tokio::time::sleep_until(deadline) => {}
        // This connection follows nothing, so only its end counts here: a
        // pause every session hears is for the host's events to act on.
        event = events.recv() => {
            event?;
        }
    };
    let now = Instant::now();
    if now < deadline {
        return Some(false);
    }
    serving.lock().unwrap().full_sweep = true;
    *recovery = now + SWEEP;
    Some(true)
}

/// What the tool host answers calls with: the program it runs Sonny's
/// tools as, the daemon's store and socket, and the MCP servers scripts
/// call. Each call receives its assigned daemon connection explicitly.
pub(crate) struct Host {
    me: PathBuf,
    store: PathBuf,
    socket: PathBuf,
    hub: crate::mcp::Hub,
}

/// Answer `call`, one of Sonny's tools, in `place`: as the model's own
/// call, or as a step of a script's ([`own`]).
async fn run_call(
    host: &Arc<Host>,
    client: &Arc<Client>,
    call: Value,
    place: Place,
) -> Result<Value, (&'static str, String)> {
    let Host {
        me,
        store,
        socket,
        hub,
    } = &**host;
    match call["name"].as_str() {
        // In the host, where the servers stay up.
        Some(EXEC) => script(host, hub, client, &call, store).await,
        Some(BROWSER) => browse(client, &call).await,
        Some(DESKTOP) => desktop(client, &call).await,
        // Started here, where it runs on after its call is answered.
        Some(WORKFLOW) => crate::workflow::call(client, &call, store, socket).await,
        // Light, and answered as it is taken, so it lands on what the
        // person had written then.
        Some(crate::reactions::TOOL) => {
            crate::reactions::answer(client, store, &str_of(&call["bot"]), &call["arguments"])
                .await
                .map(Value::String)
        }
        // Light: a line in a file, in the host, with no process.
        Some(crate::problems::TOOL) => crate::problems::answer(client, store, &call)
            .await
            .map(Value::String),
        Some(AUTOMATIONS) => automate(client, &call, me, store, socket, place)
            .await
            .map(Value::String),
        Some(FOLLOWS) => follow(client, &call, me, store, socket, place)
            .await
            .map(Value::String),
        _ => answer(client, &call, me, store, socket, place, None)
            .await
            .map(Value::String),
    }
}

/// Why one of Sonny's tools runs only as the model's own call, never as a
/// step of a script: a script runs no script inside it, since its daemon
/// takes steps only of the model's own call, and the script does that
/// work itself. `None` for one a script calls: every other, whose step
/// the agent's history keeps for the person's window to draw.
pub fn direct_only(name: &str) -> Option<&'static str> {
    match name {
        EXEC => Some("a script runs no script inside it; do that work in this one"),
        _ => None,
    }
}

/// Why a tool that takes steps of its own, under a gate apart from
/// `exec`'s, runs only as its own call.
const JUDGED_APART: &str = "a gate judges its steps that does not judge your scripts'";

/// Sonny's tools the agent `record` describes has, as a script of its
/// `exec` call calls them: those it declared that Sonny answers, but those
/// [`direct_only`], each run by [`run_call`] as the model's own call is.
/// A tool that takes steps of its own puts them to the gates that name the
/// call they are steps of, from a script its `exec`: one a gate names
/// that does not name `exec` too runs only as its own call, so the gate
/// that judges it there judges each of its steps.
fn own(host: &Arc<Host>, client: &Arc<Client>, record: &Value) -> crate::exec::Own {
    let declared = record["declared"].as_array().map_or(&[][..], Vec::as_slice);
    let gates = record["gates"].as_array().map_or(&[][..], Vec::as_slice);
    let names = |gate: &Value, tool: &str| {
        (gate["tools"].as_array().into_iter().flatten()).any(|named| named == tool)
    };
    let judged_apart =
        |tool: &str| (gates.iter()).any(|gate| names(gate, tool) && !names(gate, EXEC));
    // A fork's allowed list narrows its declared tools as the daemon's
    // `may_call` does: a tool it leaves out is none of the script's.
    let allowed = record["allowed"].as_array();
    let reachable = |tool: &&Value| {
        allowed.is_none_or(|allowed| allowed.iter().any(|name| *name == tool["name"]))
    };
    let declared = || declared.iter().filter(reachable);
    let sonnys = declared().filter(|tool| tool["answered_by"] == TAG);
    let (mut tools, mut held) = (Vec::new(), Vec::new());
    let mut apart = Vec::new();
    for tool in sonnys {
        let name = tool["name"].as_str().unwrap_or_default();
        if let Some(why) = direct_only(name) {
            held.push((name.to_owned(), why));
        } else if tool["steps"] == true && judged_apart(name) {
            held.push((name.to_owned(), JUDGED_APART));
            apart.push(name);
        } else {
            tools.push(tool.clone());
        }
    }
    // Sonny's tools Sonny declares with a fixed result (the plan) answer a
    // script with it, as the daemon answers the model's call.
    let fixed = crate::declared::own_names();
    let sonny_s = |tool: &&Value| fixed.contains(&tool["name"]);
    for tool in declared()
        .filter(|tool| tool["answered_by"].is_null())
        .filter(sonny_s)
    {
        tools.push(tool.clone());
    }
    // What the tools were read from: the declared tools, those a gate
    // keeps apart, and the allowed list that narrows them.
    let digest = (record["declared_digest"].as_str()).map(|digest| {
        let apart = apart.iter().map(|n| format!(" {n}")).collect::<String>();
        match allowed {
            Some(allowed) => format!("{digest}{apart} allowed {}", Value::from(allowed.clone())),
            None => format!("{digest}{apart}"),
        }
    });
    let (host, client) = (Arc::clone(host), Arc::clone(client));
    crate::exec::Own {
        digest,
        tools: tools.into(),
        held: held.into(),
        run: Arc::new(move |call: Value| {
            let (host, client) = (Arc::clone(&host), Arc::clone(&client));
            Box::pin(async move { run_call(&host, &client, call, Place::Free).await })
        }),
    }
}

/// What a call holds to run, taken before the call is: a place among the
/// processes Sonny runs for agents, or none for a call that takes its
/// places as its work goes (a browser's commands, a script, which the
/// script host takes or refuses at once, as Codex's does), waits on
/// someone first (an automation the gate weighs), or is light.
pub enum Place {
    Free,
    Process(crate::budget::Permit),
    /// A test's own place, held until the call ends.
    #[cfg(test)]
    Held(#[allow(dead_code)] tokio::sync::OwnedSemaphorePermit),
}

/// Where `call` of `owner` runs: in a place free now, or one to wait for
/// in the budget's queue, while the call itself waits in the daemon.
pub enum Admitted {
    Now(Place),
    Wait(std::pin::Pin<Box<dyn std::future::Future<Output = Place> + Send>>),
}

/// Whether `call` runs a process, or [`in_process`] the programs it
/// starts, and so needs a place in the budget before it is taken. The
/// rest run in no place: a script the script host takes or refuses at
/// once, and a browser command, which waits for its own place in the
/// budget's queue, one command at a time.
fn needs_place(call: &Value) -> bool {
    match call["name"].as_str() {
        Some(
            EXEC
            | BROWSER
            | DESKTOP
            | WORKFLOW
            | crate::reactions::TOOL
            | crate::problems::TOOL
            | crate::secrets::TOOL,
        ) => false,
        Some(AUTOMATIONS) => looks(&call["arguments"]),
        _ => true,
    }
}

/// The place a call of `owner` that runs a process runs in, if there is
/// one now; if not, the wait for one.
fn admit(_call: &Value, owner: &str) -> Admitted {
    match crate::budget::processes().try_admit(owner) {
        Ok(place) => Admitted::Now(Place::Process(place)),
        Err(_) => {
            let owner = owner.to_owned();
            Admitted::Wait(Box::pin(async move {
                Place::Process(crate::budget::processes().admit(&owner).await)
            }))
        }
    }
}

/// Whose share `call`'s place counts in: its agent's, or for a side chat,
/// as its record says it is one, the agent it copies, as `answer` and the
/// browser charge it.
async fn owner_of(client: &Client, call: &Value) -> String {
    let bot = str_of(&call["bot"]);
    if crate::side_source(&bot).is_none() {
        return bot;
    }
    let page = client
        .request("bots", json!({"name": bot, "limit": 1}))
        .await
        .unwrap_or_default();
    let record = page["bots"]
        .get(0)
        .filter(|record| record["name"] == bot.as_str());
    match record.and_then(crate::side_copy) {
        Some(source) => source.to_owned(),
        None => bot,
    }
}

/// Wakes the next look once a call that held a place lets it go, if a
/// look left a call waiting for one.
struct Freed {
    serving: Serving,
    nudge: Arc<Notify>,
}

impl Drop for Freed {
    fn drop(&mut self) {
        let mut calls = self.serving.lock().unwrap_or_else(|e| e.into_inner());
        if calls.left {
            calls.full_sweep = true;
            drop(calls);
            self.nudge.notify_one();
        }
    }
}

/// Hand in every result the daemon did not take yet.
async fn hand_in_unsent(client: &Client, serving: &Serving) {
    let unsent: Vec<(i64, String)> = (serving.lock().unwrap().jobs.iter())
        .filter(|(_, job)| matches!(job, Job::Answered(_)))
        .map(|(key, _)| key.clone())
        .collect();
    for key in unsent {
        hand_in(client, serving, &key).await;
    }
}

/// Check admission and start `call` of `owner` with `run`, or leave it
/// waiting on the process budget; false when a pause halted it. Shared by
/// the full `tool_calls` [`sweep`] and the direct `tool_started` path in
/// [`dispatch_started`].
#[allow(clippy::too_many_arguments)]
fn dispatch<Admit, Run, Ran>(
    pool: &Arc<Pool>,
    serving: &Serving,
    nudge: &Arc<Notify>,
    call: &Value,
    owner: String,
    stops: u64,
    admit: &Admit,
    run: &Run,
) -> bool
where
    Admit: Fn(&Value, &str) -> Admitted,
    Run: Fn(Value, Place) -> Ran,
    Ran: std::future::Future<Output = Result<Value, (&'static str, String)>> + Send + 'static,
{
    let key = key_of(call);
    let mut calls = serving.lock().unwrap();
    // A call a pause halted while the listing was read may be on
    // it: the next sweep reads one the pause came before.
    if calls.stops != stops {
        calls.full_sweep = true;
        nudge.notify_one();
        return false;
    }
    let lifted = call["handle"].is_string();
    if calls.paused || calls.jobs.contains_key(&key) || calls.over(&key, lifted) {
        return true;
    }
    // The place the agent waited for in the budget's queue, once
    // it came; while it waits, its calls that run a process wait
    // with it. A call that runs none leaves that place alone.
    let place = if !needs_place(call) {
        Place::Free
    } else {
        match calls.reserved.remove(&owner) {
            Some(Reserved::Held(place)) => place,
            Some(waiting) => {
                calls.reserved.insert(owner.clone(), waiting);
                calls.left = true;
                calls.waited.insert(owner);
                return true;
            }
            None => match admit(call, &owner) {
                Admitted::Now(place) => place,
                // One wait an agent, not a call: what it waits for in
                // the budget's queue, kept here for its next call.
                Admitted::Wait(place) => {
                    calls.left = true;
                    calls.waited.insert(owner.clone());
                    let (serving, nudge, held) = (serving.clone(), nudge.clone(), owner.clone());
                    let wait = tokio::spawn(async move {
                        let place = place.await;
                        let mut calls = serving.lock().unwrap();
                        if let Some(reserved @ Reserved::Waiting(_)) = calls.reserved.get_mut(&held)
                        {
                            *reserved = Reserved::Held(place);
                            calls.full_sweep = true;
                            nudge.notify_one();
                        }
                    });
                    calls
                        .reserved
                        .insert(owner, Reserved::Waiting(wait.abort_handle()));
                    return true;
                }
            },
        }
    };
    if lifted {
        calls.lifted.insert(key.clone());
    }
    take(pool, serving, nudge, call, place, run, &mut calls, key);
    true
}

/// Start the live `tool_started` calls directly. It asks the daemon
/// nothing, so a listing it has not answered holds none of them up: a call
/// whose place only the daemon can say ([`owner_of`]) waits for a [`sweep`].
fn dispatch_started<Admit, Run, Ran>(
    pool: &Arc<Pool>,
    serving: &Serving,
    nudge: &Arc<Notify>,
    admit: Admit,
    run: Run,
) where
    Admit: Fn(&Value, &str) -> Admitted,
    Run: Fn(Value, Place) -> Ran,
    Ran: std::future::Future<Output = Result<Value, (&'static str, String)>> + Send + 'static,
{
    let (stops, ready) = {
        let mut calls = serving.lock().unwrap();
        (calls.stops, std::mem::take(&mut calls.ready))
    };
    for call in &ready {
        let bot = str_of(&call["bot"]);
        if needs_place(call) && crate::side_source(&bot).is_some() {
            serving.lock().unwrap().full_sweep = true;
        } else if !dispatch(pool, serving, nudge, call, bot, stops, &admit, &run) {
            break;
        }
    }
}

/// The turn and ID that name `call`.
fn key_of(call: &Value) -> (i64, String) {
    (call["turn"].as_i64().unwrap_or(0), str_of(&call["call_id"]))
}

/// One look at what waits on Sonny: the results the daemon has not taken
/// handed in again, then each waiting call not already served started
/// with `run`, a page of the daemon's listing at a time, once `admit`
/// gives it a place to run in. One with no place yet is not taken: the
/// daemon keeps it waiting, and the look after a place frees takes it.
/// A result the daemon did not take when its call ended wakes `nudge`, to
/// be handed in again soon. Whether results remain unsent; an error when
/// the calls could not be listed.
async fn sweep<Admit, Run, Ran>(
    over: &impl Over,
    serving: &Serving,
    nudge: &Arc<Notify>,
    admit: Admit,
    run: Run,
) -> Result<bool, agent_client::Error>
where
    Admit: Fn(&Value, &str) -> Admitted,
    Run: Fn(Value, Place) -> Ran,
    Ran: std::future::Future<Output = Result<Value, (&'static str, String)>> + Send + 'static,
{
    let pool = over.pool();
    // Behind a listing the daemon has not answered, this one would wait too.
    let mut lease = owes(&pool.primary).then(|| pool.lease(None));
    let client = match &mut lease {
        None => pool.primary.clone(),
        Some(lease) => match lease.initial.take() {
            Some((_, client)) => client,
            None => pool.connect_slot(lease.slot, serving, nudge).await.1,
        },
    };
    hand_in_unsent(&client, serving).await;
    let (stops, look) = {
        let mut calls = serving.lock().unwrap();
        calls.looks += 1;
        calls.waited.clear();
        (calls.stops, calls.looks)
    };
    let (mut after, mut whole) = (0, false);
    // The scripts waiting, whose journals are kept.
    let mut scripts = HashSet::new();
    'pages: loop {
        let page = client
            .request(
                "tool_calls",
                json!({"tag": TAG, "after": after, "limit": 256}),
            )
            .await?;
        let next = page["next_after"].as_i64();
        for call in page["calls"].as_array().into_iter().flatten() {
            let key = key_of(call);
            let served = serving.lock().unwrap().jobs.contains_key(&key);
            if call["name"] == EXEC {
                scripts.insert(key);
            }
            if served {
                continue;
            }
            let owner = match needs_place(call) {
                true => owner_of(&client, call).await,
                false => str_of(&call["bot"]),
            };
            if !dispatch(&pool, serving, nudge, call, owner, stops, &admit, &run) {
                break 'pages;
            }
        }
        match next {
            Some(next) => after = next,
            None => {
                whole = true;
                break;
            }
        }
    }
    // A call let go before this listing began is on no listing from now
    // on; one let go while it was read may be on it, and is kept.
    let mut calls = serving.lock().unwrap();
    // A pause while the last page was read stopped what earlier pages
    // started: the next look reads a listing it came before.
    if calls.stops != stops {
        calls.full_sweep = true;
        nudge.notify_one();
    }
    // The journals of scripts left by an earlier host whose calls no
    // longer wait, once a whole listing says which still do.
    if whole && !calls.swept {
        calls.swept = true;
        // Those started while it was read too.
        scripts.extend(calls.jobs.keys().cloned());
        if let Some(journals) = calls.journals.clone() {
            crate::exec::sweep(journals, scripts);
        }
    }
    calls.retired.retain(|_, at| *at >= look);
    calls.ended.retain(|_, at| *at >= look);
    calls.asked.retain(|_, at| *at >= look);
    let unsent = (calls.jobs.values()).any(|job| matches!(job, Job::Answered(_)));
    // A listing begun since reads for itself who waits for a place.
    if calls.looks != look {
        return Ok(unsent);
    }
    calls.left = !calls.waited.is_empty();
    // An agent with no call waiting any more gives up the place it waits
    // for or holds, once a whole listing says so.
    if whole {
        let calls = &mut *calls;
        calls.reserved.retain(|owner, reserved| {
            let keep = calls.waited.contains(owner);
            if let (false, Reserved::Waiting(waiting)) = (keep, &reserved) {
                waiting.abort();
            }
            keep
        });
    }
    Ok(unsent)
}

/// Take `call` and run it in `place`, as the job `key` of `calls`.
#[allow(clippy::too_many_arguments)]
fn take<Run, Ran>(
    pool: &Arc<Pool>,
    serving: &Serving,
    nudge: &Arc<Notify>,
    call: &Value,
    place: Place,
    run: &Run,
    calls: &mut Calls,
    key: (i64, String),
) where
    Run: Fn(Value, Place) -> Ran,
    Ran: std::future::Future<Output = Result<Value, (&'static str, String)>> + Send + 'static,
{
    // Asked to yield before it was taken: it yields once it listens.
    let yield_asked = calls.asked.remove(&key).is_some() || call["yield_asked"] == true;
    {
        let call = call.clone();
        let (serving, held) = (serving.clone(), key.clone());
        let nudge = nudge.clone();
        let freed = Freed {
            serving: serving.clone(),
            nudge: nudge.clone(),
        };
        let lease = pool.lease(Some(&str_of(&call["bot"])));
        let initial_conn = lease.initial.as_ref().map(|(id, _)| *id);
        let begun = First::default();
        let ran = FIRST.scope(begun.clone(), run(call.clone(), place));
        let base = json!({"bot": call["bot"], "turn": call["turn"], "call_id": call["call_id"]});
        let take = base.clone();
        let journals = calls.journals.clone();
        let again = call["name"] == EXEC && journals.is_some();
        let job = tokio::spawn(async move {
            // Its place and shard lease go with the job, whichever way it ends,
            // and only then is the next look woken: locals drop in reverse.
            let _freed = freed;
            let mut lease = lease;
            let ran = ran;
            // A bot's margin calls are answered one at a time, each handed
            // in before the next reads the margin.
            let _serial = match call["name"] == crate::margin::TOOL {
                true => Some(
                    crate::margin::serial(&str_of(&call["bot"]))
                        .lock_owned()
                        .await,
                ),
                false => None,
            };
            let client = match lease.initial.take() {
                Some((_, client)) => client,
                None => {
                    let (id, client) = lease.pool.connect_slot(lease.slot, &serving, &nudge).await;
                    let mut calls = serving.lock().unwrap();
                    if client.is_closed() {
                        calls.leave(&key);
                        calls.full_sweep = true;
                        drop(calls);
                        nudge.notify_one();
                        return;
                    }
                    if let Some(Job::Running { conn, .. }) = calls.jobs.get_mut(&key) {
                        *conn = Some(id);
                    }
                    client
                }
            };
            // Taken before it runs, so it runs at most once: a call another
            // host took, or this one before it restarted, may have done its
            // work already, and is answered that its outcome is unknown.
            let taken = client.request("take_call", take).await;
            // A script this host or another was running when it stopped
            // runs on from its journal; one another host still runs is left
            // to it.
            let again = match (&taken, &journals) {
                (Err(error), Some(journals))
                    if error.code == "call_taken" && call["name"] == EXEC =>
                {
                    Some(crate::exec::again(journals, &call).await)
                }
                _ => None,
            };
            let answer = match taken {
                Ok(_) => CALL_CLIENT.scope(client.clone(), ran).await,
                Err(_) if matches!(again, Some(crate::exec::Again::Replay)) => {
                    CALL_CLIENT.scope(client.clone(), ran).await
                }
                // Looked at again soon: the host running it may be on its
                // way out.
                Err(_) if matches!(again, Some(crate::exec::Again::Elsewhere)) => {
                    serving.lock().unwrap().leave(&key);
                    let serving = serving.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(RESEND).await;
                        serving.lock().unwrap().full_sweep = true;
                        nudge.notify_one();
                    });
                    return;
                }
                Err(error) if error.code == "call_taken" => Err((
                    "tool_outcome_unknown",
                    "this call may have started before Sonny's tool host restarted or was \
                     upgraded, and was not run again; whether it did its work is not known"
                        .to_string(),
                )),
                // One that wants no answer is let go; one not known to be
                // taken is looked at again at the next sweep.
                Err(error) => {
                    let mut calls = serving.lock().unwrap();
                    if wants_none(&error.code) {
                        calls.retire(&key);
                    } else {
                        calls.leave(&key);
                        if error.code == "daemon_disconnected" {
                            calls.full_sweep = true;
                            drop(calls);
                            nudge.notify_one();
                        }
                    }
                    return;
                }
            };
            let mut asked = json!({"bot": call["bot"], "turn": call["turn"],
                "call_id": call["call_id"]});
            match answer {
                Ok(output) => {
                    asked["output"] = cut_parts(output);
                    let (bot, name) = (str_of(&call["bot"]), str_of(&call["name"]));
                    // A refusal says nothing of the ask, or the margin.
                    if !crate::reactions::refused(&asked)
                        && let Some(relation) = match name == crate::margin::TOOL {
                            true => Some(crate::margin::relation(&call["arguments"])),
                            false => {
                                crate::asks::relation(&client, &bot, &name, &call["arguments"])
                                    .await
                            }
                        }
                    {
                        asked["relates_to"] = relation;
                    }
                }
                Err((code, detail)) => {
                    asked["error"] = json!({"code": code, "detail": cut(detail)})
                }
            }
            // Kept before it is handed in: a call that ran never runs again
            // because recording its result failed. One whose turn ended
            // meanwhile is let go, and one stopped keeps the answer saying so.
            {
                let mut calls = serving.lock().unwrap();
                if !matches!(calls.jobs.get(&key), Some(Job::Running { .. })) {
                    return;
                }
                calls.jobs.insert(key.clone(), Job::Answered(asked));
            }
            if !hand_in(&client, &serving, &key).await {
                serving.lock().unwrap().full_sweep = true;
                nudge.notify_one();
            }
        });
        let job = job.abort_handle();
        if yield_asked {
            crate::exec::yield_now(&held);
        }
        calls.jobs.insert(
            held,
            Job::Running {
                job,
                asked: base,
                again,
                begun,
                conn: initial_conn,
            },
        );
    }
}

/// Hand the daemon the result kept for `key`, and let it go once the
/// daemon has it or says the call wants none: answered already, out of
/// time, its turn over. Anything else, such as a lost connection or a
/// store that could not write, keeps it to be handed in again. Whether
/// it is let go.
async fn hand_in(client: &Client, serving: &Serving, key: &(i64, String)) -> bool {
    let asked = match serving.lock().unwrap().jobs.get(key) {
        Some(Job::Answered(asked)) => asked.clone(),
        _ => return true,
    };
    let taken = match client.request("tool_result", asked).await {
        Ok(_) => true,
        Err(error) => wants_none(&error.code),
    };
    if taken {
        serving.lock().unwrap().retire(key);
        // A script's journal, if the call had one, is no longer needed.
        if let Some(journals) = serving.lock().unwrap().journals.clone() {
            crate::exec::forget(&journals, key);
        }
    }
    taken
}

/// Whether the daemon's refusal of a result says the call wants none, so
/// handing it in again would change nothing.
fn wants_none(code: &str) -> bool {
    matches!(
        code,
        "no_pending_call"
            | "call_already_answered"
            | "turn_not_found"
            | "bot_not_found"
            | "tool_output_limit"
    ) || code.starts_with("invalid_")
}

fn str_of(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

/// `text` within an answer's bound, its end cut on a character.
fn cut(mut text: String) -> String {
    if text.len() > OUTPUT_BYTES {
        let mut end = OUTPUT_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str("\n[cut]");
    }
    text
}

/// An answer of text alone or of parts, its text held to `OUTPUT_BYTES`
/// together, as `cut` holds text alone; its pictures the script bounded.
fn cut_parts(output: Value) -> Value {
    let Value::Array(parts) = output else {
        return json!(cut(output.as_str().unwrap_or_default().to_owned()));
    };
    let mut left = OUTPUT_BYTES;
    let parts = parts.into_iter().filter_map(|mut part| {
        let Some(text) = part["text"].as_str() else {
            return Some(part);
        };
        if left == 0 {
            return None;
        }
        let mut end = text.len().min(left);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        left -= end;
        let kept = match end < text.len() {
            true => format!("{}\n[cut]", &text[..end]),
            false => text.to_owned(),
        };
        part["text"] = json!(kept);
        Some(part)
    });
    Value::Array(parts.collect())
}

/// An `exec` call answered here, with its script's time bounded by the
/// call's: its text, and the pictures it showed.
async fn script(
    host: &Arc<Host>,
    hub: &crate::mcp::Hub,
    client: &Arc<Client>,
    call: &Value,
    store: &Path,
) -> Result<Value, (&'static str, String)> {
    let input = call["arguments"]["input"].as_str().unwrap_or_default();
    let bot = str_of(&call["bot"]);
    // The journal of a script this host takes again, held from here.
    let journals = crate::exec::journals(store);
    let again = crate::exec::retaken(&journals, call);
    // Read to judge it, the agent's record says which of Sonny's tools it
    // has, as its daemon holds them.
    let record = unreviewed(client, &bot, &Value::Null, EXEC)
        .await?
        .unwrap_or_default();
    let steps = crate::exec::Steps::new(
        client.clone(),
        bot.clone(),
        call["turn"].as_i64().unwrap_or(0),
        str_of(&call["call_id"]),
    );
    // A command's, through `sonny mcp exec`: its lines go to it.
    if call["parent"].is_string() {
        return commanded(hub, client, call, &bot, input, steps.of_command()).await;
    }
    // On the machine its options line names, against that machine's
    // servers, with this agent's gate asked what they ask first.
    if let Ok(crate::exec::Script {
        machine: Some(machine),
        ..
    }) = crate::exec::parse(input)
    {
        // What the output's budget cuts comes back whole, saved here, where
        // the agent reads it.
        let whole = tokio::task::spawn_blocking(crate::exec::whole_file)
            .await
            .ok()
            .flatten();
        let lent = json!({"input": input, "bot": bot, "timeout_ms": running(call).as_millis() as u64,
            "whole": whole, "store": client.store().unwrap_or_default()});
        let called = crate::link::call(&machine, EXEC, lent, Some(&steps));
        let answer = crate::exec::yield_lent(&steps, called).await?;
        // Up to megabytes, so off the runtime; its owner's alone, as a
        // file saved here is.
        if let (Some(file), Some(text)) = (whole, answer["whole"].as_str()) {
            let text = text.to_owned();
            let _ =
                tokio::task::spawn_blocking(move || crate::exec::save_whole(&file, &text)).await;
        }
        return Ok(answer["answer"].clone());
    }
    // Sonny's own tools are its steps too, each decided and run as the
    // model's own call of it.
    let steps = steps.with_own(own(host, client, &record));
    // What it is given is recorded as it runs, so a host that takes the
    // call again after this one stops runs it on from there.
    let journal = again.or_else(|| crate::exec::begun(&journals, call));
    crate::exec::answer(hub, &bot, input, running(call), Some(steps), journal)
        .await
        .map_err(|e| ("exec_refused", e))
}

/// Lines of a command's script held on their way to it, beyond the one
/// its daemon is sending: a command that reads slowly holds its script
/// back this far behind.
const COMMAND_LINES: usize = 16;

/// Answer an `exec` call a command made through `sonny mcp exec`: the
/// script's tools are the MCP servers' alone, and each line it says is
/// sent to the command through the daemon as it is said, the next waiting
/// until the command's session took this one. Stopping the call stops
/// the script, whatever it waits on.
async fn commanded(
    hub: &crate::mcp::Hub,
    client: &Arc<Client>,
    call: &Value,
    bot: &str,
    input: &str,
    steps: crate::exec::Steps,
) -> Result<Value, (&'static str, String)> {
    let (lines, said) = std::sync::mpsc::sync_channel::<String>(COMMAND_LINES);
    let (sender, mut taken) = tokio::sync::mpsc::channel::<String>(1);
    // The script says its lines on a thread of its own, off any runtime
    // it could wait in: this one hands them on, and goes once either end
    // does, which ends the other's wait.
    std::thread::Builder::new()
        .name("exec-lines".into())
        .spawn(move || {
            while let Ok(line) = said.recv() {
                if sender.blocking_send(line).is_err() {
                    break;
                }
            }
        })
        .map_err(|e| ("exec_refused", e.to_string()))?;
    let base = json!({"bot": call["bot"], "turn": call["turn"], "call_id": call["call_id"]});
    // A line the command never got fails the call, whatever the script
    // said after it: dropping `taken` ends the script's lines too.
    let sent = async move {
        while let Some(text) = taken.recv().await {
            let mut line = base.clone();
            line["text"] = json!(text);
            if let Err(error) = client.request("call_output", line).await {
                return Err(error.to_string());
            }
        }
        Ok(())
    };
    let ran = crate::exec::streamed(hub, bot, input, running(call), steps, lines);
    let (answer, sent) = tokio::join!(ran, sent);
    if let Err(error) = sent {
        return Err((
            "exec_refused",
            format!("a line did not reach the command: {error}"),
        ));
    }
    answer.map_err(|e| ("exec_refused", e))
}

/// Answer a `browser` call in the host, whose browsers stay up between
/// calls, with the agent's gate judging what agent-browser asks to confirm.
async fn browse(client: &Arc<Client>, call: &Value) -> Result<Value, (&'static str, String)> {
    let bot = str_of(&call["bot"]);
    unreviewed(client, &bot, &Value::Null, BROWSER).await?;
    let steps = crate::exec::Steps::new(
        client.clone(),
        bot,
        call["turn"].as_i64().unwrap_or(0),
        str_of(&call["call_id"]),
    );
    let left = left(call).min(crate::browser::TIMEOUT);
    match tokio::time::timeout(left, crate::browser::answer(client, call, steps)).await {
        Ok(answer) => answer,
        Err(_) => Err(("timed_out", "the browser's commands ran out of time".into())),
    }
}

/// Whether an `automations` call only looks: it lists them or shows one,
/// and adds, removes and runs none.
fn looks(arguments: &Value) -> bool {
    ["add", "remove", "run"]
        .iter()
        .all(|key| arguments.get(key).is_none_or(Value::is_null))
}

/// Answer an `automations` call. An add, a removal or a run is judged by
/// its parts, each a step of the call under the tool it amounts to,
/// decided by the agent's daemon as that tool's call from the model would
/// be: any step refused refuses the call, with nothing added. A part that
/// touches only the agent itself, as waking it, is no step, and a look
/// runs unjudged, as reads do.
async fn automate(
    client: &Arc<Client>,
    call: &Value,
    me: &Path,
    store: &Path,
    socket: &Path,
    place: Place,
) -> Answer {
    let bot = str_of(&call["bot"]);
    let (parts, reviewed, known) = match looks(&call["arguments"]) {
        true => (Vec::new(), None, None),
        false => automation_parts(client, &bot, &call["arguments"]).await?,
    };
    // What it removes, runs or replaces is the definition its parts were
    // read from, or nothing: the tool refuses one that changed since.
    let mut call = call.clone();
    match reviewed {
        Some(reviewed) => call["arguments"][crate::trigger::REVIEWED] = json!(reviewed),
        None => {
            if let Some(arguments) = call["arguments"].as_object_mut() {
                arguments.remove(crate::trigger::REVIEWED);
            }
        }
    }
    let call = &call;
    // The callers read for its parts, still as the daemon has them when
    // no gate weighed it meanwhile.
    if parts.is_empty() {
        return answer(client, call, me, store, socket, place, known).await;
    }
    let steps = crate::exec::Steps::new(
        client.clone(),
        bot,
        call["turn"].as_i64().unwrap_or(0),
        str_of(&call["call_id"]),
    );
    let asked = std::time::Instant::now();
    let mut allowed = Vec::with_capacity(parts.len());
    for part in parts {
        let called = format!("{} ({})", part.what, part.tool);
        let facts = crate::exec::Facts {
            kind: part.kind,
            place: None,
            access: None,
        };
        match (steps.ask(part.tool, &called, part.arguments, facts, true)).await {
            Ok(step) => allowed.push(step),
            Err(refused) => {
                // Nothing of it was added, so the parts allowed before
                // never happened.
                for step in allowed {
                    steps.ran(step, true).await;
                }
                return Err(("automation_refused", refused));
            }
        }
    }
    // The daemon's clock for the call stood still while the gates weighed
    // it, so this one does too.
    let call = later(call, asked.elapsed());
    let answered = answer(client, &call, me, store, socket, place, None).await;
    for step in allowed {
        steps.ran(step, answered.is_err()).await;
    }
    answered
}

/// Answer a `follows` call, told to the agent's daemon first as one step
/// it records and never judges: a follow changes only what its agent
/// hears, as posting in the commons follows a thread, so a look and a
/// change alike run unasked, each kept in the audit trail, a change as a
/// write.
async fn follow(
    client: &Arc<Client>,
    call: &Value,
    me: &Path,
    store: &Path,
    socket: &Path,
    place: Place,
) -> Answer {
    let arguments = &call["arguments"];
    let given = |key: &str| arguments.get(key).is_some_and(|value| !value.is_null());
    let changes = (given("add") && arguments["test"] != true) || given("remove");
    let steps = crate::exec::Steps::new(
        client.clone(),
        str_of(&call["bot"]),
        call["turn"].as_i64().unwrap_or(0),
        str_of(&call["call_id"]),
    );
    let facts = crate::exec::Facts {
        kind: "agents",
        place: None,
        access: Some(if changes { "write" } else { "read" }),
    };
    let step = (steps.ask(FOLLOWS, FOLLOWS, arguments.clone(), facts, false))
        .await
        .map_err(|why| ("follow_refused", why))?;
    let answered = answer(client, call, me, store, socket, place, None).await;
    steps.ran(step, answered.is_err()).await;
    answered
}

/// One part of an automation that reaches past the agent asking: the step
/// it amounts to, under that tool's name and arguments.
#[derive(Debug, PartialEq)]
struct Part {
    tool: &'static str,
    /// What the part is, for a refusal to name.
    what: &'static str,
    /// Its kind in the audit trail.
    kind: &'static str,
    arguments: Value,
}

impl Part {
    /// Its `if` command, run where the automation runs it: in the agent's
    /// sandbox, or outside any for one the agent did not write.
    fn check(command: &str, folder: Option<&Path>, outside: bool) -> Part {
        let mut arguments = json!({"command": command});
        if let Some(folder) = folder {
            arguments["workdir"] = json!(folder);
        }
        if outside {
            arguments["sandbox_permissions"] = json!("require_escalated");
        }
        Part {
            tool: "shell",
            what: "its if command",
            kind: "shell",
            arguments,
        }
    }

    /// A message to another agent: each run's to the agent it wakes, or
    /// each run's answer to the agent it answers.
    fn message(to: &str, what: &'static str, message: &str) -> Part {
        Part {
            tool: "send_message",
            what,
            kind: "agents",
            arguments: json!({"to": to, "message": message}),
        }
    }
}

/// The parts of an `add` by the agent `me`: none for one that only wakes
/// it, else its `if` command as a `shell` call in its own sandbox, where it
/// runs at each fire, and a message to another agent as `send_message`.
fn added_parts(me: &str, add: &Value) -> Vec<Part> {
    let text = |key: &str| add[key].as_str().filter(|value| !value.is_empty());
    let message = text("message").unwrap_or_default();
    let mut parts = Vec::new();
    if let Some(command) = text("if") {
        parts.push(Part::check(command, None, false));
    }
    if let Some(to) = text("agent").filter(|to| *to != me) {
        parts.push(Part::message(to, "the agent it wakes", message));
    }
    parts
}

/// The parts of the automation `trigger` stands as, for a removal or run
/// of it by `caller`, as its add would have asked them: an `if` command
/// the caller did not write runs where its writer's do, outside the
/// caller's sandbox. The caller is who the automation pins, by id in its
/// store, not by name: another store sharing this HOME can have an agent
/// of the same name.
fn standing_parts(caller: &crate::trigger::Caller, trigger: &crate::trigger::Trigger) -> Vec<Part> {
    use crate::trigger::Writer;
    let ours = caller.store.as_deref() == Some(trigger.store_id.as_str());
    let mine = |id: i64| ours && caller.id == Some(id);
    let mut parts = Vec::new();
    if let Some(command) = &trigger.gate {
        let written = matches!(&trigger.gate_by, Some(Writer::Agent(_, by)) if mine(*by));
        parts.push(Part::check(command, trigger.dir.as_deref(), !written));
    }
    if !mine(trigger.bot_id) {
        parts.push(Part::message(
            &trigger.bot,
            "the agent it wakes",
            &trigger.message,
        ));
    }
    parts
}

/// The parts of an `automations` call by the agent `bot` that adds,
/// removes or runs one, each once: an add's own, and when it replaces one
/// that is not the agent's, that one's too; a removal of one that is not
/// the agent's, its parts; a run, the parts of the one it runs. Only a
/// removal, a run or a replacement reads the daemon, for who the agent is,
/// and with the parts comes the definition they were read from
/// ([`crate::trigger::Reviewed`]), which the call then acts on only as it
/// stands: one replaced, or added, while its parts were asked about is
/// not what was asked about.
async fn automation_parts(
    client: &Client,
    bot: &str,
    arguments: &Value,
) -> Result<(Vec<Part>, Option<crate::trigger::Reviewed>, Option<Callers>), (&'static str, String)>
{
    let named = |key: &str| arguments[key].as_str().filter(|name| !name.is_empty());
    let add = &arguments["add"];
    // The name an add replaces: its own, its agent's, or, run from the
    // agent's shell, the agent's that shell runs as.
    let replaced = |me: &[String]| {
        (add["name"].as_str())
            .or(add["agent"].as_str())
            .or(me.last().map(String::as_str))
            .unwrap_or(bot)
            .to_owned()
    };
    let (mut parts, acted, run) = match (add.is_object(), named("remove"), named("run")) {
        (true, ..) => (
            added_parts(bot, add),
            (add["replace"] == true).then_some(None),
            false,
        ),
        (false, Some(name), _) => (Vec::new(), Some(Some(name.to_owned())), false),
        (false, None, Some(name)) => (Vec::new(), Some(Some(name.to_owned())), true),
        _ => (Vec::new(), None, false),
    };
    let (mut reviewed, mut known) = (None, None);
    if let Some(name) = acted {
        // The names the agent acts as, its own and that of the agent a
        // side chat copies, and the id its automations know it by.
        let (record, caller) = callers(client, bot).await?;
        let mut me = vec![bot.to_owned()];
        if caller["name"] != bot {
            me.extend(caller["name"].as_str().map(str::to_owned));
        }
        let name = name.unwrap_or_else(|| replaced(&me));
        let caller_id = caller["bot_id"].as_i64();
        known = Some((record, caller));
        let caller = crate::trigger::Caller {
            id: caller_id,
            store: client.store().map(str::to_owned),
        };
        let places = crate::trigger::Places::home().map_err(|e| ("automation_refused", e))?;
        let standing = crate::trigger::standing(&places, &name, &caller);
        if let Some((trigger, mine)) = &standing
            && (run || !mine)
        {
            parts.extend(standing_parts(&caller, trigger));
        }
        reviewed = Some(crate::trigger::Reviewed {
            generation: standing.map(|(trigger, _)| trigger.generation),
            name,
        });
    }
    let mut once: Vec<Part> = Vec::with_capacity(parts.len());
    for part in parts {
        if !once.contains(&part) {
            once.push(part);
        }
    }
    Ok((once, reviewed, known))
}

/// Answer a `desktop` call in the host, with the agent's gate judging what
/// acts on the desktop.
async fn desktop(client: &Arc<Client>, call: &Value) -> Result<Value, (&'static str, String)> {
    let bot = str_of(&call["bot"]);
    unreviewed(client, &bot, &Value::Null, DESKTOP).await?;
    let steps = crate::exec::Steps::new(
        client.clone(),
        bot,
        call["turn"].as_i64().unwrap_or(0),
        str_of(&call["call_id"]),
    );
    let left = left(call).min(crate::desktop::TIMEOUT);
    match tokio::time::timeout(left, crate::desktop::answer(call, steps)).await {
        Ok(answer) => answer,
        Err(_) => Err(("timed_out", "the desktop's commands ran out of time".into())),
    }
}

/// Refuses `tool`, one Sonny gates, to `bot` when it acts outside a
/// sandbox no one reviews calls from. The sandbox is read from `inspect`,
/// which a `bots` listing leaves out; `bot_id`, when given, pins the bot.
/// The record it read, when it read one.
async fn unreviewed(
    client: &Client,
    bot: &str,
    bot_id: &Value,
    tool: &str,
) -> Result<Option<Value>, (&'static str, String)> {
    if !GATED.contains(&tool) {
        return Ok(None);
    }
    let inspected = client
        .request("inspect", json!({"bot": bot, "bot_id": bot_id}))
        .await
        .map_err(|e| ("caller_unknown", e.to_string()))?;
    match crate::approvals::may_run(&inspected, tool) {
        true => Ok(Some(inspected)),
        false => Err((
            "escalation_refused",
            format!(
                "{tool} acts outside your sandbox, and no one reviews calls for you; \
                 do without it"
            ),
        )),
    }
}

/// `call` with its time to answer moved `by` later.
fn later(call: &Value, by: Duration) -> Value {
    let mut call = call.clone();
    if let Some(expires) = call["expires_ms"].as_u64() {
        call["expires_ms"] = json!(expires.saturating_add(by.as_millis() as u64));
    }
    call
}

/// The time a call has left before the daemon gives up on it.
fn left(call: &Value) -> Duration {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let expires = call["expires_ms"].as_u64().unwrap_or(now);
    Duration::from_millis(expires.saturating_sub(now))
}

/// The time an `exec` script may run: the call's, less [`ANSWERING`] (at
/// most half of it), so a script run to its time limit answers with what
/// it did while the daemon still takes the answer.
fn running(call: &Value) -> Duration {
    let left = left(call);
    left - ANSWERING.min(left / 2)
}

/// The time kept back from a script's for its answer to reach the daemon.
const ANSWERING: Duration = Duration::from_secs(2);

/// Whether turn `turn` of `bot` has read outside content so far, so a fact
/// it saves may carry words no person wrote, as Codex leaves out of memory
/// the sessions that used MCP or web search. A turn whose history, or an
/// item of it, cannot be read counts as having read.
async fn read_outside(client: &Client, bot: &str, turn: i64) -> bool {
    let mut read = false;
    let walked = crate::said::walk(client, bot, turn, |_, entry| {
        // An item too large to read back may be what came in.
        read = entry["item"].is_null() || outside(&entry["item"]);
        read
    })
    .await;
    walked.is_err() || read
}

/// A history item that brought in outside content: a provider's own web
/// search or fetch, `web_fetch`, or an MCP server through `exec`, as any
/// provider stores the call.
fn outside(item: &Value) -> bool {
    let hosted = item["content"].as_array().is_some_and(|parts| {
        parts.iter().any(|part| {
            part["type"]
                .as_str()
                .is_some_and(|kind| kind == "server_tool_use" || kind.ends_with("_tool_result"))
        })
    });
    hosted
        || crate::responses(item)
            .iter()
            .any(|call| match call["type"].as_str() {
                Some("web_search_call") => true,
                Some("function_call") => {
                    call["namespace"] == "web"
                        || matches!(
                            call["name"].as_str(),
                            Some(
                                "web_fetch" | "web_search" | crate::exec::NAME | BROWSER | DESKTOP
                            )
                        )
                }
                _ => false,
            })
}

/// `bot`'s turn `turn`, as the daemon lists it, or null when it has none.
pub async fn running_turn(client: &Client, bot: &str, turn: i64) -> Result<Value, String> {
    let page = client
        .request(
            "turns",
            json!({"bot": bot, "after": turn - 1, "before": turn + 1, "limit": 1}),
        )
        .await
        .map_err(|e| e.to_string())?;
    Ok((page["turns"].get(0).filter(|t| t["turn"] == turn))
        .cloned()
        .unwrap_or(Value::Null))
}

/// The folder, model, effort and speed the turn `running` runs with: as
/// it started, which a bot's own change for a later turn, or the turn's
/// own choice, makes other than `record`'s. Without the turn, `record`'s.
/// No speed is standard, as the turn's shell has no AGENT_SPEED then.
pub fn as_running(
    running: &Value,
    record: &Value,
) -> (String, String, Option<String>, Option<String>) {
    let workspace = (running["workspace"].as_str())
        .or(record["workspace"].as_str())
        .unwrap_or("/");
    let model = match running["model"].as_str() {
        Some(model) => model.to_owned(),
        None => format!(
            "{}/{}",
            str_of(&record["provider"]),
            str_of(&record["model"])
        ),
    };
    let effort = match running.is_null() {
        false => running["effort"].as_str(),
        true => record["effort"].as_str(),
    };
    // A turn's own speed, else the bot's own.
    let speed = (running["speed"].as_str())
        .or(record["settings"]["speed"].as_str())
        .filter(|speed| *speed != "standard");
    (
        workspace.to_owned(),
        model,
        effort.map(str::to_owned),
        speed.map(str::to_owned),
    )
}

/// One call of Sonny's tools, run as the calling agent would run it, in
/// its folder, and given up when the call's time is up: [`in_process`]
/// here, else in `place`, a process's taken before the call was, or one
/// waited for here.
async fn answer(
    client: &Client,
    call: &Value,
    me: &Path,
    store: &Path,
    socket: &Path,
    place: Place,
    known: Option<Callers>,
) -> Answer {
    let bot = call["bot"].as_str().unwrap_or_default();
    let name = call["name"].as_str().unwrap_or_default();
    let turn = call["turn"].as_i64().unwrap_or(0);
    let arguments = &call["arguments"];
    // Whether a fact saved or a post written may carry outside words.
    let marks_outside = (name == MEMORY && arguments["save"].is_object())
        || (name == COMMONS && (arguments["post"].is_object() || arguments["reply"].is_object()));
    // What the call needs read of the daemon, asked at once: the caller,
    // its running turn, and whether that turn read outside content.
    let (callers, running, outside, pointer) = tokio::join!(
        async {
            match known {
                Some(known) => Ok(known),
                None => callers(client, bot).await,
            }
        },
        running_turn(client, bot, turn),
        async { marks_outside && read_outside(client, bot, turn).await },
        pointer(name, arguments),
    );
    let (record, caller) = callers?;
    // That bot, by its id, not one given its name since. `automate` has
    // seen to an automations call: a look needs no one to review it.
    if name != AUTOMATIONS {
        unreviewed(client, bot, &record["bot_id"], name).await?;
    }
    // As the calling turn runs, which keeps its folder and model when the
    // bot's own change for a turn after it.
    let running = running.map_err(|e| ("caller_unknown", e))?;
    let (workspace, model, effort, speed) = as_running(&running, &record);
    // Its folder, made again when it is a task's worktree removed with its
    // branch kept; gone, the call runs in the agent's state folder, and
    // its answer says so.
    let mut place = place;
    let folder = crate::restore::folder(
        client,
        &record,
        Path::new(&workspace),
        store,
        &str_of(&caller["name"]),
        &mut place,
    )
    .await;
    let ran_in = match &folder {
        crate::restore::Folder::There => PathBuf::from(&workspace),
        // The state folder its shell names, which its own settings keep:
        // a helper's is its lead's, not its maker's.
        crate::restore::Folder::Gone(_) => crate::restore::state_folder(client, &caller)
            .await
            .map(PathBuf::from)
            .ok_or((
                "tool_failed",
                format!(
                    "your folder {workspace} is gone, and Sonny could not make your state \
                     folder to run this in"
                ),
            ))?,
    };
    // A night's agent of the memory cleanup works for the cleanup: an open
    // cleanup is the cleanup's, whichever night's agent started it, so a
    // night that carries on one cut short changes it as its own.
    let automation = if call["name"] == MEMORY
        && running["request_id"]
            .as_str()
            .is_some_and(|r| r.starts_with(crate::cleanup::SENT_PREFIX))
        && let (Some(store_id), Some(home), Some(id)) = (
            client.store(),
            std::env::var_os("HOME").map(PathBuf::from),
            caller["bot_id"].as_i64(),
        )
        && crate::cleanup::night_of(&home, Some(store_id), &str_of(&caller["name"]), id)
    {
        Some(agent_client::memory::AGENT.to_owned())
    } else {
        None
    };
    let invocation = Invocation {
        bot: str_of(&caller["name"]),
        bot_id: caller["bot_id"].as_i64(),
        // The bot whose turn made the call, which a side chat's caller is
        // not: an ask's deadline looks for the call in its history.
        call_bot: bot.to_owned(),
        call_bot_id: record["bot_id"].as_i64(),
        turn: call["turn"].as_i64(),
        call: str_of(&call["call_id"]),
        folder: tokio::fs::canonicalize(&workspace)
            .await
            .unwrap_or_else(|_| PathBuf::from(&workspace)),
        pwd: ran_in.clone(),
        model,
        effort,
        speed,
        automation,
        pointer,
        store: Some(store.to_owned()),
        socket: Some(socket.to_owned()),
    };
    let mut arguments = arguments.clone();
    if name == MEMORY && arguments["save"].is_object() && outside {
        arguments["save"]["external"] = json!(true);
    }
    // A post is marked from the turn, never from what the agent says.
    if name == COMMONS {
        for key in ["post", "reply"] {
            if let Some(post) = arguments[key].as_object_mut() {
                post.remove("external");
                if outside {
                    post.insert("external".into(), json!(true));
                }
            }
        }
    }
    // A place among the processes Sonny runs for agents, within the call's
    // time: held until its work is done, as the programs it starts run in
    // it.
    let place = match place {
        Place::Process(place) => place,
        _ => tokio::time::timeout(
            left(call),
            crate::budget::processes().admit(&str_of(&caller["name"])),
        )
        .await
        .map_err(|_| {
            (
                "tool_unserved",
                "ran out of time waiting for one of Sonny's processes (sonny.tool_processes)"
                    .to_owned(),
            )
        })?,
    };
    let mut output = match in_process(name) {
        true => called_here(call, &invocation, &arguments, place).await?,
        false => {
            let _place = place;
            spawned(call, me, &invocation, &arguments).await?
        }
    };
    if name == COMMONS {
        output = invites_after(output, &invocation);
    }
    noted(name, bot, turn, &arguments, &output, store).await;
    if let crate::restore::Folder::Gone(why) = &folder {
        output = crate::restore::told(output, Path::new(&workspace), &ran_in, why);
    }
    Ok(output)
}

/// The record of the agent a call comes from, and of its caller: the
/// agent itself, or for a side chat forked with its agent's tools, the
/// agent it copies, whose tasks, windows and projects they are.
type Callers = (Value, Value);

/// [`Callers`] of `bot`, as the daemon has them now.
async fn callers(client: &Client, bot: &str) -> Result<Callers, (&'static str, String)> {
    let page = client
        .request("bots", json!({"name": bot, "limit": 1}))
        .await
        .map_err(|e| ("caller_unknown", e.to_string()))?;
    let record = page["bots"]
        .get(0)
        .filter(|record| record["name"] == bot)
        .ok_or(("caller_unknown", format!("{bot} is gone")))?;
    let caller = match crate::side_copy(record) {
        Some(source) => {
            let page = client
                .request("bots", json!({"name": source, "limit": 1}))
                .await
                .map_err(|e| ("caller_unknown", e.to_string()))?;
            page["bots"]
                .get(0)
                .filter(|found| {
                    found["name"] == source && found["bot_id"] == record["created_by_id"]
                })
                .cloned()
                .ok_or((
                    "caller_unknown",
                    format!("{source}, which {bot} copies, is gone"),
                ))?
        }
        None => record.clone(),
    };
    Ok((record.clone(), caller))
}

/// A task's pointer, for a start: it comes from here, where the commons'
/// words are kept between tasks, never read whole again by each start.
async fn pointer(name: &str, arguments: &Value) -> Option<String> {
    let (true, Some(home), Some(brief)) = (
        name == START,
        std::env::var_os("HOME"),
        arguments["brief"].as_str(),
    ) else {
        return None;
    };
    let brief = brief.to_owned();
    let line =
        tokio::task::spawn_blocking(move || crate::commons::pointer_line(Path::new(&home), &brief))
            .await
            .unwrap_or_default();
    Some(line)
}

/// Whether Sonny's tool `name` runs here, in the host, on a thread of its
/// own ([`called_here`]): every one [`answer`] runs but those that start
/// programs which must stop with their call, a task's setup and git,
/// which run in a process of their own.
fn in_process(name: &str) -> bool {
    !matches!(
        name,
        START
            | REMOVE
            | EXEC
            | BROWSER
            | DESKTOP
            | WORKFLOW
            | crate::reactions::TOOL
            | crate::problems::TOOL
    )
}

/// Run `call` here, as [`called`] runs it, on a thread and runtime of its
/// own: as its own process would, so what it waits on never holds the
/// host, and what it leaves running ends with its answer.
async fn called_here(
    call: &Value,
    invocation: &Invocation,
    arguments: &Value,
    place: crate::budget::Permit,
) -> Answer {
    let (name, invocation) = (str_of(&call["name"]), invocation.clone());
    let arguments = arguments.clone();
    worker(left(call), place, move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| ("tool_failed", e.to_string()))?
            .block_on(Reach::called(&invocation, &name, &arguments))
    })
    .await
}

/// Run `work` on a thread of its own in `place`, unless a pause stopped
/// its call first ([`First`]), answering within `time`. One cut short runs
/// to its end unseen, holding its place until then, as the programs it
/// starts still run in it.
async fn worker(
    time: Duration,
    place: crate::budget::Permit,
    work: impl FnOnce() -> Answer + Send + 'static,
) -> Answer {
    let first = FIRST.try_with(First::clone).ok();
    let ran = tokio::task::spawn_blocking(move || {
        let _place = place;
        match first.is_none_or(|first| first.take()) {
            true => work(),
            false => Err((PAUSED.0, PAUSED.1.to_owned())),
        }
    });
    tokio::time::timeout(time, ran)
        .await
        .map_err(|_| ("tool_unserved", "ran out of time".to_owned()))?
        .map_err(|e| ("tool_failed", e.to_string()))?
}

/// Run `call` as `sonny tool NAME`, in a process of its own in the agent's
/// folder, with its shell's variables.
async fn spawned(call: &Value, me: &Path, invocation: &Invocation, arguments: &Value) -> Answer {
    let mut command = tokio::process::Command::new(me);
    command
        .arg("tool")
        .arg(call["name"].as_str().unwrap_or_default())
        .current_dir(&invocation.pwd)
        .envs(invocation.env())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // A group of its own, so what it started stops with it.
        .process_group(0)
        .kill_on_drop(true);
    let env = invocation.env();
    for key in Invocation::ALL {
        if !env.iter().any(|(set, _)| set == key) {
            command.env_remove(key);
        }
    }
    if let Some(bin) = crate::agent_bin() {
        command.env("AGENT_BIN", bin);
    }
    let mut child = agent_client::process::spawn_tokio(&mut command)
        .map_err(|e| ("tool_failed", format!("{}: {e}", me.display())))?;
    let group = child.id().map(Group::new);
    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        let given = json!({"invocation": invocation, "arguments": arguments});
        let _ = stdin.write_all(given.to_string().as_bytes()).await;
    }
    let output = tokio::time::timeout(left(call), child.wait_with_output())
        .await
        .map_err(|_| ("tool_unserved", "ran out of time".to_owned()))?;
    // Answered: what it left running on purpose, as a lookout it started,
    // runs on.
    if let Some(group) = group {
        group.keep();
    }
    let output = output.map_err(|e| ("tool_failed", e.to_string()))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let said: Option<Value> = stdout
        .lines()
        .last()
        .and_then(|line| serde_json::from_str(line).ok());
    match said {
        Some(said) if said["output"].is_string() => Ok(str_of(&said["output"])),
        Some(said) if said["error"]["code"].is_string() => Err((
            code(said["error"]["code"].as_str().unwrap_or_default()),
            str_of(&said["error"]["detail"]),
        )),
        _ => Err((
            "tool_failed",
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        )),
    }
}

/// A commons post's answer without the `invite` a new thread holds, whose
/// invites the host sends once the post has answered: aiming them searches
/// every agent's turns for each of the thread's words, which the posting
/// agent need not wait on. It runs in the host, which outlives the call.
fn invites_after(output: String, invocation: &Invocation) -> String {
    let Ok(mut said) = serde_json::from_str::<Value>(&output) else {
        return output;
    };
    let Some(invite) = said.as_object_mut().and_then(|said| said.remove("invite")) else {
        return output;
    };
    if let (Some(home), Some(socket)) = (
        std::env::var_os("HOME").map(PathBuf::from),
        invocation.socket.clone(),
    ) {
        let (started, author, turn) = (said.clone(), invocation.bot.clone(), invocation.turn);
        tokio::spawn(async move {
            crate::commons::invite(&home, &socket, &started, (&author, turn), &invite).await;
        });
    }
    said.to_string()
}

/// What the host keeps between turns of a call it answered: what a turn's
/// end reads is noted here, in the host, from the call and its answer: a commons post or reply wrote
/// in its thread. News a commons call or a start addressed to an agent
/// whose follow the lookout had not taken yet is moved on from here,
/// where it outlives the call: the host's `commons::send_waiting` is
/// poked.
async fn noted(name: &str, bot: &str, turn: i64, arguments: &Value, output: &str, store: &Path) {
    if name == COMMONS || name == START {
        crate::commons::poke_waiting(store);
    }
    if name == COMMONS && (arguments["post"].is_object() || arguments["reply"].is_object()) {
        let said: Value = serde_json::from_str(output).unwrap_or_default();
        if let (Some(thread), Some(home)) = (said["thread"].as_str(), std::env::var_os("HOME")) {
            let opened = crate::turn_end::opened_on(arguments).map(str::to_owned);
            // It reads the thread: off the runtime, done before the answer
            // goes back.
            let (bot, thread) = (bot.to_owned(), thread.to_owned());
            let _ = tokio::task::spawn_blocking(move || {
                let opened = opened.as_deref();
                crate::turn_end::wrote(Path::new(&home), &bot, Some(turn), &thread, opened)
            })
            .await;
        }
    }
}

/// A call's process group, stopped when its answer is given up: out of
/// time, or its turn over, as the person interrupting a slow setup.
struct Group(u32);

/// The groups of the calls being answered, which `stop` ends.
static GROUPS: Mutex<Option<HashSet<u32>>> = Mutex::new(None);

impl Group {
    fn new(pid: u32) -> Group {
        GROUPS.lock().unwrap().get_or_insert_default().insert(pid);
        Group(pid)
    }

    /// Answered: the group runs on.
    fn keep(self) {
        if let Some(groups) = GROUPS.lock().unwrap().as_mut() {
            groups.remove(&self.0);
        }
        std::mem::forget(self);
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(groups) = GROUPS.lock().unwrap().as_mut() {
            groups.remove(&self.0);
        }
        kill(self.0);
    }
}

fn kill(group: u32) {
    // SAFETY: a signal to the group a call's process leads.
    unsafe { libc::kill(-(group as libc::pid_t), libc::SIGKILL) };
}

/// Stop every call still being answered, as a tool host that gives way to
/// another build's does, so none goes on behind it. Each was taken, so
/// that host answers that its outcome is unknown and never runs it again.
pub fn stop() {
    for group in GROUPS.lock().unwrap().take().unwrap_or_default() {
        kill(group);
    }
    crate::mcp::kill_all();
}

/// A tool's refusal `said`, coded `code`, unless it refuses a live
/// template, which is coded as one wherever it is written.
fn refused_as(code: &'static str, said: String) -> (&'static str, String) {
    let live = format!("{}: ", crate::template::REFUSED);
    match said.strip_prefix(&live) {
        Some(why) => (crate::template::REFUSED, why.to_owned()),
        None => (code, said),
    }
}

/// The error codes `sonny tool` answers with, as static names.
fn code(said: &str) -> &'static str {
    const CODES: [&str; 24] = [
        "not_in_folder",
        "no_caller",
        "invalid_arguments",
        "task_not_started",
        "depth_limit",
        "tasks_exist",
        "task_not_removed",
        "not_shown",
        "project_not_made",
        "no_store",
        "follow_refused",
        "automation_refused",
        "memory_refused",
        "margin_full",
        "margin_kind",
        "margin_note_too_long",
        "margin_unread",
        "live_template",
        "not_marked",
        "commons_refused",
        "ask_refused",
        "ask_close_refused",
        "unknown_tool",
        "tool_failed",
    ];
    CODES
        .into_iter()
        .find(|code| *code == said)
        .unwrap_or("tool_failed")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every call has a place at once.
    fn free(_: &Value, _: &str) -> Admitted {
        Admitted::Now(Place::Free)
    }

    #[test]
    fn a_call_ends_before_the_daemon_gives_up_on_it() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let call = |expires: u64| json!({"expires_ms": expires});
        let script = running(&call(now + 600_000));
        assert!(script <= Duration::from_secs(598) && script > Duration::from_secs(590));
        // A short call keeps half of its time for the answer.
        let script = running(&call(now + 2_000));
        assert!(script <= Duration::from_secs(1) && script > Duration::from_millis(900));
        assert_eq!(running(&json!({})), Duration::ZERO);
        // Every other wait is the call's whole time.
        assert!(left(&call(now + 600_000)) > Duration::from_secs(598));
    }

    #[test]
    fn a_task_and_a_project_are_titled_in_30_characters_and_a_brief_is_no_title() {
        let said = |tool: Value, field: &str| {
            tool["parameters"]["properties"][field]["description"]
                .as_str()
                .unwrap()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        let title = said(project(), "title");
        assert!(
            title.contains("in two or three words, 30 characters at most, as Tally invoices"),
            "{title}"
        );
        assert!("Tally invoices".chars().count() <= crate::title::WRITTEN);
        // A task's title is written by whoever starts it, apart from its
        // brief, and held to 30 characters by the schema and by Sonny, which
        // refuses an empty one too, naming why.
        let task = said(start(), "title");
        assert!(
            task.contains("Verb first, as Round half cents to even"),
            "{task}"
        );
        assert_eq!(
            start()["parameters"]["properties"]["title"]["maxLength"],
            30
        );
        assert!(
            start()["parameters"]["required"]
                .as_array()
                .unwrap()
                .contains(&json!("title"))
        );
        let brief = said(start(), "brief");
        assert!(
            !brief.contains("title") && !brief.contains("first line"),
            "{brief}"
        );
        assert!("Round half cents to even".chars().count() <= crate::title::WRITTEN);
    }

    #[test]
    fn a_tool_sonny_no_longer_answers_is_told_the_ones_it_does() {
        let said = unknown("triggers");
        assert!(said.starts_with("Sonny answers no tool triggers; the tools it answers now are "));
        assert!(said.contains("automations"), "{said}");
        assert!(!said.contains(" triggers,"), "{said}");
    }

    #[tokio::test]
    async fn a_call_that_ran_is_never_run_again_when_its_result_was_not_recorded() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let handed = Arc::new(AtomicUsize::new(0));
        let tries = handed.clone();
        // The daemon lists the call until it takes a result; the first two
        // results are lost to a store that could not write.
        let client = crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
            Some("tool_calls") if tries.load(Ordering::SeqCst) < 3 => json!({
                "calls": [{"bot": "b", "turn": 1, "call_id": "c1", "name": SHOW}],
                "next_after": null}),
            Some("tool_calls") => json!({"calls": [], "next_after": null}),
            Some("tool_result") if tries.fetch_add(1, Ordering::SeqCst) < 2 => {
                json!({"error": "storage", "detail": "disk I/O error"})
            }
            _ => json!({}),
        })
        .await;
        let serving: Serving = Default::default();
        let effects = Arc::new(AtomicUsize::new(0));
        let ran = effects.clone();
        let run = move |_call: Value, _: Place| {
            let ran = ran.clone();
            async move {
                ran.fetch_add(1, Ordering::SeqCst);
                Ok(json!("written"))
            }
        };
        let nudge = Arc::new(Notify::new());
        sweep(&client, &serving, &nudge, free, run.clone())
            .await
            .unwrap();
        // It runs and its result is handed in, and lost: the host is woken
        // to hand it in again soon, not at its next sweep.
        tokio::time::timeout(Duration::from_secs(5), nudge.notified())
            .await
            .expect("woken for the lost result");
        assert_eq!(handed.load(Ordering::SeqCst), 1);
        assert!(matches!(
            serving.lock().unwrap().jobs.values().next(),
            Some(Job::Answered(_))
        ));
        // Recording failed again: the result is still kept, and the call,
        // listed again, is not run again.
        assert!(
            sweep(&client, &serving, &nudge, free, run.clone())
                .await
                .unwrap()
        );
        assert_eq!(handed.load(Ordering::SeqCst), 2);
        assert_eq!(effects.load(Ordering::SeqCst), 1);
        // Taken at last, it is let go: one effect in all.
        assert!(!sweep(&client, &serving, &nudge, free, run).await.unwrap());
        assert_eq!(handed.load(Ordering::SeqCst), 3);
        assert!(serving.lock().unwrap().jobs.is_empty());
        assert_eq!(effects.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn calls_wait_in_the_daemon_until_a_place_frees_and_each_runs_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        // A thousand calls wait, more than four pages of the listing; two
        // places to run them in, and each call slow until let go.
        const CALLS: i64 = 1_000;
        let answered = Arc::new(Mutex::new(HashSet::<String>::new()));
        let (taken, most_listed) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let client = {
            let (answered, taken, most_listed) =
                (answered.clone(), taken.clone(), most_listed.clone());
            crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
                Some("tool_calls") => {
                    let after = asked["after"].as_i64().unwrap_or(0);
                    let limit = asked["limit"].as_i64().unwrap_or(256);
                    let answered = answered.lock().unwrap();
                    let calls: Vec<Value> = (after + 1..=CALLS)
                        .filter(|n| !answered.contains(&format!("c{n}")))
                        .take(limit as usize)
                        .map(|n| json!({"bot": "b", "turn": 1, "call_id": format!("c{n}"),
                            "name": "memory", "id": n}))
                        .collect();
                    most_listed.fetch_max(calls.len(), Ordering::SeqCst);
                    let last = calls.last().and_then(|call| call["id"].as_i64());
                    let more = last.is_some_and(|last| {
                        (last + 1..=CALLS).any(|n| !answered.contains(&format!("c{n}")))
                    });
                    json!({"calls": calls, "next_after": if more { json!(last) } else { Value::Null }})
                }
                Some("take_call") => {
                    taken.fetch_add(1, Ordering::SeqCst);
                    json!({})
                }
                // A result handed in again while the first is on its way,
                // as a look that starts meanwhile does, is refused as the
                // daemon refuses it; each call still runs once (`ran`).
                Some("tool_result") => {
                    match (answered.lock().unwrap()).insert(str_of(&asked["call_id"])) {
                        true => json!({}),
                        false => json!({"error": "call_already_answered"}),
                    }
                }
                _ => json!({}),
            })
            .await
        };
        let places = Arc::new(tokio::sync::Semaphore::new(2));
        let admit = {
            let places = places.clone();
            move |_: &Value, _: &str| match places.clone().try_acquire_owned() {
                Ok(place) => Admitted::Now(Place::Held(place)),
                Err(_) => {
                    let places = places.clone();
                    Admitted::Wait(Box::pin(async move {
                        Place::Held(places.acquire_owned().await.unwrap())
                    }))
                }
            }
        };
        let go = Arc::new(tokio::sync::Semaphore::new(0));
        let ran = Arc::new(AtomicUsize::new(0));
        // The calls running at once, and the most there ever were.
        let (running, most_running) =
            (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let run = {
            let (go, ran) = (go.clone(), ran.clone());
            let (running, most_running) = (running.clone(), most_running.clone());
            move |_call: Value, place: Place| {
                let (go, ran) = (go.clone(), ran.clone());
                let (running, most_running) = (running.clone(), most_running.clone());
                async move {
                    let _place = place;
                    most_running
                        .fetch_max(running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    go.acquire().await.unwrap().forget();
                    ran.fetch_add(1, Ordering::SeqCst);
                    running.fetch_sub(1, Ordering::SeqCst);
                    Ok(json!("noted"))
                }
            }
        };
        let serving: Serving = Default::default();
        let nudge = Arc::new(Notify::new());
        sweep(&client, &serving, &nudge, admit.clone(), run.clone())
            .await
            .unwrap();
        loop {
            // Only what has a place was taken; the rest wait in the daemon.
            let done = answered.lock().unwrap().len();
            // A call that ran and gave back its place may still be
            // handing in its result: the places, not the jobs, are two.
            assert!(taken.load(Ordering::SeqCst) <= ran.load(Ordering::SeqCst) + 2);
            assert!(most_running.load(Ordering::SeqCst) <= 2);
            if done == CALLS as usize {
                break;
            }
            let left = serving.lock().unwrap().left;
            go.add_permits(1);
            if left {
                // A place let go wakes the next look, while calls wait.
                tokio::time::timeout(Duration::from_secs(5), nudge.notified())
                    .await
                    .expect("a freed place woke no look");
            } else {
                // None waits: the last ones end on their own.
                while answered.lock().unwrap().len() == done {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
            sweep(&client, &serving, &nudge, admit.clone(), run.clone())
                .await
                .unwrap();
        }
        // Every call ran once, none was lost, and no look held more than a
        // page of the listing.
        assert_eq!(ran.load(Ordering::SeqCst), CALLS as usize);
        assert_eq!(taken.load(Ordering::SeqCst), CALLS as usize);
        assert!(most_listed.load(Ordering::SeqCst) <= 256);
    }

    #[tokio::test]
    async fn an_agent_found_waiting_for_a_place_takes_the_next_before_earlier_backlogs() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        // Two places, a share of one each: a's and b's backlogs are listed
        // first, c's one call last.
        let listed: Vec<Value> = (1..=20)
            .map(|n| ("a", n))
            .chain((1..=20).map(|n| ("b", n)))
            .chain([("c", 1)])
            .enumerate()
            .map(|(id, (bot, n))| {
                json!({"bot": bot, "turn": 1, "call_id": format!("{bot}{n}"),
                    "name": "memory", "id": id + 1})
            })
            .collect();
        let taken = Arc::new(Mutex::new(Vec::<String>::new()));
        let answered = Arc::new(Mutex::new(HashSet::<String>::new()));
        let client = {
            let (taken, answered) = (taken.clone(), answered.clone());
            crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
                Some("tool_calls") => {
                    let answered = answered.lock().unwrap();
                    let calls: Vec<&Value> = (listed.iter())
                        .filter(|call| !answered.contains(&str_of(&call["call_id"])))
                        .collect();
                    json!({"calls": calls, "next_after": null})
                }
                Some("take_call") => {
                    taken.lock().unwrap().push(str_of(&asked["call_id"]));
                    json!({})
                }
                Some("tool_result") => {
                    answered.lock().unwrap().insert(str_of(&asked["call_id"]));
                    json!({})
                }
                _ => json!({}),
            })
            .await
        };
        let budget: &'static crate::budget::Budget =
            Box::leak(Box::new(crate::budget::Budget::new(2)));
        let admit = move |_: &Value, owner: &str| match budget.try_admit(owner) {
            Ok(place) => Admitted::Now(Place::Process(place)),
            Err(_) => {
                let owner = owner.to_owned();
                Admitted::Wait(Box::pin(async move {
                    Place::Process(budget.admit(&owner).await)
                }))
            }
        };
        let go = Arc::new(tokio::sync::Semaphore::new(0));
        let run = {
            let go = go.clone();
            move |_call: Value, place: Place| {
                let go = go.clone();
                async move {
                    let _place = place;
                    go.acquire().await.unwrap().forget();
                    Ok(json!("noted"))
                }
            }
        };
        let serving: Serving = Default::default();
        let nudge = Arc::new(Notify::new());
        let took = |count: usize| {
            let taken = taken.clone();
            async move {
                while taken.lock().unwrap().len() < count {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        };
        sweep(&client, &serving, &nudge, admit, run.clone())
            .await
            .unwrap();
        // a and b hold the places; c waits behind them, first in line.
        took(2).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(*taken.lock().unwrap(), ["a1", "b1"]);
        // A browser command waits for a place after c did.
        let browsed = Arc::new(AtomicUsize::new(0));
        let browser = {
            let browsed = browsed.clone();
            tokio::spawn(async move {
                let place = budget.admit("x").await;
                browsed.fetch_add(1, Ordering::SeqCst);
                place
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        go.add_permits(1);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                nudge.notified().await;
                sweep(&client, &serving, &nudge, admit, run.clone())
                    .await
                    .unwrap();
                if tokio::time::timeout(Duration::from_millis(200), took(3))
                    .await
                    .is_ok()
                {
                    break;
                }
            }
        })
        .await
        .expect("a place given back goes to the next call");
        // The first place let go went to c, ahead of a's and b's backlogs
        // and of the browser command that came after it.
        assert_eq!(
            taken.lock().unwrap()[2],
            "c1",
            "{:?}",
            taken.lock().unwrap()
        );
        assert_eq!(browsed.load(Ordering::SeqCst), 0);
        browser.abort();
    }

    #[tokio::test]
    async fn a_call_that_runs_no_process_is_taken_while_its_agent_waits_for_a_place() {
        // Two places, held by a and b. c waits for one; its browser call,
        // which waits for its own place one command at a time, is taken now.
        let listed = json!([
            {"bot": "a", "turn": 1, "call_id": "a1", "name": "memory", "id": 1},
            {"bot": "b", "turn": 1, "call_id": "b1", "name": "memory", "id": 2},
            {"bot": "c", "turn": 1, "call_id": "c1", "name": "memory", "id": 3},
            {"bot": "c", "turn": 1, "call_id": "c2", "name": BROWSER, "id": 4},
        ]);
        let taken = Arc::new(Mutex::new(Vec::<String>::new()));
        let client = {
            let taken = taken.clone();
            crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
                Some("tool_calls") => json!({"calls": listed, "next_after": null}),
                Some("take_call") => {
                    taken.lock().unwrap().push(str_of(&asked["call_id"]));
                    json!({})
                }
                _ => json!({}),
            })
            .await
        };
        let budget: &'static crate::budget::Budget =
            Box::leak(Box::new(crate::budget::Budget::new(2)));
        let admit = move |_: &Value, owner: &str| match budget.try_admit(owner) {
            Ok(place) => Admitted::Now(Place::Process(place)),
            Err(_) => {
                let owner = owner.to_owned();
                Admitted::Wait(Box::pin(async move {
                    Place::Process(budget.admit(&owner).await)
                }))
            }
        };
        let run = |_call: Value, place: Place| async move {
            let _place = place;
            std::future::pending::<()>().await;
            Ok(json!("done"))
        };
        let serving: Serving = Default::default();
        let nudge = Arc::new(Notify::new());
        sweep(&client, &serving, &nudge, admit, run).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while taken.lock().unwrap().len() < 3 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the browser call is taken");
        assert_eq!(*taken.lock().unwrap(), ["a1", "b1", "c2"]);
        // c still waits for the place its process call needs.
        assert!(matches!(
            serving.lock().unwrap().reserved.get("c"),
            Some(Reserved::Waiting(_))
        ));
    }

    #[tokio::test]
    async fn a_call_counts_in_the_share_of_the_agent_its_record_says_it_copies() {
        let client = crate::tests::daemon_answering(|asked| match asked["name"].as_str() {
            // A side chat of shop, made by it, expiring.
            Some("shop.side-ab12") => json!({"bots": [{"name": "shop.side-ab12",
                "created_by": "shop", "expire_ms": 1}]}),
            // A task only named like one.
            Some("shop.side-feed1") => json!({"bots": [{"name": "shop.side-feed1",
                "created_by": "lead"}]}),
            _ => json!({"bots": []}),
        })
        .await;
        assert_eq!(
            owner_of(&client, &json!({"bot": "shop.side-ab12"})).await,
            "shop"
        );
        assert_eq!(
            owner_of(&client, &json!({"bot": "shop.side-feed1"})).await,
            "shop.side-feed1"
        );
        assert_eq!(owner_of(&client, &json!({"bot": "shop"})).await, "shop");
    }

    #[tokio::test]
    async fn a_call_taken_before_a_restart_is_answered_unknown_and_never_run_again() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        // The daemon lists two calls: c1 a host took before it restarted,
        // c2 none took. It records what each is answered.
        let answers = Arc::new(Mutex::new(Vec::<Value>::new()));
        let answered = answers.clone();
        let client = crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
            Some("tool_calls") if answered.lock().unwrap().len() < 2 => json!({"calls": [
                {"bot": "b", "turn": 1, "call_id": "c1", "name": EXEC},
                {"bot": "b", "turn": 1, "call_id": "c2", "name": EXEC}],
                "next_after": null}),
            Some("tool_calls") => json!({"calls": [], "next_after": null}),
            Some("take_call") if asked["call_id"] == "c1" => {
                json!({"error": "call_taken", "detail": "taken"})
            }
            Some("tool_result") => {
                answered.lock().unwrap().push(asked.clone());
                json!({})
            }
            _ => json!({}),
        })
        .await;
        let serving: Serving = Default::default();
        let effects = Arc::new(Mutex::new(Vec::<String>::new()));
        let ran = effects.clone();
        let run = move |call: Value, _: Place| {
            let ran = ran.clone();
            async move {
                ran.lock().unwrap().push(str_of(&call["call_id"]));
                Ok(json!("written"))
            }
        };
        let nudge = Arc::new(Notify::new());
        let swept = Arc::new(AtomicUsize::new(0));
        while answers.lock().unwrap().len() < 2 && swept.fetch_add(1, Ordering::SeqCst) < 50 {
            sweep(&client, &serving, &nudge, free, run.clone())
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // c2 ran once; c1 never ran, and is answered that its outcome is
        // unknown.
        assert_eq!(*effects.lock().unwrap(), ["c2"]);
        let answers = answers.lock().unwrap();
        let of = |id: &str| {
            answers
                .iter()
                .find(|a| a["call_id"] == id)
                .cloned()
                .unwrap()
        };
        assert_eq!(of("c1")["error"]["code"], "tool_outcome_unknown");
        assert_eq!(of("c2")["output"], "written");
    }

    #[tokio::test]
    async fn a_call_whose_result_was_taken_while_the_calls_were_listed_does_not_run_again() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let took = Arc::new(AtomicBool::new(false));
        let (taken, listing) = (took.clone(), Arc::new(AtomicUsize::new(0)));
        let finish = Arc::new(Notify::new());
        let release = finish.clone();
        // The daemon lists the call until its result is taken. The second
        // sweep's listing names it on its first page and lets it finish;
        // its later pages come only once the result is taken.
        let client = crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
            Some("tool_calls") if asked["after"] == 0 && !taken.load(Ordering::SeqCst) => {
                if listing.fetch_add(1, Ordering::SeqCst) == 1 {
                    release.notify_one();
                    return json!({"calls": [{"bot": "b", "turn": 1, "call_id": "c1",
                        "name": EXEC}], "next_after": 1});
                }
                json!({"calls": [{"bot": "b", "turn": 1, "call_id": "c1", "name": EXEC}],
                    "next_after": null})
            }
            Some("tool_calls") if asked["after"] != 0 && !taken.load(Ordering::SeqCst) => {
                std::thread::sleep(Duration::from_millis(1));
                json!({"calls": [], "next_after": 1})
            }
            Some("tool_calls") => json!({"calls": [], "next_after": null}),
            Some("tool_result") => {
                taken.store(true, Ordering::SeqCst);
                json!({})
            }
            _ => json!({}),
        })
        .await;
        let serving: Serving = Default::default();
        let effects = Arc::new(AtomicUsize::new(0));
        let (ran, finished) = (effects.clone(), finish.clone());
        let run = move |_call: Value, _: Place| {
            let (ran, finished) = (ran.clone(), finished.clone());
            async move {
                // The write happens as the call starts; the first waits to
                // end until the listing that crosses it is under way.
                if ran.fetch_add(1, Ordering::SeqCst) == 0 {
                    finished.notified().await;
                }
                Ok(json!("written"))
            }
        };
        let nudge = Arc::new(Notify::new());
        sweep(&client, &serving, &nudge, free, run.clone())
            .await
            .unwrap();
        // Read across the call's end: its first page names it, and its
        // result is taken before the listing is read to its end.
        sweep(&client, &serving, &nudge, free, run.clone())
            .await
            .unwrap();
        assert!(took.load(Ordering::SeqCst));
        assert!(serving.lock().unwrap().jobs.is_empty());
        sweep(&client, &serving, &nudge, free, run).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(effects.load(Ordering::SeqCst), 1);
        // Once a listing begun after it has been read, it is forgotten.
        assert!(serving.lock().unwrap().retired.is_empty());
    }

    /// A host whose daemon lists `listed`, each taken as it asks and run
    /// until it is stopped.
    async fn listing(listed: Value) -> (Arc<Client>, Serving, Arc<Notify>) {
        let client = crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
            Some("tool_calls") => json!({"calls": listed, "next_after": null}),
            _ => json!({}),
        })
        .await;
        (client, Default::default(), Arc::new(Notify::new()))
    }

    /// Run a call until it is stopped, as a script that never listens.
    fn waits(_: Value, _: Place) -> std::future::Pending<Result<Value, (&'static str, String)>> {
        std::future::pending()
    }

    #[tokio::test]
    async fn an_ask_to_yield_a_call_taken_after_it_reaches_its_script() {
        let key = (41, "setup".to_owned());
        let (client, serving, nudge) = listing(json!([{"bot": "b", "turn": 41,
            "call_id": "setup", "name": EXEC}]))
        .await;
        // Asked between its start and its take: its script yields once it
        // listens.
        serving.lock().unwrap().ask_yield(key.clone());
        assert!(!crate::exec::asked_early(&key));
        sweep(&client, &serving, &nudge, free, waits).await.unwrap();
        assert!(crate::exec::asked_early(&key));
        assert!(serving.lock().unwrap().asked.is_empty());
        // Its turn's end lets the ask go with the call.
        serving.lock().unwrap().finish(41);
        assert!(!crate::exec::asked_early(&key));
    }

    #[tokio::test]
    async fn a_call_listed_as_asked_to_yield_yields_once_taken_again() {
        let key = (42, "setup".to_owned());
        let (client, serving, nudge) = listing(json!([{"bot": "b", "turn": 42,
            "call_id": "setup", "name": EXEC, "yield_asked": true}]))
        .await;
        // The ask was read before the connection dropped: the listing
        // after says it still stands.
        sweep(&client, &serving, &nudge, free, waits).await.unwrap();
        assert!(crate::exec::asked_early(&key));
        serving.lock().unwrap().stop(&key);
        assert!(!crate::exec::asked_early(&key));
    }

    #[tokio::test]
    async fn an_ask_for_a_call_this_host_never_takes_is_let_go() {
        let (client, serving, nudge) = listing(json!([])).await;
        // Another host's call, and one whose turn ended before it was
        // taken: neither is on the listing.
        let (theirs, cancelled) = ((43, "theirs".to_owned()), (44, "setup".to_owned()));
        serving.lock().unwrap().ask_yield(theirs.clone());
        serving.lock().unwrap().ask_yield(cancelled.clone());
        serving.lock().unwrap().finish(44);
        assert!(!crate::exec::asked_early(&theirs) && !crate::exec::asked_early(&cancelled));
        // Kept until a listing begun after says neither waits here.
        sweep(&client, &serving, &nudge, free, waits).await.unwrap();
        assert!(serving.lock().unwrap().asked.is_empty());
        assert!(!crate::exec::asked_early(&theirs) && !crate::exec::asked_early(&cancelled));
    }

    #[tokio::test]
    async fn a_call_of_a_turn_that_ended_while_the_calls_were_listed_does_not_start() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let serving: Serving = Default::default();
        let listings = Arc::new(AtomicUsize::new(0));
        let (held, listed) = (serving.clone(), listings.clone());
        // The turn's first call runs here; while the next listing is read,
        // the turn ends, and the listing names its next call, which the
        // daemon had moved on to.
        let client = crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
            Some("tool_calls") => match listed.fetch_add(1, Ordering::SeqCst) {
                0 => json!({"calls": [{"bot": "b", "turn": 1, "call_id": "c1", "name": EXEC}],
                    "next_after": null}),
                1 => {
                    held.lock().unwrap().finish(1);
                    json!({"calls": [{"bot": "b", "turn": 1, "call_id": "c2", "name": EXEC}],
                        "next_after": null})
                }
                _ => json!({"calls": [], "next_after": null}),
            },
            _ => json!({}),
        })
        .await;
        let started = Arc::new(Mutex::new(Vec::<String>::new()));
        let starts = started.clone();
        let run = move |call: Value, _: Place| {
            starts.lock().unwrap().push(str_of(&call["call_id"]));
            async move {
                std::future::pending::<()>().await;
                Ok(json!("never"))
            }
        };
        let nudge = Arc::new(Notify::new());
        sweep(&client, &serving, &nudge, free, run.clone())
            .await
            .unwrap();
        sweep(&client, &serving, &nudge, free, run.clone())
            .await
            .unwrap();
        assert_eq!(*started.lock().unwrap(), ["c1"]);
        assert!(serving.lock().unwrap().jobs.is_empty());
        // A listing begun after the end lets the turn go.
        sweep(&client, &serving, &nudge, free, run).await.unwrap();
        assert!(serving.lock().unwrap().ended.is_empty());
    }

    #[tokio::test]
    async fn a_pause_stops_what_calls_run_and_starts_none_until_work_resumes() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let client = crate::tests::daemon_answering(|asked| match asked["op"].as_str() {
            Some("tool_calls") => json!({
                "calls": [{"bot": "b", "turn": 1, "call_id": "c1", "name": EXEC}],
                "next_after": null}),
            _ => json!({}),
        })
        .await;
        let server = Server {
            nudge: Arc::new(Notify::new()),
            serving: Default::default(),
            store: PathBuf::new(),
            socket: PathBuf::new(),
        };
        // A script that reads slowly, then writes.
        let (read, written) = (Arc::new(Notify::new()), Arc::new(AtomicUsize::new(0)));
        let (reading, writes) = (read.clone(), written.clone());
        let run = move |_call: Value, _: Place| {
            let (reading, writes) = (reading.clone(), writes.clone());
            async move {
                reading.notify_one();
                tokio::time::sleep(Duration::from_millis(200)).await;
                writes.fetch_add(1, Ordering::SeqCst);
                Ok(json!("written"))
            }
        };
        sweep(&client, &server.serving, &server.nudge, free, run.clone())
            .await
            .unwrap();
        // Paused during the read: the write never comes.
        read.notified().await;
        server.event(&json!({"event": "paused", "pause": {"reason": "stop"}}));
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(written.load(Ordering::SeqCst), 0);
        // While it holds, a waiting call doesn't start.
        sweep(&client, &server.serving, &server.nudge, free, run.clone())
            .await
            .unwrap();
        assert!(server.serving.lock().unwrap().jobs.is_empty());
        // Once work resumes it does.
        server.event(&json!({"event": "resumed", "pause": {"reason": "stop"}}));
        sweep(&client, &server.serving, &server.nudge, free, run.clone())
            .await
            .unwrap();
        assert_eq!(server.serving.lock().unwrap().jobs.len(), 1);
        // A resume the events never carried, as while their connection was
        // down, is read from that connection's greeting when it is made
        // again.
        server.event(&json!({"event": "paused", "pause": {"reason": "stop"}}));
        sweep(&client, &server.serving, &server.nudge, free, run.clone())
            .await
            .unwrap();
        assert!(server.serving.lock().unwrap().jobs.is_empty());
        server.connected(&client);
        sweep(&client, &server.serving, &server.nudge, free, run)
            .await
            .unwrap();
        assert_eq!(server.serving.lock().unwrap().jobs.len(), 1);
    }

    /// A save run in the host as [`answer`] runs one, paused once it waits
    /// for its place, which another agent holds, while `held`, or else once
    /// its worker began; the place frees after. How many times it wrote,
    /// what the daemon was answered, and what the host keeps for the call.
    async fn a_save_paused(held: bool) -> (usize, Vec<Value>, Option<Value>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let answered = Arc::new(Mutex::new(Vec::new()));
        let client = {
            let answered = answered.clone();
            crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
                Some("tool_calls") => json!({
                    "calls": [{"bot": "b", "turn": 1, "call_id": "c1", "name": MEMORY}],
                    "next_after": null}),
                Some("tool_result") => {
                    answered.lock().unwrap().push(asked.clone());
                    json!({})
                }
                _ => json!({}),
            })
            .await
        };
        let server = Server {
            nudge: Arc::new(Notify::new()),
            serving: Default::default(),
            store: PathBuf::new(),
            socket: PathBuf::new(),
        };
        let budget: &'static crate::budget::Budget =
            Box::leak(Box::new(crate::budget::Budget::new(1)));
        let other = held.then(|| budget.try_admit("other").unwrap());
        let (waiting, began) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let written = Arc::new(AtomicUsize::new(0));
        let run = {
            let (waiting, began, written) = (waiting.clone(), began.clone(), written.clone());
            move |_call: Value, _: Place| {
                let (waiting, began, written) = (waiting.clone(), began.clone(), written.clone());
                async move {
                    waiting.notify_one();
                    let place = budget.admit("b").await;
                    worker(Duration::from_secs(5), place, move || {
                        began.notify_one();
                        std::thread::sleep(Duration::from_millis(200));
                        written.fetch_add(1, Ordering::SeqCst);
                        Ok("saved".to_owned())
                    })
                    .await
                    .map(Value::String)
                }
            }
        };
        sweep(&client, &server.serving, &server.nudge, free, run)
            .await
            .unwrap();
        match held {
            true => waiting.notified().await,
            false => began.notified().await,
        }
        server.event(&json!({"event": "paused", "pause": {"reason": "stop"}}));
        drop(other);
        tokio::time::sleep(Duration::from_millis(400)).await;
        let kept = match server
            .serving
            .lock()
            .unwrap()
            .jobs
            .get(&(1, "c1".to_owned()))
        {
            Some(Job::Answered(asked)) => Some(asked.clone()),
            _ => None,
        };
        let answered = answered.lock().unwrap().clone();
        (written.load(Ordering::SeqCst), answered, kept)
    }

    #[tokio::test]
    async fn a_pause_lets_a_call_running_in_the_host_end_and_answer() {
        // Paused once its work began: it still writes, and says so, never
        // that Sonny stopped it.
        let (written, answered, _) = a_save_paused(false).await;
        assert_eq!(written, 1);
        assert_eq!(answered.len(), 1, "{answered:?}");
        assert_eq!(answered[0]["output"], "saved");
    }

    #[tokio::test]
    async fn a_pause_stops_a_call_for_the_host_still_waiting_for_its_place() {
        // Paused before its place freed: it never begins, and is answered
        // that the pause stopped it.
        let (written, answered, kept) = a_save_paused(true).await;
        assert_eq!(written, 0);
        assert!(
            answered.iter().all(|asked| asked["output"].is_null()),
            "{answered:?}"
        );
        assert_eq!(kept.unwrap()["error"]["code"], PAUSED.0);
    }

    #[tokio::test]
    async fn a_call_out_of_time_keeps_its_place_until_its_work_ends() {
        let budget: &'static crate::budget::Budget =
            Box::leak(Box::new(crate::budget::Budget::new(1)));
        let place = budget.try_admit("b").unwrap();
        let (end, ends) = std::sync::mpsc::channel::<()>();
        let said = worker(Duration::from_millis(50), place, move || {
            ends.recv().ok();
            Ok("done".to_owned())
        })
        .await;
        assert_eq!(said.map_err(|(code, _)| code), Err("tool_unserved"));
        // Answered, but still at work: its place is held, so no other
        // program starts in it.
        assert!(budget.try_admit("c").is_err());
        end.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), budget.admit("c"))
            .await
            .expect("its place frees once its work ends");
    }

    #[tokio::test]
    async fn a_pause_stops_a_script_s_tool_calls_even_one_answered_right_after_it() {
        use crate::config_file::McpServer;
        let dir = std::env::temp_dir().join(format!("sonny-pause-exec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (log, gate) = (dir.join("calls"), dir.join("go"));
        let reached = || std::fs::read_to_string(&log).unwrap_or_default();
        // A server that notes each call as it arrives; its slow read
        // answers once the test lets it.
        let server = McpServer {
            command: Some("python3".into()),
            args: vec![concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/mcp_server.py").into()],
            env: [("MCP_CALLS".to_owned(), log.display().to_string())].into(),
            enabled: true,
            ..McpServer::default()
        };
        let hub = crate::mcp::Hub::new(Some(dir.join("mcp")));
        hub.configure(&[("test".to_owned(), server)].into()).await;
        // A script that reads slowly, then keeps a note and writes, each
        // tried whatever the one before said.
        let input = format!(
            "await tools.mcp__test__slow({{until: {}}});\n\
             try {{ store('note', 1); }} catch (e) {{}}\n\
             await tools.mcp__test__echo({{text: 'written'}});\ntext('done');",
            serde_json::to_string(&gate.display().to_string()).unwrap()
        );
        let client = crate::tests::daemon_answering(|asked| match asked["op"].as_str() {
            Some("tool_calls") => json!({
                "calls": [{"bot": "b", "turn": 1, "call_id": "c1", "name": EXEC}],
                "next_after": null}),
            _ => json!({}),
        })
        .await;
        let server = Server {
            nudge: Arc::new(Notify::new()),
            serving: Default::default(),
            store: PathBuf::new(),
            socket: PathBuf::new(),
        };
        let run = {
            let (hub, dir, input) = (hub.clone(), dir.clone(), input.clone());
            move |_call: Value, _: Place| {
                let (hub, dir, input) = (hub.clone(), dir.clone(), input.clone());
                async move {
                    crate::exec::run(&hub, Some(&dir), "b", &input, Duration::from_secs(30), None)
                        .await
                        .map_err(|e| ("exec_refused", e))
                }
            }
        };
        sweep(&client, &server.serving, &server.nudge, free, run.clone())
            .await
            .unwrap();
        // The read reaches the server, and the script waits on it.
        let started = std::time::Instant::now();
        while reached() != "slow\n" {
            assert!(started.elapsed() < Duration::from_secs(20), "{}", reached());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Paused during the read, which answers the moment after.
        server.event(&json!({"event": "paused", "pause": {"reason": "stop"}}));
        std::fs::write(&gate, "").unwrap();
        // Long enough for the read's answer to come back and a script that
        // went on to write.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(reached(), "slow\n");
        assert!(!dir.join("store").join("b.json").exists());
        {
            let calls = server.serving.lock().unwrap();
            let key = (1, "c1".to_owned());
            let Some(Job::Answered(answered)) = calls.jobs.get(&key) else {
                panic!("the call is answered");
            };
            assert_eq!(answered["error"]["code"], PAUSED.0);
        }
        // While the pause holds, the call listed again starts nothing.
        sweep(&client, &server.serving, &server.nudge, free, run)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(reached(), "slow\n");
        hub.stop().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_call_stopped_while_the_calls_were_listed_does_not_start_again() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let serving: Serving = Default::default();
        let listings = Arc::new(AtomicUsize::new(0));
        let (held, listed) = (serving.clone(), listings.clone());
        // A pause, and a resume, while the listing is read: it names a call
        // the pause stopped.
        let client = crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
            Some("tool_calls") => {
                if listed.fetch_add(1, Ordering::SeqCst) == 1 {
                    pause(&held, true);
                    pause(&held, false);
                }
                json!({"calls": [{"bot": "b", "turn": 1, "call_id": "c1", "name": EXEC}],
                    "next_after": null})
            }
            _ => json!({}),
        })
        .await;
        let ran = Arc::new(AtomicUsize::new(0));
        let runs = ran.clone();
        let run = move |_call: Value, _: Place| {
            let runs = runs.clone();
            async move {
                runs.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(5)).await;
                Ok(json!("written"))
            }
        };
        let nudge = Arc::new(Notify::new());
        sweep(&client, &serving, &nudge, free, run.clone())
            .await
            .unwrap();
        while ran.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        // The pause stops it; the listing read across the pause starts
        // nothing, and the host looks again soon.
        sweep(&client, &serving, &nudge, free, run).await.unwrap();
        assert!(matches!(
            serving.lock().unwrap().jobs.values().next(),
            None | Some(Job::Answered(_))
        ));
        tokio::time::timeout(Duration::from_secs(1), nudge.notified())
            .await
            .expect("woken to look again");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(ran.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_call_a_pause_stops_is_answered_so_it_does_not_run_again_after() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        // A turn parked on the call: the daemon lists it until it is
        // answered, and a pause does not answer it.
        let answered = Arc::new(Mutex::new(None::<Value>));
        let took = answered.clone();
        let client = crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
            Some("tool_calls") if took.lock().unwrap().is_none() => json!({
                "calls": [{"bot": "b", "turn": 1, "call_id": "c1", "name": EXEC}],
                "next_after": null}),
            Some("tool_calls") => json!({"calls": [], "next_after": null}),
            Some("tool_result") => {
                *took.lock().unwrap() = Some(asked.clone());
                json!({})
            }
            _ => json!({}),
        })
        .await;
        let server = Server {
            nudge: Arc::new(Notify::new()),
            serving: Default::default(),
            store: PathBuf::new(),
            socket: PathBuf::new(),
        };
        let (ran, runs) = (Arc::new(AtomicUsize::new(0)), Arc::new(Notify::new()));
        let (count, started) = (ran.clone(), runs.clone());
        let run = move |_call: Value, _: Place| {
            let (count, started) = (count.clone(), started.clone());
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                started.notify_one();
                tokio::time::sleep(Duration::from_secs(5)).await;
                Ok(json!("written"))
            }
        };
        sweep(&client, &server.serving, &server.nudge, free, run.clone())
            .await
            .unwrap();
        runs.notified().await;
        server.event(&json!({"event": "paused", "pause": {"reason": "stop"}}));
        server.event(&json!({"event": "resumed", "pause": {"reason": "stop"}}));
        // The sweep after the resume hands in why it stopped, and does not
        // run it again.
        sweep(&client, &server.serving, &server.nudge, free, run.clone())
            .await
            .unwrap();
        sweep(&client, &server.serving, &server.nudge, free, run)
            .await
            .unwrap();
        assert_eq!(ran.load(Ordering::SeqCst), 1);
        let answer = answered.lock().unwrap().clone().expect("answered");
        assert_eq!(answer["error"]["code"], "daemon_paused");
        assert_eq!(answer["call_id"], "c1");
        assert!(server.serving.lock().unwrap().jobs.is_empty());
    }

    /// A stand-in daemon that answers its one connection with `answer`
    /// until `cut` is notified, then drops it, as a daemon gone or one
    /// that closed the connection does.
    async fn cut_off(
        answer: impl Fn(&Value) -> Value + Send + 'static,
        cut: Arc<Notify>,
    ) -> (Arc<Client>, agent_client::Events) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let dir = std::env::temp_dir().join(crate::unique("sonny-cut-off"));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("agent.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let ready = json!({"event": "ready", "protocol": agent_client::PROTOCOL});
            write
                .write_all(format!("{ready}\n").as_bytes())
                .await
                .unwrap();
            let mut lines = BufReader::new(read).lines();
            loop {
                let line = tokio::select! {
                    line = lines.next_line() => line,
                    () = cut.notified() => return,
                };
                let Ok(Some(line)) = line else { return };
                let asked: Value = serde_json::from_str(&line).unwrap();
                let answered = json!({"id": asked["id"], "result": answer(&asked)});
                let _ = write.write_all(format!("{answered}\n").as_bytes()).await;
            }
        });
        Client::connect(&socket).await.unwrap()
    }

    #[tokio::test]
    async fn a_script_whose_connection_is_lost_is_taken_again_on_the_next() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        // A script whose step waits on the connection it was answered
        // over, as one kept in a journal does once that is gone.
        let (runs, stopped) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let started = Arc::new(Notify::new());
        let run = {
            let (runs, stopped, started) = (runs.clone(), stopped.clone(), started.clone());
            move |_call: Value, _: Place| {
                runs.fetch_add(1, Ordering::SeqCst);
                started.notify_one();
                let stop = Stopped(stopped.clone());
                async move {
                    let _stop = stop;
                    std::future::pending().await
                }
            }
        };
        let listing = |asked: &Value| match asked["op"].as_str() {
            Some("tool_calls") => json!({
                "calls": [{"bot": "b", "turn": 1, "call_id": "c1", "name": EXEC}],
                "next_after": null}),
            _ => json!({}),
        };
        let serving: Serving = Arc::new(Mutex::new(Calls {
            journals: Some(PathBuf::from("/nonexistent")),
            ..Default::default()
        }));
        let nudge = Arc::new(Notify::new());
        // The host's connection drops while the script runs; its events'
        // connection, which says nothing, stays.
        let cut = Arc::new(Notify::new());
        let (client, mut events) = cut_off(listing, cut.clone()).await;
        let answering = tokio::spawn({
            let (serving, nudge, run) = (serving.clone(), nudge.clone(), run.clone());
            async move { answer_over(&client, &mut events, &serving, &nudge, run, || {}).await }
        });
        started.notified().await;
        cut.notify_one();
        tokio::time::timeout(Duration::from_secs(5), answering)
            .await
            .expect("the lost connection is noticed at once")
            .unwrap();
        // The script was stopped and let go, unanswered.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(stopped.load(Ordering::SeqCst), 1);
        assert!(serving.lock().unwrap().jobs.is_empty());
        // The next connection takes it again.
        let (client, mut events) = cut_off(listing, Arc::new(Notify::new())).await;
        tokio::spawn({
            let serving = serving.clone();
            async move { answer_over(&client, &mut events, &serving, &nudge, run, || {}).await }
        });
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .expect("the script is taken again");
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    /// Counts a script stopped, as its run is dropped.
    struct Stopped(Arc<std::sync::atomic::AtomicUsize>);
    impl Drop for Stopped {
        fn drop(&mut self) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn losing_the_events_stops_what_calls_run_until_a_greeting_says_go_on() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let answered = Arc::new(Mutex::new(Vec::<Value>::new()));
        let took = answered.clone();
        let client = crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
            Some("tool_calls") => json!({
                "calls": [{"bot": "b", "turn": 1, "call_id": "c1", "name": EXEC}],
                "next_after": null}),
            Some("tool_result") => {
                took.lock().unwrap().push(asked.clone());
                json!({})
            }
            _ => json!({}),
        })
        .await;
        let server = Server {
            nudge: Arc::new(Notify::new()),
            serving: Default::default(),
            store: PathBuf::new(),
            socket: PathBuf::new(),
        };
        let (written, wrote) = (Arc::new(AtomicUsize::new(0)), Arc::new(Notify::new()));
        let (writes, reading) = (written.clone(), wrote.clone());
        let run = move |_call: Value, _: Place| {
            let (writes, reading) = (writes.clone(), reading.clone());
            async move {
                reading.notify_one();
                tokio::time::sleep(Duration::from_millis(200)).await;
                writes.fetch_add(1, Ordering::SeqCst);
                Ok(json!("written"))
            }
        };
        sweep(&client, &server.serving, &server.nudge, free, run.clone())
            .await
            .unwrap();
        wrote.notified().await;
        // The events' connection drops: a pause then would reach no event.
        server.disconnected();
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(written.load(Ordering::SeqCst), 0);
        sweep(&client, &server.serving, &server.nudge, free, run.clone())
            .await
            .unwrap();
        // Why it stopped is handed in, and nothing starts while it holds.
        let said = answered.lock().unwrap().clone();
        assert_eq!(said.len(), 1);
        assert_eq!(said[0]["error"]["code"], "events_lost");
        assert!(server.serving.lock().unwrap().jobs.is_empty());
        // The next connection's greeting says work goes on.
        server.connected(&client);
        sweep(&client, &server.serving, &server.nudge, free, run)
            .await
            .unwrap();
        assert_eq!(server.serving.lock().unwrap().jobs.len(), 1);
    }

    #[tokio::test]
    async fn a_call_listed_across_a_pause_is_stopped_by_it_and_never_runs_after() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let serving: Serving = Default::default();
        let held = serving.clone();
        // The first page names a call, taken as that page is read; a pause
        // and a resume come before the second.
        let client = crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
            Some("tool_calls") if asked["after"] == 0 => {
                json!({"calls": [{"bot": "b", "turn": 1, "call_id": "c1", "name": EXEC}],
                    "next_after": 1})
            }
            Some("tool_calls") => {
                pause(&held, true);
                pause(&held, false);
                json!({"calls": [], "next_after": null})
            }
            _ => json!({}),
        })
        .await;
        let ran = Arc::new(AtomicUsize::new(0));
        let runs = ran.clone();
        let run = move |_call: Value, _: Place| {
            let runs = runs.clone();
            async move {
                runs.fetch_add(1, Ordering::SeqCst);
                Ok(json!("written"))
            }
        };
        let nudge = Arc::new(Notify::new());
        sweep(&client, &serving, &nudge, free, run.clone())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), nudge.notified())
            .await
            .expect("woken to look again");
        tokio::time::sleep(Duration::from_millis(50)).await;
        // The pause stopped it as it stops any call running: why is handed
        // in, and the look that does so, listing it again, starts nothing.
        let before = ran.load(Ordering::SeqCst);
        assert!(before <= 1);
        sweep(&client, &serving, &nudge, free, run).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(ran.load(Ordering::SeqCst), before);
        assert!(serving.lock().unwrap().jobs.is_empty());
    }

    #[test]
    fn a_result_is_handed_in_again_unless_the_call_wants_none() {
        for code in ["no_pending_call", "call_already_answered", "turn_not_found"] {
            assert!(wants_none(code), "{code}");
        }
        for code in ["io", "storage", "store_busy", "overloaded"] {
            assert!(!wants_none(code), "{code}");
        }
    }

    /// A stand-in daemon that allows every step but those whose tool is in
    /// `refused`, and the requests it was sent, in order.
    async fn steps_daemon(
        refused: &'static [&'static str],
    ) -> (Arc<Client>, Arc<std::sync::Mutex<Vec<Value>>>) {
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept = asked.clone();
        let client = crate::tests::daemon_answering(move |request| {
            kept.lock().unwrap().push(request.clone());
            match request["op"].as_str() {
                Some("approve_step") if refused.contains(&request["name"].as_str().unwrap()) => {
                    json!({"decision": "deny", "reason": "no"})
                }
                Some("approve_step") => json!({"decision": "allow"}),
                Some("bots") => json!({"bots": [{"name": "watch", "bot_id": 7}]}),
                Some("inspect") => json!({"name": "watch", "bot_id": 7, "settings": {},
                    "gates": [{"tag": "auto", "tools": ["start_task"]}]}),
                Some("step_result") => json!({}),
                _ => json!({"error": {"code": "unexpected"}}),
            }
        })
        .await;
        (client, asked)
    }

    /// The steps `asked` holds, as (tool, arguments).
    fn steps_of(asked: &[Value]) -> Vec<(String, Value)> {
        (asked.iter())
            .filter(|request| request["op"] == "approve_step")
            .map(|request| {
                let tool = request["name"].as_str().unwrap_or_default().to_owned();
                (tool, request["arguments"].clone())
            })
            .collect()
    }

    async fn add(client: &Arc<Client>, add: Value) -> Answer {
        let call = json!({"bot": "watch", "turn": 1, "call_id": "c1", "name": AUTOMATIONS,
            "arguments": {"add": add}});
        let none = Path::new("/nowhere");
        automate(client, &call, none, none, none, Place::Free).await
    }

    #[tokio::test]
    async fn an_automation_s_agent_is_read_once_when_no_gate_weighs_it() {
        let (client, asked) = steps_daemon(&[]).await;
        let call = json!({"bot": "watch", "turn": 1, "call_id": "c1", "name": AUTOMATIONS,
            "arguments": {"remove": "nightly"}});
        let none = Path::new("/nowhere");
        let _ = automate(&client, &call, none, none, none, Place::Free).await;
        let asked = asked.lock().unwrap();
        let bots = (asked.iter()).filter(|request| request["op"] == "bots");
        assert_eq!(bots.count(), 1, "{asked:?}");
    }

    #[tokio::test]
    async fn a_follows_call_is_recorded_never_judged_a_change_as_a_write() {
        let (client, asked) = steps_daemon(&[]).await;
        let none = Path::new("/nowhere");
        let cases = [
            (json!({}), "read"),
            (json!({"read": "prs"}), "read"),
            (json!({"source": "github"}), "read"),
            (json!({"add": {"name": "prs"}, "test": true}), "read"),
            (json!({"add": {"name": "prs", "agents": ["a"]}}), "write"),
            (json!({"remove": "prs"}), "write"),
        ];
        for (arguments, _) in &cases {
            let call = json!({"bot": "watch", "turn": 1, "call_id": "c1", "name": FOLLOWS,
                "arguments": arguments});
            let _ = follow(&client, &call, none, none, none, Place::Free).await;
        }
        let asked = asked.lock().unwrap();
        let steps: Vec<&Value> = (asked.iter())
            .filter(|request| request["op"] == "approve_step")
            .collect();
        assert_eq!(steps.len(), cases.len(), "{asked:?}");
        for (step, (arguments, access)) in steps.iter().zip(&cases) {
            assert_eq!(step["name"], FOLLOWS);
            assert_eq!(step["record"], true, "{step}");
            assert_eq!(step["access"], *access, "{step}");
            assert_eq!(step["kind"], "agents");
            assert_eq!(step["arguments"], *arguments);
        }
        // Each says how it ended; none waited on a gate.
        let ended = (asked.iter())
            .filter(|request| request["op"] == "step_result")
            .count();
        assert_eq!(ended, cases.len());
        assert!(!GATED.contains(&FOLLOWS));
        assert_eq!(follows()["steps"], true);
    }

    #[tokio::test]
    async fn an_automation_that_only_wakes_its_agent_asks_nothing() {
        let (client, asked) = steps_daemon(&[]).await;
        for wakes in [
            json!({"every": "30m", "message": "Check the build."}),
            json!({"every": "30m", "agent": "watch", "message": "Check."}),
        ] {
            let _ = add(&client, wakes).await;
        }
        let asked = asked.lock().unwrap();
        assert_eq!(steps_of(&asked), [], "{asked:?}");
        // No review reads the agent's rules by its id: the add itself only
        // looks up the agent it messages, by name.
        let reviews =
            |request: &&Value| request["op"] == "inspect" && request.get("bot_id").is_some();
        assert!(!asked.iter().any(|request| reviews(&request)), "{asked:?}");
    }

    #[tokio::test]
    async fn each_part_of_an_automation_is_asked_as_the_tool_it_amounts_to() {
        let (client, asked) = steps_daemon(&[]).await;
        let _ = add(
            &client,
            json!({"every": "1h", "if": "test -f done", "agent": "shop.lead",
                "message": "The build is done."}),
        )
        .await;
        let asked = asked.lock().unwrap();
        assert_eq!(
            steps_of(&asked),
            [
                ("shell".to_owned(), json!({"command": "test -f done"})),
                (
                    "send_message".to_owned(),
                    json!({"to": "shop.lead", "message": "The build is done."})
                ),
            ],
            "{asked:?}"
        );
        // Each allowed step is told how the call ended.
        assert_eq!(
            (asked
                .iter()
                .filter(|request| request["op"] == "step_result"))
            .count(),
            2,
            "{asked:?}"
        );
    }

    #[tokio::test]
    async fn a_refused_part_refuses_the_automation() {
        let (client, asked) = steps_daemon(&["send_message"]).await;
        let refused = add(
            &client,
            json!({"every": "1h", "if": "true", "agent": "shop.lead", "message": "Go."}),
        )
        .await;
        let (code, why) = refused.unwrap_err();
        assert_eq!(code, "automation_refused");
        assert!(
            why.contains("the agent it wakes (send_message) was not approved after 0 s: no"),
            "{why}"
        );
        let asked = asked.lock().unwrap();
        // Nothing was added: the tool never ran, and the part allowed
        // before is told it failed.
        assert!(
            !asked.iter().any(|request| request["op"] == "bots"),
            "{asked:?}"
        );
        let told: Vec<&Value> = (asked.iter())
            .filter(|request| request["op"] == "step_result")
            .collect();
        assert_eq!(told.len(), 1, "{asked:?}");
        assert_eq!(told[0]["failed"], true, "{told:?}");
    }

    #[test]
    fn a_standing_automation_s_parts_are_its_add_s() {
        use crate::trigger::Writer;
        let mut trigger = crate::trigger::Trigger {
            generation: "test-1".into(),
            not_before: None,
            name: "watch".into(),
            bot: "watch".into(),
            bot_id: 7,
            by: None,
            when: "every 30m".into(),
            at: None,
            commit: None,
            dir: None,
            gate: None,
            gate_by: None,
            gate_timeout: None,
            runs: None,
            until: None,
            file: None,
            daemon: crate::trigger::Daemon {
                store: None,
                socket: None,
            },
            store_id: "00ab".into(),
            message: "Check.".into(),
        };
        let caller = |store: &str, id: i64| crate::trigger::Caller {
            id: Some(id),
            store: Some(store.into()),
        };
        let watch = caller("00ab", 7);
        assert_eq!(standing_parts(&watch, &trigger), []);
        // Another agent's: the message to it.
        assert_eq!(
            standing_parts(&caller("00ab", 8), &trigger),
            [Part::message("watch", "the agent it wakes", "Check.")]
        );
        // So is an agent of the same id in another store sharing this HOME.
        assert_eq!(
            standing_parts(&caller("00cd", 7), &trigger),
            [Part::message("watch", "the agent it wakes", "Check.")]
        );
        // An if the agent wrote runs in its sandbox; anyone else's outside,
        // the same name's in another store too.
        trigger.gate = Some("make check".into());
        trigger.dir = Some(PathBuf::from("/work"));
        trigger.gate_by = Some(Writer::Agent("watch".into(), 7));
        assert_eq!(
            standing_parts(&watch, &trigger),
            [Part::check("make check", Some(Path::new("/work")), false)]
        );
        assert_eq!(
            standing_parts(&caller("00cd", 7), &trigger)[0].arguments["sandbox_permissions"],
            "require_escalated"
        );
        trigger.gate_by = Some(Writer::Person);
        assert_eq!(
            standing_parts(&watch, &trigger)[0].arguments["sandbox_permissions"],
            "require_escalated"
        );
        // One the agent added to wake another: the message to that one.
        trigger.gate = None;
        trigger.bot = "check".into();
        trigger.bot_id = 9;
        trigger.by = Some(("watch".into(), 7));
        assert_eq!(
            standing_parts(&watch, &trigger),
            [Part::message("check", "the agent it wakes", "Check.")]
        );
    }

    #[tokio::test]
    async fn a_script_calls_the_tools_sonny_answers_for_its_agent_as_its_model_would() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("sonny-served-own-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Sonny's tool, standing in: it answers which tool it ran.
        let me = dir.join("sonny");
        std::fs::write(
            &me,
            "#!/bin/sh\ncat >/dev/null\nprintf '{\"output\":\"ran %s\"}\\n' \"$2\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&me, std::fs::Permissions::from_mode(0o755)).unwrap();
        let workspace = dir.to_string_lossy().into_owned();
        let client = crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
            Some("bots") => json!({"bots": [{"name": "calc.lead", "bot_id": 1,
                "workspace": workspace}]}),
            Some("inspect") => json!({"name": "calc.lead", "bot_id": 1,
                "settings": {"sandbox": "danger-full-access"}}),
            Some("turns") => json!({"turns": []}),
            _ => json!({"error": {"code": "unexpected"}}),
        })
        .await;
        let hub = crate::mcp::Hub::new(None);
        let host = Arc::new(Host {
            me,
            store: dir.join("state.sqlite"),
            socket: dir.join("daemon.sock"),
            hub,
        });
        // What the agent declared: Sonny's, a fixed result of Sonny's, and
        // another client's tool.
        let mut declared: Vec<Value> = crate::declared::tools(Role::LEAD);
        declared.push(json!({"name": "notes", "description": "Another client's.",
            "answered_by": "other"}));
        let record = json!({"name": "calc.lead", "declared": declared, "declared_digest": "d9"});
        let mine = own(&host, &client, &record);
        assert_eq!(mine.digest.as_deref(), Some("d9"));
        let names: Vec<&str> = (mine.tools.iter())
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        // Every one of Sonny's, those the window draws from the call and
        // the plan's fixed result included, but a script inside a script.
        for name in [
            START,
            REMOVE,
            PROJECT,
            FOLLOWS,
            SHOW,
            AUTOMATIONS,
            MEMORY,
            WORKFLOW,
            crate::asks::TOOL,
            crate::asks::CLOSE,
            crate::secrets::TOOL,
            crate::plan::TOOL,
            crate::margin::TOOL,
            crate::live::TOOL,
            crate::reactions::TOOL,
        ] {
            assert!(names.contains(&name), "{name} in {names:?}");
        }
        for name in [EXEC, "notes"] {
            assert!(!names.contains(&name), "{name} in {names:?}");
        }
        let held: Vec<&str> = mine.held.iter().map(|(held, _)| held.as_str()).collect();
        assert_eq!(held, [EXEC]);
        // A tool that takes steps of its own, under a gate that does not
        // judge scripts, runs only as its own call there; under the gate
        // that judges both, a script calls it.
        let browser = json!({"name": BROWSER, "description": "Browse.", "steps": true,
            "parameters": {"type": "object"}, "answered_by": TAG});
        let mut record = record.clone();
        record["declared"].as_array_mut().unwrap().push(browser);
        let record = &record;
        let gated = |tools: Value| {
            let mut record = record.clone();
            record["gates"] = json!([{"tag": "manual", "tools": tools}]);
            own(&host, &client, &record)
        };
        let apart = gated(json!([BROWSER]));
        assert!(!apart.tools.iter().any(|tool| tool["name"] == BROWSER));
        assert!(apart.held.iter().any(|(held, _)| held == BROWSER));
        assert_ne!(apart.digest, mine.digest);
        let together = gated(json!([EXEC, BROWSER]));
        assert!(together.tools.iter().any(|tool| tool["name"] == BROWSER));
        // A fork narrowed to scripts alone holds none of Sonny's tools: its
        // allowed list leaves them out, as the daemon's would.
        let mut narrowed = record.clone();
        narrowed["allowed"] = json!([EXEC]);
        let fork = own(&host, &client, &narrowed);
        assert!(fork.tools.is_empty(), "{:?}", fork.tools);
        assert!(
            fork.held.iter().all(|(held, _)| held == EXEC),
            "{:?}",
            fork.held
        );
        assert_ne!(fork.digest, mine.digest);
        narrowed["allowed"] = json!([EXEC, MEMORY]);
        let fork = own(&host, &client, &narrowed);
        let names: Vec<_> = fork.tools.iter().map(|tool| &tool["name"]).collect();
        assert_eq!(names, [MEMORY]);
        // Each run as the tool host runs the model's own call of it.
        let expires = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            + 60_000;
        let call = json!({"bot": "calc.lead", "turn": 3, "call_id": "c1", "name": START,
            "arguments": {}, "expires_ms": expires});
        assert_eq!((mine.run)(call).await, Ok(json!("ran start_task")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_tool_that_starts_no_task_runs_in_the_host_with_no_process() {
        let dir = std::env::temp_dir().join(format!("sonny-served-here-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let workspace = dir.to_string_lossy().into_owned();
        let client = crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
            Some("bots") => {
                json!({"bots": [{"name": "calc", "bot_id": 1, "workspace": workspace}]})
            }
            Some("turns") => json!({"turns": []}),
            _ => json!({}),
        })
        .await;
        let expires = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            + 60_000;
        let call = json!({"bot": "calc", "turn": 1, "name": crate::live::TOOL,
            "arguments": {"markdown": "plain"}, "expires_ms": expires});
        // No `sonny tool` to run: it never starts one.
        let me = dir.join("no-such-sonny");
        let store = dir.join("state.sqlite");
        let said = answer(&client, &call, &me, &store, &store, Place::Free, None).await;
        assert!(said.is_ok(), "{said:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_confined_agent_no_one_reviews_is_refused_a_task() {
        // The listing leaves the sandbox out; the bot's own record says it.
        let client = crate::tests::daemon_answering(|asked| match asked["op"].as_str() {
            Some("bots") => json!({"bots": [{"name": "calc", "bot_id": 7, "gates": []}]}),
            Some("inspect") if asked["bot_id"] == 7 || asked["bot_id"].is_null() => {
                json!({"name": "calc",
                "bot_id": 7, "gates": [], "settings": {"sandbox": "read-only"}})
            }
            _ => json!({"error": {"code": "unexpected"}}),
        })
        .await;
        let call = json!({"bot": "calc", "turn": 1, "name": START,
            "arguments": {"name": "fix", "brief": "Fix it."}});
        let none = Path::new("/nowhere");
        let refused = answer(&client, &call, none, none, none, Place::Free, None).await;
        assert_eq!(refused.map_err(|(code, _)| code), Err("escalation_refused"));
        // A script calls MCP servers, which run as the person too.
        let script_call = json!({"bot": "calc", "turn": 1, "call_id": "c1", "name": EXEC,
            "arguments": {"input": "1"}});
        let hub = crate::mcp::Hub::new(None);
        let host = Arc::new(Host {
            me: none.into(),
            store: none.into(),
            socket: none.into(),
            hub: hub.clone(),
        });
        let refused = script(&host, &hub, &client, &script_call, none).await;
        assert_eq!(refused.map_err(|(code, _)| code), Err("escalation_refused"));
    }

    #[tokio::test]
    async fn a_task_whose_worktree_was_removed_gets_it_back_or_runs_its_tools_in_its_state_folder()
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("sonny-served-restore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Sonny's tool, standing in: it answers where it ran.
        let me = dir.join("sonny");
        std::fs::write(
            &me,
            "#!/bin/sh\ncat >/dev/null\nprintf '{\"output\":\"%s\"}\\n' \"$(pwd -P)\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&me, std::fs::Permissions::from_mode(0o755)).unwrap();
        // The lead's repository, where its task's branch is kept with a
        // commit of the task's.
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |at: &Path, args: &[&str]| crate::git::plain(at, args).unwrap();
        let commit = ["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q"];
        git(&repo, &["init", "-q", "-b", "main"]);
        git(
            &repo,
            &[&commit[..], &["--allow-empty", "-m", "a"]].concat(),
        );
        let tree = crate::restore::home()
            .unwrap()
            .join(".agent/worktrees/calc.mend");
        let target = tree.to_string_lossy().into_owned();
        git(
            &repo,
            &["worktree", "add", "-q", "-b", "agent/calc.mend", &target],
        );
        std::fs::write(tree.join("b.txt"), "b\n").unwrap();
        git(&tree, &["add", "."]);
        git(&tree, &[&commit[..], &["-m", "b"]].concat());
        git(&repo, &["worktree", "remove", "--force", &target]);
        let lead = repo.to_string_lossy().into_owned();
        let (task, workspace) = (tree.clone(), target.clone());
        // The state folder its shell names, as its settings keep it: the
        // head of its line's, not its maker's.
        let state = crate::state::folder("calc.boss").unwrap();
        let kept = state.clone();
        let client = crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
            Some("bots") if asked["name"] == "calc.lead" => {
                json!({"bots": [{"name": "calc.lead", "bot_id": 1, "workspace": lead}]})
            }
            Some("bots") => json!({"bots": [{"name": "calc.mend", "bot_id": 7,
                "workspace": workspace, "created_by": "calc.lead", "created_by_id": 1}]}),
            Some("inspect") => json!({"name": "calc.mend", "bot_id": 7,
                "settings": {"sandbox": "danger-full-access", "env": {"SONNY_STATE": kept}}}),
            Some("turns") => json!({"turns": []}),
            _ => json!({"error": {"code": "unexpected"}}),
        })
        .await;
        let expires = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            + 600_000;
        let call = json!({"bot": "calc.mend", "turn": 3, "name": START, "arguments": {},
            "expires_ms": expires});
        let store = dir.join("state.sqlite");
        // Its worktree is made again from its branch, and the tool runs in
        // it, saying nothing of it.
        let said = answer(&client, &call, &me, &store, &store, Place::Free, None).await;
        let real = std::fs::canonicalize(&task).unwrap();
        assert_eq!(said, Ok(real.to_string_lossy().into_owned()));
        assert_eq!(std::fs::read_to_string(task.join("b.txt")).unwrap(), "b\n");
        assert_eq!(git(&task, &["branch", "--show-current"]), "agent/calc.mend");
        // Removed again with its branch: the tool runs in the agent's state
        // folder, and its answer says the folder is gone.
        git(&repo, &["worktree", "remove", "--force", &target]);
        git(&repo, &["branch", "-D", "agent/calc.mend"]);
        let said = answer(&client, &call, &me, &store, &store, Place::Free, None)
            .await
            .unwrap();
        assert!(said.starts_with(&format!("{state}\n\nNote: ")), "{said}");
        assert!(
            said.contains(&format!(
                "your folder {target} is gone: its worktree was removed and its branch \
                 agent/calc.mend is gone too, so Sonny ran this in your state folder {state}"
            )),
            "{said}"
        );
        assert!(!task.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_gone_folder_is_a_field_of_an_answer_a_script_reads_else_a_line_after_it() {
        use crate::restore::{Gone, told};
        let (gone, state) = (Path::new("/w/gone"), Path::new("/s/calc.lead"));
        let said = told(r#"{"follows": []}"#.into(), gone, state, &Gone::NotATask);
        let said: Value = serde_json::from_str(&said).unwrap();
        assert_eq!(said["follows"], json!([]));
        assert_eq!(
            said["folder_gone"],
            "your folder /w/gone is gone, so Sonny ran this in your state folder /s/calc.lead"
        );
        let said = told(
            "saved".into(),
            gone,
            state,
            &Gone::Failed("agent/calc.fix".into()),
        );
        assert_eq!(
            said,
            "saved\n\nNote: your folder /w/gone is gone: its worktree was removed and could not \
             be made again from its branch agent/calc.fix, so Sonny ran this in your state \
             folder /s/calc.lead."
        );
    }

    #[test]
    fn outside_content_is_a_search_a_fetched_page_or_an_mcp_server() {
        let read = [
            json!({"type": "web_search_call", "id": "ws_1", "status": "completed"}),
            json!({"type": "function_call", "namespace": "web", "name": "run", "call_id": "c1"}),
            json!({"type": "function_call", "name": "web_fetch", "call_id": "c2"}),
            json!({"type": "custom_tool_call", "name": "exec", "call_id": "c3"}),
            json!({"type": "message", "role": "assistant", "content": [
                {"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search"}]}),
            json!({"type": "message", "role": "user", "content": [
                {"type": "web_fetch_tool_result", "tool_use_id": "srvtoolu_2"}]}),
            // Anthropic keeps the daemon's own tools' calls in its message.
            json!({"role": "assistant", "content": [{"type": "text", "text": "Reading."},
                {"type": "tool_use", "id": "t2", "name": "web_fetch", "input": {}}]}),
            json!({"role": "assistant", "content": [
                {"type": "tool_use", "id": "t3", "name": "exec", "input": {}}]}),
        ];
        for item in &read {
            assert!(outside(item), "{item}");
        }
        let own = [
            json!({"type": "function_call", "name": "shell", "call_id": "c4"}),
            json!({"type": "function_call", "namespace": "other", "name": "run", "call_id": "c5"}),
            json!({"type": "function_call_output", "call_id": "c2", "output": "page"}),
            json!({"type": "message", "role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1"}, {"type": "input_text", "text": "hi"}]}),
            json!({"type": "reasoning"}),
            json!({"role": "assistant", "content": [
                {"type": "tool_use", "id": "t4", "name": "shell", "input": {}}]}),
        ];
        for item in &own {
            assert!(!outside(item), "{item}");
        }
    }

    #[test]
    fn a_start_makes_one_agent_or_the_mix_agents_says() {
        let made = |profile: Option<&str>, model: Option<&str>, effort: Option<&str>| Made {
            profile: profile.map(str::to_owned),
            model: model.map(str::to_owned),
            effort: effort.map(str::to_owned),
            speed: None,
        };
        let call = made(Some("worker"), Some("a/one"), Some("high"));
        let one = agents_of(&Value::Null, call.clone()).unwrap();
        assert_eq!(one, std::slice::from_ref(&call));
        let mix = json!([
            {"model": "a/fable", "count": 2},
            {"model": "b/astra"},
            {"profile": "reviewer"},
            {"profile": "reviewer", "model": "c/sol", "effort": "low"},
        ]);
        assert_eq!(
            agents_of(&mix, call.clone()).unwrap(),
            [
                made(Some("worker"), Some("a/fable"), Some("high")),
                made(Some("worker"), Some("a/fable"), Some("high")),
                made(Some("worker"), Some("b/astra"), Some("high")),
                // Its own profile, with that profile's model.
                made(Some("reviewer"), None, Some("high")),
                made(Some("reviewer"), Some("c/sol"), Some("low")),
            ]
        );
        // A speed, as an effort: the entry's own, else the call's.
        let fast = Made {
            speed: Some("fast".to_owned()),
            ..call.clone()
        };
        let mix = json!([{"speed": "ultrafast"}, {"model": "b/astra"}]);
        assert_eq!(
            agents_of(&mix, fast.clone()).unwrap(),
            [
                Made {
                    speed: Some("ultrafast".to_owned()),
                    ..call.clone()
                },
                Made {
                    model: Some("b/astra".to_owned()),
                    ..fast
                },
            ]
        );
        for bad in [
            json!(3),
            json!([]),
            json!(["worker"]),
            json!([{"model": ""}]),
            json!([{"count": 0}]),
            json!([{"count": "two"}]),
            json!([{"name": "x"}]),
            json!("two"),
        ] {
            assert!(agents_of(&bad, Made::default()).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_lead_answers_more_than_its_tasks_and_keeps_its_own() {
        // `exec` comes and goes with the person's MCP servers, and
        // `browser` with agent-browser, and `desktop` with agent-desktop.
        let names = |tools: Vec<Value>| -> Vec<String> {
            (tools.iter().map(|t| str_of(&t["name"])))
                .filter(|name| name != EXEC && name != BROWSER && name != DESKTOP)
                .collect()
        };
        // Of those served here, by Sonny's sets in order: a task's first
        // five, a lead's all six.
        let served = [
            START,
            REMOVE,
            PROJECT,
            FOLLOWS,
            SHOW,
            AUTOMATIONS,
            MEMORY,
            WORKFLOW,
            COMMONS,
        ];
        let here = |tools: Vec<Value>| -> Vec<String> {
            names(tools)
                .into_iter()
                .filter(|name| served.contains(&name.as_str()))
                .collect()
        };
        let mut task = vec![
            MEMORY,
            FOLLOWS,
            SHOW,
            AUTOMATIONS,
            COMMONS,
            START,
            REMOVE,
            WORKFLOW,
        ];
        assert_eq!(here(crate::declared::tools(Role::TASK)), task);
        task.push(PROJECT);
        assert_eq!(here(crate::declared::tools(Role::LEAD)), task);
        let ours = |tool: &Value| served.contains(&str_of(&tool["name"]).as_str());
        for tool in crate::declared::tools(Role::LEAD).into_iter().filter(ours) {
            assert_eq!(tool["answered_by"], TAG);
            // A lead keeps making projects by its set, not by its tool.
            assert!(tool.get("inherit").is_none(), "{tool}");
        }
        assert_eq!(project_of("shop.web.lead"), "shop.web");
        assert_eq!(project_of("shop.fix"), "shop");
        // A lead's side chat acts as the lead; a task named side-… is no copy.
        assert_eq!(
            crate::side_source("shop.web.lead.side-1a2b3c"),
            Some("shop.web.lead")
        );
        assert_eq!(crate::side_source("shop.side-panel"), None);
        assert_eq!(crate::side_source("shop.side-"), None);
        assert_eq!(crate::side_source("shop.side-1A2B"), None);
        let copy = json!({"name": "shop.web.lead.side-1a2b3c", "created_by": "shop.web.lead",
            "expire_ms": 900_000});
        assert_eq!(crate::side_copy(&copy), Some("shop.web.lead"));
        // `feed` is hex: a task under that name is still its own caller.
        let task = json!({"name": "shop.side-feed", "created_by": "shop.lead"});
        assert_eq!(crate::side_copy(&task), None);
        let named = json!({"name": "shop.side-feed", "created_by": "shop", "expire_ms": null});
        assert_eq!(crate::side_copy(&named), None);
    }

    #[test]
    fn an_answer_fits_the_daemon_s_bound_and_its_code_is_one_of_ours() {
        let long = "é".repeat(OUTPUT_BYTES);
        assert!(cut(long).len() <= OUTPUT_BYTES + 6);
        assert_eq!(cut("short".into()), "short");
        let picture = json!({"type": "image", "media_type": "image/png", "data": "AA=="});
        let parts = cut_parts(
            json!([{"type": "text", "text": "x".repeat(OUTPUT_BYTES - 2)},
            picture, {"type": "text", "text": "abcd"}, picture, {"type": "text", "text": "gone"}]),
        );
        assert_eq!(parts[0]["text"].as_str().unwrap().len(), OUTPUT_BYTES - 2);
        assert_eq!(
            (&parts[1], &parts[2]["text"], &parts[3]),
            (&picture, &json!("ab\n[cut]"), &picture)
        );
        assert_eq!(parts.as_array().unwrap().len(), 4);
        assert_eq!(code("task_not_started"), "task_not_started");
        assert_eq!(code("tasks_exist"), "tasks_exist");
        assert_eq!(code("margin_full"), "margin_full");
        assert_eq!(code("ask_refused"), "ask_refused");
        assert_eq!(code("commons_refused"), "commons_refused");
        assert_eq!(code("live_template"), "live_template");
        let refused = refused_as("memory_refused", "live_template: the text: line 1".into());
        assert_eq!(refused, ("live_template", "the text: line 1".to_owned()));
        let refused = refused_as("memory_refused", "invalid_type: x".into());
        assert_eq!(refused, ("memory_refused", "invalid_type: x".to_owned()));
        assert_eq!(code("Anything Else"), "tool_failed");
    }

    #[tokio::test]
    async fn live_nudges_cannot_postpone_recovery() {
        let serving = Serving::default();
        let nudge = Notify::new();
        let (_client, mut events) = cut_off(|_| json!({}), Arc::new(Notify::new())).await;
        let original = Instant::now() + SWEEP;
        let mut recovery = original;
        for unsent in [false, true, false] {
            nudge.notify_one();
            let look = next_look(&serving, &nudge, &mut events, &mut recovery, unsent).await;
            assert_eq!(look, Some(false));
            assert_eq!(recovery, original);
            assert!(!serving.lock().unwrap().full_sweep);
        }
        recovery = Instant::now();
        nudge.notify_one();
        let look = next_look(&serving, &nudge, &mut events, &mut recovery, true).await;
        assert_eq!(look, Some(true));
        assert!(serving.lock().unwrap().full_sweep);
        assert!(recovery >= original);
    }

    #[tokio::test]
    async fn live_tool_started_dispatches_without_sweeping_and_reconnect_sweeps() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let sweeps = Arc::new(AtomicUsize::new(0));
        let listed = Arc::new(Mutex::new(Vec::<Value>::new()));
        let answered = Arc::new(Mutex::new(Vec::<String>::new()));
        let client = {
            let (sweeps, listed, answered) = (sweeps.clone(), listed.clone(), answered.clone());
            crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
                Some("tool_calls") => {
                    sweeps.fetch_add(1, Ordering::SeqCst);
                    json!({"calls": listed.lock().unwrap().clone(), "next_after": null})
                }
                Some("tool_result") => {
                    answered.lock().unwrap().push(str_of(&asked["call_id"]));
                    json!({})
                }
                _ => json!({}),
            })
            .await
        };
        let server = Server {
            nudge: Arc::new(Notify::new()),
            serving: Default::default(),
            store: PathBuf::new(),
            socket: PathBuf::new(),
        };
        let ran = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let seen = ran.clone();
        let run = move |call: Value, _: Place| {
            let seen = seen.clone();
            async move {
                seen.lock()
                    .unwrap()
                    .push((str_of(&call["call_id"]), call["arguments"].clone()));
                Ok(json!("ok"))
            }
        };
        // Replayed tool_started before follow_live does not trigger extra sweeps;
        // follow_live performs one initial sweep.
        server.connected(&client);
        server.event(&json!({
            "event": "tool_started",
            "bot": "b",
            "turn": 1,
            "data": {
                "call_id": "old",
                "name": SHOW,
                "answered_by": TAG,
                "arguments": "{}",
                "arguments_truncated": false,
                "expires_ms": 60_000
            }
        }));
        server.event(&json!({"event": "follow_live"}));
        look(&client, &server.serving, &server.nudge, free, run.clone())
            .await
            .unwrap();
        assert_eq!(sweeps.load(Ordering::SeqCst), 1);
        // Live tool_started calls with full arguments dispatch directly with
        // zero additional tool_calls(after: 0) sweeps.
        for (turn, id) in [(2, "c2"), (3, "c3")] {
            server.event(&json!({
                "event": "tool_started",
                "bot": "b",
                "turn": turn,
                "data": {
                    "call_id": id,
                    "name": SHOW,
                    "answered_by": TAG,
                    "arguments": json!({"k": id}).to_string(),
                    "arguments_truncated": false,
                    "expires_ms": 60_000
                }
            }));
            look(&client, &server.serving, &server.nudge, free, run.clone())
                .await
                .unwrap();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while answered.lock().unwrap().len() < 2 {
            assert!(std::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(sweeps.load(Ordering::SeqCst), 1);
        assert_eq!(
            *ran.lock().unwrap(),
            vec![
                ("c2".to_owned(), json!({"k": "c2"})),
                ("c3".to_owned(), json!({"k": "c3"})),
            ]
        );
        // Truncated arguments fall back to a full sweep.
        listed.lock().unwrap().push(json!({
            "bot": "b",
            "turn": 4,
            "call_id": "c4",
            "name": SHOW,
            "arguments": {"big": true},
            "expires_ms": 60_000
        }));
        server.event(&json!({
            "event": "tool_started",
            "bot": "b",
            "turn": 4,
            "data": {
                "call_id": "c4",
                "name": SHOW,
                "answered_by": TAG,
                "arguments": "{\"big\":",
                "arguments_truncated": true,
                "expires_ms": 60_000
            }
        }));
        look(&client, &server.serving, &server.nudge, free, run.clone())
            .await
            .unwrap();
        while answered.lock().unwrap().len() < 3 {
            assert!(std::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(sweeps.load(Ordering::SeqCst), 2);
        // Reconnect runs a full sweep and catches calls started while offline.
        *listed.lock().unwrap() = vec![json!({
            "bot": "b",
            "turn": 5,
            "call_id": "missed",
            "name": SHOW,
            "arguments": {"recovered": true},
            "expires_ms": 60_000
        })];
        server.disconnected();
        server.connected(&client);
        server.event(&json!({"event": "follow_live"}));
        look(&client, &server.serving, &server.nudge, free, run)
            .await
            .unwrap();
        while answered.lock().unwrap().len() < 4 {
            assert!(std::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(sweeps.load(Ordering::SeqCst), 3);
        assert!(answered.lock().unwrap().contains(&"missed".to_owned()));
    }

    /// One turn of [`answer_over`]'s loop, its listing read to the end.
    async fn look<Admit, Run, Ran>(
        over: &impl Over,
        serving: &Serving,
        nudge: &Arc<Notify>,
        admit: Admit,
        run: Run,
    ) -> Result<bool, agent_client::Error>
    where
        Admit: Fn(&Value, &str) -> Admitted + Copy,
        Run: Fn(Value, Place) -> Ran,
        Ran: std::future::Future<Output = Result<Value, (&'static str, String)>> + Send + 'static,
    {
        let pool = over.pool();
        dispatch_started(&pool, serving, nudge, admit, &run);
        let full = std::mem::take(&mut serving.lock().unwrap().full_sweep);
        match full {
            true => sweep(&pool, serving, nudge, admit, run).await,
            false => Ok(false),
        }
    }

    struct MockPoolDaemon {
        dir: PathBuf,
        socket: PathBuf,
        accepted: Arc<std::sync::atomic::AtomicUsize>,
        live: Arc<std::sync::atomic::AtomicUsize>,
        cuts: Arc<Mutex<HashMap<usize, Arc<Notify>>>>,
    }

    impl MockPoolDaemon {
        fn start(
            answer: impl Fn(usize, &Value) -> Value + Send + Sync + 'static,
        ) -> MockPoolDaemon {
            use std::sync::atomic::{AtomicUsize, Ordering};
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            let dir = std::env::temp_dir().join(crate::unique("sonny-pool-test"));
            std::fs::create_dir_all(&dir).unwrap();
            let socket = dir.join("agent.sock");
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let accepted = Arc::new(AtomicUsize::new(0));
            let live = Arc::new(AtomicUsize::new(0));
            let cuts: Arc<Mutex<HashMap<usize, Arc<Notify>>>> = Default::default();
            let answer = Arc::new(answer);
            let (acc, liv, cts) = (accepted.clone(), live.clone(), cuts.clone());
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let id = acc.fetch_add(1, Ordering::SeqCst);
                    let cut = Arc::new(Notify::new());
                    cts.lock().unwrap().insert(id, cut.clone());
                    liv.fetch_add(1, Ordering::SeqCst);
                    let (liv, answer) = (liv.clone(), answer.clone());
                    tokio::spawn(async move {
                        struct Live(Arc<AtomicUsize>);
                        impl Drop for Live {
                            fn drop(&mut self) {
                                self.0.fetch_sub(1, Ordering::SeqCst);
                            }
                        }
                        let _live = Live(liv);
                        let (read, mut write) = stream.into_split();
                        let ready = json!({"event": "ready", "protocol": agent_client::PROTOCOL});
                        if write
                            .write_all(format!("{ready}\n").as_bytes())
                            .await
                            .is_err()
                        {
                            return;
                        }
                        let mut lines = BufReader::new(read).lines();
                        loop {
                            let line = tokio::select! {
                                line = lines.next_line() => line,
                                () = cut.notified() => return,
                            };
                            let Ok(Some(line)) = line else { return };
                            let Ok(asked) = serde_json::from_str::<Value>(&line) else {
                                return;
                            };
                            if asked["op"] == "hello" {
                                continue;
                            }
                            // Null is never answered, and nor is what this
                            // connection asks after it.
                            let result = answer(id, &asked);
                            if result.is_null() {
                                return cut.notified().await;
                            }
                            let reply = json!({"id": asked["id"], "result": result});
                            if write
                                .write_all(format!("{reply}\n").as_bytes())
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                    });
                }
            });
            MockPoolDaemon {
                dir,
                socket,
                accepted,
                live,
                cuts,
            }
        }

        fn cut(&self, conn_id: usize) {
            if let Some(cut) = self.cuts.lock().unwrap().get(&conn_id).cloned() {
                cut.notify_one();
            }
        }
    }

    impl Drop for MockPoolDaemon {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    async fn wait_for(mut cond: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !cond() {
            assert!(std::time::Instant::now() < deadline, "timed out waiting");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn pool_keeps_the_primary_to_listings_shards_lazily_per_bot_and_reaps_idle() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let ops: Arc<Mutex<Vec<(usize, String, String)>>> = Default::default();
        let listed: Arc<Mutex<Vec<Value>>> = Default::default();
        let answered: Arc<Mutex<HashSet<String>>> = Default::default();
        let daemon = {
            let (ops, listed, answered) = (ops.clone(), listed.clone(), answered.clone());
            MockPoolDaemon::start(move |conn, asked| {
                let op = str_of(&asked["op"]);
                if op == "tool_calls" {
                    let done = answered.lock().unwrap();
                    let calls: Vec<Value> = (listed.lock().unwrap().iter())
                        .filter(|c| !done.contains(&str_of(&c["call_id"])))
                        .cloned()
                        .collect();
                    return json!({"calls": calls, "next_after": null});
                }
                let cid = str_of(&asked["call_id"]);
                ops.lock().unwrap().push((conn, op.clone(), cid.clone()));
                if op == "tool_result" {
                    answered.lock().unwrap().insert(cid);
                }
                json!({})
            })
        };
        let (primary, _events) = Client::connect(&daemon.socket).await.unwrap();
        let pool = Arc::new(Pool::new(primary.clone(), Some(daemon.socket.clone())));
        let (serving, nudge) = (Serving::default(), Arc::new(Notify::new()));
        assert_eq!(pool.open_shards(), 0);
        assert_eq!(daemon.accepted.load(Ordering::SeqCst), 1);

        let (gate, entered, hold) = (
            Arc::new(Notify::new()),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        let run = {
            let (primary, gate, entered, hold) =
                (primary.clone(), gate.clone(), entered.clone(), hold.clone());
            move |call: Value, _: Place| {
                let (primary, gate, entered, hold) =
                    (primary.clone(), gate.clone(), entered.clone(), hold.clone());
                async move {
                    let client = CALL_CLIENT.try_with(Arc::clone).unwrap_or(primary);
                    entered.fetch_add(1, Ordering::SeqCst);
                    if hold.load(Ordering::SeqCst) {
                        gate.notified().await;
                    }
                    client
                        .request(
                            "run_step",
                            json!({"bot": call["bot"], "turn": call["turn"], "call_id": call["call_id"]}),
                        )
                        .await
                        .unwrap();
                    Ok(json!("ok"))
                }
            }
        };

        // 1 active bot, 5 rapid sequential calls: one shard, kept warm.
        for n in 1..=5 {
            let id = format!("seq-{n}");
            *listed.lock().unwrap() =
                vec![json!({"bot": "solo", "turn": n, "call_id": id, "name": EXEC})];
            sweep(&pool, &serving, &nudge, free, run.clone())
                .await
                .unwrap();
            wait_for(|| answered.lock().unwrap().contains(&id)).await;
        }
        assert_eq!(pool.open_shards(), 1);
        assert_eq!(daemon.accepted.load(Ordering::SeqCst), 2);
        assert!(ops.lock().unwrap().iter().all(|(conn, ..)| *conn == 1));

        // 1 active bot with 2 concurrent calls: the same shard.
        hold.store(true, Ordering::SeqCst);
        entered.store(0, Ordering::SeqCst);
        *listed.lock().unwrap() = vec![
            json!({"bot": "solo", "turn": 10, "call_id": "par-1", "name": EXEC}),
            json!({"bot": "solo", "turn": 10, "call_id": "par-2", "name": EXEC}),
        ];
        sweep(&pool, &serving, &nudge, free, run.clone())
            .await
            .unwrap();
        wait_for(|| entered.load(Ordering::SeqCst) == 2).await;
        assert_eq!(pool.open_shards(), 1);
        gate.notify_waiters();
        wait_for(|| {
            let done = answered.lock().unwrap();
            done.contains("par-1") && done.contains("par-2")
        })
        .await;
        assert_eq!(daemon.accepted.load(Ordering::SeqCst), 2);

        // 20 concurrent distinct bots: one connection each, opened lazily,
        // and each bot's take_call + run_step + tool_result stays on one connection.
        ops.lock().unwrap().clear();
        entered.store(0, Ordering::SeqCst);
        *listed.lock().unwrap() = (0..20)
            .map(|i| json!({"bot": format!("bot-{i}"), "turn": 100 + i, "call_id": format!("c-{i}"), "name": EXEC}))
            .collect();
        sweep(&pool, &serving, &nudge, free, run.clone())
            .await
            .unwrap();
        wait_for(|| entered.load(Ordering::SeqCst) == 20).await;
        assert_eq!(pool.open_shards(), 20);
        assert_eq!(daemon.accepted.load(Ordering::SeqCst), 21);
        // Active shards are never reaped while calls hold leases on them.
        pool.close_shards(false, Duration::ZERO);
        assert_eq!(pool.open_shards(), 20);

        hold.store(false, Ordering::SeqCst);
        gate.notify_waiters();
        wait_for(|| {
            let done = answered.lock().unwrap();
            (0..20).all(|i| done.contains(&format!("c-{i}")))
        })
        .await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        let recorded = ops.lock().unwrap().clone();
        let mut used_conns = HashSet::new();
        for i in 0..20 {
            let cid = format!("c-{i}");
            let call_ops: Vec<_> = recorded.iter().filter(|(_, _, id)| id == &cid).collect();
            let names: Vec<&str> = call_ops.iter().map(|(_, op, _)| op.as_str()).collect();
            assert_eq!(names, ["take_call", "run_step", "tool_result"], "{cid}");
            let conns: HashSet<usize> = call_ops.iter().map(|(c, ..)| *c).collect();
            assert_eq!(conns.len(), 1, "{cid} split across connections: {conns:?}");
            used_conns.extend(conns);
        }
        assert_eq!(used_conns.len(), 20);

        // Once idle, reaping closes all extra shards and returns live connections to 1.
        pool.close_shards(false, Duration::ZERO);
        assert_eq!(pool.open_shards(), 0);
        wait_for(|| daemon.live.load(Ordering::SeqCst) == 1).await;
        primary.hang_up();
    }

    #[tokio::test]
    async fn a_listing_never_answered_holds_up_no_call_and_the_next_goes_beside_it() {
        let listings = Arc::new(Mutex::new(Vec::<usize>::new()));
        let daemon = {
            let listings = listings.clone();
            MockPoolDaemon::start(move |conn, asked| {
                if asked["op"] != "tool_calls" {
                    return json!({});
                }
                let mut listings = listings.lock().unwrap();
                listings.push(conn);
                match listings.len() {
                    1 => Value::Null,
                    _ => json!({"calls": [
                        {"bot": "long", "turn": 9, "call_id": "cut", "name": EXEC},
                    ], "next_after": null}),
                }
            })
        };
        let (primary, mut events) = Client::connect(&daemon.socket).await.unwrap();
        let pool = Arc::new(Pool::new(primary.clone(), Some(daemon.socket.clone())));
        let server = Server {
            nudge: Arc::new(Notify::new()),
            serving: Serving::default(),
            store: PathBuf::new(),
            socket: PathBuf::new(),
        };
        server.connected(&primary);
        server.event(&json!({"event": "follow_live"}));
        let ran = Arc::new(Mutex::new(Vec::<String>::new()));
        let run = {
            let ran = ran.clone();
            move |call: Value, _: Place| {
                ran.lock().unwrap().push(str_of(&call["call_id"]));
                async { Ok(json!("ok")) }
            }
        };
        let answering = tokio::spawn({
            let (pool, serving, nudge) =
                (pool.clone(), server.serving.clone(), server.nudge.clone());
            async move { answer_over(&pool, &mut events, &serving, &nudge, run, || {}).await }
        });
        wait_for(|| listings.lock().unwrap().len() == 1).await;

        // Calls of other agents start while the listing waits, more than once.
        let started = |bot: &str, id: &str, cut: bool| {
            server.event(
                &json!({"event": "tool_started", "bot": bot, "turn": 1, "data": {
                "call_id": id, "name": EXEC, "answered_by": TAG, "arguments": "{}",
                "arguments_truncated": cut, "expires_ms": 60_000}}),
            );
        };
        started("a", "one", false);
        wait_for(|| ran.lock().unwrap().contains(&"one".to_owned())).await;
        // One whose arguments the event cut is read by the next listing.
        started("long", "cut", true);
        started("b", "two", false);
        wait_for(|| ran.lock().unwrap().contains(&"two".to_owned())).await;
        assert_eq!(*listings.lock().unwrap(), [0]);

        // The periodic listing goes on a connection the first does not hold.
        tokio::time::pause();
        tokio::time::advance(SWEEP).await;
        tokio::time::resume();
        wait_for(|| ran.lock().unwrap().contains(&"cut".to_owned())).await;
        assert_ne!(listings.lock().unwrap()[1], 0);
        // The log names what still waits.
        let asked = std::time::Instant::now() - Duration::from_secs(60)..std::time::Instant::now();
        let waiting = pool.waiting(asked);
        assert_eq!(waiting.len(), 1, "{waiting:?}");
        assert_eq!(waiting[0]["op"], "tool_calls");
        answering.abort();
        primary.hang_up();
    }

    #[tokio::test]
    async fn a_connection_the_daemon_owes_an_answer_on_goes_to_no_other_bot() {
        let daemon = MockPoolDaemon::start(|_, asked| match asked["bot"] == "stuck" {
            true => Value::Null,
            false => json!({}),
        });
        let (primary, _events) = Client::connect(&daemon.socket).await.unwrap();
        let pool = Arc::new(Pool::new(primary.clone(), Some(daemon.socket.clone())));
        let (serving, nudge) = (Serving::default(), Arc::new(Notify::new()));
        let connect = async |lease: &Lease| pool.connect_slot(lease.slot, &serving, &nudge).await.1;

        let lease = pool.lease(Some("stuck"));
        let client = connect(&lease).await;
        let asked = client.request("inspect", json!({"bot": "stuck"}));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), asked)
                .await
                .is_err()
        );
        let now = std::time::Instant::now();
        let waiting = pool.waiting(now - Duration::from_secs(60)..now);
        assert_eq!(
            (&waiting[0]["op"], &waiting[0]["bot"]),
            (&json!("inspect"), &json!("stuck"))
        );
        // Its call stops, and its connection stays behind that request.
        drop(lease);
        let lease = pool.lease(Some("other"));
        let client = connect(&lease).await;
        let asked = client.request("inspect", json!({"bot": "other"}));
        tokio::time::timeout(Duration::from_secs(5), asked)
            .await
            .expect("not behind the other bot's request")
            .unwrap();
        // One the daemon answered is kept warm for the next bot.
        drop(lease);
        drop(pool.lease(Some("third")));
        assert_eq!(pool.open_shards(), 2);
        pool.close_shards(false, Duration::ZERO);
        assert_eq!(pool.open_shards(), 0);
        primary.hang_up();
    }

    #[tokio::test]
    async fn dropped_shard_recovers_only_its_scripts_and_primary_drop_closes_shards() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (taken_1, conn_1) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let daemon = {
            let (taken_1, conn_1) = (taken_1.clone(), conn_1.clone());
            MockPoolDaemon::start(move |conn, asked| match asked["op"].as_str() {
                Some("tool_calls") => json!({
                    "calls": [
                        {"bot": "b0", "turn": 1, "call_id": "c0", "name": EXEC},
                        {"bot": "b1", "turn": 2, "call_id": "c1", "name": EXEC},
                    ],
                    "next_after": null
                }),
                Some("take_call") if asked["bot"] == "b1" => {
                    conn_1.store(conn, Ordering::SeqCst);
                    taken_1.fetch_add(1, Ordering::SeqCst);
                    json!({})
                }
                _ => json!({}),
            })
        };
        let (primary, mut events) = Client::connect(&daemon.socket).await.unwrap();
        let pool = Arc::new(Pool::new(primary.clone(), Some(daemon.socket.clone())));
        let serving: Serving = Arc::new(Mutex::new(Calls {
            journals: Some(PathBuf::from("/nonexistent")),
            ..Default::default()
        }));
        let nudge = Arc::new(Notify::new());

        let (runs_0, runs_1) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (stopped_0, stopped_1) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let run = {
            let (r0, r1, s0, s1) = (
                runs_0.clone(),
                runs_1.clone(),
                stopped_0.clone(),
                stopped_1.clone(),
            );
            move |call: Value, _: Place| {
                let is_zero = call["bot"] == "b0";
                (if is_zero { &r0 } else { &r1 }).fetch_add(1, Ordering::SeqCst);
                let stop = Stopped(if is_zero { s0.clone() } else { s1.clone() });
                async move {
                    let _stop = stop;
                    std::future::pending().await
                }
            }
        };

        let answering = tokio::spawn({
            let (pool, serving, nudge) = (pool.clone(), serving.clone(), nudge.clone());
            async move {
                answer_over(&pool, &mut events, &serving, &nudge, run, || {}).await;
                pool.close_shards(true, Duration::ZERO);
            }
        });

        // Wait until b0 and b1 run, each on a shard of its own.
        wait_for(|| runs_0.load(Ordering::SeqCst) == 1 && taken_1.load(Ordering::SeqCst) == 1)
            .await;
        wait_for(|| runs_1.load(Ordering::SeqCst) == 1).await;
        assert_eq!(daemon.live.load(Ordering::SeqCst), 3);

        // Drop ONLY b1's shard while primary stays alive: b1 recovers on another, b0 untouched.
        daemon.cut(conn_1.load(Ordering::SeqCst));
        wait_for(|| runs_1.load(Ordering::SeqCst) == 2).await;
        assert_eq!(stopped_1.load(Ordering::SeqCst), 1);
        assert_eq!(stopped_0.load(Ordering::SeqCst), 0);
        assert_eq!(runs_0.load(Ordering::SeqCst), 1);
        assert_eq!(pool.open_shards(), 2);
        assert_eq!(daemon.accepted.load(Ordering::SeqCst), 4);

        // Drop primary conn 0: exits answer_over, stops all scripts, closes replacement shard.
        daemon.cut(0);
        tokio::time::timeout(Duration::from_secs(5), answering)
            .await
            .expect("primary drop exits answer_over")
            .unwrap();
        assert_eq!(pool.open_shards(), 0);
        assert!(serving.lock().unwrap().jobs.is_empty());
        wait_for(|| daemon.live.load(Ordering::SeqCst) == 0).await;
        assert_eq!(stopped_0.load(Ordering::SeqCst), 1);
        assert_eq!(stopped_1.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn displaced_shard_recovers_scripts_when_reconnected_before_watcher_runs() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let daemon = MockPoolDaemon::start(|_, _| json!({}));
        let (primary, _events) = Client::connect(&daemon.socket).await.unwrap();
        let pool = Arc::new(Pool::new(primary.clone(), Some(daemon.socket.clone())));
        let serving = Serving::default();
        let nudge = Arc::new(Notify::new());
        // As a bot's lease adds it.
        pool.state.lock().unwrap().slots.push(Slot::default());

        let (old_id, old_client) = pool.connect_slot(Some(0), &serving, &nudge).await;
        assert!(old_id > 0);

        // Hold the slot's watcher idle so closing `old_client` cannot clear the
        // slot before `connect_slot` displaces it (the exact race window).
        {
            let mut state = pool.state.lock().unwrap();
            if let Some(watcher) = state.slots[0].watcher.take() {
                watcher.abort();
            }
            let stalled = tokio::spawn(std::future::pending::<()>());
            state.slots[0].watcher = Some(stalled.abort_handle());
        }

        let (stopped_old, stopped_primary) =
            (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let old_job = tokio::spawn({
            let stop = Stopped(stopped_old.clone());
            async move {
                let _stop = stop;
                std::future::pending::<()>().await;
            }
        });
        let primary_job = tokio::spawn({
            let stop = Stopped(stopped_primary.clone());
            async move {
                let _stop = stop;
                std::future::pending::<()>().await;
            }
        });
        {
            let mut calls = serving.lock().unwrap();
            calls.full_sweep = false;
            calls.jobs.insert(
                (1, "old-script".into()),
                Job::Running {
                    job: old_job.abort_handle(),
                    asked: json!({"bot": "b1", "turn": 1, "call_id": "old-script"}),
                    again: true,
                    begun: First::default(),
                    conn: Some(old_id),
                },
            );
            calls.jobs.insert(
                (2, "primary-script".into()),
                Job::Running {
                    job: primary_job.abort_handle(),
                    asked: json!({"bot": "b0", "turn": 2, "call_id": "primary-script"}),
                    again: true,
                    begun: First::default(),
                    conn: Some(0),
                },
            );
        }

        // Mark the old shard closed without letting its watcher run, then
        // reconnect the same slot directly.
        old_client.hang_up();
        assert!(old_client.is_closed());
        let (new_id, _new_client) = pool.connect_slot(Some(0), &serving, &nudge).await;
        assert_ne!(new_id, old_id);
        assert!(new_id > old_id);

        wait_for(|| stopped_old.load(Ordering::SeqCst) == 1).await;
        assert_eq!(stopped_primary.load(Ordering::SeqCst), 0);
        {
            let calls = serving.lock().unwrap();
            assert!(!calls.jobs.contains_key(&(1, "old-script".into())));
            assert!(calls.jobs.contains_key(&(2, "primary-script".into())));
            assert!(calls.full_sweep);
        }
        tokio::time::timeout(Duration::from_millis(200), nudge.notified())
            .await
            .expect("displacing a shard must wake the sweep loop");

        primary_job.abort();
        pool.close_shards(true, Duration::ZERO);
        primary.hang_up();
    }
}
