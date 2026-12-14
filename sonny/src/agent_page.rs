//! An agent's page, over the pane that opened it. Nothing is read by
//! drawing or moving the pick. A page holds at most a screenful of
//! direct children and one bounded read of the agent's own fields.
use crate::{
    App, hint, project, reading, standing,
    status::{self, Row},
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Stylize},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};
use serde::{Deserialize, Serialize};
use std::time::Instant;
use tokio::{sync::oneshot, task::JoinHandle};
use unicode_width::UnicodeWidthStr;

mod read;
#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Key {
    pub id: Option<i64>,
    maker: Option<i64>,
    head: Option<i64>,
    turn: Option<i64>,
}

impl Key {
    pub fn of(bot: &standing::Agent) -> Self {
        Self {
            id: bot.bot_id,
            maker: bot.created_by_id,
            head: bot.head,
            turn: bot
                .running_turn
                .or_else(|| bot.last.as_ref().map(|last| last.turn)),
        }
    }
}

/// What the abbreviated lists keep from the row so the first frame
/// does not need to wait on another read.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Origin {
    key: Key,
    maker: String,
    running: bool,
    time: Option<u64>,
}

impl Origin {
    pub fn of(row: &Row) -> Self {
        Self {
            key: row.key,
            maker: row.maker.clone(),
            running: row.running,
            time: if row.running { row.at } else { row.seconds },
        }
    }

    pub fn row(&self, bot: &str, name: &str, title: &str, state: &str) -> Row {
        Row {
            key: self.key,
            bot: bot.into(),
            name: name.into(),
            title: title.into(),
            maker: self.maker.clone(),
            state: state.into(),
            group: status::State::of(state).group,
            running: self.running,
            at: self.time.filter(|_| self.running),
            seconds: self.time.map(|s| if self.running { 0 } else { s }),
            ..Default::default()
        }
    }
}

impl status::Listed {
    pub fn page_row(&self) -> Row {
        self.page
            .row(&self.bot, &self.name, &self.title, &self.state)
    }
}

struct Holding {
    board: String,
    thread: String,
    title: String,
}

type Answer = Result<read::Fields, &'static str>;
struct Job {
    task: JoinHandle<()>,
    reply: oneshot::Receiver<Answer>,
}
impl Drop for Job {
    fn drop(&mut self) {
        self.task.abort()
    }
}

struct Page {
    row: Row,
    children: Vec<Row>,
    maker: Option<Row>,
    total: usize,
    since: Instant,
    read: Option<Answer>,
    job: Option<Job>,
    pick: usize,
    dirty: bool,
    requested: Option<Instant>,
}

impl Page {
    fn new(row: Row) -> Self {
        Self {
            row,
            children: Vec::new(),
            maker: None,
            total: 0,
            since: Instant::now(),
            job: None,
            read: None,
            pick: 0,
            dirty: true,
            requested: None,
        }
    }

    // Never follow a different incarnation under this agent's old name.
    fn update(&mut self, row: Row) {
        if self.row.bot != row.bot || self.row.key.id.is_some() && self.row.key.id != row.key.id {
            return;
        }
        if self.row.key != row.key || self.row.running != row.running || self.row.state != row.state
        {
            // A refresh never returns to the opening state or hides
            // the known rows. A plan step, unlike a holding, is scoped
            // to one turn; discard only the obsolete step.
            if self.row.key.turn != row.key.turn
                && let Some(Ok(fields)) = &mut self.read
            {
                fields.step = None;
            }
            self.dirty = true;
        }
        self.row = row;
    }

    fn child(&mut self, row: impl FnOnce() -> Row) {
        self.total += 1;
        if self.children.len() < 64 {
            self.children.push(row());
        }
    }

