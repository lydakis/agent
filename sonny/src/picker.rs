//! A list picked with the arrow keys, drawn in place under the lines
//! before it, as Codex and Claude Code ask their first-run questions, in
//! the look and words of the window's lists ([`crate::list`]): rows
//! `list::INDENT` in, the pick reversed from its name to a column past its
//! last word, the rest muted after the name. Enter takes the picked row,
//! typing narrows the rows as every list does ([`crate::fuzzy`]), Esc or
//! Ctrl+C cancels. Once picked, the list folds into one line naming the
//! pick. A step of setup ([`Ask`]) may also say a muted phrase beside its
//! title, a muted line under its rows, take typing on a composer row, and
//! go back a step with Esc.
use ratatui::crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    terminal::{disable_raw_mode, enable_raw_mode},
};
use std::io::Write;
use unicode_width::UnicodeWidthStr;

#[derive(Clone)]
pub struct Row {
    pub label: String,
    /// Muted after the label.
    pub detail: String,
    /// A word after the detail, as `found`, muted as it is.
    pub badge: Option<String>,
    /// Picked, it goes back a step as Esc does: `Go back`.
    pub back: bool,
}

impl Row {
    pub fn new(label: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            label: shown(label.into()),
            detail: shown(detail.into()),
            badge: None,
            back: false,
        }
    }

    pub fn badge(mut self, badge: impl Into<String>) -> Self {
        self.badge = Some(shown(badge.into()));
        self
    }

    pub fn back(mut self) -> Self {
        self.back = true;
        self
    }
}

/// `text` as a row shows it: each character a terminal acts on rather
/// than shows (a control, a bidirectional override) escaped, so what a
/// row read from a file names can't hide or restyle what is picked.
pub(crate) fn shown(text: String) -> String {
    let acted_on = |c: char| {
        c.is_control()
            || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    if !text.chars().any(acted_on) {
        return text;
    }
    text.chars()
        .flat_map(|c| match acted_on(c) {
            true => c.escape_default().collect::<Vec<_>>(),
            false => vec![c],
        })
        .collect()
}

/// What the person picked: a row's index, or with `typed` allowed, what
/// they typed when it narrowed the rows to none; in a step that has one
/// before it, to go back to that one.
#[derive(Debug, PartialEq)]
pub enum Picked {
    Row(usize),
    Typed(String),
    Back,
}

/// What a pick asks: its title and first marked row, and for a step of
/// setup what more it says and what its keys do. [`Ask::new`] is a plain
/// list, `enter choose` and `esc close`.
pub struct Ask<'a> {
    pub title: &'a str,
    pub marked: usize,
    /// Text that narrows the rows to none is itself the answer.
    pub typed: bool,
    /// Muted, two columns after the title: `lab/alpine is not listed`.
    pub aside: Option<String>,
    /// Lines between the title and the rows, each with whether it is
    /// muted.
    pub above: Vec<(String, bool)>,
    /// One muted line under the rows.
    pub below: Option<String>,
    /// Typing goes on a composer row under the rows, `›` in the first
    /// column, which says this, muted, until something is typed.
    pub prompt: Option<&'a str>,
    /// What `enter` and `esc` say on the key line.
    pub enter: &'a str,
    pub esc: String,
    /// Esc goes back a step, [`Picked::Back`], rather than cancelling.
    pub back: bool,
    /// Whether typed text can be the answer. Where it can't, why is said
    /// on the muted row after a red `✗`, and Enter does nothing.
    pub check: Option<&'a Check<'a>>,
}

/// Whether typed text can be the answer, and why not.
pub type Check<'a> = dyn Fn(&str) -> Result<(), String> + 'a;

impl<'a> Ask<'a> {
    pub fn new(title: &'a str) -> Self {
        Self {
            title,
            marked: 0,
            typed: false,
            aside: None,
            above: Vec::new(),
            below: None,
            prompt: None,
            enter: "choose",
            esc: "close".into(),
            back: false,
            check: None,
        }
    }

    /// A step after the first: Esc says `back` and goes back.
    pub fn back(mut self) -> Self {
        self.back = true;
        self.esc = "back".into();
        self
    }
}

/// Rows drawn at most at once, fewer in a shorter terminal; the marked
/// row scrolls the rest into view.
const SHOWN: usize = 10;

