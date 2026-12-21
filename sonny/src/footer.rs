//! The row under the composer: on the left what the person is talking to
//! and where, on the right what wants their attention. Each item comes
//! in forms from long to short, and when the row is too long the next
//! step of [`LADDER`] takes an item to its next form, as Powerline drops
//! its lowest-priority segments first: words before marks, marks before
//! whole items, and what needs the person never.
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use std::ops::Range;
use unicode_width::UnicodeWidthStr;

/// Where an item sits, in its side's order; the left side first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Slot {
    /// `/voice`'s state while it is on: never goes, as an open
    /// microphone is always said.
    Voice,
    /// `/listen`'s reading, or auto on: never goes, as what is heard is
    /// always said; only its count of answers waiting goes, first.
    Listen,
    /// The permissions mode, when not Auto.
    Access,
    /// The model with its effort, boost and speed.
    Model,
    /// What waits for the turn to end.
    Pending,
    /// The profile, when not the seat's own.
    Profile,
    /// The folder and its branch.
    Place,
    /// A side chat, said for as long as it is open.
    Side,
    /// What the pane shows while the window has room for one of the two
    /// and the conversation has it: the way over to it, a click away.
    Folded,
    Needs,
    Failed,
    Working,
    /// The agents at rest: the first to go.
    Idle,
    /// What needs the person in the other projects, drawn `← ? N`: the
    /// arrow to **Projects** and the count, one item.
    Elsewhere,
    /// Auto update: a new release ready or out, or a failure.
    Update,
    /// The context while under half of it is used: good to know.
    RoomyContext,
    /// The context once half of it is used: it never goes.
    LowContext,
}

impl Slot {
    fn left(self) -> bool {
        self <= Slot::Place
    }
}

/// The order things give way: each step takes that item to its next
/// form, and a step for an item absent or at its last form is passed.
const LADDER: [Slot; 16] = [
    Slot::Listen,
    Slot::Idle,
    Slot::Update,
    Slot::Folded,
    Slot::Access,
    Slot::Place,
    Slot::RoomyContext,
    Slot::Update,
    Slot::Place,
    Slot::LowContext,
    Slot::Place,
    Slot::Profile,
    Slot::Model,
    Slot::Working,
    Slot::Elsewhere,
    Slot::Pending,
];

/// One item: its forms from long to short, an empty one for gone; and
/// what a click on it opens, as a button link names it.
pub struct Item {
    pub slot: Slot,
    pub forms: Vec<Vec<Span<'static>>>,
    pub opens: Option<&'static str>,
}

impl Item {
    pub fn new(slot: Slot, forms: Vec<Vec<Span<'static>>>) -> Self {
        Item {
            slot,
            forms,
            opens: None,
        }
    }

    pub fn opens(mut self, link: &'static str) -> Self {
        self.opens = Some(link);
        self
    }
}

