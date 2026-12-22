//! `/config`: the person's `~/.agent/config.toml`, read and changed from
//! Sonny, every key the file takes in one list. A key with a few values
//! steps through them, and one that takes a name is typed; either is
//! written to the file at once, the person's comments and order kept, and
//! a key taken back to its default has its line taken out.
use ratatui::crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::{
    style::{Color, Stylize},
    text::{Line, Span},
};
use std::path::PathBuf;
use unicode_width::UnicodeWidthStr;

/// One key of the file.
pub struct Setting {
    /// As the file names it: `table.key`, or the bare key.
    pub key: &'static str,
    /// The group `/config` lists it under, as [`GROUPS`] names them; none
    /// for one that only tunes, which stays in the file and the reference.
    pub group: &'static str,
    /// What `/config` calls it, in plain words.
    pub name: &'static str,
    /// What it does, in one line `/config` shows: at most the Rulebook's
    /// `label-max`, 70 characters.
    pub label: &'static str,
    /// What it sets and when that is read, whole, for the reference.
    pub about: &'static str,
    /// The values it takes, or none for one that takes a name.
    pub values: &'static [&'static str],
    /// What an unset key is.
    pub default: &'static str,
}

/// `/config`'s groups, in the order it lists them.
pub const GROUPS: &[&str] = &[
    "Models",
    "Agents",
    "View",
    "Margin",
    "Tabs",
    "Commons and sky",
    "This machine",
    "Voice",
];

const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
/// What a bare `sonny` opens: `folder`, or an agent's whole name, which
/// `/config` steps to from the agent its window shows.
const OPENS: &str = "sonny.opens";
/// The voice `/voice` speaks in, whose values are its model's.
const VOICE: &str = "sonny.voice.voice";
const VOICE_MODEL: &str = "sonny.voice.model";
/// Nova Sonic's voices, `matthew` its own.
const SONIC_VOICES: &[&str] = &[
    "matthew", "tiffany", "amy", "olivia", "lupe", "carlos", "ambre", "florian", "lennart",
    "beatrice", "lorenzo", "tina", "carolina", "leo", "kiara", "arjun",
];
/// GPT-Live's voices, `marin` its own.
const LIVE_VOICES: &[&str] = &[
    "marin", "cedar", "quartz", "ripple", "vesper", "willow", "stone", "gleam", "meridian",
    "bossa", "tempo", "beacon", "delta", "cinder", "nuri", "juni", "flitz", "brise", "sillage",
    "nira", "harema", "shida", "noeul",
];
/// A switch, written as TOML's own true or false.
const SWITCH: &[&str] = &["true", "false"];
/// What `trailer` lists, each written as a TOML list of its words.
const TRAILERS: &[&str] = &["sender, time", "sender", "time", "none"];

/// Whether a setting takes a whole number, typed: its default is one.
fn number(setting: &Setting) -> bool {
    setting.values.is_empty() && setting.default.parse::<u64>().is_ok()
}

/// Whether a setting is a span of time, as `30s`, `15m` or `1h`.
fn span(setting: &Setting) -> bool {
    setting.values.is_empty()
        && !number(setting)
        && agent_client::config::span(setting.key, setting.default).is_ok()
}

/// The rows `/config` takes: the blank one and a list's rows.
pub fn height() -> usize {
    1 + crate::list::ROWS
}