const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const REVERSED: &str = "\x1b[7m";
const RESET: &str = "\x1b[0m";
const FAILED: &str = "\x1b[31m";

/// Asks `title` over `rows` with `marked` first marked. With `typed`,
/// text that narrows the rows to none is itself the answer.
pub fn pick(title: &str, rows: &[Row], marked: usize, typed: bool) -> Result<Picked, String> {
    ask(
        &Ask {
            marked,
            typed,
            ..Ask::new(title)
        },
        rows,
    )
}

/// Asks what `asked` says over `rows`.
pub fn ask(asked: &Ask, rows: &[Row]) -> Result<Picked, String> {
    let mut list = List::new(asked.marked, asked.typed, asked.back);
    enable_raw_mode().map_err(|e| e.to_string())?;
    let mut drawn = 0;
    let picked = loop {
        drawn = draw(asked, rows, &mut list, Hint::Pick, drawn);
        let done = match event::read() {
            Ok(Event::Key(key)) if key.kind != KeyEventKind::Release => {
                list.key(key.code, key.modifiers, rows)
            }
            Ok(Event::Paste(text)) => {
                list.type_in(&text);
                None
            }
            Ok(_) => None,
            Err(error) => Some(Err(error.to_string())),
        };
        match done {
            Some(Ok(Picked::Typed(text))) if let Some(check) = asked.check => match check(&text) {
                Ok(()) => break Ok(Picked::Typed(text)),
                Err(error) => list.error = Some(error),
            },
            Some(Ok(Picked::Row(index))) if rows[index].back => break Ok(Picked::Back),
            Some(done) => break done,
            None => {}
        }
    };
    let _ = disable_raw_mode();
    // The list folds into the question and its answer; going back, the
    // step before's folded line goes too, as that step is asked again.
    let back = usize::from(picked == Ok(Picked::Back));
    print!("\x1b[{}F\x1b[J", drawn + back);
    let answer = match &picked {
        Ok(Picked::Row(index)) => Some(rows[*index].label.clone()),
        Ok(Picked::Typed(text)) => Some(shown(text.clone())),
        _ => None,
    };
    if let Some(answer) = answer {
        let columns = crate::term::size().map_or(80, |s| s.columns as usize);
        println!("{}", folded(asked.title, &answer, columns));
    }
    let _ = std::io::stdout().flush();
    picked
}

/// The one line a pick folds into, cut to the terminal's width so going
/// back a step always takes exactly one row with it.
fn folded(title: &str, answer: &str, columns: usize) -> String {
    let line = clip(&format!("{title} {answer}"), columns.saturating_sub(1));
    let at = title.len().min(line.len());
    let at = if line.is_char_boundary(at) {
        at
    } else {
        line.len()
    };
    let (title, answer) = line.split_at(at);
    format!("{BOLD}{title}{RESET}{answer}")
}

/// Asks `title` over `rows`, each ticked or not as `ticked` says, Space
/// ticking the marked one; the rows ticked when Enter is pressed.
pub fn pick_many(title: &str, rows: &[Row], mut ticked: Vec<bool>) -> Result<Vec<usize>, String> {
    let mut list = List::new(0, false, false);
    let asked = Ask::new(title);
    let shown = |ticked: &[bool]| -> Vec<Row> {
        (rows.iter().zip(ticked))
            .map(|(row, on)| Row {
                label: format!("{} {}", if *on { "[x]" } else { "[ ]" }, row.label),
                ..row.clone()
            })
            .collect()
    };
    enable_raw_mode().map_err(|e| e.to_string())?;
    let mut drawn = 0;
    let picked = loop {
        drawn = draw(&asked, &shown(&ticked), &mut list, Hint::Tick, drawn);
        match event::read() {
            Ok(Event::Key(key)) if key.kind != KeyEventKind::Release => match key.code {
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    break Err("setup cancelled".to_owned());
                }
                KeyCode::Esc => break Ok(Vec::new()),
                KeyCode::Up => list.marked = list.marked.saturating_sub(1),
                KeyCode::Down if list.marked + 1 < rows.len() => list.marked += 1,
                KeyCode::Char(' ') => ticked[list.marked] = !ticked[list.marked],
                KeyCode::Char('a') => {
                    let all = !ticked.iter().all(|on| *on);
                    ticked.iter_mut().for_each(|on| *on = all);
                }
                KeyCode::Enter => {
                    break Ok((0..rows.len()).filter(|&index| ticked[index]).collect());
                }
                _ => {}
            },
            Ok(_) => {}
            Err(error) => break Err(error.to_string()),
        }
    };
    let _ = disable_raw_mode();
    print!("\x1b[{drawn}F\x1b[J");
    if let Ok(picked) = &picked {
        let names: Vec<&str> = picked
            .iter()
            .map(|&index| rows[index].label.as_str())
            .collect();
        let answer = match names.is_empty() {
            true => "none".to_owned(),
            false => names.join(", "),
        };
        println!("{BOLD}{title}{RESET} {answer}");
    }
    let _ = std::io::stdout().flush();
    picked
}