/// A count as the state table writes it: its mark in its hue, then the
/// number, no word (the marks differ, so they read without color);
/// gone last when `goes`.
pub fn count(mark: Span<'static>, n: usize, goes: bool) -> Vec<Vec<Span<'static>>> {
    let mut forms = vec![vec![mark, Span::raw(format!(" {n}")).dim()]];
    if goes {
        forms.push(Vec::new());
    }
    forms
}

/// A cell drawn already on a beat, as [`beat`] makes a span: a card's
/// mark brought into view beats as the footer's `?` does.
pub fn beat_cell(cell: &mut ratatui::buffer::Cell) {
    let color = match cell.fg {
        Color::Reset => Color::Yellow,
        color => color,
    };
    cell.set_style(
        Style::new()
            .fg(color)
            .add_modifier(Modifier::REVERSED | Modifier::BOLD),
    );
}

/// A span of a count on a beat of its pulse: reversed in its hue, as
/// wide as at rest so nothing beside it moves.
pub fn beat(span: &mut Span<'static>) {
    let color = span.style.fg.unwrap_or(Color::Yellow);
    span.style = Style::new()
        .fg(color)
        .add_modifier(Modifier::REVERSED | Modifier::BOLD);
}

/// A folder as fish's prompt shortens it: each part but the last to its
/// first character, a dot kept with the one after it.
pub fn fish(folder: &str) -> String {
    let parts: Vec<&str> = folder.split('/').collect();
    let last = parts.len().saturating_sub(1);
    (parts.iter().enumerate())
        .map(
            |(i, part)| match i == last || part.is_empty() || *part == "~" {
                true => (*part).to_owned(),
                false => {
                    let n = if part.starts_with('.') { 2 } else { 1 };
                    part.chars().take(n).collect()
                }
            },
        )
        .collect::<Vec<_>>()
        .join("/")
}

/// The last part of a folder, what tells it apart.
pub fn base(folder: &str) -> &str {
    match folder.trim_end_matches('/').rsplit('/').next() {
        Some(last) if !last.is_empty() => last,
        _ => folder,
    }
}

fn width(spans: &[Span]) -> usize {
    spans.iter().map(|span| span.content.width()).sum()
}

/// The row at `width`, the conversation's: from its first column, under
/// the `›` and a reply's `•`, to where its words end, and the columns
/// each item with somewhere to open covers, with what it opens.
pub fn lay(mut items: Vec<Item>, width: usize) -> (Line<'static>, Vec<(Range<u16>, &'static str)>) {
    items.sort_by_key(|item| item.slot);
    let mut at = vec![0; items.len()];
    let room = width;
    let mut steps = LADDER.iter();
    loop {
        let (left, right) = sides(&items, &at);
        let used = self::width(&left) + self::width(&right) + if right.is_empty() { 0 } else { 2 };
        if used <= room {
            break;
        }
        let Some(step) = steps.next() else { break };
        if let Some(i) = items.iter().position(|item| item.slot == *step)
            && at[i] + 1 < items[i].forms.len()
        {
            at[i] += 1;
        }
    }
    let (left, right) = sides(&items, &at);
    let fill = room
        .saturating_sub(self::width(&left) + self::width(&right))
        .max(match right.is_empty() {
            true => 0,
            false => 2,
        });
    // Where each linked item lands: one on the left ends where the left
    // laid up to it ends.
    let mut opens = Vec::new();
    for (i, item) in items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.slot.left())
    {
        let shown = &item.forms[at[i]];
        if let Some(link) = item.opens.filter(|_| !shown.is_empty()) {
            let end = self::width(&sides(&items[..=i], &at[..=i]).0);
            opens.push(((end - self::width(shown)) as u16..end as u16, link));
        }
    }
    let mut spans = left;
    spans.push(Span::raw(" ".repeat(fill)));
    // Each on the right, counted as the spans are laid.
    let mut column = self::width(&spans);
    let mut first = true;
    for (item, form) in items.iter().zip(&at).filter(|(item, _)| !item.slot.left()) {
        let shown = &item.forms[*form];
        if shown.is_empty() {
            continue;
        }
        if !first {
            spans.push(Span::raw("  "));
            column += 2;
        }
        first = false;
        let w = self::width(shown);
        if let Some(link) = item.opens {
            opens.push((column as u16..(column + w) as u16, link));
        }
        column += w;
        spans.extend(shown.iter().cloned());
    }
    (Line::from(spans), opens)
}

