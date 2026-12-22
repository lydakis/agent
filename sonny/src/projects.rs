//! **Projects**: every project where the conversation was, one row a
//! project, so the person goes from one lead to another without a
//! multiplexer. A project is its lead. Projects nest as their folders do,
//! keep the order of their titles whatever their agents do, and those
//! quiet for a week fold to one last row. A folder's other leads
//! (`shop.lead.billing`, whatever made them) are not projects: they are
//! listed apart, in a section of their own between the projects and the
//! idle ones' fold, folded to one row. The pane beside it shows the
//! picked project's agents, as it shows a project's own at rest.
//!
//! Above the projects, under a muted `Pinned`, the agents the person
//! pinned ([`crate::pinned`]), numbered: `1` to `9` open them at once.
//!
//! This file holds the page: what it lists, in what order, how its keys
//! move the pick and how it is drawn. What each project's agents are doing
//! is read as `/status` reads it, by the window ([`crate::status`]).
use crate::reading::{self, Before};
use crate::status::{self, Counts, Group};
use ratatui::{
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    style::{Color, Stylize},
    text::{Line, Span},
};
use std::collections::HashMap;
use unicode_width::UnicodeWidthStr;

/// A project none of whose agents has had a turn in this long folds
/// away, as the Rulebook says: seven days.
pub const IDLE_AFTER_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// A project as the page lists it.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Project {
    /// Its lead, which `enter` goes to, by its own name.
    pub lead: String,
    /// What it is called where it has no title: its project's name, or
    /// `shop lead billing` for another lead of the same folder.
    pub name: String,
    /// What the person calls it, where its file or its lead says.
    pub title: String,
    /// The folder its lead works in, which nests it.
    pub folder: String,
    /// Its lead's role as last read, kept with the page so it shows at
    /// once; each read sets it again.
    #[serde(default)]
    pub role: crate::project::LeadLabel,
    /// Its agents' counts, as `/status`'s head counts them.
    pub counts: Counts,
    /// The state of its most pressing agent, as **States** orders them.
    pub state: String,
    /// When any of its agents last had a turn (ms): now, while one runs.
    pub last: u64,
    /// Its agents as the pane lists them at rest.
    pub agents: status::Agents,
    /// Its agents that are pinned, as read with the rest: a pin's mark
    /// and title come from here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pinned: Vec<Pin>,
}

/// A pinned agent as its project's read found it.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Pin {
    pub bot: String,
    /// Its title: a task's, a lead's project's; empty for one with none.
    pub title: String,
    pub state: String,
}

impl Project {
    /// Its count of what needs the person, its state and its agents'
    /// groups as `waiting` says: the agents of it waiting on the person,
    /// each with the questions it has open ([`View::told`]). An agent no
    /// longer waiting leaves the pane, as one at rest does, and one that
    /// waits since joins it. One held on a cause the person fixes (a key,
    /// a sign-in), which the follow does not tell, still needs them as its
    /// row was read.
    fn told(&mut self, asking: &[&Waiting]) {
        let waiting: HashMap<&str, usize> = (asking.iter())
            .map(|agent| (agent.bot.as_str(), agent.open))
            .collect();
        let listed = std::mem::take(&mut self.agents.listed);
        let (mut moved, mut held) = (Vec::new(), 0);
        self.agents.listed = (listed.into_iter())
            .filter_map(|agent| listed_told(agent, &waiting, &mut moved, &mut held))
            .collect();
        // One the pane did not list was at rest, or a task's helper, which
        // no group counted: its name until a read has its title.
        let project = crate::project::lead_project(&self.lead).unwrap_or(&self.name);
        let joined: Vec<status::Listed> = (asking.iter())
            .filter(|agent| !self.agents.steps().any(|listed| listed.bot == agent.bot))
            .map(|agent| {
                if !agent.helper {
                    moved.push((Group::Idle, Group::NeedsYou));
                }
                status::Listed {
                    bot: agent.bot.clone(),
                    name: crate::short(&agent.bot, project, &self.lead),
                    state: status::NEEDS_YOU.to_owned(),
                    group: Group::NeedsYou,
                    ..Default::default()
                }
            })
            .collect();
        // Before the other tasks, as those that need the person are listed.
        let at = (self.agents.listed.iter())
            .position(|agent| !agent.lead && agent.run.is_none())
            .unwrap_or(self.agents.listed.len());
        self.agents.listed.splice(at..at, joined);
        let needs_you = held
            + waiting
                .values()
                .map(|open| status::needing(*open))
                .sum::<usize>();
        self.counts.needs_you = needs_you;
        self.agents.counts.needs_you = needs_you;
        // Each agent the pane lists that came to wait or stopped waiting
        // leaves its group's count for its new one's.
        for counts in [&mut self.counts, &mut self.agents.counts] {
            for (was, now) in &moved {
                for (group, by) in [(*was, -1), (*now, 1)] {
                    let n = match group {
                        Group::NeedsYou => continue,
                        Group::Failed => &mut counts.failed,
                        Group::Working => &mut counts.working,
                        Group::Idle => &mut counts.idle,
                        Group::Done => &mut counts.done,
                    };
                    *n = n.saturating_add_signed(by);
                }
            }
        }
        let needs = status::State::of(&self.state).group == Group::NeedsYou;
        if needs_you > 0 && !needs {
            self.state = status::NEEDS_YOU.to_owned();
        } else if needs_you == 0 && needs {
            self.state = (self.agents.listed.iter())
                .filter(|agent| agent.run.is_none())
                .min_by_key(|agent| (agent.group, !agent.lead))
                .map_or_else(|| status::IDLE.to_owned(), |agent| agent.state.clone());
        }
    }

    /// The words its row leads with: its title, else its name.
    pub fn called(&self) -> &str {
        match self.title.is_empty() {
            true => &self.name,
            false => &self.title,
        }
    }

    fn found(&self, query: &str) -> bool {
        crate::find::says(query, &self.title) || crate::find::says(query, &self.name)
    }

    /// Whether it is a project: its folder's own lead (`shop.lead`), the
    /// superlead among them. Any other lead of a folder is not, whatever
    /// made it, a superlead's folder's included.
    pub fn is_project(&self) -> bool {
        self.lead.ends_with(".lead")
    }
}

/// An agent waiting on the person, as the store's one follow has it.
pub struct Waiting {
    pub bot: String,
    /// The questions it has open: none while only a call is held.
    pub open: usize,
    /// The lead whose row counts it, found as a read finds it (`lead_of`).
    pub lead: String,
    /// Whether another task made it: a read counts it only while it waits
    /// or failed.
    pub helper: bool,
}

/// The state of the most pressing of `rows`, in **States**' order, the
/// lead first where two are as pressing: what a project's row leads with.
pub fn pressing(rows: &[status::Row]) -> String {
    (rows.iter())
        .filter(|row| row.run.is_none())
        .min_by_key(|row| (row.group, row.name != "lead"))
        .map(|row| row.state.clone())
        .unwrap_or_else(|| crate::status::IDLE.to_owned())
}

/// A row that folds what is under it to one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fold {
    /// The folders' other leads: `▸ N other leads`.
    Others,
    /// Inside it, the other leads quiet for a week: `▸ N idle leads`.
    OthersIdle,
    /// The projects quiet for a week: `▸ N idle projects`, the last row.
    Idle,
}

impl Fold {
    /// The fold that holds this one's row, if any.
    fn holder(self) -> Option<Fold> {
        match self {
            Fold::OthersIdle => Some(Fold::Others),
            Fold::Others | Fold::Idle => None,
        }
    }
}

/// What a row of the page is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shown {
    /// The project at this index of the page's projects (or another lead
    /// of a folder), this deep.
    Project(usize, usize),
    /// A fold: which, how many it holds, and whether open.
    Fold(Fold, usize, bool),
}

/// Where the pick is: on a project by its lead, so it stays on that
/// project however the rows change, on a fold, or on a pinned agent by
/// its name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pick {
    Project(String),
    Fold(Fold),
    Pin(String),
}

/// A line under the head of **Projects**: one drawn as it is, with the
/// row it shows and where its name is a link, or the shown row at this
/// place, drawn only once in view.
enum Body {
    Line(
        Line<'static>,
        Option<usize>,
        Option<(std::ops::Range<usize>, String)>,
    ),
    Shown(usize),
}

/// A row the pick can be on, in the page's order: the pinned agents (by
/// their place among the pins), then the projects and the fold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    Pin(usize),
    Shown(Shown),
}

/// What a key did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Act {
    /// Nothing more to do.
    Stay,
    /// The page closes: the conversation is back, and what the pane showed.
    Close,
    /// Go to this agent: the window becomes its.
    Go(String),
    /// Pin this agent, or unpin it where it is pinned.
    Pin(String),
    /// This pinned agent's number was pressed, and it is not there.
    Gone(String),
}

/// The page.
#[derive(Debug, Default)]
pub struct View {
    projects: Vec<Project>,
    /// The lead of the project the window is in.
    here: String,
    /// The agent the window shows: its lead, or one of its tasks.
    window: String,
    pick: Option<Pick>,
    /// Which folds are listed open: the idle projects', the other leads'
    /// and, inside it, their idle ones'.
    open: Folds,
    /// What `ctrl+f` narrows the rows to, while finding, and the pick
    /// as it was before.
    pub finding: Option<crate::find::Find<Option<Pick>>>,
    /// Whether a read landed: until then the page says `reading…`.
    pub read: bool,
    /// When the page opened, which its sign counts from.
    opened: Option<std::time::Instant>,
    /// Whether a read listed the project the window is in. Until one does
    /// (what was kept from an earlier read can leave it out), the pick
    /// waits on it, and the first that does opens the fold it is in.
    here_read: bool,
    /// The first row in view, kept so the pick stays in view.
    top: usize,
    /// Whether the wheel moved the rows since the pick last moved: the
    /// pick is then let out of view until a key moves it.
    scrolled: bool,
    /// The rows in view, as last drawn, for the mouse: each line with the
    /// row it draws, among [`View::rows`].
    drawn: Vec<Option<usize>>,
    /// The pinned agents' names, in their order: the first is `1`.
    pins: Vec<String>,
    /// The pinned agents the last read did not find: not there any more.
    gone: Vec<String>,
    /// Where each pinned agent's name was drawn as a link: its line, its
    /// columns, the agent.
    linked: Vec<(usize, std::ops::Range<usize>, String)>,
}

/// Which folds are open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Folds {
    idle: bool,
    others: bool,
    others_idle: bool,
}

impl Folds {
    fn of(&mut self, fold: Fold) -> &mut bool {
        match fold {
            Fold::Idle => &mut self.idle,
            Fold::Others => &mut self.others,
            Fold::OthersIdle => &mut self.others_idle,
        }
    }

    fn is(mut self, fold: Fold) -> bool {
        *self.of(fold)
    }
}

/// The leads of `projects` in the order the page lists them, every fold
/// open: where `alt+n` goes once this project has no one.
pub fn order(projects: Vec<Project>, now: u64) -> Vec<String> {
    let view = View {
        projects,
        open: Folds {
            idle: true,
            others: true,
            others_idle: true,
        },
        read: true,
        ..Default::default()
    };
    (view.shown(now).into_iter())
        .filter_map(|row| match row {
            Shown::Project(at, _) => Some(view.projects[at].lead.clone()),
            Shown::Fold(..) => None,
        })
        .collect()
}