    fn lead(&self) -> bool {
        project::is_lead(&self.row.bot) && self.row.maker.is_empty()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum From {
    Status,
    List,
    Projects,
}

#[derive(Clone, PartialEq)]
enum Pick {
    Agent(String, Option<i64>),
    Thread(String),
}

impl Pick {
    fn of(row: &Row) -> Self {
        Self::Agent(row.bot.clone(), row.key.id)
    }
}

enum Action {
    None,
    Back,
    Close,
    Open(String),
    Thread(String),
    Inspect(Box<Row>),
}

pub struct Pages {
    from: From,
    page: Page,
    parents: Vec<Page>,
    drawn: Vec<(u16, std::ops::Range<u16>, Pick)>,
    area: Rect,
    // Version of the list, not a poll of the agent.
    counted: Option<Option<Instant>>,
}

impl Pages {
    fn new(from: From, row: Row) -> Box<Self> {
        Box::new(Self {
            from,
            page: Page::new(row),
            parents: Vec::new(),
            drawn: Vec::new(),
            area: Rect::default(),
            counted: None,
        })
    }

    fn back(&mut self) -> bool {
        let Some(page) = self.parents.pop() else {
            return false;
        };
        self.page = page;
        self.drawn.clear();
        self.counted = None;
        true
    }

    fn push(&mut self, row: Row) {
        if self.page.row.bot == row.bot || self.parents.len() >= 32 {
            return;
        }
        self.parents
            .push(std::mem::replace(&mut self.page, Page::new(row)));
        self.drawn.clear();
        self.counted = None;
    }

    fn tick(&mut self, app: &App) -> bool {
        let mut changed = false;
        let counted = match self.from {
            From::Status => app.watch.as_ref().map(|w| w.read),
            From::List => app.counted_at.filter(|_| app.listed.is_some()),
            From::Projects => app
                .projects
                .as_ref()
                .and_then(|p| p.read_at.filter(|_| p.job.is_none())),
        };
        if self.counted.is_none() || counted.is_some() && self.counted != Some(counted) {
            let before = self.page.row.key;
            if self.follow(app) {
                self.counted = Some(counted);
                changed = true;
            }
            if self.page.row.key != before {
                self.page.job = None;
            }
        }
        if let Some(job) = &mut self.page.job {
            match job.reply.try_recv() {
                Ok(answer) => self.page.read = Some(answer),
                Err(oneshot::error::TryRecvError::Empty) => return changed,
                Err(oneshot::error::TryRecvError::Closed) => {
                    self.page.read = Some(Err("read stopped"))
                }
            }
            self.page.job = None;
            changed = true;
        }
        let page = &mut self.page;
        if page.dirty
            && page.row.key.id.is_some()
            && page
                .requested
                .is_none_or(|at| at.elapsed() >= crate::STATUS_AGAIN)
        {
            let key = page.row.key;
            let (tx, reply) = oneshot::channel();
            let (name, client, store, wake) = (
                page.row.bot.clone(),
                app.client.clone(),
                app.options.store.clone(),
                app.woken.clone(),
            );
            let task = tokio::spawn(async move {
                let answer = tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    read::fields(&client, &store, &name, key),
                )
                .await
                .unwrap_or(Err("timed out"));
                let _ = tx.send(answer);
                wake.notify_one();
            });
            page.job = Some(Job { task, reply });
            page.requested = Some(Instant::now());
            page.dirty = false;
        }
        changed
    }
}

impl Pages {
    // Called only when a list lands, or a page becomes current. Count
    // from the same rows; never issue a child query or inspect a history
    // for a child's state. A helper's maker must still be this very agent.
    fn follow(&mut self, app: &App) -> bool {
        let page = &mut self.page;
        match self.from {
            From::Status => {
                let Some(watch) = &app.watch else {
                    return false;
                };
                let Some(row) = watch
                    .rows
                    .iter()
                    .find(|r| r.bot == page.row.bot && r.run.is_none())
                else {
                    return false;
                };
                page.update(row.clone());
                page.maker = watch
                    .rows
                    .iter()
                    .find(|r| {
                        r.bot == page.row.maker
                            && r.key.id.is_some()
                            && r.key.id == page.row.key.maker
                    })
                    .cloned();
                page.children.clear();
                page.total = 0;
                for child in &watch.rows {
                    if page.row.key.id.is_some()
                        && child.key.maker == page.row.key.id
                        && child.maker == page.row.bot
                        && child.run.is_none()
                    {
                        page.child(|| child.clone());
                    }
                }
                true
            }
            From::Projects => {
                let Some(open) = &app.projects else {
                    return false;
                };
                if self.parents.is_empty()
                    && let Some(row) = open.view.inspected()
                {
                    page.update(row);
                }
                let Some((shared, _)) = &app.other_projects else {
                    return true;
                };
                let Some(project) = open.view.picked() else {
                    return true;
                };
                let Some(name) = project::lead_project(&project.lead) else {
                    return false;
                };
                let prefix = format!("{name}.");
                shared.rows(|rows| {
                    let Some(rows) = rows else { return true };
                    page.follow(
                        rows.agents
                            .range(prefix.clone()..)
                            .take_while(|(bot, _)| bot.starts_with(&prefix))
                            .map(|(_, a)| a.as_ref()),
                        &project.agents,
                        &project.lead,
                        |bot| open.waiting.contains_key(bot),
                        None,
                    );
                    true
                })
            }
            From::List => {
                let Some(list) = app.listed.as_ref() else {
                    return false;
                };
                let agents = app.margin.agents();
                let Some(lead) = agents.listed.iter().find(|a| a.lead) else {
                    return false;
                };
                page.follow(
                    list.iter(),
                    agents,
                    &lead.bot,
                    |bot| app.status_open.contains_key(bot),
                    Some(&app.kept_rows),
                );
                true
            }
        }
    }
}

impl Page {
    fn follow<'a>(
        &mut self,
        bots: impl Iterator<Item = &'a standing::Agent>,
        agents: &status::Agents,
        lead: &str,
        needs: impl Fn(&str) -> bool,
        built: Option<&crate::Built>,
    ) {
        let Some(project) = project::lead_project(lead) else {
            return;
        };
        let shown = |bot: &standing::Agent| {
            if let Some((_, row)) = built.and_then(|b| b.rows.get(&crate::name_key(&bot.name)))
                && row.bot == bot.name
                && row.key == Key::of(bot)
            {
                return row.clone();
            }
            if let Some(agent) = agents
                .steps()
                .find(|a| a.bot == bot.name && a.page.key == Key::of(bot))
            {
                return agent.page_row();
            }
            let running = bot.running_turn.is_some();
            let last = bot.last.as_ref();
            let state = status::state(
                &status::Turn {
                    running,
                    status: bot.status.as_deref(),
                    waiting_on: &bot.waiting_on,
                    last: last.map(|l| (l.status.as_str(), l.error.as_deref())),
                },
                &status::Beside {
                    done: bot.closed,
                    needs_you: needs(&bot.name),
                    listed: true,
                    name: &|n| crate::short(n, project, lead),
                },
            );
            Row {
                key: Key::of(bot),
                name: crate::short(&bot.name, project, lead),
                bot: bot.name.clone(),
                maker: bot.maker().into(),
                running,
                state: state.word,
                group: state.group,
                at: bot.started_ms,
                seconds: if running {
                    bot.started_ms.map(|_| 0)
                } else {
                    last.and_then(|l| Some(l.finished_ms?.saturating_sub(l.started_ms?) / 1000))
                },
                ..Default::default()
            }
        };
        self.children.clear();
        self.total = 0;
        for bot in bots {
            if bot.name == self.row.bot
                && self.row.key.id.is_some()
                && self.row.key.id == bot.bot_id
            {
                let mut row = shown(bot);
                if row.title.is_empty() {
                    row.title.clone_from(&self.row.title);
                }
                self.update(row);
            } else if bot.name == self.row.maker
                && bot.bot_id.is_some()
                && bot.bot_id == self.row.key.maker
            {
                self.maker = Some(shown(bot));
            } else if bot.created_by_id.is_some()
                && bot.created_by_id == self.row.key.id
                && bot.maker() == self.row.bot
                && bot.expire_ms.is_none()
                && !crate::workflow::is_worker(&bot.name)
                && !project::is_internal(&bot.name)
            {
                self.child(|| shown(bot));
            }
        }
    }
}