/// Every key `agent_client::config` reads: those `/config` lists in its
/// groups' order, then those that only tune.
pub const SETTINGS: &[Setting] = &[
    Setting {
        key: "model",
        group: "Models",
        name: "model",
        label: "the model a new agent runs when none is named",
        about: "a new agent's model, when none is named (provider/model)",
        values: &[],
        default: "none",
    },
    Setting {
        key: "provider",
        group: "Models",
        name: "provider",
        label: "the providers the daemon serves; read when it starts",
        about: "the daemon's providers, as AGENT_PROVIDER takes them; read when it starts",
        values: &[],
        default: "AGENT_PROVIDER",
    },
    Setting {
        key: "sonny.lead_effort",
        group: "Models",
        name: "lead effort",
        label: "how hard a new lead thinks",
        about: "a new lead's effort",
        values: EFFORTS,
        default: "the model's own",
    },
    Setting {
        key: "sonny.lead_speed",
        group: "Models",
        name: "lead speed",
        label: "a new lead's speed, where its model serves one",
        about: "a new lead's speed, where its model serves it",
        values: &agent_client::config::SPEEDS,
        default: "standard",
    },
    Setting {
        key: "sonny.task_effort",
        group: "Models",
        name: "task effort",
        label: "how hard each new task thinks",
        about: "each new task's effort",
        values: EFFORTS,
        default: "its lead's",
    },
    Setting {
        key: "sonny.task_speed",
        group: "Models",
        name: "task speed",
        label: "each new task's speed, where its model serves one",
        about: "each new task's speed, where its model serves it; unset, its starter's when on the same model",
        values: &agent_client::config::SPEEDS,
        default: "its starter's",
    },
    Setting {
        key: "reviewer.model",
        group: "Models",
        name: "reviewer model",
        label: "the model that reviews calls in Auto",
        about: "the model that reviews calls in Auto (provider/model); unset, the agent's own model",
        values: &[],
        default: "the agent's own",
    },
    Setting {
        key: "reviewer.effort",
        group: "Models",
        name: "reviewer effort",
        label: "how hard the reviewer thinks",
        about: "the reviewer's effort",
        values: EFFORTS,
        default: "the model's own",
    },
    Setting {
        key: "reviewer.speed",
        group: "Models",
        name: "reviewer speed",
        label: "the reviewer's speed, where its model serves one",
        about: "the reviewer's speed, where its model serves it",
        values: &agent_client::config::SPEEDS,
        default: "standard",
    },
    Setting {
        key: "reviewer.timeout_ms",
        group: "Models",
        name: "reviewer wait",
        label: "how long the reviewer has to read the evidence, and again to judge it",
        about: "how long the reviewer may take to read the evidence for a call in Auto, and then again to judge it, every attempt included, before the call is denied as not reviewed and the agent told so; 0 waits as long as it takes",
        values: &[],
        default: "90000",
    },
    Setting {
        key: OPENS,
        group: "Agents",
        name: "sonny opens",
        label: "what a bare sonny opens: this folder's lead, or one agent anywhere",
        about: "what a bare `sonny` opens: `folder`, the lead of the folder it runs in, made there the first time; or an agent by its whole name, from any folder, making nothing, and when it is not there saying so and opening nothing. `sonny .` or `sonny DIR` opens that folder's lead either way; `/config` steps between the folder and the agent its window shows",
        values: &["folder"],
        default: "this folder's lead",
    },
    Setting {
        key: "sonny.default_permissions",
        group: "Agents",
        name: "permissions",
        label: "the /permissions mode a new lead starts in",
        about: "the /permissions mode a new lead starts in; a [sonny.permissions] mode of your own is typed into the file",
        values: &["auto", "ask", "read-only", "full"],
        default: "auto",
    },
    Setting {
        key: "sonny.lead_profile",
        group: "Agents",
        name: "lead profile",
        label: "the profile a new lead runs as",
        about: "the profile a new lead runs as",
        values: &[],
        default: "lead",
    },
    Setting {
        key: "sonny.task_profile",
        group: "Agents",
        name: "task profile",
        label: "the profile every other agent Sonny starts runs as",
        about: "the profile every other agent Sonny starts is told",
        values: &[],
        default: "task",
    },
    Setting {
        key: "sonny.task_worktrees",
        group: "Agents",
        name: "task worktrees",
        label: "task folders kept; past it a new task removes the least active",
        about: "task folders kept in ~/.agent/worktrees, as Codex's app keeps its newest worktrees: past it, a new task's start removes the folders of the least recently active (branch kept while it has commits not merged), which stay open with their follows and get their folder back from the branch when work reaches them, never one working, needing you, with uncommitted changes or submodules, of its own, or another daemon's; at least 1",
        values: &[],
        default: "15",
    },
    Setting {
        key: "sonny.side_chat",
        group: "Agents",
        name: "side chat",
        label: "/side's copy can do anything its agent can, or only answers",
        about: "/side's copy can do anything its agent can, with its tools, in its folder, under its approvals; or answers from what its agent knows, calling no tool",
        values: &["work", "answer"],
        default: "work",
    },
    Setting {
        key: "sonny.away_minutes",
        group: "Agents",
        name: "away",
        label: "minutes without you before leads hold news for your return; 0 never",
        about: "minutes without your use of any window, or a message through sonny acp, before every lead is told you are away; it puts only decisions to you and tells the rest in one message once you are back, which it hears when you look at it; 0 never",
        values: &[],
        default: "20",
    },
    Setting {
        key: "sonny.ask_wait_minutes",
        group: "Agents",
        name: "ask wait",
        label: "minutes a question waits before its agent goes on; 0 goes on at once",
        about: "minutes an unanswered question waits before its agent goes on with what it recommended, where it said it can be undone, or is reminded of a one-way door; 0 goes on at once where it can be undone and never reminds",
        values: &[],
        default: "60",
    },
    Setting {
        key: "web_search",
        group: "Agents",
        name: "web search",
        label: "whether new agents search and fetch the web",
        about: "whether new agents search and fetch the web where their provider offers it",
        values: &["live", "disabled"],
        default: "live",
    },
    Setting {
        key: "sonny.code_mode",
        group: "Agents",
        name: "code mode",
        label: "whether agents run their shell and file tools from scripts",
        about: "whether agents reach their shell and file tools only from exec scripts, which run them as the same calls would, under the same rules; off, they call them directly again; from each agent's next turn",
        values: SWITCH,
        default: "true",
    },
    Setting {
        key: "sonny.agent_tools_in_scripts",
        group: "Agents",
        name: "agent tools in scripts",
        label: "whether agents message agents and start tasks only from scripts",
        about: "in code mode, whether agents reach their agent and task tools (send_message, spawn_agent, start_task, workflow and the rest) only from exec scripts too, as Codex's multi_agent_tools_in_code_mode; off, they stay direct calls; from each agent's next turn",
        values: SWITCH,
        default: "false",
    },
    Setting {
        key: "trailer",
        group: "Agents",
        name: "senders",
        label: "what an agent reads after each message: who sent it, and when",
        about: "what an agent's model reads after each message: who sent it, when it was sent",
        values: TRAILERS,
        default: "sender, time",
    },
    Setting {
        key: "daemon.depth",
        group: "Agents",
        name: "depth",
        label: "how many generations of agents a line may have; 0 for no end",
        about: "how many generations below the agent that starts a line (a lead, or an agent you made) a new agent may be: 2 lets a lead's tasks start their own, which start none; 0 for no end; read when the daemon starts",
        values: &[],
        default: "2",
    },
    Setting {
        key: "sonny.view",
        group: "View",
        name: "view",
        label: "what the conversation shows: words, steps, or every tool call",
        about: "what the conversation shows: `words`, only your words and the agent's, its questions and what failed; `steps`, the agent's steps between too (calls, news in, messages between agents, how long a turn took); `verbose`, every tool call. `/verbose` shows every tool call in one window until it is typed again",
        values: &["words", "steps", "verbose"],
        default: "words",
    },
    Setting {
        key: "sonny.text_width",
        group: "View",
        name: "text width",
        label: "the widest the conversation is written, in columns; 0 for all",
        about: "the widest the conversation is written, in columns, however wide the window, the pane beside it taking the rest; 0 for the window's whole width, shared half and half with an open pane",
        values: &[],
        default: "100",
    },
    Setting {
        key: "sonny.drag_width",
        group: "View",
        name: "drag width",
        label: "drag the line beside the conversation to set its text width",
        about: "a press on the line between the conversation and the margin or the pane, dragged, sets the text width, written when let go",
        values: SWITCH,
        default: "false",
    },
    Setting {
        key: "sonny.project_colors",
        group: "View",
        name: "project colors",
        label: "experimental: a followed project's replies wear its color",
        about: "experimental: in a window that follows other leads, a reply about one followed project wears its color",
        values: SWITCH,
        default: "false",
    },
    Setting {
        key: "sonny.suggest",
        group: "View",
        name: "suggest",
        label: "after your turn, guess your next message for Tab to take",
        about: "after a turn you started, a copy of the agent guesses your next message for Tab to take; one small call",
        values: SWITCH,
        default: "true",
    },
    Setting {
        key: "sonny.suggest_ideas",
        group: "View",
        name: "suggest ideas",
        label: "when the next message isn't clear, the guess may offer an idea",
        about: "when your next message isn't obvious, that guess may offer an idea for the work or a tip for a Sonny command or key instead, labeled; no extra call",
        values: SWITCH,
        default: "true",
    },
    Setting {
        key: "sonny.chime",
        group: "View",
        name: "chime",
        label: "ring when work finishes or waits; notifications show either way",
        about: "whether finished and waiting work rings; notifications show either way",
        values: SWITCH,
        default: "false",
    },
    Setting {
        key: "sonny.margin_opens",
        group: "Margin",
        name: "opens",
        label: "when a note the agent puts up opens the margin",
        about: "when a note the agent puts up or changes opens the margin: always, unless you closed it with Esc, or never",
        values: &["always", "unless-closed", "never"],
        default: "always",
    },
    Setting {
        key: "sonny.margin_notes",
        group: "Margin",
        name: "notes",
        label: "the most notes a margin holds",
        about: "the most notes a margin holds; past it the agent's new note is refused, and it is told why",
        values: &[],
        default: "6",
    },
    Setting {
        key: "sonny.margin_note_lines",
        group: "Margin",
        name: "note lines",
        label: "the most rows a margin note draws",
        about: "the most rows a margin note draws, counted at the margin's own width, so the same in every window; a longer note is refused, and a file or a task's note folds at it",
        values: &[],
        default: "40",
    },
    Setting {
        key: "sonny.agent_opens",
        group: "Tabs",
        name: "agent opens",
        label: "where a click on an agent's name takes you: its tab, or beside",
        about: "where a click on an agent's name takes you: its tab in Rex, Herdr or cmux, or a look beside the conversation; a right click, the other",
        values: &["tab", "beside"],
        default: "tab",
    },
    Setting {
        key: "sonny.task_tabs",
        group: "Tabs",
        name: "task tabs",
        label: "which tasks open a tab of their own: those asked for, or every one",
        about: "which tasks open in a tab of their own in Rex, Herdr or cmux: those an agent shows you or you open; or every task as its turn starts",
        values: &["asked", "every"],
        default: "asked",
    },
    Setting {
        key: "sonny.most_task_tabs",
        group: "Tabs",
        name: "most task tabs",
        label: "the most task tabs a lead keeps open; 0 for no limit",
        about: "task tabs a lead keeps open in its multiplexer: past it, a new one closes the one you used least recently, never one you have not looked at yet, that needs you, failed or runs something it asked for (with only unseen ones to close, the new one waits for /status); 0 for no limit",
        values: &[],
        default: "32",
    },
    Setting {
        key: "sonny.commons",
        group: "Commons and sky",
        name: "commons",
        label: "whether agents have the commons; read when Sonny starts",
        about: "whether agents have the commons: its tool, its skill and the roles' lines about it; read when Sonny starts",
        values: SWITCH,
        default: "true",
    },
    Setting {
        key: "sonny.boards",
        group: "Commons and sky",
        name: "boards",
        label: "whether agents have boards; read when Sonny starts",
        about: "whether agents have boards, work in the commons they take: the commons tool's work fields, the commons skill's Boards section, and start_task's board and agents; only with the commons; read when Sonny starts",
        values: SWITCH,
        default: "true",
    },
    Setting {
        key: "sonny.commons_invites",
        group: "Commons and sky",
        name: "commons invites",
        label: "the fewest commons threads a day that send invites; 0 for none",
        about: "least commons threads a day that send invites, the square root of the week's agents if more, 0 for none; each answered thread adds one, up to as many again",
        values: &[],
        default: "3",
    },
    Setting {
        key: "sonny.commons_pointer",
        group: "Commons and sky",
        name: "commons pointer",
        label: "whether a new task's brief names commons threads sharing its words",
        about: "whether a new task's brief ends with a line naming up to three commons threads whose titles share at least two of its words, the rarer words weighing more; read when Sonny starts",
        values: SWITCH,
        default: "true",
    },
    Setting {
        key: "sonny.sources.commons.digest",
        group: "Commons and sky",
        name: "commons digest",
        label: "how often at most an agent hears of new posts in its threads",
        about: "how often at most an agent hears of new posts in the commons threads it posted in, as 30s, 15m or 1h; 0 for as they come. The commons is a source, so steer sets what cuts in, as for yours",
        values: &[],
        default: "15m",
    },
    Setting {
        key: "sonny.sky_haikus",
        group: "Commons and sky",
        name: "sky haikus",
        label: "a haiku from the sky's busiest agent each time the title passes",
        about: "a haiku from the agent the sky finds busiest, written by a copy of it that calls no tool each time the title passes",
        values: SWITCH,
        default: "true",
    },
    Setting {
        key: "sonny.auto_update",
        group: "This machine",
        name: "auto update",
        label: "download new releases and open the next window on them",
        about: "a check for a new release at a window's start and every 30 minutes; the release tarball's is downloaded and checked beside the running one and the next window opens on it, Homebrew's said in the footer for sonny upgrade. Off, sonny upgrade still updates",
        values: SWITCH,
        default: "true",
    },
    Setting {
        key: "sonny.prevent_idle_sleep",
        group: "This machine",
        name: "prevent idle sleep",
        label: "keep this Mac awake while it runs a linked host's call",
        about: "this Mac kept from idle sleep while it runs a call a linked host's agents made of it (browser, desktop, voice, shell), as Codex's Prevent sleep while running keeps it while a turn runs; let go as the last call ends. Closing the lid still sleeps it",
        values: SWITCH,
        default: "true",
    },
    Setting {
        key: "sonny.start_at_boot",
        group: "This machine",
        name: "start at boot",
        label: "start the daemon when this machine starts, at login on a Mac",
        about: "the daemon starts when this machine does (at login on a Mac), so a box's agents keep working after a restart",
        values: SWITCH,
        default: "false",
    },
    Setting {
        key: VOICE,
        group: "Voice",
        name: "voice",
        label: "the voice /voice speaks in",
        about: "the voice `/voice` speaks in, one of its model's: Nova Sonic's, `matthew` unset, or GPT-Live's, `marin` unset; read as `/voice` starts",
        values: SONIC_VOICES,
        default: "matthew",
    },
    Setting {
        key: "sonny.voice.silence",
        group: "Voice",
        name: "silence",
        label: "how long a silence ends what you say to /voice",
        about: "how long a silence ends what you say to `/voice` on Nova Sonic: short (1.5 s), medium (1.75 s) or long (about 2 s); GPT-Live hears turns itself; read as `/voice` starts",
        values: &["short", "medium", "long"],
        default: "medium",
    },
    Setting {
        key: "sonny.voice.microphone",
        group: "Voice",
        name: "microphone",
        label: "the mic /voice hears through, by name; unset, the system's",
        about: "the microphone `/voice` hears through, by the name the system gives it, on the machine whose mic it is (the Mac you type from, over SSH); unset, the system's own; a name not there stops `/voice` with the names that are; read as `/voice` starts",
        values: &[],
        default: "",
    },
    Setting {
        key: "sonny.voice.speaker",
        group: "Voice",
        name: "speaker",
        label: "the speaker /voice speaks through, by name; unset, the system's",
        about: "the speaker `/voice` speaks through, by the name the system gives it, as the microphone is named; unset, the system's own; read as `/voice` starts",
        values: &[],
        default: "",
    },
    Setting {
        key: "sonny.listen.on",
        group: "Voice",
        name: "listen",
        label: "read replies aloud with Amazon Polly: the listen mark, /listen",
        about: "whether `/listen`, `/listen auto` and the listen mark under an agent's reply read replies aloud, word for word, with Amazon Polly's generative voices; it needs AWS credentials allowed to use `polly:StartSpeechSynthesisStream`; off, no mark is drawn and `/listen` says how to turn it on; read as a window opens and as `/config` closes",
        values: SWITCH,
        default: "false",
    },
    Setting {
        key: "sonny.listen.voice",
        group: "Voice",
        name: "listen voice",
        label: "the Polly generative voice /listen reads in, by name",
        about: "the Amazon Polly generative voice `/listen` reads in, by Polly's name for it (`Matthew`, `Ruth`, `Stephen` and others); read as a reading starts its helper",
        values: &[],
        default: "Matthew",
    },
    Setting {
        key: "sonny.listen.region",
        group: "Voice",
        name: "listen region",
        label: "the AWS region Polly runs in for /listen; unset, the AWS chain's",
        about: "the AWS region Amazon Polly runs in for `/listen`, one with its generative voices, such as us-east-1 or us-west-2; unset, the region the AWS chain gives; read as a reading starts its helper",
        values: &[],
        default: "",
    },
    Setting {
        key: "sonny.sky_haiku_daily",
        group: "",
        name: "sky haiku daily",
        label: "",
        about: "the most haikus a day; 0 for no limit, the title's hold keeping them a hold apart",
        values: &[],
        default: "0",
    },
    Setting {
        key: "sonny.sky_haiku_keep",
        group: "",
        name: "sky haiku keep",
        label: "",
        about: "the hours haikus are kept, for a replay to show the one up at its time; 0 keeps them all",
        values: &[],
        default: "24",
    },
    Setting {
        key: "sonny.sky_haiku_window",
        group: "",
        name: "sky haiku window",
        label: "",
        about: "the minutes of messages and tool calls that make an agent the sky's busiest",
        values: &[],
        default: "10",
    },
    Setting {
        key: "sonny.sky_haiku_margin",
        group: "",
        name: "sky haiku margin",
        label: "",
        about: "how much busier, in percent, an agent must be than the busiest to take the title, so it does not flicker",
        values: &[],
        default: "50",
    },
    Setting {
        key: "sonny.sky_haiku_hold",
        group: "",
        name: "sky haiku hold",
        label: "",
        about: "the minutes the busiest keeps the title before another can take it",
        values: &[],
        default: "10",
    },
    Setting {
        key: "sonny.commons_invite_tokens",
        group: "",
        name: "commons invite tokens",
        label: "",
        about: "the tokens of work an invite pays for: the budget of the one turn it starts, a golden ticket's twice that; later replies reach the agent through its follow",
        values: &[],
        default: "1000000",
    },
    Setting {
        key: "sonny.tool_processes",
        group: "",
        name: "tool processes",
        label: "",
        about: "processes Sonny runs for agents' tool calls at once in all, each agent at most half; 0 for four times the CPUs",
        values: &[],
        default: "0",
    },
    Setting {
        key: "sonny.lookout_waiting",
        group: "",
        name: "lookout waiting",
        label: "",
        about: "events from your sources that wait for each follow of one agent while it is busy: past it, that follow's newer ones are not kept, and the agent's next note says how many, from where and when; 0 for no limit",
        values: &[],
        default: "1024",
    },
    Setting {
        key: "sonny.voice.model",
        group: "",
        name: "voice model",
        label: "",
        about: "the voice model `/voice` puts in front of a window's agent, as PROVIDER/MODEL: Nova Sonic on Bedrock Runtime with the AWS credentials Bedrock uses, or GPT-Live on OpenAI (`openai/gpt-live-1.1`) with `OPENAI_API_KEY`; read as `/voice` starts",
        values: &[],
        default: "bedrock/amazon.nova-2-5-sonic",
    },
    Setting {
        key: "sonny.voice.region",
        group: "",
        name: "voice region",
        label: "",
        about: "the AWS region Nova Sonic runs in for `/voice`: us-east-1, us-west-2, eu-north-1 or ap-northeast-1; unset, the region the AWS chain gives",
        values: &[],
        default: "",
    },
    Setting {
        key: "sonny.voice.profile",
        group: "",
        name: "voice profile",
        label: "",
        about: "the profile the voice model is told, the folder's `.agents/voice/NAME.md`, else `~/.agents/voice/NAME.md`, else Sonny's own; unset, the model's own, `voice` for Nova Sonic and `gpt-live` for GPT-Live, as their tools differ; read as `/voice` starts",
        values: &[],
        default: "voice",
    },
    Setting {
        key: "sonny.lookout_trailer",
        group: "Agents",
        name: "lookout trailer",
        label: "what ends every lookout note: when to reply to it",
        about: "what ends every note under a `[lookout]` header, read as each note goes; by default, unseen news, not instructions, with no routine updates unless asked; `none` for none",
        values: &[],
        default: "when to reply",
    },
];

