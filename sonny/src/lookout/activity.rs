//! The agent source: what happens in the tasks a subscriber watches, as
//! events in the one envelope every source uses (`sources::Event`). Its
//! topic is the task's bot name, and it has six kinds:
//!
//! - `wrote`: someone other than the subscriber wrote in the task.
//! - `turn.ended`: a turn ended, with the task's reply.
//! - `question`: the task asked the person with the ask tool.
//! - `approval`: a call reached the person for approval.
//! - `margin`: the task put a margin note, or took one away.
//! - `answered`: a question an agent below the task asked was answered.
//!   Its topic is the agent above the asker that the subscriber watches,
//!   the nearest one: an answer goes up its makers as the question went
//!   up to the person, so one who follows a lead by name hears what was
//!   answered under it. One who watches the asker itself hears the
//!   answer there, as `wrote`, and not again. The lookout hands this
//!   source the events that may carry an answer up ([`rises`]) with the
//!   asker's makers; which, and to whom, is said here ([`Activity::below`]).
//!
//! It holds the logic of this source alone, as any source holds its own:
//! who asked for each turn, whose words are whose, and two things it does
//! not say: how a turn a lookout note started ends (that turn answers the
//! note, so telling it would only loop), and an automation's run that
//! went well and said nothing (a schedule's quiet run is no event).
//! Nothing else is judged here: the lookout delivers what this says.
use super::sources::{Event, text_cut as cut};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// The agent source's name, which no source in the settings may take.
pub const SOURCE: &str = agent_client::config::TASKS_SOURCE;

/// Who wrote a message with no sender, origin or person named.
pub const PERSON: &str = "the person";

/// The fields its events have, as the `follows` tool lists them for an
/// agent to filter on.
pub const FIELDS: [(&str, &str); 16] = [
    (
        "type",
        "string: wrote, turn.ended, question, approval, margin or answered",
    ),
    (
        "bot",
        "string, the task it happened in, as \"calc.fix\": the topic",
    ),
    ("maker", "string, the bot that made that task"),
    (
        "from",
        "string, who wrote it: \"the person\", an agent's name, a client or \"someone\"; for the other kinds, the task",
    ),
    (
        "turn",
        "number, the turn's number in its task, for answered in the asker",
    ),
    (
        "text",
        "string, what was written, the task's reply, the question, what waits for approval, or the margin note's handle",
    ),
    (
        "status",
        "string, how a turn ended: completed, failed, stopped or interrupted",
    ),
    (
        "done",
        "boolean, the task closed itself in the turn: it is done",
    ),
    (
        "asked_by",
        "string, who asked for the turn: \"you\", \"the person\", an agent's name, \"automation\" or a client",
    ),
    ("options", "list of strings, the answers a question offered"),
    (
        "command",
        "string, the line a question asked the person to run, for a step only they can take",
    ),
    ("call", "string, the tool a call waiting for approval calls"),
    (
        "reason",
        "string, why the reviewer handed a call waiting for approval to the person",
    ),
    ("id", "string, a margin note's id"),
    ("removed", "boolean, the margin note was taken away"),
    (
        "asker",
        "string, for answered: the agent below that asked the question",
    ),
];

type Key = (String, i64);

/// What a pending event still needs read before it is built.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Kind {
    /// The words someone wrote, at their history node, or still queued in
    /// their turn's record; `brief` is the node of the subscriber's latest
    /// message to the task, words with no sender repeating it being not
    /// the person's.
    Words {
        from: String,
        node: Option<i64>,
        brief: Option<i64>,
    },
    /// A turn's end, with the reply it ended on; who asked, when the
    /// source did not see the turn start, is read with it.
    Reply {
        node: Option<i64>,
        completed: bool,
        status: String,
        error: Option<String>,
        done: bool,
        asked_by: Option<String>,
        /// The model's output limit cut a reply of the turn short, which
        /// the turn kept and went on past: the reply read may be its end.
        cut: bool,
        /// It ended on calls whose results carried the daemon's end mark,
        /// such as `end_turn`: it has no reply, so none is read.
        #[serde(default)]
        by_call: bool,
    },
    /// A call waiting on the person, whose arguments are in the history
    /// or the approvals listing; `reason` is the reviewer's, when it
    /// handed the call over.
    Call {
        call: String,
        name: Option<String>,
        node: Option<i64>,
        reason: Option<String>,
    },
    /// The answer to a question `asker`, an agent below the event's task,
    /// asked, by `from` as `wrote` names them: their words at its history
    /// node, or still queued in its turn's record.
    Answered {
        asker: String,
        node: Option<i64>,
        from: String,
    },
    /// The steps call `call`'s script ran, kept in the task's history:
    /// the margin notes it put and the questions it asked, told as its
    /// own calls of them are.
    Steps { call: String },
    /// A margin note or question whose call's arguments the daemon cut,
    /// carried out: tool `name`'s arguments, read whole from the task's
    /// history once the call ends, as any other read beside the stream.
    Cut { call: String, name: String },
}

/// An event to build once something is read.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Pending {
    pub task: String,
    pub maker: Option<String>,
    pub turn: i64,
    /// Where in the stream it happened: a task's events are told in this
    /// order.
    pub order: i64,
    pub kind: Kind,
}

/// The read pendings share when one read answers them all.
pub type Shared = (String, i64, String);

impl Pending {
    /// The read this shares with any other subscriber's pending of the
    /// same key, read once and told to each: a cut call's arguments, which
    /// are the same whoever hears the call. A call id is its turn's own,
    /// so the turn is in the key.
    pub fn shared(&self) -> Option<Shared> {
        match &self.kind {
            Kind::Cut { call, .. } => Some((self.task.clone(), self.turn, call.clone())),
            _ => None,
        }
    }
}

/// What one of the daemon's events makes.
#[derive(Debug)]
pub enum Out {
    Now(Box<Event>),
    Read(Pending),
}

/// Who asked for a turn, before it is known what it comes to.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
enum Asker {
    /// Named as its end names them.
    By(String),
    /// A lookout note or an invite to commons work ([`note`]): the turn
    /// answers it, and its end is no event.
    Note,
}

/// The agent source's view of the tasks one subscriber watches, kept in
/// the lookout's checkpoint for the next lookout to take up (its `lead`
/// is the subscriber it is seated for).
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Activity {
    #[serde(skip)]
    lead: String,
    /// Who asked for each turn seen starting, until it ends.
    #[serde(with = "super::pairs")]
    asked: HashMap<Key, Asker>,
    /// Steers waiting to be taken in, by task and message: who sent it,
    /// `None` for the subscriber.
    #[serde(with = "super::pairs")]
    steers: HashMap<Key, Option<String>>,
    /// Queued messages whose words were read as they were queued.
    pub queued: HashSet<Key>,
    /// The node of the subscriber's latest message to each task, until
    /// the person writes to it.
    briefs: HashMap<String, i64>,
    /// Turns that closed their task.
    resolving: crate::resolved::Own,
    /// Margin calls under way: the note's id and whether it goes.
    margin_calls: super::BoundedMap<(String, String), (String, bool), CALLS>,
    /// Ask calls under way: what they asked.
    ask_calls: super::BoundedMap<(String, String), crate::asks::Ask, CALLS>,
    /// Margin and ask calls under way whose arguments the daemon cut
    /// before they say what they are: the tool, its arguments read whole
    /// once the call ends.
    #[serde(default)]
    cut_calls: super::BoundedMap<(String, String), String, CALLS>,
    /// Calls told as waiting on the person, so one asked twice is one event.
    approvals: super::BoundedSet<(String, String), CALLS>,
}

/// The most calls of each kind kept under way: past it the oldest are let go.
const CALLS: usize = 4096;

