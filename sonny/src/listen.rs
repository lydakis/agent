//! `/listen`: an agent's replies read aloud, word for word, by Amazon
//! Polly's generative voices, through the voice helper `/voice` runs
//! ([`crate::voice`]). A click on the listen mark under a reply, or a
//! pick in `/listen`'s list, reads that reply; `/listen auto` reads each
//! turn's final answer as the turn ends. Readings wait in line behind the
//! one playing; sending a message stops them all.
//!
//! The window keeps only the line and the setting. The helper does every
//! network and audio step: with voice on, the voice's own helper reads;
//! with voice off, one started with no voice model, which opens no
//! microphone, only the speaker.
use crate::voice::{Came, Meter, Voice};
use pulldown_cmark::{CodeBlockKind, Event, LinkType, Options, Parser, Tag, TagEnd};
use ratatui::style::Stylize;
use ratatui::text::Span;
use std::collections::VecDeque;

/// What `/listen` says while `[sonny.listen] on` is off.
pub const NOT_SET_UP: &str =
    "Listen isn't set up: turn it on in /config (needs AWS credentials allowed to use Polly)";

/// What `/listen auto` says while voice is on, which speaks each answer
/// itself.
pub const AUTO_WITH_VOICE: &str = "listen auto is off while voice is on";

/// Listening in one window: the line of readings, auto, and the helper
/// started for them while voice is off. It goes where the window goes, as
/// voice does ([`Listen::leave`]).
#[derive(Default)]
pub struct Listen {
    /// The helper started for readings while voice is off: kept while
    /// auto is on or a reading waits, let go once neither does.
    pub helper: Option<Voice>,
    /// Whether each turn's final answer is read as the turn ends.
    pub auto: bool,
    /// The readings sent, by their own id and the reply's node, oldest
    /// first: the first is the one read, the rest wait. Each reading has
    /// an id of its own, so a late word on one stopped can't end the same
    /// reply read again.
    pub line: VecDeque<(String, i64)>,
    /// Readings sent so far, for the next one's id.
    sent: u64,
    /// The speech's level as it plays, for the footer.
    pub meter: Meter,
    /// The running turn's latest reply, by node, read as the turn ends
    /// while auto is on.
    pub answer: Option<(i64, String)>,
    /// A call started since that reply, so a steer joining now joins a
    /// turn going on anyway, not one that reply was ending.
    pub called: bool,
}

/// Listening a window left on as it went to another agent, for the
/// window that opens in its place.
static LEFT: std::sync::Mutex<Option<Listen>> = std::sync::Mutex::new(None);

impl Listen {
    /// Kept for the window that opens in this one's place.
    pub fn leave(self) {
        *LEFT.lock().unwrap_or_else(|e| e.into_inner()) = Some(self);
    }

    /// What the window before left, if anything: this window's now.
    pub fn left() -> Listen {
        LEFT.lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .unwrap_or_default()
    }

    /// Whether `node` is waiting to be read or reading.
    pub fn has(&self, node: i64) -> bool {
        self.line.iter().any(|(_, queued)| *queued == node)
    }

    /// Whether anything is reading or waiting to.
    pub fn busy(&self) -> bool {
        !self.line.is_empty()
    }

    /// Node `node` sent to be read: the reading's id, `NODE/N`.
    pub fn queued(&mut self, node: i64) -> String {
        self.sent += 1;
        let id = format!("{node}/{}", self.sent);
        self.line.push_back((id.clone(), node));
        id
    }

    /// Every reading stopped: the line emptied.
    pub fn cleared(&mut self) {
        self.line.clear();
    }

    /// The reply being read, whose listen mark is lit.
    pub fn read(&self) -> Option<i64> {
        self.line.front().map(|(_, node)| *node)
    }

