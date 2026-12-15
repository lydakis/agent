//! A window's catch-up line. Only a finished, drawn reply is a landmark:
//! not a turn, a stream, a tool call, a recent agent or a launch. Keep the
//! visit's line still while the person reads past it. The next visit starts
//! at the first reply after the last one actually shown in order.

use crate::screen::Screen;
use ratatui::{buffer::Buffer, layout::Rect, style::Style};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    },
};
use tokio::sync::{Notify, oneshot};

/// The most replies a gap holds that the window still places: one longer
/// than many pages already read is uncertain.
const GAP_REPLIES: usize = 1_600;

/// The daemon's physical store identity survives restarts, not a copied
/// or replaced store. A fork or an agent remade under the same name has
/// a different id even if its first history nodes are identical.
fn file(store: &Path, identity: Option<&str>, id: Option<i64>) -> Option<PathBuf> {
    let identity =
        identity.filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))?;
    let id = id.filter(|id| *id > 0)?;
    Some(crate::lookout::beside(store, ".read-positions").join(format!("{identity}-{id}")))
}

/// The line above the first unseen reply: a muted rule the conversation's
/// width with one lower-case word near its left end, `── new ───…`, so it
/// reads the same with or without color (the Rulebook's Conversation).
fn rule(width: u16) -> String {
    let mut rule = String::from("── new ");
    rule.extend(std::iter::repeat_n(
        '─',
        usize::from(width).saturating_sub(7),
    ));
    rule
}

/// Zero means a first visit, not a failed read.
fn read(file: &Path) -> io::Result<i64> {
    let opened = match File::open(file) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        other => other?,
    };
    let mut bytes = String::new();
    opened.take(21).read_to_string(&mut bytes)?;
    bytes
        .parse()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))
}

/// Multiple windows can finish in either order. Serialize only the
/// comparison and atomic replacement, never a frame or a history read.
fn advance(file: &Path, node: i64) -> io::Result<()> {
    let dir = file.parent().unwrap();
    crate::lookout::make_dir(dir)?;
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(".lock"))?;
    lock.lock()?;
    if read(file)? < node {
        agent_client::files::replace_mode(file, node.to_string().as_bytes(), 0o600)
            .map_err(io::Error::other)?;
    }
    Ok(())
}

#[derive(Default, Clone, Copy)]
struct Visit {
    through: i64,
    /// First reply after returning, fixed for the visit.
    line: Option<i64>,
    here: bool,
    /// A long reply can start and end on different screens.
    started: Option<i64>,
}

#[derive(Default)]
pub struct Tracker {
    file: Option<Arc<PathBuf>>,
    loading: Option<oneshot::Receiver<io::Result<i64>>>,
    writing: Arc<AtomicI64>,
    ready: bool,
    /// Node -> head tag, only for the replies already classified by the
    /// transcript renderer. Never read more history to find the boundary.
    replies: BTreeMap<i64, i64>,
    visit: Visit,
    // Staged by the main conversation only, committed after terminal flush.
    painted: Option<Visit>,
}

impl Tracker {
    pub fn open(store: &Path, identity: Option<&str>, id: Option<i64>, wake: &Arc<Notify>) -> Self {
        let mut tracker = Self {
            file: file(store, identity, id).map(Arc::new),
            ..Self::default()
        };
        tracker.refresh(wake);
        tracker
    }

    pub fn reconnect(
        &mut self,
        store: &Path,
        identity: Option<&str>,
        id: Option<i64>,
        wake: &Arc<Notify>,
    ) {
        if self.file.as_deref() != file(store, identity, id).as_ref() {
            // The screen can still hold rows from the old connection.
            // Don't transfer their cursor to this incarnation.
            *self = Self::default();
        } else {
            self.refresh(wake);
        }
    }

    pub fn refresh(&mut self, wake: &Arc<Notify>) {
        let Some(file) = self.file.clone() else {
            return;
        };
        let (send, receive) = oneshot::channel();
        self.loading = Some(receive);
        self.ready = false;
        self.visit.here = false;
        self.visit.started = None;
        let wake = wake.clone();
        tokio::task::spawn_blocking(move || {
            if send.send(read(&file)).is_ok() {
                wake.notify_one();
            }
        });
    }

