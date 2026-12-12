//! Pictures drawn beside the window's loop: a diagram, a formula, a page
//! or a picture file the cache does not have yet is drawn by one worker
//! thread, in the order asked, while the loop goes on taking keys. Where
//! it goes, a row says it is being drawn; once it is, the window is woken
//! and every such row whose picture is ready is drawn again in its place,
//! as is one pushed later from rows held meanwhile.
//! The same picture asked for again while it is drawn is drawn once.
//!
//! A row standing for a picture carries its own redraw key, and how to
//! draw its rows again is kept beside the picture in the cache's folder:
//! once both are kept, the worker holds nothing for this picture.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    hash::{Hash, Hasher},
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

use ratatui::{
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
};
use serde::{Deserialize, Serialize};

use crate::image::Drawn;

type Draw = Box<dyn FnOnce() -> Result<Drawn, String> + Send>;

/// How the rows of a picture are drawn again once it is ready: from the
/// cache, by what it was drawn from.
#[derive(Clone, Hash, Serialize, Deserialize)]
pub enum Redraw {
    /// A fence of `lang`.
    Fence {
        lang: String,
        source: String,
        width: usize,
    },
    /// An HTML page kept at `path`.
    Page { path: PathBuf, width: usize },
    /// A picture file, named by its description and where it was linked.
    File {
        path: PathBuf,
        width: usize,
        alt: String,
        src: String,
    },
    /// Nothing: whoever shows it draws it again from its file.
    Nothing,
    /// Rows as they are, for tests.
    #[cfg(test)]
    Rows(Vec<String>),
}

impl Redraw {
    /// Share the pixels, not the path a page opens or the words shown
    /// if a file fails to draw. The picture key already hashes a fence's
    /// language and source; don't hash a whole diagram again on the UI.
    fn key(&self, picture: u64) -> u64 {
        let mut hash = std::hash::DefaultHasher::new();
        picture.hash(&mut hash);
        match self {
            Redraw::Fence { width, .. } => width.hash(&mut hash),
            _ => self.hash(&mut hash),
        }
        hash.finish()
    }

    fn rows(&self) -> Vec<Line<'static>> {
        match self {
            Redraw::Fence {
                lang,
                source,
                width,
            } => crate::transcript::fence_picture(lang.clone(), source.clone(), *width),
            Redraw::Page { path, width } => {
                let source = std::fs::read_to_string(path).unwrap_or_default();
                crate::transcript::kept_page(path.clone(), &source, *width)
            }
            Redraw::File {
                path,
                width,
                alt,
                src,
            } => crate::transcript::picture_again(path, *width, alt, src),
            Redraw::Nothing => Vec::new(),
            #[cfg(test)]
            Redraw::Rows(rows) => rows.iter().map(|row| Line::from(row.clone())).collect(),
        }
    }
}

