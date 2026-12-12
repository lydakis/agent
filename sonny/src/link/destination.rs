//! A direct Rex terminal identifies neither the client watching it nor a
//! link to it. Choose once on this host, never by IP or by elimination.
//! A choice follows a connection coming back, not another link of that name.
use crate::{hint, list};
use ratatui::{
    crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers},
    style::Stylize,
    text::{Line, Span},
};
use serde_json::{Value, json};
use std::{cell::Cell, path::Path, sync::Arc};
use tokio::sync::{Notify, oneshot};

/// This call stays on the host: only the serving session can turn it into
/// an ordinary voice call. A server without that check cannot start it.
pub(super) const BOUND: &str = "voice-pinned";

fn id(text: &str) -> bool {
    text.len() == 32
        && text.bytes().all(|b| b.is_ascii_hexdigit())
        && text.bytes().any(|b| b != b'0')
}

/// Attach a host-only handle to this pairing. Never accept one from a
/// peer. Forgetting its record or replacing its installation changes it.
pub(super) fn pair(offer: &mut Value, previous: Option<&str>) -> Option<String> {
    let map = offer.as_object_mut()?;
    map.remove("voice_pair");
    if map.get("voice") != Some(&Value::Bool(true)) {
        return None;
    }
    let machine = map.get("id")?.as_str().filter(|s| id(s))?;
    // No second copy of MCP server descriptions or tool schemas.
    #[derive(serde::Deserialize)]
    struct Previous<'a> {
        id: &'a str,
        voice_pair: &'a str,
    }
    let pin = previous
        .and_then(|s| serde_json::from_str::<Previous<'_>>(s).ok())
        .filter(|old| old.id == machine)
        .map(|old| old.voice_pair)
        .filter(|s| id(s))
        .map(str::to_owned)
        .unwrap_or_else(super::nonce);
    if !id(&pin) {
        return None;
    }
    map.insert("voice_pair".into(), json!(pin));
    Some(pin)
}

pub(super) fn verify(call: &mut Value, live: Option<&str>) -> std::io::Result<()> {
    if call["tool"] != BOUND {
        return Ok(());
    }
    if !live.is_some_and(|pin| call["payload"]["pin"] == pin) {
        return Err(std::io::Error::other(
            "Rex audio link changed; check /config → Rex audio",
        ));
    }
    call["tool"] = super::voice::NAME.into();
    if let Some(payload) = call["payload"].as_object_mut() {
        payload.remove("pin");
    }
    Ok(())
}

pub fn applies() -> bool {
    direct(super::ssh_client().is_some(), &|k| std::env::var_os(k))
}