impl App {
    pub(crate) fn page_tick(&mut self) -> bool {
        let Some(mut pages) = self.agent_page.take() else {
            return false;
        };
        if pages.from == From::Projects
            && pages.page.row.key.id.is_none()
            && self
                .projects
                .as_ref()
                .is_some_and(|p| p.view.gone(&pages.page.row.bot))
        {
            self.notice = Some(format!("{} is not there", pages.page.row.bot));
            return true;
        }
        let changed = pages.tick(self);
        self.agent_page = Some(pages);
        changed
    }
}

impl Pages {
    pub fn draw(&mut self, area: Rect, buf: &mut Buffer, here: &str, switch: Option<&str>) {
        self.area = area;
        self.drawn.clear();
        let page = &mut self.page;
        let row = &page.row;
        let width = (area.width.saturating_sub(1) as usize).min(crate::measure());
        let height = area.height as usize;
        let name = if self.from == From::Status {
            "status"
        } else {
            &row.name
        };
        let name = crate::transcript::cut(name, width.saturating_sub(15).max(1));
        let keys = hint::Keys::new()
            .pick()
            .enter(hint::Enter::Open)
            .inspect()
            .esc(hint::Esc::Close);
        let mut title = vec![
            Span::raw(" ‹ "),
            Span::raw(name.clone()).bold(),
            Span::raw("   "),
        ];
        if let Some(switch) = switch {
            title.push(Span::raw(format!("{switch} keys")).dim());
        } else {
            title.extend(hint::spans(
                &keys.fit(width.saturating_sub(6 + name.width())),
            ));
        }
        let mut lines = vec![Line::from(title), Line::default()];
        let mut picks = Vec::new();
        let heading = if row.title.is_empty() {
            &row.name
        } else {
            &row.title
        };
        lines.push(Line::from(vec![
            Span::raw(" "),
            Span::raw(heading.clone()).bold(),
        ]));
        let mut line = vec![Span::raw(" ")];
        if here == row.bot {
            line.push(Span::raw(row.name.clone()));
        } else {
            picks.push((lines.len(), 1..1 + row.name.width(), Pick::of(row)));
            line.push(Span::raw(row.name.clone()).bold().fg(Color::Blue));
        }
        if !row.maker.is_empty() {
            let owner = match &page.maker {
                Some(maker) => maker.name.as_str(),
                None if project::is_lead(&row.maker) => "lead",
                None => row
                    .maker
                    .split_once('.')
                    .map_or(row.maker.as_str(), |(_, name)| name),
            };
            line.push(Span::raw(" · task of ").dim());
            let x = row.name.width() + 1 + " · task of ".width();
            if let Some(maker) = page
                .maker
                .as_ref()
                .filter(|m| m.bot != here && x + owner.width() <= width)
            {
                picks.push((lines.len(), x..x + owner.width(), Pick::of(maker)));
                line.push(Span::raw(owner.to_owned()).bold().fg(Color::Blue));
            } else {
                line.push(Span::raw(owner.to_owned()).dim());
            }
        }
        lines.push(Line::from(line));
        let now = crate::now_ms();
        let since = |r: &Row| {
            if r.running {
                r.at.map_or(0, |at| {
                    (now.saturating_sub(at) / 1000).saturating_sub(r.seconds.unwrap_or_default())
                })
            } else {
                0
            }
        };
        if !row.state.is_empty() {
            lines.push(Line::default());
            let mut state = vec![
                Span::raw(" "),
                status::mark(&row.state),
                Span::raw(row.state.clone()),
            ];
            let time = status::time_of(row, since(row));
            if !time.is_empty() {
                state.push(Span::raw(format!(" · {time}")).dim());
            }
            lines.push(Line::from(state));
        }
        lines.push(Line::default());
        let label = |word: &str| Span::raw(format!("{word:<8}")).dim();
        match &page.read {
            None => lines.push(Line::from(vec![Span::raw(" "), reading::sign(page.since)])),
            Some(Err(reason)) => lines.push(reading::failed(&row.name, reason)),
            Some(Ok(fields)) => {
                if let Some(step) = &fields.step {
                    lines.push(Line::from(vec![
                        Span::raw(" "),
                        label(if row.running { "now" } else { "was on" }),
                        Span::raw(step.clone()),
                    ]));
                }
                for item in &fields.held {
                    picks.push((lines.len(), 1..width, Pick::Thread(item.thread.clone())));
                    lines.push(Line::from(vec![
                        Span::raw(" "),
                        label("holds"),
                        Span::raw(item.title.clone()),
                        Span::raw(format!(" · {}", item.board)).dim(),
                    ]));
                }
            }
        }
        if page.total > 0 && page.read.is_some() {
            if lines.last().is_some_and(|l| l.width() > 0) {
                lines.push(Line::default());
            }
            let section = if page.lead() { "Tasks" } else { "Helpers" };
            lines.push(Line::from(vec![
                Span::raw(" "),
                Span::raw(section).bold(),
                Span::raw(format!(" · {}", page.total)).dim(),
            ]));
            let room = height.saturating_sub(lines.len());
            let shown = if page.total > room || page.total > page.children.len() {
                room.saturating_sub(1)
            } else {
                room
            };
            let column = page
                .children
                .iter()
                .take(shown)
                .map(|r| r.title.width())
                .max()
                .unwrap_or_default();
            for child in page.children.iter().take(shown) {
                let mut line = if page.lead() {
                    status::row_lines(child, since(child), width, "", column, false, false)
                        .remove(0)
                } else {
                    let time = status::time_of(child, since(child));
                    let mut spans = vec![
                        Span::raw(" "),
                        status::mark(&child.state),
                        Span::raw(child.name.clone()).bold().fg(Color::Blue),
                    ];
                    let pad = width.saturating_sub(3 + child.name.width() + time.width());
                    if pad > 0 && !time.is_empty() {
                        spans.push(Span::raw(format!("{}{time}", " ".repeat(pad))).dim());
                    }
                    Line::from(spans)
                };
                if child.bot != here {
                    picks.push((lines.len(), 1..width, Pick::of(child)));
                } else {
                    for s in &mut line.spans {
                        if s.style.fg == Some(Color::Blue) {
                            s.style.fg = None;
                        }
                    }
                }
                lines.push(line);
            }
            let more = page.total.saturating_sub(shown.min(page.children.len()));
            if more > 0 {
                lines.push(Line::from(format!(" … {more} more")).dim());
            }
        }
        for (y, x, pick) in picks.into_iter().filter(|(y, _, _)| *y < height) {
            let columns = (area.x + x.start.min(width) as u16)..(area.x + x.end.min(width) as u16);
            if !columns.is_empty() {
                self.drawn.push((area.y + y as u16, columns, pick));
            }
        }
        page.pick = page.pick.min(self.drawn.len().saturating_sub(1));
        if switch.is_none()
            && let Some((y, x, _)) = self.drawn.get(page.pick)
        {
            let index = (*y - area.y) as usize;
            if index == 3 {
                let span = if x.start == area.x + 1 { 1 } else { 3 };
                let target = &mut lines[index].spans[span];
                target.style = target.style.reversed();
            } else {
                crate::list::pick(&mut lines[index]);
            }
        }
        let rows: Vec<_> = lines
            .into_iter()
            .map(|line| crate::fit_row(line, width))
            .collect();
        Paragraph::new(rows).render(area, buf);
    }

