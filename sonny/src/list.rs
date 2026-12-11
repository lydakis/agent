//! One list over the composer for every pick, as Codex draws all its
//! popups with one component: at most `ROWS` rows scrolled to keep the pick
//! in view, a blank row between it and the conversation, the pick in
//! reverse video, `•` before what is in effect now, and the letters typed
//! to narrow it in bold, as Codex marks them. It keeps the conversation's
//! two columns, as Codex's popup does: the `•` in the first, under the
//! composer's `›`, and the names in the words' column, under what is typed.
use ratatui::{
    style::Stylize,
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

/// Rows shown at most, as Codex's `MAX_POPUP_ROWS`.
pub const ROWS: usize = 8;

/// Where a row's name starts, past the mark of the one in effect: the
/// words' column, where what is typed starts after the composer's `› `.
pub const INDENT: usize = 2;

/// One row: its name, what it is (muted), whether it is in effect, and
/// where in its name the letters typed are.
pub struct Item {
    pub name: String,
    /// What the row is, in the person's words, which its muted
    /// description leads with; empty for none.
    pub title: String,
    pub about: String,
    pub current: bool,
    pub found: Vec<usize>,
    /// The state's mark before the name, as [`crate::status::sign`] draws it.
    pub sign: Option<Span<'static>>,
}

impl Item {
    pub fn new(name: impl Into<String>, about: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            title: String::new(),
            about: about.into(),
            current: false,
            found: Vec::new(),
            sign: None,
        }
    }

    /// Its title, drawn first in its muted description.
    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = title.into();
        self
    }

    /// The state's mark, drawn before the name.
    pub fn sign(mut self, sign: Span<'static>) -> Self {
        self.sign = Some(sign);
        self
    }

    /// The chars of its name that matched what was typed.
    pub fn found(mut self, found: &[usize]) -> Self {
        self.found = found.to_vec();
        self
    }

    pub fn current(mut self, current: bool) -> Self {
        self.current = current;
        self
    }
}

/// `items` with `pick` picked, `width` wide: the blank row, then up to
/// `ROWS` rows around the pick, fewer when only `room` rows are free above
/// the composer, so the pick is always among those drawn.
pub fn lines(items: &[Item], pick: usize, width: usize, room: usize) -> Vec<Line<'static>> {
    let wide = items
        .iter()
        .map(|item| item.name.width())
        .max()
        .unwrap_or(0);
    let signed = items.iter().any(|item| item.sign.is_some());
    let shown = window(items.len(), pick, room);
    let first = shown.start;
    lines_of(&items[shown], first, pick, (wide, signed), width)
}

/// Which of `len` rows [`lines`] draws with `pick` picked and `room` rows
/// free: a long list builds only the rows it shows.
pub fn window(len: usize, pick: usize, room: usize) -> std::ops::Range<usize> {
    let shown = len.min(ROWS).min(room.saturating_sub(1));
    let first = (pick + 1)
        .saturating_sub(shown)
        .min(len.saturating_sub(shown));
    first..first + shown
}

/// [`lines`] of the rows [`window`] gave, `items` from the row `first`
/// on, each name padded to `wide` columns, a sign's place kept where
/// `signed`, as every row of the list measures them.
pub fn lines_of(
    items: &[Item],
    first: usize,
    pick: usize,
    (wide, signed): (usize, bool),
    width: usize,
) -> Vec<Line<'static>> {
    let mut out = vec![Line::default()];
    for (at, item) in (first..).zip(items) {
        let mark = match item.current {
            true => "• ",
            false => "  ",
        };
        // Padded by columns, as `wide` is measured: a wide character
        // takes two.
        let pad = " ".repeat(wide.saturating_sub(item.name.width()));
        let name = format!("{}{pad}", item.name);
        let room = width.saturating_sub(mark.width() + wide + 4 + 2 * usize::from(signed));
        let about = match described(&item.title, &item.about, room) {
            about if about.is_empty() => about,
            about => format!("  {about}"),
        };
        let picked = at == pick;
        let mut row = vec![Span::raw(mark)];
        if signed {
            row.push(item.sign.clone().unwrap_or_else(|| Span::raw(" ")));
            row.push(Span::raw(" "));
        }
        row.extend(marked(&name, &item.found, picked));
        row.push(match picked {
            true => Span::raw(format!("{about} ")).reversed(),
            false => Span::raw(about).dim(),
        });
        out.push(Line::from(row));
    }
    out
}

