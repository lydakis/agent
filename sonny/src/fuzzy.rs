//! How every list Sonny narrows by typing finds its rows: the slash menu,
//! `/model` and `sonny setup`'s pickers. A row matches when the letters
//! typed are in its name in order, the first of them starting the name or
//! a word in it, as VS Code's command palette matches: `/cms` finds
//! `/commons`, and `/co` does not find `/background`. Rows rank in tiers
//! as Codex's mention popup and Claude Code's command search rank them:
//! the whole name, then a name it starts, then a word in the name it
//! starts, then the letters. Within a tier, what the person picked more
//! often and more lately comes first, then the tighter match, then the
//! list's own order.
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, Once};
use std::time::{Duration, Instant};

/// How well a name matches what was typed, best first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    Whole,
    Start,
    Word,
    Letters,
}

/// A name's match: its tier, how far apart its letters are, and where
/// they are, in the name's chars, for the list to show.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub tier: Tier,
    spread: usize,
    pub at: Vec<usize>,
}

/// Where a word starts in a name: after one of these, or at its start.
fn breaks(c: char) -> bool {
    matches!(c, '/' | '-' | '_' | '.' | ' ' | ':')
}

/// How `name` matches `typed`, ignoring case, if it does.
#[cfg(test)]
fn find(name: &str, typed: &str) -> Option<Found> {
    Query::new(typed).find(name)
}

/// What is typed, lowered once to match a whole list's names.
pub struct Query {
    text: String,
    chars: std::cell::OnceCell<Vec<char>>,
}

impl Query {
    pub fn new(typed: &str) -> Self {
        Self {
            text: typed.chars().flat_map(char::to_lowercase).collect(),
            chars: std::cell::OnceCell::new(),
        }
    }

    /// How `name` matches what is typed, ignoring case, if it does.
    pub fn find(&self, name: &str) -> Option<Found> {
        if self.text.is_empty() {
            return Some(Found {
                tier: Tier::Whole,
                spread: 0,
                at: Vec::new(),
            });
        }
        // ASCII byte positions already are the original character positions.
        // A lowercase name can be searched in place, without either table.
        if name.is_ascii() {
            let bytes = name.as_bytes();
            let folded;
            let lowered = if bytes.iter().any(u8::is_ascii_uppercase) {
                folded = bytes.to_ascii_lowercase();
                &folded[..]
            } else {
                bytes
            };
            return matched(lowered, self.text.as_bytes());
        }
        let typed = self.chars.get_or_init(|| self.text.chars().collect());
        unicode(name, typed)
    }

    /// Only the label is drawn with highlights. A better match in the
    /// detail supplies the rank but has no positions in the label.
    pub fn row(&self, name: &str, detail: &str) -> Option<Found> {
        let named = self.find(name);
        if detail.is_empty() || named.as_ref().is_some_and(|f| f.tier == Tier::Whole) {
            return named;
        }
        better(
            named,
            self.find(detail).map(|mut f| {
                f.at.clear();
                f
            }),
        )
    }
}

fn unicode(name: &str, typed: &[char]) -> Option<Found> {
    let count = name.chars().count();
    let mut lowered = Vec::with_capacity(count);
    lowered.extend(name.chars().flat_map(char::to_lowercase));
    let mut found = matched(&lowered, typed)?;
    // Only an expansion (such as İ to i plus a dot) changes character
    // positions. Walk the matched indices once, in order, to map them back.
    if lowered.len() != count {
        let mut places = found.at.iter_mut().peekable();
        let mut end = 0;
        for (at, c) in name.chars().enumerate() {
            end += c.to_lowercase().count();
            while places.peek().is_some_and(|place| **place < end) {
                *places.next().unwrap() = at;
            }
            if places.peek().is_none() {
                break;
            }
        }
        found.at.dedup();
    }
    Some(found)
}

