//! `/problems`: what agents reported as broken in their task or setup
//! ([`crate::problems`]), in the pane, laid out as `/memory` is: sections
//! with a count, one bold row per report with what it is muted under it,
//! and `enter` opening a report as the pane's next page, whose turn opens
//! in its agent. Every project's at first, as `/commons` opens, `a` this
//! project's alone. Two sections, worked out as it opens: New (never seen,
//! or come again since) and Earlier, which starts folded; newest first in
//! each. A report is seen once the pick stands on it, it is opened or it
//! is copied, kept beside the store so every window agrees, and no row
//! moves while the page is open. The file is read off the screen thread
//! as the page opens, and again only when a report comes
//! ([`View::again`]), never on a timer.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::hint::{Enter, Esc, Keys};
use crate::problems::{Report, Seen};
use crate::reading::{self, Before};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    style::{Color, Modifier, Stylize},
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

/// Where a row's second line starts, under its words, as `/memory`'s.
const DESCRIBED: &str = "   ";

/// What a key did to the view.
#[derive(Debug, PartialEq)]
pub enum Key {
    Stay,
    Close,
    /// Open this turn (`BOT/N`) in its agent.
    Open(String),
    /// Copy this text: the reports picked, one line of Markdown each.
    Copy(String),
    /// Scroll a report's page one row: up (true) or down.
    Scroll(bool),
}

/// A section of the page.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Section {
    New,
    Earlier,
}

/// What the pick stands on: a section's heading, or a report by its place
/// in the reports read.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Pick {
    Heading(Section),
    Row(usize),
}

/// A read done off the screen thread.
type Read = Result<(Vec<Report>, Seen), String>;

/// `/problems`, open.
pub struct View {
    store: PathBuf,
    /// The window's project, whose agents `a` narrows the list to: those
    /// its glob takes, as `/background` and `/usage` count them.
    scope: crate::background::Scope,
    /// Every project's reports, not only this one's: on at first.
    every: bool,
    /// When the first read was asked: the sign's clock counts from it.
    asked: Instant,
    /// None until the first read lands; a failed first read's why.
    read: Option<Result<(), String>>,
    reports: Vec<Report>,
    /// The reports of each section, by their place in `reports`, in the
    /// order shown.
    new: Vec<usize>,
    earlier: Vec<usize>,
    /// What was seen, as read and since.
    seen: Seen,
    /// Whether each section is open: New, then Earlier.
    open: [bool; 2],
    pick: Option<Pick>,
    /// The report open as a page over the list, by its place in `reports`.
    page: Option<usize>,
    /// `ctrl+f`: what is typed narrows the rows by sentence and agent; the
    /// pick and the folds as they were, which `esc` puts back.
    finding: Option<crate::find::Find<(Option<Pick>, [bool; 2])>>,
    /// The foot: what `y` copied.
    notice: Option<String>,
    done: Arc<Mutex<Vec<Read>>>,
    /// A read is under way; another was asked meanwhile. One at a time, so
    /// an older read never lands over a newer one.
    reading: bool,
    wanted: bool,
    wake: Arc<dyn Fn() + Send + Sync>,
    /// Bumped whenever the view's state changes, so [`View::fresh`] skips
    /// rebuilding the card on frames where nothing moved.
    changed: u64,
    /// `(width, changed, tick, reading_phase)` last drawn.
    drawn: Option<(usize, u64, i64, Option<u64>)>,
}

impl View {
    /// Open on the reports beside `store`, read at once off the screen
    /// thread, in the window of `scope`; `wake` is called when a read is
    /// done.
    pub fn open(
        store: PathBuf,
        scope: crate::background::Scope,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let mut view = Self::empty(store, scope, wake);
        view.again();
        view
    }