impl View {
    /// The page in a window whose project's lead is `here`: the pick
    /// starts on it.
    pub fn new(here: &str) -> Self {
        View {
            here: here.to_owned(),
            window: here.to_owned(),
            pick: Some(Pick::Project(here.to_owned())),
            opened: Some(std::time::Instant::now()),
            ..Default::default()
        }
    }

    /// The page in a window that shows `bot`, one of its project's tasks:
    /// going to the project's lead goes there, not back.
    pub fn showing(mut self, bot: &str) -> Self {
        self.window = bot.to_owned();
        self
    }

    /// The projects as read now. The pick stays on its project; where
    /// that project is gone, on the first row. The first read that lists
    /// the project the window is in opens the folds it is in, so the pick
    /// can start there.
    pub fn set(&mut self, projects: Vec<Project>, now: u64) {
        self.projects = projects;
        self.read = true;
        if !self.here_read
            && let Some(at) = self.at(&self.here)
        {
            self.here_read = true;
            let idle = self.idle(now)[at];
            match self.projects[at].is_project() {
                true => self.open.idle |= idle,
                false => {
                    self.open.others = true;
                    self.open.others_idle |= idle;
                }
            }
        }
        let rows = self.rows(now);
        let kept = match &self.pick {
            Some(Pick::Project(lead)) if !self.here_read && *lead == self.here => true,
            Some(pick) => rows.iter().any(|row| self.is(row, pick)),
            None => false,
        };
        if !kept {
            self.pick = self.first_project(&rows);
        }
    }

    /// The pinned agents' names, as the window knows them: their rows and
    /// numbers show at once, before any read. A pick on one unpinned
    /// stays on the row that moves up into its place.
    pub fn set_pins(&mut self, pins: Vec<String>, now: u64) {
        let was = self.picked_row(&self.rows(now));
        self.pins = pins;
        if let Some(Pick::Pin(name)) = &self.pick
            && !self.pins.contains(name)
        {
            // The pick stays where it was: on the row that moved up.
            let rows = self.rows(now);
            self.pick = (was.and_then(|at| rows.get(at.min(rows.len().saturating_sub(1)))))
                .map(|row| self.pick_of(*row));
            self.settle(now);
        }
    }

    /// The rows as `base` counted them (a read's, or kept from one), told
    /// what waits on the person as the store's one follow says it now
    /// ([`crate::elsewhere`]). Each time from `base`, never from rows told
    /// before, so a question answered since `base` was counted is counted
    /// nowhere, however often the follow changed, and one asked since is
    /// counted in its row, until a read counts them again.
    pub fn told(&mut self, base: &[Project], waiting: &[Waiting], now: u64) {
        let mut each: HashMap<&str, Vec<&Waiting>> = HashMap::new();
        for agent in waiting {
            each.entry(&agent.lead).or_default().push(agent);
        }
        let every: HashMap<&str, usize> = (waiting.iter())
            .map(|agent| (agent.bot.as_str(), agent.open))
            .collect();
        let mut projects = base.to_vec();
        for project in &mut projects {
            let row = each.remove(project.lead.as_str()).unwrap_or_default();
            project.told(&row);
            for pin in &mut project.pinned {
                told(&mut pin.state, every.get(pin.bot.as_str()).copied());
            }
        }
        self.set(projects, now);
    }

    /// The pinned agents a read looked for and did not find.
    pub fn set_gone(&mut self, gone: Vec<String>) {
        self.gone = gone;
    }

    /// The pins not there any more, as the last read found them, taken
    /// as the page closes, to be shown again as it opens.
    pub fn take_gone(&mut self) -> Vec<String> {
        std::mem::take(&mut self.gone)
    }

    #[cfg(test)]
    pub fn pins(&self) -> &[String] {
        &self.pins
    }

    /// The pick where the page starts it, or where one went: the first
    /// project, the pinned agents passed over, as the pick starts on the
    /// project the window is in.
    fn first_project(&self, rows: &[Row]) -> Option<Pick> {
        (rows.iter().find(|row| matches!(row, Row::Shown(_))))
            .or(rows.first())
            .map(|row| self.pick_of(*row))
    }

    /// The pinned agent `name` as a read found it, with its project.
    fn pinned(&self, name: &str) -> Option<(&Project, &Pin)> {
        self.projects.iter().find_map(|project| {
            (project.pinned.iter())
                .find(|pin| pin.bot == name)
                .map(|pin| (project, pin))
        })
    }

    /// What a pinned agent's row leads with: its title, a lead's its
    /// project's, else nothing (its name stands alone).
    fn pin_title(&self, name: &str) -> String {
        match self.pinned(name) {
            Some((project, _)) if project.lead == name => project.called().to_owned(),
            Some((_, pin)) => pin.title.clone(),
            None => String::new(),
        }
    }

    fn pin_found(&self, at: usize, query: &str) -> bool {
        let name = &self.pins[at];
        crate::find::says(query, name) || crate::find::says(query, &self.pin_title(name))
    }

    /// The pinned agents drawn, by their place among the pins: all, or
    /// while finding those whose title or name says what is typed.
    fn pins_shown(&self) -> Vec<usize> {
        let query = (self.finding.as_ref())
            .map(|find| find.query.as_str())
            .filter(|q| !q.is_empty());
        (0..self.pins.len())
            .filter(|at| query.is_none_or(|query| self.pin_found(*at, query)))
            .collect()
    }

    /// Every row the pick can be on, in order: the pinned agents drawn,
    /// then the projects and the fold.
    fn rows(&self, now: u64) -> Vec<Row> {
        let mut rows: Vec<Row> = self.pins_shown().into_iter().map(Row::Pin).collect();
        rows.extend(self.shown(now).into_iter().map(Row::Shown));
        rows
    }

    #[cfg(test)]
    pub fn projects(&self) -> &[Project] {
        &self.projects
    }

    fn at(&self, lead: &str) -> Option<usize> {
        self.projects.iter().position(|p| p.lead == lead)
    }

    /// The project picked, which the pane shows: on a pinned agent, its
    /// project, once a read found it.
    pub fn picked(&self) -> Option<&Project> {
        match &self.pick {
            Some(Pick::Project(lead)) => self.at(lead).map(|at| &self.projects[at]),
            Some(Pick::Pin(name)) => self.pinned(name).map(|(project, _)| project),
            _ => None,
        }
    }

    /// Each project's holder: the project whose folder is the nearest
    /// one its own folder is inside of. Another lead of a folder holds
    /// nothing and is held by nothing: it is listed in its own section.
    /// Each folder is looked up among those it is inside of, the
    /// nearest first, not tried against every project: thousands of
    /// projects nest in a pass.
    fn holders(&self) -> Vec<Option<usize>> {
        // Of two projects of one folder, the later holds.
        let by_folder: std::collections::HashMap<&str, usize> = (self.projects.iter().enumerate())
            .filter(|(_, project)| project.is_project())
            .map(|(at, project)| (project.folder.as_str(), at))
            .collect();
        (self.projects.iter())
            .map(|project| {
                if !project.is_project() {
                    return None;
                }
                // A folder it is inside of ends where a `/` ends or starts.
                let folder = project.folder.as_bytes();
                (1..folder.len())
                    .rev()
                    .filter(|&end| folder[end - 1] == b'/' || folder[end] == b'/')
                    .find_map(|end| by_folder.get(&project.folder[..end]).copied())
            })
            .collect()
    }

    /// Which projects fold away: none of whose agents had a turn in seven
    /// days, and that hold no project that had.
    fn idle(&self, now: u64) -> Vec<bool> {
        self.idle_held(&self.holders(), now)
    }

    /// [`View::idle`], each project's holder known.
    fn idle_held(&self, holders: &[Option<usize>], now: u64) -> Vec<bool> {
        let mut idle: Vec<bool> = (self.projects.iter())
            .map(|project| now.saturating_sub(project.last) >= IDLE_AFTER_MS)
            .collect();
        // A project that had a turn keeps every project holding it out of
        // the fold, up its line of holders.
        for at in 0..self.projects.len() {
            if idle[at] {
                continue;
            }
            let mut up = holders[at];
            for _ in 0..self.projects.len() {
                let Some(holder) = up else { break };
                idle[holder] = false;
                up = holders[holder];
            }
        }
        idle
    }

    /// The rows in order: the projects nested by folder, each holder's in
    /// the order of their titles; the other leads' fold, holding them in
    /// the order of their titles and their idle ones' fold; then the idle
    /// projects' fold. While finding, the projects that match and those
    /// that hold them, then the other leads that match under their fold
    /// standing open, and no other fold.
    pub fn shown(&self, now: u64) -> Vec<Shown> {
        let holders = self.holders();
        let idle = self.idle_held(&holders, now);
        let project: Vec<bool> = self.projects.iter().map(Project::is_project).collect();
        let keep: Vec<bool> = match (self.finding.as_ref())
            .map(|find| find.query.as_str())
            .filter(|q| !q.is_empty())
        {
            Some(query) => {
                let mut keep: Vec<bool> = self.projects.iter().map(|p| p.found(query)).collect();
                for at in 0..self.projects.len() {
                    if !keep[at] || !self.projects[at].found(query) {
                        continue;
                    }
                    let mut up = holders[at];
                    for _ in 0..self.projects.len() {
                        let Some(holder) = up else { break };
                        keep[holder] = true;
                        up = holders[holder];
                    }
                }
                keep
            }
            None => vec![true; self.projects.len()],
        };
        let finding = self.finding.is_some();
        // Each group's children in the order of their titles, then names.
        let order = |ats: &mut Vec<usize>| {
            ats.sort_by_cached_key(|at| {
                let project = &self.projects[*at];
                (project.called().to_lowercase(), project.lead.clone())
            })
        };
        let mut rows = Vec::new();
        // The active projects, nested; then the other leads' section; then
        // the idle projects, nested among themselves, under the fold.
        for folded in [false, true] {
            if folded {
                rows.extend(self.others_shown(&keep, &idle, finding));
            }
            let member = |at: usize| project[at] && keep[at] && (finding || idle[at] == folded);
            // Each member's members under it, gathered in one pass.
            let mut tops = Vec::new();
            let mut under: Vec<Vec<usize>> = vec![Vec::new(); self.projects.len()];
            for at in (0..self.projects.len()).filter(|at| member(*at)) {
                match holders[at].filter(|holder| member(*holder)) {
                    Some(holder) => under[holder].push(at),
                    None => tops.push(at),
                }
            }
            order(&mut tops);
            let mut listed = Vec::new();
            let mut stack: Vec<(usize, usize)> = tops.into_iter().rev().map(|at| (at, 0)).collect();
            while let Some((at, depth)) = stack.pop() {
                listed.push(Shown::Project(at, depth + usize::from(folded)));
                let mut children = std::mem::take(&mut under[at]);
                order(&mut children);
                stack.extend(children.into_iter().rev().map(|child| (child, depth + 1)));
            }
            if finding {
                rows.extend(listed);
                rows.extend(self.others_shown(&keep, &idle, finding));
                break;
            }
            match folded {
                false => rows.extend(listed),
                true if listed.is_empty() => {}
                true => {
                    rows.push(Shown::Fold(Fold::Idle, listed.len(), self.open.idle));
                    if self.open.idle {
                        rows.extend(listed);
                    }
                }
            }
        }
        rows
    }

