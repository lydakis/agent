//! Auto update, as Claude Code's native installer keeps itself current:
//! a check at a window's start and every 30 minutes, the newer release
//! downloaded and checked in the background, and taken at the next launch.
//!
//! The check runs once per machine, whatever the windows: a window looks
//! at the stamp `~/.agent/sonny/auto-update.checked` once a minute, and
//! when the last check is 30 minutes old it touches the stamp and runs
//! `sonny upgrade --auto` apart from itself, in a process group of its
//! own, its output in `~/.agent/sonny/auto-update.log`. That process
//! takes the update lock `sonny upgrade` takes, without waiting (another
//! update running, it does nothing), and asks GitHub for the latest
//! release, as `sonny upgrade` does. For the release tarball it downloads,
//! checks and unpacks a newer release beside the one running, as `sonny
//! upgrade --download` does, and links nothing: Sonny's daemon is replaced
//! by any newer client that meets it, so a newer Sonny linked early would
//! switch it at whatever moment an automation or a script ran. For
//! Homebrew, which builds from source and cannot stage, it notes that a
//! newer release is out, and `sonny upgrade` stays the way to it, as
//! Claude Code leaves package managers to the person. A nightly, or a
//! Sonny built by hand, is never checked.
//!
//! What it found is kept in `~/.agent/sonny/auto-update.json`, which each
//! window reads again when it changes and says in its footer. The next
//! window opened ([`switch_at_open`]) finds the newer release unpacked,
//! links it and opens as it; that window replaces the daemon, as `sonny
//! upgrade` does, and every other window reopens on it as it reconnects
//! ([`crate::update::installed_since`]). A version that failed to download
//! or to run is never tried again on its own. `[sonny] auto_update =
//! false` turns all of it off; `sonny upgrade` works either way.
use crate::update::{self, Install, Lock};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// This Sonny's release.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// How often the machine checks, as Claude Code's installer does.
pub const EVERY: Duration = Duration::from_secs(30 * 60);

/// How often a window looks whether the machine's check is due.
const LOOK: Duration = Duration::from_secs(60);

/// What the last checks found, as `auto-update.json` keeps it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct State {
    /// A newer release downloaded, checked and unpacked, not linked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged: Option<String>,
    /// A newer release out, for an install that cannot stage one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out: Option<String>,
    /// What failed, never tried again on its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<Failed>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Failed {
    pub version: String,
    pub detail: String,
}

/// `~/.agent/sonny`, where `sonny upgrade` keeps its lock.
fn dir() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("HOME")?).join(".agent/sonny"))
}

fn state_file() -> Option<PathBuf> {
    Some(dir()?.join("auto-update.json"))
}

fn stamp_file() -> Option<PathBuf> {
    Some(dir()?.join("auto-update.checked"))
}

fn log_file() -> Option<PathBuf> {
    Some(dir()?.join("auto-update.log"))
}

