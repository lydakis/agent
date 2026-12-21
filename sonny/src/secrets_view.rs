//! `/secrets`: the secrets the person gave agents ([`crate::secrets`]),
//! in the pane, laid out as `/memory` is. Grouped by project, the
//! window's own first, each under its bold name; past the first few
//! projects one muted row says how many more there are, and `enter` on it
//! lays them out. A row is a secret's label, who can read it (an agent,
//! or all of a project) and when it was saved: never its value, nor how
//! long it is. `x` removes the secret picked once `enter` confirms it;
//! `ctrl+f` finds. An agent that is done has none left to list: its own
//! go as it closes. The folder is small and on this machine, so it is
//! read as the view opens and again after a removal.
use std::path::PathBuf;
use std::time::SystemTime;

use crate::hint::{Enter, Esc, Keys};
use crate::reading::{self, Before};
use crate::secrets::{Saved, Scope};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    style::Stylize,
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

/// How many projects are laid out before the rest fold into one row.
const FIRST: usize = 3;

/// What a key did to the view.
#[derive(Debug, PartialEq)]
pub enum Key {
    Stay,
    Close,
}

/// Projects, each with its secrets by their place in those read.
type Groups = Vec<(String, Vec<usize>)>;

/// What the pick stands on: a secret, by its place in those read, or the
/// row of the projects folded away.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Pick {
    Row(usize),
    More,
}

/// `/secrets`, open.
pub struct View {
    /// Where the secrets are kept: none without a home.
    root: Option<PathBuf>,
    /// The window's project, laid out first.
    project: String,
    secrets: Vec<Saved>,
    /// Every project laid out, the fold opened.
    all: bool,
    pick: Option<Pick>,
    /// `ctrl+f`: what is typed narrows the rows by label, reader and
    /// project; the pick as it was, which `esc` puts back.
    finding: Option<crate::find::Find<Option<Pick>>>,
    /// The secret `x` asked to remove, until `enter` or `esc`.
    confirm: Option<usize>,
    /// The foot: what a removal did.
    notice: Option<String>,
    /// Bumped whenever the view's state changes, so [`View::fresh`] skips
    /// rebuilding the card on frames where nothing moved.
    changed: u64,
    drawn: Option<(usize, u64, u64)>,
}

impl View {
    /// Open on the secrets under `root`, in a window of `project`.
    pub fn open(root: Option<PathBuf>, project: String) -> Self {
        let mut view = Self {
            root,
            project,
            secrets: Vec::new(),
            all: false,
            pick: None,
            finding: None,
            confirm: None,
            notice: None,
            changed: 0,
            drawn: None,
        };
        view.read();
        view
    }

    fn read(&mut self) {
        self.secrets = self
            .root
            .as_deref()
            .map(crate::secrets::saved)
            .unwrap_or_default();
        self.changed = self.changed.wrapping_add(1);
        let items = self.items();
        if !self.pick.is_some_and(|pick| items.contains(&pick)) {
            self.pick = items.first().copied();
        }
    }

    /// Whether the card at `width` and `now` differs from the one last
    /// drawn: the times shown count on by the minute.
    pub fn fresh(&mut self, width: usize, now: SystemTime) -> bool {
        let minute = since(now, SystemTime::UNIX_EPOCH) / 60;
        let drawn = Some((width, self.changed, minute));
        let fresh = self.drawn != drawn;
        self.drawn = drawn;
        fresh
    }

    /// The project whose agents read `secret`.
    fn project_of(secret: &Saved) -> String {
        match secret.scope {
            Scope::Project => secret.owner.clone(),
            Scope::Agent => crate::served::project_of(&secret.owner),
        }
    }

    /// Who reads `secret`: an agent, by its name in its project, or all
    /// of a project.
    fn reader(secret: &Saved) -> String {
        match secret.scope {
            Scope::Project => format!("all of {}", secret.owner),
            Scope::Agent => crate::board_view::named(&secret.owner, &Self::project_of(secret)),
        }
    }

    /// Whether `secret` says what a find has typed.
    fn says(&self, secret: &Saved) -> bool {
        self.finding.as_ref().is_none_or(|find| {
            find.says(&secret.label)
                || find.says(&Self::reader(secret))
                || find.says(&Self::project_of(secret))
        })
    }