/// The keys a list's last line names.
#[derive(Clone, Copy)]
enum Hint {
    Pick,
    Tick,
}

struct List {
    filter: String,
    /// The row marked first, marked again once nothing is typed.
    start: usize,
    /// The marked row's place among those shown.
    marked: usize,
    /// The first of those shown that is drawn.
    top: usize,
    /// What is typed can be the answer, so only rows that hold it as typed
    /// are shown: a new name is not taken for a row that only has its
    /// letters scattered in order.
    typed: bool,
    /// Esc goes back a step.
    back: bool,
    /// Why what was typed can't be the answer, until it changes.
    error: Option<String>,
}

impl List {
    fn new(marked: usize, typed: bool, back: bool) -> Self {
        Self {
            filter: String::new(),
            start: marked,
            marked,
            top: 0,
            typed,
            back,
            error: None,
        }
    }

    // A slash makes a typed answer literal. In particular, PROVIDER/MODEL
    // never picks another model whose id starts with it.
    fn literal(&self) -> bool {
        self.typed && self.filter.contains('/')
    }

    /// The rows the filter leaves, best first, by their label or detail.
    fn shown(&self, rows: &[Row]) -> Vec<usize> {
        use crate::fuzzy::{Tier, better, find, order};
        if self.literal() {
            return Vec::new();
        }
        let found = (rows.iter()).map(|row| {
            better(
                find(&row.label, &self.filter),
                find(&row.detail, &self.filter),
            )
        });
        (order(found, |_| 0.0).into_iter())
            .filter(|(_, found)| !self.typed || found.tier != Tier::Letters || found.together())
            .map(|(index, _)| index)
            .collect()
    }

    fn type_in(&mut self, text: &str) {
        // A pasted line's own newline is not text; a typed space is.
        self.filter.push_str(text.trim_matches(['\r', '\n']));
        self.marked = 0;
        self.top = 0;
        self.error = None;
    }

    /// The pick a key makes, or none while the list stays open.
    fn key(
        &mut self,
        code: KeyCode,
        modifiers: KeyModifiers,
        rows: &[Row],
    ) -> Option<Result<Picked, String>> {
        let shown = self.shown(rows);
        let typed = self.typed;
        match code {
            KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => {
                return Some(Err("setup cancelled".into()));
            }
            // Where there are rows, Esc drops what was typed first; where
            // the step is only what is typed, it leaves at once.
            KeyCode::Esc if self.filter.is_empty() || rows.is_empty() => {
                return Some(match self.back {
                    true => Ok(Picked::Back),
                    false => Err("setup cancelled".into()),
                });
            }
            KeyCode::Esc => self.type_over(String::new()),
            KeyCode::Up => self.marked = self.marked.saturating_sub(1),
            KeyCode::Down if self.marked + 1 < shown.len() => self.marked += 1,
            KeyCode::Enter => {
                return match shown.get(self.marked) {
                    Some(&index) => Some(Ok(Picked::Row(index))),
                    None if typed && !self.filter.is_empty() => {
                        Some(Ok(Picked::Typed(self.filter.clone())))
                    }
                    None => None,
                };
            }
            KeyCode::Backspace => {
                let mut filter = self.filter.clone();
                filter.pop();
                self.type_over(filter);
            }
            KeyCode::Char(c) => self.type_in(&c.to_string()),
            _ => {}
        }
        None
    }

    fn type_over(&mut self, filter: String) {
        self.marked = match filter.is_empty() {
            true => self.start,
            false => 0,
        };
        self.filter = filter;
        self.top = 0;
        self.error = None;
    }
}