/// The `sonny-config` skill: where the settings live and every key of the
/// file, from [`SETTINGS`], so it says what this Sonny reads.
pub fn skill() -> String {
    let rows: Vec<String> = SETTINGS
        .iter()
        .map(|setting| {
            let values = match setting.values {
                _ if setting.key == OPENS => "`folder`, or an agent's whole name".to_owned(),
                _ if setting.key == VOICE => format!(
                    "Nova Sonic's {}; GPT-Live's {}",
                    SONIC_VOICES.join(", "),
                    LIVE_VOICES.join(", ")
                ),
                [] if number(setting) => "a whole number".to_owned(),
                [] if span(setting) => "a span, as `30s`, `15m` or `1h`".to_owned(),
                [] => "a name".to_owned(),
                values => (values.iter())
                    .map(|value| format!("`{value}`"))
                    .collect::<Vec<_>>()
                    .join(", "),
            };
            let listed = match setting.group {
                "" => "the file only".to_owned(),
                group => format!("{group}: {}", setting.name),
            };
            format!(
                "| `{}` | {} | {values} | {} | {listed} |",
                setting.key, setting.about, setting.default
            )
        })
        .collect();
    let table = format!(
        "| Key | What it sets | Values | Unset | In `/config` |\n| --- | --- | --- | --- | --- |\n{}",
        rows.join("\n")
    );
    include_str!("../skills/sonny-config/SKILL.md")
        .replace("{{VERSION}}", env!("CARGO_PKG_VERSION"))
        .replace("{{SETTINGS}}", &table)
}