/// A row's muted description `room` wide: its title, then what it is
/// doing. Narrow, the title is cut at a word, then goes, so what it is
/// doing stays whole; then that is cut; with no room, none of it, not a
/// lone `…`.
fn described(title: &str, about: &str, room: usize) -> String {
    let whole = match (title.is_empty(), about.is_empty()) {
        (true, _) => about.to_owned(),
        (false, true) => title.to_owned(),
        (false, false) => format!("{title} · {about}"),
    };
    if whole.width() <= room {
        return whole;
    }
    let after = match about.is_empty() {
        true => String::new(),
        false => format!(" · {about}"),
    };
    // Kept only while a whole word of it is.
    let word = title.split(' ').next().unwrap_or("").width();
    let title = room
        .checked_sub(after.width())
        .filter(|room| !title.is_empty() && *room > word)
        .map(|room| crate::title::cut(title, room));
    match title {
        Some(title) => format!("{title}{after}"),
        None if about.is_empty() || room < 2 => String::new(),
        None => crate::transcript::cut(about, room),
    }
}

/// `line`, a row of a list in the pane, drawn as the picker draws its
/// pick: reversed from its first mark to a column past its last word, in
/// the text's own colour and weight as the picker's rows are, so the band
/// reads as one, its lead left as it was.
pub fn pick(line: &mut Line<'static>) {
    let mut leading = true;
    for span in &mut line.spans {
        if leading && span.content.trim().is_empty() {
            continue;
        }
        leading = false;
        span.style.fg = None;
        span.style = span.style.remove_modifier(ratatui::style::Modifier::DIM);
        span.style = span.style.add_modifier(ratatui::style::Modifier::REVERSED);
    }
    if !leading {
        line.spans.push(Span::raw(" ").reversed());
    }
}

/// `name` in runs, the chars at `found` bold, all reversed when picked.
fn marked(name: &str, found: &[usize], picked: bool) -> Vec<Span<'static>> {
    let mut runs: Vec<(String, bool)> = Vec::new();
    for (at, c) in name.chars().enumerate() {
        let bold = found.contains(&at);
        match runs.last_mut() {
            Some((run, was)) if *was == bold => run.push(c),
            _ => runs.push((c.to_string(), bold)),
        }
    }
    (runs.into_iter())
        .map(|(run, bold)| {
            let span = Span::raw(run);
            let span = if bold { span.bold() } else { span };
            if picked { span.reversed() } else { span }
        })
        .collect()
}

/// What a key does to a list open over the composer.
#[derive(Debug, PartialEq)]
pub enum Act {
    /// It moved the pick or changed what is typed; the list stays open.
    Stay,
    /// Enter took this row, by its place among the rows given.
    Take(usize),
    /// Esc or Ctrl+C closed it.
    Close,
    /// A key the list has no use for, such as Left on `/model`'s.
    Other,
}

/// The narrowing and pick every list over the composer shares, as Codex's
/// popups share one selection state: rows found by typing as
/// [`crate::fuzzy`] finds them, by their name or what they are, the pick
/// kept in view, Enter taking it, Esc closing. A list keeps only its own
/// rows and what a pick means.
pub struct Picker {
    /// Each row's name and what it is, as typing matches them.
    rows: Vec<(String, String)>,
    /// Typed to narrow the rows.
    filter: String,
    /// The pick, among the rows shown.
    pick: usize,
    /// The row picked with nothing typed.
    first: usize,
    /// What the person picked before, which ranks a row first among
    /// rows matched alike; none for a list whose order is its meaning.
    picks: Option<crate::fuzzy::Picks>,
    /// The rows ranked, and what was typed then, until it or the picks
    /// change: an arrow or a frame reads them, not every row again, and a
    /// letter typed on looks only at the rows the letters before left.
    ranked: std::cell::RefCell<Option<(String, Shown)>>,
}

