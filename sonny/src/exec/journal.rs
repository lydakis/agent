//! A script's journal, so that a script the tool host was running when it
//! stopped (a crash, an upgrade, a host that gave way) runs on from where
//! it was rather than being answered that its outcome is unknown, as Pi
//! Durable's code mode does.
//!
//! The script is run again from the start, and every result it was given
//! before is given to it again, in the order it was given, without the
//! call running a second time. A script's JavaScript runs only when the
//! host hands it a result, and sees no clock or random number the
//! journal does not hold, so the same results in the same order make the
//! same calls with the same arguments. Once the journal is used up, the
//! script goes on live. A call that was running when the host stopped is
//! not run again: the script is told it was cut off and may have done its
//! work, as the daemon tells a model of a call a crash cut off.
//!
//! One file a call, beside the store, written as the script goes, one line
//! a record: `start` (what the script began with), `call` (a call it made,
//! written before the call starts), `step` (the id of the daemon step a
//! call runs as, written before it is asked for, so a script run again
//! takes up the step it was running), `result` (what a call returned,
//! written before the script sees it), `timer` (a timer the script set,
//! with when it is due, so a script run again waits only for what is
//! left of it, as a durable timer of Temporal's does), `fired` (a timer
//! fired, written before the script sees it), `load` (what `load()` read),
//! `yielded` (the call was handed back to the model) and `end` (the answer,
//! once the script ended). Each is written whole by one `write`, which a
//! process that dies leaves in the file: only a stop of the machine itself
//! can lose one, and then the daemon gives up the call anyway.
//!
//! The file is locked while its script runs, so a host that finds it
//! locked knows another host still runs the script, and lets the call be.
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, Write};
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// The version of everything that turns a journal into what a script
/// sees: the prelude, its globals, how results are handed over. Bump it
/// when that changes, so a script begun before an upgrade is not replayed
/// by different code.
pub const VERSION: u64 = 2;

/// The folder of the journals of the daemon of `store`, beside it, as a
/// workflow's runs are.
pub fn folder(store: &Path) -> PathBuf {
    let store = agent_client::socket::canonical_store(store).unwrap_or_else(|_| store.to_owned());
    let mut dir = store.into_os_string();
    dir.push(".exec");
    PathBuf::from(dir)
}

/// The journal of the call `call_id` of `turn`, in `folder`: the call's id
/// in hex, so any id makes a name, and the name gives the call back.
pub fn path(folder: &Path, turn: i64, call_id: &str) -> PathBuf {
    let hex: String = call_id.bytes().map(|b| format!("{b:02x}")).collect();
    folder.join(format!("{turn}-{hex}.jsonl"))
}

