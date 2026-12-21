//! `/audit`: every tool call the project's agents made, or every agent's,
//! newest first, from the daemon's audit trail: when, which agent, the
//! tool, what kind of tool it is and where it ran, who let it run, how it
//! ended, and the start of what it was given. Filtered by kind (`t`), where
//! it ran (`w`) and who allowed it (`b`); ↑ and ↓ pick a row and Enter
//! opens its agent. A call whose commands reached hosts through the
//! sandbox's proxy opens with → to list them, and says on its row when one
//! was refused. One daemon read, `audit`, each time a filter changes and
//! every few seconds while it is open: the newest rows only, which the
//! trail answers at once, with their hosts.
use crate::background::Scope;
use crate::reading::{self, Before};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    style::{Color, Stylize},
    text::{Line, Span},
};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthStr;

/// How often the open view reads again.
const FRESH: Duration = Duration::from_secs(5);
/// The rows one read shows.
const ROWS: usize = 200;
/// Each filter's values in the order its key steps through them, the
/// daemon's words; none is every row.
const KINDS: [&str; 7] = [
    "shell", "file", "mcp", "browser", "desktop", "agents", "web",
];
const PLACES: [&str; 3] = ["sandbox", "outside", "external"];
const APPROVERS: [&str; 4] = ["nobody", "person", "reviewer", "rule"];
/// The hosts an opened call lists of those it reached; the rest are a
/// count.
const REACHED: usize = 5;
/// A width no row is cut at: what find reads.
const WIDE: usize = usize::MAX / 2;

/// What a key did to the view.
#[derive(Debug, PartialEq)]
pub enum Key {
    Stay,
    Close,
    /// Open this agent, the picked row's.
    Open(String),
}

/// What `esc` puts back when it drops a find: the call picked, by its
/// row's id, and the calls open.
type Kept = (Option<i64>, HashSet<i64>);

/// `/audit`, open.
pub struct View {
    scope: Scope,
    /// Every agent's calls, not only the project's.
    all: bool,
    /// Each filter's place in its values, past the last none.
    kind: usize,
    place: usize,
    approved: usize,
    rows: Vec<Value>,
    error: Option<String>,
    /// When it was read last; none until it is, or once it must be again.
    at: Option<Instant>,
    /// When the person last asked for a read: the view opened, or a key
    /// changed what it shows. The sign's clock counts from it.
    asked: Instant,
    /// The row ↑ and ↓ picked, by its place in the list. A read keeps it
    /// on its call wherever the call moved.
    pub pick: Option<usize>,
    /// The calls opened to list their hosts, by their rows' ids, so a
    /// read keeps each open wherever it moved.
    open: HashSet<i64>,
    /// `ctrl+f`: what is typed narrows the rows read to those that say
    /// it, in their words or their hosts', and each call left that has
    /// hosts stands open. `esc` puts back the pick and what was open. It
    /// reads nothing: the rows are the last read's.
    finding: Option<crate::find::Find<Kept>>,
    /// Bumped whenever the view's state changes, so [`View::fresh`] skips
    /// rebuilding the card on frames where nothing moved.
    changed: u64,
    /// `(width, changed, pick, reading_phase)` last drawn.
    drawn: Option<(usize, u64, Option<usize>, Option<u64>)>,
}

