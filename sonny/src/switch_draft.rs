//! Unsent input between two windows in the same terminal.

mod handoff;

use super::{
    App, Event, KeyCode, KeyEventKind, KeyModifiers, Quote, attach, frames, prompt, read_keys,
};
use crate::{look, reading};
use ratatui::{
    Terminal,
    backend::Backend,
    buffer::Buffer,
    layout::Rect,
    style::Stylize,
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};
use std::collections::HashMap;
use std::time::Instant;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Neither a store path nor a name identifies the recipient after reuse.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(super) struct Identity(String, i64);

impl Identity {
    pub(super) fn id(&self) -> i64 {
        self.1
    }
    pub(super) fn check(&self, store: Option<&str>, id: Option<i64>) -> Result<(), String> {
        if store != Some(self.0.as_str()) || id != Some(self.1) {
            return Err("the store or agent changed; the message was not sent".into());
        }
        Ok(())
    }

    pub(super) fn new(store: Option<&str>, id: Option<i64>) -> Option<Self> {
        Some(Self(
            store.filter(|s| !s.is_empty())?.to_owned(),
            id.filter(|id| *id > 0)?,
        ))
    }
}

#[derive(Default)]
pub(super) struct Draft {
    bound: String,
    input: prompt::Prompt,
    pictures: Vec<Option<attach::Picture>>,
    quotes: Vec<Quote>,
}

impl Draft {
    fn from_window(app: &mut App) -> Self {
        Self {
            bound: app.bot.clone(),
            input: std::mem::take(&mut app.input),
            pictures: std::mem::take(&mut app.pictures),
            quotes: std::mem::take(&mut app.quotes),
        }
    }

    fn empty(&self) -> bool {
        self.input.is_empty() && self.quotes.is_empty()
    }

    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.bound.len()
            + self.input.len()
            + attachments(&self.pictures, &self.quotes)
    }

    fn land(self, app: &mut App) {
        if !self.empty() {
            app.chatting = true;
            app.input = self.input;
            app.pictures = self.pictures;
            app.quotes = self.quotes;
        }
    }
}

/// Saved drafts share a byte allowance. The active window and its one
/// pending editor are separate. Never strand navigation on a full cache:
/// an empty composer can always leave, including to reclaim a draft.
const SAVED_BYTES: usize = 2 * attach::MOST_BYTES;

fn attachments(pictures: &[Option<attach::Picture>], quotes: &[Quote]) -> usize {
    std::mem::size_of_val(pictures)
        + std::mem::size_of_val(quotes)
        + pictures
            .iter()
            .flatten()
            .map(|p| p.data.capacity())
            .sum::<usize>()
        + quotes.iter().map(|q| q.said.capacity()).sum::<usize>()
}

/// Only this terminal, only drafts with content. The visible composer
/// owns its draft; it is never also in this map.
#[derive(Default)]
pub(super) struct Drafts {
    saved: HashMap<Identity, Draft>,
    bytes: usize,
    /// Exactly one handoff, consumed on the next runtime.
    next: Option<Box<Pending>>,
    /// A failed lookup never proved an identity. Retain its words only
    /// for another explicit lookup from this very same source.
    unresolved: HashMap<(Identity, String), Draft>,
}

impl Drafts {
    fn keep(&mut self, who: Identity, mut draft: Draft) {
        if !draft.empty() {
            draft.input.forget_layout();
            draft.pictures.shrink_to_fit();
            draft.quotes.shrink_to_fit();
            let prior = self.take(&who);
            // Self-switches never run through this path. In particular,
            // don't overwrite a prior draft by a reused name.
            if let Some(mut prior) = prior {
                prior.input.insert_pending(&draft.input);
                prior.quotes.extend(draft.quotes);
                prior.pictures.extend(draft.pictures);
                draft = prior;
            }
            self.bytes += draft.bytes();
            self.saved.insert(who, draft);
        }
    }

    fn remembered(&self, store: Option<&str>, name: &str) -> Option<Identity> {
        let store = store?;
        let mut matching = self
            .saved
            .iter()
            .filter(|(who, draft)| who.0 == store && draft.bound == name);
        let (who, _) = matching.next()?;
        matching.next().is_none().then(|| who.clone())
    }

    pub(super) fn room_for_first(&self, text: &str) -> bool {
        self.bytes + text.len() + std::mem::size_of::<Draft>() <= SAVED_BYTES
    }

    pub(super) fn may_leave(&self, app: &App) -> bool {
        if app.input.is_empty() && app.quotes.is_empty() {
            return true;
        }
        self.bytes
            + app.input.len()
            + attachments(&app.pictures, &app.quotes)
            + std::mem::size_of::<Draft>()
            + app.bot.len()
            <= SAVED_BYTES
    }

    pub(super) fn named(&mut self, from: Option<&Identity>, name: &str) -> Opening {
        let draft = from
            .and_then(|who| self.unresolved.remove(&(who.clone(), name.to_owned())))
            .unwrap_or_default();
        if !draft.empty() {
            self.bytes -= draft.bytes();
        }
        let mut lookup = Opening::new(name.to_owned(), draft);
        lookup.limit = lookup.limit.min(
            SAVED_BYTES.saturating_sub(self.bytes + lookup.draft.bytes() + name.len())
                + lookup.draft.input.len(),
        );
        lookup
    }