/// What the keys say: open in `/config`.
pub enum Key {
    Stay,
    Close,
}

/// The settings `/config` lists, by their place in [`SETTINGS`], in its
/// groups' order.
fn listed() -> Vec<usize> {
    (GROUPS.iter())
        .flat_map(|group| (SETTINGS.iter().enumerate()).filter(move |(_, s)| s.group == *group))
        .map(|(at, _)| at)
        .collect()
}

/// `/config`: a list like any other, its settings under their groups'
/// names, typing narrowing it to the settings it finds.
pub struct View {
    path: PathBuf,
    /// Each setting's value in the file, `None` for its default.
    values: Vec<Option<String>>,
    /// The settings listed, by their place in [`SETTINGS`].
    listed: Vec<usize>,
    /// The listed settings' names and labels, narrowed and picked.
    picker: crate::list::Picker,
    /// The name being typed for the picked setting.
    typing: Option<String>,
    /// What the last change came to: saved, or why not.
    said: Option<Result<String, String>>,
    /// The agent the window shows, which `sonny opens` steps to.
    shown: Option<String>,
}

impl View {
    /// The file as it is, in the window of agent `shown`; an unreadable
    /// or invalid one is refused, as every other reader refuses it.
    pub fn open(shown: &str) -> Result<Self, String> {
        let path = agent_client::config::path().ok_or("HOME is not set")?;
        let mut view = Self::at(path);
        view.shown = Some(shown.to_owned());
        view.values = view.read()?;
        Ok(view)
    }

    /// The view of the file at `path`, not yet read.
    fn at(path: PathBuf) -> Self {
        let listed = listed();
        let rows = (listed.iter())
            .map(|&at| (SETTINGS[at].name.to_owned(), SETTINGS[at].label.to_owned()))
            .collect();
        View {
            path,
            values: vec![None; SETTINGS.len()],
            listed,
            picker: crate::list::Picker::new(rows, 0),
            typing: None,
            said: None,
            shown: None,
        }
    }