fn direct(ssh: bool, var: &impl Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    !ssh && crate::rex::direct(var)
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Route {
    Local,
    Link { name: String, pin: String },
}

impl Route {
    pub fn name(&self) -> &str {
        match self {
            Self::Local => "this machine",
            Self::Link { name, .. } => name,
        }
    }

    pub fn audio(&self) -> Result<Value, String> {
        match self {
            Self::Local => Ok(json!("local")),
            Self::Link { name, pin } => {
                let sonny = std::env::current_exe().map_err(|e| e.to_string())?;
                Ok(json!({"command":[sonny.to_string_lossy(),"link",BOUND,name,pin]}))
            }
        }
    }
}

#[derive(Clone)]
struct Options {
    saved: Option<Route>,
    links: Vec<Route>,
}

impl Options {
    fn read(state: &Path, dir: &Path) -> Result<Self, String> {
        let saved = match std::fs::read(state.join("destination")) {
            Ok(bytes) => {
                let route = serde_json::from_slice::<Route>(&bytes)
                    .map_err(|_| "Rex audio selection is unreadable")?;
                if let Route::Link { name, pin } = &route
                    && (!agent_client::config::named(name) || !id(pin))
                {
                    return Err("Rex audio selection is invalid".into());
                }
                Some(route)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.to_string()),
        };
        let peers = super::machines_in(dir);
        let links = peers
            .iter()
            .filter_map(|m| {
                let who = m.id.as_deref().filter(|s| id(s))?;
                let pin = m.voice_pair.as_deref().filter(|s| id(s))?;
                (m.voice
                    && super::up_in(dir, &m.name)
                    && !peers.iter().any(|p| {
                        p.name != m.name
                            && (p.id.as_deref() == Some(who)
                                || p.voice_pair.as_deref() == Some(pin))
                    }))
                .then(|| Route::Link {
                    name: m.name.clone(),
                    pin: pin.to_owned(),
                })
            })
            .collect();
        Ok(Self { saved, links })
    }

    fn resolve(&self) -> Result<Option<Route>, String> {
        if let Some(link @ Route::Link { name, .. }) = &self.saved
            && !self.links.contains(link)
        {
            return Err(format!(
                "✗ Rex audio: {name} unavailable or changed · /config → Rex audio"
            ));
        }
        Ok(self.saved.clone())
    }

    fn save(&self, state: &Path, dir: &Path, pick: Option<&Route>) -> Result<(), String> {
        super::private(state).map_err(|e| e.to_string())?;
        let _guard = crate::lookout::hold(&state.join("lock"))?
            .ok_or("Rex audio is being changed in another window")?;
        let mut latest = Self::read(state, dir)?;
        if latest.saved != self.saved {
            return Err("Rex audio changed in another window · try again".into());
        }
        latest.saved = pick.cloned();
        latest.resolve()?;
        let path = state.join("destination");
        if let Some(pick) = pick {
            super::replace(
                &path,
                &serde_json::to_string(pick).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())
        } else if self.saved.is_some() {
            std::fs::remove_file(&path).map_err(|e| e.to_string())
        } else {
            Ok(())
        }
    }
}

struct Picker {
    opts: Options,
    choices: Vec<Option<Route>>,
    list: list::Picker,
    items: Vec<(String, String)>,
    shown: Cell<Option<usize>>,
}

impl Picker {
    fn new(opts: Options, start: bool, host: &str) -> Self {
        let mut choices: Vec<_> = opts.links.iter().cloned().map(Some).collect();
        choices.push(Some(Route::Local));
        if !start {
            choices.push(None);
        }
        let items: Vec<_> = choices
            .iter()
            .map(|route| match route {
                Some(Route::Link { name, .. }) => (name.clone(), "linked mic + speaker".into()),
                Some(Route::Local) => (
                    format!("This machine ({host})"),
                    "local mic + speaker".into(),
                ),
                None => ("Ask next time".into(), "clear the saved choice".into()),
            })
            .collect();
        let at = choices.iter().position(|r| *r == opts.saved).unwrap_or(0);
        Self {
            list: list::Picker::new(items.clone(), at),
            opts,
            items,
            choices,
            shown: Cell::new(None),
        }
    }

    fn event(&mut self, event: &Event) -> list::Act {
        let act = self.list.event(event);
        if let list::Act::Take(at) = act
            && (self.shown.get() != Some(at)
                || !matches!(event, Event::Key(k) if k.kind == KeyEventKind::Press))
        {
            return list::Act::Stay;
        }
        act
    }

    fn rows(&self, width: usize, room: usize) -> Vec<Line<'static>> {
        let items: Vec<_> = self
            .list
            .shown()
            .iter()
            .map(|(at, found)| {
                let (name, about) = &self.items[*at];
                list::Item::new(name, about)
                    .current(self.choices[*at] == self.opts.saved)
                    .found(found)
            })
            .collect();
        let scope = "All direct Rex windows on this host · trusted input only";
        let warning = "Anyone who can type in one can turn on this mic remotely.";
        let wrap = |line| crate::transcript::wrap(line, width, Span::raw("  "), Span::raw("  "));
        let mut notes = wrap(Line::from(scope).dim());
        notes.extend(wrap(Line::from(warning)));
        if self.opts.resolve().is_err() {
            notes.extend(wrap(Line::from("Saved link unavailable or changed").dim()));
        } else if self.opts.links.is_empty() {
            notes.extend(wrap(Line::from("No connected voice links").dim()));
        }
        // Never confirm a destination if the disclosure or row was clipped.
        let available = room.saturating_sub(notes.len());
        self.shown.set(self.list.chosen().filter(|&i| {
            available >= 2
                && width >= self.items[i].0.len() + 2
                && notes.iter().all(|row| row.width() <= width)
        }));
        if available < 2 || self.list.chosen().is_some() && self.shown.get().is_none() {
            return vec![Line::from("  Enlarge the window to choose Rex audio").dim()];
        }
        let mut rows = list::lines(&items, self.list.at(), width, available);
        rows.extend(notes);
        rows
    }
}

enum Step {
    Reading(oneshot::Receiver<Result<Read, String>>),
    Choosing(Box<Picker>),
}

enum Read {
    Choose(Options, String),
    Done(Option<Route>),
}