    pub(super) fn unresolved(&mut self, from: Option<&Identity>, opening: Opening) {
        if let Some(from) = from
            && !opening.draft.empty()
        {
            let mut draft = opening.draft;
            draft.bound = opening.name.clone();
            draft.input.forget_layout();
            self.bytes += draft.bytes();
            if let Some(old) = self.unresolved.insert((from.clone(), opening.name), draft) {
                self.bytes -= old.bytes();
            }
        }
    }

    /// Dropping the operation destroys *all* permission to act. Keep
    /// the words, including a cancelled new lead's first message, only
    /// as an ordinary unsent draft under the original identity.
    pub(super) fn abandon(
        &mut self,
        source: Option<&Identity>,
        target: Option<Identity>,
        mut opening: Opening,
        first: Option<First>,
    ) {
        if let Some(first) = first {
            let mut draft = Draft {
                bound: opening.name.clone(),
                ..Default::default()
            };
            draft.input.set(&first.text);
            if Some(&first.who) == target.as_ref() {
                opening = opening.resolve(draft);
            } else {
                self.keep(first.who, draft);
            }
        }
        if let Some(who) = target {
            opening.draft.bound = opening.name;
            self.keep(who, opening.draft);
        } else {
            self.unresolved(source, opening);
        }
    }

    fn take(&mut self, who: &Identity) -> Option<Draft> {
        let draft = self.saved.remove(who)?;
        self.bytes -= draft.bytes();
        Some(draft)
    }
}

/// An editor, not a second App. No access to a client, a picker, a call
/// waiting on the person or the message lane. Enter has no deferred form.
pub(super) struct Opening {
    name: String,
    draft: Draft,
    show_draft: bool,
    warning: Option<&'static str>,
    /// Enter was pressed on words while the destination was still read.
    held: bool,
    limit: usize,
    pub(super) failed: Option<String>,
    /// When the switch began, for the reading sign's time.
    since: Instant,
    /// Where the window left on the screen drew its composer.
    pub(super) bottom: Option<Bottom>,
    /// The highest row the composer has reached on a screen this size,
    /// so rows it took for words since deleted are not left showing them.
    reach: std::cell::Cell<(Rect, u16)>,
}

/// Where a window's line above the composer and its composer were last
/// drawn, so a switch writes only those rows and leaves the rest of the
/// old screen as it was until the destination draws whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Bottom {
    /// The screen they were laid out on: another size lays them anew.
    pub(super) screen: Rect,
    pub(super) status: u16,
    pub(super) composer: Rect,
    pub(super) pad: u16,
}

impl Bottom {
    /// A screen this window did not draw: a one-row composer above the
    /// footer, as [`super::areas`] lays one out.
    fn under(area: Rect) -> Self {
        let pad = area.bottom().saturating_sub(2);
        let column = area.width.saturating_sub(2 * super::GUTTER);
        Self {
            screen: area,
            status: pad.saturating_sub(4),
            composer: Rect::new(super::GUTTER, pad.saturating_sub(1), column, 1),
            pad,
        }
    }
}

impl Opening {
    pub(super) fn new(name: String, draft: Draft) -> Self {
        Self {
            name,
            draft,
            show_draft: false,
            failed: None,
            warning: None,
            held: false,
            limit: agent_client::PROMPT_BYTES,
            since: Instant::now(),
            bottom: None,
            reach: std::cell::Cell::new((Rect::default(), u16::MAX)),
        }
    }

    pub(super) fn insert_into(self, input: &mut prompt::Prompt) {
        input.insert_pending(&self.draft.input);
    }

    /// Esc changes the owner immediately. Repaint the entire strip, not
    /// just the rows needed by a shorter (or empty) returning draft.
    pub(super) fn back_to(&self, name: String) -> Self {
        let mut back = Self::new(name, Draft::default());
        back.bottom = self.bottom;
        back.reach.set(self.reach.get());
        back.show_draft = self.visible();
        back
    }

    pub(super) fn has_input(&self) -> bool {
        self.visible() || !self.draft.empty()
    }

    /// A named lookup has no confirmed recipient yet. Only the edited
    /// text can follow it, never Backspace, Delete or a queued Enter.
    fn resolve(mut self, mut draft: Draft) -> Self {
        if !draft.empty() {
            draft.input.insert_pending(&self.draft.input);
            if draft.input.len() > agent_client::PROMPT_BYTES {
                self.warning = Some("combined draft too long to send; shorten it first");
            }
            self.draft = draft;
        }
        self.limit = agent_client::PROMPT_BYTES;
        self
    }

    pub(super) fn visible(&self) -> bool {
        self.show_draft || self.held || self.failed.is_some() || self.warning.is_some()
    }