/// The value at `at` among `values`, none past them.
fn picked(values: &[&'static str], at: usize) -> Option<&'static str> {
    values.get(at).copied()
}

impl View {
    pub fn new(scope: Scope) -> Self {
        Self {
            scope,
            all: false,
            kind: KINDS.len(),
            place: PLACES.len(),
            approved: APPROVERS.len(),
            rows: Vec::new(),
            error: None,
            at: None,
            asked: Instant::now(),
            pick: None,
            open: HashSet::new(),
            finding: None,
            changed: 0,
            drawn: None,
        }
    }

    /// Whether the card at `width` differs from the one last drawn.
    pub fn fresh(&mut self, width: usize) -> bool {
        let waiting = self.at.is_none().then(|| reading::phase(self.asked));
        let now = (width, self.changed, self.pick, waiting);
        let fresh = self.drawn != Some(now);
        self.drawn = Some(now);
        fresh
    }

    /// Whether it should be read again now.
    pub fn due(&self) -> bool {
        self.at.is_none_or(|at| at.elapsed() >= FRESH)
    }

    /// The `audit` request for what it shows.
    pub fn query(&self) -> Value {
        let mut query = json!({"limit": ROWS});
        if !self.all {
            query["bot"] = json!(self.scope.glob);
        }
        for (field, value) in [
            ("kind", picked(&KINDS, self.kind)),
            ("place", picked(&PLACES, self.place)),
            ("approved", picked(&APPROVERS, self.approved)),
        ] {
            if let Some(value) = value {
                query[field] = json!(value);
            }
        }
        query
    }

    /// What the read came back with.
    pub fn loaded(&mut self, page: Result<Value, String>) {
        self.changed = self.changed.wrapping_add(1);
        self.at = Some(Instant::now());
        match page {
            Ok(page) => {
                self.error = None;
                let picked = self.picked_id();
                self.rows = page["rows"].as_array().cloned().unwrap_or_default();
                // With rows, one is always picked: the call picked before,
                // wherever the read put it, else the first to start; while
                // finding, one that says what is typed.
                self.pick = picked.and_then(|id| self.place_of(id)).or_else(|| {
                    (!self.rows.is_empty()).then(|| self.pick.unwrap_or(0).min(self.rows.len() - 1))
                });
                if self.pick.is_some_and(|at| !self.shown(at)) {
                    self.pick = self.shown_rows().first().copied();
                }
            }
            Err(error) => self.error = Some(error),
        }
    }

    /// The picked call's row id.
    fn picked_id(&self) -> Option<i64> {
        self.pick.and_then(|at| id(self.rows.get(at)?))
    }

    /// Where the call whose row id is `id` is in the list.
    fn place_of(&self, id: i64) -> Option<usize> {
        self.rows
            .iter()
            .position(|row| row["id"].as_i64() == Some(id))
    }

    /// Whether the row at `at` says what is typed to find, in the words
    /// it is drawn with and those its hosts are listed with: every row
    /// before anything is typed.
    fn shown(&self, at: usize) -> bool {
        let Some(find) = self.finding.as_ref().filter(|find| find.typed()) else {
            return true;
        };
        let Some(row) = self.rows.get(at) else {
            return false;
        };
        let name = self.name(row["bot"].as_str().unwrap_or("?"));
        let mut words = line(row, &name, name.width(), WIDE, false, true).to_string();
        for host in host_lines(row, WIDE) {
            words.push('\n');
            words.push_str(&host.to_string());
        }
        find.says(&words)
    }

    /// The rows shown, by their place in the list.
    fn shown_rows(&self) -> Vec<usize> {
        (0..self.rows.len()).filter(|at| self.shown(*at)).collect()
    }

    /// Whether the call at `at` is drawn open, its hosts under it: opened,
    /// or left by a find, which keeps every call it leaves that has hosts
    /// open.
    fn is_open(&self, at: usize) -> bool {
        let Some(row) = self.rows.get(at).filter(|row| has_hosts(row)) else {
            return false;
        };
        let typed = self.finding.as_ref().is_some_and(|find| find.typed());
        typed || id(row).is_some_and(|id| self.open.contains(&id))
    }

    /// Each call shown, by its place in the list, with the row of the card
    /// it starts on: one line each under the heading, and an open call's
    /// hosts under it.
    fn placed(&self) -> Vec<(usize, usize)> {
        let mut next = 2;
        (self.shown_rows().into_iter())
            .map(|at| {
                let start = next;
                next += 1;
                if self.is_open(at) {
                    next += under(&self.rows[at]);
                }
                (at, start)
            })
            .collect()
    }

    /// Whether a find is under way.
    pub fn finding(&self) -> bool {
        self.finding.is_some()
    }

    /// The find field, while finding: how many calls say what is typed,
    /// of how many were read.
    pub fn field(&self) -> Option<crate::find::Field> {
        let find = self.finding.as_ref()?;
        let left = self.shown_rows().len();
        Some(crate::find::Field::rows(&find.query, left, self.rows.len()))
    }

    /// Words pasted while finding, as if typed: whether a find took them.
    pub fn paste(&mut self, text: &str) -> bool {
        let Some(find) = &mut self.finding else {
            return false;
        };
        find.paste(text);
        self.pick = self.shown_rows().first().copied();
        self.changed = self.changed.wrapping_add(1);
        true
    }

    /// → opens the picked call to list its hosts, ← closes it: whether
    /// that changed anything. A call with no hosts, or already so, is
    /// left as it is.
    pub fn fold(&mut self, open: bool) -> bool {
        let Some(at) = self.pick.filter(|at| self.shown(*at)) else {
            return false;
        };
        let Some(id) = self.rows.get(at).filter(|row| has_hosts(row)).and_then(id) else {
            return false;
        };
        let changed = match open {
            true => self.open.insert(id),
            false => self.open.remove(&id),
        };
        if changed {
            self.changed = self.changed.wrapping_add(1);
        }
        changed
    }

    /// A click on a call's `▸` or `▾`: the call picked, and opened or
    /// closed.
    pub fn toggle(&mut self, id: i64) {
        let Some(at) = self.place_of(id).filter(|at| self.shown(*at)) else {
            return;
        };
        self.pick = Some(at);
        if !self.open.remove(&id) {
            self.open.insert(id);
        }
        self.changed = self.changed.wrapping_add(1);
    }

    pub fn key(&mut self, key: KeyEvent) -> Key {
        self.changed = self.changed.wrapping_add(1);
        // `ctrl+f`: what is typed narrows the rows, the pick on the first
        // that says it; `esc` drops the find and puts back the pick and
        // what was open. The arrows and `enter` stay the list's.
        if let Some(find) = &mut self.finding {
            match find.key(&key) {
                crate::find::Typed::Dropped => {
                    let (picked, open) = self.finding.take().map(|find| find.before).unzip();
                    self.open = open.unwrap_or_default();
                    self.pick = (picked.flatten())
                        .and_then(|id| self.place_of(id))
                        .or(self.pick)
                        .map(|at| at.min(self.rows.len().saturating_sub(1)))
                        .filter(|_| !self.rows.is_empty());
                    return Key::Stay;
                }
                crate::find::Typed::Changed => {
                    self.pick = self.shown_rows().first().copied();
                    return Key::Stay;
                }
                crate::find::Typed::Held => return Key::Stay,
                crate::find::Typed::Other => {}
            }
        } else if crate::find::opens(&key) {
            self.finding = Some(crate::find::Find::new((
                self.picked_id(),
                self.open.clone(),
            )));
            return Key::Stay;
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return match key.code {
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => Key::Close,
                _ => Key::Stay,
            };
        }
        let step = |at: &mut usize, values: usize| *at = (*at + 1) % (values + 1);
        match key.code {
            KeyCode::Esc => return Key::Close,
            KeyCode::Enter => {
                let picked = self.pick.filter(|at| self.shown(*at));
                return match picked.and_then(|at| self.rows.get(at)) {
                    Some(row) => Key::Open(row["bot"].as_str().unwrap_or_default().to_owned()),
                    // A find that keeps nothing picks nothing to open.
                    None if self.finding.is_some() => Key::Stay,
                    None => Key::Close,
                };
            }
            // A call's hosts: → and `l` open them, `h` closes them, as ←
            // does where the pane hands it on.
            KeyCode::Right | KeyCode::Char('l') => {
                self.fold(true);
                return Key::Stay;
            }
            KeyCode::Char('h') => {
                self.fold(false);
                return Key::Stay;
            }
            KeyCode::Up | KeyCode::Down | KeyCode::Char('k' | 'j') => {
                // Among the calls shown: the hosts under one are not
                // picked.
                let shown = self.shown_rows();
                let down = matches!(key.code, KeyCode::Down | KeyCode::Char('j'));
                let at = self
                    .pick
                    .and_then(|pick| shown.iter().position(|at| *at == pick));
                let next = match (at, down) {
                    (Some(at), true) => (at + 1).min(shown.len().saturating_sub(1)),
                    (Some(at), false) => at.saturating_sub(1),
                    (None, _) => 0,
                };
                if let Some(next) = shown.get(next) {
                    self.pick = Some(*next);
                }
                return Key::Stay;
            }
            KeyCode::Char('a') => self.all = !self.all,
            KeyCode::Char('t') => step(&mut self.kind, KINDS.len()),
            KeyCode::Char('w') => step(&mut self.place, PLACES.len()),
            KeyCode::Char('b') => step(&mut self.approved, APPROVERS.len()),
            _ => return Key::Stay,
        }
        self.at = None;
        self.asked = Instant::now();
        self.pick = None;
        Key::Stay
    }

    /// The row of the card each call starts on, in their order.
    pub fn starts(&self) -> Vec<usize> {
        match self.error {
            Some(_) => Vec::new(),
            None => self.placed().into_iter().map(|(_, start)| start).collect(),
        }
    }

    /// The row at `at` among those shown picked, as a click picks it.
    pub fn pick_at(&mut self, at: usize) {
        if let Some(row) = self.shown_rows().get(at) {
            self.pick = Some(*row);
            self.changed = self.changed.wrapping_add(1);
        }
    }

    /// The row of the card the picked call is on, to keep it in view.
    pub fn picked_row(&self) -> Option<usize> {
        let pick = self.pick?;
        (self.placed().into_iter()).find_map(|(at, start)| (at == pick).then_some(start))
    }

    /// The card at `width`.
    pub fn card(&self, width: usize) -> Vec<Line<'static>> {
        let whose = match self.all {
            true => "every project".to_owned(),
            false => self.scope.project.clone(),
        };
        let filters: Vec<&str> = [
            picked(&KINDS, self.kind),
            picked(&PLACES, self.place),
            picked(&APPROVERS, self.approved).map(|_| "by"),
        ]
        .into_iter()
        .flatten()
        .collect();
        let mut head = vec![Span::raw(whose).bold()];
        let mut said = Vec::new();
        if let Some(kind) = picked(&KINDS, self.kind) {
            said.push(kind.to_owned());
        }
        if let Some(place) = picked(&PLACES, self.place) {
            said.push(format!("ran {place}"));
        }
        if let Some(who) = picked(&APPROVERS, self.approved) {
            said.push(format!("allowed by {who}"));
        }
        if !said.is_empty() {
            head.push(Span::raw(format!(" · {}", said.join(" · "))).dim());
        }
        // A key changed what it shows: the rows read before stay, and the
        // head says it reads.
        if self.at.is_none() && !self.rows.is_empty() {
            head.push(reading::head(self.asked));
        }
        let mut out = vec![Line::from(head), Line::default()];
        let before = match (&self.error, self.at, self.rows.is_empty()) {
            (Some(error), _, _) => Some(Before::Failed("the audit trail", error)),
            (None, None, true) => Some(Before::Reading(self.asked)),
            (None, Some(_), true) => Some(Before::Empty(
                match filters.is_empty() {
                    true => "No tool calls yet.",
                    false => "No tool calls match.",
                },
                &["Each tool call an agent makes shows here as it ends."],
            )),
            _ => None,
        };
        if let Some(before) = before {
            out.extend(reading::lines(before));
            return out;
        }
        let placed = self.placed();
        if let Some(find) = self.finding.as_ref().filter(|_| placed.is_empty()) {
            out.push(Line::from(format!("nothing here matches {}", find.query)).dim());
            return out;
        }
        let names: Vec<String> = (self.rows.iter())
            .map(|row| self.name(row["bot"].as_str().unwrap_or("?")))
            .collect();
        let name_width = names.iter().map(|n| n.width()).max().unwrap_or(0).min(20);
        for (at, _) in placed {
            let row = &self.rows[at];
            let open = self.is_open(at);
            let picked = self.pick == Some(at);
            out.push(line(row, &names[at], name_width, width, picked, open));
            if open {
                out.extend(host_lines(row, width));
            }
        }
        out
    }

    /// Each agent the card's rows name, where its name runs: after the
    /// head and its gap, at the time's end.
    pub fn agents(&self) -> crate::links::Agents {
        if self.error.is_some() {
            return Vec::new();
        }
        let names: Vec<String> = (self.rows.iter())
            .map(|row| self.name(row["bot"].as_str().unwrap_or("?")))
            .collect();
        let name_width = names.iter().map(|n| n.width()).max().unwrap_or(0).min(20);
        (self.placed().into_iter())
            .filter_map(|(at, start)| {
                let bot = self.rows[at]["bot"].as_str()?;
                let wide = names[at].width().min(name_width) as u16;
                Some((start, NAME_AT, NAME_AT + wide, bot.to_owned()))
            })
            .collect()
    }

    /// Each call with hosts, by the card's row it starts on and its row's
    /// id: its `▸` or `▾`, in the row's first cell, opens or closes it.
    pub fn folds(&self) -> Vec<(usize, i64)> {
        if self.error.is_some() {
            return Vec::new();
        }
        (self.placed().into_iter())
            .filter_map(|(at, start)| {
                let row = self.rows.get(at).filter(|row| has_hosts(row))?;
                Some((start, id(row)?))
            })
            .collect()
    }

    /// A bot's name as the card shows it: short in the project, whole
    /// across every agent.
    fn name(&self, bot: &str) -> String {
        match self.all {
            true => bot.to_owned(),
            false => self.scope.short(bot),
        }
    }

    pub fn keys(&self) -> String {
        // While finding, a letter is typed: the filters' letters are not
        // listed, and `esc` drops the find first.
        if self.finding.is_some() {
            return (crate::hint::Keys::new().pick())
                .enter(crate::hint::Enter::Open)
                .esc(crate::hint::Esc::Cancel)
                .text();
        }
        let scope = match self.all {
            true => "a this project",
            false => "a every project",
        };
        let (key, does) = scope.split_once(' ').unwrap_or((scope, ""));
        (crate::hint::Keys::new()
            .pick()
            .enter(crate::hint::Enter::Open))
        .find()
        .key("t", "kind")
        .key("w", "where")
        .key("b", "by")
        .key(key, does)
        .esc(crate::hint::Esc::Close)
        .text()
    }
}

/// A row's id in the audit trail.
fn id(row: &Value) -> Option<i64> {
    row["id"].as_i64()
}

/// The hosts a call's commands reached or were refused, in the order
/// first asked for.
fn hosts(row: &Value) -> &[Value] {
    row["hosts"].as_array().map_or(&[], Vec::as_slice)
}

/// How many hosts the page left out of the call's: none but on a call
/// past the page's room.
fn hosts_more(row: &Value) -> u64 {
    row["hosts_more"].as_u64().unwrap_or(0)
}

/// Whether the call has hosts to list, and so opens.
fn has_hosts(row: &Value) -> bool {
    !hosts(row).is_empty() || hosts_more(row) > 0
}

/// Whether the proxy refused the host.
fn refused(host: &Value) -> bool {
    host["decision"].as_str() != Some("allow")
}

/// A host as an opened call lists it: `HOST:PORT`, and the protocol only
/// when it is not an HTTPS tunnel.
fn host_at(host: &Value) -> String {
    let at = format!("{}:{}", host["host"].as_str().unwrap_or("-"), host["port"]);
    match host["protocol"].as_str().unwrap_or("https_connect") {
        "https_connect" => at,
        "socks5_tcp" => format!("{at} socks5"),
        other => format!("{at} {other}"),
    }
}

/// Why the proxy refused a host, in this book's words, never the
/// daemon's.
fn why(host: &Value) -> &'static str {
    match host["reason"].as_str() {
        Some("denied") => "a deny rule names it",
        Some("not_allowed") => "no rule allows it",
        Some("not_allowed_local") => "local address, not named",
        _ => "refused",
    }
}