/// The rows typing leaves, best first: each one's place among the rows
/// given and the chars of its name typed.
pub type Shown = std::rc::Rc<Vec<(usize, Vec<usize>)>>;

impl Picker {
    /// A list of `rows`, each its name and what it is, `pick` picked.
    pub fn new(rows: Vec<(String, String)>, pick: usize) -> Self {
        let pick = pick.min(rows.len().saturating_sub(1));
        Self {
            rows,
            filter: String::new(),
            pick,
            first: pick,
            picks: None,
            ranked: Default::default(),
        }
    }

    /// Ranked by what the person picked before, within a match's tier.
    pub fn weighed(mut self, picks: crate::fuzzy::Picks) -> Self {
        self.picks = Some(picks);
        self.ranked.take();
        self
    }

    /// The rows typing leaves, best first, each its place among the rows
    /// given and the chars of its name typed; a row found by what it is
    /// marks none. With nothing typed, every row in the list's order.
    pub fn shown(&self) -> Shown {
        let mut ranked = self.ranked.borrow_mut();
        let prev = match &*ranked {
            Some((typed, shown)) if *typed == self.filter => return shown.clone(),
            // What more letters match, the letters before matched too:
            // a row they left out stays out.
            Some((typed, shown))
                if !typed.is_empty() && self.filter.starts_with(typed.as_str()) =>
            {
                Some(shown.clone())
            }
            _ => None,
        };
        let shown = Shown::new(self.rank(prev.as_deref().map(Vec::as_slice)));
        *ranked = Some((self.filter.clone(), shown.clone()));
        shown
    }

    /// The rows ranked for what is typed, of those `prev` kept (or every row).
    fn rank(&self, prev: Option<&[(usize, Vec<usize>)]>) -> Vec<(usize, Vec<usize>)> {
        use crate::fuzzy::{Query, Tier, now_ms, order_indexed};
        if self.filter.is_empty() {
            return match prev {
                Some(prev) => prev.iter().map(|&(at, _)| (at, Vec::new())).collect(),
                None => (0..self.rows.len()).map(|at| (at, Vec::new())).collect(),
            };
        }
        let query = Query::new(&self.filter);
        let mut scratch = Vec::new();
        let mut match_row = |at: usize| {
            let (name, about) = &self.rows[at];
            let named = query.find_with_scratch(name, &mut scratch);
            if about.is_empty() {
                return named.map(|found| (at, found));
            }
            if named
                .as_ref()
                .is_some_and(|found| found.tier == Tier::Whole && found.together())
            {
                return named.map(|found| (at, found));
            }
            let by_about = query.find_with_scratch(about, &mut scratch);
            let best = match (named, by_about) {
                (Some(n), Some(mut b)) if b.is_better_than(&n) => {
                    b.at.clear();
                    Some(b)
                }
                (Some(n), _) => Some(n),
                (None, Some(mut b)) => {
                    b.at.clear();
                    Some(b)
                }
                (None, None) => None,
            };
            best.map(|found| (at, found))
        };
        let now = self
            .picks
            .as_ref()
            .filter(|picks| !picks.is_empty())
            .map(|_| now_ms());
        let weight = |at: usize| match (&self.picks, now) {
            (Some(picks), Some(now)) => picks.weight(&self.rows[at].0, now),
            _ => 0.0,
        };
        let ordered = match prev {
            Some(prev) => order_indexed(prev.iter().filter_map(|&(at, _)| match_row(at)), weight),
            None => order_indexed((0..self.rows.len()).filter_map(match_row), weight),
        };
        ordered
            .into_iter()
            .map(|(at, found)| (at, found.at))
            .collect()
    }

    /// What is typed to narrow the rows.
    pub fn filter(&self) -> &str {
        &self.filter
    }

    /// Where the pick is among `shown()`.
    pub fn at(&self) -> usize {
        self.pick.min(self.shown().len().saturating_sub(1))
    }

    /// The row picked, by its place among the rows given, when typing
    /// leaves any.
    pub fn chosen(&self) -> Option<usize> {
        self.shown().get(self.at()).map(|(at, _)| *at)
    }