    pub(super) fn edit(&mut self, event: Event) -> bool {
        let words = !self.draft.empty();
        let input = &mut self.draft.input;
        let added = match &event {
            Event::Paste(text) => text.len(),
            Event::Key(key) if key.kind != KeyEventKind::Release => match key.code {
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => c.len_utf8(),
                KeyCode::Enter
                    if key
                        .modifiers
                        .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) =>
                {
                    1
                }
                KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) => 1,
                _ => 0,
            },
            _ => 0,
        };
        if added > 0 && input.len().saturating_add(added) > self.limit {
            self.warning = Some(if self.limit < agent_client::PROMPT_BYTES {
                "finish another draft first"
            } else {
                "edit too long"
            });
            return false;
        }
        match event {
            Event::Paste(text) => {
                let text = text.replace("\r\n", "\n").replace('\r', "\n");
                input.insert(&text.replace(|c: char| c.is_control() && c != '\n', " "));
            }
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                let alt = key.modifiers.contains(KeyModifiers::ALT);
                match key.code {
                    KeyCode::Char('u') if ctrl => input.delete_to_start(),
                    KeyCode::Char('k') if ctrl => input.delete_to_end(),
                    KeyCode::Char('w') if ctrl => input.delete_word(),
                    KeyCode::Char('a') if ctrl => input.home(),
                    KeyCode::Char('e') if ctrl => input.end(),
                    KeyCode::Char('b') if ctrl => input.left(),
                    KeyCode::Char('f') if ctrl => input.right(),
                    KeyCode::Char('j') if ctrl => input.insert("\n"),
                    KeyCode::Char(c) if !ctrl && !alt && !c.is_control() => {
                        input.insert(c.encode_utf8(&mut [0; 4]))
                    }
                    KeyCode::Enter if alt || key.modifiers.contains(KeyModifiers::SHIFT) => {
                        input.insert("\n")
                    }
                    // Nothing is sent before the destination is read.
                    KeyCode::Enter if words => {
                        self.held = true;
                        return true;
                    }
                    KeyCode::Backspace if ctrl || alt => input.delete_word(),
                    KeyCode::Backspace => input.backspace(),
                    KeyCode::Delete => input.delete(),
                    KeyCode::Left if ctrl || alt => input.word_left(),
                    KeyCode::Right if ctrl || alt => input.word_right(),
                    KeyCode::Left => input.left(),
                    KeyCode::Right => input.right(),
                    KeyCode::Home => input.home(),
                    KeyCode::End => input.end(),
                    _ => return false,
                }
            }
            Event::Resize(..) => return self.visible(),
            _ => return false,
        }
        self.show_draft = true;
        self.warning = None;
        self.held = false;
        true
    }

    /// When what [`Opening::paint`] draws next changes on its own: the
    /// reading sign shows, takes its time, or its time counts on.
    pub(super) fn changes_at(&self) -> Option<Instant> {
        (self.failed.is_none()).then(|| reading::changes_at(self.since))
    }

    /// The line above the composer while the destination is read.
    fn said(&self, width: usize) -> Line<'static> {
        let (line, short) = if let Some(why) = &self.failed {
            (reading::failed(&self.name, why), "failed")
        } else if let Some(why) = self.warning {
            (Line::from(format!("{} · {why}", self.name)), "full")
        } else if self.held {
            (
                Line::from(format!("not sent yet: {} is still being read", self.name)),
                "not sent",
            )
        } else if !self.visible() {
            return reading::line(self.since);
        } else {
            let word = reading::word(self.since);
            let time = word.strip_prefix(reading::WORD).unwrap_or_default();
            (
                Line::from(format!("reading {}…{time}", self.name)).dim(),
                "",
            )
        };
        if line.width() <= width {
            return line;
        }
        // Never clip the recipient off the end of an explanation. Even
        // when the name itself must be cut, keep both project and suffix.
        let name_width = self.name.width();
        let keep = if name_width > width { 6 } else { name_width };
        let suffix = match short {
            "" => "…".to_owned(),
            _ if width >= short.len() + 3 + keep => format!(" · {short}"),
            _ => " !".to_owned(),
        };
        let room = width.saturating_sub(suffix.width());
        let name = if name_width <= room {
            self.name.clone()
        } else {
            let mut head = crate::transcript::cut(&self.name, room.div_ceil(2));
            let mut left = room.saturating_sub(head.width());
            let mut tail = self.name.len();
            for g in self.name.graphemes(true).rev() {
                if g.width() > left {
                    break;
                }
                left -= g.width();
                tail -= g.len();
            }
            head.push_str(&self.name[tail..]);
            head
        };
        let compact = Line::from(format!("{name}{suffix}"));
        if short.is_empty() {
            compact.dim()
        } else {
            compact
        }
    }

    /// Only the rows the switch owns: the line above the composer and,
    /// once something is typed, the composer with the words. Every other
    /// row of the window left keeps what it showed, as the Rulebook's
    /// Reading has a wait never show less than the screen before it.
    pub(super) fn paint<B: Backend>(&self, out: &mut B) -> Result<(), B::Error> {
        let size = out.size()?;
        self.paint_in(out, Rect::new(0, 0, size.width, size.height))
    }

    fn paint_in<B: Backend>(&self, out: &mut B, whole: Rect) -> Result<(), B::Error> {
        // The sign, one row under the cursor and the old footer.
        if whole.height < 3 || whole.width < 10 {
            return Ok(());
        }
        let compact = whole.height < 6;
        let mut bottom = self
            .bottom
            .filter(|b| b.screen == whole && b.composer.width >= 6)
            .unwrap_or_else(|| Bottom::under(whole));
        if compact {
            bottom.status = whole.height - 3;
        } else if bottom.composer.y < 3 || bottom.pad < 4 || bottom.pad >= whole.height {
            let fallback = Bottom::under(whole);
            bottom.status = fallback.status;
            bottom.composer.y = fallback.composer.y;
            bottom.pad = fallback.pad;
        }
        let column = bottom.composer.width.min(super::measure() as u16);
        let said = self.said(usize::from(column));
        if said.width() == 0 {
            return Ok(());
        }
        let line = Rect::new(bottom.composer.x, bottom.status, column, 1);
        let mut cursor = None;
        // Allocate and style only our strip, not the whole viewport.
        let (mut buf, status) = if self.visible() {
            let width = usize::from(column);
            let rows = self.draft.input.layout(super::typed(width));
            let (at, x) = self.draft.input.cursor(&rows);
            let end = if compact {
                whole.height - 1
            } else {
                bottom.pad
            };
            let room = if compact {
                1
            } else {
                usize::from(end - 3).min(super::COMPOSER_ROWS)
            };
            let start = (at + 1).saturating_sub(room);
            let shown = &rows[start..rows.len().min(start + room)];
            let (on, reach) = self.reach.get();
            let mut top = end - shown.len() as u16;
            if !compact {
                top = top.min(bottom.composer.y);
                if on == whole {
                    top = top.min(reach);
                }
            }
            self.reach.set((whole, top));
            let composer = Rect::new(line.x, top, column, end - top);
            let status = Rect {
                y: top - if compact { 1 } else { 3 },
                ..line
            };
            let mut buf = Buffer::empty(Rect {
                y: status.y,
                height: end - status.y + u16::from(!compact),
                ..super::banded(whole, composer)
            });
            if !compact {
                let gap = Rect { y: top - 1, ..line };
                let pad = Rect { y: end, ..line };
                super::edge(&mut buf, whole, gap, composer, pad);
            }
            let lines: Vec<Line> = (shown.iter().enumerate())
                .map(|(i, range)| {
                    let lead = if start + i == 0 { "› " } else { "  " };
                    let text = self.draft.input[range.start..range.end].to_owned();
                    Line::from(vec![Span::raw(lead).bold(), Span::raw(text)])
                })
                .collect();
            Paragraph::new(lines).render(composer, &mut buf);
            cursor = Some((
                (composer.x + x.min(width) as u16).min(whole.width - 1),
                top + (at - start) as u16,
            ));
            (buf, status)
        } else {
            (Buffer::empty(line), line)
        };
        Paragraph::new(said).render(status, &mut buf);
        look::Look::now().finish(&mut buf);
        // As in Terminal's diff, don't print a blank in the second
        // column of a wide glyph. Leave the sign's gutters untouched.
        let mut skip = 0;
        let band_top = status.y + if compact { 1 } else { 2 };
        let cells = buf.area.positions().filter_map(|at| {
            if at.x == buf.area.x {
                skip = 0;
            }
            if at.y < band_top && !(line.x..line.right()).contains(&at.x) {
                return None;
            }
            if skip > 0 {
                skip -= 1;
                return None;
            }
            let cell = &buf[at];
            skip = cell.symbol().width().saturating_sub(1);
            Some((at.x, at.y, cell))
        });
        out.draw(cells)?;
        if let Some(at) = cursor {
            out.set_cursor_position(at)?;
            out.show_cursor()?;
        }
        Backend::flush(out)
    }
}