    fn empty(
        store: PathBuf,
        scope: crate::background::Scope,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            store,
            scope,
            every: true,
            asked: Instant::now(),
            read: None,
            reports: Vec::new(),
            new: Vec::new(),
            earlier: Vec::new(),
            seen: Seen::new(),
            open: [true, false],
            pick: None,
            page: None,
            finding: None,
            notice: None,
            done: Arc::new(Mutex::new(Vec::new())),
            reading: false,
            wanted: false,
            wake,
            changed: 0,
            drawn: None,
        }
    }

    /// Whether the card at `width` and `now_ms` differs from the one last drawn.
    pub fn fresh(&mut self, width: usize, now_ms: i64) -> bool {
        let waiting = self.read.is_none().then(|| reading::phase(self.asked));
        let sub_minute = self.reports.iter().any(|report| {
            now_ms - report.last_ms < 60_000
                || (report.count > 1 && now_ms - report.first_ms < 60_000)
        });
        let tick = match sub_minute {
            true => now_ms / 1_000,
            false => now_ms / 60_000,
        };
        let now = (width, self.changed, tick, waiting);
        let fresh = self.drawn != Some(now);
        self.drawn = Some(now);
        fresh
    }

    /// Read the reports again, as one came: off the screen thread.
    pub fn again(&mut self) {
        if self.reading {
            self.wanted = true;
            return;
        }
        self.reading = true;
        let (store, done, wake) = (self.store.clone(), self.done.clone(), self.wake.clone());
        std::thread::spawn(move || {
            let read = crate::problems::read(&store);
            lock(&done).push(read);
            wake();
        });
    }

    /// What reads finished since: in the view now. Whether anything did.
    pub fn drain(&mut self) -> bool {
        let done: Vec<Read> = std::mem::take(&mut *lock(&self.done));
        let any = !done.is_empty();
        for read in done {
            self.reading = false;
            self.landed(read);
        }
        if any && std::mem::take(&mut self.wanted) {
            self.again();
        }
        any
    }

    /// A read landed. The first lays the sections out and picks the first
    /// report; a later one changes each report in its place, and puts one
    /// not read before at the top of New, so no row moves.
    fn landed(&mut self, read: Read) {
        self.changed = self.changed.wrapping_add(1);
        let (reports, seen) = match read {
            Ok(read) => read,
            Err(why) => {
                if self.read.is_none() {
                    self.read = Some(Err(why));
                }
                return;
            }
        };
        // The sections are laid out by the first read that worked.
        let first = !matches!(self.read, Some(Ok(())));
        self.read = Some(Ok(()));
        for (key, at) in seen {
            let was = self.seen.entry(key).or_insert(at);
            *was = (*was).max(at);
        }
        if first {
            self.reports = reports;
            let mut order: Vec<usize> = (0..self.reports.len()).collect();
            order.sort_by_key(|at| std::cmp::Reverse(self.reports[*at].last_ms));
            (self.new, self.earlier) = (order.into_iter())
                .partition(|at| crate::problems::is_new(&self.reports[*at], &self.seen));
            self.first();
            return;
        }
        let mut came = Vec::new();
        // Keep each report in its original slot, which the pick and page
        // refer to. Borrow the keys for this read before replacing the rows.
        let mut slots = HashMap::with_capacity(reports.len());
        for (at, report) in self.reports.iter().enumerate() {
            slots.entry((&report.agent, &report.problem)).or_insert(at);
        }
        let mut updates = Vec::with_capacity(reports.len());
        for report in &reports {
            let at = slots
                .entry((&report.agent, &report.problem))
                .or_insert_with(|| {
                    let at = self.reports.len() + came.len();
                    came.push(at);
                    at
                });
            updates.push(*at);
        }
        for (at, report) in updates.into_iter().zip(reports) {
            if at == self.reports.len() {
                self.reports.push(report);
            } else {
                self.reports[at] = report;
            }
        }
        came.sort_by_key(|at| std::cmp::Reverse(self.reports[*at].last_ms));
        came.extend(std::mem::take(&mut self.new));
        self.new = came;
        if self.pick.is_none() {
            self.first();
        }
    }

    /// The pick on the first report shown, else on the first heading.
    fn first(&mut self) {
        let items = self.items();
        let first = (items.iter())
            .find(|item| matches!(item, Pick::Row(_)))
            .or(items.first())
            .copied();
        self.go(first);
    }

    /// Whether a find has words typed: every section stands open, and only
    /// the rows that say them show.
    fn narrowed(&self) -> bool {
        self.finding.as_ref().is_some_and(crate::find::Find::typed)
    }

    /// Whether the report at `at` is of the projects shown: every one, or
    /// this one's alone after `a`.
    fn ours(&self, at: usize) -> bool {
        self.every || crate::lookout::subs::matches(&self.scope.glob, &self.reports[at].agent)
    }

    /// Whether the report at `at` shows: [`Self::ours`], and saying what a
    /// find has typed.
    fn says(&self, at: usize) -> bool {
        if !self.ours(at) {
            return false;
        }
        let report = &self.reports[at];
        let Some(find) = self.finding.as_ref() else {
            return true;
        };
        find.says(&report.problem) || find.says(&report.agent)
    }

    /// A section's reports that show.
    fn shown(&self, section: Section) -> Vec<usize> {
        let rows = match section {
            Section::New => &self.new,
            Section::Earlier => &self.earlier,
        };
        rows.iter().copied().filter(|at| self.says(*at)).collect()
    }

    /// Whether a section's rows are laid out.
    fn is_open(&self, section: Section) -> bool {
        self.open[section as usize] || self.narrowed()
    }

    /// What the pick can stand on, in order: each section drawn, its
    /// heading, then its rows where it is open.
    fn items(&self) -> Vec<Pick> {
        let mut items = Vec::new();
        for section in [Section::New, Section::Earlier] {
            let shown = self.shown(section);
            if shown.is_empty() {
                continue;
            }
            items.push(Pick::Heading(section));
            if self.is_open(section) {
                items.extend(shown.into_iter().map(Pick::Row));
            }
        }
        items
    }

    /// The pick on `pick`: a report it stands on is seen.
    fn go(&mut self, pick: Option<Pick>) {
        self.pick = pick;
        if let Some(Pick::Row(at)) = pick {
            self.see(&[at]);
        }
    }

    /// The reports at `rows` seen: kept beside the store, off the screen
    /// thread, where they were new.
    fn see(&mut self, rows: &[usize]) {
        let fresh: Vec<(String, String, i64)> = (rows.iter())
            .map(|at| &self.reports[*at])
            .filter(|report| crate::problems::is_new(report, &self.seen))
            .map(|report| (report.agent.clone(), report.problem.clone(), report.last_ms))
            .collect();
        if fresh.is_empty() {
            return;
        }
        for (agent, problem, at) in &fresh {
            self.seen.insert((agent.clone(), problem.clone()), *at);
        }
        let store = self.store.clone();
        std::thread::spawn(move || {
            let _ = crate::problems::see(&store, &fresh);
        });
    }

    /// Whether a find is under way over the list.
    pub fn finding(&self) -> bool {
        self.finding.is_some() && self.page.is_none()
    }

    /// The find field over the list, while finding: how many reports say
    /// what is typed, of how many shown. None on a report's page.
    pub fn field(&self) -> Option<crate::find::Field> {
        let find = self.finding.as_ref().filter(|_| self.page.is_none())?;
        let left = self.shown(Section::New).len() + self.shown(Section::Earlier).len();
        let of = (0..self.reports.len()).filter(|at| self.ours(*at)).count();
        Some(crate::find::Field::rows(&find.query, left, of))
    }

    /// Words pasted while finding, as if typed: whether a find took them.
    pub fn paste(&mut self, text: &str) -> bool {
        let Some(find) = self.finding.as_mut().filter(|_| self.page.is_none()) else {
            return false;
        };
        find.paste(text);
        self.first();
        self.changed = self.changed.wrapping_add(1);
        true
    }

    /// Whether a report is open as a page.
    pub fn on_page(&self) -> bool {
        self.page.is_some()
    }

    /// Back from a report's page to the list, as `←` there and the title's
    /// `‹` go. Whether there was one to leave.
    pub fn back(&mut self) -> bool {
        let left = self.page.take().is_some();
        if left {
            self.changed = self.changed.wrapping_add(1);
        }
        left
    }

    pub fn key(&mut self, key: KeyEvent) -> Key {
        self.changed = self.changed.wrapping_add(1);
        self.notice = None;
        if self.page.is_none() {
            if let Some(find) = &mut self.finding {
                match find.key(&key) {
                    crate::find::Typed::Dropped => {
                        if let Some(find) = self.finding.take() {
                            (self.pick, self.open) = find.before;
                        }
                        return Key::Stay;
                    }
                    crate::find::Typed::Changed => {
                        self.first();
                        return Key::Stay;
                    }
                    crate::find::Typed::Held => return Key::Stay,
                    crate::find::Typed::Other => {}
                }
            } else if crate::find::opens(&key) && !self.reports.is_empty() {
                self.finding = Some(crate::find::Find::new((self.pick, self.open)));
                return Key::Stay;
            }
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
        if let Some(at) = self.page {
            return match key.code {
                KeyCode::Esc => Key::Close,
                KeyCode::Left => {
                    self.page = None;
                    Key::Stay
                }
                KeyCode::Enter | KeyCode::Right => Key::Open(self.reports[at].turn.clone()),
                KeyCode::Up | KeyCode::Down => Key::Scroll(key.code == KeyCode::Up),
                KeyCode::Char('y') => self.copy(vec![at]),
                _ => Key::Stay,
            };
        }
        let items = self.items();
        let at = self
            .pick
            .and_then(|pick| items.iter().position(|item| *item == pick));
        match key.code {
            KeyCode::Esc => return Key::Close,
            KeyCode::Up | KeyCode::Down => {
                let down = key.code == KeyCode::Down;
                let next = match (at, down) {
                    (Some(at), true) => (at + 1).min(items.len().saturating_sub(1)),
                    (Some(at), false) => at.saturating_sub(1),
                    (None, _) => 0,
                };
                if let Some(next) = items.get(next) {
                    self.go(Some(*next));
                }
            }
            KeyCode::Enter | KeyCode::Right => self.go_in(),
            KeyCode::Left => self.go_out(),
            KeyCode::Char('a') if self.finding.is_none() => {
                self.every = !self.every;
                if !self.pick.is_some_and(|pick| self.items().contains(&pick)) {
                    self.first();
                }
            }
            KeyCode::Char('y') if self.finding.is_none() => {
                let rows = match self.pick {
                    Some(Pick::Row(at)) => vec![at],
                    Some(Pick::Heading(section)) => self.shown(section),
                    None => return Key::Stay,
                };
                return self.copy(rows);
            }
            _ => {}
        }
        Key::Stay
    }

    /// `→` or `enter` on the pick: a report opens as a page; a folded
    /// section opens, and on an open one the pick steps in to its first
    /// report.
    fn go_in(&mut self) {
        match self.pick {
            Some(Pick::Row(at)) => self.page = Some(at),
            Some(Pick::Heading(section)) if !self.is_open(section) => {
                self.open[section as usize] = true;
            }
            Some(Pick::Heading(section)) => {
                let first = self.shown(section).first().map(|at| Pick::Row(*at));
                self.go(first.or(self.pick));
            }
            None => {}
        }
    }

    /// The section the pick is in: its heading's, or its row's.
    fn section_of(&self, pick: Pick) -> Section {
        match pick {
            Pick::Heading(section) => section,
            Pick::Row(at) if self.earlier.contains(&at) => Section::Earlier,
            Pick::Row(_) => Section::New,
        }
    }

    /// Whether `←` has nothing here to close: no page open, and the pick's
    /// section not open to fold.
    pub fn left_ends(&self) -> bool {
        if self.page.is_some() {
            return false;
        }
        match self.pick {
            Some(pick) => {
                let section = self.section_of(pick);
                !self.open[section as usize] || self.narrowed()
            }
            None => true,
        }
    }

    /// `←` on the pick: its section folds, the pick on its heading.
    fn go_out(&mut self) {
        if self.left_ends() {
            return;
        }
        if let Some(pick) = self.pick {
            let section = self.section_of(pick);
            self.open[section as usize] = false;
            self.pick = Some(Pick::Heading(section));
        }
    }

    /// `y`: the reports at `rows`, one line of Markdown each, then seen.
    fn copy(&mut self, rows: Vec<usize>) -> Key {
        let text: Vec<String> = rows.iter().map(|at| markdown(&self.reports[*at])).collect();
        self.see(&rows);
        self.notice = Some(match rows.len() {
            1 => "copied 1 report".to_owned(),
            n => format!("copied {n} reports"),
        });
        Key::Copy(text.join("\n"))
    }

    /// A click on the row at `at` among those a click can pick (each
    /// heading and report shown, in order): a heading opens or folds, a
    /// report opens as a page, as `/memory`'s rows do.
    pub fn click(&mut self, at: usize) {
        self.changed = self.changed.wrapping_add(1);
        self.notice = None;
        let Some(item) = self.items().get(at).copied() else {
            return;
        };
        self.go(Some(item));
        match item {
            Pick::Heading(section) => {
                let open = &mut self.open[section as usize];
                *open = !*open;
            }
            Pick::Row(at) => self.page = Some(at),
        }
    }

    /// The line under the card: what `y` copied.
    pub fn footer(&self) -> Option<Line<'static>> {
        self.notice.clone().map(Line::from)
    }

    /// What the keys do, as the pane's title says it.
    pub fn keys(&self) -> String {
        let whose = match self.every {
            true => "this project",
            false => "every project",
        };
        if self.page.is_some() {
            // The pane's title says `← back` first, beside its `‹`.
            return (Keys::new().enter(Enter::Open))
                .key("y", "copy")
                .esc(Esc::Close)
                .text();
        }
        // Nothing reported at all: nothing to pick, find or copy.
        if self.reports.is_empty() {
            return Keys::new().esc(Esc::Close).text();
        }
        let items = self.items();
        let mut keys = match items.len() {
            0 | 1 => Keys::new(),
            _ => Keys::new().pick(),
        };
        // `enter` on an open heading steps in, as `→` does, and `←` folds:
        // neither needs saying.
        let opens = match self.pick {
            Some(Pick::Row(_)) => true,
            Some(Pick::Heading(section)) => !self.is_open(section),
            None => false,
        };
        if opens {
            keys = keys.enter(Enter::Open);
        }
        // While finding, a letter is typed: the view's letters are not
        // listed, and `esc` drops the find first.
        if self.finding.is_some() {
            return keys.esc(Esc::Cancel).text();
        }
        keys = keys.find().key("a", whose);
        if self.pick.is_some() {
            keys = keys.key("y", "copy");
        }
        keys.esc(Esc::Close).text()
    }

    fn head(&self) -> Line<'static> {
        let whose = match self.every {
            true => "every project".to_owned(),
            false => self.scope.project.clone(),
        };
        let mut head = vec![Span::raw(whose).bold()];
        let mut facts = Vec::new();
        let ours = |rows: &[usize]| rows.iter().filter(|at| self.ours(**at)).count();
        let (new, earlier) = (ours(&self.new), ours(&self.earlier));
        if new > 0 {
            facts.push(format!("{new} new"));
        }
        if earlier > 0 {
            facts.push(format!("{earlier} earlier"));
        }
        if !facts.is_empty() {
            head.push(Span::raw(format!(" · {}", facts.join(" · "))).dim());
        }
        Line::from(head)
    }

    /// The card at `width`: its lines, the row the pick is on, where each
    /// row a click picks starts (in [`View::click`]'s order), each agent
    /// named and each turn shown as a link, with its row and columns.
    pub fn card(&self, width: usize, now_ms: i64) -> Card {
        if let Some(at) = self.page {
            return self.page_card(at, width, now_ms);
        }
        let mut card = Card {
            lines: vec![self.head()],
            ..Card::default()
        };
        let before = match &self.read {
            None => Some(Before::Reading(self.asked)),
            Some(Err(why)) => Some(Before::Failed("problems", why)),
            Some(Ok(())) if self.reports.is_empty() => Some(Before::Empty(
                "No problems reported.",
                &["Agents report here what is broken in their task or setup."],
            )),
            Some(Ok(())) => None,
        };
        if let Some(before) = before {
            card.lines.push(Line::default());
            card.lines.extend(reading::lines(before));
            return card;
        }
        let items = self.items();
        if items.is_empty() {
            card.lines.push(Line::default());
            card.lines
                .push(match self.finding.as_ref().filter(|find| find.typed()) {
                    Some(find) => Line::from(format!("nothing here matches {}", find.query)).dim(),
                    None => Line::from("No problems reported in this project."),
                });
            return card;
        }
        for item in items {
            let picked = self.pick == Some(item);
            match item {
                Pick::Heading(section) => {
                    card.lines.push(Line::default());
                    if picked {
                        card.at = card.lines.len();
                    }
                    let (name, count) = match section {
                        Section::New => ("New", self.shown(Section::New).len()),
                        Section::Earlier => ("Earlier", self.shown(Section::Earlier).len()),
                    };
                    let mut heading = vec![
                        Span::raw(name).bold(),
                        Span::raw(format!(" · {count}")).dim(),
                    ];
                    if !self.is_open(section) {
                        heading.push(Span::raw(" ▸").dim());
                    }
                    let mut heading = Line::from(heading);
                    if picked {
                        crate::list::pick(&mut heading);
                    }
                    card.starts.push(card.lines.len());
                    card.lines.push(heading);
                }
                Pick::Row(at) => {
                    if picked {
                        card.at = card.lines.len();
                    }
                    card.starts.push(card.lines.len());
                    self.row(&mut card, at, width, picked, now_ms);
                }
            }
        }
        card
    }

    /// The report at `at` as its rows at `width`, as `/memory` lists a
    /// fact: its words bold on one row, cut at a word, then muted under
    /// them its agent, how long ago it last came and how often it came.
    fn row(&self, card: &mut Card, at: usize, width: usize, picked: bool, now: i64) {
        let report = &self.reports[at];
        let words = cut_at_word(&one_line(&report.problem), width.saturating_sub(2).max(1));
        let mut first = Line::from(vec![Span::raw(" "), Span::raw(words).bold()]);
        if picked {
            crate::list::pick(&mut first);
        }
        card.lines.push(first);
        let row = card.lines.len();
        let from = DESCRIBED.width() as u16;
        card.agents.push((
            row,
            from,
            from + report.agent.width() as u16,
            report.agent.clone(),
        ));
        let described = Line::from(vec![
            Span::raw(report.agent.clone()),
            Span::raw(format!(" · {}", about(report, now))).dim(),
        ]);
        card.lines.extend(crate::transcript::wrap(
            described,
            width.saturating_sub(1).max(8),
            Span::raw(DESCRIBED),
            Span::raw(DESCRIBED),
        ));
    }

    /// The report at `at` as a page, as `/memory` shows a fact: its words
    /// whole and bold, what it is muted under them, and the turn it last
    /// came from, picked, which `enter` opens.
    fn page_card(&self, at: usize, width: usize, now: i64) -> Card {
        let report = &self.reports[at];
        let mut card = Card::default();
        card.lines.extend(crate::transcript::wrap(
            Line::from(one_line(&report.problem)).bold(),
            width,
            Span::raw(""),
            Span::raw(""),
        ));
        let mut facts = vec![about(report, now), format!("Sonny {}", report.sonny)];
        if let Some(model) = &report.model {
            facts.push(crate::models::named(model));
        }
        card.lines.extend(crate::transcript::wrap(
            Line::from(facts.join(" · ")).dim(),
            width,
            Span::raw(""),
            Span::raw(""),
        ));
        card.at = card.lines.len();
        let from = "from ".width() as u16;
        card.turns.push((
            card.at,
            from,
            from + report.turn.width() as u16,
            report.turn.clone(),
        ));
        card.lines.push(Line::from(vec![
            Span::raw("from ").dim(),
            Span::raw(report.turn.clone())
                .fg(Color::Blue)
                .add_modifier(Modifier::REVERSED),
        ]));
        card
    }
}

