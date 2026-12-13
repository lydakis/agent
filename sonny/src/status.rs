//! `/status`: the project's agents on one card, read from the daemon and
//! Rex with no model call. Its agents are grouped by where they stand, as
//! a thread list is, the lead first in its group: what needs the person,
//! what works, and, folded away, what sits idle and what is closed, done.
//! Each row is one line: what the work is, then who does it (its title,
//! then the agent's name), its state where its group does not say it, for
//! how long, and at the right its code reviews; one that needs the person says what for under
//! it. More, on a key: what it follows, what runs for it in the background
//! and where its window is, and the picked one's model, profile and latest
//! step. A task's own helpers fold under it.
use ratatui::{
    style::{Color, Stylize},
    text::{Line, Span},
};
use std::collections::HashMap;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Default)]
pub struct Row {
    /// The agent's name in its project: `lead`, or the task's.
    pub name: String,
    /// The agent's own name, which a click on its row opens.
    pub bot: String,
    /// What its work is, in the person's words: a task's as started, a
    /// lead's its project's; empty for one with none.
    pub title: String,
    pub state: String,
    /// Whether a turn of its runs.
    pub running: bool,
    /// Seconds its running turn has been at it, or its last turn took.
    pub seconds: Option<u64>,
    /// When its running turn started or its last turn ended (ms), which
    /// orders the rows.
    pub at: Option<u64>,
    pub model: String,
    /// The profile it runs as, its seat's own too: `lead`, `superlead`.
    pub profile: String,
    pub latest: String,
    /// Where it is in Rex: `tab 2`, `tab 1, split`, or empty.
    pub place: String,
    /// The pull request its last reply links, as `owner/repo#N`.
    pub pr: String,
    /// What runs for it with no one typing, as `/background` counts it:
    /// `↻ 2 triggers`, or empty.
    pub background: String,
    /// The icons of the sources it follows, `[sonny.sources.NAME] icon`.
    pub follows: String,
    /// The agent that made it, when one did.
    pub maker: String,
    pub group: Group,
    /// The questions it has open, as [`needing`] counts it while it needs
    /// the person.
    pub questions: usize,
    /// The workflow run this row is, whose strip stands where an
    /// agent's state does.
    pub run: Option<Box<crate::workflow::view::Live>>,
    /// Its line in [`tasks`], once made: a row kept from one count to the
    /// next keeps it.
    pub line: Option<Task>,
}

/// A task as a template note's `tasks()` gives it, shared by every listing
/// of the tasks that holds it.
pub type Task = std::sync::Arc<serde_json::Value>;

/// Where a task stands, as `/status` groups the tasks, in its order.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
)]
pub enum Group {
    /// Waiting on the person's approval or answer, or held on a cause
    /// they can fix.
    NeedsYou,
    /// Its last turn failed: it asks nothing, but it stopped short.
    Failed,
    /// A turn running, queued, paced, or waiting on other tasks;
    /// or one made and not run yet.
    Working,
    /// Its turn ended, or was stopped, with nothing open; a pull request
    /// it opened shows on its row.
    #[default]
    Idle,
    /// Closed, by itself, its lead or the person: nothing left to do now,
    /// until new work reopens it.
    Done,
}

impl Group {
    /// The group as a word for scripts: `needs_you`, `failed`, `working`,
    /// `idle`, `done`.
    pub fn key(self) -> &'static str {
        match self {
            Group::NeedsYou => "needs_you",
            group => group.own(),
        }
    }

    /// The group in a count of `n` of its agents: `1 needs you`,
    /// `2 need you`, `3 working`.
    pub fn counted(self, n: usize) -> &'static str {
        match self {
            Group::NeedsYou if n != 1 => "need you",
            group => group.own(),
        }
    }

    /// The state word a row in this group leaves unsaid: its heading
    /// says it.
    pub fn own(self) -> &'static str {
        match self {
            Group::NeedsYou => NEEDS_YOU,
            Group::Failed => FAILED,
            Group::Working => WORKING,
            Group::Idle => IDLE,
            Group::Done => DONE,
        }
    }

    /// The group's state: its word, mark and hue, as the footer and the
    /// sky count it.
    pub fn state(self) -> State {
        State::of(self.own())
    }

    fn heading(self) -> &'static str {
        match self {
            Group::NeedsYou => "Needs you",
            Group::Failed => "Failed",
            Group::Working => "Working",
            Group::Idle => "Idle",
            Group::Done => "Done",
        }
    }
}

/// The tasks among `rows`, as a template note's `tasks()` gives them:
/// each its name, agent, state, group (`needs_you`, `working`, `idle`,
/// `done`), whether a turn runs, its pull request and latest step, and
/// the agent that made it.
pub fn tasks<R: std::borrow::BorrowMut<Row>>(rows: &mut [R]) -> Vec<Task> {
    (rows.iter_mut())
        .map(|row| row.borrow_mut())
        .filter(|row| row.name != "lead")
        .map(|row| {
            (row.line.get_or_insert_with(|| {
                // Times that hold still while nothing changes: when its turn
                // started, or ended, in seconds, which `| ago` keeps current;
                // and how long its last turn took, once it is over.
                std::sync::Arc::new(serde_json::json!({"name": row.name, "agent": row.bot,
                    "state": row.state, "group": row.group.key(), "running": row.running,
                    "pr": row.pr, "latest": row.latest, "at": row.at.map(|ms| ms / 1000),
                    "seconds": row.seconds.filter(|_| !row.running), "maker": row.maker}))
            }))
            .clone()
        })
        .collect()
}

/// Whether two listings of the tasks say the same: a task either holds is
/// compared only where the two do not share it.
pub fn same_tasks(one: &[Task], other: &[Task]) -> bool {
    one.len() == other.len()
        && (one.iter().zip(other))
            .all(|(one, other)| std::sync::Arc::ptr_eq(one, other) || one == other)
}

/// The pull request `text` links last, as `owner/repo#N`: a GitHub pull
/// or a GitLab merge request.
pub fn pull_request(text: &str) -> Option<String> {
    pull_requests(text).pop()
}

/// Every pull request `text` links, in its order, each once at its last.
pub fn pull_requests(text: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for pr in text
        .split(|c: char| c.is_whitespace() || "()<>[]\"'`".contains(c))
        .filter_map(|word| {
            let rest = word
                .strip_prefix("https://")
                .or_else(|| word.strip_prefix("http://"))?;
            let parts: Vec<&str> = rest.split('/').collect();
            let (repo, number) = match parts.as_slice() {
                [_, owner, repo, "pull", number, ..] => (format!("{owner}/{repo}"), *number),
                [_, path @ .., "-", "merge_requests", number] => (path.join("/"), *number),
                [_, path @ .., "-", "merge_requests", number, _] => (path.join("/"), *number),
                _ => return None,
            };
            let digits: String = number.chars().take_while(char::is_ascii_digit).collect();
            (!digits.is_empty() && !repo.is_empty()).then(|| format!("{repo}#{digits}"))
        })
    {
        found.retain(|seen| *seen != pr);
        found.push(pr);
    }
    found
}

/// What the daemon lists of an agent's turn, as a `bots` row or an
/// `inspect` record holds it: whether a turn runs, the agent's status
/// while it does, what that turn waits on, and how its newest turn that
/// ran ended. Every surface that shows an agent's state reads this much
/// and no more.
#[derive(Clone, Copy)]
pub struct Turn<'a> {
    /// Whether a turn of its runs.
    pub running: bool,
    /// Its status while a turn runs: `running`, `waiting`, `paced`.
    pub status: Option<&'a str>,
    /// What its turn waits on (`waiting_on`): what it waits for, or why
    /// it is held or paced.
    pub waiting_on: &'a serde_json::Value,
    /// Its newest turn that ended having run: its status and the code it
    /// ended with. None for an agent that never ran.
    pub last: Option<(&'a str, Option<&'a str>)>,
}

impl<'a> Turn<'a> {
    /// The turn a `bots` row or an `inspect` record lists, and whether
    /// it says its agent is closed, read in one pass over the row: a list
    /// of thousands reads each row once.
    pub fn of(row: &'a serde_json::Value) -> (Self, bool) {
        static NONE: serde_json::Value = serde_json::Value::Null;
        let (mut running, mut status, mut closed) = (false, None, false);
        let (mut waiting_on, mut last) = (&NONE, &NONE);
        for (key, value) in row.as_object().into_iter().flatten() {
            match key.as_str() {
                "running_turn" => running = !value.is_null(),
                "status" => status = value.as_str(),
                "waiting_on" => waiting_on = value,
                "last" => last = value,
                "closed_ms" => closed = !value.is_null(),
                _ => {}
            }
        }
        let last = (!running && last.is_object()).then(|| {
            (
                last["status"].as_str().unwrap_or(""),
                last["error"].as_str(),
            )
        });
        let turn = Turn {
            running,
            status,
            waiting_on,
            last,
        };
        (turn, closed)
    }
}

/// What Sonny knows of an agent beside what the daemon lists of its turn.
pub struct Beside<'a> {
    /// A question of its is open, or a call of its waits on the person.
    pub needs_you: bool,
    /// Whether the calls that wait on the person were listed: a call that
    /// waits on approval and is none of theirs waits on its reviewer;
    /// unlisted, it may be theirs.
    pub listed: bool,
    /// Closed, done, by itself, its lead or the person.
    pub done: bool,
    /// How an agent it waits on is named where it is shown.
    pub name: &'a dyn Fn(&str) -> String,
}

/// How an agent's state is drawn: its mark's color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hue {
    NeedsYou,
    Failed,
    Live,
    Muted,
}

/// An agent's state as every surface shows it: its word, its group, and
/// its mark in its hue, all from [`State::of`]'s one table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub word: String,
    pub group: Group,
    pub mark: &'static str,
    pub hue: Hue,
}

// The States table's words, each written here and nowhere else.
/// A question is open, or a call waits on the person's approval.
pub const NEEDS_YOU: &str = "needs you";
/// Its turn waits on something only the person can fix ([`persons`]),
/// before the cause.
pub const HELD: &str = "held: ";
/// Its turn ended in an error.
pub const FAILED: &str = "failed";
/// A turn runs.
pub const WORKING: &str = "working";
/// It waits on its own tasks or its reviewer, before whom.
pub const WAITING_ON: &str = "waiting on ";
/// Who a call that waits on a reviewer waits on.
pub const REVIEWER: &str = "its reviewer";
/// Its turn waits in line.
pub const QUEUED: &str = "queued";
/// Its turn waits on something Sonny tries again by itself: a backoff, a
/// rate limit, a usage limit, a stalled stream. Why and when are said
/// beside it ([`pacing`]).
pub const PACED: &str = "paced";
/// It was made and has not run yet.
pub const STARTING: &str = "starting";
/// Its turn ended and nothing is open: it rests, until it or the person
/// picks the work up again, or it is closed, done.
pub const IDLE: &str = "idle";
/// Its turn ended with the model saying nothing: no failure, and not a
/// reply either.
pub const QUIET: &str = "no reply";
/// The person ended its turn.
pub const INTERRUPTED: &str = "interrupted";
/// Closed, done, by itself, its lead or the person, until new work
/// reopens it.
pub const DONE: &str = "done";

// Built, with no row in the States table: kept as built until the
// Rulebook rules on them.
/// A turn the daemon's stop parked, which its next start goes on with.
pub const PARKED: &str = "parked by a restart";
/// A turn the pull cord parked until work resumes.
pub const PAUSED: &str = "paused";
/// An agent that is gone.
pub const REMOVED: &str = "removed";

impl State {
    /// The state a `word` of the table is: its group, mark and hue. A
    /// word the table does not have is drawn as idle, as is a turn whose
    /// end it does not know ([`state`]); no surface writes one of its own.
    pub fn of(word: impl Into<String>) -> Self {
        let word = word.into();
        let (group, mark, hue) = match word.as_str() {
            NEEDS_YOU => (Group::NeedsYou, "?", Hue::NeedsYou),
            held if held.starts_with(HELD) => (Group::NeedsYou, "?", Hue::NeedsYou),
            FAILED => (Group::Failed, "✗", Hue::Failed),
            WORKING => (Group::Working, "●", Hue::Live),
            QUEUED | STARTING | PARKED | PAUSED | PACED => (Group::Working, "◌", Hue::Muted),
            waits if waits.starts_with(WAITING_ON) => (Group::Working, "◌", Hue::Muted),
            INTERRUPTED | REMOVED => (Group::Idle, "■", Hue::Muted),
            DONE => (Group::Done, "✓", Hue::Muted),
            _ => (Group::Idle, "○", Hue::Muted),
        };
        State {
            word,
            group,
            mark,
            hue,
        }
    }

    /// Its mark, alone, in its hue.
    pub fn sign(&self) -> Span<'static> {
        let mark = Span::raw(self.mark);
        match self.hue {
            Hue::NeedsYou => mark.fg(Color::Yellow).bold(),
            Hue::Failed => mark.fg(Color::Red),
            Hue::Live => mark.fg(Color::Cyan),
            Hue::Muted => mark.dim(),
        }
    }
}

/// An agent's state, from what the daemon lists of its `turn` and what
/// Sonny knows `beside` it: the one function every surface that shows a
/// state calls. Done once closed and no turn runs; needs you while it
/// waits on the person; held on a cause the person can fix; while a turn
/// runs, waiting on its tasks or its reviewer, paced, or working; else as
/// its newest turn ended, or starting before it ran. A turn whose end the
/// table has no word for rests, idle: the daemon's word stays in the
/// protocol.
pub fn state(turn: &Turn, beside: &Beside) -> State {
    State::of(word(turn, beside))
}

fn word(turn: &Turn, beside: &Beside) -> String {
    if beside.done && !turn.running {
        return DONE.into();
    }
    if beside.needs_you {
        return NEEDS_YOU.into();
    }
    let on = turn.waiting_on;
    let blocked = &on["blocked"];
    if let Some(code) = blocked["code"].as_str().filter(|code| persons(code)) {
        let (what, _) = held_cause(code, blocked["detail"].as_str());
        return format!("{HELD}{what}");
    }
    if turn.running {
        return match turn.status {
            // A call a reviewer weighs waits on no one here; unlisted, the
            // call may be the person's.
            Some("waiting") if on["approval"] == true => match beside.listed {
                true => format!("{WAITING_ON}{REVIEWER}"),
                false => NEEDS_YOU.into(),
            },
            Some("waiting") => {
                let named: Vec<String> = (on["handles"].as_array().into_iter().flatten())
                    .filter_map(serde_json::Value::as_str)
                    .map(|handle| (beside.name)(&crate::calls::handle_bot(handle)))
                    .collect();
                // A call that waits on no agent (its client's answer, a
                // load) is the turn at work.
                match named.is_empty() {
                    true => WORKING.into(),
                    false => format!("{WAITING_ON}{}", named.join(", ")),
                }
            }
            Some("paced") if on["stopped"] == true => PARKED.into(),
            Some("paced") if on["paused"] == true => PAUSED.into(),
            Some("paced") => PACED.into(),
            _ => WORKING.into(),
        };
    }
    match turn.last {
        None => STARTING,
        Some(("failed", Some(crate::EMPTY))) => QUIET,
        Some(("failed", _)) => FAILED,
        Some(("interrupted", _)) => INTERRUPTED,
        Some(_) => IDLE,
    }
    .into()
}

/// Why a paced turn waits and when it tries again, from what it waits
/// on (`waiting_on`) at `now` in milliseconds: `stream stalled · retries
/// 16:23`, the time left out where the daemon gives none.
pub fn pacing(on: &serde_json::Value, now: u64) -> String {
    let why = why(on);
    match retries(on, now) {
        Some(when) => format!("{why} · {when}"),
        None => why,
    }
}

/// Why a paced turn waits (`waiting_on`), in [`cause`]'s words: what
/// failed, for a backoff or a hold Sonny tries again by itself; else its
/// provider's pool, closed by a rate limit.
pub fn why(on: &serde_json::Value) -> String {
    let code = on["retrying"].as_str().or(on["blocked"]["code"].as_str());
    cause(code.unwrap_or("provider_rate_limited"))
}