    pub fn up(&mut self) {
        let len = self.shown().len().max(1);
        self.pick = (self.at() + len - 1) % len;
    }

    pub fn down(&mut self) {
        let len = self.shown().len().max(1);
        self.pick = (self.at() + 1) % len;
    }

    /// `rows` in place of those listed, as a list read in parts fills
    /// in: `pick` picked as [`Picker::new`] picks while the person moved
    /// nothing; else the row they picked stays picked where it is still
    /// shown, or the best row is. Whether their pick stayed.
    pub fn refill(&mut self, rows: Vec<(String, String)>, pick: usize) -> bool {
        let untouched = self.filter.is_empty() && self.pick == self.first;
        let chosen = (self.chosen()).map(|at| self.rows[at].0.clone());
        self.first = pick.min(rows.len().saturating_sub(1));
        self.rows = rows;
        self.ranked.take();
        if untouched {
            self.pick = self.first;
            return false;
        }
        let shown = self.shown();
        let still =
            chosen.and_then(|name| (shown.iter()).position(|(at, _)| self.rows[*at].0 == name));
        self.pick = match (still, self.filter.is_empty()) {
            (Some(at), _) => at,
            (None, true) => self.first,
            (None, false) => 0,
        };
        still.is_some()
    }

    /// Ranked by what the person picked before too, from now on.
    pub fn weigh(&mut self, picks: crate::fuzzy::Picks) {
        self.picks = Some(picks);
        self.ranked.take();
    }

    /// Narrowed to `filter`, the best row picked; with nothing typed, the
    /// row picked when the list opened.
    pub fn narrow(&mut self, filter: String) {
        self.filter = filter;
        self.pick = match self.filter.is_empty() {
            true => self.first,
            false => 0,
        };
    }

    /// Picks the row at `at` among those shown.
    pub fn pick_at(&mut self, at: usize) {
        self.pick = at;
    }

    /// Notes that the row picked was taken, so it ranks first next time.
    pub fn took(&mut self) {
        if let (Some(at), Some(_)) = (self.chosen(), &self.picks) {
            let name = self.rows[at].0.clone();
            if let Some(picks) = &mut self.picks {
                picks.pick_now(&name);
            }
            self.ranked.take();
            // Ranked higher now, the row taken stays the one picked.
            if let Some(now) = self.shown().iter().position(|(row, _)| *row == at) {
                self.pick = now;
            }
        }
    }