    fn picked(&self, index: usize, inspect: bool) -> Action {
        match self.drawn.get(index) {
            Some((_, _, Pick::Thread(thread))) if !inspect => Action::Thread(thread.clone()),
            Some((_, _, Pick::Agent(bot, id))) => {
                let row = std::iter::once(&self.page.row)
                    .chain(self.page.maker.as_ref())
                    .chain(&self.page.children)
                    .find(|r| r.bot == *bot && r.key.id == *id);
                match row {
                    Some(row) if inspect => Action::Inspect(Box::new(row.clone())),
                    Some(_) => Action::Open(bot.clone()),
                    None => Action::None,
                }
            }
            _ => Action::None,
        }
    }

    fn event(&mut self, event: &crate::Event) -> Action {
        use ratatui::crossterm::event::{
            Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
        };
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                if key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('c') {
                    return Action::Close;
                }
                if !key.modifiers.is_empty() && key.code != KeyCode::Char('<') {
                    return Action::None;
                }
                match key.code {
                    KeyCode::Esc => return Action::Close,
                    KeyCode::Left | KeyCode::Char('<' | 'h') => return Action::Back,
                    KeyCode::Down | KeyCode::Char('j') => {
                        self.page.pick =
                            (self.page.pick + 1).min(self.drawn.len().saturating_sub(1))
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.page.pick = self.page.pick.saturating_sub(1)
                    }
                    KeyCode::Enter => return self.picked(self.page.pick, false),
                    KeyCode::Char('i') => return self.picked(self.page.pick, true),
                    _ => {}
                }
            }
            Event::Mouse(m)
                if self.area.contains((m.column, m.row).into())
                    && m.kind == MouseEventKind::Down(MouseButton::Left) =>
            {
                if m.row == self.area.y && m.column == self.area.x + 1 {
                    return Action::Back;
                }
                if let Some(i) = self
                    .drawn
                    .iter()
                    .rposition(|(y, x, _)| *y == m.row && x.contains(&m.column))
                {
                    return self.picked(i, false);
                }
            }
            _ => {}
        }
        Action::None
    }
}