/// When a paced turn (`waiting_on`) tries again, at `now` in
/// milliseconds: `retries 16:23`, under a minute off `retries in 12s`,
/// on another day as a question's card says a time. None where the
/// daemon gives no time.
pub fn retries(on: &serde_json::Value, now: u64) -> Option<String> {
    let at = on["resume_at_ms"].as_u64()?;
    Some(match at.saturating_sub(now) {
        0 => "retries now".to_owned(),
        left if left < 60_000 => format!("retries in {}s", left.div_ceil(1000)),
        _ => format!(
            "retries {}",
            crate::asks::clock((at / 1000) as i64, (now / 1000) as i64)
        ),
    })
}

/// A state word's mark, alone, in its hue, as [`State::of`] draws it.
pub fn sign(state: &str) -> Span<'static> {
    State::of(state).sign()
}

/// A state's mark and the space after it, as rows lead with it.
pub fn mark(state: &str) -> Span<'static> {
    let sign = sign(state);
    Span::styled(format!("{} ", sign.content), sign.style)
}

/// A daemon status word as a tool's output prints it (`agent ls`,
/// `list_agents`), marked as it was before the States table had one
/// function: the protocol's own word, which is no state of the table's.
pub fn protocol_mark(status: &str) -> Span<'static> {
    let word = match status {
        FAILED | INTERRUPTED | QUEUED | IDLE => status,
        "completed" => IDLE,
        "waiting" => QUEUED,
        _ => return Span::raw("· ").dim(),
    };
    mark(word)
}

/// A reply's first line of prose: fenced blocks and headings skipped,
/// list markers and emphasis left out.
pub fn plain_line(text: &str) -> String {
    let mut fence = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            fence = !fence;
            continue;
        }
        if fence || trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let trimmed = ["- ", "* ", "+ ", "> "]
            .iter()
            .find_map(|m| trimmed.strip_prefix(m))
            .unwrap_or(trimmed);
        return trimmed.replace("**", "").replace('`', "");
    }
    String::new()
}

/// The groups `/status` folds to their headings until opened: Idle and
/// Done, so what shows is what works and what needs the person.
pub const FOLDS: [Group; 2] = [Group::Idle, Group::Done];

/// How much `/status` says past each row's agent, state and time, which
/// every row has, with its code reviews and what a row that needs the
/// person waits for: nothing more (`Quiet`, as it opens); the rest of what
/// each row tracks at its right and the picked one's model, profile and
/// latest step (`Picked`); or all
/// of that for every row, for `sonny status`'s text.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Details<'a> {
    Quiet,
    Picked(Option<&'a str>),
    All,
}

/// What `/status` shows of a project: its agents by group, the lead first
/// in its own, one line each, a task's own helpers folded under it; Idle and Done
/// folded to their headings unless `open` holds their group, and helpers
/// unless `helpers` holds their task. The line each agent's row is
/// on, with its bot, for a click there to open it; each fold's line, for a
/// click to open or shut its group; and each helpers line, with its task.
pub struct Card {
    pub lines: Vec<Line<'static>>,
    pub named: Vec<(usize, String)>,
    pub folds: Vec<(usize, Group)>,
    pub helpers: Vec<(usize, String)>,
    /// Each row of a task with several agents: its line, the task
    /// ([`task_of`]), and its most pressing agent, where `enter` goes.
    pub tasks: Vec<(usize, String, String)>,
    /// Each question's row of [`Asked`]: its line and its question's key.
    pub questions: Vec<(usize, String)>,
    /// Each option under a question: its line, the columns it takes, its
    /// question's key and its number (from 1), which a click answers it
    /// with.
    pub options: Vec<(usize, std::ops::Range<usize>, String, usize)>,
}

/// The open questions of the agents `/status` lists, oldest first, in a
/// section after the last group, `Asks`: each in short, its row and its
/// options on the row under it, or with `whole` (`m more`) its whole
/// card, the one `picked` (by [`crate::asks::Ask::key`]) whole too. The
/// one `answered` here folds to its answer, its label, until it leaves.
/// `name` is how a question's asker is shown.
pub struct Asked<'a> {
    pub asks: &'a [crate::asks::Ask],
    /// The window's own agent, asker of a question with no task.
    pub own: &'a str,
    pub whole: bool,
    pub picked: Option<&'a str>,
    pub answered: Option<(&'a str, &'a str)>,
    pub name: &'a dyn Fn(&crate::asks::Ask) -> String,
    /// Each open question's rows as last laid out, by its key: laid out
    /// again only when it is picked or let go, or the width changes.
    pub drawn: &'a std::cell::RefCell<Drawn>,
}

/// A question's rows as [`Asked::drawn`] keeps them: the width, pick and
/// whether whole they were laid out at, the rows, and where each option
/// is.
pub type Drawn = std::collections::HashMap<String, ((usize, bool, bool), QuestionRows)>;
pub type QuestionRows = std::rc::Rc<(Vec<Line<'static>>, Vec<OptionAt>)>;

/// Where an option is among a question's rows: the row, the columns it
/// takes, and its number (from 1).
pub type OptionAt = (usize, std::ops::Range<usize>, usize);

/// The task a numbered agent is one of, and its number: `calc.errors`
/// and 2 for `calc.errors.2`. A task with several agents names them so,
/// in the order they started; one with one agent has no number.
pub fn task_of(bot: &str) -> Option<(&str, u64)> {
    let (task, n) = bot.rsplit_once('.')?;
    if task.is_empty() || n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((task, n.parse().ok()?))
}

/// The tasks with several agents among `listed`, by the task: its
/// agents in the order of their numbers, so a row does not move when one
/// starts or ends a turn. A helper, a workflow and the lead are no task's.
fn several<'a>(
    listed: &[&'a Row],
    helping: &std::collections::HashSet<&str>,
    boards: bool,
) -> HashMap<&'a str, Vec<&'a Row>> {
    let mut tasks: HashMap<&str, Vec<(u64, &Row)>> = HashMap::new();
    // With boards off (`crate::board::on`) a task has one agent, and each
    // agent is its own row, as before.
    if !boards {
        return HashMap::new();
    }
    for row in listed {
        if row.name == "lead" || row.run.is_some() || helping.contains(row.bot.as_str()) {
            continue;
        }
        if let Some((task, n)) = task_of(&row.bot) {
            tasks.entry(task).or_default().push((n, *row));
        }
    }
    (tasks.into_iter())
        .filter(|(_, agents)| agents.len() > 1)
        .map(|(task, mut agents)| {
            agents.sort_by_key(|(n, _)| *n);
            (task, agents.into_iter().map(|(_, row)| row).collect())
        })
        .collect()
}

/// A task's most pressing agent, whose mark its row shows: by group,
/// then one whose turn runs, then by name.
fn pressing<'a>(agents: &[&'a Row]) -> &'a Row {
    (agents.iter().copied())
        .min_by_key(|row| (row.group, !row.running))
        .expect("a task has agents")
}

/// The count a task's row says where an agent's name would be: `4
/// agents`, or folded, `▸ 4 agents, 2 working`.
fn agents_said(agents: &[&Row], shut: bool) -> String {
    let n = agents.len();
    if !shut {
        return format!("{n} agents");
    }
    let mut said = format!("▸ {n} agents");
    for state in [Group::NeedsYou, Group::Failed, Group::Working] {
        let k = agents.iter().filter(|a| a.group == state).count();
        if k > 0 {
            said.push_str(&format!(", {k} {}", state.counted(k)));
        }
    }
    said
}

/// The agents `/status` lists, in the rows' order: the lead, and each
/// task whose line of makers leads to no other task; a task's helpers by
/// the task the lead's line started, and listed too when one needs the
/// person.
struct Listing<'a> {
    listed: Vec<&'a Row>,
    under: HashMap<String, Vec<&'a Row>>,
    /// The bots that are some task's helpers.
    helping: std::collections::HashSet<&'a str>,
}

fn listing<R: std::borrow::Borrow<Row>>(rows: &[R]) -> Listing<'_> {
    let rows = || rows.iter().map(|row| row.borrow());
    let tasks: Vec<&Row> = rows().filter(|r| r.name != "lead").collect();
    // A task's own helpers fold under the task the lead's line started:
    // each row by the top of its line of makers among the tasks.
    let by_bot: HashMap<&str, &Row> = tasks.iter().map(|r| (r.bot.as_str(), *r)).collect();
    let top = |row: &Row| -> Option<String> {
        let mut at = row;
        let mut seen = 0;
        while let Some(maker) = by_bot.get(at.maker.as_str()) {
            at = maker;
            seen += 1;
            // A ring of makers leads to no task.
            if seen > by_bot.len() {
                return None;
            }
        }
        (at.bot != row.bot).then(|| at.bot.clone())
    };
    let mut under: HashMap<String, Vec<&Row>> = HashMap::new();
    let mut helping = std::collections::HashSet::new();
    // The lead is listed first in its group, as one of the agents.
    let mut listed: Vec<&Row> = rows().filter(|r| r.name == "lead").collect();
    for row in &tasks {
        match top(row) {
            // One that needs the person or failed is listed there too.
            Some(parent) => {
                if matches!(row.group, Group::NeedsYou | Group::Failed) {
                    listed.push(row);
                }
                helping.insert(row.bot.as_str());
                under.entry(parent).or_default().push(row);
            }
            None => listed.push(row),
        }
    }
    Listing {
        listed,
        under,
        helping,
    }
}

/// What each of `/status`'s groups counts, as its head counts it: every
/// question open of the agents that need the person ([`needing`]), and the
/// agents of every other group. The footer, **Projects** and the sky show
/// these same counts; a group's heading counts its rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Counts {
    pub needs_you: usize,
    pub failed: usize,
    pub working: usize,
    pub idle: usize,
    pub done: usize,
}

impl Counts {
    pub fn of(self, group: Group) -> usize {
        match group {
            Group::NeedsYou => self.needs_you,
            Group::Failed => self.failed,
            Group::Working => self.working,
            Group::Idle => self.idle,
            Group::Done => self.done,
        }
    }
}

/// What one agent that needs the person counts for, wherever a count of
/// what needs them is shown: each question it has open, and one for a
/// call held for their approval with none open.
pub fn needing(questions: usize) -> usize {
    questions.max(1)
}

/// The agents that need the person, each with the questions its row has
/// open.
pub type Open = HashMap<String, usize>;

/// Each agent of `rows` that needs the person, as [`Open`] has it.
pub fn open<R: std::borrow::Borrow<Row>>(rows: &[R]) -> Open {
    (rows.iter().map(|row| row.borrow()))
        .filter(|row| row.group == Group::NeedsYou)
        .map(|row| (row.bot.clone(), row.questions))
        .collect()
}

/// `/status`'s groups in the page's order.
pub const GROUPS: [Group; 5] = [
    Group::NeedsYou,
    Group::Failed,
    Group::Working,
    Group::Idle,
    Group::Done,
];

/// See [`Counts`].
pub fn counts(rows: &[Row]) -> Counts {
    tally(&listing(rows).listed)
}

fn tally(listed: &[&Row]) -> Counts {
    let n = |group| listed.iter().filter(|r| r.group == group).count();
    Counts {
        needs_you: (listed.iter())
            .filter(|r| r.group == Group::NeedsYou)
            .map(|r| needing(r.questions))
            .sum(),
        failed: n(Group::Failed),
        working: n(Group::Working),
        idle: n(Group::Idle),
        done: n(Group::Done),
    }
}

/// The agents `rows` lists, by their own names.
pub fn bots<R: std::borrow::Borrow<Row>>(rows: &[R]) -> std::collections::HashSet<String> {
    rows.iter().map(|row| row.borrow().bot.clone()).collect()
}

/// The profiles `rows`' agents were made as.
pub fn profiles<R: std::borrow::Borrow<Row>>(rows: &[R]) -> std::collections::HashSet<String> {
    rows.iter()
        .map(|row| row.borrow().profile.clone())
        .collect()
}

/// See [`Card`].
pub fn card(
    project: &str,
    rows: &[Row],
    width: usize,
    open: &[Group],
    details: Details,
    helpers: &[String],
) -> Card {
    card_after(project, rows, 0, width, open, details, helpers, None)
}

/// [`card`], `since` seconds after `rows` were read: each running turn's
/// time counts on by that much.
#[allow(clippy::too_many_arguments)]
pub fn card_after(
    project: &str,
    rows: &[Row],
    since: u64,
    width: usize,
    open: &[Group],
    details: Details,
    helpers: &[String],
    asked: Option<&Asked>,
) -> Card {
    let mut named = Vec::new();
    let mut questions = Vec::new();
    let mut folds = Vec::new();
    let mut toggles = Vec::new();
    let mut task_rows = Vec::new();
    let Listing {
        listed,
        under,
        helping,
    } = listing(rows);
    // A task with several agents is one row, in the group of its most
    // pressing agent, its agents under it wherever they stand.
    let tasks = several(&listed, &helping, crate::board::on());
    let mut leads: HashMap<&str, &str> = HashMap::new();
    let mut members = std::collections::HashSet::new();
    for (task, agents) in &tasks {
        leads.insert(pressing(agents).bot.as_str(), task);
        members.extend(agents.iter().map(|row| row.bot.as_str()));
    }
    let mut out = vec![head_of(project, &listed)];
    let shown = |row: &Row| match details {
        Details::All => true,
        Details::Picked(picked) => picked == Some(row.bot.as_str()),
        Details::Quiet => false,
    };
    // The agents whose questions `Asks` lists, which say them there.
    let asking: Option<std::collections::HashSet<&str>> = asked.map(|asked| {
        (asked.asks.iter())
            .map(|ask| {
                ask.task
                    .as_ref()
                    .map_or(asked.own, |task| task.bot.as_str())
            })
            .collect()
    });
    let said = Said {
        trackers: details != Details::Quiet,
        asking: asking.as_ref(),
    };
    // The titles share a column, so the names after them line up: as wide
    // as the widest, a helper's counted from its indent, and narrow enough
    // that the widest name still fits after it.
    let titled: Vec<(&Row, usize)> = (listed.iter().map(|row| (*row, 0)))
        .chain((under.values().flatten()).map(|row| (*row, 2)))
        .filter(|(row, _)| !row.title.is_empty() && row.run.is_none())
        .collect();
    let names = (titled.iter()).map(|(row, _)| row.name.width()).max();
    let titles = (titled.iter())
        .map(|(row, indent)| indent + crate::title::width(&row.title))
        .max()
        .unwrap_or(0)
        .min(width.saturating_sub(5 + names.unwrap_or(0)));
    for group in GROUPS {
        let in_group: Vec<&&Row> = (listed.iter())
            .filter(|r| r.group == group)
            .filter(|r| !members.contains(r.bot.as_str()) || leads.contains_key(r.bot.as_str()))
            .collect();
        if in_group.is_empty() {
            continue;
        }
        out.push(Line::default());
        let n = in_group.len();
        let opened = open.contains(&group);
        let mut heading = vec![
            Span::raw(group.heading()).bold(),
            Span::raw(format!(" · {n}")).dim(),
        ];
        // Idle and Done fold to their headings, as a fold of calls does:
        // ▸ shut, ▾ open.
        let folding = FOLDS.contains(&group);
        let shut = folding && !opened;
        if folding {
            folds.push((out.len(), group));
            heading.push(Span::raw(if shut { " ▸" } else { " ▾" }).dim());
        }
        out.push(Line::from(heading));
        let showing = if shut { 0 } else { n };
        for row in in_group.iter().take(showing) {
            let agents: Vec<&Row> = match leads.get(row.bot.as_str()) {
                Some(task) => {
                    // The task's row: its most pressing agent's mark, its
                    // title, and its agents counted where a name would be.
                    let agents = &tasks[task];
                    let shut = helpers.iter().any(|h| h == task);
                    task_rows.push((out.len(), (*task).to_owned(), row.bot.clone()));
                    out.push(task_line(row, task, agents, shut, titles, width));
                    match shut {
                        true => Vec::new(),
                        false => agents.clone(),
                    }
                }
                None => vec![**row],
            };
            // A task's agents two columns in from its title.
            let indent = match leads.contains_key(row.bot.as_str()) {
                true => "    ",
                false => "",
            };
            for row in agents {
                named.push((out.len(), row.bot.clone()));
                out.extend(match indent {
                    "" => row_lines(row, since, width, "", titles, shown(row), said),
                    _ => agent_lines(row, since, width, 5 + titles, shown(row), said),
                });
                let Some((fold, helped)) = helpers_fold(row, indent, &under, &helping, helpers)
                else {
                    continue;
                };
                toggles.push((out.len(), row.bot.clone()));
                out.push(fold);
                let indent = format!("{indent}  ");
                for helper in helped {
                    named.push((out.len(), helper.bot.clone()));
                    out.extend(row_lines(
                        helper,
                        since,
                        width,
                        &indent,
                        titles,
                        shown(helper),
                        said,
                    ));
                }
            }
        }
    }
    // The open questions after the last group.
    let mut options = Vec::new();
    if let Some(asked) = asked.filter(|asked| !asked.asks.is_empty()) {
        // An answer counts down at once, its fold still drawn.
        let open = (asked.asks.iter())
            .filter(|ask| asked.answered.is_none_or(|(key, _)| ask.key() != key))
            .count();
        out.push(Line::default());
        out.push(Line::from(vec![
            Span::raw(ASKS).bold(),
            Span::raw(format!(" · {open}")).dim(),
        ]));
        for ask in asked.asks {
            let key = ask.key();
            let answer =
                (asked.answered).and_then(|(answered, label)| (answered == key).then_some(label));
            let laid = (width, asked.picked == Some(key.as_str()), asked.whole);
            let drawn = match answer {
                Some(_) => None,
                None => (asked.drawn.borrow().get(&key))
                    .filter(|(at, _)| *at == laid)
                    .map(|(_, rows)| rows.clone()),
            };
            let drawn = drawn.unwrap_or_else(|| {
                let (width, picked, whole) = laid;
                let by = (asked.name)(ask);
                let rows = std::rc::Rc::new(question_lines(ask, &by, width, picked, whole, answer));
                if answer.is_none() {
                    (asked.drawn.borrow_mut()).insert(key.clone(), (laid, rows.clone()));
                }
                rows
            });
            let (rows, at) = &*drawn;
            questions.push((out.len(), key.clone()));
            options.extend(
                (at.iter()).map(|(at, cols, n)| (out.len() + at, cols.clone(), key.clone(), *n)),
            );
            out.extend(rows.iter().cloned());
        }
    }
    Card {
        lines: out,
        named,
        folds,
        helpers: toggles,
        tasks: task_rows,
        questions,
        options,
    }
}