/// When a report last came and how often, in a row's muted words.
fn about(report: &Report, now: i64) -> String {
    let ago = crate::board_view::age((now - report.last_ms) / 1000);
    match report.count {
        n if n > 1 => {
            let first = crate::board_view::age((now - report.first_ms) / 1000);
            format!("{ago} ago · {n} times, first {first} ago")
        }
        _ => format!("{ago} ago"),
    }
}

/// `/problems` laid out: its lines, the row the pick is on, where each row
/// a click picks starts, and the agents and turns it links, each its row,
/// its columns and what it opens.
#[derive(Default)]
pub struct Card {
    pub lines: Vec<Line<'static>>,
    pub at: usize,
    pub starts: Vec<usize>,
    pub agents: crate::links::Agents,
    pub turns: Vec<(usize, u16, u16, String)>,
}

/// A report as one line of Markdown: when it last came, its turn, how
/// many times, the Sonny and model, then its words.
pub fn markdown(report: &Report) -> String {
    let at = crate::trigger::local(report.last_ms / 1000);
    let times = match report.count {
        1 => "1 time".to_owned(),
        n => format!("{n} times"),
    };
    let mut facts = vec![
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}",
            at.year, at.month, at.day, at.hour, at.minute
        ),
        format!("`{}`", report.turn),
        times,
        format!("Sonny {}", report.sonny),
    ];
    if let Some(model) = &report.model {
        facts.push(crate::models::named(model));
    }
    format!("- {}: {}", facts.join(" · "), one_line(&report.problem))
}

