//! The conversation on the screen Sonny owns: it keeps the rows
//! itself and draws them above the rows that move, on the alternate
//! screen, instead of handing them to the terminal's scrollback. So the
//! wheel scrolls them, and the mouse selects and copies them with no key
//! held, as Codex's full-screen transcript does (openai/codex,
//! codex-rs/tui/src/transcript_view): a drag selects and copies when let
//! go, a double click takes a word, a triple click a line, and a click
//! that does not drag opens the link under it. What is copied is the text
//! as written: a line wrapped over rows comes back as one line, without
//! the rows' leads or the indent every copied line shares.
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use ratatui::{
    buffer::{Buffer, Cell},
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// How far one notch of the wheel scrolls.
const WHEEL: usize = 3;
/// How soon a second click counts as a double click.
pub const DOUBLE: Duration = Duration::from_millis(400);
/// How many of the conversation's rows new ones leave to scroll back to,
/// as a terminal keeps its scrollback; the whole conversation stays in
/// the bot's history. Pages of older rows drawn above on asking for them
/// are kept by [`PAGES_KEPT`] instead, until these go.
const KEEP: usize = 10_000;
/// How many screens above the view the older rows are asked for, so the
/// wheel finds them drawn rather than waits at the first row.
const AHEAD: usize = 3;
/// How many screens either side of the view a page let go is drawn again
/// in, and kept: far enough that a held Page Down finds it drawn.
const NEAR: usize = 8;
/// How many rows the pages of older items keep drawn, about 32 MB at the
/// 2.7 KB a drawn row takes: past it, those farthest from the view are let
/// go for blank rows as tall, and drawn again as the view nears them.
const PAGES_KEPT: usize = 12_000;
/// How far past a link's rows on screen to look for the rest of it.
const LINK_ROWS: usize = 16;

/// What the person asked for with the mouse.
#[derive(Debug, PartialEq)]
pub enum Action {
    /// Text they selected, to put on the clipboard.
    Copy(String),
    /// A link they clicked.
    Open(String),
}

/// How a row's link names something Sonny does when it is clicked (a
/// button), rather than a page or a file: never underlined, and never
/// written out for the terminal to open.
pub const BUTTON: &str = "sonny:";

/// What a row is, so the client finds it again to change what is drawn
/// around it: where a message ends, the reactions under it, the rows of a
/// group of calls drawn as one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tag {
    /// A reply's first row. Its end tag wins on a one-line reply.
    Begin(i64),
    /// The last row of the message at this node, the bot's or the person's.
    End(i64),
    /// The reactions under the message at this node.
    Reactions(i64),
    /// Other agents' reactions under the person's message at this node.
    Picked(i64),
    /// A group of calls, by the client's number for it.
    Group(u64),
    /// Tasks the lead started together, by the client's number for them.
    Tasks(u64),
    /// The words view's `└` row under a reply: what its turn set going,
    /// by the client's number for it.
    SetGoing(u64),
    /// The words view's second `└` row under a reply: the workflows its
    /// turn ran, by the client's number for it.
    Ran(u64),
    /// Where a note was put in the margin, by [`crate::margin::anchor`].
    Note(u64),
    /// A `plan` call, by the client's number for it.
    Plan(u64),
    /// A block the agent shows live with the `live` tool, by the client's
    /// number for it.
    Live(u64),
    /// A question's card, by the client's number for it.
    Ask(u64),
    /// A secret card, by the client's number for it.
    Secret(u64),
    /// A call waiting on the person, written out, then folded to its
    /// verdict once answered, by the client's number for it.
    Request(u64),
    /// The last row of the words streamed as this item of the running
    /// turn, until their message names its node.
    Streamed(u64),
    /// The welcome's line Sonny's eyes are on, for a blink drawn over it.
    Eyes,
    /// The rows of the person's long message at this node past its first
    /// lines: its fold row, and the rest of its lines while open.
    More(i64),
    /// The rows of the quote the person's reply at this node opens with,
    /// past its first lines: its fold row, and the rest while open.
    Quoted(i64),
}

/// Buttons on a row: the columns each takes, and what it does.
pub type Buttons = Vec<(u16, u16, String)>;

/// What a line pushed is besides its text: a [`Tag`], or a link its row
/// opens across its text, a [`BUTTON`] or a page.
#[derive(Clone, Debug, PartialEq)]
pub enum Mark {
    Tag(Tag),
    Link(String),
    /// Links on parts of the row's first line, by the columns they take:
    /// several buttons on one row.
    Buttons(Buttons),
    /// The first row of a message, whatever its lead: a reply that opens
    /// with a heading has no bullet to say so.
    Opens,
    /// A hint hung over a message, right above its first row: the words
    /// view's `↳` naming who started its turn. The message's time goes on
    /// the empty row over it, as over a message without one.
    Over,
    /// The lead the row's rows past its first start with when it is
    /// wrapped narrower than it was written, as [`Screen::push_hanging`]
    /// gives one: a bar down a card's side goes on down its rows.
    Hangs(Line<'static>),
    /// A project's bar down the row's first column, in the color at this
    /// slot ([`crate::look::bar`]), however it is wrapped.
    Bar(u8),
    /// The first row of a margin note, last put up or changed at this
    /// time, in Unix milliseconds: shown over it under the mouse, as a
    /// message's time is.
    Written(i64),
}

/// Hover-relevant role of a row's first shown line, kept on [`Shown`]
/// so hovering walks locally without scanning every row in `shown`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Plain,
    Tagged,
    Begin(i64),
    End(i64),
    Reactions(i64),
    Hangs,
    Note(i64),
    NoteUndated,
}

impl Role {
    fn of(row: &Row) -> Self {
        match row.tag {
            None => Role::Plain,
            Some(Tag::Begin(key)) => Role::Begin(key),
            Some(Tag::End(node)) => Role::End(node),
            Some(Tag::Reactions(node)) => Role::Reactions(node),
            Some(Tag::Picked(_) | Tag::SetGoing(_) | Tag::Ran(_)) => Role::Hangs,
            Some(Tag::Note(_)) => match row.written {
                Some(ms) => Role::Note(ms),
                None => Role::NoteUndated,
            },
            Some(_) => Role::Tagged,
        }
    }
}

const FLAG_OPENS: u8 = 1 << 0;
const FLAG_MINE: u8 = 1 << 1;
const FLAG_OVER: u8 = 1 << 2;
const FLAG_EMPTY: u8 = 1 << 3;
const FLAG_FIRST: u8 = 1 << 4;

/// First two characters of `line`, without allocating.
fn lead_pair(line: &Line) -> (Option<char>, Option<char>) {
    let mut chars = line.spans.iter().flat_map(|span| span.content.chars());
    (chars.next(), chars.next())
}

fn row_flags(row: &Row) -> u8 {
    let pair = lead_pair(&row.line);
    let mine = pair == (Some('›'), Some(' '));
    let opens = row.opens || mine || pair == (Some('•'), Some(' '));
    let mut flags = 0;
    if row.opens {
        flags |= FLAG_FIRST;
    }
    if opens {
        flags |= FLAG_OPENS;
    }
    if mine {
        flags |= FLAG_MINE;
    }
    if row.over {
        flags |= FLAG_OVER;
    }
    if row.line.width() == 0 {
        flags |= FLAG_EMPTY;
    }
    flags
}

/// A row on the screen: one of the conversation's rows, or the part of
/// one that did not fit the width.
struct Shown {
    /// The row's line itself when it fits, so it is kept once.
    line: Arc<Line<'static>>,
    /// Where its text opens, when its line said so rather than its words.
    link: Option<String>,
    /// The columns of the row's lead, when it goes on with the row above.
    joins: Option<usize>,
    /// The columns of its lead (a bullet, an indent) otherwise.
    opens: usize,
    /// It is the first of its row's.
    first: bool,
    /// Its row's buttons, on the first of its rows.
    buttons: Buttons,
    /// Its row's project bar.
    bar: Option<u8>,
    /// Its row's hover role (valid when `first` is true).
    role: Role,
    /// Bitset of `FLAG_*` for its row (valid when `first` is true).
    flags: u8,
}

impl Shown {
    fn is_opens(&self) -> bool {
        self.flags & FLAG_OPENS != 0
    }

    fn is_mine(&self) -> bool {
        self.flags & FLAG_MINE != 0
    }

    fn is_over(&self) -> bool {
        self.flags & FLAG_OVER != 0
    }

    fn is_empty(&self) -> bool {
        self.flags & FLAG_EMPTY != 0
    }
}

/// A line of the conversation, its wrapped rows joined again, so it can
/// be wrapped anew at any width.
struct Row {
    line: Arc<Line<'static>>,
    /// The lead the rows it goes on to start with, as it was written.
    rest: Option<Line<'static>>,
    /// Where its text opens, whatever its words are.
    link: Option<String>,
    tag: Option<Tag>,
    buttons: Buttons,
    /// It is a message's first row.
    opens: bool,
    /// It is a hint over the message under it ([`Mark::Over`]).
    over: bool,
    /// The project bar down its first column, by slot.
    bar: Option<u8>,
    /// A margin note's first row: when it was last put up or changed.
    written: Option<i64>,
}

impl Row {
    fn new(line: Line<'static>) -> Self {
        Row {
            line: Arc::new(line),
            rest: None,
            link: None,
            tag: None,
            buttons: Vec::new(),
            opens: false,
            over: false,
            bar: None,
            written: None,
        }
    }

    fn mark(&mut self, mark: Mark) {
        match mark {
            Mark::Tag(tag) => self.tag = Some(tag),
            Mark::Link(url) => self.link = Some(url),
            Mark::Buttons(buttons) => self.buttons = buttons,
            Mark::Opens => self.opens = true,
            Mark::Over => self.over = true,
            Mark::Hangs(rest) => self.rest = Some(rest),
            Mark::Bar(slot) => self.bar = Some(slot),
            Mark::Written(ms) => self.written = Some(ms),
        }
    }
}

/// A place in the rows shown: a row and a column.
type Spot = (usize, usize);

#[derive(Clone, Copy, PartialEq)]
enum Unit {
    Cell,
    Word,
    Line,
}

struct Selection {
    anchor: Spot,
    head: Spot,
    unit: Unit,
    /// The mouse moved with its button down, so this is no click.
    dragged: bool,
}

/// A page of older items drawn above: how many of the rows it is, and
/// whether they are drawn or blank rows standing in for them.
struct Page {
    id: u64,
    rows: usize,
    drawn: bool,
}

#[derive(Default)]
pub struct Screen {
    /// The conversation's lines, as written.
    rows: Vec<Row>,
    /// Those rows wrapped to `width`, as drawn.
    shown: Vec<Shown>,
    /// How many of `rows` are in `shown`.
    wrapped: usize,
    /// How many rows of `shown` were taken off to be wrapped again.
    relaid: usize,
    width: usize,
    /// How many rows the view is scrolled up from the newest.
    back: usize,
    /// Reading above the open reply, even if hiding it let every written
    /// row fit and brought `back` to zero.
    reading_live: bool,
    /// The last height to anchor a resize against; none before the first
    /// draw or when following an open reply that took space below.
    tall: Option<usize>,
    /// Where the rows were drawn last, the first one drawn there, and
    /// how many.
    area: Rect,
    top: usize,
    drawn: usize,
    selection: Option<Selection>,
    /// The last press: when, where, and how many presses in a row.
    clicks: Option<(Instant, u16, u16, u8)>,
    /// The links drawn last, by screen row and columns, and what was
    /// drawn when they were found.
    links: Vec<(u16, u16, u16, String)>,
    linked: Option<(usize, usize, usize, Rect)>,
    /// The link picked from the keys, as Lynx picks one: its row among
    /// those shown, the column it starts at, and its address.
    link_pick: Option<(usize, u16, String)>,
    /// What Ctrl+F looks for, and where it is.
    finding: Option<Finding>,
    /// Counts each change to the rows shown, so what was found in them is
    /// looked for again.
    laid: usize,
    /// A line to show at the top once the rows are laid out; or a row,
    /// as they were drawn.
    go_to: Option<(usize, usize)>,
    top_row: Option<usize>,
    /// A line to scroll to, as little as it takes, with rows under it.
    keep: Option<(usize, usize)>,
    /// The oldest rows went to make room: those above them are not drawn
    /// again.
    trimmed: bool,
    /// Rows were written under the newest since the oldest last went.
    grew: bool,
    /// The pages of older items over the rest, from the first row down.
    pages: Vec<Page>,
    /// Where each page is drawn in `shown`, as of `laid`.
    placed: Option<(usize, Vec<std::ops::Range<usize>>)>,
    /// Where the mouse rests over the rows, unpressed.
    hover: Option<(u16, u16)>,
    /// The reply mark drawn last, over the gutter of the message under
    /// the mouse: its row and first column, and the message's node.
    reply: Option<(u16, u16, i64)>,
    /// The react mark drawn last, where the reactions under the agent's
    /// message under the mouse go: its row and column, and the node.
    react: Option<(u16, u16, i64)>,
    /// Whether listen is set up: only then is the listen mark drawn.
    pub listen: bool,
    /// The agent's message being read aloud, by node: its listen mark is
    /// drawn lit without the mouse.
    pub lit: Option<i64>,
    /// The listen marks drawn last, under the mouse and lit: each one's
    /// row and column, and the node.
    listen_marks: Vec<(u16, u16, i64)>,
    /// Each message's handle and when it was written, by its node: shown
    /// over the message under the mouse.
    dates: HashMap<i64, Stamp>,
    /// A row standing for a picture was pushed since the last look for
    /// pictures ready ([`Screen::fill_drawn`]): one held elsewhere a while
    /// may stand for a picture ready already.
    pushed_waiting: bool,
    /// The rows tagged so to bring into view at the next draw, unless
    /// they are in it already ([`Screen::land`]).
    reveal: Option<Tag>,
    /// The mark on rows tagged so that beats a few times, from when they
    /// were brought into view, as the footer's `?` does: the tag, the
    /// mark and its pulse.
    beat: Option<(Tag, &'static str, crate::look::Pulse)>,
    /// The row right under the drawn rows, outside them, is blank and the
    /// conversation's to mark ([`Screen::spare_row`]): the newest
    /// message's react mark goes there.
    spare: bool,
    /// Whether any row in this screen has been tagged [`Tag::End`].
    has_ends: bool,
    /// Whether any row in this screen has a [`Mark::Written`] timestamp.
    has_written: bool,
}

/// What the mark over a message says: its handle, `BOT/N`, the number the
/// model reads on it and `--quote` takes, and when it was written, in Unix
/// milliseconds.
#[derive(Clone, Debug, Default)]
struct Stamp {
    handle: Option<String>,
    ms: Option<i64>,
}

/// The columns before a message's words: its bullet or arrow and a space.
const GUTTER: u16 = 2;

/// The mark a message's gutter shows under the mouse: a click answers it.
pub const REPLY: &str = "↩";

/// The mark under an agent's message under the mouse, where its reactions
/// go: a click picks it for the emoji the person sends next.
pub const REACT: &str = "☺";

/// The mark two cells after the react mark, while listen is set up: a
/// click reads the message aloud. Lit on the message being read, where a
/// click stops it. The eighth note, one cell in every terminal: it has
/// no emoji form.
pub const LISTEN: &str = "♪";

/// The listen mark's column past the react mark's: two spaces between,
/// so the cell either side of each is its own click.
const LISTEN_PAST_REACT: u16 = 3;

/// The message under the mouse.
struct Hovered {
    /// Its first row in `shown`.
    first: usize,
    /// The first row in `shown` of the hint hung over it, the `↳`, when
    /// it has one; else its first row.
    top: usize,
    /// Its node.
    node: i64,
    /// Its last row in `shown` (the first shown line of the row tagged
    /// [`Tag::End`]).
    end: usize,
    /// It is the person's own, which the person does not react to.
    mine: bool,
}

/// The rows `row` is drawn on at `width`, put after those in `shown`.
fn lay(row: &Row, width: usize, shown: &mut Vec<Shown>) {
    let line = row.line.clone();
    // A picture's row is cut at the edge, not wrapped into pieces:
    // Kitty's placeholders, or one drawn in half blocks. So is a
    // rule, a last span of nothing but "─" after its words: its
    // line just ends sooner. Text that only ends in "──" still wraps.
    let picture = (line.spans.iter()).any(|span| {
        span.content.starts_with(crate::image::PLACEHOLDER) || span.content.contains(['▀', '▄'])
    }) || (line.spans.last())
        .is_some_and(|span| !span.content.is_empty() && span.content.chars().all(|c| c == '─'));
    let link = row.link.clone();
    let bar = row.bar;
    let role = Role::of(row);
    let flags = row_flags(row);
    let (rows, buttons) = match line.width() <= width || picture {
        true => (vec![line], vec![row.buttons.clone()]),
        false => {
            let rest = row.rest.clone().unwrap_or(Line::from("    "));
            let lead = rest.width();
            let rows: Vec<Arc<Line<'static>>> =
                (crate::transcript::wrap_lines((*line).clone(), width, Line::default(), rest))
                    .into_iter()
                    .map(Arc::new)
                    .collect();
            let buttons = spread(&line, &rows, lead, &row.buttons);
            (rows, buttons)
        }
    };
    for (at, (line, buttons)) in rows.into_iter().zip(buttons).enumerate() {
        let joins = crate::transcript::lead(&line);
        let opens = crate::transcript::opens(&line).unwrap_or(0);
        let first = at == 0;
        shown.push(Shown {
            line,
            link: link.clone(),
            joins,
            opens,
            first,
            buttons,
            bar,
            role: if first { role } else { Role::Plain },
            flags: if first { flags } else { 0 },
        });
    }
}

/// The place found is to be picked again, the rows having been drawn anew.
const AGAIN: usize = usize::MAX;

/// A row's `buttons`, by the columns of `line` as written, laid on the
/// `rows` it wrapped into, each past the first after a lead `lead` wide:
/// a button the wrap split goes on with its part on each.
fn spread(
    line: &Line,
    rows: &[Arc<Line<'static>>],
    lead: usize,
    buttons: &Buttons,
) -> Vec<Buttons> {
    if buttons.is_empty() {
        return vec![Vec::new(); rows.len()];
    }
    // The line's characters as the screen draws them: an emoji with its
    // selector or joined into one counts once, at its drawn width.
    let joined: String = (line.spans.iter())
        .map(|span| span.content.as_ref())
        .collect();
    let text: Vec<&str> = joined.graphemes(true).collect();
    // Where each starts, counted once: no row counts the ones before it
    // again.
    let mut columns = Vec::with_capacity(text.len() + 1);
    columns.push(0);
    for grapheme in &text {
        columns.push(columns.last().copied().unwrap_or(0) + grapheme.width());
    }
    let column = |upto: usize| columns[upto];
    let blank = |grapheme: &str| grapheme.chars().all(char::is_whitespace);
    let mut at = 0;
    (rows.iter().enumerate())
        .map(|(n, row)| {
            let lead = if n == 0 { 0 } else { lead };
            // The row's own words, past its lead, as they are in `line`.
            let drawn: String = (row.spans.iter())
                .map(|span| span.content.as_ref())
                .collect();
            let mut skipped = 0;
            let words: Vec<&str> = (drawn.graphemes(true))
                .skip_while(|grapheme| {
                    let skip = skipped < lead;
                    skipped += grapheme.width();
                    skip
                })
                .collect();
            if words.first().is_some_and(|grapheme| !blank(grapheme)) {
                while text.get(at).is_some_and(|grapheme| blank(grapheme)) {
                    at += 1;
                }
            }
            let from = column(at);
            at = (at + words.len()).min(text.len());
            let to = column(at);
            (buttons.iter())
                .filter(|(start, end, _)| (*start as usize) < to && (*end as usize) > from)
                .map(|(start, end, url)| {
                    let start = (*start as usize).max(from) - from + lead;
                    let end = (*end as usize).min(to) - from + lead;
                    (start as u16, end as u16, url.clone())
                })
                .collect()
        })
        .collect()
}

/// The newest of `hits` that starts above `bottom`, else the newest.
fn nearest(hits: &[(Spot, Spot)], bottom: usize) -> usize {
    (hits.iter())
        .rposition(|(start, _)| start.0 < bottom)
        .unwrap_or(hits.len().saturating_sub(1))
}

/// Of pages drawn at `placed`, in order down the rows, those whose rows
/// share any of `near`: found by halving, as each page starts and ends
/// no higher than the one after it.
fn over<At: std::borrow::Borrow<std::ops::Range<usize>>>(
    placed: &[At],
    near: &std::ops::Range<usize>,
) -> std::ops::Range<usize> {
    let first = placed.partition_point(|at| at.borrow().end <= near.start);
    let end = placed.partition_point(|at| at.borrow().start < near.end);
    first..end.max(first)
}

/// Text looked for in the rows (Ctrl+F): each place it is, from the
/// oldest, as the rows it starts and ends on, and the one shown.
struct Finding {
    query: String,
    hits: Vec<(Spot, Spot)>,
    at: usize,
    laid: usize,
}

impl Screen {
    /// The conversation drawn again from the start, as a repaint does.
    /// What is being found stays, looked for again in the rows drawn anew,
    /// and so does whether listen is set up.
    pub fn clear(&mut self) {
        let finding = self.finding.take().map(|finding| Finding {
            at: AGAIN,
            laid: usize::MAX,
            ..finding
        });
        *self = Self {
            finding,
            listen: self.listen,
            ..Self::default()
        };
    }

    pub fn push(&mut self, lines: Vec<Line<'static>>) {
        self.push_marked(lines, Vec::new());
    }

    /// [`Screen::push`], each of `marks` on the row the line at its place
    /// in `lines` was pushed into.
    pub fn push_marked(&mut self, lines: Vec<Line<'static>>, mut marks: Vec<(usize, Mark)>) {
        marks.sort_by_key(|(at, _)| *at);
        let mut marks = marks.into_iter().peekable();
        self.grew |= !lines.is_empty();
        for (at, line) in lines.into_iter().enumerate() {
            self.push_line(line);
            while let Some((_, mark)) = marks.next_if(|(on, _)| *on == at) {
                if let Some(row) = self.rows.last_mut() {
                    if matches!(mark, Mark::Tag(Tag::End(_))) {
                        self.has_ends = true;
                    } else if matches!(mark, Mark::Written(_)) {
                        self.has_written = true;
                    }
                    row.mark(mark);
                }
            }
        }
    }

    /// When the message at `node` was written, `ms` in Unix milliseconds.
    pub fn date(&mut self, node: i64, ms: i64) {
        self.dates.entry(node).or_default().ms = Some(ms);
    }

    /// The handle of the message at `node`, `BOT/N`.
    pub fn number(&mut self, node: i64, handle: String) {
        self.dates.entry(node).or_default().handle = Some(handle);
    }

    #[cfg(test)]
    pub fn dated(&self, node: i64) -> Option<i64> {
        self.dates.get(&node).and_then(|written| written.ms)
    }

    #[cfg(test)]
    pub fn numbered(&self, node: i64) -> Option<String> {
        self.dates
            .get(&node)
            .and_then(|written| written.handle.clone())
    }

    /// `mark` on the last row pushed; whether there was one.
    pub fn mark_last(&mut self, mark: Mark) -> bool {
        let laid = self.wrapped == self.rows.len();
        let Some(row) = self.rows.last_mut() else {
            return false;
        };
        if matches!(mark, Mark::Tag(Tag::End(_))) {
            self.has_ends = true;
        } else if matches!(mark, Mark::Written(_)) {
            self.has_written = true;
        }
        row.mark(mark);
        // Its rows drawn already link where it does now.
        if laid {
            let link = row.link.clone();
            let role = Role::of(row);
            let flags = row_flags(row);
            let from = (self.shown.iter())
                .rposition(|shown| shown.first)
                .unwrap_or(0);
            if let Some(first) = self.shown.get_mut(from) {
                first.role = role;
                first.flags = flags;
            }
            for shown in &mut self.shown[from..] {
                shown.link = link.clone();
            }
            self.linked = None;
        }
        true
    }

    fn push_line(&mut self, line: Line<'static>) {
        self.pushed_waiting |= crate::drawing::waits(&line);
        let Some(lead) = crate::transcript::lead(&line).filter(|_| !self.rows.is_empty()) else {
            self.rows.push(Row::new(line));
            return;
        };
        // A row the line above was wrapped onto joins it again.
        if self.wrapped == self.rows.len() {
            self.unlay();
        }
        let (rest, text) = split(line, lead);
        let row = self.rows.last_mut().expect("a row to join");
        let line = Arc::make_mut(&mut row.line);
        // Spans alike join too, so a word cut over rows is one again.
        for span in text {
            match line.spans.last_mut() {
                Some(last) if last.style == span.style => {
                    last.content.to_mut().push_str(&span.content)
                }
                _ => line.spans.push(span),
            }
        }
        row.rest.get_or_insert(rest);
    }

    /// The question cards whose rows the screen still keeps, by number.
    pub fn ask_tags(&self) -> std::collections::HashSet<u64> {
        (self.rows.iter())
            .filter_map(|row| match row.tag {
                Some(Tag::Ask(n)) => Some(n),
                _ => None,
            })
            .collect()
    }

    /// The rows tagged `tag` together, the newest if more are, among
    /// those drawn: from the first of them to past the last.
    fn shown_tagged(&self, tag: Tag) -> Option<std::ops::Range<usize>> {
        let last = self.tagged(tag)?;
        let mut first = last;
        while first > 0 && self.rows[first - 1].tag == Some(tag) {
            first -= 1;
        }
        let start = self.shown_at(first)?;
        let end = self.shown_at(last + 1).unwrap_or(self.shown.len());
        Some(start..end)
    }

    /// The rows tagged `tag` brought into view at the next draw, as find
    /// brings the place found: left where they are when they are in it
    /// already, else the view moved to show them midway, from their first
    /// row when they are taller than it. Their `mark` beats a few times
    /// either way, as the footer's `?` does, to say where they are.
    pub fn land(&mut self, tag: Tag, mark: &'static str) {
        self.reveal = Some(tag);
        let mut pulse = crate::look::Pulse::default();
        pulse.see(1, Instant::now());
        self.beat = Some((tag, mark, pulse));
    }

    /// Whether a mark brought into view still beats `now`, so each tick
    /// draws it.
    pub fn pulsing(&self, now: Instant) -> bool {
        (self.beat.as_ref()).is_some_and(|(_, _, pulse)| pulse.moving(now))
    }

    /// The row tagged `tag`, the newest if more are.
    fn tagged(&self, tag: Tag) -> Option<usize> {
        self.rows.iter().rposition(|row| row.tag == Some(tag))
    }

    /// The row tagged `from` tagged `to` instead; whether there was one.
    pub fn retag(&mut self, from: Tag, to: Tag) -> bool {
        let Some(at) = self.tagged(from) else {
            return false;
        };
        if matches!(to, Tag::End(_)) {
            self.has_ends = true;
        }
        self.rows[at].tag = Some(to);
        if let Some(shown) = self.shown_at(at) {
            self.shown[shown].role = Role::of(&self.rows[at]);
        }
        true
    }

    /// The tag on the row `row`, if any.
    pub fn tag_at(&self, row: usize) -> Option<Tag> {
        self.rows.get(row).and_then(|row| row.tag)
    }

    /// The rows the page `id` is, among all of them, and whether they are
    /// drawn.
    fn page_span(&self, id: u64) -> Option<(std::ops::Range<usize>, bool)> {
        let mut start = 0;
        for page in &self.pages {
            if page.id == id {
                return Some((start..start + page.rows, page.drawn));
            }
            start += page.rows;
        }
        None
    }

    /// Whether the row `row` has words on it.
    fn worded(&self, row: usize) -> bool {
        (self.rows[row].line.spans.iter()).any(|span| !span.content.trim().is_empty())
    }

    /// Whether the page `id` is drawn.
    pub fn drawn(&self, id: u64) -> bool {
        self.page_span(id).is_some_and(|(_, drawn)| drawn)
    }

    /// Whether the page `id` was let go: in its place, as blank rows, to
    /// be drawn again. A page that drew no rows was never put in.
    pub fn let_go_page(&self, id: u64) -> bool {
        self.page_span(id).is_some_and(|(_, drawn)| !drawn)
    }

    /// The first row with words of the page `id`, when it is drawn.
    pub fn first_in(&self, id: u64) -> Option<usize> {
        let (span, drawn) = self.page_span(id)?;
        span.clone().find(|row| drawn && self.worded(*row))
    }

    /// The last row with words of the page `id`, when it is drawn.
    pub fn last_in(&self, id: u64) -> Option<usize> {
        let (span, drawn) = self.page_span(id)?;
        span.rev().find(|row| drawn && self.worded(*row))
    }

    /// The first row with words after the page `id`: in the pages after
    /// it, or among the newest rows. None when a page on the way there is
    /// not drawn, as what it holds is not known.
    pub fn first_after(&self, id: u64) -> Option<usize> {
        let at = self.pages.iter().position(|page| page.id == id)?;
        let mut start: usize = self.pages[..=at].iter().map(|page| page.rows).sum();
        for page in &self.pages[at + 1..] {
            if !page.drawn {
                return None;
            }
            if let Some(row) = (start..start + page.rows).find(|row| self.worded(*row)) {
                return Some(row);
            }
            start += page.rows;
        }
        (start..self.rows.len()).find(|row| self.worded(*row))
    }

    /// The pages over the page `id`, the nearest first, by their ids and
    /// whether each is drawn.
    pub fn pages_over(&self, id: u64) -> Vec<(u64, bool)> {
        let at = self
            .pages
            .iter()
            .position(|page| page.id == id)
            .unwrap_or(0);
        (self.pages[..at].iter().rev())
            .map(|page| (page.id, page.drawn))
            .collect()
    }

    /// The rows tagged `tag` taken out of the page they are in, with the
    /// blank rows right over them; a page left with no words keeps no
    /// rows at all. Whether there were any.
    pub fn cut_tagged(&mut self, tag: Tag) -> bool {
        let Some(first) = self.rows.iter().position(|row| row.tag == Some(tag)) else {
            return false;
        };
        let end = (self.rows[first..].iter())
            .position(|row| row.tag != Some(tag))
            .map_or(self.rows.len(), |n| first + n);
        let mut start = first;
        let page = self.page_of(first);
        while start > page.start && !self.worded(start - 1) && self.rows[start - 1].tag.is_none() {
            start -= 1;
        }
        let (mut from, mut to) = (start, end);
        // Nothing left with words: the page is no rows.
        if (page.start..start)
            .chain(end..page.end)
            .all(|row| !self.worded(row))
            && page.end > page.start
        {
            (from, to) = (page.start, page.end);
        }
        let shown = self.shown_at(from);
        self.grow_page(from, -((to - from) as isize));
        self.rows.drain(from..to);
        self.relay(from, to - from, 0, shown);
        true
    }

    /// The page `id` let go, as when the view is far from it: one blank
    /// row standing in for it.
    #[cfg(test)]
    pub fn let_page_go(&mut self, id: u64) {
        let Some((span, _)) = self.page_span(id) else {
            return;
        };
        let at = self.pages.iter().position(|page| page.id == id).unwrap();
        let shown = self.shown_at(span.start);
        self.rows.splice(span.clone(), [Row::new(Line::default())]);
        self.pages[at].rows = 1;
        self.pages[at].drawn = false;
        self.placed = None;
        self.relay(span.start, span.len(), 1, shown);
    }

    /// The rows of the page the row `row` is in, or the newest rows'.
    fn page_of(&self, row: usize) -> std::ops::Range<usize> {
        let mut start = 0;
        for page in &self.pages {
            if row < start + page.rows {
                return start..start + page.rows;
            }
            start += page.rows;
        }
        start..self.rows.len()
    }

    /// The tags the lines kept carry, oldest first: what is still there
    /// of what was tagged.
    pub fn tags(&self) -> impl Iterator<Item = Tag> + '_ {
        self.rows.iter().filter_map(|row| row.tag)
    }

    /// The screen row the row tagged `tag` was drawn on last, if it was.
    pub fn drawn_at(&self, tag: Tag) -> Option<u16> {
        let at = self.shown_at(self.tagged(tag)?)?;
        (self.top..self.top + self.drawn)
            .contains(&at)
            .then(|| self.area.y + (at - self.top) as u16)
    }

    /// The tags on rows drawn in the view or within a view of it, and on
    /// the newest rows, not laid out yet: what live blocks are kept filled
    /// in, however many more the conversation holds.
    pub fn tags_near_view(&self) -> std::collections::HashSet<Tag> {
        let tall = self.drawn.max(1);
        let near = self.top.saturating_sub(tall)..self.top + self.drawn + tall;
        let mut tags = std::collections::HashSet::new();
        let mut row = 0;
        for (at, shown) in self.shown.iter().enumerate() {
            if shown.first && at > 0 {
                row += 1;
            }
            if near.contains(&at)
                && let Some(tag) = self.rows.get(row).and_then(|row| row.tag)
            {
                tags.insert(tag);
            }
        }
        let laid = self.wrapped.min(self.rows.len());
        tags.extend(self.rows[laid..].iter().filter_map(|row| row.tag));
        tags
    }

    /// Whether a row is tagged `tag`.
    pub fn has(&self, tag: Tag) -> bool {
        self.tagged(tag).is_some()
    }

    /// The first row of the first message drawn among the nodes `nodes`:
    /// up from the row tagged its last to the one it opens on.
    pub fn first_message_in(&self, nodes: std::ops::Range<i64>) -> Option<usize> {
        let last = (self.rows.iter())
            .position(|row| matches!(row.tag, Some(Tag::End(node)) if nodes.contains(&node)))?;
        let mut row = last;
        while !self.rows[row].opens && row > 0 && self.rows[row - 1].tag.is_none() {
            row -= 1;
        }
        Some(if self.rows[row].opens { row } else { last })
    }

    /// The row tagged `tag` (`line`, or none) put right under the row
    /// tagged `under`, in place of the one there: reactions under their
    /// message. Whether `under` was found.
    pub fn put_under(&mut self, under: Tag, tag: Tag, line: Option<Line<'static>>) -> bool {
        self.put_under_with(under, tag, line, Vec::new())
    }

    /// [`Screen::put_under`], with `buttons` on the row put.
    pub fn put_under_with(
        &mut self,
        under: Tag,
        tag: Tag,
        line: Option<Line<'static>>,
        buttons: Buttons,
    ) -> bool {
        let Some(at) = self.tagged(under).map(|at| at + 1) else {
            return false;
        };
        let shown = self.shown_at(at);
        let there = (self.rows.get(at)).is_some_and(|row| row.tag == Some(tag));
        let (gone, put) = match (line, there) {
            (Some(line), true) => {
                self.rows[at].line = Arc::new(line);
                self.rows[at].buttons = buttons;
                (1, 1)
            }
            (Some(line), false) => {
                let mut row = Row::new(line);
                row.tag = Some(tag);
                if matches!(tag, Tag::End(_)) {
                    self.has_ends = true;
                }
                row.buttons = buttons;
                // Under a row that wears a project bar, it goes on.
                row.bar = self.rows[at - 1].bar;
                self.rows.insert(at, row);
                self.grow_page(at - 1, 1);
                (0, 1)
            }
            (None, true) => {
                self.rows.remove(at);
                self.grow_page(at - 1, -1);
                (1, 0)
            }
            (None, false) => return true,
        };
        self.relay(at, gone, put, shown);
        true
    }

    /// How many rows are tagged `tag`.
    pub fn count_tagged(&self, tag: Tag) -> usize {
        self.rows.iter().filter(|row| row.tag == Some(tag)).count()
    }

    /// The rows tagged `tag` replaced by `lines`, each line's `marks` on
    /// its row and every row tagged `tag`: a group of calls drawn again.
    /// Whether there were any.
    pub fn replace_tagged(
        &mut self,
        tag: Tag,
        lines: Vec<Line<'static>>,
        marks: Vec<(usize, Mark)>,
    ) -> bool {
        let Some(first) = self.rows.iter().position(|row| row.tag == Some(tag)) else {
            return false;
        };
        let end = (self.rows[first..].iter())
            .position(|row| row.tag != Some(tag))
            .map_or(self.rows.len(), |n| first + n);
        let shown = self.shown_at(first);
        // The rows in their place wear the project bar they wore.
        let bar = self.rows[first].bar;
        let mut fresh = Screen::default();
        fresh.push_marked(lines, marks);
        for row in &mut fresh.rows {
            row.tag = Some(tag);
            row.bar = row.bar.or(bar);
        }
        self.has_ends |= fresh.has_ends || matches!(tag, Tag::End(_));
        self.has_written |= fresh.has_written;
        let put = fresh.rows.len();
        let grown = put as isize - (end - first) as isize;
        self.rows.splice(first..end, fresh.rows);
        self.grow_page(first, grown);
        self.relay(first, end - first, put, shown);
        true
    }

    /// Whether a row standing for a picture was pushed since the last
    /// look for pictures ready.
    pub fn pushed_waiting(&self) -> bool {
        self.pushed_waiting
    }

    /// Whether a row stands for a picture still being drawn.
    pub fn waits(&self) -> bool {
        self.rows.iter().any(|row| crate::drawing::waits(&row.line))
    }

    /// Each row that stood for a picture now drawn swapped for its rows:
    /// the first keeps what the row was besides its text, all its bar,
    /// and its tag goes on the last when it marks one row (a message's
    /// last row is still its last), on all when it marks a run of them.
    /// Whether any was.
    pub fn fill_drawn(&mut self) -> bool {
        self.pushed_waiting = false;
        let mut any = false;
        let mut at = self.rows.len();
        while at > 0 {
            at -= 1;
            if !crate::drawing::waits(&self.rows[at].line) {
                continue;
            }
            let Some(lines) = crate::drawing::ready(&self.rows[at].line) else {
                continue;
            };
            any = true;
            let shown = self.shown_at(at);
            let old = &self.rows[at];
            let (tag, bar) = (old.tag, old.bar);
            let mut fresh: Vec<Row> = lines.into_iter().map(Row::new).collect();
            for row in &mut fresh {
                row.bar = bar;
            }
            if let Some(first) = fresh.first_mut() {
                first.rest = old.rest.clone();
                first.link = old.link.clone();
                first.buttons = old.buttons.clone();
                (first.opens, first.over, first.written) = (old.opens, old.over, old.written);
            }
            // A tag that marks one row (a message's last) goes on the
            // last; one over rows (a group, an open fold) on every row.
            match tag {
                Some(Tag::Begin(_)) => {
                    if let Some(first) = fresh.first_mut() {
                        first.tag = tag;
                    }
                }
                Some(Tag::End(_) | Tag::Streamed(_) | Tag::Eyes) => {
                    if let Some(last) = fresh.last_mut() {
                        last.tag = tag;
                    }
                }
                _ => fresh.iter_mut().for_each(|row| row.tag = tag),
            }
            let put = fresh.len();
            self.rows.splice(at..at + 1, fresh);
            self.grow_page(at, put as isize - 1);
            self.relay(at, 1, put, shown);
        }
        any
    }

    /// The page of older items the row `row` is in, if any, `by` rows
    /// longer: rows put into it or taken out, so it still ends where it
    /// does.
    fn grow_page(&mut self, row: usize, by: isize) {
        let mut start = 0;
        for page in &mut self.pages {
            if row < start + page.rows {
                page.rows = page.rows.saturating_add_signed(by);
                self.placed = None;
                return;
            }
            start += page.rows;
        }
    }

    /// Each row's text, as written: what a test reads of the conversation.
    #[cfg(test)]
    pub fn texts(&self) -> Vec<String> {
        (self.rows.iter())
            .map(|row| crate::transcript::seen(&row.line))
            .collect()
    }

    /// Each row's project bar, by slot.
    #[cfg(test)]
    pub fn bars(&self) -> Vec<Option<u8>> {
        self.rows.iter().map(|row| row.bar).collect()
    }

    /// Whether each row is a hint hung over the message under it.
    #[cfg(test)]
    pub fn overs(&self) -> Vec<bool> {
        self.rows.iter().map(|row| row.over).collect()
    }

    /// Where each row's link goes, if it has one.
    #[cfg(test)]
    pub fn links(&self) -> Vec<Option<String>> {
        self.rows.iter().map(|row| row.link.clone()).collect()
    }

    /// The buttons on each row.
    #[cfg(test)]
    pub fn buttons(&self) -> Vec<Buttons> {
        self.rows.iter().map(|row| row.buttons.clone()).collect()
    }

    /// Where the row `row` starts among the rows drawn, if it was laid out.
    fn shown_at(&self, row: usize) -> Option<usize> {
        if row >= self.wrapped {
            return None;
        }
        let mut firsts = 0;
        (self.shown.iter()).position(|shown| {
            firsts += usize::from(shown.first);
            firsts > row
        })
    }

    /// The `gone` rows at `row` replaced by the `put` rows there now,
    /// laid out again: those drawn from `shown` on for the rows that went
    /// taken off, and the rows put laid out in their place, so the rows
    /// under them keep how they were drawn and only move. The view stays
    /// on the rows above a change in it or under it, and on the newest
    /// rows when it was there.
    fn relay(&mut self, row: usize, gone: usize, put: usize, shown: Option<usize>) {
        // A selection above the rows laid out again stays, as one above a
        // streamed line does (`unlay`): only one reaching them is let go.
        if (self.selection.as_ref())
            .is_some_and(|s| shown.is_some_and(|at| s.anchor.0.max(s.head.0) >= at))
        {
            self.selection = None;
        }
        self.linked = None;
        self.laid += 1;
        let Some(at) = shown else {
            // Not laid out yet: the next layout takes them as they are.
            self.wrapped = self.wrapped.min(row);
            return;
        };
        let before = self.shown.len();
        let hold = self.reading() && at >= self.top;
        if self.width == 0 {
            self.shown.truncate(at);
            self.wrapped = row;
            return;
        }
        let back = std::mem::take(&mut self.back);
        match row + gone <= self.wrapped {
            // The rows that went were all laid out: theirs swapped for
            // the rows put, laid out alone.
            true => {
                let mut firsts = 0;
                let end = match gone {
                    0 => at,
                    _ => (self.shown[at + 1..].iter())
                        .position(|shown| {
                            firsts += usize::from(shown.first);
                            firsts == gone
                        })
                        .map_or(self.shown.len(), |n| at + 1 + n),
                };
                let mut laid = Vec::new();
                for new in &self.rows[row..row + put] {
                    lay(new, self.width, &mut laid);
                }
                self.shown.splice(at..end, laid);
                self.wrapped = self.wrapped + put - gone;
            }
            // Some were not laid out yet: from them on, all is laid out.
            false => {
                self.shown.truncate(at);
                self.wrapped = row;
            }
        }
        // And the newest rows not laid out yet, as before.
        self.wrap(self.width);
        self.back = match hold {
            true => (back + self.shown.len()).saturating_sub(before),
            false => back,
        };
    }

    /// A line whose rows after its first start with `rest` when wrapped,
    /// as a numbered line of code goes on under its code.
    pub fn push_hanging(&mut self, line: Line<'static>, rest: Line<'static>) {
        self.grew = true;
        let mut row = Row::new(line);
        row.rest = Some(rest);
        self.rows.push(row);
    }

    /// A line whose text opens `url`, a name that may hold spaces or
    /// anything else a link read from words would stop at: a row of a
    /// list each row of opens, as a folder's entries, so not underlined.
    pub fn push_linked(&mut self, line: Line<'static>, url: String) {
        self.grew = true;
        let mut row = Row::new(line);
        row.link = Some(url);
        self.rows.push(row);
    }

    /// The next link in view down the page, or up it, picked, as Lynx
    /// moves among a page's links; false when none is left that way in
    /// view, for the view to scroll instead. Buttons count as links where
    /// `buttons` says, as the margin's notes' do.
    pub fn pick_link(&mut self, down: bool, buttons: bool) -> bool {
        let (top, y0) = (self.top, self.area.y);
        let mut links: Vec<(usize, u16, String)> = (self.links.iter())
            .filter(|(.., url)| buttons || !url.starts_with(BUTTON))
            .map(|(y, from, _, url)| (top + usize::from(y - y0), *from, url.clone()))
            .collect();
        links.sort();
        let here = self.link_pick.as_ref().map(|(row, from, _)| (*row, *from));
        let next = match (here, down) {
            (Some(here), true) => links.into_iter().find(|(r, f, _)| (*r, *f) > here),
            (Some(here), false) => links.into_iter().rev().find(|(r, f, _)| (*r, *f) < here),
            (None, true) => links.into_iter().next(),
            (None, false) => links.into_iter().next_back(),
        };
        match next {
            Some(link) => {
                self.link_pick = Some(link);
                true
            }
            None => false,
        }
    }

    /// No link picked from the keys: the pick has moved to a link the
    /// screen does not hold.
    pub fn unpick_link(&mut self) {
        self.link_pick = None;
    }

    /// The link `old` had picked from the keys, kept by the next draw only
    /// where a link to the same place is still on its row.
    pub fn keep_pick(&mut self, old: &mut Screen) {
        self.link_pick = old.link_pick.take();
    }

    /// The address of the link picked from the keys, while it is in view.
    pub fn picked_link(&self) -> Option<&str> {
        let (row, _, url) = self.link_pick.as_ref()?;
        (self.top..self.top + self.drawn)
            .contains(row)
            .then_some(url.as_str())
    }

    /// Its lines replaced by `lines`, the view kept as far down from the
    /// first row as it was, with `marks` as [`Screen::push_marked`] puts them.
    pub fn replace_marked(&mut self, lines: Vec<Line<'static>>, marks: Vec<(usize, Mark)>) {
        let top = self.top;
        *self = Self {
            area: self.area,
            clicks: self.clicks.take(),
            // Kept while the next draw finds the same link where it was,
            // as a card drawn again with only its own pick moved does.
            link_pick: self.link_pick.take(),
            ..Self::default()
        };
        self.push_marked(lines, marks);
        self.top_row = Some(top);
    }

    /// The same rows again, styled anew (a code file colored once that is
    /// done): the view, what is selected and what is found stay as they
    /// were, the words and so the rows they wrap to being the same.
    pub fn restyle(&mut self, styled: Screen) {
        debug_assert_eq!(styled.rows.len(), self.rows.len());
        let was = std::mem::take(&mut self.shown);
        self.rows = styled.rows;
        self.has_ends = styled.has_ends;
        self.has_written = styled.has_written;
        self.wrapped = 0;
        self.relaid = 0;
        if self.width != 0 {
            self.wrap(self.width);
        }
        // Words split into other spans can wrap at other places: then what
        // was selected is let go, as when rows are laid out again, never
        // moved onto other words.
        fn text(shown: &Shown) -> impl Iterator<Item = char> + '_ {
            (shown.line.spans.iter()).flat_map(|span| span.content.chars())
        }
        let same = was.len() == self.shown.len()
            && (was.iter().zip(&self.shown)).all(|(a, b)| text(a).eq(text(b)));
        if !same {
            self.selection = None;
            self.linked = None;
        }
    }

