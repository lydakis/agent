//! One process hosts every bot. Client sessions (stdio or Unix socket) speak
//! the same JSONL protocol; turns run as tasks; events fan out through a hub.
mod actives;
mod called;
mod companions;
mod handles;
mod hub;
mod lane;
mod reload;
mod session;
mod sign_ins;
mod socket;
mod steps;

mod turn;
mod writes;

use actives::{Actives, Slot};
use agent_runtime::{
    Error, Result,
    codec::{Family, IMAGES, IMAGES_BYTES, split_model},
    fail, fail_with,
    output::{self, Output},
    provider::{Listed, Provider, STREAMS_PER_CONNECTION, Transport, aws::signed_out},
    store::{
        Answer, Binding, Bot, Decision, Delivery, ENV_JSON, FOLDERS_JSON, Fork, Gate, MAX_GATES,
        Publication, RULES_JSON, Replaced, Settings, Started, Step, Stepped, Store, TurnOptions,
        Waiting, Wake, carry,
    },
    tools::{
        ANSWERED_ARGUMENTS, Choice, DECLARED_BYTES, Declare, MAX_DECLARED, Outcome, Prepared,
        Registry, Select, ToolList, is_digest,
    },
};
use handles::{Completion, Handles, Waiter, WakeFor, now_ms};
use hub::{Hub, replay};
use serde::Deserialize;
use serde_json::{Value, json};
use session::{Inbound, stdio_reader};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{mpsc, watch},
    task::JoinSet,
};
use turn::Turn;

/// Most admissions (submissions and creations) whose commits may be pending
/// at once. The service queues each with the storage worker and goes on to
/// the next request, so admissions that arrive together share a commit; an
/// idle one waits for no company. Anything else waits for those already
/// queued, and they are answered in the order they arrived.
const ADMISSION_WINDOW: usize = 32;
/// The longest the daemon's stop waits for the ends of the background
/// commands it ended to be recorded: each is asked to end, given its
/// grace, and its pipes read, so this bounds only a stuck disk.
const BACKGROUND_RECORDED: Duration = Duration::from_secs(5);
/// A canonical workspace in JSON: the path limit, every byte escaped.
const PATH_JSON: usize = 6 * 4096 + 2;
/// A model reference in JSON, at the limits `split_model` enforces.
const MODEL_JSON: usize = 64 + 1 + 6 * 256 + 2;
/// The rest of a reply or an event: its envelope, keys, numbers, and short
/// fixed strings.
const FIELDS_JSON: usize = 1024;
/// One gate in JSON without its tools: a tag at the name limit (plain
/// ASCII, never escaped), the keys, the longest expiry, and a separator.
const GATE_JSON: usize = 192;
/// The longest a fork may sit idle before the daemon deletes it: as long
/// as a hold, the longest any wait lasts.
const MAX_EXPIRE_MS: u64 = agent_runtime::store::HOLD_MAX_MS;
/// Idle bots whose time ran out but which still have work, such as a
/// command they started or a queued turn, are looked at again this often.
const EXPIRY_RETRY: Duration = Duration::from_secs(60);
/// Deletions one look starts at most; the rest wait for the next.
const EXPIRY_SWEEP: usize = 16;
/// The longest an attached message may wait for a call before it goes as a
/// steer: a year, as the clients' `attach_wait` bounds it.
const MAX_WAIT_MS: u64 = agent_client::config::MAX_ATTACH_WAIT_MS;
/// The most a turn's output schema may be, as JSON: well past any reply
/// shape a client asks for, and small beside the prompt's own limit.
const MAX_OUTPUT_SCHEMA_BYTES: usize = 64 * 1024;
/// Attached messages one look delivers at most; the rest follow at once.
const LAPSE_SWEEP: usize = 64;

/// Bytes and packets sent to one session.
#[derive(Clone, Copy, Default)]
struct Sends {
    bytes: usize,
    packets: usize,
}
impl Sends {
    /// What they take from the session's queue budget.
    fn cost(self) -> usize {
        self.bytes + self.packets * output::PACKET_BYTES
    }
}
impl std::ops::Add for Sends {
    type Output = Sends;
    fn add(self, other: Sends) -> Sends {
        Sends {
            bytes: self.bytes + other.bytes,
            packets: self.packets + other.packets,
        }
    }
}
/// What an admission sends its own session: its reply when it is answered,
/// and its event copies when the publisher delivers them, which can be later.
#[derive(Clone, Copy, Default)]
struct Bound {
    reply: Sends,
    events: Sends,
}
impl Bound {
    fn total(self) -> Sends {
        self.reply + self.events
    }
}

/// At least what an admission sends its own session once its commit lands:
/// its reply, and its event once per `deliveries`, each way the session
/// follows the bot. Queued admissions are answered back to back, faster than
/// any client reads, so what they send one session must fit its output queue
/// together. A creation answers with the bot's record, which repeats the
/// request's strings (escaped no longer than the request wrote them) and the
/// canonical workspace; a submission names its bot twice. A refusal says no
/// more, and may name what it refused. The event names the bot, the request
/// or creator, a workspace and a model.
/// `held` is the bytes of every tool set held, which a bot that follows
/// them shows with its own tools.
fn admission_bound(command: &Command, id: &Value, deliveries: usize, held: usize) -> Bound {
    let (reply, named, reply_workspace, gates) = match command {
        // A fork answers with the copy's record, which repeats its source's
        // and so is bounded only as any reply is; its event and its first
        // message's are each bounded as any event is.
        Command::Fork {
            submit: Some(_), ..
        } => {
            return Bound {
                reply: Sends {
                    bytes: output::MAX_EVENT,
                    packets: 1,
                },
                events: Sends {
                    bytes: 2 * deliveries * output::MAX_EVENT,
                    packets: 2 * deliveries,
                },
            };
        }
        Command::Create {
            bot,
            workspace,
            model,
            instructions,
            effort,
            tools,
            created_by,
            compaction_instructions,
            compaction_model,
            fallback,
            declare,
            settings,
            profile,
            metadata,
            sets,
            select,
            approve_sets,
            ..
        } => (
            // A bot that takes its creator's declared tools shows them too,
            // up to their bound, and those of the sets it follows, its
            // own or its creator's, up to every set held.
            output::encoded_len(&(
                id,
                bot,
                model,
                instructions,
                effort,
                tools,
                created_by,
                compaction_instructions,
                compaction_model,
                fallback,
                profile,
                sets,
                select,
            ))
            .map(|bytes| {
                bytes
                    + held
                    // Its metadata as held, at most the limit's: a larger
                    // one is refused, and is not measured here.
                    + metadata_json(metadata)
                    // The sets it names that no set holds, again; one made
                    // by another takes its creator's choice, at most a
                    // declared list's bytes, and those names again.
                    + match created_by {
                        Some(_) => 2 * DECLARED_BYTES,
                        None => output::encoded_len(sets).unwrap_or(DECLARED_BYTES),
                    }
                    + match declare {
                        // A digest's list is shown whole, as is the creator's.
                        Some(Declare::Digest(_)) | None => DECLARED_BYTES + 128,
                        Some(declare) => {
                            output::encoded_len(declare).unwrap_or(DECLARED_BYTES) + 128
                        }
                    }
            }),
            output::encoded_len(&(bot, created_by, profile))
                .map(|bytes| bytes + metadata_json(metadata)),
            // The workspace, the writable folders, the Unix sockets,
            // canonical, the command rules and the variables, which the
            // reply's settings repeat; a bot another makes takes its
            // creator's rules and variables, and a sandboxed one's folders.
            usize::from(workspace.is_some()) * PATH_JSON
                + match created_by {
                    Some(_) => 2 * FOLDERS_JSON + RULES_JSON + 2 * ENV_JSON,
                    None => {
                        (settings.writable.len() * PATH_JSON).min(FOLDERS_JSON)
                            + (settings.unix_sockets.len() * PATH_JSON).min(FOLDERS_JSON)
                            + output::encoded_len(&settings.domains)
                                .unwrap_or(ENV_JSON)
                                .min(ENV_JSON)
                            + (settings.rules.as_ref())
                                .map_or(0, |rules| output::encoded_len(rules).unwrap_or(RULES_JSON))
                                .min(RULES_JSON)
                            + output::encoded_len(&settings.env)
                                .unwrap_or(ENV_JSON)
                                .min(ENV_JSON)
                    }
                },
            // Both the bot and its event carry its gates, most of them
            // inherited from its creator, so the command does not show
            // them. Each gate keeps only the bot's tools, which it lists,
            // and the sets it names: its own gate's, or with its
            // creator's, at most a declared list's bytes for all its gates
            // together.
            output::encoded_len(tools).map(|tools| {
                MAX_GATES * (GATE_JSON + tools)
                    + match created_by {
                        Some(_) => DECLARED_BYTES,
                        None => output::encoded_len(approve_sets)
                            .unwrap_or(DECLARED_BYTES)
                            .min(DECLARED_BYTES),
                    }
            }),
        ),
        Command::Submit {
            bot,
            request_id,
            model,
            effort,
            delivery,
            replaces,
            metadata,
            ..
        } => (
            // The handle of a replaced message names the bot once more.
            output::encoded_len(&(
                id,
                bot,
                bot,
                replaces.and(Some(bot)),
                request_id,
                model,
                effort,
                delivery,
            )),
            // Its event echoes the metadata changes it makes, at most the
            // limits' bytes: larger ones are refused.
            output::encoded_len(&(bot, request_id)).map(|bytes| {
                bytes
                    + metadata
                        .as_ref()
                        .map_or(0, |_| agent_runtime::store::metadata::CHANGES_JSON_BYTES)
            }),
            0,
            Ok(0),
        ),
        _ => return Bound::default(),
    };
    let gates = gates.unwrap_or(output::MAX_EVENT);
    let reply = reply.unwrap_or(output::MAX_EVENT) + reply_workspace + gates + FIELDS_JSON;
    let event = named.unwrap_or(output::MAX_EVENT) + PATH_JSON + MODEL_JSON + gates + FIELDS_JSON;
    Bound {
        reply: Sends {
            bytes: reply,
            packets: 1,
        },
        events: Sends {
            bytes: deliveries * event,
            packets: deliveries,
        },
    }
}

#[derive(Deserialize)]
pub struct Request {
    id: Value,
    #[serde(flatten)]
    command: Command,
    #[serde(skip)]
    workspace_error: Option<Error>,
}
impl Request {
    // Resolve explicit workspaces, and the folders a new bot may write, on
    // the session's read side, before it enters the shared dispatcher. The
    // resolved names are the ones checked for a bot caller and the ones
    // kept: resolved again later, a folder swapped for a link since the
    // check would be kept by where the link points. Keep errors for the
    // normal validation point, after authorization and request ordering.
    fn workspace_slot(&mut self) -> Option<&mut String> {
        match &mut self.command {
            Command::Create { workspace, .. }
            | Command::Fork { workspace, .. }
            | Command::Submit { workspace, .. } => workspace.as_mut(),
            _ => None,
        }
    }

    /// The folders a new bot may write, as its request names them.
    fn writable_slot(&mut self) -> Option<&mut Vec<String>> {
        match &mut self.command {
            Command::Create { settings, .. } if !settings.writable.is_empty() => {
                Some(&mut settings.writable)
            }
            _ => None,
        }
    }

    /// The paths to resolve, given away to be resolved off the runtime
    /// thread: [`Request::resolved`] puts them back.
    fn unresolved(&mut self) -> (Option<String>, Option<Vec<String>>) {
        let workspace = self.workspace_slot().cloned();
        let writable = self.writable_slot().map(std::mem::take);
        (workspace, writable)
    }

    fn resolved(&mut self, (workspace, writable): Resolved) {
        if let Some(found) = workspace {
            match found {
                Ok(real) => *self.workspace_slot().expect("a request named it") = real,
                Err(error) => self.workspace_error = Some(error),
            }
        }
        if let Some((found, given)) = writable {
            let slot = match &mut self.command {
                Command::Create { settings, .. } => &mut settings.writable,
                _ => unreachable!("only a create names writable folders"),
            };
            match found {
                Ok(real) => *slot = real,
                Err(error) => {
                    *slot = given;
                    self.workspace_error.get_or_insert(error);
                }
            }
        }
    }

    fn resolve_workspace(&mut self) {
        let paths = resolve(self.unresolved());
        self.resolved(paths);
    }
}
/// What [`resolve`] found for a request's paths: its folder, and its
/// writable folders with them as given.
type Resolved = (
    Option<Result<String>>,
    Option<(Result<Vec<String>>, Vec<String>)>,
);
/// A request's folder and writable folders, each by its real path.
fn resolve((given, writable): (Option<String>, Option<Vec<String>>)) -> Resolved {
    let folder = given.map(|path| workspace(&path));
    let writable = writable.map(|mut paths| {
        let given = paths.clone();
        (writable_real(&mut paths).map(|()| paths), given)
    });
    (folder, writable)
}
/// A declared call's answer: text, or parts in the order the model reads
/// them, text and pictures, as a provider's own tool results take them.
#[derive(Deserialize)]
#[serde(untagged)]
enum ToolOutput {
    Text(String),
    Parts(Vec<agent_runtime::codec::Part>),
}
/// A client's refusal of an answered call, which the model reads as the
/// call's error.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolError {
    code: String,
    detail: Option<String>,
}
/// What a message or a result says of an entry of the bot's history:
/// its `kind` and `body`, which are the client's, and the entry, its
/// `target`. A result's relation with no target is about its own call.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Relation {
    kind: String,
    target: Option<Target>,
    body: Option<Value>,
    /// A flag it raises on its entry, or lowers.
    raise: Option<String>,
    lower: Option<String>,
}
/// An entry of a bot's history: a node, and maybe one call within it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    node: i64,
    call_id: Option<String>,
}
/// The most bytes a relation's body may take as JSON.
const RELATION_BODY_BYTES: usize = 2048;
impl Relation {
    /// Checked as the store keeps it.
    fn checked(self) -> Result<agent_runtime::store::RelatesTo> {
        let invalid = |detail: &str| fail_with("invalid_relation", detail);
        if name("kind", &self.kind).is_err() {
            return invalid("kind is 1 to 128 of A-Z a-z 0-9 . _ -");
        }
        let body = self.body.map(|body| body.to_string());
        if body
            .as_ref()
            .is_some_and(|body| body.len() > RELATION_BODY_BYTES)
        {
            return invalid("body may be up to 2048 bytes as JSON");
        }
        let (node, call_id) = match self.target {
            Some(Target { node, call_id }) => (Some(node), call_id),
            None => (None, None),
        };
        if call_id.as_ref().is_some_and(|call| {
            call.is_empty() || call.len() > 512 || call.chars().any(char::is_control)
        }) {
            return invalid("a target's call_id is 1 to 512 characters");
        }
        let flag = match (self.raise, self.lower) {
            (Some(_), Some(_)) => return invalid("a relation raises a flag or lowers one"),
            (Some(name), None) => Some((name, true)),
            (None, Some(name)) => Some((name, false)),
            (None, None) => None,
        };
        if flag
            .as_ref()
            .is_some_and(|(flag, _)| name("flag", flag).is_err())
        {
            return invalid("a flag is 1 to 128 of A-Z a-z 0-9 . _ -");
        }
        Ok(agent_runtime::store::RelatesTo {
            kind: self.kind,
            node,
            call_id,
            body,
            flag: flag.map(|(name, raised)| agent_runtime::store::Flag { name, raised }),
        })
    }
}
/// A call kept in a bot's history: the node whose item answers it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeptCall {
    node: i64,
    call_id: String,
}
/// Who wrote a submitted prompt: a bot's turn. Declared by the submitter.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Author {
    bot: String,
    turn: i64,
}
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    Create {
        bot: String,
        workspace: Option<String>,
        model: Option<String>,
        instructions: Option<String>,
        effort: Option<String>,
        budget_tokens: Option<u64>,
        /// What `budget_tokens` counts: `tokens`, the default, or `work`.
        budget_counts: Option<agent_runtime::store::Counts>,
        /// The tools this bot may call, from the daemon's registered set.
        tools: Option<Vec<String>>,
        /// The bot on whose behalf the client creates this one, if any.
        created_by: Option<String>,
        created_by_id: Option<i64>,
        /// Compaction instructions and an optional summarizer model, both
        /// the client's; without instructions the bot never compacts.
        compaction_instructions: Option<String>,
        compaction_model: Option<String>,
        /// The model, as `provider/model` in the bot's family, that answers
        /// a request a safety classifier declined, that request alone.
        fallback: Option<String>,
        /// A gate: tools whose calls wait for a verdict, the approver tag
        /// that answers them, and how long a call may wait for it.
        approve: Option<Vec<String>>,
        /// Tool sets the gate holds: every tool the bot has from one it
        /// follows, a tool that joins the set later too.
        approve_sets: Option<Vec<String>>,
        approver: Option<String>,
        approve_expire_ms: Option<u64>,
        /// Its context, history and approval settings; each one left out
        /// takes the default. Forks keep their source's.
        #[serde(default)]
        settings: Box<Settings>,
        /// Tools the client declares: shown to the model after `tools`,
        /// never run, each call recorded with the tool's fixed result.
        /// Left out, a bot takes its creator's. The digest of a list the
        /// daemon holds (a record's `own_digest`, or a set's) declares that list.
        declare: Option<Declare>,
        /// The tool sets it follows, by name and in order (`declare_set`).
        /// Left out, a bot takes those its creator follows, but sets whose
        /// followers do not pass them on.
        sets: Option<Vec<String>>,
        /// Which of its client tools, its sets' and its own, it takes:
        /// `{"remove": [...]}` all but those, `[...]` exactly those, `null`
        /// every one. Left out, a bot takes its creator's selection.
        #[serde(default, deserialize_with = "present")]
        select: Option<Option<Select>>,
        /// An idempotency key: resending the request with it gets the bot
        /// it made, `duplicate: true`, instead of `bot_exists`.
        request_id: Option<String>,
        /// The bot starts a line of its own: its depth is 0 though it has
        /// a creator. Refused on a sandboxed bot's own socket.
        #[serde(default)]
        starts_line: bool,
        /// The profile its client composed it from, by name: kept on the
        /// bot and listed with it. The daemon reads nothing for it.
        profile: Option<String>,
        /// Its client's metadata: keys of 1 to 64 of `A-Z a-z 0-9 . _ -`
        /// and any JSON values, up to 4096 bytes in all, kept on the bot
        /// and listed with it. The daemon reads nothing in it.
        metadata: Option<serde_json::Map<String, Value>>,
    },
    /// A bot's record, as `inspect` gives it, and the path of its own
    /// socket, which listens while this session lasts: so a client can run
    /// a command as one of that bot's, in its sandbox and reaching the
    /// daemon only as that bot may, such as an automation's check the bot
    /// wrote. Only a session outside every sandbox may ask.
    Lend {
        bot: String,
        /// The identity `bot` must hold; another is `bot_not_found`.
        bot_id: Option<i64>,
    },
    /// A bot's whole record: what `bots` lists plus its instructions and
    /// settings, and `passes`, the client tools a bot it makes may have,
    /// by name, before that bot's own `select`. A read; nothing about the
    /// bot changes.
    Inspect {
        bot: String,
        /// The identity `bot` must hold; another is `bot_not_found`.
        bot_id: Option<i64>,
    },
    /// Change what a bot's client chose for it when it was made: its
    /// instructions, recomposed with the skills, memory and folder rules
    /// added since, its model (another of its family) and effort level, and
    /// every other setting `create` takes, by the same names. One sent
    /// while a turn runs is kept for the turn's end (`configure_pending`),
    /// its rules reaching the running turn at once; the next turn uses them.
    Configure {
        bot: String,
        /// The identity `bot` must hold; another is `bot_not_found`.
        bot_id: Option<i64>,
        instructions: Option<String>,
        model: Option<String>,
        /// With `model`: its effort level; absent is the model's default.
        effort: Option<String>,
        /// A root bot's gate, replacing its gates, as `create` takes one;
        /// `approve: []` alone removes them.
        approve: Option<Vec<String>>,
        approve_sets: Option<Vec<String>>,
        approver: Option<String>,
        approve_expire_ms: Option<u64>,
        /// The tools its client declares, replacing those it has, or the
        /// digest of a list the daemon holds; `[]` removes them.
        declare: Option<Declare>,
        /// The tool sets it follows and its selection, as `create` takes
        /// them, each replacing the bot's; `null` removes it.
        #[serde(default, deserialize_with = "present")]
        sets: Option<Option<Vec<String>>>,
        #[serde(default, deserialize_with = "present")]
        select: Option<Option<Select>>,
        /// `create`'s settings, by its names: each one given replaces the
        /// bot's, `null` puts it back to its default, and the rest stay.
        /// `sandbox` given puts `writable`, `network`, `unix_sockets` and
        /// `domains` back to theirs unless they are given too.
        settings: Option<serde_json::Map<String, Value>>,
        /// As `create` takes them; `null` removes the bot's.
        #[serde(default, deserialize_with = "present")]
        fallback: Option<Option<String>>,
        #[serde(default, deserialize_with = "present")]
        compaction_instructions: Option<Option<String>>,
        #[serde(default, deserialize_with = "present")]
        compaction_model: Option<Option<String>>,
        /// The profile its instructions are composed from now, as `create`
        /// takes it; `null` removes the bot's.
        #[serde(default, deserialize_with = "present")]
        profile: Option<Option<String>>,
        /// Changes to its metadata, as `create` takes it: each key given
        /// takes its value, `null` removes it, and the rest stay. Made at
        /// once, while a turn runs too, and kept among its changes.
        metadata: Option<serde_json::Map<String, Value>>,
    },
    /// Declare a tool set: `tools`, as `declare` takes them (the list, or
    /// the digest of one the daemon holds), under the name `set`, replacing
    /// the set of that name; `[]` removes it. Every bot that follows the set
    /// has its tools from its next turn, with no write to any bot; a turn
    /// running meanwhile keeps those it was shown. The same tools again
    /// change nothing. `inherit: false` keeps the set from the bots its
    /// followers make.
    DeclareSet {
        set: String,
        tools: Declare,
        #[serde(default = "inherits")]
        inherit: bool,
    },
    /// Every tool set the daemon holds: its name, digest and tools' names.
    Sets,
    /// Summarize a bot's context with its compaction instructions before
    /// its next model call: a running turn's next round boundary, or an
    /// idle bot's next turn. Everything older than the newest boundary is
    /// summarized, whatever the thresholds; resending it while a request
    /// is pending changes nothing.
    Compact {
        bot: String,
        /// The identity `bot` must hold; another is `bot_not_found`.
        bot_id: Option<i64>,
    },
    Fork {
        source: String,
        /// A node id from the source's history; defaults to its head when it
        /// is idle, or to its running turn's newest finished round.
        checkpoint: Option<i64>,
        bot: String,
        workspace: Option<String>,
        budget_tokens: Option<u64>,
        budget_counts: Option<agent_runtime::store::Counts>,
        created_by: Option<String>,
        created_by_id: Option<i64>,
        /// A gate the fork adds to those it inherits.
        approve: Option<Vec<String>>,
        approve_sets: Option<Vec<String>>,
        approver: Option<String>,
        approve_expire_ms: Option<u64>,
        /// The tools the fork may call, within its source's. Absent keeps
        /// the source's list, `[]` allows none, and `null` is refused.
        #[serde(default, deserialize_with = "present")]
        allow: Option<Option<Vec<String>>>,
        /// Delete the fork once it has been idle this long: no turn running
        /// or waiting since its last ended, or since it was made.
        expire_ms: Option<u64>,
        /// An idempotency key, as on `create`.
        request_id: Option<String>,
        /// The fork's first message, as `submit` takes it without `bot`,
        /// `bot_id` or `workspace`: committed with the fork in one store
        /// job, or neither is. The reply is the fork's, with the message's
        /// answer under `submitted`.
        #[serde(default, deserialize_with = "first_message")]
        submit: Option<Box<Command>>,
    },
    /// Close bots, done with: each is listed only when closed bots are
    /// asked for, its history kept whole, until a turn of its starts, and a
    /// turn it was running as it was marked is stopped. One bot by name,
    /// several by `names`, or the open bots a GLOB pattern in `bot` names,
    /// with `no_turn_since_ms` only those running no turn and with none
    /// since, paged by `after` and `limit` as `bots` pages. A bot's own
    /// socket closes only itself and the bots it made; the rest are refused.
    Close {
        bot: Option<String>,
        /// The identity `bot`, a name, must hold; another is `bot_not_found`.
        bot_id: Option<i64>,
        /// With `bot_id`: close only if this turn is still the bot's
        /// latest, it completed, and nothing runs or waits in line.
        if_completed_turn: Option<i64>,
        names: Option<Vec<String>>,
        /// Unix ms: of the pattern's bots, only those whose last turn ended
        /// before it, or that never ran one.
        no_turn_since_ms: Option<i64>,
        after: Option<String>,
        limit: Option<usize>,
        /// The bot whose socket asks, set by the daemon; a person's
        /// connection closes any bot.
        #[serde(skip)]
        by: Option<i64>,
    },
    /// Remove an idle bot and everything only it owns.
    Delete {
        bot: String,
        /// The identity to delete. A resend after it is gone succeeds as a
        /// duplicate and never reaches a later bot of the same name.
        bot_id: Option<i64>,
    },
    /// Drop events, tool intents, processes, and artifacts of all but the
    /// newest `keep_turns` turns; the transcript and turn rows stay.
    Prune {
        bot: String,
        keep_turns: usize,
    },
    /// A page of the audit trail, newest first: a row per tool call of
    /// every bot and per step its client ran, each filter narrowing it.
    Audit {
        before: Option<i64>,
        since_ms: Option<i64>,
        until_ms: Option<i64>,
        bot: Option<String>,
        bot_id: Option<i64>,
        turn: Option<i64>,
        kind: Option<String>,
        place: Option<String>,
        approved: Option<String>,
        access: Option<String>,
        outcome: Option<String>,
        tool: Option<String>,
        limit: Option<usize>,
    },
    /// Delete the audit trail's rows older than `before` (an id) or
    /// `before_ms`: only on the daemon's own socket.
    AuditTrim {
        before: Option<i64>,
        before_ms: Option<i64>,
    },
    /// Shrink the store, losslessly (`Store::shrink`): pack every bot due
    /// now, then rewrite the file without the room inside its pages. With
    /// `dry_run`, what a shrink would do and need, changing nothing.
    StoreShrink {
        #[serde(default)]
        dry_run: bool,
    },
    /// A bot's turns with status, workspace, model, tokens, and timing,
    /// oldest first; with `newest`, newest first.
    Turns {
        bot: String,
        #[serde(default)]
        after: i64,
        before: Option<i64>,
        limit: Option<usize>,
        #[serde(default)]
        newest: bool,
    },
    /// Messages, each with its number, where it stands and the turn that
    /// took it in, paged as `turns` pages its runs: one bot's, or those of
    /// every bot a GLOB pattern names, as `bots` and `audit` take one,
    /// narrowed by when they were sent and who sent them.
    Messages {
        bot: String,
        #[serde(default)]
        after: i64,
        before: Option<i64>,
        /// Only those sent at or after this, in Unix ms.
        since_ms: Option<i64>,
        /// Only those sent before this, in Unix ms.
        until_ms: Option<i64>,
        /// Only those from these senders: `person`, `bot`, `client`.
        from: Option<Vec<String>>,
        limit: Option<usize>,
        #[serde(default)]
        newest: bool,
        /// Only the messages still in line, waiting for a turn to take
        /// them in or for one of their own.
        #[serde(default)]
        waiting: bool,
        /// Each one's words whole, as `text`; a page then holds as many
        /// as fit in half a response, at least one.
        #[serde(default)]
        words: bool,
    },
    /// The tokens bots' turns spent: in all, by bot, by model, and over
    /// time. A read.
    Usage {
        /// A GLOB of bot names, as `bots` takes it; absent is every bot.
        name: Option<String>,
        /// Only turns started at or after this, in milliseconds since the
        /// Unix epoch; absent is all of them.
        #[serde(default)]
        since_ms: i64,
        /// Only turns started before this, in Unix ms; absent is up to now.
        until_ms: Option<i64>,
        /// Only these bots, 1 to 256 names, as `bots` takes them.
        names: Option<Vec<String>>,
        /// Sum `series` in buckets this wide from `since_ms`; absent
        /// leaves the series out.
        bucket_ms: Option<i64>,
        /// The most bots listed by what they spent, the rest summed as
        /// `other_bots`; 64 when absent.
        limit: Option<usize>,
    },
    Submit {
        bot: String,
        /// The identity `bot` had when this request was first made; a retry
        /// carrying it is refused if the name has since changed hands.
        bot_id: Option<i64>,
        request_id: String,
        prompt: String,
        workspace: Option<String>,
        model: Option<String>,
        /// This turn's effort level; absent is the bot's own.
        effort: Option<String>,
        /// The speed this turn's calls on its own model are served at;
        /// absent is the bot's own.
        speed: Option<agent_runtime::provider::Speed>,
        /// Required: `reject`, `queue`, `steer` or `attach`.
        delivery: Option<String>,
        /// With `steer`: the running turn this message is for, or `stale_turn`.
        expected_turn: Option<i64>,
        /// The bot turn whose model wrote this prompt; absent for a person.
        from: Option<Author>,
        /// What sent it when no bot's turn did, as the client names itself
        /// (a name's characters); absent for a person.
        origin: Option<String>,
        /// The person who wrote it, as the client labels them (a name's
        /// characters); absent with no `from` or `origin` is the daemon's
        /// own person. Not verified.
        person: Option<String>,
        /// The words came from speech, as the client transcribed them,
        /// not typing. The model reads this on the message. Not verified.
        #[serde(default)]
        spoken: bool,
        /// With `spoken`: the voice conversation the words came out of,
        /// as the client wrote it. The model reads it after the words.
        transcript: Option<String>,
        /// A client's message sent in the person's place, such as their
        /// scheduled automation: it cuts a running script short as the
        /// person's own message does, as Codex's scheduled input does.
        /// Not with `from`.
        #[serde(default)]
        as_person: bool,
        /// Turns whose words the daemon copies after the prompt's, each
        /// with who wrote them: a turn's prompt, or with `reply` the reply
        /// it ended with.
        quotes: Option<Vec<agent_runtime::store::QuoteRef>>,
        /// The most tokens this turn may spend, beside the bot's own
        /// budget; absent leaves only that.
        budget_tokens: Option<u64>,
        /// What `budget_tokens` counts: `tokens`, the default, or `work`.
        budget_counts: Option<agent_runtime::store::Counts>,
        /// Pictures sent with the prompt, each a media type and base64;
        /// absent or null is none.
        images: Option<Vec<agent_runtime::codec::Image>>,
        /// With `attach`: the most milliseconds it waits for a call to take
        /// it in before it goes as a steer; absent waits as long as it takes.
        wait_ms: Option<u64>,
        /// A JSON Schema the turn's reply follows, which the provider
        /// enforces as structured output; absent leaves it free text.
        output_schema: Option<Value>,
        /// A message of this bot's, from this same sender, that this one
        /// replaces: withdrawn if still in line, else left as it is.
        replaces: Option<i64>,
        /// What it says of an entry already in the bot's history, which
        /// happens when a turn takes it in.
        relates_to: Option<Relation>,
        /// Changes to the bot's metadata, as `configure` takes them, made
        /// in the same write as the message, or not at all, and kept with it.
        metadata: Option<serde_json::Map<String, Value>>,
    },
    Interrupt {
        bot: String,
        /// Without one, the turn the bot runs, if any.
        turn: Option<i64>,
    },
    Events {
        bot: String,
        after: i64,
        limit: usize,
    },
    MessagePairs {
        before_ms: i64,
        before: Option<i64>,
        limit: usize,
    },
    HistoryNodes {
        bot: String,
        from: Option<i64>,
        limit: Option<usize>,
        min_node: Option<i64>,
        #[serde(default)]
        oldest_first: bool,
    },
    HistoryItems {
        bot: String,
        nodes: Vec<i64>,
    },
    /// The steps a call's script ran, in the order they were allowed, each
    /// its call and what came of it: the call answered at `node` of the
    /// bot's history (a `history_items` entry's `stepped`), or one of the
    /// bot's own `turn`, still running; or the first page of each of
    /// `calls`, calls of the history, at once. A read.
    StepCalls {
        bot: String,
        node: Option<i64>,
        turn: Option<i64>,
        call_id: Option<String>,
        calls: Option<Vec<KeptCall>>,
        /// Only steps of these tools.
        names: Option<Vec<String>>,
        after: Option<i64>,
        limit: Option<usize>,
    },
    /// Literal text in a bot's history, or with a GLOB pattern every
    /// matching bot's, newest first, as the history tool's query finds
    /// it. A read.
    HistorySearch {
        bot: String,
        query: String,
        before: Option<i64>,
    },
    /// A turn's prompts with who wrote each, its started calls, and the
    /// bot's earlier prompts, within `bytes` of text.
    Prompts {
        bot: String,
        turn: i64,
        bytes: Option<usize>,
        /// Bytes of the person's own earlier words to the bot, listed
        /// apart under `persons`; none listed when absent or 0.
        #[serde(default)]
        persons: usize,
        /// The most bytes one of them may take, whole or left out; all
        /// of `persons` when absent or 0.
        #[serde(default)]
        persons_each: usize,
        /// The turn's calls, the files they wrote and the calls refused
        /// after each prompt; when false, only the words are read.
        #[serde(default = "reads_calls")]
        calls: bool,
    },
    /// One page of a retained tool output stream, by byte offset.
    Artifact {
        bot: String,
        turn: i64,
        call_id: String,
        stream: String,
        #[serde(default)]
        offset: u64,
        limit: Option<usize>,
    },
    /// One bot's events, every bot's (`*`), or those of the bots a GLOB
    /// pattern names, as `messages` and `bots` take one: replayed from a
    /// cursor, then live.
    Follow {
        bot: String,
        #[serde(default)]
        after: i64,
        /// Start instead from the first event written at or after this Unix
        /// ms; exclusive with `after`.
        since_ms: Option<i64>,
        /// Only events of these kinds, when given; notices about the
        /// stream itself (`follow_live`, `pruned`) always come.
        kinds: Option<Vec<String>>,
    },
    /// Block this request until the handles resolve; the response carries
    /// the same result shape as the wait tool.
    Wait {
        handles: Vec<String>,
        timeout_ms: Option<u64>,
        /// Answer on the first resolved handle; the rest are reported pending.
        #[serde(default)]
        any: bool,
    },
    /// One gate's verdict on the current request of a planned call.
    Answer {
        bot: String,
        turn: i64,
        call_id: String,
        request: i64,
        tag: Option<String>,
        /// `allow`, `deny`, or `ask`: leave the gate open for a person, with
        /// the reason.
        decision: String,
        reason: Option<String>,
        /// On a deny: nobody assessed the call (the review failed), so it
        /// counts toward no breaker.
        #[serde(default)]
        unreviewed: bool,
        /// A label for audit, the client's choice; not verified.
        by: Option<String>,
        /// The lease of the session serving `tag`: an answer under a lease
        /// that ended is refused. Without one, the answer is an override.
        lease: Option<u64>,
    },
    /// A client's answer to a call of a declared tool it answers: the
    /// output the model reads, or a typed error.
    ToolResult {
        bot: String,
        turn: i64,
        call_id: String,
        output: Option<ToolOutput>,
        error: Option<ToolError>,
        /// With `output`: what the call says of an entry of the bot's
        /// history, at the call's node.
        relates_to: Option<Relation>,
    },
    /// Hand a declared call this client answers, of a tool declared
    /// `yields`, back to the model while the client still runs it, with
    /// `output` so far, bounded as an answer is: the call moves to the
    /// background, and its answer, given later with `tool_result`, is its
    /// command's.
    YieldCall {
        bot: String,
        turn: i64,
        call_id: String,
        output: ToolOutput,
    },
    /// Take a declared call this client answers, to run it: refused with
    /// `call_taken` once any client took it, so it never runs twice.
    TakeCall {
        bot: String,
        turn: i64,
        call_id: String,
    },
    /// Put one step of a declared call this client answers to the bot's
    /// gates that name the tool, and answer once it is decided: a script's
    /// nested call, say. `step` is the client's id for it within the call.
    ApproveStep {
        bot: String,
        turn: i64,
        call_id: String,
        step: String,
        /// The step's own tool, which its approver judges.
        name: String,
        arguments: Value,
        /// Recorded in the audit trail and allowed at once, never put to a
        /// gate: a step its client would not ask about.
        #[serde(default)]
        record: bool,
        /// The JSON Schema the step's tool declares, when its client knows
        /// it: a step to be asked about has its arguments checked against
        /// it first, and one they do not fit is refused `invalid_arguments`,
        /// never put to a gate. A step of the bot's own tool with none is
        /// read as that tool takes it; one with a schema, by the schema,
        /// as its client runs it under arguments of its own (another
        /// machine's name, say).
        parameters: Option<Value>,
        /// What the step is, as its client says, for its row in the audit
        /// trail: one of the trail's kinds, places and accesses.
        kind: Option<String>,
        place: Option<String>,
        access: Option<String>,
    },
    /// Run one step of a declared call this client answers with the bot's
    /// own tool: a script's call of `shell`, say. The daemon decides it as
    /// the same call from the model, runs it in the bot's sandbox and
    /// folder, records it, and answers with what the model would have read,
    /// a foreground command's streams whole (`steps::scripted`).
    /// `step` is the client's id for it within the call.
    RunStep {
        bot: String,
        turn: i64,
        call_id: String,
        step: String,
        name: String,
        arguments: Value,
    },
    /// Take up step `step` of a declared call this client answers, which
    /// the client that asked for it (`run_step`) left: a script its tool
    /// host runs again after it restarted asks for the step it was running.
    /// A step whose asker left runs on for as long as its call waits;
    /// rejoined, it is this client's, answered once it ends (a client
    /// still waiting on it is answered `step_rejoined`), or at once with
    /// how it ended, as its call keeps it (`step_not_started` when
    /// the daemon never started it, `tool_outcome_unknown` when it started
    /// and its end was lost).
    RejoinStep {
        bot: String,
        turn: i64,
        call_id: String,
        step: String,
    },
    /// A sandboxed command's call of one of its bot's declared tools,
    /// accepted only on a session the command's broker opened while the
    /// command runs in the foreground of the call or step that launched
    /// it: decided as the same call from the model would be, recorded in
    /// the audit trail as a step of that call, handed to the tool's client
    /// as any of its calls is, and answered with what the client answers
    /// (`output`, `failed`). Lines the client sends with `call_output`
    /// come first, as `call_output` events. Refused at once when it cannot
    /// run, never queued; ended, as its command is told, once the command
    /// leaves the foreground.
    Call {
        tool: String,
        arguments: Value,
    },
    /// A line of a command's call this client answers, for the command
    /// waiting on it: answered once the command's session took it, so a
    /// command that reads slowly slows its call's client.
    CallOutput {
        bot: String,
        turn: i64,
        call_id: String,
        text: String,
    },
    /// How a step the daemon allowed ended once the client ran it.
    StepResult {
        bot: String,
        turn: i64,
        call_id: String,
        step: String,
        #[serde(default)]
        failed: bool,
        /// What came of it, as its script read it: kept with the step in
        /// its turn's history, bounded as a step's arguments are.
        output: Option<String>,
        /// Unless it failed: what the step says of an entry of the bot's
        /// history, at its call's node.
        relates_to: Option<Relation>,
    },
    /// A relation at `at`, a node already in the bot's history, about
    /// another entry of it, for a client that annotates after the fact.
    /// `request_id` makes it once.
    Relate {
        bot: String,
        at: i64,
        request_id: String,
        kind: String,
        target: Target,
        body: Option<Value>,
        raise: Option<String>,
        lower: Option<String>,
    },
    /// The relations of `kinds` the bot's history holds, newest first:
    /// all of them, or those about the entry at `node`. With a GLOB
    /// pattern in `bot`, as `messages` takes one, those of every bot it
    /// names, each with its bot. A read.
    Relations {
        bot: String,
        kinds: Vec<String>,
        nodes: Option<Vec<i64>>,
        before: Option<i64>,
        limit: Option<usize>,
    },
    /// The entries a flag is raised on, in the histories of the bots
    /// `bot` names, a name or a GLOB pattern.
    Flagged {
        bot: String,
        flag: String,
        after: Option<(i64, i64)>,
        limit: Option<usize>,
    },
    /// Calls still waiting for the client `tag` names, oldest first.
    ToolCalls {
        tag: String,
        #[serde(default)]
        after: i64,
        limit: Option<usize>,
    },
    /// Planned calls waiting on a gate, in announcement order.
    Approvals {
        bot: Option<String>,
        tag: Option<String>,
        #[serde(default)]
        after: i64,
        through: Option<i64>,
        limit: Option<usize>,
    },
    /// Serve one gate tag: the calls waiting on it now, then each call
    /// announced for it after, for as long as the session renews its lease.
    ServeApprovals {
        tag: String,
        lease_ms: u64,
        limit: Option<usize>,
    },
    /// Keep a served tag for another lease period.
    RenewApprovals {
        tag: String,
        lease: u64,
    },
    /// The daemon's companions: with `add`, keep one running under its
    /// name for as long as the daemon runs (the same again changes
    /// nothing, another spec runs anew); with `remove`, stop and forget
    /// one; with neither, list them.
    Companions {
        add: Option<companions::Added>,
        remove: Option<String>,
    },
    /// The daemon's live state for a fleet controller: sessions, turns,
    /// connections, pools, storage worker, and handle registry.
    Stats,
    /// The program this session is, such as a client's window or its
    /// reviewer, so `stats` counts its requests under it, and, with
    /// `label`, which one, such as the agent a window shows. With
    /// `priority` `bots`, its reads are bots' and take their seats, not
    /// a person's. A bot's own socket is named `agent` by the daemon, and
    /// keeps that name and bots' seats. Said again, it names the session
    /// anew.
    Hello {
        program: String,
        label: Option<String>,
        #[serde(default)]
        priority: agent_runtime::store::Priority,
    },
    /// Each provider's own model listing, for a client writing its model
    /// list. Asked when requested and kept five minutes; nothing runs on it.
    ProviderModels,
    /// The daemon's tools as a model is shown them, each with whether a
    /// script can run it as a daemon step: what a client that hands tools
    /// to a script declares them by.
    Tools,
    /// A page of bots in name order: with `name`, those matching a GLOB
    /// pattern; with `active`, those with a turn running; with
    /// `created_by_id`, those the bot with that id made; with
    /// `turn_since_ms`, those with a turn running or whose last turn ended
    /// (or, ending, started) at or after that time, closed or not.
    Bots {
        after: Option<String>,
        limit: Option<usize>,
        name: Option<String>,
        #[serde(default)]
        active: bool,
        created_by_id: Option<i64>,
        /// Only bots not closed.
        #[serde(default)]
        open: bool,
        /// Only bots with a turn since this time (Unix ms): running one,
        /// or their last one ended then or later.
        turn_since_ms: Option<i64>,
        /// Only these bots, by name: up to 256, each read by its name, so
        /// a client that heard some changed reads only their rows.
        names: Option<Vec<String>>,
        /// Only bots whose metadata holds this one key with this value,
        /// such as `{"app.team": "billing"}`.
        metadata: Option<serde_json::Map<String, Value>>,
    },
    /// Stop the daemon. With `grace_ms`, it first drains for up to that
    /// long: nothing starts, and each running turn parks at its next
    /// boundary. Whatever still runs at exit parks, its unanswered calls
    /// answered `daemon_shutdown`; the next start continues it.
    Shutdown {
        #[serde(default)]
        grace_ms: u64,
    },
    /// Stop every agent until `resume`, across restarts: each running turn
    /// parks at once, its unanswered calls answered `daemon_paused`, and
    /// continues on `resume`; no turn starts, and queued work waits. No
    /// call is taken and no step allowed until then; results of what ran
    /// are taken. `by` names who pulled it; a bot's own socket is that bot. While a
    /// pause holds, another changes nothing.
    Pause {
        reason: String,
        by: Option<String>,
    },
    /// Pauses, held and lifted, oldest first (newest first with `newest`),
    /// as `turns` pages. A read.
    Pauses {
        #[serde(default)]
        after: i64,
        before: Option<i64>,
        limit: Option<usize>,
        #[serde(default)]
        newest: bool,
    },
    /// Lift the pause; what waited, and the turns it parked, start as
    /// capacity allows. `by` names who let the line go on, as a pause's does.
    Resume {
        #[serde(default)]
        by: Option<String>,
    },
    /// The turns held on a cause a person can fix, oldest first, a page
    /// after turn `after`, or only `bot`'s: parked on a call (`started`),
    /// or refused at its start and waiting in line; with how many are held
    /// in all and by each cause. A read.
    Held {
        #[serde(default)]
        after: i64,
        limit: Option<usize>,
        #[serde(default)]
        bot: Option<String>,
    },
    /// Try every held turn again now, or only `bot`'s: the person may have
    /// fixed what held them. Answers how many.
    RetryHeld {
        #[serde(default)]
        bot: Option<String>,
    },
    /// What runs for the bots `bot` names, a name or a GLOB pattern, or
    /// for every bot: each background, terminal and detached command still
    /// running and each call a message lifted that waits on, by bot and
    /// oldest first, a page at a time after `after`, the last page's
    /// `next_after`. A read.
    Processes {
        #[serde(default)]
        bot: Option<String>,
        #[serde(default)]
        after: Option<ProcessesAfter>,
    },
    /// Stop `bot`'s command `handle` (`proc:N`), as its agent's
    /// `write_stdin` with kill does: a command is killed with all it
    /// started, a lifted call that waits is withdrawn.
    StopProcess {
        bot: String,
        handle: String,
    },
    /// The last lines `bot`'s command `handle` (`proc:N`) wrote, while it
    /// runs: a background command's or a terminal's newest output, kept
    /// beside what its result keeps, taking nothing from what its agent
    /// reads.
    ProcessOutput {
        bot: String,
        handle: String,
        #[serde(default)]
        lines: Option<usize>,
    },
}
/// Where a `processes` page ends: the last row's bot and handle, which
/// place the next page in the listing's order whether or not that row is
/// still there.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessesAfter {
    bot: String,
    handle: String,
}
/// A session that named no program.
const UNNAMED: usize = 0;
/// A bot's own socket, which the daemon names.
const AGENT: usize = 1;
/// Every program named once the names are all taken.
const OTHER: usize = agent_runtime::output::PROGRAMS - 1;
/// How long the service loop held each kind of request: from its
/// dispatch to its answer or its handoff to a reader, so a request that
/// holds the loop, and every request queued behind it, shows by name; and
/// how long each waited for the loop, from its line's read to its
/// dispatch. Each is a count, sums, the slowest and histograms over the
/// store's latency buckets. Touched only by the loop; no lock, no
/// allocation once an op has been seen, but one entry per open session.
#[derive(Default)]
struct Commands {
    ops: HashMap<&'static str, Held>,
    /// Requests by the program of the session that sent them, by its
    /// place: unnamed, agent, then `names`, then other. Every session's,
    /// open or closed.
    programs: [Program; agent_runtime::output::PROGRAMS],
    /// Requests by each open session, by its id, with the label it gave:
    /// one entry a session, gone as it closes, while its requests stay
    /// counted under its program.
    connections: HashMap<u64, Connection>,
    /// The programs sessions named in `hello`, as first heard.
    names: Vec<std::sync::Arc<str>>,
    /// Where a hold of a second or more is kept, by name.
    slow: Option<std::sync::Arc<agent_runtime::store::Counters>>,
}
#[derive(Default, Clone, Copy)]
struct Program {
    count: u64,
    held_ns: u64,
    waited_ns: u64,
}
impl Program {
    fn add(&mut self, held_ns: u64, waited_ns: u64) {
        self.count += 1;
        self.held_ns += held_ns;
        self.waited_ns += waited_ns;
    }
}
/// An open session: its requests, and its program, deliveries and label.
struct Connection {
    tally: std::sync::Arc<agent_runtime::output::Tally>,
    label: Option<Box<str>>,
    requests: Program,
}
impl Connection {
    fn of(output: &Output) -> Self {
        Self {
            tally: output.tally(),
            label: None,
            requests: Program::default(),
        }
    }
}
#[derive(Default)]
struct Held {
    count: u64,
    held_ns: u64,
    slowest_ns: u64,
    held: [u64; agent_runtime::store::BUCKETS_US.len() + 1],
    waited_ns: u64,
    waited: [u64; agent_runtime::store::BUCKETS_US.len() + 1],
}
impl Commands {
    /// Counting each hold, and keeping those of a second or more in the
    /// store's list of slow operations.
    fn noting(slow: std::sync::Arc<agent_runtime::store::Counters>) -> Self {
        Self {
            slow: Some(slow),
            ..Self::default()
        }
    }
    /// The loop's own work, dispatched at `since`: no line, no wait, no
    /// program.
    fn count(&mut self, op: &'static str, since: std::time::Instant) {
        let ns = self.hold(op, since);
        self.slow(op, None, None, ns);
    }
    /// A session opened: listed from now on, with no requests yet.
    fn open(&mut self, session: u64, output: &Output) {
        (self.connections.entry(session)).or_insert_with(|| Connection::of(output));
    }
    /// A session's label from its `hello`.
    fn label(&mut self, session: u64, output: &Output, label: Option<String>) {
        let connection =
            (self.connections.entry(session)).or_insert_with(|| Connection::of(output));
        connection.label = label.map(String::into_boxed_str);
    }
    /// A session closed: its requests stay counted under its program.
    fn close(&mut self, session: u64) {
        self.connections.remove(&session);
    }
    /// A program's place, given it the first time it is heard while
    /// places are left.
    fn place(&mut self, program: &str) -> usize {
        if let Some(at) = self.names.iter().position(|name| **name == *program) {
            return at + 2;
        }
        if self.names.len() + 2 < OTHER {
            self.names.push(program.into());
            return self.names.len() + 1;
        }
        OTHER
    }
    /// The name of the program at place `at`.
    fn name(&self, at: usize) -> &str {
        match at {
            UNNAMED => "unnamed",
            AGENT => "agent",
            _ => self.names.get(at - 2).map_or("other", |name| name),
        }
    }
    /// The name of the program at place `at`, shared, for the store jobs
    /// of a request from a session of it to carry.
    fn shared_name(&self, at: usize) -> std::sync::Arc<str> {
        static FIXED: std::sync::LazyLock<[std::sync::Arc<str>; 3]> =
            std::sync::LazyLock::new(|| ["unnamed".into(), "agent".into(), "other".into()]);
        match at {
            UNNAMED => FIXED[0].clone(),
            AGENT => FIXED[1].clone(),
            _ => (self.names.get(at - 2)).map_or_else(|| FIXED[2].clone(), Clone::clone),
        }
    }
    /// A request dispatched at `since`, whose line was read at `read`, from
    /// the session `session`, writing to `output`.
    fn request(
        &mut self,
        op: &'static str,
        session: u64,
        output: &Output,
        read: std::time::Instant,
        since: std::time::Instant,
    ) {
        let ns = self.hold(op, since);
        let waited = since.saturating_duration_since(read).as_nanos() as u64;
        let program = output.program();
        if let Some(row) = self.programs.get_mut(program) {
            row.add(ns, waited);
        }
        let connection =
            (self.connections.entry(session)).or_insert_with(|| Connection::of(output));
        connection.requests.add(ns, waited);
        let held = self.ops.entry(op).or_default();
        held.waited_ns += waited;
        held.waited[agent_runtime::store::bucket(waited)] += 1;
        if ns >= agent_runtime::store::SLOW_NS {
            let label = (self.connections.get(&session)).and_then(|c| c.label.clone());
            self.slow(op, Some(program), label.as_deref(), ns);
        }
    }
    fn hold(&mut self, op: &'static str, since: std::time::Instant) -> u64 {
        let ns = since.elapsed().as_nanos() as u64;
        let held = self.ops.entry(op).or_default();
        held.count += 1;
        held.held_ns += ns;
        held.slowest_ns = held.slowest_ns.max(ns);
        held.held[agent_runtime::store::bucket(ns)] += 1;
        ns
    }
    /// A hold of a second or more, kept by name with its session's
    /// program and label.
    fn slow(&self, op: &'static str, program: Option<usize>, label: Option<&str>, ns: u64) {
        if ns >= agent_runtime::store::SLOW_NS
            && let Some(slow) = &self.slow
        {
            slow.held(op, program.map(|at| self.name(at)), label, ns);
        }
    }
    /// Requests by program, for each that sent one, with the events
    /// delivered to sessions of each.
    fn programs(&self, delivered: impl Fn(usize) -> u64) -> Value {
        let rows: serde_json::Map<String, Value> = (self.programs.iter().enumerate())
            .filter_map(|(at, row)| {
                let delivered = delivered(at);
                (row.count > 0 || delivered > 0).then(|| {
                    (
                        self.name(at).to_owned(),
                        json!({"count": row.count,
                        "held_ms": row.held_ns / 1_000_000,
                        "waited_ms": row.waited_ns / 1_000_000,
                        "delivered": delivered}),
                    )
                })
            })
            .collect();
        Value::Object(rows)
    }
    /// Requests by each open session, in the order they opened, with its
    /// program, its label and the events delivered to it.
    fn connections(&self) -> Value {
        let mut open: Vec<_> = self.connections.iter().collect();
        open.sort_unstable_by_key(|(session, _)| **session);
        (open.into_iter())
            .map(|(session, connection)| {
                let requests = &connection.requests;
                let mut row = json!({"session": session,
                    "program": self.name(connection.tally.program()),
                    "count": requests.count,
                    "held_ms": requests.held_ns / 1_000_000,
                    "waited_ms": requests.waited_ns / 1_000_000,
                    "delivered": connection.tally.delivered()});
                if let Some(label) = &connection.label {
                    row["label"] = json!(label);
                }
                row
            })
            .collect()
    }
    fn snapshot(&self, waits: bool) -> Value {
        let ops: serde_json::Map<String, Value> = (self.ops.iter())
            .map(|(op, held)| {
                let mut row = json!({"count": held.count,
                    "held_ms": held.held_ns / 1_000_000,
                    "slowest_ms": held.slowest_ns / 1_000_000, "held": held.held});
                if waits {
                    row["waited_ms"] = json!(held.waited_ns / 1_000_000);
                    row["waited"] = json!(held.waited);
                }
                ((*op).to_owned(), row)
            })
            .collect();
        json!({"buckets_us": agent_runtime::store::BUCKETS_US, "ops": ops})
    }
}

impl Command {
    /// A read the observation lane answers from the store's readers: it
    /// sees what was committed and decides nothing.
    fn observes(&self) -> bool {
        matches!(
            self,
            Command::Inspect { .. }
                | Command::Sets
                | Command::Approvals { .. }
                | Command::Bots { .. }
                | Command::Turns { .. }
                | Command::Messages { .. }
                | Command::Usage { .. }
                | Command::MessagePairs { .. }
                | Command::Events { .. }
                | Command::HistoryNodes { .. }
                | Command::HistoryItems { .. }
                | Command::StepCalls { .. }
                | Command::Relations { .. }
                | Command::Flagged { .. }
                | Command::HistorySearch { .. }
                | Command::Audit { .. }
                | Command::Prompts { .. }
                | Command::ToolCalls { .. }
                | Command::Pauses { .. }
                | Command::Held { .. }
                | Command::Processes { .. }
                | Command::Stats
        )
    }
    /// A write that only records what its client says, which the write
    /// lane hands to the store and answers once it commits.
    fn records(&self) -> bool {
        matches!(
            self,
            Command::Answer { .. }
                | Command::ToolResult { .. }
                | Command::YieldCall { .. }
                | Command::TakeCall { .. }
                | Command::ApproveStep { .. }
                | Command::StepResult { .. }
                | Command::Relate { .. }
                | Command::Call { .. }
                | Command::CallOutput { .. }
        )
    }
    /// The bots whose running turns this request may look at, while
    /// parked turns' claims are on their way: a read, a recorded write or
    /// a `wait` looks at none, a request for one bot at that bot's, and
    /// one that ends or holds turns, or names no one bot, at any (`None`).
    /// A claim on its way for a bot it looks at lands first, so it finds
    /// the claimed turn running, as when each claim was awaited in turn.
    fn turns_seen(&self) -> Option<Vec<&str>> {
        if self.observes() || self.records() || matches!(self, Command::Wait { .. }) {
            return Some(Vec::new());
        }
        if self.ends_turns() {
            return None;
        }
        match self {
            Command::Fork { source, bot, .. } => Some(vec![source, bot]),
            Command::Create { bot, .. }
            | Command::Lend { bot, .. }
            | Command::Compact { bot, .. }
            | Command::Submit { bot, .. }
            | Command::Follow { bot, .. }
            | Command::Artifact { bot, .. }
            | Command::RunStep { bot, .. }
            | Command::RejoinStep { bot, .. }
            | Command::ProcessOutput { bot, .. } => Some(vec![bot]),
            _ => None,
        }
    }
    /// The one bot the request names, if it names one, for its store jobs
    /// to carry: a fork's source, whose history it copies.
    fn bot(&self) -> Option<&str> {
        match self {
            Command::Fork { source, .. } => Some(source),
            Command::Create { bot, .. }
            | Command::Lend { bot, .. }
            | Command::Inspect { bot, .. }
            | Command::Configure { bot, .. }
            | Command::Compact { bot, .. }
            | Command::Delete { bot, .. }
            | Command::Prune { bot, .. }
            | Command::Turns { bot, .. }
            | Command::Messages { bot, .. }
            | Command::Submit { bot, .. }
            | Command::Interrupt { bot, .. }
            | Command::Events { bot, .. }
            | Command::HistoryNodes { bot, .. }
            | Command::HistoryItems { bot, .. }
            | Command::HistorySearch { bot, .. }
            | Command::StepCalls { bot, .. }
            | Command::Prompts { bot, .. }
            | Command::Artifact { bot, .. }
            | Command::Follow { bot, .. }
            | Command::Answer { bot, .. }
            | Command::ToolResult { bot, .. }
            | Command::YieldCall { bot, .. }
            | Command::TakeCall { bot, .. }
            | Command::ApproveStep { bot, .. }
            | Command::RunStep { bot, .. }
            | Command::RejoinStep { bot, .. }
            | Command::CallOutput { bot, .. }
            | Command::StepResult { bot, .. }
            | Command::Relate { bot, .. }
            | Command::Relations { bot, .. }
            | Command::Flagged { bot, .. }
            | Command::StopProcess { bot, .. }
            | Command::ProcessOutput { bot, .. } => Some(bot),
            Command::Close { bot, .. }
            | Command::Audit { bot, .. }
            | Command::Approvals { bot, .. }
            | Command::Held { bot, .. }
            | Command::RetryHeld { bot, .. }
            | Command::Processes { bot, .. } => bot.as_deref(),
            Command::MessagePairs { .. }
            | Command::AuditTrim { .. }
            | Command::StoreShrink { .. }
            | Command::Usage { .. }
            | Command::Wait { .. }
            | Command::Call { .. }
            | Command::ToolCalls { .. }
            | Command::ServeApprovals { .. }
            | Command::RenewApprovals { .. }
            | Command::Companions { .. }
            | Command::Stats
            | Command::Hello { .. }
            | Command::ProviderModels
            | Command::Tools
            | Command::DeclareSet { .. }
            | Command::Sets
            | Command::Bots { .. }
            | Command::Shutdown { .. }
            | Command::Pause { .. }
            | Command::Pauses { .. }
            | Command::Resume { .. } => None,
        }
    }
    /// It ends or holds turns, or stops a call: the clients' writes on their way land first,
    /// as they did when each was awaited in turn, so none lets its client
    /// start work after it.
    fn ends_turns(&self) -> bool {
        matches!(
            self,
            Command::Interrupt { .. }
                | Command::Close { .. }
                | Command::Delete { .. }
                | Command::Pause { .. }
                | Command::Shutdown { .. }
                | Command::StopProcess { .. }
        )
    }
    /// The request's `op`, as `stats` counts it.
    fn op(&self) -> &'static str {
        match self {
            Command::Create { .. } => "create",
            Command::Lend { .. } => "lend",
            Command::Inspect { .. } => "inspect",
            Command::Configure { .. } => "configure",
            Command::Compact { .. } => "compact",
            Command::Fork { .. } => "fork",
            Command::Close { .. } => "close",
            Command::Delete { .. } => "delete",
            Command::Prune { .. } => "prune",
            Command::Audit { .. } => "audit",
            Command::AuditTrim { .. } => "audit_trim",
            Command::StoreShrink { .. } => "store_shrink",
            Command::Turns { .. } => "turns",
            Command::Messages { .. } => "messages",
            Command::Usage { .. } => "usage",
            Command::Submit { .. } => "submit",
            Command::Interrupt { .. } => "interrupt",
            Command::MessagePairs { .. } => "message_pairs",
            Command::Events { .. } => "events",
            Command::HistoryNodes { .. } => "history_nodes",
            Command::HistoryItems { .. } => "history_items",
            Command::StepCalls { .. } => "step_calls",
            Command::HistorySearch { .. } => "history_search",
            Command::Prompts { .. } => "prompts",
            Command::Artifact { .. } => "artifact",
            Command::Follow { .. } => "follow",
            Command::Wait { .. } => "wait",
            Command::Answer { .. } => "answer",
            Command::ToolResult { .. } => "tool_result",
            Command::TakeCall { .. } => "take_call",
            Command::YieldCall { .. } => "yield_call",
            Command::ApproveStep { .. } => "approve_step",
            Command::StepResult { .. } => "step_result",
            Command::Relate { .. } => "relate",
            Command::Relations { .. } => "relations",
            Command::Flagged { .. } => "flagged",
            Command::Call { .. } => "call",
            Command::CallOutput { .. } => "call_output",
            Command::RunStep { .. } => "run_step",
            Command::RejoinStep { .. } => "rejoin_step",
            Command::ToolCalls { .. } => "tool_calls",
            Command::Approvals { .. } => "approvals",
            Command::ServeApprovals { .. } => "serve_approvals",
            Command::RenewApprovals { .. } => "renew_approvals",
            Command::Companions { .. } => "companions",
            Command::Stats => "stats",
            Command::Hello { .. } => "hello",
            Command::ProviderModels => "provider_models",
            Command::Tools => "tools",
            Command::DeclareSet { .. } => "declare_set",
            Command::Sets => "sets",
            Command::Bots { .. } => "bots",
            Command::Shutdown { .. } => "shutdown",
            Command::Pause { .. } => "pause",
            Command::Pauses { .. } => "pauses",
            Command::Resume { .. } => "resume",
            Command::Held { .. } => "held",
            Command::RetryHeld { .. } => "retry_held",
            Command::Processes { .. } => "processes",
            Command::StopProcess { .. } => "stop_process",
            Command::ProcessOutput { .. } => "process_output",
        }
    }
}
/// How many lines `process_output` answers with when it names none, and
/// the most it answers with.
const OUTPUT_LINES: usize = 10;
const OUTPUT_LINES_MAX: usize = 200;
/// The most agents a pause names as the ones it parked; it counts them all.
const PAUSE_NAMES: usize = 64;
/// The variable a Bedrock API key is read from, as the AWS tools name it.
const BEDROCK_KEY: &str = "AWS_BEARER_TOKEN_BEDROCK";
pub struct ProviderSpec {
    /// The spec as given, by which a reload tells a binding it keeps.
    pub spec: String,
    pub name: String,
    /// The account `NAME@ACCOUNT` names, one of the provider's instances:
    /// an AWS profile on Bedrock, a login `agent login chatgpt --as ACCOUNT`
    /// saved on `chatgpt`, a key variable anywhere else.
    pub account: Option<String>,
    pub family: Family,
    pub url: String,
    pub key_env: Option<String>,
    /// Authenticate with the ChatGPT plan login `agent login chatgpt` saved,
    /// not a key variable.
    pub chatgpt_login: bool,
    /// Carry Responses calls over WebSocket (family `responses-ws`).
    pub socket: bool,
    /// A Bedrock endpoint with no key variable signs with SigV4 and the
    /// AWS credential chain.
    pub sigv4: bool,
}
/// Whether `name` may name an account: letters, digits, `.`, `_` and `-`,
/// as AWS profiles, key variables and login files are named.
pub(crate) fn account_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && (name.bytes()).all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

impl ProviderSpec {
    /// The instance's name: `NAME@ACCOUNT`, or `NAME` with no account.
    pub fn instance(&self) -> String {
        match &self.account {
            Some(account) => format!("{}@{account}", self.name),
            None => self.name.clone(),
        }
    }
    /// How calls reach the provider, as `ready.providers` reports it.
    pub fn transport(&self) -> &'static str {
        if self.socket { "websocket" } else { "http" }
    }
    /// `NAME[@ACCOUNT][=FAMILY[,URL[,KEY_ENV]]]`. Known names have
    /// defaults; the key variable is read only when named here or implied
    /// by a default endpoint. Specs that share a name are instances of one
    /// provider, each with the account `@ACCOUNT` names: an AWS profile on
    /// Bedrock, which signs with that profile's keys alone and takes its
    /// region where nothing in the environment names one; a login saved
    /// with `agent login chatgpt --as ACCOUNT` on `chatgpt`; the variable
    /// its key is read from on any other. Beside a `KEY_ENV`, the account
    /// only names the instance, as for several Bedrock API keys.
    /// `chatgpt` at its default endpoint without a key variable spends the
    /// ChatGPT plan through `~/.agent/keys/chatgpt.json`, as `agent login chatgpt`
    /// saved it; the login never goes to a caller-chosen URL.
    /// `bedrock` (Claude) defaults to Bedrock runtime, where cross-region
    /// inference profiles (`global.anthropic.…`) route to whichever region
    /// holds the model, from any source region the profile supports, and `bedrock-openai` to Bedrock Mantle, as Claude
    /// Code and Codex default; `bedrock-openai-runtime` is runtime's
    /// OpenAI-compatible route, for models served only there. All are in the region the AWS SDKs would
    /// use (`aws::region`). Any Bedrock URL without a key variable signs
    /// with SigV4, and one with a key variable sends it as a Bedrock API
    /// key; the defaults take `AWS_BEARER_TOKEN_BEDROCK` when it is set.
    pub fn parse(spec: &str) -> Result<Self> {
        Self::parse_with(spec, &|name| std::env::var(name).ok(), &|path| {
            std::fs::read_to_string(path).ok()
        })
    }
    fn parse_with(
        spec: &str,
        env: &dyn Fn(&str) -> Option<String>,
        read: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        let (instance, rest) = spec.split_once('=').unwrap_or((spec, ""));
        let (name, account) = match instance.split_once('@') {
            Some((name, account)) if account_name(account) => (name, Some(account.to_owned())),
            Some(_) => {
                return Err(Error::with(
                    "invalid_provider_spec",
                    format!("{spec}: @ names an account: letters, digits, '.', '_' and '-'"),
                ));
            }
            None => (instance, None),
        };
        let mut fields = rest.split(',').filter(|s| !s.is_empty());
        let (family, url, key) = fields.next().map(|f| f.to_owned()).map_or_else(
            || (None, None, None),
            |f| {
                (
                    Some(f),
                    fields.next().map(str::to_owned),
                    fields.next().map(str::to_owned),
                )
            },
        );
        let (default_family, default_url, default_key) = match name {
            "openai" => (
                "responses",
                "https://api.openai.com/v1",
                Some("OPENAI_API_KEY"),
            ),
            "anthropic" => (
                "anthropic",
                "https://api.anthropic.com/v1",
                Some("ANTHROPIC_API_KEY"),
            ),
            "openrouter" => (
                "responses",
                "https://openrouter.ai/api/v1",
                Some("OPENROUTER_API_KEY"),
            ),
            // Sign in with ChatGPT spends the plan at the public endpoint,
            // never ChatGPT's backend-api (developers.openai.com/siwc, read
            // 2026-10-20).
            "chatgpt" => ("responses", "https://api.openai.com/v1", None),
            "bedrock" => (
                "anthropic",
                "https://bedrock-runtime.{region}.amazonaws.com/anthropic/v1",
                Some(BEDROCK_KEY),
            ),
            "bedrock-openai" => (
                "responses",
                "https://bedrock-mantle.{region}.api.aws/openai/v1",
                Some(BEDROCK_KEY),
            ),
            // Runtime's OpenAI-compatible route, as Codex's
            // `amazon-bedrock-runtime`: some models are served only there.
            "bedrock-openai-runtime" => (
                "responses",
                "https://bedrock-runtime.{region}.amazonaws.com/openai/v1",
                Some(BEDROCK_KEY),
            ),
            _ => ("", "", None),
        };
        // A Bedrock API key is used when it is set, as Claude Code and
        // Codex use it; otherwise the default endpoints sign with SigV4, as
        // a named profile always does.
        let default_key = default_key.filter(|&key| {
            key != BEDROCK_KEY || (account.is_none() && env(key).is_some_and(|v| !v.is_empty()))
        });
        let default_url = if default_url.contains("{region}") && url.is_none() {
            use agent_runtime::provider::aws;
            // A profile names the region when no key variable is named.
            let profile = account.as_deref().filter(|_| key.is_none());
            let region = aws::region(profile, env, read).map_err(|reason| {
                Error::with("invalid_provider_spec", format!("{spec}: {reason}"))
            })?;
            let region = match (region, default_key) {
                (Some(region), _) => region,
                // Short-term Bedrock API keys work only in the region that
                // made them (AWS documents), so a key needs its region named,
                // as Codex requires; SigV4 falls back as Claude Code does.
                (None, Some(key)) => {
                    return Err(Error::with(
                        "invalid_provider_spec",
                        format!("{spec}: {key} needs AWS_REGION, the region the key works in"),
                    ));
                }
                (None, None) => aws::DEFAULT_REGION.to_owned(),
            };
            default_url.replace("{region}", &region)
        } else {
            default_url.to_owned()
        };
        let default_url = default_url.as_str();
        let family = family.as_deref().unwrap_or(default_family);
        let (family, socket) = match family {
            "responses-ws" => ("responses", true),
            family => (family, false),
        };
        let family = Family::parse(family).ok_or(Error::with("invalid_provider_spec", spec))?;
        let url = match url {
            Some(url) => url,
            None if !default_url.is_empty() => default_url.to_owned(),
            None => return fail_with("invalid_provider_spec", spec),
        };
        let named_key = key.is_some();
        let key_env = match key {
            Some(key) => Some(key),
            None if url == default_url => default_key.map(str::to_owned),
            None => None,
        };
        if name.is_empty() || name.len() > 64 || split_model(&format!("{name}/x")).is_err() {
            return fail_with("invalid_provider_spec", spec);
        }
        let parsed = reqwest::Url::parse(&url).ok();
        let bedrock = parsed
            .as_ref()
            .and_then(agent_runtime::provider::aws::endpoint)
            .is_some();
        // Bedrock serves Responses over HTTP only.
        if bedrock && socket {
            return fail_with("invalid_provider_spec", spec);
        }
        // Every Bedrock request carries a signature or key and the whole
        // conversation, so none leaves over cleartext.
        if bedrock && parsed.is_some_and(|url| url.scheme() != "https") {
            return Err(Error::with(
                "invalid_provider_spec",
                format!("{spec}: Bedrock endpoints need https"),
            ));
        }
        let chatgpt_login = name == "chatgpt" && key_env.is_none() && url == default_url;
        // With no key variable named, the account is the profile, the login
        // or the key variable; beside one, it only names the instance.
        let key_env = match (&account, bedrock || chatgpt_login) {
            (Some(account), false) if !named_key => Some(account.clone()),
            _ => key_env,
        };
        Ok(Self {
            spec: spec.to_owned(),
            sigv4: bedrock && key_env.is_none(),
            chatgpt_login,
            account,
            name: name.to_owned(),
            family,
            url,
            key_env,
            socket,
        })
    }
}

pub struct Configuration {
    pub store: PathBuf,
    pub socket: Option<PathBuf>,
    pub providers: Vec<ProviderSpec>,
    /// Concurrent child processes; default 64 per logical CPU; zero unbounded.
    pub max_processes: Option<usize>,
    /// Terminals and detached commands still running, daemon-wide; default 4 per logical CPU; zero unbounded.
    pub max_lasting: Option<usize>,
    /// Turns with a live task (model call or foreground tool); default 4,096; zero unbounded.
    pub max_active: Option<usize>,
    /// Provider requests awaiting response headers; unbounded by default,
    /// since providers hold headers until the first token and the bound
    /// would cap throughput at permits per first-token latency.
    pub max_connecting: Option<usize>,
    /// Submissions waiting to start, as a count and as prompt bytes; both
    /// unbounded by default, since waiting work is durable rows.
    pub max_pending: Option<usize>,
    pub max_pending_bytes: Option<usize>,
    /// Bytes of request lines read and not yet taken up, every session
    /// together; a sixteenth of physical memory by default; zero unbounded.
    pub max_input_bytes: Option<usize>,
    /// Store reader connections serving observation reads; one per
    /// logical CPU by default.
    pub max_readers: Option<usize>,
    /// The 1-minute load average at which new commands wait while one is
    /// running, as make's `-l`; none by default.
    pub max_load: Option<f64>,
    /// Seconds an established provider stream may go without a content
    /// frame before the attempt fails and is retried; default 600.
    pub stall_timeout: Option<u64>,
    /// Exit a socket daemon after this many seconds with no sessions, no
    /// active turns, and no running background commands; none by default.
    pub idle_exit: Option<u64>,
    /// Seconds to wait for the daemon that holds the store and the socket
    /// to exit before taking them, rather than refusing at once: a daemon
    /// started to replace an older one while it drains; none by default.
    pub await_owner: Option<u64>,
    /// Names, with `*` and `?` wildcards, of variables no tool shell gets
    /// from the daemon's environment, as Codex's shell environment
    /// excludes; none by default.
    pub shell_excludes: Vec<String>,
    /// Names kept read-only at the top of every writable root, and kept from
    /// being made.
    pub protected: Vec<String>,
    /// Names kept read-only at the top of every writable root that has them.
    pub protected_existing: Vec<String>,
    /// Paths kept read-only in every sandbox, and kept from being made.
    pub protected_paths: Vec<PathBuf>,
    /// Folders whose Unix sockets no sandboxed command reaches, made if
    /// missing, private to the daemon's user.
    pub walled: Vec<PathBuf>,
    /// Paths no sandboxed command or `read` reads, as Codex's `deny_read`.
    pub unreadable: Vec<PathBuf>,
    /// System folders every Linux sandbox shows from the person's copy.
    pub own_copies: Vec<PathBuf>,
    /// Files every Linux sandbox shows from the person's copy, with text
    /// before each.
    pub own_copy_files: Vec<(PathBuf, String)>,
    /// The model a declined request goes to, by the declined model's path,
    /// for a bot that names none of its own.
    pub fallbacks: Arc<agent_runtime::provider::Fallbacks>,
    /// Discovery's model catalog (`~/.agent/models.discovered`),
    /// rewritten from the providers' listings each time the daemon starts;
    /// none leaves it be.
    pub models: Option<PathBuf>,
    /// The config file the providers came from (`~/.agent/config.toml`'s
    /// `provider`), watched so an edit applies without a restart; none
    /// when they were given on the command line or by `AGENT_PROVIDER`.
    pub provider_config: Option<PathBuf>,
    /// The most generations below the bot that starts its line a `create`
    /// or `fork` may make a bot at; none by default.
    pub max_depth: Option<u64>,
    /// The times in a row the daemon's process may end while a turn runs,
    /// with nothing recorded between, before the next start ends that turn
    /// rather than continuing it; none never ends one for it.
    pub max_restarts: Option<u32>,
    /// How far each commit is on the disk when it is answered; `Full` by
    /// default.
    pub durability: agent_runtime::store::Durability,
}

/// `path` by its real path, or, while it doesn't exist, by the real path
/// of the folder that would hold it.
fn real_or_named(path: &Path) -> Result<PathBuf> {
    let path = std::path::absolute(path)?;
    if let Ok(real) = std::fs::canonicalize(&path) {
        return Ok(real);
    }
    Ok(match (path.parent(), path.file_name()) {
        (Some(folder), Some(name)) => {
            std::fs::canonicalize(folder).map_or_else(|_| path.clone(), |folder| folder.join(name))
        }
        _ => path,
    })
}

#[derive(Clone, Copy)]
pub struct Limits {
    pub processes: usize,
    pub lasting: usize,
    pub active: usize,
    pub connecting: usize,
    pub pending: usize,
    pub pending_bytes: usize,
    pub input_bytes: usize,
    /// Store reader connections; observation reads take all but one, which
    /// is kept for turns' own reads.
    pub readers: usize,
    /// The load average new commands wait under; zero is no gate.
    pub load: f64,
    /// HTTP/2 connections per provider, enough for `active` turns to stream
    /// at once at the providers' advertised streams per connection.
    pub connections: usize,
}

impl Limits {
    pub fn resolve(config: &Configuration) -> Limits {
        let cpus = std::thread::available_parallelism().map_or(4, |n| n.get());
        let active = config.max_active.unwrap_or(4096);
        Limits {
            processes: config.max_processes.unwrap_or(64 * cpus),
            lasting: config
                .max_lasting
                .unwrap_or_else(agent_runtime::tools::default_lasting),
            active,
            connecting: config.max_connecting.unwrap_or(0),
            pending: config.max_pending.unwrap_or(0),
            pending_bytes: config.max_pending_bytes.unwrap_or(0),
            input_bytes: config
                .max_input_bytes
                .unwrap_or_else(session::default_input_bytes),
            readers: config
                .max_readers
                .unwrap_or_else(agent_runtime::store::default_readers)
                .max(1),
            load: config.max_load.unwrap_or(0.0),
            connections: if active == 0 {
                64
            } else {
                active.div_ceil(STREAMS_PER_CONNECTION).clamp(1, 256)
            },
        }
    }
}

/// Names, tags and keys: 1 to 128 of `A-Z a-z 0-9 . _ -`. A refusal names
/// the request field it was in.
fn name(field: &str, value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    {
        return Err(Error::with(
            "invalid_name",
            format!("{field} must be 1 to 128 of A-Z a-z 0-9 . _ -"),
        )
        .facts(json!({"field":field})));
    }
    Ok(())
}
/// An `approve_step` waiting for its step's decision, which holds no task
/// or timer: an answer, the turn's or call's end, and the gate's lapse
/// each bring it to the run loop through the handles' schedule. A client
/// whose session closes takes its step with it.
struct Stepping {
    session: u64,
    output: Output,
    request: Value,
    bot: String,
    turn: i64,
    id: String,
    /// Its client's session closed: it is dropped, and no one answered.
    gone: bool,
    /// A check of it is with the store, and whether to check it again
    /// once that one is back.
    checking: bool,
    again: bool,
    /// A daemon step, by its call: its decision goes to the step
    /// coordinator, which runs it or answers.
    daemon: Option<steps::Key>,
}
/// What a parked turn's claim found: it runs (with what it waited for,
/// and whether a steer waits and lifts its call), waits again (until its
/// next lapse, if any), or is no longer parked.
enum Claim {
    Run(Box<Waiting>, bool, Option<turn::Steerer>),
    Later(Option<u64>),
    Stale,
}

/// Clients' writes on their way to the store, and what keeps a step put
/// to its gates from missing a decision made before its write lands.
#[derive(Default)]
struct Writing {
    lane: writes::Writes<Write, Written>,
    /// `approve_step` writes on their way.
    announcing: usize,
    /// Approvals decided while a step was on its way that no waiting step
    /// claimed: the step landing as one of them is checked at once.
    unclaimed: std::collections::HashSet<i64>,
    /// Pauses lifted: a step whose write was on its way across one is
    /// checked at once, as `resume` checks those already waiting.
    lifts: u64,
    /// The input credit of each session's write on its way: its payload
    /// counts against the sessions' input bound until it lands.
    credits: HashMap<u64, session::Credit>,
    /// `configure` writes running beside the run loop, unordered across bots
    /// so they never hold the run loop or delay unrelated writes on `lane`.
    configuring: Configuring,
    /// `start_ready` deferred starting a queued turn behind an in-flight
    /// `configure`; re-arm `ready_hint` once a configure lands.
    deferred_ready: bool,
}

/// Unordered `configure` writes on their way beside the run loop: each runs
/// in its own task, parks its session until it lands, and tracks its target
/// bot so any later request for that same bot drains it first.
#[derive(Default)]
struct Configuring {
    running: tokio::task::JoinSet<Result<Configured>>,
    pending: HashMap<tokio::task::Id, (lane::Asker, String)>,
    bots: std::collections::HashSet<String>,
    parked: Vec<u64>,
}

impl Configuring {
    fn push(
        &mut self,
        asker: lane::Asker,
        bot: String,
        work: impl Future<Output = Result<Configured>> + Send + 'static,
    ) {
        self.parked.push(asker.session);
        self.bots.insert(bot.clone());
        let id = self.running.spawn(carry(work)).id();
        self.pending.insert(id, (asker, bot));
    }

    fn parked(&mut self) -> std::vec::Drain<'_, u64> {
        self.parked.drain(..)
    }

    fn is_empty(&self) -> bool {
        self.running.is_empty()
    }

    fn contains(&self, bot: &str) -> bool {
        self.bots.contains(bot)
    }

    /// Wait for the next `configure` task to finish. Cancel-safe.
    async fn next(&mut self) -> Option<(lane::Asker, String, Result<Configured>)> {
        let joined = self.running.join_next_with_id().await?;
        match joined {
            Ok((id, result)) => {
                let (asker, bot) = self.pending.remove(&id).expect("tracked configure task");
                self.bots.remove(&bot);
                Some((asker, bot, result))
            }
            Err(error) => {
                let (asker, bot) = self
                    .pending
                    .remove(&error.id())
                    .expect("tracked configure task");
                self.bots.remove(&bot);
                Some((asker, bot, Err(Error::new("write_failed"))))
            }
        }
    }
}

/// What a `configure` task produced for the run loop once it finishes.
enum Configured {
    /// Committed to the store: update live state and publish `configured`.
    Applied {
        answer: Value,
        kin: Vec<String>,
        live_only: bool,
        given_rules: Option<Arc<agent_runtime::rules::Rules>>,
        given_readable: Option<Vec<String>>,
    },
    /// Cross-family model change on an idle bot with history: translate its
    /// pages beside the run loop before applying `change`.
    Translate {
        bot: String,
        bot_id: Option<i64>,
        change: Box<Configure>,
        translation: Box<agent_runtime::store::Translation>,
    },
}

/// Why a command's own call ended before its client answered it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CommandEnd {
    /// Its command left its call's foreground.
    Left,
    /// Its command's session closed.
    Gone,
    /// Its time ran out unanswered.
    Lapsed,
}

/// Whom a client's write answers, and what the run loop does once it lands.
struct Write {
    output: Output,
    id: Value,
    then: Then,
}
enum Then {
    /// Answer with what the write returned.
    Reply,
    /// A call taken: refused if the daemon began stopping meanwhile.
    Taken,
    /// An answer to a call or a gate: wake what waits on it, then reply.
    /// One given under a lease starts its tag's serving again after.
    Answered {
        bot: String,
        turn: i64,
        serving: Option<(String, u64)>,
        answering: Option<Box<str>>,
    },
    /// A step put to its call's gates, and the pauses lifted when it left:
    /// one left waiting is answered once it is decided.
    Stepped(Box<Stepping>, u64),
    /// A command's call made: answered once its client answers it.
    Called(Arc<agent_runtime::sandbox::Launch>, String),
}
/// What a client's write returned.
enum Written {
    Value(Result<Value>),
    Answered(Result<agent_runtime::store::Answered>),
    Stepped(Result<Stepped>),
}
/// Tell the turn waiting on a step's call that the call's time runs again,
/// and give the step's reply once it is decided.
fn settle_step(handles: &Handles, bot: &str, turn: i64, stepped: Stepped) -> Option<Value> {
    if let Some(notify) = stepped.notify {
        notify.notify_one();
    }
    if stepped.wake {
        handles.wake(bot.to_owned(), turn);
    }
    match stepped.step {
        Step::Decided(reply) => Some(reply),
        Step::Pending { .. } => None,
    }
}
/// The most turns one prompt may quote; their words are bounded with its
/// own.
const MAX_QUOTES: usize = agent_runtime::store::Database::QUOTES;

/// What a budget counts, which only a budget can name.
fn counts(
    budget_tokens: Option<u64>,
    counts: Option<agent_runtime::store::Counts>,
) -> Result<agent_runtime::store::Counts> {
    match (budget_tokens, counts) {
        (None, Some(_)) => fail_with(
            "invalid_budget",
            "budget_counts names what budget_tokens counts, so it goes with one",
        ),
        (_, counts) => Ok(counts.unwrap_or_default()),
    }
}

/// Pictures a provider takes: a media type both families know, base64 of
/// an image of that type, and within [`IMAGES`] and [`IMAGES_BYTES`].
/// `carrier` names what carries them, a prompt or a tool result.
fn check_images(images: &[&agent_runtime::codec::Image], carrier: &str) -> Result<()> {
    use base64::Engine;
    if images.len() > IMAGES {
        return fail_with(
            "image_limit",
            format!("{carrier} may carry up to {IMAGES} images"),
        );
    }
    let mut bytes = 0;
    for (at, image) in images.iter().enumerate() {
        let invalid = |why: &str| {
            Error::with("invalid_image", format!("images[{at}] {why}"))
                .facts(json!({"field":"images","index":at}))
        };
        if !agent_runtime::codec::IMAGE_TYPES.contains(&image.media_type.as_str()) {
            return Err(invalid(&format!(
                "media_type must be one of {}",
                agent_runtime::codec::IMAGE_TYPES.join(", ")
            )));
        }
        let data = base64::engine::general_purpose::STANDARD
            .decode(&image.data)
            .map_err(|_| invalid("data must be standard base64"))?;
        agent_runtime::codec::Image::check_signature(&image.media_type, &data, at)?;
        bytes += data.len();
    }
    if bytes > IMAGES_BYTES {
        return fail_with(
            "image_limit",
            format!("{carrier}'s images may be up to {IMAGES_BYTES} bytes together, decoded"),
        );
    }
    Ok(())
}
/// [`check_images`] off the runtime thread, since decoding grows with the
/// pictures: `held` comes back once the pictures `images` finds in it pass.
async fn images_checked<T: Send + 'static>(
    held: T,
    images: fn(&T) -> Vec<&agent_runtime::codec::Image>,
    carrier: &'static str,
) -> Result<T> {
    if images(&held).is_empty() {
        return Ok(held);
    }
    tokio::task::spawn_blocking(move || check_images(&images(&held), carrier).map(|()| held))
        .await
        .unwrap_or_else(|join| std::panic::resume_unwind(join.into_panic()))
}
fn workspace(path: &str) -> Result<String> {
    if !Path::new(path).is_absolute() || !Path::new(path).is_dir() {
        return fail("workspace_must_exist_and_be_absolute");
    }
    Ok(std::fs::canonicalize(path)?
        .to_str()
        .ok_or(Error::new("workspace_not_utf8"))?
        .into())
}
/// A new bot's sandbox, made ready to keep: refused where none can run, so
/// a bot that asked for one never runs unconfined, and each folder it may
/// write named by its real path, as the sandbox sees it.
/// A `create`'s writable folders are resolved as the request is read
/// ([`Request::resolved`]), and kept as they were checked; a change's,
/// `resolve`, here.
fn confine(settings: &mut Settings, resolve: bool) -> Result<()> {
    use agent_runtime::sandbox::Mode;
    if matches!(
        settings.sandbox,
        Some(Mode::ReadOnly | Mode::WorkspaceWrite)
    ) {
        agent_runtime::sandbox::available()?;
    }
    if resolve {
        writable_real(&mut settings.writable)?;
    }
    settings.writable.sort();
    settings.writable.dedup();
    // By its real path, as Seatbelt matches it: a socket comes and goes
    // with its program, so what of it is there, and the rest as written.
    for path in &mut settings.unix_sockets {
        if let Some(real) = agent_client::files::real(std::path::Path::new(&*path))
            .and_then(|real| real.to_str().map(str::to_owned))
        {
            *path = real;
        }
    }
    settings.unix_sockets.sort();
    settings.unix_sockets.dedup();
    // By its real path, as the read tool and the sandbox see what they
    // open: what of it is there, and the rest as written.
    for path in &mut settings.readable {
        if let Some(real) = agent_client::files::real(std::path::Path::new(&*path))
            .and_then(|real| real.to_str().map(str::to_owned))
        {
            *path = real;
        }
    }
    settings.readable.sort();
    settings.readable.dedup();
    Ok(())
}
/// Each of `paths` by its real path, as the sandbox sees it: what exists
/// of it resolved and the rest appended, so a folder not made yet is kept
/// as named, as Codex keeps a writable root it would skip, and each
/// command takes it once it is there.
fn writable_real(paths: &mut [String]) -> Result<()> {
    for path in paths {
        let real = agent_client::files::real(std::path::Path::new(&*path))
            .ok_or_else(|| Error::with("path_not_found", path.clone()))?;
        *path = real
            .to_str()
            .ok_or(Error::with("path_not_utf8", path.clone()))?
            .to_owned();
    }
    Ok(())
}
/// What a `configure` gives, by its names: what a change while a turn runs
/// keeps for the turn's end, as `inspect` shows it.
#[derive(Debug, Default, serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Configure {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    approve: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    approve_sets: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    approver: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    approve_expire_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    declare: Option<Declare>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    sets: Option<Option<Vec<String>>>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    select: Option<Option<Select>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    settings: Option<serde_json::Map<String, Value>>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    fallback: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    compaction_instructions: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    compaction_model: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    profile: Option<Option<String>>,
    /// Made at once, never kept for a turn's end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    metadata: Option<serde_json::Map<String, Value>>,
}

/// The settings a running turn takes at its next round, rather than at
/// its end: its command rules and the folders it reads again.
const LIVE: [&str; 2] = ["rules", "readable"];

impl Configure {
    /// A change of the command rules or the folders read again alone,
    /// which a running turn's next round takes ([`LIVE`]).
    fn live_only(&self) -> bool {
        self.settings.as_ref().is_some_and(|changes| {
            !changes.is_empty() && changes.keys().all(|key| LIVE.contains(&key.as_str()))
        }) && self.instructions.is_none()
            && self.model.is_none()
            && self.effort.is_none()
            && self.approve.is_none()
            && self.approve_sets.is_none()
            && self.approver.is_none()
            && self.approve_expire_ms.is_none()
            && self.declare.is_none()
            && self.sets.is_none()
            && self.select.is_none()
            && self.fallback.is_none()
            && self.compaction_instructions.is_none()
            && self.compaction_model.is_none()
            && self.profile.is_none()
            && self.metadata.is_none()
    }

    /// This change over `older`, one kept before it: what the two would
    /// leave one after the other. Each field given replaces the older's;
    /// a model takes its effort with it, a gate its approver and expiry,
    /// and settings go by name, `sandbox` taking the rest of the sandbox.
    fn over(self, older: Configure) -> Configure {
        let mut merged = older;
        if self.model.is_some() {
            merged.model = self.model;
            merged.effort = self.effort;
        }
        if self.approve.is_some()
            || self.approve_sets.is_some()
            || self.approver.is_some()
            || self.approve_expire_ms.is_some()
        {
            merged.approve = self.approve;
            merged.approve_sets = self.approve_sets;
            merged.approver = self.approver;
            merged.approve_expire_ms = self.approve_expire_ms;
        }
        if let Some(changes) = self.settings {
            let mut settings = merged.settings.take().unwrap_or_default();
            if changes.contains_key("sandbox") {
                for key in agent_runtime::store::SANDBOX {
                    settings.remove(key);
                }
            }
            settings.extend(changes);
            merged.settings = Some(settings);
        }
        macro_rules! newer {
            ($($field:ident),*) => {$(
                if self.$field.is_some() {
                    merged.$field = self.$field;
                }
            )*};
        }
        newer!(
            instructions,
            declare,
            sets,
            select,
            fallback,
            compaction_instructions,
            compaction_model,
            profile,
            metadata
        );
        merged
    }
}

/// A set's followers pass it on unless it says otherwise.
fn inherits() -> bool {
    true
}
/// `prompts` reads a turn's calls unless asked not to.
fn reads_calls() -> bool {
    true
}
/// A field given as `null` deserializes to `Some(None)`, apart from one
/// left out, which `default` makes `None`.
fn present<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}
/// A fork's first message: a `submit` that names no bot, identity or
/// folder, since the fork it goes to gives them. The fork names its bot.
fn first_message<'de, D>(deserializer: D) -> std::result::Result<Option<Box<Command>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    let mut fields = serde_json::Map::<String, Value>::deserialize(deserializer)?;
    if let Some(key) = ["op", "bot", "bot_id", "workspace"]
        .into_iter()
        .find(|key| fields.contains_key(*key))
    {
        return Err(D::Error::custom(format!(
            "submit takes no {key}: the fork gives its first message its bot and folder"
        )));
    }
    fields.insert("op".into(), json!("submit"));
    fields.insert("bot".into(), json!(""));
    Command::deserialize(Value::Object(fields))
        .map(|command| Some(Box::new(command)))
        .map_err(D::Error::custom)
}
/// A client's own gate: tools whose calls wait for a verdict, the daemon's
/// or declared ones, or tool sets whose tools' calls do, and the tag of the
/// approver that answers. Both or neither; the daemon never reads the tag.
/// A list longer than the `known` tools is refused before it is sorted, so
/// its cost is bounded by the registry and the declared tools' cap, not the
/// request. A set is named as `declare_set` takes it, and kept whether the
/// daemon holds it yet or not, as a bot's choice keeps it.
fn gate(
    approve: Option<Vec<String>>,
    sets: Option<Vec<String>>,
    approver: Option<String>,
    expire_ms: Option<u64>,
    known: usize,
) -> Result<Option<Gate>> {
    let named = sets.is_some();
    match (approve, sets, approver) {
        (None, None, None) if expire_ms.is_none() => Ok(None),
        (Some(tools), _, _) if tools.len() > known => fail_with(
            "invalid_gate",
            format!(
                "approve names {} tools; the daemon has {known}",
                tools.len()
            ),
        ),
        (tools, sets, Some(tag))
            if tools.as_ref().is_some_and(|tools| !tools.is_empty())
                || sets.as_ref().is_some_and(|sets| !sets.is_empty()) =>
        {
            name("approver", &tag).map_err(|e| Error {
                code: "invalid_approver".into(),
                ..e
            })?;
            if expire_ms.is_some_and(|ms| ms == 0 || ms > 86_400_000) {
                return fail_with(
                    "invalid_approve_expiry",
                    "approve_expire_ms must be 1 to 86400000",
                );
            }
            let mut tools = tools.unwrap_or_default();
            tools.sort();
            tools.dedup();
            let mut sets = sets.unwrap_or_default();
            // Bounded as given, before each name is read and the list sorted
            // on the run loop: a bot's gates' sets take at most this anyway
            // (each name at least its bytes, two quotes and a comma).
            if sets.iter().map(|set| set.len() + 3).sum::<usize>()
                > agent_runtime::tools::DECLARED_BYTES
            {
                return fail_with(
                    "invalid_gate",
                    format!(
                        "approve_sets may take up to {} bytes",
                        agent_runtime::tools::DECLARED_BYTES
                    ),
                );
            }
            for set in &sets {
                agent_runtime::tools::set_name(set).map_err(|e| Error {
                    code: "invalid_gate".into(),
                    ..e
                })?;
            }
            sets.sort();
            sets.dedup();
            Ok(Some(Gate {
                tag,
                tools,
                sets,
                expire_ms,
            }))
        }
        _ if named => fail_with(
            "invalid_gate",
            "approve or approve_sets needs a nonempty list, and an approver tag",
        ),
        _ => fail_with(
            "invalid_gate",
            "approve needs a nonempty tool list and an approver tag",
        ),
    }
}
/// `approve: []` (or `approve_sets: []`) alone: no gate asked for.
fn ungated(
    approve: &Option<Vec<String>>,
    sets: &Option<Vec<String>>,
    approver: &Option<String>,
    expire_ms: Option<u64>,
) -> bool {
    approver.is_none()
        && expire_ms.is_none()
        && (approve.is_some() || sets.is_some())
        && approve.as_ref().is_none_or(Vec::is_empty)
        && sets.as_ref().is_none_or(Vec::is_empty)
}
/// A `configure` that switches a bot to the other model family, waiting
/// while its history is translated a page at a time, each page its own
/// store job, so the run loop and other bots go on between pages. Once it
/// is all written the run loop takes the change again with it.
struct SwitchDone {
    bot: String,
    bot_id: Option<i64>,
    change: Configure,
    /// Who asked; `None` for a change kept for a turn's end.
    asker: Option<lane::Asker>,
    translation: Result<agent_runtime::store::Translation>,
}
struct Switching {
    /// Bots being translated: other changes to them wait.
    bots: std::collections::HashSet<String>,
    /// Translations done, for the `configure` that takes them.
    prepared: HashMap<String, agent_runtime::store::Translation>,
    done: tokio::sync::mpsc::UnboundedSender<SwitchDone>,
    finished: tokio::sync::mpsc::UnboundedReceiver<SwitchDone>,
}
impl Default for Switching {
    fn default() -> Self {
        let (done, finished) = tokio::sync::mpsc::unbounded_channel();
        Self {
            bots: std::collections::HashSet::new(),
            prepared: HashMap::new(),
            done,
            finished,
        }
    }
}
struct Service {
    store: Store,
    /// Each waiting step's `approve_step`, by approval, answered from the
    /// run loop once the step is decided: a step goes with the client
    /// that put it.
    stepping: HashMap<i64, Stepping>,
    /// The sessions sandboxed commands' brokers opened, and the calls of
    /// declared tools those commands wait on.
    called: called::Called,
    /// Clients' writes on their way to the store, answered as they land.
    writing: Writing,
    /// Parked turns' claims on their way to the store, each turn started
    /// as its claim lands, in the order claimed.
    claims: writes::Ordered<(String, i64, WakeFor), Result<Claim>>,
    /// Checks of waiting steps with the store.
    step_checks: JoinSet<Vec<(i64, Result<Stepped>)>>,
    /// Daemon steps, from their asking to their reply.
    steps: steps::Steps,
    companions: companions::Companions,
    transport: Arc<Transport>,
    providers: Arc<HashMap<String, Provider>>,
    /// The person's fallbacks by model, for bots that name none.
    fallbacks: Arc<agent_runtime::provider::Fallbacks>,
    /// How providers are bound again when their config file changes.
    reload: Option<Box<reload::Reload>>,
    registry: Registry,
    hub: Hub,
    handles: Handles,
    background_failures: mpsc::UnboundedSender<Error>,
    limits: Limits,
    /// The store's identity, announced in `ready` and used for cache keys.
    identity: u128,
    /// Open client sessions, kept by the run loop for `stats`.
    sessions: usize,
    /// What each session was lent, which the daemon holds until it closes:
    /// the bot's own socket listening, and its sandbox's placeholders, held
    /// by the same locks every sandbox's are, so no side removes one
    /// another's sandbox still mounts.
    lent: HashMap<u64, Lent>,
    limit_active: usize,
    /// Per bot: the live turn. A parked turn's task ends while a resumed
    /// task may already own the slot.
    active: Actives,
    next_task: u64,
    jobs: JoinSet<(String, i64, u64, Result<Reaped>)>,
    /// Per bot, the summary its last turn started as it ended, until it
    /// is installed; each turn task of the bot takes it from here.
    aheads: turn::Aheads,
    tails: Tails,
    replays: JoinSet<()>,
    /// Retention tasks own outputs and must release them before stdout joins.
    retention: JoinSet<()>,
    /// Switches between model families whose history is translated in
    /// pieces, beside the run loop.
    switching: Switching,
    /// Reads that decide nothing, answered beside the run loop.
    lane: lane::Lane,
    /// A turn may be ready to start: set whenever a slot opens or a turn
    /// is queued, cleared when the store has none. Keeps the idle loop free
    /// of a store read per iteration.
    ready_hint: bool,
    /// Provider-reported tokens since this daemon started, for `stats`.
    tokens: Arc<turn::TokenTotals>,
    /// Turn phase histograms (`begin_to_call`, `reply_to_finished`), for `stats`.
    turn_timings: Arc<turn::TurnTimings>,
    /// Wake-to-poll scheduling lag of the service loop, for `stats`.
    loop_stall: Arc<agent_runtime::store::Histogram>,
    /// Time a ready message waited before `start_next_ready` spawned it, for `stats`.
    ready_lag: agent_runtime::store::Histogram,
    /// How long the service loop held each kind of request, for `stats`.
    commands: Commands,
    chores: Commands,
    /// Turns parked on a rate-limited pool, by resume time, turns parked
    /// on a verdict, by when a gate lapses, and wake-ups the store lost, by
    /// when they are tried again. Each holds no task and no slot; the run
    /// loop resumes them as they come due.
    wakes: Wakes,
    /// Newest steer seen per turn, and whether a wake is already in line.
    steer_wakes: HashMap<i64, (i64, bool)>,
    /// Turns a pool woke for a place on its ramp while they were still
    /// parking: each resumes as soon as its park lands.
    pool_woken: std::collections::HashSet<i64>,
    /// Shutting down with a grace period: no turn starts, each running turn
    /// parks at its next boundary, and accepted submissions wait durably
    /// for the next start. Every turn task reads it.
    draining: Arc<std::sync::atomic::AtomicBool>,
    /// The pause that holds, as the store keeps it: no turn starts and
    /// accepted submissions wait for `resume`.
    paused: Option<Value>,
    /// Events for every session, sent once the request that made them is
    /// answered.
    notices: Vec<Value>,
    /// Admissions queued with the storage worker and not yet answered,
    /// oldest first: the worker answers in queue order.
    admissions: std::collections::VecDeque<Admission>,
    /// Active slots promised to queued admissions told they may start a
    /// turn; each is released when its admission is answered.
    reserved: usize,
    /// The wait before trying a refused turn start again, doubling from
    /// 10 ms to a second; zero once the store takes one.
    storage_backoff: Duration,
    /// When the ready turn a refused store left waiting is tried again.
    ready_retry_at: Option<tokio::time::Instant>,
    /// Bots with a `configure` kept for their running turn's end, as the
    /// store has them: read at start, kept current by `configure`.
    kept: std::collections::HashSet<String>,
    /// Events of answered admissions not yet in their session's queue: the
    /// publisher has not passed them, or a follow is still replaying toward
    /// them. Each keeps its room in its session's queue.
    unpublished: std::collections::VecDeque<Unpublished>,
    /// When to look for idle bots whose time ran out: never later than the
    /// earliest one's, and sooner is harmless.
    expiry: Option<tokio::time::Instant>,
    /// When to look for attached messages whose wait ran out, kept as
    /// `expiry` is.
    lapses: Option<tokio::time::Instant>,
    /// When the first turn held in line on a cause is tried again, kept as
    /// `lapses` is.
    holds: Option<tokio::time::Instant>,
    /// The looks for an AWS sign-in that turns are held on.
    sign_ins: sign_ins::SignIns,
    /// The newest turn task begun when every held turn was last tried again.
    retried: u64,
}

/// Summaries started as their turns ended (see [`turn::Ahead`]): each turn
/// task hands its own here once its end is committed, and the run loop
/// runs them beside it. A stopping daemon drops them: the next turn
/// summarizes as one did before.
struct Tails {
    running: JoinSet<()>,
    sender: mpsc::UnboundedSender<turn::Tail>,
    started: mpsc::UnboundedReceiver<turn::Tail>,
}

impl Default for Tails {
    fn default() -> Self {
        let (sender, started) = mpsc::unbounded_channel();
        Tails {
            running: JoinSet::new(),
            sender,
            started,
        }
    }
}

/// Parked turns' wake times, at most one per turn: a turn that parks again
/// replaces its time, and one resumed or ended another way drops it, so an
/// answered verdict leaves no day-long lapse behind.
#[derive(Default)]
struct Wakes {
    due: std::collections::BTreeSet<(u64, i64)>,
    /// A retry keeps the original reason: it may have gone stale too.
    turns: HashMap<i64, (u64, String, WakeFor)>,
}

impl Wakes {
    fn set(&mut self, at: u64, bot: String, turn: i64) {
        self.retry(at, bot, turn, WakeFor::Time);
    }

    /// A wake-up the store lost, tried again at `at` as it first came.
    fn retry(&mut self, at: u64, bot: String, turn: i64, cause: WakeFor) {
        if let Some((old, _, _)) = self.turns.insert(turn, (at, bot, cause)) {
            self.due.remove(&(old, turn));
        }
        self.due.insert((at, turn));
    }

    fn has(&self, turn: i64) -> bool {
        self.turns.contains_key(&turn)
    }

    fn cancel(&mut self, turn: i64) {
        if let Some((at, _, _)) = self.turns.remove(&turn) {
            self.due.remove(&(at, turn));
        }
    }

    fn next(&self) -> Option<u64> {
        self.due.first().map(|&(at, _)| at)
    }

    fn pop(&mut self) -> Option<(String, i64, WakeFor)> {
        let (_, turn) = self.due.pop_first()?;
        self.turns
            .remove(&turn)
            .map(|(_, bot, cause)| (bot, turn, cause))
    }
}

struct Unpublished {
    session: u64,
    /// The bot whose event it is: a follow of it still replaying history
    /// has not received it yet.
    bot: String,
    cursor: i64,
    events: Sends,
}

/// A request taken up while it must wait for queued admissions to be
/// answered. Its session is parked until it is handled, as a read's is, so
/// the loop goes on with every other session's requests meanwhile.
struct Settling {
    session: u64,
    output: Output,
    request: Result<Request>,
    /// What a bot's own socket may not do, refused once it is handled.
    refused: Option<Error>,
    bound: Bound,
    credit: session::Credit,
    read: std::time::Instant,
    /// Whether it keeps its place among every session's requests, not only
    /// its own session's: all but those that wait only for their own
    /// session's admissions (`own_admissions_only`).
    ordered: bool,
}
/// What the loop takes next: the oldest work set aside for claims, once
/// they landed; a request whose admissions were answered; or what came in.
enum Taken {
    Landed,
    Again(Settling),
    Inbound(Option<Inbound>),
}

/// Work that may look at running turns, set aside while a parked turn's
/// claim it would see is on its way, so it finds the claimed turn running,
/// as when each claim was awaited in turn. The loop goes on with the rest
/// meanwhile: a slow commit holds the writer, not the loop (as Redis parks
/// a blocked client and serves the others). Each is taken in the order it
/// was set aside, and whatever comes later and looks at the same turns
/// waits behind it; no claim is made until the last is taken, so each
/// waits only for those on their way when it came.
enum Landing {
    /// A request, its session parked until it is taken, and whether it was
    /// taken again after its admissions were answered.
    Request(Box<Settling>, bool),
    /// The loop's timers that look at every running turn.
    Expire,
    Lapse,
    Holds,
    /// A pool's place for a turn parked on its ramp (`pool_wake`).
    PoolWake(String, i64),
}

impl Landing {
    /// The bots whose running turns it may look at; any, for `None`.
    fn bots(&self) -> Option<Vec<&str>> {
        match self {
            Landing::Request(waiting, _) => turns_seen(&waiting.request),
            Landing::PoolWake(bot, _) => Some(vec![bot]),
            Landing::Expire | Landing::Lapse | Landing::Holds => None,
        }
    }
}

/// The bots whose running turns a request may look at (any, for `None`):
/// one that did not parse is answered after every claim on its way, as
/// any request naming no one bot is.
fn turns_seen(request: &Result<Request>) -> Option<Vec<&str>> {
    request
        .as_ref()
        .ok()
        .and_then(|request| request.command.turns_seen())
}

/// Whether work looking at the running turns of `a` may look at one of
/// `b`'s: `None` is any bot.
fn overlaps(a: Option<&[&str]>, b: Option<&[&str]>) -> bool {
    match (a, b) {
        (None, None) => true,
        (None, Some(bots)) | (Some(bots), None) => !bots.is_empty(),
        (Some(a), Some(b)) => a.iter().any(|bot| b.contains(bot)),
    }
}

/// Whether work looking at the running turns of `bots` (any, for `None`)
/// is set aside: a claim on its way for one of them, or work already set
/// aside that looks at one of them, which it stays behind.
fn waits_for_claims(
    service: &Service,
    landing: &std::collections::VecDeque<Landing>,
    bots: Option<&[&str]>,
) -> bool {
    service.claim_pending(bots)
        || landing
            .iter()
            .any(|entry| overlaps(entry.bots().as_deref(), bots))
}

/// A queued admission and whom to answer.
struct Admission {
    session: u64,
    output: Output,
    id: Value,
    /// `admission_bound` of its request: room it holds in its session's queue.
    bound: Bound,
    pending: Pending,
}
enum Pending {
    Submit {
        bot: String,
        request_id: String,
        delivery: Delivery,
        /// Holds one of `reserved`.
        reserved: bool,
        /// Why no turn may start, as the refusal names it.
        held: Option<&'static str>,
        answer: Answer<Submitted>,
        answered: Option<Result<Submitted>>,
    },
    /// The bot's record, and the cursor of its `created` event.
    Create {
        /// The bot's name, kept when the session follows it.
        bot: Option<String>,
        answer: Answer<(Value, Option<i64>)>,
        answered: Option<Result<(Value, Option<i64>)>>,
    },
    /// Settled before queueing (a refused request), kept in line so replies
    /// stay in request order.
    Settled(Result<Value>),
}

/// A submission's identity, message and replaced message, and the fork
/// it came with, as `fork` answers it.
type Submitted = (i64, Started, Option<Replaced>, Option<Value>);

/// A fork made in the same store job as its first message.
struct Forking {
    source: String,
    bot: String,
    checkpoint: Option<i64>,
    workspace: Option<String>,
    budget_tokens: Option<u64>,
    budget_counts: agent_runtime::store::Counts,
    created_by: Option<String>,
    created_by_id: Option<i64>,
    gate: Option<agent_runtime::store::Gate>,
    allow: Option<Vec<String>>,
    expire_ms: Option<u64>,
    request_id: Option<String>,
}

impl Forking {
    /// Make the fork, answered as `fork` answers.
    fn fork(&self, db: &mut agent_runtime::store::Database) -> Result<Value> {
        let (created, event) = db.fork(
            &self.source,
            &self.bot,
            Fork {
                checkpoint: self.checkpoint,
                workspace: self.workspace.as_deref(),
                budget_tokens: self.budget_tokens,
                budget_counts: self.budget_counts,
                created_by: self.created_by.as_deref(),
                created_by_id: self.created_by_id,
                gate: self.gate.as_ref(),
                allow: self.allow.as_deref(),
                expire_ms: self.expire_ms,
                request_id: self.request_id.as_deref(),
            },
        )?;
        forked(created, event.is_none())
    }
}

/// A fork as `fork` answers it: without its instructions, as Codex's
/// thread/fork answers with a thread that carries none (`inspect` shows
/// them), and whether it was made before.
fn forked(created: agent_runtime::store::Bot, duplicate: bool) -> Result<Value> {
    let mut created = serde_json::to_value(created)?;
    created["duplicate"] = json!(duplicate);
    if let Value::Object(fields) = &mut created {
        fields.remove("instructions");
    }
    Ok(created)
}

/// A read, a wait, or a lend of a bot's sandbox (a read of the bot), or a
/// write that only records what its client says: one that waits only for
/// its own session's queued admissions (`Service::must_settle`).
fn own_admissions_only(command: &Command) -> bool {
    command.observes()
        || command.records()
        || matches!(
            command,
            Command::Wait { .. } | Command::Hello { .. } | Command::Lend { .. }
        )
}

/// Wait for the oldest admission's answer and keep it with the admission.
/// Cancel-safe: the answer is stored in the same poll that receives it.
/// Borrows only the queue, so the run loop can select on it.
async fn arrived(admissions: &mut std::collections::VecDeque<Admission>) {
    let front = admissions.front_mut().expect("an admission is queued");
    match &mut front.pending {
        Pending::Submit {
            answer, answered, ..
        } if answered.is_none() => *answered = Some(answer.await),
        Pending::Create {
            answer, answered, ..
        } if answered.is_none() => *answered = Some(answer.await),
        _ => {}
    }
}

/// A bot's live turn: which turn, the task owning it, its cancel signal,
/// and whether a steer may be waiting for it. The flag is the only state a
/// steer submission touches on the running side; idle bots hold nothing.
struct Active {
    turn: i64,
    task: u64,
    /// Set to the error the cancelled turn ends with.
    cancel: watch::Sender<Option<&'static str>>,
    steers: Arc<std::sync::atomic::AtomicBool>,
    /// A client asked for a summary at the turn's next round boundary.
    compact: Arc<std::sync::atomic::AtomicBool>,
    /// Armed by a `steer` alone, never by other deliveries.
    lift: Arc<turn::Lift>,
    /// Released by the task before it submits its finish ([`Slot::release`]).
    slot: Slot,
    /// Command rules a `configure` gave while the turn runs, which its next
    /// round takes.
    given_rules: Arc<std::sync::Mutex<Option<Arc<agent_runtime::rules::Rules>>>>,
    /// Folders read again a `configure` gave while the turn runs, which
    /// its next round takes.
    given_readable: Arc<std::sync::Mutex<Option<Vec<String>>>>,
    /// The turn's [`turn::TurnTrace::progress`]: how far the model is with
    /// the call the turn waits on.
    progress: Arc<agent_runtime::provider::Progress>,
}
impl Active {
    /// The running turn, unless it has committed or is committing its end;
    /// then a busy check asks the store.
    fn running(&self) -> Option<i64> {
        self.slot.held().then_some(self.turn)
    }
    /// Cancel the turn with `code` unless a cause is already set: the first
    /// cause wins, so shutdown never relabels a client's pending interrupt.
    /// A pause only parks the turn, so an interrupt after it still ends it.
    /// False when the task has already dropped its receiver.
    fn cancel(&self, code: &'static str) -> bool {
        self.cancel.send_if_modified(|cause| {
            (cause.is_none() || (*cause == Some(turn::PAUSED) && code == turn::INTERRUPTED)) && {
                *cause = Some(code);
                true
            }
        });
        !self.cancel.is_closed()
    }
}

/// Wake the turns parked on the load gate at each of its readings that
/// lets a command start: every one once the load is under its limit, and
/// the oldest while none of the daemon's commands runs, as make's `-l`
/// starts one job on an idle, loaded machine. It reads the store only
/// after a turn parked, or at a start, for parks from before it.
async fn wake_load_parks(
    mut gate: tokio::sync::watch::Receiver<bool>,
    registry: Registry,
    reader: agent_runtime::store::Reader,
    handles: Handles,
) {
    loop {
        let open = *gate.borrow_and_update();
        if (open || registry.running() == 0) && registry.take_load_parked() {
            match reader.read("load_parked", |db| db.load_parked()).await {
                Ok(parked) => {
                    let all = parked.len();
                    let woken = if open { all } else { all.min(1) };
                    for (bot, turn) in parked.into_iter().take(woken) {
                        handles.wake(bot, turn);
                    }
                    // Those left wait for a later reading.
                    if woken < all {
                        registry.note_load_park();
                    }
                }
                // Looked for again at the next reading.
                Err(_) => registry.note_load_park(),
            }
        }
        if gate.changed().await.is_err() {
            return;
        }
    }
}

/// The one path durable events take to followers and waiters. The storage
/// worker hands over what each job committed, in commit order, so a
/// follower's cursors only ever rise and a committed batch is published
/// whether or not the task that asked for it still lives.
#[cfg(test)]
pub(crate) async fn publish(publications: mpsc::Receiver<Publication>, hub: Hub, handles: Handles) {
    publish_with(publications, hub, handles, None).await;
}

async fn publish_with(
    mut publications: mpsc::Receiver<Publication>,
    hub: Hub,
    handles: Handles,
    turn_timings: Option<Arc<turn::TurnTimings>>,
) {
    while let Some(publication) = publications.recv().await {
        match publication {
            Publication::Event(entry) => {
                let bot = entry["bot"].as_str().unwrap_or_default().to_owned();
                // A closed stdio owner ends the daemon through its own signal.
                let _ = hub.durable(&bot, entry).await;
            }
            Publication::Deleted {
                bot,
                bot_id,
                expired,
                through,
            } => {
                let mut gone = json!({"event":"deleted","bot":bot,"bot_id":bot_id,"durable":false});
                if expired {
                    gone["expired"] = json!(true);
                }
                let _ = hub.live_through(&bot, gone, through).await;
            }
            Publication::Through(cursor) => hub.published_to(cursor),
            Publication::Approval(message) => hub.approval(&message),
            Publication::Finished { bot, turn, outcome } => {
                handles.turn_finished(&bot, turn, outcome);
                if let Some(timings) = &turn_timings {
                    timings.note_finished(turn);
                }
            }
            Publication::Stepped(approval) => handles.stepped(approval),
        }
    }
}

/// What makes a provider of a spec, the same at start and on a reload.
#[derive(Clone)]
struct Binder {
    transport: Arc<Transport>,
    credentials: agent_runtime::tools::Credentials,
    stall_timeout: Duration,
}

impl Binder {
    /// The provider `spec` names and its binding as `ready.providers`
    /// reports it. SigV4 bindings made together share `aws_start`'s one
    /// resolution of the AWS credential chain for each profile.
    async fn bind(
        &self,
        spec: &ProviderSpec,
        aws_start: &agent_runtime::provider::aws::Start,
    ) -> Result<(Provider, Value)> {
        let (transport, credentials) = (&self.transport, &self.credentials);
        let (key, login) = if spec.chatgpt_login {
            // Read off the run loop: a reload binds while bots run.
            let account = spec.account.clone();
            let login = tokio::task::spawn_blocking(move || {
                agent_runtime::provider::login::Login::open(&agent_runtime::provider::login::path(
                    account.as_deref(),
                )?)
            })
            .await
            .map_err(|_| Error::new("provider_login_unavailable"))??;
            (None, Some(Arc::new(login)))
        } else {
            // Unset or blank is no key, as Codex reads its key variables.
            let key = (spec.key_env.as_ref())
                .and_then(|env| std::env::var(env).ok())
                .filter(|value| !value.trim().is_empty());
            if let (Some(env), Some(_)) = (&spec.key_env, &key) {
                credentials.withhold(env);
            }
            (key, None)
        };
        // A key variable the daemon started without leaves this binding
        // failing its calls, not the daemon: its other providers serve.
        let unkeyed = (spec.key_env.as_deref())
            .filter(|_| key.is_none() && login.is_none())
            .map(|env| key_unset(&spec.name, env));
        // Which provider's URL it is: the URL itself may carry a secret.
        let named = |error: Error| match (error.code.as_str(), &error.detail) {
            ("invalid_provider_url", Some(why)) => {
                Error::with("invalid_provider_url", format!("{}: {why}", spec.name))
            }
            _ => error,
        };
        let mut provider =
            Provider::new(transport.clone(), spec.family, &spec.url, key).map_err(named)?;
        if let Some(login) = login {
            provider = provider.with_login(login)?;
        }
        let mut auth = None;
        if let Some(error) = unkeyed {
            auth = Some(json!({"unresolved": {"error": error.code, "detail": error.detail}}));
            provider = provider.without_key(error);
        }
        if spec.sigv4 {
            let url = reqwest::Url::parse(&spec.url)
                .map_err(|_| Error::with("invalid_provider_url", "the base URL does not parse"))?;
            let profile = spec.account.as_deref();
            let (aws, unresolved) = agent_runtime::provider::aws::open(
                &url,
                profile,
                Some(credentials.clone()),
                aws_start,
            )
            .await
            .map_err(named)?;
            let mut signed = json!({"auth":"sigv4","region":aws.region(),
                "credentials":aws.source()});
            if let Some(profile) = profile {
                signed["profile"] = json!(profile);
            }
            // Keys the CLI cannot resolve yet leave this binding waiting on a
            // login, not the daemon: its calls resolve again when they run.
            // Its detail is clipped: every SigV4 binding carries the same
            // one, and `ready` is one event however many there are.
            if let Some(mut error) = unresolved {
                if let Some(detail) = &mut error.detail {
                    detail.truncate(detail.floor_char_boundary(200));
                }
                signed["unresolved"] = json!({"error": error.code, "detail": error.detail});
            }
            auth = Some(signed);
            provider = provider.with_aws(Arc::new(aws))?;
        }
        if spec.socket {
            provider = provider.with_socket()?;
        }
        let provider = provider
            .with_stall_timeout(self.stall_timeout)?
            .with_name(&spec.name);
        let (searches, speeds) = (provider.searches(), provider.speeds());
        let mut binding = json!({"family":spec.family.name(),"url":spec.url,
            "transport":spec.transport(),"efforts":spec.family.efforts(),
            "persistent":provider.persistent(),"speeds":speeds,
            "web_search":searches});
        if let Some(Value::Object(auth)) = auth {
            binding.as_object_mut().expect("object").extend(auth);
        }
        Ok((provider, binding))
    }
}

/// Each instance of one provider name, bound: its name, provider and
/// binding.
type Instances = Vec<(String, Provider, Value)>;

/// The provider a name binds over its instances, each bound by itself and
/// named as its spec names it, in the order given, and its binding as
/// `ready.providers` reports it: the first instance's, with every
/// instance's under `instances` when there are several or one named account.
fn over_instances(bound: Instances) -> Result<(Provider, Value)> {
    let (name, _, first) = bound.first().ok_or_else(|| Error::new("no_providers"))?;
    let mut binding = first.clone();
    if bound.len() > 1 || name.contains('@') {
        let each: serde_json::Map<String, Value> = (bound.iter())
            .map(|(name, _, binding)| (name.clone(), binding.clone()))
            .collect();
        binding["instances"] = Value::Object(each);
    }
    let provider = Provider::over(
        bound
            .into_iter()
            .map(|(name, provider, _)| (name, provider))
            .collect(),
    )?;
    Ok((provider, binding))
}

/// Why a provider's calls fail: `env`, the key variable its spec names,
/// was not set when the daemon started. The daemon takes the environment
/// it was started with, which the CLI that starts it gives the keys file
/// over; it never reads the file itself.
fn key_unset(provider: &str, env: &str) -> Error {
    let file = agent_client::env_file::path();
    // The variable leads, so a client names it without the facts a held
    // turn does not keep.
    let detail = match &file {
        Some(file) => format!(
            "{env} (provider {provider}) was not set when the daemon started; it takes its keys from {} as it starts",
            file.display()
        ),
        None => format!("{env} (provider {provider}) was not set when the daemon started"),
    };
    Error::with("provider_key_unavailable", detail)
        .facts(json!({"provider": provider, "key": env, "keys_file": file}))
}

/// The most of the person's models spawn_agent's model parameter names.
const SPAWN_MODELS_BYTES: usize = 2048;

/// The models in the person's `~/.agent/models`, one line each with the
/// note they wrote on it, for spawn_agent's model parameter: their own
/// lines only, as many as fit, none of discovery's catalog. Empty where
/// they listed none.
fn spawn_models() -> String {
    let listed = agent_client::models::path()
        .and_then(|path| agent_client::models::mine(&path).ok())
        .unwrap_or_default();
    let mut said = String::new();
    for model in &listed {
        let line = match &model.note {
            Some(note) => format!("- {}: {note}\n", model.id),
            None => format!("- {}\n", model.id),
        };
        if said.len() + line.len() > SPAWN_MODELS_BYTES {
            break;
        }
        said.push_str(&line);
    }
    said.trim_end().to_owned()
}

/// The most hosts heard that one write takes: the runtime thread folds a
/// bounded run of them, then yields while the store writes it.
const HEARD_BATCH: usize = 4096;

/// Keep each host a sandboxed call's proxy let through or refused with
/// that call's row of the audit trail: what is heard while one write runs
/// goes in the next, folded so a host reached again only counts. Ends
/// with the daemon.
async fn keep_reached(
    store: Store,
    mut heard: mpsc::UnboundedReceiver<(i64, String, agent_runtime::sandbox::proxy::Reached)>,
) {
    use agent_runtime::store::audit::Heard;
    while let Some(first) = heard.recv().await {
        let mut folded: HashMap<_, Heard> = HashMap::new();
        let mut next = Some(first);
        for _ in 0..HEARD_BATCH {
            let Some((turn, call, reached)) = next.take().or_else(|| heard.try_recv().ok()) else {
                break;
            };
            let key = (
                turn,
                call.clone(),
                reached.host.clone(),
                reached.port,
                reached.protocol,
                reached.reason,
            );
            folded
                .entry(key)
                .and_modify(|kept| {
                    kept.last_ms = kept.last_ms.max(reached.at_ms);
                    kept.count += 1;
                })
                .or_insert_with(|| Heard::once(turn, call, reached));
        }
        let batch: Vec<Heard> = folded.into_values().collect();
        let _ = store
            .op("audit_hosts", move |db| db.audit_hosts(&batch))
            .await;
    }
}

pub async fn run(config: Configuration) -> Result<()> {
    // From the start: the replaced daemon's drain began before this one.
    let owner_until = (config.await_owner)
        .map(|seconds| tokio::time::Instant::now() + Duration::from_secs(seconds));
    let limits = Limits::resolve(&config);
    let transport = Transport::new(limits.connecting, limits.connections)?;
    let stall_timeout = config
        .stall_timeout
        .map_or(agent_runtime::provider::STALL_TIMEOUT, Duration::from_secs);
    // The person's models, which spawn_agent names: read off the runtime
    // thread, as files are.
    let models = tokio::task::spawn_blocking(spawn_models)
        .await
        .unwrap_or_default();
    let registry = Registry::all()?.with_spawn_models(&models);
    // A ChatGPT sign-in saved before it was kept with the keys moves there
    // before any binding reads it; one that can't move fails its binding,
    // naming where it was looked for.
    let _ = tokio::task::spawn_blocking(agent_client::env_file::move_chatgpt_login).await;
    let mut providers = HashMap::new();
    let aws_start = agent_runtime::provider::aws::Start::new();
    let credentials = agent_runtime::tools::Credentials::default();
    // Every tool shell inherits the environment the daemon started with,
    // so the excludes are matched against it once.
    for (name, _) in std::env::vars_os() {
        if let Some(name) = name.to_str()
            && (config.shell_excludes.iter())
                .any(|pattern| agent_runtime::tools::name_matches(pattern, name))
        {
            credentials.withhold(name);
        }
    }
    let binder = Binder {
        transport: transport.clone(),
        credentials: credentials.clone(),
        stall_timeout,
    };
    let mut bindings = serde_json::Map::new();
    let mut named: Vec<(String, Instances)> = Vec::new();
    for spec in &config.providers {
        let (provider, binding) = binder.bind(spec, &aws_start).await?;
        let instance = spec.instance();
        match named.iter_mut().find(|(name, _)| *name == spec.name) {
            Some((_, bound)) if bound.iter().any(|(was, _, _)| *was == instance) => {
                return fail_with("duplicate_provider", instance);
            }
            Some((_, bound)) => bound.push((instance, provider, binding)),
            None => named.push((spec.name.clone(), vec![(instance, provider, binding)])),
        }
    }
    for (name, bound) in named {
        let (provider, binding) = over_instances(bound)?;
        providers.insert(name.clone(), provider);
        bindings.insert(name, binding);
    }
    // Bindings own their keys now; release the shared startup result.
    drop(aws_start);
    if providers.is_empty() {
        return fail("no_providers");
    }
    let wait =
        owner_until.map(|until| until.saturating_duration_since(tokio::time::Instant::now()));
    let (owned, owning) = tokio::sync::oneshot::channel();
    let upgrade = std::sync::Arc::<agent_runtime::store::Upgrade>::default();
    let opening = Store::open_owning(
        &config.store,
        limits.readers,
        config.durability,
        wait,
        owned,
        upgrade.clone(),
    );
    tokio::pin!(opening);
    // The socket is taken the moment the store is this daemon's, before the
    // store's own opening, which an upgrade can make minutes long: a client
    // that meets the daemon then is told it starts and waits for it, where
    // finding none it would start another daemon, which could only lose the
    // store to this one.
    let mut early = None;
    let opened = tokio::select! {
        biased;
        opened = &mut opening => opened,
        Ok(()) = owning, if config.socket.is_some() => {
            if let Some(socket) = &config.socket {
                let (owner, listener) = socket::Owner::bind(socket, owner_until).await?;
                let line = move || {
                    let mut line = json!({"event": "starting",
                        "protocol": agent_client::PROTOCOL, "pid": std::process::id()});
                    if let Some(upgrade) = upgrade.json() {
                        line["upgrade"] = upgrade;
                    }
                    format!("{line}\n").into_bytes()
                };
                let (ready, readied) = tokio::sync::oneshot::channel();
                early = Some((owner, ready, tokio::spawn(session::starting(listener, line, readied))));
            }
            opening.await
        }
    };
    let (store, publications) = match opened {
        Err(error) if error.code == "store_already_owned" => {
            return Err(owned_by(error, config.socket.as_deref()).await);
        }
        opened => opened?,
    };
    let (pending, pending_bytes) = (limits.pending, limits.pending_bytes);
    let max_depth = config.max_depth;
    store
        .call(move |db| {
            db.set_pending_limits(pending, pending_bytes);
            db.set_max_depth(max_depth);
            Ok(())
        })
        .await?;
    let mut environment = vec![
        (
            "AGENT_BIN".into(),
            agent_bin()?.to_string_lossy().into_owned(),
        ),
        (
            "AGENT_STORE".into(),
            std::fs::canonicalize(&config.store)?
                .to_string_lossy()
                .into_owned(),
        ),
        ("AGENT_SHELL_CONTEXT".into(), "1".into()),
    ];
    // The home and client table the daemon was started with, so an
    // `agent` or a client run in a bot's shell reaches the same settings,
    // keys and store, whatever the shell environment policy withholds.
    if std::env::var_os("AGENT_HOME").is_some_and(|home| !home.is_empty())
        && let Some(home) = agent_client::config::home()
    {
        environment.push(("AGENT_HOME".into(), home.to_string_lossy().into_owned()));
    }
    if let Ok(table) = std::env::var("AGENT_CLIENT_TABLE")
        && !table.is_empty()
    {
        environment.push(("AGENT_CLIENT_TABLE".into(), table));
    }
    if let Some(path) = &config.socket {
        environment.push((
            "AGENT_SOCKET".into(),
            std::path::absolute(path)?.to_string_lossy().into_owned(),
        ));
    }
    let protected_paths = (config.protected_paths.iter())
        .map(|path| real_or_named(path))
        .collect::<Result<Vec<_>>>()?;
    // Made now, as a walled folder is, so each is known by its real path
    // from the start, a link anywhere above it resolved: the `read` tool
    // matches the real path of what it opened.
    let unreadable = (config.unreadable.iter())
        .map(|folder| -> Result<PathBuf> {
            use std::os::unix::fs::DirBuilderExt;
            let folder = std::path::absolute(folder)?;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&folder)?;
            Ok(std::fs::canonicalize(&folder)?)
        })
        .collect::<Result<Vec<_>>>()?;
    let named = (unreadable.iter())
        .map(|folder| folder.to_string_lossy().into_owned())
        .collect();
    store
        .call(move |db| {
            db.set_unreadable(named);
            Ok(())
        })
        .await?;
    // Made now, so a sandbox started before a socket is in one hides it all
    // the same, and no other user's sockets are in it.
    let walled = (config.walled.iter())
        .map(|folder| -> Result<PathBuf> {
            use std::os::unix::fs::DirBuilderExt;
            let folder = std::path::absolute(folder)?;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&folder)?;
            Ok(std::fs::canonicalize(&folder)?)
        })
        .collect::<Result<Vec<_>>>()?;
    agent_runtime::sandbox::warm();
    let (sender, mut inbound) = session::channel_with(64, limits.input_bytes);
    let sessions_next = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1));
    let mut daemon = agent_runtime::sandbox::Daemon {
        store: Some(std::fs::canonicalize(&config.store)?),
        // By its folder's real path, which is what Seatbelt matches.
        socket: config
            .socket
            .as_deref()
            .map(|socket| -> Result<std::path::PathBuf> {
                let socket = std::path::absolute(socket)?;
                Ok(match (socket.parent(), socket.file_name()) {
                    (Some(folder), Some(name)) => std::fs::canonicalize(folder)
                        .map_or_else(|_| socket.clone(), |folder| folder.join(name)),
                    _ => socket,
                })
            })
            .transpose()?,
        // Read once at start: what runs a confined write is this binary,
        // by the path its agents run it by, not a name of its starter's
        // own that it was started by, which may be in a folder kept from
        // them.
        helper: agent_bin().ok(),
        capabilities: None,
        recording: None,
        protected: config.protected.clone(),
        protected_existing: config.protected_existing.clone(),
        // Each by its real path once it exists, as a root is matched; a
        // missing one by the real path of the folder it would be made in.
        protected_paths,
        walled,
        unreadable,
        owned: config.own_copies.clone(),
        copied_files: config.own_copy_files.clone(),
        known: agent_client::config::daemons(),
    };
    // Made now, before any sandbox is built, so each keeps it read-only
    // where the store is inside a writable root: a confined command may
    // not change what its detached commands' shells recorded.
    // A link or file in its place, as an earlier version's sandbox could
    // have left there, goes first.
    if let Some(store) = &daemon.store {
        use std::os::unix::fs::DirBuilderExt;
        let exits = agent_runtime::sandbox::exits(store);
        if std::fs::symlink_metadata(&exits).is_ok_and(|found| !found.is_dir()) {
            std::fs::remove_file(&exits)?;
        }
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&exits)?;
    }
    // Listed with the person's other daemons, whatever home each runs
    // from, so each keeps this one's store, socket and kept folders from
    // its sandboxes as this one keeps theirs. One that cannot list itself,
    // as one inside a sandbox cannot write the list, doesn't start: no
    // other daemon's sandbox would keep it. The list is walled off from
    // every sandbox, made before it is read, and kept and read by the real
    // path its wall names: by another, a link above it that a bot may swap
    // would point the reads at a list of the bot's own.
    if let (Some(folder), Some(store)) = (daemon.known.clone(), &daemon.store) {
        let known = agent_runtime::sandbox::known::Known {
            store: store.clone(),
            socket: daemon.socket.clone(),
            unreadable: daemon.unreadable.clone(),
            walled: daemon.walled.clone(),
            protected: daemon.protected_paths.clone(),
        };
        let listed = agent_runtime::sandbox::known::record(&folder, &known)
            .and_then(|()| std::fs::canonicalize(&folder));
        match listed {
            Ok(real) => {
                daemon.walled.push(real.clone());
                daemon.known = Some(real);
            }
            Err(error) => {
                return fail_with(
                    "daemon_not_listed",
                    format!("{}: {error}", folder.display()),
                );
            }
        }
    }
    // A sandboxed command that made a call leaving its call's
    // foreground: the run loop ends what it still waits on.
    let (left_sender, mut left_foreground) = mpsc::unbounded_channel::<(i64, String)>();
    // Kept, so the channel never closes while the loop reads it.
    let _left_kept = left_sender.clone();
    // Each host a sandboxed call's proxy let through or refused, kept with
    // that call in the audit trail.
    // Its sender is let go at shutdown, whatever still holds the daemon,
    // so the task keeps what it heard and ends.
    let (reached_sender, reached) = mpsc::unbounded_channel();
    let reached_keeper = tokio::spawn(keep_reached(store.clone(), reached));
    let reached_open = Arc::new(std::sync::Mutex::new(Some(reached_sender)));
    let open = reached_open.clone();
    daemon.recording = Some(agent_runtime::sandbox::Recording(Arc::new(
        move |turn, call: &str, heard| {
            if let Some(sender) = open.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                let _ = sender.send((turn, call.to_owned(), heard));
            }
        },
    )));
    daemon.capabilities = daemon.socket.as_deref().map(|socket| {
        socket::capabilities(socket, sender.clone(), sessions_next.clone(), left_sender)
    });
    // Where the daemon is, not a bot's shell's marks: a companion is no
    // bot's command.
    let mut companions = companions::Companions::new(
        &config.store,
        (environment.iter())
            .filter(|(key, _)| key != "AGENT_SHELL_CONTEXT")
            .cloned()
            .collect(),
        config.socket.is_some(),
    );
    let registry = registry
        .with_requests(own_requests(sender.clone(), sessions_next.clone()))
        .with_credentials(credentials)
        .with_environment(environment)
        .with_daemon(daemon)
        .with_process_budget(limits.processes)
        .with_lasting_budget(limits.lasting)
        .with_load_gate(limits.load);
    // Bots' observation reads and replay pages share all but one reader,
    // so turns' own reads always find one; a person's take one seat more.
    let lane = lane::Lane::new(limits.readers.saturating_sub(1), deliver);
    let hub = Hub::default().with_page_seats(lane.seats());
    let lineage = store.op("store_identity", |db| db.store_identity()).await?;
    let identity = store.instance_identity(lineage)?;
    // A pause outlives the daemon that took it.
    let paused = store.op("pause", |db| db.pause()).await?;
    let reload = config.provider_config.clone().map(|path| {
        Box::new(reload::Reload {
            config: path,
            binder: binder.clone(),
            specs: config
                .providers
                .iter()
                .map(|spec| spec.spec.clone())
                .collect(),
            bindings: bindings.clone(),
            building: false,
            again: false,
            refreshing: None,
            last: Value::Null,
            fallbacks: config.fallbacks.clone(),
        })
    });
    // Its release beside its protocol: a caller that replaced a daemon sees
    // which build answers, an upgrade's handover included.
    let mut ready = json!({"event":"ready","version":env!("CARGO_PKG_VERSION"),
        "protocol":agent_client::PROTOCOL,"pid":std::process::id(),
        "paused":paused,
        "store":{"identity":format!("{identity:032x}"),"lineage":format!("{:016x}", lineage as u64)},
        "limits":{"processes":limits.processes,"lasting":limits.lasting,"active":limits.active,"connecting":limits.connecting,
            "pending":limits.pending,"pending_bytes":limits.pending_bytes,"input_bytes":limits.input_bytes,
            "readers":limits.readers,"connections":limits.connections,
            "load":(limits.load > 0.0).then_some(limits.load),
            "idle_exit_seconds":config.idle_exit,"depth":config.max_depth,
            "restarts":config.max_restarts,
            "stall_timeout_seconds":stall_timeout.as_secs()},
        "schema":agent_runtime::store::Database::SCHEMA,
        "tools":registry.names(),"providers":bindings,
        "fallbacks":config.fallbacks.json(),
        "durability":config.durability.label(),"partial_text_durable":false});
    let mut sessions: HashMap<u64, Output> = HashMap::new();
    // The sandboxed bot each session on a bot's own socket answers as.
    let mut callers: HashMap<u64, i64> = HashMap::new();
    // Sessions a companion opened, known once as each opens: what they
    // send is no client's activity.
    let mut companion_sessions: std::collections::HashSet<u64> = std::collections::HashSet::new();
    // Requests waiting for queued admissions to be answered, in the order
    // they came, and those whose admissions were answered, to take again
    // in that order.
    let mut settling: std::collections::VecDeque<Settling> = std::collections::VecDeque::new();
    let mut again: std::collections::VecDeque<Settling> = std::collections::VecDeque::new();
    // Work set aside while claims it would see are on their way, in the
    // order it came (`Landing`).
    let mut landing: std::collections::VecDeque<Landing> = std::collections::VecDeque::new();
    let (stdout, stdout_writer) = Output::stdout();
    let stdio_owner = config.socket.is_none();
    let mut socket_owner = None;
    if let Some(socket) = &config.socket {
        // Those told it starts are taken up first, in the order they came,
        // each greeted with `ready` as any session is.
        let (owner, listener, waiting) = match early.take() {
            Some((owner, ready, greeter)) => {
                let _ = ready.send(());
                let (listener, waiting) = greeter
                    .await
                    .map_err(|_| Error::new("socket_greeter_failed"))?;
                (owner, listener, waiting)
            }
            None => {
                let (owner, listener) = socket::Owner::bind(socket, owner_until).await?;
                (owner, listener, Vec::new())
            }
        };
        socket_owner = Some(owner);
        tokio::spawn(session::accept_after(
            waiting,
            listener,
            sender.clone(),
            sessions_next.clone(),
            None,
            Some(hub.clone()),
        ));
        stdout.send(ready.clone()).await?;
    } else {
        sessions.insert(0, stdout.clone());
        hub.add_firehose(0, stdout.clone());
        stdio_reader(sender.clone());
        stdout.send(ready.clone()).await?;
    }
    let mut stdout_closed = stdout.subscribe_closed();
    drop(stdout);
    drop(sender);
    let (resume_sender, mut resumes) = mpsc::unbounded_channel();
    let (failure_sender, mut failures) = mpsc::unbounded_channel();
    let handles = Handles::new(resume_sender);
    // A pool wakes a turn parked on its full ramp when a place frees.
    let (pool_wake_sender, mut pool_wakes) = mpsc::unbounded_channel();
    let wake: agent_runtime::provider::pace::Wake = Arc::new(move |woken| {
        let _ = pool_wake_sender.send(woken);
    });
    transport.set_wake(wake);
    hub.published_to(store.watermark());
    let turn_timings: Arc<turn::TurnTimings> = Arc::default();
    let mut publisher = tokio::spawn(publish_with(
        publications,
        hub.clone(),
        handles.clone(),
        Some(turn_timings.clone()),
    ));
    // Every answered call's end, from the one place the store notes it, to
    // the run loop that stops its daemon steps.
    let ends = handles.clone();
    store
        .op("call_ends", move |db| {
            db.on_call_end(Box::new(move |turn, call_id| {
                ends.call_ended(turn, call_id)
            }));
            Ok(())
        })
        .await?;
    // Turns the process left running when it ended unplanned go on, a model
    // call it cut off asked again after its first backoff. Once the
    // publisher runs, so their events, several a turn, never fill its
    // channel; no request is served before the run loop starts below.
    let max_restarts = config.max_restarts;
    store
        .call(move |db| {
            db.continue_cut_off(max_restarts, |turn| {
                turn::backoff(1, turn as u64).as_millis() as u64
            })
        })
        .await?;
    if let Some(gate) = registry.load_gate() {
        tokio::spawn(wake_load_parks(
            gate,
            registry.clone(),
            store.reader(),
            handles.clone(),
        ));
    }
    // Background commands an earlier daemon lost while they ran answer
    // with the output their files kept, before any wait reads them: the
    // parked waits below among them.
    let lost = store.op("take_lost", |db| Ok(db.take_lost())).await?;
    turn::lost_outputs(&store, &registry, lost).await?;
    // Turns parked before a restart keep waiting; their processes are gone.
    // Those parked on a closed pool wait for their time, not for handles.
    let mut wakes = Wakes::default();
    let mut steer_wakes = HashMap::new();
    let parked = store
        .op("waiting_turns", |db| {
            // Every turn's lapse in one read, not one query per parked turn.
            let lapses = db.lapses()?;
            db.waiting_turns()?
                .into_iter()
                .map(|w| {
                    let own =
                        !w.approval && !w.load && w.answer.is_none() && w.paced_since_ms.is_none();
                    let lapse = own.then(|| lapses.get(&w.turn).copied()).flatten();
                    // A steer sent while the daemon was down wakes the wait.
                    let steered = match own {
                        true => db.steered_park(&w.bot)?.filter(|(turn, _)| *turn == w.turn),
                        false => None,
                    };
                    Ok((w, lapse, steered))
                })
                .collect::<Result<Vec<_>>>()
        })
        .await?;
    for (waiting, lapse, steered) in parked {
        if waiting.paced_since_ms.is_some() {
            // One held on a cause is tried again at once (see `retry_held`).
            let at = match waiting.blocked {
                Some(_) => 0,
                None => waiting.deadline_ms.unwrap_or(0),
            };
            wakes.set(at, waiting.bot, waiting.turn);
            continue;
        }
        // A verdict park wakes on an answer, which may have committed
        // before the restart, or when a gate lapses: check now as an answer
        // would, and keep the lapse unless it has already passed.
        // A load park wakes too: nothing of the daemon's runs yet.
        if waiting.approval || waiting.load || waiting.answer.is_some() {
            if let Some(at) = waiting.deadline_ms.filter(|&at| at > now_ms()) {
                wakes.set(at, waiting.bot.clone(), waiting.turn);
            }
            handles.wake(waiting.bot, waiting.turn);
            continue;
        }
        // A gated call later in the round ends the turn when it lapses.
        if let Some(at) = lapse {
            wakes.set(at, waiting.bot.clone(), waiting.turn);
        }
        handles
            .attach(
                &store,
                Waiter::Turn(waiting.turn),
                &waiting.handles,
                waiting.deadline_ms,
                waiting.any,
                Completion::Resume {
                    bot: waiting.bot.clone(),
                    turn: waiting.turn,
                },
            )
            .await;
        if let Some((turn, steer)) = steered {
            steer_wakes.insert(turn, (steer, true));
            handles.steer(waiting.bot, waiting.turn);
        }
    }
    // Companions start once the daemon listens, as they were last kept.
    for (name, spec) in store.op("companions", |db| db.companions()).await? {
        companions.keep(&name, companions::stored(&name, &spec)?);
    }
    let slow = store.counters();
    let mut service = Service {
        store,
        stepping: HashMap::new(),
        called: Default::default(),
        writing: Writing::default(),
        claims: writes::Ordered::default(),
        lent: HashMap::new(),
        step_checks: JoinSet::new(),
        steps: Default::default(),
        companions,
        identity,
        transport,
        providers: Arc::new(providers),
        fallbacks: config.fallbacks.clone(),
        reload,
        registry,
        hub,
        handles,
        background_failures: failure_sender,
        limits,
        sessions: sessions.len(),
        limit_active: limits.active,
        active: Actives::default(),
        next_task: 0,
        jobs: JoinSet::new(),
        aheads: Default::default(),
        tails: Default::default(),
        replays: JoinSet::new(),
        retention: JoinSet::new(),
        switching: Switching::default(),
        lane,
        // Queued turns that survived a restart start as capacity allows.
        ready_hint: true,
        tokens: Arc::default(),
        turn_timings,
        loop_stall: Arc::default(),
        ready_lag: Default::default(),
        commands: Commands::noting(slow.clone()),
        chores: Commands::noting(slow),
        wakes,
        steer_wakes,
        pool_woken: Default::default(),
        draining: Arc::default(),
        paused,
        notices: Vec::new(),
        admissions: std::collections::VecDeque::with_capacity(ADMISSION_WINDOW),
        reserved: 0,
        storage_backoff: Duration::ZERO,
        ready_retry_at: None,
        kept: std::collections::HashSet::new(),
        unpublished: std::collections::VecDeque::new(),
        expiry: None,
        lapses: None,
        holds: None,
        sign_ins: Default::default(),
        retried: 0,
    };
    // The stdio owner's session is open from the start, as a socket's is
    // once it connects.
    if let Some(stdout) = sessions.get(&0) {
        service.commands.open(0, stdout);
    }
    // A `configure` kept for a turn that ended while no daemon ran is
    // taken now; one whose turn still waits stays kept for its end.
    service.kept = service
        .store
        .read("configures_kept", |db| db.configures_kept())
        .await?
        .into_iter()
        .collect();
    for bot in service.kept.clone() {
        kept_for_start(service.take_configure(&bot).await)?;
    }
    // Forks whose time ran out while no daemon ran are deleted at once.
    service.plan_expiry(Duration::ZERO).await?;
    // So are attached messages that waited out a stop delivered.
    service.plan_lapses().await?;
    // Calls a message lifted wait on: each one's time goes on the
    // schedule, and one decided while no daemon ran goes on now.
    let lifted = service
        .store
        .read("lifted_waiting", |db| db.lifted_waiting())
        .await?;
    service.check_lifted(lifted);
    // Detached commands an earlier daemon started run on: each is watched
    // again, and stopped by its handle, or its end is recorded now.
    let detached = service
        .store
        .read("detached_running", |db| db.detached_running())
        .await?;
    turn::Lifts {
        store: service.store.clone(),
        registry: service.registry.clone(),
        handles: service.handles.clone(),
        failures: service.background_failures.clone(),
    }
    .adopt(detached)
    .await;
    // A start may follow the fix of what held turns (a key, a provider,
    // the config): every held turn is tried again at once.
    service.retry_held(None).await?;
    service.holds_due().await?;
    if let Some(path) = config.models.clone() {
        let refreshing = tokio::spawn(refresh_models(service.providers.clone(), path));
        if let Some(reload) = service.reload.as_mut() {
            reload.refreshing = Some(refreshing.abort_handle());
        }
    }
    // The providers' config file, watched by the kernel: nothing runs
    // until it changes.
    let mut provider_changes = match service.reload.as_ref() {
        Some(reload) => agent_client::watch::file(&reload.config).await,
        None => None,
    };
    let (reloaded_sender, mut reloaded) = mpsc::unbounded_channel();
    // An edit made while the daemon started, before the watch, is read
    // once now; a file that names the set already bound binds nothing.
    if provider_changes.is_some()
        && let Some(reload) = service.reload.as_mut()
    {
        reload.start(
            service.providers.clone(),
            service.store.clone(),
            reloaded_sender.clone(),
        );
    }
    let idle_exit = config
        .idle_exit
        .filter(|_| config.socket.is_some())
        .map(Duration::from_secs);
    let mut last_activity = std::time::Instant::now();
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    // A shutdown's grace deadline: running turns may finish until then. The
    // placeholder only fills the disabled select arm, never polled.
    let mut drain_until: Option<tokio::time::Instant> = None;
    let undrained = tokio::time::Instant::now();
    // A fatal error still ends through the cleanup below, so queued
    // admissions are answered and their turns end like any other, unless
    // the stdio owner's output is what failed.
    let loop_stall = service.loop_stall.clone();
    let served = Box::pin(async {
        // When places a pool kept for woken turns lapse, oldest first.
        let mut ramp_lapses = std::collections::BTreeMap::<
            tokio::time::Instant,
            Vec<std::sync::Weak<agent_runtime::provider::pace::Pace>>,
        >::new();
        // Packing (see `Database::to_pack`): a pass when the first idle bot
        // is due, asked of the worker as the daemon starts (a reader does
        // nothing until there is work), then when the next is; one batch
        // at a time, its work on the store's threads. Idle bots are packed
        // only while no turn runs, so packing never slows a conversation
        // (Codex's worker); a bot that works again is unpacked at once.
        let due_at = |due: i64| {
            let now = handles::now_ms() as i64;
            tokio::time::Instant::now()
                + std::time::Duration::from_millis((due - now).max(0) as u64)
        };
        let now = handles::now_ms() as i64;
        let mut pack_due = Some(due_at(
            service
                .store
                .op("pack_due", move |db| db.pack_due(now))
                .await?,
        ));
        let mut packing =
            tokio::task::JoinSet::<(bool, Result<std::result::Result<i64, i64>>)>::new();
        // Where the pass goes on from, and whether packing waits for no
        // turn to run.
        let (mut pack_from, mut pack_on_quiet) = (0, false);
        loop {
            if service.draining()
                && service.active.is_empty()
                && service.claims.is_empty()
                && landing.is_empty()
            {
                break;
            }
            if pack_on_quiet && service.active.is_empty() {
                pack_on_quiet = false;
                pack_due = Some(tokio::time::Instant::now());
            }
            // Computed before the select so its arms borrow the service freely.
            let (wake_due, wake_delay) = (service.wakes.next().is_some(), service.wake_delay());
            let ready_retry = service.ready_retry_at;
            let expiry = service.expiry;
            let lapses = service.lapses;
            let holds = service.holds;
            let ramp_lapse = ramp_lapses.keys().next().copied();
            let step_retry = service.steps.retry_at;
            // The oldest work set aside for claims goes once none it would
            // see is on its way; until the last is taken, no claim is made.
            let landed = landing
                .front()
                .is_some_and(|entry| !service.claim_pending(entry.bots().as_deref()));
            let claiming = landing.is_empty();
            tokio::select! {
                _ = stdout_closed.wait_for(|closed| *closed), if stdio_owner => return fail("output_closed"),
                Some(error) = failures.recv() => return Err(error),
                _ = service.replays.join_next(), if !service.replays.is_empty() => {}
                Some(()) = async { provider_changes.as_mut()?.recv().await } => {
                    if let Some(reload) = service.reload.as_mut() {
                        reload.start(service.providers.clone(), service.store.clone(), reloaded_sender.clone());
                    }
                }
                Some(built) = reloaded.recv() => {
                    let chore = std::time::Instant::now();
                    // In-flight client configures validate against the current
                    // provider map; let them commit before reload::unused checks
                    // stored bots and swaps `service.providers`.
                    while let Some((asker, bot, done)) = service.writing.configuring.next().await {
                        let session = asker.session;
                        answer_configured(&mut service, &mut sessions, stdio_owner, asker, bot, done).await?;
                        inbound.unpark(session);
                    }
                    if let Some(bindings) = service.reloaded(built, &reloaded_sender, config.models.clone()).await? {
                        ready["providers"] = Value::Object(bindings);
                        ready["fallbacks"] = service.fallbacks.json();
                    }
                    service.chores.count("reload", chore);
                }
                _ = service.retention.join_next(), if !service.retention.is_empty() => {}
                _ = tokio::time::sleep_until(pack_due.unwrap_or_else(tokio::time::Instant::now)), if pack_due.is_some() && packing.is_empty() && !service.draining() => {
                    pack_due = None;
                    let (store, quiet) = (service.store.clone(), service.active.is_empty());
                    packing.spawn(async move { (quiet, pack(store, pack_from, quiet).await) });
                }
                // A bot with packed items worked again: a pass unpacks them.
                _ = service.store.woken(), if packing.is_empty() && !service.draining() => {
                    pack_due = Some(tokio::time::Instant::now());
                }
                // A pass that failed, counted in the store's stats, is
                // tried again when a turn ending now would be due. One that
                // found bots to pack while turns ran waits for none to run.
                Some(packed) = packing.join_next(), if !packing.is_empty() => {
                    let now = handles::now_ms() as i64;
                    let due = match packed {
                        Ok((_, Ok(Ok(bot)))) => {
                            pack_from = bot;
                            now
                        }
                        Ok((quiet, Ok(Err(due)))) => {
                            pack_from = 0;
                            pack_on_quiet = !quiet && due <= now;
                            due
                        }
                        _ => {
                            pack_from = 0;
                            now + agent_runtime::store::PACK_IDLE_MS
                        }
                    };
                    pack_due = (!pack_on_quiet).then(|| due_at(due));
                }
                Some(done) = service.switching.finished.recv() => {
                    let chore = std::time::Instant::now();
                    service.switched(done).await?;
                    service.chores.count("switched", chore);
                }
                // A paused daemon makes no calls: dropped, it comes to
                // nothing, and the bot's next turn summarizes.
                Some(tail) = service.tails.started.recv() => {
                    if service.paused.is_none() {
                        service.tails.running.spawn(tail);
                    }
                }
                _ = service.tails.running.join_next(), if !service.tails.running.is_empty() => {}
                joined = service.jobs.join_next(), if !service.jobs.is_empty() => {
                    let (bot, turn, task, exit) = joined.unwrap().map_err(|_| Error::new("turn_task_failed"))?;
                    service.claims_landed().await?;
                    let chore = std::time::Instant::now();
                    service.complete(bot, turn, task, exit).await?;
                    service.chores.count("reap", chore);
                }
                _ = terminate.recv() => break,
                _ = interrupt.recv() => break,
                _ = tokio::time::sleep_until(drain_until.unwrap_or(undrained)), if drain_until.is_some() => break,
                // Due from the last client's activity, so what a companion
                // sends, which wakes this loop, never puts it off.
                _ = tokio::time::sleep_until(idle_due(last_activity, idle_exit)), if idle_exit.is_some() => {
                    // Idle means no client but companions, no live turn, and no
                    // running command. Parked turns are durable and resume on
                    // the next start.
                    let running = service.store.op("running_processes", |db| db.running_processes()).await?;
                    let clients = sessions.keys().any(|id| !companion_sessions.contains(id));
                    if !clients && service.active.is_empty() && service.claims.is_empty() && landing.is_empty() && service.admissions.is_empty() && running == 0 && service.tails.running.is_empty() {
                        if last_activity.elapsed() >= idle_exit.unwrap() { break; }
                    } else {
                        last_activity = std::time::Instant::now();
                    }
                }
                Some(woken) = pool_wakes.recv() => match woken {
                    agent_runtime::provider::pace::Woken::Turn(bot, turn) => {
                        if waits_for_claims(&service, &landing, Some(&[&bot])) {
                            landing.push_back(Landing::PoolWake(bot, turn));
                        } else {
                            service.pool_wake(bot, turn);
                        }
                    }
                    agent_runtime::provider::pace::Woken::Lapse(at, pace) => ramp_lapses.entry(at).or_default().push(pace),
                },
                _ = tokio::time::sleep_until(ramp_lapse.unwrap_or_else(tokio::time::Instant::now)), if ramp_lapse.is_some() => {
                    if let Some((_, pools)) = ramp_lapses.pop_first() {
                        pools.iter().filter_map(std::sync::Weak::upgrade).for_each(|pace| pace.lapse());
                    }
                }
                // A parked turn goes on: its claim goes to the store, and the
                // turn starts once it lands.
                Some((bot, turn, cause)) = resumes.recv(), if claiming && service.has_capacity() => {
                    if cause == WakeFor::Steer {
                        let Some((_, queued)) = service.steer_wakes.get_mut(&turn) else { continue };
                        *queued = false;
                    }
                    service.claim(bot, turn, cause);
                }
                Some(((bot, turn, cause), done)) = service.claims.next(), if !service.claims.is_empty() => {
                    let chore = std::time::Instant::now();
                    service.claimed(bot, turn, cause, done)?;
                    service.chores.count("claimed", chore);
                }
                // One queued turn per iteration, so requests interleave with a
                // long backlog; resumes hold no slot and are not starved because
                // the branch choice is fair.
                _ = std::future::ready(()), if service.ready_hint && ready_retry.is_none() && service.has_capacity() => {
                    let chore = std::time::Instant::now();
                    service.dispatch_ready().await?;
                    service.chores.count("start_ready", chore);
                }
                // A bot at rest told that its background command ended.
                () = service.handles.readied() => {
                    service.ready_hint = true;
                }
                _ = tokio::time::sleep_until(ready_retry.unwrap_or_else(tokio::time::Instant::now)), if ready_retry.is_some() => {
                    service.ready_retry_at = None;
                }
                // Idle bots whose time ran out are deleted, here and not on a
                // client's request, so a client that stopped leaves none.
                _ = tokio::time::sleep_until(expiry.unwrap_or_else(tokio::time::Instant::now)), if expiry.is_some() && !service.draining() => {
                    if waits_for_claims(&service, &landing, None) {
                        service.expiry = None;
                        if !landing.iter().any(|entry| matches!(entry, Landing::Expire)) { landing.push_back(Landing::Expire); }
                    } else {
                        service.expire_now().await?;
                    }
                }
                // Attached messages that waited as long as they may go as
                // steers. A drain leaves them for the next daemon.
                _ = tokio::time::sleep_until(lapses.unwrap_or_else(tokio::time::Instant::now)), if lapses.is_some() && !service.draining() => {
                    if waits_for_claims(&service, &landing, None) {
                        service.lapses = None;
                        if !landing.iter().any(|entry| matches!(entry, Landing::Lapse)) { landing.push_back(Landing::Lapse); }
                    } else {
                        service.lapse_now().await?;
                    }
                }
                // Turns held in line on a cause are tried again.
                _ = tokio::time::sleep_until(holds.unwrap_or_else(tokio::time::Instant::now)), if holds.is_some() && !service.draining() => {
                    if waits_for_claims(&service, &landing, None) {
                        service.holds = None;
                        if !landing.iter().any(|entry| matches!(entry, Landing::Holds)) { landing.push_back(Landing::Holds); }
                    } else {
                        service.holds_now().await?;
                    }
                }
                // Turns held on an AWS sign-in go again once it is back.
                () = service.sign_ins.back(&service.store, &service.providers), if !service.draining() => {
                    service.signed_in().await?;
                }
                // A parked turn's time comes due (a pool reopens, a gate lapses,
                // a lost wake-up is retried): resume it like any parked turn,
                // capacity permitting; a stale entry (deleted, or its name
                // reused) is dropped.
                _ = tokio::time::sleep(wake_delay), if wake_due && claiming && service.has_capacity() => {
                    if let Some((bot, turn, cause)) = service.wakes.pop() {
                        service.claim(bot, turn, cause);
                    }
                }
                // A wait's deadline, or a step answered, ended or lapsing:
                // the one schedule that waiting requests keep.
                () = service.handles.due() => {
                    let due = service.handles.take_due(handles::now_ms());
                    service.check_steps(due, false);
                    let lifted = service.handles.take_lifted();
                    service.check_lifted(lifted);
                    for serial in service.handles.take_commands_due() {
                        service.look_at_command_call(serial);
                    }
                    service.calls_ended();
                    service.steps_polled();
                }
                Some(done) = service.steps.jobs.join_next(), if !service.steps.jobs.is_empty() => {
                    let (key, serial, done) = done.map_err(|_| Error::new("step_task_failed"))?;
                    service.step_done(key, serial, done);
                }
                Some(sent) = service.steps.sending.join_next(), if !service.steps.sending.is_empty() => {
                    service.step_sent(sent.unwrap_or(0));
                }
                _ = tokio::time::sleep_until(step_retry.unwrap_or_else(tokio::time::Instant::now)), if step_retry.is_some() => {
                    service.steps.retry_at = None;
                    service.pump_steps();
                }
                Some(checked) = service.step_checks.join_next(), if !service.step_checks.is_empty() => {
                    service.steps_checked(checked.map_err(|_| Error::new("step_check_failed"))?);
                }
                // Queued admissions are answered as their commits land, in order.
                _ = arrived(&mut service.admissions), if !service.admissions.is_empty() => {
                    // The claims queued before its commit have landed too.
                    service.claims_landed().await?;
                    let chore = std::time::Instant::now();
                    let (session, output, id, result) = service.settled();
                    reply(&mut service, &mut sessions, stdio_owner, session, &output, id, result).await?;
                    // The requests waiting for it that wait no more are
                    // taken again, in the order they came. One that keeps
                    // its place among all sessions' requests stays behind
                    // another such that still waits.
                    let mut held = false;
                    for waiting in std::mem::take(&mut settling) {
                        let waits = (held && waiting.ordered)
                            || service.must_settle(waiting.request.as_ref().ok().map(|r| &r.command), waiting.session, &waiting.output, waiting.bound);
                        held |= waits && waiting.ordered;
                        if waits { settling.push_back(waiting) } else { again.push_back(waiting) }
                    }
                    service.chores.count("admission", chore);
                }
                // A command that made a call left its call's foreground:
                // what it still waits on ends, and it is told why.
                Some((turn, call)) = left_foreground.recv() => {
                    let ended = service.called.left(turn, &call);
                    service.end_command_calls(ended, CommandEnd::Left);
                }
                // What a look at a command's call's time found.
                Some((key, left)) = service.called.looked() => service.command_call_looked(key, left),
                // A client's write landed: answer it, and take its session's
                // next request.
                Some((session, write, done)) = service.writing.lane.next(), if !service.writing.lane.is_empty() => {
                    let chore = std::time::Instant::now();
                    answer_write(&mut service, &mut sessions, stdio_owner, session, write, done).await?;
                    inbound.unpark(session);
                    service.chores.count("write", chore);
                }
                // A client's `configure` landed: apply its live updates and
                // take its session's next request.
                Some((asker, bot, done)) = service.writing.configuring.next(), if !service.writing.configuring.is_empty() => {
                    let chore = std::time::Instant::now();
                    let session = asker.session;
                    answer_configured(&mut service, &mut sessions, stdio_owner, asker, bot, done).await?;
                    inbound.unpark(session);
                    service.chores.count("write", chore);
                }
                // A read answered: its session's next request may be taken.
                Some((asker, sent)) = service.lane.next(), if !service.lane.is_empty() => {
                    if !sent {
                        unanswered(&mut service, &mut sessions, stdio_owner, asker.session)?;
                    }
                    inbound.unpark(asker.session);
                }
                // What came in, or a request whose admissions were answered:
                // those go first, in the order they came.
                taken = async {
                    if landed {
                        return Taken::Landed;
                    }
                    match again.pop_front() {
                        Some(waited) => Taken::Again(waited),
                        None => Taken::Inbound(inbound.recv().await),
                    }
                } => {
                    let (waited, retaken, set_aside) = match taken {
                        // The claims it waited for have landed: it goes on
                        // as it would have when it came.
                        Taken::Landed => {
                            service.claims_landed().await?;
                            match landing.pop_front().expect("landed work is set aside") {
                                Landing::Request(waited, retaken) => (*waited, retaken, true),
                                // A drain leaves the timers for the next daemon.
                                Landing::Expire => {
                                    if !service.draining() { service.expire_now().await?; }
                                    continue;
                                }
                                Landing::Lapse => {
                                    if !service.draining() { service.lapse_now().await?; }
                                    continue;
                                }
                                Landing::Holds => {
                                    if !service.draining() { service.holds_now().await?; }
                                    continue;
                                }
                                Landing::PoolWake(bot, turn) => {
                                    service.pool_wake(bot, turn);
                                    continue;
                                }
                            }
                        }
                        Taken::Again(waited) => {
                            service.claims_landed().await?;
                            (waited, true, false)
                        }
                        Taken::Inbound(message) => {
                    let Some(message) = message else { break };
                    // What a companion sends is no client's activity.
                    let companion = match &message {
                        Inbound::Open(_, _, _, peer, _) => peer.is_some_and(|pid| service.companions.runs_pid(pid)),
                        Inbound::Request(id, ..) | Inbound::Closed(id) => companion_sessions.contains(id),
                    };
                    if !companion {
                        last_activity = std::time::Instant::now();
                    }
                    match message {
                        Inbound::Open(id, output, caller, _, launch) => {
                            if let Some(launch) = launch { service.called.open(id, launch); }
                            // With the pause as it holds now: one taken or
                            // lifted since start was told only to sessions then.
                            let mut ready = ready.clone();
                            ready["paused"] = json!(service.paused);
                            let _ = output.try_send(ready);
                            if caller.is_some() {
                                output.name_program(AGENT);
                                output.set_priority(agent_runtime::store::Priority::Bots);
                            }
                            service.commands.open(id, &output);
                            sessions.insert(id, output);
                            if let Some(caller) = caller { callers.insert(id, caller); }
                            if companion { companion_sessions.insert(id); }
                            service.sessions = sessions.len();
                            continue;
                        }
                        Inbound::Closed(id) => {
                            sessions.remove(&id);
                            service.commands.close(id);
                            callers.remove(&id);
                            service.lent.remove(&id);
                            companion_sessions.remove(&id);
                            service.sessions = sessions.len();
                            service.hub.close_session(id);
                            service.handles.close_session(id);
                            service.abandon_steps(id);
                            service.steps_session_closed(id);
                            let gone = service.called.close(id);
                            service.end_command_calls(gone, CommandEnd::Gone);
                            if id == 0 && stdio_owner { break; }
                            continue;
                        }
                        // The line's credit goes back as this request is taken
                        // up, or a write's once it lands.
                        Inbound::Request(id, request, credit, read) => {
                            let Some(output) = sessions.get(&id).cloned() else { continue };
                            // Claims already landed start their turns first.
                            service.claims_landed().await?;
                            // A bad id is refused like a malformed line, after the
                            // admissions queued before it.
                            let request = request.and_then(|request| match &request.id {
                                Value::Number(number) if number.is_u64() => Ok(request),
                                Value::String(text) if text.len() <= 128 => Ok(request),
                                _ => fail_with(
                                    "invalid_request_id",
                                    "id is a u64 or a string of at most 128 bytes",
                                ),
                            });
                            // A bot's own socket answers as that bot, held to
                            // what it may do, before its reply is sized.
                            let mut request = request;
                            let refused = match (request.as_mut(), callers.get(&id)) {
                                (Ok(request), Some(&caller)) => service.capped(caller, &mut request.command).await.err(),
                                _ => None,
                            };
                            let bound = request.as_ref().map_or(Bound::default(), |r| service.admission_sends(&r.command, &r.id, id));
                            let ordered = !request.as_ref().is_ok_and(|r| own_admissions_only(&r.command));
                            (Settling { session: id, output, request, refused, bound, credit, read, ordered }, false, false)
                        }
                    }
                        }
                    };
                    // A request that may look at a running turn finds it
                    // running: one a claim on its way would start, or that
                    // looks at the turns of work already set aside, is set
                    // aside too, its session parked, and the loop goes on
                    // with the rest.
                    if !set_aside && waits_for_claims(&service, &landing, turns_seen(&waited.request).as_deref()) {
                        inbound.park(waited.session);
                        landing.push_back(Landing::Request(Box::new(waited), retaken));
                        continue;
                    }
                    // Everything but an admission with room waits for the
                    // admissions already queued, keeping request order: its
                    // session is parked meanwhile, as a read's is, and the
                    // loop goes on with the others. One that keeps its place
                    // among all sessions' requests waits behind any such
                    // already waiting, too.
                    let waits = service.must_settle(waited.request.as_ref().ok().map(|r| &r.command), waited.session, &waited.output, waited.bound)
                        || (!retaken && waited.ordered && settling.iter().chain(&again).any(|w| w.ordered));
                    if waits {
                        inbound.park(waited.session);
                        if retaken {
                            // Those taken again after it wait behind it.
                            while let Some(behind) = again.pop_back() { settling.push_front(behind); }
                            settling.push_front(waited);
                        } else if service.admissions.is_empty() {
                            // Only an answered admission takes up what
                            // settles again: with none queued, one that
                            // keeps its place goes behind those taken again.
                            again.push_back(waited);
                        } else {
                            settling.push_back(waited);
                        }
                        continue;
                    }
                    if retaken || set_aside { inbound.unpark(waited.session); }
                    let Settling { session: id, output, request, refused, bound, credit, read, .. } = waited;
                    // Even with none queued, an admission waits for the events
                    // of those answered before it when they and it would not
                    // fit together: a socket whose queue overflows is closed,
                    // and its admission must not commit first. The stdio
                    // owner's output waits for room instead.
                    if !(id == 0 && stdio_owner)
                        && let Some(cursor) = service.awaits_publication(request.as_ref().ok().map(|r| &r.command), id, &output, bound)
                    {
                        let publishing = std::time::Instant::now();
                        service.hub.published_through(cursor).await;
                        service.chores.count("publication", publishing);
                        if *output.subscribe_closed().borrow() { continue; }
                    }
                    if request.as_ref().is_ok_and(|r| r.command.ends_turns()) && !service.writing.lane.is_empty() {
                        let landing = std::time::Instant::now();
                        while let Some((session, write, done)) = service.writing.lane.next().await {
                            answer_write(&mut service, &mut sessions, stdio_owner, session, write, done).await?;
                            inbound.unpark(session);
                        }
                        service.chores.count("write", landing);
                    }
                    if !service.writing.configuring.is_empty()
                        && request.as_ref().is_ok_and(|r| {
                            r.command.ends_turns()
                                || r.command
                                    .bot()
                                    .is_some_and(|bot| service.writing.configuring.contains(bot))
                        })
                    {
                        let target = request
                            .as_ref()
                            .ok()
                            .filter(|r| !r.command.ends_turns())
                            .and_then(|r| r.command.bot())
                            .map(str::to_owned);
                        let landing = std::time::Instant::now();
                        while let Some((asker, bot, done)) = service.writing.configuring.next().await {
                            let session = asker.session;
                            answer_configured(&mut service, &mut sessions, stdio_owner, asker, bot, done).await?;
                            inbound.unpark(session);
                            if target
                                .as_deref()
                                .is_some_and(|bot| !service.writing.configuring.contains(bot))
                            {
                                break;
                            }
                        }
                        service.chores.count("write", landing);
                    }
                    let (request_id, result, shutdown, serving) = match request {
                        Ok(request) => {
                            let allowed = refused.is_none();
                            let shutdown = match request.command {
                                Command::Shutdown { grace_ms } if allowed => Some(grace_ms),
                                _ => None,
                            };
                            let admission = matches!(request.command, Command::Create { .. } | Command::Submit { .. });
                            let serves = allowed && matches!(request.command, Command::ServeApprovals { .. });
                            let answered = match &request.command {
                                Command::Answer { tag: Some(tag), lease: Some(lease), .. } if allowed => Some((tag.clone(), *lease)),
                                _ => None,
                            };
                            let request_id = request.id.clone();
                            let result = match refused {
                                Some(error) => Err(error),
                                None => {
                                    let (op, held) = (request.command.op(), std::time::Instant::now());
                                    let result = service.dispatch_request(request, id, &output, bound).await;
                                    service.commands.request(op, id, &output, read, held);
                                    result
                                }
                            };
                            // A session given a read or a write waits for it before its next request.
                            for session in service.lane.parked() { inbound.park(session); }
                            let mut credit = Some(credit);
                            for session in service.writing.lane.parked() {
                                inbound.park(session);
                                if let Some(credit) = credit.take() { service.writing.credits.insert(session, credit); }
                            }
                            for session in service.writing.configuring.parked() {
                                inbound.park(session);
                                if let Some(credit) = credit.take() { service.writing.credits.insert(session, credit); }
                            }
                            if result.as_ref().is_err_and(|e| e.code == "deferred") { continue; }
                            // A refused admission still answers after those queued before it.
                            if admission && !service.admissions.is_empty() {
                                service.admissions.push_back(Admission { session: id, output, id: request_id, bound, pending: Pending::Settled(result) });
                                continue;
                            }
                            let serving = result.as_ref().ok().filter(|_| serves).and_then(|page| {
                                Some((page["tag"].as_str()?.to_owned(), page["lease"].as_u64()?))
                            }).or(answered);
                            (request_id, result, shutdown, serving)
                        }
                        // A request that did not parse is answered under its id when it had one.
                        Err(mut error) => {
                            let id = error.facts.as_mut().and_then(|facts| facts.remove("id"));
                            (id.unwrap_or(Value::Null), Err(error), None, None)
                        }
                    };
                    let shutdown = shutdown.filter(|_| result.is_ok());
                    reply(&mut service, &mut sessions, stdio_owner, id, &output, request_id, result).await?;
                    // What every session hears of it, such as a pause. One
                    // too far behind to hear it is closed, as a lagging
                    // follower is, and hears it in its next greeting.
                    for notice in std::mem::take(&mut service.notices) {
                        let mut notice = hub::Encoding::of(&notice);
                        for (session, output) in &sessions {
                            if notice.frame().and_then(|frame| output.try_send_frame(frame)).is_err() {
                                service.hub.close_session(*session);
                                output.close();
                            }
                        }
                    }
                    // Start serving, or release an answer's hold, after its reply.
                    if let Some((tag, lease)) = serving {
                        service.hub.start(&tag, id, lease);
                    }
                    if let Some(grace_ms) = shutdown {
                        // A later shutdown can only bring the deadline closer.
                        let until = tokio::time::Instant::now() + Duration::from_millis(grace_ms);
                        drain_until = Some(drain_until.map_or(until, |current| current.min(until)));
                        service.draining.store(true, std::sync::atomic::Ordering::Relaxed);
                        service.stop_steps("the daemon is stopping", false);
                        if grace_ms == 0 || service.active.is_empty() {
                            // The socket writer is a task on this runtime. Give
                            // it time to acknowledge shutdown before exiting.
                            let _ = tokio::time::timeout(Duration::from_secs(5), output.drain()).await;
                            break;
                        }
                    }
                }
            }
        }
        Ok(())
    });
    let served: Result<()> = poll_stall(loop_stall, served).await;
    // Companions go with the daemon.
    service.companions.stop().await;
    // The stdio owner's output is gone: no one is left to answer, and a
    // blocked stdout write cannot be cancelled. The next start ends the rest.
    if stdio_owner
        && served
            .as_ref()
            .is_err_and(|error| error.code == "output_closed")
    {
        return served;
    }
    // Committed pieces survive cancellation. Deletion resumes at next open;
    // explicit pruning can be reissued. Await drops before joining stdout.
    service.retention.abort_all();
    while service.retention.join_next().await.is_some() {}
    // Claims on their way land first, as when each was awaited in turn:
    // their turns are stopped below like any other.
    let landed = service.land_claims().await;
    let served = served.and(landed);
    // Work still set aside goes unanswered, as the daemon stops: its
    // outputs go with it, or joining stdout below would wait on them.
    drop(landing);
    answer_queued(&mut service, &mut sessions, stdio_owner).await;
    // Stopping, however it was asked: a write landing now starts nothing.
    (service.draining).store(true, std::sync::atomic::Ordering::Relaxed);
    answer_written(&mut service, &mut sessions, stdio_owner).await;
    answer_observed(&mut service, &mut sessions, stdio_owner).await;
    // Release every slot as it is cancelled: a turn interrupted earlier keeps
    // its first cause, and its dropped sender still stops a finish retry.
    // A planned stop parks each running turn for the next start. A fatal
    // error leaves them as a crash would, with nothing more written: the
    // next start continues each, counted against its restart limit
    // (`continue_cut_off`), so a daemon that keeps failing under a turn
    // ends it rather than bringing it back forever.
    let planned = served.is_ok();
    for active in service.active.drain() {
        if planned {
            active.cancel(turn::SHUTDOWN);
        }
    }
    if !planned {
        service.jobs.abort_all();
    }
    // A completion that could not commit leaves its turn for the next start
    // to continue; the rest still drain, and the exit reports it.
    let mut failed = None;
    while let Some(result) = service.jobs.join_next().await {
        if result
            .as_ref()
            .is_err_and(tokio::task::JoinError::is_cancelled)
            && !planned
        {
            continue;
        }
        let completed = match result.map_err(|_| Error::new("turn_task_failed")) {
            Ok((bot, turn, task, exit)) => service.complete(bot, turn, task, exit).await,
            Err(error) => Err(error),
        };
        if let Err(error) = completed {
            failed.get_or_insert(error);
        }
    }
    service.replays.abort_all();
    while service.replays.join_next().await.is_some() {}
    service.tails.running.abort_all();
    while service.tails.running.join_next().await.is_some() {}
    // Terminals and background commands end with the daemon, and record
    // how on their handles, so no result task keeps the store open below.
    // Stopping is said first: a terminal starting now either sees it and
    // ends, or was registered before and ends here.
    service.registry.end_background();
    service.registry.end_terminals();
    // Daemon steps still running end now that stopping is said, but for a
    // change to files already begun, which finishes; each end is recorded.
    service.steps_stopping().await;
    // Each background command the stop ended has its end, with what it
    // wrote, recorded before the store closes: a row left running would
    // read as lost at the next start.
    service.registry.recorded(BACKGROUND_RECORDED).await;
    // Every completion is committed. Allow publication to drain before
    // releasing waiters. Background result tasks may still own Store clones,
    // keeping the stream open even after the service is dropped.
    let handles = service.handles.clone();
    let firehose_hub = service.hub.clone();
    drop(service);
    // Every host heard is kept, and the task holding the store ends.
    reached_open
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    let _ = reached_keeper.await;
    if tokio::time::timeout(Duration::from_secs(5), &mut publisher)
        .await
        .is_err()
    {
        // A timed-out JoinHandle would detach its task and retain stdout.
        // Await cancellation before the blocking writer join below: this
        // current-thread runtime cannot finish dropping the task during it.
        publisher.abort();
        let _ = publisher.await;
    }
    drop(firehose_hub);
    // After a planned stop a wait still open gets its answer, the turns it
    // waits on shown as they stand: parked ones go on only at the next start.
    if planned {
        handles.expire_requests();
    }
    let mut reads = handles.shutdown();
    // Socket writers need runtime time to flush terminal events and wait
    // results. Drain concurrently under one deadline, so slow clients cannot
    // multiply shutdown latency. Stdout also drains through its worker below.
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        while reads.join_next().await.is_some() {}
        futures_util::future::join_all(sessions.values().map(Output::drain)).await;
    })
    .await;
    // A wait answer still reading holds its session's output; end it here,
    // while the runtime can still drop it, or joining stdout below would wait
    // on it forever.
    reads.shutdown().await;
    drop(sessions);
    // The stdio firehose's senders went with the service and the publisher;
    // the output worker can now drain and exit, including shutdown without EOF.
    let written = stdout_writer
        .join()
        .map_err(|_| Error::new("output_worker_failed"))
        .flatten();
    drop(socket_owner);
    // The first failure is the cause: a closed stdout also fails its writer.
    served.and(written).and(failed.map_or(Ok(()), Err))
}

/// `error`, a store another daemon holds, naming that daemon when it
/// greets on `socket`: older or newer than this one, by protocol, and its
/// pid, so whoever started this one can tell an upgrade's leftover from a
/// start that raced it.
/// How a sandboxed caller's request is refused when it would give a bot a
/// folder the caller may not write itself, after the folder.
pub const OUTSIDE_WRITABLE: &str = "is outside the folders this sandboxed bot may write";

async fn owned_by(error: Error, socket: Option<&Path>) -> Error {
    use tokio::io::AsyncBufReadExt;
    let elsewhere = || Error::with(&error.code, "another process holds this store");
    let Some(socket) = socket else {
        return elsewhere();
    };
    let greeted = async {
        let stream = tokio::net::UnixStream::connect(socket).await.ok()?;
        let line = tokio::io::BufReader::new(stream)
            .lines()
            .next_line()
            .await
            .ok()??;
        serde_json::from_str::<Value>(&line)
            .ok()
            .filter(|ready| ready["event"] == "ready")
    };
    let Ok(Some(ready)) = tokio::time::timeout(Duration::from_secs(1), greeted).await else {
        return elsewhere();
    };
    let (protocol, pid) = (&ready["protocol"], &ready["pid"]);
    let which = match protocol.as_u64().map(|p| p.cmp(&agent_client::PROTOCOL)) {
        Some(std::cmp::Ordering::Less) => "an older daemon",
        Some(std::cmp::Ordering::Greater) => "a newer daemon",
        _ => "a daemon",
    };
    Error::with(
        &error.code,
        format!("{which} (protocol {protocol}, pid {pid}) holds this store"),
    )
    .facts(json!({"owner": {"protocol": protocol, "pid": pid}}))
}

// Runs on the storage worker using the bot already read for admission. No
// extra query or channel round trip; defaults do not allocate a model string.
fn validate_provider(
    providers: &HashMap<String, Provider>,
    bot: &Bot,
    model: Option<&str>,
) -> Result<()> {
    let name = match model {
        Some(model) => split_model(model)?.0,
        None => &bot.provider,
    };
    let provider = providers
        .get(name)
        .ok_or_else(|| Error::with("provider_unavailable", name))?;
    if provider.family() != bot.family()? {
        return fail_with(
            "provider_family_mismatch",
            model
                .map(str::to_owned)
                .unwrap_or_else(|| format!("{}/{}", bot.provider, bot.model)),
        );
    }
    Ok(())
}

/// The async runtime that runs the service loop and every turn: how long
/// its threads were busy rather than parked, how often they parked, and
/// the tasks alive and waiting in its shared queue. Kept by tokio as it
/// runs; reading them costs a few loads.
fn runtime_stats() -> Value {
    let metrics = tokio::runtime::Handle::current().metrics();
    let workers = metrics.num_workers();
    let (busy, parks) = (0..workers).fold((Duration::ZERO, 0), |(busy, parks), worker| {
        (
            busy + metrics.worker_total_busy_duration(worker),
            parks + metrics.worker_park_count(worker),
        )
    });
    json!({
        "workers": workers,
        "busy_ms": busy.as_millis() as u64,
        "parks": parks,
        "alive_tasks": metrics.num_alive_tasks(),
        "queued_tasks": metrics.global_queue_depth(),
    })
}

/// Lock-free wake timestamp for [`PollStall`]: stamps the first wake while the
/// `Service` loop is parked so the next poll measures exact wake-to-poll
/// scheduling lag without extra tasks or timers.
struct WakeClock {
    origin: std::time::Instant,
    /// `0` = parked/armed; `1..WAKE_DURING_POLL` = woken at nanosecond offset;
    /// `WAKE_POLLING` = currently polling; `WAKE_DURING_POLL` = woken mid-poll.
    state: std::sync::atomic::AtomicU64,
    inner: futures_util::task::AtomicWaker,
}
const WAKE_POLLING: u64 = u64::MAX;
const WAKE_DURING_POLL: u64 = u64::MAX - 1;
impl WakeClock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            origin: std::time::Instant::now(),
            state: std::sync::atomic::AtomicU64::new(0),
            inner: futures_util::task::AtomicWaker::new(),
        })
    }
    #[inline]
    fn now_ns(&self) -> u64 {
        (self
            .origin
            .elapsed()
            .as_nanos()
            .min((WAKE_DURING_POLL - 1) as u128) as u64)
            + 1
    }
}
impl std::task::Wake for WakeClock {
    #[inline]
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    #[inline]
    fn wake_by_ref(self: &Arc<Self>) {
        use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed};
        match self.state.load(Acquire) {
            0 => {
                let _ = self
                    .state
                    .compare_exchange(0, self.now_ns(), AcqRel, Relaxed);
            }
            WAKE_POLLING => {
                let _ =
                    self.state
                        .compare_exchange(WAKE_POLLING, WAKE_DURING_POLL, AcqRel, Relaxed);
            }
            _ => {}
        }
        self.inner.wake();
    }
}
struct PollStall<F> {
    clock: Arc<WakeClock>,
    waker: std::task::Waker,
    hist: Arc<agent_runtime::store::Histogram>,
    inner: F,
}
impl<F: Future + Unpin> Future for PollStall<F> {
    type Output = F::Output;
    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        use std::sync::atomic::Ordering::{AcqRel, Acquire, Release};
        let this = self.get_mut();
        let prev = this.clock.state.swap(WAKE_POLLING, AcqRel);
        if prev != 0 && prev < WAKE_DURING_POLL {
            this.hist
                .record_ns(this.clock.now_ns().saturating_sub(prev));
        }
        this.clock.inner.register(cx.waker());
        let mut sub_cx = std::task::Context::from_waker(&this.waker);
        let out = std::pin::Pin::new(&mut this.inner).poll(&mut sub_cx);
        if out.is_pending() {
            if this
                .clock
                .state
                .compare_exchange(WAKE_POLLING, 0, AcqRel, Acquire)
                .is_err()
            {
                this.clock.state.store(this.clock.now_ns(), Release);
            }
        } else {
            this.clock.state.store(0, Release);
        }
        out
    }
}
fn poll_stall<F: Future + Unpin>(
    hist: Arc<agent_runtime::store::Histogram>,
    inner: F,
) -> PollStall<F> {
    let clock = WakeClock::new();
    let waker = std::task::Waker::from(clock.clone());
    PollStall {
        clock,
        waker,
        hist,
        inner,
    }
}

/// What a turn's task came to once its end, if it ended, committed.
enum Reaped {
    /// It ended; `next_ready` says the end left the bot's next message
    /// ready to start.
    Finished { next_ready: bool },
    /// It parked; `steer` is the newest steer that waits to wake it.
    Parked { steer: Option<i64> },
    Paced {
        at: u64,
        /// The code of the cause that holds it, if one does.
        held: Option<String>,
        steer: Option<i64>,
    },
}

/// The newest steer that waits to wake `turn`, which has just parked. One
/// committed while the turn was parking on `wait` found it still running,
/// so its wake-up comes from this read; one committed after finds it
/// parked. A wait with a gated call after it parks until that lapses. A
/// failed read leaves the steer for the wait's end.
async fn steer_at_park(store: &Store, bot: &str, turn: i64) -> Option<i64> {
    let bot = bot.to_owned();
    let parked = store.read("steered_park", move |db| db.steered_park(&bot));
    let (parked, steer) = parked.await.ok()??;
    (parked == turn).then_some(steer)
}

/// A turn's run, with a panic in it ending that turn alone, failed with
/// `turn_panicked` and the panic's words, rather than the daemon and every
/// turn running in it. The turn's own state unwinds with it, and its finish
/// commits as any failed turn's does.
async fn contained(run: impl Future<Output = turn::Exit>) -> turn::Exit {
    use futures_util::FutureExt;
    match std::panic::AssertUnwindSafe(run).catch_unwind().await {
        Ok(exit) => exit,
        Err(panic) => {
            let said = (panic.downcast_ref::<&str>().copied())
                .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("a panic with no message");
            turn::Exit::Finished(Some(Error::with("turn_panicked", said)))
        }
    }
}

/// How a bot's own tools reach the daemon: each request on a session of
/// its own, answered as that bot, as its own socket answers the `agent` in
/// its shell, held to the same limits and refused the same way.
fn own_requests(
    sender: session::Sender,
    next: std::sync::Arc<std::sync::atomic::AtomicU64>,
) -> agent_runtime::tools::Requests {
    std::sync::Arc::new(move |bot, mut request| {
        let (sender, next) = (sender.clone(), next.clone());
        Box::pin(async move {
            let session = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let (output, mut lines) = Output::in_process();
            request["id"] = json!(1);
            let parsed = serde_json::from_value::<Request>(request)
                .map_err(|error| Error::with("invalid_request", error.to_string()));
            let gone = || Error::new("daemon_draining");
            sender
                .send(session::Inbound::Open(
                    session,
                    output,
                    Some(bot),
                    None,
                    None,
                ))
                .await
                .map_err(|_| gone())?;
            // Closed however the call ends, a turn cancelled while it waits
            // (a pause parks the turn that pulled it) among them: no reader
            // task is there to close it, as one is for a socket.
            let _closing = Closing(Some((sender.clone(), session)));
            async {
                let read = std::time::Instant::now();
                let credit = session::Credit::default();
                (sender
                    .send(session::Inbound::Request(session, parsed, credit, read))
                    .await)
                    .map_err(|_| gone())?;
                // The session's ready line, and any event, come before the
                // answer under its id.
                while let Some(line) = lines.next().await {
                    let mut line: Value = serde_json::from_slice(&line)?;
                    if line["id"] != 1 {
                        continue;
                    }
                    return match Error::reported(&line) {
                        Some(error) => Err(error),
                        None => Ok(line["result"].take()),
                    };
                }
                Err(gone())
            }
            .await
        })
    })
}

/// What a session was lent, held until it closes: a lend fills it beside
/// the run loop, and one that ends after its session closed drops its hold
/// with the last reference.
type Lent = Arc<std::sync::Mutex<Vec<agent_runtime::sandbox::Hold>>>;

/// An in-process session, closed when what made it is dropped.
struct Closing(Option<(session::Sender, u64)>);

impl Drop for Closing {
    fn drop(&mut self) {
        if let Some((sender, session)) = self.0.take() {
            tokio::spawn(async move {
                let _ = sender.send(session::Inbound::Closed(session)).await;
            });
        }
    }
}

impl Service {
    /// Bot `name` as a check of what never changes about it (its id, who
    /// made it) must see it: read beside the writer, and, when not there,
    /// read again behind the writer's queue, so a creation queued ahead of
    /// this request is seen, as the write it guards will see it.
    async fn inspect_ordered(&self, name: &str) -> Result<Bot> {
        let read = name.to_owned();
        match self
            .store
            .read("inspect", move |db| db.inspect(&read))
            .await
        {
            Err(error) if error.code == "bot_not_found" => {
                let name = name.to_owned();
                self.store.op("inspect", move |db| db.inspect(&name)).await
            }
            done => done,
        }
    }
    /// Hold a request that came in on sandboxed bot `caller`'s own socket to
    /// what that bot may do: use and read bots, and make bots that inherit
    /// its sandbox and stay inside the folders it may write. Never answer a
    /// gate or a declared call, change a bot's gates or instructions, stop
    /// the daemon, or remove what isn't its own: any of those would let a
    /// confined command undo its confinement. A bot it makes is its own,
    /// whatever the request names.
    async fn capped(&self, caller: i64, command: &mut Command) -> Result<()> {
        let refuse = |what: &str| -> Result<()> {
            fail_with(
                "not_permitted",
                format!("a sandboxed bot's commands may not {what}"),
            )
        };
        match command {
            Command::Configure { .. } => return refuse("configure a bot"),
            // A set reaches every bot that follows it, whoever made it.
            Command::DeclareSet { .. } => return refuse("declare a tool set"),
            Command::Answer { .. } => return refuse("answer an approval"),
            Command::ServeApprovals { .. } | Command::RenewApprovals { .. } => {
                return refuse("serve approvals");
            }
            Command::ToolResult { .. } => return refuse("answer a declared tool call"),
            Command::TakeCall { .. } => return refuse("take a declared tool call"),
            Command::YieldCall { .. } => return refuse("yield a declared tool call"),
            Command::ApproveStep { .. } => return refuse("put a declared call's step to a gate"),
            Command::RunStep { .. } | Command::RejoinStep { .. } => {
                return refuse("run a declared call's step");
            }
            Command::StepResult { .. } => return refuse("record a declared call's step"),
            Command::CallOutput { .. } => return refuse("write a declared call's output"),
            // The trail is the person's record of what bots did.
            Command::AuditTrim { .. } => return refuse("trim the audit trail"),
            Command::Shutdown { .. } => return refuse("stop the daemon"),
            // Its own is the one it has; another bot's would answer as it.
            Command::Lend { .. } => return refuse("borrow a bot's socket"),
            // Any agent may pull the cord; letting the line go on is the
            // person's, from outside any sandbox.
            Command::Resume { .. } => return refuse("resume a pause"),
            // What held a turn is the person's to fix, outside any sandbox.
            Command::RetryHeld { .. } => return refuse("retry held turns"),
            // A companion runs as the daemon does, outside any sandbox.
            Command::Companions { .. } => return refuse("manage the daemon's companions"),
            // Its socket's name is the daemon's: nothing to hold.
            Command::Hello { .. } => return Ok(()),
            _ => {}
        }
        // A read is held to the identity kept in memory, beside the writer;
        // a change is held to the one its write will meet, read behind the
        // writer's queue, where a submit queued ahead may have moved the
        // caller's own folder.
        let me = if command.observes() || matches!(command, Command::Wait { .. }) {
            self.store.identity(caller).await?
        } else {
            std::sync::Arc::new(agent_runtime::store::Identity::from(
                self.store
                    .op("inspect", move |db| db.inspect_id(caller))
                    .await?,
            ))
        };
        // Any agent may pull the cord, as itself.
        if let Command::Pause { by, .. } = command {
            *by = Some(me.name.clone());
        }
        // A request may name only the caller as the creator of what it makes.
        let claim = |created_by: &mut Option<String>, created_by_id: &mut Option<i64>| {
            if created_by.as_ref().is_some_and(|name| *name != me.name)
                || created_by_id.is_some_and(|id| id != me.bot_id)
            {
                return refuse("make a bot on another bot's behalf");
            }
            *created_by = Some(me.name.clone());
            *created_by_id = Some(me.bot_id);
            Ok(())
        };
        // What it sends reads as the caller's, never a person's or another
        // bot's. Named once, as the request names it, so a retry of the
        // same request is the same request.
        let own = |from: &Option<Author>,
                   origin: &mut Option<String>,
                   person: &Option<String>,
                   as_person: bool| {
            if from.as_ref().is_some_and(|author| author.bot != me.name) {
                return refuse("send a message as another bot");
            }
            if person.is_some() || as_person {
                return refuse("send a message as a person");
            }
            *origin = match from {
                Some(_) => None,
                None => Some(me.name.clone()),
            };
            Ok(())
        };
        // A tool a client answers is one the caller may pass on: one it has,
        // may call, and gives the bots it makes, answered by the same client,
        // gated as a whole unless the caller's is gated by its steps, and
        // passed down no further than the caller's goes. Another could get
        // a client to act for it.
        let callable = |own: &agent_runtime::tools::Declared| {
            own.inherit.passes()
                && me
                    .allowed
                    .as_ref()
                    .is_none_or(|allowed| allowed.contains(&own.name))
        };
        let passes = |tool: &agent_runtime::tools::Declared| {
            tool.answered_by.is_none()
                || me.declared.iter().any(|own| {
                    callable(own)
                        && own.name == tool.name
                        && own.answered_by == tool.answered_by
                        && (own.steps || !tool.steps)
                        && tool.inherit.within(own.inherit.passed())
                })
        };
        // The folders a request would give a bot, each of which the caller
        // must be able to write itself.
        let mut folders: Vec<String> = Vec::new();
        let deleting = matches!(command, Command::Delete { .. });
        match command {
            Command::Create {
                workspace,
                settings,
                created_by,
                created_by_id,
                declare,
                sets,
                select,
                starts_line,
                ..
            } => {
                claim(created_by, created_by_id)?;
                // Where a line starts is the person's, from outside any
                // sandbox, or a confined bot could make a line without end.
                if *starts_line {
                    return refuse("start a line");
                }
                // It follows its creator's sets as they are: naming,
                // dropping or ordering them could bring back a tool a later
                // set replaced, or name a set before it exists.
                if sets.is_some() {
                    return refuse("name the tool sets of a bot it makes");
                }
                self.find_declared(declare).await?;
                if (declare.iter())
                    .flat_map(Declare::tools)
                    .any(|tool| !passes(tool))
                {
                    return refuse("declare a tool a client answers that it can't pass on");
                }
                // Without its own list, a bot takes the tools its creator
                // passes on, a generation fewer: none a client answers that
                // the caller may not call.
                let mut passed: Vec<_> = Vec::new();
                if declare.is_none() {
                    passed = (me.own().iter())
                        .filter(|own| own.inherit.passes())
                        .map(|own| agent_runtime::tools::Declared {
                            inherit: own.inherit.passed(),
                            ..own.clone()
                        })
                        .collect();
                    if passed.iter().any(|tool| !passes(tool)) {
                        passed.retain(|tool| passes(tool));
                        *declare = Some(Declare::Held(ToolList::new(passed.clone())?));
                    }
                }
                // What it will have of its creator's sets and its own list
                // must be what the caller may pass on: a selection given
                // only narrows. Taken as the creator's, it keeps none the
                // caller may not call, as an exact list.
                if !me.choice().sets.is_empty() || select.is_some() {
                    // Its own list as it will have it: its creator's passed
                    // on, a generation fewer, without its own.
                    let own = match declare.as_ref().map(Declare::tools) {
                        Some(tools) => tools.to_vec(),
                        None => passed,
                    };
                    let held = self.store.sets();
                    let mut choice = Choice {
                        sets: (me.choice().sets.iter())
                            .filter(|name| held.get(name).is_none_or(|set| set.inherit))
                            .cloned()
                            .collect(),
                        select: me.choice().select.clone(),
                    };
                    if let Some(given) = select {
                        choice.select = given.clone();
                    }
                    // A choice not resolved before copies and hashes every
                    // tool it takes, up to a set's bytes for each set: done
                    // off the runtime thread, as the store does.
                    let store = self.store.clone();
                    let resolved = tokio::task::spawn_blocking(move || {
                        store.resolve(&choice, &ToolList::new(own)?)
                    })
                    .await
                    .map_err(|_| Error::new("storage_error"))??;
                    if resolved.iter().any(|tool| !passes(tool)) {
                        // An exact list, which names each tool it keeps, is
                        // refused; a selection that only removes keeps, as
                        // a bot made without one does, those the caller
                        // may pass on.
                        if matches!(select, Some(Some(Select::Only(_)))) {
                            return refuse("select a tool a client answers that it can't pass on");
                        }
                        *select = Some(Some(Select::Only(
                            (resolved.iter())
                                .filter(|tool| passes(tool))
                                .map(|tool| tool.name.clone())
                                .collect(),
                        )));
                    }
                }
                folders.extend(workspace.clone());
                folders.extend(settings.writable.iter().cloned());
            }
            Command::Fork {
                source,
                workspace,
                created_by,
                created_by_id,
                allow,
                submit,
                ..
            } => {
                claim(created_by, created_by_id)?;
                if let Some(Command::Submit {
                    from,
                    origin,
                    person,
                    as_person,
                    ..
                }) = submit.as_deref_mut()
                {
                    own(from, origin, person, *as_person)?;
                }
                // A fork that may call nothing touches nothing: an ask.
                if !matches!(allow, Some(Some(tools)) if tools.is_empty()) {
                    // Read behind the writer's queue, never beside it: a
                    // submit queued ahead may move the source's folder,
                    // which the fork inherits.
                    let source = source.clone();
                    let source = match self
                        .store
                        .op("inspect", move |db| db.inspect(&source))
                        .await
                    {
                        Ok(source) => Some(source),
                        // A resent fork whose source is gone since answers
                        // as its duplicate; a new one finds no source.
                        Err(error) if error.code == "bot_not_found" => None,
                        Err(error) => return Err(error),
                    };
                    if let Some(source) = source {
                        // A fork keeps its source's declared tools; those it may
                        // call are the caller's to pass on.
                        let callable = |tool: &&agent_runtime::tools::Declared| match allow {
                            Some(Some(names)) => names.contains(&tool.name),
                            _ => source
                                .allowed
                                .as_ref()
                                .is_none_or(|allowed| allowed.contains(&tool.name)),
                        };
                        if source
                            .declared
                            .iter()
                            .filter(callable)
                            .any(|tool| !passes(tool))
                        {
                            return refuse("fork a bot whose tools a client answers for it");
                        }
                        folders.extend(workspace.clone().or(source.workspace));
                        folders.extend(source.settings.writable);
                    }
                }
            }
            Command::Submit {
                bot,
                workspace,
                from,
                origin,
                person,
                as_person,
                ..
            } => {
                own(from, origin, person, *as_person)?;
                // A turn's folder is the sandboxed bot's to write, and stays
                // its folder: one the caller gives it must be the caller's.
                if let Some(workspace) = workspace {
                    // Behind the writer's queue: a change queued ahead may
                    // sandbox it.
                    let bot = bot.clone();
                    let target = self.store.op("inspect", move |db| db.inspect(&bot)).await?;
                    if target.sandboxed() {
                        folders.push(workspace.clone());
                    }
                }
            }
            // Each bot a selector names is checked as it is closed.
            Command::Close { by, .. } => *by = Some(me.bot_id),
            // Any bot of its tree but the top, as it closes one.
            Command::Interrupt { bot, .. } => {
                let target = self.inspect_ordered(bot).await?;
                if target.bot_id != me.bot_id && target.created_by_id != Some(me.bot_id) {
                    let (by, id) = (me.bot_id, target.bot_id);
                    let reached = (self.store)
                        .op("in_tree_of", move |db| db.in_tree_of(by, id))
                        .await?;
                    if !reached {
                        return fail_with(
                            "not_permitted",
                            format!(
                                "{bot} is outside this bot's tree or at its top, so this bot \
                                 may not interrupt it"
                            ),
                        );
                    }
                }
            }
            Command::Delete { bot, .. }
            | Command::Prune { bot, .. }
            | Command::Compact { bot, .. }
            | Command::StopProcess { bot, .. }
            | Command::ProcessOutput { bot, .. } => {
                match self.inspect_ordered(bot).await {
                    Ok(target)
                        if target.bot_id != me.bot_id
                            && target.created_by_id != Some(me.bot_id) =>
                    {
                        return refuse("change a bot it didn't make");
                    }
                    Ok(_) => {}
                    // A resent delete of a bot already gone answers as a
                    // duplicate; nothing is there to change.
                    Err(error) if deleting && error.code == "bot_not_found" => {}
                    Err(error) => return Err(error),
                }
            }
            _ => {}
        }
        if folders.is_empty() || !me.sandboxed() {
            return Ok(());
        }
        let daemon = agent_runtime::sandbox::Daemon {
            capabilities: None,
            ..self.registry.daemon().clone()
        };
        let outside = tokio::task::spawn_blocking(move || -> Result<Option<String>> {
            let Some(policy) = agent_runtime::sandbox::Policy::new(
                me.settings.sandbox,
                me.workspace.as_deref().map(Path::new),
                &me.settings.writable,
                me.settings.network,
                &daemon,
            )?
            else {
                return Ok(None);
            };
            Ok(folders
                .into_iter()
                .find(|folder| !policy.can_write(Path::new(folder))))
        })
        .await
        .map_err(|_| Error::new("sandbox_unavailable"))??;
        match outside {
            Some(folder) => fail_with("not_permitted", format!("{folder} {OUTSIDE_WRITABLE}")),
            None => Ok(()),
        }
    }
    fn draining(&self) -> bool {
        self.draining.load(std::sync::atomic::Ordering::Relaxed)
    }
    fn has_capacity(&self) -> bool {
        self.held().is_none()
            && (self.limit_active == 0
                || self.active.holding() + self.reserved + self.claims.len() < self.limit_active)
    }

    /// Why no turn may start, if none may: the daemon is shutting down or
    /// paused.
    fn held(&self) -> Option<&'static str> {
        if self.draining() {
            Some("daemon_draining")
        } else if self.paused.is_some() {
            Some(turn::PAUSED)
        } else {
            None
        }
    }

    /// What an admission will send `session`: its reply, and its event once
    /// for each way the session follows the bot.
    fn admission_sends(&self, command: &Command, id: &Value, session: u64) -> Bound {
        let deliveries = match command {
            Command::Create { bot, .. }
            | Command::Submit { bot, .. }
            | Command::Fork {
                bot,
                submit: Some(_),
                ..
            } => self.hub.deliveries(bot, session),
            _ => 0,
        };
        let held = match command {
            Command::Create { .. } => self.store.sets().bytes(),
            _ => 0,
        };
        admission_bound(command, id, deliveries, held)
    }

    /// Whether a request must wait for queued admissions to be answered
    /// before it is handled. Only an admission may join them, and only while
    /// the window has room, its session's output queue can take what it,
    /// the admissions queued for that session, and the events of those
    /// answered but not yet published will send, and its capacity answer is
    /// the one the serial order would give: with no slot left unpromised,
    /// whether one frees up depends on how the queued admissions end.
    fn must_settle(
        &self,
        command: Option<&Command>,
        session: u64,
        output: &Output,
        bound: Bound,
    ) -> bool {
        if self.admissions.is_empty() {
            return false;
        }
        let full = || {
            if self.admissions.len() >= ADMISSION_WINDOW {
                return true;
            }
            let room = output.room();
            let queued = self
                .admissions
                .iter()
                .filter(|admission| admission.session == session)
                .map(|admission| admission.bound.total());
            let answered = self.pending_events(session).map(|events| events.events);
            let promised = queued
                .chain(answered)
                .fold(bound.total(), |sum, sends| sum + sends);
            promised.cost() > room
        };
        match command {
            Some(Command::Create { .. }) => full(),
            Some(Command::Submit { .. }) => {
                full()
                    || (self.held().is_none()
                        && self.limit_active != 0
                        && self.reserved > 0
                        && self.active.holding() + self.reserved + self.claims.len()
                            >= self.limit_active)
            }
            // A read, a wait, or a lend of a bot's sandbox (a read of the
            // bot) waits only for its own session's admissions, to be
            // answered after them. Another session's are
            // not answered yet, so one that misses them misses nothing
            // anyone was told, and one session's admissions never hold
            // another's reads.
            // So does a write that only records what its client says: it
            // is answered once it commits, and another session's admission
            // is no more answered than it.
            Some(command) if own_admissions_only(command) => {
                (self.admissions.iter()).any(|admission| admission.session == session)
            }
            _ => true,
        }
    }

    /// Events answered for `session` that the publisher has not delivered.
    fn pending_events(&self, session: u64) -> impl Iterator<Item = &Unpublished> {
        self.unpublished
            .iter()
            .filter(move |events| events.session == session && !delivered(&self.hub, events))
    }
    /// For an admission that finds the window empty: the newest of its
    /// session's events answered but not yet delivered, when those events
    /// and the admission would not fit the session's queue together.
    fn awaits_publication(
        &self,
        command: Option<&Command>,
        session: u64,
        output: &Output,
        bound: Bound,
    ) -> Option<i64> {
        if !self.admissions.is_empty()
            || !matches!(
                command,
                Some(
                    Command::Create { .. }
                        | Command::Submit { .. }
                        | Command::Fork {
                            submit: Some(_),
                            ..
                        }
                )
            )
        {
            return None;
        }
        let (promised, newest) = self
            .pending_events(session)
            .fold((bound.total(), None), |(sum, _), events| {
                (sum + events.events, Some(events.cursor))
            });
        let newest = newest?;
        (promised.cost() > output.room()).then_some(newest)
    }

    /// Answer the oldest queued admission once its commit is known.
    async fn settle(&mut self) -> (u64, Output, Value, Result<Value>) {
        arrived(&mut self.admissions).await;
        self.settled()
    }
    /// Answer the oldest admission, whose commit `arrived` has seen, applying
    /// what the serial path did after its store call: start the turn, flag a
    /// steer, release the reserved slot. Its events keep their room in the
    /// session's queue until the publisher has delivered them.
    fn settled(&mut self) -> (u64, Output, Value, Result<Value>) {
        let Admission {
            session,
            output,
            id,
            bound,
            pending,
        } = self.admissions.pop_front().expect("an admission is queued");
        let followed = bound.events.packets > 0;
        let (result, cursor, bot) = match pending {
            Pending::Submit {
                bot,
                request_id,
                delivery,
                reserved,
                held,
                answered,
                ..
            } => {
                self.reserved -= usize::from(reserved);
                let (answered, fork) = match answered.expect("the submission was answered") {
                    Ok((identity, started, replaced, fork)) => {
                        (Ok((identity, started, replaced)), fork)
                    }
                    Err(error) => (Err(error), None),
                };
                let name = followed.then(|| bot.clone());
                let result = self.admitted(bot, request_id, delivery, held, answered);
                let cursor = result.as_ref().ok().and_then(|r| r["cursor"].as_i64());
                // A fork's first message is answered under the fork.
                let result = match fork {
                    Some(mut fork) => result.map(|submitted| {
                        fork["submitted"] = submitted;
                        fork
                    }),
                    None => result,
                };
                (result, cursor, name)
            }
            Pending::Create { bot, answered, .. } => {
                match answered.expect("the creation was answered") {
                    Ok((created, cursor)) => (Ok(created), cursor, bot),
                    Err(error) => (Err(error), None, None),
                }
            }
            Pending::Settled(result) => (result, None, None),
        };
        let hub = &self.hub;
        self.unpublished.retain(|events| !delivered(hub, events));
        if let (Some(cursor), Some(bot)) = (cursor, bot) {
            let events = Unpublished {
                session,
                bot,
                cursor,
                events: bound.events,
            };
            if !delivered(hub, &events) {
                self.unpublished.push_back(events);
            }
        }
        (session, output, id, result)
    }

    /// After a submission's commit: start its turn if it runs now, and
    /// make its reply.
    fn admitted(
        &mut self,
        bot: String,
        request_id: String,
        delivery: Delivery,
        held: Option<&'static str>,
        result: Result<(i64, Started, Option<Replaced>)>,
    ) -> Result<Value> {
        // While draining or paused no turn starts: `reject` work is refused,
        // and queued work waits durably for the next daemon or `resume`.
        let (identity, started, replaced) =
            result.map_err(|error| match (error.code.as_str(), held) {
                ("active_agent_limit", Some(held)) => Error::new(held),
                _ => error,
            })?;
        let cursor = started.entry.as_ref().and_then(|e| e["cursor"].as_i64());
        if started.fresh && started.status == "running" {
            // A steer queued behind it in the window is its steer once
            // committed: arm the turn's first round boundary for it.
            let steered = started.attached || self.admissions.iter().any(|admission| {
                matches!(&admission.pending, Pending::Submit { bot: queued, delivery: Delivery::Steer | Delivery::Attach, .. } if *queued == bot)
            });
            self.spawn(bot.clone(), started.turn, None, steered, None);
        }
        // The running turn may have started after the steer was queued, from
        // an admission answered in between. A `wait` it is in ends, and a
        // call waiting on its verdict moves to the background, so the steer
        // reaches it now; a running call ends or yields first.
        if started.fresh
            && matches!(started.status, "queued" | "attached")
            && matches!(delivery, Delivery::Steer | Delivery::Attach)
            && let Some(active) = self.active.get(&bot)
        {
            active
                .steers
                .store(true, std::sync::atomic::Ordering::Relaxed);
            if started.joins {
                active.lift.arm(turn::Steerer::by(started.person));
            }
        }
        // A steer for a turn parked on `wait` wakes it; the handles it
        // waits on are reported pending and stay valid.
        if started.fresh
            && let Some((parked, steer)) = started.parked
        {
            self.wake_for_steer(bot.clone(), parked, steer);
        }
        // A steer's model or effort, kept in its commit for the bot's
        // next turn, is taken as a `configure` kept then would be.
        if started.fresh && started.carried {
            self.kept.insert(bot.clone());
        }
        // A withdrawn message that was ready gave its place to the next.
        if started.status == "ready" || replaced.as_ref().is_some_and(|r| r.status == "withdrawn") {
            self.ready_hint = true;
        }
        // The message's number, and the turn's when it opened one.
        let turn = started.opened.then_some(started.turn);
        let mut answer = json!({"bot":bot,"bot_id":identity,"message":started.turn,"turn":turn,
            "request_id":request_id,"duplicate":!started.fresh,"status":started.status,
            "cursor":cursor,"handle":format!("{bot}/{}", started.turn)});
        if let Some(replaced) = replaced {
            answer["replaced"] = json!({"message":replaced.message,"status":replaced.status,
                "turn":replaced.turn,"handle":format!("{bot}/{}", replaced.message)});
        }
        Ok(answer)
    }

    /// Look for attached messages due no later than `at`.
    fn lapse_by(&mut self, at: tokio::time::Instant) {
        self.lapses = Some(self.lapses.map_or(at, |due| due.min(at)));
    }

    /// When the store's first attached message with a wait is due.
    async fn plan_lapses(&mut self) -> Result<()> {
        let next = self.store.read("next_due", |db| db.next_due()).await?;
        self.lapses_at(next, now_ms());
        Ok(())
    }
    /// Plan the next try of the turns held in line, after `wall`.
    fn holds_at(&mut self, next: Option<i64>, wall: u64) {
        let now = tokio::time::Instant::now();
        self.holds =
            next.map(|at| now + Duration::from_millis((at.max(0) as u64).saturating_sub(wall)));
    }
    /// The turns held in line whose try is due go to the dispatcher; the
    /// timer moves to the next one after them.
    async fn holds_due(&mut self) -> Result<()> {
        let wall = now_ms();
        let next = self
            .store
            .read("next_held_due", move |db| db.next_held_due(wall as i64))
            .await?;
        self.ready_hint = true;
        self.holds_at(next, wall);
        Ok(())
    }
    /// Hold a ready turn its start refused for a cause a person can fix.
    /// One that stopped being ready meanwhile (interrupted, say) is left.
    /// One held past its bot's `hold_ms` ends with the cause instead.
    async fn hold(&mut self, bot: String, turn: i64, error: Error) -> Result<()> {
        let cause = error.clone();
        let held = self.store.op("hold", move |db| db.hold(turn, &cause)).await;
        match held {
            Ok(Some((_, next))) => {
                self.holds_at(next, now_ms());
                Ok(())
            }
            Ok(None) => self.end_queued(bot, turn, error).await,
            Err(error) if error.code == "stale_turn" || error.code == "turn_not_found" => Ok(()),
            Err(error) => Err(error),
        }
    }
    /// A finished reload build: an applied set is swapped in for the turns
    /// that start from now on, held turns are tried again (a provider they
    /// waited on may be back), and the model list is refreshed from the
    /// new set. The new `ready.providers` when the set changed.
    async fn reloaded(
        &mut self,
        built: Result<Option<reload::Built>>,
        again: &mpsc::UnboundedSender<Result<Option<reload::Built>>>,
        models: Option<PathBuf>,
    ) -> Result<Option<serde_json::Map<String, Value>>> {
        if self.reload.is_none() {
            return Ok(None);
        }
        // Asked again in the run loop, after every admission already
        // stored: one accepted while the set was built is counted too.
        let built = match built {
            Ok(Some(built)) => reload::unused(&self.store, &built.unusable)
                .await
                .map(|()| Some(built)),
            other => other,
        };
        let Some(reload) = self.reload.as_mut() else {
            return Ok(None);
        };
        let rebuild = reload.finished(&built);
        let mut rebound = false;
        let applied = match built {
            Ok(Some(built)) => {
                rebound = built.rebound();
                self.fallbacks = built.fallbacks;
                self.providers = Arc::new(built.providers);
                Some(built.bindings)
            }
            _ => None,
        };
        if rebuild && let Some(reload) = self.reload.as_mut() {
            reload.start(self.providers.clone(), self.store.clone(), again.clone());
        }
        // Only the fallbacks changed: no provider to try held turns on
        // again or to list models of.
        if rebound {
            self.retry_held(None).await?;
            if let Some(path) = models {
                let refreshing = tokio::spawn(refresh_models(self.providers.clone(), path));
                if let Some(reload) = self.reload.as_mut()
                    && let Some(older) = reload.refreshing.replace(refreshing.abort_handle())
                {
                    older.abort();
                }
            }
        }
        Ok(applied)
    }

    /// Try every held turn again now, or only `bot`'s, as the person may
    /// have fixed what held them: those parked on a call wake, and those
    /// held in line go to the dispatcher. One running now that is held after
    /// all goes again as its park lands. Returns how many.
    async fn retry_held(&mut self, bot: Option<String>) -> Result<usize> {
        if bot.is_none() {
            self.retried = self.next_task;
        }
        let (parked, lined) = self
            .store
            .op("retry_held", move |db| db.retry_held(bot.as_deref()))
            .await?;
        let now = now_ms();
        for (bot, turn) in &parked {
            if !self.active.get(bot).is_some_and(|a| a.turn == *turn) {
                self.wakes.set(now, bot.clone(), *turn);
            }
        }
        if lined > 0 {
            self.ready_hint = true;
        }
        Ok(parked.len() + lined)
    }
    fn lapses_at(&mut self, next: Option<i64>, wall: u64) {
        let now = tokio::time::Instant::now();
        self.lapses =
            next.map(|at| now + Duration::from_millis((at.max(0) as u64).saturating_sub(wall)));
    }

    /// Deliver the attached messages whose wait ran out as steers sent now
    /// would go: into a running turn at its next boundary, waking one
    /// parked on `wait` and moving a command it runs to the background, or
    /// as a turn of their own.
    async fn lapse(&mut self) -> Result<()> {
        let now = now_ms() as i64;
        // Armed inside the job, as a steer's admission arms its turn: the
        // running turns of the bots due, not the whole fleet's. One that
        // comes due after this read is armed once the job is back.
        let due = self
            .store
            .read("due_bots", move |db| db.due_bots(now, LAPSE_SWEEP))
            .await?;
        let active: HashMap<String, Arc<std::sync::atomic::AtomicBool>> = (due.into_iter())
            .filter_map(|bot| {
                let steers = self.active.get(&bot)?.steers.clone();
                Some((bot, steers))
            })
            .collect();
        // The next due is read on the writer, after every submission
        // queued before this look, so none is missed.
        let (lapsed, next) = self
            .store
            .op("lapse", move |db| {
                let lapsed = db.lapse(now, LAPSE_SWEEP)?;
                for lapse in &lapsed {
                    if let Some(steers) = active.get(&lapse.bot) {
                        steers.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                Ok((lapsed, db.next_due()?))
            })
            .await?;
        for lapse in lapsed {
            if let Some(active) = self.active.get(&lapse.bot) {
                active
                    .steers
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                if lapse.joins {
                    active.lift.arm(turn::Steerer::by(lapse.person));
                }
            }
            if let Some((parked, steer)) = lapse.parked {
                self.wake_for_steer(lapse.bot.clone(), parked, steer);
            }
            if lapse.status == "ready" {
                self.ready_hint = true;
            }
        }
        self.lapses_at(next, now as u64);
        Ok(())
    }

    /// Look for idle bots whose time ran out no later than `at`.
    fn expire_by(&mut self, at: tokio::time::Instant) {
        self.expiry = Some(self.expiry.map_or(at, |due| due.min(at)));
    }

    /// When the store's earliest idle bot is due. One already due is
    /// looked at after `overdue`: at once when nothing has looked yet, later
    /// when a look left it, still busy or still being deleted, and never
    /// after another bot's time comes.
    async fn plan_expiry(&mut self, overdue: Duration) -> Result<()> {
        let wall = now_ms();
        let (next, due) = self
            .store
            .read("next_expiry", move |db| db.next_expiry(wall as i64))
            .await?;
        let now = tokio::time::Instant::now();
        let next = next.map(|at| now + Duration::from_millis((at as u64).saturating_sub(wall)));
        self.expiry = [next, due.then_some(now + overdue)]
            .into_iter()
            .flatten()
            .min();
        Ok(())
    }

    /// Delete idle bots whose time ran out, each as `delete` would and on a
    /// task of its own; a bot whose deletion is refused is tried again.
    async fn expire(&mut self) -> Result<()> {
        let now = now_ms() as i64;
        let due = self
            .store
            .read("expired", move |db| db.expired(now, EXPIRY_SWEEP))
            .await?;
        // A full page leaves more due, looked at soon, apart from these.
        let overdue = match due.len() {
            EXPIRY_SWEEP => Duration::from_secs(1),
            _ => EXPIRY_RETRY,
        };
        for (bot, bot_id) in due {
            if self.active.contains_key(&bot) {
                continue;
            }
            // As `delete` does.
            turn::drop_ahead(&self.aheads, &bot);
            let (store, providers) = (self.store.clone(), self.providers.clone());
            let daemon = self.registry.daemon().clone();
            self.retention.spawn(async move {
                // A refusal (new work, a command still running, a turn
                // that ended since and started its time again) or a
                // deletion that raced it leaves the bot to a later look.
                let _ = delete_pieces(store, providers, daemon, bot, bot_id, Some(now)).await;
            });
        }
        self.plan_expiry(overdue).await
    }

    /// Check where waiting steps stand, in one storage job, so they
    /// commit together and the loop goes on meanwhile: `gone` for the steps
    /// whose client's session closed, which are dropped. A step already
    /// being checked is checked again once that check is back.
    /// A command's call landed: its command waits on it now. One whose
    /// command left the foreground while it landed is ended at once.
    fn command_waits(
        &mut self,
        session: u64,
        output: Output,
        id: Value,
        launch: Arc<agent_runtime::sandbox::Launch>,
        call_id: String,
        expires_ms: Option<u64>,
    ) {
        let key = (launch.turn, call_id);
        let waiter = called::Waiter {
            session,
            output,
            id,
            launch: launch.clone(),
            sending: Default::default(),
            serial: 0,
        };
        let serial = self.called.wait(key.clone(), waiter);
        if !launch.called() {
            let waiter = self.called.take(&key).into_iter();
            self.end_command_calls(waiter.map(|w| (key.clone(), w)).collect(), CommandEnd::Left);
            return;
        }
        // Its time runs out as the model's call's does, on the run loop's
        // one schedule: once it does, unanswered, it ends.
        self.handles.command_lapses(serial, expires_ms);
    }
    /// A command's call answered: the command waiting on it is given the
    /// result, after every line its client sent before.
    fn call_answered_to_command(&mut self, turn: i64, call_id: String, result: Result<Value>) {
        if let Some(waiter) = self.called.take(&(turn, call_id)) {
            self.handles.command_lapses(waiter.serial, None);
            tokio::spawn(async move {
                let _ = waiter.output.respond(waiter.id, result).await;
            });
        }
    }
    /// End the calls commands wait on that their commands no longer wait
    /// for: it left the foreground (`told`, and the command is told why),
    /// or its session closed.
    /// Look, in the store, at how long the call a command waits on may
    /// still wait: its time came on the schedule, or a step of it was
    /// decided, which may have started its clock again. The run loop hears
    /// what it found.
    fn look_at_command_call(&mut self, serial: u64) {
        let Some(key) = self.called.key(serial) else {
            return;
        };
        let (store, looks) = (self.store.clone(), self.called.looks());
        tokio::spawn(async move {
            let (turn, id) = key.clone();
            let left = store
                .op("call_due", move |db| {
                    db.command_call_due(turn, &id, now_ms())
                })
                .await;
            // An error looks no further: the call ends with its command.
            let _ = looks.send((key, left.unwrap_or(None)));
        });
    }
    /// What a look at a command's call's time found: it ran out, it is
    /// put back on the schedule, or a step of it stops its clock until
    /// that step is decided.
    fn command_call_looked(&mut self, key: called::Key, left: called::Left) {
        let Some(serial) = self.called.serial(&key) else {
            return;
        };
        match left {
            // Answered meanwhile: its answer is on its way.
            None => {}
            Some(Some(0)) => {
                let ended = self.called.take(&key).map(|waiter| (key, waiter));
                self.end_command_calls(ended.into_iter().collect(), CommandEnd::Lapsed);
            }
            Some(left) => {
                let at = left.map(|left| now_ms().saturating_add(left));
                self.handles.command_lapses(serial, at);
            }
        }
    }
    /// A step of `turn`'s call `step` names was decided: a command waiting
    /// on that call has its time looked at, as it may run again.
    fn command_call_stepped(&mut self, turn: i64, step: &str) {
        let serial = (step.rsplit_once('/'))
            .and_then(|(call, _)| self.called.serial(&(turn, call.to_owned())));
        if let Some(serial) = serial {
            self.look_at_command_call(serial);
        }
    }
    fn end_command_calls(&mut self, ended: Vec<(called::Key, called::Waiter)>, why: CommandEnd) {
        let (code, reason) = match why {
            CommandEnd::Left => ("command_left_foreground", "its command left the foreground"),
            CommandEnd::Gone => ("caller_gone", "its command's session closed"),
            CommandEnd::Lapsed => ("tool_unserved", "its client did not answer it in time"),
        };
        let told = why != CommandEnd::Gone;
        for ((turn, call_id), waiter) in ended {
            self.handles.command_lapses(waiter.serial, None);
            // A session gone writes nothing more: a line on its way to it
            // fails now, so its call's client is not held back.
            if !told {
                waiter.output.close();
            }
            let store = self.store.clone();
            tokio::spawn(async move {
                let ended = store
                    .op("call_end", move |db| {
                        db.command_call_end(turn, &call_id, code, reason, now_ms())
                    })
                    .await;
                if told {
                    let result = ended.and_then(|_| fail_with(code, reason));
                    let _ = waiter.output.respond(waiter.id, result).await;
                }
            });
        }
    }
    fn check_steps(&mut self, approvals: Vec<i64>, gone: bool) {
        let mut asked = Vec::new();
        for approval in approvals {
            let Some(stepping) = self.stepping.get_mut(&approval) else {
                // A step on its way to the store may land as this one.
                if self.writing.announcing > 0 {
                    self.writing.unclaimed.insert(approval);
                }
                continue;
            };
            stepping.gone |= gone;
            if stepping.checking {
                stepping.again = true;
                continue;
            }
            stepping.checking = true;
            asked.push((
                approval,
                stepping.bot.clone(),
                stepping.turn,
                stepping.id.clone(),
                stepping.gone,
            ));
        }
        if asked.is_empty() {
            return;
        }
        let approvals: Vec<i64> = asked.iter().map(|asked| asked.0).collect();
        let store = self.store.clone();
        // While paused, an allowed step waits for `resume`, which checks
        // every waiting step again.
        let held = self.held().is_some();
        let check = move |db: &mut agent_runtime::store::Database| {
            let now = now_ms();
            let mut checked = Vec::with_capacity(asked.len());
            for (approval, bot, turn, id, gone) in asked {
                let stepped = match gone {
                    true => db.step_abandon(&bot, turn, &id, now),
                    false => db.step_check(&bot, turn, &id, now, held),
                };
                // A check that lost the group's transaction lost what the
                // checks before it wrote too: the whole batch fails, as
                // the group does, rather than the rest committing alone.
                if !db.in_group() {
                    return fail("storage_group_rolled_back");
                }
                checked.push((approval, stepped));
            }
            Ok(checked)
        };
        self.step_checks.spawn(async move {
            store.op("step_check", check).await.unwrap_or_else(|error| {
                approvals
                    .into_iter()
                    .map(|approval| (approval, Err(error.clone())))
                    .collect()
            })
        });
    }
    /// What a check of waiting steps found: a step still waiting keeps its
    /// lapse on the schedule, and a decided one has its `approve_step`
    /// answered, unless its client left.
    fn steps_checked(&mut self, checked: Vec<(i64, Result<Stepped>)>) {
        let (mut again, mut lifted) = (Vec::new(), Vec::new());
        for (approval, stepped) in checked {
            let Some(stepping) = self.stepping.get_mut(&approval) else {
                continue;
            };
            if !stepping.checking {
                continue;
            }
            stepping.checking = false;
            let result = match stepped {
                Ok(Stepped {
                    step: Step::Pending { expires_ms, .. },
                    ..
                }) => {
                    self.handles.step_lapses(approval, expires_ms);
                    if std::mem::take(&mut stepping.again) {
                        again.push(approval);
                    }
                    continue;
                }
                Ok(stepped) => {
                    // A lifted call's time runs again: its check
                    // schedules it.
                    if let Some(process) = stepped.lifted {
                        lifted.push(process);
                    }
                    Ok(
                        settle_step(&self.handles, &stepping.bot, stepping.turn, stepped)
                            .expect("a decided step"),
                    )
                }
                Err(error) => Err(error),
            };
            self.handles.step_lapses(approval, None);
            let stepping = self.stepping.remove(&approval).expect("a waiting step");
            self.command_call_stepped(stepping.turn, &stepping.id);
            if let Some(key) = stepping.daemon {
                self.step_gated(key, result);
                continue;
            }
            if !stepping.gone
                && stepping
                    .output
                    .try_respond(stepping.request, result)
                    .is_err()
            {
                stepping.output.close();
            }
        }
        self.check_steps(again, false);
        self.check_lifted(lifted);
    }
    /// Check the calls a message lifted, by their commands: see
    /// [`turn::Lifts::check`].
    /// A client's output for a call it answers, as the model reads it:
    /// its pictures checked, its words as the client sent them.
    async fn answer_output(&self, output: ToolOutput) -> Result<Outcome> {
        use agent_runtime::codec::Part;
        Ok(match output {
            ToolOutput::Text(output) => Outcome::text(output),
            ToolOutput::Parts(parts) => {
                let mut parts = images_checked(
                    parts,
                    |parts| parts.iter().filter_map(Part::image).collect(),
                    "a tool result",
                )
                .await?;
                // Words before the first picture are the output; none
                // when a picture comes first.
                let output = match parts.first_mut() {
                    Some(Part::Text { text }) => {
                        let text = std::mem::take(text);
                        parts.remove(0);
                        text
                    }
                    _ => String::new(),
                };
                Outcome {
                    parts,
                    ..Outcome::text(output)
                }
            }
        })
    }
    fn check_lifted(&self, processes: Vec<i64>) {
        let lifts = turn::Lifts {
            store: self.store.clone(),
            registry: self.registry.clone(),
            handles: self.handles.clone(),
            failures: self.background_failures.clone(),
        };
        lifts.check(processes, self.held().is_some());
    }
    /// Drop the steps a closed session's client put. A daemon step on its
    /// gate waits on, as one running runs on ([`Service::steps_session_closed`]).
    fn abandon_steps(&mut self, session: u64) {
        let gone: Vec<i64> = (self.stepping.iter())
            .filter(|(_, stepping)| stepping.session == session && stepping.daemon.is_none())
            .map(|(approval, _)| *approval)
            .collect();
        self.check_steps(gone, true);
    }
    /// How long until the earliest parked turn is due.
    fn wake_delay(&self) -> Duration {
        self.wakes
            .next()
            .map(|at| Duration::from_millis(at.saturating_sub(now_ms())))
            .unwrap_or(Duration::MAX)
    }

    /// A pool has a place for a turn parked on its full ramp: it comes due
    /// now. One still parking goes as soon as its park lands; one no longer
    /// parked (ended, or claimed by another wake-up) is left alone.
    fn pool_wake(&mut self, bot: String, turn: i64) {
        if self.active.get(&bot).is_some_and(|a| a.turn == turn) {
            self.pool_woken.insert(turn);
        } else if self.wakes.has(turn) {
            self.wakes.set(now_ms(), bot, turn);
        }
    }

    /// Claim a parked turn to go on. The claim goes to the store from
    /// its own task, holding a slot meanwhile
    /// (`has_capacity`), and the turn starts once it lands (`claimed`), so
    /// a slow commit holds the writer, not the loop.
    fn claim(&mut self, bot: String, turn: i64, cause: WakeFor) {
        // A steer may have resumed this wait before its handle woke it.
        if let WakeFor::Wait(generation) = cause
            && !self.handles.registered(Waiter::Turn(turn), generation)
        {
            return;
        }
        // A wake-up can outlive an interrupt, deletion, or reuse of the name,
        // and one turn can get several (a restart's check and an answer). The
        // job that checks its identity and state also claims it, so a later
        // wake-up finds it running and is dropped; the claim also drops the
        // turn's lapse, which would otherwise wait out the gate's expiry.
        let (store, name) = (self.store.clone(), bot.clone());
        self.claims.push((bot, turn, cause), async move {
            store
                .op("resume", move |db| {
                    // A handle may have won the race, or the sender withdrawn
                    // the steer. Check in the claim's job, not on the loop.
                    if cause == WakeFor::Steer
                        && db
                            .steered_park(&name)?
                            .is_none_or(|(parked, _)| parked != turn)
                    {
                        return Ok(Claim::Stale);
                    }
                    match db.wake(&name, turn, cause == WakeFor::Time)? {
                        Wake::Resume => match db.resume(turn) {
                            Ok((waiting, _, steers)) => {
                                // A steer for the turn lifts what the rest of the
                                // parked call's batch would block on.
                                let joins = (steers && db.joining_steer(&name)?)
                                    .then(|| db.person_steer(&name).map(turn::Steerer::by))
                                    .transpose()?;
                                Ok(Claim::Run(Box::new(waiting), steers, joins))
                            }
                            Err(error) if error.code == "turn_not_waiting" => Ok(Claim::Stale),
                            Err(error) => Err(error),
                        },
                        Wake::Later(at) => Ok(Claim::Later(at)),
                        Wake::Stale => Ok(Claim::Stale),
                    }
                })
                .await
        });
    }

    /// A claim landed: its turn starts, or waits again.
    fn claimed(
        &mut self,
        bot: String,
        turn: i64,
        cause: WakeFor,
        done: Option<Result<Claim>>,
    ) -> Result<()> {
        let claimed = match done.ok_or_else(|| Error::new("resume_failed"))? {
            // A lost group (a full disk, say) leaves the turn parked: the
            // same wake-up comes due again after a backoff.
            Err(error) if error.code == "storage_error" => {
                let at = now_ms() + self.storage_retry().as_millis() as u64;
                self.wakes.retry(at, bot, turn, cause);
                return Ok(());
            }
            claimed => claimed?,
        };
        self.storage_backoff = Duration::ZERO;
        match claimed {
            Claim::Run(waiting, steers, joins) => {
                self.wakes.cancel(turn);
                self.spawn(bot, turn, Some(*waiting), steers, joins);
            }
            // Still parked: its next lapse may have moved, or gone.
            Claim::Later(Some(at)) => self.wakes.set(at, bot, turn),
            Claim::Later(None) => self.wakes.cancel(turn),
            Claim::Stale => {}
        }
        Ok(())
    }

    /// Start the turns whose claims already landed, oldest first, without
    /// waiting for one on its way. What the store answered after them (an
    /// admission, a turn's end, the next ready turn) then finds them
    /// running, as when each claim was awaited in turn.
    async fn claims_landed(&mut self) -> Result<()> {
        while let Some(((bot, turn, cause), done)) = self.claims.landed().await {
            self.claimed(bot, turn, cause, done)?;
        }
        Ok(())
    }

    /// Whether a claim is on its way for a bot in `bots`, or for any bot
    /// (`None`): work that may look at those bots' running turns is set
    /// aside until it lands (`Landing`).
    fn claim_pending(&self, bots: Option<&[&str]>) -> bool {
        match bots {
            None => !self.claims.is_empty(),
            Some(bots) => (self.claims.pending()).any(|(bot, _, _)| bots.contains(&bot.as_str())),
        }
    }

    /// Start every turn claimed so far, once its claim lands: as the
    /// daemon stops, so those turns are stopped like any other.
    async fn land_claims(&mut self) -> Result<()> {
        if self.claims.is_empty() {
            return Ok(());
        }
        let landing = std::time::Instant::now();
        while let Some(((bot, turn, cause), done)) = self.claims.next().await {
            self.claimed(bot, turn, cause, done)?;
        }
        self.chores.count("resume", landing);
        Ok(())
    }

    /// Claim a parked turn and start it once the claim lands.
    #[cfg(test)]
    async fn resume(&mut self, bot: String, turn: i64, cause: WakeFor) -> Result<()> {
        self.claim(bot, turn, cause);
        self.land_claims().await
    }

    /// Delete idle bots whose time ran out (`expire`), timed as a chore.
    async fn expire_now(&mut self) -> Result<()> {
        let chore = std::time::Instant::now();
        self.expire().await?;
        self.chores.count("expire", chore);
        Ok(())
    }

    /// Send the attached messages whose wait ran out (`lapse`). A store
    /// refusing writes leaves them attached and due, looked at again after
    /// a backoff, as ready turns are.
    async fn lapse_now(&mut self) -> Result<()> {
        let chore = std::time::Instant::now();
        match self.lapse().await {
            Err(error) if error.code == "storage_error" => {
                let delay = self.storage_retry();
                self.lapses = Some(tokio::time::Instant::now() + delay);
            }
            lapsed => lapsed?,
        }
        self.chores.count("lapse", chore);
        Ok(())
    }

    /// Try the turns held in line again (`holds_due`), or after a backoff
    /// while the store refuses writes.
    async fn holds_now(&mut self) -> Result<()> {
        let chore = std::time::Instant::now();
        match self.holds_due().await {
            Err(error) if error.code == "storage_error" => {
                let delay = self.storage_retry();
                self.holds = Some(tokio::time::Instant::now() + delay);
            }
            due => due?,
        }
        self.chores.count("holds", chore);
        Ok(())
    }

    /// Try every held turn again as an AWS sign-in is back, or after a
    /// backoff while the store refuses writes.
    async fn signed_in(&mut self) -> Result<()> {
        let chore = std::time::Instant::now();
        match self.retry_held(None).await {
            Err(error) if error.code == "storage_error" => {
                let delay = self.storage_retry();
                (self.sign_ins).say_again(tokio::time::Instant::now() + delay);
            }
            retried => drop(retried?),
        }
        self.chores.count("signed_in", chore);
        Ok(())
    }

    /// The wait after the store refused to start a turn: doubling from
    /// 10 ms up to a second, until one starts.
    fn storage_retry(&mut self) -> Duration {
        let delay = self.storage_backoff.max(Duration::from_millis(10));
        self.storage_backoff = (delay * 2).min(Duration::from_secs(1));
        delay
    }

    /// Start the oldest turn waiting for a slot, or learn there is none.
    /// A turn that cannot start (for example, its bot's budget is spent)
    /// ends with that error; the bot's next queued turn takes its place.
    /// A store that refuses writes (a full disk, say) leaves the turn ready,
    /// and the service tries again after a backoff while the rest goes on.
    async fn dispatch_ready(&mut self) -> Result<()> {
        match self.start_ready().await {
            Err(error) if error.code == "storage_error" => {
                let delay = self.storage_retry();
                self.ready_retry_at = Some(tokio::time::Instant::now() + delay);
                Ok(())
            }
            started => {
                self.storage_backoff = Duration::ZERO;
                started
            }
        }
    }
    async fn start_ready(&mut self) -> Result<()> {
        use agent_runtime::store::NextReady;
        let providers = self.providers.clone();
        let outcome = self
            .store
            .op("next_ready", move |db| {
                db.start_next_ready(|bot, model| validate_provider(&providers, bot, model))
            })
            .await?;
        let (bot, turn, result, ready_lag) = match outcome {
            NextReady::None => {
                self.ready_hint = false;
                return Ok(());
            }
            NextReady::Started {
                bot,
                turn,
                steers,
                ready_lag,
            } => {
                // Claims made before the look have landed: their turns start first.
                self.claims_landed().await?;
                self.kept.remove(&bot);
                self.ready_lag.record(ready_lag);
                self.spawn(bot, turn, None, steers, None);
                return Ok(());
            }
            NextReady::Configure {
                bot,
                turn,
                ready_lag,
            } => {
                let extra = std::time::Instant::now();
                // Claims made before the look have landed: their turns start first.
                self.claims_landed().await?;
                self.kept.insert(bot.clone());
                // A newer client `configure` for this bot is in flight on the
                // configuring lane: wait for it to land before taking any kept
                // configure or starting the queued turn.
                if self.writing.configuring.contains(&bot) {
                    self.ready_hint = false;
                    self.writing.deferred_ready = true;
                    return Ok(());
                }
                // One its last turn kept and no end took (a store that refused it
                // then, say) is taken before this one starts; a store refusing it
                // still leaves the turn ready, as a refused start does.
                self.take_configure(&bot).await?;
                let providers = self.providers.clone();
                let started = self
                    .store
                    .op("start", move |db| {
                        db.start(turn, |bot, model| validate_provider(&providers, bot, model))
                    })
                    .await;
                (
                    bot,
                    turn,
                    started.map(|(_, steers)| steers),
                    Some(ready_lag.saturating_add(extra.elapsed())),
                )
            }
            NextReady::Failed { bot, turn, error } => {
                // Claims made before the look have landed: their turns start first.
                self.claims_landed().await?;
                (bot, turn, Err(error), None)
            }
        };
        match result {
            Ok(steers) => {
                if let Some(lag) = ready_lag {
                    self.ready_lag.record(lag);
                }
                self.spawn(bot, turn, None, steers, None);
            }
            Err(error) if error.code == "bot_busy" => {}
            // Nothing was written: the turn is still ready.
            Err(error) if error.code == "storage_error" => return Err(error),
            // A strict steer whose turn is over ends as stale, like any
            // other queued turn that cannot start; an already-ended row is
            // simply gone from the line.
            Err(error) if error.code == "stale_turn" => {
                let check = bot.clone();
                if matches!(
                    self.store
                        .op("turn_status", move |db| db.turn_status(&check, turn))
                        .await
                        .as_deref(),
                    Ok("queued" | "ready")
                ) {
                    self.end_queued(bot, turn, error).await?;
                }
            }
            // A cause a person can fix holds it in line instead, for as
            // long as its bot holds turns.
            Err(error) if turn::held_at_start(&error.code) => self.hold(bot, turn, error).await?,
            Err(error) => self.end_queued(bot, turn, error).await?,
        }
        Ok(())
    }

    /// End a turn that never started; the worker answers its waiters.
    async fn end_queued(&mut self, bot: String, turn: i64, error: Error) -> Result<()> {
        let steers = self.active.get(&bot).map(|active| active.steers.clone());
        self.store
            .op_pruning("end_queued", bot.clone(), move |db| {
                db.end_queued(turn, &error)?;
                // Removing an incompatible head can expose eligible steers.
                // Re-arm this bot inside the committing job, before another
                // boundary can observe the updated queue with a cleared hint.
                if let Some(steers) = steers {
                    steers.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                db.retain(&bot, Some(turn))
            })
            .await?;
        self.ready_hint = true;
        Ok(())
    }

    /// Wake a turn parked on `wait` for steers up to `steer`, once: a steer
    /// that stays queued (no room in the context) must not end every later
    /// wait of the turn.
    fn wake_for_steer(&mut self, bot: String, turn: i64, steer: i64) {
        let (newest, queued) = self.steer_wakes.entry(turn).or_default();
        if steer > *newest {
            *newest = steer;
            if !*queued {
                *queued = true;
                self.handles.steer(bot, turn);
            }
        }
    }

    /// Run a turn as a task: fresh after submission, or resuming a parked one.
    fn spawn(
        &mut self,
        bot: String,
        turn: i64,
        resumed: Option<Waiting>,
        steers: bool,
        lifted: Option<turn::Steerer>,
    ) {
        let (cancel, cancelled) = watch::channel(None);
        self.next_task += 1;
        let task_id = self.next_task;
        // The job that started this turn said whether a steer waits for it;
        // afterwards only a steer for this bot sets the flag.
        let steers = Arc::new(std::sync::atomic::AtomicBool::new(steers));
        let compact: Arc<std::sync::atomic::AtomicBool> = Arc::default();
        let lift = Arc::new(turn::Lift::default());
        if let Some(by) = lifted {
            lift.arm(by);
        }
        let given_rules: Arc<std::sync::Mutex<_>> = Arc::default();
        let given_readable: Arc<std::sync::Mutex<_>> = Arc::default();
        let trace = turn::TurnTrace::new(self.turn_timings.clone());
        let slot = (self.active)
            .start(bot.clone(), |slot| Active {
                turn,
                task: task_id,
                cancel,
                steers: steers.clone(),
                compact: compact.clone(),
                lift: lift.clone(),
                slot,
                given_rules: given_rules.clone(),
                given_readable: given_readable.clone(),
                progress: trace.progress.clone(),
            })
            .slot
            .clone();
        let ahead = self
            .aheads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&bot)
            .cloned();
        let task = Turn {
            bot,
            turn,
            store: self.store.clone(),
            identity: self.identity,
            providers: self.providers.clone(),
            fallbacks: self.fallbacks.clone(),
            registry: self.registry.clone(),
            hub: self.hub.clone(),
            handles: self.handles.clone(),
            background_failures: self.background_failures.clone(),
            settings: Default::default(),
            rules: Default::default(),
            given_rules,
            given_readable,
            ruled: Default::default(),
            window: Default::default(),
            marking: Default::default(),
            resumed,
            steers,
            compact,
            lift,
            tokens: self.tokens.clone(),
            read_results: Default::default(),
            side: Default::default(),
            stopping: self.draining.clone(),
            ahead,
            aheads: self.aheads.clone(),
            after: Default::default(),
            tailing: Default::default(),
            failed: Default::default(),
            estimate: Default::default(),
            trace,
        };
        let task = Arc::new(task);
        let tails = self.tails.sender.clone();
        self.jobs.spawn(async move {
            let (bot, id) = (task.bot.clone(), task.turn);
            // Keep the cancellation receiver alive through completion so an
            // interrupt cannot mistake this task for an unreaped parked turn.
            let mut cancelled = cancelled;
            task.enter_ahead().await;
            let mut exit = contained(task.execute(cancelled.clone())).await;
            task.leave_ahead().await;
            // An interrupt that came as the turn parked, after it last
            // looked, still ends it: its requester was told it would.
            if !matches!(exit, turn::Exit::Finished(_))
                && *cancelled.borrow() == Some(turn::INTERRUPTED)
            {
                exit = turn::Exit::Finished(Some(Error::new(turn::INTERRUPTED)));
            }
            let result = match &exit {
                turn::Exit::Finished(error) => {
                    slot.release();
                    if let Some(reply_at) = task.trace.last_reply_at() {
                        task.trace.timings().expect_finish(id, reply_at);
                    }
                    // Its end says whether the summary it planned follows.
                    let after = task.has_after();
                    let committed =
                        commit_finish(&task.store, &bot, id, error.as_ref(), after, &mut cancelled)
                            .await;
                    if committed.is_err() {
                        task.trace.timings().cancel_finish(id);
                    }
                    // The summary it planned as it ended starts once the
                    // end is committed, holding the turn's own record.
                    match task.take_after() {
                        Some(after) if committed.is_ok() => {
                            let _ = tails.send(task.tail(after));
                        }
                        Some(after) => {
                            *task.after.lock().unwrap_or_else(|e| e.into_inner()) = Some(after);
                            task.drop_after();
                        }
                        None => {}
                    }
                    committed.map(|next_ready| Reaped::Finished { next_ready })
                }
                turn::Exit::Parked => {
                    task.drop_after();
                    // Let go first: an interrupt during the read ends the
                    // parked turn itself, and answers that it did.
                    drop(cancelled);
                    let steer = steer_at_park(&task.store, &bot, id).await;
                    Ok(Reaped::Parked { steer })
                }
                turn::Exit::Paced { at, held } => {
                    task.drop_after();
                    drop(cancelled);
                    let steer = steer_at_park(&task.store, &bot, id).await;
                    let (at, held) = (*at, held.clone());
                    Ok(Reaped::Paced { at, held, steer })
                }
            };
            (bot, id, task_id, result)
        });
    }

    /// Reap a task after its completion has committed. Independent turns send
    /// their finishes concurrently, letting the worker group their syncs.
    /// The durable busy state and worker publication order keep a successor's
    /// accepted event behind its predecessor's terminal event.
    async fn complete(
        &mut self,
        bot: String,
        turn: i64,
        task: u64,
        exit: Result<Reaped>,
    ) -> Result<()> {
        let exit = exit?;
        // A slot opening needs no look for ready work: the hint is cleared
        // only when a look finds none, and stays set while a full daemon
        // keeps ready work waiting.
        if self.active.get(&bot).is_some_and(|a| a.task == task) {
            self.active.remove(&bot);
        }
        self.storage_backoff = Duration::ZERO;
        let steer = match exit {
            Reaped::Finished { next_ready } => {
                // The end promoted the bot's next message, also when an
                // interrupt released the task's slot first. An end that
                // left nothing ready costs the service no look: at a
                // thousand bots, that look on the writer after every end
                // was most of the service loop's time.
                if next_ready {
                    self.ready_hint = true;
                }
                self.steer_wakes.remove(&turn);
                self.pool_woken.remove(&turn);
                // Before the bot's next turn can start: it starts on what
                // a `configure` during this one kept. A store refusing it
                // now leaves it for that start, which waits on it.
                kept_for_start(self.take_configure(&bot).await)?;
                return Ok(());
            }
            // A wake-up may already have claimed the turn again.
            Reaped::Paced { at, held, steer }
                if !self.active.get(&bot).is_some_and(|a| a.turn == turn) =>
            {
                if held.as_deref().is_some_and(signed_out) {
                    self.sign_ins.look();
                }
                // A pool already woke it for a place, or held turns were
                // tried again since its task began, so what held it may be
                // fixed: it goes now.
                let retried = held.is_some() && task <= self.retried;
                let at = match self.pool_woken.remove(&turn) || retried {
                    true => now_ms(),
                    false => at,
                };
                self.wakes.set(at, bot.clone(), turn);
                steer
            }
            Reaped::Paced { steer, .. } | Reaped::Parked { steer } => {
                self.pool_woken.remove(&turn);
                steer
            }
        };
        if let Some(steer) = steer {
            self.wake_for_steer(bot, turn, steer);
        }
        Ok(())
    }

    /// The list a `declare` names, found and checked once: tools are
    /// checked and named by their digest, and a digest is a list the store
    /// holds, a bot's own or a set's (`tool_list_unknown` for one no bot
    /// or set holds now), the same whether or not it is in use.
    async fn find_declared(&self, declare: &mut Option<Declare>) -> Result<()> {
        find_declared_in(&self.store, declare).await
    }

    /// Change what a bot's client chose for it (`configure`). While a turn
    /// of it runs, the change, merged over one kept before, is checked as
    /// the store would take it and kept for the turn's end, when
    /// [`Service::take_configure`] takes it; a change of `rules` alone
    /// reaches the running turn at once.
    async fn configure(
        &mut self,
        bot: String,
        bot_id: Option<i64>,
        change: Configure,
    ) -> Result<Value> {
        self.configure_for(bot, bot_id, change, None).await
    }

    /// [`Service::configure`], for `asker`: client configures run beside the
    /// run loop on `self.writing.configuring` so `kept_configure`, `inspect`,
    /// filesystem `confine`, and the SQLite writer commit never stall other
    /// bots. A switch to the other model family with history to translate
    /// hands off to [`Service::switch_pieces`] once `switch_begin` succeeds.
    async fn configure_for(
        &mut self,
        bot: String,
        bot_id: Option<i64>,
        change: Configure,
        asker: Option<lane::Asker>,
    ) -> Result<Value> {
        // Said of this change alone, before one kept goes under it.
        if change.effort.is_some() && change.model.is_none() {
            return fail_with("invalid_effort", "effort goes with model");
        }
        // The command rules alone may change while a turn runs: its
        // next round takes them, and a round already announced keeps
        // the rules it was announced under.
        let live_only = change.live_only();
        // A bot whose history is being translated takes no other change
        // until it is done; the change that switches it takes what was
        // translated.
        let prepared = self.switching.prepared.remove(&bot);
        if prepared.is_none() && self.switching.bots.contains(&bot) {
            return fail_with("bot_busy", "its history is moving to another model family");
        }
        let check_kept = !live_only && self.kept.contains(&bot);
        let store = self.store.clone();
        let providers = self.providers.clone();
        let tool_limit = self.registry.tool_count() + MAX_DECLARED;
        if let Some(asker) = asker {
            let tracked = bot.clone();
            self.writing.configuring.push(
                asker,
                tracked,
                execute_configure(
                    store, providers, tool_limit, bot, bot_id, change, live_only, check_kept,
                    prepared,
                ),
            );
            return Err(Error::new("deferred"));
        }
        let configured = Box::pin(execute_configure(
            store, providers, tool_limit, bot, bot_id, change, live_only, check_kept, prepared,
        ))
        .await?;
        self.finish_configure(configured, None).await
    }

    /// Apply a landed `configure` result's live state updates and emit its
    /// `configured` event, or start translating history for a cross-family
    /// switch.
    async fn finish_configure(
        &mut self,
        configured: Configured,
        asker: Option<lane::Asker>,
    ) -> Result<Value> {
        let Configured::Applied {
            answer,
            kin,
            live_only,
            given_rules,
            given_readable,
        } = configured
        else {
            let Configured::Translate {
                bot,
                bot_id,
                change,
                translation,
            } = configured
            else {
                unreachable!();
            };
            self.switch_pieces(bot, bot_id, *change, asker, *translation);
            return Err(Error::new("deferred"));
        };
        let name = answer["bot"].as_str().unwrap_or_default().to_owned();
        let kept_pending = answer.get("configure_pending").is_some();
        match kept_pending {
            true => self.kept.insert(name),
            false if !live_only => self.kept.remove(&name),
            false => false,
        };
        // Followers read the bot again; nothing durable to replay.
        if answer["changed"].as_array().is_some_and(|c| !c.is_empty()) {
            let name = answer["bot"].as_str().unwrap_or_default();
            // Its running turn and those of the bots it made, and
            // theirs, which go by its rules, each at its next round:
            // the walk the store made for them names them, so a
            // change costs one look per such bot and no round pays.
            if let Some(rules) = given_rules {
                for running in std::iter::once(name)
                    .chain(kin.iter().map(String::as_str))
                    .filter_map(|bot| self.active.get(bot))
                {
                    *running
                        .given_rules
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(rules.clone());
                }
            }
            if let Some(readable) = given_readable
                && let Some(running) = self.active.get(name)
            {
                *running
                    .given_readable
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(readable);
            }
            let mut event = answer.clone();
            event["event"] = json!("configured");
            event["durable"] = json!(false);
            let bot = answer["bot"].as_str().unwrap_or_default().to_owned();
            self.hub.live(&bot, event).await?;
        }
        Ok(answer)
    }
}

async fn find_declared_in(store: &Store, declare: &mut Option<Declare>) -> Result<()> {
    let list = match declare.take() {
        None => return Ok(()),
        Some(Declare::Digest(digest)) if !is_digest(&digest) => {
            return fail_with("tool_list_unknown", digest);
        }
        Some(Declare::Digest(digest)) => {
            store
                .read("tool_list", move |db| db.stored_list(&digest))
                .await?
        }
        Some(other) => other.into_list()?,
    };
    *declare = Some(Declare::Held(list));
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn execute_configure(
    store: Store,
    providers: Arc<HashMap<String, Provider>>,
    tool_limit: usize,
    bot: String,
    bot_id: Option<i64>,
    mut change: Configure,
    live_only: bool,
    check_kept: bool,
    prepared: Option<agent_runtime::store::Translation>,
) -> Result<Configured> {
    // One kept before is older: this one goes over it, and both are
    // checked as one.
    if check_kept {
        let name = bot.clone();
        let kept = store
            .read("kept_configure", move |db| {
                let id = db.identity(&name, bot_id)?;
                db.kept_configure(id)
            })
            .await?;
        if let Some(kept) = kept {
            change = change.over(serde_json::from_value(kept)?);
        }
    }
    // A model of the other family, for an idle bot with history: begin
    // translating its history a page at a time beside the run loop first.
    // Reuse the single reader-pool `inspect` below when no translation starts.
    let mut record = None;
    if prepared.is_none()
        && !live_only
        && let Some(reference) = change.model.as_deref()
    {
        let (provider, model_name) = split_model(reference)?;
        if let Some(served) = providers.get(provider) {
            let name = bot.clone();
            let inspected = store.read("inspect", move |db| db.inspect(&name)).await?;
            let to = served.family();
            if to != inspected.family()?
                && inspected.running_turn.is_none()
                && inspected.head.is_some()
            {
                // Refused before anything is written, as it would be after.
                if let Some(level) = change.effort.as_deref() {
                    served.check_effort(model_name, level)?;
                }
                let custom = custom_tools(served, &inspected);
                // Its window as the settings the same change gives will have it,
                // which the change takes before it switches. Settings it refuses
                // are refused by the change itself, with nothing translated.
                let given = match change.settings.as_ref() {
                    Some(changes) => match serde_json::to_value(&inspected.settings)? {
                        Value::Object(mut merged) => {
                            for (key, value) in changes {
                                match value {
                                    Value::Null => merged.remove(key),
                                    value => merged.insert(key.clone(), value.clone()),
                                };
                            }
                            serde_json::from_value::<Settings>(Value::Object(merged)).ok()
                        }
                        _ => None,
                    },
                    None => Some(inspected.settings.clone()),
                };
                if let Some(given) = given {
                    let limits = (given.context_bytes() as i64, given.context_items() as i64);
                    let name = bot.clone();
                    if let Some(translation) = store
                        .op("switch_begin", move |db| {
                            db.switch_begin(&name, bot_id, to, &custom, limits)
                        })
                        .await?
                    {
                        return Ok(Configured::Translate {
                            bot,
                            bot_id,
                            change: Box::new(change),
                            translation: Box::new(translation),
                        });
                    }
                }
            }
            record = Some(inspected);
        }
    }
    // A digest is found and tools checked before the change is kept,
    // so what waits holds the tools themselves.
    find_declared_in(&store, &mut change.declare).await?;
    // The tools go into what is kept only if it is kept, and then off
    // this thread: a fleet configured to the list it has pays nothing.
    // Metadata is checked first, as it is read, and is not kept raw.
    let declaring = change.declare.take();
    let metadata = (change.metadata.take())
        .map(agent_runtime::store::metadata::checked)
        .transpose()?;
    let raw = serde_json::to_value(&change)?;
    change.declare = declaring;
    let Configure {
        instructions,
        model,
        effort,
        approve,
        approve_sets,
        approver,
        approve_expire_ms,
        declare,
        sets,
        select,
        settings,
        fallback,
        compaction_instructions,
        compaction_model,
        profile,
        metadata: _,
    } = change;
    // Names, checked as names: a set or tool not held yet is kept, and
    // gives the bot nothing until it is.
    Choice {
        sets: sets.clone().flatten().unwrap_or_default(),
        select: select.clone().flatten(),
    }
    .validate()?;
    if effort.is_some() && model.is_none() {
        return fail_with("invalid_effort", "effort goes with model");
    }
    let gate = if approve.is_none()
        && approve_sets.is_none()
        && approver.is_none()
        && approve_expire_ms.is_none()
    {
        None
    } else if ungated(&approve, &approve_sets, &approver, approve_expire_ms) {
        Some(None)
    } else {
        Some(gate(
            approve,
            approve_sets,
            approver,
            approve_expire_ms,
            tool_limit,
        )?)
    };
    if let Some(Some(profile)) = &profile {
        name("profile", profile)?;
    }
    for (text, what) in [
        (instructions.as_ref(), "instructions"),
        (
            compaction_instructions.as_ref().and_then(Option::as_ref),
            "compaction_instructions",
        ),
    ] {
        if text.is_some_and(|text| text.len() > 64 * 1024) {
            return Err(Error::with(
                "instructions_limit",
                format!("{what} may be up to 65536 bytes"),
            ));
        }
    }
    let declare = declare.map(Declare::into_list).transpose()?;
    // The settings named, `sandbox` taking the rest of the
    // sandbox with it, over the bot's own.
    let mut named = Vec::new();
    let mut changes = settings.unwrap_or_default();
    // Named before a null drops one, so a reset of a setting
    // that isn't one is refused like any other.
    if let Some(unknown) =
        (changes.keys()).find(|key| !agent_runtime::store::SETTINGS.contains(&key.as_str()))
    {
        return fail_with("invalid_setting", format!("unknown setting `{unknown}`"));
    }
    if changes.contains_key("sandbox") {
        for key in agent_runtime::store::SANDBOX {
            changes.entry(key).or_insert(Value::Null);
        }
    }
    named.extend(changes.keys().cloned());
    let others = [compaction_model.as_ref(), fallback.as_ref()];
    let record = match record {
        Some(record) => Some(record),
        None if model.is_some()
            || !named.is_empty()
            || others.iter().any(|other| matches!(other, Some(Some(_)))) =>
        {
            let name = bot.clone();
            Some(store.read("inspect", move |db| db.inspect(&name)).await?)
        }
        None => None,
    };
    // What its settings will be, checked as `create` checks them,
    // on the provider it will be on.
    let given = match &record {
        Some(record) if !named.is_empty() => {
            let Value::Object(mut merged) = serde_json::to_value(&record.settings)? else {
                unreachable!("settings are an object");
            };
            for (key, value) in changes {
                match value {
                    Value::Null => merged.remove(&key),
                    value => merged.insert(key, value),
                };
            }
            let mut merged: Settings = serde_json::from_value(Value::Object(merged))
                .map_err(|error| Error::with("invalid_setting", error.to_string()))?;
            merged.validate()?;
            // Checking for a sandbox and resolving folders touch
            // the filesystem: off the runtime thread, and only
            // when the sandbox changes, so a folder gone since
            // fails no other setting.
            let sandboxed = (agent_runtime::store::SANDBOX.iter().chain(&["readable"]))
                .any(|key| named.iter().any(|name| name == key));
            if sandboxed {
                merged = tokio::task::spawn_blocking(move || {
                    confine(&mut merged, true).map(|()| merged)
                })
                .await
                .map_err(|_| Error::new("sandbox_unavailable"))??;
            }
            Some(merged)
        }
        _ => None,
    };
    // A model of the other family moves the bot's history into that
    // family's encoding (`switch_family`). A summarizer or a fallback
    // must be of the family the bot will be in, as they are sent its
    // items as they are.
    let mut switch = None;
    let model = match &record {
        Some(record) => {
            let reference = model.as_deref();
            let (provider, name) = match reference {
                Some(reference) => split_model(reference)?,
                None => (record.provider.as_str(), record.model.as_str()),
            };
            let served = providers
                .get(provider)
                .ok_or(Error::with("provider_unavailable", provider.to_owned()))?;
            let family = served.family();
            if family != record.family()? {
                switch = Some((family, custom_tools(served, record)));
            }
            turn::shaped(served, given.as_ref().unwrap_or(&record.settings))?;
            if let Some(level) = &effort {
                served.check_effort(name, level)?;
            }
            for reference in others.into_iter().flatten().flatten() {
                let (other, _) = split_model(reference)?;
                let known = providers
                    .get(other)
                    .ok_or(Error::with("provider_unavailable", other.to_owned()))?;
                if known.family() != family {
                    return fail_with("provider_family_mismatch", reference.clone());
                }
            }
            reference.map(|_| (provider.to_owned(), name.to_owned()))
        }
        None => None,
    };
    // Rules given reach turns running now, its own (which only
    // a change of rules alone may meet) and its kin's.
    let given_rules = (named.iter().any(|key| key == "rules"))
        .then_some(given.as_ref())
        .flatten()
        .map(|given| {
            Arc::new(agent_runtime::rules::Rules::new(
                given.rules.clone().unwrap_or_default(),
            ))
        });
    // So do the folders it reads again, its own alone.
    let given_readable = (named.iter().any(|key| key == "readable"))
        .then_some(given.as_ref())
        .flatten()
        .map(|given| given.readable.clone());
    // Rules or folders given with more while a turn runs reach it at
    // once, as they do alone, once the whole change is checked; the
    // rest is kept.
    let live_named: Vec<String> = (named.iter())
        .filter(|key| LIVE.contains(&key.as_str()))
        .cloned()
        .collect();
    let live = (!live_named.is_empty()).then(|| given.clone()).flatten();
    let mut rest = raw.clone();
    if let Some(fields) = rest.as_object_mut() {
        fields.remove("metadata");
    }
    if let Some(settings) = rest.get_mut("settings").and_then(Value::as_object_mut) {
        for key in LIVE {
            settings.remove(key);
        }
        if settings.is_empty()
            && let Some(fields) = rest.as_object_mut()
        {
            fields.remove("settings");
        }
    }
    let bot_name = bot.clone();
    let (answer, kin) = store
        // All of it or none: a write refused partway leaves the bot
        // as it was, and what was kept still kept.
        .op("configure", move |db| {
            db.atomic(move |db| {
                let id = db.identity(&bot, bot_id)?;
                // While a turn runs, a parked one too, which reads the bot
                // again when it resumes, the change is kept for its end:
                // checked as the store would take it, then undone.
                let running = match live_only {
                    true => None,
                    false => db.inspect(&bot)?.running_turn,
                };
                let kept_tools = declare.clone();
                let trial = running.is_some();
                // No turn reads it, so it is made now, while one runs too.
                let held = match &metadata {
                    Some(changes) => db.set_metadata(id, changes)?,
                    None => None,
                };
                let write = move |db: &mut agent_runtime::store::Database| {
                    let mut changed: Vec<String> = Vec::new();
                    // What it follows first, so a gate given with it is
                    // checked against the tools it will have.
                    if (sets.is_some() || select.is_some())
                        && db.set_choice(
                            &bot_name,
                            Some(id),
                            sets.as_ref().map(Option::as_deref),
                            select.as_ref().map(Option::as_ref),
                        )?
                    {
                        changed.push("choice".into());
                    }
                    // Then the changes that may be refused here.
                    if let Some(gate) = gate
                        && db.set_gate(&bot_name, Some(id), gate, declare.as_ref())?
                    {
                        changed.push("gates".into());
                    }
                    let mut kin = Vec::new();
                    if let Some(given) = &given {
                        let (set, of_kin) =
                            db.set_settings_of_kin(&bot_name, Some(id), &named, given)?;
                        changed.extend(set);
                        kin = of_kin;
                    }
                    match (&model, &switch) {
                        // Kept for the running turn's end, which takes
                        // it as this does: checked above.
                        (Some(_), Some(_)) if trial => changed.push("model".into()),
                        (Some((provider, name)), Some((family, custom))) => {
                            let switched = db.switch_family(
                                &bot_name,
                                Some(id),
                                &agent_runtime::store::Switch {
                                    provider,
                                    model: name,
                                    effort: effort.as_deref(),
                                    family: *family,
                                    custom: custom.clone(),
                                },
                                prepared,
                            )?;
                            if let Some(switched) = switched {
                                changed.push("model".into());
                                changed.push("family".into());
                                changed.extend(
                                    (switched["changed"].as_array().into_iter().flatten())
                                        .filter_map(Value::as_str)
                                        .map(String::from),
                                );
                            }
                        }
                        (Some((provider, name)), None) => {
                            if db.set_model(
                                &bot_name,
                                Some(id),
                                provider,
                                name,
                                effort.as_deref(),
                            )? {
                                changed.push("model".into());
                            }
                        }
                        (None, _) => {}
                    }
                    if let Some(instructions) = instructions
                        && db.set_instructions(&bot_name, Some(id), &instructions)?
                    {
                        changed.push("instructions".into());
                    }
                    if let Some(declare) = &declare
                        && db.set_declared(&bot_name, Some(id), declare)?
                    {
                        changed.push("declared".into());
                    }
                    if let Some(fallback) = &fallback
                        && db.set_fallback(&bot_name, Some(id), fallback.as_deref())?
                    {
                        changed.push("fallback".into());
                    }
                    changed.extend(
                        db.set_compaction(
                            &bot_name,
                            Some(id),
                            compaction_instructions.as_ref().map(Option::as_deref),
                            compaction_model.as_ref().map(Option::as_deref),
                        )?
                        .into_iter()
                        .map(String::from),
                    );
                    if let Some(profile) = &profile
                        && db.set_profile(&bot_name, Some(id), profile.as_deref())?
                    {
                        changed.push("profile".into());
                    }
                    Ok((changed, kin))
                };
                let (mut answer, mut changed, kin) = match running {
                    Some(turn) => {
                        db.trial(write)?;
                        let (changed, kin) = match &live {
                            Some(given) => {
                                db.set_settings_of_kin(&bot, Some(id), &live_named, given)?
                            }
                            None => (Vec::new(), Vec::new()),
                        };
                        let mut rest = rest;
                        if let Some(tools) = &kept_tools {
                            rest["declare"] = serde_json::to_value(tools)?;
                        }
                        let kept = match rest.as_object().is_some_and(serde_json::Map::is_empty) {
                            true => json!({"bot":bot,"bot_id":id}),
                            false => db.keep_configure(&bot, id, turn, &rest)?,
                        };
                        (kept, changed, kin)
                    }
                    None => {
                        let (changed, kin) = write(db)?;
                        // What was kept is taken with it; a change of rules
                        // or folders alone lets go only of the older ones
                        // kept.
                        db.taken_configure(id, live_only.then_some(&live_named[..]))?;
                        (json!({"bot":bot,"bot_id":id}), changed, kin)
                    }
                };
                if let Some(held) = held {
                    changed.push("metadata".into());
                    answer["metadata"] = held;
                }
                answer["changed"] = json!(changed);
                Ok((answer, kin))
            })
        })
        .await?;
    Ok(Configured::Applied {
        answer,
        kin,
        live_only,
        given_rules,
        given_readable,
    })
}

impl Service {
    /// Translate a switch's pages beside the run loop, each its own store
    /// job, then hand the change back to the run loop ([`SwitchDone`]).
    fn switch_pieces(
        &mut self,
        bot: String,
        bot_id: Option<i64>,
        change: Configure,
        asker: Option<lane::Asker>,
        translation: agent_runtime::store::Translation,
    ) {
        self.switching.bots.insert(bot.clone());
        let (store, done) = (self.store.clone(), self.switching.done.clone());
        self.retention.spawn(carry(async move {
            let mut translation = translation;
            let translation = loop {
                match store
                    .op("switch_piece", move |db| {
                        let done = db.switch_piece(&mut translation)?;
                        Ok((translation, done))
                    })
                    .await
                {
                    Ok((written, true)) => break Ok(written),
                    Ok((written, false)) => translation = written,
                    Err(error) => break Err(error),
                }
            };
            let _ = done.send(SwitchDone {
                bot,
                bot_id,
                change,
                asker,
                translation,
            });
        }));
    }

    /// A switch's history is all written, or its translation failed: the
    /// change is taken with it, and its asker answered. A translation no
    /// change took is let go, and the bot's turns go on.
    async fn switched(&mut self, done: SwitchDone) -> Result<()> {
        let SwitchDone {
            bot,
            bot_id,
            change,
            asker,
            translation,
        } = done;
        let held = translation.as_ref().ok().map(|t| t.bot_id());
        let result = match translation {
            Ok(translation) => {
                self.switching.prepared.insert(bot.clone(), translation);
                match asker {
                    Some(_) => self.configure_for(bot.clone(), bot_id, change, None).await,
                    None => self.take_configure(&bot).await.map(|()| Value::Null),
                }
            }
            Err(error) => Err(error),
        };
        self.switching.prepared.remove(&bot);
        self.switching.bots.remove(&bot);
        // One no change took lets its bot go on at once; what it wrote is
        // freed a page per store job, beside the run loop.
        let name = bot.clone();
        let released = self
            .store
            .op("switch_release", move |db| {
                let id = match held {
                    Some(id) => id,
                    None => db.identity(&name, bot_id)?,
                };
                db.switch_release(id)
            })
            .await;
        match released {
            Err(error) if error.code == "storage_error" => return Err(error),
            Ok(true) => {
                let store = self.store.clone();
                self.retention.spawn(async move {
                    let _ = reclaim(&store).await;
                });
            }
            _ => {}
        }
        self.ready_hint = true;
        if let Some(asker) = asker {
            self.retention.spawn(async move {
                retention_reply(asker.session, &asker.output, asker.id, result).await;
            });
        } else if let Err(error) = result
            && error.code == "storage_error"
        {
            return Err(error);
        }
        Ok(())
    }

    /// Take the `configure` kept for `bot` once no turn of it runs, as
    /// `configure` takes one; one still running keeps it. One that can no
    /// longer be taken (its model gone from the config, say) is let go,
    /// with a durable `configure_failed` saying why. A store that refuses
    /// writes leaves it kept and answers `storage_error`: no turn of the
    /// bot starts until it is taken.
    async fn take_configure(&mut self, bot: &str) -> Result<()> {
        // A turn still running keeps it, unchecked: what it would be
        // checked against may yet change before the turn ends. One whose
        // task has not begun its end needs no look, so a steer kept for
        // the end costs the submissions after it nothing; once the end is
        // committing, the store says.
        if !self.kept.contains(bot)
            || self.active.get(bot).and_then(Active::running).is_some()
            || self.writing.configuring.contains(bot)
        {
            return Ok(());
        }
        // Its history is being translated for it: it is taken once it is.
        if self.switching.bots.contains(bot) && !self.switching.prepared.contains_key(bot) {
            return Ok(());
        }
        let name = bot.to_owned();
        match (self.store)
            .op("configure_running", move |db| {
                let record = db.inspect(&name)?;
                Ok((
                    record.running_turn.is_some(),
                    record.configure_pending.is_some(),
                ))
            })
            .await
        {
            Ok((true, _)) => return Ok(()),
            Ok((false, true)) => {}
            // Noted for a steer that kept nothing after all.
            Ok((false, false)) => {
                self.kept.remove(bot);
                return Ok(());
            }
            Err(error) if error.code == "bot_not_found" => {
                self.kept.remove(bot);
                return Ok(());
            }
            Err(error) => return Err(error),
        }
        match self
            .configure(bot.to_owned(), None, Configure::default())
            .await
        {
            Ok(_) => Ok(()),
            // Its history is being translated: it is taken once it is. One
            // whose history changed meanwhile is translated afresh at the
            // next start.
            Err(error) if matches!(error.code.as_str(), "deferred" | "switch_stale") => Ok(()),
            Err(error) if error.code == "storage_error" => Err(error),
            Err(error) if error.code == "bot_not_found" => {
                self.kept.remove(bot);
                Ok(())
            }
            Err(error) => {
                self.kept.remove(bot);
                let name = bot.to_owned();
                match self
                    .store
                    .op("configure_failed", move |db| {
                        db.configure_failed(&name, &error)
                    })
                    .await
                {
                    Err(error) if error.code == "storage_error" => {
                        self.kept.insert(bot.to_owned());
                        Err(error)
                    }
                    failed => failed,
                }
            }
        }
    }

    /// Answer `read` from the observation lane, beside the run loop; the
    /// session's next request waits for it.
    fn observe<T: Into<output::Reply>>(
        &mut self,
        session: u64,
        output: &Output,
        id: Value,
        read: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Result<Value> {
        let output = output.clone();
        self.lane.observe(
            lane::Asker {
                session,
                output,
                id,
            },
            read,
        );
        Err(Error::new("deferred"))
    }

    /// Stop `bot`'s turn `turn`: a running one is cancelled, a message in
    /// line withdrawn, a parked turn ended here. Answers the turn's view,
    /// with whether the stop was asked for, or how it had already ended.
    /// Interrupt the turn `bot` runs, whether a task runs it or it is
    /// parked, as [`Service::interrupt`] interrupts a named one. With none,
    /// nothing changes: the answer says so with `running_turn: null`.
    async fn interrupt_running(&mut self, bot: String) -> Result<Value> {
        let turn = match self.active.get(&bot) {
            Some(active) => Some(active.turn),
            None => self.inspect_ordered(&bot).await?.running_turn,
        };
        match turn {
            Some(turn) => self.interrupt(bot, turn).await,
            None => Ok(json!({"bot":bot,"running_turn":null,"interrupt_requested":false})),
        }
    }
    async fn interrupt(&mut self, bot: String, turn: i64) -> Result<Value> {
        let store = &self.store;
        // The reply is the turn view: as it stood when the interrupt
        // was requested, or its final state when it had already ended.
        let reader = store.clone();
        let view = |store: &Store, bot: String, requested: bool| {
            let store = store.clone();
            async move {
                // On the writer, which has seen the end it just recorded.
                let mut view = store
                    .op("turn_view", move |db| db.turn_view(&bot, turn))
                    .await?;
                view["interrupt_requested"] = json!(requested);
                Ok(view)
            }
        };
        if let Some(active) = self.active.get(&bot).filter(|a| a.turn == turn) {
            if active.cancel(turn::INTERRUPTED) {
                return view(&reader, bot, true).await;
            }
            // The task exited but its JoinSet result has not been reaped.
            // Release its slot; the result still gets checked by the loop.
            self.active.remove(&bot);
        }
        let check = bot.clone();
        let status = store
            .op("turn_status", move |db| db.turn_status(&check, turn))
            .await?;
        match status.as_str() {
            // A message in line has no task either; withdraw it.
            "queued" | "ready" | "attached" => {
                self.end_queued(bot.clone(), turn, Error::new(turn::INTERRUPTED))
                    .await?;
                return view(&reader, bot, true).await;
            }
            // Repeating an interrupt, or one that crossed the turn's
            // own end, finds it ended and says how; a message
            // another turn took in is that turn's now.
            "completed" | "failed" | "interrupted" | "withdrawn" | "taken" => {
                return view(&reader, bot, false).await;
            }
            _ => {}
        }
        // Refusals say what the bot is running and where the named
        // turn stands.
        let stale = |running: Option<i64>| {
            Error::with(
                "stale_turn",
                match running {
                    Some(running) if running == turn => format!("turn {turn} is starting"),
                    Some(running) => format!("{bot} is running turn {running}, not {turn}"),
                    None => format!("{bot} is running no turn"),
                },
            )
            .facts(json!({"running_turn":running,"status":status}))
        };
        if let Some(active) = self.active.get(&bot) {
            return Err(stale(Some(active.turn)));
        }
        // A parked turn has no task; confirm durable state and end it.
        let check = bot.clone();
        let state = store.op("inspect", move |db| db.inspect(&check)).await?;
        if state.running_turn != Some(turn)
            || (state.status != "waiting" && state.status != "paced")
        {
            return Err(stale(state.running_turn));
        }
        let name = bot.clone();
        let next_ready = store
            .op_pruning("finish", name.clone(), move |db| {
                turn::Finished::record(db, &name, turn, Some(&Error::new(turn::INTERRUPTED)), false)
            })
            .await?;
        // Only once the end commits: a refused one leaves the turn
        // parked, and its wait or lapse must still wake it.
        self.handles.forget(Waiter::Turn(turn));
        self.wakes.cancel(turn);
        self.steer_wakes.remove(&turn);
        if next_ready {
            self.ready_hint = true;
        }
        // It ended here, with no task to finish: what a `configure`
        // kept for its end is taken now.
        kept_for_start(self.take_configure(&bot).await)?;
        view(&reader, bot, true).await
    }

    /// Hand a client's write to the store from its own task, answered from
    /// the run loop once it lands; the session's next request waits for it.
    fn write(
        &mut self,
        session: u64,
        output: &Output,
        id: Value,
        then: Then,
        write: impl Future<Output = Written> + Send + 'static,
    ) -> Result<Value> {
        match &then {
            Then::Stepped(..) => self.writing.announcing += 1,
            Then::Answered {
                turn,
                answering: Some(call_id),
                ..
            } => self.answering_call(*turn, call_id),
            _ => {}
        }
        let output = output.clone();
        let write = carry(write);
        (self.writing.lane).write(session, Write { output, id, then }, write);
        Err(Error::new("deferred"))
    }

    /// A client's write landed: do what its commit allows, as the serial
    /// path did after its store call, and give its reply, or none for a
    /// step left waiting on its gates.
    fn written(&mut self, then: Then, done: Option<Written>) -> Option<Result<Value>> {
        match (then, done) {
            (Then::Reply, Some(Written::Value(result))) => Some(result),
            (Then::Taken, Some(Written::Value(Ok(reply)))) => Some(self.release(reply)),
            (Then::Taken, Some(Written::Value(Err(error)))) => Some(Err(error)),
            // Held by the worker or durable by now; only then does the turn
            // look for it.
            (
                Then::Answered {
                    bot,
                    turn,
                    answering,
                    ..
                },
                Some(Written::Answered(result)),
            ) => {
                if let Some(call_id) = answering {
                    self.answered_call(turn, call_id);
                }
                Some(result.map(|answered| {
                    if let Some(notify) = answered.notify {
                        notify.notify_one();
                    }
                    if answered.resume {
                        self.handles.wake(bot, turn);
                    }
                    self.check_lifted(answered.lifted.into_iter().collect());
                    if let Some((call_id, result)) = answered.called {
                        self.call_answered_to_command(turn, call_id, Ok(result));
                    }
                    answered.reply
                }))
            }
            (Then::Stepped(stepping, lifts), Some(Written::Stepped(result))) => {
                self.writing.announcing -= 1;
                let reply = match result {
                    Ok(Stepped {
                        step:
                            Step::Pending {
                                approval,
                                expires_ms,
                            },
                        notify,
                        wake,
                        ..
                    }) => {
                        self.handles.step_lapses(approval, expires_ms);
                        // The call now waits on a verdict: a steer waiting
                        // for its turn lifts it.
                        if let Some(notify) = notify {
                            notify.notify_one();
                        }
                        if wake {
                            self.handles.wake(stepping.bot.clone(), stepping.turn);
                        }
                        // Decided, or let go by a lifted pause, before it
                        // landed: checked now, as it would have been.
                        let missed =
                            self.writing.unclaimed.remove(&approval) || lifts != self.writing.lifts;
                        self.stepping.insert(approval, *stepping);
                        if missed {
                            self.check_steps(vec![approval], false);
                        }
                        // Answered from the run loop once the step is decided.
                        None
                    }
                    Ok(stepped) => {
                        let reply =
                            settle_step(&self.handles, &stepping.bot, stepping.turn, stepped)
                                .expect("a decided step");
                        if reply["decision"] == "allow" {
                            Some(self.release(reply))
                        } else {
                            Some(Ok(reply))
                        }
                    }
                    Err(error) => Some(Err(error)),
                };
                if self.writing.announcing == 0 {
                    self.writing.unclaimed.clear();
                }
                reply
            }
            (Then::Called(..), Some(Written::Value(result))) => Some(result),
            (then, _) => {
                match then {
                    Then::Stepped(..) => self.writing.announcing -= 1,
                    Then::Answered {
                        turn,
                        answering: Some(call_id),
                        ..
                    } => self.answered_call(turn, call_id),
                    _ => {}
                }
                Some(Err(Error::new("write_failed")))
            }
        }
    }

    /// A write that lets its client start work, landed. Whatever holds
    /// the daemon waits for the writes on their way before it is taken up,
    /// so only a stop by signal can come between: then nothing starts.
    fn release(&self, reply: Value) -> Result<Value> {
        match self.held() {
            None => Ok(reply),
            Some(held) => fail_with(held, "nothing starts while the daemon is held"),
        }
    }

    #[cfg(test)]
    async fn dispatch(
        &mut self,
        command: Command,
        session: u64,
        output: &Output,
        id: Value,
        bound: Bound,
    ) -> Result<Value> {
        let mut request = Request {
            id,
            command,
            workspace_error: None,
        };
        request.resolve_workspace();
        self.dispatch_request(request, session, output, bound).await
    }

    /// Answer `request`, its store jobs carrying the bot it names and its
    /// session's program, for their entries in `stats` if they are slow.
    async fn dispatch_request(
        &mut self,
        request: Request,
        session: u64,
        output: &Output,
        bound: Bound,
    ) -> Result<Value> {
        let who = self.asked(&request.command, output);
        let answer = self.answer_request(request, session, output, bound);
        agent_runtime::store::asked_by(who, answer).await
    }
    /// Who asks for `command`'s store jobs: the bot it names and the
    /// program of the session it came from.
    fn asked(&self, command: &Command, output: &Output) -> agent_runtime::store::Who {
        agent_runtime::store::Who {
            bot: command.bot().map(Into::into),
            program: Some(self.commands.shared_name(output.program())),
            priority: output.priority(),
        }
    }

    async fn answer_request(
        &mut self,
        request: Request,
        session: u64,
        output: &Output,
        bound: Bound,
    ) -> Result<Value> {
        let Request {
            id,
            command,
            workspace_error,
        } = request;
        let store = &self.store;
        match command {
            Command::Create {
                bot,
                workspace: path,
                model,
                instructions,
                effort,
                budget_tokens,
                budget_counts,
                tools,
                created_by,
                created_by_id,
                compaction_instructions,
                compaction_model,
                fallback,
                approve,
                approve_sets,
                approver,
                approve_expire_ms,
                mut settings,
                declare,
                sets,
                select,
                request_id,
                starts_line,
                profile,
                metadata,
            } => {
                let metadata = metadata
                    .map(agent_runtime::store::metadata::checked)
                    .transpose()?;
                Choice {
                    sets: sets.clone().unwrap_or_default(),
                    select: select.clone().flatten(),
                }
                .validate()?;
                if budget_tokens == Some(0) {
                    return fail_with("invalid_budget", "budget_tokens must be at least 1");
                }
                let budget_counts = counts(budget_tokens, budget_counts)?;
                if let Some(key) = &request_id {
                    name("request_id", key)?;
                }
                // `approve: []` alone asks for no gate: a root bot has none,
                // and a bot made by another, which keeps its creator's, is
                // refused rather than given them unasked.
                let ungated = ungated(&approve, &approve_sets, &approver, approve_expire_ms);
                let gate = match ungated {
                    true => None,
                    false => gate(
                        approve,
                        approve_sets,
                        approver,
                        approve_expire_ms,
                        self.registry.tool_count() + MAX_DECLARED,
                    )?,
                };
                name("bot", &bot)?;
                if let Some(creator) = &created_by {
                    name("created_by", creator)?;
                }
                if let Some(profile) = &profile {
                    name("profile", profile)?;
                }
                let path = workspace_error.map_or(Ok(path), Err)?;
                // The daemon supplies no agent behavior: who creates a bot
                // says what it runs and what it is told, and the bot keeps both.
                let reference = model.ok_or(Error::new("model_required"))?;
                let (provider, model) = split_model(&reference)?;
                let served = self
                    .providers
                    .get(provider)
                    .ok_or(Error::with("provider_unavailable", provider))?;
                let family = served.family();
                // What its family refuses, such as an Anthropic output bound
                // with no room for thinking, is refused before the bot exists.
                settings.validate()?;
                turn::shaped(served, &settings)?;
                // Checking for a sandbox and resolving folders touch the
                // filesystem: off the runtime thread.
                let settings = tokio::task::spawn_blocking(move || {
                    confine(&mut settings, false).map(|()| settings)
                })
                .await
                .map_err(|_| Error::new("sandbox_unavailable"))??;
                if let Some(level) = &effort {
                    served.check_effort(model, level)?;
                }
                let instructions = instructions.ok_or(Error::new("instructions_required"))?;
                if instructions.len() > 64 * 1024 {
                    return fail_with(
                        "instructions_limit",
                        "instructions may be up to 65536 bytes",
                    );
                }
                let tools = tools.ok_or(Error::new("tools_required"))?;
                self.registry.validate(&tools)?;
                // Search is the provider's to offer; one that offers none
                // says so rather than leave the bot without it unawares.
                if tools.iter().any(|tool| tool == "web_search")
                    && served.search(model) == agent_runtime::provider::Search::None
                {
                    return fail_with(
                        "web_search_unavailable",
                        format!("{provider} offers no web search"),
                    );
                }
                let mut declare = declare;
                self.find_declared(&mut declare).await?;
                let declare = declare.map(Declare::into_list).transpose()?;
                if compaction_instructions
                    .as_ref()
                    .is_some_and(|text| text.len() > 64 * 1024)
                {
                    return fail_with(
                        "instructions_limit",
                        "compaction_instructions may be up to 65536 bytes",
                    );
                }
                // The summarizer must speak the bot's family: its items are
                // stored in that encoding and go to the summarizer as they are.
                // So must a fallback, which is sent the same request.
                for reference in compaction_model.iter().chain(&fallback) {
                    let (other, _) = split_model(reference)?;
                    let known = self
                        .providers
                        .get(other)
                        .ok_or(Error::with("provider_unavailable", other))?;
                    if known.family() != family {
                        return fail_with("provider_family_mismatch", reference.clone());
                    }
                }
                let (provider, model) = (provider.to_owned(), model.to_owned());
                let follower = (bound.events.packets > 0).then(|| bot.clone());
                let answer = store
                    .queue("create", move |db| {
                        if ungated {
                            db.ungated_under(
                                &bot,
                                request_id.as_deref(),
                                created_by.as_deref(),
                                created_by_id,
                            )?;
                        }
                        let (created, event) = db.create(
                            &bot,
                            path.as_deref(),
                            Binding {
                                provider: &provider,
                                family,
                                model: &model,
                                instructions: &instructions,
                                effort: effort.as_deref(),
                                budget_tokens,
                                budget_counts,
                                tools: &tools,
                                created_by: created_by.as_deref(),
                                created_by_id,
                                compaction_instructions: compaction_instructions.as_deref(),
                                compaction_model: compaction_model.as_deref(),
                                fallback: fallback.as_deref(),
                                gate: gate.as_ref(),
                                settings: *settings,
                                declared: declare.as_ref(),
                                sets: sets.as_deref(),
                                select: select.as_ref().map(Option::as_ref),
                                request_id: request_id.as_deref(),
                                starts_line,
                                profile: profile.as_deref(),
                                metadata: metadata.as_ref(),
                            },
                        )?;
                        let cursor = event.as_ref().and_then(|e| e["cursor"].as_i64());
                        let mut created = serde_json::to_value(created)?;
                        created["duplicate"] = json!(event.is_none());
                        Ok((created, cursor))
                    })
                    .await?;
                self.admissions.push_back(Admission {
                    session,
                    output: output.clone(),
                    id,
                    bound,
                    pending: Pending::Create {
                        bot: follower,
                        answer,
                        answered: None,
                    },
                });
                Err(Error::new("deferred"))
            }
            Command::Turns {
                bot,
                after,
                before,
                limit,
                newest,
            } => {
                let reader = store.reader();
                self.observe(session, output, id, async move {
                    (reader.read("turns", move |db| {
                        db.turns(&bot, after, before, limit.unwrap_or(64), newest)
                    }))
                    .await
                })
            }
            Command::Messages {
                bot,
                after,
                before,
                since_ms,
                until_ms,
                from,
                limit,
                newest,
                waiting,
                words,
            } => {
                let reader = store.reader();
                self.observe(session, output, id, async move {
                    (reader.read("messages", move |db| {
                        db.messages(&agent_runtime::store::Messages {
                            bot: &bot,
                            after,
                            before,
                            since_ms,
                            until_ms,
                            from,
                            limit: limit.unwrap_or(64),
                            newest,
                            waiting,
                            words,
                        })
                    }))
                    .await
                })
            }

            Command::Usage {
                name,
                since_ms,
                until_ms,
                names,
                bucket_ms,
                limit,
            } => {
                let reader = store.reader();
                self.observe(session, output, id, async move {
                    (reader.read("usage", move |db| {
                        db.usage(&agent_runtime::store::UsageQuery {
                            name: name.as_deref(),
                            names: names.as_deref(),
                            since_ms,
                            until_ms,
                            bucket_ms,
                            limit: limit.unwrap_or(64),
                        })
                    }))
                    .await
                })
            }
            Command::Close {
                bot,
                bot_id,
                if_completed_turn,
                names,
                no_turn_since_ms,
                after,
                limit,
                by,
            } => {
                let at = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis() as i64);
                // `*`, every bot, is a pattern too.
                let pattern =
                    (bot.as_deref()).is_some_and(|bot| bot == hub::ALL || hub::is_pattern(bot));
                let one = bot.is_some() && !pattern;
                let selector = || {
                    fail_with(
                        "invalid_close_selector",
                        "close takes a bot (a name optionally pinned by bot_id, required with \
                         if_completed_turn, or a GLOB pattern with no_turn_since_ms, after \
                         and limit) or names",
                    )
                };
                if bot.is_some() == names.is_some()
                    || (bot_id.is_some() && !one)
                    || (if_completed_turn.is_some() && bot_id.is_none())
                    || (!pattern
                        && (no_turn_since_ms.is_some() || after.is_some() || limit.is_some()))
                {
                    return selector();
                }
                let mut answer = match (bot, names) {
                    (Some(name), None) if !pattern => {
                        // One bot by name: one not there, or outside the
                        // caller's tree, is refused outright.
                        let answer = store
                            .op("close", move |db| {
                                use agent_runtime::store::Closing;
                                if let (Some(id), Some(turn)) = (bot_id, if_completed_turn) {
                                    return db.close_all(
                                        &Closing::Completed {
                                            name: &name,
                                            id,
                                            turn,
                                        },
                                        by,
                                        at,
                                    );
                                }
                                if bot_id.is_some() {
                                    db.identity(&name, bot_id)?;
                                }
                                db.close_all(&Closing::Names(&[name]), by, at)
                            })
                            .await?;
                        if let Some(refused) = answer["refused"].get(0) {
                            let code = refused["error"].as_str().unwrap_or("not_permitted");
                            return Err(match refused["message"].as_str() {
                                Some(message) => Error::with(code, message),
                                None => Error::new(code),
                            });
                        }
                        answer
                    }
                    (Some(pattern), None) => {
                        let (after, limit) = (after.unwrap_or_default(), limit.unwrap_or(64));
                        store
                            .op("close", move |db| {
                                let closing = agent_runtime::store::Closing::Pattern {
                                    pattern: &pattern,
                                    no_turn_since_ms,
                                    after: &after,
                                    limit,
                                };
                                db.close_all(&closing, by, at)
                            })
                            .await?
                    }
                    (None, Some(names)) => {
                        store
                            .op("close", move |db| {
                                db.close_all(&agent_runtime::store::Closing::Names(&names), by, at)
                            })
                            .await?
                    }
                    _ => return selector(),
                };
                // The turn each ran as it was marked stops, as `interrupt`
                // stops it; one that ended meanwhile stopped nothing. A bot
                // closing itself is marked, and the turn asking runs on.
                for closed in answer["closed"].as_array_mut().into_iter().flatten() {
                    let (Some(name), Some(turn)) =
                        (closed["bot"].as_str(), closed["running_turn"].as_i64())
                    else {
                        continue;
                    };
                    if by.is_some() && closed["bot_id"].as_i64() == by {
                        continue;
                    }
                    // A stop that failed leaves the turn parked, to wake
                    // again: one bot asked for by name is refused with the
                    // failure, and each of many says it.
                    match self.interrupt(name.to_owned(), turn).await {
                        Ok(view) if view["interrupt_requested"] == true => {
                            closed["stopped_turn"] = json!(turn);
                        }
                        Ok(_) => {}
                        Err(error) if one => return Err(error),
                        Err(error) => {
                            closed["stop_failed"] =
                                json!({"turn": turn, "error": error.code, "message": error.detail});
                        }
                    }
                }
                Ok(answer)
            }
            Command::Delete { bot, bot_id } => {
                if let Some(id) = bot_id {
                    let name = bot.clone();
                    // A read: what is committed says whether the identity
                    // went, and the deletion checks it again as it starts.
                    let gone = store.read("gone", move |db| db.gone(&name, id));
                    if gone.await? {
                        return Ok(json!({"bot":bot,"bot_id":id,"duplicate":true,
                            "turns":0,"events":0,"nodes":0}));
                    }
                }
                if let Some(turn) = self.active.get(&bot).and_then(Active::running) {
                    return Err(Error::with(
                        "bot_busy",
                        format!("turn {turn} of {bot} is running"),
                    )
                    .facts(json!({"running_turn":turn})));
                }
                // A summary its last turn started comes to nothing, so a
                // bot made later under the name cannot take it in.
                turn::drop_ahead(&self.aheads, &bot);
                // One bounded piece per job, on a task of its own, so other
                // bots' requests and commits interleave with a large deletion
                // instead of waiting behind this loop; the bot refuses work
                // from the first piece. The response is sent when it is done.
                let name = bot.clone();
                // Capture identity before spawning, but leave artifact deletion
                // off the dispatch path so other clients are not held behind it.
                // A named identity was just found under this name.
                let bot_id = match bot_id {
                    Some(id) => id,
                    None => {
                        store
                            .op("inspect", move |db| Ok(db.inspect(&name)?.bot_id))
                            .await?
                    }
                };
                let (store, output) = (store.clone(), output.clone());
                let providers = self.providers.clone();
                let daemon = self.registry.daemon().clone();
                self.retention.spawn(carry(async move {
                    let result = delete_pieces(store, providers, daemon, bot, bot_id, None).await;
                    retention_reply(session, &output, id, result).await;
                }));
                Err(Error::new("deferred"))
            }
            Command::Prune { bot, keep_turns } => {
                // Pieces of turns, oldest first, each its own job, on a task
                // of its own for the same reason as deletion.
                let name = bot.clone();
                let bot_id = store
                    .op("identity", move |db| db.identity(&name, None))
                    .await?;
                let (store, output) = (store.clone(), output.clone());
                self.retention.spawn(carry(async move {
                    let result = async {
                        let mut after = 0;
                        let mut events = 0;
                        loop {
                            let name = bot.clone();
                            let piece = store
                                .op_pruning("prune", name.clone(), move |db| {
                                    db.prune_piece(
                                        &name,
                                        bot_id,
                                        keep_turns,
                                        after,
                                        agent_runtime::store::Database::RETENTION_PIECE,
                                    )
                                })
                                .await?;
                            events += piece["events"].as_i64().unwrap_or(0);
                            match piece["next_after"].as_i64() {
                                Some(next) => after = next,
                                None => {
                                    return Ok(json!({"events":events,
                                        "pruned_cursor":piece["pruned_cursor"]}));
                                }
                            }
                        }
                    }
                    .await;
                    retention_reply(session, &output, id, result).await;
                }));
                Err(Error::new("deferred"))
            }
            Command::Configure {
                bot,
                bot_id,
                instructions,
                model,
                effort,
                approve,
                approve_sets,
                approver,
                approve_expire_ms,
                declare,
                sets,
                select,
                settings,
                fallback,
                compaction_instructions,
                compaction_model,
                profile,
                metadata,
            } => {
                let change = Configure {
                    instructions,
                    model,
                    effort,
                    approve,
                    approve_sets,
                    approver,
                    approve_expire_ms,
                    declare,
                    sets,
                    select,
                    settings,
                    fallback,
                    compaction_instructions,
                    compaction_model,
                    profile,
                    metadata,
                };
                let asker = lane::Asker {
                    session,
                    output: output.clone(),
                    id: id.clone(),
                };
                self.configure_for(bot, bot_id, change, Some(asker)).await
            }
            Command::Compact { bot, bot_id } => {
                let name = bot.clone();
                let answer = store
                    .op("request_compaction", move |db| {
                        let id = db.identity(&name, bot_id)?;
                        let record = db.inspect(&name)?;
                        if record.compaction_instructions.is_none() {
                            return fail_with(
                                "compaction_unavailable",
                                format!("{name} was created without compaction instructions"),
                            );
                        }
                        let requested = db.request_compaction(&name, Some(id), true)?;
                        Ok(
                            json!({"bot":name,"bot_id":id,"running_turn":record.running_turn,
                            "duplicate":!requested}),
                        )
                    })
                    .await?;
                // Followers see it once, and a running turn takes it once: a
                // resend while it is pending answers `duplicate: true` and
                // changes nothing.
                if answer["duplicate"] == false {
                    if let Some(active) = self.active.get(&bot) {
                        active
                            .compact
                            .store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    let mut event = answer.clone();
                    event["event"] = json!("compaction_requested");
                    event["durable"] = json!(false);
                    if let Some(fields) = event.as_object_mut() {
                        fields.remove("duplicate");
                    }
                    self.hub.live(&bot, event).await?;
                }
                Ok(answer)
            }
            Command::Lend { bot, bot_id } => {
                // Beside the loop, as a read is: the bot's record, its
                // sandbox made and held, each of which can wait on a busy
                // disk. What it holds goes with the session; one that closed
                // meanwhile drops it as the lend ends.
                let reader = store.reader();
                let daemon = self.registry.daemon().clone();
                // What every command's environment is; the bot's own
                // settings, set after, win as they do for its commands.
                let mut env = agent_runtime::tools::shell_environment_whole(&self.registry, &[]);
                let lent = self.lent.entry(session).or_default().clone();
                self.observe(session, output, id, async move {
                    let record = reader
                        .read("inspect", move |db| db.inspect_held(&bot, bot_id))
                        .await?;
                    let id = record.bot_id;
                    // As its turns' commands get them, past what only a turn has.
                    env.extend(record.settings.env.clone());
                    env.insert("AGENT_BOT".into(), record.name.clone());
                    env.insert("AGENT_BOT_ID".into(), id.to_string());
                    let mut policy = None;
                    if record.sandboxed() {
                        let root = (record.workspace.clone().map(std::path::PathBuf::from))
                            .ok_or_else(|| {
                                Error::with("sandbox_unavailable", "the bot has no folder")
                            })?;
                        // Opening its socket may bind: off the runtime thread,
                        // as for its turns.
                        let settings = record.settings.clone();
                        policy = tokio::task::spawn_blocking(move || {
                            turn::bot_sandbox(&settings, &root, id, &daemon)
                        })
                        .await
                        .map_err(|_| Error::new("sandbox_unavailable"))??;
                    }
                    if let Some(policy) = policy.as_mut() {
                        // Held for the session, as for one of the bot's own
                        // commands: its socket, and its placeholders and what
                        // its command may not leave, gone once the session is.
                        let hold = agent_runtime::sandbox::hold(policy).await;
                        lent.lock().unwrap_or_else(|e| e.into_inner()).push(hold);
                        policy.listening = None;
                        if let Some(own) = policy.reach() {
                            env.insert("AGENT_SOCKET".into(), own.display().to_string());
                        }
                    }
                    Ok(json!({"bot": record.name, "bot_id": id, "policy": policy, "env": env}))
                })
            }
            Command::Inspect { bot, bot_id } => {
                let reader = store.reader();
                self.observe(session, output, id, async move {
                    (reader.read("inspect", move |db| {
                        let held = db.inspect_held(&bot, bot_id)?;
                        let mut record = serde_json::to_value(&held)?;
                        record["passes"] = json!(held.choice.passed_names(&held.sets, &held.own));
                        if let Some(metadata) = db.metadata(held.bot_id)? {
                            record["metadata"] = metadata;
                        }
                        Ok(record)
                    }))
                    .await
                })
            }
            Command::DeclareSet {
                set,
                tools,
                inherit,
            } => {
                let mut declare = Some(tools);
                self.find_declared(&mut declare).await?;
                let list = (declare.map(Declare::into_list).transpose()?).unwrap_or_default();
                store
                    .op("declare_set", move |db| {
                        db.declare_set(&set, &list, inherit)
                    })
                    .await
            }
            Command::Sets => {
                let reader = store.reader();
                self.observe(session, output, id, async move {
                    reader.read("sets", move |db| Ok(db.tool_sets())).await
                })
            }
            Command::Tools => {
                let tools: Vec<Value> = (self.registry.schemas().into_iter())
                    .map(|schema| {
                        let step = agent_runtime::tools::STEP_TOOLS.contains(&&*schema.name);
                        let mut tool = json!({"name":schema.name,"description":schema.description,
                            "parameters":schema.parameters,"step":step});
                        if let Some(grammar) = schema.grammar {
                            tool["grammar"] = json!(grammar);
                        }
                        tool
                    })
                    .collect();
                Ok(json!({"tools":tools}))
            }
            Command::ProviderModels => {
                // Off the dispatch path: a listing waits on the network.
                let (providers, output) = (self.providers.clone(), output.clone());
                tokio::spawn(async move {
                    let answer = provider_models(providers).await;
                    retention_reply(session, &output, id, answer).await;
                });
                Err(Error::new("deferred"))
            }
            Command::Pause { reason, by } => {
                let reason = reason.trim().to_owned();
                if reason.is_empty() || reason.len() > 4096 {
                    return fail_with("usage", "a pause's reason is 1 to 4096 bytes");
                }
                // Told to every session, so bounded as a verdict's `by` is.
                if by.as_ref().is_some_and(|b| b.is_empty() || b.len() > 128) {
                    return fail_with("invalid_by", "by must be 1 to 128 bytes");
                }
                let at = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis() as i64);
                // Whose running turns it parks, kept with it so whoever looks
                // can stop one before letting the line go on: the first
                // names in order, and how many in all.
                let mut running: Vec<String> = (self.active.iter())
                    .filter(|(_, active)| active.running().is_some())
                    .map(|(bot, _)| bot.clone())
                    .collect();
                running.sort_unstable();
                let total = running.len();
                running.truncate(PAUSE_NAMES);
                let (pause, new) = store
                    .op("put_pause", move |db| {
                        db.put_pause(&reason, by.as_deref(), at, &running, total)
                    })
                    .await?;
                self.paused = Some(pause.clone());
                // The line stops: every running turn parks now, to continue
                // on `resume`. Parked and queued turns hold no slot and wait.
                let mut parked = 0;
                if new {
                    parked = (self.active.values())
                        .filter(|active| active.cancel(turn::PAUSED))
                        .count();
                    // And what they started that runs on without them,
                    // summaries started as turns ended among it: each
                    // stops its call and bills what it spent.
                    self.registry.end_running();
                    self.steps_held("the pause stopped it");
                    turn::stop_aheads(&self.aheads);
                    self.notices
                        .push(json!({"event": "paused", "pause": pause, "durable": false}));
                }
                Ok(json!({"pause": pause, "changed": new, "parked": parked}))
            }
            Command::Pauses {
                after,
                before,
                limit,
                newest,
            } => {
                let reader = store.reader();
                self.observe(session, output, id, async move {
                    (reader.read("pauses", move |db| {
                        db.pauses(after, before, limit.unwrap_or(64), newest)
                    }))
                    .await
                })
            }
            Command::Held { after, limit, bot } => {
                let reader = store.reader();
                self.observe(session, output, id, async move {
                    (reader.read("held", move |db| {
                        db.held(after, limit.unwrap_or(64), bot.as_deref())
                    }))
                    .await
                })
            }
            Command::Processes { bot, after } => {
                if bot.as_ref().is_some_and(|b| b.is_empty() || b.len() > 128) {
                    return fail_with("invalid_bot", "bot must be 1 to 128 bytes");
                }
                let after = match after {
                    None => None,
                    Some(ProcessesAfter { bot, handle }) => match handles::Handle::parse(&handle) {
                        Ok(handles::Handle::Process(id)) => Some((bot, id)),
                        _ => {
                            return fail_with(
                                "invalid_handle",
                                "after must be a page's next_after, {bot, handle: proc:N}",
                            );
                        }
                    },
                };
                let reader = store.reader();
                self.observe(session, output, id, async move {
                    (reader.read("processes", move |db| {
                        let after = after.as_ref().map(|(bot, id)| (bot.as_str(), *id));
                        Ok(serde_json::to_value(db.processes(bot.as_deref(), after)?)?)
                    }))
                    .await
                })
            }
            Command::StopProcess { bot, handle } => {
                let id = match handles::Handle::parse(&handle) {
                    Ok(handles::Handle::Process(id)) => id,
                    _ => {
                        return fail_with(
                            "invalid_handle",
                            format!("{handle} is not a command's handle, proc:N"),
                        );
                    }
                };
                match turn::stop_handle(&self.store, &self.registry, &self.handles, &bot, id)
                    .await?
                {
                    Some(outcome) => Ok(serde_json::from_str(&outcome.output)?),
                    None => fail_with(
                        "process_not_running",
                        format!("{handle} is not a command of {bot}'s that runs"),
                    ),
                }
            }
            Command::ProcessOutput { bot, handle, lines } => {
                let id = match handles::Handle::parse(&handle) {
                    Ok(handles::Handle::Process(id)) => id,
                    _ => {
                        return fail_with(
                            "invalid_handle",
                            format!("{handle} is not a command's handle, proc:N"),
                        );
                    }
                };
                let count = lines.unwrap_or(OUTPUT_LINES).clamp(1, OUTPUT_LINES_MAX);
                let owner = bot.clone();
                let runs = store
                    .read("runs_for", move |db| db.runs_for(&owner, id))
                    .await?;
                match runs.then(|| self.registry.output(id, count)).flatten() {
                    Some((folder, lines)) => {
                        Ok(json!({"handle": handle, "folder": folder, "lines": lines}))
                    }
                    None => fail_with(
                        "process_not_running",
                        format!("{handle} is not a command of {bot}'s that runs with output kept"),
                    ),
                }
            }
            Command::RetryHeld { bot } => {
                let retried = self.retry_held(bot).await?;
                Ok(json!({"retried": retried}))
            }
            Command::Resume { by } => {
                if by.as_ref().is_some_and(|b| b.is_empty() || b.len() > 128) {
                    return fail_with("invalid_by", "by must be 1 to 128 bytes");
                }
                let at = now_ms() as i64;
                let lifting = by.clone();
                let lifted = store
                    .op("remove_pause", move |db| {
                        db.remove_pause(lifting.as_deref(), at)
                    })
                    .await?;
                self.paused = None;
                let changed = lifted.is_some();
                if changed {
                    // What waited starts as capacity allows, and the steps
                    // allowed meanwhile go on, those still on their way to
                    // the store once they land.
                    self.ready_hint = true;
                    self.writing.lifts += 1;
                    let waiting: Vec<i64> = self.stepping.keys().copied().collect();
                    self.check_steps(waiting, false);
                    self.pump_steps();
                    // So do the lifted calls allowed meanwhile.
                    let waiting = (self.store)
                        .read("lifted_waiting", |db| db.lifted_waiting())
                        .await?;
                    self.check_lifted(waiting);
                    self.notices.push(
                        json!({"event": "resumed", "pause": lifted, "by": by, "durable": false}),
                    );
                }
                Ok(json!({"pause": lifted, "by": by, "changed": changed}))
            }
            Command::Companions { add, remove } => match (add, remove) {
                (Some(_), Some(_)) => {
                    fail_with("usage", "companions takes add or remove, not both")
                }
                (Some(added), None) => {
                    let (name, spec) = added.split();
                    spec.check(&name)?;
                    let text = serde_json::to_string(&spec)
                        .map_err(|e| Error::with("invalid_companion", e.to_string()))?;
                    let kept = name.clone();
                    let changed = store
                        .op("put_companion", move |db| db.put_companion(&kept, &text))
                        .await?;
                    self.companions.keep(&name, spec);
                    Ok(json!({"companion": self.companions.shown(&name), "changed": changed}))
                }
                (None, Some(name)) => {
                    let gone = name.clone();
                    let removed = store
                        .op("remove_companion", move |db| db.remove_companion(&gone))
                        .await?;
                    self.companions.drop_one(&name);
                    Ok(json!({"name": name, "removed": removed}))
                }
                (None, None) => Ok(json!({"companions": self.companions.listed()})),
            },
            Command::Hello {
                program,
                label,
                priority,
            } => {
                // A short name of its own; the daemon's are its own.
                let fits = (1..=32).contains(&program.len())
                    && (program.bytes())
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                    && !["unnamed", "agent", "other"].contains(&program.as_str());
                if !fits {
                    return fail_with(
                        "invalid_program",
                        "a program is 1 to 32 of a-z, 0-9 and _, and not unnamed, agent or other",
                    );
                }
                if let Some(label) = &label
                    && (!(1..=128).contains(&label.len()) || label.chars().any(char::is_control))
                {
                    return fail_with(
                        "invalid_label",
                        "a label is 1 to 128 bytes of text, with no control characters",
                    );
                }
                // A bot's own socket keeps the daemon's name for it.
                if output.program() != AGENT {
                    output.name_program(self.commands.place(&program));
                    output.set_priority(priority);
                    self.commands.label(session, output, label);
                }
                Ok(json!({}))
            }
            Command::Stats => {
                let (waiters, retained) = self.handles.stats();
                let providers: serde_json::Map<String, Value> = self
                    .providers
                    .iter()
                    .map(|(name, provider)| (name.clone(), provider.status()))
                    .collect();
                let mut stats = json!({
                    "sessions": self.sessions,
                    "active_turns": self.active.holding(),
                    "active_limit": self.limit_active,
                    "approvers": self.hub.served(),
                    "companions": self.companions.listed(),
                    "pending_limit": self.limits.pending,
                    "pending_bytes_limit": self.limits.pending_bytes,
                    "queued_processes": self.registry.pending(),
                    "process_limit": self.limits.processes,
                    // Terminals and detached commands, which --max-lasting
                    // bounds together (0 for none).
                    "lasting_processes": self.registry.lasting_running(),
                    "lasting_terminals": self.registry.terminals_running(),
                    "lasting_limit": self.limits.lasting,
                    // Shut while the load is at the limit or over it,
                    // when it holds new commands back as one runs.
                    "load_gate": self.registry.load_shut()
                        .map(|shut| json!({"limit": self.limits.load, "shut": shut})),
                    "transport": {
                        "in_flight_by_shard": self.transport.loads(),
                        "max_shards": self.transport.connections(),
                    },
                    "providers": providers,
                    "provider_reload": self.reload.as_ref().map(|reload| &reload.last),
                    "tokens": self.tokens.snapshot(),
                    "handles": {"waiters": waiters, "retained": retained},
                    "runtime": runtime_stats(),
                    // Events published and delivered to followers, subscribers,
                    // publisher lag behind committed watermark, and fan-out latency.
                    "hub": self.hub.stats_for(store.watermark()),
                    "commands": self.commands.snapshot(true),
                    // Requests by the program each session named in its
                    // `hello` (`agent` for a bot's own socket), and the
                    // events delivered to sessions of each.
                    "programs": self.commands.programs(|program| self.hub.delivered_to(program)),
                    // The same for each open session, with the label its
                    // `hello` gave, such as the agent a window shows.
                    "connections": self.commands.connections(),
                    // The last hundred holds of a second or more, of the
                    // store or of this loop, newest first.
                    "slow": store.counters().slow(),
                    // The loop's own work between requests: reaping
                    // turns, starting ready ones, resuming parked ones,
                    // answering queued admissions, and its timers.
                    "loop": self.chores.snapshot(false),
                    // Clients' writes and parked turns' claims landed, and
                    // how long each waited after landing for the loop to
                    // take it up, behind an older one still on its way.
                    "writes": self.writing.lane.ordered.behind.snapshot(),
                    "claims": self.claims.behind.snapshot(),
                    "draining": self.draining(),
                    "paused": self.paused,
                });
                // Wake-to-poll scheduling lag of the single-threaded run loop.
                stats["loop_stall"] = self.loop_stall.snapshot_with_bounds();
                // Turn lifecycle phase histograms: spawn -> provider request
                // sent, and provider stream end -> terminal event published.
                stats["turns"] = self.turn_timings.snapshot();
                // Time a ready message waited before `start_next_ready` spawned it.
                stats["ready_lag"] = self.ready_lag.snapshot_with_bounds();
                // The writer's counts as of its last commit and the rest from
                // a reader, so `stats` never waits on the writer; a folder
                // read, the process's own record, a statvfs on each temporary
                // folder, and the store's file sizes beside it, off the run
                // loop.
                let (reader, stats_store) = (store.reader(), store.clone());
                let foreground = self.registry.foreground_running() as i64;
                let mut steps = self.steps.counts();
                self.observe(session, output, id, async move {
                    let (waiting, running, queued, paced, pending_bytes, approvals, held) =
                        (reader.read("counts", |db| {
                            let (waiting, running, queued, paced) = db.counts()?;
                            Ok((
                                waiting,
                                running,
                                queued,
                                paced,
                                db.pending()?.1,
                                db.approval_requests(),
                                db.held_steps(),
                            ))
                        }))
                        .await?;
                    let ((open_files, file_limit), process, temp, store_stats) =
                        tokio::task::spawn_blocking(move || {
                            (
                                agent_runtime::open_files::count(),
                                agent_runtime::footprint::read(),
                                agent_runtime::sandbox::temporary_room(),
                                stats_store.stats(),
                            )
                        })
                        .await
                        .unwrap_or_else(|_| {
                            (
                                Default::default(),
                                Default::default(),
                                Default::default(),
                                Value::Null,
                            )
                        });
                    // Ended steps of calls still running, held till they end.
                    steps["held"] = json!({"steps": held.0, "bytes": held.1});
                    let more = json!({
                        "waiting_turns": waiting,
                        "paced_turns": paced,
                        "approval_requests": approvals,
                        "queued_turns": queued,
                        "pending_bytes": pending_bytes,
                        // What process_limit bounds: the background commands
                        // whose results the store has yet to record, waiting
                        // for a slot or not, and the foreground ones running.
                        "running_processes": running + foreground,
                        "store": store_stats,
                        // Daemon steps asked and not answered, those in line,
                        // the commands they run, the bytes they and their
                        // unsent replies hold, and counts since start.
                        "steps": steps,
                        // What the daemon holds open against its limit, so a
                        // leak (growing while idle) is told from a busy peak.
                        "files": {"open": open_files, "limit": file_limit},
                        // Its memory, threads and processor time.
                        "process": process,
                        // The room left in the temporary folders every agent's
                        // commands share; inodes can run out with space to spare.
                        "temp": temp,
                    });
                    if let (Value::Object(stats), Value::Object(more)) = (&mut stats, more) {
                        stats.extend(more);
                    }
                    Ok(stats)
                })
            }
            Command::Answer {
                bot,
                turn,
                call_id,
                request,
                tag,
                decision,
                reason,
                unreviewed,
                by,
                lease,
            } => {
                let (allow, ask) = match decision.as_str() {
                    "allow" => (true, false),
                    "deny" => (false, false),
                    "ask" => (false, true),
                    _ => return fail_with("invalid_decision", "allow, deny, or ask"),
                };
                if call_id.is_empty() {
                    return fail_with("invalid_call_id", "call_id may not be empty");
                }
                if unreviewed && decision != "deny" {
                    return fail_with("invalid_unreviewed", "only a deny is unreviewed");
                }
                if let Some(tag) = &tag {
                    name("tag", tag).map_err(|e| Error {
                        code: "invalid_approver".into(),
                        ..e
                    })?;
                }
                // The model sees a denial's reason; an allow has no use for one.
                if allow && reason.is_some() {
                    return fail_with("invalid_reason", "only a deny or an ask carries a reason");
                }
                if reason.as_ref().is_some_and(|r| r.len() > 16 * 1024) {
                    return fail_with("reason_limit", "reason may be up to 16384 bytes");
                }
                if by.as_ref().is_some_and(|b| b.is_empty() || b.len() > 128) {
                    return fail_with("invalid_by", "by must be 1 to 128 bytes");
                }
                // Hold through storage and reply backpressure. An expired
                // lease changes nothing: the new holder decides.
                if let Some(lease) = lease {
                    let Some(tag) = &tag else {
                        return fail_with("invalid_lease", "a lease answers for its tag");
                    };
                    self.hub.hold(tag, session, lease)?;
                }
                let name = bot.clone();
                let store = store.clone();
                let then = Then::Answered {
                    bot,
                    turn,
                    serving: tag.clone().zip(lease),
                    answering: None,
                };
                self.write(session, output, id, then, async move {
                    Written::Answered(
                        store
                            .op("answer", move |db| {
                                let decision = Decision {
                                    bot: &name,
                                    turn,
                                    call_id: &call_id,
                                    request,
                                    tag: tag.as_deref(),
                                    allow,
                                    unreviewed,
                                    reason: reason.as_deref(),
                                    by: by.as_deref(),
                                    leased: lease.is_some(),
                                };
                                match ask {
                                    true => db.ask(decision),
                                    false => db.answer(decision),
                                }
                            })
                            .await,
                    )
                })
            }
            Command::ToolResult {
                bot,
                turn,
                call_id,
                output: given,
                error,
                relates_to,
            } => {
                if relates_to.is_some() && error.is_some() {
                    return fail_with("invalid_relation", "a call refused relates nothing");
                }
                let relates_to = relates_to.map(Relation::checked).transpose()?;
                let outcome = match (given, error) {
                    (Some(given), None) => self.answer_output(given).await?,
                    (None, Some(ToolError { code, detail })) => {
                        let coded = !code.is_empty()
                            && code.len() <= 64
                            && code
                                .bytes()
                                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
                        if !coded {
                            return fail_with(
                                "invalid_tool_result",
                                "an error's code is 1 to 64 lowercase letters, digits or _",
                            );
                        }
                        Outcome {
                            failed: true,
                            ..Outcome::text(json!({"error":code,"detail":detail}).to_string())
                        }
                    }
                    _ => {
                        return fail_with("invalid_tool_result", "give output or error, not both");
                    }
                };
                // A daemon step of the call still running is stopped
                // first: the answer is recorded once its stop is sent.
                self.call_answered(&bot, turn, &call_id);
                let (name, store) = (bot.clone(), self.store.clone());
                let then = Then::Answered {
                    bot,
                    turn,
                    serving: None,
                    answering: Some(call_id.as_str().into()),
                };
                self.write(session, output, id, then, async move {
                    Written::Answered(
                        store
                            .op("tool_result", move |db| {
                                let placed = relates_to
                                    .map(|to| db.place_on_call(&name, turn, &call_id, None, to))
                                    .transpose()?;
                                let answered =
                                    db.answer_call(&name, turn, &call_id, outcome, now_ms())?;
                                if let Some(placed) = placed {
                                    db.relate_placed(placed)?;
                                }
                                Ok(answered)
                            })
                            .await,
                    )
                })
            }
            Command::YieldCall {
                bot,
                turn,
                call_id,
                output: given,
            } => {
                let so_far = self.answer_output(given).await?;
                let (name, store) = (bot.clone(), self.store.clone());
                let then = Then::Answered {
                    bot,
                    turn,
                    serving: None,
                    answering: None,
                };
                self.write(session, output, id, then, async move {
                    Written::Answered(
                        store
                            .op("yield_call", move |db| {
                                db.yield_call(&name, turn, &call_id, &so_far, now_ms())
                            })
                            .await,
                    )
                })
            }
            Command::ApproveStep {
                bot,
                turn,
                call_id,
                step,
                name: tool,
                arguments,
                record,
                parameters,
                kind,
                place,
                access,
            } => {
                if call_id.is_empty() {
                    return fail_with("invalid_call_id", "call_id may not be empty");
                }
                let facts = agent_runtime::store::audit::Facts::given(
                    kind.as_deref(),
                    place.as_deref(),
                    access.as_deref(),
                )
                .map_err(|e| Error {
                    code: "invalid_step".into(),
                    ..e
                })?;
                name("step", &step).map_err(|e| Error {
                    code: "invalid_step".into(),
                    ..e
                })?;
                // The client's name for the step's tool, which only its
                // approver reads: a script's identifier can be long.
                if tool.is_empty() || tool.len() > 512 || tool.chars().any(char::is_control) {
                    return fail_with(
                        "invalid_step",
                        "name must be 1 to 512 bytes, no control characters",
                    );
                }
                if !arguments.is_object() {
                    return fail_with("invalid_step", "arguments must be an object");
                }
                // A schema for its arguments, which the store checks them
                // against first thing, off the run loop.
                match &parameters {
                    None | Some(Value::Object(_) | Value::Bool(_)) => {}
                    Some(_) => {
                        return fail_with("invalid_step", "parameters must be a JSON Schema");
                    }
                }
                // Paused or shutting down, nothing new runs: no step is
                // put to a gate, recorded, or allowed until the line goes on.
                if let Some(held) = self.held() {
                    return fail_with(
                        held,
                        "no step runs while the daemon is held; ask again after resume",
                    );
                }
                if serde_json::to_vec(&arguments)?.len() > ANSWERED_ARGUMENTS {
                    return fail_with(
                        "step_arguments_limit",
                        format!("arguments may be up to {ANSWERED_ARGUMENTS} bytes"),
                    );
                }
                let stepping = Stepping {
                    session,
                    output: output.clone(),
                    request: id.clone(),
                    bot: bot.clone(),
                    turn,
                    id: format!("{call_id}/{step}"),
                    gone: false,
                    checking: false,
                    again: false,
                    daemon: None,
                };
                let (name, store) = (bot, store.clone());
                let then = Then::Stepped(Box::new(stepping), self.writing.lifts);
                self.write(session, output, id, then, async move {
                    Written::Stepped(
                        store
                            .op("approve_step", move |db| {
                                db.step_announce(
                                    &name,
                                    turn,
                                    &call_id,
                                    &step,
                                    &tool,
                                    arguments,
                                    record,
                                    parameters,
                                    facts,
                                    now_ms(),
                                )
                            })
                            .await,
                    )
                })
            }
            Command::RunStep {
                bot,
                turn,
                call_id,
                step,
                name: tool,
                arguments,
            } => {
                // Bounded before the coordinator holds any of it.
                name("bot", &bot)?;
                if call_id.is_empty() {
                    return fail_with("invalid_call_id", "call_id may not be empty");
                }
                name("step", &step).map_err(|e| Error {
                    code: "invalid_step".into(),
                    ..e
                })?;
                // Every daemon tool is a step but those Codex keeps out of
                // its scripts, each for its class.
                if let Some(why) = agent_runtime::tools::direct_only(&tool) {
                    return fail_with(
                        "invalid_step",
                        format!("{tool} runs only as a direct call: {why}"),
                    );
                }
                if !agent_runtime::tools::STEP_TOOLS.contains(&tool.as_str()) {
                    return fail_with(
                        "invalid_step",
                        format!(
                            "{tool} does not run as a daemon step: {} do",
                            agent_runtime::tools::STEP_TOOLS.join(", ")
                        ),
                    );
                }
                if !arguments.is_object() {
                    return fail_with("invalid_step", "arguments must be an object");
                }
                // A script's command has no time of its own unless it names
                // one: it cannot be handed back as a handle, and its call's
                // time stops while it runs, so no clock kills it.
                let bounded = arguments.get("timeout_ms").is_some();
                let arguments = serde_json::to_string(&arguments)?;
                if arguments.len() > ANSWERED_ARGUMENTS {
                    return fail_with(
                        "step_arguments_limit",
                        format!("arguments may be up to {ANSWERED_ARGUMENTS} bytes"),
                    );
                }
                // Read as the call would be: a step that reads anything but
                // a file is refused before anything is recorded.
                let mut prepared = self.registry.prepare(&tool, &arguments)?;
                if let Prepared::Shell {
                    timeout_ms,
                    background: false,
                    ..
                } = &mut prepared
                    && !bounded
                {
                    *timeout_ms = None;
                }
                if let Prepared::Read {
                    source: agent_runtime::tools::ReadSource::Result { .. },
                    ..
                } = prepared
                {
                    return fail_with(
                        "invalid_step",
                        "a daemon step reads a file or a command's kept output, not a recorded result",
                    );
                }
                let ask = agent_runtime::store::StepAsk {
                    bot,
                    turn,
                    call_id,
                    step,
                    tool,
                    arguments,
                    links: Default::default(),
                };
                self.run_step(session, output, id, ask, prepared)
            }
            Command::RejoinStep {
                bot,
                turn,
                call_id,
                step,
            } => {
                name("bot", &bot)?;
                if call_id.is_empty() {
                    return fail_with("invalid_call_id", "call_id may not be empty");
                }
                name("step", &step).map_err(|e| Error {
                    code: "invalid_step".into(),
                    ..e
                })?;
                let ask = agent_runtime::store::StepAsk {
                    bot,
                    turn,
                    call_id,
                    step,
                    tool: String::new(),
                    arguments: String::new(),
                    links: Default::default(),
                };
                self.rejoin_step(session, output, id, ask)
            }
            Command::Call { tool, arguments } => {
                let Some(launch) = self.called.launch(session).filter(|l| l.in_foreground()) else {
                    return fail_with(
                        "no_call",
                        "only a command its bot's sandbox runs in the foreground of a call may call a declared tool",
                    );
                };
                if let Some(held) = self.held() {
                    return fail_with(held, "no call starts while the daemon is held");
                }
                name("tool", &tool)?;
                if !arguments.is_object() {
                    return fail_with("invalid_arguments", "arguments must be an object");
                }
                let arguments = serde_json::to_string(&arguments)?;
                if arguments.len() > ANSWERED_ARGUMENTS {
                    return fail_with(
                        "call_arguments_limit",
                        format!("arguments may be up to {ANSWERED_ARGUMENTS} bytes"),
                    );
                }
                let call_id = self.called.next_id(&launch);
                let (bot, turn, parent) = (launch.bot, launch.turn, launch.call.clone());
                let (store, made) = (store.clone(), call_id.clone());
                self.write(
                    session,
                    output,
                    id,
                    Then::Called(launch, call_id),
                    async move {
                        Written::Value(
                            store
                                .op("call", move |db| {
                                    db.command_call(
                                        bot,
                                        turn,
                                        &parent,
                                        &made,
                                        &tool,
                                        &arguments,
                                        now_ms(),
                                    )
                                })
                                .await,
                        )
                    },
                )
            }
            Command::CallOutput {
                bot,
                turn,
                call_id,
                text,
            } => {
                let _ = bot;
                let (command, sending) = match self.called.output_of(&(turn, call_id.clone())) {
                    Some(Ok(on_its_way)) => on_its_way,
                    Some(Err(())) => {
                        return fail_with(
                            "call_output_pending",
                            "this call's line before it is still on its way to its command; \
                             send the next once it is answered",
                        );
                    }
                    None => return fail_with("no_pending_call", "no command waits on this call"),
                };
                let host = output.clone();
                // Answered once the command's session took the line: a
                // command that reads slowly holds its call's client back,
                // by no more than its session's output room and the one
                // line on its way.
                tokio::spawn(async move {
                    let line = json!({"event":"call_output","call_id":call_id,"text":text});
                    let result = command.send(line).await.map(|()| json!({}));
                    drop(sending);
                    let _ = host.respond(id, result).await;
                });
                Err(Error::new("deferred"))
            }
            Command::StepResult {
                bot,
                turn,
                call_id,
                step,
                failed,
                output: said,
                relates_to,
            } => {
                if relates_to.is_some() && failed {
                    return fail_with("invalid_relation", "a failed step relates nothing");
                }
                let relates_to = relates_to.map(Relation::checked).transpose()?;
                if said
                    .as_ref()
                    .is_some_and(|said| said.len() > ANSWERED_ARGUMENTS)
                {
                    return fail_with(
                        "step_output_limit",
                        format!("output may be up to {ANSWERED_ARGUMENTS} bytes"),
                    );
                }
                let store = store.clone();
                self.write(session, output, id, Then::Reply, async move {
                    Written::Value(
                        store
                            .op("step_result", move |db| {
                                let placed = relates_to
                                    .map(|to| {
                                        db.place_on_call(&bot, turn, &call_id, Some(&step), to)
                                    })
                                    .transpose()?;
                                // Told again, the first telling holds, and
                                // relates nothing more.
                                let placed = match placed {
                                    Some(placed) if db.step_untold(turn, &call_id, &step)? => {
                                        Some(placed)
                                    }
                                    _ => None,
                                };
                                let ended = db.step_result(
                                    &bot,
                                    turn,
                                    &call_id,
                                    &step,
                                    failed,
                                    said.as_deref(),
                                )?;
                                if let Some(placed) = placed {
                                    db.relate_placed(placed)?;
                                }
                                Ok(ended)
                            })
                            .await,
                    )
                })
            }
            Command::TakeCall { bot, turn, call_id } => {
                if call_id.is_empty() {
                    return fail_with("invalid_call_id", "call_id may not be empty");
                }
                // Paused or shutting down, nothing new runs: the call waits,
                // untaken, to be taken once the line goes on.
                if let Some(held) = self.held() {
                    return fail_with(
                        held,
                        "no call is taken while the daemon is held; take it after resume",
                    );
                }
                let store = store.clone();
                self.write(session, output, id, Then::Taken, async move {
                    Written::Value(
                        store
                            .op("take_call", move |db| {
                                db.take_call(&bot, turn, &call_id, now_ms())
                            })
                            .await,
                    )
                })
            }
            Command::ToolCalls { tag, after, limit } => {
                let reader = store.reader();
                self.observe(session, output, id, async move {
                    (reader.read("tool_calls", move |db| {
                        db.tool_calls(&tag, after, limit.unwrap_or(64))
                    }))
                    .await
                })
            }
            Command::Approvals {
                bot,
                tag,
                after,
                through,
                limit,
            } => {
                let reader = store.reader();
                self.observe(session, output, id, async move {
                    (reader.read("approvals", move |db| {
                        db.approvals(
                            bot.as_deref(),
                            tag.as_deref(),
                            after,
                            through,
                            limit.unwrap_or(64),
                        )
                    }))
                    .await
                })
            }
            Command::ServeApprovals {
                tag,
                lease_ms,
                limit,
            } => {
                name("tag", &tag).map_err(|e| Error {
                    code: "invalid_approver".into(),
                    ..e
                })?;
                if !(100..=600_000).contains(&lease_ms) {
                    return fail_with("invalid_lease", "lease_ms from 100 to 600000");
                }
                // Checked before a lease is made.
                let limit = limit.unwrap_or(64);
                if !(1..=256).contains(&limit) {
                    return fail_with("invalid_approval_page", "limit must be 1 to 256");
                }
                let (lease, serving) = self.hub.serve(&tag, session, output.clone(), lease_ms)?;
                // The listing and the start of delivery share one job, so
                // every waiting call is on a page or announced after it.
                let listed = tag.clone();
                let page = store
                    .op("serve_approvals", move |db| {
                        let (cursor, page) = db.serve_approvals(&listed, limit)?;
                        serving.lock().unwrap().go_live(cursor);
                        Ok(page)
                    })
                    .await;
                match page {
                    Ok(mut page) => {
                        page["tag"] = json!(tag);
                        page["lease"] = json!(lease);
                        page["lease_ms"] = json!(lease_ms);
                        Ok(page)
                    }
                    Err(error) => {
                        self.hub.unserve(&tag, lease);
                        Err(error)
                    }
                }
            }
            Command::RenewApprovals { tag, lease } => {
                let lease_ms = self.hub.renew(&tag, session, lease)?;
                Ok(json!({"tag":tag,"lease":lease,"lease_ms":lease_ms}))
            }
            Command::Wait {
                handles,
                timeout_ms,
                any,
            } => {
                if handles.is_empty() || handles.len() > 64 {
                    return fail_with("invalid_handles", "handles must name 1 to 64 handles");
                }
                if timeout_ms.is_some_and(|t| t > 86_400_000) {
                    return fail_with("invalid_timeout", "timeout_ms may be up to 86400000");
                }
                for handle in &handles {
                    handles::Handle::parse(handle)?;
                }
                let waiter = self.handles.request_waiter();
                let deadline = timeout_ms.map(|t| handles::now_ms() + t);
                let reader = store.reader();
                // Registered here, so a result told from now on reaches it
                // and its session's close lets it go. What the registry
                // holds settles now; the results only the store has are
                // read beside the loop, which a slow disk would otherwise
                // hold for every handle's read in turn, on the observation
                // lane's reader seats, each given back once its batch is
                // read: a wait left waiting holds none.
                let generation = self.handles.register(
                    waiter,
                    &handles,
                    any,
                    Completion::Respond {
                        session,
                        output: output.clone(),
                        request: id,
                        reader: reader.clone(),
                    },
                );
                let stored = self.handles.settle_held(waiter, generation, &handles);
                if stored.is_empty() {
                    self.handles
                        .settle_deadline(waiter, generation, &handles, deadline);
                } else {
                    let (registry, seats) = (self.handles.clone(), self.lane.seats());
                    tokio::spawn(carry(async move {
                        (registry.settle_stored(&reader, Some(&seats), waiter, generation, stored))
                            .await;
                        registry.settle_deadline(waiter, generation, &handles, deadline);
                    }));
                }
                // The response is sent by the completion, not by this dispatch.
                Err(Error::new("deferred"))
            }
            Command::Bots {
                after,
                limit,
                name,
                active,
                created_by_id,
                open,
                turn_since_ms,
                names,
                metadata,
            } => {
                let metadata = metadata
                    .map(agent_runtime::store::metadata::wanted)
                    .transpose()?;
                let reader = store.reader();
                // How far the model is with a listed bot's call in flight,
                // looked up for the page's bots alone.
                let progress = self.active.progress();
                let in_flight = move |bot: &str| {
                    let call = progress.lock().unwrap().get(bot)?.clone();
                    call.in_flight()
                };
                self.observe(session, output, id, async move {
                    (reader.read("list", move |db| {
                        db.list_json(
                            after.as_deref(),
                            limit.unwrap_or(64),
                            name.as_deref(),
                            active,
                            created_by_id,
                            open,
                            turn_since_ms,
                            names.as_deref(),
                            metadata.as_ref(),
                            &in_flight,
                        )
                    }))
                    .await
                })
            }
            Command::Fork {
                source,
                checkpoint,
                bot,
                workspace: path,
                budget_tokens,
                budget_counts,
                created_by,
                created_by_id,
                approve,
                approve_sets,
                approver,
                approve_expire_ms,
                allow,
                expire_ms,
                request_id,
                submit,
            } => {
                if budget_tokens == Some(0) {
                    return fail_with("invalid_budget", "budget_tokens must be at least 1");
                }
                let budget_counts = counts(budget_tokens, budget_counts)?;
                if expire_ms.is_some_and(|ms| !(1000..=MAX_EXPIRE_MS).contains(&ms)) {
                    return fail_with("invalid_expire", "expire_ms is from 1 s to 365 days");
                }
                if let Some(key) = &request_id {
                    name("request_id", key)?;
                }
                let allow = match allow {
                    None => None,
                    Some(None) => {
                        return fail_with("invalid_allow", "allow is a list of tool names");
                    }
                    // Repeats are allowed; the set stops growing past the
                    // bound, the daemon's tools and as many declared.
                    Some(Some(tools))
                        if tools.len() > self.registry.tool_count() + MAX_DECLARED && {
                            let mut distinct = std::collections::HashSet::new();
                            tools.iter().any(|tool| {
                                distinct.insert(tool.as_str());
                                distinct.len() > self.registry.tool_count() + MAX_DECLARED
                            })
                        } =>
                    {
                        return fail_with(
                            "invalid_allow",
                            format!(
                                "allow names more tools than a bot may have, {}",
                                self.registry.tool_count() + MAX_DECLARED
                            ),
                        );
                    }
                    Some(Some(tools)) => Some(tools),
                };
                let gate = gate(
                    approve,
                    approve_sets,
                    approver,
                    approve_expire_ms,
                    self.registry.tool_count() + MAX_DECLARED,
                )?;
                name("bot", &bot)?;
                if let Some(creator) = &created_by {
                    name("created_by", creator)?;
                }
                let workspace = workspace_error.map_or(Ok(path), Err)?;
                let forking = Forking {
                    source,
                    bot,
                    checkpoint,
                    workspace,
                    budget_tokens,
                    budget_counts,
                    created_by,
                    created_by_id,
                    gate,
                    allow,
                    expire_ms,
                    request_id,
                };
                // Its first message goes in the same store job, answered in
                // request order as any submission is.
                if let Some(mut first) = submit {
                    if let Command::Submit { bot, .. } = first.as_mut() {
                        bot.clone_from(&forking.bot);
                    }
                    return self
                        .submit(*first, Some(forking), session, output, id, bound, None)
                        .await;
                }
                let created = store.op("fork", move |db| forking.fork(db)).await?;
                if let Some(ms) = expire_ms {
                    self.expire_by(tokio::time::Instant::now() + Duration::from_millis(ms));
                }
                Ok(created)
            }
            Command::MessagePairs {
                before_ms,
                before,
                limit,
            } => {
                let reader = store.reader();
                self.observe(session, output, id, async move {
                    reader
                        .read("message_pairs", move |db| {
                            db.message_pairs(before_ms, before, limit)
                        })
                        .await
                })
            }
            Command::Events { bot, after, limit } => {
                let reader = store.reader();
                self.observe(session, output, id, async move {
                    (reader.read("events", move |db| db.events(&bot, after, limit))).await
                })
            }
            Command::HistoryNodes {
                bot,
                from,
                limit,
                min_node,
                oldest_first,
            } => {
                let reader = store.reader();
                self.observe(session, output, id, async move {
                    (reader.read("history_nodes", move |db| {
                        db.history_nodes(&bot, from, limit.unwrap_or(400), min_node, oldest_first)
                    }))
                    .await
                })
            }
            Command::Relate {
                bot,
                at,
                request_id,
                kind,
                target,
                body,
                raise,
                lower,
            } => {
                name("request_id", &request_id)?;
                let to = Relation {
                    kind,
                    target: Some(target),
                    body,
                    raise,
                    lower,
                }
                .checked()?;
                let store = store.clone();
                self.write(session, output, id, Then::Reply, async move {
                    Written::Value(
                        store
                            .op("relate", move |db| {
                                db.relate(&bot, at, to, &request_id)
                                    .map(|relation| json!({"relation":relation}))
                            })
                            .await,
                    )
                })
            }
            Command::Relations {
                bot,
                kinds,
                nodes,
                before,
                limit,
            } => {
                let reader = store.reader();
                self.observe(session, output, id, async move {
                    reader
                        .read("relations", move |db| {
                            let nodes = nodes.as_deref();
                            db.relations(&bot, &kinds, nodes, before, limit.unwrap_or(64))
                        })
                        .await
                })
            }
            Command::Flagged {
                bot,
                flag,
                after,
                limit,
            } => {
                let reader = store.reader();
                self.observe(session, output, id, async move {
                    reader
                        .read("flagged", move |db| {
                            db.flagged(&bot, &flag, after, limit.unwrap_or(256))
                        })
                        .await
                })
            }
            Command::HistoryItems { bot, nodes } => {
                let reader = store.reader();
                self.observe(session, output, id, async move {
                    (reader.read("history_items", move |db| {
                        db.history_items_reply(&bot, &nodes)
                    }))
                    .await
                })
            }
            Command::StepCalls {
                bot,
                node,
                turn,
                call_id,
                calls,
                names,
                after,
                limit,
            } => {
                let limit = limit.unwrap_or(200);
                let reader = store.reader();
                if let Some(calls) = calls {
                    if node.is_some() || turn.is_some() || call_id.is_some() || after.is_some() {
                        return fail_with(
                            "invalid_step_calls",
                            "name calls, or a node or a turn and a call_id",
                        );
                    }
                    let calls: Vec<(i64, String)> = calls
                        .into_iter()
                        .map(|call| (call.node, call.call_id))
                        .collect();
                    return self.observe(session, output, id, async move {
                        (reader.read("step_calls", move |db| {
                            db.calls_steps_reply(&bot, &calls, names.as_deref(), limit)
                        }))
                        .await
                    });
                }
                let (at, Some(call_id)) = (
                    match (node, turn) {
                        (Some(node), None) => agent_runtime::store::StepsOf::Node(node),
                        (None, Some(turn)) => agent_runtime::store::StepsOf::Turn(turn),
                        _ => return fail_with("invalid_step_calls", "name a node or a turn"),
                    },
                    call_id,
                ) else {
                    return fail_with("invalid_step_calls", "name the call_id");
                };
                self.observe(session, output, id, async move {
                    (reader.read("step_calls", move |db| {
                        let names = names.as_deref();
                        db.step_calls_reply(&bot, at, &call_id, names, after, limit)
                    }))
                    .await
                })
            }
            Command::Audit {
                before,
                since_ms,
                until_ms,
                bot,
                bot_id,
                turn,
                kind,
                place,
                approved,
                access,
                outcome,
                tool,
                limit,
            } => {
                let query = agent_runtime::store::audit::Query {
                    before,
                    since_ms,
                    until_ms,
                    bot,
                    bot_id,
                    turn,
                    kind,
                    place,
                    approved,
                    access,
                    outcome,
                    tool,
                    limit,
                };
                query.check()?;
                let reader = store.reader();
                self.observe(session, output, id, async move {
                    reader.read("audit", move |db| db.audit(&query)).await
                })
            }
            Command::AuditTrim { before, before_ms } => {
                // Pieces of rows, oldest first, each its own job, on a task
                // of its own, as a prune's are.
                let bound = store
                    .op("audit_bound", move |db| db.audit_bound(before, before_ms))
                    .await?;
                let (store, output) = (store.clone(), output.clone());
                self.retention.spawn(carry(async move {
                    let result = async {
                        let mut trimmed = 0;
                        loop {
                            let (piece, more) = store
                                .op("audit_trim", move |db| db.audit_trim(bound))
                                .await?;
                            trimmed += piece;
                            if !more {
                                return Ok(json!({"trimmed":trimmed,"before":bound}));
                            }
                        }
                    }
                    .await;
                    retention_reply(session, &output, id, result).await;
                }));
                Err(Error::new("deferred"))
            }
            Command::StoreShrink { dry_run: true } => {
                let store = store.clone();
                let now = handles::now_ms() as i64;
                self.observe(session, output, id, async move {
                    let free = agent_runtime::sandbox::free_bytes;
                    Ok(store.shrink_plan(now, free).await?.json())
                })
            }
            Command::StoreShrink { dry_run: false } => {
                // On a task of its own, as a trim's pieces are: its batches
                // and its `VACUUM` are jobs on the store's threads, and the
                // answer comes when it is done.
                let (store, output) = (store.clone(), output.clone());
                let now = handles::now_ms() as i64;
                self.retention.spawn(async move {
                    let free = agent_runtime::sandbox::free_bytes;
                    let result = store.shrink(now, free).await.map(|shrunk| shrunk.json());
                    retention_reply(session, &output, id, result).await;
                });
                Err(Error::new("deferred"))
            }
            Command::HistorySearch { bot, query, before } => {
                let reader = store.reader();
                self.observe(session, output, id, async move {
                    let many = bot.contains(['*', '?', '[']);
                    (reader.read("history_search", move |db| match many {
                        true => db.history_search_bots(&bot, &query, before, None),
                        false => db.history_search(&bot, &query, before, false),
                    }))
                    .await
                })
            }
            Command::Prompts {
                bot,
                turn,
                bytes,
                persons,
                persons_each,
                calls,
            } => {
                let reader = store.reader();
                self.observe(session, output, id, async move {
                    (reader.read("prompts", move |db| {
                        db.prompts_and_persons(
                            &bot,
                            turn,
                            bytes.unwrap_or(64 * 1024),
                            persons,
                            persons_each,
                            calls,
                        )
                    }))
                    .await
                })
            }
            Command::Artifact {
                bot,
                turn,
                call_id,
                stream,
                offset,
                limit,
            } => {
                store
                    .op("artifact_page", move |db| {
                        db.artifact_page(
                            &bot,
                            turn,
                            &call_id,
                            &stream,
                            offset,
                            limit.unwrap_or(64 * 1024),
                        )
                    })
                    .await
            }
            Command::Follow {
                bot,
                after,
                since_ms,
                kinds,
            } => {
                if after < 0 {
                    return fail_with("invalid_event_page", "after must be 0 or more");
                }
                if since_ms.is_some() && after != 0 {
                    return fail_with("invalid_event_page", "after and since_ms are exclusive");
                }
                if kinds.as_ref().is_some_and(|kinds| {
                    kinds.is_empty() || kinds.iter().any(|kind| name("kind", kind).is_err())
                }) {
                    return fail_with(
                        "invalid_follow_kinds",
                        "kinds must name one or more event kinds",
                    );
                }
                // `*` follows every bot from a store-wide cursor, and a GLOB
                // pattern the bots it names, any made later too.
                if hub::is_pattern(&bot) {
                    if bot.len() > 256 {
                        return fail_with(
                            "invalid_bot_filter",
                            "bot is a name or a GLOB pattern of 1 to 256 bytes",
                        );
                    }
                } else if bot != hub::ALL {
                    let check = bot.clone();
                    store.read("inspect", move |db| db.inspect(&check)).await?;
                }
                let after = match since_ms {
                    Some(since_ms) => {
                        store
                            .op("cursor_since", move |db| db.cursor_since(since_ms))
                            .await?
                    }
                    None => after,
                };
                let wanted = kinds.clone().map(|kinds| kinds.into_iter().collect());
                let sub = self
                    .hub
                    .subscribe(&bot, session, output.clone(), after, wanted);
                let (store, hub, replay_bot, output) =
                    (store.clone(), self.hub.clone(), bot.clone(), output.clone());
                let replay_sub = sub.clone();
                let task = self.replays.spawn(carry(async move {
                    if replay(store, hub, replay_bot, replay_sub).await.is_err() {
                        output.close();
                    }
                }));
                sub.lock().unwrap().set_replay(task);
                Ok(json!({"following":bot,"after":after,"kinds":kinds}))
            }
            command @ Command::Submit { .. } => {
                self.submit(command, None, session, output, id, bound, workspace_error)
                    .await
            }
            Command::Interrupt {
                bot,
                turn: Some(turn),
            } => self.interrupt(bot, turn).await,
            Command::Interrupt { bot, turn: None } => self.interrupt_running(bot).await,
            Command::Shutdown { grace_ms } => {
                if grace_ms > 86_400_000 {
                    return fail_with("invalid_timeout", "grace_ms may be up to 86400000");
                }
                Ok(json!({"shutting_down":true}))
            }
        }
    }

    /// A `submit`, or the first message of the fork `forking` makes in the
    /// same store job, so a copy asked something at once costs one commit
    /// for both. Answered once committed, in request order.
    #[allow(clippy::too_many_arguments)]
    async fn submit(
        &mut self,
        command: Command,
        forking: Option<Forking>,
        session: u64,
        output: &Output,
        id: Value,
        bound: Bound,
        workspace_error: Option<Error>,
    ) -> Result<Value> {
        let Command::Submit {
            bot,
            bot_id,
            request_id,
            prompt,
            workspace: path,
            model,
            effort,
            speed,
            delivery,
            expected_turn,
            from,
            origin,
            person,
            spoken,
            transcript,
            as_person,
            quotes,
            budget_tokens,
            budget_counts,
            images,
            wait_ms,
            output_schema,
            replaces,
            relates_to,
            metadata,
        } = command
        else {
            unreachable!("only a submit is submitted")
        };
        let metadata = metadata
            .map(agent_runtime::store::metadata::checked)
            .transpose()?;
        name("request_id", &request_id)?;
        if replaces.is_some_and(|message| message < 1) {
            return fail_with("invalid_replaces", "replaces names a message, 1 or more");
        }
        let images = images_checked(
            images.unwrap_or_default(),
            |images| images.iter().collect(),
            "a prompt",
        )
        .await?;
        if origin.is_some() && from.is_some() {
            return fail_with("invalid_origin", "from and origin are mutually exclusive");
        }
        if let Some(origin) = &origin {
            name("origin", origin).map_err(|e| Error {
                code: "invalid_origin".into(),
                ..e
            })?;
        }
        if let Some(person) = &person {
            if from.is_some() || origin.is_some() {
                return fail_with(
                    "invalid_person",
                    "person, from and origin are mutually exclusive",
                );
            }
            name("person", person).map_err(|e| Error {
                code: "invalid_person".into(),
                ..e
            })?;
        }
        if spoken && from.is_some() {
            return fail_with(
                "invalid_spoken",
                "a bot's turn writes its words, so from and spoken are mutually exclusive",
            );
        }
        if transcript.is_some() && !spoken {
            return fail_with(
                "invalid_transcript",
                "a transcript is the conversation spoken words came out of, so it needs spoken",
            );
        }
        if transcript
            .as_ref()
            .is_some_and(|talk| talk.len() > agent_client::TRANSCRIPT_BYTES)
        {
            return fail_with(
                "invalid_transcript",
                format!(
                    "a transcript may be up to {} bytes, the newest of the talk",
                    agent_client::TRANSCRIPT_BYTES
                ),
            );
        }
        if as_person && from.is_some() {
            return fail_with(
                "invalid_as_person",
                "a bot's turn sends it, so from and as_person are mutually exclusive",
            );
        }
        let quotes = quotes.unwrap_or_default();
        if quotes.len() > MAX_QUOTES {
            return fail_with(
                "invalid_quote",
                format!("a prompt may quote up to {MAX_QUOTES} messages"),
            );
        }
        if let Some(quote) = quotes.iter().find(|quote| quote.message < 1) {
            return Err(
                Error::with("invalid_quote", "a quoted message is 1 or more")
                    .facts(json!({"bot":quote.bot,"message":quote.message})),
            );
        }

        if prompt.len() > agent_runtime::store::Database::PROMPT_BYTES {
            return fail_with(
                "prompt_limit",
                format!(
                    "prompt may be up to {} bytes",
                    agent_runtime::store::Database::PROMPT_BYTES
                ),
            );
        }
        // What a busy bot does with it is the client's to say.
        let delivery = match delivery.as_deref() {
            None => {
                return Err(Error::with(
                    "invalid_delivery",
                    format!(
                        "delivery is required: one of {}",
                        Delivery::NAMES.join(", ")
                    ),
                )
                .facts(json!({"deliveries":Delivery::NAMES})));
            }
            Some(mode) => Delivery::requested(mode)?,
        };
        if expected_turn.is_some() && delivery != Delivery::Steer {
            return fail_with("invalid_delivery", "expected_turn needs delivery steer");
        }
        // A steer joins a turn that already has its cap.
        if budget_tokens.is_some() && delivery == Delivery::Steer {
            return fail_with(
                "invalid_delivery",
                "budget_tokens starts a turn; a steer joins one, so send it with reject or queue",
            );
        }
        // An attached message joins whatever call the bot makes next.
        if delivery == Delivery::Attach
            && (budget_tokens.is_some()
                || path.is_some()
                || model.is_some()
                || effort.is_some()
                || speed.is_some())
        {
            return fail_with(
                "invalid_delivery",
                "attach joins the bot's next model call, so it takes no workspace, model, effort, speed or budget_tokens",
            );
        }
        // A steer or an attached message joins a turn whose reply
        // was asked for already.
        if output_schema.is_some() && matches!(delivery, Delivery::Steer | Delivery::Attach) {
            return fail_with(
                "invalid_delivery",
                "output_schema shapes the reply of the turn it starts; a steer or an attached message joins one, so send it with reject or queue",
            );
        }
        let output_schema = match output_schema {
            None => None,
            Some(schema @ Value::Object(_)) => {
                let text = schema.to_string();
                if text.len() > MAX_OUTPUT_SCHEMA_BYTES {
                    return fail_with(
                        "invalid_output_schema",
                        format!(
                            "output_schema may be up to {MAX_OUTPUT_SCHEMA_BYTES} bytes as JSON"
                        ),
                    );
                }
                Some(text)
            }
            Some(_) => {
                return fail_with(
                    "invalid_output_schema",
                    "output_schema is a JSON Schema object",
                );
            }
        };
        if wait_ms.is_some() && delivery != Delivery::Attach {
            return fail_with(
                "invalid_delivery",
                "wait_ms is how long an attached message waits, so it needs delivery attach",
            );
        }
        if wait_ms.is_some_and(|n| n == 0 || n > MAX_WAIT_MS) {
            return fail_with(
                "invalid_wait",
                format!("wait_ms must be from 1 to {MAX_WAIT_MS}"),
            );
        }
        if budget_tokens.is_some_and(|n| n == 0 || n > i64::MAX as u64) {
            return fail_with(
                "invalid_budget",
                format!("budget_tokens must be from 1 to {}", i64::MAX),
            );
        }
        let budget_counts = counts(budget_tokens, budget_counts)?;
        // A steer that may keep its model, effort or speed for the
        // turn's end is noted before its commit, so an end reaped before
        // its answer still looks for what it kept.
        if delivery == Delivery::Steer
            && (model.is_some() || effort.is_some() || speed.is_some())
            && self.active.contains_key(&bot)
        {
            self.kept.insert(bot.clone());
        }
        // A turn may run in another checkout or on another model of
        // the same family; the conversation encoding never changes.
        let options = TurnOptions {
            workspace: workspace_error.map_or(Ok(path), Err)?,
            model,
            effort,
            speed,
            delivery,
            expected_turn,
            from: from.map(|author| (author.bot, author.turn)),
            origin,
            person,
            spoken,
            transcript,
            as_person,
            quotes,
            kept: None,
            budget_tokens,
            budget_counts,
            images,
            wait_ms,
            output_schema,
            fact: false,
            relates_to: match relates_to.map(Relation::checked).transpose()? {
                Some(to) if to.node.is_none() => {
                    return fail_with("invalid_relation", "a message's relation names its target");
                }
                to => to,
            },
            metadata,
        };
        // A slot is promised before the commit that may take it, so
        // admissions queued together cannot start more turns than
        // the limit allows.
        // A `configure` kept for a turn that has ended, its task not
        // yet reaped, is taken before this turn can start; one still
        // running keeps it.
        self.take_configure(&bot).await?;
        let capacity = self.has_capacity();
        let reserved = capacity && self.limit_active != 0;
        self.reserved += usize::from(reserved);
        // A steer arms the running turn inside its committing job,
        // as `end_queued` does, so no round boundary before the
        // answer finds it waiting behind a cleared flag.
        // Withdrawing a message in line may expose steers behind it,
        // as `end_queued` does, whatever this one's delivery.
        let steering = matches!(delivery, Delivery::Steer | Delivery::Attach);
        let steers = self
            .active
            .get(&bot)
            .filter(|_| steering || replaces.is_some())
            .map(|active| active.steers.clone());
        let (b, r) = (bot.clone(), request_id.clone());
        let providers = self.providers.clone();
        let expire_ms = forking.as_ref().and_then(|forking| forking.expire_ms);
        let queued = self
            .store
            .queue("begin", move |db| {
                let submitted = |db: &mut agent_runtime::store::Database, fork| {
                    let identity = db.identity(&b, bot_id)?;
                    let begin = |db: &mut agent_runtime::store::Database| {
                        db.begin(&b, &r, &prompt, capacity, &options, |bot, model| {
                            validate_provider(&providers, bot, model)
                        })
                    };
                    // The replaced message is withdrawn and this one
                    // sent in one step: no turn takes it in between, and
                    // a refused send leaves it in line.
                    let (started, replaced) = match replaces {
                        None => (begin(db)?, None),
                        Some(message) => db.atomic(|db| {
                            let replaced = db.replace(&b, message, &r, &options)?;
                            Ok((begin(db)?, Some(replaced)))
                        })?,
                    };
                    let withdrawn = replaced.as_ref().is_some_and(|r| r.status == "withdrawn");
                    if (withdrawn
                        || (steering
                            && started.fresh
                            && matches!(started.status, "queued" | "attached")))
                        && let Some(steers) = &steers
                    {
                        steers.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    Ok((identity, started, replaced, fork))
                };
                // A fork and its first message commit together, or neither.
                match forking {
                    None => submitted(db, None),
                    Some(forking) => db.atomic(|db| {
                        let fork = forking.fork(db)?;
                        let duplicate = fork["duplicate"] == true;
                        let submitted = submitted(db, Some(fork))?;
                        // A fork made before came with its first message,
                        // or with none: a resend whose message is new is
                        // another request under the fork's key.
                        if duplicate && submitted.1.fresh {
                            return Err(Error::with(
                                "idempotency_conflict",
                                "submit differs from the request that made the fork",
                            )
                            .facts(json!({"field":"submit"})));
                        }
                        Ok(submitted)
                    }),
                }
            })
            .await;
        if let Some(ms) = expire_ms {
            self.expire_by(tokio::time::Instant::now() + Duration::from_millis(ms));
        }
        let answer = match queued {
            Ok(answer) => answer,
            Err(error) => {
                self.reserved -= usize::from(reserved);
                return Err(error);
            }
        };
        // Sooner than its due is harmless: a retry's look finds
        // nothing and plans the next.
        if let Some(wait) = wait_ms {
            self.lapse_by(tokio::time::Instant::now() + Duration::from_millis(wait));
        }
        self.admissions.push_back(Admission {
            session,
            output: output.clone(),
            id,
            bound,
            pending: Pending::Submit {
                bot,
                request_id,
                delivery,
                reserved,
                held: self.held(),
                answer,
                answered: None,
            },
        });
        Err(Error::new("deferred"))
    }
}

/// A kept `configure` the store refused to take stays kept: the bot's next
/// turn start takes it first, and waits while the store refuses.
fn kept_for_start(taken: Result<()>) -> Result<()> {
    match taken {
        Err(error) if error.code == "storage_error" => Ok(()),
        taken => taken,
    }
}

/// When the daemon next looks whether it has been idle `idle_exit` since
/// `last_activity`: then, or within the hour for a wait too long to add.
fn idle_due(
    last_activity: std::time::Instant,
    idle_exit: Option<Duration>,
) -> tokio::time::Instant {
    let last = tokio::time::Instant::from_std(last_activity);
    idle_exit
        .and_then(|idle| last.checked_add(idle))
        .unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(3600))
}

/// Commit a finished turn. A group that cannot commit (a full disk, say)
/// leaves nothing durable, so the completion is tried again, with backoff,
/// while the bot stays busy and other bots go on. An interrupt that arrives
/// meanwhile is honored: the next attempt ends the turn as interrupted.
/// Only shutdown stops it (its cause, or the service dropping the turn's
/// slot): the turn then stays running in the store, and the next start ends
/// it as interrupted.
async fn commit_finish(
    store: &Store,
    bot: &str,
    turn: i64,
    error: Option<&Error>,
    summary_after: bool,
    cancelled: &mut watch::Receiver<Option<&'static str>>,
) -> Result<bool> {
    let mut error = error.cloned();
    let mut backoff = Duration::from_millis(10);
    loop {
        let (name, attempt) = (bot.to_owned(), error.clone());
        let failure = match store
            .op_pruning("finish", bot.to_owned(), move |db| {
                turn::Finished::record(db, &name, turn, attempt.as_ref(), summary_after)
            })
            .await
        {
            Err(failure) if failure.code == "storage_error" => failure,
            done => return done,
        };
        let interrupted = error.as_ref().is_some_and(|e| e.code == turn::INTERRUPTED);
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            cause = cancelled.wait_for(|cause| {
                *cause == Some(turn::SHUTDOWN) || (!interrupted && *cause == Some(turn::INTERRUPTED))
            }) => match cause.map(|cause| *cause) {
                Ok(Some(turn::INTERRUPTED)) => {
                    error = Some(Error::new(turn::INTERRUPTED));
                    continue;
                }
                _ => return Err(failure),
            },
        }
        backoff = (backoff * 2).min(Duration::from_secs(1));
    }
}

/// Whether an answered admission's events are in its session's queue: the
/// publisher has passed them, and no follow of the bot in that session is
/// still replaying history, which delivers them only when it reaches them.
fn delivered(hub: &Hub, events: &Unpublished) -> bool {
    events.cursor <= hub.published() && !hub.replaying(&events.bot, events.session)
}

/// Answer the admissions still queued at shutdown and start their turns, so
/// shutdown parks those turns like any other running turn (or, on a fatal
/// error, ends them). A stdio owner that
/// cannot take a reply within its timeout gets no more: the rest settle
/// without waiting on it again.
async fn answer_queued(
    service: &mut Service,
    sessions: &mut HashMap<u64, Output>,
    stdio_owner: bool,
) {
    let mut stdout_lost = false;
    while !service.admissions.is_empty() {
        let (session, output, id, result) = service.settle().await;
        if stdout_lost && session == 0 && stdio_owner {
            continue;
        }
        // Only the stdio owner's reply can fail.
        stdout_lost |= reply(service, sessions, stdio_owner, session, &output, id, result)
            .await
            .is_err();
    }
}

/// Answer a client's write that landed, then start the serving its lease
/// held, as the serial path did after its reply.
async fn answer_write(
    service: &mut Service,
    sessions: &mut HashMap<u64, Output>,
    stdio_owner: bool,
    session: u64,
    write: Write,
    done: Option<Written>,
) -> Result<()> {
    let Write { output, id, then } = write;
    if let (Then::Called(launch, call_id), Some(Written::Value(Ok(called)))) = (&then, &done) {
        let expires_ms = called["expires_ms"].as_u64();
        service.command_waits(
            session,
            output,
            id,
            launch.clone(),
            call_id.clone(),
            expires_ms,
        );
        service.writing.credits.remove(&session);
        return Ok(());
    }
    let serving = match &then {
        Then::Answered { serving, .. } => serving.clone(),
        _ => None,
    };
    if let Some(result) = service.written(then, done) {
        reply(service, sessions, stdio_owner, session, &output, id, result).await?;
    }
    if let Some((tag, lease)) = serving {
        service.hub.start(&tag, session, lease);
    }
    service.writing.credits.remove(&session);
    Ok(())
}

/// Answer a client's `configure` that finished beside the run loop: apply its
/// live updates, or hand off a cross-family switch to `switch_pieces`.
async fn answer_configured(
    service: &mut Service,
    sessions: &mut HashMap<u64, Output>,
    stdio_owner: bool,
    asker: lane::Asker,
    bot: String,
    done: Result<Configured>,
) -> Result<()> {
    let session = asker.session;
    let output = asker.output.clone();
    let id = asker.id.clone();
    let result = match done {
        Ok(configured) => service.finish_configure(configured, Some(asker)).await,
        Err(error) => Err(error),
    };
    // If a turn ended while this configure was in flight (deferring
    // `take_configure` or recording `configure_pending` before turn end) and
    // a pending configure still remains (kept, live_only, or errored), take
    // it now before replying.
    if service.kept.contains(&bot) && service.active.get(&bot).and_then(Active::running).is_none() {
        let _ = Box::pin(service.take_configure(&bot)).await;
    }
    if std::mem::take(&mut service.writing.deferred_ready) {
        service.ready_hint = true;
    }
    if !result.as_ref().is_err_and(|e| e.code == "deferred") {
        reply(service, sessions, stdio_owner, session, &output, id, result).await?;
    }
    service.writing.credits.remove(&session);
    Ok(())
}

/// Answer the writes on their way as they land: they are in the store's
/// queue, which commits them before it closes.
async fn answer_written(
    service: &mut Service,
    sessions: &mut HashMap<u64, Output>,
    stdio_owner: bool,
) {
    while let Some((session, write, done)) = service.writing.lane.next().await {
        if answer_write(service, sessions, stdio_owner, session, write, done)
            .await
            .is_err()
        {
            break;
        }
    }
    while let Some((asker, bot, done)) = service.writing.configuring.next().await {
        if answer_configured(service, sessions, stdio_owner, asker, bot, done)
            .await
            .is_err()
        {
            break;
        }
    }
}

/// Answer the reads still running or waiting, within a few seconds; any
/// left after that go unanswered, as the daemon stops.
async fn answer_observed(
    service: &mut Service,
    sessions: &mut HashMap<u64, Output>,
    stdio_owner: bool,
) {
    let by = tokio::time::Instant::now() + Duration::from_secs(5);
    while let Ok(Some((asker, sent))) = tokio::time::timeout_at(by, service.lane.next()).await {
        if !sent && unanswered(service, sessions, stdio_owner, asker.session).is_err() {
            break;
        }
    }
    service.lane.stop().await;
}

/// A session that could not take its answer goes, as `reply` drops it;
/// for the stdio owner, the daemon ends.
fn unanswered(
    service: &mut Service,
    sessions: &mut HashMap<u64, Output>,
    stdio_owner: bool,
    session: u64,
) -> Result<()> {
    if session == 0 && stdio_owner {
        return fail("output_closed");
    }
    if sessions.remove(&session).is_some() {
        service.sessions = sessions.len();
        service.hub.close_session(session);
        service.handles.close_session(session);
    }
    Ok(())
}

/// Answer a request: the stdio owner gets bounded backpressure, and losing
/// it ends the daemon; a socket client that cannot take the reply is dropped.
async fn reply(
    service: &mut Service,
    sessions: &mut HashMap<u64, Output>,
    stdio_owner: bool,
    session: u64,
    output: &Output,
    id: Value,
    result: Result<Value>,
) -> Result<()> {
    if session == 0 && stdio_owner {
        if !matches!(
            tokio::time::timeout(Duration::from_secs(5), output.respond(id, result)).await,
            Ok(Ok(()))
        ) {
            return fail("output_closed");
        }
    } else if output.try_respond(id, result).is_err() {
        if sessions.remove(&session).is_some() {
            service.sessions = sessions.len();
            service.hub.close_session(session);
            service.handles.close_session(session);
        }
        output.close();
    }
    Ok(())
}

/// Delete a bot one bounded piece per job, on the caller's task, so other
/// bots' requests and commits interleave with a large deletion. Its last
/// piece queues the notice for followers as it frees the name. An expiry
/// passes the time the bot was found due by, so a bot no longer due stays.
async fn delete_pieces(
    store: Store,
    providers: Arc<HashMap<String, Provider>>,
    daemon: agent_runtime::sandbox::Daemon,
    bot: String,
    bot_id: i64,
    due_by: Option<i64>,
) -> Result<Value> {
    let mut deleted = json!({"bot":bot,"bot_id":bot_id,"duplicate":false,
            "turns":0,"events":0,"nodes":0});
    let reclaim_waits = loop {
        let name = bot.clone();
        let providers = providers.clone();
        let piece = store
            .op_pruning("delete_bot", name.clone(), move |db| {
                let piece = db.delete_bot_piece(
                    &name,
                    bot_id,
                    due_by,
                    agent_runtime::store::Database::RETENTION_PIECE,
                )?;
                // Connections are keyed by name. Forget them before the
                // writer can give it to another bot, even in this group.
                if piece["done"] == true {
                    for provider in providers.values() {
                        provider.forget(&name);
                    }
                }
                Ok(piece)
            })
            .await;
        // A resent delete runs beside the first; whichever
        // takes the last piece finishes the deletion, and
        // the other only reports the pieces it took, since
        // the name may already hold a later bot.
        let piece = match piece {
            Err(error) if error.code == "bot_not_found" => {
                let name = bot.clone();
                if !store.op("gone", move |db| db.gone(&name, bot_id)).await? {
                    return Err(error);
                }
                deleted["duplicate"] = json!(true);
                return Ok(deleted);
            }
            piece => piece?,
        };
        for key in ["turns", "events", "nodes"] {
            deleted[key] =
                json!(deleted[key].as_i64().unwrap_or(0) + piece[key].as_i64().unwrap_or(0));
        }
        if piece["done"] == true {
            break piece["reclaim"] != false;
        }
    };
    // What it left that nothing else holds now goes too, a page per job,
    // when switches left anything at all.
    if reclaim_waits {
        reclaim(&store).await?;
    }
    // Its own socket is keyed by identity and can close later. Closing
    // it takes a lock and unlinks a file: off the runtime thread.
    let _ = tokio::task::spawn_blocking(move || daemon.release(bot_id)).await;
    Ok(deleted)
}

/// Free what switches left that no bot owns, a page per store job.
async fn reclaim(store: &Store) -> Result<()> {
    let mut at = agent_runtime::store::Reclaim::default();
    while let Some(next) = store
        .op("switch_reclaim", move |db| db.switch_reclaim(at))
        .await?
    {
        at = next;
    }
    Ok(())
}

/// Answer a read from the observation lane, in its own task.
fn deliver(
    session: u64,
    output: Output,
    id: Value,
    result: Result<output::Reply>,
) -> futures_util::future::BoxFuture<'static, bool> {
    Box::pin(async move { reply_of(session, &output, id, result).await })
}

/// Answer a request from a task of its own: the stdio owner waits a few
/// seconds for room, and a socket client that cannot take it is closed.
/// Whether it was sent.
///
/// Match ordinary replies: the stdio owner (session zero) gets bounded
/// backpressure; socket clients cannot hold up a reply task when they lag.
/// Tools a model of `served` is shown as custom tools when a bot switches
/// to it: their calls and results go as custom ones.
fn custom_tools(
    served: &Provider,
    record: &agent_runtime::store::Bot,
) -> std::collections::HashSet<String> {
    match served.grammars() {
        true => (record.offered().iter())
            .filter(|name| *name == "apply_patch")
            .cloned()
            .chain(
                (record.declared.iter())
                    .filter(|tool| tool.grammar.is_some())
                    .map(|tool| tool.name.clone()),
            )
            .collect(),
        false => Default::default(),
    }
}

/// One step of a packing pass, from bot id `from`: a batch read and
/// packed (or unpacked) on a reader and written by the worker. `quiet`:
/// no turn runs, so idle bots may be packed; woken bots are unpacked
/// either way. The bot the pass goes on from, or when the next pass is
/// due, in epoch ms.
async fn pack(store: Store, from: i64, quiet: bool) -> Result<std::result::Result<i64, i64>> {
    let now = now_ms() as i64;
    match store
        .read("to_pack", move |db| db.to_pack(now, from, quiet))
        .await?
    {
        agent_runtime::store::Pack::Due(at) => Ok(Err(at)),
        agent_runtime::store::Pack::Batch(batch) => {
            let bot = batch.bot_id();
            store.op("packed", move |db| db.packed(batch)).await?;
            Ok(Ok(bot))
        }
    }
}

async fn retention_reply(session: u64, output: &Output, id: Value, result: Result<Value>) -> bool {
    reply_of(session, output, id, result.map(output::Reply::Value)).await
}

/// [`retention_reply`] for a result that may be written already.
async fn reply_of(session: u64, output: &Output, id: Value, result: Result<output::Reply>) -> bool {
    let sent = if session == 0 {
        matches!(
            tokio::time::timeout(Duration::from_secs(5), output.respond_reply(id, result)).await,
            Ok(Ok(()))
        )
    } else {
        output.try_respond_reply(id, result).is_ok()
    };
    if !sent {
        output.close();
    }
    sent
}

/// Every provider's listing, as `provider_models` answers: a few asked at
/// a time, so bodies being read stay a few limits' worth, and all within
/// one deadline however many there are.
async fn provider_models(providers: Arc<HashMap<String, Provider>>) -> Result<Value> {
    let mut names: Vec<String> = providers.keys().cloned().collect();
    names.sort();
    let by = tokio::time::Instant::now() + Duration::from_secs(15);
    let asks = names.clone().into_iter().map(|name| {
        let providers = providers.clone();
        async move {
            tokio::time::timeout_at(by, providers[&name].models())
                .await
                .unwrap_or_else(|_| Err(Error::new("provider_models_deadline")))
        }
    });
    let listed: Vec<_> = futures_util::StreamExt::collect(futures_util::StreamExt::buffered(
        futures_util::stream::iter(asks),
        4,
    ))
    .await;
    // Each entry names its provider's API family and effort levels, as
    // `ready.providers` does, so a client connected before a reload added
    // a provider can still tell which models its agent may switch to and
    // at what effort; room for that is held back from the listings. A
    // listing that answered carries its provider's speeds as it has them
    // now, sized with it: the ones `ready` announced were the list's,
    // before any listing answered.
    const BOUND: usize = 128;
    let limit = output::MAX_EVENT.saturating_sub(BOUND * names.len());
    let listed = names.into_iter().zip(listed).map(|(name, listed)| {
        let speeds = providers[&name].speeds();
        (name, listed, speeds)
    });
    let mut answer = fit_listings(listed, limit)?;
    for (name, entry) in answer.iter_mut() {
        if let (Some(provider), Some(entry)) = (providers.get(name), entry.as_object_mut()) {
            let family = provider.family();
            entry.insert("family".into(), json!(family.name()));
            entry.insert("efforts".into(), json!(family.efforts()));
            entry.insert("persistent".into(), json!(provider.persistent()));
        }
    }
    Ok(json!({"providers": answer}))
}

/// The model catalog at `path`, rewritten from every provider's listing
/// once the daemon serves: after `ready`, so a start waits on no provider,
/// and the listings stay kept for the clients that ask next. A provider
/// that did not answer keeps its lines as they were.
async fn refresh_models(providers: Arc<HashMap<String, Provider>>, path: PathBuf) {
    let Ok(listing) = provider_models(providers).await else {
        return;
    };
    let _ =
        tokio::task::spawn_blocking(move || agent_client::models::refresh(&path, &listing)).await;
}

/// One `provider_models` reply carries every listing, so it must fit one
/// event of `limit` bytes: a listing past what is left is refused by name
/// rather than failing the whole answer. Room for each refusal is held back
/// first, so refusals always fit; more providers than even refusals fit
/// for fail the request as a whole.
fn fit_listings(
    listed: impl ExactSizeIterator<Item = (String, Listed, Value)>,
    limit: usize,
) -> Result<serde_json::Map<String, Value>> {
    const REFUSAL: usize = 160;
    let listed: Vec<_> = listed.collect();
    let held: usize = listed.iter().map(|(name, ..)| name.len() + REFUSAL).sum();
    let Some(mut room) = limit.saturating_sub(4096).checked_sub(held) else {
        return Err(Error::with(
            "provider_models_limit",
            format!("{} providers are more than one reply holds", listed.len()),
        ));
    };
    let mut answer = serde_json::Map::new();
    for (name, result, speeds) in listed {
        // A kept listing is its JSON text: sized as it is, parsed only once
        // it fits.
        let refused = result
            .as_ref()
            .err()
            .map(|error| json!({"error": error.code, "detail": error.detail}));
        let size = name.len()
            + 20
            + match (&result, &refused) {
                (Ok(models), _) => models.len() + 12 + output::encoded_len(&speeds)?,
                (_, refused) => output::encoded_len(refused)?,
            };
        let entry = match (room.checked_sub(size), result, refused) {
            (Some(left), Ok(models), _) => {
                room = left;
                json!({"models": serde_json::from_str::<Value>(&models)?, "speeds": speeds})
            }
            (Some(left), Err(_), refused) => {
                room = left;
                refused.unwrap_or_default()
            }
            (None, _, _) => json!({
                "error": "provider_models_limit",
                "detail": format!("listing is {size} bytes, {room} left in the reply"),
            }),
        };
        answer.insert(name, entry);
    }
    Ok(answer)
}

/// The program this daemon hands its agents as `AGENT_BIN`: the one its
/// starter named in `AGENT_BIN` when that is this same program (the same
/// file under another name, or a copy of it of the same length and time of
/// writing), as a client that starts the daemon by a name of its own
/// gives it; else this daemon's own.
fn agent_bin() -> std::io::Result<std::path::PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let exe = std::env::current_exe()?;
    let named = std::env::var_os("AGENT_BIN").map(std::path::PathBuf::from);
    let same = |given: &std::path::Path| {
        let (Ok(given), Ok(own)) = (std::fs::metadata(given), std::fs::metadata(&exe)) else {
            return false;
        };
        (given.dev(), given.ino()) == (own.dev(), own.ino())
            || (given.len() == own.len()
                && given.modified().ok().is_some()
                && given.modified().ok() == own.modified().ok())
    };
    Ok(
        match named.filter(|given| given.is_absolute() && same(given)) {
            Some(given) => given,
            None => exe,
        },
    )
}

/// The bytes `metadata` may take in a reply as a bot holds it, without
/// reading it: none, or at most the limit's.
fn metadata_json(metadata: &Option<serde_json::Map<String, Value>>) -> usize {
    match metadata {
        Some(_) => agent_runtime::store::metadata::JSON_BYTES,
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_configure_kept_goes_under_a_later_one_as_one_after_the_other_would() {
        let change = |value: Value| -> Configure { serde_json::from_value(value).unwrap() };
        let older = change(json!({
            "instructions": "old", "model": "openai/a", "effort": "high",
            "approve": ["shell"], "approver": "manual", "approve_expire_ms": 5,
            "settings": {"cache_ttl": "1h", "writable": ["/w"], "speed": "fast"},
            "fallback": "openai/f",
        }));
        let newer = change(json!({
            "model": "openai/b", "approve": [],
            "settings": {"sandbox": "read-only", "speed": null},
            "compaction_model": null,
        }));
        assert!(!newer.live_only());
        assert_eq!(
            serde_json::to_value(newer.over(older)).unwrap(),
            json!({
                // A model takes its effort, absent here, and a gate its
                // approver and expiry; the sandbox the rest of it.
                "instructions": "old", "model": "openai/b", "approve": [],
                "settings": {"cache_ttl": "1h", "sandbox": "read-only", "speed": null},
                "fallback": "openai/f", "compaction_model": null,
            })
        );
        assert!(change(json!({"settings": {"rules": {}}})).live_only());
        assert!(change(json!({"settings": {"readable": ["/s/a"]}})).live_only());
        assert!(!change(json!({"settings": {"rules": {}, "speed": null}})).live_only());
    }

    /// A panic in a turn fails that turn with its words; the daemon goes on.
    #[tokio::test]
    async fn a_panicking_turn_fails_alone() {
        let crashed = |exit: turn::Exit| match exit {
            turn::Exit::Finished(Some(error)) => (error.code, error.detail),
            _ => panic!("the turn did not finish"),
        };
        let said = contained(async {
            if true {
                panic!("no entry found for key");
            }
            turn::Exit::Parked
        })
        .await;
        assert_eq!(
            crashed(said),
            (
                "turn_panicked".into(),
                Some("no entry found for key".into())
            )
        );
        let formatted = contained(async {
            if true {
                panic!("index {} out of range", 3);
            }
            turn::Exit::Parked
        })
        .await;
        assert_eq!(
            crashed(formatted).1.as_deref(),
            Some("index 3 out of range")
        );
        assert!(matches!(
            contained(async { turn::Exit::Parked }).await,
            turn::Exit::Parked
        ));
    }

    #[test]
    fn provider_listings_always_fit_one_reply() {
        let model = json!({"id": "m".repeat(100)});
        let limit = 256 * 1024;
        let text = |n| -> Arc<str> { json!(vec![model.clone(); n]).to_string().into() };
        let speeds = json!({"m": ["fast"]});
        let mut listed = vec![("a-near".to_owned(), Ok(text(1700)), speeds.clone())];
        for i in 0..300 {
            listed.push((format!("b-{i:03}"), Ok(text(20)), speeds.clone()));
        }
        let answer = fit_listings(listed.into_iter(), limit).unwrap();
        assert!(json!({"providers": answer}).to_string().len() <= limit - 4096);
        assert!(answer["a-near"]["models"].is_array());
        // A listing's speeds go with it, sized with it, or not at all.
        assert_eq!(answer["a-near"]["speeds"], speeds);
        assert!(answer["b-299"].get("speeds").is_none());
        assert_eq!(answer["b-299"]["error"], "provider_models_limit");
        assert_eq!(answer.len(), 301);
        let many = (0..2000).map(|i| (format!("p-{i}"), Ok(Arc::from("[]")), Value::Null));
        assert_eq!(
            fit_listings(many, limit).unwrap_err().code,
            "provider_models_limit"
        );
    }

    use super::*;
    use tokio::io::BufReader;

    #[test]
    fn the_first_cancel_cause_wins() {
        let (cancel, cancelled) = watch::channel(None);
        let active = Active {
            turn: 1,
            task: 1,
            cancel,
            steers: Arc::default(),
            compact: Arc::default(),
            lift: Arc::default(),
            slot: Slot::alone(),
            given_rules: Default::default(),
            given_readable: Default::default(),
            progress: Default::default(),
        };
        assert!(active.cancel(turn::INTERRUPTED));
        assert!(active.cancel(turn::SHUTDOWN));
        assert_eq!(*cancelled.borrow(), Some(turn::INTERRUPTED));
        drop(cancelled);
        assert!(!active.cancel(turn::SHUTDOWN));
    }

    #[tokio::test]
    async fn retention_replies_backpressure_stdio_but_evict_lagged_sockets() {
        use tokio::io::AsyncBufReadExt;
        for session in [0, 1] {
            let (writer, reader) = tokio::io::duplex(4096);
            let output = Output::writer(writer);
            let closed = output.subscribe_closed();
            output
                .send(json!({"first":"x".repeat(8192)}))
                .await
                .unwrap();
            // Block the writer on its first packet, then fill the queue.
            tokio::task::yield_now().await;
            for filler in [
                json!({"filler":"x".repeat(64 * 1024)}),
                json!({"filler":true}),
            ] {
                while output.try_send(filler.clone()).is_ok() {}
            }
            let response = output.clone();
            let mut task = tokio::spawn(async move {
                retention_reply(
                    session,
                    &response,
                    json!("retention"),
                    Ok(json!({"done":true})),
                )
                .await;
            });
            if session == 0 {
                assert!(
                    tokio::time::timeout(Duration::from_millis(20), &mut task)
                        .await
                        .is_err()
                );
                assert!(!*closed.borrow());
                let mut lines = BufReader::new(reader).lines();
                tokio::time::timeout(Duration::from_secs(1), async {
                    loop {
                        let line = lines.next_line().await.unwrap().unwrap();
                        let value: Value = serde_json::from_str(&line).unwrap();
                        if value["id"] == "retention" {
                            assert_eq!(value["result"]["done"], true);
                            break;
                        }
                    }
                    task.await.unwrap();
                })
                .await
                .unwrap();
                assert!(!*closed.borrow());
            } else {
                tokio::time::timeout(Duration::from_secs(1), task)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(*closed.borrow());
            }
            output.close();
        }
    }

    fn spec(spec: &str) -> (String, &'static str, String, Option<String>) {
        let parsed = ProviderSpec::parse(spec).unwrap();
        (
            parsed.name,
            parsed.family.name(),
            parsed.url,
            parsed.key_env,
        )
    }

    #[test]
    fn bedrock_specs_default_to_runtime_and_mantle_in_the_aws_region_and_sign() {
        let none = |_: &str| None;
        let region = |name: &str| (name == "AWS_REGION").then(|| "us-east-1".to_owned());
        let parse = |spec: &str| ProviderSpec::parse_with(spec, &region, &none).unwrap();
        let claude = parse("bedrock");
        assert_eq!(claude.family, Family::Anthropic);
        assert_eq!(
            claude.url,
            "https://bedrock-runtime.us-east-1.amazonaws.com/anthropic/v1"
        );
        assert!(claude.sigv4 && claude.key_env.is_none());
        let openai = parse("bedrock-openai");
        assert_eq!(openai.family, Family::Responses);
        assert_eq!(
            openai.url,
            "https://bedrock-mantle.us-east-1.api.aws/openai/v1"
        );
        assert!(openai.sigv4);
        let runtime = parse("bedrock-openai-runtime");
        assert_eq!(runtime.family, Family::Responses);
        assert_eq!(
            runtime.url,
            "https://bedrock-runtime.us-east-1.amazonaws.com/openai/v1"
        );
        assert!(runtime.sigv4);
        // AWS_DEFAULT_REGION is the fallback name the AWS CLI also reads.
        let fallback = |name: &str| (name == "AWS_DEFAULT_REGION").then(|| "eu-west-1".to_owned());
        assert_eq!(
            ProviderSpec::parse_with("bedrock", &fallback, &none)
                .unwrap()
                .url,
            "https://bedrock-runtime.eu-west-1.amazonaws.com/anthropic/v1"
        );
        // With no region named anywhere, us-east-1, as Claude Code does.
        assert_eq!(
            ProviderSpec::parse_with("bedrock-openai", &none, &none)
                .unwrap()
                .url,
            "https://bedrock-mantle.us-east-1.api.aws/openai/v1"
        );
        // A Bedrock API key in the environment is used, as the AWS tools use it.
        let keyed_env = |name: &str| match name {
            "AWS_BEARER_TOKEN_BEDROCK" => Some("key".to_owned()),
            "AWS_REGION" => Some("us-west-2".to_owned()),
            _ => None,
        };
        for name in ["bedrock", "bedrock-openai", "bedrock-openai-runtime"] {
            let keyed = ProviderSpec::parse_with(name, &keyed_env, &none).unwrap();
            assert_eq!(keyed.key_env.as_deref(), Some("AWS_BEARER_TOKEN_BEDROCK"));
            assert!(!keyed.sigv4 && keyed.url.contains(".us-west-2."));
        }
        // A region set but malformed refuses the spec rather than calling elsewhere.
        let typo = |name: &str| (name == "AWS_REGION").then(|| "US-EAST-1".to_owned());
        let error = ProviderSpec::parse_with("bedrock", &typo, &none)
            .err()
            .unwrap();
        assert_eq!(error.code, "invalid_provider_spec");
        assert!(error.detail.unwrap().starts_with("bedrock: AWS_REGION is"));
        // A key with no region named is refused: short-term keys work only in
        // their own region.
        let unplaced = |name: &str| (name == "AWS_BEARER_TOKEN_BEDROCK").then(|| "key".to_owned());
        let error = ProviderSpec::parse_with("bedrock", &unplaced, &none)
            .err()
            .unwrap();
        assert_eq!(error.code, "invalid_provider_spec");
        assert!(error.detail.unwrap().contains("needs AWS_REGION"));
        let empty = |name: &str| (name == "AWS_BEARER_TOKEN_BEDROCK").then(String::new);
        assert!(
            ProviderSpec::parse_with("bedrock", &empty, &none)
                .unwrap()
                .sigv4
        );
        // Any Bedrock URL signs, runtime included; a key variable is sent as
        // a Bedrock API key instead.
        let runtime =
            parse("br=anthropic,https://bedrock-runtime.us-west-2.amazonaws.com/anthropic/v1");
        assert!(runtime.sigv4);
        let keyed = parse(
            "mantle=anthropic,https://bedrock-mantle.us-east-1.api.aws/anthropic/v1,AWS_BEARER_TOKEN_BEDROCK",
        );
        assert!(!keyed.sigv4);
        assert_eq!(keyed.key_env.as_deref(), Some("AWS_BEARER_TOKEN_BEDROCK"));
        assert!(!parse("anthropic").sigv4);
        // Bedrock has no WebSocket transport.
        assert!(
            ProviderSpec::parse_with(
                "b=responses-ws,https://bedrock-mantle.us-east-1.api.aws/openai/v1",
                &region,
                &none
            )
            .is_err()
        );
        // Nor any cleartext one, signed or keyed.
        for spec in [
            "b=anthropic,http://bedrock-runtime.us-west-2.amazonaws.com/anthropic/v1",
            "b=responses,http://bedrock-mantle.us-east-1.api.aws/openai/v1,AWS_BEARER_TOKEN_BEDROCK",
        ] {
            let error = ProviderSpec::parse_with(spec, &region, &none)
                .err()
                .unwrap();
            assert_eq!(error.code, "invalid_provider_spec");
        }
    }

    /// `@ACCOUNT` names an instance's credential: an AWS profile on
    /// Bedrock, which signs with it alone even beside a Bedrock API key and
    /// takes its region; a saved login on `chatgpt`; a key variable on
    /// any other. Beside a named key, it only names the instance.
    #[test]
    fn an_account_names_each_instances_credential() {
        let env = |name: &str| (name == "AWS_BEARER_TOKEN_BEDROCK").then(|| "key".to_owned());
        let read = |path: &str| {
            (path == "/h/.aws/config").then(|| "[profile b]\nregion = us-west-2\n".to_owned())
        };
        let home = |name: &str| match name {
            "HOME" => Some("/h".to_owned()),
            name => env(name),
        };
        let parse = |spec: &str| ProviderSpec::parse_with(spec, &home, &read).unwrap();
        let a = parse("bedrock@a");
        assert_eq!(
            (a.name.as_str(), a.account.as_deref()),
            ("bedrock", Some("a"))
        );
        assert!(a.sigv4 && a.key_env.is_none());
        assert_eq!(a.instance(), "bedrock@a");
        assert!(a.url.contains(".us-east-1."));
        assert!(
            parse("bedrock-openai@b")
                .url
                .contains("bedrock-mantle.us-west-2.")
        );
        let signed =
            parse("br@b=anthropic,https://bedrock-runtime.eu-west-1.amazonaws.com/anthropic/v1");
        assert!(signed.sigv4 && signed.url.contains(".eu-west-1."));
        let plan = parse("chatgpt@work");
        assert!(plan.chatgpt_login && plan.key_env.is_none());
        assert_eq!(plan.account.as_deref(), Some("work"));
        let keyed = parse("openai@OPENAI_KEY_2");
        assert_eq!(keyed.key_env.as_deref(), Some("OPENAI_KEY_2"));
        assert_eq!(keyed.url, "https://api.openai.com/v1");
        let local = parse("local@LOCAL_KEY=responses,http://127.0.0.1:9/v1");
        assert_eq!(local.key_env.as_deref(), Some("LOCAL_KEY"));
        assert_eq!(parse("openai").account, None);
        let api_key = parse(
            "bedrock@b=anthropic,https://bedrock-runtime.us-east-1.amazonaws.com/anthropic/v1,KEY_B",
        );
        assert_eq!(api_key.instance(), "bedrock@b");
        assert!(!api_key.sigv4 && api_key.key_env.as_deref() == Some("KEY_B"));
        let labeled = parse("openai@b=responses,https://api.openai.com/v1,OPENAI_API_KEY");
        assert_eq!(labeled.key_env.as_deref(), Some("OPENAI_API_KEY"));
        for spec in ["openai@", "openai@a b", "openai@a/b"] {
            let error = ProviderSpec::parse_with(spec, &home, &read).err().unwrap();
            assert_eq!(error.code, "invalid_provider_spec", "{spec}");
        }
    }

    #[test]
    fn provider_specs_default_known_endpoints_and_keys() {
        assert_eq!(
            spec("anthropic"),
            (
                "anthropic".into(),
                "anthropic",
                "https://api.anthropic.com/v1".into(),
                Some("ANTHROPIC_API_KEY".into())
            )
        );
        assert_eq!(
            spec("openai=responses,http://127.0.0.1:9/v1"),
            (
                "openai".into(),
                "responses",
                "http://127.0.0.1:9/v1".into(),
                None
            )
        );
        assert_eq!(
            spec("gw=responses,https://gw.example.test/v1,GW_KEY"),
            (
                "gw".into(),
                "responses",
                "https://gw.example.test/v1".into(),
                Some("GW_KEY".into())
            )
        );
        assert!(ProviderSpec::parse("custom").is_err());
        assert!(ProviderSpec::parse("openai=chat").is_err());
    }

    #[test]
    fn chatgpt_uses_the_plan_login_unless_given_a_key() {
        let login = ProviderSpec::parse("chatgpt").unwrap();
        assert_eq!(login.url, "https://api.openai.com/v1");
        assert!(login.chatgpt_login && login.key_env.is_none());
        // Another endpoint never receives the login, even a local one.
        let local = ProviderSpec::parse("chatgpt=responses,http://127.0.0.1:9/v1");
        let local = local.unwrap();
        assert!(!local.chatgpt_login && local.key_env.is_none());
        let keyed = ProviderSpec::parse("chatgpt=responses,https://gw.example.test/v1,GW_KEY");
        assert!(!keyed.unwrap().chatgpt_login);
        assert!(!ProviderSpec::parse("openai").unwrap().chatgpt_login);
    }

    #[tokio::test]
    async fn a_turn_that_committed_its_end_holds_neither_its_bot_nor_a_slot_until_reaped() {
        let dir =
            std::env::temp_dir().join(format!("agent-ending-busy-test-{}", std::process::id()));
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let turn = store
            .op("create", |db| {
                db.create(
                    "Bob",
                    Some("/synthetic"),
                    Binding {
                        provider: "openai",
                        family: Family::Responses,
                        model: "synthetic-model",
                        instructions: "test",
                        effort: None,
                        budget_tokens: None,
                        budget_counts: Default::default(),
                        tools: &[],
                        created_by: None,
                        created_by_id: None,
                        compaction_instructions: None,
                        compaction_model: None,
                        fallback: None,
                        gate: None,
                        settings: Default::default(),
                        declared: None,
                        sets: None,
                        select: None,
                        request_id: None,
                        starts_line: false,
                        profile: None,
                        metadata: None,
                    },
                )?;
                let turn = db
                    .begin(
                        "Bob",
                        "first",
                        "work",
                        true,
                        &TurnOptions::default(),
                        |_, _| Ok(()),
                    )?
                    .turn;
                Ok(turn)
            })
            .await
            .unwrap();
        let mut service = Service {
            store: store.clone(),
            stepping: HashMap::new(),
            called: Default::default(),
            writing: Writing::default(),
            claims: writes::Ordered::default(),
            lent: HashMap::new(),
            step_checks: JoinSet::new(),
            steps: Default::default(),
            companions: companions::Companions::new(
                std::path::Path::new("/nonexistent"),
                Vec::new(),
                false,
            ),
            identity: 0,
            transport: Transport::new(64, 1).unwrap(),
            providers: Arc::new(HashMap::new()),
            fallbacks: Default::default(),
            reload: None,
            registry: Registry::new("wait").unwrap(),
            hub: Hub::default(),
            handles: Handles::new(mpsc::unbounded_channel().0),
            limits: Limits {
                pending: 0,
                pending_bytes: 0,
                input_bytes: 0,
                readers: 1,
                load: 0.0,
                processes: 16,
                lasting: 16,
                active: 1024,
                connecting: 64,
                connections: 11,
            },
            sessions: 0,
            background_failures: mpsc::unbounded_channel().0,
            limit_active: 1,
            active: Actives::default().with("Bob".into(), |slot| Active {
                turn,
                task: 1,
                cancel: watch::channel(None).0,
                steers: Arc::default(),
                compact: Arc::default(),
                lift: Arc::default(),
                slot,
                given_rules: Default::default(),
                given_readable: Default::default(),
                progress: Default::default(),
            }),
            next_task: 1,
            jobs: JoinSet::new(),
            aheads: Default::default(),
            tails: Default::default(),
            replays: JoinSet::new(),
            retention: JoinSet::new(),
            switching: Switching::default(),
            lane: lane::Lane::new(2, deliver),
            ready_hint: false,
            tokens: Arc::default(),
            commands: Commands::default(),
            turn_timings: Arc::default(),
            loop_stall: Arc::default(),
            ready_lag: Default::default(),
            chores: Commands::default(),
            wakes: Wakes::default(),
            steer_wakes: HashMap::new(),
            pool_woken: Default::default(),
            draining: Arc::default(),
            paused: None,
            notices: Vec::new(),
            admissions: std::collections::VecDeque::new(),
            unpublished: std::collections::VecDeque::new(),
            expiry: None,
            lapses: None,
            holds: None,
            sign_ins: Default::default(),
            retried: 0,
            reserved: 0,
            storage_backoff: Duration::ZERO,
            ready_retry_at: None,
            kept: std::collections::HashSet::new(),
        };
        let output = Output::writer(tokio::io::sink());
        let delete = || Command::Delete {
            bot: "Bob".into(),
            bot_id: None,
        };
        // Running: refused at once, without asking the store, and its slot
        // the one there is.
        assert!(!service.has_capacity());
        let busy = service
            .dispatch(delete(), 0, &output, Value::Null, Bound::default())
            .await
            .unwrap_err();
        assert_eq!(busy.code, "bot_busy");
        // The task is submitting its end: the store decides, and the turn is
        // still running there. It holds no slot: another bot's turn may
        // start as a client that saw its end would start one.
        service.active["Bob"].slot.release();
        assert!(service.has_capacity());
        assert_eq!(
            service
                .dispatch(delete(), 0, &output, Value::Null, Bound::default())
                .await
                .unwrap_err()
                .code,
            "deferred"
        );
        let refused = service.retention.join_next().await;
        assert!(refused.is_some());
        assert!(store.op("inspect", |db| db.inspect("Bob")).await.is_ok());
        // Its end committed, which published `turn_finished`; the task is not
        // reaped, and a client that saw the event may delete the bot.
        store
            .op("finish", move |db| db.finish(turn, None))
            .await
            .unwrap();
        assert_eq!(
            service
                .dispatch(delete(), 0, &output, Value::Null, Bound::default())
                .await
                .unwrap_err()
                .code,
            "deferred"
        );
        service.retention.join_next().await;
        assert_eq!(
            store
                .op("inspect", |db| db.inspect("Bob"))
                .await
                .unwrap_err()
                .code,
            "bot_not_found"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn an_interrupt_supersedes_a_pause_and_nothing_relabels_an_interrupt() {
        let active = |cancel| Active {
            turn: 1,
            task: 1,
            cancel,
            steers: Arc::default(),
            compact: Arc::default(),
            lift: Arc::default(),
            slot: Slot::alone(),
            given_rules: Default::default(),
            given_readable: Default::default(),
            progress: Default::default(),
        };
        // A pause only parks the turn: an interrupt after it ends it.
        let (cancel, cause) = watch::channel(None);
        let pulled = active(cancel);
        assert!(pulled.cancel(turn::PAUSED));
        assert!(pulled.cancel(turn::INTERRUPTED));
        assert_eq!(*cause.borrow(), Some(turn::INTERRUPTED));
        // Nothing relabels an interrupt, and shutdown leaves a pause's park.
        assert!(pulled.cancel(turn::PAUSED));
        assert_eq!(*cause.borrow(), Some(turn::INTERRUPTED));
        let (cancel, cause) = watch::channel(None);
        let parked = active(cancel);
        parked.cancel(turn::PAUSED);
        parked.cancel(turn::SHUTDOWN);
        assert_eq!(*cause.borrow(), Some(turn::PAUSED));
    }
    #[tokio::test]
    async fn interrupt_reconciles_a_parked_task_before_it_is_reaped() {
        let dir = std::env::temp_dir().join(format!(
            "agent-parked-interrupt-test-{}",
            std::process::id()
        ));
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let turn = store
            .op("create", |db| {
                db.create(
                    "Bob",
                    Some("/synthetic"),
                    Binding {
                        provider: "openai",
                        family: Family::Responses,
                        model: "synthetic-model",
                        instructions: "test",
                        effort: None,
                        budget_tokens: None,
                        budget_counts: Default::default(),
                        tools: &[],
                        created_by: None,
                        created_by_id: None,
                        compaction_instructions: None,
                        compaction_model: None,
                        fallback: None,
                        gate: None,
                        settings: Default::default(),
                        declared: None,
                        sets: None,
                        select: None,
                        request_id: None,
                        starts_line: false,
                        profile: None,
                        metadata: None,
                    },
                )?;
                let turn = db
                    .begin(
                        "Bob",
                        "first",
                        "work",
                        true,
                        &TurnOptions::default(),
                        |_, _| Ok(()),
                    )?
                    .turn;
                let call = agent_runtime::provider::ToolCall {
                    custom: false,
                    name: "wait".into(),
                    call_id: "wait-1".into(),
                    arguments: r#"{"handles":["proc:1"]}"#.into(),
                    links: Default::default(),
                };
                let item = serde_json::to_vec(&json!({"type":"function_call","name":call.name,
                "call_id":call.call_id,"arguments":call.arguments}))?
                .into();
                db.append(turn, vec![item], std::slice::from_ref(&call), None)?;
                db.tool_start(turn, &call, false, false)?;
                db.suspend(
                    turn,
                    &call.call_id,
                    &["proc:1".into()],
                    None,
                    false,
                    &[],
                    None,
                    None,
                    None,
                )?;
                Ok(turn)
            })
            .await
            .unwrap();
        let (cancel, cancelled) = watch::channel(None);
        let mut service = Service {
            store: store.clone(),
            stepping: HashMap::new(),
            called: Default::default(),
            writing: Writing::default(),
            claims: writes::Ordered::default(),
            lent: HashMap::new(),
            step_checks: JoinSet::new(),
            steps: Default::default(),
            companions: companions::Companions::new(
                std::path::Path::new("/nonexistent"),
                Vec::new(),
                false,
            ),
            identity: 0,
            transport: Transport::new(64, 1).unwrap(),
            providers: Arc::new(HashMap::new()),
            fallbacks: Default::default(),
            reload: None,
            registry: Registry::new("wait").unwrap(),
            hub: Hub::default(),
            handles: Handles::new(mpsc::unbounded_channel().0),
            limits: Limits {
                pending: 0,
                pending_bytes: 0,
                input_bytes: 0,
                readers: 1,
                load: 0.0,
                processes: 16,
                lasting: 16,
                active: 1024,
                connecting: 64,
                connections: 11,
            },
            sessions: 0,
            background_failures: mpsc::unbounded_channel().0,
            limit_active: 1,
            active: Actives::default().with("Bob".into(), |slot| Active {
                turn,
                task: 1,
                cancel,
                steers: Arc::default(),
                compact: Arc::default(),
                lift: Arc::default(),
                slot,
                given_rules: Default::default(),
                given_readable: Default::default(),
                progress: Default::default(),
            }),
            next_task: 1,
            jobs: JoinSet::new(),
            aheads: Default::default(),
            tails: Default::default(),
            replays: JoinSet::new(),
            retention: JoinSet::new(),
            switching: Switching::default(),
            lane: lane::Lane::new(2, deliver),
            ready_hint: false,
            tokens: Arc::default(),
            commands: Commands::default(),
            turn_timings: Arc::default(),
            loop_stall: Arc::default(),
            ready_lag: Default::default(),
            chores: Commands::default(),
            wakes: Wakes::default(),
            steer_wakes: HashMap::new(),
            pool_woken: Default::default(),
            draining: Arc::default(),
            paused: None,
            notices: Vec::new(),
            admissions: std::collections::VecDeque::new(),
            unpublished: std::collections::VecDeque::new(),
            expiry: None,
            lapses: None,
            holds: None,
            sign_ins: Default::default(),
            retried: 0,
            reserved: 0,
            storage_backoff: Duration::ZERO,
            ready_retry_at: None,
            kept: std::collections::HashSet::new(),
        };
        service.jobs.spawn(async move {
            drop(cancelled);
            ("Bob".into(), turn, 1, Ok(Reaped::Parked { steer: None }))
        });
        service.active["Bob"].cancel.closed().await;
        let output = Output::writer(tokio::io::sink());
        let stale = service
            .dispatch(
                Command::Interrupt {
                    bot: "Bob".into(),
                    turn: Some(turn + 1),
                },
                0,
                &output,
                Value::Null,
                Bound::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(stale.code, "turn_not_found");
        // A change while it waits parked is kept for its end.
        let kept = service
            .configure(
                "Bob".into(),
                None,
                Configure {
                    instructions: Some("new".into()),
                    ..Configure::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(kept["configure_pending"], json!({"instructions": "new"}));
        let reply = service
            .dispatch(
                Command::Interrupt {
                    bot: "Bob".into(),
                    turn: Some(turn),
                },
                0,
                &output,
                Value::Null,
                Bound::default(),
            )
            .await
            .unwrap();
        // The parked turn ended in place; the reply shows it ended.
        assert_eq!(
            (&reply["interrupt_requested"], &reply["status"]),
            (&json!(true), &json!("interrupted"))
        );
        assert!(service.has_capacity());
        assert_eq!(service.jobs.join_next().await.unwrap().unwrap().1, turn);
        let next = store
            .op("inspect", move |db| {
                let state = db.inspect("Bob")?;
                assert_eq!(state.status, "interrupted");
                assert_eq!(state.running_turn, None);
                // Its end, here and with no task to finish, took the change.
                assert_eq!(
                    (state.instructions.as_str(), &state.configure_pending),
                    ("new", &None)
                );
                let events = db.events("Bob", 0, 256)?;
                let events = events["events"].as_array().unwrap();
                assert_eq!(
                    events
                        .iter()
                        .filter(|e| e["event"] == "turn_finished")
                        .count(),
                    1
                );
                let completed = events
                    .iter()
                    .find(|e| e["event"] == "tool_completed")
                    .unwrap();
                assert_eq!(completed["data"]["cancelled"], true);
                let next = db
                    .begin(
                        "Bob",
                        "second",
                        "continue",
                        true,
                        &TurnOptions::default(),
                        |_, _| Ok(()),
                    )?
                    .turn;
                db.begin(
                    "Bob",
                    "third",
                    "queued",
                    true,
                    &TurnOptions {
                        delivery: Delivery::Queue,
                        ..TurnOptions::default()
                    },
                    |_, _| Ok(()),
                )?;
                Ok(next)
            })
            .await
            .unwrap();
        // A finished task can likewise be reaped after interrupt released
        // its active slot. Its successor must still wake the dispatcher.
        service.ready_hint = false;
        let next_ready = store
            .op("finish", move |db| {
                turn::Finished::record(db, "Bob", next, None, false)
            })
            .await
            .unwrap();
        assert!(next_ready, "the end promoted the queued message");
        service
            .complete("Bob".into(), next, 2, Ok(Reaped::Finished { next_ready }))
            .await
            .unwrap();
        assert!(service.ready_hint);
        assert!(
            store
                .op("next_ready", |db| db.next_ready())
                .await
                .unwrap()
                .is_some()
        );
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_provider_an_unfinished_turn_names_is_in_use() {
        let dir = std::env::temp_dir().join(format!("agent-in-use-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let binding = || Binding {
            provider: "openai",
            family: Family::Responses,
            model: "synthetic-model",
            instructions: "test",
            effort: None,
            budget_tokens: None,
            budget_counts: Default::default(),
            tools: &[],
            created_by: None,
            created_by_id: None,
            compaction_instructions: None,
            compaction_model: None,
            fallback: None,
            gate: None,
            settings: Default::default(),
            declared: None,
            sets: None,
            select: None,
            request_id: None,
            starts_line: false,
            profile: None,
            metadata: None,
        };
        let in_use = |providers: &[&str]| {
            let providers: Vec<String> = providers.iter().map(|p| (*p).to_owned()).collect();
            let store = store.clone();
            async move {
                store
                    .op("bots_on_providers", move |db| {
                        db.bots_on_providers(&providers)
                    })
                    .await
                    .unwrap()
            }
        };
        store
            .op("create", move |db| {
                db.create("Bob", Some("/synthetic"), binding())?;
                db.create("Cy", Some("/synthetic"), binding())?;
                Ok(())
            })
            .await
            .unwrap();
        assert!(in_use(&["other"]).await.is_empty());
        assert_eq!(in_use(&["openai"]).await, ["Bob", "Cy"]);
        // Bob's next turn asks for a model of another provider.
        store
            .op("begin", |db| {
                let options = TurnOptions {
                    model: Some("other/synthetic-model".into()),
                    ..Default::default()
                };
                db.begin("Bob", "r1", "work", true, &options, |_, _| Ok(()))?;
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(in_use(&["other"]).await, ["Bob"]);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn saturated_dispatch_reconciles_duplicates_but_rejects_new_work() {
        let dir = std::env::temp_dir().join(format!("agent-admission-test-{}", std::process::id()));
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let binding = || Binding {
            provider: "openai",
            family: Family::Responses,
            model: "synthetic-model",
            instructions: "test",
            effort: None,
            budget_tokens: None,
            budget_counts: Default::default(),
            tools: &[],
            created_by: None,
            created_by_id: None,
            compaction_instructions: None,
            compaction_model: None,
            fallback: None,
            gate: None,
            settings: Default::default(),
            declared: None,
            sets: None,
            select: None,
            request_id: None,
            starts_line: false,
            profile: None,
            metadata: None,
        };
        let turn = store
            .op("create", move |db| {
                db.create("Bob", Some("/synthetic"), binding())?;
                db.create("Other", Some("/synthetic"), binding())?;
                Ok(db
                    .begin(
                        "Bob",
                        "same",
                        "work",
                        true,
                        &TurnOptions::default(),
                        |_, _| Ok(()),
                    )?
                    .turn)
            })
            .await
            .unwrap();
        let registry = Registry::new("echo").unwrap();
        let transport = Transport::new(64, 1).unwrap();
        let provider = Provider::new(
            transport.clone(),
            Family::Responses,
            "http://127.0.0.1:1/v1",
            None,
        )
        .unwrap();
        let (output, writer) = Output::stdout();
        let mut service = Service {
            identity: 0,
            store: store.clone(),
            stepping: HashMap::new(),
            called: Default::default(),
            writing: Writing::default(),
            claims: writes::Ordered::default(),
            lent: HashMap::new(),
            step_checks: JoinSet::new(),
            steps: Default::default(),
            companions: companions::Companions::new(
                std::path::Path::new("/nonexistent"),
                Vec::new(),
                false,
            ),
            transport,
            providers: Arc::new(HashMap::from([("openai".to_owned(), provider)])),
            fallbacks: Default::default(),
            reload: None,
            registry,
            hub: Hub::default(),
            handles: Handles::new(mpsc::unbounded_channel().0),
            limits: Limits {
                pending: 0,
                pending_bytes: 0,
                input_bytes: 0,
                readers: 1,
                load: 0.0,
                processes: 16,
                lasting: 16,
                active: 1024,
                connecting: 64,
                connections: 11,
            },
            sessions: 0,
            background_failures: mpsc::unbounded_channel().0,
            limit_active: 1024,
            active: (0..1024).fold(Actives::default(), |active, index| {
                active.with(index.to_string(), |slot| Active {
                    turn,
                    task: 0,
                    cancel: watch::channel(None).0,
                    steers: Arc::default(),
                    compact: Arc::default(),
                    lift: Arc::default(),
                    slot,
                    given_rules: Default::default(),
                    given_readable: Default::default(),
                    progress: Default::default(),
                })
            }),
            next_task: 0,
            jobs: JoinSet::new(),
            aheads: Default::default(),
            tails: Default::default(),
            replays: JoinSet::new(),
            retention: JoinSet::new(),
            switching: Switching::default(),
            lane: lane::Lane::new(2, deliver),
            ready_hint: false,
            tokens: Arc::default(),
            commands: Commands::default(),
            turn_timings: Arc::default(),
            loop_stall: Arc::default(),
            ready_lag: Default::default(),
            chores: Commands::default(),
            wakes: Wakes::default(),
            steer_wakes: HashMap::new(),
            pool_woken: Default::default(),
            draining: Arc::default(),
            paused: None,
            notices: Vec::new(),
            admissions: std::collections::VecDeque::new(),
            unpublished: std::collections::VecDeque::new(),
            expiry: None,
            lapses: None,
            holds: None,
            sign_ins: Default::default(),
            retried: 0,
            reserved: 0,
            storage_backoff: Duration::ZERO,
            ready_retry_at: None,
            kept: std::collections::HashSet::new(),
        };
        let duplicate = request(&mut service, submit("Bob", "same"), &output)
            .await
            .unwrap();
        assert_eq!(duplicate["turn"], turn);
        assert_eq!(duplicate["duplicate"], true);
        let error = request(&mut service, submit("Other", "new"), &output)
            .await
            .unwrap_err();
        assert_eq!(error.code, "active_agent_limit");
        assert!(service.jobs.is_empty());
        assert!(
            store
                .op("inspect", |db| Ok(db.inspect("Other")?.head.is_none()))
                .await
                .unwrap()
        );
        drop(output);
        drop(service);
        writer.join().unwrap().unwrap();
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }
    #[tokio::test]
    async fn finished_turns_commit_without_service_reaping() {
        let dir =
            std::env::temp_dir().join(format!("agent-concurrent-finish-{}", std::process::id()));
        let (store, mut publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let names: Vec<String> = (0..8).map(|n| format!("bot{n}")).collect();
        let turns = running(&store, &names).await;
        let mut service = bare_service(&store);
        // Missing providers make the real turn tasks finish without network I/O.
        // Their durable completion must not depend on the service reaping them.
        for (bot, turn) in &turns {
            service.spawn(bot.clone(), *turn, None, false, None);
        }
        let mut results = Vec::new();
        while let Some(result) = service.jobs.join_next().await {
            results.push(result.unwrap());
        }
        let check = turns.clone();
        store
            .call(move |db| {
                for (bot, turn) in check {
                    assert_eq!(db.turn_status(&bot, turn)?, "failed");
                    assert!(db.inspect(&bot)?.running_turn.is_none());
                }
                Ok(())
            })
            .await
            .unwrap();
        for (bot, turn, task, exit) in results {
            service.complete(bot, turn, task, exit).await.unwrap();
        }
        assert!(service.active.is_empty());
        let mut terminal = 0;
        while let Ok(publication) = publications.try_recv() {
            if let Publication::Event(entry) = publication {
                terminal += usize::from(entry["event"] == "turn_finished");
            }
        }
        assert_eq!(terminal, turns.len(), "one terminal event per turn");
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn submit(bot: &str, request_id: &str) -> Command {
        Command::Submit {
            bot: bot.into(),
            bot_id: None,
            request_id: request_id.into(),
            prompt: "work".into(),
            workspace: None,
            model: None,
            effort: None,
            speed: None,
            delivery: Some("reject".into()),
            expected_turn: None,
            from: None,
            origin: None,
            person: None,
            spoken: false,
            transcript: None,
            as_person: false,
            quotes: None,
            budget_tokens: None,
            budget_counts: Default::default(),
            images: None,
            relates_to: None,
            wait_ms: None,
            output_schema: None,
            replaces: None,
            metadata: None,
        }
    }
    /// Take requests the way the run loop does: an admission with room joins
    /// the queue, anything else first waits for those queued. Returns every
    /// answer, in the order the loop would send them, with each request's
    /// index as its id.
    async fn requests(
        service: &mut Service,
        commands: Vec<Command>,
        output: &Output,
    ) -> Vec<(Value, Result<Value>)> {
        let mut answers = Vec::new();
        for (index, command) in commands.into_iter().enumerate() {
            let bound = service.admission_sends(&command, &json!(index), 0);
            while service.must_settle(Some(&command), 0, output, bound) {
                let (_, _, id, result) = service.settle().await;
                answers.push((id, result));
            }
            let admission = matches!(command, Command::Create { .. } | Command::Submit { .. });
            let result = service
                .dispatch(command, 0, output, json!(index), bound)
                .await;
            if result.as_ref().is_err_and(|e| e.code == "deferred") {
                continue;
            }
            if admission && !service.admissions.is_empty() {
                service.admissions.push_back(Admission {
                    session: 0,
                    output: output.clone(),
                    id: json!(index),
                    bound,
                    pending: Pending::Settled(result),
                });
                continue;
            }
            answers.push((json!(index), result));
        }
        while !service.admissions.is_empty() {
            let (_, _, id, result) = service.settle().await;
            answers.push((id, result));
        }
        answers
    }
    async fn request(service: &mut Service, command: Command, output: &Output) -> Result<Value> {
        requests(service, vec![command], output)
            .await
            .pop()
            .unwrap()
            .1
    }
    /// Bots with one running turn each, bound to a provider the test service
    /// does not have, so their tasks finish at once without network I/O.
    pub(super) async fn running(store: &Store, names: &[String]) -> Vec<(String, i64)> {
        let names = names.to_vec();
        store
            .call(move |db| {
                names
                    .iter()
                    .map(|bot| {
                        db.create(
                            bot,
                            Some("/synthetic"),
                            Binding {
                                provider: "openai",
                                family: Family::Responses,
                                model: "synthetic",
                                instructions: "",
                                effort: None,
                                budget_tokens: None,
                                budget_counts: Default::default(),
                                tools: &[],
                                created_by: None,
                                created_by_id: None,
                                compaction_instructions: None,
                                compaction_model: None,
                                fallback: None,
                                gate: None,
                                settings: Default::default(),
                                declared: None,
                                sets: None,
                                select: None,
                                request_id: None,
                                starts_line: false,
                                profile: None,
                                metadata: None,
                            },
                        )?;
                        let turn = db
                            .begin(
                                bot,
                                "first",
                                "work",
                                true,
                                &TurnOptions::default(),
                                |_, _| Ok(()),
                            )?
                            .turn;
                        Ok((bot.clone(), turn))
                    })
                    .collect::<Result<Vec<_>>>()
            })
            .await
            .unwrap()
    }
    pub(super) fn bare_service(store: &Store) -> Service {
        Service {
            identity: 0,
            store: store.clone(),
            stepping: HashMap::new(),
            called: Default::default(),
            writing: Writing::default(),
            claims: writes::Ordered::default(),
            lent: HashMap::new(),
            step_checks: JoinSet::new(),
            steps: Default::default(),
            companions: companions::Companions::new(
                std::path::Path::new("/nonexistent"),
                Vec::new(),
                false,
            ),
            transport: Transport::new(64, 1).unwrap(),
            providers: Arc::new(HashMap::new()),
            fallbacks: Default::default(),
            reload: None,
            registry: Registry::new("echo").unwrap(),
            hub: Hub::default(),
            handles: Handles::new(mpsc::unbounded_channel().0),
            limits: Limits {
                pending: 0,
                pending_bytes: 0,
                input_bytes: 0,
                readers: 1,
                load: 0.0,
                processes: 16,
                lasting: 16,
                active: 1024,
                connecting: 64,
                connections: 11,
            },
            sessions: 0,
            background_failures: mpsc::unbounded_channel().0,
            limit_active: 1024,
            active: Actives::default(),
            next_task: 0,
            jobs: JoinSet::new(),
            aheads: Default::default(),
            tails: Default::default(),
            replays: JoinSet::new(),
            retention: JoinSet::new(),
            switching: Switching::default(),
            lane: lane::Lane::new(2, deliver),
            ready_hint: false,
            tokens: Arc::default(),
            commands: Commands::default(),
            turn_timings: Arc::default(),
            loop_stall: Arc::default(),
            ready_lag: Default::default(),
            chores: Commands::default(),
            wakes: Wakes::default(),
            steer_wakes: HashMap::new(),
            pool_woken: Default::default(),
            draining: Arc::default(),
            paused: None,
            notices: Vec::new(),
            admissions: std::collections::VecDeque::new(),
            unpublished: std::collections::VecDeque::new(),
            expiry: None,
            lapses: None,
            holds: None,
            sign_ins: Default::default(),
            retried: 0,
            reserved: 0,
            storage_backoff: Duration::ZERO,
            ready_retry_at: None,
            kept: std::collections::HashSet::new(),
        }
    }
    /// Refuse Bob's completion the way a full disk refuses a commit: the
    /// finish job fails and leaves nothing durable. Another connection
    /// installs it, as an operator's disk would, between the worker's groups.
    fn refuse_bobs_finish(path: &Path, refuse: bool) {
        rusqlite::Connection::open(path)
            .unwrap()
            .execute_batch(if refuse {
                "CREATE TRIGGER refuse_finish BEFORE UPDATE OF status ON turns
                 WHEN NEW.bot='Bob' AND NEW.status!='running'
                 BEGIN SELECT RAISE(ABORT,'refused'); END;"
            } else {
                "DROP TRIGGER refuse_finish;"
            })
            .unwrap();
    }
    async fn finish_errors(store: &Store, at_least: u64) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while store.stats()["operations"]["finish"]["storage_errors"]
            .as_u64()
            .unwrap_or(0)
            < at_least
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "finish never failed"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn a_kept_configure_the_store_refuses_holds_the_next_turn_until_taken() {
        let dir = std::env::temp_dir().join(format!("agent-kept-refused-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("state.sqlite");
        let (store, _publications) = Store::open(&path).await.unwrap();
        let first = running(&store, &["Bob".into()]).await[0].1;
        let mut service = bare_service(&store);
        let kept = service
            .configure(
                "Bob".into(),
                None,
                Configure {
                    instructions: Some("new".into()),
                    ..Configure::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(kept["configure_pending"], json!({"instructions": "new"}));
        // Its turn ends, and the next is in line, while the store refuses
        // to take what was kept.
        let next = store
            .op("finish", move |db| {
                turn::Finished::record(db, "Bob", first, None, false)?;
                Ok(db
                    .begin(
                        "Bob",
                        "second",
                        "more",
                        false,
                        &TurnOptions {
                            delivery: agent_runtime::store::Delivery::Queue,
                            ..TurnOptions::default()
                        },
                        |_, _| Ok(()),
                    )?
                    .turn)
            })
            .await
            .unwrap();
        let status = |store: Store| async move {
            store
                .op("status", move |db| {
                    let bob = db.inspect("Bob")?;
                    Ok((
                        db.turn_status("Bob", next)?,
                        bob.instructions,
                        bob.configure_pending,
                    ))
                })
                .await
        };
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER refuse_take BEFORE UPDATE OF configure_pending ON bots
                 BEGIN SELECT RAISE(ABORT,'refused'); END;",
            )
            .unwrap();
        let refused = service.start_ready().await.unwrap_err();
        assert_eq!(refused.code, "storage_error");
        // The next turn did not start on the old instructions: it waits.
        let (waits, instructions, pending) = status(store.clone()).await.unwrap();
        assert_eq!(waits, "ready");
        assert_eq!((instructions.as_str(), pending.is_some()), ("", true));
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch("DROP TRIGGER refuse_take;")
            .unwrap();
        let _ = service.start_ready().await;
        let (_, instructions, pending) = status(store.clone()).await.unwrap();
        assert_eq!((instructions.as_str(), pending), ("new", None));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_start_admitted_before_a_kept_configure_is_taken_waits_for_it() {
        let dir = std::env::temp_dir().join(format!("agent-kept-raced-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let first = running(&store, &["Bob".into()]).await[0].1;
        let mut service = admitting(&store, 4);
        let change = Configure {
            instructions: Some("new".into()),
            ..Configure::default()
        };
        service.configure("Bob".into(), None, change).await.unwrap();
        // The submission's look found the turn running; its end commits
        // before the submission's own commit, which has room to start it.
        let (next, admitted, instructions) = store
            .op("finish", move |db| {
                turn::Finished::record(db, "Bob", first, None, false)?;
                let started = db.begin(
                    "Bob",
                    "second",
                    "more",
                    true,
                    &TurnOptions::default(),
                    |_, _| Ok(()),
                )?;
                Ok((
                    started.turn,
                    started.status,
                    db.inspect("Bob")?.instructions,
                ))
            })
            .await
            .unwrap();
        // It does not start on the old instructions: it waits for the
        // start that takes the change first.
        assert_eq!((admitted, instructions.as_str()), ("ready", ""));
        service.start_ready().await.unwrap();
        let (status, bob) = store
            .op("status", move |db| {
                Ok((db.turn_status("Bob", next)?, db.inspect("Bob")?))
            })
            .await
            .unwrap();
        assert_eq!(
            (
                status.as_str(),
                bob.instructions.as_str(),
                bob.configure_pending
            ),
            ("running", "new", None)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_change_kept_while_its_turn_runs_is_not_checked_until_it_ends() {
        let dir = std::env::temp_dir().join(format!("agent-kept-unchecked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        running(&store, &["Bob".into()]).await;
        let mut service = admitting(&store, 4);
        let change = Configure {
            model: Some("openai/other".into()),
            instructions: Some("new".into()),
            ..Configure::default()
        };
        service.configure("Bob".into(), None, change).await.unwrap();
        // What it was checked against goes while the turn runs (its
        // provider, here), and a message comes meanwhile: the change stays
        // kept for the turn's end, which checks it again.
        service.providers = Arc::new(HashMap::new());
        service.take_configure("Bob").await.unwrap();
        let bob = store.op("inspect", |db| db.inspect("Bob")).await.unwrap();
        assert_eq!(
            bob.configure_pending,
            Some(json!({"model": "openai/other", "instructions": "new"}))
        );
        assert!(service.kept.contains("Bob"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_turn_admitted_before_the_last_end_is_reaped_starts_on_what_was_kept() {
        let dir = std::env::temp_dir().join(format!("agent-kept-admitted-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let first = running(&store, &["Bob".into()]).await[0].1;
        let mut service = admitting(&store, 4);
        let change = Configure {
            instructions: Some("new".into()),
            ..Configure::default()
        };
        service.configure("Bob".into(), None, change).await.unwrap();
        // Its end commits; the loop has not reaped its task yet when the
        // next message comes, with room to start it at once.
        store
            .op("finish", move |db| {
                turn::Finished::record(db, "Bob", first, None, false)
            })
            .await
            .unwrap();
        let output = Output::writer(tokio::io::sink());
        let admitted = request(&mut service, submit("Bob", "second"), &output)
            .await
            .unwrap();
        assert_eq!(admitted["status"], "running", "{admitted}");
        // It started on the change, taken first.
        let bob = store.op("inspect", |db| db.inspect("Bob")).await.unwrap();
        assert_eq!(
            (bob.instructions.as_str(), bob.configure_pending),
            ("new", None)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_parked_task_reaped_after_its_turn_resumed_leaves_the_new_task_in_place() {
        let dir = std::env::temp_dir().join(format!("agent-late-reap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let turns = running(&store, &["Bob".into()]).await;
        let bob = turns[0].1;
        let mut service = bare_service(&store);
        // Task 1 parked Bob's turn; a wake-up resumed it as task 2 before
        // task 1 was reaped.
        service.active.start("Bob".into(), |slot| Active {
            turn: bob,
            task: 2,
            cancel: watch::channel(None).0,
            steers: Arc::default(),
            compact: Arc::default(),
            lift: Arc::default(),
            slot,
            given_rules: Default::default(),
            given_readable: Default::default(),
            progress: Default::default(),
        });
        let later = now_ms() + 60_000;
        for exit in [
            Reaped::Paced {
                at: later,
                held: None,
                steer: None,
            },
            Reaped::Parked { steer: None },
        ] {
            service
                .complete("Bob".into(), bob, 1, Ok(exit))
                .await
                .unwrap();
            // Task 2 still owns the bot and its slot, and the old park sets
            // no wake-up for a turn that already runs.
            assert_eq!(service.active.get("Bob").map(|a| a.task), Some(2));
            assert_eq!(service.active.holding(), 1);
            assert_eq!(service.wakes.next(), None);
        }
        // Task 2's own completion is the one that lets the bot go.
        service
            .complete(
                "Bob".into(),
                bob,
                2,
                Ok(Reaped::Paced {
                    at: later,
                    held: None,
                    steer: None,
                }),
            )
            .await
            .unwrap();
        assert!(service.active.is_empty());
        assert_eq!(service.wakes.next(), Some(later));
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_pool_wakes_a_turn_parked_on_its_ramp_now_or_as_its_park_lands() {
        let dir = std::env::temp_dir().join(format!("agent-pool-wake-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let turns = running(&store, &["Bob".into()]).await;
        let bob = turns[0].1;
        let mut service = bare_service(&store);
        let later = now_ms() + 60_000;
        // Woken while its park is still landing: the park comes due now.
        service.active.start("Bob".into(), |slot| Active {
            turn: bob,
            task: 1,
            cancel: watch::channel(None).0,
            steers: Arc::default(),
            compact: Arc::default(),
            lift: Arc::default(),
            slot,
            given_rules: Default::default(),
            given_readable: Default::default(),
            progress: Default::default(),
        });
        service.pool_wake("Bob".into(), bob);
        service
            .complete(
                "Bob".into(),
                bob,
                1,
                Ok(Reaped::Paced {
                    at: later,
                    held: None,
                    steer: None,
                }),
            )
            .await
            .unwrap();
        assert!(service.wakes.next().is_some_and(|at| at <= now_ms()));
        assert!(service.pool_woken.is_empty());
        // Woken once parked: its wake-up moves to now.
        service.wakes.set(later, "Bob".into(), bob);
        service.pool_wake("Bob".into(), bob);
        assert!(service.wakes.next().is_some_and(|at| at <= now_ms()));
        // A turn no longer parked is left alone.
        service.wakes.cancel(bob);
        service.pool_wake("Bob".into(), bob);
        assert_eq!(service.wakes.next(), None);
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_finish_that_cannot_commit_retries_while_other_bots_go_on() {
        let dir = std::env::temp_dir().join(format!("agent-finish-retry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("state.sqlite");
        let (store, mut publications) = Store::open(&path).await.unwrap();
        let turns = running(&store, &["Bob".into(), "Alice".into()]).await;
        refuse_bobs_finish(&path, true);
        let mut service = bare_service(&store);
        for (bot, turn) in &turns {
            service.spawn(bot.clone(), *turn, None, false, None);
        }
        // Alice finishes while Bob's completion keeps failing; nothing ends
        // the daemon, and Bob stays durably busy.
        let (bot, turn, task, exit) = service.jobs.join_next().await.unwrap().unwrap();
        assert_eq!(bot, "Alice");
        service.complete(bot, turn, task, exit).await.unwrap();
        // Her end left nothing ready, so the loop is not sent to look.
        assert!(!service.ready_hint);
        finish_errors(&store, 3).await;
        assert!(
            service.jobs.try_join_next().is_none(),
            "Bob is still retrying"
        );
        let bob = turns[0].1;
        let status = store
            .call(move |db| db.turn_status("Bob", bob))
            .await
            .unwrap();
        assert_eq!(status, "running");
        // Once the store takes it, the same completion commits.
        refuse_bobs_finish(&path, false);
        let (bot, turn, task, exit) = service.jobs.join_next().await.unwrap().unwrap();
        assert_eq!((bot.as_str(), turn), ("Bob", bob));
        service.complete(bot, turn, task, exit).await.unwrap();
        assert!(service.active.is_empty());
        let status = store
            .call(move |db| db.turn_status("Bob", bob))
            .await
            .unwrap();
        assert_eq!(status, "failed", "the provider was missing, as recorded");
        let mut terminal = Vec::new();
        while let Ok(publication) = publications.try_recv() {
            if let Publication::Event(entry) = publication
                && entry["event"] == "turn_finished"
            {
                terminal.push(entry["bot"].as_str().unwrap().to_owned());
            }
        }
        assert_eq!(
            terminal,
            ["Alice", "Bob"],
            "one terminal event each, in commit order"
        );
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_completion_whose_retention_fails_leaves_nothing_and_retries() {
        let dir = scratch("finish-prune");
        let path = dir.join("state.sqlite");
        let (store, _publications) = Store::open(&path).await.unwrap();
        let first = running(&store, &["Bob".into()]).await[0].1;
        let last = store
            .call(move |db| {
                db.finish(first, None)?;
                let next = |db: &mut agent_runtime::store::Database, request: &str| {
                    db.begin(
                        "Bob",
                        request,
                        "work",
                        true,
                        &TurnOptions::default(),
                        |_, _| Ok(()),
                    )
                    .map(|started| started.turn)
                };
                let second = next(db, "second")?;
                db.finish(second, None)?;
                next(db, "third")
            })
            .await
            .unwrap();
        // The completion commits, then its retention is refused: Bob's
        // older events cannot be deleted.
        let refuse = |on: bool| {
            rusqlite::Connection::open(&path)
                .unwrap()
                .execute_batch(if on {
                    "CREATE TRIGGER refuse_prune BEFORE DELETE ON events WHEN OLD.bot='Bob'
                     BEGIN SELECT RAISE(ABORT,'refused'); END;"
                } else {
                    "DROP TRIGGER refuse_prune;"
                })
                .unwrap()
        };
        // Bob keeps one turn's records.
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE bots SET settings='{\"keep_turns\":1}' WHERE name='Bob'",
                [],
            )
            .unwrap();
        refuse(true);
        let mut service = bare_service(&store);
        service.spawn("Bob".into(), last, None, false, None);
        finish_errors(&store, 2).await;
        let status = || {
            let store = store.clone();
            async move { store.call(move |db| db.turn_status("Bob", last)).await }
        };
        assert_eq!(
            status().await.unwrap(),
            "running",
            "the refused retention took the finish back with it"
        );
        refuse(false);
        let (bot, turn, task, exit) = service.jobs.join_next().await.unwrap().unwrap();
        service.complete(bot, turn, task, exit).await.unwrap();
        assert_eq!(status().await.unwrap(), "failed");
        let kept: i64 = rusqlite::Connection::open(&path)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM events WHERE turn=?", [first], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(kept, 0, "retention ran with the completion");
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn an_interrupt_during_a_finish_retry_ends_the_turn_interrupted() {
        let dir = scratch("finish-interrupt");
        let path = dir.join("state.sqlite");
        let (store, _publications) = Store::open(&path).await.unwrap();
        let bob = running(&store, &["Bob".into()]).await[0].1;
        refuse_bobs_finish(&path, true);
        let mut service = bare_service(&store);
        service.spawn("Bob".into(), bob, None, false, None);
        finish_errors(&store, 2).await;
        assert!(
            service.active["Bob"].cancel(turn::INTERRUPTED),
            "acknowledged"
        );
        // An attempt already under way may not see it; the one after does.
        let errors = store.stats()["operations"]["finish"]["storage_errors"]
            .as_u64()
            .unwrap();
        finish_errors(&store, errors + 2).await;
        refuse_bobs_finish(&path, false);
        let (bot, turn, task, exit) = service.jobs.join_next().await.unwrap().unwrap();
        service.complete(bot, turn, task, exit).await.unwrap();
        let status = store
            .call(move |db| db.turn_status("Bob", bob))
            .await
            .unwrap();
        assert_eq!(status, "interrupted", "not the failure it was retrying");
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Lose every group that changes one of Bob's turns' status, the way a
    /// full disk loses a commit: a dangling deferred reference fails COMMIT.
    fn lose_bobs_status_changes(path: &Path, lose: bool) {
        rusqlite::Connection::open(path)
            .unwrap()
            .execute_batch(if lose {
                "CREATE TABLE IF NOT EXISTS parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE IF NOT EXISTS child(parent INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);
                 CREATE TRIGGER lose_status AFTER UPDATE OF status ON turns WHEN NEW.bot='Bob'
                 BEGIN INSERT INTO child VALUES (1); END;
                 CREATE TRIGGER lose_message_status AFTER UPDATE OF status ON messages WHEN NEW.bot='Bob'
                 BEGIN INSERT INTO child VALUES (1); END;"
            } else {
                "DROP TRIGGER lose_status; DROP TRIGGER lose_message_status;"
            })
            .unwrap();
    }

    #[tokio::test]
    async fn a_ready_turn_the_store_cannot_start_stays_ready() {
        let dir = scratch("ready-refused");
        let path = dir.join("state.sqlite");
        let (store, _publications) = Store::open(&path).await.unwrap();
        let bob = store
            .call(|db| {
                db.create(
                    "Bob",
                    Some("/synthetic"),
                    Binding {
                        provider: "openai",
                        family: Family::Responses,
                        model: "synthetic",
                        instructions: "",
                        effort: None,
                        budget_tokens: None,
                        budget_counts: Default::default(),
                        tools: &[],
                        created_by: None,
                        created_by_id: None,
                        compaction_instructions: None,
                        compaction_model: None,
                        fallback: None,
                        gate: None,
                        settings: Default::default(),
                        declared: None,
                        sets: None,
                        select: None,
                        request_id: None,
                        starts_line: false,
                        profile: None,
                        metadata: None,
                    },
                )?;
                // No slot was free when it was accepted, so it queued.
                db.begin(
                    "Bob",
                    "first",
                    "work",
                    false,
                    &TurnOptions {
                        delivery: Delivery::Queue,
                        ..TurnOptions::default()
                    },
                    |_, _| Ok(()),
                )
                .map(|started| started.turn)
            })
            .await
            .unwrap();
        let status = || {
            let store = store.clone();
            async move {
                store
                    .call(move |db| db.turn_status("Bob", bob))
                    .await
                    .unwrap()
            }
        };
        assert_eq!(status().await, "ready");
        lose_bobs_status_changes(&path, true);
        let mut service = admitting(&store, 1024);
        service.ready_hint = true;
        service.dispatch_ready().await.unwrap();
        assert!(service.active.is_empty());
        assert_eq!(status().await, "ready", "neither started nor ended");
        assert!(service.ready_retry_at.is_some(), "tried again later");
        // Once the store takes writes again, the retry starts it.
        lose_bobs_status_changes(&path, false);
        service.ready_retry_at = None;
        service.dispatch_ready().await.unwrap();
        assert!(service.active.contains_key("Bob"));
        assert_eq!(service.storage_backoff, Duration::ZERO);
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_wake_up_the_store_loses_comes_due_again() {
        let dir = scratch("resume-refused");
        let path = dir.join("state.sqlite");
        let (store, _publications) = Store::open(&path).await.unwrap();
        let bob = running(&store, &["Bob".into()]).await[0].1;
        // A creation that loses its group shares it with the wake-up's check.
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE child(parent INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);
                 CREATE TRIGGER lose_zed AFTER INSERT ON bots WHEN NEW.name='Zed'
                 BEGIN INSERT INTO child VALUES (1); END;",
            )
            .unwrap();
        let mut service = bare_service(&store);
        let (held, gate) = hold(&store).await;
        let workspace = dir.clone();
        let lost = store
            .queue("create", move |db| {
                db.create(
                    "Zed",
                    Some(workspace.to_str().unwrap()),
                    Binding {
                        provider: "openai",
                        family: Family::Responses,
                        model: "synthetic",
                        instructions: "",
                        effort: None,
                        budget_tokens: None,
                        budget_counts: Default::default(),
                        tools: &[],
                        created_by: None,
                        created_by_id: None,
                        compaction_instructions: None,
                        compaction_model: None,
                        fallback: None,
                        gate: None,
                        settings: Default::default(),
                        declared: None,
                        sets: None,
                        select: None,
                        request_id: None,
                        starts_line: false,
                        profile: None,
                        metadata: None,
                    },
                )
                .map(|_| ())
            })
            .await
            .unwrap();
        // The claim goes to the store from its own task: let it run up to
        // its answer, its job queued behind the creation, before the worker
        // goes on. Opened at once, the worker could take the creation's
        // group alone, and the claim, committed in the next, find the turn
        // running and drop the wake-up.
        service.claim("Bob".into(), bob, WakeFor::Signal);
        tokio::task::yield_now().await;
        gate.send(()).unwrap();
        service.land_claims().await.unwrap();
        assert_eq!(held.await.unwrap_err().code, "storage_error");
        assert_eq!(lost.await.unwrap_err().code, "storage_error");
        assert!(service.active.is_empty());
        let (at, bot, due) = service.wakes.turns[&bob].clone();
        assert_eq!(
            (bot.as_str(), due),
            ("Bob", WakeFor::Signal),
            "due again, as it came"
        );
        assert!(at > now_ms() - 1000);
        assert!(service.storage_backoff > Duration::ZERO);
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_refused_interrupt_leaves_the_parked_turn_waiting_on_its_handle() {
        let dir = scratch("parked-interrupt-refused");
        let path = dir.join("state.sqlite");
        let (store, _publications) = Store::open(&path).await.unwrap();
        let turns = running(&store, &["Bob".into(), "Zed".into()]).await;
        let (bob, zed) = (turns[0].1, turns[1].1);
        let handle = handles::Handle::Message {
            bot: "Zed".into(),
            message: zed,
        }
        .to_string();
        let parked = handle.clone();
        store
            .call(move |db| {
                let call = agent_runtime::provider::ToolCall {
                    custom: false,
                    name: "wait".into(),
                    call_id: "wait-1".into(),
                    arguments: json!({"handles":[parked]}).to_string(),
                    links: Default::default(),
                };
                let item = serde_json::to_vec(&json!({"type":"function_call","name":call.name,
                "call_id":call.call_id,"arguments":call.arguments}))?
                .into();
                db.append(bob, vec![item], std::slice::from_ref(&call), None)?;
                db.tool_start(bob, &call, false, false)?;
                db.suspend(
                    bob,
                    &call.call_id,
                    &[parked],
                    None,
                    false,
                    &[],
                    None,
                    None,
                    None,
                )
                .map(|_| ())
            })
            .await
            .unwrap();
        let (resume, mut resumed) = mpsc::unbounded_channel();
        let mut service = bare_service(&store);
        service.handles = Handles::new(resume);
        service
            .handles
            .attach(
                &store,
                Waiter::Turn(bob),
                &[handle],
                None,
                false,
                Completion::Resume {
                    bot: "Bob".into(),
                    turn: bob,
                },
            )
            .await;
        refuse_bobs_finish(&path, true);
        let output = Output::writer(tokio::io::sink());
        let refused = service
            .dispatch(
                Command::Interrupt {
                    bot: "Bob".into(),
                    turn: Some(bob),
                },
                0,
                &output,
                Value::Null,
                Bound::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(refused.code, "storage_error");
        let status = store
            .call(move |db| db.turn_status("Bob", bob))
            .await
            .unwrap();
        assert_eq!(status, "waiting");
        // The awaited turn ends: its wait still wakes the parked turn.
        service
            .handles
            .turn_finished("Zed", zed, json!({"status":"completed"}));
        assert!(
            matches!(resumed.try_recv(), Ok((bot, id, WakeFor::Wait(_))) if bot == "Bob" && id == bob)
        );
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_stdout_holds_up_shutdown_once_not_per_queued_reply() {
        let dir = scratch("stalled-drain");
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let mut service = bare_service(&store);
        // A consumer that never reads: its queue fills and stays full.
        let (stalled, _unread) = tokio::io::duplex(1);
        let output = Output::writer(stalled);
        for _ in 0..3 {
            while output.try_send(json!({})).is_ok() {}
            tokio::task::yield_now().await;
        }
        for id in 0..4 {
            service.admissions.push_back(Admission {
                session: 0,
                output: output.clone(),
                id: json!(id),
                bound: Bound::default(),
                pending: Pending::Settled(Ok(json!({}))),
            });
        }
        let started = tokio::time::Instant::now();
        answer_queued(&mut service, &mut HashMap::new(), true).await;
        assert!(service.admissions.is_empty());
        let waited = started.elapsed();
        assert!(
            waited < Duration::from_secs(10),
            "one reply's timeout, not one per admission: {waited:?}"
        );
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn work_set_aside_for_claims_holds_back_only_what_looks_at_the_same_turns() {
        let any: Option<&[&str]> = None;
        // Reads, recorded writes and waits look at no running turn.
        assert!(!overlaps(any, Some(&[])));
        assert!(!overlaps(Some(&[]), any));
        assert!(overlaps(any, any));
        assert!(overlaps(any, Some(&["Bob"])));
        assert!(overlaps(Some(&["Ann", "Bob"]), Some(&["Bob"])));
        assert!(!overlaps(Some(&["Ann"]), Some(&["Bob"])));
        // The loop's timers look at every turn; a pool's place at its bot's.
        assert_eq!(Landing::Expire.bots(), None);
        assert_eq!(Landing::Holds.bots(), None);
        assert_eq!(Landing::Lapse.bots(), None);
        assert_eq!(Landing::PoolWake("Bob".into(), 1).bots(), Some(vec!["Bob"]));
        // One that did not parse is answered after every claim on its way.
        assert_eq!(turns_seen(&fail_with("invalid_request", "x")), None);
    }

    #[tokio::test]
    async fn a_parked_turn_s_claim_goes_to_the_store_beside_the_run_loop() {
        let dir = scratch("claim-beside");
        let path = dir.join("state.sqlite");
        let (store, _publications) = Store::open(&path).await.unwrap();
        let bob = running(&store, &["Bob".into()]).await[0].1;
        store
            .call(move |db| {
                db.suspend_paced(
                    bob,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    false,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    (false, None, None),
                    false,
                )
                .map(|_| ())
            })
            .await
            .unwrap();
        let mut service = admitting(&store, 1);
        let (output, _writer) = Output::stdout();
        // A commit that takes seconds, as on a saturated disk.
        let (held, gate) = hold(&store).await;
        service.claim("Bob".into(), bob, WakeFor::Time);
        // The claim holds the only slot while it is on its way.
        assert!(!service.has_capacity());
        // A read is answered from the readers meanwhile.
        let inspect = Command::Inspect {
            bot: "Bob".into(),
            bot_id: None,
        };
        assert_eq!(inspect.turns_seen(), Some(Vec::new()));
        let deferred = (service.dispatch(inspect, 1, &output, json!("r"), Bound::default()))
            .await
            .unwrap_err();
        assert_eq!(deferred.code, "deferred");
        let (asker, sent) = tokio::time::timeout(Duration::from_secs(5), service.lane.next())
            .await
            .expect("read beside the held writer")
            .unwrap();
        assert_eq!((asker.session, sent), (1, true));
        // A request for another bot, or what the store answered before
        // the claim, does not wait for it; one for Bob, or for any bot, is
        // set aside until it lands.
        assert!(!service.claim_pending(Some(&["Zed"])));
        assert!(!service.claim_pending(Some(&[])));
        assert!(service.claim_pending(Some(&["Bob"])));
        assert!(service.claim_pending(None));
        service.claims_landed().await.unwrap();
        assert_eq!(service.claims.len(), 1);
        // The turn starts only once its claim lands.
        let early = tokio::time::timeout(Duration::from_millis(50), service.claims.next());
        assert!(early.await.is_err(), "landed before its commit");
        assert!(service.active.is_empty());
        gate.send(()).unwrap();
        held.await.unwrap();
        // Once it lands, a request for Bob finds the turn running.
        service.land_claims().await.unwrap();
        assert!(!service.claim_pending(Some(&["Bob"])));
        assert!(service.claims.is_empty());
        assert!(service.active.contains_key("Bob"));
        assert_eq!(service.claims.behind.count, 1);
        let (bot, turn, task, exit) = service.jobs.join_next().await.unwrap().unwrap();
        service.complete(bot, turn, task, exit).await.unwrap();
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_submission_settles_admissions_when_a_claim_fills_the_last_slot() {
        let dir = scratch("claim-settles");
        let path = dir.join("state.sqlite");
        let (store, _publications) = Store::open(&path).await.unwrap();
        let bob = running(&store, &["Bob".into()]).await[0].1;
        store
            .call(move |db| {
                db.suspend_paced(
                    bob,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    false,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    (false, None, None),
                    false,
                )
                .map(|_| ())
            })
            .await
            .unwrap();
        let mut service = admitting(&store, 2);
        let (output, _writer) = Output::stdout();
        let (held, gate) = hold(&store).await;
        service.claim("Bob".into(), bob, WakeFor::Time);
        for (index, command) in [create("Ann", &dir), submit("Ann", "r1")]
            .into_iter()
            .enumerate()
        {
            let bytes = service.admission_sends(&command, &json!(index), 0);
            let deferred = service
                .dispatch(command, 0, &output, json!(index), bytes)
                .await;
            assert_eq!(deferred.unwrap_err().code, "deferred");
        }
        assert_eq!((service.reserved, service.claims.len()), (1, 1));
        // The claim and the queued submission fill both slots, so another
        // submission settles the admissions before it is refused for room.
        assert!(service.must_settle(Some(&submit("Cat", "r1")), 0, &output, Bound::default()));
        gate.send(()).unwrap();
        held.await.unwrap();
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_resume_the_store_refuses_leaves_the_turn_parked() {
        let dir = scratch("resume-write-refused");
        let path = dir.join("state.sqlite");
        let (store, _publications) = Store::open(&path).await.unwrap();
        let bob = running(&store, &["Bob".into()]).await[0].1;
        store
            .call(move |db| {
                db.suspend_paced(
                    bob,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    false,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    (false, None, None),
                    false,
                )
                .map(|_| ())
            })
            .await
            .unwrap();
        // The claim's own write is what the store refuses.
        lose_bobs_status_changes(&path, true);
        let mut service = admitting(&store, 1024);
        service
            .resume("Bob".into(), bob, WakeFor::Time)
            .await
            .unwrap();
        assert!(service.active.is_empty(), "nothing claimed");
        let status = || {
            let store = store.clone();
            async move {
                store
                    .call(move |db| db.turn_status("Bob", bob))
                    .await
                    .unwrap()
            }
        };
        assert_eq!(status().await, "paced", "still parked, not ended");
        assert!(service.storage_backoff > Duration::ZERO);
        let (bot, turn, due) = service.wakes.pop().unwrap();
        assert_eq!(
            (bot.as_str(), turn, due),
            ("Bob", bob, WakeFor::Time),
            "due again"
        );
        // Once the store takes writes again, the same wake-up resumes it.
        lose_bobs_status_changes(&path, false);
        service.resume(bot, turn, due).await.unwrap();
        assert!(service.active.contains_key("Bob"));
        assert_eq!(service.storage_backoff, Duration::ZERO);
        let (bot, turn, task, exit) = service.jobs.join_next().await.unwrap().unwrap();
        service.complete(bot, turn, task, exit).await.unwrap();
        // Nothing listens there: its retries back off, and a backoff of a
        // second or more parks the turn again rather than sleeping in it.
        assert_eq!(status().await, "paced", "the provider refused, backing off");
        assert!(service.active.is_empty(), "the backoff holds no slot");
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn shutdown_stops_a_finish_retry_and_leaves_the_turn_for_recovery() {
        let dir = std::env::temp_dir().join(format!("agent-finish-stop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("state.sqlite");
        let (store, _publications) = Store::open(&path).await.unwrap();
        let turns = running(&store, &["Bob".into()]).await;
        refuse_bobs_finish(&path, true);
        let mut service = bare_service(&store);
        let bob = turns[0].1;
        service.spawn("Bob".into(), bob, None, false, None);
        // An interrupt that lands first keeps its cause; shutdown releasing
        // the slot still stops the retries.
        assert!(service.active["Bob"].cancel(turn::INTERRUPTED));
        finish_errors(&store, 2).await;
        for active in service.active.drain() {
            active.cancel(turn::SHUTDOWN);
        }
        let (bot, turn, task, exit) = service.jobs.join_next().await.unwrap().unwrap();
        let error = service.complete(bot, turn, task, exit).await.unwrap_err();
        assert_eq!(error.code, "storage_error");
        let status = store
            .call(move |db| db.turn_status("Bob", bob))
            .await
            .unwrap();
        assert_eq!(status, "running", "the next start ends it as interrupted");
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A service whose bots may start turns, bound to `openai`, whose
    /// provider refuses connections: a started turn fails without traffic.
    fn admitting(store: &Store, limit_active: usize) -> Service {
        let mut service = bare_service(store);
        let provider = Provider::new(
            service.transport.clone(),
            Family::Responses,
            "http://127.0.0.1:1/v1",
            None,
        )
        .unwrap();
        service.providers = Arc::new(HashMap::from([("openai".to_owned(), provider)]));
        service.limit_active = limit_active;
        service
    }
    fn create(bot: &str, workspace: &Path) -> Command {
        Command::Create {
            bot: bot.into(),
            workspace: Some(workspace.to_str().unwrap().into()),
            model: Some("openai/synthetic".into()),
            instructions: Some(String::new()),
            effort: None,
            budget_tokens: None,
            budget_counts: Default::default(),
            tools: Some(Vec::new()),
            created_by: None,
            created_by_id: None,
            compaction_instructions: None,
            compaction_model: None,
            fallback: None,
            approve: None,
            approve_sets: None,
            approver: None,
            approve_expire_ms: None,
            settings: Box::default(),
            declare: None,
            sets: None,
            select: None,
            request_id: None,
            starts_line: false,
            profile: None,
            metadata: None,
        }
    }
    #[test]
    fn a_new_bot_s_folders_are_kept_as_they_were_checked() {
        let dir = std::fs::canonicalize(scratch("checked")).unwrap();
        let (workspace, kept) = (dir.join("workspace"), dir.join("kept"));
        for folder in [&workspace, &kept] {
            std::fs::create_dir(folder).unwrap();
        }
        let mut command = create("b", &workspace);
        let Command::Create { settings, .. } = &mut command else {
            unreachable!()
        };
        settings.writable = vec![dir.join("./kept").to_str().unwrap().to_owned()];
        let mut request = Request {
            id: Value::Null,
            command,
            workspace_error: None,
        };
        request.resolve_workspace();
        assert!(request.workspace_error.is_none());
        // The folder checked is swapped for a link after the check.
        std::fs::rename(&kept, dir.join("old")).unwrap();
        std::os::unix::fs::symlink("/etc", &kept).unwrap();
        let Command::Create { mut settings, .. } = request.command else {
            unreachable!()
        };
        let mut again = (*settings).clone();
        confine(&mut settings, false).unwrap();
        assert_eq!(settings.writable, [kept.to_str().unwrap()]);
        // Resolved again, it would be where the link points.
        confine(&mut again, true).unwrap();
        let etc = std::fs::canonicalize("/etc").unwrap();
        assert_eq!(again.writable, [etc.to_str().unwrap()]);
        let _ = std::fs::remove_dir_all(&dir);
    }
    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("agent-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
    /// Let a store go and wait until it has closed, so its folder can be
    /// removed: its publications end only once its worker has ended, which
    /// first ends its index's thread and closes its connection. Both write
    /// beside the store until then.
    pub(super) async fn close(store: Store, mut publications: mpsc::Receiver<Publication>) {
        drop(store);
        let ended = async { while publications.recv().await.is_some() {} };
        tokio::time::timeout(Duration::from_secs(10), ended)
            .await
            .expect("the store is still held elsewhere");
    }
    /// Hold the storage worker inside a job until the gate is fed, so the
    /// jobs queued meanwhile join its group. It returns once the worker runs
    /// the job: every group queued before it has been answered and counted.
    async fn hold(store: &Store) -> (Answer<()>, std::sync::mpsc::Sender<()>) {
        let (gate, wait) = std::sync::mpsc::channel::<()>();
        let (began, running) = tokio::sync::oneshot::channel::<()>();
        let held = store
            .queue("hold", move |_| {
                let _ = began.send(());
                let _ = wait.recv();
                Ok(())
            })
            .await
            .unwrap();
        running.await.unwrap();
        (held, gate)
    }

    #[tokio::test]
    async fn admissions_queued_together_share_one_commit_and_answer_in_order() {
        let dir = scratch("admit-group");
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let mut service = admitting(&store, 1024);
        let (output, _writer) = Output::stdout();
        let groups = |store: &Store| store.stats()["groups"]["count"].as_u64().unwrap();
        let (held, gate) = hold(&store).await;
        let before = groups(&store);
        let bots = ["A", "B", "C", "D"];
        let mut commands: Vec<Command> = bots.iter().map(|bot| create(bot, &dir)).collect();
        commands.extend(bots.iter().map(|bot| submit(bot, "r1")));
        // A retry of an admission still queued, and new work for a bot whose
        // turn is still queued, see the writes queued before them.
        commands.push(submit("A", "r1"));
        commands.push(submit("A", "r2"));
        let count = commands.len();
        for (index, command) in commands.into_iter().enumerate() {
            let bytes = service.admission_sends(&command, &json!(index), 0);
            assert!(
                !service.must_settle(Some(&command), 0, &output, bytes),
                "the window has room"
            );
            let deferred = service
                .dispatch(command, 0, &output, json!(index), bytes)
                .await;
            assert_eq!(deferred.unwrap_err().code, "deferred");
        }
        assert_eq!(service.admissions.len(), count);
        assert_eq!(service.reserved, 6, "every submission holds a slot");
        assert!(
            service.must_settle(
                Some(&Command::Interrupt {
                    bot: "A".into(),
                    turn: Some(1)
                }),
                0,
                &output,
                Bound::default()
            ),
            "anything else waits for queued admissions"
        );
        gate.send(()).unwrap();
        held.await.unwrap();
        // Counted with the worker held again: every admission is answered by
        // then, and the turns they start, which write too, are not yet.
        let (again, gate) = hold(&store).await;
        assert_eq!(groups(&store) - before, 1, "one commit for all of them");
        gate.send(()).unwrap();
        again.await.unwrap();
        let mut answers = Vec::new();
        while !service.admissions.is_empty() {
            let (_, _, id, result) = service.settle().await;
            answers.push((id, result));
        }
        assert_eq!(
            answers.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(),
            (0..count).map(|index| json!(index)).collect::<Vec<_>>(),
            "answered in request order"
        );
        for (_, created) in &answers[..4] {
            assert!(created.is_ok());
        }
        let turns: Vec<_> = answers[4..8]
            .iter()
            .map(|(_, started)| {
                let started = started.as_ref().unwrap();
                assert_eq!(started["status"], "running");
                assert_eq!(started["duplicate"], false);
                started["turn"].clone()
            })
            .collect();
        let retry = answers[8].1.as_ref().unwrap();
        assert_eq!(retry["duplicate"], true);
        assert_eq!(retry["turn"], turns[0]);
        assert_eq!(answers[9].1.as_ref().unwrap_err().code, "bot_busy");
        assert_eq!(
            service.active.len(),
            4,
            "one turn started per fresh submission"
        );
        assert_eq!(service.reserved, 0);
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn reads_and_a_bots_identity_are_answered_while_the_writer_is_held() {
        let dir = scratch("held-reads");
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let mut service = admitting(&store, 1024);
        let (output, _writer) = Output::stdout();
        requests(&mut service, vec![create("A", &dir)], &output).await;
        let bot_id = (store.read("inspect", |db| db.inspect("A")).await)
            .unwrap()
            .bot_id;
        // A commit that takes seconds, as on a saturated disk, with an
        // admission from session 0 queued behind it.
        let (held, gate) = hold(&store).await;
        let command = submit("A", "r1");
        let bound = service.admission_sends(&command, &json!("s"), 0);
        let deferred = service
            .dispatch(command, 0, &output, json!("s"), bound)
            .await;
        assert_eq!(deferred.unwrap_err().code, "deferred");
        let approvals = || Command::Approvals {
            bot: None,
            tag: Some("manual".into()),
            after: 0,
            through: None,
            limit: None,
        };
        assert!(
            !service.must_settle(Some(&approvals()), 1, &output, Bound::default()),
            "another session's admission holds no read"
        );
        assert!(
            service.must_settle(Some(&approvals()), 0, &output, Bound::default()),
            "a read is answered after its own session's admissions"
        );
        let wait = || Command::Wait {
            handles: vec!["A/1".into()],
            timeout_ms: Some(0),
            any: false,
        };
        assert!(!service.must_settle(Some(&wait()), 1, &output, Bound::default()));
        assert!(service.must_settle(Some(&wait()), 0, &output, Bound::default()));
        let inspect = Command::Inspect {
            bot: "A".into(),
            bot_id: Some(bot_id),
        };
        // Listings and a lend of a bot's sandbox, which read and decide
        // nothing, as the reads above.
        let pauses = || Command::Pauses {
            after: 0,
            before: None,
            limit: None,
            newest: false,
        };
        let listed = || Command::Held {
            after: 0,
            limit: None,
            bot: None,
        };
        let processes = || Command::Processes {
            bot: None,
            after: None,
        };
        let lend = || Command::Lend {
            bot: "A".into(),
            bot_id: Some(bot_id),
        };
        for command in [pauses(), listed(), processes(), lend()] {
            assert!(
                !service.must_settle(Some(&command), 1, &output, Bound::default()),
                "another session's admission holds no {}",
                command.op()
            );
            assert!(service.must_settle(Some(&command), 0, &output, Bound::default()));
        }
        for command in [
            approvals(),
            inspect,
            pauses(),
            listed(),
            processes(),
            lend(),
        ] {
            let deferred = (service.dispatch(command, 1, &output, json!("r"), Bound::default()))
                .await
                .unwrap_err();
            assert_eq!(deferred.code, "deferred");
            let (asker, sent) = tokio::time::timeout(Duration::from_secs(5), service.lane.next())
                .await
                .expect("answered beside the held writer")
                .unwrap();
            assert_eq!((asker.session, sent), (1, true));
        }
        // A wait's first look at its handles reads without the writer too.
        let deferred = tokio::time::timeout(
            Duration::from_secs(5),
            service.dispatch(wait(), 1, &output, json!("w"), Bound::default()),
        )
        .await
        .expect("a wait looks beside the held writer");
        assert_eq!(deferred.unwrap_err().code, "deferred");
        // A bot's own request is held to its identity, read without the
        // writer, then from memory.
        for _ in 0..2 {
            let mut command = approvals();
            tokio::time::timeout(Duration::from_secs(5), service.capped(bot_id, &mut command))
                .await
                .expect("held to its identity beside the held writer")
                .unwrap();
        }
        let reads = || store.stats()["operations"]["identity"]["count"].as_u64();
        assert_eq!(reads(), Some(1), "read once, then kept");
        // A change is held to the identity its write will meet: behind the
        // writer, after the submit queued ahead of it.
        let mut change = submit("A", "r2");
        let ordered = tokio::time::timeout(
            Duration::from_millis(200),
            service.capped(bot_id, &mut change),
        );
        assert!(ordered.await.is_err(), "waits for the held writer");
        gate.send(()).unwrap();
        held.await.unwrap();
        while !service.admissions.is_empty() {
            let (_, _, _, started) = service.settle().await;
            started.unwrap();
        }
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_wait_reads_what_its_handles_have_beside_the_loop() {
        let dir = scratch("wait-beside");
        let (store, _publications) = Store::open_with(&dir.join("state.sqlite"), 1)
            .await
            .unwrap();
        let mut service = admitting(&store, 1024);
        let (output, _writer) = Output::stdout();
        requests(&mut service, vec![create("A", &dir)], &output).await;
        // The one reader, held, as a read is on a busy disk.
        let (gate, wait) = std::sync::mpsc::channel::<()>();
        let (began, running) = tokio::sync::oneshot::channel::<()>();
        let held = tokio::spawn({
            let store = store.clone();
            async move {
                (store.read("hold", move |_| {
                    let _ = began.send(());
                    let _ = wait.recv();
                    Ok(())
                }))
                .await
            }
        });
        running.await.unwrap();
        let (daemon, client) = tokio::io::duplex(1 << 16);
        let asker = Output::writer(daemon);
        let command = Command::Wait {
            handles: vec!["A/1".into()],
            timeout_ms: Some(0),
            any: false,
        };
        let deferred = tokio::time::timeout(
            Duration::from_secs(5),
            service.dispatch(command, 1, &asker, json!("w"), Bound::default()),
        )
        .await
        .expect("the loop goes on while the wait's read waits for a reader");
        assert_eq!(deferred.unwrap_err().code, "deferred");
        // Once the reader is free the wait is answered: no such turn.
        gate.send(()).unwrap();
        held.await.unwrap().unwrap();
        let mut lines = tokio::io::AsyncBufReadExt::lines(tokio::io::BufReader::new(client));
        let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await
            .expect("the wait is answered")
            .unwrap()
            .unwrap();
        let answer: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(answer["id"], json!("w"));
        assert!(answer["result"]["results"]["A/1"].is_object(), "{answer}");
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_wait_reads_its_handles_a_batch_to_a_seat_and_stops_once_answered() {
        let dir = scratch("wait-batches");
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let mut service = admitting(&store, 1024);
        let (output, _writer) = Output::stdout();
        requests(&mut service, vec![create("A", &dir)], &output).await;
        let lookups = || {
            store.stats()["operations"]["wait_lookup"]["count"]
                .as_u64()
                .unwrap_or(0)
        };
        // Every reader seat the lane has, taken: bots' and the person's.
        let seats = service.lane.seats();
        let window = agent_runtime::store::Who::default();
        let taken = (
            seats.take().await,
            seats.take().await,
            agent_runtime::store::asked_by(window, seats.take()).await,
        );
        let (daemon, client) = tokio::io::duplex(1 << 16);
        let asker = Output::writer(daemon);
        // More handles than one batch; any of them answers the wait.
        let command = Command::Wait {
            handles: (1..=handles::LOOKUP_BATCH as i64 + 4)
                .map(|n| format!("A/{n}"))
                .collect(),
            timeout_ms: Some(10_000),
            any: true,
        };
        let deferred = service.dispatch(command, 1, &asker, json!("w"), Bound::default());
        assert_eq!(deferred.await.unwrap_err().code, "deferred");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(lookups(), 0, "a wait read without a seat");
        drop(taken);
        let mut lines = tokio::io::AsyncBufReadExt::lines(tokio::io::BufReader::new(client));
        let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await
            .expect("the wait is answered")
            .unwrap()
            .unwrap();
        let answer: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(answer["id"], json!("w"));
        // The first batch answered it, so the second is never read, and
        // the seat went back with the batch.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(lookups(), 1);
        assert_eq!(seats.free(), 3);
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_window_that_hangs_up_while_its_history_waits_for_a_reader_is_never_read() {
        use agent_runtime::store::{Who, asked_by};
        let dir = scratch("hung-up-reads");
        let (store, _publications) = Store::open_with(&dir.join("state.sqlite"), 1)
            .await
            .unwrap();
        let mut service = admitting(&store, 1024);
        let (output, _writer) = Output::stdout();
        requests(&mut service, vec![create("A", &dir)], &output).await;
        let reads = || {
            store.stats()["operations"]["history_nodes"]["count"]
                .as_u64()
                .unwrap_or(0)
        };
        // Every reader runs a read: a bot's, and the one more a person's
        // read opens.
        let mut releases = Vec::new();
        let mut running = Vec::new();
        for person in [false, true] {
            let (release, held) = std::sync::mpsc::channel::<()>();
            let (began, started) = tokio::sync::oneshot::channel::<()>();
            let store = store.clone();
            let read = async move {
                store
                    .read("running", move |_| {
                        let _ = began.send(());
                        let _ = held.recv();
                        Ok(())
                    })
                    .await
            };
            running.push(tokio::spawn(async move {
                match person {
                    true => asked_by(Who::default(), read).await,
                    false => read.await,
                }
            }));
            started.await.unwrap();
            releases.push(release);
        }
        let history = || Command::HistoryNodes {
            bot: "A".into(),
            from: None,
            limit: None,
            min_node: None,
            oldest_first: false,
        };
        // A window asks for its history, which waits for a reader, and
        // hangs up, as Esc during a held switch does.
        let (daemon, _client) = tokio::io::duplex(1 << 16);
        let window = Output::writer(daemon);
        let asked = service.dispatch(history(), 1, &window, json!("h"), Bound::default());
        let deferred = asked_by(Who::default(), asked).await;
        assert_eq!(deferred.unwrap_err().code, "deferred");
        tokio::time::sleep(Duration::from_millis(100)).await;
        window.close();
        let (asker, sent) = tokio::time::timeout(Duration::from_secs(1), service.lane.next())
            .await
            .expect("a hung-up window's read waits for no reader")
            .unwrap();
        assert_eq!((asker.session, sent), (1, false));
        // The window opened again asks again, with every reader still busy.
        let (daemon, client) = tokio::io::duplex(1 << 16);
        let again = Output::writer(daemon);
        let asked = service.dispatch(history(), 2, &again, json!("h"), Bound::default());
        let deferred = asked_by(Who::default(), asked).await;
        assert_eq!(deferred.unwrap_err().code, "deferred");
        for release in releases {
            release.send(()).unwrap();
        }
        let (asker, sent) = tokio::time::timeout(Duration::from_secs(5), service.lane.next())
            .await
            .expect("the window opened again is answered")
            .unwrap();
        assert_eq!((asker.session, sent), (2, true));
        let mut lines = tokio::io::AsyncBufReadExt::lines(tokio::io::BufReader::new(client));
        let line = lines.next_line().await.unwrap().unwrap();
        assert!(serde_json::from_str::<Value>(&line).unwrap()["result"]["nodes"].is_array());
        // What ran finished; what waited for the window that hung up was
        // never read.
        for read in running {
            read.await.unwrap().unwrap();
        }
        assert_eq!(reads(), 1);
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_slow_store_job_names_the_bot_and_program_that_asked() {
        let dir = scratch("asked");
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let mut service = admitting(&store, 1024);
        let (output, _writer) = Output::stdout();
        let hello = Command::Hello {
            program: "window".into(),
            label: None,
            priority: Default::default(),
        };
        let named = service.dispatch(hello, 1, &output, json!(1), Bound::default());
        named.await.unwrap();
        let command = |request: Value| serde_json::from_value::<Command>(request).unwrap();
        let search = command(json!({"op": "history_search", "bot": "X", "query": "q"}));
        let (asked, again) = (
            service.asked(&search, &output),
            service.asked(&search, &output),
        );
        assert_eq!(asked.bot.as_deref(), Some("X"));
        assert_eq!(asked.program.as_deref(), Some("window"));
        // The program's name is shared from request to request, not copied.
        assert!(std::sync::Arc::ptr_eq(
            asked.program.as_ref().unwrap(),
            again.program.as_ref().unwrap()
        ));
        // A fork names its source, whose history it copies; a listing, no bot.
        let fork = command(json!({"op": "fork", "source": "A", "bot": "B"}));
        assert_eq!(service.asked(&fork, &output).bot.as_deref(), Some("A"));
        let bots = command(json!({"op": "bots"}));
        assert_eq!(service.asked(&bots, &output).bot, None);
        // The request's read and write, and a read in a task that answers
        // it, each slow past a second.
        let slow = |_: &agent_runtime::store::Database| {
            std::thread::sleep(Duration::from_nanos(agent_runtime::store::SLOW_NS));
            Ok(())
        };
        let (asking, reader) = (store.clone(), store.reader());
        let (read, write, carried) = agent_runtime::store::asked_by(asked, async move {
            tokio::join!(
                asking.read("history_search", slow),
                asking.op("record", move |db| slow(db)),
                tokio::spawn(carry(async move { reader.read("replay", slow).await })),
            )
        })
        .await;
        read.unwrap();
        write.unwrap();
        carried.unwrap().unwrap();
        // A job no request asked for names no one.
        store.read("pack", slow).await.unwrap();
        let slow = store.counters().slow();
        let row = |op: &str| {
            let rows = slow.as_array().unwrap();
            rows.iter().find(|row| row["op"] == op).unwrap().clone()
        };
        for op in ["history_search", "record", "replay"] {
            let row = row(op);
            assert_eq!(
                (&row["kind"], &row["bot"], &row["program"]),
                (&json!("store"), &json!("X"), &json!("window")),
                "{slow}"
            );
            assert!(row.get("label").is_none());
        }
        let pack = row("pack");
        assert!(pack.get("bot").is_none() && pack.get("program").is_none());
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_hello_says_whose_reads_its_session_s_are() {
        use agent_runtime::store::Priority;
        let dir = scratch("hello-priority");
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let mut service = admitting(&store, 1024);
        let (output, _writer) = Output::stdout();
        let hello = |request: Value| serde_json::from_value::<Command>(request).unwrap();
        assert_eq!(output.priority(), Priority::Person);
        let bots = hello(json!({"op": "hello", "program": "tool_host", "priority": "bots"}));
        let said = service.dispatch(bots, 1, &output, json!(1), Bound::default());
        said.await.unwrap();
        assert_eq!(output.priority(), Priority::Bots);
        // Said again, it names the session anew.
        let again = hello(json!({"op": "hello", "program": "tool_host"}));
        let said = service.dispatch(again, 1, &output, json!(2), Bound::default());
        said.await.unwrap();
        assert_eq!(output.priority(), Priority::Person);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn stats_name_each_programs_requests_and_keep_slow_holds() {
        let dir = scratch("programs");
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let mut service = admitting(&store, 1024);
        let (output, _writer) = Output::stdout();
        let hello = |program: &str| Command::Hello {
            program: program.into(),
            label: None,
            priority: Default::default(),
        };
        let named = service.dispatch(hello("window"), 1, &output, json!(1), Bound::default());
        named.await.unwrap();
        assert_eq!(service.commands.name(output.program()), "window");
        // A bot's own socket is the daemon's to name.
        let refused = service.dispatch(hello("agent"), 1, &output, json!(2), Bound::default());
        assert_eq!(refused.await.unwrap_err().code, "invalid_program");
        let (agent, _writer) = Output::stdout();
        agent.name_program(AGENT);
        let kept = service.dispatch(hello("sky"), 2, &agent, json!(3), Bound::default());
        kept.await.unwrap();
        assert_eq!(service.commands.name(agent.program()), "agent");
        // A label says which window: the agent it shows.
        let labeled = |label: &str| Command::Hello {
            program: "window".into(),
            label: Some(label.into()),
            priority: Default::default(),
        };
        let named = service.dispatch(labeled("shop.lead"), 1, &output, json!(5), Bound::default());
        named.await.unwrap();
        let open = service.commands.connections();
        assert_eq!(
            (&open[0]["session"], &open[0]["label"]),
            (&json!(1), &json!("shop.lead")),
            "{open}"
        );
        for bad in ["", "a\nb", &"x".repeat(129)] {
            let refused = service.dispatch(labeled(bad), 1, &output, json!(6), Bound::default());
            assert_eq!(refused.await.unwrap_err().code, "invalid_label");
        }
        // Names past the places left count together.
        for n in 0..20 {
            let (other, _writer) = Output::stdout();
            let hello = service.dispatch(
                hello(&format!("p{n}")),
                3,
                &other,
                json!(4),
                Bound::default(),
            );
            hello.await.unwrap();
            let expected = if n < OTHER - 3 {
                format!("p{n}")
            } else {
                "other".into()
            };
            assert_eq!(service.commands.name(other.program()), expected);
        }
        // Requests count under their session's program.
        let mut commands = Commands::noting(store.counters());
        commands.place("window");
        let window = commands.place("window");
        assert_eq!(window, 2, "a name heard again keeps its place");
        let ((one, _a), (two, _b), (bot, _c)) =
            (Output::stdout(), Output::stdout(), Output::stdout());
        one.name_program(window);
        two.name_program(window);
        bot.name_program(AGENT);
        let now = std::time::Instant::now();
        commands.request("bots", 10, &one, now, now);
        commands.request("bots", 10, &one, now, now);
        commands.request("bots", 11, &two, now, now);
        commands.request("inspect", 12, &bot, now, now);
        let programs = commands.programs(|program| (program == AGENT) as u64 * 7);
        assert_eq!(programs["window"]["count"], 3);
        assert_eq!(programs["agent"]["count"], 1);
        assert_eq!(programs["agent"]["delivered"], 7);
        assert!(programs.get("sky").is_none(), "only programs heard from");
        // Each open session apart, with the label its hello gave.
        commands.label(11, &two, Some("shop.lead".into()));
        two.delivered();
        two.delivered();
        // A session is listed from its open, before it asks anything.
        let (idle, _d) = Output::stdout();
        commands.open(13, &idle);
        let open = commands.connections();
        assert_eq!(open.as_array().unwrap().len(), 4, "{open}");
        assert_eq!(
            (&open[3]["session"], &open[3]["program"], &open[3]["count"]),
            (&json!(13), &json!("unnamed"), &json!(0))
        );
        assert_eq!(
            (&open[0]["session"], &open[0]["program"], &open[0]["count"]),
            (&json!(10), &json!("window"), &json!(2))
        );
        assert!(open[0].get("label").is_none());
        assert_eq!(
            (&open[1]["label"], &open[1]["count"], &open[1]["delivered"]),
            (&json!("shop.lead"), &json!(1), &json!(2))
        );
        assert_eq!(open[2]["program"], "agent");
        // A closed session's requests stay under its program alone.
        commands.close(10);
        assert_eq!(commands.connections().as_array().unwrap().len(), 3);
        assert_eq!(commands.programs(|_| 0)["window"]["count"], 3);
        // A hold of a second or more is kept, newest first, with its
        // program and label.
        let counters = store.counters();
        counters.held(
            "approvals",
            Some("window"),
            Some("shop.lead"),
            2_000_000_000,
        );
        counters.held("reap", None, None, 1_500_000_000);
        counters.held("bots", Some("window"), None, 999_999_999);
        let slow = counters.slow();
        assert_eq!(slow.as_array().unwrap().len(), 2, "{slow}");
        assert_eq!(slow[0]["op"], "reap");
        assert!(slow[0].get("label").is_none());
        assert!(slow[1].get("bot").is_none(), "a loop hold names no bot");
        assert_eq!(
            (
                &slow[1]["op"],
                &slow[1]["kind"],
                &slow[1]["program"],
                &slow[1]["label"],
                &slow[1]["ms"]
            ),
            (
                &json!("approvals"),
                &json!("loop"),
                &json!("window"),
                &json!("shop.lead"),
                &json!(2000)
            )
        );
        for _ in 0..150 {
            counters.held("wait", None, None, 1_000_000_000);
        }
        assert_eq!(
            counters.slow().as_array().unwrap().len(),
            100,
            "the last hundred"
        );
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_check_guarding_a_write_sees_a_bot_whose_creation_is_queued() {
        let dir = scratch("ordered-inspect");
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let mut service = admitting(&store, 1024);
        let (output, _writer) = Output::stdout();
        // B's creation is admitted behind a held commit: queued, not yet
        // seen by a reader.
        let (held, gate) = hold(&store).await;
        let command = create("B", &dir);
        let bound = service.admission_sends(&command, &json!("c"), 0);
        let deferred = service
            .dispatch(command, 0, &output, json!("c"), bound)
            .await;
        assert_eq!(deferred.unwrap_err().code, "deferred");
        let unseen = store.read("inspect", |db| db.inspect("B")).await;
        assert_eq!(unseen.unwrap_err().code, "bot_not_found");
        // A check that guards a write reads behind the queued creation.
        let (seen, released) = tokio::join!(service.inspect_ordered("B"), async {
            // Its reader's look comes first, while the commit is held.
            tokio::time::sleep(Duration::from_millis(100)).await;
            gate.send(()).unwrap();
            held.await
        });
        released.unwrap();
        assert_eq!(seen.unwrap().name, "B");
        while !service.admissions.is_empty() {
            let (_, _, _, started) = service.settle().await;
            started.unwrap();
        }
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_client_s_write_waits_for_its_commit_beside_the_run_loop() {
        let dir = scratch("held-writes");
        let (store, publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let mut service = admitting(&store, 1024);
        let (output, _writer) = Output::stdout();
        requests(&mut service, vec![create("A", &dir)], &output).await;
        // A commit that takes seconds, as on a saturated disk.
        let (held, gate) = hold(&store).await;
        let take = Command::TakeCall {
            bot: "A".into(),
            turn: 1,
            call_id: "c".into(),
        };
        let step = Command::StepResult {
            bot: "A".into(),
            turn: 1,
            call_id: "c".into(),
            step: "1".into(),
            failed: false,
            output: None,
            relates_to: None,
        };
        // Each goes to the store from its own task, and its session waits
        // for it while the loop goes on.
        for (session, command) in [(1, take), (2, step)] {
            assert!(command.records());
            assert!(!service.must_settle(Some(&command), session, &output, Bound::default()));
            let deferred = tokio::time::timeout(
                Duration::from_secs(5),
                service.dispatch(command, session, &output, json!(session), Bound::default()),
            )
            .await
            .expect("handed to the held writer without waiting for it");
            assert_eq!(deferred.unwrap_err().code, "deferred");
        }
        assert_eq!(service.writing.lane.parked().collect::<Vec<_>>(), [1, 2]);
        // The waiting calls are listed from the readers meanwhile.
        let calls = Command::ToolCalls {
            tag: "host".into(),
            after: 0,
            limit: None,
        };
        let deferred = (service.dispatch(calls, 3, &output, json!("r"), Bound::default()))
            .await
            .unwrap_err();
        assert_eq!(deferred.code, "deferred");
        let (asker, sent) = tokio::time::timeout(Duration::from_secs(5), service.lane.next())
            .await
            .expect("listed beside the held writer")
            .unwrap();
        assert_eq!((asker.session, sent), (3, true));
        // No write is answered before its commit.
        let early = tokio::time::timeout(Duration::from_millis(50), service.writing.lane.next());
        assert!(early.await.is_err(), "answered before its commit");
        gate.send(()).unwrap();
        held.await.unwrap();
        let mut answered = Vec::new();
        for _ in 0..2 {
            let (session, write, done) = service.writing.lane.next().await.unwrap();
            let reply = service.written(write.then, done).expect("a reply");
            answered.push((session, reply.unwrap_err().code));
        }
        // In the order they were sent.
        assert_eq!(
            answered,
            [
                (1, "turn_not_found".to_owned()),
                (2, "turn_not_found".to_owned())
            ]
        );
        assert!(service.writing.lane.is_empty());
        drop(service);
        close(store, publications).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_client_configure_runs_beside_the_run_loop_while_the_writer_is_held() {
        let dir = scratch("held-configure");
        let (store, publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let mut service = admitting(&store, 1024);
        let (output, _writer) = Output::stdout();
        requests(
            &mut service,
            vec![create("A", &dir), create("B", &dir)],
            &output,
        )
        .await;
        // Hold the SQLite writer so `configure` cannot commit yet.
        let (held, gate) = hold(&store).await;
        let configure: Command = serde_json::from_value(json!({
            "op": "configure",
            "bot": "A",
            "model": "openai/synthetic",
            "instructions": "off-loop",
            "settings": { "note_turns": 12 }
        }))
        .unwrap();
        let deferred = tokio::time::timeout(
            Duration::from_secs(5),
            service.dispatch(configure, 1, &output, json!(1), Bound::default()),
        )
        .await
        .expect("configure handed off without waiting on the held writer");
        assert_eq!(deferred.unwrap_err().code, "deferred");
        assert_eq!(
            service.writing.configuring.parked().collect::<Vec<_>>(),
            [1]
        );
        assert!(service.writing.configuring.contains("A"));
        // Does not head-of-line block recorded writes on `writing.lane`.
        assert!(service.writing.lane.is_empty());
        // An unrelated bot's read runs beside the held configure.
        let inspect = Command::Inspect {
            bot: "B".into(),
            bot_id: None,
        };
        let deferred = service
            .dispatch(inspect, 2, &output, json!("r"), Bound::default())
            .await
            .unwrap_err();
        assert_eq!(deferred.code, "deferred");
        let (asker, sent) = tokio::time::timeout(Duration::from_secs(5), service.lane.next())
            .await
            .expect("inspect answered beside the held configure")
            .unwrap();
        assert_eq!((asker.session, sent), (2, true));
        // Configure does not complete before its writer commit lands.
        let early = tokio::time::timeout(
            Duration::from_millis(50),
            service.writing.configuring.next(),
        );
        assert!(early.await.is_err(), "configure answered before its commit");
        gate.send(()).unwrap();
        held.await.unwrap();
        let (asker, bot, done) =
            tokio::time::timeout(Duration::from_secs(5), service.writing.configuring.next())
                .await
                .expect("configure landed once writer released")
                .unwrap();
        assert_eq!((asker.session, bot.as_str()), (1, "A"));
        assert!(service.writing.configuring.is_empty());
        assert!(!service.writing.configuring.contains("A"));
        let reply = service
            .finish_configure(done.unwrap(), Some(asker))
            .await
            .unwrap();
        assert_eq!(reply["bot"], "A");
        let after = store.read("inspect", |db| db.inspect("A")).await.unwrap();
        assert_eq!(after.instructions, "off-loop");
        assert_eq!(after.settings.note_turns, Some(12));
        drop(service);
        close(store, publications).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_pending_configure_that_lands_after_its_turn_ended_is_applied_in_answer_configured() {
        let dir = scratch("pending-configure-race");
        let (store, publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        // Start turn 1 in the store while leaving `service.active` empty,
        // matching a turn finishing while `configure` is in flight.
        running(&store, &["A".into()]).await;
        let turn = store
            .read("inspect", |db| db.inspect("A"))
            .await
            .unwrap()
            .running_turn
            .unwrap();
        let mut service = admitting(&store, 1024);
        let (output, _writer) = Output::stdout();
        let configure: Command = serde_json::from_value(json!({
            "op": "configure",
            "bot": "A",
            "instructions": "after-turn"
        }))
        .unwrap();
        let deferred = service
            .dispatch(configure, 1, &output, json!(1), Bound::default())
            .await;
        assert_eq!(deferred.unwrap_err().code, "deferred");
        let (asker, bot, done) = service.writing.configuring.next().await.unwrap();
        // `configure` saw the running turn and recorded `configure_pending`.
        assert!(matches!(
            &done,
            Ok(Configured::Applied { answer, .. }) if answer.get("configure_pending").is_some()
        ));
        // The turn commits its finish before `answer_configured` runs on the loop.
        store
            .op("finish", move |db| {
                turn::Finished::record(db, "A", turn, None, false)
            })
            .await
            .unwrap();
        let mut sessions = HashMap::from([(1u64, output.clone())]);
        answer_configured(&mut service, &mut sessions, false, asker, bot, done)
            .await
            .unwrap();
        let after = store.read("inspect", |db| db.inspect("A")).await.unwrap();
        assert_eq!(after.instructions, "after-turn");
        assert!(after.configure_pending.is_none());
        assert!(!service.kept.contains("A"));
        drop(service);
        close(store, publications).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_turn_ending_while_configure_is_in_flight_does_not_overwrite_the_newer_configure() {
        let dir = scratch("take-configure-vs-inflight");
        let (store, publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        running(&store, &["A".into()]).await;
        let turn = store
            .read("inspect", |db| db.inspect("A"))
            .await
            .unwrap()
            .running_turn
            .unwrap();
        let mut service = admitting(&store, 1024);
        let (output, _writer) = Output::stdout();
        // First configure during the running turn is kept as pending (`older`).
        service
            .configure(
                "A".into(),
                None,
                Configure {
                    instructions: Some("older".into()),
                    ..Configure::default()
                },
            )
            .await
            .unwrap();
        assert!(service.kept.contains("A"));
        // Hold the writer and send a newer client configure (`newer`) onto the
        // configuring lane, then finish the turn and invoke `take_configure`
        // while the newer configure is still in flight.
        let (held, gate) = hold(&store).await;
        let newer: Command = serde_json::from_value(json!({
            "op": "configure",
            "bot": "A",
            "instructions": "newer"
        }))
        .unwrap();
        let deferred = service
            .dispatch(newer, 1, &output, json!(1), Bound::default())
            .await;
        assert_eq!(deferred.unwrap_err().code, "deferred");
        assert!(service.writing.configuring.contains("A"));
        // `take_configure` must defer while the newer client configure is in flight.
        service.take_configure("A").await.unwrap();
        assert!(service.kept.contains("A"));
        // Release the writer and finish the turn before `answer_configured`.
        gate.send(()).unwrap();
        held.await.unwrap();
        let (asker, bot, done) = service.writing.configuring.next().await.unwrap();
        store
            .op("finish", move |db| {
                turn::Finished::record(db, "A", turn, None, false)
            })
            .await
            .unwrap();
        let mut sessions = HashMap::from([(1u64, output.clone())]);
        answer_configured(&mut service, &mut sessions, false, asker, bot, done)
            .await
            .unwrap();
        let after = store.read("inspect", |db| db.inspect("A")).await.unwrap();
        assert_eq!(after.instructions, "newer");
        assert!(after.configure_pending.is_none());
        assert!(!service.kept.contains("A"));
        drop(service);
        close(store, publications).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_step_decided_before_its_write_lands_is_checked_as_it_lands() {
        let dir = scratch("early-step");
        let (store, publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let mut service = admitting(&store, 1024);
        let (output, _writer) = Output::stdout();
        let stepping = |id: &str| Stepping {
            session: 1,
            output: output.clone(),
            request: json!(1),
            bot: "A".into(),
            turn: 1,
            id: id.into(),
            gone: false,
            checking: false,
            again: false,
            daemon: None,
        };
        let pending = |approval| {
            Some(Written::Stepped(Ok(Stepped {
                step: Step::Pending {
                    approval,
                    expires_ms: None,
                },
                notify: None,
                wake: false,
                lifted: None,
            })))
        };
        // Two steps on their way; a verdict for the first's approval comes
        // before it lands, while no waiting step claims it.
        service.writing.announcing = 2;
        service.check_steps(vec![41], false);
        assert!(service.step_checks.is_empty());
        let lifts = service.writing.lifts;
        let reply = service.written(Then::Stepped(Box::new(stepping("c/1")), lifts), pending(41));
        assert!(reply.is_none(), "a waiting step is answered once decided");
        assert!(service.stepping[&41].checking, "checked as it lands");
        // One that left before a pause was lifted is checked too.
        service.writing.lifts += 1;
        let reply = service.written(Then::Stepped(Box::new(stepping("c/2")), lifts), pending(42));
        assert!(reply.is_none());
        assert!(service.stepping[&42].checking);
        assert_eq!(service.writing.announcing, 0);
        assert!(service.writing.unclaimed.is_empty());
        // With nothing on its way, nothing is kept for later.
        service.check_steps(vec![43], false);
        assert!(service.writing.unclaimed.is_empty());
        service.writing.announcing = 1;
        let reply = service.written(
            Then::Stepped(Box::new(stepping("c/3")), service.writing.lifts),
            pending(43),
        );
        assert!(reply.is_none());
        assert!(!service.stepping[&43].checking, "nothing to check");
        while service.step_checks.join_next().await.is_some() {}
        drop(service);
        close(store, publications).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_request_that_ends_a_turn_or_stops_a_call_waits_for_the_writes_on_their_way() {
        let ends = |line: &str| serde_json::from_str::<Command>(line).unwrap().ends_turns();
        assert!(ends(r#"{"op":"interrupt","bot":"a","turn":1}"#));
        assert!(ends(r#"{"op":"stop_process","bot":"a","handle":"proc:1"}"#));
        assert!(ends(r#"{"op":"pause","reason":"r"}"#));
        assert!(!ends(r#"{"op":"resume"}"#));
        assert!(!ends(r#"{"op":"tool_calls","tag":"t"}"#));
        // They wait for every parked turn's claim on its way, a request
        // for one bot for that bot's, and a read or a wait for none.
        let seen = |line: &str| {
            let command = serde_json::from_str::<Command>(line).unwrap();
            command.turns_seen().map(|bots| bots.join(","))
        };
        assert_eq!(seen(r#"{"op":"interrupt","bot":"a","turn":1}"#), None);
        assert_eq!(seen(r#"{"op":"pause","reason":"r"}"#), None);
        assert_eq!(
            seen(r#"{"op":"submit","bot":"a","request_id":"r","prompt":"p"}"#),
            Some("a".into())
        );
        assert_eq!(seen(r#"{"op":"tool_calls","tag":"t"}"#), Some("".into()));
        assert_eq!(seen(r#"{"op":"wait","handles":["a/1"]}"#), Some("".into()));
    }

    #[tokio::test]
    async fn a_step_allowed_or_a_call_taken_as_the_daemon_stops_starts_nothing() {
        let dir = scratch("stopping-step");
        let (store, publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let mut service = admitting(&store, 1024);
        let (output, _writer) = Output::stdout();
        let stepping = || Stepping {
            session: 1,
            output: output.clone(),
            request: json!(1),
            bot: "A".into(),
            turn: 1,
            id: "c/1".into(),
            gone: false,
            checking: false,
            again: false,
            daemon: None,
        };
        let decided = |decision: &str| {
            Some(Written::Stepped(Ok(Stepped {
                step: Step::Decided(json!({"call_id":"c/1","decision":decision,"approvals":[]})),
                notify: None,
                wake: false,
                lifted: None,
            })))
        };
        let taken = || Some(Written::Value(Ok(json!({"call_id": "c"}))));
        // Landing with nothing holding the daemon, they are answered.
        service.writing.announcing = 1;
        let lifts = service.writing.lifts;
        let allowed = service.written(Then::Stepped(Box::new(stepping()), lifts), decided("allow"));
        assert_eq!(allowed.unwrap().unwrap()["decision"], "allow");
        assert_eq!(
            service.written(Then::Taken, taken()).unwrap().unwrap()["call_id"],
            "c"
        );
        // Stopped by a signal while they were on their way, nothing starts;
        // a denial is still told.
        (service.draining).store(true, std::sync::atomic::Ordering::Relaxed);
        service.writing.announcing = 2;
        let allowed = service.written(Then::Stepped(Box::new(stepping()), lifts), decided("allow"));
        assert_eq!(allowed.unwrap().unwrap_err().code, "daemon_draining");
        let denied = service.written(Then::Stepped(Box::new(stepping()), lifts), decided("deny"));
        assert_eq!(denied.unwrap().unwrap()["decision"], "deny");
        let refused = service.written(Then::Taken, taken()).unwrap().unwrap_err();
        assert_eq!(refused.code, "daemon_draining");
        drop(service);
        close(store, publications).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_resent_creation_is_answered_with_its_bot_and_writes_nothing() {
        let dir = scratch("admit-resend");
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let mut service = admitting(&store, 1024);
        let (output, _writer) = Output::stdout();
        let keyed = || {
            let mut command = create("A", &dir);
            if let Command::Create { request_id, .. } = &mut command {
                *request_id = Some("once".into());
            }
            command
        };
        let answers = requests(&mut service, vec![keyed(), keyed()], &output).await;
        let (first, again) = (
            answers[0].1.as_ref().unwrap(),
            answers[1].1.as_ref().unwrap(),
        );
        assert_eq!(
            (&first["duplicate"], &again["duplicate"]),
            (&json!(false), &json!(true))
        );
        assert_eq!((&first["bot_id"], &again["bot_id"]), (&json!(1), &json!(1)));
        let events = store.call(|db| db.events("A", 0, 10)).await.unwrap();
        assert_eq!(
            events["events"].as_array().unwrap().len(),
            1,
            "one created event"
        );
        let mut other = keyed();
        if let Command::Create { request_id, .. } = &mut other {
            *request_id = Some("bad key".into());
        }
        let refused = request(&mut service, other, &output).await.unwrap_err();
        assert_eq!(refused.code, "invalid_name");
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_steer_queued_behind_its_turns_start_arms_the_first_round() {
        let dir = scratch("admit-steer");
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let mut service = admitting(&store, 1024);
        let (output, _writer) = Output::stdout();
        let (held, gate) = hold(&store).await;
        let mut steer = submit("A", "r2");
        if let Command::Submit { delivery, .. } = &mut steer {
            *delivery = Some("steer".into());
        }
        for (index, command) in [create("A", &dir), submit("A", "r1"), steer]
            .into_iter()
            .enumerate()
        {
            let bytes = service.admission_sends(&command, &json!(index), 0);
            let deferred = service
                .dispatch(command, 0, &output, json!(index), bytes)
                .await;
            assert_eq!(deferred.unwrap_err().code, "deferred");
        }
        gate.send(()).unwrap();
        held.await.unwrap();
        assert!(service.settle().await.3.is_ok(), "created");
        let started = service.settle().await.3.unwrap();
        assert_eq!(started["status"], "running");
        // Nothing has run since the spawn: the turn has not absorbed yet.
        assert!(
            service.active["A"]
                .steers
                .load(std::sync::atomic::Ordering::Relaxed),
            "the steer committed with it is waiting at the first boundary"
        );
        let steered = service.settle().await.3.unwrap();
        assert_eq!(
            (steered["status"].as_str(), steered["duplicate"].as_bool()),
            (Some("queued"), Some(false))
        );
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_session_queues_no_more_admissions_than_its_output_can_take() {
        let dir = scratch("admit-room");
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let mut service = admitting(&store, 1024);
        // A client that has read nothing yet: its queue holds every reply.
        let (near, _far) = tokio::io::duplex(64);
        let output = Output::writer(near);
        let large = |bot: String| {
            let mut command = create(&bot, &dir);
            if let Command::Create {
                instructions,
                compaction_instructions,
                ..
            } = &mut command
            {
                *instructions = Some("i".repeat(64 * 1024));
                *compaction_instructions = Some("c".repeat(64 * 1024));
            }
            command
        };
        let mut queued = 0;
        while queued < ADMISSION_WINDOW {
            let command = large(format!("B{queued}"));
            let bytes = service.admission_sends(&command, &json!(queued), 1);
            if service.must_settle(Some(&command), 1, &output, bytes) {
                break;
            }
            let deferred = service
                .dispatch(command, 1, &output, json!(queued), bytes)
                .await;
            assert_eq!(deferred.unwrap_err().code, "deferred");
            queued += 1;
        }
        assert!(queued > 1, "replies that fit share the window");
        assert!(queued < ADMISSION_WINDOW, "the session's queue fills first");
        let elsewhere = Output::writer(tokio::io::sink());
        let command = large("Elsewhere".into());
        let bytes = service.admission_sends(&command, &json!(0), 2);
        assert!(
            !service.must_settle(Some(&command), 2, &elsewhere, bytes),
            "another session's admission still joins"
        );
        // Sent back to back, as the run loop sends them, every reply fits.
        while !service.admissions.is_empty() {
            let (_, output, id, result) = service.settle().await;
            output.try_respond(id, Ok(result.unwrap())).unwrap();
        }
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_session_following_a_bot_two_ways_has_room_for_both_events() {
        use tokio::io::AsyncBufReadExt;
        let dir = scratch("admit-follows");
        let (store, publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let mut service = admitting(&store, 1024);
        let publisher = tokio::spawn(publish(
            publications,
            service.hub.clone(),
            service.handles.clone(),
        ));
        let sink = Output::writer(tokio::io::sink());
        let names: Vec<String> = (0..ADMISSION_WINDOW).map(|n| format!("B{n}")).collect();
        let creates = || names.iter().map(|name| create(name, &dir)).collect();
        for (_, created) in requests(&mut service, creates(), &sink).await {
            created.unwrap();
        }
        // The session follows every bot, and each of these by name. Its
        // client reads until a marker, then stops, as a slow client would.
        let (near, far) = tokio::io::duplex(64);
        let output = Output::writer(near);
        let reader = tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(far).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                if line.contains("marker") {
                    break;
                }
            }
            lines
        });
        for name in std::iter::once(hub::ALL).chain(names.iter().map(String::as_str)) {
            let sub = service.hub.subscribe(name, 1, output.clone(), 0, None);
            replay(store.clone(), service.hub.clone(), name.to_owned(), sub)
                .await
                .unwrap();
        }
        // Deleting a bot keeps its followers for a bot of the same name.
        let deletes = names
            .iter()
            .map(|bot| Command::Delete {
                bot: bot.clone(),
                bot_id: None,
            })
            .collect();
        for (_, deleted) in requests(&mut service, deletes, &sink).await {
            deleted.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        output.try_send(json!({"marker": true})).unwrap();
        let _stalled = reader.await.unwrap();
        let mut queued = 0;
        while queued < names.len() {
            let command = create(&names[queued], &dir);
            let bound = service.admission_sends(&command, &json!(queued), 1);
            if service.must_settle(Some(&command), 1, &output, bound) {
                break;
            }
            let deferred = service
                .dispatch(command, 1, &output, json!(queued), bound)
                .await;
            assert_eq!(deferred.unwrap_err().code, "deferred");
            queued += 1;
        }
        assert!(queued > 1 && queued < names.len(), "{queued} queued");
        while !service.admissions.is_empty() {
            let (_, output, id, result) = service.settle().await;
            output.try_respond(id, Ok(result.unwrap())).unwrap();
        }
        // Both copies of each creation's event reach the queue.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !*output.subscribe_closed().borrow(),
            "{queued} replies and their events fit"
        );
        publisher.abort();
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn answered_admissions_keep_room_for_events_not_yet_published() {
        use tokio::io::AsyncBufReadExt;
        let dir = scratch("admit-unpublished");
        let (store, publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let mut service = admitting(&store, 1024);
        // The session follows every bot. Its client reads until a marker,
        // then stops, as a slow client would.
        let (near, far) = tokio::io::duplex(64);
        let output = Output::writer(near);
        let reader = tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(far).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                if line.contains("marker") {
                    break;
                }
            }
            lines
        });
        let sub = service.hub.subscribe(hub::ALL, 1, output.clone(), 0, None);
        replay(store.clone(), service.hub.clone(), hub::ALL.to_owned(), sub)
            .await
            .unwrap();
        output.try_send(json!({"marker": true})).unwrap();
        let _stalled = reader.await.unwrap();
        // Two windows are answered before the publisher runs: the second
        // must leave room for the first one's events.
        let names: Vec<String> = (0..2 * ADMISSION_WINDOW).map(|n| format!("B{n}")).collect();
        let mut queued = 0;
        let mut windows = Vec::new();
        for most in [ADMISSION_WINDOW / 2, ADMISSION_WINDOW] {
            let first = queued;
            while queued < names.len() && queued - first < most {
                let command = create(&names[queued], &dir);
                let bound = service.admission_sends(&command, &json!(queued), 1);
                if service.must_settle(Some(&command), 1, &output, bound) {
                    break;
                }
                let deferred = service
                    .dispatch(command, 1, &output, json!(queued), bound)
                    .await;
                assert_eq!(deferred.unwrap_err().code, "deferred");
                queued += 1;
            }
            windows.push(queued - first);
            while !service.admissions.is_empty() {
                let (_, output, id, result) = service.settle().await;
                output.try_respond(id, Ok(result.unwrap())).unwrap();
            }
        }
        let publisher = tokio::spawn(publish(
            publications,
            service.hub.clone(),
            service.handles.clone(),
        ));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !*output.subscribe_closed().borrow(),
            "windows of {windows:?} fit with their events"
        );
        assert!(windows[1] > 1, "{windows:?}");
        // Published events no longer hold room.
        assert_eq!(service.hub.published(), queued as i64);
        let (_, output, id, result) = {
            let command = create("Late", &dir);
            let bound = service.admission_sends(&command, &json!("late"), 1);
            let deferred = service
                .dispatch(command, 1, &output, json!("late"), bound)
                .await;
            assert_eq!(deferred.unwrap_err().code, "deferred");
            service.settle().await
        };
        output.try_respond(id, Ok(result.unwrap())).unwrap();
        assert_eq!(service.unpublished.len(), 1, "only the late event waits");
        publisher.abort();
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_cancelled_replay_keeps_its_seat_until_its_read_is_done() {
        let dir = scratch("replay-seat");
        let (store, _publications) = Store::open_with(&dir.join("state.sqlite"), 1)
            .await
            .unwrap();
        let seats = Arc::new(lane::Seats::new(1));
        let hub = Hub::default().with_page_seats(seats.clone());
        let free = seats.free();
        // The one reader is busy, so the replay's page waits in its queue.
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let busy = tokio::spawn({
            let store = store.clone();
            async move {
                store
                    .read("busy", move |_| {
                        let _ = gate.recv();
                        Ok(())
                    })
                    .await
            }
        });
        let sub = hub.subscribe(hub::ALL, 1, Output::writer(tokio::io::sink()), 0, None);
        let paging = tokio::spawn(replay(store.clone(), hub.clone(), hub::ALL.to_owned(), sub));
        while seats.free() == free {
            tokio::task::yield_now().await;
        }
        paging.abort();
        let _ = paging.await;
        // The read it queued still runs on the reader: its seat is still held.
        assert_eq!(seats.free(), free - 1);
        release.send(()).unwrap();
        busy.await.unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while seats.free() < free {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the read's end frees its seat");
    }

    #[tokio::test]
    async fn a_follower_full_at_the_boundary_gets_its_marker_once_it_reads() {
        use tokio::io::AsyncBufReadExt;
        let dir = scratch("replay-full-boundary");
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let hub = Hub::default();
        // The follower reads nothing yet, and what is queued for it already
        // fills its output: a marker that could not wait would close it.
        let (near, far) = tokio::io::duplex(4096);
        let output = Output::writer(near);
        let pad = json!({"event": "pad", "text": "x".repeat(60_000)});
        let mut queued = 0;
        while output.try_send(pad.clone()).is_ok() {
            queued += 1;
        }
        // Then down to the last few bytes, too few for a marker.
        while output.try_send(json!({"e": 1})).is_ok() {
            queued += 1;
        }
        let closed = output.subscribe_closed();
        let sub = hub.subscribe(hub::ALL, 1, output.clone(), 0, None);
        let paging = tokio::spawn(replay(store.clone(), hub.clone(), hub::ALL.to_owned(), sub));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !*closed.borrow(),
            "a full follower waits for room at the boundary"
        );
        let mut lines = tokio::io::BufReader::new(far).lines();
        for _ in 0..queued {
            lines.next_line().await.unwrap().unwrap();
        }
        let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let marker: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(marker["event"], "follow_live");
        paging.await.unwrap().unwrap();
        assert!(!*closed.borrow());
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_delayed_deletion_never_follows_a_replacement() {
        use tokio::io::AsyncBufReadExt;
        let dir = scratch("delete-recreate");
        let (store, publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let mut service = admitting(&store, 1);
        let hub = service.hub.clone();
        let (near, far) = tokio::io::duplex(1 << 16);
        let output = Output::writer(near);
        let sink = Output::writer(tokio::io::sink());
        let follow = async |name: &str| {
            let sub = hub.subscribe(name, 1, output.clone(), 0, None);
            replay(store.clone(), hub.clone(), name.to_owned(), sub)
                .await
                .unwrap();
        };
        // The fleet follows live. The publisher has not yet started.
        follow("*").await;
        let first = request(&mut service, create("Bob", &dir), &sink)
            .await
            .unwrap();
        let old = first["bot_id"].as_i64().unwrap();
        delete_pieces(
            store.clone(),
            service.providers.clone(),
            service.registry.daemon().clone(),
            "Bob".into(),
            old,
            None,
        )
        .await
        .unwrap();
        let second = request(&mut service, create("Bob", &dir), &sink)
            .await
            .unwrap();
        // A second follow has already replayed the new identity by the
        // time the publisher sends the old one's deletion.
        follow("B*").await;
        let last = store.op("last", |db| db.last_event_id()).await.unwrap();
        let publisher = tokio::spawn(publish(publications, hub.clone(), service.handles.clone()));
        tokio::time::timeout(Duration::from_secs(5), hub.published_through(last))
            .await
            .unwrap();
        output.try_send(json!({"marker":true})).unwrap();
        let mut lines = tokio::io::BufReader::new(far).lines();
        let mut fleet = Vec::new();
        let mut pattern = Vec::new();
        while let Some(line) = lines.next_line().await.unwrap() {
            let event: Value = serde_json::from_str(&line).unwrap();
            if event["marker"] == true {
                break;
            }
            let record = match event["event"].as_str() {
                Some("created") => ("created", event["data"]["bot_id"].clone()),
                Some("deleted") => ("deleted", event["bot_id"].clone()),
                _ => continue,
            };
            if event["following"] == "B*" {
                pattern.push(record);
            } else {
                fleet.push(record);
            }
        }
        let new = ("created", second["bot_id"].clone());
        assert_eq!(
            fleet,
            [
                ("created", json!(old)),
                ("deleted", json!(old)),
                new.clone()
            ]
        );
        assert_eq!(pattern, [new]);
        publisher.abort();
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_replay_racing_new_events_delivers_each_once_in_order() {
        use tokio::io::AsyncBufReadExt;
        let dir = scratch("replay-race");
        let (store, publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let mut service = admitting(&store, 1024);
        let publisher = tokio::spawn(publish(
            publications,
            service.hub.clone(),
            service.handles.clone(),
        ));
        let output = Output::writer(tokio::io::sink());
        let mut made = 0;
        let mut make = async |service: &mut Service, count: usize| {
            for _ in 0..count {
                let command = create(&format!("B{made}"), &dir);
                made += 1;
                let bound = service.admission_sends(&command, &json!(made), 1);
                let deferred = service
                    .dispatch(command, 1, &output, json!(made), bound)
                    .await;
                assert_eq!(deferred.unwrap_err().code, "deferred");
                while !service.admissions.is_empty() {
                    let (_, _, _, result) = service.settle().await;
                    result.unwrap();
                }
            }
        };
        // History to page through, then a follower that pages it while
        // more events commit and publish.
        make(&mut service, 600).await;
        let (near, far) = tokio::io::duplex(1 << 20);
        let follower = Output::writer(near);
        let sub = service
            .hub
            .subscribe(hub::ALL, 2, follower.clone(), 0, None);
        let paging = tokio::spawn(replay(
            store.clone(),
            service.hub.clone(),
            hub::ALL.to_owned(),
            sub,
        ));
        make(&mut service, 400).await;
        paging.await.unwrap().unwrap();
        let last = store
            .op("last", |db| db.cursor_since(i64::MAX))
            .await
            .unwrap();
        service.hub.published_through(last).await;
        let mut lines = tokio::io::BufReader::new(far).lines();
        let mut cursors = Vec::new();
        let mut live = 0;
        let (mut boundary, mut replayed) = (None, 0);
        while let Ok(Ok(Some(line))) =
            tokio::time::timeout(Duration::from_secs(5), lines.next_line()).await
        {
            let event: Value = serde_json::from_str(&line).unwrap();
            match event["cursor"].as_i64() {
                _ if event["event"] == "follow_live" => {
                    live += 1;
                    boundary = event["cursor"].as_i64();
                    replayed = cursors.len();
                }
                Some(cursor) => cursors.push(cursor),
                None => {}
            }
            if live == 1 && cursors.last() == Some(&last) {
                break;
            }
        }
        assert_eq!(live, 1);
        assert!(last >= 1000, "{last}");
        let expected: Vec<i64> = (1..=last).collect();
        assert_eq!(cursors, expected, "every event once, in order");
        // The marker parts replay from live: no live event comes before it.
        let boundary = boundary.unwrap();
        assert!(
            cursors[..replayed].iter().all(|&c| c <= boundary),
            "{boundary}"
        );
        assert!(
            cursors[replayed..].iter().all(|&c| c > boundary),
            "{boundary}"
        );
        publisher.abort();
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_follow_still_replaying_keeps_room_for_published_events() {
        let dir = scratch("admit-replaying");
        let (store, publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let mut service = admitting(&store, 1024);
        // The session follows every bot, but its replay has not caught up:
        // the publisher passes it by.
        let output = Output::writer(tokio::io::sink());
        let sub = service.hub.subscribe(hub::ALL, 1, output.clone(), 0, None);
        let command = create("Bob", &dir);
        let bound = service.admission_sends(&command, &json!(0), 1);
        assert_eq!(bound.events.packets, 1);
        let deferred = service.dispatch(command, 1, &output, json!(0), bound).await;
        assert_eq!(deferred.unwrap_err().code, "deferred");
        let (_, _, _, result) = service.settle().await;
        result.unwrap();
        let cursor = service.unpublished.back().unwrap().cursor;
        let publisher = tokio::spawn(publish(
            publications,
            service.hub.clone(),
            service.handles.clone(),
        ));
        service.hub.published_through(cursor).await;
        assert_eq!(
            service.pending_events(1).count(),
            1,
            "published, but the replay has not delivered it"
        );
        // Once the replay reaches it, the event holds no room.
        replay(store.clone(), service.hub.clone(), hub::ALL.to_owned(), sub)
            .await
            .unwrap();
        assert_eq!(service.pending_events(1).count(), 0);
        publisher.abort();
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn an_admission_after_a_window_waits_for_that_windows_events() {
        use tokio::io::AsyncBufReadExt;
        let dir = scratch("admit-after-window");
        let (store, publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let mut service = admitting(&store, 1024);
        let (near, far) = tokio::io::duplex(64);
        let output = Output::writer(near);
        let reader = tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(far).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                if line.contains("marker") {
                    break;
                }
            }
            lines
        });
        let sub = service.hub.subscribe(hub::ALL, 1, output.clone(), 0, None);
        replay(store.clone(), service.hub.clone(), hub::ALL.to_owned(), sub)
            .await
            .unwrap();
        output.try_send(json!({"marker": true})).unwrap();
        let _stalled = reader.await.unwrap();
        // A window is answered before the publisher runs.
        let window = ADMISSION_WINDOW / 2;
        for n in 0..window {
            let command = create(&format!("B{n}"), &dir);
            let bound = service.admission_sends(&command, &json!(n), 1);
            assert!(!service.must_settle(Some(&command), 1, &output, bound));
            let deferred = service.dispatch(command, 1, &output, json!(n), bound).await;
            assert_eq!(deferred.unwrap_err().code, "deferred");
        }
        while !service.admissions.is_empty() {
            let (_, output, id, result) = service.settle().await;
            output.try_respond(id, Ok(result.unwrap())).unwrap();
        }
        // Other traffic leaves exactly the room those events need.
        let next = create("Next", &dir);
        let bound = service.admission_sends(&next, &json!("next"), 1);
        assert_eq!(
            service.awaits_publication(Some(&next), 1, &output, bound),
            None,
            "the window's events and the next admission fit"
        );
        let need = (service.pending_events(1))
            .fold(bound.total(), |sum, events| sum + events.events)
            .cost();
        while output.room() >= need {
            output.try_send(json!({"filler": true})).unwrap();
        }
        let newest = service.awaits_publication(Some(&next), 1, &output, bound);
        assert_eq!(newest, Some(window as i64), "the next admission waits");
        // So does a fork that carries its first message.
        let fork: Command = serde_json::from_value(json!({"op": "fork", "source": "B0",
            "bot": "B0.ask", "submit": {"request_id": "q", "prompt": "p", "delivery": "steer"}}))
        .unwrap();
        let forked = service.admission_sends(&fork, &json!("fork"), 1);
        assert_eq!(
            service.awaits_publication(Some(&fork), 1, &output, forked),
            newest,
            "a fork with a message waits too"
        );
        assert_eq!(
            service.awaits_publication(Some(&Command::Stats), 1, &output, Bound::default()),
            None,
            "only admissions wait"
        );
        let publisher = tokio::spawn(publish(
            publications,
            service.hub.clone(),
            service.handles.clone(),
        ));
        tokio::time::timeout(
            Duration::from_secs(1),
            service.hub.published_through(newest.unwrap()),
        )
        .await
        .unwrap();
        assert!(!*output.subscribe_closed().borrow(), "the events fit");
        assert_eq!(
            service.awaits_publication(Some(&next), 1, &output, bound),
            None
        );
        publisher.abort();
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn admission_bounds_cover_a_reply_and_its_event() {
        let dir = scratch("admission-bound");
        let (store, mut publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let mut service = admitting(&store, 1024);
        let output = Output::writer(tokio::io::sink());
        // Every character here is escaped in JSON, or longer than one byte.
        let awkward = "\"\\\u{1}\n/é".repeat(1000);
        let id = json!("\u{1}".repeat(128));
        let mut child = create("Child", &dir);
        let mut create = create("Bot", &dir);
        if let Command::Create {
            model,
            instructions,
            effort,
            compaction_instructions,
            compaction_model,
            ..
        } = &mut create
        {
            *model = Some(format!("openai/{}", "\u{1}".repeat(256)));
            *instructions = Some(awkward.clone());
            *effort = Some("high".into());
            *compaction_instructions = Some(awkward);
            *compaction_model = Some("openai/synthetic".into());
        }
        // Command rules as large as a bot may be given, escaped in JSON.
        if let Command::Create { settings, .. } = &mut create {
            let why = "\u{1}".repeat((RULES_JSON - 200) / 6);
            settings.rules = Some(
                serde_json::from_value(json!({"prefix_rules": [
                    {"pattern": ["rm"], "decision": "forbidden", "justification": why}]}))
                .unwrap(),
            );
        }
        // Its sockets as many as it may name, each escaped in JSON, where a
        // sandbox can run.
        if agent_runtime::sandbox::available().is_ok()
            && let Command::Create { settings, .. } = &mut create
        {
            settings.sandbox = Some(agent_runtime::sandbox::Mode::ReadOnly);
            settings.unix_sockets = (0..64)
                .map(|i| format!("/{i}{}", "\u{1}".repeat(80)))
                .collect();
        }
        // A creator carrying every gate a bot may, each at its limits, which
        // the command creating its child does not show.
        let tools = ["echo".to_owned()];
        // And following three sets, each as large as a list may be,
        // escaped in JSON, which its child takes without naming them.
        let named: Vec<String> = (0..3).map(|i| format!("{i}{}", "s".repeat(63))).collect();
        // Then sets no one holds, as many as a choice may name, which it
        // shows twice: as it chose them and as missing.
        let mut chosen = named.clone();
        for n in 0.. {
            chosen.push(format!("m{n:063}"));
            if serde_json::to_vec(&json!({ "sets": chosen }))
                .unwrap()
                .len()
                > DECLARED_BYTES
            {
                chosen.pop();
                break;
            }
        }
        let parent = store
            .call(move |db| {
                for set in &named {
                    let mut tools = Vec::new();
                    for n in 0.. {
                        let tool: agent_runtime::tools::Declared = serde_json::from_value(
                            json!({"name": format!("t{n}"), "description": "\u{1}".repeat(1000),
                                "parameters": {"type": "object"}}),
                        )
                        .unwrap();
                        tools.push(tool);
                        if serde_json::to_vec(&tools).unwrap().len() > DECLARED_BYTES {
                            tools.pop();
                            break;
                        }
                    }
                    let list = agent_runtime::tools::ToolList::new(tools).unwrap();
                    db.declare_set(set, &list, true).unwrap();
                }
                let mut creator: Option<Bot> = None;
                for i in 0..MAX_GATES {
                    // Sets named by its gates, as many as they may take
                    // together, none of them held.
                    let gate = Gate {
                        tag: format!("{i}{}", "t".repeat(127)),
                        tools: tools.to_vec(),
                        sets: (0..120).map(|n| format!("g{i}{n:062}")).collect(),
                        expire_ms: Some(86_400_000),
                    };
                    let (bot, _) = db.create(
                        &format!("G{i}"),
                        None,
                        Binding {
                            provider: "openai",
                            family: Family::Responses,
                            model: "synthetic",
                            instructions: "",
                            effort: None,
                            budget_tokens: None,
                            budget_counts: Default::default(),
                            tools: &tools,
                            created_by: creator.as_ref().map(|c| c.name.as_str()),
                            created_by_id: creator.as_ref().map(|c| c.bot_id),
                            compaction_instructions: None,
                            compaction_model: None,
                            fallback: None,
                            gate: Some(&gate),
                            settings: Default::default(),
                            declared: None,
                            sets: (i == 0).then_some(chosen.as_slice()),
                            select: None,
                            request_id: None,
                            starts_line: false,
                            profile: None,
                            metadata: None,
                        },
                    )?;
                    creator = Some(bot);
                }
                Ok(creator.unwrap())
            })
            .await
            .unwrap();
        assert_eq!(parent.gates.len(), MAX_GATES);
        if let Command::Create {
            workspace,
            tools,
            created_by,
            created_by_id,
            ..
        } = &mut child
        {
            *workspace = None;
            *tools = Some(vec!["echo".into()]);
            *created_by = Some(parent.name);
            *created_by_id = Some(parent.bot_id);
        }
        for command in [create, submit("Bot", "r1"), child] {
            let bound = admission_bound(&command, &id, 1, store.sets().bytes());
            let (Command::Create { bot, .. } | Command::Submit { bot, .. }) = &command else {
                unreachable!()
            };
            let bot = bot.clone();
            assert!(!service.must_settle(Some(&command), 0, &output, bound));
            let deferred = service
                .dispatch(command, 0, &output, id.clone(), bound)
                .await;
            assert_eq!(deferred.unwrap_err().code, "deferred");
            let (_, _, _, result) = service.settle().await;
            let reply = json!({"id": id, "result": result.unwrap()});
            if reply["result"]["name"] == "Bot" && agent_runtime::sandbox::available().is_ok() {
                let sockets = &reply["result"]["settings"]["unix_sockets"];
                assert_eq!(sockets.as_array().map(Vec::len), Some(64));
            }
            let event = loop {
                // The gated creators' own events come first.
                if let Publication::Event(entry) = publications.recv().await.unwrap()
                    && entry["bot"] == bot.as_str()
                    && matches!(
                        entry["event"].as_str(),
                        Some("created" | "accepted" | "queued")
                    )
                {
                    break entry;
                }
            };
            // Each is a line: its JSON and a newline.
            let replied = output::encoded_len(&reply).unwrap() + 1;
            let published = output::encoded_len(&event).unwrap() + 1;
            assert!(
                replied <= bound.reply.bytes && published <= bound.events.bytes,
                "{replied} and {published} bytes sent, {} and {} promised",
                bound.reply.bytes,
                bound.events.bytes
            );
            assert_eq!((bound.reply.packets, bound.events.packets), (1, 1));
        }
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn admissions_at_the_limit_answer_as_one_at_a_time_would() {
        let dir = scratch("admit-limit");
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let mut service = admitting(&store, 2);
        let (output, _writer) = Output::stdout();
        let created = requests(
            &mut service,
            ["A", "B", "C"]
                .iter()
                .map(|bot| create(bot, &dir))
                .collect(),
            &output,
        )
        .await;
        assert!(created.iter().all(|(_, result)| result.is_ok()));
        // Two slots: the retry promised one it does not take, so B still
        // starts, and only C finds the daemon full.
        let answers = requests(
            &mut service,
            vec![
                submit("A", "r1"),
                submit("A", "r1"),
                submit("B", "r1"),
                submit("C", "r1"),
            ],
            &output,
        )
        .await;
        let results: Vec<_> = answers
            .iter()
            .map(|(_, result)| match result {
                Ok(started) => format!("{} {}", started["status"], started["duplicate"]),
                Err(error) => error.code.clone(),
            })
            .collect();
        assert_eq!(
            results,
            [
                "\"running\" false",
                "\"running\" true",
                "\"running\" false",
                "active_agent_limit"
            ]
        );
        let mut active: Vec<_> = service.active.keys().cloned().collect();
        active.sort();
        assert_eq!(active, ["A", "B"]);
        assert_eq!(service.reserved, 0);
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_lost_group_commit_fails_its_admissions_and_starts_nothing() {
        let dir = scratch("admit-lost");
        let path = dir.join("state.sqlite");
        let (store, _publications) = Store::open(&path).await.unwrap();
        let mut service = admitting(&store, 1024);
        let (output, _writer) = Output::stdout();
        let created = requests(
            &mut service,
            vec![create("Alice", &dir), create("Bob", &dir)],
            &output,
        )
        .await;
        assert!(created.iter().all(|(_, result)| result.is_ok()));
        // Bob's turn leaves a dangling deferred reference, so the group's
        // COMMIT fails the way a full disk fails it: every job is lost.
        let lose = |install: bool| {
            rusqlite::Connection::open(&path)
                .unwrap()
                .execute_batch(if install {
                    "CREATE TABLE parent(id INTEGER PRIMARY KEY);
                     CREATE TABLE child(parent INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);
                     CREATE TRIGGER lose_commit AFTER INSERT ON turns WHEN NEW.bot='Bob'
                     BEGIN INSERT INTO child VALUES (1); END;"
                } else {
                    "DROP TRIGGER lose_commit;"
                })
                .unwrap()
        };
        lose(true);
        let (held, gate) = hold(&store).await;
        for (index, bot) in ["Alice", "Bob"].into_iter().enumerate() {
            let deferred = service
                .dispatch(
                    submit(bot, "r1"),
                    0,
                    &output,
                    json!(index),
                    Bound::default(),
                )
                .await;
            assert_eq!(deferred.unwrap_err().code, "deferred");
        }
        assert_eq!(service.reserved, 2);
        gate.send(()).unwrap();
        assert_eq!(held.await.unwrap_err().code, "storage_error");
        for _ in 0..2 {
            let (_, _, _, result) = service.settle().await;
            assert_eq!(result.unwrap_err().code, "storage_error");
        }
        assert!(service.active.is_empty(), "no lost admission starts a turn");
        assert_eq!(service.reserved, 0, "their slots are free again");
        // Nothing of the lost group is durable: the retry is new work.
        lose(false);
        let retry = request(&mut service, submit("Alice", "r1"), &output)
            .await
            .unwrap();
        assert_eq!(retry["duplicate"], false);
        assert_eq!(retry["status"], "running");
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn an_interrupt_waits_for_the_admission_before_it() {
        let dir = scratch("admit-interrupt");
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let mut service = admitting(&store, 1024);
        let (output, _writer) = Output::stdout();
        // The store is fresh, so the submission's turn is the first.
        let answers = requests(
            &mut service,
            vec![
                create("A", &dir),
                submit("A", "r1"),
                Command::Interrupt {
                    bot: "A".into(),
                    turn: Some(1),
                },
            ],
            &output,
        )
        .await;
        assert_eq!(answers[1].1.as_ref().unwrap()["turn"], 1);
        let interrupted = answers[2].1.as_ref().unwrap();
        assert_eq!(interrupted["interrupt_requested"], true);
        assert_eq!(
            interrupted["status"], "running",
            "it reached the started task, not a durable row behind its back"
        );
        let (bot, turn, task, exit) = service.jobs.join_next().await.unwrap().unwrap();
        service.complete(bot, turn, task, exit).await.unwrap();
        let status = store.call(|db| db.turn_status("A", 1)).await.unwrap();
        assert_eq!(status, "interrupted");
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Bob with one turn parked on a `wait` for a process that never ends.
    async fn parked_on_wait(store: &Store) -> i64 {
        let turn = running(store, &["Bob".into()]).await[0].1;
        store
            .call(move |db| {
                let call = agent_runtime::provider::ToolCall {
                    custom: false,
                    name: "wait".into(),
                    call_id: "wait-1".into(),
                    arguments: r#"{"handles":["proc:1"]}"#.into(),
                    links: Default::default(),
                };
                let item = serde_json::to_vec(&json!({"type":"function_call","name":call.name,
                "call_id":call.call_id,"arguments":call.arguments}))?
                .into();
                db.append(turn, vec![item], std::slice::from_ref(&call), None)?;
                db.tool_start(turn, &call, false, false)?;
                db.suspend(
                    turn,
                    &call.call_id,
                    &["proc:1".into()],
                    None,
                    false,
                    &[],
                    None,
                    None,
                    None,
                )
                .map(|_| ())
            })
            .await
            .unwrap();
        turn
    }

    /// Turns held three hours on an AWS sign-in all go on within a minute of
    /// it, each keeping when its hold began, with another account still
    /// signed out. A look asks the AWS CLI once an account, and keys that
    /// work wake the held turns once.
    #[tokio::test]
    async fn turns_held_on_an_aws_sign_in_go_on_within_a_minute_of_it() {
        use agent_runtime::provider::aws::Aws;
        let dir = scratch("sign-in");
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let aws = dir.join("aws").display().to_string();
        // The AWS CLI: a profile's keys are the file of its name, if any.
        let script = format!(
            "cat > '{aws}' <<'EOF' && chmod 755 '{aws}'\n#!/bin/sh\n\
             echo \"$6\" >> '{0}/calls'\ncat \"{0}/$6\" 2>/dev/null || {{ echo expired >&2; exit 255; }}\nEOF",
            dir.display()
        );
        let mut made = std::process::Command::new("sh");
        assert!(made.args(["-c", &script]).status().unwrap().success());
        let sign_in = |profile: &str, key: &str| {
            let keys = json!({"Version":1,"AccessKeyId":key,"SecretAccessKey":"synthetic"});
            std::fs::write(dir.join(profile), keys.to_string()).unwrap();
        };
        let calls = || {
            let calls = std::fs::read_to_string(dir.join("calls")).unwrap_or_default();
            let _ = std::fs::remove_file(dir.join("calls"));
            let mut calls: Vec<String> = calls.lines().map(str::to_owned).collect();
            calls.sort();
            calls
        };
        let signer = |service: &str, profile: &str| {
            let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap());
            let env = vec![("PATH".to_owned(), path)];
            Arc::new(Aws::new(
                "us-east-1".into(),
                service,
                Some(profile),
                None,
                env,
            ))
        };
        // One account through Runtime and Mantle, Claude and GPT, and
        // another account beside it.
        let signers = [
            signer("bedrock", "work"),
            signer("bedrock-mantle", "work"),
            signer("bedrock", "other"),
        ];
        let transport = Transport::new(64, 1).unwrap();
        let bound = |at: usize, family, url: &str| {
            Provider::new(transport.clone(), family, url, None)
                .unwrap()
                .with_aws(signers[at].clone())
                .unwrap()
        };
        let runtime = "https://bedrock-runtime.us-east-1.amazonaws.com/anthropic/v1";
        let mantle = "https://bedrock-mantle.us-east-1.api.aws/openai/v1";
        let claude = Provider::over(vec![
            ("claude@work".into(), bound(0, Family::Anthropic, runtime)),
            ("claude@other".into(), bound(2, Family::Anthropic, runtime)),
        ]);
        let mut service = bare_service(&store);
        service.providers = Arc::new(HashMap::from([
            ("claude".into(), claude.unwrap()),
            ("gpt".into(), bound(1, Family::Responses, mantle)),
        ]));
        for signer in &signers {
            signer.current().await.unwrap_err();
        }
        calls();

        let turns = running(&store, &["Ann".into(), "Bob".into(), "Cat".into()]).await;
        let (since, later) = (now_ms() - 3 * 3_600_000, now_ms() + 3_600_000);
        let hold = |turn: i64| {
            let blocked = agent_runtime::store::Blocked {
                code: "provider_aws_credentials_unavailable".into(),
                detail: Some("expired".into()),
                since_ms: since,
            };
            store.call(move |db| {
                db.suspend_paced(
                    turn,
                    later,
                    1,
                    0,
                    0,
                    0,
                    0,
                    false,
                    None,
                    None,
                    None,
                    None,
                    Some(blocked),
                    None,
                    None,
                    (false, None, None),
                    false,
                )
            })
        };
        let held = || {
            Ok(Reaped::Paced {
                at: later,
                held: Some("provider_aws_credentials_unavailable".into()),
                steer: None,
            })
        };
        service.next_task = 3;
        for (task, (bot, turn)) in (1..).zip(&turns) {
            hold(*turn).await.unwrap();
            service
                .complete(bot.clone(), *turn, task, held())
                .await
                .unwrap();
        }
        assert_eq!(service.wakes.next(), Some(later));

        // Whether a sign-in is back by the end of the next minute's look.
        async fn a_minute(service: &mut Service) -> bool {
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(60)).await;
            tokio::time::resume();
            let looks = (service.sign_ins).back(&service.store, &service.providers);
            let back = tokio::time::timeout(Duration::from_secs(3), looks).await;
            back.is_ok()
        }
        // Still signed out: one run an account, and nothing wakes.
        assert!(!a_minute(&mut service).await);
        assert_eq!(calls(), ["other", "work"]);
        assert_eq!(service.wakes.next(), Some(later));

        sign_in("work", "NEW");
        assert!(a_minute(&mut service).await);
        assert_eq!(calls(), ["other", "work"]);
        service.signed_in().await.unwrap();
        for _ in &turns {
            let (_, turn, _) = service.wakes.pop().unwrap();
            assert!(turns.iter().any(|(_, held)| *held == turn));
        }
        assert_eq!(service.wakes.next(), None);
        let since_ms = |held: Value| held["held"][0]["blocked"]["since_ms"].clone();
        let page = store.read("held", |db| db.held(0, 1, None)).await.unwrap();
        assert_eq!(since_ms(page), since);

        // A turn whose try failed before the sign-in, and lands after it,
        // goes at once; one tried since waits, as on the account still out,
        // whose looks go on without waking the rest again.
        let (bot, turn) = &turns[0];
        service
            .complete(bot.clone(), *turn, 3, held())
            .await
            .unwrap();
        assert!(service.wakes.pop().is_some());
        service.next_task = 4;
        service
            .complete(bot.clone(), *turn, 4, held())
            .await
            .unwrap();
        assert_eq!(service.wakes.next(), Some(later));
        assert!(!a_minute(&mut service).await);
        assert_eq!(calls(), ["other"]);

        // No turn held on one any more: nothing is asked.
        rusqlite::Connection::open(dir.join("state.sqlite"))
            .unwrap()
            .execute_batch("UPDATE turns SET status='failed'")
            .unwrap();
        assert!(!a_minute(&mut service).await);
        assert_eq!(calls(), Vec::<String>::new());
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Bob with one turn parked on the verdict for a gated `shell` call,
    /// which the store holds as allowed.
    async fn parked_on_verdict(store: &Store) -> i64 {
        store
            .call(|db| {
                let tools = ["shell".to_owned()];
                let gate = agent_runtime::store::Gate {
                    tag: "manual".into(),
                    tools: tools.to_vec(),
                    sets: Vec::new(),
                    expire_ms: None,
                };
                db.create(
                    "Bob",
                    Some("/synthetic"),
                    Binding {
                        provider: "openai",
                        family: Family::Responses,
                        model: "synthetic",
                        instructions: "",
                        effort: None,
                        budget_tokens: None,
                        budget_counts: Default::default(),
                        tools: &tools,
                        created_by: None,
                        created_by_id: None,
                        compaction_instructions: None,
                        compaction_model: None,
                        fallback: None,
                        gate: Some(&gate),
                        settings: Default::default(),
                        declared: None,
                        sets: None,
                        select: None,
                        request_id: None,
                        starts_line: false,
                        profile: None,
                        metadata: None,
                    },
                )?;
                let turn = db
                    .begin(
                        "Bob",
                        "first",
                        "work",
                        true,
                        &TurnOptions::default(),
                        |_, _| Ok(()),
                    )?
                    .turn;
                let call = agent_runtime::provider::ToolCall {
                    custom: false,
                    name: "shell".into(),
                    call_id: "shell-1".into(),
                    arguments: r#"{"command":"true"}"#.into(),
                    links: Default::default(),
                };
                let item = serde_json::to_vec(&json!({"type":"function_call","name":call.name,
                "call_id":call.call_id,"arguments":call.arguments}))?
                .into();
                db.append(turn, vec![item], std::slice::from_ref(&call), None)?;
                db.suspend_approval(turn, std::slice::from_ref(&call), now_ms(), None, None, &[])?;
                let answered = db.answer(agent_runtime::store::Decision {
                    bot: "Bob",
                    turn,
                    call_id: "shell-1",
                    request: 1,
                    tag: None,
                    allow: true,
                    unreviewed: false,
                    reason: None,
                    by: Some("test"),
                    leased: false,
                })?;
                assert!(answered.resume);
                Ok(turn)
            })
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_lost_verdict_wake_up_is_retried_until_the_turn_resumes() {
        let dir = scratch("lost-verdict-wake");
        let path = dir.join("state.sqlite");
        let (store, _publications) = Store::open(&path).await.unwrap();
        let turn = parked_on_verdict(&store).await;
        let mut service = bare_service(&store);
        service.registry = Registry::new("shell").unwrap();
        // The answer committed, but the claim that resumes the turn is lost.
        lose_bobs_status_changes(&path, true);
        service
            .resume("Bob".into(), turn, WakeFor::Signal)
            .await
            .unwrap();
        assert!(service.active.is_empty());
        // Still parked, with the allow stored.
        let (status, listed) = store
            .call(move |db| {
                Ok((
                    db.turn_status("Bob", turn)?,
                    db.approvals(None, None, 0, None, 64)?,
                ))
            })
            .await
            .unwrap();
        assert_eq!(status, "waiting");
        assert_eq!(listed["approvals"], json!([]), "the call is decided");
        lose_bobs_status_changes(&path, false);
        let (bot, id, due) = service.wakes.pop().unwrap();
        assert_eq!((bot.as_str(), id), ("Bob", turn));
        service.resume(bot, id, due).await.unwrap();
        assert!(service.active.contains_key("Bob"), "resumed");
        let (bot, id, task, exit) = service.jobs.join_next().await.unwrap().unwrap();
        service.complete(bot, id, task, exit).await.unwrap();
        // Missing providers make the resumed task fail without network I/O;
        // it resumed once, after the retry.
        store
            .call(move |db| {
                let events = db.events("Bob", 0, 256)?;
                let resumed = events["events"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|e| e["event"] == "turn_resumed")
                    .count();
                assert_eq!(resumed, 1);
                Ok(())
            })
            .await
            .unwrap();
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn an_early_resume_reads_results_the_registry_has_not_seen() {
        let dir = scratch("early-resume-results");
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let turn = parked_on_verdict(&store).await;
        // The first process's result committed, but its registry delivery
        // had not run yet when the turn resumed; the second still runs.
        let (done, running) = store
            .call(move |db| {
                let done = db.process_start(
                    turn,
                    "shell-1",
                    agent_runtime::store::ProcessKind::Background,
                    "",
                )?;
                db.process_finish(done, &json!({"exit_code":0}), false, &[], &[])?;
                Ok((
                    done,
                    db.process_start(
                        turn,
                        "shell-2",
                        agent_runtime::store::ProcessKind::Background,
                        "",
                    )?,
                ))
            })
            .await
            .unwrap();
        let handles = Handles::new(mpsc::unbounded_channel().0);
        let names = [format!("proc:{done}"), format!("proc:{running}")];
        let results = handles.take_settled(&store, turn, &names).await;
        assert_eq!(*results[&names[0]], json!({"exit_code":0}));
        assert_eq!(*results[&names[1]], json!({"pending":true}));
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_parked_turn_woken_twice_resumes_once_and_drops_its_lapse() {
        let dir = scratch("double-wake");
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let turn = parked_on_wait(&store).await;
        let mut service = bare_service(&store);
        service.registry = Registry::new("wait").unwrap();
        // Parked with a day-long lapse, then woken twice (a restart's check
        // and an answer) before the first task runs at all.
        service
            .complete(
                "Bob".into(),
                turn,
                0,
                Ok(Reaped::Paced {
                    at: now_ms() + 86_400_000,
                    held: None,
                    steer: None,
                }),
            )
            .await
            .unwrap();
        service
            .resume("Bob".into(), turn, WakeFor::Signal)
            .await
            .unwrap();
        service
            .resume("Bob".into(), turn, WakeFor::Signal)
            .await
            .unwrap();
        assert_eq!(service.jobs.len(), 1, "one task for the turn");
        assert_eq!(service.wakes.next(), None, "the claim dropped the lapse");
        let task = service.active["Bob"].task;
        // Missing providers make the resumed task fail without network I/O.
        let (bot, id, finished, exit) = service.jobs.join_next().await.unwrap().unwrap();
        assert_eq!(finished, task);
        service.complete(bot, id, finished, exit).await.unwrap();
        assert!(service.active.is_empty());
        store
            .call(move |db| {
                assert_eq!(db.turn_status("Bob", turn)?, "failed");
                let events = db.events("Bob", 0, 256)?;
                let resumed = events["events"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|e| e["event"] == "turn_resumed")
                    .count();
                assert_eq!(resumed, 1);
                Ok(())
            })
            .await
            .unwrap();
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn load_parks_wake_one_on_an_idle_machine_and_all_once_the_load_falls() {
        let dir = scratch("load-parks");
        let (store, _publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let mut turns = Vec::new();
        for name in ["Ann", "Bob"] {
            let turn = running(&store, &[name.into()]).await[0].1;
            store
                .call(move |db| {
                    let call = agent_runtime::provider::ToolCall {
                        custom: false,
                        name: "shell".into(),
                        call_id: "shell-1".into(),
                        arguments: r#"{"command":"true"}"#.into(),
                        links: Default::default(),
                    };
                    let item = serde_json::to_vec(&json!({"type":"function_call",
                        "name":call.name,"call_id":call.call_id,"arguments":call.arguments}))?
                    .into();
                    db.append(turn, vec![item], std::slice::from_ref(&call), None)?;
                    db.suspend_load(turn, "shell-1", &[call], now_ms(), None, None)
                        .map(|_| ())
                })
                .await
                .unwrap();
            turns.push((name.to_owned(), turn));
        }
        let (gate, readings) = tokio::sync::watch::channel(false);
        let registry = Registry::new("shell")
            .unwrap()
            .with_process_budget(4)
            .with_load_readings(readings.clone());
        let (sender, mut woken) = mpsc::unbounded_channel();
        let waker = tokio::spawn(wake_load_parks(
            readings,
            registry.clone(),
            store.reader(),
            Handles::new(sender),
        ));
        async fn next(
            woken: &mut mpsc::UnboundedReceiver<(String, i64, WakeFor)>,
        ) -> (String, i64) {
            let (name, turn, why) = tokio::time::timeout(Duration::from_secs(5), woken.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(why, WakeFor::Signal);
            (name, turn)
        }
        // Loaded, with none of the daemon's commands running: the oldest
        // goes, as at a start.
        assert_eq!(next(&mut woken).await, turns[0]);
        tokio::task::yield_now().await;
        assert!(woken.try_recv().is_err());
        // Ann's turn takes its wake and leaves the park; Bob's still waits,
        // so the next reading on an idle machine wakes his.
        let ann = turns[0].1;
        store
            .call(move |db| db.resume(ann).map(|_| ()))
            .await
            .unwrap();
        gate.send_modify(|_| {});
        assert_eq!(next(&mut woken).await, turns[1]);
        // Nothing is read again until a turn parks once more: Bob's park
        // stays in the store, unread, while no turn notes a new one.
        tokio::time::sleep(Duration::from_millis(50)).await;
        while woken.try_recv().is_ok() {}
        gate.send_modify(|_| {});
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(woken.try_recv().is_err());
        // Ann's turn parks again and the load falls: every parked turn wakes.
        store
            .call(move |db| {
                let call = agent_runtime::provider::ToolCall {
                    custom: false,
                    name: "shell".into(),
                    call_id: "shell-2".into(),
                    arguments: r#"{"command":"true"}"#.into(),
                    links: Default::default(),
                };
                db.suspend_load(ann, "shell-2", &[call], now_ms(), None, None)
                    .map(|_| ())
            })
            .await
            .unwrap();
        registry.note_load_park();
        gate.send_replace(true);
        let mut all = vec![next(&mut woken).await, next(&mut woken).await];
        all.sort();
        assert_eq!(all, turns);
        drop(gate);
        waker.await.unwrap();
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_withdrawn_steer_does_not_wake_the_wait_even_on_a_retry() {
        let dir = scratch("withdrawn-steer-wake");
        let path = dir.join("state.sqlite");
        let (store, publications) = Store::open(&path).await.unwrap();
        let turn = parked_on_wait(&store).await;
        let steer = store
            .call(|db| {
                db.begin(
                    "Bob",
                    "steer",
                    "look",
                    false,
                    &TurnOptions {
                        delivery: Delivery::Steer,
                        ..TurnOptions::default()
                    },
                    |_, _| Ok(()),
                )
                .map(|s| s.turn)
            })
            .await
            .unwrap();
        let mut service = bare_service(&store);
        lose_bobs_status_changes(&path, true);
        service
            .resume("Bob".into(), turn, WakeFor::Steer)
            .await
            .unwrap();
        lose_bobs_status_changes(&path, false);
        let (bot, id, cause) = service.wakes.pop().unwrap();
        assert_eq!(cause, WakeFor::Steer);
        store
            .call(move |db| db.end_queued(steer, &Error::new("cancelled")))
            .await
            .unwrap();
        service.resume(bot, id, cause).await.unwrap();
        assert!(service.jobs.is_empty());
        assert_eq!(
            store
                .call(move |db| db.turn_status("Bob", turn))
                .await
                .unwrap(),
            "waiting"
        );
        drop(service);
        close(store, publications).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_steer_that_came_as_its_turn_parked_wakes_it_once_reaped() {
        let dir = scratch("steer-at-park");
        let (store, publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let turn = parked_on_wait(&store).await;
        assert_eq!(steer_at_park(&store, "Bob", turn).await, None);
        let options = TurnOptions {
            delivery: Delivery::Steer,
            ..TurnOptions::default()
        };
        let sent = store
            .call(move |db| db.begin("Bob", "steer", "look", false, &options, |_, _| Ok(())))
            .await
            .unwrap()
            .turn;
        let steer = steer_at_park(&store, "Bob", turn).await;
        assert_eq!(steer, Some(sent));
        assert_eq!(steer_at_park(&store, "Bob", turn + 1).await, None);
        let mut service = bare_service(&store);
        let (resume, mut wakes) = mpsc::unbounded_channel();
        service.handles = Handles::new(resume);
        // The same steer wakes one wait of the turn, not each later one.
        for _ in 0..2 {
            service
                .complete("Bob".into(), turn, 0, Ok(Reaped::Parked { steer }))
                .await
                .unwrap();
        }
        assert_eq!(
            wakes.try_recv().unwrap(),
            ("Bob".into(), turn, WakeFor::Steer)
        );
        assert!(wakes.try_recv().is_err());
        drop(service);
        close(store, publications).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_handle_resolved_as_a_steer_won_cannot_wake_the_next_wait() {
        let dir = scratch("late-handle-wake");
        let (store, publications) = Store::open(&dir.join("state.sqlite")).await.unwrap();
        let turn = parked_on_wait(&store).await;
        let mut service = bare_service(&store);
        let (resume, mut wakes) = mpsc::unbounded_channel();
        service.handles = Handles::new(resume);
        let register = |process: &str| {
            service.handles.register(
                Waiter::Turn(turn),
                &[process.to_owned()],
                false,
                Completion::Resume {
                    bot: "Bob".into(),
                    turn,
                },
            )
        };
        register("proc:2");
        service.handles.process_finished(2, json!({"exit_code":0}));
        // The steer already claimed the first wait. Its task collects
        // the result and parks on another handle before a slot opens.
        service.handles.take(turn);
        let next = register("proc:1");
        let (bot, id, cause) = wakes.try_recv().unwrap();
        service.claim(bot, id, cause);
        assert!(service.claims.is_empty());
        service.handles.process_finished(1, json!({"exit_code":0}));
        assert_eq!(wakes.try_recv().unwrap().2, WakeFor::Wait(next));
        drop(service);
        close(store, publications).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_lost_handle_wake_up_is_retried_as_a_handle_wake_up() {
        let dir = scratch("lost-handle-wake");
        let path = dir.join("state.sqlite");
        let (store, _publications) = Store::open(&path).await.unwrap();
        let turn = parked_on_wait(&store).await;
        let mut service = bare_service(&store);
        service.registry = Registry::new("wait").unwrap();
        let generation = service.handles.register(
            Waiter::Turn(turn),
            &["proc:1".into()],
            false,
            Completion::Resume {
                bot: "Bob".into(),
                turn,
            },
        );
        service.handles.process_finished(1, json!({"exit_code":0}));
        // The wait's handle resolved, but the claim's write is lost.
        lose_bobs_status_changes(&path, true);
        service
            .resume("Bob".into(), turn, WakeFor::Wait(generation))
            .await
            .unwrap();
        assert!(service.active.is_empty());
        lose_bobs_status_changes(&path, false);
        // Its own time would find no lapse and leave it parked for good;
        // the retry resumes it as the handle did.
        let (bot, id, due) = service.wakes.pop().unwrap();
        assert_eq!(
            (bot.as_str(), id, due),
            ("Bob", turn, WakeFor::Wait(generation))
        );
        service.resume(bot, id, due).await.unwrap();
        assert!(service.active.contains_key("Bob"), "resumed");
        let (bot, id, task, exit) = service.jobs.join_next().await.unwrap().unwrap();
        service.complete(bot, id, task, exit).await.unwrap();
        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn stats_reports_telemetry_fields_and_reads_counts_without_writer_jobs() {
        let dir = scratch("stats-telemetry");
        let path = dir.join("state.sqlite");
        let (store, _publications) = Store::open(&path).await.unwrap();
        let mut service = bare_service(&store);
        let (output, mut lines) = Output::in_process();
        // Record one sample in each histogram and subscribe one follower so every
        // telemetry section carries live values.
        service.loop_stall.record(Duration::from_micros(300));
        service.ready_lag.record(Duration::from_millis(2));
        service
            .turn_timings
            .begin_to_call
            .record(Duration::from_micros(750));
        service
            .turn_timings
            .expect_finish(99, std::time::Instant::now());
        service.turn_timings.note_finished(99);
        let _sub = service.hub.subscribe("Bob", 1, output.clone(), 0, None);

        let before = store.stats();
        let before_groups_jobs = before["groups"]["jobs"].as_u64().unwrap();
        let before_groups_count = before["groups"]["count"].as_u64().unwrap();

        // Answered beside the loop, from a reader.
        let deferred = (service.dispatch(Command::Stats, 1, &output, json!(1), Bound::default()))
            .await
            .unwrap_err();
        assert_eq!(deferred.code, "deferred");
        service.lane.next().await.unwrap();
        let line: Value = serde_json::from_slice(&lines.next().await.unwrap()).unwrap();
        let stats = &line["result"];

        // `counts` ran on a reader without adding a writer group or writer job.
        assert_eq!(stats["store"]["groups"]["jobs"], before_groups_jobs);
        assert_eq!(stats["store"]["groups"]["count"], before_groups_count);
        assert_eq!(stats["store"]["operations"]["counts"]["count"], 1);
        assert!(stats["store"]["writer_queued"].is_u64());
        assert!(stats["store"]["writer_queued_peak"].is_u64());
        assert!(stats["store"]["readers_queued"].is_u64());
        assert!(stats["store"]["readers_queued_peak"].as_u64().unwrap() >= 1);
        assert_eq!(
            stats["store"]["commit_fsync"]["buckets"]
                .as_array()
                .unwrap()
                .len(),
            14
        );
        assert_eq!(
            stats["store"]["wal_hook_checkpoint"]["buckets"]
                .as_array()
                .unwrap()
                .len(),
            14
        );

        assert_eq!(stats["loop_stall"]["count"], 1);
        assert_eq!(
            stats["loop_stall"]["buckets_us"].as_array().unwrap().len(),
            13
        );
        assert_eq!(stats["loop_stall"]["buckets"].as_array().unwrap().len(), 14);
        assert_eq!(stats["ready_lag"]["count"], 1);
        assert_eq!(stats["ready_lag"]["buckets"].as_array().unwrap().len(), 14);
        assert_eq!(stats["turns"]["begin_to_call"]["count"], 1);
        assert_eq!(stats["turns"]["reply_to_finished"]["count"], 1);
        assert_eq!(stats["turns"]["buckets_us"].as_array().unwrap().len(), 13);

        assert_eq!(stats["hub"]["subscribers"], 1);
        assert_eq!(stats["hub"]["publisher_lag"], 0);
        assert_eq!(
            stats["hub"]["fan_out"]["buckets"].as_array().unwrap().len(),
            14
        );

        assert_eq!(stats["transport"]["in_flight_by_shard"], json!([0]));
        assert_eq!(stats["transport"]["max_shards"], 1);

        for field in [
            "ru_nvcsw",
            "ru_nivcsw",
            "ru_inblock",
            "ru_oublock",
            "ru_majflt",
        ] {
            assert!(stats["process"][field].is_u64(), "{field}: {stats}");
        }

        drop(service);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn poll_stall_records_wake_to_poll_scheduling_lag() {
        let hist = Arc::new(agent_runtime::store::Histogram::default());
        let (tx, mut rx) = mpsc::channel::<()>(1);
        // Spawn a task on the same current_thread runtime that wakes `rx` and
        // immediately holds the thread for 15 ms before yielding.
        let hog = tokio::spawn(async move {
            tokio::task::yield_now().await;
            let _ = tx.send(()).await;
            std::thread::sleep(Duration::from_millis(15));
        });
        let waiter = std::pin::pin!(async {
            rx.recv().await;
        });
        poll_stall(hist.clone(), waiter).await;
        hog.await.unwrap();
        let snap = hist.snapshot();
        assert!(snap["count"].as_u64().unwrap() >= 1, "{snap}");
        assert!(
            snap["slowest_ms"].as_u64().unwrap() >= 10,
            "expected >=10ms scheduling stall, got {snap}"
        );
    }
}