/// `text` on one line: each run of white space one space.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `text` cut at a word to fit `room`, with `…` where it was cut.
fn cut_at_word(text: &str, room: usize) -> String {
    if text.width() <= room {
        return text.to_owned();
    }
    let mut out = String::new();
    for word in text.split(' ') {
        let next = match out.is_empty() {
            true => word.to_owned(),
            false => format!("{out} {word}"),
        };
        if next.width() + 1 > room {
            break;
        }
        out = next;
    }
    // One word longer than the room: cut inside it.
    if out.is_empty() {
        out = text.chars().take(room.saturating_sub(1)).collect();
        while out.width() + 1 > room && out.pop().is_some() {}
    }
    out.push('…');
    out
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;

    const NOW: i64 = 1_800_000_000_000;
    const MIN: i64 = 60_000;

    /// A store in a folder of its own, its reports `lines` (each agent,
    /// words, minutes ago it last came, times) and those seen as they
    /// last came.
    pub fn store(lines: &[(&str, &str, i64, i64)], seen: &[(&str, &str)]) -> PathBuf {
        let dir = std::env::temp_dir().join(crate::unique("problems-view"));
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("state.sqlite");
        let mut text = String::new();
        for (n, (agent, problem, ago, count)) in lines.iter().enumerate() {
            let line = json!({"first_ms": NOW - (ago + 2 * 24 * 60) * MIN, "last_ms": NOW - ago * MIN,
                "count": count, "agent": agent, "turn": format!("{agent}/{}", 40 + n),
                "sonny": "0.12.8", "model": "openai/gpt-6.1-sol", "problem": problem});
            text.push_str(&format!("{line}\n"));
        }
        std::fs::write(crate::problems::file(&store), text).unwrap();
        let seen: Vec<(String, String, i64)> = (seen.iter())
            .map(|(agent, problem)| {
                let (_, _, ago, _) = lines
                    .iter()
                    .find(|l| l.0 == *agent && l.1 == *problem)
                    .unwrap();
                (agent.to_string(), problem.to_string(), NOW - ago * MIN)
            })
            .collect();
        crate::problems::see(&store, &seen).unwrap();
        store
    }

    /// A window's scope over `project`, as a lead's window makes it.
    fn scope(project: &str) -> crate::background::Scope {
        crate::background::Scope {
            project: project.into(),
            lead: format!("{project}.lead"),
            glob: format!("{project}.*"),
        }
    }

    /// The view open on `store`, its first read in.
    pub fn opened(store: &Path) -> View {
        let mut view = View::open(store.to_owned(), scope("shop"), Arc::new(|| {}));
        let at = Instant::now();
        while !view.drain() {
            assert!(at.elapsed().as_secs() < 5, "read");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        view
    }

    pub fn text(lines: &[Line]) -> Vec<String> {
        (lines.iter())
            .map(|line| {
                line.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .map(|line| line.trim_end().to_owned())
            .collect()
    }

    fn press(view: &mut View, code: KeyCode) -> Key {
        view.key(KeyEvent::from(code))
    }

    /// Seen as kept beside the store, once a write off the screen thread
    /// has landed.
    fn kept_seen(store: &Path, agent: &str, problem: &str) -> Option<i64> {
        let at = Instant::now();
        loop {
            let (_, seen) = crate::problems::read(store).unwrap();
            let got = seen.get(&(agent.to_owned(), problem.to_owned())).copied();
            if got.is_some() || at.elapsed().as_millis() > 500 {
                return got;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    const WEB: &str = "web_fetch returned nothing and no error for three pages";
    const TREE: &str = "The worktree Sonny said it made at ~/tally/.work/halves is not there";
    const SIGN: &str = "ChatGPT sign-in was refused though the key is set";

    fn three() -> Vec<(&'static str, &'static str, i64, i64)> {
        vec![
            ("shop.fix", WEB, 4, 1),
            ("tally.halves", TREE, 60, 12),
            ("books.audit", SIGN, 180, 1),
            ("shop.lead", "The gh sign-in is refused", 3 * 24 * 60, 1),
        ]
    }

    #[test]
    fn new_holds_the_unseen_and_the_repeated_since_seen_newest_first_and_earlier_starts_folded() {
        // `tree` was seen before it came again; `old` was seen as it came.
        let mut lines = three();
        lines[1].2 = 60;
        let store = store(&lines, &[("shop.lead", "The gh sign-in is refused")]);
        let (reports, _) = crate::problems::read(&store).unwrap();
        // Seen an hour before it last came: new again.
        let tree = reports.iter().find(|r| r.agent == "tally.halves").unwrap();
        crate::problems::see(
            &store,
            &[(
                tree.agent.clone(),
                tree.problem.clone(),
                tree.last_ms - 60 * MIN,
            )],
        )
        .unwrap();
        let view = opened(&store);
        let card = text(&view.card(60, NOW).lines);
        assert_eq!(card[0], "every project · 3 new · 1 earlier");
        assert_eq!(card[2], "New · 3");
        let order: Vec<usize> = view
            .new
            .iter()
            .map(|at| view.reports[*at].agent.len())
            .collect();
        assert_eq!(
            view.new
                .iter()
                .map(|at| view.reports[*at].agent.as_str())
                .collect::<Vec<_>>(),
            ["shop.fix", "tally.halves", "books.audit"],
            "{order:?}"
        );
        assert_eq!(card.last().unwrap(), "Earlier · 1 ▸");
        // Folded, its rows are not laid out.
        assert!(
            !card.iter().any(|line| line.contains("gh sign-in")),
            "{card:#?}"
        );
    }

    #[test]
    fn the_first_row_and_each_row_picked_are_seen_for_every_window_and_rows_never_move() {
        let store = store(&three(), &[("shop.lead", "The gh sign-in is refused")]);
        let mut one = opened(&store);
        // Opening picks the first report: seen.
        assert_eq!(one.pick, Some(Pick::Row(0)));
        assert!(kept_seen(&store, "shop.fix", WEB).is_some());
        press(&mut one, KeyCode::Down);
        assert!(kept_seen(&store, "tally.halves", TREE).is_some());
        // The page open still lists both as new.
        assert_eq!(one.new.len(), 3);
        // Another window opened now finds them earlier.
        let two = opened(&store);
        assert_eq!(
            (two.new.len(), two.earlier.len()),
            (1, 3),
            "seen in one window, seen in every one"
        );
        // books.audit was never picked there, and is the first here.
        assert_eq!(two.reports[two.new[0]].agent, "books.audit");
        assert_eq!(two.pick, Some(Pick::Row(two.new[0])));
    }

    #[test]
    fn y_copies_the_picked_report_or_a_whole_section_as_markdown_and_sees_it() {
        let store = store(&three(), &[("shop.lead", "The gh sign-in is refused")]);
        let mut view = opened(&store);
        let Key::Copy(one) = press(&mut view, KeyCode::Char('y')) else {
            panic!("copied");
        };
        assert_eq!(one.lines().count(), 1);
        assert!(
            one.starts_with("- ")
                && one.contains("`shop.fix/40` · 1 time · Sonny 0.12.8 · GPT 6.1 Sol · openai: ")
                && one.ends_with(WEB),
            "{one}"
        );
        assert_eq!(view.footer().unwrap().to_string(), "copied 1 report");
        // On New's heading: every report of New, each seen.
        press(&mut view, KeyCode::Up);
        assert_eq!(view.pick, Some(Pick::Heading(Section::New)));
        let Key::Copy(all) = press(&mut view, KeyCode::Char('y')) else {
            panic!("copied");
        };
        assert_eq!(all.lines().count(), 3);
        assert!(all.lines().nth(1).unwrap().contains("12 times"), "{all}");
        assert_eq!(view.footer().unwrap().to_string(), "copied 3 reports");
        assert!(kept_seen(&store, "books.audit", SIGN).is_some());
        // Any other key clears the foot.
        press(&mut view, KeyCode::Down);
        assert_eq!(view.footer(), None);
    }

    #[test]
    fn enter_opens_a_report_as_a_page_whose_turn_enter_opens_and_on_earlier_unfolds_it() {
        let store = store(&three(), &[("shop.lead", "The gh sign-in is refused")]);
        let mut view = opened(&store);
        // A report opens as a page over the list, as a fact in `/memory`.
        assert_eq!(press(&mut view, KeyCode::Enter), Key::Stay);
        assert!(view.on_page());
        let card = view.card(60, NOW);
        assert_eq!(
            text(&card.lines),
            [
                "web_fetch returned nothing and no error for three pages",
                "4m ago · Sonny 0.12.8 · GPT 6.1 Sol · openai",
                "from shop.fix/40",
            ]
        );
        // Its turn is picked at once, so `enter` opens it.
        assert_eq!(card.at, 2);
        assert_eq!(card.turns, [(2, 5, 16, "shop.fix/40".to_owned())]);
        assert_eq!(view.keys(), "enter open · y copy · esc close");
        assert_eq!(
            press(&mut view, KeyCode::Enter),
            Key::Open("shop.fix/40".into())
        );
        assert_eq!(
            press(&mut view, KeyCode::Right),
            Key::Open("shop.fix/40".into())
        );
        // A long report's page scrolls by the arrows, as `/memory`'s do.
        assert_eq!(press(&mut view, KeyCode::Down), Key::Scroll(false));
        assert_eq!(press(&mut view, KeyCode::Up), Key::Scroll(true));
        // `←` goes back to the list, the pick where it was.
        assert!(!view.left_ends());
        press(&mut view, KeyCode::Left);
        assert!(!view.on_page());
        assert_eq!(view.pick, Some(Pick::Row(0)));
        for _ in 0..3 {
            press(&mut view, KeyCode::Down);
        }
        assert_eq!(view.pick, Some(Pick::Heading(Section::Earlier)));
        assert_eq!(
            view.keys(),
            "↑↓ pick · enter open · ctrl+f find · a this project · y copy · esc close"
        );
        press(&mut view, KeyCode::Enter);
        assert!(
            text(&view.card(60, NOW).lines)
                .iter()
                .any(|line| line.contains("gh sign-in"))
        );
        // On an open heading, `enter` steps in to its first report.
        press(&mut view, KeyCode::Enter);
        assert!(matches!(view.pick, Some(Pick::Row(_))));
        assert!(!view.on_page());
        // ← from its row folds it, the pick on its heading.
        assert!(!view.left_ends());
        press(&mut view, KeyCode::Left);
        assert_eq!(view.pick, Some(Pick::Heading(Section::Earlier)));
        assert!(view.left_ends());
        assert_eq!(
            text(&view.card(60, NOW).lines).last().unwrap(),
            "Earlier · 1 ▸"
        );
    }

    #[test]
    fn a_click_opens_a_report_or_folds_a_heading_and_the_page_goes_back() {
        let store = store(&three(), &[("shop.lead", "The gh sign-in is refused")]);
        let mut view = opened(&store);
        // New, its three, then Earlier: a click on Earlier opens it.
        view.click(4);
        assert_eq!(view.pick, Some(Pick::Heading(Section::Earlier)));
        assert!(view.is_open(Section::Earlier));
        view.click(4);
        assert!(!view.is_open(Section::Earlier));
        view.click(2);
        assert_eq!(view.page, Some(view.new[1]));
        assert!(view.back());
        assert!(!view.back());
    }

    #[test]
    fn a_shows_this_projects_reports_alone_and_again_every_projects() {
        let store = store(&three(), &[("shop.lead", "The gh sign-in is refused")]);
        let mut view = opened(&store);
        press(&mut view, KeyCode::Char('a'));
        let card = text(&view.card(60, NOW).lines);
        assert_eq!(card[0], "shop · 1 new · 1 earlier");
        assert!(
            !card.iter().any(|l| l.contains("tally.halves")),
            "{card:#?}"
        );
        assert_eq!(
            view.keys(),
            "↑↓ pick · enter open · ctrl+f find · a every project · y copy · esc close"
        );
        // The pick stays on the report it stood on, still shown.
        assert_eq!(view.pick, Some(Pick::Row(0)));
        press(&mut view, KeyCode::Char('a'));
        assert_eq!(
            text(&view.card(60, NOW).lines)[0],
            "every project · 3 new · 1 earlier"
        );
        // A project with none says so, and `a` widens it again.
        let mut none = opened(&store);
        none.scope = scope("calc");
        press(&mut none, KeyCode::Char('a'));
        assert_eq!(
            text(&none.card(60, NOW).lines),
            ["calc", "", "No problems reported in this project."]
        );
        assert_eq!(none.keys(), "ctrl+f find · a every project · esc close");
        // A dotted project's own tasks are its, as its window's scope has them.
        let mut dotted = opened(&self::store(&[("shop.web.page", WEB, 4, 1)], &[]));
        dotted.scope = scope("shop.web");
        press(&mut dotted, KeyCode::Char('a'));
        assert_eq!(text(&dotted.card(60, NOW).lines)[0], "shop.web · 1 new");
    }

    #[test]
    fn a_find_narrows_by_words_and_agent_and_opens_earlier_while_it_finds() {
        let store = store(&three(), &[("shop.lead", "The gh sign-in is refused")]);
        let mut view = opened(&store);
        view.key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
        view.paste("shop");
        let card = text(&view.card(60, NOW).lines);
        assert!(
            card.iter()
                .any(|l| l.trim_start().starts_with("The gh sign-in")),
            "{card:#?}"
        );
        assert!(
            !card.iter().any(|l| l.contains("tally.halves")),
            "{card:#?}"
        );
        assert_eq!(view.field().unwrap().said, "2 of 4");
        press(&mut view, KeyCode::Esc);
        assert!(!view.finding());
        assert_eq!(
            text(&view.card(60, NOW).lines).last().unwrap(),
            "Earlier · 1 ▸"
        );
    }

    #[test]
    fn a_row_is_its_words_on_one_row_and_its_agent_and_age_muted_under_never_growing_when_picked() {
        let store = store(&three(), &[("shop.lead", "The gh sign-in is refused")]);
        let view = opened(&store);
        let wide = text(&view.card(60, NOW).lines);
        assert_eq!(
            &wide[2..9],
            [
                "New · 3",
                " web_fetch returned nothing and no error for three pages",
                "   shop.fix · 4m ago",
                " The worktree Sonny said it made at ~/tally/.work/halves…",
                "   tally.halves · 1h ago · 12 times, first 2d ago",
                " ChatGPT sign-in was refused though the key is set",
                "   books.audit · 3h ago",
            ]
        );
        assert!(wide.iter().all(|line| line.width() <= 60), "{wide:#?}");
        let narrow = text(&view.card(44, NOW).lines);
        assert_eq!(
            &narrow[3..8],
            [
                " web_fetch returned nothing and no error…",
                "   shop.fix · 4m ago",
                " The worktree Sonny said it made at…",
                "   tally.halves · 1h ago · 12 times, first",
                "   2d ago",
            ]
        );
        assert!(narrow.iter().all(|line| line.width() <= 44), "{narrow:#?}");
        // The pick is the first row alone reversed, as `/memory`'s.
        let card = view.card(60, NOW);
        let reversed = |line: &Line| {
            (line.spans.iter())
                .filter(|s| s.style.add_modifier.contains(Modifier::REVERSED))
                .map(|s| s.content.as_ref())
                .collect::<String>()
        };
        assert_eq!(card.at, 3);
        assert_eq!(
            reversed(&card.lines[3]),
            "web_fetch returned nothing and no error for three pages "
        );
        assert_eq!(reversed(&card.lines[4]), "");
        // The agent opens, where it is drawn; the list shows no turn.
        assert_eq!(card.agents[0], (4, 3, 11, "shop.fix".to_owned()));
        assert!(card.turns.is_empty());
        assert_eq!(card.starts, [2, 3, 5, 7, 10]);
    }

    #[test]
    fn with_nothing_reported_it_says_so_and_how_it_fills() {
        let dir = std::env::temp_dir().join(crate::unique("problems-view"));
        std::fs::create_dir_all(&dir).unwrap();
        let view = opened(&dir.join("state.sqlite"));
        assert_eq!(
            text(&view.card(60, NOW).lines),
            [
                "every project",
                "",
                "No problems reported.",
                "Agents report here what is broken in their task or setup."
            ]
        );
        assert_eq!(view.keys(), "esc close");
    }

    #[test]
    fn a_report_that_comes_while_open_goes_atop_new_and_moves_no_row() {
        let store = store(&three(), &[("shop.lead", "The gh sign-in is refused")]);
        let mut view = opened(&store);
        press(&mut view, KeyCode::Down);
        let picked = view.pick;
        let file = crate::problems::file(&store);
        let mut text = std::fs::read_to_string(&file).unwrap();
        text.push_str(
            &json!({"first_ms": NOW, "last_ms": NOW, "count": 1, "agent": "calc.neg",
            "turn": "calc.neg/9", "sonny": "0.12.8", "model": null, "problem": "No disk"})
            .to_string(),
        );
        std::fs::write(&file, text + "\n").unwrap();
        view.again();
        let at = Instant::now();
        while !view.drain() {
            assert!(at.elapsed().as_secs() < 5);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(view.pick, picked);
        assert_eq!(view.reports[view.new[0]].agent, "calc.neg");
        assert_eq!(view.new.len(), 4);
    }

    #[test]
    fn reads_asked_while_one_is_under_way_wait_for_it_and_run_once() {
        let store = store(&three(), &[]);
        let mut view = opened(&store);
        view.again();
        view.again();
        view.again();
        assert!(view.reading && view.wanted);
        let (at, mut landed) = (Instant::now(), 0);
        while view.reading {
            assert!(at.elapsed().as_secs() < 5);
            landed += usize::from(view.drain());
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // The first, then the one asked meanwhile, after it.
        assert_eq!(landed, 2);
        assert!(!view.wanted);
    }

    #[test]
    fn a_read_that_works_after_one_that_failed_lays_the_sections_out() {
        let store = store(&three(), &[("shop.lead", "The gh sign-in is refused")]);
        let mut view = View::empty(store.clone(), scope("shop"), Arc::new(|| {}));
        view.landed(Err("busy".into()));
        assert_eq!(view.read, Some(Err("busy".into())));
        view.landed(crate::problems::read(&store));
        assert_eq!((view.new.len(), view.earlier.len()), (3, 1));
        assert!(view.pick.is_some());
    }
}