/// How often a call's commands asked for a host.
fn how_often(host: &Value) -> String {
    match host["count"].as_u64().unwrap_or(1) {
        0 | 1 => "once".to_owned(),
        2 => "twice".to_owned(),
        n => format!("{n} times"),
    }
}

/// What the row at rest says of a call's refused hosts, after how it
/// ended: the first by its name, without its port, and how many more;
/// short of room, only how many. None when none was refused.
fn refused_words(row: &Value, named: bool) -> Option<String> {
    let mut refused = hosts(row).iter().filter(|host| refused(host));
    let first = refused.next()?;
    let more = refused.count();
    Some(match (named, more) {
        (true, 0) => format!(" ✗ refused {}", first["host"].as_str().unwrap_or("-")),
        (true, more) => format!(
            " ✗ refused {} +{more}",
            first["host"].as_str().unwrap_or("-")
        ),
        (false, more) => format!(" ✗ refused {}", more + 1),
    })
}

/// How many rows an opened call lists under it.
fn under(row: &Value) -> usize {
    let refused = hosts(row).iter().filter(|host| refused(host)).count();
    let reached = hosts(row).len() - refused;
    let more = reached.saturating_sub(REACHED) as u64 + hosts_more(row);
    refused + reached.min(REACHED) + usize::from(more > 0)
}