    /// The setting picked, by its place in [`SETTINGS`]; none when typing
    /// finds none.
    fn picked(&self) -> Option<usize> {
        self.picker.chosen().map(|at| self.listed[at])
    }

    fn read(&self) -> Result<Vec<Option<String>>, String> {
        agent_client::config::read(&self.path)?;
        let text = std::fs::read_to_string(&self.path).unwrap_or_default();
        let table: toml::Table = text.parse().unwrap_or_default();
        Ok(SETTINGS
            .iter()
            .map(|setting| {
                // A key under a table, a table's within another's too.
                let mut path = setting.key.split('.');
                let first = table.get(path.next().unwrap_or_default());
                let value = path.try_fold(first, |at, key| Some(at?.get(key))).flatten();
                value.and_then(|v| match v {
                    toml::Value::Boolean(on) => Some(on.to_string()),
                    toml::Value::Integer(n) => Some(n.to_string()),
                    toml::Value::Array(list) if list.is_empty() => Some("none".into()),
                    toml::Value::String(text) if text.is_empty() => Some("none".into()),
                    toml::Value::Array(list) => Some(
                        (list.iter().filter_map(toml::Value::as_str))
                            .collect::<Vec<_>>()
                            .join(", "),
                    ),
                    v => v.as_str().map(str::to_owned),
                })
            })
            .collect())
    }

    /// Writes setting `at`'s `value`, `None` for its default, and reads
    /// the file again.
    fn write(&mut self, at: usize, value: Option<String>) {
        let setting = &SETTINGS[at];
        let value = value.map(|value| match (setting.values == SWITCH, number(setting)) {
            _ if setting.values == TRAILERS => toml::Value::Array(
                (value.split(", ").filter(|part| *part != "none"))
                    .map(|part| toml::Value::String(part.to_owned()))
                    .collect(),
            ),
            // No lookout trailer is written as an empty one; nothing
            // typed is the default again.
            _ if setting.key == "sonny.lookout_trailer" && value == "none" => {
                toml::Value::String(String::new())
            }
            (true, _) => toml::Value::Boolean(value == "true"),
            (_, true) => value
                .parse()
                .map_or(toml::Value::String(value), toml::Value::Integer),
            _ => toml::Value::String(value),
        });
        let written = agent_client::config::write(&self.path, &[(setting.key, value.clone())])
            .and_then(|()| self.read());
        self.said = Some(match written {
            Ok(values) => {
                self.values = values;
                let said = match &value {
                    Some(value) => format!("{} = {value}", setting.name),
                    None => format!("{} is its default again", setting.name),
                };
                // The setting is the job: it is set up or taken away now.
                match setting.key {
                    "sonny.start_at_boot" => {
                        let on = value.as_ref().and_then(toml::Value::as_bool) == Some(true);
                        crate::boot::apply(on).map(|done| format!("{said}: {done}"))
                    }
                    _ => Ok(said),
                }
            }
            Err(error) => Err(error),
        });
    }