/// Open questions as **Projects** draws a project's beside its agents,
/// `width` wide: a blank row, `Asks · N`, then each question in short as
/// `/status` draws it, its first row with the agent `who` says asked it,
/// by the name it shows and itself; and where each option is, its line,
/// columns, question's key and number.
#[allow(clippy::type_complexity)]
pub fn asks_short(
    asks: &[crate::asks::Ask],
    who: &dyn Fn(&crate::asks::Ask) -> (String, String),
    width: usize,
) -> (
    Vec<(Line<'static>, Option<String>)>,
    Vec<(usize, std::ops::Range<usize>, String, usize)>,
) {
    let mut out = Vec::new();
    let mut options = Vec::new();
    if asks.is_empty() {
        return (out, options);
    }
    out.push((Line::default(), None));
    out.push((
        Line::from(vec![
            Span::raw(format!(" {ASKS}")).bold(),
            Span::raw(format!(" · {}", asks.len())).dim(),
        ]),
        None,
    ));
    for ask in asks {
        let (name, bot) = who(ask);
        let (rows, at) = question_lines(ask, &name, width, false, false, None);
        let key = ask.key();
        options
            .extend((at.into_iter()).map(|(at, cols, n)| (out.len() + at, cols, key.clone(), n)));
        for (row, line) in rows.into_iter().enumerate() {
            out.push((line, (row == 0).then(|| bot.clone())));
        }
    }
    (out, options)
}

/// The heading of the open questions of the agents `/status` lists.
pub const ASKS: &str = "Asks";

/// Where a question's text starts on its row, past ` ? `: its options
/// and its card line up under it.
const INSET: &str = "   ";

/// `ask`'s rows in its section, and where each option is: its `?`, the
/// question cut with `…`, and at the right the asker `by`, a link; then,
/// not `whole`, its options on the row under it in line with the
/// question's words ([`options_short`]), and on a row of its own none for
/// a question answered in typed words. `whole`, its card under it as the
/// conversation draws it (why, the options, what happens meanwhile),
/// three columns in, and picked, the question whole, wrapped if it must
/// be. A question whose yes approves an action (`covers`) is always
/// whole. Picked, it is reversed from its `?` to one column past it.
/// `answered` here with a label, it folds to two rows: `✓`, the question
/// and the asker, then `└ Answered · LABEL`.
fn question_lines(
    ask: &crate::asks::Ask,
    by: &str,
    width: usize,
    picked: bool,
    whole: bool,
    answered: Option<&str>,
) -> (Vec<Line<'static>>, Vec<OptionAt>) {
    let question = (ask.question.split_whitespace())
        .collect::<Vec<_>>()
        .join(" ");
    let by = Span::raw(by.to_owned()).fg(Color::Blue);
    // The question's room, its mark before it and two columns and the
    // asker after.
    let room = width.saturating_sub(INSET.width() + 2 + by.width());
    let at_right = |mut line: Line<'static>, by: Span<'static>| {
        let gap = width.saturating_sub(line.width() + by.width()).max(2);
        line.spans.push(Span::raw(" ".repeat(gap)));
        line.spans.push(by);
        line
    };
    if let Some(label) = answered {
        let state = crate::asks::State::Answered(label.to_owned());
        let first = Line::from(vec![
            Span::raw(" ✓ ").fg(Color::Green),
            Span::raw(crate::transcript::cut(&question, room)),
        ]);
        let mut stands = vec![Span::raw(format!("{INSET}└ "))];
        stands.extend(crate::asks::stands(ask, &state).unwrap_or_default());
        return (vec![at_right(first, by), Line::from(stands)], Vec::new());
    }
    // A yes that approves an action is never taken in short: what it
    // covers, and the card's why and options, are always shown.
    let whole = whole || ask.covers.is_some();
    let mark = || Span::raw("?").bold().fg(Color::Yellow);
    let mut out = match picked && whole {
        // In short the pick moves no row: one row, picked or not.
        false => {
            let mut first = Line::from(vec![
                Span::raw(" "),
                mark(),
                Span::raw(" "),
                Span::raw(crate::transcript::cut(&question, room)),
            ]);
            if picked {
                crate::list::pick(&mut first);
            }
            vec![at_right(first, by)]
        }
        // Whole, reversed as the pick is from its `?` to a column past
        // the question; the asker after it on its first row.
        true => {
            let rows = crate::transcript::wrap(
                Line::from(question),
                room.saturating_sub(1).max(1) + 2,
                Span::raw("? ").bold().fg(Color::Yellow),
                Span::raw("  "),
            );
            let mut out: Vec<Line<'static>> = (rows.into_iter())
                .map(|row| {
                    let mut row = Line::from([vec![Span::raw(" ")], row.spans].concat());
                    crate::list::pick(&mut row);
                    row
                })
                .collect();
            if let Some(first) = out.first_mut() {
                *first = at_right(std::mem::take(first), by);
            }
            out
        }
    };
    if !whole {
        let (rows, options) = options_short(ask, width.saturating_sub(INSET.width()));
        let options = (options.into_iter())
            .map(|(row, cols, n)| {
                let cols = cols.start + INSET.width()..cols.end + INSET.width();
                (out.len() + row, cols, n)
            })
            .collect();
        out.extend(rows.into_iter().map(|row| {
            let mut spans = vec![Span::raw(INSET)];
            spans.extend(row);
            Line::from(spans)
        }));
        return (out, options);
    }
    let card = crate::asks::card(
        ask,
        &crate::asks::State::Open,
        false,
        width.saturating_sub(INSET.width()),
    );
    let options = (card.options.iter().enumerate())
        .map(|(n, at)| {
            let row = (out.len() + at).saturating_sub(card.question.end);
            (row, 0..width, n + 1)
        })
        .collect();
    out.extend(
        card.rows[card.question.end..]
            .iter()
            .map(|row| Line::from([vec![Span::raw(INSET)], row.spans.clone()].concat())),
    );
    (out, options)
}

/// A question's options in short, `room` wide: each its number in the
/// text's own weight, its label in bold and ` · recommended` muted where
/// it is, three columns between, going on to the next row at an option,
/// one too long for a row alone cut at a word with `…`; then, muted, when
/// it goes ahead or is raised again ([`crate::asks::by_when`]), after the
/// last option or on a row of its own. The rows, and each option's row,
/// columns and number.
fn options_short(ask: &crate::asks::Ask, room: usize) -> (Vec<Vec<Span<'static>>>, Vec<OptionAt>) {
    const GAP: &str = "   ";
    let mut rows: Vec<Vec<Span<'static>>> = Vec::new();
    let mut at = Vec::new();
    // Each piece, and whether it is an option, by its number.
    let options = ask.options.iter().enumerate().map(|(n, choice)| {
        let number = format!("{} ", n + 1);
        let label = (choice.label.split_whitespace())
            .collect::<Vec<_>>()
            .join(" ");
        let recommended = match ask.recommended == Some(n) {
            true => crate::asks::RECOMMENDED,
            false => "",
        };
        let fits = room.saturating_sub(number.width() + recommended.width());
        let label = crate::title::cut(&label, fits);
        let spans = vec![
            Span::raw(number),
            Span::raw(label).bold(),
            Span::raw(recommended).dim(),
        ];
        (spans, Some(n + 1))
    });
    let when = crate::asks::by_when(ask, crate::asks::now())
        .map(|when| (vec![Span::raw(crate::title::cut(&when, room)).dim()], None));
    let mut used = 0;
    for (mut spans, n) in options.chain(when) {
        let wide: usize = spans.iter().map(|span| span.width()).sum();
        if rows.is_empty() || used + GAP.width() + wide > room {
            rows.push(Vec::new());
            used = 0;
        }
        if used > 0 {
            used += GAP.width();
            spans.insert(0, Span::raw(GAP));
        }
        if let Some(n) = n {
            at.push((rows.len() - 1, used..used + wide, n));
        }
        rows.last_mut().expect("a row").extend(spans);
        used += wide;
    }
    (rows, at)
}

/// A task's row in `/status`: the mark of its most pressing agent `row`,
/// its title (else its name) in the titles' column, and its agents
/// counted where an agent's name would be.
fn task_line(
    row: &Row,
    task: &str,
    agents: &[&Row],
    shut: bool,
    titles: usize,
    width: usize,
) -> Line<'static> {
    let said = agents_said(agents, shut);
    let title = match row.title.as_str() {
        "" => task.rsplit_once('.').map_or(task, |(_, name)| name),
        title => title,
    };
    let mut spans = vec![Span::raw(" "), row_mark(row)];
    let column = titles.min(width.saturating_sub(5 + said.width()));
    let cut = crate::title::cut(title, column.max(1));
    let pad = column.saturating_sub(crate::title::width(&cut));
    spans.push(Span::raw(format!("{cut}{}  ", " ".repeat(pad))));
    spans.push(Span::raw(said).dim());
    Line::from(spans)
}

/// Under `row`, its helpers' fold, `▸ 2 helpers, 1 working`, and the
/// helpers it holds when opened (as `helpers` says). A helper listed with
/// what needs the person shows alone.
fn helpers_fold<'a, 'b>(
    row: &Row,
    indent: &str,
    under: &'b HashMap<String, Vec<&'a Row>>,
    helping: &std::collections::HashSet<&str>,
    helpers: &[String],
) -> Option<(Line<'static>, &'b [&'a Row])> {
    let helped = (under.get(&row.bot)).filter(|_| !helping.contains(row.bot.as_str()))?;
    let unfolded = helpers.contains(&row.bot);
    let mut said = format!(
        "{} {} helper{}",
        if unfolded { "▾" } else { "▸" },
        helped.len(),
        if helped.len() == 1 { "" } else { "s" }
    );
    for state in [Group::NeedsYou, Group::Failed, Group::Working] {
        let k = helped.iter().filter(|h| h.group == state).count();
        if k > 0 {
            said.push_str(&format!(", {k} {}", state.counted(k)));
        }
    }
    let line = Line::from(vec![
        Span::raw(format!("   {indent}")),
        Span::raw(said).dim(),
    ]);
    Some((line, if unfolded { helped } else { &[] }))
}

/// `/status`'s head: the project, then a count for each group with any,
/// as each group's heading counts: the agents listed there, a task's
/// helpers inside its own.
pub fn head(project: &str, rows: &[Row]) -> Line<'static> {
    head_of(project, &listing(rows).listed)
}

fn head_of(project: &str, listed: &[&Row]) -> Line<'static> {
    let mut head = vec![Span::raw(project.to_owned()).bold()];
    let counted = tally(listed);
    for group in GROUPS {
        let n = counted.of(group);
        if n > 0 {
            head.push(Span::raw(" · ").dim());
            head.push(Span::raw(format!("{n} {}", group.counted(n))));
        }
    }
    Line::from(head)
}

/// Whether `row` says what `query` is, in its title, its name or its
/// words (its state, or a workflow's phase).
pub fn says(row: &Row, query: &str) -> bool {
    let name = match &row.run {
        Some(run) => run.name.as_str(),
        None => row.name.as_str(),
    };
    (crate::find::says(query, &row.title))
        || crate::find::says(query, name)
        || crate::find::says(query, &row.state)
}

/// What a find for `query` keeps of `rows` (**Keys and mouse**, Find):
/// each row that says it, and each it hangs under on its line of makers,
/// so a task whose helper matches stays to keep the helper in its place;
/// and the tasks whose helpers are to stand open, since a fold is searched
/// and stands open while finding.
pub fn found(rows: &[Row], query: &str) -> (Vec<Row>, Vec<String>) {
    let by_bot: HashMap<&str, &Row> = rows.iter().map(|row| (row.bot.as_str(), row)).collect();
    let mut kept: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut open: Vec<String> = Vec::new();
    for row in rows.iter().filter(|row| says(row, query)) {
        kept.insert(&row.bot);
        let mut at = row;
        // Up its line of makers, a ring of them leading nowhere.
        for _ in 0..rows.len() {
            match by_bot.get(at.maker.as_str()) {
                Some(maker) if maker.bot != at.bot && maker.name != "lead" => {
                    kept.insert(&maker.bot);
                    if !open.contains(&maker.bot) {
                        open.push(maker.bot.clone());
                    }
                    at = maker;
                }
                _ => break,
            }
        }
    }
    let rows = (rows.iter())
        .filter(|row| kept.contains(row.bot.as_str()))
        .cloned()
        .collect();
    (rows, open)
}

/// One of the project's agents as the pane lists it above the margin: the
/// lead, a task that needs the person, failed or works, or a workflow
/// that runs.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Listed {
    pub bot: String,
    pub name: String,
    pub title: String,
    pub state: String,
    pub group: Group,
    /// Whether it is the lead, whose row is the project's: its title.
    pub lead: bool,
    /// Its helpers' groups: each agent whose line of makers leads to it.
    pub helpers: Vec<Group>,
    /// Read live, never kept ([`crate::projects::Project`]).
    #[serde(skip)]
    pub run: Option<Box<crate::workflow::view::Live>>,
    /// A task with several agents: how many it has, and those that need
    /// the person, failed or work, in the order of their names. Its row
    /// is its most pressing agent's (`bot`, `state`, `group`), its `name`
    /// the task's.
    pub of: usize,
    pub agents: Vec<Listed>,
}

/// The project's agents as the pane shows them at rest, above the
/// margin: the project, which is its lead, by its title, then every task
/// that needs the person, failed or works, in the order of the groups,
/// each workflow under the agent that runs it. Its counts are the
/// footer's, which the pane does not draw.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Agents {
    pub project: String,
    pub counts: Counts,
    pub listed: Vec<Listed>,
}

impl Agents {
    /// Whether it lists no task and no workflow: then it is not drawn.
    pub fn is_empty(&self) -> bool {
        self.listed.iter().all(|agent| agent.lead)
    }

    /// Each agent it lists, in its order, a task's agents in place of its
    /// row: what `alt+←` and `alt+→` step through. No workflow.
    pub fn steps(&self) -> impl Iterator<Item = &Listed> {
        (self.listed.iter())
            .filter(|agent| agent.run.is_none())
            .flat_map(|agent| match agent.of {
                0 => std::slice::from_ref(agent),
                _ => &agent.agents[..],
            })
    }
}