    /// The helper says reading `id` is `state`: what the line is now.
    pub fn reading(&mut self, id: &str, state: &str) {
        match state {
            "started" => self.meter = Meter::default(),
            "ended" | "stopped" | "failed" => self.line.retain(|(queued, _)| queued != id),
            _ => {}
        }
    }

    /// Whether the helper started for readings is no longer needed:
    /// nothing waits and auto is off.
    pub fn idle(&self) -> bool {
        self.helper.is_some() && !self.auto && self.line.is_empty()
    }

    /// The footer's part, where voice's goes, in its forms from long to
    /// short: `listen` and the speech's meter while a reply is read, and
    /// `+N` after it for the answers that wait, which goes first when the
    /// row is short; `listen auto` while auto is on and nothing is read;
    /// none otherwise, or with voice on, whose own meter has the reading.
    pub fn footer(&self, voice: bool) -> Option<Vec<Vec<Span<'static>>>> {
        if voice {
            return None;
        }
        if self.busy() {
            let mut meter = vec![Span::raw("listen").dim(), Span::raw(" ")];
            // A cell with no sound is the lowest bar, muted: a hue in a
            // meter's silence is an open microphone's.
            meter.extend(self.meter.cells.iter().map(|cell| match cell.height {
                0 => Span::raw("▁").dim(),
                _ => cell.span(),
            }));
            let waiting = self.line.len() - 1;
            if waiting == 0 {
                return Some(vec![meter]);
            }
            let mut counted = meter.clone();
            counted.push(Span::raw(format!(" +{waiting}")).dim());
            return Some(vec![counted, meter]);
        }
        self.auto
            .then(|| vec![vec![Span::raw("listen auto").dim()]])
    }

    /// What the helper started for readings said: `None` once it can say
    /// no more.
    pub async fn came(&mut self) -> Option<Came> {
        match &mut self.helper {
            Some(helper) => helper.came.recv().await,
            None => std::future::pending().await,
        }
    }
}

/// What the window says of an error the helper names while reading: a
/// red `✗`, `listen stopped: `, why in plain words, then ` · ` and what
/// to do. Never a code, and never what the service wrote.
pub fn error_notice(code: &str, host: &str) -> String {
    let (why, todo) = match code {
        "polly_denied" => (
            "this AWS account can't use Polly".to_owned(),
            "add polly:StartSpeechSynthesisStream".to_owned(),
        ),
        "polly_unavailable" => (
            "Polly has no generative voice by that name in this region".to_owned(),
            "set listen voice or listen region in /config".to_owned(),
        ),
        "polly_throttled" => ("Polly is busy".to_owned(), "try again shortly".to_owned()),
        "polly_no_credentials" => (
            "no AWS credentials here".to_owned(),
            "set them up as for Bedrock".to_owned(),
        ),
        "no_speaker" => (
            "no speaker here".to_owned(),
            format!("run sonny link {host} on the machine you type from"),
        ),
        "link" => (
            "the linked machine stopped lending its speaker".to_owned(),
            format!("run sonny link {host} on the machine you type from"),
        ),
        "no_device" => (
            "the speaker named isn't here".to_owned(),
            "pick another in /config".to_owned(),
        ),
        "device_lost" => ("the speaker went away".to_owned(), "try again".to_owned()),
        "protocol" => (
            format!("this {} doesn't match this sonny", crate::voice::HELPER),
            "install both from one release".to_owned(),
        ),
        "gone" => (
            format!("{} quit", crate::voice::HELPER),
            "try again".to_owned(),
        ),
        _ => ("the reading failed".to_owned(), "try again".to_owned()),
    };
    format!("✗ listen stopped: {why} · {todo}")
}

/// Whether the helper's error `code` is one of a reading's, which stops
/// that reading and nothing else.
pub fn reading_error(code: &str) -> bool {
    code.starts_with("polly_")
}