/// The same word boundaries, tiers and tightest runs for bytes and chars.
/// Both sides are already lowercase and the query is nonempty.
fn matched<T: Copy + Eq + Into<char>>(lowered: &[T], typed: &[T]) -> Option<Found> {
    if typed.len() > lowered.len() {
        return None;
    }
    let starts = |at: usize| at == 0 || breaks(lowered[at - 1].into());
    let word = (0..lowered.len()).find(|&at| starts(at) && lowered[at..].starts_with(typed));
    if let Some(start) = word {
        let tier = match (start, lowered.len() == typed.len()) {
            (0, true) => Tier::Whole,
            (0, false) => Tier::Start,
            _ => Tier::Word,
        };
        let found: Vec<usize> = (start..start + typed.len()).collect();
        return Some(Found {
            tier,
            spread: 0,
            at: found,
        });
    }
    // The tightest run of the letters in order: from each word the first
    // letter starts, the nearest of each next one. A long name, as a
    // prompt sent before can be, is not scanned on from every start: each
    // run keeps only where it starts and where it is, the runs end in
    // order so one pass finds every run's next letter, and runs that reach
    // the same letter go on alike, so only the later, tighter one is kept.
    // That costs the name's length times the letters typed, in time, and
    // its starts in memory; the winner's letters are found again at the end.
    let mut runs: Vec<(usize, usize)> = (0..lowered.len())
        .filter(|&at| starts(at) && lowered[at] == typed[0])
        .map(|at| (at, at))
        .collect();
    for &c in &typed[1..] {
        if runs.is_empty() {
            return None;
        }
        let mut seen = Some(0);
        runs.retain_mut(|(_, last)| {
            let from = *last + 1;
            if seen.is_some_and(|at| at < from) {
                seen = (lowered[from..].iter().position(|&l| l == c)).map(|at| from + at);
            }
            seen.map(|at| *last = at).is_some()
        });
        runs.dedup_by(|later, earlier| {
            let same = later.1 == earlier.1;
            if same {
                *earlier = *later;
            }
            same
        });
    }
    let (start, _) = runs.into_iter().min_by_key(|(start, last)| last - start)?;
    let mut found = Vec::with_capacity(typed.len());
    found.push(start);
    for &c in &typed[1..] {
        let from = found[found.len() - 1] + 1;
        found.push(from + lowered[from..].iter().position(|&l| l == c)?);
    }
    Some(Found {
        tier: Tier::Letters,
        spread: found[found.len() - 1] - found[0] + 1 - typed.len(),
        at: found,
    })
}

/// The rows of `names` that match `typed`, best first, each with its place
/// among `names` and its match; `weight` is how much the person has picked
/// a row. With nothing typed, every row in the list's own order.
pub fn rank<'a>(
    names: impl IntoIterator<Item = &'a str>,
    typed: &str,
    weight: impl Fn(&str) -> f64,
) -> Vec<(usize, Found)> {
    let names: Vec<&str> = names.into_iter().collect();
    let query = Query::new(typed);
    let found = names.iter().map(|name| query.find(name));
    // Nothing typed keeps the list as it reads, so its places are learnt.
    order(found, |at| match typed.is_empty() {
        true => 0.0,
        false => weight(names[at]),
    })
}

/// The rows that matched, best first, from each row's match or none:
/// tier, then `weight`, then the tighter match, then the list's order.
pub fn order(
    found: impl IntoIterator<Item = Option<Found>>,
    weight: impl Fn(usize) -> f64,
) -> Vec<(usize, Found)> {
    let mut found: Vec<(usize, Found, f64)> = (found.into_iter().enumerate())
        .filter_map(|(at, found)| Some((at, found?, weight(at))))
        .collect();
    found.sort_by(|(a, fa, wa), (b, fb, wb)| {
        (fa.tier.cmp(&fb.tier))
            .then(wb.total_cmp(wa))
            .then(fa.spread.cmp(&fb.spread))
            .then(a.cmp(b))
    });
    found.into_iter().map(|(at, f, _)| (at, f)).collect()
}

impl Found {
    /// Whether the letters are side by side, as typed.
    pub fn together(&self) -> bool {
        self.spread == 0
    }
}

/// The better of two matches of one row, as a row matched by its label
/// or its detail.
fn better(a: Option<Found>, b: Option<Found>) -> Option<Found> {
    match (a, b) {
        (Some(a), Some(b)) => match (a.tier, a.spread).cmp(&(b.tier, b.spread)) {
            Ordering::Greater => Some(b),
            _ => Some(a),
        },
        (a, b) => a.or(b),
    }
}

/// A use's weight halves every week, and never falls below a tenth, as
/// Claude Code weighs the commands people run.
const HALF_LIFE_DAYS: f64 = 7.0;
const FLOOR: f64 = 0.1;

/// What the person picked from a list, and when last, kept in
/// `~/.agent/sonny/picks.json` so every window ranks the same.
#[derive(Default)]
pub struct Picks {
    file: Option<PathBuf>,
    list: String,
    /// By name: how often, and when last in milliseconds.
    on: BTreeMap<String, (u64, i64)>,
}