impl Activity {
    pub fn new(lead: &str) -> Self {
        Activity {
            lead: lead.to_owned(),
            asked: HashMap::new(),
            steers: HashMap::new(),
            queued: HashSet::new(),
            briefs: HashMap::new(),
            resolving: Default::default(),
            margin_calls: super::BoundedMap::new(),
            ask_calls: super::BoundedMap::new(),
            cut_calls: super::BoundedMap::new(),
            approvals: super::BoundedSet::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.asked.is_empty()
            && self.steers.is_empty()
            && self.queued.is_empty()
            && self.briefs.is_empty()
            && self.resolving.is_empty()
            && self.margin_calls.is_empty()
            && self.ask_calls.is_empty()
            && self.cut_calls.is_empty()
            && self.approvals.is_empty()
    }

    /// What a lookout before this one kept for `lead`, taken up as its own.
    pub fn seated(mut self, lead: &str) -> Self {
        self.lead = lead.to_owned();
        self
    }

    /// The task under `name` is gone: what was kept for it goes.
    pub fn gone(&mut self, name: &str) {
        self.asked.retain(|(task, _), _| task != name);
        self.steers.retain(|(task, _), _| task != name);
        self.queued.retain(|(task, _)| task != name);
        self.briefs.remove(name);
        self.margin_calls.retain(|(task, _), _| task != name);
        self.ask_calls.retain(|(task, _), _| task != name);
        self.cut_calls.retain(|(task, _), _| task != name);
        self.approvals.retain(|(task, _)| task != name);
    }

    /// Who wrote a message, as its event names them; `None` for the
    /// subscriber, whose words are no event to it, for a [`note`], an
    /// automation's run and the daemon telling a bot its background
    /// command ended: how their turns end is the event, a note's aside.
    fn author(&self, data: &Value) -> Option<String> {
        if note(data)
            || (data["origin"]
                .as_str()
                .is_some_and(|origin| crate::trigger::sent_it(origin) || origin == "background")
                && data["from"]["bot"].is_null())
        {
            return None;
        }
        let by = (data["origin"].as_str()).or(data["person"].as_str());
        match (data["from"]["bot"].as_str(), by) {
            (Some(bot), _) if bot == self.lead => None,
            (Some(bot), _) => Some(bot.to_owned()),
            (None, Some(by)) => Some(by.to_owned()),
            (None, None) => Some(PERSON.to_owned()),
        }
    }

    /// Who asked for a turn a message started, as its end names them.
    fn asker(&self, data: &Value) -> Asker {
        if note(data) {
            return Asker::Note;
        }
        let origin = (data["origin"].as_str()).or(data["person"].as_str());
        Asker::By(by(&self.lead, data["from"]["bot"].as_str(), origin))
    }

    /// Someone wrote to the task, `None` for the subscriber: its words are
    /// the task's brief; the person's own words to it end that.
    fn briefed_by(&mut self, task: &str, from: Option<&str>, node: Option<i64>) {
        match (from, node) {
            (Some(PERSON), _) => {
                self.briefs.remove(task);
            }
            (None, Some(node)) => {
                self.briefs.insert(task.to_owned(), node);
            }
            _ => {}
        }
    }

    /// One of the daemon's events in a task the subscriber watches, at
    /// `order` in the stream: the events it makes, now or once read.
    pub fn event(&mut self, event: &Value, maker: Option<&str>, order: i64) -> Vec<Out> {
        let (Some(kind), Some(task)) = (event["event"].as_str(), event["bot"].as_str()) else {
            return Vec::new();
        };
        let data = &event["data"];
        let Some(turn) = super::number(event) else {
            return Vec::new();
        };
        self.resolving.event(event, &self.lead);
        let key = (task.to_owned(), turn);
        let pending = |kind: Kind| Pending {
            task: task.to_owned(),
            maker: maker.map(str::to_owned),
            turn,
            order,
            kind,
        };
        let words = |from: String, node: Option<i64>, brief: Option<i64>| {
            pending(Kind::Words { from, node, brief })
        };
        let mut out = Vec::new();
        match kind {
            "accepted" => {
                // Words read when they were queued are not read again, but
                // still say who briefed the task.
                let queued = self.queued.remove(&key);
                let asker = self.asker(data);
                self.asked.entry(key).or_insert(asker);
                let node = data["node"].as_i64();
                match self.author(data) {
                    Some(from) => {
                        if !queued {
                            let brief = self.briefs.get(task).copied();
                            out.push(Out::Read(words(from.clone(), node, brief)));
                        }
                        self.briefed_by(task, Some(&from), node);
                    }
                    None if data["from"]["bot"] == self.lead.as_str() => {
                        self.briefed_by(task, None, node);
                    }
                    None => {}
                }
            }
            // A steer joins a running turn; its words are read once taken in.
            "queued" if data["delivery"] == "steer" => {
                let from = self.author(data);
                if from.is_some() || data["from"]["bot"] == self.lead.as_str() {
                    self.steers.insert(key, from);
                }
            }
            // Queued work waits for a busy task, so it is read now.
            "queued" => {
                self.asked.insert(key.clone(), self.asker(data));
                if let Some(from) = self.author(data) {
                    let brief = self.briefs.get(task).copied();
                    self.queued.insert(key);
                    out.push(Out::Read(words(from, None, brief)));
                }
            }
            "steered" => {
                let Some(message) = data["message"].as_i64() else {
                    return out;
                };
                let node = data["node"].as_i64();
                match self.steers.remove(&(task.to_owned(), message)) {
                    Some(Some(from)) => {
                        let brief = self.briefs.get(task).copied();
                        out.push(Out::Read(Pending {
                            turn: message,
                            ..words(from.clone(), node, brief)
                        }));
                        self.briefed_by(task, Some(&from), node);
                    }
                    Some(None) => self.briefed_by(task, None, node),
                    None => {}
                }
            }
            // A message that ended in line was never the task's to answer.
            "message_ended" => {
                self.steers.remove(&key);
                self.queued.remove(&key);
                self.asked.remove(&key);
            }
            "tool_started" if data["name"] == crate::margin::TOOL => {
                let Some(call) = data["call_id"].as_str() else {
                    return out;
                };
                let key = (task.to_owned(), call.to_owned());
                match crate::margin::called(data) {
                    Some(called) => {
                        self.margin_calls.insert(key, called);
                    }
                    None => self.cut(data, key),
                }
            }
            "tool_started" if data["name"] == crate::asks::TOOL => {
                let Some(call) = data["call_id"].as_str() else {
                    return out;
                };
                let key = (task.to_owned(), call.to_owned());
                let asked = (data["arguments"].as_str())
                    .and_then(|a| serde_json::from_str::<Value>(a).ok())
                    .and_then(|arguments| crate::asks::call("", &arguments));
                match asked {
                    Some(asked) => {
                        self.ask_calls.insert(key, asked);
                    }
                    None => self.cut(data, key),
                }
            }
            // A script that ran on past the handle that answered its call
            // may have put notes or asked meanwhile: read what it ran.
            "lifted_ended" if data["stepped"] == true => {
                if let Some(call) = data["call_id"].as_str() {
                    out.push(Out::Read(pending(Kind::Steps {
                        call: call.to_owned(),
                    })));
                }
            }
            "tool_completed" => {
                let call = (
                    task.to_owned(),
                    data["call_id"].as_str().unwrap_or("").to_owned(),
                );
                // A script that ran steps may have put notes or asked:
                // read what it ran.
                if data["stepped"] == true {
                    out.push(Out::Read(pending(Kind::Steps {
                        call: call.1.clone(),
                    })));
                }
                let carried = data["failed"] != true && data["denied"] != true;
                if let Some((id, removed)) = self.margin_calls.remove(&call)
                    && carried
                {
                    out.push(Out::Now(Box::new(margin(
                        task, maker, turn, &call.1, &id, removed,
                    ))));
                }
                if let Some(asked) = self.ask_calls.remove(&call)
                    && carried
                {
                    out.push(Out::Now(Box::new(question(
                        task, maker, turn, &call.1, &asked,
                    ))));
                }
                // One whose arguments were cut is read whole now, beside
                // the stream; the task's later events wait for it.
                if let Some(name) = self.cut_calls.remove(&call)
                    && carried
                {
                    out.push(Out::Read(pending(Kind::Cut { call: call.1, name })));
                }
            }
            "approval_requested" => {
                for call in data["calls"].as_array().into_iter().flatten() {
                    if crate::needs::person_call(call)
                        && let Some(id) = call["call_id"].as_str()
                        && self.approval(task, id)
                    {
                        out.push(Out::Read(pending(Kind::Call {
                            call: id.to_owned(),
                            name: call["name"].as_str().map(str::to_owned),
                            node: call["node"].as_i64().filter(|node| *node > 0),
                            reason: None,
                        })));
                    }
                }
            }
            // A reviewer handed the call to the person, and said why.
            "approval_asked" => {
                if let Some(id) = data["call_id"].as_str()
                    && self.approval(task, id)
                {
                    out.push(Out::Read(pending(Kind::Call {
                        call: id.to_owned(),
                        name: None,
                        node: None,
                        reason: data["reason"].as_str().map(str::to_owned),
                    })));
                }
            }
            "turn_finished" => {
                self.approvals.retain(|(t, _)| t != task);
                let done = self.resolving.ended(task, turn) && data["status"] == "completed";
                let asked_by = match self.asked.remove(&key) {
                    // How a turn a lookout note started ends answers it.
                    Some(Asker::Note) => return out,
                    Some(Asker::By(by)) => Some(by),
                    None => None,
                };
                let status = data["status"].as_str().unwrap_or("?").to_owned();
                let error = (data["error"].as_str())
                    .filter(|_| status != "completed")
                    .map(str::to_owned);
                out.push(Out::Read(pending(Kind::Reply {
                    node: data["checkpoint"].as_i64(),
                    completed: status == "completed",
                    status,
                    error,
                    done,
                    asked_by,
                    cut: data["cut"].as_i64().is_some_and(|cut| cut > 0),
                    by_call: data["ended_by_call"] == true,
                })));
            }
            _ => {}
        }
        out
    }

    /// One of the daemon's events in a task the subscriber does not watch,
    /// whose makers are `above`, nearest first ([`rises`]): an answer to
    /// its question is news on the nearest of them the subscriber
    /// `watches`, told as it reaches the asker, as its words would be.
    pub fn below(
        &mut self,
        event: &Value,
        above: &[String],
        watches: impl Fn(&str) -> bool,
        order: i64,
    ) -> Vec<Out> {
        let (Some(kind), Some(asker)) = (event["event"].as_str(), event["bot"].as_str()) else {
            return Vec::new();
        };
        let Some(at) = above.iter().position(|bot| watches(bot)) else {
            return Vec::new();
        };
        let Some(turn) = super::number(event) else {
            return Vec::new();
        };
        let data = &event["data"];
        let key = (asker.to_owned(), turn);
        let answered = |turn: i64, node: Option<i64>, from: String| {
            vec![Out::Read(Pending {
                task: above[at].clone(),
                maker: above.get(at + 1).cloned(),
                turn,
                order,
                kind: Kind::Answered {
                    asker: asker.to_owned(),
                    node,
                    from,
                },
            })]
        };
        // Who answered, as `wrote` names them.
        let from = (answer(data).then(|| self.author(data)).flatten())
            .unwrap_or_else(|| PERSON.to_owned());
        match kind {
            "accepted" if answer(data) && !self.queued.remove(&key) => {
                answered(turn, data["node"].as_i64(), from)
            }
            "queued" if answer(data) && data["delivery"] == "steer" => {
                self.steers.insert(key, Some(from));
                Vec::new()
            }
            "queued" if answer(data) => {
                self.queued.insert(key);
                answered(turn, None, from)
            }
            "steered" => {
                let Some(message) = data["message"].as_i64() else {
                    return Vec::new();
                };
                match self.steers.remove(&(asker.to_owned(), message)) {
                    Some(Some(from)) => answered(message, data["node"].as_i64(), from),
                    _ => Vec::new(),
                }
            }
            "message_ended" => {
                self.steers.remove(&key);
                self.queued.remove(&key);
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// A margin or ask call under way whose arguments the daemon cut
    /// before they say what it is: read whole once it ends.
    fn cut(&mut self, data: &Value, key: (String, String)) {
        let Some(name) = data["name"].as_str() else {
            return;
        };
        if data["arguments_truncated"] != true {
            return;
        }
        self.cut_calls.insert(key, name.to_owned());
    }

    /// Whether a call waiting on the person is told now: once a turn.
    fn approval(&mut self, task: &str, call: &str) -> bool {
        self.approvals.insert((task.to_owned(), call.to_owned()))
    }
}

/// Whether a message is a note to the task rather than anyone's words to
/// it, so neither it nor how the turn it starts ends is news: a lookout
/// note, and the commons' invites to its work (a thread's invite, a work
/// round, a golden ticket), known by their origin as an automation's run
/// is. What the task does about one, a post or work it takes, reaches the
/// subscriber through what it follows there.
pub(super) fn note(data: &Value) -> bool {
    (data["request_id"].as_str()).is_some_and(|id| id.starts_with("lookout-"))
        || (data["origin"] == crate::commons::ORIGIN && data["from"]["bot"].is_null())
}

/// Whether a message is an answer to a question an agent asked, from the
/// person or a person a client named: every answer goes under a request id
/// [`crate::asks::request_id`] gives, from Sonny or a client, with neither
/// an agent's turn nor an origin. A bot's own socket sends under its name
/// as origin, under any request id it likes: its words are no one's
/// answer, least of all the person's.
pub fn answer(data: &Value) -> bool {
    data["from"]["bot"].is_null()
        && data["origin"].is_null()
        && (data["request_id"].as_str()).is_some_and(|id| id.starts_with(crate::asks::ANSWER))
}

/// Whether one of the daemon's events may carry an answer up to the
/// agents above its bot ([`Activity::below`]): an answer taken in or put
/// in line, or a steer taken in or ended in line, which may be one.
pub fn rises(event: &Value) -> bool {
    match event["event"].as_str() {
        Some("accepted" | "queued") => answer(&event["data"]),
        Some("steered" | "message_ended") => true,
        _ => false,
    }
}

/// Who asked for a turn, as its end names them: `you` for the subscriber,
/// an agent by its name, an automation as `automation`, a client or a
/// person a client named as named, else the person.
pub fn by(lead: &str, from: Option<&str>, origin: Option<&str>) -> String {
    match (from, origin) {
        (Some(from), _) if from == lead => "you".to_owned(),
        (Some(from), _) => from.to_owned(),
        (None, Some(origin)) if crate::trigger::sent_it(origin) => {
            crate::trigger::ORIGIN.to_owned()
        }
        (None, Some(origin)) => origin.to_owned(),
        (None, None) => PERSON.to_owned(),
    }
}

/// An event of this source: `kind` in `task`'s turn, said by `from`.
#[allow(clippy::too_many_arguments)]
fn event(
    task: &str,
    maker: Option<&str>,
    turn: i64,
    kind: &str,
    id: String,
    from: String,
    text: String,
    mut fields: Value,
) -> Event {
    let text = cut(&text);
    fields["type"] = json!(kind);
    fields["bot"] = json!(task);
    if let Some(maker) = maker {
        fields["maker"] = json!(maker);
    }
    fields["turn"] = json!(turn);
    fields["text"] = json!(text);
    if fields.get("from").is_none() {
        fields["from"] = json!(task);
    }
    Event {
        source: SOURCE.to_owned(),
        id: Some(id),
        topic: Some(task.to_owned()),
        text,
        from: Some(from),
        details: None,
        quote: None,
        steer: false,
        steer_by: None,
        digest: None,
        fields: Arc::new(fields),
        lookout: false,
        at_ms: super::epoch_ms(),
        seq: super::sources::next_seq(),
    }
}

/// A margin note the task put or took away.
fn margin(
    task: &str,
    maker: Option<&str>,
    turn: i64,
    call: &str,
    id: &str,
    removed: bool,
) -> Event {
    let from = match removed {
        true => format!("{task} took the margin note \"{id}\" away"),
        false => format!("{task} put the margin note \"{id}\""),
    };
    event(
        task,
        maker,
        turn,
        "margin",
        format!("{task}/{turn}/margin/{call}"),
        from,
        format!("{task}/{id}"),
        json!({"id": id, "removed": removed}),
    )
}

/// A question the task put to the person, who answers it in the task.
fn question(
    task: &str,
    maker: Option<&str>,
    turn: i64,
    call: &str,
    asked: &crate::asks::Ask,
) -> Event {
    let options: Vec<String> = asked.options.iter().map(|c| c.label.clone()).collect();
    let numbered: Vec<String> = (options.iter().enumerate())
        .map(|(at, label)| match asked.recommended == Some(at) {
            true => format!("{} {label} (recommended)", at + 1),
            false => format!("{} {label}", at + 1),
        })
        .collect();
    // A step of the person's has nothing to pick: its why says how.
    let text = match asked.options.is_empty() {
        true => format!("{}\n{}", asked.question, asked.why),
        false => format!("{}\n{}", asked.question, numbered.join(" · ")),
    };
    let mut made = event(
        task,
        maker,
        turn,
        "question",
        format!("{task}/{turn}/question/{call}"),
        format!("{task} asked the person"),
        text,
        json!({"options": options, "recommended": asked.recommended}),
    );
    made.steer = true;
    made
}

/// The events a pending one builds from what was read: a script's steps
/// make one for each note it put and question it asked, as its own calls
/// of them would, each but those that failed; any other, at most one, as
/// [`built`] has it.
pub fn built_all(lead: &str, pending: &Pending, read: Read) -> Vec<Event> {
    let Read::Steps(steps) = read else {
        return built(lead, pending, read).into_iter().collect();
    };
    let (task, maker, turn) = (
        pending.task.as_str(),
        pending.maker.as_deref(),
        pending.turn,
    );
    (steps.iter())
        .filter(|step| step["failed"] != true && step["output"].is_string())
        .filter_map(|step| {
            let call = step["call_id"].as_str()?;
            match step["name"].as_str()? {
                name if name == crate::margin::TOOL => {
                    let (id, removed) = crate::margin::called(step)?;
                    Some(margin(task, maker, turn, call, &id, removed))
                }
                name if name == crate::asks::TOOL => {
                    let arguments: Value =
                        serde_json::from_str(step["arguments"].as_str()?).ok()?;
                    let asked = crate::asks::call("", &arguments)?;
                    Some(question(task, maker, turn, call, &asked))
                }
                _ => None,
            }
        })
        .collect()
}

/// Builds a pending event from what was read: `None` when it is no event,
/// as an automation's quiet run, or the words of a message that turned
/// out to be no one's.
pub fn built(lead: &str, pending: &Pending, read: Read) -> Option<Event> {
    let Pending {
        task,
        maker,
        turn,
        kind,
        ..
    } = pending;
    let maker = maker.as_deref();
    match (kind, read) {
        (Kind::Words { from, .. }, Read::Words { text, someone }) => {
            let from = match someone {
                true => "someone".to_owned(),
                false => from.clone(),
            };
            let person = from == PERSON;
            // The person's words go as the daemon quotes them from their
            // turn, never as the lookout says them.
            let said = match person {
                true => format!("(their words are quoted below, from {task}/{turn})"),
                false => text.clone(),
            };
            let mut made = event(
                task,
                maker,
                *turn,
                "wrote",
                format!("{task}/{turn}/wrote"),
                from.clone(),
                said,
                json!({"from": from}),
            );
            if person {
                made.quote = Some((task.clone(), *turn));
                made.steer = true;
                // Its filters read the words as written.
                Arc::make_mut(&mut made.fields)["text"] = json!(cut(&text));
            }
            Some(made)
        }
        (
            Kind::Reply {
                status,
                error,
                done,
                asked_by,
                cut,
                ..
            },
            Read::Reply { text, asker },
        ) => {
            let asked_by = asked_by.clone().or_else(|| {
                let (from, origin) = asker?;
                Some(by(lead, from.as_deref(), origin.as_deref()))
            });
            // A schedule's run that went well and said nothing is no event.
            if status == "completed"
                && !done
                && asked_by.as_deref() == Some(crate::trigger::ORIGIN)
                && crate::transcript::blank(&text)
            {
                return None;
            }
            let mut from = match crate::transcript::blank(&text) {
                true => format!("{task} ended"),
                false => format!("{task} replied"),
            };
            if let Some(asker) = asked_by.as_deref().filter(|by| *by != "you") {
                from.push_str(&format!(" to {asker}"));
            }
            from.push_str(&format!(", {status}"));
            if let Some(error) = error {
                from.push_str(&format!(": {error}"));
            }
            if *cut {
                from.push_str(", cut by the output limit and continued");
            }
            if *done {
                from.push_str(", closed itself");
            }
            Some(event(
                task,
                maker,
                *turn,
                "turn.ended",
                format!("{task}/{turn}/ended"),
                from,
                text,
                json!({"status": status, "done": done, "asked_by": asked_by, "error": error}),
            ))
        }
        // The person's words go as the daemon quotes them from the
        // asker's turn, as `wrote` has them; a client's, as written.
        (Kind::Answered { asker, from, .. }, Read::Words { text, .. }) => {
            let person = from == PERSON;
            let said = match person {
                true => format!("(their words are quoted below, from {asker}/{turn})"),
                false => text.clone(),
            };
            let mut made = event(
                task,
                maker,
                *turn,
                "answered",
                format!("{task}/answered/{asker}/{turn}"),
                format!("{from} answered {asker}'s question"),
                said,
                json!({"from": from, "asker": asker}),
            );
            if person {
                made.quote = Some((asker.clone(), *turn));
                Arc::make_mut(&mut made.fields)["text"] = json!(cut(&text));
            }
            Some(made)
        }
        (
            Kind::Call {
                call, name, reason, ..
            },
            Read::Call { name: read, text },
        ) => {
            let name = read.or_else(|| name.clone());
            let mut made = event(
                task,
                maker,
                *turn,
                "approval",
                format!("{task}/{turn}/approval/{call}"),
                format!("{task} waits for the person's approval"),
                text,
                json!({"call": name, "reason": reason}),
            );
            // The reviewer's reason on its own line, after what waits.
            made.details = reason.as_deref().map(cut);
            made.steer = true;
            Some(made)
        }
        (Kind::Cut { call, name }, Read::Cut(arguments)) => {
            let parsed = (arguments.as_deref()).and_then(|a| serde_json::from_str::<Value>(a).ok());
            match name.as_str() {
                crate::margin::TOOL => {
                    let (id, removed) =
                        crate::margin::called(&json!({"arguments": arguments.as_deref()?}))?;
                    Some(margin(task, maker, *turn, call, &id, removed))
                }
                crate::asks::TOOL => {
                    let asked =
                        (parsed.as_ref()).and_then(|arguments| crate::asks::call("", arguments));
                    if let Some(asked) = asked {
                        return Some(question(task, maker, *turn, call, &asked));
                    }
                    // Not read in time, it is told without its words, as
                    // any read that never came.
                    let mut made = event(
                        task,
                        maker,
                        *turn,
                        "question",
                        format!("{task}/{turn}/question/{call}"),
                        format!("{task} asked the person"),
                        String::new(),
                        json!({"options": [], "recommended": null}),
                    );
                    made.steer = true;
                    Some(made)
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// What was read for a pending event.
#[derive(Clone, Debug)]
pub enum Read {
    /// The words, and whether words with no sender repeat the
    /// subscriber's own brief, so are not the person's.
    Words { text: String, someone: bool },
    /// The reply, and who asked for the turn when that was to read: the
    /// bot, and the client or person a client named.
    Reply {
        text: String,
        asker: Option<(Option<String>, Option<String>)>,
    },
    /// The call's tool and what it wants to run.
    Call { name: Option<String>, text: String },
    /// A script's steps, as the daemon keeps them.
    Steps(Vec<Value>),
    /// A cut call's whole arguments, `None` when they were not read.
    Cut(Option<String>),
}

/// What a call waiting for approval wants to run, from its arguments: the
/// command a shell call runs, or the tool and its arguments.
pub fn call_text(name: Option<&str>, arguments: Option<&str>) -> String {
    let parsed: Value = arguments
        .and_then(|a| serde_json::from_str(a).ok())
        .unwrap_or(Value::Null);
    let command = ["command", "cmd"]
        .iter()
        .find_map(|key| match &parsed[*key] {
            Value::String(line) => Some(line.clone()),
            Value::Array(words) => Some(
                (words.iter().filter_map(Value::as_str))
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            _ => None,
        });
    let name = name.unwrap_or("a tool");
    match (command, arguments) {
        (Some(command), _) => command,
        (None, Some(arguments)) if !arguments.trim().is_empty() => format!("{name} {arguments}"),
        _ => name.to_owned(),
    }
}

/// Which event one kept to test follows on is, though several
/// subscribers heard it: its ID, but for an answer, which each heard on
/// the agent it watches above the asker: the asker and its turn.
pub fn kept_key(event: &Event) -> String {
    match event.fields["type"] == "answered" {
        true => format!(
            "answered/{}/{}",
            event.fields["asker"].as_str().unwrap_or_default(),
            event.fields["turn"]
        ),
        false => event.id.clone().unwrap_or_default(),
    }
}

/// An event `lead`'s lookout heard, as it is kept to test follows on,
/// the same whoever tests: who asked for a turn is named, not `you`.
/// The agent whose makers a test needs: the task, or for an answer the
/// asker, from whom it rises to the nearest agent a follow watches.
fn as_kept(lead: &str, event: &mut Event) -> String {
    if event.fields["asked_by"] == "you" {
        Arc::make_mut(&mut event.fields)["asked_by"] = json!(lead);
    }
    match event.fields["type"] == "answered" {
        true => event.fields["asker"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        false => event.topic.clone().unwrap_or_default(),
    }
}

/// An event kept to test on, as `sub`, a follow of `subscriber`'s, would
/// have heard it, before its filter: none when it watches no agent the
/// event is news on, as the lookout watches them. `makers` are those of
/// the agent [`as_kept`] named, nearest first. An answer is news on the
/// nearest of them the follow watches, unless it watches the asker, where
/// it heard the answer written; who asked for a turn is `you` to the one
/// who did. An answer rises through side chats, `sides`: none is watched,
/// and none above one made what is below it, as tasks go.
pub fn as_heard(
    sub: &super::subs::Sub,
    subscriber: &str,
    event: &Event,
    makers: &[String],
    sides: &[String],
) -> Option<Event> {
    // As the lookout's `globs`: the tasks follow Sonny gives a lead never
    // names another lead of its folder by name, nor what that one made.
    let project = crate::project::lead_project(subscriber);
    let sibling = |name: &str| {
        name != subscriber && project.is_some() && crate::project::lead_project(name) == project
    };
    let theirs = |bot: &str, makers: &[String]| {
        sub.name == "tasks" && (sibling(bot) || makers.iter().any(|maker| sibling(maker)))
    };
    // As the lookout's `sub_watches`: a workflow's workers wake no one,
    // and the subscriber's own doings are no news.
    let watches = |bot: &str, makers: &[String]| {
        bot != subscriber
            && !crate::workflow::is_worker(bot)
            && ((sub.tasks_of.iter()).any(|root| makers.contains(root))
                || (!theirs(bot, makers)
                    && (sub.agents.iter()).any(|glob| super::subs::matches(glob, bot))))
    };
    // An agent's makers as tasks go: up to the first side chat among them,
    // which is no one's task.
    let tasks_above = |above: &[String]| -> Vec<String> {
        let to =
            (above.iter().position(|maker| sides.contains(maker))).map_or(above.len(), |at| at + 1);
        above[..to].to_vec()
    };
    let watched = |bot: &str, above: &[String]| {
        !sides.iter().any(|side| side == bot) && watches(bot, &tasks_above(above))
    };
    let mut heard = event.clone();
    if event.fields["type"] == "answered" {
        let asker = event.fields["asker"].as_str().unwrap_or_default();
        if watched(asker, makers) {
            return None;
        }
        let at = (0..makers.len()).find(|&at| watched(&makers[at], &makers[at + 1..]))?;
        let task = &makers[at];
        let fields = Arc::make_mut(&mut heard.fields);
        fields["bot"] = json!(task);
        match makers.get(at + 1) {
            Some(maker) => fields["maker"] = json!(maker),
            None => {
                if let Some(fields) = fields.as_object_mut() {
                    fields.remove("maker");
                }
            }
        }
        heard.id = Some(format!("{task}/answered/{asker}/{}", event.fields["turn"]));
        heard.topic = Some(task.clone());
    } else if !watches(event.topic.as_deref().unwrap_or_default(), makers) {
        return None;
    }
    if heard.fields["asked_by"] == subscriber {
        Arc::make_mut(&mut heard.fields)["asked_by"] = json!("you");
    }
    Some(heard)
}

/// What the lookouts heard of agents lately, kept as a source's events
/// are, to test a follow on: each once, the same for whoever tests
/// ([`as_kept`]), with the makers of its task nearest first. Held in
/// memory and written whole at most once a minute, as a shape is.
pub(super) struct Kept {
    file: super::sources::Kept,
    /// What was kept lately, by [`kept_key`]: what several lookouts heard
    /// is kept once.
    seen: super::sources::Seen,
}

impl Kept {
    /// What is kept beside `sources`, the folder the sources keep theirs
    /// in, taken up again.
    pub(super) fn read(sources: &std::path::Path) -> Self {
        Kept {
            file: super::sources::Kept::read(super::sources::recent_file(sources, SOURCE)),
            seen: super::sources::Seen::default(),
        }
    }

    /// Keeps what lookouts heard, each with the lead whose lookout heard
    /// it. `makers` names the agents above an agent, nearest first, and
    /// the side chats among them and it: for an answer, all the way up, as
    /// an answer rises ([`rises`]); otherwise those whose tasks it is
    /// among, as far as a follow of tasks reaches.
    pub(super) fn keep(
        &mut self,
        mut heard: Vec<(String, Event)>,
        makers: impl Fn(&str, bool) -> (Vec<String>, Vec<String>),
    ) {
        // In the order they happened, though their lookouts took turns.
        heard.sort_by_key(|(_, event)| (event.at_ms, event.seq));
        for (lead, mut event) in heard {
            if !self.seen.first(&kept_key(&event)) {
                continue;
            }
            let answer = event.fields["type"] == "answered";
            let of = as_kept(&lead, &mut event);
            let (makers, sides) = makers(&of, answer);
            let makers = json!(makers);
            let line = match sides.is_empty() {
                true => super::sources::recent_line_with(&event, &[("makers", &makers)]),
                false => super::sources::recent_line_with(
                    &event,
                    &[("makers", &makers), ("sides", &json!(sides))],
                ),
            };
            self.file.add(event.at_ms, line);
        }
    }

    /// Writes what changed: at once, or when a minute has passed.
    pub(super) fn flush(&mut self, now: bool) {
        self.file.flush(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(bot: &str, turn: i64, kind: &str, data: Value) -> Value {
        json!({"bot": bot, "turn": turn, "event": kind, "data": data})
    }

    fn reads(outs: Vec<Out>) -> Vec<Pending> {
        (outs.into_iter())
            .filter_map(|out| match out {
                Out::Read(pending) => Some(pending),
                Out::Now(_) => None,
            })
            .collect()
    }

    #[test]
    fn a_test_of_the_tasks_follow_leaves_out_another_leads_as_the_lookout_does() {
        let ended = |bot: &str| {
            super::super::sources::Event::from_json(&json!({"source": SOURCE,
                "id": format!("{bot}/3/ended"), "topic": bot, "text": "done",
                "at_ms": 1, "seq": 0,
                "fields": {"type": "turn.ended", "bot": bot, "turn": 3}}))
            .unwrap()
        };
        let tasks = super::super::subs::Sub::lead("shop.lead", "shop");
        let heard = |sub: &super::super::subs::Sub, bot: &str, makers: &[&str]| {
            let makers: Vec<String> = makers.iter().map(|m| m.to_string()).collect();
            as_heard(sub, "shop.lead", &ended(bot), &makers, &[]).is_some()
        };
        // The project's names, as the first lead's tasks follow hears them:
        // not the other lead's, nor its task's.
        assert!(heard(&tasks, "shop.stray", &[]));
        assert!(!heard(&tasks, "shop.lead.billing", &[]));
        assert!(!heard(&tasks, "shop.invoices", &["shop.lead.billing"]));
        // A follow that names them by the same glob hears them.
        let mut asked = tasks.clone();
        asked.name = "shop".into();
        assert!(heard(&asked, "shop.lead.billing", &[]));
        assert!(heard(&asked, "shop.invoices", &["shop.lead.billing"]));
    }

    #[test]
    fn the_person_s_words_are_quoted_and_steer() {
        let mut activity = Activity::new("calc.lead");
        let pending =
            reads(activity.event(&ev("calc.ui", 3, "accepted", json!({"node": 7})), None, 1));
        assert_eq!(pending.len(), 1);
        let made = built(
            "calc.lead",
            &pending[0],
            Read::Words {
                text: "make the button blue".into(),
                someone: false,
            },
        )
        .unwrap();
        assert_eq!(made.from.as_deref(), Some(PERSON));
        assert_eq!(made.quote, Some(("calc.ui".into(), 3)));
        assert!(made.steer);
        assert!(!made.text.contains("blue"), "the daemon quotes it");
        assert_eq!(made.fields["text"], "make the button blue");
        assert_eq!(made.fields["type"], "wrote");
    }

    #[test]
    fn an_answer_below_is_told_once_on_the_nearest_agent_watched_above() {
        let mut activity = Activity::new("home.lead");
        let above = ["calc.parser".to_owned(), "calc.lead".to_owned()];
        let watches = |bot: &str| bot == "calc.lead";
        let mut below = |event: Value| reads(activity.below(&event, &above, watches, 1));
        let answer = |delivery: &str| json!({"request_id": "answer-0a1b", "delivery": delivery});
        let in_line = |kind: &str, data: Value| json!({"bot": "calc.ui", "turn": null, "message": 4, "event": kind, "data": data});
        // Taken in as a turn starts: on the lead, the nearest watched.
        let started = json!({"request_id": "answer-0a1b", "node": 9});
        let told = below(ev("calc.ui", 3, "accepted", started));
        assert_eq!(told.len(), 1);
        assert_eq!(
            (
                told[0].task.as_str(),
                told[0].maker.as_deref(),
                told[0].turn
            ),
            ("calc.lead", None, 3)
        );
        assert_eq!(
            told[0].kind,
            Kind::Answered {
                asker: "calc.ui".into(),
                node: Some(9),
                from: PERSON.into()
            }
        );
        // Put in line: told then, not again as its turn starts.
        assert_eq!(below(in_line("queued", answer("queue"))).len(), 1);
        let taken = json!({"request_id": "answer-0a1b"});
        assert!(below(ev("calc.ui", 4, "accepted", taken)).is_empty());
        // A steer is told once taken in; one that ends in line never.
        assert!(below(in_line("queued", answer("steer"))).is_empty());
        let steered = json!({"message": 4, "node": 11});
        let told = below(ev("calc.ui", 5, "steered", steered.clone()));
        assert_eq!((told.len(), told[0].turn), (1, 4));
        assert!(below(in_line("queued", answer("steer"))).is_empty());
        assert!(below(in_line("message_ended", json!({}))).is_empty());
        assert!(below(ev("calc.ui", 5, "steered", steered)).is_empty());
        // Another request, or an agent's message, is no answer.
        let person = json!({"request_id": "r-1", "node": 12});
        assert!(below(ev("calc.ui", 6, "accepted", person)).is_empty());
        let agent = json!({"request_id": "answer-0a1b", "from": {"bot": "calc.lead"}});
        assert!(below(ev("calc.ui", 7, "accepted", agent)).is_empty());
        // A person a client named answered: by their name, as written.
        let named = json!({"request_id": "answer-0a1b", "person": "Dana", "node": 14});
        let told = below(ev("calc.ui", 8, "accepted", named));
        let made = built(
            "home.lead",
            &told[0],
            Read::Words {
                text: "the spec".into(),
                someone: false,
            },
        )
        .unwrap();
        assert_eq!(
            made.from.as_deref(),
            Some("Dana answered calc.ui's question")
        );
        assert_eq!(
            (made.fields["from"].as_str(), made.quote.as_ref()),
            (Some("Dana"), None)
        );
        assert_eq!(made.text, "the spec");
        // Nothing above it watched: nothing.
        let none = activity.below(
            &ev("calc.ui", 9, "accepted", json!({"request_id": "answer-1"})),
            &above,
            |_| false,
            1,
        );
        assert!(none.is_empty());
    }

    #[test]
    fn a_bot_s_own_message_under_an_answer_s_request_id_answers_nothing_above() {
        // A bot's own socket sends under its name as origin, and may pick
        // any request id; a name the lookout keeps for its own senders
        // would otherwise read as the person's.
        for bot in ["shop.w1", "automation", "background", "commons"] {
            let mut activity = Activity::new("home.lead");
            let above = ["calc.lead".to_owned()];
            let mut below = |event: Value| reads(activity.below(&event, &above, |_| true, 1));
            let sent = |delivery: &str| json!({"request_id": "answer-0a1b", "origin": bot, "delivery": delivery, "node": 9});
            let in_line = |kind: &str, data: Value| json!({"bot": "calc.ui", "turn": null, "message": 4, "event": kind, "data": data});
            for (kind, delivery) in [("accepted", "queue"), ("queued", "queue")] {
                let event = in_line(kind, sent(delivery));
                assert!(!rises(&event), "{bot} {kind}");
                assert!(below(event).is_empty(), "{bot} {kind}");
            }
            let started = ev("calc.ui", 3, "accepted", sent("steer"));
            assert!(!rises(&started), "{bot}");
            assert!(below(started).is_empty(), "{bot}");
            // Steered in after waiting in line: nothing kept to tell.
            assert!(below(in_line("queued", sent("steer"))).is_empty(), "{bot}");
            let steered = json!({"message": 4, "node": 11});
            assert!(
                below(ev("calc.ui", 5, "steered", steered)).is_empty(),
                "{bot}"
            );
        }
    }

    #[test]
    fn the_subscriber_s_own_message_is_no_event_but_its_turn_s_end_is() {
        let mut activity = Activity::new("calc.lead");
        let from_lead = json!({"from": {"bot": "calc.lead"}, "node": 4});
        assert!(
            reads(activity.event(&ev("calc.ui", 3, "accepted", from_lead), None, 1)).is_empty()
        );
        let ended = reads(activity.event(
            &ev(
                "calc.ui",
                3,
                "turn_finished",
                json!({"status": "completed", "checkpoint": 9}),
            ),
            Some("calc.lead"),
            2,
        ));
        let made = built(
            "calc.lead",
            &ended[0],
            Read::Reply {
                text: "Done, the button is blue.".into(),
                asker: None,
            },
        )
        .unwrap();
        assert_eq!(made.from.as_deref(), Some("calc.ui replied, completed"));
        assert_eq!(made.text, "Done, the button is blue.");
        assert_eq!(made.fields["asked_by"], "you");
        assert_eq!(made.fields["maker"], "calc.lead");
        assert!(!made.steer);
    }

    #[test]
    fn a_turn_a_lookout_note_started_ends_without_an_event() {
        let mut activity = Activity::new("calc.lead");
        let note = json!({"request_id": "lookout-abc", "from": {"bot": null}});
        assert!(
            activity
                .event(&ev("calc.sub", 5, "accepted", note), None, 1)
                .is_empty()
        );
        let ended = ev(
            "calc.sub",
            5,
            "turn_finished",
            json!({"status": "completed"}),
        );
        assert!(activity.event(&ended, None, 2).is_empty());
    }

    #[test]
    fn a_commons_invite_to_a_task_tells_its_lead_nothing() {
        let mut activity = Activity::new("calc.lead");
        let ended = |turn| {
            ev(
                "calc.ui",
                turn,
                "turn_finished",
                json!({"status": "completed", "checkpoint": 9}),
            )
        };
        // An invite, a work round and a golden ticket queue as their own turn.
        for (turn, request) in [
            (5, "commons.invite.store"),
            (7, "commons.round.store.bill"),
            (9, "commons.invite.store.golden"),
        ] {
            let invite = json!({"origin": "commons", "request_id": request,
                "from": {"bot": null}, "node": 4});
            let queued = ev("calc.ui", turn, "queued", invite.clone());
            assert!(activity.event(&queued, None, 1).is_empty());
            let accepted = ev("calc.ui", turn, "accepted", invite);
            assert!(activity.event(&accepted, None, 2).is_empty());
            assert!(activity.event(&ended(turn), None, 3).is_empty());
        }
        // Nor does it brief the task, so the person's next words are news.
        let person =
            reads(activity.event(&ev("calc.ui", 11, "accepted", json!({"node": 12})), None, 4));
        assert_eq!(person.len(), 1);
        assert!(matches!(&person[0].kind, Kind::Words { from, brief: None, .. } if from == PERSON));
        let told = reads(activity.event(&ended(11), None, 5));
        assert!(matches!(&told[0].kind, Kind::Reply { asked_by: Some(by), .. } if by == PERSON));
    }

    #[test]
    fn an_agent_s_message_sent_from_the_commons_is_still_its_words() {
        let mut activity = Activity::new("calc.lead");
        let from_agent = json!({"origin": "commons", "from": {"bot": "shop.w1"}, "node": 4});
        let pending = reads(activity.event(&ev("calc.ui", 3, "accepted", from_agent), None, 1));
        assert!(matches!(&pending[0].kind, Kind::Words { from, .. } if from == "shop.w1"));
    }

    #[test]
    fn a_turn_the_daemon_started_to_tell_of_ended_commands_reaches_the_maker_as_it_ends() {
        // The daemon tells a task of its background commands that ended, a
        // restart's among them, in a turn of its own: its words are no one's,
        // and its end is news to the maker, said or quiet.
        let mut activity = Activity::new("calc.lead");
        let told = json!({"origin": "background", "request_id": "background-1", "node": 13});
        for (turn, text, from) in [
            (
                4,
                "proc:1 ended with the daemon; I'll start it again.",
                "calc.ui replied to background, completed",
            ),
            (5, " ", "calc.ui ended to background, completed"),
        ] {
            let accepted = activity.event(&ev("calc.ui", turn, "accepted", told.clone()), None, 1);
            assert!(reads(accepted).is_empty());
            let ended = reads(activity.event(
                &ev(
                    "calc.ui",
                    turn,
                    "turn_finished",
                    json!({"status": "completed", "checkpoint": 16}),
                ),
                None,
                2,
            ));
            assert_eq!(ended.len(), 1);
            let made = built(
                "calc.lead",
                &ended[0],
                Read::Reply {
                    text: text.into(),
                    asker: None,
                },
            )
            .unwrap();
            assert_eq!(made.from.as_deref(), Some(from));
        }
    }

    #[test]
    fn an_automation_s_quiet_run_is_no_event_but_a_failed_one_is() {
        let mut activity = Activity::new("calc.lead");
        let run = json!({"origin": "automation"});
        activity.event(&ev("calc.cron", 5, "accepted", run.clone()), None, 1);
        let ended = reads(activity.event(
            &ev(
                "calc.cron",
                5,
                "turn_finished",
                json!({"status": "completed"}),
            ),
            None,
            2,
        ));
        let quiet = Read::Reply {
            text: " ".into(),
            asker: None,
        };
        assert_eq!(built("calc.lead", &ended[0], quiet), None);
        activity.event(&ev("calc.cron", 6, "accepted", run), None, 3);
        let failed = reads(activity.event(
            &ev(
                "calc.cron",
                6,
                "turn_finished",
                json!({"status": "failed", "error": "rate_limited"}),
            ),
            None,
            4,
        ));
        let made = built(
            "calc.lead",
            &failed[0],
            Read::Reply {
                text: String::new(),
                asker: None,
            },
        )
        .unwrap();
        assert_eq!(
            made.from.as_deref(),
            Some("calc.cron ended to automation, failed: rate_limited")
        );
    }

    #[test]
    fn a_reply_that_shows_nothing_is_an_ending_and_a_quiet_run_s_is_no_event() {
        let mut activity = Activity::new("calc.lead");
        let finished = |activity: &mut Activity, task: &str, turn, at| {
            reads(activity.event(
                &ev(task, turn, "turn_finished", json!({"status": "completed"})),
                None,
                at,
            ))
        };
        let reply = |text: &str| Read::Reply {
            text: text.into(),
            asker: Some((None, None)),
        };
        // One zero-width space, as models write for an empty reply, or
        // a word joiner and a byte order mark.
        for nothing in ["\u{200B}", "\u{2060}\u{FEFF}\n"] {
            let ended = finished(&mut activity, "calc.ui", 2, 1);
            let made = built("calc.lead", &ended[0], reply(nothing)).unwrap();
            assert_eq!(
                made.from.as_deref(),
                Some("calc.ui ended to the person, completed"),
                "{nothing:?}"
            );
        }
        // Any character that shows is a reply.
        let ended = finished(&mut activity, "calc.ui", 3, 2);
        let made = built("calc.lead", &ended[0], reply("\u{200B}ok")).unwrap();
        assert_eq!(
            made.from.as_deref(),
            Some("calc.ui replied to the person, completed")
        );
        // An automation's run that went well and wrote one is no event.
        activity.event(
            &ev("calc.cron", 5, "accepted", json!({"origin": "automation"})),
            None,
            3,
        );
        let ended = finished(&mut activity, "calc.cron", 5, 4);
        let quiet = Read::Reply {
            text: "\u{200B}".into(),
            asker: None,
        };
        assert_eq!(built("calc.lead", &ended[0], quiet), None);
    }

    #[test]
    fn a_turn_ended_by_a_call_is_an_ending_with_no_reply_to_read() {
        let mut activity = Activity::new("calc.lead");
        let ended = reads(activity.event(
            &ev(
                "calc.ui",
                4,
                "turn_finished",
                json!({"status": "completed", "ended_by_call": true}),
            ),
            None,
            1,
        ));
        assert!(matches!(&ended[0].kind, Kind::Reply { by_call: true, .. }));
        let made = built(
            "calc.lead",
            &ended[0],
            Read::Reply {
                text: String::new(),
                asker: Some((None, None)),
            },
        )
        .unwrap();
        assert_eq!(
            made.from.as_deref(),
            Some("calc.ui ended to the person, completed")
        );
    }

    #[test]
    fn a_turn_not_seen_starting_names_who_asked_once_read() {
        let mut activity = Activity::new("calc.lead");
        let ended = reads(activity.event(
            &ev(
                "calc.ui",
                8,
                "turn_finished",
                json!({"status": "completed"}),
            ),
            None,
            1,
        ));
        let asker = Some((None, None));
        let made = built(
            "calc.lead",
            &ended[0],
            Read::Reply {
                text: "ok".into(),
                asker,
            },
        )
        .unwrap();
        assert_eq!(
            made.from.as_deref(),
            Some("calc.ui replied to the person, completed")
        );
    }

    #[test]
    fn a_script_s_questions_and_margin_notes_are_events_as_its_own_calls_are() {
        let mut activity = Activity::new("calc.lead");
        let plain = activity.event(
            &ev("calc.ui", 2, "tool_completed", json!({"call_id": "s0"})),
            None,
            1,
        );
        assert!(plain.is_empty());
        let pending = reads(activity.event(
            &ev(
                "calc.ui",
                2,
                "tool_completed",
                json!({"call_id": "s1", "stepped": true}),
            ),
            None,
            2,
        ));
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].kind, Kind::Steps { call: "s1".into() });
        // A lifted call's script tells at its end, its handle's answer
        // having told nothing.
        let lifted = reads(activity.event(
            &ev(
                "calc.ui",
                2,
                "lifted_ended",
                json!({"call_id": "s9", "stepped": true, "outcome": "answered"}),
            ),
            None,
            3,
        ));
        assert_eq!(lifted.len(), 1);
        assert_eq!(lifted[0].kind, Kind::Steps { call: "s9".into() });
        let ask = json!({"question": "Ship dark mode first?",
            "options": [{"label": "Yes"}, {"label": "No"}], "recommended": 0})
        .to_string();
        let steps = vec![
            json!({"call_id": "s1/1", "name": "margin", "output": "ok",
                "arguments": json!({"id": "release", "text": "v2"}).to_string()}),
            json!({"call_id": "s1/2", "name": "ask", "output": "asked", "arguments": ask}),
            json!({"call_id": "s1/3", "name": "ask", "output": "no", "failed": true,
                "arguments": ask}),
            json!({"call_id": "s1/4", "name": "margin",
                "arguments": json!({"id": "never", "text": "v3"}).to_string()}),
        ];
        let made = built_all("calc.lead", &pending[0], Read::Steps(steps));
        let froms: Vec<_> = made.iter().map(|event| event.from.as_deref()).collect();
        assert_eq!(
            froms,
            [
                Some("calc.ui put the margin note \"release\""),
                Some("calc.ui asked the person")
            ]
        );
        assert_eq!(made[1].id.as_deref(), Some("calc.ui/2/question/s1/2"));
        assert!(made[1].steer);
        assert!(built_all("calc.lead", &pending[0], Read::Steps(Vec::new())).is_empty());
    }

    #[test]
    fn questions_margin_notes_and_approvals_are_events() {
        let mut activity = Activity::new("calc.lead");
        let ask = json!({"name": "ask", "call_id": "c1", "arguments": json!({"question": "Ship dark mode first?",
            "options": [{"label": "Yes"}, {"label": "No"}], "recommended": 0}).to_string()});
        activity.event(&ev("calc.ui", 2, "tool_started", ask), None, 1);
        let outs = activity.event(
            &ev("calc.ui", 2, "tool_completed", json!({"call_id": "c1"})),
            None,
            2,
        );
        let Some(Out::Now(asked)) = outs.into_iter().next() else {
            panic!("no question")
        };
        assert_eq!(asked.from.as_deref(), Some("calc.ui asked the person"));
        assert!(
            asked.text.starts_with("Ship dark mode first?\n1 Yes"),
            "{}",
            asked.text
        );
        assert!(asked.steer);

        let put = json!({"name": "margin", "call_id": "m1",
            "arguments": json!({"id": "release", "text": "v2"}).to_string()});
        activity.event(&ev("calc.ui", 2, "tool_started", put), None, 3);
        let outs = activity.event(
            &ev("calc.ui", 2, "tool_completed", json!({"call_id": "m1"})),
            None,
            4,
        );
        let Some(Out::Now(noted)) = outs.into_iter().next() else {
            panic!("no margin note")
        };
        assert_eq!(
            noted.from.as_deref(),
            Some("calc.ui put the margin note \"release\"")
        );
        assert_eq!(noted.text, "calc.ui/release");

        let waits =
            json!({"calls": [{"call_id": "x", "gates": ["manual"], "name": "exec", "node": 12}]});
        let pending = reads(activity.event(
            &ev("calc.db", 4, "approval_requested", waits.clone()),
            None,
            5,
        ));
        assert_eq!(pending.len(), 1);
        // Told once a turn, however often it is asked.
        assert!(
            reads(activity.event(&ev("calc.db", 4, "approval_requested", waits), None, 6))
                .is_empty()
        );
        let text = call_text(Some("exec"), Some(r#"{"command": "rm -rf build/"}"#));
        let made = built("calc.lead", &pending[0], Read::Call { name: None, text }).unwrap();
        assert_eq!(
            made.from.as_deref(),
            Some("calc.db waits for the person's approval")
        );
        assert_eq!(made.text, "rm -rf build/");
        assert_eq!(made.fields["call"], "exec");
        assert!(made.details.is_none());
        // One the approver answers is not the person's.
        let auto = json!({"calls": [{"call_id": "y", "gates": ["auto"], "name": "exec"}]});
        assert!(
            reads(activity.event(&ev("calc.db", 4, "approval_requested", auto), None, 7))
                .is_empty()
        );
    }

    #[test]
    fn a_call_the_reviewer_hands_over_names_what_waits_and_why() {
        let mut activity = Activity::new("calc.lead");
        let reason = "not reviewed: the call is too long to show. If your caller wants this, ask them to name the action in a message, then try again.";
        let asked = json!({"call_id": "script-0/3", "request": 1, "tag": "auto", "reason": reason,
            "step_of": "script-0"});
        let pending =
            reads(activity.event(&ev("calc.db", 4, "approval_asked", asked.clone()), None, 1));
        let [pending] = &pending[..] else {
            panic!("{pending:?}")
        };
        assert_eq!(
            pending.kind,
            Kind::Call {
                call: "script-0/3".into(),
                name: None,
                node: None,
                reason: Some(reason.into()),
            }
        );
        // Told once a turn.
        assert!(
            reads(activity.event(&ev("calc.db", 4, "approval_asked", asked), None, 2)).is_empty()
        );
        // Read from the calls waiting: the command it runs, and the reason
        // on its own line.
        let text = call_text(
            Some("shell"),
            Some(r#"{"command":"git push --force origin main"}"#),
        );
        let read = Read::Call {
            name: Some("shell".into()),
            text,
        };
        let made = built("calc.lead", pending, read).unwrap();
        assert_eq!(
            made.from.as_deref(),
            Some("calc.db waits for the person's approval")
        );
        assert_eq!(made.text, "git push --force origin main");
        assert_eq!(made.details.as_deref(), Some(reason));
        assert_eq!(
            (&made.fields["call"], &made.fields["reason"]),
            (&json!("shell"), &json!(reason))
        );
        let note = super::super::sources::line(&super::super::sources::Heard {
            event: made,
            subs: Vec::new(),
            order: 1,
            due: false,
        });
        assert!(
            note.ends_with(&format!("\ngit push --force origin main\n{reason}")),
            "{note}"
        );
        // A tool with no command shows its name and arguments.
        assert_eq!(
            call_text(Some("write"), Some(r#"{"path":"a.md"}"#)),
            r#"write {"path":"a.md"}"#
        );
    }

    #[test]
    fn a_task_that_closed_itself_says_so() {
        let mut activity = Activity::new("calc.lead");
        let call = json!({"name": crate::resolved::TOOL, "call_id": "d",
            "arguments": "{\"name\":\"calc.docs\"}"});
        activity.event(&ev("calc.docs", 3, "tool_started", call), None, 1);
        activity.event(
            &ev("calc.docs", 3, "tool_completed", json!({"call_id": "d"})),
            None,
            2,
        );
        let ended = reads(activity.event(
            &ev(
                "calc.docs",
                3,
                "turn_finished",
                json!({"status": "completed"}),
            ),
            None,
            3,
        ));
        let made = built(
            "calc.lead",
            &ended[0],
            Read::Reply {
                text: "Docs are up.".into(),
                asker: Some((Some("calc.lead".into()), None)),
            },
        )
        .unwrap();
        assert_eq!(
            made.from.as_deref(),
            Some("calc.docs replied, completed, closed itself")
        );
        assert_eq!(made.fields["done"], true);
    }

    #[test]
    fn bounded_calls_evict_oldest_past_cap_without_wiping_active() {
        let mut activity = Activity::new("calc.lead");
        // Insert CALLS + 10 margin calls: oldest 10 are evicted, active ones remain.
        for n in 0..(CALLS + 10) {
            let call = json!({
                "name": crate::margin::TOOL,
                "call_id": format!("m-{n}"),
                "arguments": format!(r#"{{"id":"note-{n}","text":"hi"}}"#),
            });
            activity.event(&ev("calc.docs", 1, "tool_started", call), None, n as i64);
        }
        assert_eq!(activity.margin_calls.len(), CALLS);
        // Oldest entry (m-0) was evicted, while entry m-10 and newest entry survive.
        let evicted = activity.event(
            &ev("calc.docs", 1, "tool_completed", json!({"call_id": "m-0"})),
            None,
            (CALLS + 11) as i64,
        );
        assert!(evicted.is_empty());
        for kept in [10, CALLS - 1, CALLS + 9] {
            let out = activity.event(
                &ev(
                    "calc.docs",
                    1,
                    "tool_completed",
                    json!({"call_id": format!("m-{kept}")}),
                ),
                None,
                (CALLS + 20 + kept) as i64,
            );
            assert_eq!(out.len(), 1, "expected margin event for m-{kept}");
        }

        // Approvals past CALLS evict oldest without wiping recent dedup entries.
        for n in 0..(CALLS + 5) {
            assert!(activity.approval("calc.docs", &format!("a-{n}")));
        }
        assert_eq!(activity.approvals.len(), CALLS);
        assert!(!activity.approval("calc.docs", &format!("a-{}", CALLS + 4)));
        assert!(!activity.approval("calc.docs", "a-5"));
        // Evicted oldest can be inserted again.
        assert!(activity.approval("calc.docs", "a-0"));

        // Reusing a key after remove never causes a stale queue entry to evict it later.
        let mut reused = Activity::new("calc.lead");
        let start = |id: &str| {
            ev(
                "calc.docs",
                1,
                "tool_started",
                json!({
                    "name": crate::margin::TOOL,
                    "call_id": id,
                    "arguments": r#"{"id":"n","text":"hi"}"#,
                }),
            )
        };
        reused.event(&start("reused"), None, 1);
        reused.event(
            &ev(
                "calc.docs",
                1,
                "tool_completed",
                json!({"call_id": "reused"}),
            ),
            None,
            2,
        );
        reused.event(&start("reused"), None, 3);
        for n in 0..(CALLS - 1) {
            reused.event(&start(&format!("other-{n}")), None, (4 + n) as i64);
        }
        let out = reused.event(
            &ev(
                "calc.docs",
                1,
                "tool_completed",
                json!({"call_id": "reused"}),
            ),
            None,
            (CALLS + 10) as i64,
        );
        assert_eq!(
            out.len(),
            1,
            "reinserted key must not be prematurely evicted"
        );
    }
}