    pub fn reply(&mut self, node: i64, head: i64) {
        if node <= 0 || (!self.ready && self.file.is_none()) || node < self.visit.through {
            return;
        }
        self.replies.insert(node, head);
        // An unresolved gap longer than many already-loaded pages is
        // uncertain. Withhold rather than evicting a skipped reply.
        if self.replies.len() > GAP_REPLIES {
            *self = Self::default();
        }
    }

    pub fn reset(&mut self) {
        self.replies.clear();
        self.visit = Visit {
            through: self.visit.through,
            ..Visit::default()
        };
    }

    pub fn uncertain(&mut self, node: i64) {
        self.replies.remove(&node);
    }

    pub fn paint(&mut self, screen: &Screen, buf: &mut Buffer, area: Rect, attended: bool) {
        if let Some(rx) = &mut self.loading {
            match rx.try_recv() {
                Ok(Ok(node)) => {
                    self.visit.through = self.visit.through.max(node);
                    self.ready = true;
                }
                Err(oneshot::error::TryRecvError::Empty) => return,
                _ => self.ready = false,
            }
            self.loading = None;
        }
        if !self.ready || area.is_empty() {
            return;
        }
        let mut visit = self.visit;
        if visit.through > 0 && !self.replies.contains_key(&visit.through) {
            return; // e.g. a cursor in an older, unloaded page
        }
        let mut next = self
            .replies
            .range((
                std::ops::Bound::Excluded(visit.through),
                std::ops::Bound::Unbounded,
            ))
            .peekable();
        if !visit.here {
            visit.line = next
                .peek()
                .filter(|_| visit.through > 0)
                .map(|(_, head)| **head);
        }
        if !attended {
            visit.started = None;
        }
        visit.here = attended && (screen.back() == 0 || visit.line.is_some());
        let first = visit.through == 0;
        if visit.line.is_none() && next.peek().is_none() {
            self.painted = Some(visit);
            return;
        }
        for (y, begins, ends) in screen.boundaries() {
            if begins.is_some() && begins == visit.line && y > area.y {
                // Draw in the existing gap only, never over text, a
                // timestamp or a link. No copied or wrapped row changes.
                let gap = Rect::new(area.x, y - 1, area.width, 1);
                if gap.positions().all(|at| buf[at].symbol() == " ") {
                    let style = Style::new().dim();
                    buf.set_stringn(area.x, y - 1, rule(area.width), area.width.into(), style);
                }
            }
            if !attended {
                continue;
            }
            if first {
                if let Some(node) = ends.filter(|n| self.replies.contains_key(n)) {
                    visit.through = node;
                }
            } else if let Some(&(&node, &head)) = next.peek() {
                if begins == Some(head) {
                    visit.started = Some(node);
                }
                if ends == Some(node) && visit.started == Some(node) {
                    visit.through = node;
                    visit.started = None;
                    next.next();
                }
            }
        }
        self.painted = Some(visit);
    }

    pub fn finish(&mut self, success: bool) {
        let Some(visit) = self.painted.take().filter(|_| success) else {
            self.visit.here = false;
            self.visit.started = None;
            return;
        };
        let previous = std::mem::replace(&mut self.visit, visit);
        if visit.through <= previous.through {
            return;
        }
        // Retain the anchor and later replies, never the whole history.
        while let Some(&node) = self.replies.keys().next() {
            if node >= visit.through {
                break;
            }
            self.replies.pop_first();
        }
        let Some(file) = self.file.clone() else {
            return;
        };
        if self.writing.swap(visit.through, Ordering::AcqRel) == 0 {
            let writing = self.writing.clone();
            tokio::task::spawn_blocking(move || {
                loop {
                    let node = writing.load(Ordering::Acquire);
                    let _ = advance(&file, node);
                    if writing
                        .compare_exchange(node, 0, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        break;
                    }
                }
            });
        }
    }