impl Picks {
    /// The person's picks from `list`, kept under `HOME`.
    pub fn load(list: &str) -> Self {
        match std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            Some(home) => Self::kept(&PathBuf::from(home).join(".agent/sonny/picks.json"), list),
            None => Self::default(),
        }
    }

    pub fn kept(file: &Path, list: &str) -> Self {
        // Snapshot queued picks before reading. If the rename lands during
        // the read, taking the larger count won't count a pick twice.
        let pending: Vec<_> = WRITES
            .lock()
            .unwrap()
            .iter()
            .filter(|((path, from, _), _)| path == file && from == list)
            .map(|((_, _, name), pick)| (name.clone(), pick.total))
            .collect();
        let mut on = read(file, list);
        for (name, total) in pending {
            let previous = on.entry(name).or_default();
            *previous = (*previous).max(total);
        }
        Self {
            on,
            file: Some(file.to_owned()),
            list: list.to_owned(),
        }
    }

    /// How much `name` was picked, at `now` in milliseconds.
    pub fn weight(&self, name: &str, now: i64) -> f64 {
        self.on.get(name).map_or(0.0, |&(times, last)| {
            let days = (now - last).max(0) as f64 / 86_400_000.0;
            times as f64 * 0.5_f64.powf(days / HALF_LIFE_DAYS).max(FLOOR)
        })
    }

    /// How much `name` was picked, now.
    pub fn weight_now(&self, name: &str) -> f64 {
        self.weight(name, now_ms())
    }

    /// Notes a pick of `name` now.
    pub fn pick_now(&mut self, name: &str) {
        self.pick(name, now_ms());
    }

    /// Update the menu immediately. Only the writer touches disk.
    pub fn pick(&mut self, name: &str, now: i64) {
        let count = self.on.entry(name.to_owned()).or_default();
        count.0 = count.0.saturating_add(1);
        count.1 = now;
        let Some(file) = &self.file else {
            return;
        };
        static START: Once = Once::new();
        START.call_once(|| {
            std::thread::spawn(write_picks);
        });
        let mut writes = WRITES.lock().unwrap();
        let key = (file.clone(), self.list.clone(), name.to_owned());
        let pick = writes.entry(key).or_default();
        pick.more = pick.more.saturating_add(1);
        pick.total = *count;
        READY.notify_one();
    }
}

// One entry per distinct choice, including the batch on its way to
// disk. Reopening a menu never waits for the writer to catch up.
type Choice = (PathBuf, String, String);
#[derive(Default)]
struct Pending {
    more: u64,
    total: (u64, i64),
}
static WRITES: Mutex<BTreeMap<Choice, Pending>> = Mutex::new(BTreeMap::new());
static READY: Condvar = Condvar::new();
static DRAINED: Condvar = Condvar::new();

fn write_picks() {
    loop {
        let writes = WRITES.lock().unwrap();
        let mut writes = READY.wait_while(writes, |w| w.is_empty()).unwrap();
        let mut batch = BTreeMap::<PathBuf, Vec<_>>::new();
        for ((file, list, name), pick) in &mut *writes {
            batch.entry(file.clone()).or_default().push((
                list.clone(),
                name.clone(),
                std::mem::take(&mut pick.more),
                pick.total.1,
            ));
        }
        drop(writes);
        for (file, picks) in batch {
            let _ = persist(&file, picks);
        }
        WRITES.lock().unwrap().retain(|_, pick| pick.more != 0);
        DRAINED.notify_all();
    }
}

/// Drain after restoring the terminal. History is best effort, so
/// even a stalled filesystem must not keep the window from exiting.
pub struct DrainPicks;
impl Drop for DrainPicks {
    fn drop(&mut self) {
        let writes = WRITES.lock().unwrap();
        drop(
            DRAINED
                .wait_timeout_while(writes, Duration::from_secs(2), |w| !w.is_empty())
                .unwrap(),
        );
    }
}