/// Draws the list over the `drawn` lines it drew before; how many it drew.
fn draw(asked: &Ask, rows: &[Row], list: &mut List, hint: Hint, drawn: usize) -> usize {
    let (columns, height) =
        crate::term::size().map_or((80, 24), |s| (s.columns as usize, s.rows as usize));
    let lines = frame(
        asked,
        rows,
        list,
        hint,
        columns,
        height,
        crate::look::no_color(),
    );
    let mut out = String::new();
    if drawn > 0 {
        out.push_str(&format!("\x1b[{drawn}F"));
    }
    out.push_str("\x1b[J");
    out.push_str(&lines.join("\r\n"));
    out.push_str("\r\n");
    print!("{out}");
    let _ = std::io::stdout().flush();
    lines.len()
}

/// The lines of the list in a terminal of `columns` by `height`: the
/// title, what is said above the rows, the rows, the muted line under
/// them, the composer row and the keys.
fn frame(
    asked: &Ask,
    rows: &[Row],
    list: &mut List,
    hint: Hint,
    columns: usize,
    height: usize,
    no_color: bool,
) -> Vec<String> {
    let shown = list.shown(rows);
    let room = columns.saturating_sub(1);
    let below = match (&list.error, &asked.below) {
        (Some(error), _) => {
            let mark = match no_color {
                true => "✗".to_owned(),
                false => format!("{FAILED}✗{RESET}"),
            };
            Some(format!(
                "{mark} {DIM}{}{RESET}",
                crate::title::cut(&self::shown(error.clone()), room.saturating_sub(2))
            ))
        }
        (None, Some(below)) => Some(format!("{DIM}{}{RESET}", crate::title::cut(below, room))),
        (None, None) => None,
    };
    // Lines that wrapped or scrolled off the top would throw off the
    // count redrawing goes back by, so the list fits the terminal: every
    // line cut to its width, and rows enough for its height with the
    // other lines and the line after them.
    let others =
        3 + asked.above.len() + usize::from(below.is_some()) + usize::from(asked.prompt.is_some());
    let fit = SHOWN.min(height.saturating_sub(others)).max(1);
    if list.marked < list.top {
        list.top = list.marked;
    } else if list.marked >= list.top + fit {
        list.top = list.marked + 1 - fit;
    }
    // Typed where there is no composer row, after the title.
    let typed = match asked.prompt {
        Some(_) => String::new(),
        None => format!(" {}", list.filter),
    };
    let asked_line = clip(&self::shown(format!("{}{typed}", asked.title)), room);
    let at = asked.title.len().min(asked_line.len());
    let at = if asked_line.is_char_boundary(at) {
        at
    } else {
        asked_line.len()
    };
    let (title, filter) = asked_line.split_at(at);
    let mut head = format!("{BOLD}{title}{RESET}{filter}");
    let left = room.saturating_sub(asked_line.width() + 2);
    if let Some(aside) = &asked.aside
        && left > 1
    {
        head.push_str(&format!("  {DIM}{}{RESET}", crate::title::cut(aside, left)));
    }
    let mut lines = vec![head];
    lines.extend(asked.above.iter().map(|(line, muted)| {
        let line = crate::title::cut(line, room);
        match muted {
            true => format!("{DIM}{line}{RESET}"),
            false => line,
        }
    }));
    let width = shown
        .iter()
        .map(|&index| rows[index].label.width())
        .max()
        .unwrap_or(0)
        .min(columns.saturating_sub(crate::list::INDENT + 1));
    for (place, &index) in shown.iter().enumerate().skip(list.top).take(fit) {
        lines.push(row_line(&rows[index], width, columns, place == list.marked));
    }
    lines.extend(below);
    if let Some(prompt) = asked.prompt {
        let indent = " ".repeat(crate::list::INDENT - 1);
        let words = match list.filter.is_empty() {
            true => format!(
                "{DIM}{}{RESET}",
                clip(prompt, room.saturating_sub(crate::list::INDENT))
            ),
            false => clip(
                &self::shown(list.filter.clone()),
                room.saturating_sub(crate::list::INDENT),
            ),
        };
        lines.push(format!("›{indent}{words}"));
    }
    let hidden = shown.len().saturating_sub(list.top + fit);
    let more = match hidden {
        0 => String::new(),
        n => format!("{n} more · "),
    };
    let (enter, esc) = (asked.enter, &asked.esc);
    let hint = match (hint, shown.is_empty()) {
        (Hint::Tick, _) => {
            format!("{more}↑↓ pick · space tick · a all · enter choose · esc close")
        }
        (Hint::Pick, true) if rows.is_empty() => format!("enter {enter} · esc {esc}"),
        (Hint::Pick, true) if list.literal() => {
            format!("enter {enter} what you typed · esc {esc}")
        }
        (Hint::Pick, true) if list.typed => {
            format!("nothing listed matches · enter {enter} what you typed · esc {esc}")
        }
        (Hint::Pick, true) => format!("nothing matches · ⌫ widen · esc {esc}"),
        (Hint::Pick, false) => format!("{more}↑↓ pick · enter {enter} · esc {esc}"),
    };
    // Too long, pairs give way as every line of keys does; `esc` stays.
    let hint = crate::hint::fit(&hint, room);
    lines.push(format!("{DIM}{}{RESET}", clip(&hint, room)));
    lines
}