/// The only automatic text action owned by a switch. Created from
/// the receipt, not from a path, and never replayed on retry.
pub(super) struct First {
    pub(super) who: Identity,
    pub(super) text: String,
}

struct Pending {
    first: Option<First>,
    ahead: Vec<Event>,
    opening: Opening,
    target: Option<Identity>,
    source: Option<Identity>,
    back: Vec<String>,
    conflict: bool,
    carry: bool,
}

pub(super) fn mute_key(event: &Event) -> bool {
    matches!(event, Event::Key(key) if key.code == KeyCode::F(9) && key.kind == KeyEventKind::Press)
}

pub(super) struct Arriving {
    pub(super) reader: Option<tokio::task::JoinHandle<()>>,
    pub(super) keys: Option<UnboundedReceiver<Event>>,
    pending: Box<Pending>,
}

fn mute_left() {
    if let Some(mut voice) = super::voice::Voice::left() {
        voice.mute(!voice.muted);
        voice.leave();
    }
}

pub(super) fn escape(event: &Event) -> bool {
    matches!(event, Event::Key(key) if key.code == KeyCode::Esc && key.kind == KeyEventKind::Press)
}

impl Arriving {
    /// Both sides of the first frame, including retries: keys belong
    /// only to the held editor, Esc and the microphone.
    pub(super) fn drain(
        mut self,
        app: &mut App,
        keys: &mut UnboundedReceiver<Event>,
    ) -> Option<Self> {
        while let Ok(event) = keys.try_recv() {
            if mute_key(&event) {
                mute_left();
            } else if escape(&event) {
                app.drafts.cancel(*self.pending, keys, mute_left);
                return None;
            } else {
                self.pending.opening.edit(event);
            }
        }
        if self
            .pending
            .target
            .as_ref()
            .is_some_and(|who| Some(who) != app.recipient.as_ref())
            || self
                .pending
                .first
                .as_ref()
                .is_some_and(|first| Some(&first.who) != app.recipient.as_ref())
            || self.pending.opening.name != app.bot
        {
            app.drafts.cancel(*self.pending, keys, mute_left);
            return None;
        }
        Some(self)
    }