impl App {
    pub(crate) fn inspect_agent(&mut self, from: From, row: Row) {
        self.agent_page = Some(Pages::new(from, row));
        self.page_tick();
    }

    /// The visible page owns navigation. Keep the list (including its
    /// pick, scroll offset and folds) underneath, not a reconstructed copy.
    pub(crate) fn page_event(&mut self, event: &crate::Event) -> bool {
        let Some(pages) = &mut self.agent_page else {
            return false;
        };
        if !matches!(
            event,
            crate::Event::Key(_) | crate::Event::Mouse(_) | crate::Event::Paste(_)
        ) {
            return false;
        }
        let projects = pages.from == From::Projects;
        if !projects {
            // Focus transfer and composing are ordinary pane behavior.
            // Only Projects gives the page exclusive keys until it closes.
            match event {
                crate::Event::Paste(_) => return false,
                crate::Event::Key(k)
                    if !self.pane_keys || crate::switches(k) || k.code == crate::KeyCode::Tab =>
                {
                    return false;
                }
                crate::Event::Mouse(m) => {
                    if !self
                        .pane
                        .as_ref()
                        .is_some_and(|p| p.area.contains((m.column, m.row).into()))
                    {
                        return false;
                    }
                    if m.kind == crate::event::MouseEventKind::Down(crate::event::MouseButton::Left)
                    {
                        self.pane_keys = true;
                        if self.finding.take().is_some() {
                            self.screen.end_find();
                        }
                    }
                }
                _ => {}
            }
        }
        match pages.event(event) {
            Action::None => {}
            Action::Close => self.agent_page = None,
            Action::Back => {
                if !pages.back() {
                    self.agent_page = None;
                }
            }
            Action::Inspect(row) => {
                pages.push(*row);
                self.page_tick();
            }
            Action::Open(bot) => {
                self.agent_page = None;
                if projects {
                    self.close_projects();
                    self.switch_picked(bot);
                } else {
                    self.open_picked(&bot, true);
                }
            }
            Action::Thread(thread) => {
                self.agent_page = None;
                if projects {
                    self.close_projects();
                }
                self.commons();
                if let Some(view) = self.watch.as_mut().and_then(|watch| watch.commons.as_mut()) {
                    view.open_thread(&thread);
                }
            }
        }
        true
    }
}