/// One row, `width` its label's column, `columns` the terminal's: the
/// label `list::INDENT` in, then its detail and badge, muted, the badge
/// going first where there is no room and then the detail cut at a word;
/// picked, the
/// band reversed from the label to a column past its last word, in the
/// text's own weight, as the window's lists draw their pick.
fn row_line(row: &Row, width: usize, columns: usize, picked: bool) -> String {
    let indent = " ".repeat(crate::list::INDENT);
    let label = clip(&row.label, width);
    let pad = " ".repeat(width.saturating_sub(label.width()));
    // What fits after the indent and the label, the last column left
    // free: the detail and the badge, or the detail alone, cut at a word.
    let mut room = columns.saturating_sub(crate::list::INDENT + 1 + width);
    let detail_width = match row.detail.is_empty() {
        true => 0,
        false => row.detail.width() + 2,
    };
    let badge = match row.badge.as_deref() {
        Some(badge) if detail_width + badge.width() + 2 <= room => {
            room -= badge.width() + 2;
            format!("  {badge}")
        }
        _ => String::new(),
    };
    let detail = match room > 2 && !row.detail.is_empty() {
        true => format!("  {}", crate::title::cut(&row.detail, room - 2)),
        false => String::new(),
    };
    match picked {
        true => format!("{indent}{REVERSED}{label}{pad}{detail}{badge} {RESET}"),
        false => format!("{indent}{label}{pad}{DIM}{detail}{badge}{RESET}"),
    }
}