/// The left side, its items between ` · `, a mark alone followed by a
/// space only; and the right, its items starting with their own marks,
/// between two spaces.
fn sides(items: &[Item], at: &[usize]) -> (Vec<Span<'static>>, Vec<Span<'static>>) {
    let (mut left, mut right) = (Vec::new(), Vec::new());
    let mut lone_mark = false;
    for (item, form) in items.iter().zip(at) {
        let shown = &item.forms[*form];
        if shown.is_empty() {
            continue;
        }
        let side = if item.slot.left() {
            &mut left
        } else {
            &mut right
        };
        if !side.is_empty() {
            side.push(match (item.slot.left(), lone_mark) {
                (true, true) => Span::raw(" "),
                (true, false) => Span::raw(" · ").dim(),
                (false, _) => Span::raw("  "),
            });
        }
        lone_mark = item.slot == Slot::Access && *form + 1 == item.forms.len() && shown.len() == 1;
        side.extend(shown.iter().cloned());
    }
    (left, right)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(spans: &[Span]) -> String {
        spans.iter().map(|span| span.content.as_ref()).collect()
    }

    fn word(slot: Slot, forms: &[&str]) -> Item {
        let forms = forms
            .iter()
            .map(|form| match form.is_empty() {
                true => Vec::new(),
                false => vec![Span::raw(form.to_string()).dim()],
            })
            .collect();
        Item::new(slot, forms)
    }

    /// A busy lead, as on the proposal's mockups.
    fn busy() -> Vec<Item> {
        vec![
            Item::new(
                Slot::Access,
                vec![
                    vec![Span::raw("⏵⏵"), Span::raw(" full access").dim()],
                    vec![Span::raw("⏵⏵")],
                ],
            ),
            word(Slot::Model, &["GPT 6.1 Sol high", "GPT 6.1 Sol"]),
            word(
                Slot::Place,
                &[
                    "~/Developer/agent on main",
                    "~/D/agent on main",
                    "agent on main",
                    "",
                ],
            ),
            Item::new(
                Slot::Needs,
                count(crate::status::sign("needs you"), 1, false),
            )
            .opens("status"),
            Item::new(Slot::Failed, count(crate::status::sign("failed"), 1, false))
                .opens("background"),
            Item::new(
                Slot::Working,
                count(crate::status::sign("working"), 2, true),
            )
            .opens("status"),
            Item::new(Slot::Idle, count(crate::status::sign("idle"), 4, true)).opens("status"),
            Item::new(
                Slot::LowContext,
                vec![
                    vec![Span::raw("37%").fg(Color::Yellow), Span::raw(" left").dim()],
                    vec![Span::raw("37%").fg(Color::Yellow)],
                ],
            ),
        ]
    }

    fn row(items: Vec<Item>, columns: usize) -> String {
        text(&lay(items, columns).0.spans)
    }

    #[test]
    fn a_busy_row_gives_way_by_the_ladder_and_keeps_what_needs_you() {
        // The widths whose rows had these items when both ends were inset
        // two columns, four wider: the ladder's steps are the same.
        let rows: Vec<String> = [96, 76, 56, 40].map(|w| row(busy(), w)).into();
        // The counts are their marks and numbers alone, at every width.
        assert_eq!(
            rows[0].trim(),
            "⏵⏵ full access · GPT 6.1 Sol high · ~/Developer/agent on main       ? 1  ✗ 1  ● 2  ○ 4  37% left"
        );
        assert_eq!(
            rows[1].trim(),
            "⏵⏵ GPT 6.1 Sol high · ~/Developer/agent on main      ? 1  ✗ 1  ● 2  37% left"
        );
        assert_eq!(
            rows[2].trim(),
            "⏵⏵ GPT 6.1 Sol high · agent on main   ? 1  ✗ 1  ● 2  37%"
        );
        assert_eq!(rows[3].trim(), "⏵⏵ GPT 6.1 Sol high   ? 1  ✗ 1  ● 2  37%");
        for (row, w) in rows.iter().zip([96, 76, 56, 40]) {
            assert_eq!(row.width(), w, "{row}");
            // From the conversation's first column to its last.
            assert!(row.starts_with("⏵⏵") && !row.ends_with(' '), "{row}");
        }
    }

    #[test]
    fn elsewhere_gives_way_whole_after_idle_and_working_and_opens_projects() {
        let with_elsewhere = || {
            let mut items = busy();
            let mut forms = count(crate::status::sign("needs you"), 3, true);
            forms[0].insert(0, Span::raw("← ").dim());
            items.push(Item::new(Slot::Elsewhere, forms).opens("projects"));
            items
        };
        let rows: Vec<String> = [116, 96, 40, 34].map(|w| row(with_elsewhere(), w)).into();
        assert!(
            rows[0].ends_with("? 1  ✗ 1  ● 2  ○ 4  ← ? 3  37% left"),
            "{}",
            rows[0]
        );
        // The idle count goes first, then the working one, then it, whole.
        assert!(
            rows[1].ends_with("? 1  ✗ 1  ● 2  ← ? 3  37% left"),
            "{}",
            rows[1]
        );
        assert!(rows[2].ends_with("? 1  ✗ 1  ← ? 3  37%"), "{}", rows[2]);
        assert!(rows[3].ends_with("? 1  ✗ 1  37%"), "{}", rows[3]);
        for (row, w) in rows.iter().zip([116, 96, 40, 34]) {
            assert_eq!(row.width(), w, "{row}");
        }
        let (_, opens) = lay(with_elsewhere(), 116);
        assert_eq!(opens.last().map(|(_, link)| *link), Some("projects"));
    }

    #[test]
    fn a_quiet_row_keeps_every_word() {
        let items = vec![
            Item::new(
                Slot::Access,
                vec![
                    vec![Span::raw("⏵⏵"), Span::raw(" full access").dim()],
                    vec![Span::raw("⏵⏵")],
                ],
            ),
            word(Slot::Model, &["GPT 6.1 Sol high", "GPT 6.1 Sol"]),
            word(
                Slot::Place,
                &[
                    "~/Developer/agent on main",
                    "~/D/agent on main",
                    "agent on main",
                    "",
                ],
            ),
            word(Slot::LowContext, &["37% left", "37%"]),
        ];
        let line = row(items, 100);
        assert!(
            line.starts_with("⏵⏵ full access · GPT 6.1 Sol high · ~/Developer/agent on main  "),
            "{line}"
        );
        assert!(line.ends_with("  37% left"), "{line}");
    }

    #[test]
    fn a_click_lands_on_the_count_it_opens() {
        let (line, opens) = lay(busy(), 100);
        let row = text(&line.spans);
        let shown = |range: &Range<u16>| -> String {
            let mut column = 0;
            row.chars()
                .filter(|c| {
                    let at = column;
                    column += c.to_string().width();
                    range.contains(&(at as u16))
                })
                .collect()
        };
        let got: Vec<(String, &str)> = opens.iter().map(|(r, l)| (shown(r), *l)).collect();
        assert_eq!(
            got,
            [
                ("? 1".into(), "status"),
                ("✗ 1".into(), "background"),
                ("● 2".into(), "status"),
                ("○ 4".into(), "status"),
            ]
        );
    }

    #[test]
    fn a_click_lands_on_voice_first_on_the_left() {
        let mut items = busy();
        let meter = vec![Span::raw("voice "), Span::raw("▁▁▁▁▂▅")];
        items.push(Item::new(Slot::Voice, vec![meter]).opens("voice"));
        let (line, opens) = lay(items, 160);
        assert!(text(&line.spans).starts_with("voice ▁▁▁▁▂▅ · "));
        assert_eq!(opens[0], (0..12, "voice"));
        assert_eq!(opens.len(), 5);
    }

    #[test]
    fn folders_shorten_by_whole_parts() {
        assert_eq!(fish("~/Developer/agent"), "~/D/agent");
        assert_eq!(fish("/work/.agent/worktrees/shop"), "/w/.a/w/shop");
        assert_eq!(fish("~"), "~");
        assert_eq!(base("~/Developer/agent"), "agent");
        assert_eq!(base("/"), "/");
    }
}