/// See [`Agents`]: `rows` as `/status` read them for `project`, by its
/// title or else its name. The same in every window of the project.
pub fn agents<R: std::borrow::Borrow<Row>>(project: &str, rows: &[R]) -> Agents {
    let Listing {
        listed,
        under,
        helping,
    } = listing(rows);
    let rows: Vec<&Row> = rows.iter().map(|row| row.borrow()).collect();
    let entry = |row: &Row, helpers: Vec<Group>| Listed {
        bot: row.bot.clone(),
        name: row.name.clone(),
        title: row.title.clone(),
        state: row.state.clone(),
        group: row.group,
        lead: row.name == "lead",
        helpers,
        run: None,
        of: 0,
        agents: Vec::new(),
    };
    let helpers_of = |row: &Row| -> Vec<Group> {
        (under.get(&row.bot).into_iter().flatten())
            .filter(|helper| helper.run.is_none())
            .map(|helper| helper.group)
            .collect()
    };
    // A task with several agents is one row, its most pressing agent's,
    // with those of its agents the list shows under it.
    let several = several(&listed, &helping, crate::board::on());
    let mut leads: HashMap<&str, (&str, &Vec<&Row>)> = HashMap::new();
    let mut members = std::collections::HashSet::new();
    for (task, agents) in &several {
        leads.insert(pressing(agents).bot.as_str(), (task, agents));
        members.extend(agents.iter().map(|row| row.bot.as_str()));
    }
    let pressing_now =
        |group: Group| matches!(group, Group::NeedsYou | Group::Failed | Group::Working);
    // The lead first, whatever its state, then the tasks by group.
    let mut shown: Vec<Listed> = (listed.iter())
        .filter(|row| row.name == "lead")
        .map(|row| entry(row, Vec::new()))
        .collect();
    let mut tasks: Vec<Listed> = (listed.iter())
        .filter(|row| row.name != "lead" && row.run.is_none())
        .filter(|row| pressing_now(row.group))
        .filter(|row| !members.contains(row.bot.as_str()) || leads.contains_key(row.bot.as_str()))
        .map(|row| match leads.get(row.bot.as_str()) {
            Some((task, agents)) => Listed {
                name: task
                    .rsplit_once('.')
                    .map_or(*task, |(_, name)| name)
                    .to_owned(),
                of: agents.len(),
                agents: (agents.iter())
                    .filter(|agent| pressing_now(agent.group))
                    .map(|agent| entry(agent, helpers_of(agent)))
                    .collect(),
                ..entry(row, Vec::new())
            },
            None => entry(row, helpers_of(row)),
        })
        .collect();
    tasks.sort_by_key(|task| task.group);
    shown.extend(tasks);
    // Each workflow under the agent that runs it, or under the nearest
    // one listed on its line of makers; else at the end.
    let mut runs: Vec<(usize, Listed)> = Vec::new();
    // Each row by its bot, made only once a workflow runs.
    let mut by_bot: Option<HashMap<&str, &Row>> = None;
    for row in rows.iter().filter(|row| row.run.is_some()) {
        let by_bot =
            by_bot.get_or_insert_with(|| rows.iter().map(|r| (r.bot.as_str(), *r)).collect());
        let mut at = row.maker.as_str();
        let mut under = None;
        for _ in 0..=rows.len() {
            if let Some(i) = shown.iter().position(|agent| agent.bot == at) {
                under = Some(i);
                break;
            }
            match by_bot.get(at) {
                Some(maker) if maker.maker != at => at = maker.maker.as_str(),
                _ => break,
            }
        }
        let run = Listed {
            run: row.run.clone(),
            ..entry(row, Vec::new())
        };
        runs.push((under.unwrap_or(usize::MAX), run));
    }
    let mut out = Vec::with_capacity(shown.len() + runs.len());
    for (i, agent) in shown.into_iter().enumerate() {
        out.push(agent);
        out.extend(
            (runs.iter())
                .filter(|(at, _)| *at == i)
                .map(|(_, run)| run.clone()),
        );
    }
    out.extend(
        (runs.into_iter())
            .filter(|(at, _)| *at == usize::MAX)
            .map(|(_, run)| run),
    );
    Agents {
        project: project.to_owned(),
        counts: tally(&listed),
        listed: out,
    }
}

/// The project's agents, `width` wide, in a window of `here`: the first
/// row the project, which is its lead (its mark, the project's title and
/// `lead`, a link), then the tasks hung two columns under it, each its
/// mark, its title and its name, a link, the names ending in one column;
/// helpers counted under their task, a workflow with its strip. This
/// window's own agent has its whole row on the band, its title and name
/// bold and the name plain. Each row with the agent a click on it goes
/// to. With no task in it, nothing.
pub fn agents_lines(
    agents: &Agents,
    here: &str,
    width: usize,
) -> Vec<(Line<'static>, Option<String>)> {
    if agents.is_empty() {
        return Vec::new();
    }
    agents_drawn(agents, Some(here), width)
}

/// Columns a task hangs under the project's row, as a project hangs under
/// the one that holds it in **Projects**.
const HANG: usize = 2;

/// [`agents_lines`] drawn whatever it lists, the lead's row alone too.
/// With no `here`, as **Projects** draws the picked project's agents: no
/// row on the band, every name a link.
pub fn agents_drawn(
    agents: &Agents,
    here: Option<&str>,
    width: usize,
) -> Vec<(Line<'static>, Option<String>)> {
    let ours = |agent: &Listed| here == Some(agent.bot.as_str());
    // Where a row starts its title: the inset, a task's hang, the mark.
    let lead_at = 1 + 2;
    let task_at = 1 + HANG + 2;
    fn titled<'a>(agents: &'a Agents, agent: &'a Listed) -> &'a str {
        match agent.lead {
            true => agents.project.as_str(),
            false => agent.title.as_str(),
        }
    }
    // What stands where a name does: the name, or a task's count.
    let said = |agent: &Listed| match agent.of {
        0 => agent.name.clone(),
        n => format!("{n} agents"),
    };
    // The names in one column, as `/status` has them: past the widest
    // title, as far left as leaves the widest name room.
    let named = || (agents.listed.iter()).filter(|agent| agent.run.is_none());
    let names = named().map(|agent| said(agent).width()).max().unwrap_or(0);
    let column = (named())
        .filter(|agent| !titled(agents, agent).is_empty())
        .map(|agent| if agent.lead { lead_at } else { task_at } + titled(agents, agent).width() + 2)
        .max()
        .unwrap_or(0)
        .min(width.saturating_sub(names));
    let mut out = Vec::with_capacity(agents.listed.len() + 1);
    for agent in &agents.listed {
        let hang = if agent.lead { "" } else { "  " };
        if let Some(run) = &agent.run {
            // Its name and its strip, as the Pane draws it: a workflow
            // that has not ended works.
            let run = crate::workflow::view::Live {
                phase: String::new(),
                ..(**run).clone()
            };
            let mut spans = vec![Span::raw(format!(" {hang}")), mark(WORKING)];
            spans.extend(run_spans(&run, width, &spans.clone(), None));
            out.push((Line::from(spans), None));
            continue;
        }
        let at = if agent.lead { lead_at } else { task_at };
        // A task with several agents is no one agent: its row is on the
        // band never, the one of its agents this window is on is.
        let mine = agent.of == 0 && ours(agent);
        let count = (agent.of > 0).then(|| said(agent));
        // Too long for its row, the title is cut at a word; the mark and
        // the name stay.
        let room = column.saturating_sub(at + 2);
        let said = match room > 1 && !titled(agents, agent).is_empty() {
            true => crate::title::cut(titled(agents, agent), room),
            false => String::new(),
        };
        let pad = match said.is_empty() {
            true => 0,
            false => column.saturating_sub(at + said.width()).max(2),
        };
        let mut spans = vec![Span::raw(" "), Span::raw(hang), mark(&agent.state)];
        spans.push(match mine {
            true => Span::raw(said).bold(),
            false => Span::raw(said),
        });
        spans.push(Span::raw(" ".repeat(pad)));
        // An agent's name: this window's own bold and plain, any other in
        // the agents' color, and a click goes to it.
        let goes = match (count, mine) {
            // A task's row goes to its most pressing agent.
            (Some(count), _) => {
                spans.push(Span::raw(count).dim());
                (!ours(agent)).then(|| agent.bot.clone())
            }
            (None, true) => {
                spans.push(Span::raw(agent.name.clone()).bold());
                None
            }
            (None, false) => {
                spans.push(Span::raw(agent.name.clone()).bold().fg(Color::Blue));
                Some(agent.bot.clone())
            }
        };
        if mine {
            // The band, from the pane's inset to its edge: where the
            // person's words go, as the composer's band is.
            let drawn: usize = spans.iter().map(|span| span.content.width()).sum();
            spans.push(Span::raw(" ".repeat(width.saturating_sub(drawn))));
            for span in spans.iter_mut().skip(1) {
                span.style = span.style.bg(crate::look::BAND);
            }
        }
        out.push((Line::from(spans), goes));
        if agent.lead {
            continue;
        }
        out.extend(helpers_line(agent, hang));
        // A task's agents, two columns in from its title, each its mark
        // and its name, a link; the one this window is on on the band.
        for one in &agent.agents {
            let mine = ours(one);
            let mut spans = vec![
                Span::raw(" "),
                Span::raw(format!("{hang}    ")),
                mark(&one.state),
            ];
            let goes = match mine {
                true => {
                    spans.push(Span::raw(one.name.clone()).bold());
                    None
                }
                false => {
                    spans.push(Span::raw(one.name.clone()).bold().fg(Color::Blue));
                    Some(one.bot.clone())
                }
            };
            if mine {
                let drawn: usize = spans.iter().map(|span| span.content.width()).sum();
                spans.push(Span::raw(" ".repeat(width.saturating_sub(drawn))));
                for span in spans.iter_mut().skip(1) {
                    span.style = span.style.bg(crate::look::BAND);
                }
            }
            out.push((Line::from(spans), goes));
            out.extend(helpers_line(one, &format!("{hang}    ")));
        }
    }
    out
}

/// Under an agent in the pane's list, its helpers counted: `└ 2
/// helpers, 1 working`; with none, nothing.
fn helpers_line(agent: &Listed, indent: &str) -> Option<(Line<'static>, Option<String>)> {
    let n = agent.helpers.len();
    if n == 0 {
        return None;
    }
    let mut said = format!("└ {n} helper{}", if n == 1 { "" } else { "s" });
    for state in [Group::NeedsYou, Group::Failed, Group::Working] {
        let k = agent.helpers.iter().filter(|h| **h == state).count();
        if k > 0 {
            said.push_str(&format!(", {k} {}", state.counted(k)));
        }
    }
    let line = Line::from(vec![
        Span::raw(format!("   {indent}")),
        Span::raw(said).dim(),
    ]);
    Some((line, None))
}

/// Something broken around the agents, which `/status` says under its
/// heading after a red `✗`: a companion that keeps restarting, turns held
/// on a cause the person can fix, a temporary folder low on room, failures
/// `/background` lists that the person has not seen. When all is well it
/// says nothing.
#[derive(Clone, Debug, PartialEq)]
pub struct Alert {
    pub said: String,
    /// Where to look, muted under it.
    pub detail: String,
    /// The view a click on it opens, as a button link names it.
    pub opens: Option<&'static str>,
}

/// The failures `/background` lists that the person has not seen there,
/// `n` of them: the footer's `✗` counts them with the failed agents and
/// opens `/status`, which says so and opens `/background` on a click.
pub fn background_alert(n: usize) -> Option<Alert> {
    (n > 0).then(|| Alert {
        said: format!("{n} failed in the background"),
        detail: "/background says what".to_owned(),
        opens: Some("background"),
    })
}

/// How long a companion's run must last to count as healthy, as the
/// daemon counts it before its restart backoff starts over.
pub const HEALTHY_MS: u64 = 60_000;

/// The companions the daemon keeps (`companions`' list) that keep
/// restarting, as of `now_ms`: one that restarted and is down now,
/// waiting for its next start, or up for less than a healthy run. Each log
/// is in `logs`, the daemon's `STORE.companions`.
pub fn companion_alerts(companions: &serde_json::Value, now_ms: u64, logs: &str) -> Vec<Alert> {
    let listed = companions.as_array().into_iter().flatten();
    listed
        .filter(|c| {
            let restarts = c["restarts"].as_u64().unwrap_or(0);
            let up_for = c["started_ms"].as_u64().map(|at| now_ms.saturating_sub(at));
            restarts > 0 && (c["running"] != true || up_for.is_none_or(|up| up < HEALTHY_MS))
        })
        .map(|c| {
            let name = c["name"].as_str().unwrap_or("a companion");
            let restarts = c["restarts"].as_u64().unwrap_or(0);
            let how = companion_exit(&c["last_exit"]);
            Alert {
                said: format!(
                    "{name} keeps restarting · {how} · {restarts} restart{}",
                    if restarts == 1 { "" } else { "s" }
                ),
                detail: format!("its log: {logs}/{name}.log"),
                opens: None,
            }
        })
        .collect()
}

/// How a companion's last run ended, as the daemon lists it (`last_exit`).
pub fn companion_exit(exit: &serde_json::Value) -> String {
    match (
        exit["error"].as_str(),
        exit["code"].as_i64(),
        exit["signal"].as_i64(),
    ) {
        (Some("spawn_failed"), ..) => "could not start".to_owned(),
        (Some(_), ..) => "lost track of it".to_owned(),
        (None, Some(code), _) => format!("exits {code}"),
        (None, None, Some(signal)) => format!("killed by signal {signal}"),
        (None, None, None) => "exits".to_owned(),
    }
}

/// Under what share of its space or of its inodes left a temporary folder
/// is an alert.
const TEMP_LOW: f64 = 0.10;

/// The temporary folders every agent's commands share (`stats`' `temp`)
/// with under a tenth of their space or inodes left, each one line that
/// says how much: when either runs out, every agent's temporary writes
/// fail at once ("No space left on device"), inodes with space to spare.
/// A file system that keeps no inode count (a zero total, or as many free
/// as in all) is read by its space alone.
pub fn temp_alerts(temp: &serde_json::Value) -> Vec<Alert> {
    let low = |free: &serde_json::Value, total: &serde_json::Value| {
        let (free, total) = (free.as_u64()?, total.as_u64()?);
        let share = free as f64 / total as f64;
        (total > 0 && free < total && share < TEMP_LOW).then(|| (share * 100.0).floor() as u64)
    };
    (temp.as_array().into_iter().flatten())
        .filter_map(|room| {
            let path = crate::tilde(room["path"].as_str()?);
            let left = match (
                low(&room["bytes_free"], &room["bytes_total"]),
                low(&room["inodes_free"], &room["inodes_total"]),
            ) {
                (Some(space), Some(inodes)) => format!("{space}% space, {inodes}% inodes left"),
                (Some(space), None) => format!("{space}% space left"),
                (None, Some(inodes)) => format!("{inodes}% inodes left"),
                (None, None) => return None,
            };
            Some(Alert {
                said: format!("temp folder {path}: {left}"),
                detail: String::new(),
                opens: None,
            })
        })
        .collect()
}

/// A provider failure in the person's words, from the daemon's code: the
/// one table every view that says why a provider failed reads (a held
/// turn, a backoff, `/model`'s listing). A code it does not know is said
/// as the daemon's own, never guessed at.
pub fn cause(code: &str) -> String {
    let what = match code {
        "provider_login_rejected" | "provider_login_expired" | "provider_login_unavailable" => {
            "ChatGPT sign-in"
        }
        _ if code.starts_with("provider_aws_credentials") => "AWS sign-in",
        "provider_quota_exhausted" => "usage limit reached",
        "provider_key_unavailable" => "API key not set",
        "provider_http_401" => "API key refused",
        "provider_http_403" => "access refused",
        "provider_unavailable" => "provider not set up",
        "workspace_required" => "no folder to work in",
        "provider_overloaded" | "provider_http_529" => "provider overloaded",
        "provider_response_failed" => "provider failed",
        "provider_effort_refused" => "effort refused",
        "provider_rate_limited" | "provider_http_429" => "rate limited",
        "provider_models_limit" | "provider_response_limit" => "reply too large",
        "provider_stream_stalled" => "stream stalled",
        "provider_server_error" => "provider error",
        "provider_plan_unavailable" => "plan unavailable",
        "provider_login_throttled" => "sign-in rate limited",
        "provider_login_refreshed" => "sign-in refreshed",
        "provider_signature_expired" => "request signature expired",
        "provider_socket_expired" => "connection expired",
        "provider_admission_timeout" => "connections full",
        "truncated_sse_frame" => "reply cut off",
        _ if code.starts_with("provider_connection_") || code.starts_with("provider_stream_") => {
            "provider unreachable"
        }
        _ => {
            return match code.strip_prefix("provider_http_") {
                Some(status) => format!("HTTP {status}"),
                None => code.to_owned(),
            };
        }
    };
    what.to_owned()
}