/// The call a journal's name names.
fn call_of(name: &str) -> Option<(i64, String)> {
    let (turn, hex) = name.strip_suffix(".jsonl")?.split_once('-')?;
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(hex.get(at..at + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    Some((turn.parse().ok()?, String::from_utf8(bytes).ok()?))
}

/// The hash of `text`, in hex.
pub fn hash(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Lock `file` for this process alone, or say it is locked.
fn lock(file: &std::fs::File) -> bool {
    // SAFETY: flock on a descriptor `file` owns and keeps open; closing
    // it lets the lock go.
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

/// A journal of one call's script, locked while it is open.
pub struct Journal {
    path: PathBuf,
    /// None once a write failed: the file is gone then, so no host
    /// replays a journal that misses what the script was given.
    file: Mutex<Option<std::fs::File>>,
    /// What an earlier run of the script recorded, taken as it is given
    /// to the script again; empty for a script that starts afresh.
    pub replay: Mutex<Replay>,
    /// Whether the script waits on a call of its own: one that starts
    /// afresh does, and one run again once it was given every result its
    /// journal recorded.
    caught_up: tokio::sync::watch::Sender<bool>,
}

/// The lock goes with the journal, not only with its descriptor: a
/// command another thread starts meanwhile holds a copy of every
/// descriptor until it execs, and the lock with it, so a host that let go
/// would still turn the next one away. An unlock through any copy lets go
/// for all of them.
impl Drop for Journal {
    fn drop(&mut self) {
        if let Some(file) = self.file.get_mut().unwrap_or_else(|e| e.into_inner()) {
            // SAFETY: flock on a descriptor `file` owns and keeps open.
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}

/// What an earlier run of a script recorded.
#[derive(Default, Debug)]
pub struct Replay {
    pub start: Option<Value>,
    /// The calls it made, in order: tool and the hash of its arguments.
    pub calls: Vec<(String, String)>,
    /// The timers it set, in order: their delay, and when they are due,
    /// in ms since the epoch.
    pub timers: Vec<(u64, u64)>,
    /// The results it was given and the timers that fired, in the order
    /// it was given them: where
    /// each is in the file, read only as it is given again, so a journal
    /// of many large results is never held whole.
    pub results: VecDeque<Recorded>,
    /// What each `store()` said, in order: a script run again is told the
    /// same without writing again what a later script may have changed.
    pub stores: VecDeque<String>,
    /// The calls that have a result.
    pub answered: HashSet<u64>,
    /// The daemon step each call that runs as one runs as, by its number.
    pub steps: HashMap<u64, String>,
    pub loads: VecDeque<Option<String>>,
    pub yielded: bool,
    pub end: Option<Value>,
}

/// A result a script was given: the call's number, the clock it saw from
/// then, what it was handed, and the server the call counts under; or a
/// timer of its that fired, by its id, with nothing handed.
#[derive(Debug, Clone)]
pub struct Given {
    pub call: u64,
    pub timer: bool,
    pub now_ms: u64,
    pub raw: String,
    pub counted: Option<String>,
}

/// Where a result is in its journal: the line's offset and length.
#[derive(Debug, Clone, Copy)]
pub struct Recorded {
    pub call: u64,
    timer: bool,
    at: u64,
    len: usize,
}

/// Whether a journal could be picked up.
pub enum Claim {
    /// Read, and locked for this host.
    Taken(Box<Journal>),
    /// Another host holds it: it still runs the script.
    Held,
    /// There is none, or it cannot be replayed.
    None,
}

impl Journal {
    /// A journal for a script that starts afresh, or none when the file
    /// cannot be made: the script runs without one, as before journals.
    pub fn begin(path: PathBuf) -> Option<Journal> {
        let _sweeping = sweeping();
        // The person's alone, as the store is: it holds every result.
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path.parent()?)
            .ok()?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&path)
            .ok()?;
        if !lock(&file) {
            return None;
        }
        file.set_len(0).ok()?;
        Some(Journal {
            path,
            file: Mutex::new(Some(file)),
            replay: Mutex::default(),
            caught_up: tokio::sync::watch::Sender::new(true),
        })
    }

    /// The journal at `path`, to run its script again: locked, and read.
    pub fn claim(path: &Path) -> Claim {
        let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .append(true)
            .open(path)
        else {
            return Claim::None;
        };
        if !lock(&file) {
            return Claim::Held;
        }
        let Some((replay, whole)) = read(&file) else {
            return Claim::None;
        };
        // A record cut short goes, so the next is written on a line of its
        // own.
        if file.set_len(whole).is_err() {
            return Claim::None;
        }
        if replay
            .start
            .as_ref()
            .is_none_or(|start| start["v"] != VERSION)
        {
            return Claim::None;
        }
        Claim::Taken(Box::new(Journal {
            path: path.to_owned(),
            file: Mutex::new(Some(file)),
            replay: Mutex::new(replay),
            caught_up: tokio::sync::watch::Sender::new(false),
        }))
    }

    /// Record `lines`, in one write. A journal that cannot be written is
    /// removed, never left missing a record.
    fn write(&self, lines: &[Value]) {
        let mut file = self.file.lock().unwrap();
        let Some(open) = file.as_mut() else {
            return;
        };
        let mut text = String::new();
        for line in lines {
            text.push_str(&line.to_string());
            text.push('\n');
        }
        if open.write_all(text.as_bytes()).is_err() {
            let _ = std::fs::remove_file(&self.path);
            *file = None;
        }
    }

    pub fn start(&self, start: Value) {
        self.write(&[start]);
    }

    /// The calls a script made together, numbered, before they start.
    pub fn calls(&self, calls: &[(u64, String, String)]) {
        let lines: Vec<Value> = (calls.iter())
            .map(|(n, tool, args)| json!({"t": "call", "n": n, "tool": tool, "args": args}))
            .collect();
        self.write(&lines);
    }

    /// Call `n` runs as daemon step `step`.
    pub fn step(&self, n: u64, step: &str) {
        self.write(&[json!({"t": "step", "n": n, "step": step})]);
    }

    pub fn result(&self, given: &Given) {
        self.write(&[match given.timer {
            true => json!({"t": "fired", "id": given.call, "now_ms": given.now_ms}),
            false => json!({"t": "result", "n": given.call, "now_ms": given.now_ms,
                "raw": given.raw, "counted": given.counted}),
        }]);
    }

    /// Timer `id` was set for `delay` ms, due at `due_ms`.
    pub fn timer(&self, id: u64, delay: u64, due_ms: u64) {
        self.write(&[json!({"t": "timer", "id": id, "delay": delay, "due_ms": due_ms})]);
    }

    /// The next result recorded, read from the file, to give the script
    /// again; `Some(None)` when it cannot be read back.
    pub fn next_result(&self) -> Option<Option<Given>> {
        let recorded = self.replay.lock().unwrap().results.pop_front()?;
        let file = self.file.lock().unwrap();
        let mut line = vec![0; recorded.len];
        let read = (file.as_ref()).and_then(|file| file.read_exact_at(&mut line, recorded.at).ok());
        let given = read
            .and_then(|()| serde_json::from_slice::<Value>(&line).ok())
            .and_then(|record| {
                Some(Given {
                    call: recorded.call,
                    timer: recorded.timer,
                    now_ms: record["now_ms"].as_u64()?,
                    raw: record["raw"].as_str().unwrap_or_default().to_owned(),
                    counted: record["counted"].as_str().map(str::to_owned),
                })
            });
        Some(given)
    }

    pub fn stored(&self, said: &str) {
        self.write(&[json!({"t": "store", "said": said})]);
    }

    pub fn load(&self, value: &Option<String>) {
        self.write(&[json!({"t": "load", "value": value})]);
    }

    /// The script waits on a call of its own.
    pub fn caught_up(&self) {
        self.caught_up
            .send_if_modified(|caught| !std::mem::replace(caught, true));
    }

    /// Once the script waits on a call of its own, having said again what
    /// it said before.
    pub async fn replayed(&self) {
        let _ = self.caught_up.subscribe().wait_for(|caught| *caught).await;
    }

    pub fn yielded(&self) {
        self.write(&[json!({"t": "yielded"})]);
    }

    pub fn end(&self, answer: &Value) {
        self.write(&[json!({"t": "end", "answer": answer})]);
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    #[cfg(test)]
    pub(crate) fn lock_file(&self) -> std::sync::MutexGuard<'_, Option<std::fs::File>> {
        self.file.lock().unwrap()
    }
}

/// Read a journal, and how many of its bytes are whole records. A last
/// line cut short, as a process that died while writing it leaves, is no
/// record; any other line that does not read makes the journal
/// unreadable.
fn read(file: &std::fs::File) -> Option<(Replay, u64)> {
    let mut replay = Replay::default();
    let mut fired = HashSet::new();
    let mut reader = std::io::BufReader::new(file);
    let (mut whole, mut line) = (0u64, Vec::new());
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line).ok()?;
        // Every record is written whole with its newline: a line without
        // one is the last, cut short.
        if read == 0 || line.last() != Some(&b'\n') {
            break;
        }
        let record: Value = serde_json::from_slice(&line).ok()?;
        let at = whole;
        whole += read as u64;
        match record["t"].as_str()? {
            "start" => replay.start = Some(record),
            "call" => {
                if record["n"].as_u64()? != replay.calls.len() as u64 + 1 {
                    return None;
                }
                let tool = record["tool"].as_str()?.to_owned();
                replay
                    .calls
                    .push((tool, record["args"].as_str()?.to_owned()));
            }
            "result" => {
                let call = record["n"].as_u64()?;
                if call > replay.calls.len() as u64 || !replay.answered.insert(call) {
                    return None;
                }
                record["now_ms"].as_u64()?;
                record["raw"].as_str()?;
                replay.results.push_back(Recorded {
                    call,
                    timer: false,
                    at,
                    len: read,
                });
            }
            "timer" => {
                if record["id"].as_u64()? != replay.timers.len() as u64 + 1 {
                    return None;
                }
                (replay.timers).push((record["delay"].as_u64()?, record["due_ms"].as_u64()?));
            }
            "fired" => {
                let id = record["id"].as_u64()?;
                if id > replay.timers.len() as u64 || !fired.insert(id) {
                    return None;
                }
                record["now_ms"].as_u64()?;
                replay.results.push_back(Recorded {
                    call: id,
                    timer: true,
                    at,
                    len: read,
                });
            }
            "step" => {
                let call = record["n"].as_u64()?;
                if call > replay.calls.len() as u64 {
                    return None;
                }
                let step = record["step"].as_str()?.to_owned();
                replay.steps.insert(call, step);
            }
            "load" => replay
                .loads
                .push_back(record["value"].as_str().map(str::to_owned)),
            "store" => replay.stores.push_back(record["said"].as_str()?.to_owned()),
            "yielded" => replay.yielded = true,
            "end" => replay.end = Some(record["answer"].clone()),
            _ => return None,
        }
    }
    Some((replay, whole))
}

/// Remove the journal of a call that is answered or let go.
pub fn forget(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// Held, shared, while a script's journal begins and records the tools it
/// is shown, so scripts begin side by side; held alone by a sweep only to
/// remove what it removes, so it never takes a journal just made or the
/// tools a new one names.
static SWEEPING: RwLock<()> = RwLock::new(());

pub fn sweeping() -> RwLockReadGuard<'static, ()> {
    SWEEPING.read().unwrap_or_else(PoisonError::into_inner)
}

fn sweeping_alone() -> RwLockWriteGuard<'static, ()> {
    SWEEPING.write().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
pub(crate) fn hold_sweep() -> RwLockWriteGuard<'static, ()> {
    sweeping_alone()
}

/// Remove from `folder` the journals of calls no longer waiting, those
/// `waiting` does not hold, that no host has open; and the tools no
/// journal left names.
pub fn sweep(folder: &Path, waiting: &HashSet<(i64, String)>) {
    // The folder is read while scripts begin.
    let mut named = HashSet::new();
    let mut started = HashSet::new();
    for (name, path) in listed(folder) {
        let Some(call) = call_of(&name) else {
            continue;
        };
        let file = if waiting.contains(&call) {
            std::fs::File::open(&path)
        } else {
            let _alone = sweeping_alone();
            let file = std::fs::File::open(&path);
            if let Ok(file) = &file
                && lock(file)
            {
                let _ = std::fs::remove_file(&path);
                continue;
            }
            file
        };
        if let Ok(file) = file
            && let Some(start) = start_of(&file)
        {
            named.extend(tools_named(&start));
            started.insert(name);
        }
    }
    // Journals begun meanwhile name tools too: read them while scripts
    // still begin, then the last few with none beginning, and remove the
    // tools no journal names.
    read_starts(folder, &mut started, &mut named);
    let _alone = sweeping_alone();
    for (name, path) in read_starts(folder, &mut started, &mut named) {
        if !named.contains(&name) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Read into `named` the tools named by each journal in `folder` not
/// `started` yet, marking those that are. The tools kept in `folder`.
fn read_starts(
    folder: &Path,
    started: &mut HashSet<String>,
    named: &mut HashSet<String>,
) -> Vec<(String, PathBuf)> {
    let mut tools = Vec::new();
    for (name, path) in listed(folder) {
        if name.starts_with("tools-") {
            tools.push((name, path));
        } else if call_of(&name).is_some()
            && !started.contains(&name)
            && let Ok(file) = std::fs::File::open(&path)
            && let Some(start) = start_of(&file)
        {
            named.extend(tools_named(&start));
            started.insert(name);
        }
    }
    tools
}

/// What is in `folder`, by name.
fn listed(folder: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| {
            (
                entry.file_name().to_string_lossy().into_owned(),
                entry.path(),
            )
        })
        .collect()
}

/// A journal's `start`, once it is written.
fn start_of(file: &std::fs::File) -> Option<Value> {
    let mut first = String::new();
    std::io::BufReader::new(file).read_line(&mut first).ok()?;
    serde_json::from_str(&first).ok()
}

/// The file of the tools a `start` names.
fn tools_named(start: &Value) -> Option<String> {
    Some(format!("tools-{}.json", start["tools"].as_str()?))
}

/// Keep the tools a script was shown under their hash, unless kept
/// already, so a script run again is shown the same ones. Whether they
/// are kept.
pub fn keep_tools(folder: &Path, hash: &str, tools: &str) -> bool {
    let path = folder.join(format!("tools-{hash}.json"));
    if path.exists() {
        return true;
    }
    // Scripts begin side by side, some shown the same tools: each writes
    // its own.
    static PARTIAL: AtomicU64 = AtomicU64::new(0);
    let partial = folder.join(format!(
        ".tools-{hash}-{}-{}",
        std::process::id(),
        PARTIAL.fetch_add(1, Ordering::Relaxed)
    ));
    let written = std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(folder)
        .and_then(|()| {
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&partial)
        })
        .and_then(|mut file| file.write_all(tools.as_bytes()))
        .and_then(|()| std::fs::rename(&partial, &path));
    if written.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    written.is_ok()
}

/// The tools a script was shown, by their hash.
pub fn kept_tools(folder: &Path, hash: &str) -> Option<String> {
    std::fs::read_to_string(folder.join(format!("tools-{hash}.json"))).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("journal-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_name_gives_its_call_back() {
        let path = path(Path::new("/s.exec"), 42, "call_ab/c-1");
        let name = path.file_name().unwrap().to_str().unwrap();
        assert_eq!(call_of(name), Some((42, "call_ab/c-1".to_owned())));
    }

    #[test]
    fn a_journal_let_go_is_free_while_a_command_started_meanwhile_holds_its_descriptor() {
        use std::io::{Read, Write};
        use std::os::unix::process::CommandExt;
        let dir = scratch("let-go");
        let at = path(&dir, 1, "c");
        let journal = Journal::begin(at.clone()).unwrap();
        journal.start(json!({"t": "start", "v": VERSION, "code": "x"}));
        // A command started on another thread, held between its fork and
        // its exec, where it has a copy of every descriptor: it says so,
        // and waits to be let on.
        let (mut forked, forked_in) = agent_client::process::pipe().unwrap();
        let (go_out, mut go) = agent_client::process::pipe().unwrap();
        let (told, waits) = (forked_in.as_raw_fd(), go_out.as_raw_fd());
        let mut command = std::process::Command::new("/bin/sh");
        command.args(["-c", "exit 0"]);
        // SAFETY: only write and read, on descriptors the child has.
        unsafe {
            command.pre_exec(move || {
                let mut byte = 0u8;
                libc::write(told, (&raw const byte).cast(), 1);
                libc::read(waits, (&raw mut byte).cast(), 1);
                Ok(())
            });
        }
        let started = std::thread::spawn(move || agent_client::process::status(&mut command));
        forked.read_exact(&mut [0]).unwrap();
        drop(journal);
        let taken = matches!(Journal::claim(&at), Claim::Taken(_));
        go.write_all(&[0]).unwrap();
        assert!(started.join().unwrap().unwrap().success());
        assert!(taken, "the journal let go is still held");
    }

    #[test]
    fn a_journal_reads_back_and_a_line_cut_short_is_no_record() {
        let dir = scratch("read");
        let at = path(&dir, 1, "c");
        let journal = Journal::begin(at.clone()).unwrap();
        // Locked while its script runs.
        assert!(matches!(Journal::claim(&at), Claim::Held));
        journal.start(json!({"t": "start", "v": VERSION, "code": "x"}));
        journal.calls(&[(1, "a".into(), "h1".into()), (2, "b".into(), "h2".into())]);
        journal.step(1, "run.1");
        journal.timer(1, 30, 40);
        journal.result(&Given {
            call: 2,
            timer: false,
            now_ms: 5,
            raw: "{\"ok\":1}".into(),
            counted: Some("test".into()),
        });
        journal.result(&Given {
            call: 1,
            timer: true,
            now_ms: 41,
            raw: String::new(),
            counted: None,
        });
        journal.load(&Some("7".into()));
        journal.yielded();
        drop(journal);
        let mut file = std::fs::OpenOptions::new().append(true).open(&at).unwrap();
        file.write_all(b"{\"t\":\"res").unwrap();
        let Claim::Taken(again) = Journal::claim(&at) else {
            panic!("not taken");
        };
        let replay = again.replay.lock().unwrap();
        assert_eq!(replay.calls.len(), 2);
        assert_eq!(replay.steps[&1], "run.1");
        assert_eq!(replay.timers, [(30, 40)]);
        assert_eq!(replay.loads, [Some("7".to_owned())]);
        assert!(replay.yielded && replay.end.is_none());
        drop(replay);
        let given = again.next_result().unwrap().unwrap();
        assert_eq!((given.call, given.now_ms), (2, 5));
        assert_eq!(given.raw, "{\"ok\":1}");
        assert_eq!(given.counted.as_deref(), Some("test"));
        let fired = again.next_result().unwrap().unwrap();
        assert_eq!((fired.call, fired.timer, fired.now_ms), (1, true, 41));
        assert!(again.next_result().is_none());
        // The record cut short is gone, so the next is a line of its own
        // and the journal reads back again after another stop.
        again.end(&json!("done"));
        drop(again);
        let Claim::Taken(third) = Journal::claim(&at) else {
            panic!("not taken again");
        };
        assert_eq!(third.replay.lock().unwrap().end, Some(json!("done")));
    }

    #[test]
    fn a_journal_of_another_version_or_broken_inside_is_not_replayed() {
        let dir = scratch("version");
        let old = path(&dir, 1, "c");
        std::fs::write(&old, "{\"t\":\"start\",\"v\":0}\n").unwrap();
        assert!(matches!(Journal::claim(&old), Claim::None));
        let start = format!("{{\"t\":\"start\",\"v\":{VERSION}}}\n");
        let broken = path(&dir, 2, "c");
        std::fs::write(&broken, format!("{start}not json\n{{}}\n")).unwrap();
        assert!(matches!(Journal::claim(&broken), Claim::None));
        let skipped = path(&dir, 3, "c");
        std::fs::write(
            &skipped,
            format!("{start}{{\"t\":\"call\",\"n\":2,\"tool\":\"a\",\"args\":\"h\"}}\n"),
        )
        .unwrap();
        assert!(matches!(Journal::claim(&skipped), Claim::None));
        assert!(matches!(Journal::claim(&path(&dir, 4, "c")), Claim::None));
    }

    #[test]
    fn a_sweep_keeps_the_waiting_and_the_open_and_the_tools_they_name() {
        let dir = scratch("sweep");
        let write = |turn: i64, tools: &str| {
            let at = path(&dir, turn, "c");
            std::fs::write(
                &at,
                format!("{{\"t\":\"start\",\"v\":1,\"tools\":\"{tools}\"}}\n"),
            )
            .unwrap();
            at
        };
        let (waiting, gone) = (write(1, "aa"), write(2, "bb"));
        let open = Journal::begin(path(&dir, 3, "c")).unwrap();
        open.start(json!({"t": "start", "v": VERSION, "tools": "cc"}));
        for hash in ["aa", "bb", "cc"] {
            assert!(keep_tools(&dir, hash, "[]"));
        }
        sweep(&dir, &[(1, "c".to_owned())].into());
        assert!(waiting.exists() && !gone.exists() && open.path().exists());
        assert!(kept_tools(&dir, "aa").is_some() && kept_tools(&dir, "cc").is_some());
        assert!(kept_tools(&dir, "bb").is_none());
    }

    #[test]
    fn scripts_that_begin_while_a_sweep_reads_keep_their_journals_and_tools() {
        let dir = scratch("sweep-meanwhile");
        for turn in 0..64 {
            let at = path(&dir, turn, "gone");
            std::fs::write(&at, format!("{{\"t\":\"start\",\"tools\":\"{turn}\"}}\n")).unwrap();
            assert!(keep_tools(&dir, &turn.to_string(), "[]"));
        }
        let done = Arc::new(AtomicBool::new(false));
        let sweeps: Vec<_> = (0..2)
            .map(|_| {
                let (dir, done) = (dir.clone(), Arc::clone(&done));
                std::thread::spawn(move || {
                    while !done.load(Ordering::Relaxed) {
                        sweep(&dir, &HashSet::new());
                    }
                })
            })
            .collect();
        let scripts: Vec<_> = (0..8)
            .map(|script| {
                let dir = dir.clone();
                std::thread::spawn(move || {
                    let open: Vec<_> = (0..25)
                        .map(|n| {
                            let journal =
                                Journal::begin(path(&dir, 1000 + script * 100 + n, "c")).unwrap();
                            let hash = format!("shared-{}", n % 4);
                            let _sweeping = sweeping();
                            assert!(keep_tools(&dir, &hash, "[]"));
                            journal.start(json!({"t": "start", "v": VERSION, "tools": hash}));
                            (journal, hash)
                        })
                        .collect();
                    for (journal, hash) in &open {
                        assert!(journal.path().exists() && kept_tools(&dir, hash).is_some());
                    }
                })
            })
            .collect();
        for script in scripts {
            script.join().unwrap();
        }
        done.store(true, Ordering::Relaxed);
        for sweep in sweeps {
            sweep.join().unwrap();
        }
        sweep(&dir, &HashSet::new());
        assert_eq!(listed(&dir), []);
    }
}