impl State {
    fn read() -> State {
        state_file()
            .and_then(|file| std::fs::read(file).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Written aside and moved over the old, so a window never reads half.
    fn write(&self) {
        let Some(file) = state_file() else { return };
        if let Some(dir) = file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let made = file.with_extension(format!("json.{}", std::process::id()));
        let text = serde_json::to_string(self).unwrap_or_default();
        if std::fs::write(&made, text)
            .and_then(|()| std::fs::rename(&made, &file))
            .is_err()
        {
            let _ = std::fs::remove_file(&made);
        }
    }

    /// `version` downloaded whole: the next window opens on it, and a
    /// failure of it or of an older release is behind it.
    fn stage(&mut self, version: &str) {
        if (self.failed.as_ref())
            .is_some_and(|failed| update::is_newer(&failed.version, version) != Some(true))
        {
            self.failed = None;
        }
        self.staged = Some(version.to_owned());
    }
}

/// The state changed by `change`, by one holding the update lock.
fn change(_lock: &Lock, change: impl FnOnce(&mut State)) {
    let mut state = State::read();
    change(&mut state);
    state.write();
}

/// Whether auto update is on: `[sonny] auto_update`, on by default and
/// while the config does not read.
pub(crate) fn enabled() -> bool {
    agent_client::config::load().map_or(true, |config| config.sonny.auto_update)
}

/// This Sonny's program, its links resolved, and how it was installed.
fn installed() -> Option<(PathBuf, Install)> {
    let me = crate::named::me().ok()?;
    let real = std::fs::canonicalize(&me).unwrap_or(me);
    let install = update::install_of(&real);
    Some((real, install))
}

// ---- the check, apart from every window ----

/// `sonny upgrade --auto`: the machine's check, run by a window when due.
pub fn check() -> Result<(), String> {
    if !enabled() {
        return Ok(());
    }
    let Some(lock) = Lock::try_take() else {
        println!("Another update is running");
        return Ok(());
    };
    touch_stamp();
    match installed() {
        Some((_, Install::Tarball { prefix, os, arch })) => stage(&lock, &prefix, &os, &arch),
        Some((_, Install::Brew { .. })) => {
            println!("Checking for a new release...");
            let latest = update::latest_release()?;
            let newer = update::is_newer(&latest, VERSION) == Some(true);
            match newer {
                true => println!("{latest} is out; sonny upgrade installs it with Homebrew"),
                false => println!("Sonny is up to date ({VERSION})"),
            }
            change(&lock, |state| state.out = newer.then_some(latest));
            Ok(())
        }
        _ => Ok(()),
    }
}

/// The latest release downloaded, checked and unpacked beside this one,
/// linking nothing, unless it is not newer or failed before.
fn stage(lock: &Lock, prefix: &Path, os: &str, arch: &str) -> Result<(), String> {
    println!("Checking for a new release...");
    let latest = update::latest_release()?;
    if update::is_newer(&latest, VERSION) != Some(true) {
        println!("Sonny is up to date ({VERSION})");
        change(lock, |state| state.staged = None);
        return Ok(());
    }
    let mut state = State::read();
    if state
        .failed
        .as_ref()
        .is_some_and(|failed| failed.version == latest)
    {
        println!(
            "{latest} failed before and is not tried again on its own; sonny upgrade tries it"
        );
        return Ok(());
    }
    let name = update::tarball_name(&latest, os, arch);
    let opt = prefix.join("opt");
    if update::unpacked_at(&opt.join(&name)) {
        println!("Found {name}, downloaded and checked before");
    } else {
        match update::fetch(&opt, &name, &latest) {
            Ok(()) => {}
            // Tried again at the next check, as a check that cannot reach
            // GitHub is.
            Err(update::Unfetched::Unreachable(detail)) => return Err(detail),
            Err(update::Unfetched::Rejected(detail)) => {
                state.failed = Some(Failed {
                    version: latest,
                    detail: detail.clone(),
                });
                state.write();
                return Err(detail);
            }
        }
    }
    println!("{latest} is ready; the next window opens on it");
    state.stage(&latest);
    state.write();
    Ok(())
}

/// `sonny upgrade --download`, holding the update lock, unpacked
/// `version`: the next window opens on it, as on one the check unpacked.
pub(crate) fn staged(version: &str) {
    let mut state = State::read();
    state.stage(version);
    state.write();
}

/// `sonny upgrade`, holding the update lock, finished on this release:
/// what failed is behind it.
pub(crate) fn upgraded() {
    let mut state = State::read();
    if state.failed.is_some() {
        state.failed = None;
        state.write();
    }
}

fn touch_stamp() {
    let Some(stamp) = stamp_file() else { return };
    if let Some(dir) = stamp.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let file = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&stamp);
    if let Ok(file) = file {
        stamped(&file, SystemTime::now());
    }
}

/// Whether the machine's check is due, its stamp touched when it is. The
/// window that finds it due holds a lock on the stamp while it looks and
/// touches it, so of the windows that look at once (a hundred reopening
/// together) one starts the check. A stamp counts once it holds a byte,
/// so one only just made by opening it is no check.
fn due(now: SystemTime) -> bool {
    stamp_file().is_some_and(|stamp| due_at(&stamp, now))
}

/// [`due`], of the stamp at `stamp`.
fn due_at(stamp: &Path, now: SystemTime) -> bool {
    use std::os::fd::AsRawFd;
    let stale = |file: std::io::Result<std::fs::Metadata>| {
        let checked = file
            .ok()
            .filter(|m| m.len() > 0)
            .and_then(|m| m.modified().ok());
        checked.is_none_or(|at| now.duration_since(at).unwrap_or_default() >= EVERY)
    };
    if !stale(std::fs::metadata(stamp)) {
        return false;
    }
    if let Some(dir) = stamp.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let Ok(file) = (std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true))
    .open(stamp) else {
        return false;
    };
    // SAFETY: flock takes the descriptor `file` owns for as long as the
    // call runs; the lock goes with `file`.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return false;
    }
    // Looked at again under the lock: another window may have touched it.
    if !stale(file.metadata()) {
        return false;
    }
    stamped(&file, now)
}