/// Whether a turn held on `code` waits on the person: a sign-in, a key or
/// an account to fix, a provider or a folder to give. Every other hold, an
/// outage that outlasted its retries or a usage limit that resets, the
/// daemon tries again on its own, so the turn reads as paced. The one list
/// for every route: each provider says these causes in these codes.
pub fn persons(code: &str) -> bool {
    matches!(
        code,
        "provider_login_rejected"
            | "provider_login_expired"
            | "provider_login_unavailable"
            | "provider_aws_credentials_expired"
            | "provider_aws_credentials_unavailable"
            | "provider_key_unavailable"
            | "provider_http_401"
            | "provider_http_403"
            | "provider_unavailable"
            | "workspace_required"
    )
}

/// What holds a turn, in the person's words ([`cause`]), and how to set it
/// right, from the daemon's cause (`code`) and what the provider said
/// (`detail`).
pub fn held_cause(code: &str, detail: Option<&str>) -> (String, String) {
    // The daemon's detail leads with the variable it started without.
    if code == "provider_key_unavailable"
        && let Some(key) = detail
            .and_then(|detail| detail.split_whitespace().next())
            .filter(|key| key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
    {
        return (
            format!("{key} not set"),
            format!("set {key} in ~/.agent/keys/env and restart the daemon"),
        );
    }
    let fix = match code {
        "provider_login_rejected" | "provider_login_expired" | "provider_login_unavailable" => {
            "run agent login chatgpt; held turns go on at once".to_owned()
        }
        // The profile the daemon signs with is the one Sonny starts it with.
        _ if code.starts_with("provider_aws_credentials") => {
            match agent_client::env_file::var("AWS_PROFILE") {
                Some(profile) => format!("run aws sso login --profile {profile}, then agent retry"),
                None => "run aws sso login, then agent retry".to_owned(),
            }
        }
        "provider_key_unavailable" => {
            "set the key in ~/.agent/keys/env and restart the daemon".to_owned()
        }
        "provider_http_401" => "fix the key in ~/.agent/keys/env and restart the daemon".to_owned(),
        "provider_http_403" => "check the account's access, then agent retry".to_owned(),
        "provider_unavailable" => format!(
            "add {} to ~/.agent/config.toml and restart the daemon",
            detail.unwrap_or("it")
        ),
        "workspace_required" => "give the agent a folder, then agent retry".to_owned(),
        _ => format!("{code}; tried again on its own, or now with agent retry"),
    };
    (cause(code), fix)
}

/// The turns held on a cause the person must fix ([`persons`]; `held`'s
/// answer: its counts by cause and its first page), one alert per cause:
/// what holds them, how many agents, those the page names, and how to set
/// it right. A cause Sonny tries again by itself is no alert: each of its
/// agents' rows says it is paced.
pub fn held_alerts(listed: &serde_json::Value) -> Vec<Alert> {
    // What, its fix, how many agents, and the names the page holds.
    let mut causes: Vec<(String, String, u64, Vec<String>)> = Vec::new();
    for cause in listed["causes"].as_array().into_iter().flatten() {
        let code = cause["code"].as_str().unwrap_or("");
        if !persons(code) {
            continue;
        }
        let (what, fix) = held_cause(code, cause["detail"].as_str());
        // Codes that read the same are one alert; an agent held on two of
        // them counts in each.
        let bots = cause["bots"].as_u64().unwrap_or(0);
        match causes.iter_mut().find(|(known, ..)| *known == what) {
            Some((_, _, count, _)) => *count += bots,
            None => causes.push((what, fix, bots, Vec::new())),
        }
    }
    for turn in listed["held"].as_array().into_iter().flatten() {
        let blocked = &turn["blocked"];
        let (what, _) = held_cause(
            blocked["code"].as_str().unwrap_or(""),
            blocked["detail"].as_str(),
        );
        let bot = turn["bot"].as_str().unwrap_or("an agent").to_owned();
        if let Some((.., names)) = causes.iter_mut().find(|(known, ..)| *known == what)
            && !names.contains(&bot)
        {
            names.push(bot);
        }
    }
    (causes.into_iter())
        .map(|(what, fix, count, names)| {
            let count = count.max(names.len() as u64);
            let rest = count - names.len() as u64;
            Alert {
                said: format!(
                    "{what} · {count} agent{} waiting: {}{}",
                    if count == 1 { "" } else { "s" },
                    names.join(", "),
                    match rest {
                        0 => String::new(),
                        n => format!(" and {n} more"),
                    }
                ),
                detail: fix,
                opens: None,
            }
        })
        .collect()
}

/// An alert's lines at `width`: what is broken after its red `✗`, and
/// where to look muted under it.
pub fn alert_lines(alert: &Alert, width: usize) -> Vec<Line<'static>> {
    let head = Line::from(vec![
        Span::raw("✗ ").fg(Color::Red),
        Span::raw(alert.said.clone()),
    ]);
    let lead = "  ";
    let mut out = crate::transcript::wrap(head, width, Span::raw(""), Span::raw(lead));
    if !alert.detail.is_empty() {
        out.extend(crate::transcript::wrap(
            Line::from(alert.detail.clone()).dim(),
            width,
            Span::raw(lead),
            Span::raw(lead),
        ));
    }
    out
}

/// A workflow run's row after its mark, `width` wide with `before` and
/// `time` around it: its script's name, the phase it is in, then its strip where
/// an agent's state stands. The strip is never broken over two rows: a
/// name too long for both gives way first, cut to no less than a few
/// columns.
fn run_spans(
    run: &crate::workflow::view::Live,
    width: usize,
    before: &[Span<'static>],
    time: Option<&Span<'static>>,
) -> Vec<Span<'static>> {
    use crate::workflow::view;
    let phase = match run.phase.as_str() {
        "" => " ".to_owned(),
        phase => format!(" {phase} · "),
    };
    let stopping = match run.stopping {
        true => " · stopping",
        false => "",
    };
    let fixed = before.iter().map(|s| s.content.width()).sum::<usize>()
        + phase.width()
        + stopping.width()
        + time.map_or(0, |t| t.content.width());
    // The least the strip takes: each worker's cell, or the bar's.
    let workers: usize = (run.phases.iter())
        .map(|(_, c)| c.running + c.done + c.failed)
        .sum();
    let least = match workers {
        0 => "starting".len(),
        n if n <= view::STRIP_MOST => view::cells(&run.phases).len(),
        _ => view::BAR,
    };
    const NAME_LEAST: usize = 8;
    let name_room = width.saturating_sub(fixed + least).max(NAME_LEAST);
    // Its script's name alone, as the Rulebook's row has it: the strip
    // says it is a workflow. Bold in the text's own color, as an
    // automation's is: blue is an agent's name, and a run is no agent.
    let name = crate::transcript::cut(&run.name, name_room);
    let room = width.saturating_sub(fixed + name.width());
    let mut out = vec![Span::raw(name).bold(), Span::raw(phase)];
    out.extend(view::strip(&run.phases, room));
    if !stopping.is_empty() {
        out.push(Span::raw(stopping));
    }
    out
}

/// One agent's lines, after `indent`: its mark, its title in a column
/// `titles` wide, its name, its state where its group does not say it,
/// and its time, at the right its code reviews, and with `trackers` what
/// it follows, what runs for it and where its window is too; under it,
/// with `details` or while it waits on the person or failed, its latest
/// step, and with `details` its model and profile too. Short of room the
/// time goes first, then the title is cut at a word; the mark and the
/// name stay.
fn row_lines(
    row: &Row,
    since: u64,
    width: usize,
    indent: &str,
    titles: usize,
    details: bool,
    said: Said<'_>,
) -> Vec<Line<'static>> {
    let time = time_of(row, since);
    let mut time = match time.is_empty() {
        true => None,
        false => Some(Span::raw(format!(" · {time}")).dim()),
    };
    let mut spans = vec![Span::raw(format!(" {indent}")), row_mark(row)];
    match &row.run {
        Some(run) => spans.extend(run_spans(run, width, &spans, time.as_ref())),
        None => {
            // The state word only where its group's heading does not say it.
            let state = (row.state != row.group.own() && !row.state.is_empty())
                .then(|| Span::raw(format!(" · {}", row.state)));
            let name = row.name.width();
            let fixed = spans.iter().map(|s| s.content.width()).sum::<usize>()
                + name
                + state.as_ref().map_or(0, |s| s.content.width());
            let column = titles
                .saturating_sub(indent.width())
                .min(width.saturating_sub(fixed + 2));
            if !row.title.is_empty() && column > 1 {
                // The time goes first, then the title is cut at a word.
                let timed = time.as_ref().map_or(0, |t| t.content.width());
                if fixed + 2 + column + timed > width {
                    time = None;
                }
                let title = crate::title::cut(&row.title, column);
                let pad = column.saturating_sub(crate::title::width(&title));
                spans.push(Span::raw(format!("{title}{}  ", " ".repeat(pad))));
            }
            // In the agents' color: a click opens it.
            spans.push(Span::raw(row.name.clone()).bold().fg(Color::Blue));
            spans.extend(state);
        }
    }
    spans.extend(time);
    row_end(row, spans, width, indent, details, said)
}

/// How long `row`'s running turn has been at it, `since` seconds after
/// it was read, or the last one took; empty with neither.
fn time_of(row: &Row, since: u64) -> String {
    match row.seconds {
        Some(s) if row.running => crate::transcript::elapsed(s + since),
        Some(s) => format!("took {}", crate::transcript::elapsed(s)),
        None => String::new(),
    }
}

/// `row`'s mark as its row leads with it.
fn row_mark(row: &Row) -> Span<'static> {
    match row.group {
        Group::Done => mark(DONE),
        // A workflow that has not ended works.
        _ if row.run.is_some() => mark(WORKING),
        _ => mark(&row.state),
    }
}

/// One agent of a task with several, under the task's row: its mark,
/// its name, a link, its state word where the mark does not say it, and
/// its time in the names' column (`at`), as [`row_lines`] says the rest.
fn agent_lines(
    row: &Row,
    since: u64,
    width: usize,
    at: usize,
    details: bool,
    said: Said<'_>,
) -> Vec<Line<'static>> {
    let indent = "    ";
    let mut spans = vec![
        Span::raw(format!(" {indent}")),
        row_mark(row),
        Span::raw(row.name.clone()).bold().fg(Color::Blue),
    ];
    if row.state != row.group.own() && !row.state.is_empty() {
        spans.push(Span::raw(format!(" · {}", row.state)));
    }
    let time = time_of(row, since);
    let left: usize = spans.iter().map(|s| s.content.width()).sum();
    if !time.is_empty() {
        // In the names' column, else after a dot, else not at all.
        if left < at && at + time.width() <= width {
            spans.push(Span::raw(" ".repeat(at - left)));
            spans.push(Span::raw(time).dim());
        } else if left + 3 + time.width() <= width {
            spans.push(Span::raw(format!(" · {time}")).dim());
        }
    }
    row_end(row, spans, width, indent, details, said)
}

/// What a `/status` row says besides its own: all it tracks, or only its
/// code reviews; and the agents whose questions `Asks` lists, whose rows
/// do not say them.
#[derive(Clone, Copy, Default)]
struct Said<'a> {
    trackers: bool,
    asking: Option<&'a std::collections::HashSet<&'a str>>,
}

