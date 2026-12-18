//! A folder drawn as a tree in the pane, the way Pierre's Trees
//! (trees.software) draws one: folders first, a folder opened or closed
//! in place, a chain of folders that each hold only the next one on one
//! row, and what git says of each file at the row's end.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

use tokio::sync::{Semaphore, watch};

use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

/// The most entries a folder lists, and rows a tree draws, so a folder
/// of thousands stays quick.
const ENTRIES: usize = 500;
const ROWS: usize = 5000;

/// What git says of a path.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mark {
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
    Ignored,
}

impl Mark {
    /// Its letter and color, as Trees shows them; none for an ignored
    /// path, which reads dim instead.
    fn badge(self) -> Option<(&'static str, Color)> {
        Some(match self {
            Mark::Modified => ("M", Color::Yellow),
            Mark::Added => ("A", Color::Green),
            Mark::Deleted => ("D", Color::Red),
            Mark::Renamed => ("R", Color::Reset),
            Mark::Untracked => ("U", Color::Green),
            Mark::Ignored => return None,
        })
    }
}

// A slow git must leave room for directory reads. A superseded read
// drops its receiver, even when the worker is already in the filesystem.
static LISTS: Semaphore = Semaphore::const_new(2);
static STATUS: Semaphore = Semaphore::const_new(2);

type Read<T> = watch::Receiver<Option<Arc<T>>>;
type Lines = Vec<(Line<'static>, Option<String>)>;

fn beside<T: Send + Sync + 'static>(
    slots: &'static Semaphore,
    work: impl FnOnce() -> T + Send + 'static,
) -> Arc<Read<T>> {
    let (send, receive) = watch::channel(None);
    tokio::spawn(async move {
        let slot = tokio::select! {
            _ = send.closed() => return,
            permit = slots.acquire() => permit.expect("static semaphore"),
        };
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            if !send.is_closed() && send.send(Some(Arc::new(work()))).is_ok() {
                crate::drawing::ring();
            }
        });
    });
    Arc::new(receive)
}

// Only concurrent views of the exact same folder share a status read.
// Keep no completed status cache: reopening a folder asks git again.
fn status(root: &Path) -> Arc<Read<Status>> {
    type Pending = (PathBuf, Weak<Read<Status>>);
    static PENDING: Mutex<Vec<Pending>> = Mutex::new(Vec::new());
    let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    pending.retain(|(_, read)| read.strong_count() > 0);
    for (folder, read) in pending.iter() {
        if folder == root
            && let Some(read) = read.upgrade()
            && read.borrow().is_none()
        {
            return read;
        }
    }
    let folder = root.to_owned();
    let read = beside(&STATUS, move || Status::read(&folder));
    pending.push((root.to_owned(), Arc::downgrade(&read)));
    read
}

pub struct Tree {
    root: PathBuf,
    open: HashSet<PathBuf>,
    rows: Option<Arc<Vec<Row>>>,
    since: Instant,
    listing: Option<Arc<Read<Vec<Row>>>>,
    status: Arc<Status>,
    git: Option<Arc<Read<Status>>>,
}

enum Row {
    Entry {
        full: PathBuf,
        shown: String,
        guides: String,
        dir: bool,
        open: bool,
    },
    More(String),
}

impl Tree {
    pub fn new(root: &Path) -> Self {
        let mut tree = Self {
            root: root.to_owned(),
            open: HashSet::new(),
            rows: None,
            since: Instant::now(),
            listing: None,
            status: Arc::default(),
            git: Some(status(root)),
        };
        tree.read();
        tree
    }

    pub fn loading(&self) -> bool {
        self.rows.is_none()
    }

