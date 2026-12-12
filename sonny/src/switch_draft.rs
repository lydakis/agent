//! Unsent input between two windows in the same terminal.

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
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Identity(String, i64);

impl Identity {
    pub(super) fn id(&self) -> i64 {
        self.1
    }
    pub(super) fn new(store: Option<&str>, id: Option<i64>) -> Option<Self> {
        Some(Self(store?.to_owned(), id?))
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
            + self.input.len()
            + self
                .pictures
                .iter()
                .flatten()
                .map(|p| p.data.len())
                .sum::<usize>()
            + self.quotes.iter().map(|q| q.said.len()).sum::<usize>()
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
            self.bytes += draft.bytes();
            assert!(self.saved.insert(who, draft).is_none());
        }
    }

    fn remembered(&self, store: Option<&str>, name: &str) -> Option<Identity> {
        let store = store?;
        self.saved
            .iter()
            .find(|(who, draft)| who.0 == store && draft.bound == name)
            .map(|(who, _)| who.clone())
    }

    fn room(&self) -> bool {
        self.saved.len() + self.unresolved.len() < 32 && self.bytes < 2 * attach::MOST_BYTES
    }

    pub(super) fn may_leave(&self, app: &App, to: &str) -> bool {
        let keeping = !app.input.is_empty() || !app.quotes.is_empty();
        let stored = self.remembered(app.client.identity(), to).is_some();
        if !self.room() {
            return !keeping && stored;
        }
        !keeping
            || app.input.len() <= agent_client::PROMPT_BYTES
                && app.quotes.iter().map(|q| q.said.len()).sum::<usize>()
                    <= agent_client::PROMPT_BYTES
    }

    pub(super) fn named(&mut self, from: Option<&Identity>, name: &str) -> Opening {
        let draft = from
            .and_then(|who| self.unresolved.remove(&(who.clone(), name.to_owned())))
            .unwrap_or_default();
        if !draft.empty() {
            self.bytes -= draft.bytes();
        }
        let mut lookup = Opening::new(name.to_owned(), draft);
        lookup.full = !self.room();
        lookup
    }

    pub(super) fn unresolved(&mut self, from: Option<&Identity>, opening: Opening) {
        if let Some(from) = from
            && !opening.draft.empty()
        {
            let mut draft = opening.draft;
            draft.input.forget_layout();
            self.bytes += draft.bytes();
            self.unresolved.insert((from.clone(), opening.name), draft);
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
    full: bool,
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
            full: false,
        }
    }

    pub(super) fn recovered(&self) -> Option<Event> {
        (!self.draft.input.is_empty()).then(|| Event::Paste(self.draft.input.to_string()))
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
        if added > 0
            && (self.full || input.len().saturating_add(added) > agent_client::PROMPT_BYTES)
        {
            self.warning = Some(if self.full {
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

struct Pending {
    ahead: Vec<Event>,
    opening: Opening,
    target: Option<Identity>,
    source: Option<Identity>,
    back: Vec<String>,
    conflict: bool,
}

pub(super) struct Arriving {
    pub(super) keys: Option<UnboundedReceiver<Event>>,
    opening: Opening,
    conflict: bool,
}

impl Arriving {
    pub(super) fn new(opening: Opening, keys: UnboundedReceiver<Event>, conflict: bool) -> Self {
        Self {
            keys: Some(keys),
            opening,
            conflict,
        }
    }

    pub(super) fn land(mut self, app: &mut App, keys: &mut UnboundedReceiver<Event>) {
        // The attach read has returned, but nothing seen by the person
        // yet: even these last keys still belong to the editor.
        while let Ok(event) = keys.try_recv() {
            self.opening.edit(event);
        }
        self.opening.draft.land(app);
        if self.conflict {
            app.notice = Some("each agent kept its own draft".into());
        }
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
        let mut draft = target
            .as_ref()
            .and_then(|who| drafts.take(who))
            .unwrap_or_default();
        let source = Draft::from_window(app);
        let conflict = app.carry_draft && !source.empty() && !draft.empty();
        if app.carry_draft && !conflict {
            if !source.empty() {
                draft = source;
            }
        } else if let Some(who) = &app.recipient {
            drafts.keep(who.clone(), source);
        }
        draft.bound = other.to_owned();
        drafts.next = Some(Box::new(Pending {
            ahead: std::mem::take(&mut app.typed_ahead),
            opening: Opening::new(other.to_owned(), draft),
            target,
            back,
            conflict,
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
    /// life. On cancellation the opening future and its socket are dropped
    /// with this runtime. No task can deliver a late result into a retry.
    pub(super) async fn open<T>(
        &mut self,
        load: impl Future<Output = Result<T, String>>,
    ) -> Result<Option<(T, Option<Arriving>)>, String> {
        let Pending {
            ahead,
            mut opening,
            target,
            source,
            back,
            conflict,
        } = *self.next.take().expect("switch target");
        let (send, mut keys) = unbounded_channel();
        for event in ahead {
            let _ = send.send(event);
        }
        tokio::spawn(read_keys(send));
        tokio::pin!(load);
        let mut screen = None;
        loop {
            tokio::select! {
                biased;
                event = keys.recv() => {
                    let Some(event) = event else { return Err("the terminal closed".into()) };
                    if let Event::Key(key) = &event && key.code == KeyCode::Char('c')
                        && key.modifiers.contains(KeyModifiers::CONTROL) && key.kind == KeyEventKind::Press
                        && opening.failed.is_some() {
                        return Err(opening.failed.take().expect("failed opening"));
                    }
                    if let Event::Key(key) = &event && key.code == KeyCode::Esc && key.kind == KeyEventKind::Press {
                        if let Some(who) = target {
                            opening.draft.bound = opening.name;
                            self.keep(who, opening.draft);
                        } else {
                            self.unresolved(source.as_ref(), opening);
                        }
                        if let Some(mut voice) = super::voice::Voice::left() {
                            voice.drop_held("going to another agent was stopped");
                            voice.leave();
                        }
                        let name = back.windows(2).find(|args| args[0] == "--agent").expect("back to source")[1].clone();
                        let draft = source.as_ref().and_then(|who| self.take(who)).unwrap_or_default();
                        self.next = Some(Box::new(Pending {
                            ahead: Vec::new(), opening: Opening::new(name, draft), target: source.clone(),
                            source, back: back.clone(), conflict: false,
                        }));
                        *super::ARGS.lock().unwrap_or_else(|e| e.into_inner()) = back;
                        return Ok(None);
                    }
                    if let Event::Key(key) = &event
                        && key.code == KeyCode::F(9) && key.kind == KeyEventKind::Press
                        && let Some(mut voice) = super::voice::Voice::left()
                    {
                        voice.mute(!voice.muted);
                        voice.leave();
                        continue;
                    }
                    if !opening.edit(event) && opening.warning.is_none() { continue; }
                }
                result = &mut load, if opening.failed.is_none() => match result {
                    Ok(loaded) => return Ok(Some((loaded, Some(Arriving::new(opening, keys, conflict))))),
                    Err(why) => opening.failed = Some(why),
                },
            }
            let first = screen.is_none();
            if first {
                screen = Some(Terminal::new(frames::Backend::screen()).map_err(|e| e.to_string())?);
            }
            let terminal = screen.as_mut().unwrap();
            frames::frame(|| {
                if first {
                    wipe(terminal)?;
                }
                terminal.draw(|frame| opening.draw(frame))?;
                Ok(())
            })
            .map_err(|e| e.to_string())?;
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
    fn a_failed_lookup_retries_only_from_the_same_window_and_only_once() {
        let who = Identity("store".into(), 1);
        let mut drafts = Drafts::default();
        let mut lookup = drafts.named(Some(&who), "other");
        lookup.edit(Event::Paste("please keep".into()));
        lookup.edit(key(KeyCode::Enter));
        drafts.unresolved(Some(&who), lookup);
        let elsewhere = Identity("store".into(), 2);
        assert!(
            drafts
                .named(Some(&elsewhere), "other")
                .recovered()
                .is_none()
        );
        let back = drafts.named(Some(&who), "other");
        assert_eq!(back.recovered(), Some(Event::Paste("please keep".into())));
        assert!(drafts.named(Some(&who), "other").recovered().is_none());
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