#[derive(Default)]
struct State {
    /// Each picture in flight, with the row recipes its worker hasn't
    /// picked up yet. An empty batch still owns the picture.
    running: HashMap<u64, Vec<(u64, Redraw)>>,
    jobs: VecDeque<(u64, Option<PathBuf>, Draw)>,
    worker: bool,
    /// Row keys stay pending across all batches until publication.
    pending: HashSet<u64>,
    /// Where there is no folder for pictures, or it could not be written:
    /// what was drawn, or why it could not be, so it is not tried again at
    /// each look (by picture); and how to draw its rows again (by row).
    done: HashMap<u64, Result<Drawn, String>>,
    unkept: HashMap<u64, Redraw>,
    /// The windows woken as a picture is ready.
    wake: Vec<Weak<tokio::sync::Notify>>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
static JOBS: Condvar = Condvar::new();
/// Counts the pictures made ready, so a window knows to look.
static LANDED: AtomicU64 = AtomicU64::new(0);

fn state() -> std::sync::MutexGuard<'static, Option<State>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// `woken` notified each time a picture is ready.
pub fn wake(woken: &Arc<tokio::sync::Notify>) {
    let mut state = state();
    let state = state.get_or_insert_with(State::default);
    state.wake.retain(|w| w.strong_count() > 0);
    state.wake.push(Arc::downgrade(woken));
}

/// The windows woken to draw again, as for a picture ready, for something
/// else made ready beside the loop.
pub fn ring() {
    let wake = {
        let mut state = state();
        let state = state.get_or_insert_with(State::default);
        state.wake.retain(|w| w.strong_count() > 0);
        (state.wake.iter())
            .filter_map(Weak::upgrade)
            .collect::<Vec<_>>()
    };
    for woken in wake {
        woken.notify_one();
    }
}

/// How many pictures were made ready so far.
pub fn landed() -> u64 {
    LANDED.load(Ordering::Acquire)
}

/// What was drawn of `key` and not kept in a file, or why it could not
/// be drawn.
pub fn take(key: u64) -> Option<Result<Drawn, String>> {
    state().as_ref()?.done.get(&key).cloned()
}

/// `draw` run beside the loop, kept in `path` once drawn, unless the
/// picture `key` is drawn already.
pub fn start(key: u64, path: Option<PathBuf>, draw: Draw) {
    let mut state = state();
    let state = state.get_or_insert_with(State::default);
    let std::collections::hash_map::Entry::Vacant(slot) = state.running.entry(key) else {
        return;
    };
    slot.insert(Vec::new());
    state.jobs.push_back((key, path, draw));
    if !std::mem::replace(&mut state.worker, true) {
        std::thread::Builder::new()
            .name("sonny-drawing".into())
            .spawn(work)
            .expect("a thread for drawing");
    }
    JOBS.notify_one();
}

fn redraw_path(drawn: &std::path::Path, row: u64) -> PathBuf {
    drawn.with_file_name(format!("{row:016x}.redraw"))
}

/// The worker: each picture in turn, kept, and the windows woken.
fn work() {
    loop {
        let (key, path, draw) = {
            let mut guard = state();
            loop {
                if let Some(job) = guard.as_mut().and_then(|s| s.jobs.pop_front()) {
                    break job;
                }
                guard = JOBS.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        };
        let drawn = std::panic::catch_unwind(std::panic::AssertUnwindSafe(draw))
            .unwrap_or_else(|_| Err("drawing it failed".into()));
        // Kept where every later look finds it; only what no file holds
        // waits here.
        let kept = match (&drawn, &path) {
            (Ok(drawn), Some(path)) => crate::cache::write(path, drawn).is_ok(),
            _ => false,
        };
        publish(key, (!kept).then_some(drawn), |row, redraw| {
            path.as_ref().is_some_and(|path| {
                serde_json::to_vec(redraw).is_ok_and(|bytes| {
                    crate::cache::write_whole(&redraw_path(path, row), &bytes).is_ok()
                })
            })
        });
    }
}

/// Keep accepting placeholders while writing. The last empty check,
/// publishing all fallbacks and retiring the picture are one transition:
/// a later caller either joined a batch or sees the finished drawing.
fn publish(
    key: u64,
    fallback: Option<Result<Drawn, String>>,
    mut save: impl FnMut(u64, &Redraw) -> bool,
) {
    let mut finished = Vec::new();
    loop {
        let mut guard = state();
        let state = guard.as_mut().expect("drawing worker");
        let batch = state.running.get_mut(&key).expect("picture in flight");
        if batch.is_empty() {
            for (row, unkept) in finished {
                state.pending.remove(&row);
                if let Some(redraw) = unkept {
                    state.unkept.insert(row, redraw);
                } else {
                    state.unkept.remove(&row);
                }
            }
            state.running.remove(&key);
            if let Some(drawn) = fallback {
                state.done.insert(key, drawn);
            }
            LANDED.fetch_add(1, Ordering::AcqRel);
            break;
        }
        let batch = std::mem::take(batch);
        drop(guard);
        for (row, redraw) in batch {
            finished.push((row, (!save(row, &redraw)).then_some(redraw)));
        }
    }
    ring();
}

/// The marks a row with redraw `key` wears: three empty spans,
/// never drawn, their underline colours the key, 24 bits at a time with
/// a check in the last, as a wrapped row's lead is marked
/// ([`crate::transcript::lead`]) in an indexed one.
fn marks(key: u64) -> [Span<'static>; 3] {
    let parts = [
        (key >> 40) as u32,
        (key >> 16) as u32 & 0xFF_FFFF,
        ((key as u32 & 0xFFFF) << 8) | CHECK,
    ];
    parts.map(|part| {
        let style = Style::new()
            .underline_color(Color::Rgb(
                (part >> 16) as u8,
                (part >> 8) as u8,
                part as u8,
            ))
            .add_modifier(Modifier::HIDDEN);
        Span::styled("", style)
    })
}

const CHECK: u32 = 0xD7;

fn marked(span: &Span) -> Option<u32> {
    match (span.content.is_empty(), span.style.underline_color) {
        (true, Some(Color::Rgb(r, g, b))) if span.style.add_modifier.contains(Modifier::HIDDEN) => {
            Some(u32::from_be_bytes([0, r, g, b]))
        }
        _ => None,
    }
}

/// Where `line`'s marks start, and the key they carry.
fn key_of(line: &Line) -> Option<(usize, u64)> {
    let at = line.spans.iter().position(|span| marked(span).is_some())?;
    let parts = line.spans.get(at..at + 3)?;
    let [a, b, c] = [&parts[0], &parts[1], &parts[2]].map(marked);
    let (a, b, c) = (a?, b?, c?);
    (c & 0xFF == CHECK).then_some((
        at,
        (u64::from(a) << 40) | (u64::from(b) << 16) | u64::from(c >> 8),
    ))
}

/// The row that stands where picture `key` goes while it is drawn, saying
/// so; `redraw` draws its rows once it is. Drawn already, its rows.
pub fn placeholder(key: u64, what: &str, redraw: Redraw) -> Vec<Line<'static>> {
    let row = redraw.key(key);
    {
        let mut guard = state();
        let state = guard.get_or_insert_with(State::default);
        // Drawn already, as it was asked for: its rows, unless whoever
        // shows it draws it again from its file, which a row standing
        // for it tells them to.
        if let Some(batch) = state.running.get_mut(&key) {
            if state.pending.insert(row) {
                batch.push((row, redraw));
            }
        } else if matches!(redraw, Redraw::Nothing) {
            // Its window looks again at its next pass.
            state.unkept.insert(row, redraw);
            LANDED.fetch_add(1, Ordering::AcqRel);
        } else {
            drop(guard);
            return redraw.rows();
        }
    }
    // Swapping the lead keeps the empty spans it starts with.
    let mut spans = marks(row).to_vec();
    spans.push(Span::raw("  "));
    spans.push(Span::raw(format!("drawing {what}…")).dim());
    vec![Line::from(spans)]
}

/// Whether `line` stands for a picture still to come.
pub fn waits(line: &Line) -> bool {
    line.spans.iter().any(|span| marked(span).is_some())
}

/// The rows in place of `line`, when it stands for a picture now ready:
/// what was before its words leads each of them.
pub fn ready(line: &Line<'static>) -> Option<Vec<Line<'static>>> {
    let (at, key) = key_of(line)?;
    let kept = {
        let state = state();
        let state = state.as_ref()?;
        if state.pending.contains(&key) {
            return None;
        }
        state.unkept.get(&key).cloned()
    };
    let redraw = kept.or_else(|| {
        let path = redraw_path(&crate::cache::path(key)?, key);
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    })?;
    // The lead: every span but the marks and the words, which end it.
    let lead = (line.spans.iter().enumerate())
        .filter(|(i, _)| !(at..at + 3).contains(i) && *i + 1 != line.spans.len())
        .map(|(_, span)| span.clone());
    let lead = Line::from(lead.collect::<Vec<_>>());
    let rows = redraw
        .rows()
        .into_iter()
        .map(|row| {
            let mut row = crate::transcript::relead(row, &lead);
            row.style = line.style.patch(row.style);
            row
        })
        .collect();
    Some(rows)
}

/// Every row of `rows` that stands for a picture now ready drawn in its
/// place; whether any was.
pub fn fill(rows: &mut Vec<Line<'static>>) -> bool {
    if !rows.iter().any(waits) {
        return false;
    }
    let mut out = Vec::with_capacity(rows.len());
    let mut any = false;
    for row in rows.drain(..) {
        match ready(&row) {
            Some(drawn) => {
                any = true;
                out.extend(drawn);
            }
            None => out.push(row),
        }
    }
    *rows = out;
    any
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn drawn(rows: u32) -> Drawn {
        Drawn {
            png: vec![1, 2, 3],
            cols: 4,
            rows,
            cut: false,
        }
    }

    fn until(what: impl Fn() -> bool) {
        let began = Instant::now();
        while !what() {
            assert!(began.elapsed() < Duration::from_secs(10), "never ready");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn until_done(key: u64) {
        until(|| {
            let guard = state();
            !guard.as_ref().unwrap().running.contains_key(&key)
        });
    }

    /// Picture `key` asked for, drawn once the sender sends.
    fn gated(key: u64, path: Option<PathBuf>) -> std::sync::mpsc::Sender<()> {
        let (go, gate) = std::sync::mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        start(
            key,
            path,
            Box::new(move || {
                let _ = gate.lock().unwrap().recv();
                Ok(drawn(2))
            }),
        );
        go
    }

    #[test]
    fn one_drawing_keeps_each_description_on_its_own_row() {
        let key = 0xD1A6_0011;
        let go = gated(key, None);
        let named = |name: &str| {
            placeholder(
                key,
                "the picture",
                Redraw::File {
                    path: PathBuf::new(),
                    width: 60,
                    alt: name.into(),
                    src: "missing.png".into(),
                },
            )
        };
        let mut rows = named("front");
        rows.extend(named("back"));
        go.send(()).unwrap();
        until(|| ready(&rows[0]).is_some());
        assert!(fill(&mut rows));
        assert!(rows[0].to_string().contains("front"));
        assert!(rows[1].to_string().contains("back"));
    }

    #[tokio::test]
    async fn sidecar_io_leaves_the_lock_free_and_publishes_late_rows_together() {
        // Drive the worker's publication step with a stalled, failing
        // writer. No other job should have to wait for its filesystem.
        let key = 0xD1A6_0012;
        state()
            .get_or_insert_with(State::default)
            .running
            .entry(key)
            .or_default();
        let ask = |name: &str| placeholder(key, "a page", Redraw::Rows(vec![name.into()]));
        let first = ask("  first");
        let (started, writing) = std::sync::mpsc::channel();
        let (go, gate) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut writes = 0;
            publish(key, Some(Ok(drawn(2))), |_, _| {
                writes += 1;
                if writes == 1 {
                    started.send(()).unwrap();
                    gate.recv_timeout(Duration::from_secs(10)).unwrap();
                }
                false
            });
            writes
        });
        writing.recv_timeout(Duration::from_secs(10)).unwrap();
        ring();
        assert!(take(key).is_none());
        let late = ask("  second");
        let again = ask("  first");
        assert!(ready(&first[0]).is_none());
        assert!(ready(&late[0]).is_none());
        let woken = Arc::new(tokio::sync::Notify::new());
        wake(&woken);
        let before = landed();
        go.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                woken.notified().await;
                if ready(&first[0]).is_some() {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(landed() > before);
        assert!(take(key).unwrap().is_ok());
        for (row, text) in [
            (&first, "  first"),
            (&late, "  second"),
            (&again, "  first"),
        ] {
            assert_eq!(ready(&row[0]).unwrap()[0].to_string(), text);
        }
        assert_eq!(ask("  after")[0].to_string(), "  after");
        assert_eq!(worker.join().unwrap(), 2);
    }

    #[test]
    fn a_drawn_picture_leaves_nothing_in_memory_and_its_rows_still_take_it() {
        let key = 0xD1A6_0000_0000_0006 ^ u64::from(std::process::id());
        let Some(path) = crate::cache::path(key) else {
            return;
        };
        let go = gated(key, Some(path.clone()));
        let held = placeholder(key, "the diagram", Redraw::Rows(vec!["  drawn".into()]));
        let (_, row) = key_of(&held[0]).unwrap();
        // Two identical HTML fences can share the pixels but their links
        // must still open the page each was saved to.
        let page = |name: &str| {
            let redraw = Redraw::Page {
                path: name.into(),
                width: 60,
            };
            key_of(&placeholder(key, "the page", redraw)[0]).unwrap().1
        };
        let pages = ["one.html", "two.html"].map(|name| (page(name), name));
        go.send(()).unwrap();
        until_done(key);
        {
            let state = state();
            let state = state.as_ref().unwrap();
            assert!(!state.pending.contains(&row));
            assert!(!state.unkept.contains_key(&row));
            assert!(!state.done.contains_key(&key));
        }
        // Long after, its row takes it from what the folder kept.
        let rows = ready(&held[0]).expect("ready");
        let text: Vec<String> = rows.iter().map(|r| r.to_string()).collect();
        assert_eq!(text, ["  drawn"]);
        for (id, name) in pages {
            let saved = redraw_path(&path, id);
            let bytes = std::fs::read(&saved).unwrap();
            let redraw: Redraw = serde_json::from_slice(&bytes).unwrap();
            let Redraw::Page { path, .. } = redraw else {
                panic!("expected the page that owns this link");
            };
            assert_eq!(path, std::path::Path::new(name));
            let _ = std::fs::remove_file(saved);
        }
        let _ = std::fs::remove_file(redraw_path(&path, row));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_row_carries_its_picture_s_whole_key() {
        for key in [0, 1, u64::MAX, 0xD1A6_0000_00AB_C003, 0x0123_4567_89AB_CDEF] {
            let mut spans = marks(key).to_vec();
            spans.push(Span::raw("  drawing…"));
            let line = Line::from(spans);
            assert!(waits(&line));
            assert_eq!(key_of(&line), Some((0, key)));
        }
    }

    #[test]
    fn the_same_picture_asked_twice_while_drawn_is_drawn_once() {
        let key = 0xD1A6_0001;
        let runs = Arc::new(AtomicU64::new(0));
        let (go, gate) = std::sync::mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let counted = runs.clone();
        start(
            key,
            None,
            Box::new(move || {
                counted.fetch_add(1, Ordering::SeqCst);
                let _ = gate.lock().unwrap().recv();
                Ok(drawn(2))
            }),
        );
        let again = runs.clone();
        start(
            key,
            None,
            Box::new(move || {
                again.fetch_add(1, Ordering::SeqCst);
                Ok(drawn(2))
            }),
        );
        go.send(()).unwrap();
        until_done(key);
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        // Kept for every look, as a file would keep it.
        for _ in 0..2 {
            assert!(take(key).is_some_and(|d| d.is_ok_and(|d| d.rows == 2)));
        }
    }

    #[test]
    fn a_row_waiting_on_a_picture_takes_its_rows_once_it_is_ready() {
        let key = 0xD1A6_0002;
        let (go, gate) = std::sync::mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        start(
            key,
            None,
            Box::new(move || {
                let _ = gate.lock().unwrap().recv();
                Err("no".into())
            }),
        );
        let mut rows = vec![Line::from("above")];
        let waiting = placeholder(
            key,
            "the diagram",
            Redraw::Rows(vec!["  first".into(), "  second".into()]),
        );
        // A lead in place of the row's own two columns, as a note's.
        rows.extend(
            waiting
                .into_iter()
                .map(|row| crate::transcript::relead(row, &Line::from("│ "))),
        );
        rows.push(Line::from("below"));
        let text = |rows: &[Line]| -> Vec<String> { rows.iter().map(|r| r.to_string()).collect() };
        assert_eq!(text(&rows), ["above", "│ drawing the diagram…", "below"]);
        // Still drawing: it stays.
        assert!(!fill(&mut rows));
        go.send(()).unwrap();
        until(|| ready(&rows[1]).is_some());
        assert!(fill(&mut rows));
        assert_eq!(text(&rows), ["above", "│ first", "│ second", "below"]);
    }

    #[test]
    fn pictures_whose_keys_end_alike_wait_in_rows_of_their_own() {
        // Two keys alike in their low 24 bits, still drawing.
        let (one, two) = (0xD1A6_0000_00AB_C003, 0x0000_0001_00AB_C003);
        let (go, gate) = std::sync::mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        start(
            one,
            None,
            Box::new(move || {
                let _ = gate.lock().unwrap().recv();
                Err("no".into())
            }),
        );
        start(two, None, Box::new(|| Err("no".into())));
        let mut rows = placeholder(one, "the diagram", Redraw::Rows(vec!["  one".into()]));
        rows.extend(placeholder(
            two,
            "the formula",
            Redraw::Rows(vec!["  two".into()]),
        ));
        go.send(()).unwrap();
        until(|| ready(&rows[0]).is_some() && ready(&rows[1]).is_some());
        assert!(fill(&mut rows));
        let text: Vec<String> = rows.iter().map(|r| r.to_string()).collect();
        assert_eq!(text, ["  one", "  two"]);
    }

    #[test]
    fn a_picture_in_a_run_of_tagged_rows_keeps_the_run_whole() {
        use crate::screen::{Mark, Screen, Tag};
        let key = 0xD1A6_0004;
        let go = gated(key, None);
        let mut lines = vec![Line::from("words")];
        lines.extend(placeholder(
            key,
            "the diagram",
            Redraw::Rows(vec!["  first".into(), "  second".into()]),
        ));
        lines.push(Line::from("more words"));
        let mut screen = Screen::default();
        let marks = (0..3).map(|at| (at, Mark::Tag(Tag::More(7)))).collect();
        screen.push_marked(lines, marks);
        screen.push_marked(vec![Line::from("end")], vec![(0, Mark::Tag(Tag::End(7)))]);
        go.send(()).unwrap();
        until_done(key);
        assert!(screen.fill_drawn());
        assert_eq!(
            screen.texts(),
            ["words", "  first", "  second", "more words", "end"]
        );
        assert_eq!(screen.count_tagged(Tag::More(7)), 4);
        assert_eq!(screen.count_tagged(Tag::End(7)), 1);
        assert!(!screen.waits());
    }

    #[test]
    fn a_picture_is_drawn_for_the_terminal_as_it_was_when_asked() {
        let asked = crate::term::drawn();
        let light = crate::term::light();
        let drawn = std::thread::spawn(move || crate::term::drawn_as(asked, crate::term::light))
            .join()
            .unwrap();
        assert_eq!(drawn, light);
    }

    #[test]
    fn rows_held_until_after_their_picture_is_ready_still_take_it() {
        use crate::screen::Screen;
        let key = 0xD1A6_0005;
        let go = gated(key, None);
        // Held elsewhere (a call's rows) while the picture is drawn.
        let held = placeholder(key, "the picture", Redraw::Rows(vec!["  drawn".into()]));
        go.send(()).unwrap();
        until_done(key);
        let mut screen = Screen::default();
        screen.push(held);
        assert!(screen.pushed_waiting());
        assert!(screen.fill_drawn());
        assert_eq!(screen.texts(), ["  drawn"]);
        assert!(!screen.pushed_waiting());
    }
}