/// The words of `reply` as Sonny draws them, to be read aloud: no
/// markup, links by their text and never the address, inline code as its
/// words, code blocks and display math left out, a table row by row with
/// its cells in order, each block on lines of its own.
pub fn words(reply: &str) -> String {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_MATH;
    let mut out = String::new();
    // Inside a code block, display math or an autolink: not read.
    let mut skipping = 0usize;
    // Cells of the table row being read.
    let mut cells: Option<Vec<String>> = None;
    let mut text = String::new();
    for event in Parser::new_ext(reply, options) {
        match event {
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(_) | CodeBlockKind::Indented)) => {
                skipping += 1
            }
            Event::End(TagEnd::CodeBlock) => skipping = skipping.saturating_sub(1),
            Event::Start(Tag::Link {
                link_type: LinkType::Autolink | LinkType::Email,
                ..
            }) => skipping += 1,
            Event::End(TagEnd::Link) if skipping > 0 => skipping -= 1,
            _ if skipping > 0 => {}
            Event::Text(words) | Event::Code(words) | Event::InlineMath(words) => {
                text.push_str(&words)
            }
            Event::SoftBreak => text.push(' '),
            Event::HardBreak => text.push('\n'),
            Event::Start(Tag::TableRow | Tag::TableHead) => cells = Some(Vec::new()),
            Event::End(TagEnd::TableCell) => {
                if let Some(cells) = &mut cells {
                    cells.push(std::mem::take(&mut text));
                }
            }
            Event::End(TagEnd::TableRow | TagEnd::TableHead) => {
                let row: Vec<String> = (cells.take().unwrap_or_default().into_iter())
                    .map(|cell| plain(&cell))
                    .filter(|cell| !cell.is_empty())
                    .collect();
                block(&mut out, &row.join(", "));
            }
            Event::End(
                TagEnd::Paragraph | TagEnd::Heading(_) | TagEnd::Item | TagEnd::FootnoteDefinition,
            ) => block(&mut out, &std::mem::take(&mut text)),
            _ => {}
        }
    }
    block(&mut out, &text);
    out
}

/// `text` as one block of `out`: its own lines, after a blank line.
fn block(out: &mut String, text: &str) {
    let lines: Vec<String> = (text.lines())
        .map(plain)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return;
    }
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    out.push_str(&lines.join("\n"));
}