/// Only a confirmed /voice or a previously saved choice can return Start.
/// Saving from /config must never disturb a running session.
pub struct Selection {
    start: bool,
    step: Step,
}
pub enum Action {
    Wait,
    Close,
    Start(Route),
    Notice(String),
}

impl Selection {
    #[cfg(test)]
    pub fn fixture(start: bool) -> Box<Self> {
        let link = Route::Link {
            name: "laptop".to_owned(),
            pin: "a".repeat(32),
        };
        let opts = Options {
            saved: (!start).then(|| link.clone()),
            links: vec![link],
        };
        Box::new(Self {
            start,
            step: Step::Choosing(Box::new(Picker::new(opts, start, "desk"))),
        })
    }

    pub fn open(start: bool, woken: Arc<Notify>) -> Box<Self> {
        let step = work(woken, move |state, dir| {
            let opts = Options::read(state, dir)?;
            if start && let Some(saved) = opts.resolve()? {
                return Ok(Read::Done(Some(saved)));
            }
            Ok(Read::Choose(opts, super::this_machine()))
        });
        Box::new(Self { start, step })
    }

    pub fn poll(&mut self) -> Action {
        let Step::Reading(read) = &mut self.step else {
            return Action::Wait;
        };
        match read.try_recv() {
            Ok(Ok(Read::Choose(opts, host))) => {
                self.step = Step::Choosing(Box::new(Picker::new(opts, self.start, &host)));
                Action::Wait
            }
            Ok(Ok(Read::Done(Some(route)))) if self.start => Action::Start(route),
            Ok(Ok(Read::Done(route))) => Action::Notice(format!(
                "Rex audio · {}",
                route.as_ref().map_or("ask next time", Route::name)
            )),
            Ok(Err(e)) => Action::Notice(e),
            Err(oneshot::error::TryRecvError::Empty) => Action::Wait,
            Err(_) => Action::Notice("Couldn't read Rex audio".into()),
        }
    }

    pub fn event(&mut self, event: &Event, woken: &Arc<Notify>) -> Action {
        if let Event::Key(k) = event
            && k.kind == KeyEventKind::Press
            && (k.code == KeyCode::Esc
                || (k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL)))
        {
            return Action::Close;
        }
        if let Step::Choosing(picker) = &mut self.step {
            match picker.event(event) {
                list::Act::Close => return Action::Close,
                list::Act::Take(at) => {
                    let (opts, choice) = (picker.opts.clone(), picker.choices[at].clone());
                    self.step = work(woken.clone(), move |state, dir| {
                        opts.save(state, dir, choice.as_ref())?;
                        Ok(Read::Done(choice))
                    });
                }
                _ => {}
            }
        }
        Action::Wait
    }

    pub fn draw(
        &self,
        frame: &mut ratatui::Frame,
        composer: ratatui::layout::Rect,
        footer: ratatui::layout::Rect,
    ) {
        use ratatui::widgets::Paragraph;
        let (line, keys) = match &self.step {
            Step::Reading(_) => (Line::from("› Rex audio…"), hint::Keys::new()),
            Step::Choosing(picker) => {
                let rows = picker.rows(
                    composer.width as usize,
                    composer.y.saturating_sub(frame.area().y) as usize,
                );
                crate::over(frame, rows, composer);
                let (line, col) = picker.list.line("Rex audio");
                frame.set_cursor_position((composer.x + col, composer.y));
                let enter = if self.start {
                    hint::Enter::Confirm("save + start")
                } else {
                    hint::Enter::Save
                };
                (line, hint::Keys::new().pick().enter(enter))
            }
        };
        frame.render_widget(Paragraph::new(line), composer);
        frame.render_widget(
            Paragraph::new(Line::from(hint::under(
                &keys.esc(hint::Esc::Cancel),
                footer.width as usize,
            ))),
            footer,
        );
    }
}

fn work(
    woken: Arc<Notify>,
    f: impl FnOnce(&Path, &Path) -> Result<Read, String> + Send + 'static,
) -> Step {
    let (tx, rx) = oneshot::channel();
    tokio::task::spawn_blocking(move || {
        if tx.is_closed() {
            return;
        }
        let result = super::home()
            .ok_or_else(|| "HOME is not set".to_owned())
            .and_then(|home| {
                f(
                    &home.join(".agent/sonny/rex-audio"),
                    &home.join(".agent/links"),
                )
            });
        let _ = tx.send(result);
        woken.notify_one();
    });
    Step::Reading(rx)
}

#[cfg(test)]
mod tests;
