//! What a read the person waits on is before it has rows, drawn the one
//! way everywhere (the Sonny Rulebook's **Reading**, 28 Nov): nothing for
//! its first half second, then `reading…` while it is out, its time after
//! two seconds (`reading… 3s`), the empty sentence once it read nothing,
//! or the failure. Every view draws these three through here, and none
//! writes the word itself.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use ratatui::{
    style::{Color, Stylize},
    text::{Line, Span},
};

/// The word, muted wherever it shows.
pub const WORD: &str = "reading…";

/// How long a read is out before its sign shows: a read that answers
/// sooner shows none (George, 28 Nov: half a second).
pub const SHOW_AFTER: Duration = Duration::from_millis(500);

/// How long a read is out before its sign says for how long, as the
/// running row counts a turn: a word that never changes cannot tell slow
/// from stuck (the Rulebook's Reading, 28 Nov: two seconds).
pub const CLOCK_AFTER: Duration = Duration::from_secs(2);

#[cfg(test)]
thread_local! {
    /// How many empty sentences were drawn on this thread: the walk over
    /// every command checks none is drawn while every read is held.
    static EMPTIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// What a read is before it has rows.
pub enum Before<'a> {
    /// Still out, asked at that instant.
    Reading(Instant),
    /// Read, and nothing in it: the sentence that says so, and the muted
    /// lines that say how the place fills.
    Empty(&'a str, &'a [&'a str]),
    /// It failed: what was read (`usage`), and why.
    Failed(&'a str, &'a str),
}

/// The soonest instant a sign drawn so far changes: the window draws a
/// frame then, so a sign shows at half a second and its time counts on
/// without anything else waking it.
static NEXT: Mutex<Option<Instant>> = Mutex::new(None);

/// When the sign of a read out since `since` next changes: it shows, it
/// takes its time, or its time counts a second on.
pub fn changes_at(since: Instant) -> Instant {
    let out = since.elapsed();
    match out {
        out if out < SHOW_AFTER => since + SHOW_AFTER,
        out if out < CLOCK_AFTER => since + CLOCK_AFTER,
        out => since + Duration::from_secs(out.as_secs() + 1),
    }
}

fn note_change(since: Instant) {
    let at = changes_at(since);
    let mut next = NEXT.lock().unwrap_or_else(|e| e.into_inner());
    *next = Some(next.map_or(at, |next| next.min(at)));
}

/// The phase of a read out since `since` that changes whenever [`word`]
/// does: 0 before [`SHOW_AFTER`], 1 before [`CLOCK_AFTER`], then its
/// whole seconds. Checking it also arms the next-change wakeup, so views
/// that skip redrawing while waiting still wake when the sign changes.
pub fn phase(since: Instant) -> u64 {
    note_change(since);
    let out = since.elapsed();
    match out {
        out if out < SHOW_AFTER => 0,
        out if out < CLOCK_AFTER => 1,
        out => out.as_secs(),
    }
}

/// The soonest instant a sign drawn since the last call changes, taken.
pub fn next_change() -> Option<Instant> {
    NEXT.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// The sign's words for a read out since `since`: nothing before
/// [`SHOW_AFTER`], then the word, and past [`CLOCK_AFTER`] its time by the
/// second. Drawing it asks for a frame when it next changes.
pub fn word(since: Instant) -> String {
    note_change(since);
    let out = since.elapsed();
    match out {
        out if out < SHOW_AFTER => String::new(),
        out if out < CLOCK_AFTER => WORD.to_owned(),
        out => format!("{WORD} {}", crate::transcript::elapsed(out.as_secs())),
    }
}

/// The sign as a muted span, to stand on a row of its own or where a
/// value goes.
pub fn sign(since: Instant) -> Span<'static> {
    Span::raw(word(since)).dim()
}

/// The sign as a row of its own.
pub fn line(since: Instant) -> Line<'static> {
    Line::from(sign(since))
}

/// The sign at the end of a head that keeps its answer while a key
/// changes it: ` · reading…`.
pub fn head(since: Instant) -> Span<'static> {
    let word = word(since);
    match word.is_empty() {
        true => Span::raw(""),
        false => Span::raw(format!(" · {word}")).dim(),
    }
}

/// A read that failed, in its place: a red `✗`, then what could not be
/// read and why, as the Rulebook's Voice says.
pub fn failed(what: &str, why: &str) -> Line<'static> {
    Line::from(vec![
        Span::raw("✗ ").fg(Color::Red),
        Span::raw(format!("could not read {what}: {why}")),
    ])
}

/// A read that found nothing: one plain sentence, then the muted lines
/// that say how the place fills.
pub fn empty(said: &str, fills: &[&str]) -> Vec<Line<'static>> {
    #[cfg(test)]
    EMPTIES.with(|drawn| drawn.set(drawn.get() + 1));
    let mut out = vec![Line::from(said.to_owned())];
    out.extend(
        fills
            .iter()
            .map(|fills| Line::from((*fills).to_owned()).dim()),
    );
    out
}

/// What a read is before it has rows, as the rows that say so.
pub fn lines(before: Before) -> Vec<Line<'static>> {
    match before {
        Before::Reading(since) => vec![line(since)],
        Before::Empty(said, fills) => empty(said, fills),
        Before::Failed(what, why) => vec![failed(what, why)],
    }
}

/// How many empty sentences this thread has drawn.
#[cfg(test)]
pub fn empties() -> usize {
    EMPTIES.with(std::cell::Cell::get)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(line: &Line) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn the_sign_shows_after_half_a_second_then_carries_its_time_after_two() {
        let now = Instant::now();
        assert_eq!(word(now), "");
        assert_eq!(text(&Line::from(head(now))), "");
        assert_eq!(word(now - Duration::from_millis(500)), "reading…");
        assert_eq!(word(now - Duration::from_millis(1_999)), "reading…");
        assert_eq!(word(now - Duration::from_secs(2)), "reading… 2s");
        assert_eq!(word(now - Duration::from_secs(3)), "reading… 3s");
        assert_eq!(word(now - Duration::from_secs(75)), "reading… 1m 15s");
        let shown = now - SHOW_AFTER;
        assert_eq!(text(&Line::from(head(shown))), " · reading…");
    }

    #[test]
    fn a_sign_asks_for_the_frame_it_changes_in() {
        let now = Instant::now();
        assert_eq!(changes_at(now), now + SHOW_AFTER);
        let shown = now - Duration::from_secs(1);
        assert_eq!(changes_at(shown), shown + CLOCK_AFTER);
        let timed = now - Duration::from_millis(3_200);
        assert_eq!(changes_at(timed), timed + Duration::from_secs(4));
    }

    #[test]
    fn a_read_before_its_rows_is_reading_empty_or_failed() {
        let reading = lines(Before::Reading(Instant::now() - SHOW_AFTER));
        assert_eq!(reading.iter().map(text).collect::<Vec<_>>(), ["reading…"]);
        let empty = lines(Before::Empty(
            "No tool calls yet.",
            &["Each tool call shows here as it ends."],
        ));
        assert_eq!(
            empty.iter().map(text).collect::<Vec<_>>(),
            [
                "No tool calls yet.",
                "Each tool call shows here as it ends."
            ]
        );
        let failed = lines(Before::Failed("usage", "the store is locked"));
        assert_eq!(
            failed.iter().map(text).collect::<Vec<_>>(),
            ["✗ could not read usage: the store is locked"]
        );
    }
}