/// One line's words, each space once, any bare web address left out.
fn plain(line: &str) -> String {
    (line.split_whitespace())
        .filter(|word| !(word.starts_with("http://") || word.starts_with("https://")))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_is_read_as_its_words_without_markup() {
        let reply = "# Done\n\nI **merged** the [fix](https://github.com/x/y/pull/1) and ran `cargo test`.\n\n- one\n- two\n\n```rust\nfn main() {}\n```\n\nSee <https://example.com> or https://example.com/a for more.";
        assert_eq!(
            words(reply),
            "Done\n\nI merged the fix and ran cargo test.\n\none\n\ntwo\n\nSee or for more."
        );
    }

    #[test]
    fn a_table_is_read_row_by_row_with_its_cells_in_order() {
        let reply = "Results:\n\n| Bench | Main | PR |\n| --- | --- | --- |\n| open | 12 ms | **11 ms** |\n| switch | 30 ms | 29 ms |\n\nAll even.";
        assert_eq!(
            words(reply),
            "Results:\n\nBench, Main, PR\n\nopen, 12 ms, 11 ms\n\nswitch, 30 ms, 29 ms\n\nAll even."
        );
    }

    #[test]
    fn code_blocks_display_math_and_html_are_left_out() {
        let reply = "Run this:\n\n    make test\n\n~~~\nls\n~~~\n\n$$x^2$$\n\nA <b>bold</b> step, $x$ in line.";
        assert_eq!(words(reply), "Run this:\n\nA bold step, x in line.");
    }

    #[test]
    fn a_reading_moves_through_the_line_as_the_helper_says() {
        let mut listen = Listen::default();
        let ids: Vec<String> = [4, 7, 9].map(|node| listen.queued(node)).into();
        assert_eq!(ids, ["4/1", "7/2", "9/3"]);
        // The first in line is the one read, from the moment it is sent.
        assert_eq!(listen.read(), Some(4));
        listen.reading("4/1", "started");
        listen.reading("4/1", "ended");
        assert_eq!(listen.read(), Some(7));
        // One stopped before it was read leaves the one read alone.
        listen.reading("9/3", "stopped");
        assert_eq!(listen.line, [("7/2".to_owned(), 7)]);
        // A reply read again is a reading of its own: the late word on
        // its first reading leaves the second in line.
        assert_eq!(listen.queued(7), "7/4");
        listen.reading("7/2", "stopped");
        assert_eq!(listen.line, [("7/4".to_owned(), 7)]);
        listen.reading("7/4", "failed");
        assert!(!listen.busy() && listen.read().is_none());
    }

    /// Each form of the footer's part, as text.
    fn forms(listen: &Listen, voice: bool) -> Option<Vec<String>> {
        listen.footer(voice).map(|forms| {
            (forms.iter())
                .map(|spans| spans.iter().map(|span| span.content.to_string()).collect())
                .collect()
        })
    }

    #[test]
    fn the_footer_says_listen_and_the_meter_while_it_reads_and_listen_auto_while_quiet() {
        use ratatui::style::{Color, Modifier};
        let mut listen = Listen::default();
        // Auto off and nothing read: no part.
        assert_eq!(forms(&listen, false), None);
        // Auto on and nothing read.
        listen.auto = true;
        assert_eq!(forms(&listen, false), Some(vec!["listen auto".into()]));
        assert!(
            listen.footer(false).unwrap()[0][0]
                .style
                .add_modifier
                .contains(Modifier::DIM)
        );
        // It reads: the word, never `reading`, and the meter.
        listen.queued(3);
        listen.reading("3", "started");
        assert_eq!(forms(&listen, false), Some(vec!["listen ▁▁▁▁▁▁".into()]));
        let now = std::time::Instant::now();
        listen
            .meter
            .told(crate::voice::Levels { mic: 0, voice: 5 }, now);
        let part = &listen.footer(false).unwrap()[0];
        // A sound is in the agents hue; a cell with no sound is the
        // lowest bar, muted, never the you hue.
        assert_eq!(part[7].content, "▆");
        assert_eq!(part[7].style.fg, Some(crate::voice::AGENTS));
        assert_eq!(part[2].content, "▁");
        assert_eq!(part[2].style.fg, None);
        assert!(part[2].style.add_modifier.contains(Modifier::DIM));
        assert!(
            part.iter()
                .all(|span| span.style.fg != Some(Color::Magenta))
        );
        // Answers waiting: `+N` after the meter, the first to go.
        listen.queued(5);
        listen.queued(8);
        assert_eq!(
            forms(&listen, false),
            Some(vec!["listen ▁▁▁▁▁▆ +2".into(), "listen ▁▁▁▁▁▆".into()])
        );
        // With voice on, no part: voice's meter has the reading.
        assert_eq!(forms(&listen, true), None);
    }

    #[test]
    fn a_failure_says_why_then_what_to_do_and_never_a_code() {
        assert_eq!(
            error_notice("polly_denied", "box"),
            "✗ listen stopped: this AWS account can't use Polly · add polly:StartSpeechSynthesisStream"
        );
        assert_eq!(
            error_notice("polly_failed", "box"),
            "✗ listen stopped: the reading failed · try again"
        );
        assert_eq!(
            error_notice("no_speaker", "box"),
            "✗ listen stopped: no speaker here · run sonny link box on the machine you type from"
        );
        assert_eq!(
            error_notice("polly_no_credentials", "box"),
            "✗ listen stopped: no AWS credentials here · set them up as for Bedrock"
        );
        assert!(reading_error("polly_throttled") && !reading_error("no_speaker"));
    }
}