    /// The view put with the row tagged `tag`, the newest if more are,
    /// `above` drawn rows under its top; whether a row is.
    pub fn show_tagged(&mut self, tag: Tag, above: usize) -> bool {
        let Some(mut row) = self.tagged(tag) else {
            return false;
        };
        // From the first of the rows tagged so together.
        while row > 0 && self.rows[row - 1].tag == Some(tag) {
            row -= 1;
        }
        self.show_row(row, above);
        true
    }

    /// The view put with the line `row` of those pushed `above` drawn
    /// rows under its top.
    pub fn show_row(&mut self, row: usize, above: usize) {
        // Asked for, it wins over the view kept as it was.
        self.top_row = None;
        self.go_to = Some((row, above));
    }

    /// Before rewrapping a file, hold the cited line at its current
    /// offset if still in view. Never jump back after a scroll or find.
    pub fn hold_line(&mut self, row: usize) {
        if self.go_to.is_some() || self.finding.is_some() {
            return;
        }
        let view = self.in_view();
        if let Some((at, _)) = self.shown[..view.end]
            .iter()
            .enumerate()
            .filter(|(_, shown)| shown.first)
            .nth(row)
            && at >= view.start
        {
            self.show_row(row, at - view.start);
        }
    }

    /// The view scrolled as little as it takes to show the line `row` of
    /// those pushed and `below` drawn rows under it, or to the top when
    /// that shows it: a picked row in a list.
    pub fn keep_in_view(&mut self, row: usize, below: usize) {
        self.keep = Some((row, below));
    }

    /// The last line's rows taken off the screen, to be wrapped again.
    fn unlay(&mut self) {
        let at = (self.shown.iter())
            .rposition(|shown| shown.first)
            .unwrap_or(0);
        self.relaid += self.shown.len() - at;
        self.shown.truncate(at);
        self.wrapped -= 1;
        if (self.selection.as_ref()).is_some_and(|s| s.anchor.0.max(s.head.0) >= at) {
            self.selection = None;
        }
        self.linked = None;
    }

    /// The rows of those shown that the view held when last drawn.
    pub fn in_view(&self) -> std::ops::Range<usize> {
        let end = (self.top + self.area.height as usize).min(self.shown.len());
        self.top.min(end)..end
    }