fn persist(file: &Path, picks: Vec<(String, String, u64, i64)>) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Other windows may be writing too. Lock a stable sibling, since
    // the picks file itself is replaced by rename.
    let lock = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(file.with_extension("lock"))?;
    // Give another window time to finish a rename. If the file stays
    // busy, skip this batch so later picks can still be written.
    let start = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock)
                if start.elapsed() < Duration::from_millis(500) =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(error.into()),
        }
    }
    let mut all: serde_json::Value = (std::fs::read(file).ok())
        .and_then(|text| serde_json::from_slice(&text).ok())
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}));
    for (list, name, more, last) in picks {
        if !all[&list].is_object() {
            all[&list] = serde_json::json!({});
        }
        let entry = &mut all[&list][&name];
        let times = entry["times"].as_u64().unwrap_or(0).saturating_add(more);
        let last = last.max(entry["last"].as_i64().unwrap_or(last));
        *entry = serde_json::json!({"times": times, "last": last});
    }
    let next = file.with_extension(format!("{}.next", std::process::id()));
    std::fs::write(&next, format!("{all}\n"))?;
    std::fs::rename(&next, file)
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn read(file: &Path, list: &str) -> BTreeMap<String, (u64, i64)> {
    let all: serde_json::Value = (std::fs::read(file).ok())
        .and_then(|text| serde_json::from_slice(&text).ok())
        .unwrap_or_default();
    (all[list].as_object().into_iter().flatten())
        .filter_map(|(name, pick)| {
            Some((
                name.clone(),
                (pick["times"].as_u64()?, pick["last"].as_i64()?),
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(found: &[(usize, Found)], from: &[&'static str]) -> Vec<&'static str> {
        found.iter().map(|(at, _)| from[*at]).collect()
    }

    #[test]
    fn ascii_matches_keep_the_same_tiers_letter_spans_and_positions() {
        for typed in [
            "a", "A", "b", "ab", "ab2", "a2", "bb", "a.", "A-B", "日本", "K", "too long",
        ] {
            let query = Query::new(typed);
            let chars: Vec<_> = typed.chars().flat_map(char::to_lowercase).collect();
            for name in [
                "", "ab", "AB", "k", "cab", "a-B.2", "B/AB2", "a ab", "ab-b", "ab. AB2", "a:b a2",
                "ab/a-b_2",
            ] {
                assert_eq!(
                    query.find(name),
                    unicode(name, &chars),
                    "{name:?} {typed:?}"
                );
            }
        }
        let query = Query::new("i\u{307}x");
        assert_eq!(query.find("İx").unwrap().at, [0, 1]);
        assert_eq!(Query::new("日b").find("日本-b").unwrap().at, [0, 3]);
    }

    #[test]
    fn only_a_label_match_supplies_highlights_even_if_a_detail_matches_too() {
        let query = Query::new("ab");
        let better_detail = query.row("a-b", "AB").unwrap();
        assert_eq!(better_detail.tier, Tier::Whole);
        assert!(better_detail.at.is_empty());
        assert_eq!(query.row("a-b", "a_b").unwrap().at, [0, 2]);
        assert_eq!(query.row("AB", "ab").unwrap().at, [0, 1]);
        assert!(query.row("other", "a-b").unwrap().at.is_empty());
        assert!(query.row("other", "").is_none());
    }

    #[test]
    fn tiers_go_whole_start_word_letters() {
        assert_eq!(find("compact", "compact").unwrap().tier, Tier::Whole);
        assert_eq!(find("compact", "com").unwrap().tier, Tier::Start);
        assert_eq!(find("claude-opus-5-5", "opus").unwrap().tier, Tier::Word);
        let letters = find("commons", "cms").unwrap();
        assert_eq!(letters.tier, Tier::Letters);
        assert_eq!(letters.at, [0, 2, 6]);
        assert!(find("compact", "cms").is_none());
        assert!(
            find("instructions", "co").is_none(),
            "the first letter starts a word"
        );
        assert_eq!(find("claude-opus-5-5", "op55").unwrap().at, [7, 8, 12, 14]);
        assert!(find("Opus", "OP").is_some(), "case is ignored");
    }

    #[test]
    fn the_tightest_letters_win() {
        // The nearest of each letter after the first.
        assert_eq!(find("commons", "cos").unwrap().at, [0, 1, 6]);
        // Letters side by side beat the same letters apart.
        let ranked = rank(["b-g-r", "x-bgrx"], "bgr", |_| 0.0);
        assert_eq!(ranked[0].0, 1);
        assert!(ranked[0].1.together() && !ranked[1].1.together());
    }

    #[test]
    fn a_long_name_costs_its_length_not_its_square() {
        // A prompt sent before can be long, with a word start at every
        // other char: the letters are found at once from each, not by
        // scanning on from each, which took seconds here.
        let long = "a ".repeat(200_000) + "z";
        assert_eq!(find(&long, "az").unwrap().at, [399_998, 400_000]);
        assert!(find(&long, "zz").is_none());
        // A long query keeps one place per run, not one per letter.
        let long = "a ".repeat(5_000) + "z";
        let found = find(&long, &("a".repeat(500) + "z")).unwrap();
        assert_eq!(found.at.len(), 501);
        assert_eq!((found.at[0], found.at[500]), (9_000, 10_000));
    }

    #[test]
    fn picks_rank_within_a_tier_not_across() {
        let all = ["compact", "commons", "copy"];
        let none = rank(all, "com", |_| 0.0);
        assert_eq!(names(&none, &all), ["compact", "commons"]);
        let used = |name: &str| if name == "commons" { 3.0 } else { 0.0 };
        assert_eq!(names(&rank(all, "com", used), &all), ["commons", "compact"]);
        // The whole name still beats a row picked more.
        let copy = |name: &str| if name == "commons" { 9.0 } else { 0.0 };
        assert_eq!(names(&rank(all, "copy", copy), &all)[0], "copy");
        assert_eq!(
            names(&rank(all, "", copy), &all),
            all,
            "nothing typed keeps the order"
        );
    }

    #[test]
    fn a_pick_weighs_less_as_weeks_pass_and_is_kept_for_every_window() {
        let dir = std::env::temp_dir().join(format!("sonny-picks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("picks.json");
        let day = 86_400_000;
        let mut picks = Picks::kept(&file, "commands");
        picks.pick("/commons", 0);
        picks.pick("/commons", 0);
        assert_eq!(picks.weight("/commons", 0), 2.0);
        assert_eq!(picks.weight("/commons", 7 * day), 1.0);
        assert!((picks.weight("/commons", 365 * day) - 0.2).abs() < 1e-9);
        assert_eq!(picks.weight("/compact", 0), 0.0);
        // Another window's pick is read before this one writes.
        let mut other = Picks::kept(&file, "commands");
        other.pick("/sky", day);
        picks.pick("/commons", day);
        let again = Picks::kept(&file, "commands");
        assert_eq!(again.on["/commons"], (3, day));
        assert_eq!(again.on["/sky"], (1, day));
        assert!(
            Picks::kept(&file, "models").on.is_empty(),
            "one list's picks are its own"
        );
        drop(DrainPicks);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normal_exit_keeps_the_last_pick_without_reopening() {
        // A child runs this one test in a private directory. The parent
        // reads the actual file, never the writer's in-memory state.
        const CHILD: &str = "SONNY_TEST_PICK_EXIT";
        if let Some(mode) = std::env::var_os(CHILD) {
            let drain = DrainPicks;
            let dir = std::env::temp_dir().join(format!("sonny-exit-child-{}", std::process::id()));
            std::fs::create_dir(&dir).unwrap();
            let file = dir.join("picks.json");
            let mut picks = Picks::kept(&file, "commands");
            // Keep disk busy throughout the burst. Picks must not wait
            // for the lock, and the queue must hold only one entry.
            let busy = std::fs::File::create(file.with_extension("lock")).unwrap();
            busy.lock().unwrap();
            for now in 1..=1000 {
                picks.pick("/sky", now);
            }
            assert_eq!(picks.weight("/sky", 1000), 1000.0);
            let queued = WRITES.lock().unwrap().len();
            assert_eq!(queued, 1);
            if mode == "busy" {
                // Keep the private file busy during shutdown. The writer
                // should finish the batch without replacing the file.
                drop(drain);
                assert!(WRITES.lock().unwrap().is_empty());
                assert!(!file.exists());
            }
            return;
        }
        for mode in ["released", "busy"] {
            let mut child = agent_client::process::spawn(
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "fuzzy::tests::normal_exit_keeps_the_last_pick_without_reopening",
                    ])
                    .env(CHILD, mode),
            )
            .unwrap();
            let dir = std::env::temp_dir().join(format!("sonny-exit-child-{}", child.id()));
            let start = std::time::Instant::now();
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    assert!(status.success());
                    break;
                }
                if start.elapsed().as_secs() >= 15 {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("pick or exit blocked");
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            if mode == "released" {
                assert_eq!(
                    read(&dir.join("picks.json"), "commands")["/sky"],
                    (1000, 1000)
                );
            }
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
}