    /// The other leads' section: its fold, then where open the active
    /// ones in the order of their titles and the idle ones' fold. While
    /// finding, those that match, under the fold standing open.
    fn others_shown(&self, keep: &[bool], idle: &[bool], finding: bool) -> Vec<Shown> {
        let mut others: Vec<usize> = (0..self.projects.len())
            .filter(|at| !self.projects[*at].is_project() && keep[*at])
            .collect();
        if others.is_empty() {
            return Vec::new();
        }
        others.sort_by_cached_key(|at| {
            let lead = &self.projects[*at];
            (lead.called().to_lowercase(), lead.lead.clone())
        });
        let mut rows = Vec::with_capacity(others.len() + 2);
        if finding {
            rows.push(Shown::Fold(Fold::Others, others.len(), true));
            rows.extend(others.into_iter().map(|at| Shown::Project(at, 1)));
            return rows;
        }
        rows.push(Shown::Fold(Fold::Others, others.len(), self.open.others));
        if !self.open.others {
            return rows;
        }
        let (quiet, active): (Vec<usize>, Vec<usize>) =
            others.into_iter().partition(|at| idle[*at]);
        rows.extend(active.into_iter().map(|at| Shown::Project(at, 1)));
        if !quiet.is_empty() {
            let open = self.open.others_idle;
            rows.push(Shown::Fold(Fold::OthersIdle, quiet.len(), open));
            if open {
                rows.extend(quiet.into_iter().map(|at| Shown::Project(at, 2)));
            }
        }
        rows
    }

    fn is(&self, row: &Row, pick: &Pick) -> bool {
        match (row, pick) {
            (Row::Shown(Shown::Project(at, _)), Pick::Project(lead)) => {
                self.projects[*at].lead == *lead
            }
            (Row::Shown(Shown::Fold(fold, ..)), Pick::Fold(picked)) => fold == picked,
            (Row::Pin(at), Pick::Pin(name)) => self.pins[*at] == *name,
            _ => false,
        }
    }

    fn pick_of(&self, row: Row) -> Pick {
        match row {
            Row::Shown(Shown::Project(at, _)) => Pick::Project(self.projects[at].lead.clone()),
            Row::Shown(Shown::Fold(fold, ..)) => Pick::Fold(fold),
            Row::Pin(at) => Pick::Pin(self.pins[at].clone()),
        }
    }

    /// The row the pick is on.
    fn picked_row(&self, rows: &[Row]) -> Option<usize> {
        let pick = self.pick.as_ref()?;
        rows.iter().position(|row| self.is(row, pick))
    }

    /// The fold the row at `at` is in: for a fold's own row, the fold
    /// holding it; for any other, the last fold drawn above it, since
    /// what a fold holds is drawn right under it and the projects come
    /// before every fold.
    fn fold_of(rows: &[Row], at: usize) -> Option<Fold> {
        if let Row::Shown(Shown::Fold(fold, ..)) = rows[at] {
            return fold.holder();
        }
        rows[..at].iter().rev().find_map(|row| match row {
            Row::Shown(Shown::Fold(fold, ..)) => Some(*fold),
            _ => None,
        })
    }

    /// Where pressing a pinned agent's number, or `enter` on its row,
    /// goes: to it, as the name the pin holds says, before any read; the
    /// view closes on the agent the window is on; one a read did not find
    /// is answered.
    fn go_pin(&self, name: &str) -> Act {
        match () {
            _ if self.gone.iter().any(|gone| gone == name) => Act::Gone(name.to_owned()),
            _ if name == self.window => Act::Close,
            _ => Act::Go(name.to_owned()),
        }
    }