/// `file`, the stamp, saying a check started `now`.
fn stamped(file: &std::fs::File, now: SystemTime) -> bool {
    use std::io::Write;
    let mut file = file;
    file.write_all(b"1").is_ok() && file.set_modified(now).is_ok()
}

/// The check started apart from the window, in a process group of its
/// own so the terminal's signals and the window's end leave it: the
/// child, which the window reaps as it ticks.
fn start(program: &Path) -> Option<std::process::Child> {
    use std::os::unix::process::CommandExt;
    let log = std::fs::File::create(log_file()?).ok()?;
    let err = log.try_clone().ok()?;
    agent_client::process::spawn(
        std::process::Command::new(program)
            .args(["upgrade", update::AUTO])
            .current_dir("/")
            .stdin(std::process::Stdio::null())
            .stdout(log)
            .stderr(err)
            .process_group(0),
    )
    .ok()
}

// ---- what a window shows ----

/// What a window's footer says of auto update.
#[derive(Clone, Debug, PartialEq)]
pub enum Shown {
    /// A newer release is unpacked; the next window opens on it.
    Ready(String),
    /// A newer release is out, for `sonny upgrade` to install.
    Out(String),
    /// Auto update failed; `sonny upgrade` tries again and says why.
    Failed,
}

/// What `state` says to a window running `version`: a failure of this
/// release or a newer, else a newer one ready, else a newer one out.
fn shown(state: &State, version: &str) -> Option<Shown> {
    let newer = |other: &str| update::is_newer(other, version) == Some(true);
    if (state.failed.as_ref()).is_some_and(|f| f.version == version || newer(&f.version)) {
        return Some(Shown::Failed);
    }
    if let Some(staged) = state.staged.as_deref().filter(|v| newer(v)) {
        return Some(Shown::Ready(staged.to_owned()));
    }
    state
        .out
        .as_deref()
        .filter(|v| newer(v))
        .map(|out| Shown::Out(out.to_owned()))
}

/// A window's part in auto update: the state read again when its file
/// changes, and the machine's check started when it is due, run off the
/// UI thread so slow disk I/O never stalls keys or frames.
pub struct Watch {
    /// Owned by the window while idle and moved into `spawn_blocking`
    /// while a tick is in flight.
    inner: Option<WatchState>,
    /// Last value of [`WatchState::shown`], kept readable on the UI thread
    /// while a tick runs in the background.
    shown: Option<Shown>,
    /// Result of an in-flight off-thread tick, if one is running.
    pending: Option<std::sync::mpsc::Receiver<(WatchState, bool)>>,
}

