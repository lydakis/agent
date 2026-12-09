//! `/problems`: what agents reported as broken in their task or setup
//! ([`crate::problems`]), every project's, in the pane. Two sections,
//! worked out as it opens: New (never seen, or come again since) and
//! Earlier, which starts folded; newest first in each. A report is seen
//! once the pick stands on it or it is copied, kept beside the store so
//! every window agrees, and no row moves while the page is open. The file
//! is read off the screen thread as the page opens, and again only when a
//! report comes ([`View::again`]), never on a timer.
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::problems::{Report, Seen};
use crate::reading::{self, Before};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    style::{Color, Stylize},
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

/// The fewest columns a row's sentence keeps before its age gives way.
const SENTENCE: usize = 24;

/// What a key did to the view.
#[derive(Debug, PartialEq)]
pub enum Key {
    Stay,
    Close,
    /// Open this turn (`BOT/N`) in its agent.
    Open(String),
    /// Copy this text: the reports picked, one line of Markdown each.
    Copy(String),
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
    /// Whether Earlier is open.
    open: bool,
    pick: Option<Pick>,
    /// `ctrl+f`: what is typed narrows the rows by sentence and agent; the
    /// pick and the fold as they were, which `esc` puts back.
    finding: Option<crate::find::Find<(Option<Pick>, bool)>>,
    /// The foot: what `y` copied.
    notice: Option<String>,
    done: Arc<Mutex<Vec<Read>>>,
    /// A read is under way; another was asked meanwhile. One at a time, so
    /// an older read never lands over a newer one.
    reading: bool,
    wanted: bool,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl View {
    /// Open on the reports beside `store`, read at once off the screen
    /// thread; `wake` is called when a read is done.
    pub fn open(store: PathBuf, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let mut view = Self::empty(store, wake);
        view.again();
        view
    }

    fn empty(store: PathBuf, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            store,
            asked: Instant::now(),
            read: None,
            reports: Vec::new(),
            new: Vec::new(),
            earlier: Vec::new(),
            seen: Seen::new(),
            open: false,
            pick: None,
            finding: None,
            notice: None,
            done: Arc::new(Mutex::new(Vec::new())),
            reading: false,
            wanted: false,
            wake,
        }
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
            let first = self.items().first().copied();
            self.go(first);
            return;
        }
        let mut came = Vec::new();
        for report in reports {
            let known = (self.reports.iter_mut())
                .find(|kept| kept.agent == report.agent && kept.problem == report.problem);
            match known {
                Some(kept) => *kept = report,
                None => {
                    self.reports.push(report);
                    came.push(self.reports.len() - 1);
                }
            }
        }
        came.sort_by_key(|at| std::cmp::Reverse(self.reports[*at].last_ms));
        came.extend(std::mem::take(&mut self.new));
        self.new = came;
        if self.pick.is_none() {
            let first = self.items().first().copied();
            self.go(first);
        }
    }

    /// Whether a find has words typed: Earlier stands open, and only the
    /// rows that say them show.
    fn narrowed(&self) -> bool {
        self.finding.as_ref().is_some_and(crate::find::Find::typed)
    }

    /// Whether the report at `at` shows while finding.
    fn says(&self, at: usize) -> bool {
        let Some(find) = self.finding.as_ref() else {
            return true;
        };
        let report = &self.reports[at];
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
        section == Section::New || self.open || self.narrowed()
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
        // The first place is the first report where New has one.
        let pick = match pick {
            Some(Pick::Heading(Section::New)) if self.pick.is_none() => {
                self.shown(Section::New).first().map(|at| Pick::Row(*at))
            }
            pick => pick,
        };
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

    /// Whether a find is under way.
    pub fn finding(&self) -> bool {
        self.finding.is_some()
    }

    /// The find field, while finding: how many reports say what is typed,
    /// of how many.
    pub fn field(&self) -> Option<crate::find::Field> {
        let find = self.finding.as_ref()?;
        let left = self.shown(Section::New).len() + self.shown(Section::Earlier).len();
        Some(crate::find::Field::rows(
            &find.query,
            left,
            self.reports.len(),
        ))
    }

    /// Words pasted while finding, as if typed: whether a find took them.
    pub fn paste(&mut self, text: &str) -> bool {
        let Some(find) = &mut self.finding else {
            return false;
        };
        find.paste(text);
        self.found();
        true
    }

    /// What is typed changed: the pick on the first report that says it.
    fn found(&mut self) {
        let items = self.items();
        let first = (items.iter())
            .find(|item| matches!(item, Pick::Row(_)))
            .or(items.first())
            .copied();
        self.go(first);
    }

    pub fn key(&mut self, key: KeyEvent) -> Key {
        self.notice = None;
        if let Some(find) = &mut self.finding {
            match find.key(&key) {
                crate::find::Typed::Dropped => {
                    if let Some(find) = self.finding.take() {
                        (self.pick, self.open) = find.before;
                    }
                    return Key::Stay;
                }
                crate::find::Typed::Changed => {
                    self.found();
                    return Key::Stay;
                }
                crate::find::Typed::Held => return Key::Stay,
                crate::find::Typed::Other => {}
            }
        } else if crate::find::opens(&key) {
            self.finding = Some(crate::find::Find::new((self.pick, self.open)));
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
        let items = self.items();
        let at = self
            .pick
            .and_then(|pick| items.iter().position(|item| *item == pick));
        match key.code {
            KeyCode::Esc => Key::Close,
            KeyCode::Up | KeyCode::Down | KeyCode::Char('k' | 'j') => {
                let down = matches!(key.code, KeyCode::Down | KeyCode::Char('j'));
                let next = match (at, down) {
                    (Some(at), true) => (at + 1).min(items.len().saturating_sub(1)),
                    (Some(at), false) => at.saturating_sub(1),
                    (None, _) => 0,
                };
                if let Some(next) = items.get(next) {
                    self.go(Some(*next));
                }
                Key::Stay
            }
            KeyCode::Enter => match self.pick {
                Some(Pick::Row(at)) => Key::Open(self.reports[at].turn.clone()),
                Some(Pick::Heading(Section::Earlier)) if !self.narrowed() => {
                    self.open = !self.open;
                    Key::Stay
                }
                _ => Key::Stay,
            },
            KeyCode::Right => {
                if self.pick == Some(Pick::Heading(Section::Earlier)) {
                    self.open = true;
                }
                Key::Stay
            }
            KeyCode::Left => {
                let in_earlier = match self.pick {
                    Some(Pick::Heading(Section::Earlier)) => true,
                    Some(Pick::Row(at)) => self.earlier.contains(&at),
                    _ => false,
                };
                if in_earlier && self.open && !self.narrowed() {
                    self.open = false;
                    self.pick = Some(Pick::Heading(Section::Earlier));
                }
                Key::Stay
            }
            KeyCode::Char('y') if self.finding.is_none() => self.copy(),
            _ => Key::Stay,
        }
    }

    /// Whether `←` has nothing here to fold: the pick is not in an open
    /// Earlier.
    pub fn left_ends(&self) -> bool {
        let in_earlier = match self.pick {
            Some(Pick::Heading(Section::Earlier)) => true,
            Some(Pick::Row(at)) => self.earlier.contains(&at),
            _ => false,
        };
        !(in_earlier && self.open && !self.narrowed())
    }

    /// `y`: the picked report as one line of Markdown, or on a heading
    /// every report of its section, each then seen.
    fn copy(&mut self) -> Key {
        let rows = match self.pick {
            Some(Pick::Row(at)) => vec![at],
            Some(Pick::Heading(section)) => self.shown(section),
            None => return Key::Stay,
        };
        let text: Vec<String> = rows.iter().map(|at| markdown(&self.reports[*at])).collect();
        self.see(&rows);
        self.notice = Some(match rows.len() {
            1 => "copied 1 report".to_owned(),
            n => format!("copied {n} reports"),
        });
        Key::Copy(text.join("\n"))
    }

    /// The row at `at` among those a click can pick (each heading and
    /// report shown, in order) picked.
    pub fn pick_at(&mut self, at: usize) {
        if let Some(item) = self.items().get(at).copied() {
            self.go(Some(item));
        }
    }

    /// The line under the card: what `y` copied.
    pub fn footer(&self) -> Option<Line<'static>> {
        self.notice.clone().map(Line::from)
    }

    pub fn keys(&self) -> String {
        // Nothing to pick, find or copy.
        if self.reports.is_empty() {
            return crate::hint::Keys::new().esc(crate::hint::Esc::Close).text();
        }
        let mut keys = crate::hint::Keys::new().pick();
        if matches!(self.pick, Some(Pick::Row(_))) {
            keys = keys.enter(crate::hint::Enter::Open);
        }
        if self.finding.is_some() {
            return keys.esc(crate::hint::Esc::Cancel).text();
        }
        if !self.earlier.is_empty() {
            keys = keys.key("→←", "fold");
        }
        keys.find()
            .key("y", "copy")
            .esc(crate::hint::Esc::Close)
            .text()
    }

    fn head(&self) -> Line<'static> {
        let mut head = vec![Span::raw("every project").bold()];
        let mut facts = Vec::new();
        if !self.new.is_empty() {
            facts.push(format!("{} new", self.new.len()));
        }
        if !self.earlier.is_empty() {
            facts.push(format!("{} earlier", self.earlier.len()));
        }
        if !facts.is_empty() {
            head.push(Span::raw(format!(" · {}", facts.join(" · "))).dim());
        }
        Line::from(head)
    }

    /// The card at `width`: its lines, the row the pick is on, where each
    /// row a click picks starts (in [`View::pick_at`]'s order), each agent
    /// named and each turn shown as a link, with its row and columns.
    pub fn card(&self, width: usize, now_ms: i64) -> Card {
        let mut card = Card {
            lines: vec![self.head(), Line::default()],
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
            card.lines.extend(reading::lines(before));
            return card;
        }
        let items = self.items();
        if let Some(find) = self.finding.as_ref().filter(|_| items.is_empty()) {
            card.lines
                .push(Line::from(format!("nothing here matches {}", find.query)).dim());
            return card;
        }
        // The age gives way first, on every row alike, where a name and
        // its age leave a sentence too little.
        let widest = (items.iter())
            .filter_map(|item| match item {
                Pick::Row(at) => Some(self.reports[*at].agent.width() + 10),
                Pick::Heading(_) => None,
            })
            .max()
            .unwrap_or(0);
        let aged = width.saturating_sub(widest + 2) >= SENTENCE;
        for item in items {
            let picked = self.pick == Some(item);
            match item {
                Pick::Heading(section) => {
                    if card.lines.len() > 2 {
                        card.lines.push(Line::default());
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
                        card.at = card.lines.len();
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
                    self.row(&mut card, at, width, aged, picked, now_ms);
                }
            }
        }
        card
    }

    /// The report at `at` as its rows, at `width`, with its age where
    /// `aged`; whole and with its turn and versions where `picked`.
    fn row(&self, card: &mut Card, at: usize, width: usize, aged: bool, picked: bool, now: i64) {
        let report = &self.reports[at];
        let ago = format!(
            "{} ago",
            crate::board_view::age((now - report.last_ms) / 1000)
        );
        let mut right = vec![Span::raw(report.agent.clone()).fg(Color::Blue)];
        if aged {
            right.push(Span::raw(format!(" · {ago}")).dim());
        }
        let right_width = Line::from(right.clone()).width();
        // The sentence's room on the first row, past which the name sits
        // at the right edge, a column kept for the pick's end.
        let room = width.saturating_sub(right_width + 3).max(1);
        let words = one_line(&report.problem);
        let (first, rest) = match picked {
            true => split_at_word(&words, room),
            false => (cut_at_word(&words, room), String::new()),
        };
        let gap = width.saturating_sub(first.width() + right_width + 1).max(2);
        let row = card.lines.len();
        let from = (first.width() + gap) as u16;
        card.agents.push((
            row,
            from,
            from + report.agent.width() as u16,
            report.agent.clone(),
        ));
        let mut spans = vec![Span::raw(first), Span::raw(" ".repeat(gap))];
        spans.extend(right);
        let mut lines = vec![Line::from(spans)];
        for more in wrap(&rest, width.saturating_sub(1).max(1)) {
            lines.push(Line::from(more));
        }
        if picked {
            for line in &mut lines {
                crate::list::pick(line);
            }
        }
        card.lines.extend(lines);
        if report.count > 1 {
            let first = crate::board_view::age((now - report.first_ms) / 1000);
            card.lines
                .push(Line::from(format!("  └ {} times, first {first} ago", report.count)).dim());
        }
        if !picked {
            return;
        }
        let row = card.lines.len();
        card.turns
            .push((row, 4, 4 + report.turn.width() as u16, report.turn.clone()));
        let mut turn = vec![
            Span::raw("  └ "),
            Span::raw(report.turn.clone()).fg(Color::Blue),
        ];
        if !aged {
            turn.push(Span::raw(format!(" · {ago}")).dim());
        }
        card.lines.push(Line::from(turn));
        let sonny = format!("Sonny {}", report.sonny);
        let model = report.model.as_deref().map(crate::models::named);
        match model {
            Some(model) if 4 + sonny.width() + 3 + model.width() <= width.saturating_sub(1) => {
                card.lines
                    .push(Line::from(format!("  └ {sonny} · {model}")).dim());
            }
            Some(model) => {
                card.lines.push(Line::from(format!("  └ {sonny}")).dim());
                card.lines.push(Line::from(format!("    {model}")).dim());
            }
            None => card.lines.push(Line::from(format!("  └ {sonny}")).dim()),
        }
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

/// `text` split where the first row of `room` ends, at a word.
fn split_at_word(text: &str, room: usize) -> (String, String) {
    // One space between words, so the first row is where the text starts.
    let text = one_line(text);
    let first = wrap(&text, room).into_iter().next().unwrap_or_default();
    let rest = text[first.len()..].trim_start().to_owned();
    (first, rest)
}

/// `text` wrapped at words to rows of `width`, a word longer than a row
/// broken in it.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    let mut row = String::new();
    for word in text.split(' ').filter(|word| !word.is_empty()) {
        let joined = match row.is_empty() {
            true => word.to_owned(),
            false => format!("{row} {word}"),
        };
        if joined.width() <= width {
            row = joined;
            continue;
        }
        if !row.is_empty() {
            rows.push(std::mem::take(&mut row));
        }
        let mut word = word.to_owned();
        while word.width() > width {
            // Each row takes a character at least, however wide.
            let (mut head, mut wide) = (String::new(), 0);
            for c in word.chars() {
                let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
                if !head.is_empty() && wide + w > width {
                    break;
                }
                head.push(c);
                wide += w;
            }
            word = word[head.len()..].to_owned();
            rows.push(head);
        }
        row = word;
    }
    if !row.is_empty() {
        rows.push(row);
    }
    rows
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

    /// The view open on `store`, its first read in.
    pub fn opened(store: &Path) -> View {
        let mut view = View::open(store.to_owned(), Arc::new(|| {}));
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
    fn enter_opens_the_picked_reports_turn_and_on_earlier_unfolds_it() {
        let store = store(&three(), &[("shop.lead", "The gh sign-in is refused")]);
        let mut view = opened(&store);
        assert_eq!(
            press(&mut view, KeyCode::Enter),
            Key::Open("shop.fix/40".into())
        );
        for _ in 0..3 {
            press(&mut view, KeyCode::Down);
        }
        assert_eq!(view.pick, Some(Pick::Heading(Section::Earlier)));
        assert_eq!(press(&mut view, KeyCode::Enter), Key::Stay);
        assert!(
            text(&view.card(60, NOW).lines)
                .last()
                .unwrap()
                .contains("gh sign-in")
        );
        // ← from its row folds it, the pick on its heading.
        press(&mut view, KeyCode::Down);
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
    fn a_find_narrows_by_words_and_agent_and_opens_earlier_while_it_finds() {
        let store = store(&three(), &[("shop.lead", "The gh sign-in is refused")]);
        let mut view = opened(&store);
        view.key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
        view.paste("shop");
        let card = text(&view.card(60, NOW).lines);
        assert!(
            card.iter().any(|l| l.starts_with("The gh sign-in")),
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
    fn a_character_wider_than_the_row_still_takes_a_row_of_its_own() {
        assert_eq!(wrap("界界 a", 1), ["界", "界", "a"]);
        assert_eq!(
            split_at_word("web  fetch\nfailed", 9),
            ("web fetch".into(), "failed".into())
        );
    }

    #[test]
    fn a_row_at_60_and_at_44_the_age_giving_way_first_then_the_sentence_the_name_staying() {
        let store = store(&three(), &[("shop.lead", "The gh sign-in is refused")]);
        let view = opened(&store);
        let wide = text(&view.card(60, NOW).lines);
        assert_eq!(
            &wide[2..9],
            [
                "New · 3",
                "web_fetch returned nothing and no error   shop.fix · 4m ago",
                "for three pages",
                "  └ shop.fix/40",
                "  └ Sonny 0.12.8 · GPT 6.1 Sol · openai",
                "The worktree Sonny said it made at…   tally.halves · 1h ago",
                "  └ 12 times, first 2d ago",
            ]
        );
        assert!(wide.iter().all(|line| line.width() <= 60), "{wide:#?}");
        let narrow = text(&view.card(44, NOW).lines);
        assert_eq!(
            &narrow[2..10],
            [
                "New · 3",
                "web_fetch returned nothing and no  shop.fix",
                "error for three pages",
                "  └ shop.fix/40 · 4m ago",
                "  └ Sonny 0.12.8 · GPT 6.1 Sol · openai",
                "The worktree Sonny said it…    tally.halves",
                "  └ 12 times, first 2d ago",
                "ChatGPT sign-in was refused…    books.audit",
            ]
        );
        assert!(narrow.iter().all(|line| line.width() <= 44), "{narrow:#?}");
        // The pick is reversed from its first letter to a column past its
        // last word, on each of its rows, and never bold.
        let card = view.card(60, NOW);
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
        assert_eq!(
            reversed(&card.lines[3]),
            "web_fetch returned nothing and no error   shop.fix · 4m ago "
        );
        assert_eq!(reversed(&card.lines[4]), "for three pages ");
        assert_eq!(reversed(&card.lines[5]), "");
        assert!(card.lines[3].spans.iter().all(|s| {
            !s.style
                .add_modifier
                .contains(ratatui::style::Modifier::BOLD)
        }));
        // The name and the turn open, where they are drawn.
        assert_eq!(card.agents[0], (3, 42, 50, "shop.fix".to_owned()));
        assert_eq!(card.turns, [(5, 4, 15, "shop.fix/40".to_owned())]);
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
        let mut view = View::empty(store.clone(), Arc::new(|| {}));
        view.landed(Err("busy".into()));
        assert_eq!(view.read, Some(Err("busy".into())));
        view.landed(crate::problems::read(&store));
        assert_eq!((view.new.len(), view.earlier.len()), (3, 1));
        assert!(view.pick.is_some());
    }
}