    /// A key, the page having the keys.
    pub fn key(&mut self, key: &KeyEvent, now: u64) -> Act {
        self.scrolled = false;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        // Finding: what is typed narrows the rows; the arrows still pick.
        if let Some(find) = &mut self.finding {
            match find.key(key) {
                crate::find::Typed::Dropped => {
                    // The rows and the pick as they were.
                    self.pick = self.finding.take().and_then(|find| find.before);
                    self.settle(now);
                    return Act::Stay;
                }
                crate::find::Typed::Changed => {
                    self.found(now);
                    return Act::Stay;
                }
                crate::find::Typed::Held => return Act::Stay,
                crate::find::Typed::Other => {}
            }
        }
        let rows = self.rows(now);
        let at = self.picked_row(&rows);
        let plain = !ctrl && !key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Up | KeyCode::Down if !rows.is_empty() => {
                let last = rows.len() - 1;
                let next = match (key.code, at) {
                    (KeyCode::Up, Some(at)) => at.saturating_sub(1),
                    (KeyCode::Down, Some(at)) => (at + 1).min(last),
                    (KeyCode::Up, None) => last,
                    _ => 0,
                };
                self.pick = Some(self.pick_of(rows[next]));
                Act::Stay
            }
            KeyCode::Enter | KeyCode::Right => match at.map(|at| rows[at]) {
                // While finding, a fold stands open.
                Some(Row::Shown(Shown::Fold(..))) if self.finding.is_some() => Act::Stay,
                Some(Row::Shown(Shown::Fold(fold, _, open))) => {
                    if !open {
                        *self.open.of(fold) = true;
                    } else if key.code == KeyCode::Enter {
                        *self.open.of(fold) = false;
                    }
                    Act::Stay
                }
                Some(Row::Shown(Shown::Project(at, _))) => {
                    let lead = self.projects[at].lead.clone();
                    match lead == self.window {
                        true => Act::Close,
                        false => Act::Go(lead),
                    }
                }
                Some(Row::Pin(at)) => self.go_pin(&self.pins[at].clone()),
                None => Act::Stay,
            },
            KeyCode::Left => {
                // On an open fold, it folds; in one, it folds that and the
                // pick goes to its row; else to the holder. On a pinned
                // agent, nothing; while finding, no fold moves.
                if let Some(at) = at.filter(|_| self.finding.is_none()) {
                    if let Row::Shown(Shown::Fold(fold, _, true)) = rows[at] {
                        *self.open.of(fold) = false;
                        return Act::Stay;
                    }
                    if let Some(fold) = Self::fold_of(&rows, at)
                        && self.open.is(fold)
                    {
                        *self.open.of(fold) = false;
                        self.pick = Some(Pick::Fold(fold));
                        return Act::Stay;
                    }
                }
                if let Some(Row::Shown(Shown::Project(at, _))) = at.map(|at| rows[at]) {
                    let holders = self.holders();
                    if let Some(holder) = holders[at]
                        && rows.iter().any(
                            |row| matches!(row, Row::Shown(Shown::Project(h, _)) if *h == holder),
                        )
                    {
                        self.pick = Some(Pick::Project(self.projects[holder].lead.clone()));
                    }
                }
                Act::Stay
            }
            // A pinned agent's number goes to it, wherever the pick is.
            KeyCode::Char(c @ '1'..='9') if plain => {
                let n = c as usize - '0' as usize;
                match self.pins.get(n - 1) {
                    Some(name) => self.go_pin(&name.clone()),
                    None => Act::Stay,
                }
            }
            // `p` pins the picked project's lead, or unpins the picked
            // pinned agent.
            KeyCode::Char('p') if plain => match &self.pick {
                Some(Pick::Project(lead)) if self.at(lead).is_some() => Act::Pin(lead.clone()),
                Some(Pick::Pin(name)) => Act::Pin(name.clone()),
                _ => Act::Stay,
            },
            _ if crate::find::opens(key) => {
                self.finding = Some(crate::find::Find::new(self.pick.clone()));
                Act::Stay
            }
            KeyCode::Char('c') if ctrl => Act::Close,
            KeyCode::Esc => Act::Close,
            _ => Act::Stay,
        }
    }

    /// The pick on a row the find still shows, else its first.
    fn settle(&mut self, now: u64) {
        let rows = self.rows(now);
        if self.picked_row(&rows).is_none() {
            self.pick = rows.first().map(|row| self.pick_of(*row));
        }
    }

    /// Words pasted while finding, as if typed.
    pub fn paste(&mut self, text: &str, now: u64) {
        let Some(find) = &mut self.finding else {
            return;
        };
        find.paste(text);
        self.scrolled = false;
        self.found(now);
    }

    /// The pick after what is found changed: it stays on a row that
    /// matches, else goes to the first that does, not to one kept only
    /// because it holds a match.
    fn found(&mut self, now: u64) {
        let rows = self.rows(now);
        let query = (self.finding.as_ref())
            .map(|find| find.query.clone())
            .unwrap_or_default();
        let matches = |row: &Row| match row {
            Row::Shown(Shown::Project(at, _)) => self.projects[*at].found(&query),
            Row::Shown(Shown::Fold(..)) => false,
            Row::Pin(at) => self.pin_found(*at, &query),
        };
        let picked = self.picked_row(&rows).map(|at| rows[at]);
        if query.is_empty() || picked.as_ref().is_some_and(matches) {
            return self.settle(now);
        }
        match rows.iter().find(|row| matches(row)) {
            Some(row) => self.pick = Some(self.pick_of(*row)),
            None => self.settle(now),
        }
    }

    /// A click on the line `line` of the page as drawn: it picks the row
    /// and presses `enter` on it.
    pub fn click(&mut self, line: usize, now: u64) -> Act {
        let Some(Some(row)) = self.drawn.get(line).copied() else {
            return Act::Stay;
        };
        let rows = self.rows(now);
        let Some(row) = rows.get(row).copied() else {
            return Act::Stay;
        };
        self.pick = Some(self.pick_of(row));
        self.key(&KeyEvent::from(KeyCode::Enter), now)
    }

    /// The wheel: the rows in view move, the pick stays.
    pub fn scroll(&mut self, down: bool) {
        self.scrolled = true;
        self.top = match down {
            true => self.top + 3,
            false => self.top.saturating_sub(3),
        };
    }

    /// The find field, while finding: how many rows say what is typed,
    /// of how many.
    pub fn field(&self) -> Option<crate::find::Field> {
        let find = self.finding.as_ref()?;
        let left = (self.projects.iter())
            .filter(|project| project.found(&find.query))
            .count()
            + (0..self.pins.len())
                .filter(|at| self.pin_found(*at, &find.query))
                .count();
        Some(crate::find::Field::rows(
            &find.query,
            left,
            self.projects.len() + self.pins.len(),
        ))
    }

    /// The page's keys, as its title row says them: with agents pinned,
    /// their numbers and `p`, which unpins where the pick is on one.
    pub fn keys(&self) -> crate::hint::Keys {
        use crate::hint::{Enter, Esc, Keys};
        if self.finding.is_some() {
            return Keys::new().pick().enter(Enter::Open).esc(Esc::Cancel);
        }
        let mut keys = Keys::new().pick().enter(Enter::Open);
        if !self.pins.is_empty() {
            keys = match self.pins.len() {
                1 => keys.key("1", "open"),
                n => keys.key(format!("1–{n}"), "open"),
            };
            keys = match &self.pick {
                Some(Pick::Pin(_)) => keys.key("p", "unpin"),
                Some(Pick::Project(lead)) if self.pins.contains(lead) => keys.key("p", "unpin"),
                Some(Pick::Project(_)) => keys.key("p", "pin"),
                _ => keys,
            };
        }
        keys.find().esc(Esc::Close)
    }

    /// Where each pinned agent's name is drawn as a link, as last drawn:
    /// its line of the page, its columns, and the agent.
    pub fn links(&self) -> &[(usize, std::ops::Range<usize>, String)] {
        &self.linked
    }

    /// The page, `width` wide and `height` tall: its title row with its
    /// keys, the head, a blank row, the pinned agents under a muted
    /// `Pinned` and a blank row, then the rows, the pick reversed and kept
    /// in view. The pinned agents are drawn before any read.
    pub fn lines(&mut self, width: usize, height: usize, now: u64) -> Vec<Line<'static>> {
        let keys = self.keys();
        let name = "projects";
        let room = width.saturating_sub(1 + name.width() + 3);
        let mut title = vec![Span::raw(" "), Span::raw(name).bold(), Span::raw("   ")];
        title.extend(crate::hint::spans(&keys.fit(room)));
        // The row under the title is the find field's: empty at rest,
        // drawn over while finding, so nothing moves when it opens.
        let mut out = vec![
            Line::from(title),
            Line::default(),
            head(&self.projects, width),
            Line::default(),
        ];
        self.drawn = vec![None, None, None, None];
        self.linked.clear();
        let rows = self.rows(now);
        let picked = self.picked_row(&rows);
        let pins = self.pins_shown();
        // Under the head, the pinned rows and the projects scroll as one
        // list, so neither hides the other on a short screen.
        let mut body: Vec<Body> = Vec::new();
        if !pins.is_empty() {
            body.push(Body::Line(
                Line::from(vec![Span::raw(" "), Span::raw("Pinned").dim()]),
                None,
                None,
            ));
            let lines = self.pin_rows(&pins, width.saturating_sub(1));
            for (i, (line, link)) in lines.into_iter().enumerate() {
                body.push(Body::Line(line, Some(i), link));
            }
            body.push(Body::Line(Line::default(), None, None));
        }
        let shown = match self.read {
            true => self.shown(now),
            false => Vec::new(),
        };
        let first = pins.len();
        let projects_at = body.len();
        if !self.read {
            let since = self.opened.unwrap_or_else(std::time::Instant::now);
            for line in indented(reading::lines(Before::Reading(since))) {
                body.push(Body::Line(line, None, None));
            }
        } else if shown.is_empty() {
            match &self.finding {
                Some(find) if find.typed() && pins.is_empty() => {
                    let said = format!(" nothing here matches {}", find.query);
                    body.push(Body::Line(Line::from(said).dim(), None, None));
                }
                Some(find) if find.typed() => {}
                _ => {
                    for line in indented(reading::empty("no project yet", &[])) {
                        body.push(Body::Line(line, None, None));
                    }
                }
            }
        } else {
            body.extend((0..shown.len()).map(Body::Shown));
        }
        // Where the pick is drawn among them.
        let picked_at = picked.map(|at| match at.checked_sub(first) {
            None => 1 + at,
            Some(at) => projects_at + at,
        });
        let room_rows = height.saturating_sub(out.len()).max(1);
        // The pick stays in view, unless the wheel moved the rows since.
        if let Some(at) = picked_at.filter(|_| !self.scrolled) {
            if at < self.top {
                self.top = at;
            } else if at >= self.top + room_rows {
                self.top = at + 1 - room_rows;
            }
        }
        self.top = self.top.min(body.len().saturating_sub(room_rows));
        let counted: Vec<usize> = (shown.iter())
            .map(|row| match row {
                Shown::Project(at, _) => spans_width(&counts(&self.projects[*at].counts)),
                Shown::Fold(..) => 0,
            })
            .collect();
        // The counts share a column after the widest title, as narrow as
        // leaves the widest counts room.
        let room = width.saturating_sub(1);
        let widest = counted.iter().copied().max().unwrap_or(0);
        let column = shown
            .iter()
            .zip(&counted)
            .map(|(row, count)| match row {
                Shown::Project(at, depth) => label_width(&self.projects[*at], *depth, *count, room),
                Shown::Fold(..) => 0,
            })
            .max()
            .unwrap_or(0)
            .min(room.saturating_sub(2 + widest));
        let top = self.top;
        for (at, part) in body.into_iter().enumerate().skip(top).take(room_rows) {
            let (mut line, row) = match part {
                Body::Line(line, row, link) => {
                    if let Some((columns, bot)) = link {
                        self.linked.push((out.len(), columns, bot));
                    }
                    (line, row)
                }
                Body::Shown(i) => {
                    let line = match shown[i] {
                        Shown::Fold(fold, n, open) => {
                            let sign = if open { "▾" } else { "▸" };
                            let one = n == 1;
                            let (indent, said) = match fold {
                                Fold::Idle if one => ("", "idle project"),
                                Fold::Idle => ("", "idle projects"),
                                Fold::Others if one => ("", "other lead"),
                                Fold::Others => ("", "other leads"),
                                Fold::OthersIdle if one => ("  ", "idle lead"),
                                Fold::OthersIdle => ("  ", "idle leads"),
                            };
                            Line::from(vec![
                                Span::raw(format!(" {indent}")),
                                Span::raw(format!("{sign} {n} {said}")).dim(),
                            ])
                        }
                        Shown::Project(at, depth) => self.row(at, depth, column, room),
                    };
                    (line, Some(first + i))
                }
            };
            if Some(at) == picked_at {
                crate::list::pick(&mut line);
            }
            out.push(line);
            self.drawn.push(row);
        }
        out
    }

    /// The pinned agents' rows (`pins`, by their place among them), in
    /// `room` columns: the number, the agent's mark, its title (bold on
    /// the agent the window is on) and its name in one column after the
    /// widest title, a link, but the window's own. Before a read found
    /// it, the number and the name; one not there any more, its name in
    /// plain muted words. Too long, the name goes first, then the title is
    /// cut at a word; the number and the mark stay. Each with where its
    /// name is drawn as a link.
    #[allow(clippy::type_complexity)]
    fn pin_rows(
        &self,
        pins: &[usize],
        room: usize,
    ) -> Vec<(Line<'static>, Option<(std::ops::Range<usize>, String)>)> {
        // The number and its space, then the mark and its space.
        let fixed = 1 + 2 + 2;
        let found: Vec<Option<(String, String)>> = (pins.iter())
            .map(|at| {
                let name = &self.pins[*at];
                (self.pinned(name)).map(|(_, pin)| (pin.state.clone(), self.pin_title(name)))
            })
            .collect();
        let names = (pins.iter())
            .map(|at| self.pins[*at].width())
            .max()
            .unwrap_or(0);
        let column = (found.iter().flatten())
            .filter(|(_, title)| !title.is_empty())
            .map(|(_, title)| fixed + title.width() + 2)
            .max()
            .unwrap_or(0)
            .min(room.saturating_sub(names));
        let mut out = Vec::with_capacity(pins.len());
        for (at, found) in pins.iter().zip(found) {
            let name = self.pins[*at].clone();
            let ours = name == self.window;
            let mut spans = vec![Span::raw(format!(" {} ", at + 1))];
            let named = |name: &str| match ours {
                true => Span::raw(name.to_owned()),
                false => Span::raw(name.to_owned()).bold().fg(Color::Blue),
            };
            let gone = self.gone.contains(&name);
            let (state, title) = match found {
                _ if gone => {
                    spans.push(Span::raw(name).dim());
                    out.push((Line::from(spans), None));
                    continue;
                }
                None => (None, String::new()),
                Some((state, title)) => (Some(state), title),
            };
            if let Some(state) = &state {
                spans.push(status::mark(state));
            }
            let at_name = spans_width(&spans);
            if title.is_empty() {
                spans.push(named(&name));
                let link = (!ours).then(|| (at_name..at_name + name.width(), name));
                out.push((Line::from(spans), link));
                continue;
            }
            // The name gives way first, then the title is cut.
            let whole = fixed + title.width() + 2 + name.width() <= room;
            let said = match whole {
                true => title,
                false => crate::title::cut(&title, room.saturating_sub(fixed)),
            };
            spans.push(match ours {
                true => Span::raw(said.clone()).bold(),
                false => Span::raw(said.clone()),
            });
            let mut link = None;
            if whole {
                let drawn = fixed + said.width();
                let at = column.max(drawn + 2);
                spans.push(Span::raw(" ".repeat(at - drawn)));
                spans.push(named(&name));
                link = (!ours).then(|| (at..at + name.width(), name));
            }
            out.push((Line::from(spans), link));
        }
        out
    }

    /// A project's row: indent, its mark, its title (bold for the project
    /// the window is in), a muted role, then its counts. The role yields
    /// first, then the counts, then the title is cut. The mark stays.
    fn row(&self, at: usize, depth: usize, column: usize, room: usize) -> Line<'static> {
        let project = &self.projects[at];
        let indent = 2 * depth;
        let counts = counts(&project.counts);
        let fixed = indent + 2;
        let count = spans_width(&counts);
        let label = label_width(project, depth, count, room);
        let called = crate::title::cut(project.called(), room.saturating_sub(fixed));
        let mut spans = vec![
            Span::raw(format!(" {}", " ".repeat(indent))),
            status::mark(&project.state),
        ];
        spans.push(match project.lead == self.here {
            true => Span::raw(called).bold(),
            false => Span::raw(called),
        });
        if label > fixed + project.called().width()
            && let Some(role) = project.role.word(&project.lead)
        {
            spans.push(Span::raw(format!("  {role}")).dim());
        }
        if count > 0 && label + 2 + count <= room {
            spans.push(Span::raw(" ".repeat(column.saturating_sub(label) + 2)));
            spans.extend(counts);
        }
        Line::from(spans)
    }
}

/// The columns a project's row takes before its counts: its role's two
/// spaces and word too, where the row has room for them and its counts.
fn label_width(project: &Project, depth: usize, count: usize, room: usize) -> usize {
    let base = 2 * depth + 2 + project.called().width();
    let Some(role) = project.role.word(&project.lead) else {
        return base;
    };
    let full = base + 2 + role.width();
    if full + if count == 0 { 0 } else { 2 + count } <= room {
        full
    } else {
        base
    }
}

fn spans_width(spans: &[Span]) -> usize {
    spans.iter().map(|span| span.content.width()).sum()
}

/// A project's counts as the footer writes them, two spaces apart: `? 1`,
/// `✗ 1`, `● 2`. Idle and done agents are not counted.
pub fn counts(counts: &Counts) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    for group in [Group::NeedsYou, Group::Failed, Group::Working] {
        let n = counts.of(group);
        if n == 0 {
            continue;
        }
        if !out.is_empty() {
            out.push(Span::raw("  "));
        }
        out.push(group.state().sign());
        out.push(Span::raw(format!(" {n}")).dim());
    }
    out
}