    /// The projects with a secret that shows, the window's first and the
    /// rest by name, each with its secrets by label.
    fn groups(&self) -> Groups {
        let mut groups: Groups = Vec::new();
        for (at, secret) in self.secrets.iter().enumerate() {
            if !self.says(secret) {
                continue;
            }
            let project = Self::project_of(secret);
            match groups.iter_mut().find(|(name, _)| *name == project) {
                Some((_, rows)) => rows.push(at),
                None => groups.push((project, vec![at])),
            }
        }
        groups.sort_by(|(a, _), (b, _)| (*a != self.project, a).cmp(&(*b != self.project, b)));
        for (_, rows) in &mut groups {
            rows.sort_by_key(|at| self.secrets[*at].label.to_lowercase());
        }
        groups
    }

    /// Whether every project is laid out: the fold opened, or a find
    /// typed, which searches them all.
    fn every(&self) -> bool {
        self.all || self.finding.as_ref().is_some_and(crate::find::Find::typed)
    }

    /// The projects laid out, and those folded into the last row.
    fn split(&self) -> (Groups, Groups) {
        let mut shown = self.groups();
        let folded = match self.every() || shown.len() <= FIRST {
            true => Vec::new(),
            false => shown.split_off(FIRST),
        };
        (shown, folded)
    }

    /// What the pick can stand on, in order.
    fn items(&self) -> Vec<Pick> {
        let (shown, folded) = self.split();
        let mut items: Vec<Pick> = (shown.into_iter())
            .flat_map(|(_, rows)| rows.into_iter().map(Pick::Row))
            .collect();
        if !folded.is_empty() {
            items.push(Pick::More);
        }
        items
    }

    /// Whether a find is under way.
    pub fn finding(&self) -> bool {
        self.finding.is_some()
    }

    /// The find field, while finding: how many secrets say what is typed,
    /// of how many.
    pub fn field(&self) -> Option<crate::find::Field> {
        let find = self.finding.as_ref()?;
        let left = self
            .secrets
            .iter()
            .filter(|secret| self.says(secret))
            .count();
        Some(crate::find::Field::rows(
            &find.query,
            left,
            self.secrets.len(),
        ))
    }

    /// Words pasted while finding, as if typed: whether a find took them.
    pub fn paste(&mut self, text: &str) -> bool {
        let Some(find) = self.finding.as_mut() else {
            return false;
        };
        find.paste(text);
        self.pick = self.items().first().copied();
        self.changed = self.changed.wrapping_add(1);
        true
    }

    pub fn key(&mut self, key: KeyEvent) -> Key {
        self.changed = self.changed.wrapping_add(1);
        self.notice = None;
        let held = (key.modifiers)
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
        if let Some(at) = self.confirm.take() {
            if key.code == KeyCode::Enter && !held {
                self.remove(at);
            }
            return Key::Stay;
        }
        if let Some(find) = &mut self.finding {
            match find.key(&key) {
                crate::find::Typed::Dropped => {
                    if let Some(find) = self.finding.take() {
                        self.pick = find.before;
                    }
                    return Key::Stay;
                }
                crate::find::Typed::Changed => {
                    self.pick = self.items().first().copied();
                    return Key::Stay;
                }
                crate::find::Typed::Held => return Key::Stay,
                crate::find::Typed::Other => {}
            }
        } else if crate::find::opens(&key) && !self.secrets.is_empty() {
            self.finding = Some(crate::find::Find::new(self.pick));
            return Key::Stay;
        }
        if held {
            return match key.code {
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => Key::Close,
                _ => Key::Stay,
            };
        }
        let items = self.items();
        let at = (self.pick).and_then(|pick| items.iter().position(|item| *item == pick));
        match key.code {
            KeyCode::Esc => return Key::Close,
            KeyCode::Up | KeyCode::Down => {
                let next = match (at, key.code == KeyCode::Down) {
                    (Some(at), true) => (at + 1).min(items.len().saturating_sub(1)),
                    (Some(at), false) => at.saturating_sub(1),
                    (None, _) => 0,
                };
                if let Some(next) = items.get(next) {
                    self.pick = Some(*next);
                }
            }
            KeyCode::Enter if self.pick == Some(Pick::More) => self.unfold(),
            KeyCode::Char('x') => {
                if let Some(Pick::Row(at)) = self.pick {
                    self.confirm = Some(at);
                }
            }
            _ => {}
        }
        Key::Stay
    }

    /// The folded projects laid out, the pick on the first of them.
    fn unfold(&mut self) {
        let first = self.split().1.first().map(|(_, rows)| Pick::Row(rows[0]));
        self.all = true;
        self.pick = first.or(self.pick);
    }