/// The hosts of an opened call, a row each from the agent's column: every
/// refused host first, its `✗` and name in `failed` and why muted; then
/// the first few it reached, two cells in so the names line up; then one
/// muted row for the rest, the page's left out among them. How often is
/// at the right edge, muted, where there is room for it.
fn host_lines(row: &Value, width: usize) -> Vec<Line<'static>> {
    let indent = " ".repeat(usize::from(NAME_AT));
    // The call's row ends a cell short of the width; so do these.
    let edge = width.saturating_sub(1);
    let with_often = |mut spans: Vec<Span<'static>>, host: &Value| {
        let often = how_often(host);
        let used: usize = spans.iter().map(|span| span.width()).sum();
        // Find reads the rows at no width: how often a gap after.
        let gap = match width {
            WIDE => 2,
            _ => edge.saturating_sub(used + often.width()),
        };
        if gap >= 2 {
            spans.push(Span::raw(" ".repeat(gap)));
            spans.push(Span::raw(often).dim());
        }
        Line::from(spans)
    };
    let (refused, reached): (Vec<&Value>, Vec<&Value>) =
        hosts(row).iter().partition(|host| refused(host));
    let mut out = Vec::new();
    for host in refused {
        out.push(with_often(
            vec![
                Span::raw(indent.clone()),
                Span::raw(format!("✗ {}", host_at(host))).fg(Color::Red),
                Span::raw(format!("  {}", why(host))).dim(),
            ],
            host,
        ));
    }
    for host in reached.iter().take(REACHED) {
        out.push(with_often(
            vec![
                Span::raw(indent.clone()),
                Span::raw(format!("  {}", host_at(host))),
            ],
            host,
        ));
    }
    let more = reached.len().saturating_sub(REACHED) as u64 + hosts_more(row);
    if more > 0 {
        out.push(Line::from(vec![
            Span::raw(indent),
            Span::raw(format!("  +{more} more reached")).dim(),
        ]));
    }
    out
}

/// The column a row's agent starts at: past ` HH:MM:SS `.
const NAME_AT: u16 = 10;