/// `text` in at most `room` columns, cut with an ellipsis: a wide
/// character takes two, so a line never wraps past the row it is counted as.
fn clip(text: &str, room: usize) -> String {
    if text.width() <= room {
        return text.to_owned();
    }
    if room == 0 {
        return String::new();
    }
    let mut kept = String::new();
    let mut used = 0;
    for c in text.chars() {
        let wide = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if used + wide + 1 > room {
            break;
        }
        used += wide;
        kept.push(c);
    }
    format!("{kept}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows() -> Vec<Row> {
        vec![
            Row::new("anthropic/claude-a", "Claude Opus"),
            Row::new("anthropic/claude-b", "Claude Haiku"),
            Row::new("openai/gpt-x", ""),
        ]
    }

    #[test]
    fn a_row_is_drawn_as_the_windows_lists_draw_theirs() {
        let row = Row::new("Claude Opus", "anthropic/claude-a").badge("recommended");
        // In by the list's indent, the rest muted; no truecolor, no `›`.
        assert_eq!(
            row_line(&row, 12, 80, false),
            "  Claude Opus \x1b[2m  anthropic/claude-a  recommended\x1b[0m"
        );
        // Picked: reversed from the name to a column past its last word.
        assert_eq!(
            row_line(&row, 12, 80, true),
            "  \x1b[7mClaude Opus   anthropic/claude-a  recommended \x1b[0m"
        );
        // A narrow terminal drops the badge, then cuts the detail, at a
        // word where it has one.
        assert_eq!(
            row_line(&row, 12, 26, false),
            "  Claude Opus \x1b[2m  anthropi\u{2026}\x1b[0m"
        );
        let row = Row::new("One workspace", "a superlead for your projects").badge("recommended");
        assert_eq!(
            row_line(&row, 16, 40, false),
            "  One workspace   \x1b[2m  a superlead for…\x1b[0m"
        );
    }

    /// The lines `frame` draws, without their styles.
    fn plain(lines: &[String]) -> Vec<String> {
        let unstyled = |line: &String| {
            let mut out = String::new();
            let mut parts = line.split('\x1b');
            out.push_str(parts.next().unwrap_or_default());
            for part in parts {
                out.push_str(part.split_once('m').map_or("", |(_, rest)| rest));
            }
            out
        };
        lines.iter().map(unstyled).collect()
    }

    #[test]
    fn a_step_says_one_thing_and_its_keys_say_what_they_do() {
        let check = |text: &str| match text {
            "~/Code" => Ok(()),
            _ => Err(format!("{text} is not there")),
        };
        let asked = Ask {
            typed: true,
            below: Some("the folder that holds your projects".into()),
            enter: "next",
            check: Some(&check),
            ..Ask::new("Projects folder").back()
        };
        let mut list = List::new(0, true, true);
        list.type_over("~/Code".into());
        let draw = |list: &mut List| plain(&frame(&asked, &[], list, Hint::Pick, 60, 24, false));
        assert_eq!(
            draw(&mut list),
            [
                "Projects folder ~/Code",
                "the folder that holds your projects",
                "enter next · esc back",
            ]
        );
        // Refused, the muted row says why after a red ✗, until typing.
        list.error = Some("~/Cod is not there".into());
        let lines = frame(&asked, &[], &mut list, Hint::Pick, 60, 24, false);
        assert_eq!(
            lines[1],
            "\x1b[31m✗\x1b[0m \x1b[2m~/Cod is not there\x1b[0m"
        );
        let lines = frame(&asked, &[], &mut list, Hint::Pick, 60, 24, true);
        assert_eq!(lines[1], "✗ \x1b[2m~/Cod is not there\x1b[0m");
        list.type_in("e");
        assert_eq!(draw(&mut list)[1], "the folder that holds your projects");
    }

    #[test]
    fn a_saved_model_not_listed_is_a_phrase_beside_the_title() {
        let rows = [
            Row::new("lab/ridge", "").badge("recommended"),
            Row::new("lab/quartz", ""),
            Row::new("Read the list again", ""),
        ];
        let asked = Ask {
            typed: true,
            marked: 2,
            aside: Some("lab/alpine is not listed".into()),
            prompt: Some("type to narrow, or PROVIDER/MODEL"),
            esc: "keep lab/alpine".into(),
            ..Ask::new("Default model")
        };
        let mut list = List::new(2, true, false);
        let draw = |list: &mut List, columns| {
            plain(&frame(&asked, &rows, list, Hint::Pick, columns, 24, false))
        };
        assert_eq!(
            draw(&mut list, 60),
            [
                "Default model  lab/alpine is not listed",
                "  lab/ridge            recommended",
                "  lab/quartz         ",
                "  Read the list again ",
                "› type to narrow, or PROVIDER/MODEL",
                "↑↓ pick · enter choose · esc keep lab/alpine",
            ]
        );
        // What is typed goes on the composer row.
        list.type_over("quartz".into());
        let lines = draw(&mut list, 60);
        assert_eq!(
            lines[1..],
            [
                "  lab/quartz ",
                "› quartz",
                "↑↓ pick · enter choose · esc keep lab/alpine"
            ]
        );
        list.type_over("lab/q".into());
        let lines = draw(&mut list, 60);
        assert_eq!(
            lines[1..],
            [
                "› lab/q",
                "enter choose what you typed · esc keep lab/alpine"
            ]
        );
        // Cleared, the row marked first is marked again.
        list.type_over(String::new());
        assert_eq!(list.marked, 2);
        // Narrow, the phrase is cut at a word, then goes.
        assert_eq!(draw(&mut list, 32)[0], "Default model  lab/alpine is…");
        assert_eq!(draw(&mut list, 17)[0], "Default model");
        // Each line said above the rows is one row, cut to the width.
        let asked = Ask {
            above: vec![
                ("No agent models are listed.".into(), false),
                ("type PROVIDER/MODEL, or read the list again".into(), true),
            ],
            ..Ask::new("Default model")
        };
        let lines = plain(&frame(
            &asked,
            &[],
            &mut List::new(0, true, false),
            Hint::Pick,
            30,
            24,
            false,
        ));
        assert_eq!(
            lines[1..3],
            [
                "No agent models are listed.",
                "type PROVIDER/MODEL, or read…"
            ]
        );
    }

    #[test]
    fn a_folded_answer_is_one_row() {
        let answer = "~/Code/a-projects-folder-with-a-long-name";
        let line = plain(&[folded("Projects folder", answer, 44)]).remove(0);
        assert_eq!(line, "Projects folder ~/Code/a-projects-folder-w…");
        assert_eq!(line.chars().count(), 43);
        assert_eq!(
            folded("Projects folder", "~/Code", 44),
            "\x1b[1mProjects folder\x1b[0m ~/Code"
        );
    }

    #[test]
    fn a_wide_title_is_cut_by_its_columns() {
        let title = "Start in ~/项目项目项目项目项目项目项目项目项目项目?";
        let rows = [
            Row::new("Create the lead", ""),
            Row::new("Go back", "").back(),
        ];
        let lines = plain(&frame(
            &Ask::new(title).back(),
            &rows,
            &mut List::new(0, false, true),
            Hint::Pick,
            44,
            24,
            false,
        ));
        assert!(lines.iter().all(|line| line.width() <= 43), "{lines:?}");
        assert_eq!(lines[0], "Start in ~/项目项目项目项目项目项目项目项…");
        let line = plain(&[folded(title, "Create the lead", 44)]).remove(0);
        assert!(line.width() <= 43, "{line}");
    }

    #[test]
    fn clipped_text_fits_its_room() {
        assert_eq!(clip("项目项目", 5), "项目…");
        assert_eq!(clip("bedrock/global.anthropic.claude", 10), "bedrock/g…");
        assert_eq!(clip("short", 10), "short");
        assert_eq!(clip("anything", 0), "");
    }

    #[test]
    fn a_typed_id_is_not_a_prefix_of_another_pick() {
        let rows = [Row::new("lab/alpine-pro", "")];
        let mut list = List::new(0, true, false);
        list.type_over("alpine".into());
        assert_eq!(list.shown(&rows), [0]);
        list.type_over("lab/alpine".into());
        assert!(list.shown(&rows).is_empty());
        assert_eq!(
            list.key(KeyCode::Enter, KeyModifiers::NONE, &rows),
            Some(Ok(Picked::Typed("lab/alpine".into())))
        );
    }

    #[test]
    fn arrows_move_typing_narrows_and_enter_picks() {
        let rows = rows();
        let none = KeyModifiers::NONE;
        let mut list = List::new(0, false, false);
        assert_eq!(list.key(KeyCode::Down, none, &rows), None);
        assert_eq!(list.key(KeyCode::Down, none, &rows), None);
        // The last row stays marked past the end.
        assert_eq!(list.key(KeyCode::Down, none, &rows), None);
        assert_eq!(
            list.key(KeyCode::Enter, none, &rows),
            Some(Ok(Picked::Row(2)))
        );
        for c in "claude haiku".chars() {
            list.key(KeyCode::Char(c), none, &rows);
        }
        assert_eq!(list.shown(&rows), vec![1]);
        assert_eq!(
            list.key(KeyCode::Enter, none, &rows),
            Some(Ok(Picked::Row(1)))
        );
        // Text that matches nothing is the answer only where typing is.
        list.type_over("bedrock/unlisted".into());
        assert_eq!(list.key(KeyCode::Enter, none, &rows), None);
        list.typed = true;
        assert_eq!(
            list.key(KeyCode::Enter, none, &rows),
            Some(Ok(Picked::Typed("bedrock/unlisted".into())))
        );
        // Esc clears the text first, then cancels.
        assert_eq!(list.key(KeyCode::Esc, none, &rows), None);
        assert!(list.filter.is_empty());
        assert!(matches!(list.key(KeyCode::Esc, none, &rows), Some(Err(_))));
        // A later step goes back instead, and where the step is only what
        // is typed, at once.
        list.back = true;
        assert_eq!(list.key(KeyCode::Esc, none, &rows), Some(Ok(Picked::Back)));
        list.type_over("~/Code".into());
        assert_eq!(list.key(KeyCode::Esc, none, &[]), Some(Ok(Picked::Back)));
    }
}