    #[cfg(test)]
    pub async fn settled(&self) {
        async fn wait<T>(read: &Option<Arc<Read<T>>>) {
            if let Some(read) = read {
                let mut receiver = (**read).clone();
                tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    receiver.wait_for(Option::is_some),
                )
                .await
                .expect("read in time")
                .expect("read arrived");
            }
        }
        wait(&self.listing).await;
        wait(&self.git).await;
    }

    fn read(&mut self) {
        let root = self.root.clone();
        let open = self.open.clone();
        self.listing = Some(beside(&LISTS, move || {
            let mut rows = Vec::new();
            folder(&root, "", &open, &mut rows);
            rows
        }));
    }

    /// A click names an entry of the tree we drew. No stat on the key path.
    pub fn toggle(&mut self, path: &Path) -> bool {
        if !self.rows.as_ref().is_some_and(|rows| {
            rows.iter()
                .any(|row| matches!(row, Row::Entry { full, dir: true, .. } if full == path))
        }) {
            return false;
        }
        if !self.open.remove(path) {
            self.open.insert(path.to_owned());
        }
        self.read();
        true
    }

    /// The newest listing and the one status read for this pane may arrive
    /// in either order. Marks apply to the current rows, never an old expansion.
    pub fn update(&mut self, width: usize) -> Option<Lines> {
        let mut changed = false;
        if let Some(rows) = take(&mut self.listing) {
            self.rows = Some(rows);
            changed = true;
        }
        if let Some(status) = take(&mut self.git) {
            changed |= !status.marks.is_empty() || status.unavailable;
            self.status = status;
        }
        if self.rows.is_none() {
            return Some(vec![(crate::reading::line(self.since), None)]);
        }
        changed.then(|| self.lines(width))
    }

    fn lines(&self, width: usize) -> Lines {
        let mut out = Vec::new();
        for row in self.rows.iter().flat_map(|rows| rows.iter()) {
            let (full, shown, guides, dir, open) = match row {
                Row::Entry {
                    full,
                    shown,
                    guides,
                    dir,
                    open,
                } => (full, shown, guides, *dir, *open),
                Row::More(note) => {
                    out.push((Line::from(note.clone()).dim(), None));
                    continue;
                }
            };
            let mark = self.status.mark(full);
            let ignored = mark == Some(Mark::Ignored);
            let name_style = match (ignored, mark.and_then(Mark::badge)) {
                (true, _) => Style::new().dim(),
                (false, Some((_, color))) if !dir => Style::new().fg(color),
                _ => Style::new(),
            };
            let mut spans = vec![Span::raw(" "), Span::raw(guides.clone()).dark_gray()];
            spans.push(match (dir, open) {
                (true, true) => Span::raw("▾ ").dark_gray(),
                (true, false) => Span::raw("▸ ").dark_gray(),
                (false, _) => Span::raw("  "),
            });
            spans.push(Span::styled(shown.clone(), name_style));
            if dir {
                spans.push(Span::styled("/", name_style.dim()));
            }
            // What git says, at the row's end: a file's letter, a dot on a
            // folder that holds a change.
            let badge = match (dir, mark.and_then(Mark::badge)) {
                (false, Some((letter, color))) => Some(Span::raw(letter).fg(color)),
                (true, Some((letter, color))) if !self.status.changed.contains(full) => {
                    Some(Span::raw(letter).fg(color))
                }
                (true, _) if self.status.changed.contains(full) => {
                    Some(Span::raw("•").fg(Color::Yellow))
                }
                _ => None,
            };
            if let Some(badge) = badge {
                let used: usize = spans.iter().map(|s| s.content.width()).sum();
                let gap = width.saturating_sub(used + 2).max(1);
                spans.push(Span::raw(" ".repeat(gap)));
                spans.push(badge);
            }
            out.push((Line::from(spans), crate::links::file_url(full)));
        }
        if out.is_empty() {
            out.push((Line::from(" an empty folder").dim(), None));
        }
        if self.status.unavailable {
            out.push((Line::from(" git status unavailable").dim(), None));
        }
        out
    }
}

fn take<T>(read: &mut Option<Arc<Read<T>>>) -> Option<Arc<T>> {
    let result = read.as_ref()?.borrow().clone()?;
    *read = None;
    Some(result)
}