    /// What `event` does: arrows move the pick, typing and pasting
    /// narrow, Backspace takes a letter back, Enter takes the pick, Esc
    /// and Ctrl+C close.
    pub fn event(&mut self, event: &ratatui::crossterm::event::Event) -> Act {
        use ratatui::crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => match key.code {
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => Act::Close,
                KeyCode::Esc => Act::Close,
                KeyCode::Up => {
                    self.up();
                    Act::Stay
                }
                KeyCode::Down => {
                    self.down();
                    Act::Stay
                }
                KeyCode::Enter => match self.chosen() {
                    Some(at) => Act::Take(at),
                    None => Act::Stay,
                },
                KeyCode::Backspace => {
                    let mut filter = self.filter.clone();
                    filter.pop();
                    self.narrow(filter);
                    Act::Stay
                }
                KeyCode::Char(c)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    self.narrow(format!("{}{c}", self.filter));
                    Act::Stay
                }
                _ => Act::Other,
            },
            Event::Paste(text) => {
                // A pasted line's own newline is not text.
                let text = text.trim_matches(['\r', '\n']);
                self.narrow(format!("{}{text}", self.filter));
                Act::Stay
            }
            _ => Act::Other,
        }
    }

    /// The composer's line while the list is open: what is typed, else
    /// `asked` muted; and where the cursor goes in it.
    pub fn line(&self, asked: &str) -> (Line<'static>, u16) {
        let line = match self.filter.is_empty() {
            true => Line::from(vec![
                Span::raw("› ").bold(),
                Span::raw(asked.to_owned()).dim(),
            ]),
            false => Line::from(vec![Span::raw("› ").bold(), Span::raw(self.filter.clone())]),
        };
        (line, 2 + self.filter.width() as u16)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::{Color, Modifier, Stylize};

    #[test]
    fn a_row_leads_with_its_name_its_title_muted_first_in_what_it_is() {
        let items = [
            Item::new("tally.lead", "").sign(Span::raw("○")),
            Item::new("tally.halves", "working")
                .title("Round half cents to even")
                .sign(Span::raw("●")),
            Item::new("tally.sums", "")
                .title("Check the totals")
                .sign(Span::raw("○")),
            Item::new("notes", "interrupted · ~/notes").sign(Span::raw("■")),
        ];
        let text = |width: usize| -> Vec<String> {
            (lines(&items, 0, width, 10).iter())
                .map(|line| line.to_string().trim_end().to_owned())
                .collect()
        };
        let wide = text(80);
        // No column of titles: every name starts where the others do,
        // the state's mark in the words' column and the name after it.
        assert_eq!(wide[1], "  ○ tally.lead");
        assert_eq!(
            wide[2],
            "  ● tally.halves  Round half cents to even · working"
        );
        assert_eq!(wide[3], "  ○ tally.sums    Check the totals");
        assert_eq!(wide[4], "  ■ notes         interrupted · ~/notes");
        // The title is muted, as what it is doing is.
        let row = &lines(&items, 0, 80, 10)[2];
        let muted = row.spans.last().unwrap();
        assert_eq!(muted.content, "  Round half cents to even · working");
        assert!(muted.style.add_modifier.contains(Modifier::DIM));
        // Narrow: the title is cut at a word, what it is doing kept whole.
        assert_eq!(text(46)[2], "  ● tally.halves  Round half… · working");
        // No room for a word of it: no title, what it is doing kept.
        assert_eq!(text(34)[2], "  ● tally.halves  working");
        assert_eq!(text(34)[3], "  ○ tally.sums    Check the…");
        // Then that gives way, and the name stays whole.
        assert_eq!(text(26)[2], "  ● tally.halves  worki…");
        assert_eq!(text(19)[2], "  ● tally.halves");
    }

    #[test]
    fn a_pane_rows_pick_is_one_reversed_band_past_its_lead() {
        let mut row = Line::from(vec![
            Span::raw("  "),
            Span::raw("✓ ").green(),
            Span::raw("readme").blue(),
            Span::raw(" · took 0s").dim(),
        ]);
        pick(&mut row);
        assert_eq!(row.spans[0].style, ratatui::style::Style::default());
        for span in &row.spans[1..] {
            assert!(span.style.add_modifier.contains(Modifier::REVERSED));
            assert!(!span.style.add_modifier.contains(Modifier::DIM));
            assert_ne!(span.style.fg, Some(Color::Blue));
            assert_eq!(span.style.fg, None);
        }
        assert_eq!(row.spans.last().unwrap().content, " ");
    }

    #[test]
    fn a_long_list_shows_eight_rows_around_the_pick_under_a_blank_one() {
        // Names in the words' column, two in, under what is typed after
        // the composer's `› `; the one in effect has its `•` in the first
        // column, under the `›`.
        let items: Vec<Item> = (0..21)
            .map(|n| Item::new(format!("/c{n}"), "does").current(n == 3))
            .collect();
        let text = |lines: Vec<Line>| -> Vec<String> {
            lines.iter().map(|line| line.to_string()).collect()
        };
        let top = text(lines(&items, 3, 40, 20));
        assert_eq!(top.len(), 9);
        assert_eq!(top[0], "");
        assert_eq!(top[1], "  /c0   does");
        assert_eq!(top[4], "• /c3   does ");
        let end = text(lines(&items, 20, 40, 20));
        assert_eq!(end[8], "  /c20  does ");
        assert_eq!(end[1], "  /c13  does");
        // With four rows free above the composer, three items show, the
        // pick among them.
        let short = text(lines(&items, 20, 40, 4));
        assert_eq!(short.len(), 4);
        assert_eq!(short[3], "  /c20  does ");
    }

    #[test]
    fn the_letters_typed_are_bold_and_the_rest_plain() {
        use ratatui::style::Modifier;
        let items = [
            Item::new("/commons", "read").found(&[1, 2, 3]),
            Item::new("/compact", "go"),
        ];
        let rows = lines(&items, 1, 40, 20);
        let bold: Vec<(String, bool)> = (rows[1].spans.iter())
            .map(|s| {
                (
                    s.content.to_string(),
                    s.style.add_modifier.contains(Modifier::BOLD),
                )
            })
            .collect();
        assert_eq!(bold[1], ("/".into(), false));
        assert_eq!(bold[2], ("com".into(), true));
        assert_eq!(bold[3], ("mons".into(), false));
        assert_eq!(rows[1].to_string(), "  /commons  read");
        assert_eq!(rows[2].to_string(), "  /compact  go ");
    }

    fn picker(names: &[&str]) -> Picker {
        Picker::new(
            names
                .iter()
                .map(|n| (n.to_string(), format!("{n} about")))
                .collect(),
            names.len() - 1,
        )
    }

    fn key(code: ratatui::crossterm::event::KeyCode) -> ratatui::crossterm::event::Event {
        use ratatui::crossterm::event::{Event, KeyEvent, KeyModifiers};
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn every_list_narrows_as_typed_and_takes_its_pick() {
        use ratatui::crossterm::event::KeyCode;
        let mut list = picker(&["standard", "fast", "flex"]);
        assert_eq!(list.chosen(), Some(2), "opens on the row it was given");
        assert_eq!(list.event(&key(KeyCode::Char('f'))), Act::Stay);
        let shown: Vec<usize> = list.shown().iter().map(|(at, _)| *at).collect();
        assert_eq!(shown, [1, 2]);
        assert_eq!(list.chosen(), Some(1), "typing picks the best row");
        list.event(&key(KeyCode::Char('l')));
        assert_eq!(*list.shown(), [(2, vec![0, 1])]);
        assert_eq!(list.event(&key(KeyCode::Enter)), Act::Take(2));
        // Backspace back to nothing picks the row the list opened on.
        list.event(&key(KeyCode::Backspace));
        list.event(&key(KeyCode::Backspace));
        assert_eq!(list.chosen(), Some(2));
        list.event(&key(KeyCode::Down));
        assert_eq!(list.chosen(), Some(0), "the pick wraps");
        list.event(&key(KeyCode::Up));
        assert_eq!(list.chosen(), Some(2));
        // Nothing left: Enter takes nothing and the list stays.
        list.event(&key(KeyCode::Char('z')));
        assert_eq!(list.chosen(), None);
        assert_eq!(list.event(&key(KeyCode::Enter)), Act::Stay);
        assert_eq!(list.event(&key(KeyCode::Esc)), Act::Close);
        assert_eq!(list.event(&key(KeyCode::Left)), Act::Other);
    }

    #[test]
    fn the_row_taken_stays_picked_as_its_pick_ranks_it_higher() {
        use ratatui::crossterm::event::KeyCode;
        let rows = vec![
            ("shop.a".into(), String::new()),
            ("shop.b".into(), String::new()),
        ];
        let mut list = Picker::new(rows, 0).weighed(crate::fuzzy::Picks::default());
        list.narrow("shop".into());
        list.event(&key(KeyCode::Down));
        assert_eq!(list.chosen(), Some(1));
        assert_eq!(list.event(&key(KeyCode::Enter)), Act::Take(1));
        list.took();
        assert_eq!(list.shown()[0].0, 1, "ranked first now");
        assert_eq!(list.chosen(), Some(1));
    }

    #[test]
    fn a_row_is_found_by_what_it_is_with_no_letters_of_its_name_marked() {
        let mut list = Picker::new(
            vec![
                ("ask".into(), "every tool call asks first".into()),
                ("full".into(), "no sandbox".into()),
            ],
            0,
        );
        list.narrow("sandbox".into());
        assert_eq!(*list.shown(), [(1, vec![])]);
        let (line, cursor) = list.line("type to narrow");
        assert_eq!(line.to_string(), "› sandbox");
        assert_eq!(cursor, 9);
        list.narrow(String::new());
        assert_eq!(
            list.line("type to narrow").0.to_string(),
            "› type to narrow"
        );
    }

    #[test]
    fn letters_typed_on_rank_the_rows_as_typing_them_at_once_does() {
        let rows: Vec<(String, String)> = (0..300)
            .map(|n| {
                (
                    format!("p{}.task-{n}_{}", n % 7, ["fix", "Shop", "cart"][n % 3]),
                    format!("of p{}.lead", n % 7),
                )
            })
            .collect();
        let mut list = Picker::new(rows.clone(), 3);
        let keys = [
            "t", "a", "s", "\u{8}", "k", "-", "1", "\u{8}", "\u{8}", "\u{8}", "S", "h", "o", ".",
            "p", "\u{8}", "l",
        ];
        for key in keys {
            let mut filter = list.filter().to_owned();
            match key {
                "\u{8}" => {
                    filter.pop();
                }
                key => filter.push_str(key),
            }
            list.narrow(filter.clone());
            let mut fresh = Picker::new(rows.clone(), 3);
            fresh.narrow(filter.clone());
            assert_eq!(*list.shown(), *fresh.shown(), "{filter:?}");
            assert_eq!(list.at(), fresh.at(), "{filter:?}");
        }
    }

    /// A list of every agent at fleet scale: what a key costs.
    /// `cargo test -p sonny --release a_long_list -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn a_long_list_moves_and_narrows() {
        for count in [1_000, 2_000, 4_000, 8_000, 16_000] {
            let rows: Vec<(String, String)> = (0..count)
                .map(|n| {
                    (
                        format!("p{}.task-{n}", n % 40),
                        format!("task of p{}.lead", n % 40),
                    )
                })
                .collect();
            let mut list = Picker::new(rows.clone(), 0).weighed(crate::fuzzy::Picks::default());
            let _ = list.shown();
            let start = std::time::Instant::now();
            for _ in 0..20 {
                let items: Vec<Item> = (list.shown().iter())
                    .map(|&(at, ref found)| {
                        Item::new(rows[at].0.clone(), rows[at].1.clone()).found(found)
                    })
                    .collect();
                let _ = lines(&items, list.at(), 100, 40);
            }
            let frame = start.elapsed() / 20;
            let start = std::time::Instant::now();
            for _ in 0..20 {
                list.down();
                let _ = list.shown();
                let _ = list.at();
            }
            let arrow = start.elapsed() / 20;
            list.narrow("ta".into());
            let _ = list.shown();
            let start = std::time::Instant::now();
            for _ in 0..20 {
                list.down();
                let _ = list.shown();
                let _ = list.at();
            }
            let narrowed = start.elapsed() / 20;
            list.narrow(String::new());
            let _ = list.shown();
            let word = "p1.task-12";
            let start = std::time::Instant::now();
            for end in 1..=word.len() {
                list.narrow(word[..end].into());
                let _ = list.shown();
            }
            let typed = start.elapsed() / word.len() as u32;
            eprintln!(
                "{count:>6} rows: frame {frame:?}, arrow {arrow:?}, arrow narrowed {narrowed:?}, each letter of {word:?} {typed:?}"
            );
        }
    }

    #[test]
    fn name_ties_keep_marks_while_better_about_clears_them_and_picks_rank_within_tier() {
        let rows = vec![
            ("alpha".to_owned(), "alpha".to_owned()),
            ("beta-item".to_owned(), "alpha".to_owned()),
            ("alpha-two".to_owned(), String::new()),
            ("alpha-one".to_owned(), String::new()),
        ];
        let mut picks = crate::fuzzy::Picks::default();
        picks.pick_now("alpha-one");
        let mut list = Picker::new(rows, 0).weighed(picks);
        list.narrow("alpha".into());
        let shown = list.shown();
        // Row 0 ("alpha" whole name) beats row 1 (whole about) on index, keeping marks.
        assert_eq!(shown[0], (0, vec![0, 1, 2, 3, 4]));
        // Row 1 matched whole in `about` (no name match): marks cleared.
        assert_eq!(shown[1], (1, vec![]));
        // Row 3 outranks row 2 within Tier::Start because of Picks weight.
        assert_eq!(shown[2], (3, vec![0, 1, 2, 3, 4]));
        assert_eq!(shown[3], (2, vec![0, 1, 2, 3, 4]));
    }
}