struct WatchState {
    /// The program the check runs as: the path that outlives a release.
    program: PathBuf,
    /// Whether auto update is on, read at the first tick rather than at
    /// the window's start.
    enabled: Option<bool>,
    /// The config file's time when `enabled` was last read: `/config`
    /// may turn auto update on or off in a window already open.
    config_read: Option<SystemTime>,
    /// The state file's time when last read.
    read: Option<SystemTime>,
    state: State,
    /// When the window last looked whether the check is due.
    looked: Option<Instant>,
    /// The check this window started, until it ends.
    check: Option<std::process::Child>,
    #[cfg(test)]
    state_path: Option<PathBuf>,
}

impl Watch {
    /// None for a Sonny auto update does not update: a nightly, or one
    /// built by hand.
    pub fn new() -> Option<Watch> {
        let (real, install) = installed()?;
        if !matches!(install, Install::Tarball { .. } | Install::Brew { .. }) {
            return None;
        }
        Some(Watch::from_program(crate::skills::opt_path(&real)))
    }

    fn from_program(program: PathBuf) -> Watch {
        Watch {
            inner: Some(WatchState {
                program,
                enabled: None,
                config_read: None,
                read: None,
                state: State::default(),
                looked: None,
                check: None,
                #[cfg(test)]
                state_path: None,
            }),
            shown: None,
            pending: None,
        }
    }

    /// A watch backed by `state_path` instead of `~/.agent/sonny/auto-update.json`,
    /// with auto-update enabled and the 60s stamp check deferred so tests can
    /// exercise the real off-thread poll and footer wakeup path.
    #[cfg(test)]
    pub fn for_test(state_path: PathBuf) -> Watch {
        Watch {
            inner: Some(WatchState {
                program: PathBuf::new(),
                enabled: Some(true),
                config_read: None,
                read: None,
                state: State::default(),
                looked: Some(Instant::now()),
                check: None,
                state_path: Some(state_path),
            }),
            shown: None,
            pending: None,
        }
    }

    /// Starts an off-thread check of config, state, and stamp files if one
    /// is not already running, waking the UI loop via `drawing::ring()`
    /// only when what the footer shows changed.
    pub fn kick(&mut self) {
        if self.pending.is_some() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let Some(mut state) = self.inner.take() else {
            return;
        };
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.pending = Some(rx);
        handle.spawn_blocking(move || {
            let changed = state.tick();
            let _ = tx.send((state, changed));
            if changed {
                crate::drawing::ring();
            }
        });
    }

    /// Applies the result of a completed off-thread tick, if ready.
    /// Returns whether what the footer shows changed.
    pub fn take_ticked(&mut self) -> bool {
        let Some(rx) = &self.pending else {
            return false;
        };
        match rx.try_recv() {
            Ok((state, changed)) => {
                self.shown = state.shown();
                self.inner = Some(state);
                self.pending = None;
                changed
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.pending = None;
                false
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => false,
        }
    }

    pub fn shown(&self) -> Option<Shown> {
        self.shown.clone()
    }
}

impl WatchState {
    fn state_path(&self) -> Option<PathBuf> {
        #[cfg(test)]
        if let Some(path) = &self.state_path {
            return Some(path.clone());
        }
        state_file()
    }

    /// Done off the UI thread: one look at the state file's time, read
    /// again when it changed, and once a minute one at the config's (the
    /// setting read again when it changed) and the stamp's. Whether what
    /// the footer says changed.
    fn tick(&mut self) -> bool {
        let mut changed = false;
        let look = self.looked.is_none_or(|at| at.elapsed() >= LOOK);
        if look {
            self.looked = Some(Instant::now());
            let modified = agent_client::config::path()
                .and_then(|file| std::fs::metadata(file).ok())
                .and_then(|m| m.modified().ok());
            if self.enabled.is_none() || modified != self.config_read {
                self.config_read = modified;
                let before = self.shown();
                self.enabled = Some(enabled());
                changed = self.shown() != before;
            }
        }
        if self.enabled != Some(true) {
            return changed;
        }
        let path = self.state_path();
        let modified = path
            .as_ref()
            .and_then(|file| std::fs::metadata(file).ok())
            .and_then(|m| m.modified().ok());
        if modified != self.read {
            self.read = modified;
            let before = shown(&self.state, VERSION);
            self.state = path
                .and_then(|file| std::fs::read(file).ok())
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or_default();
            changed |= shown(&self.state, VERSION) != before;
        }
        if let Some(check) = &mut self.check
            && !matches!(check.try_wait(), Ok(None))
        {
            self.check = None;
        }
        if look && self.check.is_none() && due(SystemTime::now()) {
            self.check = start(&self.program);
        }
        changed
    }