fn folder(path: &Path, guides: &str, opened: &HashSet<PathBuf>, out: &mut Vec<Row>) {
    let entries = entries(path);
    let more = entries.len().saturating_sub(ENTRIES);
    for (dir, name) in entries.into_iter().take(ENTRIES) {
        if out.len() >= ROWS {
            return;
        }
        let mut full = path.join(&name);
        let mut shown = name;
        // A chain of folders that each hold only the next: one row.
        while dir && let [(true, only)] = &entries_of_one(&full)[..] {
            full.push(only);
            shown = format!("{shown}/{only}");
        }
        let open = dir && opened.contains(&full);
        out.push(Row::Entry {
            full: full.clone(),
            shown,
            guides: guides.to_owned(),
            dir,
            open,
        });
        if open {
            folder(&full, &format!("{guides}│ "), opened, out);
        }
    }
    if more > 0 {
        out.push(Row::More(format!(" {guides}  … {more} more")));
    }
}

#[derive(Default)]
struct Status {
    unavailable: bool,
    marks: HashMap<PathBuf, Mark>,
    changed: HashSet<PathBuf>,
}

impl Status {
    fn read(root: &Path) -> Self {
        let Some(marks) = git_marks(root) else {
            return Self {
                unavailable: true,
                ..Self::default()
            };
        };
        let mut changed = HashSet::new();
        for (path, mark) in &marks {
            if *mark == Mark::Ignored {
                continue;
            }
            for folder in path.ancestors().skip(1) {
                if !folder.starts_with(root) || !changed.insert(folder.to_path_buf()) {
                    break;
                }
            }
        }
        Self {
            marks,
            changed,
            unavailable: false,
        }
    }

    /// What git says of `path`, or of a folder it is in when git says it
    /// of the whole folder, as of one untracked or ignored.
    fn mark(&self, path: &Path) -> Option<Mark> {
        if let Some(mark) = self.marks.get(path) {
            return Some(*mark);
        }
        (path.ancestors().skip(1)).find_map(|folder| {
            (self.marks.get(folder).copied())
                .filter(|mark| matches!(mark, Mark::Untracked | Mark::Ignored))
        })
    }
}

/// A folder's entries, folders first, without `.git`.
fn entries(path: &Path) -> Vec<(bool, String)> {
    let Ok(read) = std::fs::read_dir(path) else {
        return Vec::new();
    };
    let mut entries: Vec<(bool, String)> = read
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().to_string_lossy().into_owned();
            // A link to a folder opens as one.
            let dir = std::fs::metadata(entry.path()).ok()?.is_dir();
            (name != ".git").then_some((dir, name))
        })
        .collect();
    entries.sort_by(|a, b| (!a.0, a.1.to_lowercase(), &a.1).cmp(&(!b.0, b.1.to_lowercase(), &b.1)));
    entries
}

/// A folder's entries when it holds no more than one, to see whether it
/// only leads on to another.
fn entries_of_one(path: &Path) -> Vec<(bool, String)> {
    let Ok(mut read) = std::fs::read_dir(path) else {
        return Vec::new();
    };
    let (Some(Ok(only)), None) = (read.next(), read.next()) else {
        return Vec::new();
    };
    let name = only.file_name().to_string_lossy().into_owned();
    let dir = std::fs::metadata(only.path()).is_ok_and(|m| m.is_dir());
    match name == ".git" {
        true => Vec::new(),
        false => vec![(dir, name)],
    }
}