/// A row's `spans` ended: what it tracks at its right edge, then under
/// it, as asked, its model and profile, and what one that needs the
/// person waits for, or why a paced one waits.
fn row_end(
    row: &Row,
    mut spans: Vec<Span<'static>>,
    width: usize,
    indent: &str,
    details: bool,
    said: Said<'_>,
) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    // Its code reviews always; the rest only when asked for more.
    let trackers: Vec<&str> = match said.trackers {
        true => vec![
            row.follows.as_str(),
            row.pr.as_str(),
            row.background.as_str(),
            row.place.as_str(),
        ],
        false => vec![row.pr.as_str()],
    }
    .into_iter()
    .filter(|f| !f.is_empty())
    .collect();
    let left: usize = spans.iter().map(|s| s.content.width()).sum();
    let right = trackers.join(" · ");
    let room = width.saturating_sub(left + 2);
    if !right.is_empty() && room > 0 {
        // At the right edge, as far as it fits: what is followed and the
        // code reviews first.
        let right = crate::transcript::cut(&right, room);
        let gap = width.saturating_sub(left + right.width()).max(2);
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::raw(right).dim());
    }
    out.push(Line::from(spans));
    let pad = format!("   {indent}");
    if details {
        let model = match row.model.as_str() {
            "" => String::new(),
            id => crate::models::named(id),
        };
        let profile = match row.profile.as_str() {
            "" => String::new(),
            name => format!("{name} profile"),
        };
        let facts: Vec<&str> = [model.as_str(), profile.as_str()]
            .into_iter()
            .filter(|f| !f.is_empty())
            .collect();
        if !facts.is_empty() {
            let line = Line::from(facts.join(" · ")).dim();
            out.extend(crate::transcript::wrap(
                line,
                width,
                Span::raw(pad.clone()),
                Span::raw(pad.clone()),
            ));
        }
    }
    // What it waits for, or why it is paced and when it tries again: not
    // its question where `Asks` lists it.
    let says = matches!(row.group, Group::NeedsYou | Group::Failed) || row.state == PACED;
    let asked = said
        .asking
        .is_some_and(|asking| asking.contains(row.bot.as_str()));
    if !row.latest.is_empty() && (details || says) && !asked {
        // The agent's words, read as the Markdown they are.
        let line = Line::from(crate::transcript::inline(&row.latest, Default::default())).dim();
        out.extend(crate::transcript::capped(
            line,
            width,
            Span::raw(format!("{pad}└ ")).dim(),
            1,
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `labels` as a question's options, `recommended` the one, and the
    /// rows they are drawn on in short at `room`, as plain text.
    fn short(labels: &[&str], recommended: Option<usize>, room: usize) -> Vec<String> {
        let options: Vec<serde_json::Value> = (labels.iter())
            .map(|label| serde_json::json!({"label": label, "explanation": "e"}))
            .collect();
        let mut ask = crate::asks::call(
            &crate::asks::id(2, "q1"),
            &serde_json::json!({"question": "Which?", "why": "w", "options": options}),
        )
        .unwrap();
        ask.recommended = recommended;
        let (rows, _) = options_short(&ask, room);
        (rows.into_iter())
            .map(|row| Line::from(row).to_string())
            .collect()
    }

    #[test]
    fn options_in_short_go_on_at_an_option_and_one_too_long_is_cut() {
        assert_eq!(
            short(&["Half to even", "Half up"], Some(0), 60),
            ["1 Half to even · recommended   2 Half up"]
        );
        assert_eq!(
            short(&["Half to even", "Half up", "Leave it"], Some(0), 40),
            ["1 Half to even · recommended   2 Half up", "3 Leave it"]
        );
        assert_eq!(
            short(
                &["Keep the old string errors as an alias for one release"],
                None,
                30
            ),
            ["1 Keep the old string errors…"]
        );
        // A question answered in typed words has no options row.
        assert!(short(&[], None, 60).is_empty());
    }

    #[test]
    fn a_deadline_follows_the_last_option_or_takes_a_row_of_its_own() {
        let mut ask = crate::asks::call(
            &crate::asks::id(2, "q1"),
            &serde_json::json!({"question": "Which?", "why": "w", "options": [
                {"label": "Half to even", "explanation": "e"},
                {"label": "Half up", "explanation": "e"}]}),
        )
        .unwrap();
        ask.recommended = Some(0);
        ask.unanswered = Some(crate::asks::Unanswered::Later);
        ask.deadline = Some(crate::asks::now() + 60);
        let when = crate::asks::by_when(&ask, crate::asks::now()).unwrap();
        assert!(when.starts_with("goes with 1 at "), "{when}");
        let text = |room| {
            let (rows, at) = options_short(&ask, room);
            let rows: Vec<String> = (rows.into_iter())
                .map(|row| Line::from(row).to_string())
                .collect();
            (rows, at)
        };
        let (rows, at) = text(80);
        assert_eq!(
            rows,
            [format!("1 Half to even · recommended   2 Half up   {when}")]
        );
        // Each option a button over its own columns, the deadline none.
        assert_eq!(at, [(0, 0..28, 1), (0, 31..40, 2)]);
        let (rows, _) = text(44);
        assert_eq!(
            rows,
            ["1 Half to even · recommended   2 Half up".to_owned(), when]
        );
    }

    #[test]
    fn a_question_whose_yes_approves_an_action_is_always_whole() {
        let asking = |covers: serde_json::Value| {
            crate::asks::call(
                &crate::asks::id(2, "q1"),
                &serde_json::json!({"question": "Publish the site?", "why": "The build passed.",
                    "options": [{"label": "Publish", "explanation": "It goes live."},
                                {"label": "Hold", "explanation": "It waits."}],
                    "covers": covers}),
            )
            .unwrap()
        };
        let text = |ask: &crate::asks::Ask| {
            let (rows, at) = question_lines(ask, "site", 70, false, false, None);
            let rows: Vec<String> = rows.iter().map(|row| row.to_string()).collect();
            (rows, at.len())
        };
        // In short: its row and its options, nothing of why or what a yes does.
        let (plain, options) = text(&asking(serde_json::Value::Null));
        assert_eq!(plain.len(), 2, "{plain:#?}");
        assert_eq!(options, 2);
        // Approving an action, its card is drawn whole, what a yes covers
        // and why with it, and its options still answer.
        let (rows, options) = text(&asking(
            serde_json::json!({"action": "publish", "target": "the site"}),
        ));
        assert!(
            rows.iter()
                .any(|row| row.contains("Covers: publish · the site")),
            "{rows:#?}"
        );
        assert!(
            rows.iter().any(|row| row.contains("The build passed.")),
            "{rows:#?}"
        );
        assert!(
            rows.iter().any(|row| row.contains("It goes live.")),
            "{rows:#?}"
        );
        assert_eq!(options, 2);
    }

    #[test]
    fn a_workflow_s_row_draws_its_strip_where_the_counts_were() {
        use crate::workflow::view::{Counts, Live};
        let text = |row: &Row, width: usize| -> String {
            let lines = row_lines(row, 0, width, "", 0, false, Said::default());
            assert_eq!(lines.len(), 1, "one row");
            lines[0].spans.iter().map(|s| s.content.as_ref()).collect()
        };
        let mut row = Row {
            name: "workflow blind-role-eval-score".into(),
            state: "Score · 2 working, 4 finished".into(),
            running: true,
            seconds: Some(19),
            group: Group::Working,
            run: Some(Box::new(Live {
                name: "blind-role-eval-score".into(),
                phase: "Score".into(),
                phases: vec![
                    (
                        "Find".into(),
                        Counts {
                            done: 3,
                            ..Default::default()
                        },
                    ),
                    (
                        "Score".into(),
                        Counts {
                            running: 2,
                            done: 1,
                            failed: 0,
                        },
                    ),
                ],
                ..Default::default()
            })),
            ..Default::default()
        };
        assert_eq!(
            text(&row, 80),
            " ● blind-role-eval-score Score · ✓✓✓ ✓●● · 19s"
        );
        // The run's name is bold in the text's own color: blue is an agent's.
        let lines = row_lines(&row, 0, 80, "", 0, false, Said::default());
        let name = (lines[0].spans.iter())
            .find(|s| s.content == "blind-role-eval-score")
            .expect("the run's name");
        assert!(
            name.style
                .add_modifier
                .contains(ratatui::style::Modifier::BOLD)
        );
        assert_eq!(name.style.fg, None, "no hue on a run's name");
        // Short of room, the name gives way and the strip stays whole.
        assert_eq!(text(&row, 40), " ● blind-role-eva… Score · ✓✓✓ ✓●● · 19s");
        // Past 24 workers a bar and its counts, as far as they fit.
        let run = row.run.as_mut().unwrap();
        run.phases[1].1.running = 40;
        assert_eq!(
            text(&row, 100),
            " ● blind-role-eval-score Score · ✓●●●●●●●●●●●  40 working, 4 finished · 19s"
        );
        assert_eq!(
            text(&row, 60),
            " ● blind-role-eval-score Score · ✓●●●●●●●●●●● · 19s"
        );
        let run = row.run.as_mut().unwrap();
        run.stopping = true;
        run.phase.clear();
        run.phases[1].1.running = 2;
        assert_eq!(
            text(&row, 80),
            " ● blind-role-eval-score ✓✓✓ ✓●● · stopping · 19s"
        );
    }

    #[test]
    fn one_table_says_every_provider_failure_truly() {
        for (code, said) in [
            ("provider_http_401", "API key refused"),
            ("provider_key_unavailable", "API key not set"),
            ("provider_http_403", "access refused"),
            ("provider_login_expired", "ChatGPT sign-in"),
            ("provider_aws_credentials_expired", "AWS sign-in"),
            ("provider_connection_timeout", "provider unreachable"),
            ("provider_stream_failed", "provider unreachable"),
            ("provider_http_501", "HTTP 501"),
            ("provider_http_529", "provider overloaded"),
            ("provider_response_failed", "provider failed"),
            ("provider_effort_refused", "effort refused"),
            // Reached fine, its answer too big: not "unreachable".
            ("provider_models_limit", "reply too large"),
            ("provider_response_limit", "reply too large"),
            // Unknown: the daemon's own word, never a guess.
            ("provider_incomplete", "provider_incomplete"),
        ] {
            assert_eq!(cause(code), said, "{code}");
        }
        // A held turn says what the table says.
        assert_eq!(held_cause("provider_http_401", None).0, "API key refused");
    }

    #[test]
    fn a_turn_held_on_a_missing_key_names_it_and_where_it_goes() {
        let detail = "OPENAI_API_KEY (provider openai) was not set when the daemon started; \
                      it takes its keys from /home/a/.agent/keys/env as it starts";
        assert_eq!(
            held_cause("provider_key_unavailable", Some(detail)),
            (
                "OPENAI_API_KEY not set".to_owned(),
                "set OPENAI_API_KEY in ~/.agent/keys/env and restart the daemon".to_owned()
            )
        );
        // A detail with no variable first still says what and how.
        assert_eq!(
            held_cause("provider_key_unavailable", Some("openai: unset")).0,
            "API key not set"
        );
    }

    #[test]
    fn a_paced_turn_says_why_and_when_it_retries() {
        use serde_json::json;
        let now = 1_800_000_000_000;
        let clock = |at: u64| crate::asks::clock((at / 1000) as i64, (now / 1000) as i64);
        let later = now + 2 * 3_600_000;
        // Each reason from the one cause table, whichever way the daemon
        // paced it: a backoff, a hold it tries again, a closed pool.
        for (on, why) in [
            (
                json!({"retrying": "provider_stream_stalled"}),
                "stream stalled",
            ),
            (
                json!({"blocked": {"code": "provider_stream_stalled"}}),
                "stream stalled",
            ),
            (
                json!({"retrying": "provider_connection_reset"}),
                "provider unreachable",
            ),
            (
                json!({"retrying": "provider_http_529"}),
                "provider overloaded",
            ),
            (json!({"retrying": "provider_http_503"}), "HTTP 503"),
            (
                json!({"retrying": "provider_server_error"}),
                "provider error",
            ),
            (json!({"retrying": "truncated_sse_frame"}), "reply cut off"),
            (json!({"retrying": "provider_http_429"}), "rate limited"),
            (
                json!({"blocked": {"code": "provider_quota_exhausted"}}),
                "usage limit reached",
            ),
            (json!({}), "rate limited"),
        ] {
            let mut on = on;
            on["resume_at_ms"] = json!(later);
            assert_eq!(
                pacing(&on, now),
                format!("{why} · retries {}", clock(later))
            );
        }
        // When: under a minute off it counts down, at its time it is now,
        // with no time from the daemon it says why alone.
        let at = |ms: u64| json!({"resume_at_ms": ms, "retrying": "provider_stream_stalled"});
        assert_eq!(
            pacing(&at(now + 11_200), now),
            "stream stalled · retries in 12s"
        );
        assert_eq!(
            pacing(&at(now + 59_000), now),
            "stream stalled · retries in 59s"
        );
        assert_eq!(pacing(&at(now), now), "stream stalled · retries now");
        let minutes = now + 3 * 60_000;
        assert_eq!(
            retries(&at(minutes), now),
            Some(format!("retries {}", clock(minutes)))
        );
        let unsaid = json!({"resume_at_ms": null, "retrying": "provider_stream_stalled"});
        assert_eq!(pacing(&unsaid, now), "stream stalled");
        // Another day says it as a question's card does.
        let days = now + 3 * 86_400_000;
        assert_eq!(
            retries(&at(days), now),
            Some(format!("retries {}", clock(days)))
        );
        assert!(clock(days).contains('-'), "{}", clock(days));
    }

    #[test]
    fn the_latest_step_reads_as_prose() {
        assert_eq!(
            plain_line("```mermaid\nflowchart LR\n```\n## Done\n- Added `x` on **line 2**"),
            "Added x on line 2"
        );
    }

    #[test]
    fn a_companion_that_keeps_restarting_is_named_one_that_recovered_is_not() {
        let now = 10_000_000;
        let listed = serde_json::json!([
            // Never started again: fine.
            {"name": "sonny-lookout", "running": true, "started_ms": 1, "restarts": 0},
            // Restarted once, up for an hour since: recovered.
            {"name": "sonny-tool-host", "running": true, "started_ms": now - 3_600_000,
                "restarts": 1, "last_exit": {"code": 1}},
            // A removed binary: down, waiting for its next start.
            {"name": "sonny-reviewer", "running": false, "started_ms": null, "restarts": 14,
                "last_exit": {"error": "spawn_failed", "detail": "No such file"}},
            // Up again only seconds ago, after dying on a signal.
            {"name": "helper", "running": true, "started_ms": now - 5_000, "restarts": 1,
                "last_exit": {"code": null, "signal": 9}},
        ]);
        let alerts = companion_alerts(&listed, now, "~/.agent/state.sqlite.companions");
        let said: Vec<&str> = alerts.iter().map(|a| a.said.as_str()).collect();
        assert_eq!(
            said,
            [
                "sonny-reviewer keeps restarting · could not start · 14 restarts",
                "helper keeps restarting · killed by signal 9 · 1 restart",
            ]
        );
        assert_eq!(
            alerts[0].detail,
            "its log: ~/.agent/state.sqlite.companions/sonny-reviewer.log"
        );
        let lines = alert_lines(&alerts[0], 80);
        let mark = (lines[0].spans.iter())
            .find(|s| !s.content.is_empty())
            .unwrap();
        assert_eq!(mark.content, "✗ ");
        assert_eq!(mark.style.fg, Some(Color::Red));
        assert_eq!(
            lines[1].to_string(),
            "  its log: ~/.agent/state.sqlite.companions/sonny-reviewer.log"
        );
    }

    #[test]
    fn a_temporary_folder_low_on_space_or_inodes_is_one_line_saying_how_much() {
        let room = |path: &str, bytes: (u64, u64), inodes: (u64, u64)| {
            serde_json::json!({"path": path, "bytes_free": bytes.0, "bytes_total": bytes.1,
                "inodes_free": inodes.0, "inodes_total": inodes.1})
        };
        let temp = serde_json::json!([
            // Space to spare, inodes gone: what failed every agent's writes.
            room("/tmp", (75, 100), (3_000, 100_000)),
            room("/var/tmp", (4, 100), (90, 100)),
            room("/both", (9, 100), (1, 100)),
            room("/fine", (10, 100), (10, 100)),
            // No inode count kept, or as many as are free.
            room("/btrfs", (50, 100), (0, 0)),
            room("/apfs", (50, 100), (7, 7)),
        ]);
        let alerts = temp_alerts(&temp);
        let said: Vec<&str> = alerts.iter().map(|a| a.said.as_str()).collect();
        assert_eq!(
            said,
            [
                "temp folder /tmp: 3% inodes left",
                "temp folder /var/tmp: 4% space left",
                "temp folder /both: 9% space, 1% inodes left",
            ]
        );
        // The fact alone: no advice under it.
        assert!(alerts.iter().all(|a| a.detail.is_empty()));
        assert!(temp_alerts(&serde_json::Value::Null).is_empty());
    }

    #[test]
    fn turns_held_on_one_cause_are_one_alert_naming_each_agent_and_the_fix() {
        let held = serde_json::json!({"held": [
            {"bot": "api", "blocked": {"code": "provider_login_rejected", "since_ms": 1}},
            {"bot": "web", "blocked": {"code": "provider_login_expired", "since_ms": 2}},
            {"bot": "web", "blocked": {"code": "provider_login_expired", "since_ms": 2}},
            {"bot": "docs", "blocked": {"code": "provider_unavailable", "detail": "anthropic", "since_ms": 3}},
        ], "causes": [
            {"code": "provider_login_rejected", "turns": 1, "bots": 1},
            {"code": "provider_login_expired", "turns": 2, "bots": 1},
            {"code": "provider_unavailable", "turns": 1, "bots": 1, "detail": "anthropic"},
        ]});
        let alerts = held_alerts(&held);
        assert_eq!(alerts.len(), 2);
        assert_eq!(
            alerts[0].said,
            "ChatGPT sign-in · 2 agents waiting: api, web"
        );
        assert!(alerts[0].detail.starts_with("run agent login chatgpt"));
        assert_eq!(
            alerts[1].said,
            "provider not set up · 1 agent waiting: docs"
        );
        assert!(
            alerts[1]
                .detail
                .contains("add anthropic to ~/.agent/config.toml")
        );
        // Counted in all, named as far as the page goes.
        let many = serde_json::json!({"held": [
            {"bot": "api", "blocked": {"code": "provider_http_401", "since_ms": 1}},
        ], "causes": [{"code": "provider_http_401", "turns": 7000, "bots": 6000}]});
        assert_eq!(
            held_alerts(&many)[0].said,
            "API key refused · 6000 agents waiting: api and 5999 more"
        );
        // What Sonny tries again by itself is no alert: its rows say paced.
        let paced = serde_json::json!({"held": [
            {"bot": "api", "blocked": {"code": "provider_quota_exhausted", "since_ms": 1}},
            {"bot": "web", "blocked": {"code": "provider_stream_stalled", "since_ms": 1}},
        ], "causes": [{"code": "provider_quota_exhausted", "turns": 1, "bots": 1},
                      {"code": "provider_stream_stalled", "turns": 1, "bots": 1}]});
        assert!(held_alerts(&paced).is_empty());
        assert_eq!(State::of("held: ChatGPT sign-in").group, Group::NeedsYou);
        // Expired AWS keys and keys the AWS CLI cannot give read as one
        // sign-in, with how to sign in again.
        let aws = serde_json::json!({"held": [
            {"bot": "api", "blocked": {"code": "provider_aws_credentials_expired", "since_ms": 1}},
            {"bot": "web", "blocked": {"code": "provider_aws_credentials_unavailable",
                                       "detail": "Token has expired", "since_ms": 2}},
        ], "causes": [
            {"code": "provider_aws_credentials_expired", "turns": 1, "bots": 1},
            {"code": "provider_aws_credentials_unavailable", "turns": 1, "bots": 1,
             "detail": "Token has expired"},
        ]});
        let alerts = held_alerts(&aws);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].said, "AWS sign-in · 2 agents waiting: api, web");
        assert!(alerts[0].detail.starts_with("run aws sso login"));
        assert!(alerts[0].detail.ends_with(", then agent retry"));
    }

    /// The state of a listed agent `row`, with what is known `beside`
    /// it: needs you, done, and whether the person's calls were listed.
    fn said(row: serde_json::Value, needs_you: bool, done: bool, listed: bool) -> State {
        let name = |bot: &str| bot.strip_prefix("shop.").unwrap_or(bot).to_owned();
        let beside = Beside {
            needs_you,
            listed,
            done,
            name: &name,
        };
        state(&Turn::of(&row).0, &beside)
    }

    #[test]
    fn one_function_says_every_state_from_what_the_daemon_lists() {
        use serde_json::json;
        let word = |row, needs_you, done| said(row, needs_you, done, true).word;
        // A turn that runs works, or waits on its tasks or its reviewer.
        let running =
            |status: &str, on| json!({"running_turn": 4, "status": status, "waiting_on": on});
        assert_eq!(
            word(running("running", json!(null)), false, false),
            "working"
        );
        let tasks = json!({"handles": ["shop.fix/3", "shop.docs/9"]});
        assert_eq!(
            word(running("waiting", tasks), false, false),
            "waiting on fix, docs"
        );
        let review = json!({"approval": true});
        assert_eq!(
            word(running("waiting", review.clone()), false, false),
            "waiting on its reviewer"
        );
        // Unlisted, a call that waits on approval may be the person's.
        assert_eq!(
            said(running("waiting", review), false, false, false).word,
            "needs you"
        );
        // A call that waits on no agent is the turn at work.
        let answer = json!({"call_id": "c1", "answer": "ask"});
        assert_eq!(word(running("waiting", answer), false, false), "working");
        // Paced, whatever it waits out; paused and parked by a restart
        // are not paced, though the daemon's word is.
        assert_eq!(word(running("paced", json!({})), false, false), "paced");
        let retry = json!({"retrying": "provider_connection_reset"});
        assert_eq!(word(running("paced", retry), false, false), "paced");
        assert_eq!(
            word(running("paced", json!({"paused": true})), false, false),
            "paused"
        );
        let stopped = json!({"stopped": true});
        assert_eq!(
            word(running("paced", stopped), false, false),
            "parked by a restart"
        );
        // Held on a cause only the person can fix: theirs to set right,
        // whichever route said it.
        for (code, what) in [
            ("provider_login_expired", "ChatGPT sign-in"),
            ("provider_aws_credentials_expired", "AWS sign-in"),
            ("provider_aws_credentials_unavailable", "AWS sign-in"),
            ("provider_key_unavailable", "API key not set"),
            ("provider_http_401", "API key refused"),
            ("provider_http_403", "access refused"),
            ("provider_unavailable", "provider not set up"),
            ("workspace_required", "no folder to work in"),
        ] {
            let held = json!({"resume_at_ms": 9_000_000, "blocked": {"code": code}});
            let held = said(running("paced", held), false, false, true);
            assert_eq!(
                (held.word, held.mark, held.group),
                (format!("held: {what}"), "?", Group::NeedsYou)
            );
        }
        // A hold the daemon tries again on its own, an outage that outlasted
        // its retries or a usage limit, is paced: nothing for the person.
        for code in [
            "provider_stream_stalled",
            "provider_connection_reset",
            "provider_http_503",
            "provider_overloaded",
            "provider_quota_exhausted",
            "provider_rate_limited",
        ] {
            let on = json!({"resume_at_ms": 9_000_000, "blocked": {"code": code}});
            let paced = said(running("paced", on), false, false, true);
            assert_eq!(
                (paced.word.as_str(), paced.mark, paced.group),
                ("paced", "◌", Group::Working),
                "{code}"
            );
        }
        // An agent that never ran is starting, and works.
        let never = said(
            json!({"running_turn": null, "last": null}),
            false,
            false,
            true,
        );
        assert_eq!(
            (never.word.as_str(), never.mark, never.group),
            ("starting", "◌", Group::Working)
        );
        // An ended turn says how it ended.
        let ended = |status: &str, error| json!({"running_turn": null, "last": {"status": status, "error": error}});
        assert_eq!(word(ended("completed", json!(null)), false, false), "idle");
        assert_eq!(
            word(ended("failed", json!("provider_http_500")), false, false),
            "failed"
        );
        assert_eq!(
            word(ended("failed", json!("empty_completion")), false, false),
            "no reply"
        );
        assert_eq!(
            word(ended("interrupted", json!(null)), false, false),
            "interrupted"
        );
        // A status the table has no word for rests, idle: the daemon's word
        // stays in the protocol, and its mark is never `·`.
        let unknown = said(ended("vanished", json!(null)), false, false, true);
        assert_eq!((unknown.word.as_str(), unknown.mark), ("idle", "○"));
        // A question open needs the person, a failed turn too; done wins
        // once no turn runs, never while one does.
        assert_eq!(word(ended("failed", json!("x")), true, false), "needs you");
        assert_eq!(word(ended("failed", json!("x")), true, true), "done");
        assert_eq!(
            word(running("running", json!(null)), false, true),
            "working"
        );
    }

    #[test]
    fn every_word_has_one_group() {
        for (word, group) in [
            ("needs you", Group::NeedsYou),
            ("held: AWS sign-in", Group::NeedsYou),
            ("failed", Group::Failed),
            ("working", Group::Working),
            ("waiting on fix", Group::Working),
            ("queued", Group::Working),
            ("paced", Group::Working),
            ("paused", Group::Working),
            ("parked by a restart", Group::Working),
            ("starting", Group::Working),
            ("idle", Group::Idle),
            ("no reply", Group::Idle),
            ("interrupted", Group::Idle),
            ("done", Group::Done),
        ] {
            assert_eq!(State::of(word).group, group, "{word}");
        }
        // The groups' own words, and their counts.
        assert_eq!(Group::NeedsYou.counted(1), "needs you");
        assert_eq!(Group::NeedsYou.counted(2), "need you");
        assert_eq!(Group::Working.state().mark, "●");
    }

    #[test]
    fn every_state_has_one_mark_and_only_three_have_a_hue() {
        let yellow = Some(Color::Yellow);
        for (state, drawn, hue) in [
            ("needs you", "?", yellow),
            ("held: sign in to ChatGPT", "?", yellow),
            ("failed", "✗", Some(Color::Red)),
            ("working", "●", Some(Color::Cyan)),
            ("waiting on fix, docs", "◌", None),
            ("waiting on its reviewer", "◌", None),
            ("queued", "◌", None),
            ("paced", "◌", None),
            ("starting", "◌", None),
            ("idle", "○", None),
            ("no reply", "○", None),
            ("interrupted", "■", None),
            ("done", "✓", None),
        ] {
            let sign = sign(state);
            assert_eq!((&*sign.content, sign.style.fg), (drawn, hue), "{state}");
            // Muted is the quiet weight; the three with a hue are not.
            let dim = sign
                .style
                .add_modifier
                .contains(ratatui::style::Modifier::DIM);
            assert_eq!(dim, hue.is_none(), "{state}");
            assert_eq!(mark(state).content, format!("{drawn} "));
        }
    }

    #[test]
    fn a_reply_names_the_pull_request_it_links_last() {
        assert_eq!(
            pull_request(
                "Opened https://github.com/o/r/pull/12, then (https://github.com/o/r/pull/235/files)."
            ),
            Some("o/r#235".into())
        );
        assert_eq!(
            pull_request("MR: <https://gitlab.com/g/sub/r/-/merge_requests/7>"),
            Some("g/sub/r#7".into())
        );
        assert_eq!(
            pull_request("See https://github.com/o/r/issues/3 and #4"),
            None
        );
    }

    fn row(name: &str, state: &str, group: Group) -> Row {
        Row {
            name: name.into(),
            bot: format!("calc.{name}"),
            state: state.into(),
            running: matches!(group, Group::Working),
            seconds: Some(42),
            model: "chatgpt/gpt-6.1-sol".into(),
            group,
            maker: "calc.lead".into(),
            ..Row::default()
        }
    }

    #[test]
    fn the_pane_lists_the_projects_agents_the_lead_first_then_by_group() {
        use crate::workflow::view::{Counts, Live};
        let titled = |title: &str, row: Row| Row {
            title: title.into(),
            ..row
        };
        let helper = |name: &str, state: &str, group: Group, maker: &str| Row {
            maker: maker.into(),
            ..row(name, state, group)
        };
        let rows = [
            row("lead", "working", Group::Working),
            titled(
                "Round half cents to even",
                row("halves", "working", Group::Working),
            ),
            helper("halves-a", "working", Group::Working, "calc.halves"),
            helper("halves-b", "idle", Group::Idle, "calc.halves"),
            // A helper's own helper counts for the task too.
            helper("halves-c", "needs you", Group::NeedsYou, "calc.halves-a"),
            titled(
                "Check the README against the code",
                row("readme", "needs you", Group::NeedsYou),
            ),
            // Idle and done are /status's, and another agent's tasks are
            // its own.
            titled("Stop dividing by zero", row("divide", "idle", Group::Idle)),
            titled("Tidy", row("tidy", "done", Group::Done)),
            helper("other", "working", Group::Working, "calc.elsewhere"),
            Row {
                name: "workflow blind-role-eval-score".into(),
                bot: "calc.lead~r6".into(),
                state: "Score · 2 working, 3 finished".into(),
                maker: "calc.lead".into(),
                group: Group::Working,
                run: Some(Box::new(Live {
                    name: "blind-role-eval-score".into(),
                    phase: "Score".into(),
                    phases: vec![
                        (
                            "Find".into(),
                            Counts {
                                done: 3,
                                ..Default::default()
                            },
                        ),
                        (
                            "Score".into(),
                            Counts {
                                running: 2,
                                ..Default::default()
                            },
                        ),
                    ],
                    ..Default::default()
                })),
                ..Row::default()
            },
        ];
        let agents = agents("Tally invoices", &rows);
        let names: Vec<&str> = (agents.listed.iter())
            .map(|agent| agent.name.as_str())
            .collect();
        // The lead first, then by group; another agent's task is the
        // project's too, and a helper that needs the person shows alone.
        assert_eq!(
            names,
            [
                "lead",
                "workflow blind-role-eval-score",
                "halves-c",
                "readme",
                "halves",
                "other"
            ]
        );
        let halves = &agents.listed[4];
        assert_eq!(
            halves.helpers,
            [Group::Working, Group::Idle, Group::NeedsYou]
        );
        let text = |here: &str, width| -> Vec<String> {
            (agents_lines(&agents, here, width).into_iter())
                .map(|(line, _)| line.spans.iter().map(|s| s.content.as_ref()).collect())
                .collect::<Vec<String>>()
                .into_iter()
                .map(|line| line.trim_end().to_owned())
                .collect()
        };
        // No head and no counts: the first row is the project, which is
        // its lead, then the tasks hung two columns under it, the names in
        // one column.
        assert_eq!(
            text("calc.lead", 52),
            [
                " ● Tally invoices                       lead",
                "   ● blind-role-eval-score ✓✓✓ ●●",
                "   ? halves-c",
                "   ? Check the README against the code  readme",
                "   ● Round half cents to even           halves",
                "     └ 3 helpers, 1 needs you, 1 working",
                "   ● other",
            ]
        );
        // Narrow, the title is cut at a word; the mark and the name stay.
        assert_eq!(
            text("calc.lead", 30)[..4],
            [
                " ● Tally invoices     lead",
                "   ● blind-role-eval-s… ✓✓✓ ●●",
                "   ? halves-c",
                "   ? Check the…       readme",
            ]
        );
        // A click on an agent goes to it, but on this window's own, which
        // is bold and plain; helpers and a workflow go nowhere.
        let goes = |here: &str| -> Vec<Option<String>> {
            (agents_lines(&agents, here, 52).into_iter())
                .map(|(_, bot)| bot)
                .collect()
        };
        let link = |bot: &str| Some(format!("calc.{bot}"));
        assert_eq!(
            goes("calc.lead"),
            [
                None,
                None,
                link("halves-c"),
                link("readme"),
                link("halves"),
                None,
                link("other")
            ]
        );
        // The same list in a task's window, the lead a link there and the
        // task plain.
        assert_eq!(text("calc.halves", 52), text("calc.lead", 52));
        let from_task = goes("calc.halves");
        assert_eq!((&from_task[0], &from_task[4]), (&link("lead"), &None));
        let lines = agents_lines(&agents, "calc.halves", 52);
        let name = |row: usize, name: &str| {
            let span = (lines[row].0.spans.iter())
                .find(|s| s.content == name)
                .unwrap();
            (span.style.fg, span.style.add_modifier)
        };
        use ratatui::style::Modifier;
        assert_eq!(name(4, "halves"), (None, Modifier::BOLD));
        assert_eq!(name(0, "lead"), (Some(Color::Blue), Modifier::BOLD));
        // The agent you are on has its whole row on the band, from the
        // inset to the pane's edge, its title bold too; no other row is.
        let band = |line: &Line| -> (usize, usize) {
            let on = (line.spans.iter())
                .filter(|s| s.style.bg == Some(crate::look::BAND))
                .map(|s| s.content.width())
                .sum();
            let first = line.spans[0].style.bg;
            (on, usize::from(first == Some(crate::look::BAND)))
        };
        assert_eq!(band(&lines[4].0), (51, 0));
        assert!(
            (lines[4].0.spans.iter())
                .find(|s| s.content == "Round half cents to even")
                .is_some_and(|s| s.style.add_modifier == Modifier::BOLD)
        );
        for (row, (line, _)) in lines.iter().enumerate() {
            if row != 4 {
                assert_eq!(band(line), (0, 0), "row {row}");
            }
        }
        // In the lead's window, the project's row is the one on the band.
        let lines = agents_lines(&agents, "calc.lead", 52);
        assert_eq!(band(&lines[0].0), (51, 0));
        // As Projects draws a picked project: no row on the band, every
        // name a link, the lead's row even with no task under it.
        let drawn = agents_drawn(&agents, None, 52);
        assert!(drawn.iter().all(|(line, _)| band(line) == (0, 0)));
        assert_eq!(drawn[0].1, link("lead"));
        assert_eq!(drawn[4].1, link("halves"));
        // Only the lead, idle or not: not drawn.
        let alone = super::agents("Tally invoices", &rows[..1]);
        assert!(alone.is_empty() && agents_lines(&alone, "calc.lead", 52).is_empty());
        let drawn: Vec<String> = (agents_drawn(&alone, None, 52).into_iter())
            .map(|(line, _)| line.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(drawn, [" ● Tally invoices  lead"]);
    }

    #[test]
    fn tasks_for_blanks_give_times_that_hold_still_while_nothing_changes() {
        let working = Row {
            at: Some(5_000),
            ..row("add", "working", Group::Working)
        };
        let done = Row {
            at: Some(9_000),
            ..row("sub", "done", Group::Done)
        };
        let lead = row("lead", "working", Group::Working);
        let tasks = tasks(&mut [lead, working, done]);
        assert_eq!(tasks.len(), 2, "the lead is not a task");
        assert_eq!(
            (tasks[0]["at"].as_u64(), tasks[0]["seconds"].as_u64()),
            (Some(5), None)
        );
        assert_eq!(
            (tasks[1]["at"].as_u64(), tasks[1]["seconds"].as_u64()),
            (Some(9), Some(42))
        );
    }

    #[test]
    fn a_row_says_what_the_work_is_then_who_does_it() {
        let rows = [
            Row {
                title: "Tally invoices".into(),
                seconds: None,
                ..row("lead", "waiting on halves", Group::Working)
            },
            Row {
                title: "Check the README against the code".into(),
                seconds: None,
                ..row("readme", "needs you", Group::NeedsYou)
            },
            Row {
                title: "Round half cents to even".into(),
                seconds: Some(130),
                pr: "#412".into(),
                ..row("halves", "working", Group::Working)
            },
            // One with no title: its name alone.
            row("old", "working", Group::Working),
        ];
        let lines = text(&card("Tally invoices", &rows, 72, &[], Details::Quiet, &[]));
        let trimmed: Vec<&str> = lines.iter().map(|l| l.trim_end()).collect();
        assert_eq!(
            trimmed,
            [
                "Tally invoices · 1 needs you · 3 working",
                "",
                "Needs you · 1",
                " ? Check the README against the code  readme",
                "",
                "Working · 3",
                " ◌ Tally invoices                     lead · waiting on halves",
                " ● Round half cents to even           halves · 2m 10s               #412",
                " ● old · 42s",
            ]
        );
        // Too long for its row: the time goes first, then the title is
        // cut at a word; the mark and the name stay, the names still in
        // a column.
        let lines = text(&card("Tally invoices", &rows, 60, &[], Details::Quiet, &[]));
        assert_eq!(
            lines[7].trim_end(),
            " ● Round half cents to even           halves · 2m 10s   #412"
        );
        let lines = text(&card("Tally invoices", &rows, 44, &[], Details::Quiet, &[]));
        assert_eq!(
            lines[7].trim_end(),
            " ● Round half cents to even           halves"
        );
        let lines = text(&card("Tally invoices", &rows, 36, &[], Details::Quiet, &[]));
        assert_eq!(lines[3].trim_end(), " ? Check the README against…  readme");
        assert_eq!(lines[7].trim_end(), " ● Round half cents to even   halves");
        let lines = text(&card("Tally invoices", &rows, 30, &[], Details::Quiet, &[]));
        assert_eq!(lines[7].trim_end(), " ● Round half cents…    halves");
        // Too narrow for any word: the name stays whole.
        let lines = text(&card("Tally invoices", &rows, 14, &[], Details::Quiet, &[]));
        assert!(lines[7].contains("halves"), "{}", lines[7]);
    }

    fn text(card: &Card) -> Vec<String> {
        (card.lines.iter())
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn each_agent_is_its_state_and_time_and_more_says_the_rest() {
        let rows = [
            Row {
                profile: "superlead".into(),
                place: "tab 1".into(),
                ..row("lead", "working", Group::Working)
            },
            Row {
                latest: "asks: staging or prod?".into(),
                ..row("zero", "needs you", Group::NeedsYou)
            },
            Row {
                profile: "task".into(),
                pr: "2 reviews · o/r#9".into(),
                follows: "▲".into(),
                background: "↻ 1 automation".into(),
                place: "tab 2".into(),
                latest: "Opened the pull request.".into(),
                ..row("equal", "idle", Group::Idle)
            },
            row("old", "done", Group::Done),
        ];
        // As it opens: each agent, its state and time, the lead first in
        // its group; what one that needs the person waits for; Idle and
        // Done folded.
        let quiet = card("calc", &rows, 80, &[], Details::Quiet, &[]);
        assert_eq!(
            text(&quiet),
            [
                "calc · 1 needs you · 1 working · 1 idle · 1 done",
                "",
                "Needs you · 1",
                " ? zero · took 42s",
                "   └ asks: staging or prod?",
                "",
                "Working · 1",
                " ● lead · 42s",
                "",
                "Idle · 1 ▸",
                "",
                "Done · 1 ▸",
            ]
        );
        assert_eq!(quiet.folds, [(9, Group::Idle), (11, Group::Done)]);
        // Its code reviews show at the right as it opens, the rest not.
        let idle = card("calc", &rows, 80, &[Group::Idle], Details::Quiet, &[]);
        let lines = text(&idle);
        assert_eq!(lines[10].width(), 80);
        assert!(lines[10].starts_with(" ○ equal · took 42s "));
        assert!(lines[10].ends_with(" 2 reviews · o/r#9"), "{}", lines[10]);
        assert!(!lines[10].contains("tab 2") && !lines[10].contains('▲'));
        // More: what each tracks at its right.
        let plain = card(
            "calc",
            &rows,
            80,
            &[Group::Idle],
            Details::Picked(None),
            &[],
        );
        let lines = text(&plain);
        // What it waits for shows whether picked or not.
        assert_eq!(lines[3], " ? zero · took 42s");
        assert_eq!(lines[4], "   └ asks: staging or prod?");
        assert_eq!(
            lines[7].trim_end(),
            " ● lead · 42s                                                              tab 1"
        );
        assert_eq!(lines[7].width(), 80);
        assert_eq!(lines[9], "Idle · 1 ▾");
        assert_eq!(
            lines[10],
            " ○ equal · took 42s               ▲ · 2 reviews · o/r#9 · ↻ 1 automation · tab 2"
        );
        assert_eq!(lines[12], "Done · 1 ▸");
        assert_eq!(lines.len(), 13);
        assert_eq!(plain.folds, [(9, Group::Idle), (12, Group::Done)]);
        // Picked, its model, profile and latest step show under it.
        let picked = card(
            "calc",
            &rows,
            80,
            &[Group::Idle],
            Details::Picked(Some("calc.equal")),
            &[],
        );
        let lines = text(&picked);
        assert_eq!(lines[11], "   GPT 6.1 Sol · chatgpt · task profile");
        assert_eq!(lines[12], "   └ Opened the pull request.");
        let named: Vec<&str> = picked.named.iter().map(|(_, b)| b.as_str()).collect();
        assert_eq!(named, ["calc.zero", "calc.lead", "calc.equal"]);
        let opened = card("calc", &rows, 80, &[Group::Done], Details::Quiet, &[]);
        let lines = text(&opened);
        assert_eq!(lines[lines.len() - 2], "Done · 1 ▾");
        assert_eq!(lines[lines.len() - 1], " ✓ old · took 42s");
    }

    #[test]
    fn what_failed_is_its_own_group_after_what_needs_you() {
        let rows = [
            row("lead", "working", Group::Working),
            Row {
                latest: "asks: staging or prod?".into(),
                ..row("ask", "needs you", Group::NeedsYou)
            },
            Row {
                latest: "provider_failed: login expired".into(),
                ..row("broke", "failed", Group::Failed)
            },
            Row {
                maker: "calc.broke".into(),
                ..row("helper", "failed", Group::Failed)
            },
        ];
        let card = card("calc", &rows, 80, &[], Details::Quiet, &[]);
        assert_eq!(
            text(&card),
            [
                "calc · 1 needs you · 2 failed · 1 working",
                "",
                "Needs you · 1",
                " ? ask · took 42s",
                "   └ asks: staging or prod?",
                "",
                "Failed · 2",
                " ✗ broke · took 42s",
                "   └ provider_failed: login expired",
                "   ▸ 1 helper, 1 failed",
                " ✗ helper · took 42s",
                "",
                "Working · 1",
                " ● lead · 42s",
            ]
        );
        let counted = counts(&rows);
        assert_eq!(
            (counted.needs_you, counted.failed, counted.working),
            (1, 2, 1)
        );
        assert_eq!(background_alert(0), None);
        let alert = background_alert(2).unwrap();
        assert_eq!(alert.said, "2 failed in the background");
        assert_eq!(alert.opens, Some("background"));
    }

    #[test]
    fn what_needs_you_counts_every_question_open_and_its_heading_the_agents() {
        // A lead with two questions open, a task held on an approval alone.
        let rows = [
            Row {
                questions: 2,
                ..row("lead", "needs you", Group::NeedsYou)
            },
            row("deploy", "needs you", Group::NeedsYou),
            row("halves", "working", Group::Working),
        ];
        let card = card("calc", &rows, 80, &[], Details::Quiet, &[]);
        let text = text(&card);
        assert_eq!(text[0], "calc · 3 need you · 1 working");
        assert_eq!(text[2], "Needs you · 2");
        assert_eq!((counts(&rows).needs_you, counts(&rows).working), (3, 1));
        assert_eq!((needing(0), needing(1), needing(4)), (1, 1, 4));
    }

    #[test]
    fn idle_folds_to_its_heading_until_opened() {
        let rows: Vec<Row> = (0..11)
            .map(|n| row(&format!("t{n}"), "idle", Group::Idle))
            .collect();
        let shut = card("calc", &rows, 80, &[], Details::Quiet, &[]);
        let lines = text(&shut);
        assert_eq!(lines[2], "Idle · 11 ▸");
        assert_eq!(lines.len(), 3);
        assert!(shut.named.is_empty());
        assert_eq!(shut.folds, [(2, Group::Idle)]);
        let open = card("calc", &rows, 80, &[Group::Idle], Details::Quiet, &[]);
        let lines = text(&open);
        assert_eq!(lines[2], "Idle · 11 ▾");
        assert_eq!(open.named.len(), 11);
        assert_eq!(open.folds, [(2, Group::Idle)]);
    }

    #[test]
    fn a_tasks_own_helpers_fold_under_it() {
        let helper = |name: &str, state: &str, group: Group, maker: &str| Row {
            maker: format!("calc.{maker}"),
            ..row(name, state, group)
        };
        let rows = [
            row("fix", "working", Group::Working),
            helper("review", "working", Group::Working, "fix"),
            helper("tests", "idle", Group::Idle, "fix"),
            // Its helper's helper is the task's too.
            helper("lint", "idle", Group::Idle, "tests"),
            // One that needs the person is listed with what needs them.
            helper("ask", "needs you", Group::NeedsYou, "fix"),
        ];
        let shut = card("calc", &rows, 80, &[], Details::Picked(None), &[]);
        let lines = text(&shut);
        assert_eq!(lines[2], "Needs you · 1");
        assert_eq!(lines[3], " ? ask · took 42s");
        assert_eq!(lines[5], "Working · 1");
        assert_eq!(lines[6], " ● fix · 42s");
        assert_eq!(lines[7], "   ▸ 4 helpers, 1 needs you, 1 working");
        assert_eq!(lines.len(), 8);
        assert_eq!(shut.helpers, [(7, "calc.fix".to_owned())]);
        let open = card(
            "calc",
            &rows,
            80,
            &[],
            Details::Picked(None),
            &["calc.fix".to_owned()],
        );
        let lines = text(&open);
        assert_eq!(lines[7], "   ▾ 4 helpers, 1 needs you, 1 working");
        assert_eq!(lines[8], "   ● review · 42s");
        assert_eq!(lines[9], "   ○ tests · took 42s");
        assert_eq!(lines[10], "   ○ lint · took 42s");
        assert_eq!(lines[11], "   ? ask · took 42s");
        let named: Vec<&str> = open.named.iter().map(|(_, b)| b.as_str()).collect();
        assert_eq!(
            named,
            [
                "calc.ask",
                "calc.fix",
                "calc.review",
                "calc.tests",
                "calc.lint",
                "calc.ask"
            ]
        );
    }

    /// A task with four agents, `errors.1` to `errors.4`, and the lead.
    fn four_agents() -> Vec<Row> {
        let agent = |n: u32, state: &str, group: Group, seconds| Row {
            title: "Move shop to typed errors".into(),
            seconds,
            ..row(&format!("errors.{n}"), state, group)
        };
        vec![
            Row {
                title: "Tally invoices".into(),
                seconds: None,
                ..row("lead", "idle", Group::Idle)
            },
            // In the order they last moved, not of their names.
            agent(3, "working", Group::Working, Some(240)),
            Row {
                latest: "asks: Keep the old enum as an alias?".into(),
                ..agent(2, "needs you", Group::NeedsYou, None)
            },
            agent(4, "idle", Group::Idle, None),
            agent(1, "working", Group::Working, Some(720)),
        ]
    }

    #[test]
    fn a_task_with_several_agents_is_one_row_with_its_agents_under_it() {
        let rows = four_agents();
        let drawn = card("Tally invoices", &rows, 72, &[], Details::Quiet, &[]);
        let lines = text(&drawn);
        let trimmed: Vec<&str> = lines.iter().map(|l| l.trim_end()).collect();
        // The head counts each agent; the task stands in the group of
        // its most pressing agent's mark, its agents in their names' order.
        assert_eq!(
            trimmed,
            [
                "Tally invoices · 1 needs you · 2 working · 2 idle",
                "",
                "Needs you · 1",
                " ? Move shop to typed errors  4 agents",
                "     ● errors.1               12m 00s",
                "     ? errors.2",
                "       └ asks: Keep the old enum as an alias?",
                "     ● errors.3               4m 00s",
                "     ○ errors.4",
                "",
                "Idle · 1 ▸",
            ]
        );
        // Enter on the task's row goes to the agent whose mark it shows;
        // each agent's row is its own.
        assert_eq!(
            drawn.tasks,
            [(3, "calc.errors".to_owned(), "calc.errors.2".to_owned())]
        );
        let named: Vec<(usize, &str)> = (drawn.named.iter())
            .map(|(at, bot)| (*at, bot.as_str()))
            .collect();
        assert_eq!(
            named,
            [
                (4, "calc.errors.1"),
                (5, "calc.errors.2"),
                (7, "calc.errors.3"),
                (8, "calc.errors.4")
            ]
        );
        // The state word only where the mark does not say it.
        let mut waiting = rows.clone();
        waiting[4].state = "waiting on errors.3".into();
        let lines = text(&card(
            "Tally invoices",
            &waiting,
            72,
            &[],
            Details::Quiet,
            &[],
        ));
        assert_eq!(
            lines[4].trim_end(),
            "     ◌ errors.1 · waiting on errors.3 · 12m 00s"
        );
        // Folded, its agents are a count: what needs you, failed and works.
        let shut = card(
            "Tally invoices",
            &rows,
            72,
            &[],
            Details::Quiet,
            &["calc.errors".to_owned()],
        );
        let lines = text(&shut);
        assert_eq!(
            lines[3].trim_end(),
            " ? Move shop to typed errors  ▸ 4 agents, 1 needs you, 2 working"
        );
        assert_eq!(lines[4], "");
        assert!(shut.named.is_empty());
        assert_eq!(shut.tasks[0].0, 3);
    }

    #[test]
    fn a_task_s_mark_is_its_most_pressing_agent_s() {
        let mut rows = four_agents();
        // None needs you: the first working one, by name, leads.
        rows[2].group = Group::Idle;
        rows[2].state = "idle".into();
        rows[2].latest.clear();
        let drawn = card("Tally invoices", &rows, 72, &[], Details::Quiet, &[]);
        let lines = text(&drawn);
        assert_eq!(lines[2], "Working · 1");
        assert!(lines[3].starts_with(" ● Move shop"), "{}", lines[3]);
        assert_eq!(drawn.tasks[0].2, "calc.errors.1");
        // A working agent's turn outranks one waiting in the same group.
        rows[4].state = "waiting on errors.3".into();
        rows[4].running = false;
        let drawn = card("Tally invoices", &rows, 72, &[], Details::Quiet, &[]);
        assert_eq!(drawn.tasks[0].2, "calc.errors.3");
        // All idle: in Idle, folded with its group.
        for row in &mut rows[1..] {
            (row.group, row.state, row.running) = (Group::Idle, "idle".into(), false);
        }
        let drawn = card("Tally invoices", &rows, 72, &[], Details::Quiet, &[]);
        assert_eq!(text(&drawn)[2], "Idle · 2 ▸");
        assert!(drawn.tasks.is_empty());
    }

    #[test]
    fn a_task_with_one_agent_stays_one_row() {
        // One numbered agent left of its task is a row as any other.
        let rows = [four_agents().remove(1)];
        let lines = text(&card("calc", &rows, 72, &[], Details::Quiet, &[]));
        assert_eq!(
            lines[3].trim_end(),
            " ● Move shop to typed errors  errors.3 · 4m 00s"
        );
        assert_eq!(task_of("calc.errors.3"), Some(("calc.errors", 3)));
        assert_eq!(task_of("calc.errors"), None);
        assert_eq!(task_of("calc.v2"), None);
    }

    #[test]
    fn with_boards_off_a_task_s_agents_are_each_their_own_row() {
        let rows = four_agents();
        let listed: Vec<&Row> = rows.iter().collect();
        let helping = std::collections::HashSet::new();
        assert_eq!(several(&listed, &helping, true).len(), 1);
        assert!(several(&listed, &helping, false).is_empty());
    }

    #[test]
    fn the_pane_lists_a_task_s_agents_that_need_you_fail_or_work_under_it() {
        let rows = four_agents();
        let agents = agents("Tally invoices", &rows);
        let drawn = agents_lines(&agents, "calc.lead", 52);
        let text: Vec<String> = (drawn.iter())
            .map(|(line, _)| {
                let line: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
                line.trim_end().to_owned()
            })
            .collect();
        assert_eq!(
            text,
            [
                " ○ Tally invoices               lead",
                "   ? Move shop to typed errors  4 agents",
                "       ● errors.1",
                "       ? errors.2",
                "       ● errors.3",
            ]
        );
        let goes: Vec<Option<&str>> = drawn.iter().map(|(_, bot)| bot.as_deref()).collect();
        assert_eq!(
            goes,
            [
                None,
                Some("calc.errors.2"),
                Some("calc.errors.1"),
                Some("calc.errors.2"),
                Some("calc.errors.3"),
            ]
        );
        // In errors.2's window its own row is on the band, not the task's.
        let from_two = agents_lines(&agents, "calc.errors.2", 52);
        let banded = |row: usize| from_two[row].0.spans.last().unwrap().style.bg;
        assert_eq!(banded(3), Some(crate::look::BAND));
        assert_eq!(banded(1), None);
        // Stepping goes through its agents as through any row.
        let steps: Vec<&str> = agents.steps().map(|agent| agent.bot.as_str()).collect();
        assert_eq!(
            steps,
            [
                "calc.lead",
                "calc.errors.1",
                "calc.errors.2",
                "calc.errors.3"
            ]
        );
        // With none of its agents needing you, failed or working, the
        // task is not listed.
        let mut idle = rows.clone();
        for row in &mut idle[1..] {
            (row.group, row.state, row.running) = (Group::Idle, "idle".into(), false);
        }
        assert!(super::agents("Tally invoices", &idle).is_empty());
    }
}