    fn shown(&self) -> Option<Shown> {
        (self.enabled == Some(true))
            .then(|| shown(&self.state, VERSION))
            .flatten()
    }
}

// ---- the switch, at the next window ----

/// The release folders of `os` and `arch` in `opt` that hold both
/// programs, by version, newest first; a prerelease's is left out.
fn releases(opt: &Path, os: &str, arch: &str) -> Vec<((u64, u64, u64), String)> {
    let mut found: Vec<_> = (std::fs::read_dir(opt).into_iter().flatten().flatten())
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let (version, their_os, their_arch) = update::release_of(&name)?;
            let version = update::parse_version(version)?;
            (their_os == os && their_arch == arch && update::unpacked_at(&entry.path()))
                .then_some((version, name))
        })
        .collect();
    found.sort_by_key(|(version, _)| std::cmp::Reverse(*version));
    found
}

/// At a window's start, before anything else: a newer release unpacked
/// beside this one is linked, and the Sonny to open as instead, run with
/// the window's own arguments. None when there is none, auto update is
/// off, an update holds the lock, or it failed before; one that does not
/// run here is not linked, and is said to have failed.
pub fn switch_at_open() -> Option<PathBuf> {
    // An agent's shell is no window of the person's.
    if std::env::var_os("AGENT_BOT_ID").is_some() {
        return None;
    }
    let (_, Install::Tarball { prefix, os, arch }) = installed()? else {
        return None;
    };
    let opt = prefix.join("opt");
    let current = update::parse_version(VERSION)?;
    let (version, name) = releases(&opt, &os, &arch)
        .into_iter()
        .next()
        .filter(|(version, _)| *version > current)?;
    // The config read only once there is a release to switch to: every
    // window's start pays for the folder's listing alone.
    if !enabled() {
        return None;
    }
    let version = format!("{}.{}.{}", version.0, version.1, version.2);
    let failed = |state: &State| state.failed.as_ref().is_some_and(|f| f.version == version);
    if failed(&State::read()) {
        return None;
    }
    let lock = Lock::try_take()?;
    let runs = |program: PathBuf| {
        agent_client::process::output(
            std::process::Command::new(program)
                .arg("--version")
                .stdin(std::process::Stdio::null()),
        )
        .is_ok_and(|out| out.status.success())
    };
    let unpacked = opt.join(&name);
    let linked = match runs(unpacked.join("bin/sonny")) && runs(unpacked.join("libexec/agent")) {
        true => update::link_release(&prefix, &name),
        false => Err(format!("{name} does not run on this machine")),
    };
    match linked {
        Ok(program) => Some(program),
        Err(detail) => {
            change(&lock, |state| {
                state.failed = Some(Failed { version, detail })
            });
            None
        }
    }
}

/// The window [`switch_at_open`] opened as, once it replaced the daemon:
/// the rest of what `sonny upgrade` does, apart from the window. Sonny's
/// own agent-browser and agent-desktop brought to this release's versions,
/// each linked machine's session ended so it dials onto this build, and
/// the releases kept to the two newest and the one running, as Claude
/// Code keeps its versions.
pub fn after_switch() {
    std::thread::spawn(|| {
        let failed = crate::trusted::bring_up(&|_| {});
        let _ = crate::link::upgraded();
        let Some(lock) = Lock::try_take() else { return };
        if !failed.is_empty() {
            change(&lock, |state| {
                state.failed = Some(Failed {
                    version: VERSION.to_owned(),
                    detail: failed.join("; "),
                })
            });
        }
        if let Some((real, Install::Tarball { prefix, os, arch })) = installed() {
            prune(&prefix.join("opt"), &os, &arch, &real);
        }
    });
}