    /// Paint the destination without committing the handoff. Borrow the
    /// actual composer for the duration of draw, even when it fails. In
    /// particular, Esc arriving during a draw must still be able to give
    /// the source its original selection, quotes and pictures back.
    pub(super) fn preview(
        &mut self,
        app: &mut App,
        terminal: &mut Terminal<impl super::Drawn>,
    ) -> std::io::Result<()> {
        use std::mem::swap;

        let pending = &mut self.pending;
        let mut saved = std::mem::take(&mut app.drafts.saved);
        let draft = &mut pending.opening.draft;
        let mut combined = None;
        let shown = match pending.source.as_ref().and_then(|who| saved.get_mut(who)) {
            Some(source) if pending.carry => {
                if !draft.input.is_empty() {
                    combined = Some(source.input.with_pending(&draft.input));
                }
                source
            }
            _ => draft,
        };
        let chatting = app.chatting;
        app.chatting |= !shown.empty() || combined.is_some();
        let input = combined.as_mut().unwrap_or(&mut shown.input);
        swap(input, &mut app.input);
        swap(&mut shown.pictures, &mut app.pictures);
        swap(&mut shown.quotes, &mut app.quotes);
        let result = app.draw_conversation(terminal, false);
        swap(input, &mut app.input);
        swap(&mut shown.pictures, &mut app.pictures);
        swap(&mut shown.quotes, &mut app.quotes);
        app.chatting = chatting;
        app.drafts.saved = saved;
        // Esc in the final drain returns over the preview, whose
        // composer can differ in both width and height from the source.
        if let Some(bottom) = app.bottom_at {
            pending.opening.bottom = Some(bottom);
            pending.opening.reach.set((bottom.screen, u16::MAX));
            pending.opening.show_draft = true;
        }
        result
    }

    /// Only a successful frame followed by the final drain commits.
    pub(super) fn land(self, app: &mut App, keys: &mut UnboundedReceiver<Event>) -> bool {
        let Some(ready) = self.drain(app, keys) else {
            return false;
        };
        let Pending {
            first,
            mut opening,
            conflict,
            carry,
            source,
            ..
        } = *ready.pending;
        // Carry is a transfer only at commit. Until now the original,
        // including its quotes and pictures, belongs to the source.
        if carry && let Some(draft) = source.as_ref().and_then(|who| app.drafts.take(who)) {
            opening = opening.resolve(draft);
        }
        opening.draft.land(app);
        app.first_to = first;
        if let Some(why) = opening.warning {
            app.notice = Some(why.into());
        } else if conflict {
            app.notice = Some("each agent kept its own draft".into());
        }
        true
    }
}

impl Drafts {
    pub(super) fn leaving(app: &mut App, other: &str) -> Self {
        let mut drafts = std::mem::take(&mut app.drafts);
        let target = Identity::new(app.client.identity(), app.next_id.take())
            .or_else(|| drafts.remembered(app.client.identity(), other));
        let mut back = super::reopen(&app.bot);
        if let Some(at) = back.iter().position(|arg| arg == "--lead") {
            back.drain(at..at + 2);
        }
        if !back.iter().any(|arg| arg == "--agent") {
            back.extend(["--agent".into(), app.bot.clone()]);
        }
        if let Some(before) = &app.options.before {
            back.extend(["--before".into(), before.clone()]);
        }
        if let Some(place) = app.marker.as_ref().and_then(|marker| marker.known()) {
            back.extend(["--window-place".into(), super::mux::Place::encode(&place)]);
        }
        let draft = target
            .as_ref()
            .and_then(|who| drafts.take(who))
            .unwrap_or_default();
        let lookup = app
            .lookup
            .take()
            .unwrap_or_else(|| drafts.named(app.recipient.as_ref(), other));
        let source = Draft::from_window(app);
        let carry = app.carry_draft && !source.empty();
        let conflict = carry && !draft.empty();
        if let Some(who) = &app.recipient {
            drafts.keep(who.clone(), source);
        }
        let mut opening = lookup.resolve(draft);
        opening.bottom = app.bottom_at;
        opening.name = other.to_owned();
        opening.draft.bound = other.to_owned();
        opening.limit = opening.limit.min(
            SAVED_BYTES.saturating_sub(drafts.bytes + opening.draft.bytes())
                + opening.draft.input.len(),
        );
        drafts.next = Some(Box::new(Pending {
            first: app.first_to.take(),
            ahead: std::mem::take(&mut app.typed_ahead),
            opening,
            target,
            back,
            conflict,
            carry: carry && !conflict,
            source: app.recipient.clone(),
        }));
        drafts
    }

    #[cfg(test)]
    pub(super) fn queued_text(mut self) -> String {
        let mut next = self.next.take().unwrap();
        for event in next.ahead {
            next.opening.edit(event);
        }
        next.opening.draft.input.to_string()
    }

    pub(super) fn store(&self) -> Option<&str> {
        let next = self.next.as_ref()?;
        next.source
            .as_ref()
            .or(next.target.as_ref())
            .map(|who| who.0.as_str())
    }

    pub(super) fn expected(&self) -> Option<Identity> {
        self.next.as_ref()?.target.clone()
    }

    /// Own just one key reader from the handoff through the window's
    /// life. The old runtime and its sockets end together on cancellation.
    pub(super) async fn open<T>(
        &mut self,
        load: impl Future<Output = Result<T, String>>,
    ) -> Result<Option<(T, Arriving)>, String> {
        let (send, keys) = unbounded_channel();
        for event in std::mem::take(&mut self.next.as_mut().expect("switch target").ahead) {
            let _ = send.send(event);
        }
        let reader = tokio::spawn(read_keys(send));
        let mut screen = frames::Backend::screen();
        let paint = |opening: &Opening| {
            frames::frame(|| opening.paint(&mut screen)).map_err(|e| e.to_string())
        };
        let mut result = self.during(load, keys, paint, mute_left).await?;
        if let Some((_, arriving)) = &mut result {
            arriving.reader = Some(reader);
        } else {
            self.go_back();
        }
        Ok(result)
    }

    pub(super) fn returning(&self) -> bool {
        self.next.is_some()
    }