    /// The secret at `at` removed, and the folder read again.
    fn remove(&mut self, at: usize) {
        let (Some(root), Some(secret)) = (&self.root, self.secrets.get(at)) else {
            return;
        };
        let label = secret.label.clone();
        self.notice = Some(match crate::secrets::remove(root, secret) {
            Ok(()) => format!("removed {label}"),
            Err(error) => format!("could not remove {label}: {error}"),
        });
        // The pick moves to the row that takes the removed one's place.
        let items = self.items();
        let place = items.iter().position(|item| *item == Pick::Row(at));
        self.read();
        let items = self.items();
        if let Some(place) = place {
            self.pick = items.get(place.min(items.len().saturating_sub(1))).copied();
        }
    }

    /// A click on the row at `at` among those a click can pick, in order:
    /// a secret is picked, the folded projects are laid out.
    pub fn click(&mut self, at: usize) {
        self.changed = self.changed.wrapping_add(1);
        self.notice = None;
        self.confirm = None;
        match self.items().get(at).copied() {
            Some(Pick::More) => self.unfold(),
            Some(pick) => self.pick = Some(pick),
            None => {}
        }
    }

    /// A removal asked for given up, as the keys leave the pane.
    pub fn keep(&mut self) {
        if self.confirm.take().is_some() {
            self.notice = Some("not removed".into());
            self.changed = self.changed.wrapping_add(1);
        }
    }

    /// The line under the card: the removal to confirm, or what one did.
    pub fn footer(&self) -> Option<Line<'static>> {
        if let Some(secret) = self.confirm.and_then(|at| self.secrets.get(at)) {
            let why = match secret.scope {
                Scope::Agent => format!(
                    " {}'s commands can no longer read it.",
                    Self::reader(secret)
                ),
                Scope::Project => format!(" Agents in {} can no longer read it.", secret.owner),
            };
            return Some(Line::from(vec![
                Span::raw(format!("Remove {}?", secret.label)).bold(),
                Span::raw(why).dim(),
            ]));
        }
        self.notice.clone().map(Line::from)
    }

    /// What the keys do, as the pane's title says it.
    pub fn keys(&self) -> String {
        if self.confirm.is_some() {
            return (Keys::new().enter(Enter::Confirm("remove")))
                .esc(Esc::Cancel)
                .text();
        }
        if self.secrets.is_empty() {
            return Keys::new().esc(Esc::Close).text();
        }
        let mut keys = match self.items().len() {
            0 | 1 => Keys::new(),
            _ => Keys::new().pick(),
        };
        if self.pick == Some(Pick::More) {
            keys = keys.enter(Enter::Open);
        }
        if self.finding.is_some() {
            return keys.esc(Esc::Cancel).text();
        }
        keys = keys.find();
        if matches!(self.pick, Some(Pick::Row(_))) {
            keys = keys.key("x", "remove");
        }
        keys.esc(Esc::Close).text()
    }

    /// The card: its lines, the row the pick is on, and where each row a
    /// click picks starts, in [`View::click`]'s order.
    pub fn card(&self, width: usize, now: SystemTime) -> Card {
        let mut card = Card::default();
        if self.secrets.is_empty() {
            card.lines.extend(reading::lines(Before::Empty(
                "No secrets saved.",
                &["What you give an agent on its secret card is kept here."],
            )));
            return card;
        }
        let (shown, folded) = self.split();
        if shown.is_empty() && folded.is_empty() {
            let query = self.finding.as_ref().map_or("", |find| find.query.as_str());
            card.lines
                .push(Line::from(format!("nothing here matches {query}")).dim());
            return card;
        }
        for (group, (project, rows)) in shown.into_iter().enumerate() {
            if group > 0 {
                card.lines.push(Line::default());
            }
            card.lines.push(Line::from(Span::raw(project).bold()));
            for at in rows {
                let picked = self.pick == Some(Pick::Row(at));
                if picked {
                    card.at = card.lines.len();
                }
                card.starts.push(card.lines.len());
                card.lines
                    .extend(self.row(&self.secrets[at], width, picked, now));
            }
        }
        if !folded.is_empty() {
            let secrets: usize = folded.iter().map(|(_, rows)| rows.len()).sum();
            let projects = folded.len();
            let mut more = Line::from(format!(
                "{secrets} more in {projects} project{}",
                if projects == 1 { "" } else { "s" }
            ))
            .dim();
            if self.pick == Some(Pick::More) {
                card.at = card.lines.len() + 1;
                crate::list::pick(&mut more);
            }
            card.lines.push(Line::default());
            card.starts.push(card.lines.len());
            card.lines.push(more);
        }
        card
    }

    /// A secret's rows: its label, how many fields it has where more than
    /// one, then muted who reads it and how long ago it was saved; those
    /// go under the label where the row has no room for both.
    fn row(
        &self,
        secret: &Saved,
        width: usize,
        picked: bool,
        now: SystemTime,
    ) -> Vec<Line<'static>> {
        let mut facts = Vec::new();
        if secret.fields > 1 {
            facts.push(secret.fields.to_string());
        }
        facts.push(Self::reader(secret));
        if let Some(at) = secret.at {
            facts.push(format!(
                "{} ago",
                crate::board_view::age(since(now, at) as i64)
            ));
        }
        let facts = facts.join(" · ");
        let room = width.saturating_sub(3);
        let label = &secret.label;
        let mut lines = match "  ".width() + label.width() + " · ".width() + facts.width() < width
        {
            true => vec![Line::from(vec![
                Span::raw("  "),
                Span::raw(label.clone()),
                Span::raw(format!(" · {facts}")).dim(),
            ])],
            false => vec![
                Line::from(vec![
                    Span::raw("  "),
                    Span::raw(crate::transcript::cut(label, room)),
                ]),
                Line::from(vec![
                    Span::raw("    "),
                    Span::raw(crate::transcript::cut(&facts, room.saturating_sub(2))).dim(),
                ]),
            ],
        };
        if picked {
            lines.iter_mut().for_each(crate::list::pick);
        }
        lines
    }
}

