//! The rows of a conversation a window showed when it left its agent, kept
//! for when it comes back (the Rulebook's Reading, A chat that loads): a
//! window whose chat is still being read half a second after the key draws
//! them as they were, until the chat read replaces them in one update.
//!
//! In this process only, never on disk: the last [`AGENTS`] agents left, at
//! most [`ROWS`] rows each, the oldest let go. Rows kept at another width
//! than the window draws at are not drawn.

use ratatui::buffer::Buffer;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use std::collections::VecDeque;
use unicode_width::UnicodeWidthStr;

/// How many agents a window keeps rows for.
pub const AGENTS: usize = 8;
/// The most rows kept of each: the newest, as a window opens on them.
pub const ROWS: u16 = 120;

struct Kept {
    bot: String,
    /// The agent's key to what this process keeps of it on disk (its
    /// margin, its Zen), known once read: the window drawn before its
    /// read lays out as the window read.
    key: Option<String>,
    width: u16,
    rows: Vec<Line<'static>>,
}

static KEPT: std::sync::Mutex<VecDeque<Kept>> = std::sync::Mutex::new(VecDeque::new());

fn kept() -> std::sync::MutexGuard<'static, VecDeque<Kept>> {
    KEPT.lock().unwrap_or_else(|e| e.into_inner())
}

/// `bot`'s rows as drawn in `buffer`, `width` columns wide, and its `key`:
/// kept in place of any kept before, the oldest agent's let go past
/// [`AGENTS`].
pub fn keep(bot: &str, key: Option<&str>, buffer: &Buffer) {
    let rows = rows_of(buffer);
    let width = buffer.area.width;
    let mut kept = kept();
    kept.retain(|kept| kept.bot != bot);
    if (rows.is_empty() || width == 0) && key.is_none() {
        return;
    }
    kept.push_front(Kept {
        bot: bot.to_owned(),
        key: key.map(str::to_owned),
        width,
        rows,
    });
    kept.truncate(AGENTS);
}

/// The rows kept of `bot`, and the width they were kept at: drawn only
/// at that width.
pub fn of(bot: &str) -> Option<(u16, Vec<Line<'static>>)> {
    (kept().iter())
        .find(|kept| kept.bot == bot && !kept.rows.is_empty() && kept.width > 0)
        .map(|kept| (kept.width, kept.rows.clone()))
}

/// The key kept of `bot` ([`Kept::key`]).
pub fn key_of(bot: &str) -> Option<String> {
    (kept().iter())
        .find(|kept| kept.bot == bot)
        .and_then(|kept| kept.key.clone())
}

/// What the kept rows hold, in bytes: their text and their spans.
#[cfg(test)]
pub fn bytes() -> usize {
    let line = std::mem::size_of::<Line<'static>>();
    let span = std::mem::size_of::<Span<'static>>();
    (kept().iter())
        .flat_map(|kept| kept.rows.iter())
        .map(|row| {
            line + (row.spans.iter())
                .map(|piece| span + piece.content.len())
                .sum::<usize>()
        })
        .sum()
}

/// Each row of `buffer` as a line, its cells of one style one span; the
/// blank rows at its top left out, as the conversation's newest rows sit
/// at the bottom of its place.
fn rows_of(buffer: &Buffer) -> Vec<Line<'static>> {
    let area = buffer.area;
    let mut rows = Vec::with_capacity(area.height as usize);
    for y in area.top()..area.bottom() {
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut text = String::new();
        let mut style: Option<Style> = None;
        let mut covered = 0;
        for x in area.left()..area.right() {
            let cell = &buffer[(x, y)];
            // The cells a wide character covers hold nothing of their own.
            if covered > 0 {
                covered -= 1;
                continue;
            }
            covered = cell.symbol().width().saturating_sub(1);
            let here = cell.style();
            if style.is_some_and(|style| style != here) {
                spans.push(Span::styled(std::mem::take(&mut text), style.unwrap()));
            }
            style = Some(here);
            text.push_str(cell.symbol());
        }
        if let Some(style) = style {
            spans.push(Span::styled(text, style));
        }
        rows.push(Line::from(spans));
    }
    let blank_style = ratatui::buffer::Cell::EMPTY.style();
    let blank = |row: &Line| {
        row.spans
            .iter()
            .all(|span| span.content.trim().is_empty() && span.style == blank_style)
    };
    let top = rows.iter().take_while(|row| blank(row)).count();
    rows.drain(..top);
    rows
}

/// Tests that keep rows, or hand keys to the next window, take turns:
/// both are the process's.
#[cfg(test)]
pub static TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
pub fn forget() {
    kept().clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;
    use ratatui::style::Stylize;
    use ratatui::widgets::{Paragraph, Widget};

    fn drawn(width: u16, lines: Vec<Line<'static>>) -> Buffer {
        let mut buffer = Buffer::empty(Rect::new(0, 0, width, lines.len() as u16 + 2));
        let at = Rect::new(0, 2, width, lines.len() as u16);
        Paragraph::new(lines).render(at, &mut buffer);
        buffer
    }

    #[test]
    fn rows_are_kept_as_drawn_for_eight_agents_at_their_width() {
        let _serial = TESTS.blocking_lock();
        forget();
        let shown = vec![
            Line::from(vec![Span::raw("› "), Span::raw("Count the tallies").bold()]),
            Line::from("The tallies are counted: 二十 of them".dim()),
        ];
        keep("a", Some("k"), &drawn(40, shown));
        let (width, rows) = of("a").expect("kept");
        assert_eq!(key_of("a").as_deref(), Some("k"));
        assert_eq!(width, 40);
        // The blank rows over the conversation are left out; each cell's
        // style stays, a wide character once.
        assert_eq!(rows.len(), 2);
        let text = |row: &Line| {
            row.spans
                .iter()
                .map(|s| s.content.to_string())
                .collect::<String>()
        };
        assert_eq!(text(&rows[0]).trim_end(), "› Count the tallies");
        assert!(rows[0].spans.iter().any(|s| {
            s.content == "Count the tallies"
                && s.style
                    .add_modifier
                    .contains(ratatui::style::Modifier::BOLD)
        }));
        assert_eq!(
            text(&rows[1]).trim_end(),
            "The tallies are counted: 二十 of them"
        );
        // Kept again in place of the last; past eight agents the oldest goes.
        keep("a", None, &drawn(40, vec![Line::from("again")]));
        assert_eq!(key_of("a"), None, "kept in place of the last");
        assert_eq!(of("a").unwrap().1.len(), 1);
        for n in 0..AGENTS {
            keep(&format!("b{n}"), None, &drawn(40, vec![Line::from("b")]));
        }
        assert!(of("a").is_none(), "the oldest went");
        assert!(of("b0").is_some() && of(&format!("b{}", AGENTS - 1)).is_some());
        assert!(bytes() > 0);
        // An agent left with nothing drawn keeps its key, and no rows.
        keep("c", Some("kc"), &drawn(40, vec![]));
        assert!(of("c").is_none());
        assert_eq!(key_of("c").as_deref(), Some("kc"));
        forget();
    }
}
