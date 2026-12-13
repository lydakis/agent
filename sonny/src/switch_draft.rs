//! Unsent input between two windows in the same terminal.

mod handoff;

use super::{
    App, Event, KeyCode, KeyEventKind, KeyModifiers, Quote, attach, frames, prompt, read_keys, wipe,
};
use ratatui::{
    Terminal,
    layout::Rect,
    style::Stylize,
    text::{Line, Span},
    widgets::Paragraph,
};
use std::collections::HashMap;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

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
    edited: bool,
    warning: Option<&'static str>,
    limit: usize,
    pub(super) failed: Option<String>,
}

impl Opening {
    pub(super) fn new(name: String, draft: Draft) -> Self {
        Self {
            name,
            draft,
            edited: false,
            failed: None,
            warning: None,
            limit: agent_client::PROMPT_BYTES,
        }
    }

    pub(super) fn insert_into(self, input: &mut prompt::Prompt) {
        input.insert_pending(&self.draft.input);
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
        self.edited || self.failed.is_some() || self.warning.is_some()
    }

    pub(super) fn edit(&mut self, event: Event) -> bool {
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
        self.edited = true;
        self.warning = None;
        true
    }

    pub(super) fn draw(&self, frame: &mut ratatui::Frame) {
        let area = frame.area();
        if area.height < 4 || area.width < 10 {
            return;
        }
        let width = usize::from(area.width - 4).min(super::measure());
        let rows = self.draft.input.layout(super::typed(width));
        let (cursor, column) = self.draft.input.cursor(&rows);
        let room = (area.height as usize - 3).min(super::COMPOSER_ROWS);
        let start = (cursor + 1).saturating_sub(room);
        let shown = &rows[start..rows.len().min(start + room)];
        let at = area.height - shown.len() as u16 - 2;
        let row = |y| Rect::new(2, y, area.width - 3, 1);
        let state = self.warning.or(self.failed.as_deref()).unwrap_or("opening");
        let heading = Line::from(vec![
            Span::raw(self.name.clone()).bold(),
            Span::raw(format!(" · unsent · {state}")).dim(),
        ]);
        frame.render_widget(Paragraph::new(heading), row(at - 1));
        for (i, range) in shown.iter().enumerate() {
            let lead = if i == 0 { "› " } else { "  " };
            frame.render_widget(
                Paragraph::new(format!(
                    "{lead}{}",
                    &self.draft.input[range.start..range.end]
                )),
                row(at + i as u16),
            );
        }
        frame.set_cursor_position((2 + column as u16, at + (cursor - start) as u16));
        frame.render_widget(
            Paragraph::new("esc back · draft kept").dim(),
            row(area.height - 1),
        );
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
        let mut screen = None;
        let paint = |opening: &Opening| {
            let first = screen.is_none();
            if first {
                screen = Some(Terminal::new(frames::Backend::screen()).map_err(|e| e.to_string())?);
            }
            let terminal = screen.as_mut().expect("opening terminal");
            frames::frame(|| {
                if first {
                    wipe(terminal)?;
                }
                terminal.draw(|frame| opening.draw(frame))?;
                Ok(())
            })
            .map_err(|e| e.to_string())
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
        self.abandon(source.as_ref(), target, opening, first);
        let name = back
            .windows(2)
            .find(|args| args[0] == "--agent")
            .expect("back to source")[1]
            .clone();
        let draft = source
            .as_ref()
            .and_then(|who| self.take(who))
            .unwrap_or_default();
        let mut returned = Opening::new(name, draft);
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
            let event = tokio::select! {
                biased;
                event = keys.recv() => event.ok_or("the terminal closed")?,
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

    fn shown(term: &Terminal<TestBackend>) -> String {
        term.backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn an_untouched_switch_keeps_the_old_frame_then_drafts_only_for_the_destination() {
        let mut term = Terminal::new(TestBackend::new(90, 26)).unwrap();
        term.draw(|frame| frame.render_widget("every project · alpha", frame.area()))
            .unwrap();
        let before = term.backend().buffer().clone();
        let mut draft = Draft::default();
        draft.input.set("beta:");
        let mut opening = Opening::new("beta.lead".into(), draft);
        assert!(!opening.visible());
        assert_eq!(term.backend().buffer(), &before);
        for event in [
            key(KeyCode::Char('a')),
            Event::Paste("bc".into()),
            key(KeyCode::Left),
            key(KeyCode::Char('X')),
        ] {
            opening.edit(event);
            term.draw(|frame| opening.draw(frame)).unwrap();
        }
        let shown_now = shown(&term);
        assert!(shown_now.contains("beta.lead") && shown_now.contains("› beta:abXc"));
        assert!(!shown_now.contains("alpha"));
        let typed = term.backend().buffer().clone();
        opening.edit(key(KeyCode::Enter));
        term.draw(|frame| opening.draw(frame)).unwrap();
        assert_eq!(term.backend().buffer(), &typed);
        opening.failed = Some("history unavailable".into());
        term.draw(|frame| opening.draw(frame)).unwrap();
        assert!(shown(&term).contains("history unavailable"));
        assert_eq!(&*opening.draft.input, "beta:abXc");
        assert_eq!(
            opening.draft.input.cursor(&opening.draft.input.layout(80)),
            (0, 10)
        );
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