/// A call on one line: whether it opens, its local time, agent, tool,
/// kind and place, who allowed it, how it ended, any host refused, and the
/// start of its arguments, cut to `width`. Short of room the arguments go
/// first, then the refused host's name for a count, then where it ran and
/// who allowed it; the refused words never go.
fn line(
    row: &Value,
    name: &str,
    name_width: usize,
    width: usize,
    picked: bool,
    open: bool,
) -> Line<'static> {
    let word = |field: &str| row[field].as_str().unwrap_or("-").to_owned();
    let at = agent_client::clock::local(row["at_ms"].as_i64().unwrap_or(0) / 1000);
    // How the call ended in this book's words, never the daemon's: a
    // failure is `✗` and words.
    let (outcome, color) = match word("outcome").as_str() {
        "completed" => ("worked".to_owned(), Color::Reset),
        what @ ("failed" | "denied" | "interrupted") => (format!("✗ {what}"), Color::Red),
        "unknown" => ("unknown".to_owned(), Color::Yellow),
        what => (what.to_owned(), Color::Reset),
    };
    let tool = match row["step"].as_str() {
        Some(_) => format!("  {}", word("tool")),
        None => word("tool"),
    };
    let mut name = name.to_owned();
    while name.width() > name_width {
        name.pop();
    }
    let lead = format!(
        " {:02}:{:02}:{:02} {name:<name_width$} ",
        at.tm_hour, at.tm_min, at.tm_sec,
    );
    let mut facts = format!(
        " {}/{} {} ",
        word("kind"),
        word("place"),
        match word("approved").as_str() {
            "nobody" => "·".to_owned(),
            who => who.to_owned(),
        }
    );
    let mut refused = refused_words(row, true);
    // The row's cells but the arguments'; with them, one more between,
    // and one to spare at the edge.
    let fixed = |facts: &str, refused: &Option<String>| {
        lead.width()
            + tool.width()
            + facts.width()
            + outcome.width()
            + refused.as_deref().map_or(0, UnicodeWidthStr::width)
    };
    if refused.is_some() && fixed(&facts, &refused) + 2 > width {
        refused = refused_words(row, false);
    }
    if refused.is_some() && fixed(&facts, &refused) + 2 > width {
        facts = " ".to_owned();
    }
    let used = fixed(&facts, &refused) + 1;
    let mut preview: String = word("preview")
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let room = width.saturating_sub(used + 1);
    while preview.width() > room {
        preview.pop();
    }
    // The pick's column is its own span, so the pick reverses from the
    // row's first word; the mark in it is drawn after.
    let mut spans = vec![
        Span::raw(" "),
        Span::raw(lead[1..].to_owned()),
        Span::raw(tool),
        Span::raw(facts).dim(),
        Span::raw(outcome).fg(color),
    ];
    if let Some(refused) = refused {
        spans.push(Span::raw(refused).fg(Color::Red));
    }
    spans.push(Span::raw(format!(" {preview}")).dim());
    let mut line = Line::from(spans);
    if picked {
        crate::list::pick(&mut line);
    }
    if has_hosts(row) {
        line.spans[0] = Span::raw(if open { "▾" } else { "▸" }).dim();
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope() -> Scope {
        Scope {
            project: "shop".into(),
            lead: "shop.lead".into(),
            glob: "shop.*".into(),
        }
    }

    fn press(view: &mut View, c: char) -> Key {
        view.key(KeyEvent::from(KeyCode::Char(c)))
    }

    #[test]
    fn the_filters_step_through_the_trails_words_and_back_to_every_row() {
        let mut view = View::new(scope());
        assert_eq!(view.query(), json!({"limit": ROWS, "bot": "shop.*"}));
        press(&mut view, 't');
        press(&mut view, 'w');
        press(&mut view, 'w');
        press(&mut view, 'b');
        assert_eq!(
            view.query(),
            json!({"limit": ROWS, "bot": "shop.*", "kind": "shell", "place": "outside",
                "approved": "nobody"})
        );
        for _ in 0..KINDS.len() {
            press(&mut view, 't');
        }
        press(&mut view, 'a');
        assert_eq!(
            view.query(),
            json!({"limit": ROWS, "place": "outside", "approved": "nobody"})
        );
        assert!(view.due(), "a filter changed reads again");
    }

    #[test]
    fn w_steps_where_it_ran_b_who_allowed_it_and_p_moves_no_filter() {
        // `p` is pin wherever it means anything (the Rulebook's Keys and
        // mouse, Letters): here it is a key the view does not list.
        let mut view = View::new(scope());
        let bare = view.query();
        let read = view.asked;
        assert_eq!(press(&mut view, 'p'), Key::Stay);
        assert_eq!(view.query(), bare, "p moves no filter");
        assert_eq!(view.asked, read, "p asks for no read");
        // `w`: where it ran, through the trail's words and back to all.
        let mut places = Vec::new();
        for _ in 0..=PLACES.len() {
            press(&mut view, 'w');
            places.push(view.query().get("place").cloned());
        }
        assert_eq!(
            places,
            [
                Some(json!("sandbox")),
                Some(json!("outside")),
                Some(json!("external")),
                None
            ]
        );
        // `b`: who allowed it, the same way.
        let mut approvers = Vec::new();
        for _ in 0..=APPROVERS.len() {
            press(&mut view, 'b');
            approvers.push(view.query().get("approved").cloned());
        }
        assert_eq!(
            approvers,
            [
                Some(json!("nobody")),
                Some(json!("person")),
                Some(json!("reviewer")),
                Some(json!("rule")),
                None
            ]
        );
        assert_eq!(view.query(), bare);
    }

    #[test]
    fn the_keys_name_the_filters_t_kind_w_where_b_by() {
        let keys = View::new(scope()).keys();
        assert!(
            keys.contains("t kind · w where · b by"),
            "the filters' letters in their order: {keys}"
        );
        assert!(!keys.contains(" p "), "p is not the view's: {keys}");
    }

    #[test]
    fn a_call_cut_off_reads_interrupted_in_red_as_a_failure_does() {
        let row = |outcome: &str| {
            json!({"id": 1, "at_ms": 0, "bot": "shop.fix", "turn": 1, "call_id": "c", "step": null,
                "tool": "shell", "kind": "shell", "place": "sandbox", "approved": "nobody",
                "access": "unknown", "ms": 4, "outcome": outcome, "preview": "{\"command\":\"ls\"}"})
        };
        let said = |outcome: &str| {
            // The fifth span is how the call ended.
            let drawn = line(&row(outcome), "fix", 4, 80, false, false);
            (drawn.spans[4].content.to_string(), drawn.spans[4].style.fg)
        };
        assert_eq!(
            said("interrupted"),
            ("✗ interrupted".to_owned(), Some(Color::Red))
        );
        assert_eq!(said("failed"), ("✗ failed".to_owned(), Some(Color::Red)));
        assert_eq!(said("unknown"), ("unknown".to_owned(), Some(Color::Yellow)));
    }

    #[test]
    fn a_picked_row_opens_its_agent() {
        let mut view = View::new(scope());
        let row = |id: i64, bot: &str| {
            json!({"id": id, "at_ms": 0, "bot": bot, "turn": 1, "call_id": "c", "step": null,
                "tool": "shell", "kind": "shell", "place": "sandbox", "approved": "nobody",
                "access": "unknown", "ms": 4, "outcome": "completed", "preview": "{\"command\":\"ls\"}"})
        };
        view.loaded(Ok(
            json!({"rows": [row(2, "shop.fix"), row(1, "shop.lead")]}),
        ));
        assert_eq!(view.key(KeyEvent::from(KeyCode::Down)), Key::Stay);
        assert_eq!(view.key(KeyEvent::from(KeyCode::Down)), Key::Stay);
        assert_eq!(view.key(KeyEvent::from(KeyCode::Down)), Key::Stay);
        assert_eq!(
            view.key(KeyEvent::from(KeyCode::Enter)),
            Key::Open("shop.lead".into())
        );
        let card = view.card(80);
        let text: Vec<String> = card
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(text[2].contains(" fix "), "{text:?}");
        // Each row's agent opens it from its name.
        let named: Vec<(String, String)> = (view.agents().into_iter())
            .map(|(row, from, to, bot)| {
                let name: String = (text[row].chars())
                    .skip(usize::from(from))
                    .take(usize::from(to - from))
                    .collect();
                (name, bot)
            })
            .collect();
        assert_eq!(
            named,
            [
                ("fix".to_owned(), "shop.fix".to_owned()),
                ("lead".to_owned(), "shop.lead".to_owned())
            ]
        );
        // The pick is reversed from the row's first word, never a `›`.
        assert!(
            text[3].contains("lead") && !text[3].contains('›'),
            "{text:?}"
        );
        let reversed = |line: &Line| {
            (line.spans.iter())
                .filter(|s| {
                    s.style
                        .add_modifier
                        .contains(ratatui::style::Modifier::REVERSED)
                })
                .map(|s| s.content.as_ref())
                .collect::<String>()
        };
        assert!(reversed(&card[3]).starts_with(char::is_numeric), "{text:?}");
        assert_eq!(reversed(&card[2]), "");
        assert!(text.iter().all(|line| line.width() <= 80), "{text:?}");
    }

    fn host(name: &str, port: u16, protocol: &str, reason: &str, count: u64) -> Value {
        json!({"host": name, "port": port, "protocol": protocol,
            "decision": if reason == "allow" { "allow" } else { "deny" }, "reason": reason,
            "first_ms": 0, "last_ms": 0, "count": count})
    }

    fn reached(name: &str, count: u64) -> Value {
        host(name, 443, "https_connect", "allow", count)
    }

    /// A call of `bot`'s that ended `outcome`, with these hosts.
    fn call(id: i64, bot: &str, outcome: &str, hosts: Vec<Value>) -> Value {
        let mut row = json!({"id": id, "at_ms": 0, "bot": bot, "turn": 1, "call_id": format!("c{id}"),
            "step": null, "tool": "shell", "kind": "shell", "place": "sandbox", "approved": "nobody",
            "access": "unknown", "ms": 4, "outcome": outcome,
            "preview": "git clone https://example.com/tally"});
        if !hosts.is_empty() {
            row["hosts"] = Value::Array(hosts);
        }
        row
    }

    fn refusing(id: i64) -> Value {
        call(
            id,
            "shop.fix",
            "completed",
            vec![
                host("telemetry.example", 443, "https_connect", "not_allowed", 1),
                reached("github.com", 12),
                reached("codeload.github.com", 3),
            ],
        )
    }

    fn loaded(rows: Vec<Value>) -> View {
        let mut view = View::new(scope());
        view.loaded(Ok(json!({ "rows": rows })));
        view
    }

    fn text(lines: &[Line]) -> Vec<String> {
        (lines.iter())
            .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    fn key(view: &mut View, code: KeyCode) -> Key {
        view.key(KeyEvent::from(code))
    }

    /// The span of `line` whose words start with `start`.
    fn span<'a>(line: &'a Line<'static>, start: &str) -> &'a Span<'static> {
        (line.spans.iter())
            .find(|span| span.content.trim_start().starts_with(start))
            .unwrap_or_else(|| panic!("no {start:?} in {line:?}"))
    }

    fn dim(span: &Span) -> bool {
        span.style
            .add_modifier
            .contains(ratatui::style::Modifier::DIM)
    }

    #[test]
    fn a_call_with_hosts_opens_from_a_muted_mark_where_other_rows_have_a_space() {
        // 1. `▸` muted in the row's first cell, `▾` once open; a space on
        // a row with no hosts.
        let mut view = loaded(vec![refusing(2), call(1, "shop.lead", "completed", vec![])]);
        let card = view.card(100);
        assert_eq!(card[2].spans[0].content, "▸");
        assert!(dim(&card[2].spans[0]));
        assert_eq!(card[3].spans[0].content, " ");
        assert!(view.fold(true));
        assert_eq!(view.card(100)[2].spans[0].content, "▾");
        // A row the page left every host of still opens.
        let mut left_out = call(3, "shop.fix", "completed", vec![]);
        left_out["hosts_more"] = json!(4);
        assert_eq!(loaded(vec![left_out]).card(100)[2].spans[0].content, "▸");
        // Picked, the mark stays muted and is not reversed.
        let mut view = loaded(vec![refusing(2)]);
        view.pick = Some(0);
        let mark = &view.card(100)[2].spans[0];
        assert!(
            dim(mark)
                && !mark
                    .style
                    .add_modifier
                    .contains(ratatui::style::Modifier::REVERSED)
        );
    }

    #[test]
    fn a_refused_host_is_said_after_how_the_call_ended_and_before_the_preview() {
        // 2 and 5: worked, and refused, in `failed`, without the port.
        let drawn = line(&refusing(1), "fix", 4, 100, false, false);
        let said = drawn.to_string();
        assert!(
            said.contains(" worked ✗ refused telemetry.example git clone"),
            "{said}"
        );
        assert_eq!(span(&drawn, "✗ refused").style.fg, Some(Color::Red));
        assert!(!said.contains(":443"), "{said}");
        // More than one refused: the first and how many more.
        let row = call(
            1,
            "shop.fix",
            "completed",
            vec![
                reached("github.com", 1),
                host("ads.example", 443, "https_connect", "denied", 1),
                host("10.0.0.1", 80, "http", "not_allowed_local", 1),
                host("t.example", 443, "https_connect", "not_allowed", 1),
            ],
        );
        let said = line(&row, "fix", 4, 100, false, false).to_string();
        assert!(
            said.contains("worked ✗ refused ads.example +2 git"),
            "{said}"
        );
        // A failed call says both failures.
        let row = call(
            1,
            "shop.fix",
            "failed",
            vec![host("127.0.0.1", 9, "http", "not_allowed_local", 1)],
        );
        let said = line(&row, "fix", 4, 100, false, false).to_string();
        assert!(said.contains("✗ failed ✗ refused 127.0.0.1 git"), "{said}");
    }

    #[test]
    fn a_call_whose_hosts_were_all_let_through_says_nothing_more() {
        // 3: only the mark tells it from a call with no hosts.
        let with = call(1, "shop.fix", "completed", vec![reached("github.com", 2)]);
        let without = call(1, "shop.fix", "completed", vec![]);
        let with = line(&with, "fix", 4, 100, false, false).to_string();
        let without = line(&without, "fix", 4, 100, false, false).to_string();
        assert_eq!(
            with.trim_start_matches('▸'),
            without.trim_start_matches(' ')
        );
        assert!(
            !with.contains("refused") && !with.contains("github"),
            "{with}"
        );
    }

    #[test]
    fn short_of_room_the_preview_goes_then_the_name_for_a_count_then_where_and_who() {
        // 4: narrowing from wide, each step in turn; the refused words never go.
        let row = refusing(1);
        let at = |width| line(&row, "fix", 4, width, false, false).to_string();
        assert!(at(100).contains("worked ✗ refused telemetry.example git clone"));
        let cut = at(80);
        assert!(
            cut.contains("✗ refused telemetry.example g") && !cut.contains("clone"),
            "{cut}"
        );
        let gone = at(73);
        assert!(
            gone.contains("✗ refused telemetry.example") && !gone.contains("git"),
            "{gone}"
        );
        let counted = at(68);
        assert!(
            counted.contains("shell/sandbox · worked ✗ refused 1"),
            "{counted}"
        );
        let bare = at(50);
        assert!(bare.contains("shell worked ✗ refused 1"), "{bare}");
        assert!(!bare.contains("sandbox"), "{bare}");
        for width in [100, 80, 73, 68, 50] {
            assert!(at(width).width() < width, "{width}: {}", at(width));
        }
    }

    #[test]
    fn the_refused_words_survive_at_60_columns_with_a_whole_name_of_20_cells() {
        let name = "tally.checkout-fixer";
        assert_eq!(name.width(), 20);
        let mut row = refusing(1);
        row["bot"] = json!(name);
        let mut view = loaded(vec![row]);
        view.all = true;
        let card = view.card(60);
        let said = text(&card)[2].clone();
        assert!(
            said.contains(&format!("{name} shell worked ✗ refused 1")),
            "{said}"
        );
        assert!(said.width() <= 60, "{said}");
        // Picked too: the pick reverses the row, words and all.
        view.pick = Some(0);
        assert!(text(&view.card(60))[2].contains("✗ refused 1"));
    }

    #[test]
    fn right_opens_the_picked_call_left_closes_it_and_enter_still_opens_its_agent() {
        // 6.
        let mut view = loaded(vec![refusing(2), call(1, "shop.lead", "completed", vec![])]);
        let asked = view.asked;
        assert_eq!(key(&mut view, KeyCode::Right), Key::Stay);
        assert!(
            text(&view.card(100))
                .iter()
                .any(|row| row.contains("github.com:443"))
        );
        assert!(!view.fold(true), "open already");
        assert!(view.fold(false), "← closes it");
        assert!(
            !view.fold(false),
            "with nothing to close ← goes back as before"
        );
        // `l` and `h` are the arrows.
        key(&mut view, KeyCode::Char('l'));
        assert!(view.is_open(0));
        key(&mut view, KeyCode::Char('h'));
        assert!(!view.is_open(0));
        assert_eq!(key(&mut view, KeyCode::Enter), Key::Open("shop.fix".into()));
        // A row with no hosts: → does nothing and ← is the pane's.
        key(&mut view, KeyCode::Down);
        assert_eq!(key(&mut view, KeyCode::Right), Key::Stay);
        assert!(!view.fold(false));
        assert_eq!(text(&view.card(100)).len(), 4);
        // A click on the mark picks its call and opens it, then closes it.
        view.toggle(2);
        assert_eq!((view.pick, view.is_open(0)), (Some(0), true));
        view.toggle(2);
        assert!(!view.is_open(0));
        // None of it reads the trail.
        assert_eq!(view.asked, asked);
        assert!(!view.due());
    }

    #[test]
    fn an_opened_calls_hosts_start_at_the_agents_column_and_are_not_picked() {
        // 7.
        let mut view = loaded(vec![refusing(2), call(1, "shop.lead", "completed", vec![])]);
        view.fold(true);
        let card = view.card(100);
        let rows = text(&card);
        let name_at = usize::from(NAME_AT);
        let from = |row: &str, at: usize| row.chars().skip(at).collect::<String>();
        assert!(from(&rows[2], name_at).starts_with("fix "), "{rows:?}");
        // The cross at the agent's column, and every name two cells past it.
        assert!(
            from(&rows[3], name_at).starts_with("✗ telemetry"),
            "{rows:?}"
        );
        for host in &rows[3..6] {
            assert_eq!(host.chars().take(name_at).collect::<String>().trim(), "");
            let name = from(host, name_at + 2);
            assert!(name.starts_with(char::is_alphanumeric), "{rows:?}");
        }
        assert_eq!(view.starts(), [2, 6]);
        // ↓ goes from the call to the next call, past its hosts.
        key(&mut view, KeyCode::Down);
        assert_eq!(view.pick, Some(1));
        assert_eq!(view.picked_row(), Some(6));
        key(&mut view, KeyCode::Up);
        assert_eq!(view.pick, Some(0));
        // The agents' links and the marks' buttons are on the calls' rows.
        assert_eq!(
            view.agents().iter().map(|a| a.0).collect::<Vec<_>>(),
            [2, 6]
        );
        assert_eq!(view.folds(), [(2, 2)]);
    }

    #[test]
    fn refused_hosts_come_first_in_failed_with_why_in_this_books_words() {
        // 8.
        let row = call(
            1,
            "shop.fix",
            "completed",
            vec![
                reached("github.com", 1),
                host("ads.example", 443, "https_connect", "denied", 1),
                host("t.example", 443, "https_connect", "not_allowed", 1),
                host("10.0.0.1", 8080, "https_connect", "not_allowed_local", 1),
            ],
        );
        let lines = host_lines(&row, 100);
        let rows = text(&lines);
        assert!(
            rows[0].contains("✗ ads.example:443  a deny rule names it"),
            "{rows:?}"
        );
        assert!(
            rows[1].contains("✗ t.example:443  no rule allows it"),
            "{rows:?}"
        );
        assert!(
            rows[2].contains("✗ 10.0.0.1:8080  local address, not named"),
            "{rows:?}"
        );
        assert!(rows[3].contains("github.com:443"), "{rows:?}");
        let refused = span(&lines[0], "✗");
        assert_eq!(refused.style.fg, Some(Color::Red));
        assert!(dim(span(&lines[0], "a deny rule")));
    }

    #[test]
    fn the_hosts_reached_follow_in_the_order_first_asked_for_two_cells_in() {
        // 9: the daemon's order, which is first asked for; names line up
        // with the refused ones', past the cross and its space.
        let row = call(
            1,
            "shop.fix",
            "completed",
            vec![
                reached("zeta.example", 1),
                host("telemetry.example", 443, "https_connect", "not_allowed", 1),
                reached("alpha.example", 1),
            ],
        );
        let lines = host_lines(&row, 100);
        let rows = text(&lines);
        let name_at = usize::from(NAME_AT);
        assert_eq!(&rows[0][name_at..], &rows[0][name_at..]);
        assert!(rows[0][name_at..].starts_with("✗ telemetry"), "{rows:?}");
        assert!(
            rows[1][name_at..].starts_with("  zeta.example:443"),
            "{rows:?}"
        );
        assert!(
            rows[2][name_at..].starts_with("  alpha.example:443"),
            "{rows:?}"
        );
        let name = span(&lines[1], "zeta");
        assert!(name.style.fg.is_none() && !dim(name));
    }

    #[test]
    fn how_often_is_at_the_right_edge_muted() {
        // 10.
        let row = call(
            1,
            "shop.fix",
            "completed",
            vec![
                reached("a.example", 1),
                reached("b.example", 2),
                reached("c.example", 12),
            ],
        );
        let lines = host_lines(&row, 80);
        let rows = text(&lines);
        for (row, often) in rows.iter().zip(["once", "twice", "12 times"]) {
            assert!(row.ends_with(&format!("  {often}")), "{rows:?}");
            assert_eq!(row.width(), 79, "{rows:?}");
        }
        assert!(dim(lines[2].spans.last().unwrap()));
    }

    #[test]
    fn the_protocol_is_said_only_when_it_is_not_an_https_tunnel() {
        // 11.
        let row = call(
            1,
            "shop.fix",
            "completed",
            vec![
                reached("github.com", 1),
                host("nodejs.org", 80, "http", "allow", 1),
                host("github.com", 22, "socks5_tcp", "allow", 1),
            ],
        );
        let rows = text(&host_lines(&row, 100));
        assert!(
            rows[0].contains("github.com:443 ") && !rows[0].contains("https"),
            "{rows:?}"
        );
        assert!(rows[1].contains("nodejs.org:80 http "), "{rows:?}");
        assert!(rows[2].contains("github.com:22 socks5 "), "{rows:?}");
    }

    #[test]
    fn every_refused_host_is_listed_and_five_reached_then_how_many_more() {
        // 12: what the page left out is in the count.
        let mut hosts: Vec<Value> = (0..9)
            .map(|at| reached(&format!("r{at}.example"), 1))
            .collect();
        hosts.extend(
            (0..7).map(|at| host(&format!("x{at}.example"), 443, "https_connect", "denied", 1)),
        );
        let mut row = call(1, "shop.fix", "completed", hosts);
        row["hosts_more"] = json!(27);
        let lines = host_lines(&row, 100);
        let rows = text(&lines);
        assert_eq!(rows.len(), 7 + 5 + 1, "{rows:?}");
        assert_eq!(rows.iter().filter(|row| row.contains('✗')).count(), 7);
        assert!(rows[11].contains("r4.example") && !rows.iter().any(|row| row.contains("r5.")));
        assert_eq!(rows[12].trim(), "+31 more reached");
        assert!(dim(lines[12].spans.last().unwrap()));
        assert_eq!(under(&row), 13);
        // Five or fewer reached and none left out: no more row.
        assert_eq!(host_lines(&refusing(1), 100).len(), 3);
    }

    #[test]
    fn short_of_room_a_refused_host_keeps_its_why_and_drops_how_often() {
        // 13.
        let row = refusing(1);
        let rows = text(&host_lines(&row, 50));
        assert!(rows[0].ends_with("no rule allows it"), "{rows:?}");
        assert!(rows[1].ends_with("12 times"), "{rows:?}");
        let rows = text(&host_lines(&row, 44));
        assert!(rows[0].ends_with("no rule allows it"), "{rows:?}");
    }

    #[test]
    fn a_call_opened_before_a_reread_is_open_after_it() {
        // 14: by its id, not its place, and the pick stays on it.
        let mut view = loaded(vec![refusing(2), call(1, "shop.lead", "completed", vec![])]);
        view.fold(true);
        view.loaded(Ok(json!({"rows": [
            call(4, "shop.lead", "completed", vec![]),
            call(3, "shop.lead", "completed", vec![reached("crates.io", 1)]),
            refusing(2),
            call(1, "shop.lead", "completed", vec![]),
        ]})));
        assert_eq!(view.pick, Some(2), "the pick is on its call");
        assert!(view.is_open(2) && !view.is_open(1) && !view.is_open(0));
        assert_eq!(view.starts(), [2, 3, 4, 8]);
        assert_eq!(view.picked_row(), Some(4));
        assert_eq!(key(&mut view, KeyCode::Enter), Key::Open("shop.fix".into()));
    }

    #[test]
    fn find_for_a_host_name_opens_the_calls_that_hold_it_and_esc_closes_them_again() {
        // 15.
        let mut view = loaded(vec![
            call(4, "shop.lead", "completed", vec![]),
            call(3, "shop.lead", "completed", vec![reached("crates.io", 1)]),
            refusing(2),
            call(1, "shop.fix", "completed", vec![reached("github.com", 2)]),
        ]);
        key(&mut view, KeyCode::Down);
        view.fold(true);
        let before = text(&view.card(100));
        view.key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
        for c in "github".chars() {
            press(&mut view, c);
        }
        // Two calls reached it, and stand open; the count is of calls.
        let rows = text(&view.card(100));
        assert_eq!(view.shown_rows(), [2, 3]);
        assert!(view.is_open(2) && view.is_open(3));
        assert_eq!(
            rows.iter()
                .filter(|row| row.trim() == "github.com:443  twice")
                .count(),
            0
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains(" github.com:443"))
                .count(),
            2
        );
        let field = format!("{:?}", view.field().unwrap());
        assert!(field.contains('2') && field.contains('4'), "{field}");
        // `refused` keeps every call with a refused host.
        for _ in 0.."github".len() {
            key(&mut view, KeyCode::Backspace);
        }
        for c in "refused".chars() {
            press(&mut view, c);
        }
        assert_eq!(view.shown_rows(), [2]);
        // `esc` puts back the rows, the pick and what was open.
        key(&mut view, KeyCode::Esc);
        assert!(!view.finding());
        assert_eq!(view.pick, Some(1));
        assert!(view.is_open(1) && !view.is_open(2) && !view.is_open(3));
        assert_eq!(text(&view.card(100)), before);
    }
}