    pub(super) fn go_back(&self) {
        if let Some(mut voice) = super::voice::Voice::left() {
            voice.drop_held("going to another agent was stopped");
            voice.leave();
        }
        let back = &self.next.as_ref().expect("back to source").back;
        *super::ARGS.lock().unwrap_or_else(|e| e.into_inner()) = back.clone();
    }

    fn cancel(
        &mut self,
        pending: Pending,
        keys: &mut UnboundedReceiver<Event>,
        mut mute: impl FnMut(),
    ) {
        let Pending {
            opening,
            target,
            source,
            first,
            back,
            ..
        } = pending;
        let name = back
            .windows(2)
            .find(|args| args[0] == "--agent")
            .expect("back to source")[1]
            .clone();
        let mut returned = opening.back_to(name);
        self.abandon(source.as_ref(), target, opening, first);
        returned.draft = source
            .as_ref()
            .and_then(|who| self.take(who))
            .unwrap_or_default();
        returned.limit = returned.limit.min(
            SAVED_BYTES.saturating_sub(self.bytes + returned.draft.bytes())
                + returned.draft.input.len(),
        );
        keys.close();
        while let Ok(event) = keys.try_recv() {
            if mute_key(&event) {
                mute();
            } else {
                returned.edit(event);
            }
        }
        self.next = Some(Box::new(Pending {
            first: None,
            ahead: Vec::new(),
            opening: returned,
            target: source.clone(),
            source,
            back,
            conflict: false,
            carry: false,
        }));
    }