/// Seconds from `then` to `now`, none where `then` is later.
fn since(now: SystemTime, then: SystemTime) -> u64 {
    now.duration_since(then).map_or(0, |gone| gone.as_secs())
}

/// `/secrets` laid out: its lines, the row the pick is on, and where each
/// row a click picks starts.
#[derive(Default)]
pub struct Card {
    pub lines: Vec<Line<'static>>,
    pub at: usize,
    pub starts: Vec<usize>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::{Field, Request};
    use std::time::Duration;

    fn temp(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("sonny-secrets-view-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// A made-up secret saved for `bot`, read by `scope`, with `fields`
    /// fields (none for one value).
    fn give(root: &Path, bot: &str, scope: Scope, label: &str, fields: &[&str]) {
        let request = Request {
            id: format!("{bot}/1"),
            label: label.to_owned(),
            reason: "made up".to_owned(),
            url: None,
            fields: (fields.iter())
                .map(|field| Field {
                    name: field.to_lowercase(),
                    label: (*field).to_owned(),
                })
                .collect(),
        };
        let values = vec!["made-up value".to_owned(); fields.len().max(1)];
        let dir = crate::secrets::place(root, bot, scope).unwrap();
        crate::secrets::save(&dir, &request, &values).unwrap();
    }

    fn text(line: &Line) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    /// The card's rows as text, without the space a pick ends with.
    fn texts(card: &Card) -> Vec<String> {
        (card.lines.iter())
            .map(|line| text(line).trim_end().to_owned())
            .collect()
    }

    fn press(view: &mut View, code: KeyCode) -> Key {
        view.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn later() -> SystemTime {
        SystemTime::now() + Duration::from_secs(3 * 86_400)
    }

    use std::path::Path;

    #[test]
    fn secrets_are_grouped_by_project_this_one_first_and_never_shown() {
        let root = temp("grouped");
        give(&root, "tally.halves", Scope::Agent, "Stripe test key", &[]);
        give(
            &root,
            "tally.halves",
            Scope::Project,
            "Registry sign-in",
            &["User", "Password"],
        );
        give(&root, "atlas.maps", Scope::Agent, "Maps key", &[]);
        let view = View::open(Some(root.clone()), "tally".to_owned());
        let card = view.card(100, later());
        let rows = texts(&card);
        assert_eq!(
            rows,
            [
                "tally",
                "  Registry sign-in · 2 · all of tally · 3d ago",
                "  Stripe test key · halves · 3d ago",
                "",
                "atlas",
                "  Maps key · maps · 3d ago",
            ],
        );
        assert!(
            card.lines[0].spans[0]
                .style
                .add_modifier
                .contains(ratatui::style::Modifier::BOLD)
        );
        assert!(rows.iter().all(|row| !row.contains("made-up value")));
        // The pick starts on the first secret.
        assert_eq!(card.at, 1);
        assert_eq!(view.keys(), "↑↓ pick · ctrl+f find · x remove · esc close");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn past_the_first_projects_one_muted_row_says_how_many_more() {
        let root = temp("more");
        for project in ["tally", "atlas", "birch", "cedar", "dune"] {
            give(&root, &format!("{project}.one"), Scope::Agent, "Key", &[]);
            give(
                &root,
                &format!("{project}.two"),
                Scope::Agent,
                "Other key",
                &[],
            );
        }
        let mut view = View::open(Some(root.clone()), "tally".to_owned());
        let rows = texts(&view.card(100, later()));
        assert_eq!(
            rows.iter()
                .filter(|row| !row.starts_with(' ') && !row.is_empty())
                .count(),
            4
        );
        assert_eq!(rows.last().unwrap(), "4 more in 2 projects");
        assert_eq!(rows[0], "tally");
        // The last row picked: enter lays the rest out.
        for _ in 0..10 {
            press(&mut view, KeyCode::Down);
        }
        assert!(view.keys().contains("enter open"), "{}", view.keys());
        press(&mut view, KeyCode::Enter);
        let rows = texts(&view.card(100, later()));
        assert!(
            rows.contains(&"dune".to_owned()) && !rows.iter().any(|row| row.contains("more in"))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn x_removes_the_picked_secret_once_enter_confirms() {
        let root = temp("remove");
        give(&root, "tally.halves", Scope::Agent, "Stripe test key", &[]);
        give(
            &root,
            "tally.halves",
            Scope::Project,
            "Registry sign-in",
            &["User", "Password"],
        );
        let mut view = View::open(Some(root.clone()), "tally".to_owned());
        press(&mut view, KeyCode::Down);
        press(&mut view, KeyCode::Char('x'));
        assert_eq!(
            view.footer().map(|line| text(&line)).as_deref(),
            Some("Remove Stripe test key? halves's commands can no longer read it."),
        );
        assert_eq!(view.keys(), "enter remove · esc cancel");
        // esc cancels: nothing removed, the view stays open.
        assert_eq!(press(&mut view, KeyCode::Esc), Key::Stay);
        assert_eq!(view.secrets.len(), 2);
        press(&mut view, KeyCode::Char('x'));
        press(&mut view, KeyCode::Enter);
        assert_eq!(
            view.footer().map(|line| text(&line)).as_deref(),
            Some("removed Stripe test key")
        );
        assert_eq!(crate::secrets::saved(&root).len(), 1);
        // A project's says who loses it.
        press(&mut view, KeyCode::Char('x'));
        assert_eq!(
            view.footer().map(|line| text(&line)).as_deref(),
            Some("Remove Registry sign-in? Agents in tally can no longer read it."),
        );
        press(&mut view, KeyCode::Enter);
        assert!(crate::secrets::saved(&root).is_empty());
        assert_eq!(texts(&view.card(100, later()))[0], "No secrets saved.");
        assert_eq!(press(&mut view, KeyCode::Esc), Key::Close);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ctrl_f_finds_by_label_reader_and_project() {
        let root = temp("find");
        give(&root, "tally.halves", Scope::Agent, "Stripe test key", &[]);
        give(&root, "atlas.maps", Scope::Agent, "Maps key", &[]);
        let mut view = View::open(Some(root.clone()), "tally".to_owned());
        view.key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
        assert!(view.finding());
        for c in "maps".chars() {
            press(&mut view, KeyCode::Char(c));
        }
        assert_eq!(
            texts(&view.card(100, later())),
            ["atlas", "  Maps key · maps · 3d ago"]
        );
        assert_eq!(view.field().unwrap().said, "1 of 2");
        press(&mut view, KeyCode::Esc);
        assert!(!view.finding());
        assert_eq!(texts(&view.card(100, later())).len(), 5);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_label_with_no_room_beside_it_has_who_reads_it_under_it() {
        let root = temp("narrow");
        give(
            &root,
            "tally.halves",
            Scope::Agent,
            "Mail relay password",
            &[],
        );
        let view = View::open(Some(root.clone()), "tally".to_owned());
        assert_eq!(
            texts(&view.card(36, later()))[1..],
            ["  Mail relay password", "    halves · 3d ago"]
        );
        assert_eq!(
            texts(&view.card(100, later()))[1],
            "  Mail relay password · halves · 3d ago"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