/// Every release folder in `opt` but the two newest, the one
/// `opt/sonny` links to and the one `running` is in, removed.
fn prune(opt: &Path, os: &str, arch: &str, running: &Path) {
    let linked = std::fs::read_link(opt.join("sonny")).ok();
    for (_, name) in releases(opt, os, arch).into_iter().skip(2) {
        let folder = opt.join(&name);
        if linked.as_deref() == Some(Path::new(&name)) || running.starts_with(&folder) {
            continue;
        }
        let _ = std::fs::remove_dir_all(folder);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(staged: Option<&str>, out: Option<&str>, failed: Option<&str>) -> State {
        State {
            staged: staged.map(str::to_owned),
            out: out.map(str::to_owned),
            failed: failed.map(|version| Failed {
                version: version.to_owned(),
                detail: "could not download".to_owned(),
            }),
        }
    }

    #[test]
    fn a_window_says_only_what_is_newer_than_itself() {
        assert_eq!(shown(&State::default(), "0.12.2"), None);
        assert_eq!(
            shown(&state(Some("0.12.3"), None, None), "0.12.2"),
            Some(Shown::Ready("0.12.3".into()))
        );
        // A window already on it, or on a newer one, says nothing.
        assert_eq!(shown(&state(Some("0.12.3"), None, None), "0.12.3"), None);
        assert_eq!(shown(&state(Some("0.12.3"), None, None), "0.13.0"), None);
        assert_eq!(
            shown(&state(None, Some("0.12.3"), None), "0.12.2"),
            Some(Shown::Out("0.12.3".into()))
        );
        assert_eq!(shown(&state(None, Some("0.12.3"), None), "0.12.3"), None);
    }

    #[test]
    fn a_failure_shows_until_a_newer_release_runs() {
        assert_eq!(
            shown(&state(None, None, Some("0.12.3")), "0.12.2"),
            Some(Shown::Failed)
        );
        // A release that switched but could not finish says so on itself.
        assert_eq!(
            shown(&state(None, None, Some("0.12.3")), "0.12.3"),
            Some(Shown::Failed)
        );
        assert_eq!(shown(&state(None, None, Some("0.12.3")), "0.12.4"), None);
        // It outweighs one ready.
        assert_eq!(
            shown(&state(Some("0.12.4"), None, Some("0.12.3")), "0.12.2"),
            Some(Shown::Failed)
        );
    }

    #[test]
    fn a_release_downloaded_whole_puts_a_failure_of_it_or_older_behind() {
        for (failed, kept) in [("0.12.2", false), ("0.12.3", false), ("0.12.4", true)] {
            let mut staging = state(None, None, Some(failed));
            staging.stage("0.12.3");
            assert_eq!(staging.staged.as_deref(), Some("0.12.3"));
            assert_eq!(staging.failed.is_some(), kept, "{failed}");
        }
    }

    #[test]
    fn the_state_reads_back_as_written_and_leaves_out_what_is_unset() {
        let written = state(Some("0.12.3"), None, Some("0.12.3"));
        let text = serde_json::to_string(&written).unwrap();
        assert!(!text.contains("out"), "{text}");
        assert_eq!(serde_json::from_str::<State>(&text).unwrap(), written);
        assert_eq!(
            serde_json::from_str::<State>("{}").unwrap(),
            State::default()
        );
    }

    #[test]
    fn of_windows_looking_at_once_one_starts_the_check_then_none_for_30_minutes() {
        let (fixture, dir) = crate::testing::fixture();
        let stamp = dir.join("sonny/auto-update.checked");
        let now = SystemTime::now();
        let started = |at: SystemTime| {
            std::thread::scope(|scope| {
                let looking: Vec<_> = (0..16)
                    .map(|_| scope.spawn(|| due_at(&stamp, at)))
                    .collect();
                looking
                    .into_iter()
                    .map(|w| w.join().unwrap())
                    .filter(|&up| up)
                    .count()
            })
        };
        // A stamp only just made by opening it, empty, is no check.
        std::fs::create_dir_all(stamp.parent().unwrap()).unwrap();
        std::fs::write(&stamp, "").unwrap();
        assert_eq!(started(now), 1);
        assert_eq!(started(now + EVERY - Duration::from_secs(1)), 0);
        assert_eq!(started(now + EVERY), 1);
        crate::testing::cleaned(fixture, &dir);
    }

    fn release(opt: &Path, name: &str) {
        for program in ["bin/sonny", "libexec/agent"] {
            let path = opt.join(name).join(program);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
    }

    #[test]
    fn only_whole_releases_of_this_machine_count_newest_first() {
        let opt = std::env::temp_dir().join(format!("sonny-releases-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&opt);
        for name in [
            "sonny-0.12.2-linux-x86_64",
            "sonny-0.12.10-linux-x86_64",
            "sonny-0.12.3-linux-x86_64",
            "sonny-0.12.4-linux-aarch64",
            "sonny-0.12.5-darwin-x86_64",
            "sonny-0.13.0-rc.1-linux-x86_64",
        ] {
            release(&opt, name);
        }
        // Half there: a download moves in only once checked, so this is
        // someone's copy.
        std::fs::create_dir_all(opt.join("sonny-0.14.0-linux-x86_64/bin")).unwrap();
        let names: Vec<String> = releases(&opt, "linux", "x86_64")
            .into_iter()
            .map(|(_, name)| name)
            .collect();
        assert_eq!(
            names,
            [
                "sonny-0.12.10-linux-x86_64",
                "sonny-0.12.3-linux-x86_64",
                "sonny-0.12.2-linux-x86_64"
            ]
        );
        std::fs::remove_dir_all(opt).unwrap();
    }

    #[test]
    fn pruning_keeps_the_two_newest_the_linked_and_the_running() {
        let opt = std::env::temp_dir().join(format!("sonny-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&opt);
        for version in ["0.12.0", "0.12.1", "0.12.2", "0.12.3", "0.12.4", "0.12.5"] {
            release(&opt, &format!("sonny-{version}-linux-x86_64"));
        }
        release(&opt, "sonny-0.11.0-darwin-x86_64");
        std::os::unix::fs::symlink("sonny-0.12.1-linux-x86_64", opt.join("sonny")).unwrap();
        let running = opt.join("sonny-0.12.0-linux-x86_64/bin/sonny");
        prune(&opt, "linux", "x86_64", &running);
        let mut left: Vec<String> = (std::fs::read_dir(&opt).unwrap().flatten())
            .map(|entry| entry.file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "sonny",
                "sonny-0.11.0-darwin-x86_64",
                "sonny-0.12.0-linux-x86_64",
                "sonny-0.12.1-linux-x86_64",
                "sonny-0.12.4-linux-x86_64",
                "sonny-0.12.5-linux-x86_64",
            ]
        );
        std::fs::remove_dir_all(opt).unwrap();
    }

    #[tokio::test]
    async fn watch_kick_runs_off_thread_and_coalesces_inflight_ticks() {
        let mut watch = Watch::from_program(PathBuf::from("/nonexistent/sonny"));
        // Pre-populate looked/enabled so the off-thread tick does not touch
        // the real user's stamp or spawn a check subprocess.
        if let Some(state) = watch.inner.as_mut() {
            state.enabled = Some(false);
            state.looked = Some(Instant::now());
        }
        watch.kick();
        // A second kick while one is in flight is a no-op.
        watch.kick();
        let changed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let changed = watch.take_ticked();
                if watch.pending.is_none() {
                    break changed;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!changed);
        assert!(watch.inner.is_some());
        assert_eq!(watch.shown(), None);
    }
}