    /// Message starts and completed ends on the actual viewport, not
    /// the retained transcript. An end on a wrapped line counts only
    /// once its last part is in view too, even after its first part has
    /// scrolled out of it. Never decorate a selection.
    pub fn boundaries(&self) -> impl Iterator<Item = (u16, Option<i64>, Option<i64>)> + '_ {
        let view = self.in_view();
        let shown = &self.shown[view.clone()];
        let at = move |y: usize| {
            let over = y > 0 && shown[y - 1].is_over();
            self.area.y + (y - usize::from(over)) as u16
        };
        // A reply's last line that wrapped in from above the view: it
        // ends where its last part shows, its opening already scrolled by.
        let carried = (self.selection.is_none() && shown.first().is_some_and(|row| !row.first))
            .then(|| {
                let owner = self.shown[..view.start].iter().rposition(|row| row.first)?;
                let Role::End(node) = self.shown[owner].role else {
                    return None;
                };
                let rest = shown.iter().position(|row| row.first);
                let complete =
                    rest.is_some() || self.shown.get(view.end).is_none_or(|next| next.first);
                complete.then(|| (at(rest.unwrap_or(shown.len()) - 1), None, Some(node)))
            })
            .flatten();
        carried
            .into_iter()
            .chain(shown.iter().enumerate().filter_map(move |(y, row)| {
                if self.selection.is_some() {
                    return None;
                }
                let y_at = at(y);
                match row.role {
                    Role::Begin(key) => Some((y_at, Some(key), None)),
                    Role::End(node) => {
                        let complete = self.shown.get(view.end).is_none_or(|next| next.first)
                            || shown[y + 1..].iter().any(|next| next.first);
                        Some((
                            y_at,
                            (row.flags & FLAG_FIRST != 0).then_some(node),
                            complete.then_some(node),
                        ))
                    }
                    _ => None,
                }
            }))
    }

    /// Back to the newest rows.
    pub fn latest(&mut self) {
        self.reading_live = false;
        self.back = 0;
    }

    /// How many rows it holds, wrapped or not.
    pub fn rows(&self) -> usize {
        self.rows.len()
    }

    /// How many rows the view is up from the newest.
    pub fn back(&self) -> usize {
        self.back
    }

    /// Whether the person is reading above the newest words. Anchor both
    /// row and height changes even if hiding the reply let every row fit.
    pub fn reading(&self) -> bool {
        self.back > 0 || self.reading_live
    }

    /// Record the reply under the rows just drawn. Scrolling away from
    /// it gives its room back to the history: not a resize, which would
    /// subtract those rows from the scroll and could undo it altogether.
    pub fn live_below(&mut self, hidden: bool, rows: usize) {
        self.reading_live = hidden;
        if rows > 1 {
            self.tall = None;
        }
    }

    /// The view `back` rows up from the newest, as it was before the rows
    /// were drawn again.
    pub fn hold(&mut self, back: usize) {
        self.back = back;
    }

    /// The line and drawn rows above it that `show_row` asked for and the
    /// next draw has yet to put in view.
    pub fn going_to(&self) -> Option<(usize, usize)> {
        self.go_to
    }

    /// The oldest rows went to make room, and those above are not drawn.
    pub fn trimmed(&self) -> bool {
        self.trimmed
    }

    /// The view is a few screens from the first row, or nearer, and the
    /// rows above it can still be drawn: time to ask for older ones.
    pub fn near_top(&self) -> bool {
        self.wants_older(false)
    }

    /// Whether to draw older rows above the view: once it is [`AHEAD`]
    /// screens from the first row or nearer, as the wheel would soon wait
    /// there; and, `idle` between the person's keys while they read back,
    /// once it is less than [`NEAR`] screens from it. Never past rows
    /// trimmed away.
    pub fn wants_older(&self, idle: bool) -> bool {
        let height = self.area.height as usize;
        let screens = match idle && self.back > 0 {
            true => NEAR,
            false => AHEAD,
        };
        !self.trimmed && self.back + screens * height >= self.most(height)
    }

    /// The rows `older` was written with drawn above the first row, older
    /// than any shown, their marks kept, as the page `id`: the view left
    /// on the rows it shows.
    pub fn prepend(&mut self, id: u64, older: Screen) {
        if older.rows.is_empty() {
            return;
        }
        self.pages.insert(
            0,
            Page {
                id,
                rows: 0,
                drawn: true,
            },
        );
        self.placed = None;
        self.dates.extend(older.dates);
        self.has_ends |= older.has_ends;
        self.has_written |= older.has_written;
        self.swap(0, older.rows);
        self.let_go(None);
    }

    /// Blank rows above the first row standing in for `pages`, from the
    /// first, each as many rows as it says, until the view nears it.
    pub fn prepend_blank(&mut self, pages: Vec<(u64, usize)>) {
        if pages.is_empty() {
            return;
        }
        let pages: Vec<Page> = (pages.into_iter())
            .map(|(id, rows)| Page {
                id,
                rows: rows.max(1),
                drawn: false,
            })
            .collect();
        let rows = pages.iter().map(|page| page.rows).sum();
        // One page as tall as them all, then each its own.
        self.pages.insert(
            0,
            Page {
                id: 0,
                rows: 0,
                drawn: false,
            },
        );
        self.placed = None;
        let blank = Arc::new(Line::default());
        let rows = (0..rows).map(|_| Row {
            line: blank.clone(),
            rest: None,
            link: None,
            tag: None,
            buttons: Vec::new(),
            opens: false,
            over: false,
            bar: None,
            written: None,
        });
        self.swap(0, rows.collect());
        self.pages.splice(0..1, pages);
        self.placed = None;
    }

    /// The page `id`, let go before, drawn again with the rows `older` was
    /// written with.
    pub fn fill(&mut self, id: u64, older: Screen) {
        let Some(page) = self.pages.iter().position(|p| p.id == id && !p.drawn) else {
            return;
        };
        self.pages[page].drawn = true;
        self.dates.extend(older.dates);
        self.has_ends |= older.has_ends;
        self.has_written |= older.has_written;
        self.swap(page, older.rows);
        self.let_go(Some(page));
    }

    /// The pages of older items, from the first, and how many rows each
    /// is drawn on: to stand in for them once the rows are drawn anew.
    pub fn pages(&mut self) -> Vec<(u64, usize)> {
        self.place_pages();
        let placed = self.placed();
        (self.pages.iter().enumerate())
            .map(|(p, page)| (page.id, placed.get(p).map_or(page.rows, |at| at.len())))
            .collect()
    }

    /// A page let go that the view is near, the nearest: to draw again.
    pub fn wanted(&mut self) -> Option<u64> {
        let height = self.area.height as usize;
        let bottom = self.shown.len() - self.back.min(self.shown.len());
        let near = bottom.saturating_sub(height * (NEAR + 1))..bottom + height * NEAR;
        self.place_pages();
        let placed = self.placed();
        let over = over(placed, &near);
        (self.pages[over.clone()].iter().zip(&placed[over]))
            .filter(|(page, _)| !page.drawn)
            .min_by_key(|(_, at)| at.start.abs_diff(bottom).min(at.end.abs_diff(bottom)))
            .map(|(page, _)| page.id)
    }

    /// The rows of the page at `page` put in place of `rows`, all but its
    /// first row and the view where they were: those under the view count
    /// from the newest row, so the view moves with what is over them.
    fn swap(&mut self, page: usize, lines: Vec<Row>) {
        let row = self.pages[..page].iter().map(|p| p.rows).sum::<usize>();
        let rows = self.pages[page].rows;
        self.place_pages();
        let at = self.placed().get(page).cloned().unwrap_or(0..0);
        let mut new = Self {
            rows: lines,
            ..Self::default()
        };
        // Rows already wrapped take theirs at the same width.
        let wrapped = self.wrapped >= row + rows && self.wrapped > 0;
        let mut shown = 0;
        if wrapped {
            new.wrap(self.width);
            shown = new.shown.len();
            self.shown.splice(at.clone(), new.shown);
            self.wrapped = self.wrapped + new.rows.len() - rows;
        }
        let added = new.rows.len();
        self.rows.splice(row..row + rows, new.rows);
        self.pages[page].rows = added;
        let grown = shown as isize - at.len() as isize;
        let moved = |spot: &mut usize, by: isize| *spot = spot.saturating_add_signed(by);
        // The view's first row stays: under the page, as far into it as it
        // was, or over it.
        let height = self.area.height as usize;
        let total = self.shown.len().saturating_add_signed(-grown);
        let first = total.saturating_sub(self.back + height);
        if wrapped && first < at.end {
            let first = match first < at.start {
                true => first,
                false => at.start + (first - at.start) * shown / at.len(),
            };
            self.back = self.shown.len().saturating_sub(first + height);
        }
        if self.top >= at.end {
            moved(&mut self.top, grown);
        }
        if let Some(selection) = &mut self.selection {
            let first = selection.anchor.0.min(selection.head.0);
            let last = selection.anchor.0.max(selection.head.0);
            if first >= at.end {
                moved(&mut selection.anchor.0, grown);
                moved(&mut selection.head.0, grown);
            } else if last >= at.start {
                self.selection = None;
            }
        }
        for spot in [&mut self.go_to, &mut self.keep].into_iter().flatten() {
            if spot.0 >= row + rows {
                moved(&mut spot.0, added as isize - rows as isize);
            }
        }
        if let Some(top) = &mut self.top_row
            && *top >= at.end
        {
            moved(top, grown);
        }
        self.linked = None;
        // The place found stays the one shown, those in the page counted.
        let found = (self.finding.as_ref())
            .filter(|f| wrapped && f.at != AGAIN && f.laid == self.laid)
            .map(|f| {
                let before = f.hits.partition_point(|(start, _)| start.0 < at.start);
                let after = f.hits.partition_point(|(start, _)| start.0 < at.end);
                (f.query.clone(), f.at, before, after - before)
            });
        self.laid += 1;
        if let Some((query, was, before, inside)) = found {
            let hits = self.hits(&query);
            let end = at.start + shown;
            let now = hits.partition_point(|(start, _)| start.0 < end) - before;
            let laid = self.laid;
            let finding = self.finding.as_mut().expect("a finding");
            finding.at = match was {
                was if was < before => was,
                was if was >= before + inside => was + now - inside,
                _ => before.min(hits.len().saturating_sub(1)),
            };
            finding.hits = hits;
            finding.laid = laid;
        }
    }

    /// Past what pages keep drawn, those farthest from the view let go,
    /// each for blank rows as tall, so nothing moves; never `kept`, just
    /// drawn.
    fn let_go(&mut self, kept: Option<usize>) {
        let drawn = |pages: &[Page], placed: &[std::ops::Range<usize>]| -> usize {
            (pages.iter().zip(placed))
                .filter(|(page, _)| page.drawn)
                .map(|(_, at)| at.len())
                .sum()
        };
        self.place_pages();
        let placed = self.placed();
        if placed.len() < self.pages.len() || drawn(&self.pages, placed) <= PAGES_KEPT {
            return;
        }
        // Where the pages were drawn, as pages are let go below.
        let placed = placed.to_vec();
        let drawn = |pages: &[Page]| drawn(pages, &placed);
        let height = self.area.height as usize;
        let bottom = self.shown.len() - self.back.min(self.shown.len());
        let near = bottom.saturating_sub(height * (NEAR + 1))..bottom + height * NEAR;
        let mut far: Vec<usize> = (0..self.pages.len())
            .filter(|&p| {
                let at = &placed[p];
                self.pages[p].drawn
                    && Some(p) != kept
                    && !(at.start < near.end && near.start < at.end)
            })
            .collect();
        far.sort_by_key(|&p| std::cmp::Reverse(placed[p].start.abs_diff(bottom)));
        let blank = Arc::new(Line::default());
        for p in far {
            if drawn(&self.pages) <= PAGES_KEPT {
                break;
            }
            let at = placed[p].clone();
            let row = self.pages[..p].iter().map(|p| p.rows).sum::<usize>();
            let rows = self.pages[p].rows;
            self.forget(row..row + rows);
            self.rows.splice(
                row..row + rows,
                (0..at.len()).map(|_| Row {
                    line: blank.clone(),
                    rest: None,
                    link: None,
                    tag: None,
                    buttons: Vec::new(),
                    opens: false,
                    over: false,
                    bar: None,
                    written: None,
                }),
            );
            self.shown.splice(
                at.clone(),
                (0..at.len()).map(|_| Shown {
                    line: blank.clone(),
                    link: None,
                    joins: None,
                    opens: 0,
                    first: true,
                    buttons: Vec::new(),
                    bar: None,
                    role: Role::Plain,
                    flags: FLAG_EMPTY,
                }),
            );
            self.wrapped = self.wrapped + at.len() - rows;
            self.pages[p].rows = at.len();
            self.pages[p].drawn = false;
            if let Some(selection) = &self.selection
                && selection.anchor.0.max(selection.head.0) >= at.start
                && selection.anchor.0.min(selection.head.0) < at.end
            {
                self.selection = None;
            }
            // The place found, if in the page, is the next one out of it.
            if let Some(f) = &mut self.finding
                && f.laid == self.laid
                && f.at != AGAIN
            {
                let before = f.hits.partition_point(|(start, _)| start.0 < at.start);
                let after = f.hits.partition_point(|(start, _)| start.0 < at.end);
                f.hits.drain(before..after);
                f.at = match f.at {
                    at if at < before => at,
                    at if at >= after => at - (after - before),
                    _ => before.min(f.hits.len().saturating_sub(1)),
                };
                f.laid = self.laid + 1;
            }
            self.linked = None;
            self.laid += 1;
        }
        self.placed = None;
    }

    /// Where each page is drawn in `shown`, as [`Screen::place_pages`] last
    /// laid it out.
    fn placed(&self) -> &[std::ops::Range<usize>] {
        self.placed.as_ref().map_or(&[], |(_, placed)| placed)
    }

    /// Where each page is drawn in `shown`, once its rows are wrapped,
    /// worked out again only when they were laid out anew.
    fn place_pages(&mut self) {
        if let Some((laid, _)) = &self.placed
            && *laid == self.laid
        {
            return;
        }
        let mut placed = Vec::new();
        let (mut row, mut at) = (0, 0);
        for page in &self.pages {
            let end = row + page.rows;
            if end > self.wrapped {
                break;
            }
            let start = at;
            while row < end {
                at += 1;
                while self.shown.get(at).is_some_and(|shown| !shown.first) {
                    at += 1;
                }
                row += 1;
            }
            placed.push(start..at);
        }
        self.placed = Some((self.laid, placed));
    }

    /// Up (`rows` > 0) or down the conversation.
    pub fn scroll(&mut self, rows: isize) {
        let most = self.most(self.area.height as usize);
        self.back = self.back.saturating_add_signed(rows).min(most);
        if rows < 0 && self.back == 0 {
            self.reading_live = false;
        }
    }

    /// The view shows the first row drawn: as far back as it goes.
    pub fn at_first_row(&self) -> bool {
        self.back >= self.most(self.area.height as usize)
    }

    /// How far back the view can go with `height` rows: to the first row.
    fn most(&self, height: usize) -> usize {
        self.shown.len().saturating_sub(height)
    }

    /// A page up or down.
    pub fn page(&mut self, up: bool) {
        let page = (self.area.height as isize - 2).max(1);
        self.scroll(if up { page } else { -page });
    }

    /// Let go of the selection; whether there was one.
    pub fn unselect(&mut self) -> bool {
        self.selection.take().is_some()
    }

    /// The selected text, as it was written.
    pub fn selected(&self) -> Option<String> {
        let selection = self.selection.as_ref()?;
        let (start, end) = self.extent(selection);
        let text = self.text(start, end);
        (!text.trim().is_empty()).then_some(text)
    }

    /// How many rows the conversation takes at `width`.
    pub fn height(&mut self, width: usize) -> usize {
        self.layout(width);
        self.shown.len()
    }

    /// The rows wrapped to `width`, those written since kept in view while
    /// the view is scrolled up, and the oldest let go once there are too
    /// many.
    fn layout(&mut self, width: usize) {
        self.wrap(width);
        self.trim();
    }

    /// The rows not yet wrapped to `width` wrapped, all of them when it
    /// changed.
    fn wrap(&mut self, width: usize) {
        if width != self.width {
            // Laid again at another width, the rows a picked link was on
            // are gone: it is picked again from the keys, never followed
            // from where it was. Lines just replaced were laid at none: the
            // draw keeps a pick only where its link still is.
            if self.width != 0 {
                self.link_pick = None;
            }
            self.width = width;
            self.shown.clear();
            self.wrapped = 0;
            self.relaid = 0;
            self.selection = None;
            self.linked = None;
            self.laid += 1;
        }
        let before = self.shown.len();
        self.laid += usize::from(self.wrapped < self.rows.len());
        for row in &self.rows[self.wrapped..] {
            lay(row, width, &mut self.shown);
        }
        self.wrapped = self.rows.len();
        let relaid = std::mem::take(&mut self.relaid);
        if self.reading() && before > 0 {
            self.back =
                (self.back.saturating_add(self.shown.len() - before)).saturating_sub(relaid);
        }
    }

    /// The times of the messages ending in `rows`, about to go: a page
    /// drawn again brings its own back, so only what is drawn is kept.
    fn forget(&mut self, rows: std::ops::Range<usize>) {
        if self.dates.is_empty() {
            return;
        }
        for row in &self.rows[rows] {
            if let Some(Tag::End(node)) = row.tag {
                self.dates.remove(&node);
            }
        }
    }

    /// The oldest rows let go, a batch at a time, once new ones written
    /// pass what is kept and the view is below them: not for older ones
    /// drawn above, nor for the rows wrapped anew at another width.
    fn trim(&mut self) {
        let paged = self.pages.iter().map(|p| p.rows).sum::<usize>();
        let rows = self.rows.len() - paged;
        if std::mem::take(&mut self.grew) && rows > KEEP + KEEP / 4 {
            // The pages over the rows that go, go with them.
            let drop = paged + rows - KEEP;
            let mut firsts = 0;
            let gone = (self.shown.iter())
                .position(|shown| {
                    firsts += usize::from(shown.first);
                    firsts > drop
                })
                .unwrap_or(self.shown.len());
            let view = self
                .shown
                .len()
                .saturating_sub(self.back + self.area.height as usize);
            if gone <= view {
                self.forget(0..drop);
                self.rows.drain(..drop);
                self.wrapped -= drop;
                self.shown.drain(..gone);
                self.pages.clear();
                self.placed = None;
                self.trimmed = true;
                self.selection = None;
                self.linked = None;
                self.laid += 1;
            }
        }
    }

    /// Look for `query` in the rows, case aside unless it has a capital,
    /// and show the newest place it is, at the bottom of the view or above.
    pub fn find(&mut self, query: &str) {
        let bottom = self.shown.len() - self.back.min(self.shown.len());
        let hits = self.hits(query);
        let at = nearest(&hits, bottom);
        self.finding = Some(Finding {
            query: query.to_owned(),
            hits,
            at,
            laid: self.laid,
        });
        self.reveal();
    }

    /// The next place the text found is: older, or newer, round to the
    /// other end past the last.
    pub fn find_next(&mut self, older: bool) {
        let bottom = self.shown.len() - self.back.min(self.shown.len());
        let Some(finding) = &mut self.finding else {
            return;
        };
        let count = finding.hits.len();
        if count == 0 {
            return;
        }
        let above = (finding.hits).partition_point(|(start, _)| start.0 < bottom);
        finding.at = match (older, finding.at < count) {
            (true, true) => (finding.at + count - 1) % count,
            (false, true) => (finding.at + 1) % count,
            // No place yet, as when none was until pages were drawn: the
            // nearest the view, that way.
            (true, false) => (above + count - 1) % count,
            (false, false) => above % count,
        };
        self.reveal();
    }

    /// A page let go between the place found and the next one, `older`
    /// or newer, round past the last as stepping goes, the nearest it,
    /// but those `looked` through already: to draw before stepping, so
    /// what it holds is found too.
    pub fn find_gap(&mut self, older: bool, looked: &[u64]) -> Option<u64> {
        // Nothing looked for, nothing to draw for it.
        let finding = (self.finding.as_ref())
            .filter(|f| !f.query.is_empty() && f.at != AGAIN && f.laid == self.laid)?;
        let bottom = self.shown.len() - self.back.min(self.shown.len());
        let starts: Vec<usize> = finding.hits.iter().map(|(start, _)| start.0).collect();
        let at = finding.at;
        // The place shown and those either side; with none, the view's.
        let (here, prev, next) = match starts.get(at) {
            Some(&here) => (
                here,
                at.checked_sub(1).map(|at| starts[at]),
                starts.get(at + 1).copied(),
            ),
            None => (
                bottom,
                starts.iter().rev().find(|s| **s < bottom).copied(),
                starts.iter().find(|s| **s >= bottom).copied(),
            ),
        };
        let end = self.shown.len();
        // Up to the next place; past the last, round from the other end.
        let ranges = match older {
            true => [
                (prev.unwrap_or(0), here),
                match prev {
                    Some(_) => (end, end),
                    None => (starts.last().copied().unwrap_or(here), end),
                },
            ],
            false => [
                (here, next.unwrap_or(end)),
                match next {
                    Some(_) => (0, 0),
                    None => (0, starts.first().copied().unwrap_or(here)),
                },
            ],
        };
        self.place_pages();
        let placed = self.placed();
        ranges.into_iter().find_map(|(from, to)| {
            let gaps = (self.pages.iter().zip(placed))
                .filter(|(page, at)| !page.drawn && at.start < to && from < at.end)
                .filter(|(page, _)| !looked.contains(&page.id));
            let nearest = match older {
                true => gaps.max_by_key(|(_, at)| at.start),
                false => gaps.min_by_key(|(_, at)| at.start),
            };
            nearest.map(|(page, _)| page.id)
        })
    }

    /// Stop finding, the view left where it is.
    pub fn end_find(&mut self) {
        self.finding = None;
    }

    /// Which place of how many the view shows, when finding.
    pub fn found(&self) -> Option<(usize, usize)> {
        let finding = self.finding.as_ref()?;
        let count = finding.hits.len();
        Some(((finding.at + 1).min(count), count))
    }

    /// The view moved so the place found is in it, midway if it was out.
    fn reveal(&mut self) {
        let Some(&(start, end)) = (self.finding.as_ref()).and_then(|f| f.hits.get(f.at)) else {
            return;
        };
        let height = self.area.height as usize;
        let bottom = self.shown.len() - self.back.min(self.shown.len());
        if start.0 >= bottom.saturating_sub(height) && end.0 < bottom {
            return;
        }
        let bottom = (start.0 + height.div_ceil(2)).min(self.shown.len());
        self.back = (self.shown.len() - bottom).min(self.most(height));
    }

    /// Every place `query` is in the rows, read whole over the rows a line
    /// was wrapped onto, without their leads.
    fn hits(&self, query: &str) -> Vec<(Spot, Spot)> {
        if query.is_empty() {
            return Vec::new();
        }
        let fold = !query.chars().any(char::is_uppercase);
        let query = match fold {
            true => query.to_lowercase(),
            false => query.to_owned(),
        };
        let mut hits = Vec::new();
        // On a line of printable ASCII each byte takes one cell. Keep
        // where its rows start to place even a match across a wrap
        // without mapping every grapheme to a cell.
        let mut text = String::new();
        let mut starts = Vec::<(usize, usize, usize)>::new();
        let mut first = 0;
        for row in 0..=self.shown.len() {
            let shown = self.shown.get(row);
            if shown.is_none_or(|shown| shown.joins.is_none()) {
                if text.contains(&query) {
                    let mut spans = self.shown[first..row].iter().flat_map(|r| &r.line.spans);
                    if spans.all(|s| s.content.bytes().all(|b| (b' '..=b'~').contains(&b))) {
                        let spot = |byte| {
                            let end = starts.partition_point(|&(start, _, _)| start <= byte);
                            let (start, row, lead) = starts[end - 1];
                            (row, lead + (byte - start))
                        };
                        for (from, found) in text.match_indices(&query) {
                            let (row, col) = spot(from + found.len() - 1);
                            hits.push((spot(from), (row, col + 1)));
                        }
                    } else {
                        self.place(&query, fold, first..row, &mut hits);
                    }
                }
                text.clear();
                starts.clear();
                first = row;
            }
            let Some(shown) = shown else {
                break;
            };
            let spans = shown.line.spans.iter();
            if spans
                .clone()
                .any(|s| s.content.contains(crate::image::PLACEHOLDER))
            {
                continue;
            }
            // Past the row's lead, as its cells are below.
            let mut column = 0;
            let lead = shown.joins.unwrap_or(0);
            starts.push((text.len(), row, lead));
            for span in spans {
                let content = span.content.as_ref();
                if column >= lead && content.is_ascii() {
                    let from = text.len();
                    text.push_str(content);
                    if fold {
                        text[from..].make_ascii_lowercase();
                    }
                    continue;
                }
                for c in content.chars() {
                    if column < lead {
                        column += c.width().unwrap_or(0);
                        continue;
                    }
                    match fold {
                        true => text.extend(c.to_lowercase()),
                        false => text.push(c),
                    }
                }
            }
        }
        hits
    }

    /// Where `query` is in the line drawn over `rows`, added to `hits`.
    fn place(
        &self,
        query: &str,
        fold: bool,
        rows: std::ops::Range<usize>,
        hits: &mut Vec<(Spot, Spot)>,
    ) {
        // The line's text, and where each of its characters is drawn.
        let (mut text, mut at) = (String::new(), Vec::<(usize, Spot, usize)>::new());
        for row in rows {
            let shown = &self.shown[row];
            let spans = shown.line.spans.iter();
            if spans
                .clone()
                .any(|s| s.content.contains(crate::image::PLACEHOLDER))
            {
                continue;
            }
            let lead = shown.joins.unwrap_or(0);
            let mut column = 0;
            for g in spans.flat_map(|span| span.content.graphemes(true)) {
                // A mark that takes no cell goes with the one before.
                let wide = match (g.width(), column) {
                    (0, 0) => 1,
                    (0, _) => 0,
                    (wide, _) => wide,
                };
                if column < lead || (wide == 0 && column == lead) {
                    column += wide;
                    continue;
                }
                if wide > 0 {
                    at.push((text.len(), (row, column), wide));
                }
                match fold {
                    true => text.extend(g.chars().flat_map(char::to_lowercase)),
                    false => text.push_str(g),
                }
                column += wide;
            }
        }
        for (from, found) in text.match_indices(query) {
            let cell = |byte| at.partition_point(|(b, _, _)| *b <= byte) - 1;
            let start = at[cell(from)].1;
            let (_, (row, column), wide) = at[cell(from + found.len() - 1)];
            hits.push((start, (row, column + wide)));
        }
    }

    /// Whether a click in the last viewport could reach this link.
    pub fn shows_link(&self, link: &str) -> bool {
        self.links.iter().any(|(.., url)| url == link)
    }

    /// The agent named lowest in the rows drawn last: the conversation's
    /// newest mention of one in view.
    pub fn last_agent(&self) -> Option<String> {
        (self.links.iter().rev())
            .find_map(|(.., url)| url.strip_prefix(crate::links::AGENT))
            .map(str::to_owned)
    }

    /// The links found again at the next draw: a word read anew may open
    /// something now, as an agent's name the daemon has just answered for.
    pub fn relink(&mut self) {
        self.linked = None;
    }

    /// Draw the rows that fit `area` of `buf`: the newest, or those the
    /// view is scrolled to, the selection reversed and links underlined.
    /// `file` is where a word that may be a path opens, if it is one.
    pub fn render(&mut self, area: Rect, buf: &mut Buffer, file: impl Fn(&str) -> Option<String>) {
        self.layout(area.width as usize);
        let height = area.height as usize;
        // Scrolled up, the view keeps its top row when the rows under it
        // take more or less room, as a reply's open lines or a taller
        // composer do: only the newest rows, followed, stay at the bottom.
        if let Some(before) = self.tall.replace(height)
            && self.reading()
        {
            self.back = self.back.saturating_add(before).saturating_sub(height);
        }
        if let Some((row, above)) = self.go_to.take() {
            let at = (self.shown.iter().enumerate())
                .filter(|(_, shown)| shown.first)
                .nth(row)
                .map_or(0, |(at, _)| at)
                .saturating_sub(above);
            self.back = self.shown.len().saturating_sub(at + height);
        }
        if let Some(top) = self.top_row.take() {
            self.back = self.shown.len().saturating_sub(top + height);
        }
        if let Some((row, below)) = self.keep.take() {
            let at = (self.shown.iter().enumerate())
                .filter(|(_, shown)| shown.first)
                .nth(row)
                .map_or(0, |(at, _)| at);
            let bottom = self.shown.len() - self.back.min(self.shown.len());
            let top = bottom.saturating_sub(height);
            let end = (at + below + 1).min(self.shown.len());
            // Near the top it goes all the way, the heading above it shown.
            if at < top && end <= height {
                self.back = self.most(height);
            } else if at < top {
                self.back = self.shown.len().saturating_sub(at + height);
            } else if end > bottom {
                self.back = self.shown.len() - end;
            }
        }
        if let Some(tag) = self.reveal.take()
            && let Some(rows) = self.shown_tagged(tag)
        {
            let bottom = self.shown.len() - self.back.min(self.shown.len());
            let top = bottom.saturating_sub(height);
            let tall = rows.len();
            let seen = match tall <= height {
                true => rows.start >= top && rows.end <= bottom,
                false => rows.start >= top && rows.start < bottom,
            };
            if !seen {
                let bottom = match tall <= height {
                    true => rows.end + (height - tall) / 2,
                    false => rows.start.saturating_sub(1) + height,
                };
                self.back = self.shown.len() - bottom.min(self.shown.len());
            }
        }
        self.back = self.back.min(self.most(height));
        let bottom = self.shown.len() - self.back;
        let top = bottom.saturating_sub(height);
        self.area = area;
        self.top = top;
        self.drawn = bottom - top;
        for (y, shown) in self.shown[top..bottom].iter().enumerate() {
            // A band behind the line fills the row; the person's band
            // a column past it at each end, the blank columns beside the
            // conversation, so their words never sit on its edge.
            if let Some(bg) = shown.line.style.bg {
                let band = bg == crate::look::BAND;
                let before = u16::from(band && area.x > 0);
                let after = u16::from(band && area.right() < buf.area.right());
                let row = Rect::new(
                    area.x - before,
                    area.y + y as u16,
                    area.width + before + after,
                    1,
                );
                buf.set_style(row, Style::new().bg(bg));
            }
            buf.set_line(area.x, area.y + y as u16, &shown.line, area.width);
            if let Some(slot) = shown.bar
                && area.width > 0
            {
                crate::look::bar_cell(&mut buf[(area.x, area.y + y as u16)], slot);
            }
        }
        // The mark of rows brought into view, on a beat: reversed, as
        // the footer's `?` beats.
        let now = Instant::now();
        if let Some((tag, mark, pulse)) = &self.beat
            && pulse.on(now)
            && let Some(rows) = self.shown_tagged(*tag)
        {
            let cells = (rows.start.max(top)..rows.end.min(bottom)).flat_map(|row| {
                let y = area.y + (row - top) as u16;
                (area.x..area.right()).map(move |x| (x, y))
            });
            if let Some(at) = cells.into_iter().find(|at| buf[*at].symbol() == *mark) {
                crate::footer::beat_cell(&mut buf[at]);
            }
        } else if self
            .beat
            .as_ref()
            .is_some_and(|(_, _, pulse)| !pulse.moving(now))
        {
            self.beat = None;
        }
        let drawn = Rect {
            height: (bottom - top) as u16,
            ..area
        };
        if self.linked != Some((top, bottom, self.width, area)) {
            self.linked = Some((top, bottom, self.width, area));
            self.links = self.find_links(drawn, &file);
            // A link picked from the keys and in view stays picked only
            // where a link to the same place is still drawn.
            if let Some((row, from, url)) = &self.link_pick
                && (top..bottom).contains(row)
                && !(self.links.iter()).any(|(y, f, _, u)| {
                    top + usize::from(y - area.y) == *row && f == from && u == url
                })
            {
                self.link_pick = None;
            }
        }
        // The link picked from the keys, reversed as a list's pick is.
        if let Some((row, from, _)) = &self.link_pick
            && (top..bottom).contains(row)
            && let Some((y, _, to, _)) = (self.links.iter())
                .find(|(y, f, ..)| top + usize::from(y - area.y) == *row && f == from)
        {
            for x in *from..(*to).min(area.right()) {
                let cell = &mut buf[(x, *y)];
                cell.set_style(cell.style().add_modifier(Modifier::REVERSED));
            }
        }
        for (y, from, to, url) in &self.links {
            // An agent's name in the agents' color, as a button is drawn:
            // never underlined.
            if url.starts_with(crate::links::AGENT) {
                for x in *from..(*to).min(area.right()) {
                    buf[(x, *y)].set_fg(Color::Blue);
                }
            }
            if url.starts_with(BUTTON) {
                continue;
            }
            let row = top + (y - area.y) as usize;
            if self
                .shown
                .get(row)
                .is_some_and(|shown| shown.link.is_some())
            {
                continue;
            }
            for x in *from..*to {
                let cell = &mut buf[(x, *y)];
                // A picture is not underlined: the line would cross it.
                if !cell.symbol().starts_with(crate::image::PLACEHOLDER) {
                    cell.set_style(cell.style().add_modifier(Modifier::UNDERLINED));
                }
            }
        }
        if let Some(finding) = &self.finding
            && finding.laid != self.laid
        {
            let (query, at) = (finding.query.clone(), finding.at);
            let hits = self.hits(&query);
            self.finding = Some(Finding {
                at: match at {
                    AGAIN => nearest(&hits, bottom),
                    at => at.min(hits.len().saturating_sub(1)),
                },
                query,
                hits,
                laid: self.laid,
            });
        }
        if let Some(finding) = &self.finding {
            for (i, (start, end)) in finding.hits.iter().enumerate() {
                if end.0 < top || start.0 >= bottom {
                    continue;
                }
                let style = match i == finding.at {
                    true if crate::look::no_color() => Style::new().reversed(),
                    true => Style::new().fg(Color::Black).bg(Color::Yellow),
                    false => Style::new().fg(Color::Yellow).underlined(),
                };
                let rows = (self.shown.iter().enumerate())
                    .take(end.0.min(bottom - 1) + 1)
                    .skip(start.0.max(top));
                for (row, shown) in rows {
                    let from = if row == start.0 { start.1 } else { 0 };
                    let to = match row == end.0 {
                        true => end.1,
                        false => shown.line.width(),
                    };
                    let y = area.y + (row - top) as u16;
                    for x in from..to.min(area.width as usize) {
                        buf[(area.x + x as u16, y)].set_style(style);
                    }
                }
            }
        }
        // The message under the mouse shows its reply mark in place of its
        // bullet, muted as the gutter's marks are.
        self.reply = None;
        self.react = None;
        self.listen_marks.clear();
        let hovered = self.hovered();
        if let Some(Hovered {
            first: at,
            top: over,
            node,
            ..
        }) = hovered
            && (top..bottom).contains(&at)
        {
            let y = area.y + (at - top) as u16;
            buf[(area.x, y)]
                .set_symbol(REPLY)
                .set_style(Style::new().add_modifier(Modifier::DIM));
            self.reply = Some((y, area.x, node));
            // Its handle and when it was written, muted, at the top right
            // edge of the message: the right end of the row over it, and
            // over the `↳` hung over it when it has one, only a row on
            // screen with nothing on it, the gap over an agent's words or
            // the band's over the person's, so the mark never covers
            // anything and no row is made wider.
            if over > top
                && self.shown[over - 1].line.width() == 0
                && let Some(written) = self.dates.get(&node)
            {
                let when = (written.handle.iter().cloned())
                    .chain(written.ms.map(crate::stamp::written))
                    .collect::<Vec<_>>()
                    .join(" · ");
                let wide = when.width() as u16;
                // Ending in the conversation's last column, where the
                // footer ends and the words wrap: on the person's band, a
                // column inside its end, as the `›` is inside its start.
                if area.width >= wide {
                    buf.set_string(
                        area.right() - wide,
                        area.y + (over - 1 - top) as u16,
                        when,
                        Style::new().add_modifier(Modifier::DIM),
                    );
                }
            }
        }
        // A margin note under the mouse shows when it was last put up or
        // changed where a message shows when it was written: the right
        // end of the empty row over it, never a row of its own.
        if hovered.is_none()
            && let Some((at, ms)) = self.hovered_note()
            && at > top
            && at < bottom
            && self.shown[at - 1].line.width() == 0
        {
            let when = crate::stamp::written(ms);
            let wide = when.width() as u16;
            if area.width > 2 * GUTTER + wide {
                buf.set_string(
                    area.x + area.width - GUTTER - wide,
                    area.y + (at - 1 - top) as u16,
                    when,
                    Style::new().add_modifier(Modifier::DIM),
                );
            }
        }
        // An agent's message under the mouse shows the react mark where
        // its reactions go, after any there, muted as the reply mark is.
        // The row under the last drawn is the screen's while there is
        // room for it in the area, or it is the spare row under the area.
        let under = bottom - top < height || self.spare;
        // Where a message's react mark goes on screen, if it is on screen.
        let drawn = buf.area;
        let on_screen = |screen: &Self, end: usize, node: i64| {
            let (at, x) = screen.react_spot(end, node)?;
            let on = at >= top
                && (at < bottom || (at == screen.shown.len() && at == bottom && under))
                && x < area.width as usize;
            let (y, x) = (area.y + at.checked_sub(top)? as u16, area.x + x as u16);
            (on && drawn.contains((x, y).into())).then_some((y, x))
        };
        if let Some(hovered) = hovered.filter(|hovered| !hovered.mine)
            && let Some((y, x)) = on_screen(self, hovered.end, hovered.node)
        {
            buf[(x, y)]
                .set_symbol(REACT)
                .set_style(Style::new().add_modifier(Modifier::DIM));
            self.react = Some((y, x, hovered.node));
            // The listen mark, muted as the react mark is, where there is
            // room; lit instead on the message being read, below.
            let x = x + LISTEN_PAST_REACT;
            if self.listen && self.lit != Some(hovered.node) && x < area.right() {
                buf[(x, y)]
                    .set_symbol(LISTEN)
                    .set_style(Style::new().add_modifier(Modifier::DIM));
                self.listen_marks.push((y, x, hovered.node));
            }
        }
        // The message being read keeps its listen mark without the mouse,
        // in the hue of the voice's bars, in the cell it has under the
        // mouse: the react mark's cells before it stay empty.
        if self.listen
            && let Some(node) = self.lit
            && let Some(end) = (0..self.shown.len().min(bottom))
                .rev()
                .find(|&at| self.shown[at].role == Role::End(node))
            && let Some((y, x)) = on_screen(self, end, node)
            && x + LISTEN_PAST_REACT < area.right()
        {
            let x = x + LISTEN_PAST_REACT;
            buf[(x, y)]
                .set_symbol(LISTEN)
                .set_style(Style::new().fg(crate::voice::AGENTS));
            self.listen_marks.push((y, x, node));
        }
        if let Some(selection) = &self.selection {
            let (start, end) = self.extent(selection);
            let rows = (self.shown.iter().enumerate())
                .take(end.0.min(bottom.saturating_sub(1)) + 1)
                .skip(start.0.max(top));
            for (row, shown) in rows {
                if row < start.0 || row >= bottom {
                    continue;
                }
                let from = if row == start.0 { start.1 } else { 0 };
                let to = match row == end.0 {
                    true => end.1,
                    false => shown.line.width().max(from + 1),
                };
                let y = area.y + (row - top) as u16;
                for x in from..to.min(area.width as usize) {
                    let cell = &mut buf[(area.x + x as u16, y)];
                    // One look whatever the text's colors, as a terminal's own.
                    cell.set_fg(Color::Reset).set_bg(Color::Reset);
                    cell.modifier = (cell.modifier - Modifier::DIM) | Modifier::REVERSED;
                }
            }
        }
    }

    /// The first shown line of the logical row containing shown index `at`.
    fn first_of(&self, mut at: usize) -> Option<usize> {
        loop {
            if self.shown.get(at)?.first {
                return Some(at);
            }
            at = at.checked_sub(1)?;
        }
    }

    /// The first shown line of the logical row immediately before `first`
    /// (where `first` is itself a row's first shown line).
    fn prev_row(&self, first: usize) -> Option<usize> {
        self.first_of(first.checked_sub(1)?)
    }

    /// The first shown line of the logical row immediately after `first`
    /// (where `first` is itself a row's first shown line), or `None` if
    /// `first` is the last laid-out row.
    fn next_row(&self, first: usize) -> Option<usize> {
        let mut at = first + 1;
        while at < self.shown.len() && !self.shown[at].first {
            at += 1;
        }
        (at < self.shown.len()).then_some(at)
    }

    /// The message under the mouse. A message opens on a row that starts
    /// with the agent's `• ` or the person's `› ` and ends on the row
    /// tagged [`Tag::End`]; a row between another opening and that end (a
    /// call, a note) belongs to no message. The rows right under its end,
    /// the rows hung right under it (reactions, picked, `└` rows) and the
    /// blank row after them, are its too, as is the spare row under the
    /// conversation for its newest message, so the mouse reaches the react
    /// mark drawn there.
    /// The margin note under the mouse: the first shown line of its
    /// first row, and when it was last put up or changed. Its rows run
    /// from that first row to the empty row over the next note.
    fn hovered_note(&self) -> Option<(usize, i64)> {
        if !self.has_written {
            return None;
        }
        let (column, row) = self.hover?;
        if !self.area.contains((column, row).into())
            || self.selection.is_some()
            || usize::from(row - self.area.y) >= self.drawn
        {
            return None;
        }
        let (at, _) = self.spot(column, row)?;
        let cur = self.first_of(at)?;
        let is_note = |at: usize| matches!(self.shown[at].role, Role::Note(_) | Role::NoteUndated);
        if self.shown[cur].is_empty() && self.next_row(cur).is_some_and(is_note) {
            return None;
        }
        let mut head = cur;
        loop {
            match self.shown[head].role {
                Role::Note(ms) => return Some((head, ms)),
                Role::NoteUndated => return None,
                _ => head = self.prev_row(head)?,
            }
        }
    }

    fn hovered(&self) -> Option<Hovered> {
        if !self.has_ends {
            return None;
        }
        let (column, row) = self.hover?;
        if !self.reaches(column, row) || self.selection.is_some() {
            return None;
        }
        let (at, _) = self.spot(column, row)?;
        let mut cur = self.first_of(at)?;
        let is_blank = |at: usize| self.shown[at].role == Role::Plain && self.shown[at].is_empty();
        let is_hangs = |at: usize| matches!(self.shown[at].role, Role::Reactions(_) | Role::Hangs);
        let is_ends = |at: usize| is_hangs(at) || matches!(self.shown[at].role, Role::End(_));
        if let Some(prev) = self.prev_row(cur)
            && is_blank(cur)
            && is_ends(prev)
        {
            cur = prev;
        }
        while let Some(prev) = self.prev_row(cur)
            && is_hangs(cur)
        {
            cur = prev;
        }
        let mut end = None;
        let mut k = cur;
        loop {
            if k > cur && self.shown[k].is_opens() {
                return None;
            }
            if let Role::End(node) = self.shown[k].role {
                end = Some((k, node));
                break;
            }
            let Some(next) = self.next_row(k) else {
                break;
            };
            k = next;
        }
        let (end, node) = end?;
        let mut first = cur;
        while !self.shown[first].is_opens() {
            first = self.prev_row(first)?;
        }
        // A hint hung over it is its too: its time goes over the hint.
        let top = match self.prev_row(first) {
            Some(over) if self.shown[over].is_over() => over,
            _ => first,
        };
        Some(Hovered {
            first,
            top,
            node,
            end,
            mine: self.shown[first].is_mine(),
        })
    }

    /// Where the react mark of the agent's message `hovered` goes, as a
    /// row in `shown` and a column: always under the message, never
    /// beside its words. A space past the pill of its reactions when it
    /// has some; else on the blank row under it and the rows hung right
    /// under it (its `└` rows), in the column a first reaction's emoji
    /// takes inside its pill; else, with no row under it in the
    /// conversation yet, on the row under the conversation's last
    /// (`shown.len()`), which is drawn only where there is room for it.
    fn react_spot(&self, end: usize, node: i64) -> Option<(usize, usize)> {
        let mut row = self.next_row(end);
        let mut pill = None;
        while let Some(at) = row
            && matches!(self.shown[at].role, Role::Reactions(_) | Role::Hangs)
        {
            if self.shown[at].role == Role::Reactions(node) {
                pill = Some(at);
            }
            row = self.next_row(at);
        }
        if let Some(pill) = pill {
            let next = self.next_row(pill).unwrap_or(self.shown.len());
            let at = next.checked_sub(1)?;
            return Some((at, self.shown[at].line.width() + 1));
        }
        match row {
            Some(at) if self.shown[at].role == Role::Plain && self.shown[at].is_empty() => {
                Some((at, 3))
            }
            Some(_) => None,
            None => Some((self.shown.len(), 3)),
        }
    }

    /// The node of the message whose reply mark is at a cell, if one is.
    fn reply_at(&self, column: u16, row: u16) -> Option<i64> {
        let (y, x, node) = self.reply?;
        (row == y && (x..x + 2).contains(&column)).then_some(node)
    }

    /// The node of the agent's message whose react mark is at a cell, if
    /// one is: the cell either side of the mark too, as the reply mark's.
    fn react_at(&self, column: u16, row: u16) -> Option<i64> {
        let (y, x, node) = self.react?;
        (row == y && (x.saturating_sub(1)..x + 2).contains(&column)).then_some(node)
    }

    /// The node of the agent's message whose listen mark is at a cell, if
    /// one is: the cell either side of the mark too, as the react mark's.
    fn listen_at(&self, column: u16, row: u16) -> Option<i64> {
        (self.listen_marks.iter())
            .find(|(y, x, _)| row == *y && (x - 1..x + 2).contains(&column))
            .map(|(_, _, node)| *node)
    }

    /// The cells of the links drawn last, from `buf` they were drawn in,
    /// each link's first opening an OSC 8 hyperlink and its last closing
    /// it: written again over themselves, they let the terminal's own
    /// link click (Cmd+click) open the file or page outside Sonny.
    pub fn link_cells(&self, buf: &Buffer) -> Vec<(u16, u16, Cell)> {
        let mut cells = Vec::new();
        for (y, from, to, url) in self
            .links
            .iter()
            .filter(|(.., url)| !url.starts_with(BUTTON))
        {
            // The line a preview opens at is no part of the file's address.
            let url = match url.starts_with("file://") {
                true => url.split('#').next().unwrap_or(url),
                false => url,
            };
            // The cells a character starts in: the column a wide one
            // goes on into is drawn by it, and written over would cut it.
            let mut glyphs = Vec::new();
            let mut x = *from;
            while x < *to {
                glyphs.push(x);
                x += buf[(x, *y)].symbol().width().max(1) as u16;
            }
            let last = glyphs.len().saturating_sub(1);
            for (at, x) in glyphs.into_iter().enumerate() {
                let mut cell = buf[(x, *y)].clone();
                let mut symbol = cell.symbol().to_owned();
                if at == 0 {
                    symbol = format!("\x1b]8;;{url}\x1b\\{symbol}");
                }
                if at == last {
                    symbol.push_str("\x1b]8;;\x1b\\");
                }
                cell.set_symbol(&symbol);
                cells.push((x, *y, cell));
            }
        }
        cells
    }

    /// The links in the rows just drawn, as `links::cells` finds them.
    /// An address cut over rows is read whole, rows past the screen's
    /// edges included, and only its part on screen is kept.
    fn find_links(
        &self,
        drawn: Rect,
        file: impl Fn(&str) -> Option<String>,
    ) -> Vec<(u16, u16, u16, String)> {
        if drawn.height == 0 {
            return Vec::new();
        }
        // A row a word goes on in from the row above: in a table's cell
        // too.
        let cut = |row: usize| {
            self.cut(row)
                || !crate::links::Goes::of(&self.shown[row].line)
                    .cells
                    .is_empty()
        };
        let (top, bottom) = (self.top, self.top + drawn.height as usize);
        let mut from = top;
        while from > 0 && top - from < LINK_ROWS && cut(from) {
            from -= 1;
        }
        // Below, also a row after one that ends underlined: the words of a
        // link drawn without its address may go on there to its mark.
        let ends_underlined = |row: usize| {
            let line = &self.shown[row].line;
            (line.spans.iter().rev())
                .find(|span| !span.content.trim().is_empty())
                .is_some_and(|span| {
                    (line.style.patch(span.style).add_modifier).contains(Modifier::UNDERLINED)
                })
        };
        let mut to = bottom;
        while to < self.shown.len()
            && to - bottom < LINK_ROWS
            && (cut(to) || ends_underlined(to - 1))
        {
            to += 1;
        }
        let mut rows = Buffer::empty(Rect::new(0, 0, drawn.width, (to - from) as u16));
        for (y, shown) in self.shown[from..to].iter().enumerate() {
            rows.set_line(0, y as u16, &shown.line, drawn.width);
        }
        let goes: Vec<crate::links::Goes> = (self.shown[from..to].iter())
            .map(|shown| crate::links::Goes::of(&shown.line))
            .collect();
        let mut links: Vec<(u16, u16, u16, String)> = Vec::new();
        for (x, y, cell) in crate::links::cells(&rows, &goes, file) {
            let row = from + y as usize;
            if !(top..bottom).contains(&row) {
                continue;
            }
            let (x, y) = (drawn.x + x, drawn.y + (row - top) as u16);
            if let Some(rest) = cell.symbol().strip_prefix("\x1b]8;;") {
                let url = rest.split('\x1b').next().unwrap_or_default().to_owned();
                links.push((y, x, x + 1, url));
            }
            if let Some(last) = links.last_mut()
                && last.0 == y
            {
                last.2 = x + 1;
            }
        }
        // A row its line links opens there across its text, whatever was
        // read from its words but the agents they name, which open the
        // agent: found first, they are what a click on them finds.
        for (y, shown) in self.shown[top..bottom].iter().enumerate() {
            let Some(url) = &shown.link else {
                continue;
            };
            let y = drawn.y + y as u16;
            let text: String = (shown.line.spans.iter())
                .map(|span| span.content.as_ref())
                .collect();
            let from = text.width() - text.trim_start().width();
            let to = text.trim_end().width().min(drawn.width as usize);
            let (words, others): (Vec<_>, Vec<_>) = (links.drain(..))
                .partition(|link| link.0 == y && !link.3.starts_with(crate::links::AGENT));
            links = others;
            if from < to {
                links.push((y, drawn.x + from as u16, drawn.x + to as u16, url.clone()));
            }
            // A button's row keeps the addresses in its words, after it: a
            // click does what the button does, and the terminal's own link
            // click opens the address, whole however it was cut.
            if url.starts_with(BUTTON) {
                links.extend(words);
            }
        }
        // A picture opens what it was drawn from, bigger, in the pane.
        for (y, shown) in self.shown[top..bottom].iter().enumerate() {
            let y = drawn.y + y as u16;
            let mut x = 0;
            for span in &shown.line.spans {
                let width = span.width();
                if let Some(url) = crate::image::id(span).and_then(crate::image::source) {
                    let to = (x + width).min(drawn.width as usize);
                    if x < to {
                        links.push((y, drawn.x + x as u16, drawn.x + to as u16, url));
                    }
                }
                x += width;
            }
        }
        // Buttons on parts of a row, over whatever else is there: a link
        // under a button keeps the columns on either side of it.
        for (y, shown) in self.shown[top..bottom].iter().enumerate() {
            let y = drawn.y + y as u16;
            for (from, to, url) in &shown.buttons {
                let to = (*to).min(drawn.width);
                if *from >= to {
                    continue;
                }
                let (from, to) = (drawn.x + from, drawn.x + to);
                let mut kept = Vec::with_capacity(links.len() + 1);
                for link in links.drain(..) {
                    if link.0 != y || link.2 <= from || link.1 >= to {
                        kept.push(link);
                        continue;
                    }
                    if link.1 < from {
                        kept.push((y, link.1, from, link.3.clone()));
                    }
                    if to < link.2 {
                        kept.push((y, to, link.2, link.3));
                    }
                }
                links = kept;
                links.push((y, from, to, url.clone()));
            }
        }
        links
    }

    /// Whether a cell is the conversation's to hover: in its area, or on
    /// the spare row under it.
    fn reaches(&self, column: u16, row: u16) -> bool {
        let area = self.area;
        area.contains((column, row).into())
            || (self.spare && row == area.bottom() && (area.x..area.right()).contains(&column))
    }

    /// Whether the row right under the area drawn next is blank and the
    /// conversation's to mark: the window's open row, while nothing is
    /// written there or it is the gap over words streaming. The newest message's react mark goes there when the
    /// rows fill the area, so it is under the message, never beside it.
    pub fn spare_row(&mut self, spare: bool) {
        self.spare = spare;
    }

    /// Where on the screen's rows `(column, row)` falls, the column kept
    /// within the row's text.
    fn spot(&self, column: u16, row: u16) -> Option<Spot> {
        if self.shown.is_empty() {
            return None;
        }
        let y = (row.saturating_sub(self.area.y) as usize).min(self.drawn.saturating_sub(1));
        let at = (self.top + y).min(self.shown.len() - 1);
        let x = column.saturating_sub(self.area.x) as usize;
        Some((at, x.min(self.shown[at].line.width())))
    }

    /// The line pushed, and the column in it, under `(column, row)` on its
    /// first drawn row: where a card that knows its own lines reads a
    /// click. None off the drawn rows or on a row wrapped from above.
    pub fn line_at(&self, column: u16, row: u16) -> Option<(usize, usize)> {
        if !self.area.contains((column, row).into()) {
            return None;
        }
        let y = (row - self.area.y) as usize;
        let at = (y < self.drawn).then_some(self.top + y)?;
        if !self.shown.get(at)?.first {
            return None;
        }
        let line = self.shown[..at].iter().filter(|shown| shown.first).count();
        Some((line, (column - self.area.x) as usize))
    }

    /// The mouse, over the screen. Presses outside the conversation's
    /// rows let go of the selection.
    pub fn mouse(&mut self, event: ratatui::crossterm::event::MouseEvent) -> Option<Action> {
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEventKind};
        let inside = self.area.contains((event.column, event.row).into());
        match event.kind {
            MouseEventKind::ScrollUp => self.scroll(WHEEL as isize),
            MouseEventKind::ScrollDown => self.scroll(-(WHEEL as isize)),
            MouseEventKind::Moved => self.hover = Some((event.column, event.row)),
            // The listen mark: the message read aloud, or stopped.
            MouseEventKind::Down(MouseButton::Left)
                if let Some(node) = self.listen_at(event.column, event.row) =>
            {
                self.selection = None;
                return Some(Action::Open(format!("{BUTTON}listen/{node}")));
            }
            // The react mark, on the spare row under the rows too: the
            // message picked for the emoji sent next.
            MouseEventKind::Down(MouseButton::Left)
                if let Some(node) = self.react_at(event.column, event.row) =>
            {
                self.selection = None;
                return Some(Action::Open(format!("{BUTTON}react/{node}")));
            }
            MouseEventKind::Down(MouseButton::Left) if !inside => {
                self.selection = None;
            }
            // The reply mark: the message, quoted in the composer.
            MouseEventKind::Down(MouseButton::Left)
                if let Some(node) = self.reply_at(event.column, event.row) =>
            {
                self.selection = None;
                return Some(Action::Open(format!("{BUTTON}reply/{node}")));
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let spot = self.spot(event.column, event.row)?;
                let now = Instant::now();
                let clicks = match self.clicks {
                    Some((at, x, y, n))
                        if now.duration_since(at) < DOUBLE
                            && (x, y) == (event.column, event.row) =>
                    {
                        n % 3 + 1
                    }
                    _ => 1,
                };
                self.clicks = Some((now, event.column, event.row, clicks));
                if clicks == 1
                    && event.modifiers.contains(KeyModifiers::SHIFT)
                    && let Some(selection) = &mut self.selection
                {
                    selection.head = spot;
                    selection.dragged = true;
                    return None;
                }
                let unit = match clicks {
                    2 => Unit::Word,
                    3 => Unit::Line,
                    _ => Unit::Cell,
                };
                self.selection = Some(Selection {
                    anchor: spot,
                    head: spot,
                    unit,
                    dragged: false,
                });
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                // Past the top or bottom edge, the view moves with it.
                if event.row < self.area.y {
                    self.scroll(1);
                } else if event.row >= self.area.y + self.drawn as u16 {
                    self.scroll(-1);
                }
                let spot = self.spot(event.column, event.row)?;
                let selection = self.selection.as_mut()?;
                if spot != selection.head {
                    selection.head = spot;
                    selection.dragged = true;
                }
            }
            // A right click on an agent's name or row: the other way to it
            // than a click's, its tab or a look beside.
            MouseEventKind::Down(MouseButton::Right) => {
                let (.., url) = (self.links.iter()).find(|(y, from, to, _)| {
                    *y == event.row && (*from..*to).contains(&event.column)
                })?;
                let bot = (url.strip_prefix(crate::links::AGENT))
                    .or(url.strip_prefix(&format!("{BUTTON}task/")))?;
                return Some(Action::Open(format!("{BUTTON}other/{bot}")));
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let selection = self.selection.as_ref()?;
                if selection.dragged || selection.unit != Unit::Cell {
                    return self.selected().map(Action::Copy);
                }
                // A click: the link under it, if any.
                self.selection = None;
                return (self.links.iter())
                    .find(|(y, from, to, _)| {
                        *y == event.row && (*from..*to).contains(&event.column)
                    })
                    .map(|(.., url)| Action::Open(url.clone()));
            }
            _ => {}
        }
        None
    }

    /// The selection's first spot and the one after its last, its unit
    /// taken in whole.
    fn extent(&self, selection: &Selection) -> (Spot, Spot) {
        let (mut start, mut end) = match selection.anchor <= selection.head {
            true => (selection.anchor, selection.head),
            false => (selection.head, selection.anchor),
        };
        match selection.unit {
            // The cell under the mouse is selected too.
            Unit::Cell => end.1 = (end.1 + 1).min(self.shown[end.0].line.width()),
            Unit::Word => {
                start = self.word(start, true);
                end = self.word(end, false);
            }
            Unit::Line => {
                while start.0 > 0 && self.shown[start.0].joins.is_some() {
                    start.0 -= 1;
                }
                while (self.shown.get(end.0 + 1)).is_some_and(|next| next.joins.is_some()) {
                    end.0 += 1;
                }
                start.1 = 0;
                end.1 = self.shown[end.0].line.width();
            }
        }
        (start, end)
    }

    /// The row goes on with a word cut at the end of the row above.
    fn cut(&self, row: usize) -> bool {
        (self.shown.get(row))
            .is_some_and(|shown| shown.line.alignment == Some(crate::transcript::CUT))
    }

    /// Where the word at `spot` starts, or ends: a run without spaces, so
    /// a path or an address is one word, a word cut over rows whole, less
    /// the punctuation around it.
    fn word(&self, (row, column): Spot, starts: bool) -> Spot {
        let row_cells = |r: usize| cells(&self.shown[r].line);
        // A wide character's second column is part of it.
        let word = |g: &String| g.is_empty() || !g.trim().is_empty();
        // The word's cells, in order, and how many are before `column`.
        let mut before: Vec<(Spot, String)> = Vec::new();
        let (mut r, mut here) = (row, row_cells(row));
        let mut c = column.min(here.len());
        loop {
            while c > 0 && word(&here[c - 1]) {
                c -= 1;
                before.push(((r, c), here[c].clone()));
            }
            // Only the row's lead before it, in a row a word was cut onto.
            if r == 0 || !self.cut(r) || here[..c].iter().any(word) {
                break;
            }
            r -= 1;
            here = row_cells(r);
            c = here.len();
            if !here.last().is_some_and(word) {
                break;
            }
        }
        before.reverse();
        let clicked = before.len();
        let mut cells = before;
        let (mut r, mut here) = (row, row_cells(row));
        let mut c = column.min(here.len());
        loop {
            while c < here.len() && word(&here[c]) {
                cells.push(((r, c), here[c].clone()));
                c += 1;
            }
            if c < here.len() || !self.cut(r + 1) {
                break;
            }
            r += 1;
            here = row_cells(r);
            c = self.shown[r].joins.unwrap_or(0);
        }
        let is = |at: usize, set: &str| {
            let g = cells[at].1.as_str();
            !g.is_empty() && set.contains(g)
        };
        let (mut first, mut last) = (0, cells.len());
        while first < clicked && is(first, "(\"'[`<") {
            first += 1;
        }
        // A closing bracket the word opens stays: `len(values)`.
        let opened = |end: usize, open: &str| cells[first..end].iter().any(|(_, g)| g == open);
        while last > clicked + 1
            && is(last - 1, ".,;:!?)\"']`>")
            && !(is(last - 1, ")") && opened(last - 1, "("))
            && !(is(last - 1, "]") && opened(last - 1, "["))
        {
            last -= 1;
        }
        match starts {
            true => cells.get(first).map_or((row, column), |(spot, _)| *spot),
            false if last > clicked => {
                let ((r, c), _) = cells[last - 1];
                // A wide character's second column goes with it.
                let here = row_cells(r);
                let mut end = c + 1;
                while here.get(end).is_some_and(|g| g.is_empty()) {
                    end += 1;
                }
                (r, end)
            }
            false => (row, column),
        }
    }

    /// The text from `start` to `end`: rows a line was wrapped onto join
    /// it again without their leads, pictures are left out, and the indent
    /// the whole lines share goes.
    fn text(&self, start: Spot, end: Spot) -> String {
        // Each line, and whether it starts at its row's start.
        let mut lines: Vec<(String, bool)> = Vec::new();
        for (row, shown) in self.shown.iter().enumerate().take(end.0 + 1).skip(start.0) {
            let cells = cells(&shown.line);
            if cells
                .iter()
                .any(|g| g.starts_with(crate::image::PLACEHOLDER))
            {
                continue;
            }
            let lead = shown.joins.unwrap_or(shown.opens);
            let picked = if row == start.0 { start.1 } else { 0 };
            let from = picked.max(lead).min(cells.len());
            let to = if row == end.0 { end.1 } else { cells.len() };
            let part: String = cells[from..to.clamp(from, cells.len())].concat();
            match lines.last_mut() {
                Some((line, _)) if row > start.0 && shown.joins.is_some() => line.push_str(&part),
                _ => lines.push((part, picked <= lead)),
            }
        }
        let indent = |line: &str| line.len() - line.trim_start_matches(' ').len();
        let shared = (lines.iter())
            .filter(|(line, whole)| *whole && !line.trim().is_empty())
            .map(|(line, _)| indent(line))
            .min()
            .unwrap_or(0);
        lines
            .into_iter()
            .map(|(line, whole)| {
                let line = if whole {
                    &line[shared.min(indent(&line))..]
                } else {
                    &line[..]
                };
                line.trim_end().to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// A row a line was wrapped onto, as its lead of `columns` and the text
/// after it.
fn split(line: Line<'static>, columns: usize) -> (Line<'static>, Vec<Span<'static>>) {
    let (mut lead, mut text) = (Vec::new(), Vec::new());
    let mut left = columns;
    for span in line.spans {
        let style = line.style.patch(span.style);
        if span.content.is_empty() {
            // A link's words drawn alone end where it is put.
            if left == 0 && crate::links::is_words_end(&span) {
                text.push(span);
            }
            continue;
        }
        if left == 0 {
            text.push(Span::styled(span.content, style));
            continue;
        }
        let mut cut = span.content.len();
        let mut used = 0;
        for (at, grapheme) in span.content.grapheme_indices(true) {
            if used >= left {
                cut = at;
                break;
            }
            used += grapheme.width();
        }
        left -= used.min(left);
        let (before, after) = span.content.split_at(cut);
        lead.push(Span::styled(before.to_owned(), style));
        if !after.is_empty() {
            text.push(Span::styled(after.to_owned(), style));
        }
    }
    (Line::from(lead), text)
}

/// A row's characters, one per column: a wide character, then empty
/// strings for the columns it covers.
fn cells(line: &Line) -> Vec<String> {
    let mut out = Vec::new();
    for span in &line.spans {
        for g in span.content.graphemes(true) {
            let wide = g.width();
            if wide == 0 {
                match out.last_mut() {
                    Some(last) => *last += g,
                    None => out.push(g.to_owned()),
                }
                continue;
            }
            out.push(g.to_owned());
            out.extend(std::iter::repeat_n(String::new(), wide - 1));
        }
    }
    out
}

/// `cells` from [`Screen::link_cells`] kept only where `buf` still shows
/// what they were taken from: a link something was drawn over since, as
/// a list over the conversation, is dropped whole, so its address never
/// writes over what covers it and no link is left open.
pub fn keep_shown(cells: &mut Vec<(u16, u16, Cell)>, buf: &Buffer) {
    const CLOSE: &str = "\x1b]8;;\x1b\\";
    // What a cell shows, its address taken off.
    let shown = |symbol: &str| -> String {
        let symbol = symbol.strip_suffix(CLOSE).unwrap_or(symbol);
        match symbol.strip_prefix("\x1b]8;;") {
            Some(rest) => rest
                .split_once("\x1b\\")
                .map_or(rest, |(_, s)| s)
                .to_owned(),
            None => symbol.to_owned(),
        }
    };
    let area = buf.area;
    let same = |(x, y, cell): &(u16, u16, Cell)| {
        area.contains((*x, *y).into())
            && buf[(*x, *y)].symbol() == shown(cell.symbol())
            && buf[(*x, *y)].style() == cell.style()
    };
    let mut kept = Vec::with_capacity(cells.len());
    let mut link = Vec::new();
    for cell in cells.drain(..) {
        let last = cell.2.symbol().ends_with(CLOSE);
        link.push(cell);
        if last {
            if link.iter().all(same) {
                kept.append(&mut link);
            }
            link.clear();
        }
    }
    *cells = kept;
}

/// The links written over the screen last frame: each link's cells, and
/// the cell the frame drew under each, by where the link starts; and the
/// screen's size then.
#[derive(Default)]
pub struct Written {
    area: Rect,
    links: HashMap<(u16, u16), WrittenLink>,
}

/// A link's cells as written, each with the frame's cell under it.
type WrittenLink = Vec<((u16, u16, Cell), Cell)>;

impl Written {
    /// The screen was cleared: every link is to be written again.
    pub fn forget(&mut self) {
        self.links.clear();
    }

    /// Of the links in `cells`, as [`keep_shown`] leaves them, those to
    /// write over the frame just drawn, `under`: each that is new, or
    /// whose cells, or the frame's cells under them, changed since it was
    /// last written. One the frame left alone is still on the terminal as
    /// it was written, so it is not written again: an idle window writes
    /// nothing at all, where it wrote every link on screen ten times a
    /// second. A link is written whole or not at all, so its opening and
    /// closing go with it.
    pub fn changed(
        &mut self,
        cells: Vec<(u16, u16, Cell)>,
        under: &Buffer,
    ) -> Vec<(u16, u16, Cell)> {
        const CLOSE: &str = "\x1b]8;;\x1b\\";
        if under.area != self.area {
            (self.area, self.links) = (under.area, HashMap::new());
        }
        let mut last = std::mem::take(&mut self.links);
        let mut out = Vec::new();
        let mut link: WrittenLink = Vec::new();
        for cell in cells {
            let ends = cell.2.symbol().ends_with(CLOSE);
            let drawn = match under.area.contains((cell.0, cell.1).into()) {
                true => under[(cell.0, cell.1)].clone(),
                false => Cell::default(),
            };
            link.push((cell, drawn));
            if ends {
                let at = (link[0].0.0, link[0].0.1);
                if last.remove(&at).as_ref() != Some(&link) {
                    out.extend(link.iter().map(|(cell, _)| cell.clone()));
                }
                self.links.insert(at, std::mem::take(&mut link));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_keys_pick_a_pages_links_in_view_as_lynx_does() {
        let mut screen = Screen::default();
        screen.push_linked(Line::from("a file"), "file:///a".into());
        screen.push(vec![Line::from("plain words")]);
        screen.push_linked(Line::from("a page"), "https://b.example".into());
        screen.push_linked(Line::from("a button"), format!("{BUTTON}close/n1"));
        let area = Rect::new(0, 0, 20, 5);
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);
        assert_eq!(screen.picked_link(), None);
        assert!(screen.pick_link(true, false));
        assert_eq!(screen.picked_link(), Some("file:///a"));
        assert!(screen.pick_link(true, false));
        assert_eq!(screen.picked_link(), Some("https://b.example"));
        // None left down the page: the view scrolls instead. A button is
        // a link where buttons count, as in the margin.
        assert!(!screen.pick_link(true, false));
        assert!(screen.pick_link(true, true));
        assert_eq!(screen.picked_link(), Some(&*format!("{BUTTON}close/n1")));
        assert!(screen.pick_link(false, false));
        assert_eq!(screen.picked_link(), Some("https://b.example"));
        // The pick is drawn reversed.
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);
        assert!(buf[(0, 2)].modifier.contains(Modifier::REVERSED));
        assert!(!buf[(0, 0)].modifier.contains(Modifier::REVERSED));
        // Laid at another width, nothing is picked: Enter follows no link
        // from where the rows were.
        let narrow = Rect::new(0, 0, 4, 5);
        screen.render(narrow, &mut Buffer::empty(narrow), |_| None);
        assert_eq!(screen.picked_link(), None);
    }

    #[test]
    fn a_link_is_written_again_only_when_it_or_what_is_under_it_changed() {
        let cell = |symbol: &str| {
            let mut cell = Cell::default();
            cell.set_symbol(symbol);
            cell
        };
        let link = || {
            vec![
                (0, 0, cell("\x1b]8;;https://a.b\x1b\\a")),
                (1, 0, cell("b\x1b]8;;\x1b\\")),
                (3, 0, cell("\x1b]8;;https://c.d\x1b\\c\x1b]8;;\x1b\\")),
            ]
        };
        let mut under = Buffer::empty(Rect::new(0, 0, 6, 1));
        under.set_string(0, 0, "ab c", Style::new());
        let mut written = Written::default();
        assert_eq!(written.changed(link(), &under).len(), 3, "all new");
        assert!(written.changed(link(), &under).is_empty(), "idle: nothing");
        // The frame drew over `c`: that link, whole, and only it.
        under.set_string(3, 0, "c", Style::new().bold());
        let again = written.changed(link(), &under);
        assert_eq!(again.iter().map(|c| c.0).collect::<Vec<_>>(), [3]);
        // Its address changed: written again, both its cells.
        let mut moved = link();
        moved[0].2 = cell("\x1b]8;;https://e.f\x1b\\a");
        assert_eq!(written.changed(moved.clone(), &under).len(), 2);
        // A cleared screen, or a resized one, has none of them.
        written.forget();
        assert_eq!(written.changed(moved.clone(), &under).len(), 3);
        let wider = Buffer::empty(Rect::new(0, 0, 7, 1));
        assert_eq!(written.changed(moved, &wider).len(), 3);
    }

    #[test]
    fn a_link_drawn_over_is_dropped_whole_and_one_still_shown_kept() {
        let cell = |symbol: &str| {
            let mut cell = Cell::default();
            cell.set_symbol(symbol);
            cell
        };
        let link = || {
            vec![
                (0, 0, cell("\x1b]8;;https://a.b\x1b\\a")),
                (1, 0, cell("b\x1b]8;;\x1b\\")),
                (3, 0, cell("\x1b]8;;https://c.d\x1b\\c\x1b]8;;\x1b\\")),
            ]
        };
        let mut buf = Buffer::empty(Rect::new(0, 0, 4, 1));
        buf.set_string(0, 0, "ab c", Style::default());
        let mut cells = link();
        keep_shown(&mut cells, &buf);
        assert_eq!(cells.len(), 3);
        // A list drawn over the first link's second cell.
        buf.set_string(1, 0, "x", Style::default());
        let mut cells = link();
        keep_shown(&mut cells, &buf);
        assert_eq!(cells.iter().map(|c| c.0).collect::<Vec<_>>(), [3]);
    }
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

    fn screen(lines: Vec<Line<'static>>, width: u16, height: u16) -> (Screen, Buffer) {
        let mut screen = Screen::default();
        screen.push(lines);
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);
        (screen, buf)
    }

    #[test]
    fn the_persons_band_reaches_a_column_past_the_conversation_at_each_end() {
        let band = crate::look::BAND;
        let words = Line::from("› one two three").style(Style::new().bg(band));
        let reply = Line::from("• one two");
        let mut screen = Screen::default();
        screen.push(vec![words, reply]);
        // Laid wider than the window is now: wrapped again at the
        // conversation's width, as a reply is.
        let area = Rect::new(2, 0, 14, 4);
        let mut buf = Buffer::empty(Rect::new(0, 0, 20, 4));
        screen.render(area, &mut buf, |_| None);
        let row = |y: u16| -> String { (0..20).map(|x| buf[(x, y)].symbol()).collect() };
        assert_eq!(row(0).trim_end(), "  › one two");
        assert_eq!(row(1).trim_end(), "      three");
        assert_eq!(row(2).trim_end(), "  • one two");
        // The band from the blank column before the `›` to the blank
        // column after the conversation, on every row of it; none on
        // the reply's.
        for y in [0, 1] {
            assert_ne!(buf[(0, y)].bg, band);
            assert!((1..17).all(|x| buf[(x, y)].bg == band), "{}", row(y));
            assert_ne!(buf[(17, y)].bg, band);
        }
        assert!((0..20).all(|x| buf[(x, 2)].bg != band));
    }

    #[test]
    fn a_click_on_a_picture_opens_what_it_was_drawn_from() {
        let rows = crate::image::linked_rows(0x00FD_0001, 4, 2, "file:///w/a.mmd");
        let (mut screen, mut buf) = screen(rows, 20, 4);
        screen.render(Rect::new(0, 0, 20, 4), &mut buf, |_| None);
        // Not underlined: a line would cross the picture.
        assert!(!buf[(3, 0)].modifier.contains(Modifier::UNDERLINED));
        screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 3, 1));
        let opened = screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), 3, 1));
        assert_eq!(opened, Some(Action::Open("file:///w/a.mmd".into())));
        // Its lead is no part of it.
        screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 0, 1));
        assert_eq!(
            screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), 0, 1)),
            None
        );
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn drag(screen: &mut Screen, from: (u16, u16), to: (u16, u16)) -> Option<Action> {
        screen.mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            from.0,
            from.1,
        ));
        screen.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), to.0, to.1));
        screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), to.0, to.1))
    }

    fn row(buf: &Buffer, y: u16) -> String {
        (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect()
    }

    #[test]
    fn the_message_under_the_mouse_shows_a_reply_mark_that_quotes_it() {
        let mut screen = Screen::default();
        screen.push(vec![
            Line::from("• Ran cargo test"),
            Line::default(),
            Line::from("• The tests pass."),
            Line::default(),
            Line::from("  Merged it."),
        ]);
        screen.mark_last(Mark::Tag(Tag::End(5)));
        screen.push(vec![Line::default(), Line::from("› thanks")]);
        screen.mark_last(Mark::Tag(Tag::End(6)));
        let area = Rect::new(0, 0, 30, 8);
        let draw = |screen: &mut Screen| {
            let mut buf = Buffer::empty(area);
            screen.render(area, &mut buf, |_| None);
            buf
        };
        let buf = draw(&mut screen);
        assert!(!row(&buf, 2).starts_with(REPLY));
        // Anywhere over the message, its bullet becomes the mark.
        screen.mouse(mouse(MouseEventKind::Moved, 6, 4));
        let buf = draw(&mut screen);
        assert!(
            row(&buf, 2).starts_with("↩ The tests pass."),
            "{:?}",
            row(&buf, 2)
        );
        assert!(row(&buf, 0).starts_with("• Ran"));
        // A click on it answers that message.
        assert_eq!(
            screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 0, 2)),
            Some(Action::Open(format!("{BUTTON}reply/5")))
        );
        // A call is no message: nothing to answer.
        screen.mouse(mouse(MouseEventKind::Moved, 3, 0));
        let buf = draw(&mut screen);
        assert!((0..8).all(|y| !row(&buf, y).starts_with(REPLY)));
        // The person's own message too.
        screen.mouse(mouse(MouseEventKind::Moved, 3, 6));
        let buf = draw(&mut screen);
        assert!(row(&buf, 6).starts_with("↩ thanks"), "{:?}", row(&buf, 6));
    }

    #[test]
    fn the_message_under_the_mouse_shows_when_it_was_written_at_its_top_right_on_the_empty_row() {
        let band = Style::new().bg(crate::look::BAND);
        let mut screen = Screen::default();
        screen.push(vec![Line::from("• The tests pass.")]);
        screen.mark_last(Mark::Tag(Tag::End(5)));
        // The person's message on their band, its top row empty.
        screen.push(vec![
            Line::default().style(band),
            Line::from("› thanks").style(band),
        ]);
        screen.mark_last(Mark::Tag(Tag::End(6)));
        screen.push(vec![Line::default(), Line::from("• Done.")]);
        screen.mark_last(Mark::Tag(Tag::End(7)));
        // Words right under a step, no blank row between them.
        screen.push(vec![
            Line::from("  ran the tests"),
            Line::from("• Tagged it."),
        ]);
        screen.mark_last(Mark::Tag(Tag::End(8)));
        let ms = 1_794_042_780_000;
        for node in [5, 6, 7, 8] {
            screen.date(node, ms);
        }
        let when = crate::stamp::written(ms);
        // The conversation two columns in from the window's edges, as a
        // window draws it: its last column is 41, the band's end 42.
        let area = Rect::new(2, 0, 40, 7);
        let last = area.right() - 1;
        let draw = |screen: &mut Screen, area: Rect| {
            let mut buf = Buffer::empty(Rect::new(0, 0, 44, area.height));
            screen.render(area, &mut buf, |_| None);
            buf
        };
        // Nothing at rest.
        let buf = draw(&mut screen, area);
        assert!((0..7).all(|y| !row(&buf, y).contains(&when)));
        // Over the person's message, its time on the band's empty top row,
        // muted, its last cell the conversation's last column: one inside
        // the band's end, as the `›` is one inside its start.
        screen.mouse(mouse(MouseEventKind::Moved, 6, 2));
        let buf = draw(&mut screen, area);
        assert_eq!(row(&buf, 1), format!("{when:>42}  "));
        assert_eq!(buf[(last, 1)].symbol(), &when[when.len() - 1..]);
        assert!(buf[(last, 1)].modifier.contains(Modifier::DIM));
        assert_eq!(buf[(last, 1)].bg, crate::look::BAND);
        assert_eq!(buf[(last + 1, 1)].bg, crate::look::BAND);
        assert_eq!(buf[(last + 1, 1)].symbol(), " ");
        assert!(row(&buf, 2).starts_with("  ↩ thanks"));
        // Over a reply, the same column, on the blank row over it.
        screen.mouse(mouse(MouseEventKind::Moved, 6, 4));
        let buf = draw(&mut screen, area);
        assert_eq!(row(&buf, 3), format!("{when:>42}  "));
        assert_eq!(buf[(last, 3)].symbol(), &when[when.len() - 1..]);
        assert!(row(&buf, 4).starts_with("  ↩ Done."));
        assert!(
            (0..7)
                .filter(|&y| y != 3)
                .all(|y| !row(&buf, y).contains(&when))
        );
        // A selection near it takes what is drawn under it, never the time.
        let copied = drag(&mut screen, (last, 3), (last, 4));
        assert_eq!(copied, Some(Action::Copy("\n• Done.".into())));
        screen.selection = None;
        // The first row on screen has no row over it: no time.
        screen.mouse(mouse(MouseEventKind::Moved, 6, 0));
        let buf = draw(&mut screen, area);
        assert!((0..7).all(|y| !row(&buf, y).contains(&when)));
        // A row with words on it over the message is left as it is.
        screen.mouse(mouse(MouseEventKind::Moved, 6, 6));
        let buf = draw(&mut screen, area);
        assert!(
            row(&buf, 6).starts_with("  ↩ Tagged it."),
            "{:?}",
            row(&buf, 6)
        );
        assert_eq!(row(&buf, 5).trim_end(), "    ran the tests");
        assert!((0..7).all(|y| !row(&buf, y).contains(&when)));
        // A message's own number goes before its time: the handle the
        // model reads on it and `--quote` takes.
        screen.number(6, "calc.fix/48".into());
        screen.mouse(mouse(MouseEventKind::Moved, 6, 2));
        let buf = draw(&mut screen, area);
        let numbered = format!("calc.fix/48 · {when}");
        assert_eq!(row(&buf, 1), format!("{numbered:>42}  "));
        // It may take the whole row, never a wider one: one too narrow
        // for it leaves it out.
        let wide = numbered.width() as u16;
        let fits = Rect::new(2, 0, wide, 7);
        let buf = draw(&mut screen, fits);
        assert_eq!(row(&buf, 1).trim(), numbered);
        let buf = draw(&mut screen, Rect::new(2, 0, wide - 1, 7));
        assert!((0..7).all(|y| !row(&buf, y).contains(&when)));
    }

    #[test]
    fn a_message_with_its_hints_shows_its_time_on_the_empty_row_over_its_arrow_row() {
        let mut screen = Screen::default();
        screen.push(vec![Line::from("› fix it")]);
        screen.mark_last(Mark::Tag(Tag::End(4)));
        // Who started its turn over it, what it set going under it.
        screen.push(vec![Line::default(), Line::from("↳ calc.fix")]);
        screen.mark_last(Mark::Over);
        screen.push(vec![Line::from("• Fixed the rounding.")]);
        screen.mark_last(Mark::Opens);
        screen.push(vec![Line::from("  Both cases pass.")]);
        screen.mark_last(Mark::Tag(Tag::End(5)));
        screen.push(vec![Line::from("└ started ◌ readme")]);
        screen.mark_last(Mark::Tag(Tag::SetGoing(0)));
        screen.push(vec![Line::default(), Line::from("› thanks")]);
        screen.mark_last(Mark::Tag(Tag::End(6)));
        let ms = 1_794_042_780_000;
        for node in [4, 5, 6] {
            screen.date(node, ms);
        }
        let when = crate::stamp::written(ms);
        let draw = |screen: &mut Screen, area: Rect| {
            let mut buf = Buffer::empty(area);
            screen.render(area, &mut buf, |_| None);
            buf
        };
        let area = Rect::new(0, 0, 40, 8);
        // Over the reply, on either of its rows: its time on the blank row
        // over its `↳`, the arrow row and its words left as they are.
        for y in [3, 4] {
            screen.mouse(mouse(MouseEventKind::Moved, 6, y));
            let buf = draw(&mut screen, area);
            assert_eq!(row(&buf, 1), format!("{when:>40}"), "at {y}");
            assert!(buf[(39, 1)].modifier.contains(Modifier::DIM));
            assert_eq!(row(&buf, 2).trim_end(), "↳ calc.fix");
            assert!(row(&buf, 3).starts_with("↩ Fixed the rounding."));
            assert_eq!(row(&buf, 5).trim_end(), "└ started ◌ readme");
            assert!(
                (0..8)
                    .filter(|&y| y != 1)
                    .all(|y| !row(&buf, y).contains(&when))
            );
        }
        // The message under the `└` row keeps its own over it.
        screen.mouse(mouse(MouseEventKind::Moved, 6, 7));
        let buf = draw(&mut screen, area);
        assert_eq!(row(&buf, 6), format!("{when:>40}"));
        assert_eq!(row(&buf, 5).trim_end(), "└ started ◌ readme");
        // Scrolled so the `↳` row is the first on screen: nothing over it
        // is shown, so no time, and none on the arrow row.
        let area = Rect::new(0, 0, 40, 6);
        screen.mouse(mouse(MouseEventKind::Moved, 6, 1));
        let buf = draw(&mut screen, area);
        assert_eq!(row(&buf, 0).trim_end(), "↳ calc.fix");
        assert!(row(&buf, 1).starts_with("↩ Fixed the rounding."));
        assert!((0..6).all(|y| !row(&buf, y).contains(&when)));
    }

    #[test]
    fn a_margin_note_under_the_mouse_shows_when_it_was_last_put_up_as_a_message_does() {
        let mut screen = Screen::default();
        let ms = 1_794_042_780_000;
        let lines = vec![
            Line::default(),
            Line::from(" ◆ Waits on you"),
            Line::from("     Merge #12."),
            Line::default(),
            Line::from(" ◆ Kept from before"),
            Line::from("     No time."),
            Line::from(" ◆ Tight"),
            Line::from("     No empty row over it."),
        ];
        let marks = vec![
            (1, Mark::Tag(Tag::Note(1))),
            (1, Mark::Written(ms)),
            (4, Mark::Tag(Tag::Note(2))),
            (6, Mark::Tag(Tag::Note(3))),
            (6, Mark::Written(ms)),
        ];
        screen.replace_marked(lines, marks);
        let when = crate::stamp::written(ms);
        let area = Rect::new(0, 0, 40, 10);
        let draw = |screen: &mut Screen| {
            let mut buf = Buffer::empty(area);
            screen.render(area, &mut buf, |_| None);
            buf
        };
        let shows = |buf: &Buffer| (0..10).any(|y| row(buf, y).contains(&when));
        // Nothing at rest.
        assert!(!shows(&draw(&mut screen)));
        // Over a note's words, its time at the right end of the empty row
        // over its title, muted, as a message's.
        screen.mouse(mouse(MouseEventKind::Moved, 6, 2));
        let buf = draw(&mut screen);
        assert_eq!(row(&buf, 0), format!("{when:>38}  "));
        assert!(buf[(37, 0)].modifier.contains(Modifier::DIM));
        // The empty row over the next note is that note's, not this one's.
        screen.mouse(mouse(MouseEventKind::Moved, 6, 3));
        assert!(!shows(&draw(&mut screen)));
        // A note kept from before times shows none, nor the one over it.
        screen.mouse(mouse(MouseEventKind::Moved, 6, 5));
        assert!(!shows(&draw(&mut screen)));
        // No empty row over a note: no time, and no row made for one.
        screen.mouse(mouse(MouseEventKind::Moved, 6, 7));
        let buf = draw(&mut screen);
        assert!(!shows(&buf));
        assert_eq!(row(&buf, 5).trim_end(), "     No time.");
        // Under the last row, over nothing: no note.
        screen.mouse(mouse(MouseEventKind::Moved, 6, 9));
        assert!(!shows(&draw(&mut screen)));
    }

    #[test]
    fn with_listen_set_up_the_listen_mark_sits_two_spaces_after_the_react_mark_and_reads() {
        let mut screen = Screen::default();
        screen.push(vec![Line::from("• Merged it.")]);
        screen.mark_last(Mark::Tag(Tag::End(5)));
        screen.push(vec![Line::default(), Line::from("› thanks")]);
        screen.mark_last(Mark::Tag(Tag::End(6)));
        screen.push(vec![Line::default(), Line::from("• Tagged it.")]);
        screen.mark_last(Mark::Tag(Tag::End(7)));
        let area = Rect::new(0, 0, 30, 7);
        let draw = |screen: &mut Screen| {
            let mut buf = Buffer::empty(area);
            screen.render(area, &mut buf, |_| None);
            buf
        };
        let click = |screen: &mut Screen, x| {
            draw(screen);
            screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, 1))
        };
        // Listen off in /config: the react mark alone, and no mark even on
        // a reply being read.
        screen.lit = Some(5);
        screen.mouse(mouse(MouseEventKind::Moved, 6, 0));
        assert_eq!(row(&draw(&mut screen), 1).trim_end(), format!("   {REACT}"));
        screen.lit = None;
        // Set up: under the mouse it is muted, two spaces after the react
        // mark, which does not move.
        screen.listen = true;
        let buf = draw(&mut screen);
        assert_eq!(row(&buf, 1).trim_end(), format!("   {REACT}  {LISTEN}"));
        assert_eq!(buf[(3, 1)].symbol(), REACT);
        assert!(buf[(6, 1)].modifier.contains(Modifier::DIM));
        assert_eq!(buf[(6, 1)].fg, Color::Reset);
        // A click on it, or on the cell either side, reads the reply; the
        // react mark's three cells are its own.
        for x in [5, 6, 7] {
            assert_eq!(
                click(&mut screen, x),
                Some(Action::Open(format!("{BUTTON}listen/5"))),
                "{x}"
            );
        }
        for x in [2, 3, 4] {
            assert_eq!(
                click(&mut screen, x),
                Some(Action::Open(format!("{BUTTON}react/5"))),
                "{x}"
            );
        }
        // Away from the mouse, nothing.
        screen.mouse(mouse(MouseEventKind::Moved, 20, 3));
        let buf = draw(&mut screen);
        assert!((0..7).all(|y| !row(&buf, y).contains(LISTEN)));
        // The reply being read keeps its mark without the mouse, in the
        // agents hue, in the same cell; the react mark's cells before it
        // are empty, and a click there stops the reading.
        screen.lit = Some(5);
        let buf = draw(&mut screen);
        assert_eq!(row(&buf, 1).trim_end(), format!("      {LISTEN}"));
        assert_eq!(buf[(6, 1)].fg, crate::voice::AGENTS);
        assert!(!buf[(6, 1)].modifier.contains(Modifier::DIM));
        assert_eq!(row(&buf, 0).trim_end(), "• Merged it.");
        assert_eq!(
            click(&mut screen, 6),
            Some(Action::Open(format!("{BUTTON}listen/5")))
        );
        // Another reply under the mouse shows its muted mark; one mark is
        // lit, and each click goes to its own reply.
        screen.mouse(mouse(MouseEventKind::Moved, 6, 4));
        let buf = draw(&mut screen);
        let lit = |buf: &Buffer| {
            (0..7)
                .flat_map(|y| (0..30).map(move |x| (x, y)))
                .filter(|&(x, y)| {
                    buf[(x, y)].symbol() == LISTEN && buf[(x, y)].fg == crate::voice::AGENTS
                })
                .count()
        };
        assert_eq!(lit(&buf), 1);
        assert_eq!(row(&buf, 5).trim_end(), format!("   {REACT}  {LISTEN}"));
        assert!(buf[(6, 5)].modifier.contains(Modifier::DIM));
        assert_eq!(
            screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 6, 5)),
            Some(Action::Open(format!("{BUTTON}listen/7")))
        );
        draw(&mut screen);
        assert_eq!(
            click(&mut screen, 6),
            Some(Action::Open(format!("{BUTTON}listen/5")))
        );
        // Under the mouse, the reply being read keeps its mark lit.
        screen.mouse(mouse(MouseEventKind::Moved, 6, 0));
        let buf = draw(&mut screen);
        assert_eq!(row(&buf, 1).trim_end(), format!("   {REACT}  {LISTEN}"));
        assert_eq!(lit(&buf), 1);
        // With NO_COLOR, the lit mark is in the text's own weight and the
        // one under the mouse muted.
        screen.mouse(mouse(MouseEventKind::Moved, 6, 4));
        let mut buf = draw(&mut screen);
        crate::look::Look::Plain.finish(&mut buf);
        assert_eq!(
            (buf[(6, 1)].fg, buf[(6, 1)].modifier),
            (Color::Reset, Modifier::empty())
        );
        assert!(buf[(6, 5)].modifier.contains(Modifier::DIM));
    }

    #[test]
    fn after_reactions_the_listen_mark_follows_the_react_mark() {
        let mut screen = Screen {
            listen: true,
            ..Default::default()
        };
        screen.push(vec![Line::from("• Merged it.")]);
        screen.mark_last(Mark::Tag(Tag::End(5)));
        screen.push(vec![Line::default(), Line::from("› thanks")]);
        let pill = Line::from(vec![Span::raw("  "), Span::raw(" 👍 ")]);
        assert!(screen.put_under(Tag::End(5), Tag::Reactions(5), Some(pill)));
        let area = Rect::new(0, 0, 30, 4);
        let mut buf = Buffer::empty(area);
        screen.mouse(mouse(MouseEventKind::Moved, 6, 0));
        screen.render(area, &mut buf, |_| None);
        // A space past the pill, then two more.
        assert_eq!(buf[(7, 1)].symbol(), REACT);
        assert_eq!(buf[(10, 1)].symbol(), LISTEN);
        // Read, without the mouse, the cells before it stay empty.
        screen.lit = Some(5);
        screen.mouse(mouse(MouseEventKind::Moved, 20, 3));
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);
        assert_eq!(buf[(7, 1)].symbol(), " ");
        assert_eq!(buf[(10, 1)].symbol(), LISTEN);
        // Read while scrolled out of sight above, nothing is drawn for it.
        let low = Rect::new(0, 0, 30, 2);
        let mut buf = Buffer::empty(low);
        screen.render(low, &mut buf, |_| None);
        assert!(!(0..30).any(|x| (0..2).any(|y| buf[(x, y)].symbol() == LISTEN)));
        // A repaint, as /zen draws the conversation again, keeps it set up.
        screen.clear();
        assert!(screen.listen);
    }

    #[test]
    fn an_agent_s_message_under_the_mouse_shows_a_react_mark_where_its_reactions_go() {
        let mut screen = Screen::default();
        screen.push(vec![
            Line::from("• The tests pass."),
            Line::from("  Merged it."),
        ]);
        screen.mark_last(Mark::Tag(Tag::End(5)));
        screen.push(vec![Line::default(), Line::from("› thanks")]);
        screen.mark_last(Mark::Tag(Tag::End(6)));
        screen.push(vec![Line::default(), Line::from("• Tagged it.")]);
        screen.mark_last(Mark::Tag(Tag::End(7)));
        let area = Rect::new(0, 0, 30, 8);
        let draw = |screen: &mut Screen| {
            let mut buf = Buffer::empty(area);
            screen.render(area, &mut buf, |_| None);
            buf
        };
        // Nothing at rest.
        let buf = draw(&mut screen);
        assert!((0..8).all(|y| !row(&buf, y).contains(REACT)));
        // Over the message, the mark sits on the blank row under it, where
        // its reactions would go.
        screen.mouse(mouse(MouseEventKind::Moved, 6, 0));
        let buf = draw(&mut screen);
        assert_eq!(row(&buf, 2).trim_end(), format!("   {REACT}"));
        // The mouse on its way down to it keeps it there, and a click
        // picks the message.
        screen.mouse(mouse(MouseEventKind::Moved, 3, 2));
        let buf = draw(&mut screen);
        assert!(row(&buf, 2).contains(REACT));
        assert_eq!(
            screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 3, 2)),
            Some(Action::Open(format!("{BUTTON}react/5")))
        );
        // The person's own message gets the reply mark only.
        screen.mouse(mouse(MouseEventKind::Moved, 3, 3));
        let buf = draw(&mut screen);
        assert!(row(&buf, 3).starts_with(REPLY));
        assert!((0..8).all(|y| !row(&buf, y).contains(REACT)));
        // The newest, with no row under it yet: on the row under it all
        // the same, never beside its words.
        screen.mouse(mouse(MouseEventKind::Moved, 4, 5));
        let buf = draw(&mut screen);
        assert_eq!(row(&buf, 5).trim_end(), format!("{REPLY} Tagged it."));
        assert_eq!(row(&buf, 6).trim_end(), format!("   {REACT}"));
        assert_eq!(
            screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 3, 6)),
            Some(Action::Open(format!("{BUTTON}react/7")))
        );
        // With reactions under it, the mark goes after them.
        let pill = Line::from(vec![Span::raw("  "), Span::raw(" 👍 ")]);
        assert!(screen.put_under(Tag::End(5), Tag::Reactions(5), Some(pill)));
        screen.mouse(mouse(MouseEventKind::Moved, 6, 2));
        let buf = draw(&mut screen);
        let under = row(&buf, 2);
        assert!(
            under.contains('👍') && under.trim_end().ends_with(REACT),
            "{under:?}"
        );
        // A space past the pill.
        assert_eq!(buf[(7, 2)].symbol(), REACT);
        // The reactions row is the message's too.
        screen.mouse(mouse(MouseEventKind::Moved, 1, 2));
        let buf = draw(&mut screen);
        assert!(row(&buf, 0).starts_with(REPLY));
    }

    #[test]
    fn the_react_mark_goes_under_a_reply_s_hung_rows() {
        let mut screen = Screen::default();
        screen.push(vec![Line::from("• Sent it to neg.")]);
        screen.mark_last(Mark::Tag(Tag::End(5)));
        // The `└` row its turn hangs right under it, then the next reply.
        screen.push(vec![Line::from("└ sent to ● neg")]);
        screen.mark_last(Mark::Tag(Tag::SetGoing(1)));
        screen.push(vec![Line::default(), Line::from("• Tagged it.")]);
        screen.mark_last(Mark::Tag(Tag::End(7)));
        let area = Rect::new(0, 0, 30, 6);
        let draw = |screen: &mut Screen| {
            let mut buf = Buffer::empty(area);
            screen.render(area, &mut buf, |_| None);
            buf
        };
        draw(&mut screen);
        // On the blank row under the `└` row, not hidden by it.
        screen.mouse(mouse(MouseEventKind::Moved, 6, 0));
        let buf = draw(&mut screen);
        assert_eq!(row(&buf, 1).trim_end(), "└ sent to ● neg");
        assert_eq!(row(&buf, 2).trim_end(), format!("   {REACT}"));
        // The mouse on its way down over the `└` row keeps it.
        screen.mouse(mouse(MouseEventKind::Moved, 3, 1));
        let buf = draw(&mut screen);
        assert!(row(&buf, 0).starts_with(REPLY));
        assert_eq!(row(&buf, 2).trim_end(), format!("   {REACT}"));
        screen.mouse(mouse(MouseEventKind::Moved, 3, 2));
        draw(&mut screen);
        assert_eq!(
            screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 3, 2)),
            Some(Action::Open(format!("{BUTTON}react/5")))
        );
        // With reactions, put right under the message, it goes after them.
        let pill = Line::from(vec![Span::raw("  "), Span::raw(" 👍 ")]);
        assert!(screen.put_under(Tag::End(5), Tag::Reactions(5), Some(pill)));
        screen.mouse(mouse(MouseEventKind::Moved, 6, 0));
        let buf = draw(&mut screen);
        assert_eq!(buf[(7, 1)].symbol(), REACT);
        assert!((2..6).all(|y| !row(&buf, y).contains(REACT)));
        // The newest reply's `└` row the last: the mark under that.
        let mut screen = Screen::default();
        screen.push(vec![Line::from("• Sent it to neg.")]);
        screen.mark_last(Mark::Tag(Tag::End(5)));
        screen.push(vec![Line::from("└ sent to ● neg")]);
        screen.mark_last(Mark::Tag(Tag::SetGoing(1)));
        let area = Rect::new(0, 0, 30, 3);
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);
        screen.mouse(mouse(MouseEventKind::Moved, 6, 0));
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);
        assert_eq!(row(&buf, 0).trim_end(), format!("{REPLY} Sent it to neg."));
        assert_eq!(row(&buf, 2).trim_end(), format!("   {REACT}"));
    }

    #[test]
    fn the_newest_message_filling_the_area_marks_the_spare_row_under_it() {
        let mut screen = Screen::default();
        screen.push(vec![
            Line::from("• The tests pass."),
            Line::from("  Merged it."),
        ]);
        screen.mark_last(Mark::Tag(Tag::End(5)));
        // The rows take the whole area; the window's open row under it.
        let area = Rect::new(0, 0, 30, 2);
        let whole = Rect::new(0, 0, 30, 3);
        let draw = |screen: &mut Screen| {
            let mut buf = Buffer::empty(whole);
            screen.render(area, &mut buf, |_| None);
            buf
        };
        draw(&mut screen);
        screen.mouse(mouse(MouseEventKind::Moved, 6, 0));
        // With no row for it, none: never beside the words.
        let buf = draw(&mut screen);
        assert!((0..3).all(|y| !row(&buf, y).contains(REACT)));
        // The open row blank, the mark is on it, under the message.
        screen.spare_row(true);
        let buf = draw(&mut screen);
        assert_eq!(row(&buf, 1).trim_end(), "  Merged it.");
        assert_eq!(row(&buf, 2).trim_end(), format!("   {REACT}"));
        // The mouse on its way down to it keeps it, and a click picks it.
        screen.mouse(mouse(MouseEventKind::Moved, 3, 2));
        let buf = draw(&mut screen);
        assert_eq!(row(&buf, 2).trim_end(), format!("   {REACT}"));
        assert_eq!(
            screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 3, 2)),
            Some(Action::Open(format!("{BUTTON}react/5")))
        );
        // Words written on the open row again: no mark there.
        screen.spare_row(false);
        screen.mouse(mouse(MouseEventKind::Moved, 6, 0));
        let buf = draw(&mut screen);
        assert!((0..3).all(|y| !row(&buf, y).contains(REACT)));
    }

    #[test]
    fn a_click_on_a_button_put_under_a_message_opens_it() {
        let mut screen = Screen::default();
        screen.push(vec![Line::from("• Merged it.")]);
        screen.mark_last(Mark::Tag(Tag::End(5)));
        let pill = Line::from(vec![Span::raw("  "), Span::raw(" 👍 ")]);
        let buttons = vec![(2, 5, format!("{BUTTON}unreact/5/👍"))];
        assert!(screen.put_under_with(Tag::End(5), Tag::Reactions(5), Some(pill), buttons));
        let area = Rect::new(0, 0, 30, 3);
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);
        screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 3, 1));
        assert_eq!(
            screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), 3, 1)),
            Some(Action::Open(format!("{BUTTON}unreact/5/👍")))
        );
    }

    #[test]
    fn a_button_on_a_linked_row_keeps_the_rows_link_on_either_side() {
        let mut screen = Screen::default();
        screen.push(vec![Line::from("↳ From neg ▸")]);
        screen.mark_last(Mark::Link(format!("{BUTTON}fold/1")));
        screen.mark_last(Mark::Buttons(vec![(7, 10, format!("{BUTTON}agent/neg"))]));
        let area = Rect::new(0, 0, 30, 2);
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);
        let click = |screen: &mut Screen, x: u16| {
            screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, 0));
            screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), x, 0))
        };
        let fold = Some(Action::Open(format!("{BUTTON}fold/1")));
        assert_eq!(click(&mut screen, 2), fold);
        assert_eq!(
            click(&mut screen, 8),
            Some(Action::Open(format!("{BUTTON}agent/neg")))
        );
        assert_eq!(click(&mut screen, 11), fold, "the arrow still folds");
    }

    #[test]
    fn buttons_on_a_row_wrapped_go_with_their_words() {
        let mut screen = Screen::default();
        screen.push(vec![Line::from("• Merged it.")]);
        screen.mark_last(Mark::Tag(Tag::End(5)));
        // Four buttons, each on a word, on a row too wide for the pane.
        let words = ["alpha", "beta", "gamma", "delta"];
        let mut buttons = Vec::new();
        let mut x = 2u16;
        for word in words {
            buttons.push((x, x + word.len() as u16, format!("{BUTTON}w/{word}")));
            x += word.len() as u16 + 1;
        }
        let line = Line::from(format!("  {}", words.join(" ")));
        assert!(screen.put_under_with(Tag::End(5), Tag::Reactions(5), Some(line), buttons));
        let area = Rect::new(0, 0, 16, 4);
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);
        let click = |screen: &mut Screen, x: u16, y: u16| {
            screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
            screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), x, y))
        };
        let rows: Vec<String> = (0..4).map(|y| row(&buf, y).trim_end().to_owned()).collect();
        assert_eq!(rows[1..3], ["  alpha beta", "    gamma delta"], "{rows:?}");
        assert_eq!(
            click(&mut screen, 8, 1),
            Some(Action::Open(format!("{BUTTON}w/beta")))
        );
        assert_eq!(
            click(&mut screen, 5, 2),
            Some(Action::Open(format!("{BUTTON}w/gamma")))
        );
        assert_eq!(
            click(&mut screen, 12, 2),
            Some(Action::Open(format!("{BUTTON}w/delta")))
        );
    }

    #[test]
    fn reactions_wrapped_keep_their_buttons_past_joined_emoji() {
        let mut screen = Screen::default();
        screen.push(vec![Line::from("• Merged it.")]);
        screen.mark_last(Mark::Tag(Tag::End(5)));
        // Emoji with a selector and joined ones: one cell pair each.
        let emoji: Vec<String> = ["❤️", "👨‍👩‍👧‍👦", "👍", "🎉", "🚀", "👀"]
            .map(String::from)
            .to_vec();
        let buttons = (crate::transcript::reacted_spans(&emoji).into_iter())
            .map(|(from, to, emoji)| (from, to, format!("{BUTTON}unreact/5/{emoji}")))
            .collect();
        let pill = crate::transcript::reacted(&emoji.join(" "));
        assert!(screen.put_under_with(Tag::End(5), Tag::Reactions(5), Some(pill), buttons));
        let area = Rect::new(0, 0, 14, 4);
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);
        // Every emoji drawn, on whichever row, opens its own button.
        let mut found = Vec::new();
        for y in 1..4 {
            for x in 0..14 {
                let symbol = buf[(x, y)].symbol().to_owned();
                if let Some(at) = emoji.iter().position(|e| *e == symbol) {
                    screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
                    let opened = screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), x, y));
                    assert_eq!(
                        opened,
                        Some(Action::Open(format!("{BUTTON}unreact/5/{}", emoji[at]))),
                        "{symbol} at {x},{y}"
                    );
                    found.push(at);
                }
            }
        }
        assert_eq!(found, (0..emoji.len()).collect::<Vec<_>>());
    }

    #[test]
    fn the_react_mark_follows_reactions_that_wrapped() {
        let mut screen = Screen::default();
        screen.push(vec![Line::from("• Merged it.")]);
        screen.mark_last(Mark::Tag(Tag::End(5)));
        let emoji = ["👍", "🎉", "🚀", "👀", "🙏"].map(String::from);
        let pill = crate::transcript::reacted(&emoji.join(" "));
        assert!(screen.put_under(Tag::End(5), Tag::Reactions(5), Some(pill)));
        let area = Rect::new(0, 0, 14, 5);
        let draw = |screen: &mut Screen| {
            let mut buf = Buffer::empty(area);
            screen.render(area, &mut buf, |_| None);
            buf
        };
        draw(&mut screen);
        screen.mouse(mouse(MouseEventKind::Moved, 4, 0));
        let buf = draw(&mut screen);
        // The mark after the last of them, on the row they wrapped onto.
        let at = (0..5).find(|&y| row(&buf, y).contains(REACT));
        assert_eq!(
            at,
            Some(2),
            "{:?}",
            (0..5).map(|y| row(&buf, y)).collect::<Vec<_>>()
        );
        assert!(row(&buf, 2).contains('🙏'));
    }

    #[test]
    fn the_first_message_among_nodes_is_found_by_its_first_row() {
        let mut screen = Screen::default();
        screen.push_marked(
            vec![Line::from("› Earlier"), Line::default()],
            vec![(0, Mark::Opens), (0, Mark::Tag(Tag::End(3)))],
        );
        screen.push_marked(
            vec![
                Line::from("› Fix"),
                Line::from("  the rounding"),
                Line::from("  and test it"),
            ],
            vec![(0, Mark::Opens), (2, Mark::Tag(Tag::End(5)))],
        );
        screen.push_marked(
            vec![Line::from("• Done.")],
            vec![(0, Mark::Opens), (0, Mark::Tag(Tag::End(6)))],
        );
        assert_eq!(screen.first_message_in(4..10), Some(2));
        assert_eq!(screen.first_message_in(6..10), Some(5));
        assert_eq!(screen.first_message_in(7..10), None);
    }

    #[test]
    fn a_reply_that_opens_with_a_heading_shows_its_mark_on_its_own_first_row() {
        let mut screen = Screen::default();
        screen.push(vec![Line::from("• Ran cargo test"), Line::default()]);
        screen.push_marked(
            vec![
                Line::from("  ## Fixed"),
                Line::default(),
                Line::from("  It rounds."),
            ],
            vec![(0, Mark::Opens), (2, Mark::Tag(Tag::End(5)))],
        );
        let area = Rect::new(0, 0, 30, 5);
        screen.mouse(mouse(MouseEventKind::Moved, 4, 4));
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);
        assert!(row(&buf, 2).starts_with("↩ ## Fixed"), "{:?}", row(&buf, 2));
        assert!(row(&buf, 0).starts_with("• Ran"));
    }

    #[test]
    fn a_wrapped_reply_copies_as_one_line_without_its_indent() {
        let reply = crate::transcript::reply(
            "The stub answers after the 2s timeout, so the test reads an empty cart.",
            30,
            std::path::Path::new("."),
        );
        let (mut screen, buf) = screen(reply, 30, 10);
        assert!(row(&buf, 1).starts_with("  "), "{:?}", row(&buf, 1));
        let last = screen.shown.len() as u16 - 1;
        let copied = drag(&mut screen, (0, 0), (29, last));
        assert_eq!(
            copied,
            Some(Action::Copy(
                "The stub answers after the 2s timeout, so the test reads an empty cart.".into()
            ))
        );
    }

    #[test]
    fn markdown_led_further_still_copies_as_one_line() {
        let text = "The stub answers after the 2s timeout, see https://example.com/a/very/long/path/to/the/stub";
        let mut markdown = crate::transcript::Markdown::in_folder(std::path::Path::new("."));
        let leads = (Line::from("     "), Line::from("     "));
        let rows = crate::transcript::markdown(&mut markdown, text, 30, leads);
        assert!(
            rows.iter()
                .any(|line| line.alignment == Some(crate::transcript::CUT))
        );
        let (mut screen, buf) = screen(rows, 30, 10);
        assert!(row(&buf, 1).starts_with("     "), "{:?}", row(&buf, 1));
        let last = screen.shown.len() as u16 - 1;
        assert_eq!(
            drag(&mut screen, (0, 0), (29, last)),
            Some(Action::Copy(text.into()))
        );
    }

    #[test]
    fn lines_keep_their_breaks_and_the_indent_they_do_not_share() {
        let lines = vec![
            Line::from("  fn main() {"),
            Line::from("      run();"),
            Line::from("  }"),
        ];
        let (mut screen, _) = screen(lines, 40, 5);
        assert_eq!(
            drag(&mut screen, (0, 0), (39, 2)),
            Some(Action::Copy("fn main() {\n    run();\n}".into()))
        );
    }

    #[test]
    fn a_double_click_takes_a_word_and_a_triple_click_its_line() {
        let lines = crate::transcript::wrap(
            Line::from("  Raise the timeout in tests/cart.rs:41 or make the stub answer at once."),
            30,
            Span::raw(""),
            Span::raw("  "),
        );
        let (mut screen, _) = screen(lines, 30, 5);
        let click = |screen: &mut Screen| {
            screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 5, 1));
            screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), 5, 1))
        };
        assert_eq!(click(&mut screen), None);
        assert_eq!(
            click(&mut screen),
            Some(Action::Copy("tests/cart.rs:41".into()))
        );
        assert_eq!(
            click(&mut screen),
            Some(Action::Copy(
                "Raise the timeout in tests/cart.rs:41 or make the stub answer at once.".into()
            ))
        );
    }

    #[test]
    fn a_quote_copies_as_its_words_with_no_bar() {
        let mut quoted = vec![Span::raw("  ")];
        quoted.extend(crate::transcript::bars(1));
        quoted.push(Span::raw("Floats stay floats."));
        let lines = vec![Line::from("  Fixed."), Line::from(quoted)];
        let (mut screen, buf) = screen(lines, 40, 3);
        // Drawn as a tinted cell, the bar a frame's look colors.
        assert_eq!(buf[(2, 1)].symbol(), " ");
        assert_eq!(buf[(2, 1)].bg, crate::look::QUOTE);
        screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 2, 0));
        screen.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 30, 1));
        assert_eq!(
            screen.selected().as_deref(),
            Some("Fixed.\nFloats stay floats.")
        );
        let mut cell = buf[(2, 1)].clone();
        crate::look::Look::Plain.cell(&mut cell);
        assert_eq!(cell.symbol(), "▌", "with no color, its mark");
        let mut cell = buf[(2, 1)].clone();
        crate::look::Look::Muted((200, 200, 200)).cell(&mut cell);
        assert_eq!((cell.symbol(), cell.bg), (" ", crate::look::quote()));
    }

    /// Rows styled anew under a selection being dragged keep it, and the
    /// view: a code file colored while the person selects in it.
    #[test]
    fn rows_styled_anew_keep_the_selection_and_the_view() {
        let lines = |styled: bool| -> Vec<Line<'static>> {
            (0..20)
                .map(|n| match styled {
                    true => Line::from(Span::styled(
                        format!("  line {n}"),
                        Style::new().fg(Color::Cyan),
                    )),
                    false => Line::from(format!("  line {n}")),
                })
                .collect()
        };
        let (mut screen, _) = screen(lines(false), 30, 4);
        screen.scroll(3);
        let back = screen.back();
        screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 2, 0));
        screen.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 20, 1));
        let selected = screen.selected();
        assert!(selected.is_some());
        let mut styled = Screen::default();
        styled.push(lines(true));
        screen.restyle(styled);
        assert_eq!(screen.back(), back);
        assert_eq!(screen.selected(), selected);
        // Let go, it copies, as one never styled anew does.
        let copied = screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), 20, 1));
        assert_eq!(copied, selected.map(Action::Copy));
        let mut buf = Buffer::empty(Rect::new(0, 0, 30, 4));
        screen.render(Rect::new(0, 0, 30, 4), &mut buf, |_| None);
        assert_eq!(row(&buf, 3).trim_end(), "  line 16");
        let drawn = &screen.shown[screen.top + 3].line;
        assert_eq!(drawn.spans[0].style.fg, Some(Color::Cyan), "{drawn:?}");
        // Laid out at other places, what was selected is let go.
        assert!(screen.selected().is_some());
        let mut other = Screen::default();
        other.push((0..20).map(|n| Line::from(format!("  item {n}"))).collect());
        screen.restyle(other);
        assert_eq!(screen.selected(), None);
    }

    /// A group drawn again under a selection keeps it, as a run of calls
    /// folded into one row grows while the person selects above it; one
    /// reaching the group is let go, as its rows are laid out anew.
    #[test]
    fn a_group_drawn_again_keeps_a_selection_above_it() {
        let lines: Vec<Line<'static>> =
            (0..10).map(|n| Line::from(format!("  line {n}"))).collect();
        let (mut screen, _) = screen(lines, 30, 20);
        screen.push(vec![Line::from("• Sent t0 ▸")]);
        screen.mark_last(Mark::Tag(Tag::Group(1)));
        let area = Rect::new(0, 0, 30, 20);
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);
        screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 2, 1));
        screen.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 8, 3));
        let selected = screen.selected();
        assert_eq!(selected.as_deref(), Some("line 1\nline 2\nline 3"));
        // The group grows by a row under it: the selection stays, and
        // copies what it did.
        let grown = vec![Line::from("• Sent t0, t1 ▸"), Line::from("  more")];
        assert!(screen.replace_tagged(Tag::Group(1), grown, Vec::new()));
        screen.render(area, &mut buf, |_| None);
        assert_eq!(screen.selected(), selected);
        let copied = screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), 8, 3));
        assert_eq!(copied, selected.map(Action::Copy));
        assert_eq!(row(&buf, 10).trim_end(), "• Sent t0, t1 ▸");
        // One that reaches the group is let go when it is drawn again.
        screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 2, 9));
        screen.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 6, 10));
        assert!(screen.selected().is_some());
        let again = vec![Line::from("• Sent t0, t1, t2 ▸")];
        assert!(screen.replace_tagged(Tag::Group(1), again, Vec::new()));
        assert_eq!(screen.selected(), None);
    }

    #[test]
    fn a_double_click_leaves_the_punctuation_around_a_word() {
        let lines = vec![Line::from("  - (calc.py): divide by len(values).")];
        let (mut screen, _) = screen(lines, 50, 3);
        let double = |screen: &mut Screen, x| {
            for _ in 0..2 {
                screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, 0));
                screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), x, 0));
            }
            screen.selected()
        };
        assert_eq!(double(&mut screen, 7).as_deref(), Some("calc.py"));
        screen.clicks = None;
        assert_eq!(double(&mut screen, 30).as_deref(), Some("len(values)"));
    }

    #[test]
    fn a_click_opens_the_link_under_it_and_a_drag_over_it_selects() {
        let lines = vec![Line::from("  see https://herdr.dev/docs for more")];
        let (mut screen, buf) = screen(lines, 50, 3);
        assert!(buf[(10, 0)].modifier.contains(Modifier::UNDERLINED));
        screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 10, 0));
        assert_eq!(
            screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), 10, 0)),
            Some(Action::Open("https://herdr.dev/docs".into()))
        );
        assert_eq!(
            drag(&mut screen, (2, 0), (5, 0)),
            Some(Action::Copy("see".into()))
        );
    }

    #[test]
    fn a_link_cut_at_the_screens_edge_opens_whole() {
        let url = "https://example.com/a/very/long/path/to/a/page";
        let lines = crate::transcript::wrap(Line::from(url), 20, Span::raw(""), Span::raw(""));
        assert_eq!(lines.len(), 3);
        let click = |screen: &mut Screen| {
            screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 2, 0));
            screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), 2, 0))
        };
        // Its start above the screen.
        let (mut screen, _) = screen(lines.clone(), 20, 2);
        assert_eq!(click(&mut screen), Some(Action::Open(url.into())));
        // Its end below.
        let mut screen = Screen::default();
        screen.push(lines);
        let area = Rect::new(0, 0, 20, 2);
        screen.render(area, &mut Buffer::empty(area), |_| None);
        screen.scroll(1);
        screen.render(area, &mut Buffer::empty(area), |_| None);
        assert_eq!(click(&mut screen), Some(Action::Open(url.into())));
    }

    #[test]
    fn a_link_drawn_with_its_words_alone_opens_with_its_mark_past_the_screens_edge() {
        let url = "https://example.com/acme/app/pull/12";
        let link = Style::new().add_modifier(Modifier::UNDERLINED);
        let lines = vec![
            Line::from(vec![
                Span::raw("  see "),
                Span::styled("your review of", link),
            ]),
            Line::from(vec![
                Span::raw("  "),
                Span::styled("the store split", link),
                crate::links::words_end(url).unwrap(),
                Span::raw(" today"),
            ]),
        ];
        let click = |screen: &mut Screen, x: u16| {
            screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, 0));
            screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), x, 0))
        };
        // Its first words above the screen.
        let (mut screen, _) = screen(lines.clone(), 40, 1);
        assert_eq!(click(&mut screen, 6), Some(Action::Open(url.into())));
        // Its mark below.
        let mut screen = Screen::default();
        screen.push(lines);
        let area = Rect::new(0, 0, 40, 1);
        screen.render(area, &mut Buffer::empty(area), |_| None);
        screen.scroll(1);
        screen.render(area, &mut Buffer::empty(area), |_| None);
        assert_eq!(click(&mut screen, 8), Some(Action::Open(url.into())));
    }

    #[test]
    fn a_wider_screen_joins_the_rows_a_line_was_wrapped_onto() {
        let text = "The stub answers after the 2s timeout, so the test reads an empty cart.";
        let reply = crate::transcript::reply(text, 30, std::path::Path::new("."));
        assert!(reply.len() > 2);
        let (screen, buf) = screen(reply, 80, 5);
        assert_eq!(screen.shown.len(), 1);
        assert_eq!(row(&buf, 0).trim_end(), format!("• {text}"));
    }

    #[test]
    fn a_word_cut_over_rows_keeps_the_bracket_it_opens() {
        let word = "len(abcdefghijklmnopqrstuvwxyz)";
        let lines = crate::transcript::wrap(
            Line::from(format!("{word}.")),
            20,
            Span::raw(""),
            Span::raw(""),
        );
        let (mut screen, _) = screen(lines, 20, 5);
        for _ in 0..2 {
            screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 2, 0));
            screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), 2, 0));
        }
        assert_eq!(screen.selected().as_deref(), Some(word));
    }

    #[test]
    fn a_double_click_takes_a_word_with_wide_characters() {
        let lines = vec![Line::from("open src/你好.rs, then")];
        let (mut screen, _) = screen(lines, 40, 3);
        for _ in 0..2 {
            screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 6, 0));
            screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), 6, 0));
        }
        assert_eq!(screen.selected().as_deref(), Some("src/你好.rs"));
    }

    #[test]
    fn a_double_click_takes_a_word_cut_over_rows() {
        let url = "https://example.com/a/very/long/path/to/a/page";
        let lines = crate::transcript::wrap(Line::from(url), 20, Span::raw(""), Span::raw(""));
        let (mut screen, _) = screen(lines, 20, 5);
        for _ in 0..2 {
            screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 5, 1));
            screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), 5, 1));
        }
        assert_eq!(screen.selected().as_deref(), Some(url));
    }

    #[test]
    fn no_room_for_rows_draws_none() {
        let url = "https://example.com/a/very/long/path/to/a/page";
        let lines = crate::transcript::wrap(Line::from(url), 20, Span::raw(""), Span::raw(""));
        let (mut screen, _) = screen(lines, 20, 0);
        let area = Rect::new(0, 0, 20, 0);
        for _ in 0..3 {
            screen.mouse(mouse(MouseEventKind::ScrollUp, 2, 0));
            screen.page(true);
            screen.render(area, &mut Buffer::empty(area), |_| None);
        }
        assert!(screen.links.is_empty());
        let click = mouse(MouseEventKind::Down(MouseButton::Left), 2, 0);
        assert_eq!(screen.mouse(click), None);
    }

    #[test]
    fn a_reply_wrapped_again_copies_without_its_bullet() {
        let text = "The stub answers after the 2s timeout, so the test reads an empty cart.";
        let reply = crate::transcript::reply(text, 80, std::path::Path::new("."));
        assert_eq!(reply.len(), 1);
        let (mut screen, _) = screen(reply, 30, 10);
        let last = screen.shown.len() as u16 - 1;
        assert_eq!(
            drag(&mut screen, (0, 0), (29, last)),
            Some(Action::Copy(text.into()))
        );
    }

    #[test]
    fn the_oldest_rows_go_past_what_is_kept() {
        let lines: Vec<Line> = (0..KEEP + KEEP / 4 + 1)
            .map(|i| Line::from(format!("row {i}")))
            .collect();
        let (screen, _) = screen(lines, 20, 5);
        assert_eq!(screen.rows.len(), KEEP);
        assert_eq!(screen.shown.len(), KEEP);
        assert_eq!(
            screen.shown[0].line.to_string(),
            format!("row {}", KEEP / 4 + 1)
        );
    }

    #[test]
    fn the_view_scrolls_and_holds_still_while_rows_arrive() {
        let lines: Vec<Line> = (0..20).map(|i| Line::from(format!("row {i}"))).collect();
        let (mut screen, _) = screen(lines, 20, 5);
        screen.mouse(mouse(MouseEventKind::ScrollUp, 0, 0));
        let area = Rect::new(0, 0, 20, 5);
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);
        assert_eq!(row(&buf, 0).trim_end(), "row 12");
        assert_eq!(row(&buf, 4).trim_end(), "row 16");
        screen.push(vec![Line::from("row 20")]);
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);
        assert_eq!(row(&buf, 0).trim_end(), "row 12");
        screen.latest();
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);
        assert_eq!(row(&buf, 4).trim_end(), "row 20");
    }

    #[test]
    fn scrolled_up_the_view_keeps_its_top_row_as_its_height_changes() {
        let lines: Vec<Line> = (0..40).map(|i| Line::from(format!("row {i}"))).collect();
        let (mut screen, _) = screen(lines, 20, 10);
        screen.scroll(10);
        let at = |height| Rect::new(0, 0, 20, height);
        assert_eq!(row(&drawn(&mut screen, at(10)), 0).trim_end(), "row 20");
        // A reply's open lines grow under it, row by row.
        for height in (6..10).rev() {
            assert_eq!(row(&drawn(&mut screen, at(height)), 0).trim_end(), "row 20");
        }
        // Then they are written into it, and their room comes back.
        screen.push((40..44).map(|i| Line::from(format!("row {i}"))).collect());
        let buf = drawn(&mut screen, at(10));
        assert_eq!(row(&buf, 0).trim_end(), "row 20");
        assert_eq!(row(&buf, 9).trim_end(), "row 29");
        // Squeezed to nothing, as a composer taking all the room does, and
        // back, it is where it was.
        drawn(&mut screen, at(0));
        assert_eq!(row(&drawn(&mut screen, at(10)), 0).trim_end(), "row 20");
        // Taller than the rows under it, it comes to the newest and follows.
        let buf = drawn(&mut screen, at(30));
        assert_eq!(row(&buf, 29).trim_end(), "row 43");
        assert_eq!(screen.back(), 0);
        let buf = drawn(&mut screen, at(25));
        assert_eq!(row(&buf, 24).trim_end(), "row 43");
    }

    /// Page Up hides a tall reply, leaving just enough room for all the
    /// written rows. We're still reading even though the offset is zero.
    fn reading_above_a_reply() -> Screen {
        let mut screen = Screen::default();
        screen.push_marked(rows(0..8), vec![(7, Mark::Tag(Tag::Live(1)))]);
        drawn(&mut screen, Rect::new(0, 0, 20, 4));
        screen.live_below(false, 5);
        screen.page(true);
        let hidden = screen.reading();
        let buf = drawn(&mut screen, Rect::new(0, 0, 20, 8));
        screen.live_below(hidden, 0);
        assert_eq!(row(&buf, 0).trim_end(), "row 0");
        assert_eq!(screen.back(), 0);
        assert!(screen.reading());
        screen
    }

    #[test]
    fn a_live_block_growing_below_the_reader_keeps_the_first_row() {
        let mut screen = reading_above_a_reply();
        let area = Rect::new(0, 0, 20, 8);
        assert!(screen.replace_tagged(Tag::Live(1), rows(7..11), Vec::new()));
        let buf = drawn(&mut screen, area);
        assert_eq!(row(&buf, 0).trim_end(), "row 0");
        assert_eq!(screen.back(), 3);
        screen.page(false);
        assert!(!screen.reading());
        assert_eq!(row(&drawn(&mut screen, area), 7).trim_end(), "row 10");
    }

    #[test]
    fn a_taller_composer_keeps_the_first_row_only_while_reading() {
        let mut screen = reading_above_a_reply();
        let short = Rect::new(0, 0, 20, 5);
        assert_eq!(row(&drawn(&mut screen, short), 0).trim_end(), "row 0");
        drawn(&mut screen, Rect::new(0, 0, 20, 8));
        assert_eq!(screen.back(), 0);
        assert!(screen.reading());
        screen.latest();
        assert_eq!(row(&drawn(&mut screen, short), 0).trim_end(), "row 3");
    }

    #[test]
    fn find_shows_the_newest_place_and_steps_older() {
        let lines: Vec<Line> = (0..30)
            .map(|i| {
                Line::from(format!(
                    "row {i}{}",
                    if i % 10 == 3 { " Needle" } else { "" }
                ))
            })
            .collect();
        let (mut screen, _) = screen(lines, 20, 5);
        let area = Rect::new(0, 0, 20, 5);
        screen.find("needle");
        assert_eq!(screen.found(), Some((3, 3)));
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);
        assert!((0..5).any(|y| row(&buf, y).trim_end() == "row 23 Needle"));
        screen.find_next(true);
        assert_eq!(screen.found(), Some((2, 3)));
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);
        let y = (0..5)
            .find(|y| row(&buf, *y).trim_end() == "row 13 Needle")
            .unwrap();
        if crate::look::no_color() {
            assert!(buf[(7, y)].modifier.contains(Modifier::REVERSED));
        } else {
            assert_eq!(buf[(7, y)].bg, Color::Yellow);
        }
        // Typing on looks from where the view is.
        screen.find("needle");
        assert_eq!(screen.found(), Some((2, 3)));
        // A capital asks for that case.
        screen.find("NEEDLE");
        assert_eq!(screen.found(), Some((0, 0)));
        // Round from the oldest to the newest.
        screen.find("Needle");
        assert_eq!(screen.found(), Some((2, 3)));
        screen.find_next(true);
        screen.find_next(true);
        assert_eq!(screen.found(), Some((3, 3)));
    }

    #[test]
    fn find_goes_on_in_the_rows_drawn_again() {
        let lines = |from| (from..20).map(|i| Line::from(format!("row {i}"))).collect();
        let (mut screen, _) = screen(lines(10), 20, 5);
        screen.find("row 1");
        assert_eq!(screen.found(), Some((10, 10)));
        screen.clear();
        screen.push(lines(0));
        let area = Rect::new(0, 0, 20, 5);
        screen.render(area, &mut Buffer::empty(area), |_| None);
        assert_eq!(screen.found(), Some((11, 11)));
    }

    #[test]
    fn find_places_wide_characters_and_marks_in_their_cells() {
        let line = Line::from("  cafe\u{301} 日本語 TEST");
        let (mut screen, _) = screen(vec![line], 30, 3);
        for (query, text) in [
            ("日本", "日本"),
            ("e\u{301} 日", "e\u{301} 日"),
            ("test", "TEST"),
        ] {
            screen.find(query);
            assert_eq!(screen.found(), Some((1, 1)), "{query}");
            let (start, end) = screen.finding.as_ref().unwrap().hits[0];
            assert_eq!(screen.text(start, end), text);
        }
    }

    #[test]
    fn find_places_matches_as_the_cells_do_across_spans_and_wraps() {
        let line = Line::from(vec![
            Span::raw("One two th"),
            Span::raw("ree four One two three four"),
        ]);
        for width in 12..=36 {
            let (screen, _) = screen(vec![line.clone()], width, 6);
            for query in ["o", "One", "one two", "three", "four", "two three four"] {
                let mut expected = Vec::new();
                let fold = !query.chars().any(char::is_uppercase);
                screen.place(query, fold, 0..screen.shown.len(), &mut expected);
                assert!(!expected.is_empty(), "{width} {query}");
                assert_eq!(screen.hits(query), expected, "{width} {query}");
            }
        }
    }

    #[test]
    fn find_reads_a_line_whole_over_its_rows() {
        let text = "The stub answers after the 2s timeout, so the test reads an empty cart.";
        let reply = crate::transcript::reply(text, 80, std::path::Path::new("."));
        let (mut screen, _) = screen(reply, 30, 10);
        screen.find("test reads an");
        assert_eq!(screen.found(), Some((1, 1)));
        let (start, end) = screen.finding.as_ref().unwrap().hits[0];
        assert!(end.0 > start.0);
        assert_eq!(screen.text(start, end), "test reads an");
    }

    fn rows(range: std::ops::Range<usize>) -> Vec<Line<'static>> {
        range.map(|i| Line::from(format!("row {i}"))).collect()
    }

    /// A screen `lines` were written to.
    fn written(lines: Vec<Line<'static>>) -> Screen {
        let mut screen = Screen::default();
        screen.push(lines);
        screen
    }

    #[test]
    fn older_rows_drawn_above_leave_the_view_where_it_was() {
        let (mut screen, _) = screen(rows(100..160), 20, 5);
        assert!(!screen.near_top());
        screen.scroll(45);
        assert!(screen.near_top());
        let area = Rect::new(0, 0, 20, 5);
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);
        let shown = row(&buf, 0);
        screen.prepend(0, written(rows(0..100)));
        screen.render(area, &mut buf, |_| None);
        assert_eq!(row(&buf, 0), shown);
        assert!(!screen.near_top());
    }

    #[test]
    fn older_rows_are_wanted_further_ahead_between_keys_while_reading_back() {
        let (mut screen, _) = screen(rows(0..200), 20, 5);
        // Following the newest, nothing is read ahead.
        assert!(!screen.wants_older(true));
        // Read back, older rows are wanted eight screens from the first
        // row between keys, and three while keys wait.
        screen.scroll(160);
        assert!(screen.wants_older(true));
        assert!(!screen.wants_older(false));
        screen.scroll(20);
        assert!(screen.wants_older(false));
        assert!(screen.near_top());
    }

    #[test]
    fn older_rows_drawn_above_stay_at_another_width() {
        let (mut screen, _) = screen(rows(13_000..13_100), 20, 5);
        screen.prepend(0, written(rows(0..13_000)));
        let area = Rect::new(0, 0, 30, 5);
        screen.render(area, &mut Buffer::empty(area), |_| None);
        assert_eq!(screen.height(30), 13_100);
        screen.scroll(isize::MAX);
        assert!(screen.near_top());
    }

    #[test]
    fn the_place_found_stays_while_older_rows_are_drawn_above() {
        let (mut screen, _) = screen(rows(100..160), 20, 5);
        screen.find("row 15");
        assert_eq!(screen.found(), Some((10, 10)));
        screen.prepend(0, written(rows(0..100)));
        assert_eq!(screen.found(), Some((11, 11)));
        let area = Rect::new(0, 0, 20, 5);
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);
        assert_eq!(screen.found(), Some((11, 11)));
        assert!((0..5).any(|y| row(&buf, y).trim_end() == "row 159"));
    }

    #[test]
    fn the_oldest_rows_go_only_from_under_the_view() {
        let area = Rect::new(0, 0, 20, 5);
        let mut buf = Buffer::empty(area);
        let (mut screen, _) = screen(rows(0..12_000), 20, 5);
        screen.scroll(isize::MAX);
        screen.push(rows(12_000..13_000));
        screen.render(area, &mut buf, |_| None);
        assert_eq!(row(&buf, 0).trim_end(), "row 0");
        assert!(screen.near_top());
        screen.latest();
        screen.push(rows(13_000..13_001));
        screen.render(area, &mut buf, |_| None);
        assert_eq!(screen.height(20), KEEP);
        assert_eq!(row(&buf, 4).trim_end(), "row 13000");
        screen.scroll(isize::MAX);
        assert!(!screen.near_top());
    }

    fn lines(range: std::ops::Range<usize>, word: &str) -> Vec<Line<'static>> {
        range.map(|i| Line::from(format!("{word} {i}"))).collect()
    }

    /// The rows `screen` draws in a fresh `area`.
    fn drawn(screen: &mut Screen, area: Rect) -> Buffer {
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);
        buf
    }

    #[test]
    fn pages_far_from_the_view_are_let_go_and_drawn_again_near_it() {
        let area = Rect::new(0, 0, 20, 5);
        let (mut screen, _) = screen(rows(20_000..20_050), 20, 5);
        screen.prepend(1, written(rows(10_000..17_000)));
        screen.prepend(2, written(rows(0..7_000)));
        let buf = drawn(&mut screen, area);
        // The farthest page went for blank rows as tall: nothing moved.
        assert_eq!(row(&buf, 4).trim_end(), "row 20049");
        assert_eq!(screen.height(20), 14_050);
        assert!(!screen.pages[0].drawn && screen.pages[1].drawn);
        assert!(screen.let_go_page(2) && !screen.let_go_page(1));
        // A page with no rows is never put in, so never let go.
        screen.prepend(3, written(Vec::new()));
        assert!(!screen.let_go_page(3) && !screen.drawn(3));
        assert_eq!(screen.wanted(), None);
        // Up at the first row it is wanted, and drawn again in its place.
        screen.scroll(isize::MAX);
        assert_eq!(screen.wanted(), Some(2));
        screen.fill(2, written(rows(0..7_000)));
        let buf = drawn(&mut screen, area);
        assert_eq!(row(&buf, 0).trim_end(), "row 0");
        // Now the other page, farthest, went.
        assert!(screen.pages[0].drawn && !screen.pages[1].drawn);
        assert_eq!(screen.height(20), 14_050);
        assert_eq!(screen.wanted(), None);
    }

    #[test]
    fn a_message_time_goes_with_its_rows_and_comes_back_with_its_page() {
        let area = Rect::new(0, 0, 20, 5);
        let dated = |range, node| {
            let mut page = written(rows(range));
            page.mark_last(Mark::Tag(Tag::End(node)));
            page.date(node, 1_000 * node);
            page
        };
        let (mut screen, _) = screen(rows(20_000..20_050), 20, 5);
        screen.prepend(1, dated(10_000..17_000, 1));
        screen.prepend(2, dated(0..7_000, 2));
        drawn(&mut screen, area);
        // The page let go took its message's time; the one drawn kept its.
        assert!(!screen.pages[0].drawn);
        assert_eq!((screen.dated(2), screen.dated(1)), (None, Some(1_000)));
        screen.scroll(isize::MAX);
        screen.fill(2, dated(0..7_000, 2));
        drawn(&mut screen, area);
        assert_eq!((screen.dated(2), screen.dated(1)), (Some(2_000), None));
        // The oldest rows trimmed away take theirs too.
        let mut screen = written(rows(0..10));
        screen.mark_last(Mark::Tag(Tag::End(3)));
        screen.date(3, 3_000);
        screen.push(rows(10..KEEP + KEEP / 4 + 11));
        drawn(&mut screen, area);
        assert!(screen.trimmed());
        assert_eq!(screen.dated(3), None);
    }

    #[test]
    fn a_page_drawn_again_taller_keeps_the_view_on_its_rows() {
        let area = Rect::new(0, 0, 20, 5);
        let (mut screen, _) = screen(rows(30_000..30_050), 20, 5);
        screen.prepend(1, written(rows(10_000..20_000)));
        screen.scroll(isize::MAX);
        screen.scroll(-100);
        drawn(&mut screen, area);
        screen.prepend(2, written(rows(0..10_000)));
        let buf = drawn(&mut screen, area);
        assert_eq!(row(&buf, 0).trim_end(), "row 10100");
        assert!(!screen.pages[0].drawn);
        // At the first row, the page comes back two rows a line, and the
        // view shows its first rows; the other page, far now, goes.
        screen.scroll(isize::MAX);
        assert_eq!(screen.wanted(), Some(2));
        screen.fill(2, written(lines(0..10_000, "a line long enough to wrap")));
        let buf = drawn(&mut screen, area);
        assert!(row(&buf, 0).starts_with("a line long"));
        assert!(row(&buf, 1).contains(" 0"));
        assert!(!screen.pages[1].drawn);
        // Down into the page let go, it comes back taller too, the view as
        // far into it as it was.
        screen.scroll(-20_100);
        drawn(&mut screen, area);
        assert_eq!(screen.wanted(), Some(1));
        screen.fill(1, written(lines(10_000..20_000, "another line that wraps")));
        let buf = drawn(&mut screen, area);
        assert!(row(&buf, 0).starts_with("another line"));
        assert!(row(&buf, 1).contains("10100"));
    }

    #[test]
    fn the_place_found_stays_while_a_page_is_let_go() {
        let area = Rect::new(0, 0, 20, 5);
        let (mut screen, _) = screen(rows(20_000..20_050), 20, 5);
        screen.prepend(1, written(lines(0..7_000, "page")));
        screen.find("row 20049");
        assert_eq!(screen.found(), Some((1, 1)));
        // Found above too, but let go at once, far from the view.
        screen.prepend(2, written(lines(0..7_000, "row 20049 again")));
        assert!(!screen.pages[0].drawn);
        assert_eq!(screen.found(), Some((1, 1)));
        let buf = drawn(&mut screen, area);
        assert_eq!(screen.found(), Some((1, 1)));
        assert!((0..5).any(|y| row(&buf, y).trim_end() == "row 20049"));
    }

    #[test]
    fn drawn_anew_the_pages_stand_as_blank_rows_until_the_view_nears() {
        let area = Rect::new(0, 0, 20, 5);
        let (mut screen, _) = screen(rows(20_000..20_050), 20, 5);
        screen.prepend(
            1,
            written(lines(10_000..13_000, "a line long enough to wrap")),
        );
        screen.prepend(2, written(rows(0..3_000)));
        drawn(&mut screen, area);
        let pages = screen.pages();
        assert_eq!(pages, vec![(2, 3_000), (1, 6_000)]);
        // Only the newest rows are drawn again; the pages stand as blank
        // rows as tall as they were, the view on the newest.
        screen.clear();
        screen.push(lines(20_000..20_050, "new"));
        screen.prepend_blank(pages);
        let buf = drawn(&mut screen, area);
        assert_eq!(row(&buf, 4).trim_end(), "new 20049");
        assert_eq!(screen.height(20), 9_050);
        assert_eq!(screen.wanted(), None);
        // Up near a page, it is wanted and drawn again in its place.
        screen.scroll(6_000);
        drawn(&mut screen, area);
        assert_eq!(screen.wanted(), Some(1));
        screen.fill(1, written(rows(10_000..13_000)));
        let buf = drawn(&mut screen, area);
        assert!(row(&buf, 0).starts_with("row 1"));
        screen.scroll(isize::MAX);
        drawn(&mut screen, area);
        assert_eq!(screen.wanted(), Some(2));
        screen.fill(2, written(rows(0..3_000)));
        let buf = drawn(&mut screen, area);
        assert_eq!(row(&buf, 0).trim_end(), "row 0");
    }

    #[test]
    fn pages_put_above_blank_wait_for_the_view_and_are_drawn_in_place() {
        let area = Rect::new(0, 0, 20, 5);
        let (mut screen, _) = screen(rows(20_000..20_050), 20, 5);
        drawn(&mut screen, area);
        // Guessed at 100 rows each; the view goes up to the first.
        screen.prepend_blank(vec![(1, 100), (2, 100), (3, 100)]);
        let buf = drawn(&mut screen, area);
        assert_eq!(row(&buf, 4).trim_end(), "row 20049");
        assert_eq!(screen.height(20), 350);
        screen.scroll(isize::MAX);
        drawn(&mut screen, area);
        assert_eq!(screen.wanted(), Some(1));
        // Drawn shorter than guessed, at the top all the same.
        screen.fill(1, written(rows(0..30)));
        let buf = drawn(&mut screen, area);
        assert_eq!(row(&buf, 0).trim_end(), "row 0");
        assert_eq!(screen.height(20), 280);
        assert_eq!(screen.wanted(), Some(2));
    }

    /// [`Screen::wanted`] as every page looked at finds it.
    fn wanted_of_every_page(screen: &mut Screen) -> Option<u64> {
        let height = screen.area.height as usize;
        let bottom = screen.shown.len() - screen.back.min(screen.shown.len());
        let near = bottom.saturating_sub(height * (NEAR + 1))..bottom + height * NEAR;
        screen.place_pages();
        (screen.pages.iter().zip(screen.placed()))
            .filter(|(page, at)| !page.drawn && at.start < near.end && near.start < at.end)
            .min_by_key(|(_, at)| at.start.abs_diff(bottom).min(at.end.abs_diff(bottom)))
            .map(|(page, _)| page.id)
    }

    #[test]
    fn the_page_wanted_is_the_one_every_page_looked_at_finds() {
        let area = Rect::new(0, 0, 20, 5);
        let (mut screen, _) = screen(rows(20_000..20_050), 20, 5);
        let tall = |id: u64| 1 + id as usize % 9;
        screen.prepend_blank((1..=2_000).map(|id| (id, tall(id))).collect());
        drawn(&mut screen, area);
        // Every seventh page drawn again, the rest blank.
        for id in (1..=2_000).step_by(7) {
            screen.fill(id, written(rows(0..tall(id))));
        }
        drawn(&mut screen, area);
        let (mut found, mut at) = (0, 0);
        while at < screen.shown.len() {
            screen.back = at;
            let wanted = screen.wanted();
            assert_eq!(wanted, wanted_of_every_page(&mut screen), "{at} rows up");
            found += usize::from(wanted.is_some());
            at += 3;
        }
        assert!(found > 3_000, "{found}");
    }

    #[test]
    fn the_pages_near_the_view_are_found_in_steps_that_grow_as_the_log_of_the_pages() {
        /// A page's rows, counted each time they are looked at.
        struct Counted<'a>(std::ops::Range<usize>, &'a std::cell::Cell<usize>);
        impl std::borrow::Borrow<std::ops::Range<usize>> for Counted<'_> {
            fn borrow(&self) -> &std::ops::Range<usize> {
                self.1.set(self.1.get() + 1);
                &self.0
            }
        }
        // Pages of three rows, the view of 50 halfway up: how many pages
        // are looked at, and how many are over it.
        let looked = |pages: usize| {
            let looks = std::cell::Cell::new(0);
            let placed: Vec<_> = (0..pages)
                .map(|p| Counted(p * 3..p * 3 + 3, &looks))
                .collect();
            let bottom = pages * 3 / 2;
            let near = bottom.saturating_sub(50 * (NEAR + 1))..bottom + 50 * NEAR;
            let found = over(&placed, &near);
            let every = (0..pages).filter(|&p| {
                let at = &placed[p].0;
                at.start < near.end && near.start < at.end
            });
            assert!(every.eq(found.clone()), "{pages} pages");
            (looks.get(), found.len())
        };
        for pages in [10, 1_000, 100_000, 1_000_000] {
            let (looks, _) = looked(pages);
            let most = 2 * (pages.ilog2() as usize + 2);
            assert!(looks <= most, "{pages} pages: {looks} looked at");
        }
        // As many over the view of a long history as of one ten times it.
        assert_eq!(looked(100_000).1, looked(1_000_000).1);
    }

    #[test]
    fn find_draws_the_pages_let_go_on_the_way_to_the_next_place() {
        let area = Rect::new(0, 0, 20, 200);
        let (mut screen, _) = screen(lines(0..50, "tail"), 20, 200);
        screen.prepend(1, written(lines(0..7_000, "middle")));
        screen.prepend(2, written(lines(0..7_000, "old")));
        drawn(&mut screen, area);
        assert!(!screen.pages[0].drawn && screen.pages[1].drawn);
        screen.find("old 1");
        drawn(&mut screen, area);
        // Nothing found in the rows drawn; either way round, the page let go is.
        assert_eq!(screen.found(), Some((0, 0)));
        assert_eq!(screen.find_gap(false, &[]), Some(2));
        assert_eq!(screen.find_gap(true, &[]), Some(2));
        screen.fill(2, written(lines(0..7_000, "old")));
        drawn(&mut screen, area);
        assert!(screen.pages[0].drawn);
        assert_eq!(screen.find_gap(true, &[2]), None);
        screen.find_next(true);
        let buf = drawn(&mut screen, area);
        assert!((0..200).any(|y| row(&buf, y).starts_with("old 1")));
        // Looked through already, a page let go again is not again.
        assert_eq!(screen.find_gap(true, &[2]), None);
    }

    #[test]
    fn find_from_nothing_found_lands_on_the_nearest_place_that_way() {
        let area = Rect::new(0, 0, 20, 200);
        for (older, place) in [(false, 1), (true, 11)] {
            let (mut screen, _) = screen(lines(0..50, "tail"), 20, 200);
            screen.prepend(1, written(lines(0..7_000, "middle")));
            screen.prepend(2, written(lines(0..7_000, "old")));
            drawn(&mut screen, area);
            // Nothing typed yet, nothing to draw for it.
            screen.find("");
            drawn(&mut screen, area);
            assert_eq!(screen.find_gap(older, &[]), None);
            screen.find("old 699");
            drawn(&mut screen, area);
            assert_eq!(screen.found(), Some((0, 0)));
            assert_eq!(screen.find_gap(older, &[]), Some(2));
            screen.fill(2, written(lines(0..7_000, "old")));
            drawn(&mut screen, area);
            assert_eq!(screen.find_gap(older, &[2]), None);
            // Newer than the view, round from the first row: the oldest
            // place; older, the newest above it.
            screen.find_next(older);
            assert_eq!(screen.found(), Some((place, 11)));
        }
    }

    #[test]
    fn find_goes_round_through_the_pages_let_go_past_the_last_place() {
        let area = Rect::new(0, 0, 20, 200);
        let (mut screen, _) = screen(lines(0..50, "tail"), 20, 200);
        screen.prepend(1, written(lines(0..7_000, "middle")));
        screen.prepend(2, written(lines(0..7_000, "tail")));
        drawn(&mut screen, area);
        assert!(!screen.pages[0].drawn);
        screen.find("tail 7");
        drawn(&mut screen, area);
        assert_eq!(screen.found(), Some((1, 1)));
        // Newer than the newest place, round from the first row.
        assert_eq!(screen.find_gap(false, &[]), Some(2));
        // Older than the oldest, round from the newest row: none below.
        assert_eq!(screen.find_gap(true, &[]), Some(2));
        screen.fill(2, written(lines(0..7_000, "tail")));
        drawn(&mut screen, area);
        assert_eq!(screen.find_gap(false, &[2]), None);
        screen.find_next(false);
        let buf = drawn(&mut screen, area);
        assert!((0..200).any(|y| row(&buf, y).trim_end() == "tail 7"));
        assert_eq!(screen.found().map(|(at, _)| at), Some(1));
    }

    #[test]
    fn a_picked_line_is_kept_in_view_with_rows_under_it() {
        let lines: Vec<_> = (0..20).map(|i| Line::from(format!("row {i}"))).collect();
        let (mut screen, _) = screen(lines, 10, 5);
        let area = Rect::new(0, 0, 10, 5);
        let mut buf = Buffer::empty(area);
        let mut keep = |screen: &mut Screen, line, below| {
            screen.keep_in_view(line, below);
            screen.render(area, &mut buf, |_| None);
            (
                row(&buf, 0).trim_end().to_owned(),
                row(&buf, 4).trim_end().to_owned(),
            )
        };
        // Down from the top: no scroll while it shows, then as little as it takes.
        screen.hold(usize::MAX);
        assert_eq!(keep(&mut screen, 2, 2).0, "row 0");
        assert_eq!(keep(&mut screen, 8, 2).1, "row 10");
        // Already in view: it stays put.
        assert_eq!(keep(&mut screen, 7, 2).1, "row 10");
        // Up: the line at the top, and near the top the whole way up.
        assert_eq!(keep(&mut screen, 4, 2).0, "row 4");
        assert_eq!(keep(&mut screen, 1, 2).0, "row 0");
    }

    /// A card brought into view stays where it is when it is in view,
    /// comes midway when it is not, and from its first row when it is
    /// taller than the view; its mark beats as it comes.
    #[test]
    fn a_card_revealed_comes_midway_unless_in_view_and_its_mark_beats() {
        let area = Rect::new(0, 0, 20, 6);
        let mut screen = Screen::default();
        screen.push(lines(0..10, "old"));
        let card = vec![Line::from("? Ship it?"), Line::from("┃ 1. Now")];
        screen.push_marked(
            card,
            vec![(0, Mark::Tag(Tag::Ask(1))), (1, Mark::Tag(Tag::Ask(1)))],
        );
        screen.push(lines(0..30, "new"));
        let shown = |buf: &Buffer| {
            (0..6)
                .map(|y| row(buf, y).trim_end().to_owned())
                .collect::<Vec<_>>()
        };
        let buf = drawn(&mut screen, area);
        assert!(!shown(&buf).contains(&"? Ship it?".to_owned()));
        // Out of view: midway, the keys' reversed beat on its mark.
        screen.land(Tag::Ask(1), "?");
        let buf = drawn(&mut screen, area);
        assert_eq!(&shown(&buf)[2..4], ["? Ship it?", "┃ 1. Now"]);
        let mark = buf[(0, 2)].modifier;
        assert!(mark.contains(Modifier::REVERSED), "{mark:?}");
        assert!(screen.pulsing(Instant::now()));
        // In view, scrolled a row: left where it is.
        screen.scroll(1);
        let before = shown(&drawn(&mut screen, area));
        screen.land(Tag::Ask(1), "?");
        assert_eq!(shown(&drawn(&mut screen, area)), before);
        // Taller than the view: from its first row, a row over it.
        let tall: Vec<Line<'static>> = (0..10).map(|n| Line::from(format!("┃ {n}"))).collect();
        let marks = (0..11).map(|at| (at, Mark::Tag(Tag::Ask(2)))).collect();
        let mut rows = vec![Line::from("? Tag it?")];
        rows.extend(tall);
        screen.push_marked(rows, marks);
        screen.push(lines(0..30, "newer"));
        drawn(&mut screen, area);
        screen.land(Tag::Ask(2), "?");
        assert_eq!(shown(&drawn(&mut screen, area))[1], "? Tag it?");
    }

    #[test]
    fn a_card_put_in_anew_keeps_the_rows_scrolled_to() {
        // A long line wraps over rows above where the view is.
        let mut lines = vec![Line::from("one two three four five six seven")];
        lines.extend((0..20).map(|i| Line::from(format!("row {i}"))));
        let (mut screen, _) = screen(lines.clone(), 10, 5);
        screen.show_row(0, 0);
        let area = Rect::new(0, 0, 10, 5);
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);
        screen.scroll(-6);
        screen.render(area, &mut buf, |_| None);
        let before = row(&buf, 0);
        for _ in 0..3 {
            screen.replace_marked(lines.clone(), Vec::new());
            screen.render(area, &mut buf, |_| None);
            assert_eq!(row(&buf, 0), before);
        }
    }

    #[test]
    fn another_card_shown_from_its_top_drops_the_kept_scroll() {
        let lines: Vec<Line<'static>> = (0..20).map(|i| Line::from(format!("row {i}"))).collect();
        let (mut screen, _) = screen(lines, 10, 5);
        let area = Rect::new(0, 0, 10, 5);
        let mut buf = Buffer::empty(area);
        screen.show_row(10, 0);
        screen.render(area, &mut buf, |_| None);
        assert_eq!(row(&buf, 0).trim_end(), "row 10");
        let other: Vec<Line<'static>> = (0..20).map(|i| Line::from(format!("post {i}"))).collect();
        screen.replace_marked(other, Vec::new());
        screen.show_row(0, 0);
        screen.render(area, &mut buf, |_| None);
        assert_eq!(row(&buf, 0).trim_end(), "post 0");
    }

    #[test]
    fn a_pictures_rows_are_cut_at_the_edge_not_wrapped() {
        let cells: String = std::iter::repeat_n(crate::image::PLACEHOLDER, 30).collect();
        let picture = Line::from(vec![Span::raw("  "), Span::raw(cells)]);
        let (mut kitty, _) = screen(vec![picture.clone(), picture], 20, 5);
        assert_eq!(kitty.height(20), 2);
        let blocks = Line::from("  ▀▄▀▄ ▀▄▀▄ ▀▄▀▄ ▀▄▀▄ ▀▄▀▄ ▀▄▀▄");
        let (mut banner, _) = screen(vec![blocks], 20, 5);
        assert_eq!(banner.height(20), 1);
        // A rule drawn wider than the screen ends at its edge.
        let rule = Line::from(vec![Span::raw("─ Notes "), Span::raw("─".repeat(72))]);
        let (mut worked, _) = screen(vec![rule], 20, 5);
        assert_eq!(worked.height(20), 1);
        // Text that only ends in a rule's characters still wraps.
        let text = Line::from("a box drawn as a line of text ──");
        let (mut diagram, _) = screen(vec![text], 20, 5);
        assert_eq!(diagram.height(20), 2);
    }

    #[test]
    fn a_narrower_screen_wraps_the_rows_again() {
        let lines = vec![Line::from("one two three four five six")];
        let (mut screen, _) = screen(lines, 40, 5);
        let area = Rect::new(0, 0, 12, 5);
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);
        assert_eq!(row(&buf, 0).trim_end(), "one two");
        let last = screen.shown.len() as u16 - 1;
        assert_eq!(
            drag(&mut screen, (0, 0), (11, last)),
            Some(Action::Copy("one two three four five six".into()))
        );
    }

    #[test]
    fn a_row_put_under_a_tagged_one_moves_what_is_below_it() {
        let mut screen = Screen::default();
        let lines: Vec<Line> = (0..20).map(|i| Line::from(format!("row {i}"))).collect();
        screen.push_marked(lines, vec![(5, Mark::Tag(Tag::End(5)))]);
        let area = Rect::new(0, 0, 20, 5);
        let draw = |screen: &mut Screen| {
            let mut buf = Buffer::empty(area);
            screen.render(area, &mut buf, |_| None);
            (0..5)
                .map(|y| row(&buf, y).trim_end().to_owned())
                .collect::<Vec<_>>()
        };
        draw(&mut screen);
        // Scrolled to the rows around it: they stay where they were, and
        // the row goes in under the tagged one.
        screen.hold(13);
        assert_eq!(draw(&mut screen)[..2], ["row 2", "row 3"]);
        let pill = || Some(Line::from("  👍"));
        assert!(screen.put_under(Tag::End(5), Tag::Reactions(5), pill()));
        assert_eq!(
            draw(&mut screen),
            ["row 2", "row 3", "row 4", "row 5", "  👍"]
        );
        // Put again, it is changed in place; none takes it off.
        assert!(screen.put_under(Tag::End(5), Tag::Reactions(5), Some(Line::from("  🎉"))));
        assert_eq!(draw(&mut screen)[4], "  🎉");
        assert!(screen.put_under(Tag::End(5), Tag::Reactions(5), None));
        assert_eq!(draw(&mut screen)[4], "row 6");
        assert_eq!(screen.texts().len(), 20);
        // At the newest rows, the view stays there.
        screen.latest();
        assert!(screen.put_under(Tag::End(5), Tag::Reactions(5), pill()));
        assert_eq!(draw(&mut screen)[4], "row 19");
        assert!(!screen.put_under(Tag::End(99), Tag::Reactions(99), pill()));
    }

    /// What each row drawn is, to compare two layouts of the same rows.
    fn laid_out(screen: &Screen) -> Vec<String> {
        (screen.shown.iter())
            .map(|shown| {
                let text = crate::transcript::seen(&shown.line);
                format!(
                    "{text}|{:?}|{:?}|{}|{}|{:?}|{:?}",
                    shown.link, shown.joins, shown.opens, shown.first, shown.buttons, shown.bar
                )
            })
            .collect()
    }

    /// The same rows laid out from nothing at `width`.
    fn laid_afresh(screen: &Screen, width: usize) -> Vec<String> {
        let mut fresh = Screen {
            rows: (screen.rows.iter())
                .map(|row| Row {
                    line: row.line.clone(),
                    rest: row.rest.clone(),
                    link: row.link.clone(),
                    tag: row.tag,
                    buttons: row.buttons.clone(),
                    opens: row.opens,
                    over: row.over,
                    bar: row.bar,
                    written: row.written,
                })
                .collect(),
            ..Screen::default()
        };
        fresh.wrap(width);
        laid_out(&fresh)
    }

    #[test]
    fn rows_changed_far_up_are_laid_out_alone_and_the_rest_only_move() {
        // Long rows wrap: what is laid out again must wrap as afresh.
        let long = |i: usize| Line::from(format!("row {i} {}", "words that wrap ".repeat(i % 4)));
        let mut lines: Vec<Line<'static>> = (0..400).map(long).collect();
        lines[3] = Line::from("• Started a ▸");
        let mut screen = Screen::default();
        screen.push_marked(
            lines,
            vec![
                (3, Mark::Tag(Tag::Tasks(1))),
                (7, Mark::Tag(Tag::End(7))),
                (9, Mark::Tag(Tag::Group(2))),
            ],
        );
        let (width, height) = (24, 10);
        let area = Rect::new(0, 0, width, height);
        screen.render(area, &mut Buffer::empty(area), |_| None);
        let width = usize::from(width);
        assert_eq!(laid_out(&screen), laid_afresh(&screen, width));
        // The rows under a change are the very rows drawn before, moved:
        // none of them laid out again.
        let under = |screen: &Screen, from: usize| -> Vec<*const Line<'static>> {
            let at = screen.shown_at(from).unwrap();
            screen.shown[at..]
                .iter()
                .map(|s| Arc::as_ptr(&s.line))
                .collect()
        };
        let before = under(&screen, 20);
        let open = vec![
            Line::from("• Started a ▾"),
            Line::from("  a: working, a long line of its state that wraps"),
            Line::from("  b: done"),
        ];
        assert!(screen.replace_tagged(Tag::Tasks(1), open, Vec::new()));
        assert_eq!(laid_out(&screen), laid_afresh(&screen, width));
        assert_eq!(under(&screen, 22), before, "grown by two");
        assert!(screen.replace_tagged(Tag::Tasks(1), vec!["• Started a ▸".into()], Vec::new()));
        assert_eq!(laid_out(&screen), laid_afresh(&screen, width));
        assert_eq!(under(&screen, 20), before, "back as it was");
        // Put under, changed in place and taken off.
        let pill = |s: &str| Some(Line::from(format!("  {s}")));
        for put in [
            pill("👍"),
            pill("👍 a much longer row of reactions that wraps"),
            None,
        ] {
            assert!(screen.put_under(Tag::End(7), Tag::Reactions(7), put));
            assert_eq!(laid_out(&screen), laid_afresh(&screen, width));
        }
        assert_eq!(under(&screen, 20), before);
        // Cut out, with the blank rows over it.
        assert!(screen.cut_tagged(Tag::Group(2)));
        assert_eq!(laid_out(&screen), laid_afresh(&screen, width));
        assert_eq!(under(&screen, 19), before);
        // The newest rows written meanwhile are laid out too.
        screen.push(vec![long(3), long(2)]);
        assert!(screen.replace_tagged(Tag::Tasks(1), vec!["• Started a ▾".into()], Vec::new()));
        assert_eq!(laid_out(&screen), laid_afresh(&screen, width));
        assert_eq!(screen.wrapped, screen.rows.len());
    }

    #[test]
    fn a_change_far_up_keeps_the_view_scrolled_on_the_same_rows() {
        let (mut screen, _) = screen(rows(0..200), 20, 5);
        screen.push_marked(vec![Line::from("x")], vec![(0, Mark::Tag(Tag::Tasks(1)))]);
        screen.push(rows(201..400));
        let area = Rect::new(0, 0, 20, 5);
        let draw = |screen: &mut Screen| {
            let mut buf = Buffer::empty(area);
            screen.render(area, &mut buf, |_| None);
            row(&buf, 0).trim_end().to_owned()
        };
        draw(&mut screen);
        // Scrolled up under the change: the view stays on its rows.
        screen.hold(50);
        let top = draw(&mut screen);
        let three = vec!["a".into(), "b".into(), "c".into()];
        assert!(screen.replace_tagged(Tag::Tasks(1), three, Vec::new()));
        assert_eq!(draw(&mut screen), top);
        // Scrolled up over it, to rows the change is under: the same.
        screen.hold(screen.back() + 300);
        let top = draw(&mut screen);
        assert!(screen.replace_tagged(Tag::Tasks(1), vec!["x".into()], Vec::new()));
        assert_eq!(draw(&mut screen), top);
        // At the newest rows: still there.
        screen.latest();
        let newest = draw(&mut screen);
        assert!(screen.replace_tagged(Tag::Tasks(1), vec!["y".into(), "z".into()], Vec::new()));
        assert_eq!(draw(&mut screen), newest);
    }

    #[test]
    fn a_page_drawn_above_grows_and_shrinks_with_its_tagged_rows() {
        let (mut screen, _) = screen(rows(100..160), 20, 5);
        let mut older = Screen::default();
        older.push(rows(0..3));
        older.push_marked(
            vec![Line::from("• Started a, b ▸")],
            vec![(0, Mark::Tag(Tag::Group(1)))],
        );
        older.push(rows(4..6));
        screen.prepend(0, older);
        assert_eq!(screen.pages[0].rows, 6);
        let open = vec![Line::from("▾"), Line::from("a"), Line::from("b")];
        assert!(screen.replace_tagged(Tag::Group(1), open, Vec::new()));
        assert_eq!(screen.pages[0].rows, 8);
        assert!(screen.put_under(Tag::Group(1), Tag::Reactions(1), Some("👀".into())));
        assert_eq!(screen.pages[0].rows, 9);
        assert!(screen.put_under(Tag::Group(1), Tag::Reactions(1), None));
        assert!(screen.replace_tagged(Tag::Group(1), vec!["▸".into()], Vec::new()));
        assert_eq!(screen.pages[0].rows, 6);
        assert_eq!(screen.texts()[6], "row 100");
    }

    #[test]
    fn tagged_rows_are_replaced_whole_and_a_button_is_no_underlined_link() {
        let mut screen = Screen::default();
        screen.push(vec![Line::from("before")]);
        screen.push_marked(
            vec![Line::from("• Started a, b ▸")],
            vec![
                (0, Mark::Tag(Tag::Group(1))),
                (0, Mark::Link(format!("{BUTTON}fold/1"))),
            ],
        );
        screen.push(vec![Line::from("after")]);
        let area = Rect::new(0, 0, 30, 6);
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);
        assert!(!buf[(3, 1)].modifier.contains(Modifier::UNDERLINED));
        assert!(screen.link_cells(&buf).is_empty(), "never an OSC 8 link");
        screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 3, 1));
        assert_eq!(
            screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), 3, 1)),
            Some(Action::Open("sonny:fold/1".into()))
        );
        let open = vec![
            Line::from("• Started a, b ▾"),
            Line::from("• Started a"),
            Line::from("• Started b"),
        ];
        assert!(screen.replace_tagged(Tag::Group(1), open, Vec::new()));
        assert_eq!(
            screen.texts(),
            [
                "before",
                "• Started a, b ▾",
                "• Started a",
                "• Started b",
                "after"
            ]
        );
        assert!(screen.replace_tagged(
            Tag::Group(1),
            vec![Line::from("• Started a, b ▸")],
            Vec::new()
        ));
        assert_eq!(screen.texts(), ["before", "• Started a, b ▸", "after"]);
        assert!(!screen.replace_tagged(Tag::Group(2), Vec::new(), Vec::new()));
    }

    #[test]
    fn a_project_bar_stays_on_rows_drawn_again_and_rows_put_under() {
        let mut screen = Screen::default();
        screen.push_marked(
            vec![Line::from("• Started a ▸"), Line::from("after")],
            vec![
                (0, Mark::Tag(Tag::Group(1))),
                (0, Mark::Bar(2)),
                (1, Mark::Tag(Tag::End(4))),
            ],
        );
        let open = vec![Line::from("• Started a ▾"), Line::from("• Started a")];
        assert!(screen.replace_tagged(Tag::Group(1), open, Vec::new()));
        assert_eq!(screen.bars(), [Some(2), Some(2), None]);
        assert!(screen.put_under(Tag::Group(1), Tag::Reactions(1), Some("   🎉".into())));
        assert!(screen.put_under(Tag::End(4), Tag::Reactions(4), Some("   👍".into())));
        assert_eq!(screen.bars(), [Some(2), Some(2), Some(2), None, None]);
    }

    #[test]
    fn a_click_finds_the_line_pushed_under_it_and_its_column() {
        let mut screen = Screen::default();
        screen.push(vec![
            Line::from("one"),
            Line::from("two words that wrap"),
            Line::from("three"),
        ]);
        let area = Rect::new(2, 1, 10, 6);
        let mut buf = Buffer::empty(Rect::new(0, 0, 12, 8));
        screen.render(area, &mut buf, |_| None);
        assert_eq!(screen.line_at(2, 1), Some((0, 0)));
        assert_eq!(screen.line_at(5, 2), Some((1, 3)));
        // The wrapped part of a line, and past the last, find none.
        assert_eq!(screen.line_at(5, 3), None);
        let last = (1..7).rev().find(|&row| screen.line_at(2, row).is_some());
        assert_eq!(screen.line_at(2, last.unwrap()), Some((2, 0)));
        assert_eq!(screen.line_at(2, last.unwrap() + 1), None);
        assert_eq!(screen.line_at(1, 1), None);
    }

    #[test]
    fn an_agents_name_opens_it_in_its_color_even_on_a_row_that_opens_elsewhere() {
        let mut screen = Screen::default();
        screen.push(vec![Line::from("calc.neg's tests pass; ask calc.add.")]);
        screen.push_marked(
            vec![Line::from("↳ From calc.neg ▸")],
            vec![(0, Mark::Link(format!("{BUTTON}said/7")))],
        );
        let area = Rect::new(0, 0, 40, 3);
        let mut buf = Buffer::empty(area);
        let agent = |word: &str| {
            ["calc.neg", "calc.add"]
                .contains(&word)
                .then(|| format!("{}{word}", crate::links::AGENT))
        };
        screen.render(area, &mut buf, agent);
        let click = |screen: &mut Screen, x, y| {
            screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
            screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), x, y))
        };
        // Its own `'s` and the sentence's dot are no part of it.
        assert_eq!(
            click(&mut screen, 2, 0),
            Some(Action::Open("sonny:agent/calc.neg".into()))
        );
        assert_eq!(click(&mut screen, 8, 0), None);
        assert_eq!(
            click(&mut screen, 30, 0),
            Some(Action::Open("sonny:agent/calc.add".into()))
        );
        assert_eq!(click(&mut screen, 35, 0), None);
        assert_eq!(buf[(0, 0)].fg, Color::Blue);
        assert!(!buf[(0, 0)].modifier.contains(Modifier::UNDERLINED));
        assert_eq!(buf[(9, 0)].fg, Color::Reset);
        // The name opens the agent; the rest of the row, the message.
        assert_eq!(
            click(&mut screen, 9, 1),
            Some(Action::Open("sonny:agent/calc.neg".into()))
        );
        assert_eq!(
            click(&mut screen, 3, 1),
            Some(Action::Open("sonny:said/7".into()))
        );
        assert_eq!(screen.last_agent().as_deref(), Some("calc.neg"));
        assert!(screen.link_cells(&buf).is_empty(), "never an OSC 8 link");
        // A right click on a name is the other way to it; elsewhere,
        // nothing.
        let right = |screen: &mut Screen, x, y| {
            screen.mouse(mouse(MouseEventKind::Down(MouseButton::Right), x, y))
        };
        assert_eq!(
            right(&mut screen, 2, 0),
            Some(Action::Open("sonny:other/calc.neg".into()))
        );
        assert_eq!(right(&mut screen, 3, 1), None);
        assert_eq!(right(&mut screen, 8, 0), None);
    }

    #[test]
    fn older_rows_drawn_above_keep_their_marks() {
        let mut screen = Screen::default();
        screen.push(vec![Line::from("newest")]);
        let mut older = Screen::default();
        older.push_marked(
            vec![Line::from("older"), Line::from("• Started a ▸")],
            vec![
                (0, Mark::Tag(Tag::End(1))),
                (1, Mark::Link(format!("{BUTTON}fold/1"))),
            ],
        );
        // Changed while it was written on its own, as an older page is.
        older.replace_tagged(
            Tag::End(1),
            vec![Line::from("older, again")],
            vec![(0, Mark::Tag(Tag::End(1)))],
        );
        screen.prepend(0, older);
        assert_eq!(screen.texts(), ["older, again", "• Started a ▸", "newest"]);
        assert!(screen.has(Tag::End(1)));
        assert_eq!(screen.links()[1].as_deref(), Some("sonny:fold/1"));
        assert!(screen.put_under(Tag::End(1), Tag::Reactions(1), Some(Line::from("  👍"))));
        assert_eq!(screen.texts()[1], "  👍");
    }

    #[test]
    fn an_address_cut_over_a_cards_rows_opens_whole_from_every_part() {
        // A decision's card, as a lead's window draws it: the question a
        // button that brings it to the composer, a bar down every row.
        let url = "https://example.com/lydakis/agent/pull/1489/files#diff-0123456789abcdef";
        let ask = crate::asks::call(
            "1/c1",
            &serde_json::json!({
                "question": format!("Merge it? See {url} first"),
                "why": format!("The diff is at {url} and it is long"),
                "options": [{"label": "Merge", "explanation": format!("Look at {url} then go")}],
            }),
        )
        .unwrap();
        let card = crate::asks::card(&ask, &crate::asks::State::Open, false, 60);
        let mut marks: Vec<(usize, Mark)> = (card.question.clone())
            .map(|row| (row, Mark::Link(format!("{BUTTON}card/1"))))
            .collect();
        marks.extend(
            (card.hangs.into_iter().enumerate()).map(|(row, hang)| (row, Mark::Hangs(hang))),
        );
        let mut screen = Screen::default();
        screen.push_marked(card.rows, marks);
        let area = Rect::new(0, 0, 60, 12);
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);
        let row = |y: u16| (0..60).map(|x| buf[(x, y)].symbol()).collect::<String>();
        assert_eq!(
            row(1).trim_end(),
            "┃ https://example.com/lydakis/agent/pull/1489/files#diff-012"
        );
        assert_eq!(row(2).trim_end(), "┃ 3456789abcdef first");
        // Each part of each address, the question's, the why's and the
        // option's, opens the whole of it; the bar is no part of it.
        let cells = screen.link_cells(&buf);
        let mut opened: Vec<(u16, u16, &str)> = (cells.iter())
            .filter_map(|(x, y, cell)| {
                let rest = cell.symbol().strip_prefix("\x1b]8;;")?;
                Some((*x, *y, rest.split('\x1b').next().unwrap()))
            })
            .collect();
        opened.sort_by_key(|(x, y, _)| (*y, *x));
        assert_eq!(
            opened.iter().map(|(x, y, _)| (*x, *y)).collect::<Vec<_>>(),
            [(2, 1), (2, 2), (2, 4), (2, 5), (5, 9), (5, 10)],
            "{opened:?}"
        );
        assert!(opened.iter().all(|(.., opens)| *opens == url), "{opened:?}");
        // A click on the question still brings it to the composer, on its
        // address too.
        for (x, y) in [(5, 0), (10, 2)] {
            screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
            assert_eq!(
                screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), x, y)),
                Some(Action::Open(format!("{BUTTON}card/1")))
            );
        }
        // A click on the why's address opens it, whole.
        screen.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 4, 5));
        assert_eq!(
            screen.mouse(mouse(MouseEventKind::Up(MouseButton::Left), 4, 5)),
            Some(Action::Open(url.into()))
        );
    }

    #[test]
    fn hover_matches_reference_across_wrapped_messages_hangs_retag_and_scroll() {
        let mut screen = Screen::default();
        // Push many earlier messages to exercise a large scrolled buffer.
        for i in 0..200_i64 {
            screen.push(vec![
                Line::default(),
                Line::from(format!(
                    "› prompt {i} with enough words to wrap across multiple narrow screen lines"
                )),
            ]);
            screen.mark_last(Mark::Tag(Tag::End(i * 2 + 1)));
            screen.push(vec![Line::default(), Line::from(format!("↳ agent.{i}"))]);
            screen.mark_last(Mark::Over);
            screen.push(vec![
                Line::from(format!(
                    "• Reply {i} spanning multiple wrapped lines in a narrow viewport for testing."
                )),
                Line::from("  Second paragraph of the reply."),
            ]);
            screen.mark_last(Mark::Tag(Tag::Streamed(i as u64)));
            // Also verify retag updates Shown's role cleanly after layout.
            if i == 199 {
                let mut buf = Buffer::empty(Rect::new(0, 0, 28, 12));
                screen.render(Rect::new(0, 0, 28, 12), &mut buf, |_| None);
            }
            assert!(screen.retag(Tag::Streamed(i as u64), Tag::End(i * 2 + 2)));
            screen.push(vec![Line::from("  👍")]);
            screen.mark_last(Mark::Tag(Tag::Reactions(i * 2 + 2)));
            screen.push(vec![Line::from("└ started helper")]);
            screen.mark_last(Mark::Tag(Tag::SetGoing(i as u64)));
        }
        screen.push(vec![Line::default()]);
        let area = Rect::new(0, 0, 28, 16);
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);

        // Reference implementation matching the original full-buffer scan.
        let ref_hovered = |s: &Screen| -> Option<(usize, usize, i64, usize, bool)> {
            let (col, row) = s.hover?;
            if !s.reaches(col, row) || s.selection.is_some() {
                return None;
            }
            let (at, _) = s.spot(col, row)?;
            let firsts: Vec<usize> = (s.shown.iter().enumerate())
                .filter(|(_, sh)| sh.first)
                .map(|(i, _)| i)
                .collect();
            let mut r = firsts.partition_point(|&f| f <= at).checked_sub(1)?;
            let hangs = |row: &Row| {
                matches!(
                    row.tag,
                    Some(Tag::Reactions(_) | Tag::Picked(_) | Tag::SetGoing(_) | Tag::Ran(_))
                )
            };
            let blank = |row: &Row| row.tag.is_none() && row.line.width() == 0;
            let ends = |row: &Row| hangs(row) || matches!(row.tag, Some(Tag::End(_)));
            if r > 0 && blank(&s.rows[r]) && ends(&s.rows[r - 1]) {
                r -= 1;
            }
            while r > 0 && hangs(&s.rows[r]) {
                r -= 1;
            }
            let lead = |row: &Row| -> String {
                (row.line.spans.iter())
                    .flat_map(|sp| sp.content.chars())
                    .take(2)
                    .collect()
            };
            let opens = |row: &Row| row.opens || matches!(lead(row).as_str(), "• " | "› ");
            let mut end = None;
            for (k, cand) in s.rows.iter().enumerate().skip(r) {
                if k > r && opens(cand) {
                    return None;
                }
                if let Some(Tag::End(node)) = cand.tag {
                    end = Some((k, node));
                    break;
                }
            }
            let (end, node) = end?;
            let start = (0..=end).rev().find(|&k| opens(&s.rows[k]))?;
            if start > r {
                return None;
            }
            let first = *firsts.get(start)?;
            let top = match start.checked_sub(1) {
                Some(over) if s.rows[over].over => *firsts.get(over)?,
                _ => first,
            };
            let end_shown = *firsts.get(end)?;
            Some((first, top, node, end_shown, lead(&s.rows[start]) == "› "))
        };

        // Check every visible row at both bottom and scrolled-up positions.
        for scroll in [0_isize, 30, 120] {
            if scroll > 0 {
                screen.scroll(scroll);
                screen.render(area, &mut buf, |_| None);
            }
            for y in 0..area.height {
                screen.hover = Some((5, y));
                let got = screen
                    .hovered()
                    .map(|h| (h.first, h.top, h.node, h.end, h.mine));
                assert_eq!(
                    got,
                    ref_hovered(&screen),
                    "mismatch at scroll={scroll} y={y}"
                );
                assert_eq!(screen.hovered_note(), None);
            }
        }
        // Check react_spot on the last agent reply with a Reactions pill.
        screen.scroll(-10_000);
        screen.render(area, &mut buf, |_| None);
        screen.hover = Some((5, area.height - 2));
        let h = screen.hovered().expect("hovered last agent reply");
        assert!(!h.mine);
        let (rx_row, rx_col) = screen
            .react_spot(h.end, h.node)
            .expect("react spot on pill");
        assert!(screen.shown[rx_row].line.to_string().contains("👍"));
        assert_eq!(rx_col, screen.shown[rx_row].line.width() + 1);
    }

    #[test]
    fn hover_note_matches_reference_on_wrapped_and_scrolled_notes() {
        let mut screen = Screen::default();
        let ms1 = 1_794_042_780_000;
        let ms2 = 1_794_042_840_000;
        let lines = vec![
            Line::default(),
            Line::from(" ◆ First note with a long title that wraps across lines"),
            Line::from("     Body line one with enough text to wrap cleanly."),
            Line::default(),
            Line::from(" ◆ Undated note"),
            Line::from("     No written timestamp here."),
            Line::default(),
            Line::from(" ◆ Second dated note"),
            Line::from("     More wrapped body text for the second note."),
        ];
        let marks = vec![
            (1, Mark::Tag(Tag::Note(1))),
            (1, Mark::Written(ms1)),
            (4, Mark::Tag(Tag::Note(2))),
            (7, Mark::Tag(Tag::Note(3))),
            (7, Mark::Written(ms2)),
        ];
        screen.replace_marked(lines, marks);
        let area = Rect::new(0, 0, 26, 8);
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);

        let ref_note = |s: &Screen| -> Option<(usize, i64)> {
            let (col, row) = s.hover?;
            if !s.area.contains((col, row).into())
                || s.selection.is_some()
                || usize::from(row - s.area.y) >= s.drawn
            {
                return None;
            }
            let (at, _) = s.spot(col, row)?;
            let firsts: Vec<usize> = (s.shown.iter().enumerate())
                .filter(|(_, sh)| sh.first)
                .map(|(i, _)| i)
                .collect();
            let r = firsts.partition_point(|&f| f <= at).checked_sub(1)?;
            let is_note = |row: &Row| matches!(row.tag, Some(Tag::Note(_)));
            if s.rows[r].line.width() == 0 && s.rows.get(r + 1).is_some_and(is_note) {
                return None;
            }
            let head = (0..=r).rev().find(|&k| is_note(&s.rows[k]))?;
            Some((*firsts.get(head)?, s.rows[head].written?))
        };

        for scroll in [0_isize, 3, 6] {
            if scroll > 0 {
                screen.scroll(scroll);
                screen.render(area, &mut buf, |_| None);
            }
            for y in 0..area.height {
                screen.hover = Some((4, y));
                assert_eq!(
                    screen.hovered_note(),
                    ref_note(&screen),
                    "note mismatch at scroll={scroll} y={y}"
                );
                assert_eq!(screen.hovered().map(|h| h.node), None);
            }
        }
    }
}