    /// Setting `at`'s values and default: the voice's are those of the
    /// model the file names, GPT-Live's or Nova Sonic's.
    fn choices(&self, at: usize) -> (&'static [&'static str], &'static str) {
        let setting = &SETTINGS[at];
        if setting.key != VOICE {
            return (setting.values, setting.default);
        }
        let model = SETTINGS.iter().position(|s| s.key == VOICE_MODEL);
        let live = model
            .and_then(|model| self.values[model].as_deref())
            .is_some_and(|model| model.starts_with("openai/"));
        match live {
            true => (LIVE_VOICES, LIVE_VOICES[0]),
            false => (SONIC_VOICES, SONIC_VOICES[0]),
        }
    }

    /// The next of the picked setting's values, `by` steps on, through
    /// its default and round again.
    fn step(&mut self, by: isize) {
        let Some(at) = self.picked() else {
            return;
        };
        let setting = &SETTINGS[at];
        if setting.values.is_empty() {
            return;
        }
        // The default first, then each value that is not the default
        // written out: for what sonny opens, the folder, then the agent
        // this window shows; for the voice, its model's.
        let (choices, default) = self.choices(at);
        let values: Vec<&str> = match setting.key {
            OPENS => self.shown.as_deref().into_iter().collect(),
            _ => (choices.iter())
                .copied()
                .filter(|value| *value != default)
                .collect(),
        };
        let now = match &self.values[at] {
            None => 0,
            Some(value) => (values.iter())
                .position(|v| v == value)
                .map_or(0, |at| at as isize + 1),
        };
        let next = (now + by).rem_euclid(values.len() as isize + 1) as usize;
        self.write(at, next.checked_sub(1).map(|at| values[at].to_owned()));
    }

    pub fn event(&mut self, event: &Event) -> Key {
        if let Event::Paste(text) = event
            && let Some(typed) = &mut self.typing
        {
            typed.push_str(text.lines().next().unwrap_or_default());
            return Key::Stay;
        }
        if let Event::Key(key) = event
            && key.kind != KeyEventKind::Release
            && let Some(typed) = &mut self.typing
        {
            match key.code {
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Key::Close;
                }
                KeyCode::Char(c) => typed.push(c),
                KeyCode::Backspace => {
                    typed.pop();
                }
                KeyCode::Esc => self.typing = None,
                KeyCode::Enter => {
                    let typed = self.typing.take().unwrap_or_default();
                    let typed = typed.trim();
                    if let Some(at) = self.picked() {
                        self.write(at, (!typed.is_empty()).then(|| typed.to_owned()));
                    }
                }
                _ => {}
            }
            return Key::Stay;
        }
        let Event::Key(key) = event else {
            if let Event::Paste(_) = event {
                self.said = None;
                self.picker.event(event);
            }
            return Key::Stay;
        };
        if key.kind == KeyEventKind::Release {
            return Key::Stay;
        }
        self.said = None;
        let picked = self.picked();
        let named = picked.is_some_and(|at| SETTINGS[at].values.is_empty());
        let set = picked.is_some_and(|at| self.values[at].is_some());
        match key.code {
            KeyCode::Left => self.step(-1),
            KeyCode::Right => self.step(1),
            KeyCode::Enter if named => {
                self.typing = picked.map(|at| self.values[at].clone().unwrap_or_default())
            }
            KeyCode::Enter => self.step(1),
            // With nothing typed to take back, the picked value goes back
            // to its default.
            KeyCode::Backspace if self.picker.filter().is_empty() && set => {
                if let Some(at) = picked {
                    self.write(at, None);
                }
            }
            KeyCode::Delete if set => {
                if let Some(at) = picked {
                    self.write(at, None);
                }
            }
            _ => {
                if self.picker.event(event) == crate::list::Act::Close {
                    return Key::Close;
                }
            }
        }
        Key::Stay
    }

    /// The listed settings `width` wide under a blank row, at most a
    /// list's rows and only `room` in all, the pick among them: under
    /// their groups' bold names with nothing typed, best first once typing
    /// narrows them. Each is its name, its value, and what it does, muted;
    /// a value set in the file is in ink and a default muted, so what was
    /// changed stands out.
    pub fn rows(&self, width: usize, room: usize) -> Vec<Line<'static>> {
        let shown = self.picker.shown();
        let pick = self.picker.at();
        let wide = (self.listed.iter())
            .map(|&at| SETTINGS[at].name.width())
            .max()
            .unwrap_or(0);
        let value = |at: usize| match &self.values[at] {
            Some(value) => value.clone(),
            None => self.choices(at).1.to_owned(),
        };
        // Values past this many columns are cut, so the labels line up; a
        // default never is.
        const VALUE_MAX: usize = 16;
        let most = |at: usize| VALUE_MAX.max(SETTINGS[at].default.width());
        let values_wide = (shown.iter())
            .map(|(row, _)| {
                let at = self.listed[*row];
                value(at).width().min(most(at))
            })
            .max()
            .unwrap_or(0);
        let mut lines = Vec::new();
        let mut picked = 0;
        let mut group = "";
        let grouped = self.picker.filter().is_empty();
        for (i, (row, found)) in shown.iter().enumerate() {
            let at = self.listed[*row];
            let setting = &SETTINGS[at];
            if grouped && setting.group != group {
                group = setting.group;
                // In the first column, its rows in the words' column.
                lines.push(Line::from(group.to_owned()).bold());
            }
            let typed = (i == pick).then_some(self.typing.as_ref()).flatten();
            let shown = match typed {
                Some(typed) => typed.clone(),
                None => crate::transcript::cut(&value(at), most(at)),
            };
            let pad = " ".repeat(wide.saturating_sub(setting.name.width()));
            let gap = " ".repeat(values_wide.saturating_sub(shown.width()) + 2);
            let room = width.saturating_sub(crate::list::INDENT + wide + 2 + values_wide + 2 + 1);
            let mut spans = vec![Span::raw(" ".repeat(crate::list::INDENT))];
            for (at, c) in setting.name.chars().enumerate() {
                let c = Span::raw(c.to_string());
                spans.push(if found.contains(&at) { c.bold() } else { c });
            }
            spans.push(Span::raw(format!("{pad}  ")));
            spans.push(match self.values[at].is_some() || typed.is_some() {
                true => Span::raw(shown),
                false => Span::raw(shown).dim(),
            });
            spans.push(Span::raw(gap));
            spans.push(Span::raw(crate::transcript::cut(setting.label, room)).dim());
            let mut line = Line::from(spans);
            if i == pick {
                picked = lines.len();
                crate::list::pick(&mut line);
            }
            lines.push(line);
        }
        let shown = lines
            .len()
            .min(crate::list::ROWS)
            .min(room.saturating_sub(1));
        let first = (picked + 1)
            .saturating_sub(shown)
            .min(lines.len().saturating_sub(shown));
        // The group's name over its first row, where there is room.
        let first = match first.checked_sub(1) {
            Some(above) if picked < first + shown - 1 && lines[above].spans.len() == 1 => above,
            _ => first,
        };
        let mut out = vec![Line::default()];
        out.extend(lines.into_iter().skip(first).take(shown));
        out
    }

    /// The composer's line: the name being typed, what the last change
    /// came to, or what is typed to find a setting; and where the cursor
    /// goes when one is.
    pub fn line(&self) -> (Line<'static>, Option<u16>) {
        if let Some(typed) = &self.typing {
            let line = Line::from(vec![Span::raw("› ").bold(), Span::raw(typed.clone())]);
            return (line, Some(2 + typed.width() as u16));
        }
        let what = match &self.said {
            Some(Ok(saved)) => Span::raw(format!("saved {saved}")).fg(Color::Green),
            Some(Err(error)) => Span::raw(format!("✗ {error}")),
            None => {
                let (line, cursor) = self.picker.line("find a setting");
                return (line, Some(cursor));
            }
        };
        (Line::from(vec![Span::raw("› ").bold(), what]), None)
    }

    /// The keys the picked setting takes, in `width` columns. The muted
    /// words after them come only where they fit whole.
    pub fn keys(&self, width: usize) -> Line<'static> {
        let file = crate::tilde(&self.path.display().to_string());
        use crate::hint::{Enter, Esc, Keys};
        let picked = self.picked();
        let named = picked.is_some_and(|at| SETTINGS[at].values.is_empty());
        let mut keys = match (&self.typing, named) {
            (Some(_), _) => Keys::new().enter(Enter::Save).esc(Esc::Cancel),
            (None, true) => Keys::new().pick().enter(Enter::Choose),
            (None, false) => Keys::new().pick().key("←→", "change"),
        };
        if self.typing.is_none() {
            if picked.is_some_and(|at| self.values[at].is_some()) {
                keys = keys.key("⌫", "default");
            }
            keys = keys.esc(Esc::Close);
        }
        let mut spans = crate::hint::under(&keys, width);
        let after = match self.typing {
            Some(_) => "  empty for the default".to_owned(),
            None => format!("  {file}"),
        };
        if Line::from(spans.clone()).width() + after.width() <= width {
            spans.push(Span::raw(after).dim());
        }
        Line::from(spans)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_config_skill_lists_every_key_as_this_sonny_reads_it() {
        let skill = skill();
        assert!(skill.starts_with("---\nname: sonny-config\n"));
        assert!(!skill.contains("{{"));
        assert!(skill.contains(env!("CARGO_PKG_VERSION")));
        for setting in SETTINGS {
            assert!(
                skill.contains(&format!("| `{}` |", setting.key)),
                "{}",
                setting.key
            );
        }
        assert!(skill.contains("| `sonny.margin_opens` |"));
        assert!(skill.contains("`always`, `unless-closed`, `never` | always |"));
        assert!(skill.contains("| `sonny.commons_invites` |"));
        assert!(skill.contains("| a whole number | 3 | Commons and sky: commons invites |"));
        assert!(skill.contains("| `sonny.tool_processes` |"));
        assert!(skill.contains("| 0 | the file only |"));
    }
    use ratatui::crossterm::event::KeyEvent;

    fn press(view: &mut View, code: KeyCode) {
        view.event(&Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    }

    /// The longest a setting's label runs, as the Rulebook's `label-max`.
    const LABEL_MAX: usize = 70;

    /// Narrows `view` to the setting named `name`, as typing it does.
    fn find(view: &mut View, name: &str) {
        view.picker.narrow(name.to_owned());
        assert_eq!(view.picked().map(|at| SETTINGS[at].name), Some(name));
    }

    #[test]
    fn every_key_the_file_takes_is_listed() {
        // A key or value the reader does not take would be refused.
        let dir = std::env::temp_dir().join(format!("sonny-config-keys-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut view = View::at(dir.join("config.toml"));
        for (at, setting) in SETTINGS.iter().enumerate() {
            let named = match (number(setting), span(setting)) {
                // Wide enough for a text width.
                (true, _) => "70",
                (_, true) => "15m",
                _ if setting.key == VOICE_MODEL => "openai/gpt-live-1.1",
                _ => "a/b",
            };
            let value = setting.values.last().copied().unwrap_or(named);
            view.write(at, Some(value.to_owned()));
            assert!(matches!(view.said, Some(Ok(_))), "{:?}", view.said);
            assert_eq!(view.values[at].as_deref(), Some(value));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn config_lists_the_groups_with_one_line_labels_and_keeps_tuning_in_the_file() {
        // Every group has settings, and every setting a person changes is
        // in one, under a plain name and a label of one short line.
        for group in GROUPS {
            assert!(SETTINGS.iter().any(|s| s.group == *group), "{group}");
        }
        for setting in SETTINGS {
            assert!(
                setting.group.is_empty() || GROUPS.contains(&setting.group),
                "{}",
                setting.key
            );
            if !setting.group.is_empty() {
                assert!(
                    !setting.label.is_empty()
                        && setting.label.chars().count() <= LABEL_MAX
                        && !setting.label.contains('\n'),
                    "{}: {}",
                    setting.key,
                    setting.label
                );
                assert!(!setting.name.contains(['_', '.']), "{}", setting.name);
            }
        }
        assert_eq!(listed().len(), 53);
        // What only tunes stays in the file, and in the reference.
        for key in [
            "sonny.sky_haiku_daily",
            "sonny.sky_haiku_keep",
            "sonny.sky_haiku_window",
            "sonny.sky_haiku_margin",
            "sonny.sky_haiku_hold",
            "sonny.commons_invite_tokens",
            "sonny.tool_processes",
            "sonny.lookout_waiting",
            "sonny.voice.model",
            "sonny.voice.region",
            "sonny.voice.profile",
        ] {
            let at = SETTINGS.iter().position(|s| s.key == key).unwrap();
            assert!(!listed().contains(&at), "{key}");
            assert!(skill().contains(&format!("| `{key}` |")), "{key}");
        }
    }

    #[test]
    fn config_is_a_list_of_eight_rows_under_bold_group_names_that_typing_narrows() {
        let mut view = View::at(PathBuf::from("/nowhere/config.toml"));
        view.values[0] = Some("openai/gpt".into());
        let text =
            |lines: &[Line]| -> Vec<String> { lines.iter().map(|l| l.to_string()).collect() };
        let rows = view.rows(100, 40);
        assert_eq!(rows.len(), 1 + crate::list::ROWS, "{:?}", text(&rows));
        assert_eq!(rows[0].to_string(), "");
        // The group's name in the first column, its rows in the words'.
        assert_eq!(rows[1].to_string(), "Models");
        assert!(
            rows[1]
                .style
                .add_modifier
                .contains(ratatui::style::Modifier::BOLD)
        );
        // The pick reversed; a value set in ink, a default muted.
        let model = rows[2].to_string();
        assert!(
            model.starts_with("  model  ") && model.contains("openai/gpt"),
            "{model}"
        );
        assert!(rows[2].spans.iter().skip(1).all(|s| {
            s.style
                .add_modifier
                .contains(ratatui::style::Modifier::REVERSED)
        }));
        let provider = &rows[3];
        let default = provider
            .spans
            .iter()
            .find(|s| s.content == "AGENT_PROVIDER")
            .unwrap();
        assert!(
            default
                .style
                .add_modifier
                .contains(ratatui::style::Modifier::DIM)
        );
        assert!(
            rows.iter().all(|row| row.width() <= 100),
            "{:?}",
            text(&rows)
        );
        // Down past the eighth row scrolls, the pick in view.
        for _ in 0..12 {
            press(&mut view, KeyCode::Down);
        }
        let rows = view.rows(100, 40);
        assert_eq!(rows.len(), 1 + crate::list::ROWS);
        assert!(
            text(&rows)
                .iter()
                .any(|row| row.trim_start().starts_with("lead profile")),
            "{:?}",
            text(&rows)
        );
        // Up from the first wraps to the last.
        let mut view = View::at(PathBuf::from("/nowhere/config.toml"));
        press(&mut view, KeyCode::Up);
        assert_eq!(
            view.picked().map(|at| SETTINGS[at].name),
            Some("listen region")
        );
        // Typing narrows, best first, without group names.
        let mut view = View::at(PathBuf::from("/nowhere/config.toml"));
        for c in "view".chars() {
            press(&mut view, KeyCode::Char(c));
        }
        assert_eq!(view.picked().map(|at| SETTINGS[at].key), Some("sonny.view"));
        let rows = text(&view.rows(100, 40));
        assert!(rows[1].starts_with("  view "), "{rows:?}");
        assert!(rows.iter().all(|row| !row.starts_with("View")), "{rows:?}");
        assert_eq!(view.line().0.to_string(), "› view");
        // Backspace takes a letter back; Esc closes.
        press(&mut view, KeyCode::Backspace);
        assert_eq!(view.picker.filter(), "vie");
        assert!(matches!(
            view.event(&Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))),
            Key::Close
        ));
        // Nothing typed, the composer asks.
        let view = View::at(PathBuf::from("/nowhere/config.toml"));
        assert_eq!(view.line().0.to_string(), "› find a setting");
        assert_eq!(
            view.keys(80).to_string(),
            "↑↓ pick · enter choose · esc close  /nowhere/config.toml"
        );
        // Short of room, the file goes whole, then the keys as every
        // key line's do: no word is cut.
        assert_eq!(
            view.keys(50).to_string(),
            "↑↓ pick · enter choose · esc close"
        );
        assert_eq!(view.keys(30).to_string(), "enter choose · esc close");
    }

    #[test]
    fn a_value_the_reader_refuses_is_said_and_not_written() {
        let dir = std::env::temp_dir().join(format!("sonny-config-refused-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "[sonny]\ntext_width = 120\n").unwrap();
        let mut view = View::at(path.clone());
        view.values = view.read().unwrap();
        find(&mut view, "text width");
        press(&mut view, KeyCode::Enter);
        for _ in 0..3 {
            press(&mut view, KeyCode::Backspace);
        }
        press(&mut view, KeyCode::Char('2'));
        press(&mut view, KeyCode::Char('0'));
        press(&mut view, KeyCode::Enter);
        assert!(
            matches!(&view.said, Some(Err(e)) if e.contains("at least 40, not 20")),
            "{:?}",
            view.said
        );
        let at = view.picked().unwrap();
        assert_eq!(view.values[at].as_deref(), Some("120"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[sonny]\ntext_width = 120\n"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_lookout_trailer_typed_none_is_written_empty_and_nothing_typed_is_the_default() {
        let dir = std::env::temp_dir().join(format!("sonny-config-trailer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "[sonny]\n").unwrap();
        let mut view = View::at(path.clone());
        view.values = view.read().unwrap();
        find(&mut view, "lookout trailer");
        press(&mut view, KeyCode::Enter);
        for c in "none".chars() {
            press(&mut view, KeyCode::Char(c));
        }
        press(&mut view, KeyCode::Enter);
        let at = view.picked().unwrap();
        assert_eq!(view.values[at].as_deref(), Some("none"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[sonny]\nlookout_trailer = \"\"\n"
        );
        let trailer = |path| {
            agent_client::config::read(path)
                .unwrap()
                .sonny
                .lookout_trailer
        };
        assert_eq!(trailer(&path), "");
        press(&mut view, KeyCode::Enter);
        for _ in 0.."none".len() {
            press(&mut view, KeyCode::Backspace);
        }
        press(&mut view, KeyCode::Enter);
        assert_eq!(view.values[at], None);
        assert_eq!(trailer(&path), agent_client::config::LOOKOUT_TRAILER);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn values_step_through_the_default_and_names_are_typed() {
        let dir = std::env::temp_dir().join(format!("sonny-config-view-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "# mine\n[sonny]\nlead_effort = \"low\"\n").unwrap();
        let mut view = View::at(path.clone());
        view.values = view.read().unwrap();
        let value = |view: &View| view.values[view.picked().unwrap()].clone();
        find(&mut view, "lead effort");
        assert_eq!(value(&view).as_deref(), Some("low"));
        // The side chat: one that answers, then its default again either way.
        find(&mut view, "side chat");
        press(&mut view, KeyCode::Right);
        assert_eq!(value(&view).as_deref(), Some("answer"));
        assert!(matches!(&view.said, Some(Ok(said)) if said == "side chat = \"answer\""));
        press(&mut view, KeyCode::Right);
        assert_eq!(value(&view), None);
        press(&mut view, KeyCode::Left);
        assert_eq!(value(&view).as_deref(), Some("answer"));
        // A task's speed steps through the tiers, taken back to its starter's
        // with Delete, as Backspace takes back a letter typed.
        find(&mut view, "task speed");
        press(&mut view, KeyCode::Right);
        assert_eq!(value(&view).as_deref(), Some("standard"));
        press(&mut view, KeyCode::Delete);
        assert_eq!(value(&view), None);
        // Efforts step through every level.
        find(&mut view, "reviewer effort");
        press(&mut view, KeyCode::Left);
        assert_eq!(value(&view).as_deref(), Some("max"));
        press(&mut view, KeyCode::Enter);
        assert_eq!(value(&view), None);
        // The view steps through its three.
        find(&mut view, "view");
        press(&mut view, KeyCode::Right);
        assert_eq!(value(&view).as_deref(), Some("steps"));
        press(&mut view, KeyCode::Right);
        assert_eq!(value(&view).as_deref(), Some("verbose"));
        assert_eq!(
            agent_client::config::read(&path).unwrap().sonny.view,
            agent_client::config::View::Verbose
        );
        press(&mut view, KeyCode::Right);
        assert_eq!(value(&view), None);
        // A model is typed whole after Enter, and an empty one is the default.
        let mut view = View::at(path.clone());
        view.values = view.read().unwrap();
        assert_eq!(view.picked().map(|at| SETTINGS[at].key), Some("model"));
        press(&mut view, KeyCode::Enter);
        for c in "a/b".chars() {
            press(&mut view, KeyCode::Char(c));
        }
        assert_eq!(view.values[0], None);
        assert_eq!(view.line().0.to_string(), "› a/b");
        press(&mut view, KeyCode::Enter);
        assert_eq!(view.values[0].as_deref(), Some("a/b"));
        press(&mut view, KeyCode::Enter);
        for _ in 0..3 {
            press(&mut view, KeyCode::Backspace);
        }
        press(&mut view, KeyCode::Enter);
        assert_eq!(view.values[0], None);
        // The lead's effort back to its default with Backspace, nothing typed.
        press(&mut view, KeyCode::Down);
        press(&mut view, KeyCode::Down);
        assert_eq!(
            view.picked().map(|at| SETTINGS[at].name),
            Some("lead effort")
        );
        press(&mut view, KeyCode::Backspace);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "# mine\n[sonny]\nside_chat = \"answer\"\n"
        );
        // A switch is written as TOML's own.
        find(&mut view, "chime");
        press(&mut view, KeyCode::Right);
        assert_eq!(value(&view).as_deref(), Some("true"));
        assert!(agent_client::config::read(&path).unwrap().sonny.chime);
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .ends_with("chime = true\n")
        );
        press(&mut view, KeyCode::Right);
        assert_eq!(value(&view), None);
        // A value the reader refuses is said, and the file kept.
        find(&mut view, "task effort");
        std::fs::write(&path, "[sonny]\nbogus = \"x\"\n").unwrap();
        press(&mut view, KeyCode::Right);
        assert!(matches!(&view.said, Some(Err(e)) if e.contains("unknown key sonny.bogus")));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[sonny]\nbogus = \"x\"\n"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_voice_steps_through_the_voices_of_the_model_the_file_names() {
        let dir = std::env::temp_dir().join(format!("sonny-config-voice-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let voice = || agent_client::config::read(&path).unwrap().sonny.voice;
        let mut view = View::at(path.clone());
        view.values = view.read().unwrap();
        find(&mut view, "voice");
        let row = |view: &View| {
            (view.rows(120, 20).iter())
                .map(|line| line.to_string())
                .find(|line| line.contains("the voice /voice speaks in"))
                .unwrap()
        };
        // Nova Sonic's by default: matthew, then the next of its voices.
        assert!(row(&view).contains("matthew"), "{}", row(&view));
        press(&mut view, KeyCode::Right);
        assert_eq!(voice().voice(), "tiffany");
        // GPT-Live's once the file names it: marin unset, then cedar.
        std::fs::write(&path, "[sonny.voice]\nmodel = \"openai/gpt-live-1.1\"\n").unwrap();
        view.values = view.read().unwrap();
        assert!(row(&view).contains("marin"), "{}", row(&view));
        press(&mut view, KeyCode::Right);
        assert_eq!(voice().voice(), "cedar");
        press(&mut view, KeyCode::Left);
        assert_eq!(voice().voice, None);
        assert!(skill().contains("GPT-Live's marin, cedar"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn what_sonny_opens_steps_between_the_folder_and_the_agent_the_window_shows() {
        let dir = std::env::temp_dir().join(format!("sonny-config-opens-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let mut view = View::at(path.clone());
        view.shown = Some("work.lead".into());
        view.values = view.read().unwrap();
        find(&mut view, "sonny opens");
        let opens = || agent_client::config::read(&path).unwrap().sonny.opens;
        // The default, whole and muted.
        let row = |view: &View| {
            (view.rows(120, 20).iter())
                .map(|line| line.to_string())
                .find(|line| line.contains("sonny opens"))
                .unwrap()
        };
        assert!(
            row(&view).contains("this folder's lead  "),
            "{}",
            row(&view)
        );
        press(&mut view, KeyCode::Right);
        assert_eq!(
            opens(),
            agent_client::config::Opens::Agent("work.lead".into())
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[sonny]\nopens = \"work.lead\"\n"
        );
        assert!(row(&view).contains("work.lead"), "{}", row(&view));
        // Back to the folder: the key taken out.
        press(&mut view, KeyCode::Right);
        assert_eq!(opens(), agent_client::config::Opens::Folder);
        assert!(!std::fs::read_to_string(&path).unwrap().contains("opens"));
        press(&mut view, KeyCode::Left);
        assert_eq!(
            opens(),
            agent_client::config::Opens::Agent("work.lead".into())
        );
        // Another agent set in the file steps to this window's.
        std::fs::write(&path, "[sonny]\nopens = \"other.lead\"\n").unwrap();
        view.values = view.read().unwrap();
        press(&mut view, KeyCode::Right);
        assert_eq!(
            opens(),
            agent_client::config::Opens::Agent("work.lead".into())
        );
        assert!(skill().contains("| `sonny.opens` |"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