    #[cfg(test)]
    pub fn at(node: i64) -> Self {
        Self {
            ready: true,
            visit: Visit {
                through: node,
                ..Visit::default()
            },
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub fn through(&self) -> i64 {
        self.visit.through
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::{Mark, Tag};
    use ratatui::{style::Modifier, text::Line};

    fn draw(tracker: &mut Tracker, nodes: &[i64], active: bool, success: bool) -> String {
        let mut screen = Screen::default();
        for &node in nodes {
            screen.push(vec![Line::default(), Line::from(format!("• {node}"))]);
            screen.mark_last(Mark::Opens);
            screen.mark_last(Mark::Tag(Tag::End(node)));
        }
        let area = Rect::new(0, 0, 30, 12);
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);
        tracker.paint(&screen, &mut buf, area, active);
        tracker.finish(success);
        buf.content.iter().map(|c| c.symbol()).collect()
    }

    #[test]
    fn no_anchor_no_guess_and_a_failed_frame_cannot_consume_a_reply() {
        let mut window = Tracker::at(10);
        window.reply(30, 30);
        assert!(!draw(&mut window, &[30], true, true).contains("── new ─"));
        assert_eq!(window.through(), 10);
        window.reply(10, 10);
        window.reply(24, 24);
        assert!(draw(&mut window, &[10, 24, 30], true, false).contains("── new ─"));
        assert_eq!(window.through(), 10);
        assert!(!draw(&mut window, &[30], true, true).contains("── new ─"));
        assert_eq!(window.through(), 10);
        assert!(draw(&mut window, &[24, 30], true, true).contains("── new ─"));
        assert_eq!(window.through(), 30);
    }

    #[test]
    fn the_line_is_a_muted_rule_with_one_word_as_wide_as_the_text() {
        let mut window = Tracker::at(10);
        window.reply(10, 10);
        window.reply(24, 24);
        let mut screen = Screen::default();
        for node in [10, 24] {
            screen.push(vec![Line::default(), Line::from(format!("• {node}"))]);
            screen.mark_last(Mark::Opens);
            screen.mark_last(Mark::Tag(Tag::End(node)));
        }
        let area = Rect::new(0, 0, 20, 6);
        let mut buf = Buffer::empty(area);
        screen.render(area, &mut buf, |_| None);
        window.paint(&screen, &mut buf, area, true);
        let rows: Vec<String> = (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect())
            .collect();
        let at = rows.iter().position(|row| row.starts_with("• 24")).unwrap();
        assert_eq!(rows[at - 1], "── new ─────────────");
        assert!((0..area.width).all(|x| buf[(x, at as u16 - 1)].modifier == Modifier::DIM));
        assert_eq!(rule(7), "── new ");
    }

    #[test]
    fn a_reply_that_came_while_scrolled_up_gets_the_line_when_reached() {
        let push = |screen: &mut Screen, node: i64| {
            screen.push(vec![Line::default(), Line::from(format!("• {node}"))]);
            screen.mark_last(Mark::Opens);
            screen.mark_last(Mark::Tag(Tag::End(node)));
        };
        let area = Rect::new(0, 0, 30, 8);
        let paint = |window: &mut Tracker, screen: &mut Screen| {
            let mut buf = Buffer::empty(area);
            screen.render(area, &mut buf, |_| None);
            window.paint(screen, &mut buf, area, true);
            window.finish(true);
            buf.content.iter().map(|c| c.symbol()).collect::<String>()
        };
        let mut window = Tracker::at(16);
        let mut screen = Screen::default();
        for node in [2, 4, 6, 8, 10, 12, 14, 16] {
            window.reply(node, node);
            push(&mut screen, node);
        }
        // Read to the bottom: nothing left unseen, no line.
        assert!(!paint(&mut window, &mut screen).contains("new"));
        assert_eq!(window.through(), 16);
        // Up to read an older reply; one comes in below, out of view.
        screen.scroll(4);
        paint(&mut window, &mut screen);
        window.reply(18, 18);
        push(&mut screen, 18);
        assert!(!paint(&mut window, &mut screen).contains("• 18"));
        assert_eq!(window.through(), 16);
        // Back down: the line stands above it, and stays while it is read.
        screen.latest();
        let shown = paint(&mut window, &mut screen);
        assert!(
            shown.contains("── new ─") && shown.contains("• 18"),
            "{shown}"
        );
        assert_eq!(window.through(), 18);
        assert!(paint(&mut window, &mut screen).contains("── new ─"));
    }

    #[test]
    fn a_reply_taller_than_the_view_is_read_once_its_last_row_shows() {
        let mut window = Tracker::at(10);
        window.reply(10, 10);
        window.reply(24, 24);
        let mut screen = Screen::default();
        screen.push(vec![Line::default(), Line::from("• 10")]);
        screen.mark_last(Mark::Opens);
        screen.mark_last(Mark::Tag(Tag::End(10)));
        let long = format!("• 24 {}", "word ".repeat(30));
        screen.push(vec![Line::default(), Line::from(long)]);
        screen.mark_last(Mark::Opens);
        screen.mark_last(Mark::Tag(Tag::End(24)));
        let area = Rect::new(0, 0, 20, 6);
        let paint = |window: &mut Tracker, screen: &mut Screen| {
            let mut buf = Buffer::empty(area);
            screen.render(area, &mut buf, |_| None);
            window.paint(screen, &mut buf, area, true);
            window.finish(true);
            buf.content.iter().map(|c| c.symbol()).collect::<String>()
        };
        // Its end shows but its opening was never seen: not read yet.
        assert!(!paint(&mut window, &mut screen).contains("• 24"));
        assert_eq!(window.through(), 10);
        // Up to its opening, then down to its end, which is all that shows.
        screen.scroll(isize::MAX);
        assert!(paint(&mut window, &mut screen).contains("• 24"));
        assert_eq!(window.through(), 10);
        screen.latest();
        assert!(!paint(&mut window, &mut screen).contains("• 24"));
        assert_eq!(window.through(), 24);
    }

    #[tokio::test]
    async fn the_cursor_survives_switches_but_never_crosses_an_identity_or_fork() {
        let (fixture, home) = crate::testing::fixture();
        let store = home.join("store");
        let identity = "a".repeat(32);
        let other = "b".repeat(32);
        let path = file(&store, Some(&identity), Some(4)).unwrap();
        let wake = Arc::new(Notify::new());
        let mut window = Tracker::open(&store, Some(&identity), Some(4), &wake);
        wake.notified().await;
        window.reply(10, 10);
        assert!(!draw(&mut window, &[10], false, true).contains("── new ─"));
        assert!(!path.exists());
        assert!(!draw(&mut window, &[10], true, true).contains("── new ─"));
        assert_eq!(window.through(), 10);
        let writing = window.writing.clone();
        drop(window);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while writing.load(Ordering::Acquire) != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(read(&path).unwrap(), 10);
        let mut back = Tracker::open(&store, Some(&identity), Some(4), &wake);
        wake.notified().await;
        back.reply(10, 10);
        back.reply(20, 20);
        assert!(draw(&mut back, &[10, 20], false, true).contains("── new ─"));
        back.reconnect(&store, Some(&other), Some(4), &wake);
        assert!(!draw(&mut back, &[10, 20], true, true).contains("── new ─"));
        assert_eq!(
            read(&file(&store, Some(&other), Some(4)).unwrap()).unwrap(),
            0
        );
        assert_eq!(
            read(&file(&store, Some(&identity), Some(5)).unwrap()).unwrap(),
            0
        );
        assert!(file(&store, None, Some(4)).is_none());
        assert!(file(&store, Some(&identity), None).is_none());
        std::thread::scope(|scope| {
            for n in [41, 28, 35, 37] {
                let file = &path;
                scope.spawn(move || advance(file, n).unwrap());
            }
        });
        assert_eq!(read(&path).unwrap(), 41);
        std::fs::write(&path, b"invalid").unwrap();
        assert!(advance(&path, 70).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"invalid");
        crate::testing::cleaned(fixture, &home);
    }
}