/// What `git status` says of the paths under `root`, by their full path;
/// nothing outside a repository.
fn git_marks(root: &Path) -> Option<HashMap<PathBuf, Mark>> {
    let git = |args: &[&str]| {
        let out = agent_client::process::output(
            std::process::Command::new("git")
                .arg("-C")
                .arg(root)
                .args(args),
        )
        .ok()?;
        out.status.success().then_some(out.stdout)
    };
    let Some(top) = git(&["rev-parse", "--show-toplevel"]) else {
        return Some(HashMap::new());
    };
    let top = PathBuf::from(String::from_utf8_lossy(&top).trim_end_matches('\n'));
    // In a read-only sandbox: git runs the repository's fsmonitor and
    // filters to say what changed, which an agent may have written (#597).
    let status = crate::task::confined_bytes(
        root,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain",
            "-z",
            "--ignored=matching",
            "--",
            ".",
        ],
        &[],
    )
    .ok()?;
    Some(marks(&top, &status))
}

/// `git status --porcelain -z` read: each path, from the top of the
/// repository at `top`, with its mark.
fn marks(top: &Path, status: &[u8]) -> HashMap<PathBuf, Mark> {
    let mut marks = HashMap::new();
    let mut fields = status.split(|b| *b == 0).filter(|f| !f.is_empty());
    while let Some(field) = fields.next() {
        let Some((code, path)) = field.split_at_checked(3) else {
            continue;
        };
        let (x, y) = (code[0], code[1]);
        let mark = match (x, y) {
            (b'?', b'?') => Mark::Untracked,
            (b'!', b'!') => Mark::Ignored,
            (b'R', _) | (_, b'R') => Mark::Renamed,
            (b'D', _) | (_, b'D') => Mark::Deleted,
            (b'A', _) => Mark::Added,
            _ => Mark::Modified,
        };
        // A rename names where it came from after it.
        if matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C') {
            fields.next();
        }
        let path = String::from_utf8_lossy(path);
        marks.insert(top.join(path.trim_end_matches('/')), mark);
    }
    marks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[(Line<'static>, Option<String>)]) -> Vec<String> {
        lines
            .iter()
            .map(|(line, _)| {
                let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
                text.trim_end().to_owned()
            })
            .collect()
    }

    #[test]
    fn git_status_reads_as_each_paths_mark() {
        let top = Path::new("/w");
        let status = b" M src/a.rs\0?? new/\0!! target/\0R  b.rs\0old.rs\0A  c.rs\0 D d.rs\0";
        let marks = marks(top, status);
        assert_eq!(marks[Path::new("/w/src/a.rs")], Mark::Modified);
        assert_eq!(marks[Path::new("/w/new")], Mark::Untracked);
        assert_eq!(marks[Path::new("/w/target")], Mark::Ignored);
        assert_eq!(marks[Path::new("/w/b.rs")], Mark::Renamed);
        assert!(!marks.contains_key(Path::new("/w/old.rs")));
        assert_eq!(marks[Path::new("/w/c.rs")], Mark::Added);
        assert_eq!(marks[Path::new("/w/d.rs")], Mark::Deleted);
    }

    #[tokio::test]
    async fn a_folder_reads_as_a_tree_its_folders_opened_in_place() {
        let root = std::env::temp_dir().join(format!("sonny-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src/deep/er")).unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("src/deep/er/x.rs"), "").unwrap();
        std::fs::write(root.join("src/main.rs"), "").unwrap();
        std::fs::write(root.join("docs/a.md"), "").unwrap();
        std::fs::write(root.join("Cargo.toml"), "").unwrap();
        let mut tree = Tree::new(&root);
        tree.settled().await;
        let lines = tree.update(40).unwrap();
        assert_eq!(text(&lines), [" ▸ docs/", " ▸ src/", "   Cargo.toml"]);
        // A click on a folder's row opens it under its row.
        let src = crate::pane::file_url(lines[1].1.as_ref().unwrap())
            .unwrap()
            .0;
        assert!(tree.toggle(&src));
        tree.settled().await;
        let lines = tree.update(40).unwrap();
        assert_eq!(
            text(&lines),
            [
                " ▸ docs/",
                " ▾ src/",
                " │ ▸ deep/er/",
                " │   main.rs",
                "   Cargo.toml"
            ]
        );
        // The chain of folders opens as the one it shows.
        let deep = crate::pane::file_url(lines[2].1.as_ref().unwrap())
            .unwrap()
            .0;
        assert_eq!(deep, root.join("src/deep/er"));
        assert!(tree.toggle(&deep));
        tree.settled().await;
        assert_eq!(text(&tree.update(40).unwrap())[3], " │ │   x.rs");
        assert!(tree.toggle(&src));
        tree.settled().await;
        assert_eq!(text(&tree.update(40).unwrap()).len(), 3);
        // A file, or the root, is not opened in place.
        assert!(!tree.toggle(&root.join("Cargo.toml")));
        assert!(!tree.toggle(&root));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn only_simultaneous_reads_of_the_same_folder_share_git_status() {
        let root = std::env::temp_dir().join(format!("sonny-tree-shared-{}", std::process::id()));
        std::fs::create_dir_all(root.join("src")).unwrap();
        let tree = Tree::new(&root);
        // No yield between opens: both panes use the same in-flight request.
        let other = Tree::new(&root);
        assert!(Arc::ptr_eq(
            tree.git.as_ref().unwrap(),
            other.git.as_ref().unwrap()
        ));
        assert!(!Arc::ptr_eq(
            tree.git.as_ref().unwrap(),
            &status(&root.join("src"))
        ));
        other.settled().await;
        assert!(!Arc::ptr_eq(tree.git.as_ref().unwrap(), &status(&root)));
        tree.settled().await;
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_failed_status_before_the_listing_still_leaves_the_folder_browsable() {
        let root = std::env::temp_dir().join(format!("sonny-tree-failed-{}", std::process::id()));
        std::fs::create_dir_all(root.join("src")).unwrap();
        let mut tree = Tree::new(&root);
        let (_, failed) = watch::channel(Some(Arc::new(Status {
            unavailable: true,
            ..Status::default()
        })));
        tree.git = Some(Arc::new(failed));
        // The directory read hasn't started on this current-thread runtime yet.
        tree.update(40);
        assert!(tree.loading());
        tree.settled().await;
        assert_eq!(
            text(&tree.update(40).unwrap()),
            [" ▸ src/", " git status unavailable"]
        );
        assert!(tree.toggle(&root.join("src")));
        tree.settled().await;
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn what_git_says_shows_at_the_rows_end() {
        let root = std::env::temp_dir().join(format!("sonny-tree-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), "").unwrap();
        std::fs::write(root.join("b.rs"), "").unwrap();
        let mut tree = Tree::new(&root);
        tree.git = None;
        tree.settled().await;
        assert_eq!(text(&tree.update(20).unwrap()), [" ▸ src/", "   b.rs"]);
        // The second click supersedes the first, even before the first draws.
        let src = root.join("src");
        assert!(tree.toggle(&src));
        let old = Arc::downgrade(tree.listing.as_ref().unwrap());
        assert!(tree.toggle(&src));
        assert!(old.upgrade().is_none());
        tree.settled().await;
        assert_eq!(text(&tree.update(20).unwrap()), [" ▸ src/", "   b.rs"]);
        assert!(tree.toggle(&src));
        tree.settled().await;
        let (send, receive) = watch::channel(None);
        tree.git = Some(Arc::new(receive));
        assert_eq!(text(&tree.update(20).unwrap())[1], " │   a.rs");
        assert!(tree.update(20).is_none());
        send.send_replace(Some(Arc::new(Status {
            marks: marks(&root, b" M src/a.rs\0?? b.rs\0"),
            changed: HashSet::from([src]),
            unavailable: false,
        })));
        let lines = text(&tree.update(20).unwrap());
        assert_eq!(
            lines,
            [
                " ▾ src/           •",
                " │   a.rs         M",
                "   b.rs           U"
            ]
        );
        assert!(tree.toggle(&root.join("src")));
        tree.settled().await;
        assert_eq!(
            text(&tree.update(20).unwrap()),
            [" ▸ src/           •", "   b.rs           U"]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