    /// Race the whole attach, not merely the first history reply. Esc
    /// drops this load; keys already read after it are for the return
    /// trip's editor, not a send to either agent.
    pub(super) async fn during<T>(
        &mut self,
        load: impl Future<Output = Result<T, String>>,
        mut keys: UnboundedReceiver<Event>,
        mut paint: impl FnMut(&Opening) -> Result<(), String>,
        mut mute: impl FnMut(),
    ) -> Result<Option<(T, Arriving)>, String> {
        let mut pending = self.next.take().expect("switch target");
        let opening = &mut pending.opening;
        tokio::pin!(load);
        if opening.visible() {
            paint(opening)?;
        }
        loop {
            let sign = opening.changes_at();
            let event = tokio::select! {
                biased;
                event = keys.recv() => event.ok_or("the terminal closed")?,
                () = tokio::time::sleep_until(sign.unwrap_or_else(Instant::now).into()), if sign.is_some() => {
                    paint(opening)?;
                    continue;
                }
                result = &mut load, if opening.failed.is_none() => match result {
                    Ok(loaded) => return Ok(Some((loaded, Arriving {reader:None,keys: Some(keys), pending}))),
                    Err(why) => {
                        opening.failed = Some(why);
                        paint(opening)?;
                        continue;
                    }
                },
            };
            if let Event::Key(key) = &event
                && key.kind == KeyEventKind::Press
            {
                match key.code {
                    KeyCode::F(9) => {
                        mute();
                        continue;
                    }
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        if let Some(error) = opening.failed.take() {
                            return Err(error);
                        }
                    }
                    KeyCode::Esc => {
                        self.cancel(*pending, &mut keys, mute);
                        return Ok(None);
                    }
                    _ => {}
                }
            }
            if opening.edit(event) || opening.warning.is_some() {
                paint(opening)?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event;
    use ratatui::backend::TestBackend;

    fn key(code: KeyCode) -> Event {
        Event::Key(event::KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn row(term: &Terminal<TestBackend>, y: u16) -> String {
        let buffer = term.backend().buffer();
        (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect()
    }

    fn shown(term: &Terminal<TestBackend>) -> String {
        term.backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn a_switch_keeps_the_old_rows_and_types_only_in_the_composer() {
        let mut term = Terminal::new(TestBackend::new(90, 26)).unwrap();
        term.draw(|frame| frame.render_widget("every project · alpha", frame.area()))
            .unwrap();
        let before = term.backend().buffer().clone();
        let mut draft = Draft::default();
        draft.input.set("beta:");
        let mut opening = Opening::new("beta.lead".into(), draft);
        assert!(!opening.visible());
        // Untouched and under half a second: nothing is written.
        opening.paint(term.backend_mut()).unwrap();
        assert_eq!(term.backend().buffer(), &before);
        // Past half a second, the Rulebook's sign on the line above the
        // composer, and nothing else.
        opening.since -= reading::SHOW_AFTER;
        opening.paint(term.backend_mut()).unwrap();
        let line = Bottom::under(Rect::new(0, 0, 90, 26)).status;
        assert_eq!(row(&term, line).trim(), "reading…");
        assert!(shown(&term).starts_with("every project · alpha"));
        for event in [
            key(KeyCode::Char('a')),
            Event::Paste("bc".into()),
            key(KeyCode::Left),
            key(KeyCode::Char('X')),
        ] {
            opening.edit(event);
            opening.paint(term.backend_mut()).unwrap();
        }
        // From the first key the line names where the words will go; the
        // words are in the composer and nowhere else; the old rows stay.
        let shown_now = shown(&term);
        assert!(shown_now.starts_with("every project · alpha"));
        assert_eq!(row(&term, line).trim(), "reading beta.lead…");
        assert_eq!(shown_now.matches("beta:abXc").count(), 1);
        assert!(shown_now.contains("› beta:abXc"));
        opening.since -= reading::CLOCK_AFTER;
        opening.paint(term.backend_mut()).unwrap();
        assert_eq!(row(&term, line).trim(), "reading beta.lead… 2s");
        // Enter sends nothing and says so; the words stay.
        opening.edit(key(KeyCode::Enter));
        opening.paint(term.backend_mut()).unwrap();
        assert_eq!(
            row(&term, line).trim(),
            "not sent yet: beta.lead is still being read"
        );
        assert!(shown(&term).contains("› beta:abXc"));
        opening.edit(key(KeyCode::Char('!')));
        opening.paint(term.backend_mut()).unwrap();
        assert!(row(&term, line).trim().starts_with("reading beta.lead…"));
        opening.failed = Some("history unavailable".into());
        opening.paint(term.backend_mut()).unwrap();
        assert_eq!(
            row(&term, line).trim(),
            "✗ could not read beta.lead: history unavailable"
        );
        assert_eq!(&*opening.draft.input, "beta:abX!c");
    }

    #[test]
    fn a_draft_taller_than_the_old_composer_grows_up_over_the_old_rows() {
        let mut term = Terminal::new(TestBackend::new(40, 20)).unwrap();
        term.draw(|frame| frame.render_widget("top row", frame.area()))
            .unwrap();
        let mut opening = Opening::new("beta.lead".into(), Draft::default());
        opening.edit(Event::Paste(
            "one two three four five six seven eight nine ten".into(),
        ));
        opening.paint(term.backend_mut()).unwrap();
        let rows: Vec<String> = (0..20).map(|y| row(&term, y)).collect();
        let first = rows.iter().position(|r| r.starts_with("  › one")).unwrap();
        assert!(rows[first + 1].trim().starts_with("ten") || rows[first + 1].contains("ten"));
        assert_eq!(rows[first - 3].trim(), "reading beta.lead…");
        assert!(rows[0].starts_with("top row"));
    }

    #[test]
    fn a_terminal_that_shrinks_during_the_switch_lays_the_composer_anew() {
        let mut opening = Opening::new("beta.lead".into(), Draft::default());
        opening.bottom = Some(Bottom::under(Rect::new(0, 0, 60, 30)));
        opening.edit(Event::Paste("one two three four five six".into()));
        let mut big = Terminal::new(TestBackend::new(60, 30)).unwrap();
        opening.paint(big.backend_mut()).unwrap();
        let mut term = Terminal::new(TestBackend::new(40, 20)).unwrap();
        opening.paint(term.backend_mut()).unwrap();
        let rows: Vec<String> = (0..20).map(|y| row(&term, y)).collect();
        let at = rows.iter().position(|r| r.contains("› one")).unwrap();
        assert_eq!(at, 17, "{rows:#?}");
        assert_eq!(rows[at - 3].trim(), "reading beta.lead…");
    }

    #[test]
    fn a_short_screen_keeps_the_name_and_cursor_row_without_touching_the_footer() {
        let mut opening = Opening::new("beta.lead".into(), Draft::default());
        opening.edit(Event::Paste("one\ntwo\nthree".into()));
        for height in [6, 5, 4, 3, 2, 1, 8] {
            let mut term = Terminal::new(TestBackend::new(40, height)).unwrap();
            term.draw(|frame| frame.render_widget("footer", Rect::new(0, height - 1, 40, 1)))
                .unwrap();
            opening.paint(term.backend_mut()).unwrap();
            assert_eq!(row(&term, height - 1).trim(), "footer");
            if height >= 3 {
                assert!(shown(&term).contains("beta.lead"));
                let at = term.backend_mut().get_cursor_position().unwrap();
                assert!(row(&term, at.y).contains("three"));
            }
        }
    }

    #[test]
    fn a_short_switch_keeps_the_pane_and_the_delayed_signs_row() {
        let whole = Rect::new(0, 0, 80, 5);
        let mut opening = Opening::new("beta.lead".into(), Draft::default());
        opening.bottom = Some(Bottom {
            screen: whole,
            status: 0,
            composer: Rect::new(11, 2, 22, 1),
            pad: 3,
        });
        opening.since -= reading::SHOW_AFTER;
        let mut term = Terminal::new(TestBackend::new(80, 5)).unwrap();
        term.draw(|f| {
            f.render_widget("old view", Rect::new(11, 0, 22, 1));
            f.render_widget("pane", Rect::new(38, 3, 12, 1));
        })
        .unwrap();
        opening.paint(term.backend_mut()).unwrap();
        assert_eq!(row(&term, 2).trim(), "reading…");
        // Trailing spaces stay on their word's row even beyond the
        // edge; cursor width must be clamped before converting to u16.
        opening.edit(Event::Paste(format!("x{}", " ".repeat(65531))));
        opening.paint(term.backend_mut()).unwrap();
        let at = term.backend_mut().get_cursor_position().unwrap();
        assert_eq!((at.x, at.y), (33, 3));
        assert!(row(&term, 3).contains("pane"));
        assert_eq!(row(&term, 0).trim(), "old view");
        assert_eq!(shown(&term).matches("reading").count(), 1);
        assert!(row(&term, 2).trim().starts_with("reading beta.lead…"));
    }

    #[test]
    fn narrow_enter_warnings_and_failure_keep_the_recipient() {
        let mut opening = Opening::new("beta.lead".into(), Draft::default());
        let mut term = Terminal::new(TestBackend::new(24, 12)).unwrap();
        opening.edit(Event::Paste("yes".into()));
        opening.edit(key(KeyCode::Enter));
        opening.paint(term.backend_mut()).unwrap();
        let held = shown(&term);
        assert!(held.contains("beta.lead") && held.contains("not sent") && held.contains("› yes"));
        opening.limit = 3;
        assert!(!opening.edit(key(KeyCode::Char('x'))));
        opening.paint(term.backend_mut()).unwrap();
        assert!(shown(&term).contains("beta.lead") && shown(&term).contains("full"));
        opening.failed = Some("unavailable".into());
        opening.paint(term.backend_mut()).unwrap();
        assert!(shown(&term).contains("beta.lead") && shown(&term).contains("failed"));
        opening.name = "reallylongproject.worker42".into();
        opening.paint(term.backend_mut()).unwrap();
        let short = shown(&term);
        assert!(short.contains("rea") && short.contains('…') && short.contains("42"));
    }

    #[test]
    fn the_held_editor_shows_its_cursor_and_skips_wide_continuation_cells() {
        let mut opening = Opening::new("beta.lead".into(), Draft::default());
        opening.edit(Event::Paste("東z".into()));
        let mut bytes = Vec::new();
        let mut backend = ratatui::backend::CrosstermBackend::new(&mut bytes);
        opening
            .paint_in(&mut backend, Rect::new(0, 0, 44, 12))
            .unwrap();
        let sent = String::from_utf8(bytes).unwrap();
        assert!(sent.contains("\x1b[?25h"), "{sent:?}");
        let after = sent.split_once('東').unwrap().1.split_once('z').unwrap().0;
        assert!(!after.contains(' '), "{sent:?}");
    }

    #[test]
    fn resolving_a_lookup_inserts_only_the_visible_segment_not_its_keys() {
        let mut opening = Opening::new("beta".into(), Draft::default());
        opening.edit(key(KeyCode::Backspace));
        let mut before = Draft::default();
        before.input.set("current");
        let opening = opening.resolve(before);
        assert_eq!(&*opening.draft.input, "current");

        let mut lookup = Opening::new("beta".into(), Draft::default());
        for _ in 0..16 {
            lookup.edit(Event::Paste("x".repeat(4096)));
            lookup.edit(Event::Key(super::super::event::KeyEvent::new(
                KeyCode::Char('u'),
                KeyModifiers::CONTROL,
            )));
        }
        lookup.edit(Event::Paste("abc".into()));
        lookup.edit(key(KeyCode::Left));
        lookup.edit(key(KeyCode::Enter));
        let mut before = Draft::default();
        before.input.set("prior");
        before.input.select(0, 5);
        let mut merged = lookup.resolve(before);
        merged.edit(key(KeyCode::Char('X')));
        assert_eq!(&*merged.draft.input, "priorabXc");
    }

    #[test]
    fn a_draft_budget_is_not_a_count_of_previous_destinations() {
        let who = Identity("store".into(), 1);
        let mut drafts = Drafts::default();
        for n in 0..64 {
            let mut lookup = drafts.named(Some(&who), &format!("beta{n}"));
            assert!(lookup.edit(Event::Paste("yes".into())));
            drafts.unresolved(Some(&who), lookup);
        }
        assert_eq!(drafts.unresolved.len(), 64);
        drafts.bytes = SAVED_BYTES;
        let mut full = drafts.named(Some(&who), "another");
        assert!(!full.edit(Event::Paste("rejected".into())));
        assert!(full.warning.is_some());
        assert!(full.draft.empty());
        assert_eq!(&*drafts.named(Some(&who), "beta0").draft.input, "yes");
    }

    #[test]
    fn reconnect_checks_both_the_store_and_the_agent() {
        let who = Identity("store".into(), 1);
        assert!(who.check(Some("store"), Some(1)).is_ok());
        assert!(who.check(Some("other"), Some(1)).is_err());
        assert!(who.check(Some("store"), Some(2)).is_err());
        assert!(who.check(None, Some(1)).is_err());
        assert!(who.check(Some("store"), None).is_err());
    }

    #[test]
    fn a_failed_lookup_retries_only_from_the_same_window_and_only_once() {
        let who = Identity("store".into(), 1);
        let mut drafts = Drafts::default();
        let mut lookup = drafts.named(Some(&who), "other");
        lookup.edit(Event::Paste("please keep".into()));
        lookup.edit(key(KeyCode::Enter));
        drafts.unresolved(Some(&who), lookup);
        let elsewhere = Identity("store".into(), 2);
        assert!(!drafts.named(Some(&elsewhere), "other").has_input());
        let back = drafts.named(Some(&who), "other");
        assert_eq!(&*back.draft.input, "please keep");
        assert!(!drafts.named(Some(&who), "other").has_input());
        assert_eq!(drafts.bytes, 0);
    }

    #[test]
    fn store_and_agent_instance_not_recycled_names_own_the_draft() {
        let mut saved = Drafts::default();
        let mut draft = Draft::default();
        draft.input.set("not for a replacement");
        let who = Identity::new(Some("first"), Some(4)).unwrap();
        saved.keep(who.clone(), draft);
        assert!(
            saved
                .take(&Identity::new(Some("other"), Some(4)).unwrap())
                .is_none()
        );
        assert!(
            saved
                .take(&Identity::new(Some("first"), Some(5)).unwrap())
                .is_none()
        );
        assert_eq!(&*saved.take(&who).unwrap().input, "not for a replacement");
        assert!(saved.take(&who).is_none());
        assert!(Identity::new(None, Some(4)).is_none());
        assert!(Identity::new(Some("first"), None).is_none());
    }
}