/// The head: `every project`, then a count of the agents that need the
/// person, failed or work, across every project.
fn head(projects: &[Project], width: usize) -> Line<'static> {
    let total = |group| -> usize { projects.iter().map(|p| p.counts.of(group)).sum() };
    let mut spans = vec![Span::raw(" "), Span::raw("every project").bold()];
    let mut used = 1 + "every project".width();
    for group in [Group::NeedsYou, Group::Failed, Group::Working] {
        let n = total(group);
        if n == 0 {
            continue;
        }
        let word = group.counted(n);
        let said = format!(" · {n} {word}");
        if used + said.width() > width {
            break;
        }
        used += said.width();
        spans.push(Span::raw(said).dim());
    }
    Line::from(spans)
}

/// `lines` one column in, as the page's rows are.
fn indented(lines: Vec<Line<'static>>) -> Vec<Line<'static>> {
    (lines.into_iter())
        .map(|mut line| {
            line.spans.insert(0, Span::raw(" "));
            line
        })
        .collect()
}

/// `state` as `waiting` says: the questions its agent has open, if it
/// waits on the person. One that waits needs the person; one that no
/// longer does is at rest. One held on a cause the person fixes stays
/// as it was read: the follow tells questions and calls, not causes.
fn told(state: &mut String, waiting: Option<usize>) {
    if state.starts_with(status::HELD) {
        return;
    }
    let needs = status::State::of(state.as_str()).group == Group::NeedsYou;
    match waiting {
        // A call held for the person says so itself.
        Some(open) if !needs || open > 0 => *state = status::NEEDS_YOU.to_owned(),
        None if needs => *state = status::IDLE.to_owned(),
        _ => {}
    }
}

/// A listed agent as `waiting` says ([`Project::told`]): None once it,
/// and every agent of its task, is at rest and not the lead, which the
/// pane does not list. `held` counts those held on a cause the person
/// fixes that `waiting` leaves out.
fn listed_told(
    mut agent: status::Listed,
    waiting: &HashMap<&str, usize>,
    moved: &mut Vec<(Group, Group)>,
    held: &mut usize,
) -> Option<status::Listed> {
    // A workflow's, drawn as it runs, says nothing of the person.
    if agent.run.is_some() {
        return Some(agent);
    }
    let mut rested = |agent: &mut status::Listed| {
        let open = waiting.get(agent.bot.as_str()).copied();
        if open.is_none() && agent.state.starts_with(status::HELD) {
            *held += 1;
        }
        told(&mut agent.state, open);
        let was = std::mem::replace(&mut agent.group, status::State::of(&agent.state).group);
        if was != agent.group {
            moved.push((was, agent.group));
        }
    };
    if agent.of == 0 {
        rested(&mut agent);
        return (agent.lead || agent.group < Group::Idle).then_some(agent);
    }
    // A task's: its row is its most pressing agent's.
    for one in &mut agent.agents {
        rested(one);
    }
    agent.agents.retain(|one| one.group < Group::Idle);
    let first = agent.agents.iter().min_by_key(|one| one.group)?;
    (agent.bot, agent.state, agent.group) = (first.bot.clone(), first.state.clone(), first.group);
    Some(agent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::{Modifier, Style};

    const NOW: u64 = 100 * IDLE_AFTER_MS;

    fn project(lead: &str, title: &str, folder: &str, counts: (usize, usize, usize)) -> Project {
        Project {
            lead: lead.into(),
            name: lead.trim_end_matches(".lead").into(),
            title: title.into(),
            folder: folder.into(),
            counts: Counts {
                needs_you: counts.0,
                failed: counts.1,
                working: counts.2,
                idle: 0,
                done: 0,
            },
            state: match counts {
                (n, _, _) if n > 0 => "needs you".into(),
                (_, n, _) if n > 0 => "failed".into(),
                (_, _, n) if n > 0 => "working".into(),
                _ => "idle".into(),
            },
            last: NOW,
            ..Default::default()
        }
    }

    /// The page as the screen shows it, marks and all, no styles.
    fn text(view: &mut View, width: usize) -> Vec<String> {
        (view.lines(width, 40, NOW).iter())
            .map(|line| line.to_string().trim_end().to_owned())
            .collect()
    }

    /// The Rulebook's screen: a superlead with two projects, a third
    /// outside it, four idle ones folded.
    fn rulebook() -> View {
        let mut books = project("books.lead", "Bookkeeping", "/h/books", (0, 0, 0));
        books.role = crate::project::LeadLabel::Superlead;
        let mut projects = vec![
            books,
            project("tally.lead", "Tally invoices", "/h/books/tally", (1, 0, 2)),
            project("ledger.lead", "Ledger import", "/h/books/ledger", (0, 0, 1)),
            project("site.lead", "Site redesign", "/h/site", (1, 0, 0)),
        ];
        for (i, name) in ["a", "b", "c", "d"].into_iter().enumerate() {
            let mut idle = project(
                &format!("{name}.lead"),
                "",
                &format!("/h/old/{name}"),
                (0, 0, 0),
            );
            idle.last = NOW - IDLE_AFTER_MS - i as u64;
            projects.push(idle);
        }
        let mut view = View::new("tally.lead");
        view.set(projects, NOW);
        view
    }

    /// An agent as the pane lists it.
    fn listed(bot: &str, state: &str) -> status::Listed {
        status::Listed {
            bot: bot.into(),
            name: bot.rsplit_once('.').map_or(bot, |(_, name)| name).into(),
            title: String::new(),
            state: state.into(),
            group: status::State::of(state).group,
            lead: bot.ends_with(".lead"),
            helpers: Vec::new(),
            run: None,
            of: 0,
            agents: Vec::new(),
        }
    }

    fn waiting(bot: &str, open: usize, helper: bool) -> Waiting {
        Waiting {
            bot: bot.into(),
            open,
            lead: "calc.lead".into(),
            helper,
        }
    }

    /// An idle task that asks since the rows were counted is listed in the
    /// pane, above the tasks that work, and leaves the idle count; a
    /// helper, which no group counted, is listed and leaves none.
    #[test]
    fn a_task_that_asks_since_the_rows_were_counted_is_listed_and_idle_no_more() {
        let mut calc = project("calc.lead", "Calculator", "/h/calc", (0, 0, 1));
        calc.counts.idle = 2;
        calc.agents = status::Agents {
            project: "Calculator".into(),
            counts: calc.counts,
            listed: vec![listed("calc.lead", "idle"), listed("calc.b", "working")],
        };
        let mut view = View::new("calc.lead");
        view.set(vec![calc], NOW);
        let base = view.projects.clone();
        let asks = [waiting("calc.a", 1, false), waiting("calc.b.h", 2, true)];
        view.told(&base, &asks, NOW);
        let row = &view.projects[0];
        assert_eq!(
            (row.counts.needs_you, row.counts.working, row.counts.idle),
            (3, 1, 1)
        );
        assert_eq!(row.agents.counts, row.counts);
        let pane: Vec<_> = (status::agents_drawn(&row.agents, None, 40).iter())
            .map(|(line, _)| line.to_string())
            .collect();
        assert_eq!(
            pane,
            [" ○ Calculator  lead", "   ? a", "   ? b.h", "   ● b"]
        );
        // Answered: as it was counted.
        view.told(&base, &[], NOW);
        assert_eq!(view.projects, base);
    }

    /// Rows kept from an earlier read show what the follow says waits on
    /// the person now: questions answered since count no more, in the
    /// row, the head, the pane's agents and a pin, and an agent the row
    /// lists that waits since shows so.
    #[test]
    fn kept_rows_count_only_the_questions_the_follow_says_are_open() {
        let mut calc = project("calc.lead", "Calculator", "/h/calc", (4, 0, 1));
        calc.agents = status::Agents {
            project: "Calculator".into(),
            counts: calc.counts,
            listed: vec![
                listed("calc.lead", "idle"),
                listed("calc.a0", "needs you"),
                listed("calc.a1", "needs you"),
                listed("calc.a2", "needs you"),
                listed("calc.b", "working"),
                listed("calc.k", "held: API key refused"),
            ],
        };
        calc.pinned = vec![Pin {
            bot: "calc.a0".into(),
            title: String::new(),
            state: "needs you".into(),
        }];
        let mut view = View::new("site.lead");
        view.set(
            vec![calc, project("site.lead", "Site", "/h/site", (0, 0, 0))],
            NOW,
        );
        let row = |view: &mut View| {
            (text(view, 70).into_iter())
                .filter(|line| line.contains("Calculator") || line.contains("every project"))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            row(&mut view),
            [
                " every project · 4 need you · 1 working",
                " ? Calculator  ? 4  ● 1"
            ]
        );
        let base = view.projects.clone();
        let calc = |bot: &str, open| waiting(bot, open, false);
        // a1 asked again, two open; the others answered; calc.b's call is
        // held for the person; calc.k is still held on its key, which the
        // follow does not tell.
        view.told(&base, &[calc("calc.a1", 2), calc("calc.b", 0)], NOW);
        assert_eq!(
            row(&mut view),
            [" every project · 4 need you", " ? Calculator  ? 4"]
        );
        let shown: Vec<_> = (view.projects[0].agents.listed.iter())
            .map(|agent| (agent.bot.as_str(), agent.group))
            .collect();
        assert_eq!(
            shown,
            [
                ("calc.lead", Group::Idle),
                ("calc.a1", Group::NeedsYou),
                ("calc.b", Group::NeedsYou),
                ("calc.k", Group::NeedsYou)
            ]
        );
        assert_eq!(view.projects[0].agents.counts.needs_you, 4);
        assert_eq!(
            view.projects[0].agents.listed[3].state,
            "held: API key refused"
        );
        assert_eq!(view.projects[0].pinned[0].state, "idle");
        // Every question answered, the call let go: only the held agent
        // needs the person, and the agents that waited are at rest until
        // a read says what they do.
        view.told(&base, &[], NOW);
        assert_eq!(
            row(&mut view),
            [
                " every project · 1 needs you · 1 working",
                " ? Calculator  ? 1  ● 1"
            ]
        );
        let shown: Vec<_> = (view.projects[0].agents.listed.iter())
            .map(|agent| agent.bot.as_str())
            .collect();
        assert_eq!(shown, ["calc.lead", "calc.b", "calc.k"]);
        // Told from what was counted each time, not from what was told
        // before: as the follow had it when counted, the rows are as
        // counted.
        let counted: Vec<_> = ["calc.a0", "calc.a1", "calc.a2"]
            .map(|bot| calc(bot, 1))
            .into();
        view.told(&base, &counted, NOW);
        assert_eq!(view.projects, base);
        // Counted once the held agent went on too: nothing waits.
        let mut gone = base.clone();
        gone[0].agents.listed.pop();
        view.told(&gone, &[], NOW);
        assert_eq!(
            row(&mut view),
            [" every project · 1 working", " ● Calculator  ● 1"]
        );
        assert_eq!(view.projects[0].state, "working");
        assert_eq!(view.projects[0].agents.listed.len(), 2);
    }

    #[test]
    fn a_superlead_with_two_projects_and_a_third_outside_it_draw_as_the_rulebook_has_them() {
        let mut view = rulebook();
        assert_eq!(
            text(&mut view, 70),
            [
                " projects   ↑↓ pick · enter open · ctrl+f find · esc close",
                "",
                " every project · 2 need you · 3 working",
                "",
                " ○ Bookkeeping  superlead",
                "   ● Ledger import         ● 1",
                "   ? Tally invoices        ? 1  ● 2",
                " ? Site redesign           ? 1",
                " ▸ 4 idle projects",
            ]
        );
        assert_eq!(view.picked().unwrap().lead, "tally.lead");
    }

    #[test]
    fn no_row_moves_when_an_agent_starts_or_ends_a_turn() {
        let mut view = rulebook();
        let before: Vec<Shown> = view.shown(NOW);
        // Ledger import's agent ends its turn and the site's starts one:
        // marks and counts change, the order does not, nor the pick.
        let mut projects = view.projects().to_vec();
        projects[2].counts.working = 0;
        projects[2].state = "idle".into();
        projects[3].counts.working = 3;
        projects[0].counts.failed = 1;
        projects[0].state = "failed".into();
        view.set(projects, NOW);
        assert_eq!(view.shown(NOW), before);
        assert_eq!(view.picked().unwrap().lead, "tally.lead");
        let drawn = text(&mut view, 70);
        assert_eq!(drawn[4], " ✗ Bookkeeping  superlead  ✗ 1");
        assert_eq!(drawn[5], "   ○ Ledger import");
    }

    #[test]
    fn the_keys_move_the_pick_go_in_and_come_out() {
        let mut view = rulebook();
        let key = |code| KeyEvent::from(code);
        // ↑ to Ledger, ← to the superlead that holds it, ← at the top
        // does nothing.
        assert_eq!(view.key(&key(KeyCode::Up), NOW), Act::Stay);
        assert_eq!(view.picked().unwrap().lead, "ledger.lead");
        view.key(&key(KeyCode::Left), NOW);
        assert_eq!(view.picked().unwrap().lead, "books.lead");
        view.key(&key(KeyCode::Left), NOW);
        assert_eq!(view.picked().unwrap().lead, "books.lead");
        // enter on another project goes to its lead; on this one closes.
        assert_eq!(
            view.key(&key(KeyCode::Enter), NOW),
            Act::Go("books.lead".into())
        );
        let mut view = rulebook();
        assert_eq!(view.key(&key(KeyCode::Right), NOW), Act::Close);
        // From one of its tasks' windows, its lead is gone to.
        let mut task = rulebook();
        task.window = "tally.readme".into();
        assert_eq!(
            task.key(&key(KeyCode::Right), NOW),
            Act::Go("tally.lead".into())
        );
        // → on the fold opens it, ← inside it folds it again.
        for _ in 0..3 {
            view.key(&key(KeyCode::Down), NOW);
        }
        assert_eq!(view.pick, Some(Pick::Fold(Fold::Idle)));
        view.key(&key(KeyCode::Right), NOW);
        assert!(text(&mut view, 70).contains(&" ▾ 4 idle projects".to_owned()));
        view.key(&key(KeyCode::Down), NOW);
        assert_eq!(view.picked().unwrap().lead, "a.lead");
        assert_eq!(text(&mut view, 70)[9], "   ○ a");
        view.key(&key(KeyCode::Left), NOW);
        assert_eq!(view.pick, Some(Pick::Fold(Fold::Idle)));
        assert_eq!(text(&mut view, 70).len(), 9);
        assert_eq!(view.key(&key(KeyCode::Tab), NOW), Act::Stay);
        assert_eq!(view.key(&key(KeyCode::Esc), NOW), Act::Close);
    }

    #[test]
    fn a_pasted_find_picks_the_first_match_and_the_wheel_lets_the_pick_out_of_view() {
        let mut view = rulebook();
        view.key(
            &KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
            NOW,
        );
        view.paste("Site", NOW);
        assert_eq!(view.picked().unwrap().lead, "site.lead");
        assert_eq!(
            view.key(&KeyEvent::from(KeyCode::Enter), NOW),
            Act::Go("site.lead".into())
        );
        // Four rows in view, the pick on the first: the wheel moves the
        // rows past it, and a key brings it back into view.
        let mut view = rulebook();
        view.key(&KeyEvent::from(KeyCode::Right), NOW);
        for _ in 0..3 {
            view.key(&KeyEvent::from(KeyCode::Up), NOW);
        }
        view.open.idle = true;
        assert_eq!(view.picked().unwrap().lead, "books.lead");
        let rows = |view: &mut View| -> Vec<String> {
            (view.lines(70, 8, NOW).iter())
                .map(|line| line.to_string().trim_end().to_owned())
                .collect()
        };
        assert_eq!(rows(&mut view)[4], " ○ Bookkeeping  superlead");
        view.scroll(true);
        assert_eq!(rows(&mut view)[4], " ? Site redesign           ? 1");
        view.key(&KeyEvent::from(KeyCode::Down), NOW);
        assert_eq!(rows(&mut view)[4], "   ● Ledger import         ● 1");
    }

    #[test]
    fn find_narrows_by_title_and_name_keeping_what_holds_a_match() {
        let mut view = rulebook();
        let before = view.picked().map(|project| project.lead.clone());
        let ctrl_f = KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL);
        view.key(&ctrl_f, NOW);
        for c in "ledg".chars() {
            view.key(&KeyEvent::from(KeyCode::Char(c)), NOW);
        }
        let drawn = text(&mut view, 70);
        assert_eq!(drawn[0], " projects   ↑↓ pick · enter open · esc cancel");
        // The row under the title is the field's, drawn over by the
        // window; the rows start where they do at rest.
        assert_eq!(drawn[1], "");
        assert_eq!(
            view.field(),
            Some(crate::find::Field::rows("ledg", 1, view.projects().len()))
        );
        assert_eq!(
            &drawn[4..],
            [
                " ○ Bookkeeping  superlead",
                "   ● Ledger import         ● 1"
            ]
        );
        // The pick moved to the first match, not the row that holds it;
        // esc drops the find first.
        assert_eq!(view.picked().unwrap().lead, "ledger.lead");
        assert_eq!(view.key(&KeyEvent::from(KeyCode::Esc), NOW), Act::Stay);
        assert_eq!(view.finding, None);
        // The pick as it was before the find.
        assert_eq!(view.picked().map(|project| project.lead.clone()), before);
        assert_eq!(view.key(&KeyEvent::from(KeyCode::Esc), NOW), Act::Close);
        // An idle project is found too.
        view.key(&ctrl_f, NOW);
        view.key(&KeyEvent::from(KeyCode::Char('d')), NOW);
        assert!(text(&mut view, 70).iter().any(|line| line == " ○ d"));
    }

    #[test]
    fn too_narrow_the_counts_go_then_the_title_is_cut_and_the_mark_stays() {
        let mut view = rulebook();
        let drawn = text(&mut view, 24);
        assert_eq!(drawn[6], "   ? Tally invoices");
        assert_eq!(drawn[4], " ○ Bookkeeping");
        let drawn = text(&mut view, 16);
        assert_eq!(drawn[6], "   ? Tally…");
        assert_eq!(drawn[4], " ○ Bookkeeping");
    }

    #[test]
    fn too_long_for_its_row_the_role_goes_then_the_counts_then_the_title_is_cut() {
        let mut view = rulebook();
        let mut projects = view.projects().to_vec();
        projects[0].counts.failed = 1;
        projects[0].state = "failed".into();
        view.set(projects, NOW);
        assert_eq!(text(&mut view, 30)[4], " ✗ Bookkeeping  superlead  ✗ 1");
        // The role gives way first, so the row still says what is wrong.
        let narrow = &text(&mut view, 29)[4];
        assert!(
            narrow.starts_with(" ✗ Bookkeeping  ") && narrow.ends_with("✗ 1"),
            "{narrow}"
        );
        assert!(!narrow.contains("superlead"));
        assert_eq!(text(&mut view, 18)[4], " ✗ Bookkeeping");
        assert_eq!(text(&mut view, 12)[4], " ✗ Bookkeep…");
    }

    #[test]
    fn another_lead_s_role_is_a_muted_word_after_its_name_never_inside_it() {
        let mut view = with_others("tally.lead");
        let key = |view: &mut View, code| view.key(&KeyEvent::from(code), NOW);
        for code in [KeyCode::Down, KeyCode::Down, KeyCode::Right] {
            key(&mut view, code);
        }
        for code in [KeyCode::Down, KeyCode::Down, KeyCode::Down, KeyCode::Right] {
            key(&mut view, code);
        }
        let lines = view.lines(70, 40, NOW);
        assert_eq!(
            lines[12].to_string().trim_end(),
            "     ○ books lead ops  superlead"
        );
        let spans = &lines[12].spans;
        assert_eq!(spans[2].content, "books lead ops");
        assert_eq!(spans[3].content, "  superlead");
        assert!(spans[3].style.add_modifier.contains(Modifier::DIM));
        // An ordinary lead says no role.
        assert_eq!(
            lines[9].to_string().trim_end(),
            "   ? site lead billing            ? 1"
        );
    }

    #[test]
    fn the_project_the_window_is_in_opens_the_fold_when_idle() {
        let mut view = rulebook();
        let mut projects = view.projects().to_vec();
        projects[1].last = 0;
        projects[1].counts = Counts {
            needs_you: 0,
            failed: 0,
            working: 0,
            idle: 0,
            done: 0,
        };
        let mut fresh = View::new("tally.lead");
        fresh.set(projects, NOW);
        assert_eq!(fresh.picked().unwrap().lead, "tally.lead");
        assert!(text(&mut fresh, 70).contains(&" ▾ 5 idle projects".to_owned()));
        view.read = true;
    }

    #[test]
    fn the_pick_waits_on_the_window_s_project_until_a_read_lists_it() {
        let mut projects = rulebook().projects().to_vec();
        projects[1].last = 0;
        projects[1].counts = Counts {
            needs_you: 0,
            failed: 0,
            working: 0,
            idle: 0,
            done: 0,
        };
        let here = projects.remove(1);
        // What another window kept, without this window's project: the
        // pick stays on it, though no row shows it yet.
        let mut view = View::new("tally.lead");
        view.set(projects.clone(), NOW);
        assert!(view.read);
        assert!(view.picked().is_none());
        // The read that lists it picks it, and opens the fold it is in.
        projects.insert(1, here);
        view.set(projects, NOW);
        assert_eq!(view.picked().unwrap().lead, "tally.lead");
        assert!(text(&mut view, 70).contains(&" ▾ 5 idle projects".to_owned()));
    }

    #[test]
    fn a_project_holding_one_that_had_a_turn_does_not_fold() {
        let mut view = rulebook();
        let mut projects = view.projects().to_vec();
        projects[0].last = 0;
        view.set(projects, NOW);
        assert!(text(&mut view, 70).contains(&" ○ Bookkeeping  superlead".to_owned()));
    }

    #[test]
    fn a_project_is_held_by_the_nearest_folder_it_is_inside_of() {
        let mut view = View::new("books.lead");
        view.set(
            vec![
                project("books.lead", "Books", "/h/books", (0, 0, 0)),
                project("booksy.lead", "Booksy", "/h/booksy", (0, 0, 0)),
                project("x.lead", "X", "/h/books/x", (0, 0, 0)),
                project("again.lead", "Again", "/h/books", (0, 0, 0)),
                project("root.lead", "Root", "/", (0, 0, 0)),
                project("deep.lead", "Deep", "/h/books/x/", (0, 0, 0)),
                project("books.review", "Review", "/h/books/y", (0, 0, 0)),
            ],
            NOW,
        );
        assert_eq!(
            view.holders(),
            [Some(4), Some(4), Some(3), Some(4), None, Some(2), None]
        );
    }

    /// The Rulebook's screen with three pinned: a task that needs the
    /// person, a lead that works and a task that is done.
    fn pinned() -> View {
        let mut view = rulebook();
        let mut projects = view.projects().to_vec();
        projects[1].pinned = vec![
            Pin {
                bot: "tally.readme".into(),
                title: "Check the README examples".into(),
                state: "needs you".into(),
            },
            Pin {
                bot: "tally.halves".into(),
                title: "Round half cents to even".into(),
                state: "done".into(),
            },
        ];
        projects[2].pinned = vec![Pin {
            bot: "ledger.lead".into(),
            title: String::new(),
            state: "working".into(),
        }];
        view.set_pins(
            vec![
                "tally.readme".into(),
                "ledger.lead".into(),
                "tally.halves".into(),
            ],
            NOW,
        );
        view.set(projects, NOW);
        view
    }

    fn key(view: &mut View, code: KeyCode) -> Act {
        view.key(&KeyEvent::from(code), NOW)
    }

    #[test]
    fn three_pinned_are_numbered_rows_under_a_muted_pinned_above_the_projects() {
        let mut view = pinned();
        assert_eq!(
            text(&mut view, 80),
            [
                " projects   ↑↓ pick · enter open · 1–3 open · p pin · ctrl+f find · esc close",
                "",
                " every project · 2 need you · 3 working",
                "",
                " Pinned",
                " 1 ? Check the README examples  tally.readme",
                " 2 ● Ledger import              ledger.lead",
                " 3 ✓ Round half cents to even   tally.halves",
                "",
                " ○ Bookkeeping  superlead",
                "   ● Ledger import         ● 1",
                "   ? Tally invoices        ? 1  ● 2",
                " ? Site redesign           ? 1",
                " ▸ 4 idle projects",
            ]
        );
        // The number in the text's own weight, the heading muted, the
        // name a link, as an agent's name is everywhere.
        let lines = view.lines(80, 40, NOW);
        let heading = &lines[4].spans[1];
        assert!(heading.style.add_modifier.contains(Modifier::DIM));
        let row = &lines[5];
        assert_eq!(row.spans[0].content, " 1 ");
        assert_eq!(row.spans[0].style, Style::default());
        let name = row.spans.last().unwrap();
        assert_eq!(name.content, "tally.readme");
        assert_eq!(name.style.fg, Some(Color::Blue));
        assert_eq!(
            view.links()[0],
            (5, 32..32 + "tally.readme".len(), "tally.readme".to_owned())
        );
        // The pick starts on the project the window is in.
        assert_eq!(view.picked().unwrap().lead, "tally.lead");
    }

    #[test]
    fn with_nothing_pinned_the_page_reads_as_it_did() {
        let mut bare = rulebook();
        let mut emptied = pinned();
        emptied.set_pins(Vec::new(), NOW);
        assert_eq!(text(&mut emptied, 70), text(&mut bare, 70));
        assert_eq!(emptied.picked().unwrap().lead, "tally.lead");
        // A number with nothing pinned does nothing.
        assert_eq!(key(&mut emptied, KeyCode::Char('1')), Act::Stay);
    }

    #[test]
    fn a_number_opens_its_agent_at_once_before_any_read() {
        let mut view = View::new("tally.lead");
        view.set_pins(vec!["shop.fix".into(), "tally.halves".into()], NOW);
        // Opened half a second ago: the sign shows.
        view.opened = Some(std::time::Instant::now() - crate::reading::SHOW_AFTER);
        let drawn = text(&mut view, 60);
        assert_eq!(
            &drawn[4..],
            [" Pinned", " 1 shop.fix", " 2 tally.halves", "", " reading…"]
        );
        assert_eq!(
            key(&mut view, KeyCode::Char('2')),
            Act::Go("tally.halves".into())
        );
        // Wherever the pick is; nothing past the last.
        assert_eq!(key(&mut view, KeyCode::Char('3')), Act::Stay);
        // On the agent the window is on, the page closes.
        let mut on = View::new("tally.lead").showing("shop.fix");
        on.set_pins(vec!["shop.fix".into()], NOW);
        assert_eq!(key(&mut on, KeyCode::Char('1')), Act::Close);
        // A keyboard that needs shift for a number is taken at its word.
        assert_eq!(
            view.key(&KeyEvent::new(KeyCode::Char('1'), KeyModifiers::SHIFT), NOW),
            Act::Go("shop.fix".into())
        );
    }

    #[test]
    fn up_from_the_first_project_goes_into_pinned_and_the_pane_follows() {
        let mut view = pinned();
        // From Tally invoices: Ledger, Bookkeeping, then the last pin.
        for _ in 0..3 {
            key(&mut view, KeyCode::Up);
        }
        assert_eq!(view.pick, Some(Pick::Pin("tally.halves".into())));
        assert_eq!(view.picked().unwrap().lead, "tally.lead");
        assert_eq!(
            text(&mut view, 80)[0],
            " projects   ↑↓ pick · enter open · 1–3 open · p unpin · ctrl+f find · esc close"
        );
        key(&mut view, KeyCode::Up);
        assert_eq!(view.picked().unwrap().lead, "ledger.lead");
        // ← there does nothing; → and enter go to its agent.
        assert_eq!(key(&mut view, KeyCode::Left), Act::Stay);
        assert_eq!(view.pick, Some(Pick::Pin("ledger.lead".into())));
        assert_eq!(
            key(&mut view, KeyCode::Right),
            Act::Go("ledger.lead".into())
        );
        assert_eq!(
            key(&mut view, KeyCode::Enter),
            Act::Go("ledger.lead".into())
        );
        // At the first pin, ↑ stays; ↓ from the last goes to the projects.
        key(&mut view, KeyCode::Up);
        key(&mut view, KeyCode::Up);
        assert_eq!(view.pick, Some(Pick::Pin("tally.readme".into())));
        for _ in 0..3 {
            key(&mut view, KeyCode::Down);
        }
        assert_eq!(view.picked().unwrap().lead, "books.lead");
    }

    #[test]
    fn p_pins_a_project_s_lead_and_unpins_a_pinned_row_the_rows_after_moving_up() {
        let mut view = pinned();
        // On Tally invoices: its lead.
        assert_eq!(
            key(&mut view, KeyCode::Char('p')),
            Act::Pin("tally.lead".into())
        );
        // On the second pin: that agent; unpinned, the third moves up
        // into its place and its number, and the pick stays there.
        for _ in 0..4 {
            key(&mut view, KeyCode::Up);
        }
        assert_eq!(
            key(&mut view, KeyCode::Char('p')),
            Act::Pin("ledger.lead".into())
        );
        let mut pins = view.pins().to_vec();
        crate::pinned::apply(
            &mut pins,
            &crate::pinned::Change::Unpin("ledger.lead".into()),
        );
        view.set_pins(pins, NOW);
        let drawn = text(&mut view, 80);
        assert_eq!(drawn[5], " 1 ? Check the README examples  tally.readme");
        assert_eq!(drawn[6], " 2 ✓ Round half cents to even   tally.halves");
        assert_eq!(drawn[7], "");
        assert_eq!(view.pick, Some(Pick::Pin("tally.halves".into())));
        assert_eq!(
            key(&mut view, KeyCode::Char('2')),
            Act::Go("tally.halves".into())
        );
        // The fold pins nothing.
        let mut view = pinned();
        for _ in 0..2 {
            key(&mut view, KeyCode::Down);
        }
        assert_eq!(view.pick, Some(Pick::Fold(Fold::Idle)));
        assert_eq!(key(&mut view, KeyCode::Char('p')), Act::Stay);
    }

    #[test]
    fn an_agent_s_turn_ending_moves_no_pinned_row_and_no_number() {
        let mut view = pinned();
        let before = text(&mut view, 80);
        let mut projects = view.projects().to_vec();
        projects[1].pinned[0].state = "idle".into();
        projects[2].pinned[0].state = "idle".into();
        view.set(projects, NOW);
        let after = text(&mut view, 80);
        assert_eq!(after[5], " 1 ○ Check the README examples  tally.readme");
        assert_eq!(after[6], " 2 ○ Ledger import              ledger.lead");
        assert_eq!(after[7], before[7]);
    }

    #[test]
    fn a_pin_not_there_keeps_its_row_muted_its_number_answered_and_p_clears_it() {
        let mut view = pinned();
        let mut projects = view.projects().to_vec();
        projects[1].pinned.pop();
        view.set(projects, NOW);
        view.set_gone(vec!["tally.halves".into()]);
        let lines = view.lines(80, 40, NOW);
        assert_eq!(lines[7].to_string(), " 3 tally.halves");
        let name = lines[7].spans.last().unwrap();
        assert!(name.style.add_modifier.contains(Modifier::DIM));
        assert_eq!(name.style.fg, None);
        assert_eq!(view.links().len(), 2);
        assert_eq!(
            key(&mut view, KeyCode::Char('3')),
            Act::Gone("tally.halves".into())
        );
        // ↑ to it, and p clears it.
        for _ in 0..3 {
            key(&mut view, KeyCode::Up);
        }
        assert_eq!(
            key(&mut view, KeyCode::Char('p')),
            Act::Pin("tally.halves".into())
        );
    }

    #[test]
    fn while_finding_a_number_is_typed_and_pinned_rows_narrow_by_title_and_name() {
        let mut view = pinned();
        view.key(
            &KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
            NOW,
        );
        assert_eq!(key(&mut view, KeyCode::Char('1')), Act::Stay);
        assert_eq!(view.finding.as_ref().unwrap().query, "1");
        key(&mut view, KeyCode::Backspace);
        for c in "half".chars() {
            key(&mut view, KeyCode::Char(c));
        }
        let drawn = text(&mut view, 80);
        assert_eq!(
            &drawn[4..],
            [" Pinned", " 3 ✓ Round half cents to even  tally.halves", "",]
        );
        // The pick goes to the first match; enter goes to it.
        assert_eq!(view.pick, Some(Pick::Pin("tally.halves".into())));
        assert_eq!(
            key(&mut view, KeyCode::Enter),
            Act::Go("tally.halves".into())
        );
        // By name too; with no pinned match the section is not drawn.
        key(&mut view, KeyCode::Esc);
        view.key(
            &KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
            NOW,
        );
        for c in "ledger.l".chars() {
            key(&mut view, KeyCode::Char(c));
        }
        assert_eq!(text(&mut view, 80)[5], " 2 ● Ledger import  ledger.lead");
        for c in "x".chars() {
            key(&mut view, KeyCode::Char(c));
        }
        assert_eq!(
            &text(&mut view, 80)[4..],
            [" nothing here matches ledger.lx"]
        );
    }

    #[test]
    fn on_a_short_screen_the_pinned_rows_and_the_projects_scroll_as_one() {
        let mut view = pinned();
        let short = |view: &mut View| -> Vec<String> {
            (view.lines(80, 9, NOW).iter())
                .map(|line| line.to_string().trim_end().to_owned())
                .collect()
        };
        // Five rows under the head: the pick goes down to the fold, which
        // is drawn, the pinned rows scrolled away above it.
        for _ in 0..12 {
            key(&mut view, KeyCode::Down);
        }
        let drawn = short(&mut view);
        assert_eq!(drawn.len(), 9);
        assert_eq!(drawn.last().unwrap(), " ▸ 4 idle projects");
        assert!(!drawn.iter().any(|line| line.contains("Pinned")));
        // Back up to the first pin: it is drawn again.
        for _ in 0..12 {
            key(&mut view, KeyCode::Up);
        }
        let drawn = short(&mut view);
        assert_eq!(view.pick, Some(Pick::Pin("tally.readme".into())));
        assert!(drawn.contains(&" 1 ? Check the README examples  tally.readme".to_owned()));
    }

    #[test]
    fn too_narrow_the_name_goes_then_the_title_is_cut_the_number_and_mark_stay() {
        let mut view = pinned();
        let drawn = text(&mut view, 45);
        assert_eq!(drawn[5], " 1 ? Check the README examples  tally.readme");
        let drawn = text(&mut view, 44);
        assert_eq!(drawn[5], " 1 ? Check the README examples");
        assert_eq!(drawn[6], " 2 ● Ledger import             ledger.lead");
        let drawn = text(&mut view, 20);
        assert_eq!(drawn[5], " 1 ? Check the…");
        assert_eq!(drawn[6], " 2 ● Ledger import");
    }

    #[test]
    fn the_agent_the_window_is_on_is_bold_and_its_name_plain() {
        let mut view = pinned().showing("tally.readme");
        let lines = view.lines(80, 40, NOW);
        let row = &lines[5];
        assert!(row.spans[2].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(row.spans.last().unwrap().style.fg, None);
        assert_eq!(view.links().len(), 2);
        assert_eq!(key(&mut view, KeyCode::Char('1')), Act::Close);
    }

    /// The Rulebook's screen with three other leads of folders: two of
    /// the site's, one quiet for a week, and one of the books' in a
    /// folder inside the ledger's.
    fn with_others(here: &str) -> View {
        let mut projects = rulebook().projects().to_vec();
        let quiet = NOW - IDLE_AFTER_MS;
        for (lead, folder, counts, last) in [
            ("site.lead.billing", "/h/site", (1, 0, 0), NOW),
            ("site.lead.support", "/h/site", (0, 0, 1), NOW),
            ("books.lead.ops", "/h/books/ledger/ops", (0, 0, 0), quiet),
        ] {
            let mut other = project(lead, "", folder, counts);
            other.name = lead.replace('.', " ");
            other.last = last;
            // A lead of a superlead's folder is a superlead too.
            if lead.starts_with("books.") {
                other.role = crate::project::LeadLabel::Superlead;
            }
            projects.push(other);
        }
        let mut view = View::new(here);
        view.set(projects, NOW);
        view
    }

    #[test]
    fn other_leads_are_not_projects_and_fold_to_one_row_between_the_projects_and_the_idle_ones() {
        let mut view = with_others("tally.lead");
        assert_eq!(
            text(&mut view, 70),
            [
                " projects   ↑↓ pick · enter open · ctrl+f find · esc close",
                "",
                " every project · 3 need you · 4 working",
                "",
                " ○ Bookkeeping  superlead",
                "   ● Ledger import         ● 1",
                "   ? Tally invoices        ? 1  ● 2",
                " ? Site redesign           ? 1",
                " ▸ 3 other leads",
                " ▸ 4 idle projects",
            ]
        );
        // The same rows in whatever order the read lists them.
        let mut made = with_others("tally.lead");
        let mut projects = made.projects().to_vec();
        projects.reverse();
        made.set(projects, NOW);
        assert_eq!(text(&mut made, 70), text(&mut view, 70));
    }

    #[test]
    fn the_other_leads_open_and_fold_with_the_idle_fold_s_keys_their_quiet_ones_folded_inside() {
        let mut view = with_others("tally.lead");
        let key = |view: &mut View, code| view.key(&KeyEvent::from(code), NOW);
        for _ in 0..2 {
            key(&mut view, KeyCode::Down);
        }
        assert_eq!(view.pick, Some(Pick::Fold(Fold::Others)));
        key(&mut view, KeyCode::Right);
        let drawn = text(&mut view, 70);
        assert_eq!(
            &drawn[8..],
            [
                " ▾ 3 other leads",
                "   ? site lead billing     ? 1",
                "   ● site lead support     ● 1",
                "   ▸ 1 idle lead",
                " ▸ 4 idle projects",
            ]
        );
        // enter on one goes to it; the pane shows its agents.
        key(&mut view, KeyCode::Down);
        assert_eq!(view.picked().unwrap().lead, "site.lead.billing");
        assert_eq!(
            key(&mut view, KeyCode::Enter),
            Act::Go("site.lead.billing".into())
        );
        // → on the quiet ones' fold opens it, inside the section.
        for _ in 0..2 {
            key(&mut view, KeyCode::Down);
        }
        assert_eq!(view.pick, Some(Pick::Fold(Fold::OthersIdle)));
        key(&mut view, KeyCode::Right);
        let drawn = text(&mut view, 70);
        assert_eq!(drawn[11], "   ▾ 1 idle lead");
        assert_eq!(drawn[12], "     ○ books lead ops  superlead");
        assert_eq!(drawn[13], " ▸ 4 idle projects");
        // ← inside folds the quiet ones, ← again the section, the pick
        // on each fold's row in turn.
        key(&mut view, KeyCode::Down);
        assert_eq!(view.picked().unwrap().lead, "books.lead.ops");
        key(&mut view, KeyCode::Left);
        assert_eq!(view.pick, Some(Pick::Fold(Fold::OthersIdle)));
        assert_eq!(text(&mut view, 70)[11], "   ▸ 1 idle lead");
        key(&mut view, KeyCode::Left);
        assert_eq!(view.pick, Some(Pick::Fold(Fold::Others)));
        assert_eq!(text(&mut view, 70).len(), 10);
        // enter on an open fold folds it, as on the idle projects'.
        key(&mut view, KeyCode::Enter);
        assert_eq!(text(&mut view, 70)[8], " ▾ 3 other leads");
        key(&mut view, KeyCode::Enter);
        assert_eq!(text(&mut view, 70)[8], " ▸ 3 other leads");
        // The idle projects' fold is the last row, as before.
        key(&mut view, KeyCode::Down);
        assert_eq!(view.pick, Some(Pick::Fold(Fold::Idle)));
    }

    #[test]
    fn another_lead_the_window_is_on_opens_the_folds_it_is_in() {
        let mut view = with_others("site.lead.support");
        assert_eq!(view.picked().unwrap().lead, "site.lead.support");
        let drawn = text(&mut view, 70);
        assert_eq!(drawn[8], " ▾ 3 other leads");
        assert_eq!(drawn[10], "   ● site lead support     ● 1");
        assert_eq!(drawn[11], "   ▸ 1 idle lead");
        let mut view = with_others("books.lead.ops");
        assert_eq!(view.picked().unwrap().lead, "books.lead.ops");
        let drawn = text(&mut view, 70);
        assert_eq!(drawn[11], "   ▾ 1 idle lead");
        assert_eq!(drawn[12], "     ○ books lead ops  superlead");
        // It is bold, as the project the window is in is.
        let lines = view.lines(70, 40, NOW);
        let bold = lines[12].spans[2].style.add_modifier;
        assert!(bold.contains(Modifier::BOLD));
    }

    #[test]
    fn find_finds_other_leads_under_their_fold_standing_open() {
        let mut view = with_others("tally.lead");
        view.key(
            &KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
            NOW,
        );
        view.paste("site", NOW);
        assert_eq!(
            &text(&mut view, 70)[4..],
            [
                " ? Site redesign        ? 1",
                " ▾ 2 other leads",
                "   ? site lead billing  ? 1",
                "   ● site lead support  ● 1",
            ]
        );
        assert_eq!(view.picked().unwrap().lead, "site.lead");
        view.key(&KeyEvent::from(KeyCode::Esc), NOW);
        // A quiet one is found too, and keys on the fold move nothing.
        view.key(
            &KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
            NOW,
        );
        view.paste("ops", NOW);
        let drawn = text(&mut view, 70);
        assert_eq!(
            &drawn[4..],
            [" ▾ 1 other lead", "   ○ books lead ops  superlead"]
        );
        assert_eq!(view.picked().unwrap().lead, "books.lead.ops");
        view.key(&KeyEvent::from(KeyCode::Left), NOW);
        view.key(&KeyEvent::from(KeyCode::Up), NOW);
        assert_eq!(view.pick, Some(Pick::Fold(Fold::Others)));
        assert_eq!(view.key(&KeyEvent::from(KeyCode::Enter), NOW), Act::Stay);
        assert_eq!(text(&mut view, 70), drawn);
        // Dropped, the section is folded as it was.
        view.key(&KeyEvent::from(KeyCode::Esc), NOW);
        assert!(text(&mut view, 70).contains(&" ▸ 3 other leads".to_owned()));
    }

    #[test]
    fn another_lead_inside_a_project_s_folder_neither_hangs_under_it_nor_keeps_it_awake() {
        let mut view = with_others("tally.lead");
        let mut projects = view.projects().to_vec();
        // The ledger's project quiet; the other lead in its folder works.
        projects[2].last = 0;
        projects[2].counts.working = 0;
        let ops = (projects.iter_mut())
            .find(|p| p.lead == "books.lead.ops")
            .unwrap();
        ops.last = NOW;
        view.set(projects, NOW);
        let drawn = text(&mut view, 70);
        assert!(!drawn.iter().any(|line| line.contains("Ledger import")));
        assert!(drawn.contains(&" ▸ 5 idle projects".to_owned()));
        assert!(drawn.contains(&" ▸ 3 other leads".to_owned()));
    }

    #[test]
    fn alt_n_s_order_has_the_projects_then_the_other_leads_then_the_idle_ones() {
        let view = with_others("tally.lead");
        let projects = view.projects().to_vec();
        assert_eq!(
            order(projects, NOW),
            [
                "books.lead",
                "ledger.lead",
                "tally.lead",
                "site.lead",
                "site.lead.billing",
                "site.lead.support",
                "books.lead.ops",
                "a.lead",
                "b.lead",
                "c.lead",
                "d.lead",
            ]
        );
    }
}
