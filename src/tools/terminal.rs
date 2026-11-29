//! Terminals: a command run in a pseudo-terminal that its bot types into
//! with `write_stdin` and reads back while it runs, as Codex's unified exec
//! runs one, for a REPL or a program that prompts. A terminal lives until
//! its command exits or is killed, across turns, and reports its end on its
//! proc handle as a background command does.
use super::{
    Cord, DRAIN_PAUSE, MAX_YIELD_MS, Outcome, PREVIEW_BYTES, Redacting, Registry, STOP_GRACE,
    Stopper, sh,
};
use crate::{Error, Result, fail_with, sandbox::Policy};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::unix::AsyncFd,
    sync::{oneshot, watch},
    time::Instant,
};

/// Terminals one bot keeps running; a new one past this ends the one it
/// used least recently, as Codex prunes its sessions past its 64
/// (`MAX_UNIFIED_EXEC_PROCESSES`).
pub const MAX_TERMINALS: usize = 64;
/// How long a write waits for output by default: Codex's waits.
const WRITE_YIELD_MS: u64 = 250;
/// How long an empty `write_stdin` waits for its terminal by default.
pub const POLL_YIELD_MS: u64 = 5_000;
/// How long typed input may wait for a program that reads none.
const INPUT_WAIT: Duration = Duration::from_secs(5);
/// How long a start waits for a terminal it pruned to give up its slot,
/// when no other is free: a killed session is normally gone in
/// milliseconds; one stuck in the kernel is not waited for longer.
const PRUNE_WAIT: Duration = Duration::from_secs(2);
/// The terminal's size: wide enough that few programs wrap their lines.
const COLUMNS: u16 = 120;
const ROWS: u16 = 40;

pub type Terminals = Arc<Mutex<HashMap<i64, Arc<Terminal>>>>;

pub struct Terminal {
    /// The bot's id, which a later bot of the same name does not share.
    owner: i64,
    /// What confines the command, which input typed later stays under.
    sandbox: Option<Arc<Policy>>,
    master: AsyncFd<OwnedFd>,
    /// The command's process group, which its session leads.
    group: i32,
    state: Mutex<State>,
    exited: watch::Receiver<bool>,
    /// Its newest output, which a client may look at while it runs; the
    /// agent's reads take nothing from it.
    peek: super::Peek,
}

/// Terminal `handle`'s newest output, while it is open.
pub fn peek(terminals: &Terminals, handle: i64) -> Option<super::Peek> {
    let terminals = terminals.lock().unwrap_or_else(|e| e.into_inner());
    terminals.get(&handle).map(|terminal| terminal.peek.clone())
}

struct State {
    /// Output not yet read: at most its last `PREVIEW_BYTES`.
    unread: Vec<u8>,
    /// The output read so far, redacted as one stream: what may still be
    /// redacted is held across reads.
    redacting: Redacting,
    dropped: u64,
    /// How the command ended, with what it wrote that no write read.
    end: Option<(Value, String)>,
    used: Instant,
}

impl State {
    /// Keep `bytes`, the command's next output, for the next read: at most
    /// the last `PREVIEW_BYTES` unread. Whether any were dropped; the
    /// stream is redacted afresh after a gap, as the text the read tells
    /// reads, and what it held from before the gap goes with the gap.
    fn push(&mut self, bytes: &[u8]) -> bool {
        self.unread.extend_from_slice(bytes);
        let over = self.unread.len().saturating_sub(PREVIEW_BYTES);
        if over > 0 {
            self.unread.drain(..over);
            self.dropped += over as u64;
            self.redacting.restart();
        }
        over > 0
    }
}

/// A stopped terminal's [`Terminal::end`], which comes when this drops: once
/// its grace has passed, or as the daemon ends, with the task waiting it out.
struct Ending(Arc<Terminal>);

impl Drop for Ending {
    fn drop(&mut self) {
        self.0.end();
    }
}

impl Terminal {
    /// Stop the command as Codex stops a cancelled one: SIGTERM to its
    /// group and the job in the terminal's foreground, then, once it has
    /// ended or `STOP_GRACE` has passed, [`end`](Self::end). A task of its
    /// own waits out the grace; with no runtime to run it, the end comes at
    /// once.
    fn kill(self: &Arc<Self>) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return self.end();
        };
        let ending = Ending(self.clone());
        drop(runtime.spawn(async move {
            let terminal = &ending.0;
            terminal.terminate().await;
            let mut exited = terminal.exited.clone();
            let _ = tokio::time::timeout(STOP_GRACE, exited.wait_for(|e| *e)).await;
        }));
    }

    /// SIGTERM to the command's group and the job in the terminal's
    /// foreground, while it runs. Sandboxed on Linux, both are
    /// bubblewrap's, which SIGTERM would end with its namespace before the
    /// command could act on it: the group the namespace's init leads, where
    /// the command runs, is sent it instead.
    async fn terminate(&self) {
        #[cfg(target_os = "linux")]
        if self.sandbox.is_some() {
            if self.ended() {
                return;
            }
            let inits = super::namespace_inits(self.group as u32).await;
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.end.is_none() {
                for init in inits {
                    // SAFETY: kill takes no pointers; the group is in this
                    // command's namespace.
                    unsafe { libc::kill(-init, libc::SIGTERM) };
                }
            }
            return;
        }
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.end.is_none() {
            // SAFETY: kill and tcgetpgrp take no pointers; the group and
            // the terminal are this command's own.
            unsafe {
                libc::kill(-self.group, libc::SIGTERM);
                let foreground = libc::tcgetpgrp(self.master.get_ref().as_raw_fd());
                if foreground > 0 {
                    libc::kill(-foreground, libc::SIGTERM);
                }
            }
        }
    }

    /// Whether the command has ended, after which its group's number may
    /// be another's.
    #[cfg(target_os = "linux")]
    fn ended(&self) -> bool {
        (self.state.lock().unwrap_or_else(|e| e.into_inner()).end).is_some()
    }

    /// End the command's whole session: its own group, the job in the
    /// terminal's foreground, and, looked up off the runtime thread, every
    /// other group a shell with job control made in it.
    fn end(&self) {
        // Only while the command runs: after its end the group's number
        // may be another's.
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.end.is_none() {
            // SAFETY: kill and tcgetpgrp take no pointers; the group and
            // the terminal are this command's own.
            unsafe {
                libc::kill(-self.group, libc::SIGKILL);
                let foreground = libc::tcgetpgrp(self.master.get_ref().as_raw_fd());
                if foreground > 0 {
                    libc::kill(-foreground, libc::SIGKILL);
                }
            }
            end_session(self.group);
        }
    }

    async fn write(&self, mut input: &[u8]) -> Result<()> {
        // However much is typed, a program that takes none of it for
        // `INPUT_WAIT` ends the write; one that reads it on keeps it going.
        while !input.is_empty() {
            let taken = async {
                loop {
                    let mut ready = self.master.writable().await?;
                    match ready.try_io(|fd| {
                        // SAFETY: the pointer and length are the slice's own.
                        let n = unsafe {
                            libc::write(fd.as_raw_fd(), input.as_ptr().cast(), input.len())
                        };
                        match n {
                            n if n < 0 => Err(std::io::Error::last_os_error()),
                            n => Ok(n as usize),
                        }
                    }) {
                        Ok(written) => break Ok::<_, Error>(written?),
                        Err(_) => continue,
                    }
                }
            };
            let written = tokio::time::timeout(INPUT_WAIT, taken)
                .await
                .map_err(|_| {
                    Error::with(
                        "terminal_input_blocked",
                        "the program read none of the input for 5 s",
                    )
                })??;
            input = &input[written..];
        }
        Ok(())
    }

    /// What the command wrote since the last read, and how it ended once
    /// it has.
    fn take(&self, handle: i64) -> Outcome {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let state = &mut *guard;
        state.used = Instant::now();
        let dropped = std::mem::take(&mut state.dropped);
        let (text, end) = match &mut state.end {
            Some((end, rest)) => (std::mem::take(rest), Some(end.clone())),
            None => (text(&mut state.unread, &mut state.redacting), None),
        };
        drop(guard);
        report(Some(handle), text, dropped, end)
    }

    /// Wait up to `yield_ms` for the command to end.
    async fn settle(&self, yield_ms: u64) {
        let mut exited = self.exited.clone();
        let _ = tokio::time::timeout(
            Duration::from_millis(yield_ms),
            exited.wait_for(|exited| *exited),
        )
        .await;
    }
}

/// `owner`'s least recently used terminal, when it has `share` or more.
/// The scan is bounded: every terminal holds a lasting permit.
fn least_used(
    terminals: &HashMap<i64, Arc<Terminal>>,
    owner: i64,
    share: usize,
) -> Option<Arc<Terminal>> {
    // An ended terminal waiting for its result to be recorded runs nothing.
    let own = terminals
        .values()
        .filter(|t| t.owner == owner && !*t.exited.borrow());
    if own.clone().count() < share {
        return None;
    }
    own.min_by_key(|t| t.state.lock().unwrap_or_else(|e| e.into_inner()).used)
        .cloned()
}

/// A start's, a write's, or an end's result: the output, redacted, and how
/// the command ended once it has, or that it runs.
fn report(handle: Option<i64>, text: String, dropped: u64, end: Option<Value>) -> Outcome {
    let mut output = json!({"output":text});
    if let Some(handle) = handle {
        output["handle"] = format!("proc:{handle}").into();
    }
    if dropped > 0 {
        output["dropped_bytes"] = dropped.into();
    }
    let failed = match end {
        Some(Value::Object(end)) => {
            let failed = end.get("exit_code") != Some(&json!(0));
            output.as_object_mut().expect("an object").extend(end);
            failed
        }
        _ => {
            output["running"] = true.into();
            false
        }
    };
    Outcome {
        failed,
        ..Outcome::text(output.to_string())
    }
}

/// What was read, redacted, keeping for the next read the carriage
/// returns at its end, which a newline may follow; a terminal's line ends
/// read as plain newlines before they are redacted, as a program wrote
/// them. The stream holds what more output may still redact: a character
/// or a credential.
fn text(unread: &mut Vec<u8>, redacting: &mut Redacting) -> String {
    let mut whole = unread.len();
    while whole > 0 && unread[whole - 1] == b'\r' {
        whole -= 1;
    }
    let rest = unread.split_off(whole);
    let read = std::mem::replace(unread, rest);
    redacting.feed(&lines(&read))
}

/// The rest of what was read at the command's end, redacted: nothing more
/// is held.
fn last(unread: &mut Vec<u8>, mut redacting: Redacting) -> String {
    let mut read = redacting.feed(&lines(&std::mem::take(unread)));
    read.push_str(&redacting.finish());
    read
}

/// `bytes` with each run of carriage returns before a newline dropped: a
/// program's own carriage return before the terminal's makes two. Neither
/// byte is ever part of a longer character.
fn lines(bytes: &[u8]) -> Vec<u8> {
    let mut lines = Vec::with_capacity(bytes.len());
    let mut returns = 0;
    for &b in bytes {
        match b {
            b'\r' => returns += 1,
            b'\n' => {
                returns = 0;
                lines.push(b'\n');
            }
            b => {
                lines.resize(lines.len() + returns, b'\r');
                returns = 0;
                lines.push(b);
            }
        }
    }
    lines.resize(lines.len() + returns, b'\r');
    lines
}

/// Kill every process group in session `session` but its leader's, which
/// the caller ends: the jobs a shell with job control starts each get a
/// group of their own, and one that ignores SIGHUP would outlive its
/// terminal. A session's number stays its own while any member lives, so
/// only a session already empty could find its number reused. The listing
/// reads files, so it runs off the runtime thread when there is one.
fn end_session(session: i32) {
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) => drop(runtime.spawn_blocking(move || sweep(session))),
        Err(_) => sweep(session),
    }
}

fn sweep(session: i32) {
    for group in session_groups(session) {
        if group != session {
            // SAFETY: kill takes no pointers.
            unsafe {
                libc::kill(-group, libc::SIGKILL);
            }
        }
    }
}

/// The process groups with a member in `session`.
#[cfg(target_os = "linux")]
fn session_groups(session: i32) -> Vec<i32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut groups = Vec::new();
    for entry in entries.flatten() {
        if !entry
            .file_name()
            .as_encoded_bytes()
            .iter()
            .all(u8::is_ascii_digit)
        {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // After the command's name, which may hold spaces: state, parent,
        // group, session.
        let Some((_, fields)) = stat.rsplit_once(')') else {
            continue;
        };
        let mut fields = fields.split_whitespace().skip(2);
        if let (Some(Ok(group)), Some(Ok(sid))) = (
            fields.next().map(str::parse::<i32>),
            fields.next().map(str::parse::<i32>),
        ) && sid == session
            && !groups.contains(&group)
        {
            groups.push(group);
        }
    }
    groups
}

/// The process groups with a member in `session`.
#[cfg(target_os = "macos")]
fn session_groups(session: i32) -> Vec<i32> {
    // SAFETY: a null buffer asks only for the count.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 {
        return Vec::new();
    }
    // Room for processes started since the count.
    let mut pids = vec![0 as libc::pid_t; count as usize + 64];
    // SAFETY: the pointer and size are the buffer's own.
    let listed = unsafe {
        libc::proc_listallpids(
            pids.as_mut_ptr().cast(),
            (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int,
        )
    };
    pids.truncate(listed.max(0) as usize);
    let mut groups = Vec::new();
    for pid in pids {
        // SAFETY: getsid and getpgid take no pointers.
        let (sid, group) = unsafe { (libc::getsid(pid), libc::getpgid(pid)) };
        if sid == session && group > 0 && !groups.contains(&group) {
            groups.push(group);
        }
    }
    groups
}

/// Elsewhere only the leader's group and the foreground job are ended.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn session_groups(_session: i32) -> Vec<i32> {
    Vec::new()
}

/// A pseudo-terminal's two ends, each closed on exec.
fn open() -> Result<(OwnedFd, OwnedFd)> {
    let (mut master, mut slave) = (-1, -1);
    let mut size = libc::winsize {
        ws_row: ROWS,
        ws_col: COLUMNS,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: the out pointers are valid; no name or settings are asked.
    // The size is a pointer of either mutability, as platforms declare it.
    if unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::addr_of_mut!(size),
        )
    } < 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: openpty returned these two descriptors, owned by no one else.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    for fd in [&master, &slave] {
        // SAFETY: fcntl on a descriptor this function owns.
        unsafe {
            libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
    // SAFETY: as above; the master is read without blocking.
    unsafe {
        let flags = libc::fcntl(master.as_raw_fd(), libc::F_GETFL);
        libc::fcntl(master.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    Ok((master, slave))
}

impl Registry {
    /// Start `command` in a terminal of `owner`'s, recorded as proc
    /// `handle`, and return what it writes within `yield_ms`; with none,
    /// return at once and leave its output for the next read. Its end goes
    /// to `done`, as a background command's result does. Started for a
    /// call a message lifted, with its `cord` and `stopper`: a pull or a
    /// kill by its handle while it waited for a slot or its sandbox means
    /// it never starts, and one as it starts ends it.
    #[allow(clippy::too_many_arguments)]
    pub async fn terminal(
        &self,
        owner: i64,
        handle: i64,
        command: String,
        workspace: PathBuf,
        yield_ms: Option<u64>,
        environment: Vec<(String, String)>,
        sandbox: Option<Arc<Policy>>,
        lifted: Option<(Cord, Stopper)>,
        done: oneshot::Sender<Result<Outcome>>,
    ) -> Result<Outcome> {
        let mut lifted = lifted;
        let started = async {
            // The bot's least recently used terminal past its share ends
            // first. Only when every lasting slot is taken does the start
            // wait for that one's to free, a moment after its kill.
            let pruned = self.prune(owner);
            let permit = match (self.lasting(), pruned) {
                (Ok(permit), _) => permit,
                (Err(_), Some(mut exited)) => {
                    let _ = tokio::time::timeout(PRUNE_WAIT, exited.wait_for(|e| *e)).await;
                    self.lasting()?
                }
                (Err(error), None) => return Err(error),
            };
            let mut held = crate::sandbox::hold_for(sandbox.as_deref()).await;
            // Nothing awaits between this and the spawn, so a pull or a
            // kill either came before and it never starts, or comes after
            // and finds it.
            if let Some((cord, stopper)) = &mut lifted {
                cord.check()?;
                stopper.check()?;
            }
            // Nor does one the daemon's stop came before.
            if *self.stopping.borrow() {
                return Err(super::not_started_by_shutdown());
            }
            let (master, slave) = open()?;
            let (mut process, ended) = sh(
                &command,
                &workspace,
                self,
                &environment,
                sandbox.as_deref(),
                false,
            )?;
            process
                .stdin(slave.try_clone()?)
                .stdout(slave.try_clone()?)
                .stderr(slave)
                .kill_on_drop(true);
            // SAFETY: setsid and ioctl are async-signal-safe; the terminal
            // becomes the new session's own.
            unsafe {
                process.pre_exec(|| {
                    if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let child = (process.spawn()).map_err(|e| super::not_started(e, &workspace))?;
            // The parent's copies of the terminal's far end close here, so
            // the master reads its end once the command's do, and so does
            // its copy of the pipe that tells when its sandbox is gone,
            // which its hold waits for.
            drop(process);
            if let Some(held) = &mut held {
                held.waits_for(ended);
            }
            let group = child.id().ok_or(Error::new("shell_spawn_failed"))? as i32;
            // SAFETY: the OwnedFd is open, and it keeps the one descriptor
            // until the AsyncFd that owns it drops.
            let master = unsafe { AsyncFd::register(master) }.map_err(std::io::Error::from)?;
            Ok::<_, Error>((child, master, group, (held, permit)))
        };
        let (mut child, master, group, held) = match started.await {
            Ok(started) => started,
            Err(error) => {
                let _ = done.send(Err(error.clone()));
                return Err(error);
            }
        };
        let (exit, exited) = watch::channel(false);
        let terminal = Arc::new(Terminal {
            owner,
            sandbox,
            master,
            group,
            state: Mutex::new(State {
                unread: Vec::new(),
                redacting: Redacting::new(self.credentials.clone()),
                dropped: 0,
                end: None,
                used: Instant::now(),
            }),
            exited,
            peek: {
                let peek = super::Peek::default();
                peek.runs_in(&workspace);
                peek
            },
        });
        // Two starts at once can both find room: the later one's insert
        // ends the bot's least recently used, as before.
        let pruned = {
            let mut terminals = self.terminals.lock().unwrap_or_else(|e| e.into_inner());
            let pruned = least_used(&terminals, owner, MAX_TERMINALS);
            terminals.insert(handle, terminal.clone());
            pruned
        };
        // A kill by its handle finds it registered from here: one that
        // came as it started ends it now. So does the daemon's stop, which
        // ends the registered terminals once it says it is stopping.
        let killed = lifted.is_some_and(|(_, stopper)| stopper.hand_over());
        if killed || *self.stopping.borrow() {
            terminal.kill();
        }
        if let Some(pruned) = pruned {
            pruned.kill();
        }
        let reader = {
            let terminal = terminal.clone();
            let mut redacting = Redacting::new(self.credentials.clone());
            tokio::spawn(async move {
                let mut buffer = vec![0u8; 16 * 1024];
                loop {
                    let Ok(mut ready) = terminal.master.readable().await else {
                        return;
                    };
                    let read = ready.try_io(|fd| {
                        // SAFETY: the pointer and length are the buffer's own.
                        let n = unsafe {
                            libc::read(fd.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len())
                        };
                        match n {
                            n if n < 0 => Err(std::io::Error::last_os_error()),
                            n => Ok(n as usize),
                        }
                    });
                    match read {
                        Err(_) => continue,
                        // An end of file, or the far end gone (EIO).
                        Ok(Ok(0) | Err(_)) => {
                            terminal.peek.end(&mut redacting);
                            return;
                        }
                        Ok(Ok(n)) => {
                            terminal.peek.feed(&mut redacting, &buffer[..n]);
                            let dropping = {
                                let mut state =
                                    terminal.state.lock().unwrap_or_else(|e| e.into_inner());
                                state.push(&buffer[..n])
                            };
                            // What no read keeps is drained slowly, as a
                            // command's pipe is: the writer waits on the
                            // terminal instead of spending the daemon's thread.
                            if dropping {
                                tokio::time::sleep(DRAIN_PAUSE).await;
                            }
                        }
                    }
                }
            })
        };
        {
            let (registry, terminal) = (self.clone(), terminal.clone());
            tokio::spawn(async move {
                let status = child.wait().await;
                // What the command wrote last is still on its way; a process
                // it left running may hold the terminal open, so this waits
                // only a moment before the rest of its group is killed. One
                // in another session outlives that, so the reader stops
                // here and lets the terminal go.
                let mut reader = reader;
                if tokio::time::timeout(Duration::from_millis(100), &mut reader)
                    .await
                    .is_err()
                {
                    reader.abort();
                    let _ = reader.await;
                }
                // SAFETY: kill takes no pointers; the group is this command's own.
                unsafe {
                    libc::kill(-group, libc::SIGKILL);
                }
                // The jobs it started in groups of their own go too, before
                // its permit does.
                let _ = tokio::task::spawn_blocking(move || sweep(group)).await;
                drop(held);
                let end = match status {
                    Ok(status) => {
                        use std::os::unix::process::ExitStatusExt;
                        match status.signal() {
                            Some(signal) => json!({"exit_code":null,"signal":signal}),
                            None => json!({"exit_code":status.code()}),
                        }
                    }
                    Err(error) => json!({"exit_code":null,"error":error.to_string()}),
                };
                // A wait on the handle reports the end, with what no write
                // read; a write that sees the end reports that too.
                let last = {
                    let mut state = terminal.state.lock().unwrap_or_else(|e| e.into_inner());
                    let state = &mut *state;
                    let redacting = std::mem::replace(
                        &mut state.redacting,
                        Redacting::new(registry.credentials.clone()),
                    );
                    let rest = last(&mut state.unread, redacting);
                    let last = report(None, rest.clone(), state.dropped, Some(end.clone()));
                    state.end = Some((end, rest));
                    last
                };
                // The terminal stays in the registry, its end held, until
                // its handle's result is recorded and `forget_terminal`
                // lets it go: a parked poll that wakes between the two
                // reads the end here.
                let _ = exit.send(true);
                let _ = done.send(Ok(last));
            });
        }
        let Some(yield_ms) = yield_ms else {
            return Ok(report(Some(handle), String::new(), 0, None));
        };
        terminal.settle(yield_ms).await;
        Ok(terminal.take(handle))
    }

    /// End terminal `handle`, as a pull of the cord does; its end is told
    /// on its handle. Whether there was one to end.
    pub fn end_terminal(&self, handle: i64) -> bool {
        let terminal = (self.terminals.lock().unwrap_or_else(|e| e.into_inner()))
            .get(&handle)
            .cloned();
        terminal.map(|terminal| terminal.kill()).is_some()
    }

    /// Let terminal `handle` go once its handle's result is recorded; it
    /// ended before.
    pub fn forget_terminal(&self, handle: i64) {
        self.terminals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&handle);
    }

    /// End `owner`'s least recently used terminal when it already runs its
    /// share, returning what says when it has gone.
    fn prune(&self, owner: i64) -> Option<watch::Receiver<bool>> {
        let pruned = least_used(
            &self.terminals.lock().unwrap_or_else(|e| e.into_inner()),
            owner,
            MAX_TERMINALS,
        )?;
        pruned.kill();
        Some(pruned.exited.clone())
    }

    /// End every terminal, as the daemon stops; each reports its end on
    /// its handle.
    pub fn end_terminals(&self) {
        let terminals: Vec<Arc<Terminal>> = self
            .terminals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for terminal in terminals {
            terminal.kill();
        }
    }

    /// Type `input` into `owner`'s terminal `handle`, or kill it, and return
    /// what it writes within `yield_ms`. A terminal whose sandbox is no
    /// longer its bot's, `sandbox`, takes no more input: it is ended.
    pub async fn write_stdin(
        &self,
        owner: i64,
        handle: i64,
        input: &str,
        yield_ms: Option<u64>,
        kill: bool,
        sandbox: Option<Arc<Policy>>,
    ) -> Result<Outcome> {
        let terminal = self.typed(owner, handle, sandbox)?;
        let yield_ms = if kill {
            terminal.kill();
            MAX_YIELD_MS
        } else if input.is_empty() {
            yield_ms.unwrap_or(POLL_YIELD_MS)
        } else if *terminal.exited.borrow() {
            // An ended terminal takes no input: the write reports its end.
            0
        } else {
            terminal.write(input.as_bytes()).await?;
            yield_ms.unwrap_or(WRITE_YIELD_MS)
        };
        terminal.settle(yield_ms).await;
        Ok(terminal.take(handle))
    }

    /// The first `hold_ms` of a poll of `owner`'s terminal `handle`: its
    /// output, when it ends within them, or `None` with the output left
    /// for the poll's end, so a longer poll can park its turn meanwhile.
    pub async fn poll_hold(
        &self,
        owner: i64,
        handle: i64,
        hold_ms: u64,
        sandbox: Option<Arc<Policy>>,
    ) -> Result<Option<Outcome>> {
        let terminal = self.typed(owner, handle, sandbox)?;
        terminal.settle(hold_ms).await;
        let ended = *terminal.exited.borrow();
        Ok(ended.then(|| terminal.take(handle)))
    }

    /// A parked poll's result: the output of `owner`'s terminal `handle`
    /// since the last read and, once it ended, how. `ended` is the handle's
    /// result for a terminal that has gone.
    pub fn poll_end(&self, owner: i64, handle: i64, ended: Option<&Value>) -> Result<Outcome> {
        let terminal = self
            .terminals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&handle)
            .filter(|terminal| terminal.owner == owner)
            .cloned();
        if let Some(terminal) = terminal {
            return Ok(terminal.take(handle));
        }
        match ended {
            Some(Value::Object(end)) if end.contains_key("exit_code") => {
                let mut output = Value::Object(end.clone());
                output["handle"] = format!("proc:{handle}").into();
                Ok(Outcome {
                    failed: end.get("exit_code") != Some(&json!(0)),
                    ..Outcome::text(output.to_string())
                })
            }
            _ => not_running(handle),
        }
    }

    /// `owner`'s running terminal `handle`, which takes input only while
    /// it runs in its bot's current sandbox; one whose sandbox changed is
    /// ended.
    fn typed(
        &self,
        owner: i64,
        handle: i64,
        sandbox: Option<Arc<Policy>>,
    ) -> Result<Arc<Terminal>> {
        let terminal = self
            .terminals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&handle)
            .filter(|terminal| terminal.owner == owner)
            .cloned();
        let Some(terminal) = terminal else {
            return not_running(handle);
        };
        if terminal.sandbox != sandbox {
            terminal.kill();
            return fail_with(
                "terminal_sandbox_changed",
                format!(
                    "this agent's sandbox changed since proc:{handle} started, so it was ended; start it again"
                ),
            );
        }
        Ok(terminal)
    }
}

fn not_running<T>(handle: i64) -> Result<T> {
    fail_with(
        "terminal_not_running",
        format!(
            "proc:{handle} is no terminal of this agent's that still runs; wait on it for how it ended"
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::{Redacting, last, lines, text};
    use crate::tools::Credentials;

    /// A running terminal's reads, redacted as one stream.
    struct Reads {
        unread: Vec<u8>,
        redacting: Redacting,
    }

    impl Reads {
        fn new(credentials: &Credentials) -> Self {
            Reads {
                unread: Vec::new(),
                redacting: Redacting::new(credentials.clone()),
            }
        }

        /// `more` read as the terminal's next output, redacted.
        fn read(&mut self, more: &[u8]) -> String {
            self.unread.extend_from_slice(more);
            text(&mut self.unread, &mut self.redacting)
        }

        /// `more` read as the command's last output.
        fn end(mut self, more: &[u8]) -> String {
            self.unread.extend_from_slice(more);
            last(&mut self.unread, self.redacting)
        }
    }

    #[test]
    fn a_character_split_across_reads_waits_for_its_end() {
        let mut reads = Reads::new(&Credentials::default());
        let typed = "a\r\r\né".as_bytes();
        let (head, last) = typed.split_at(typed.len() - 1);
        assert_eq!(reads.read(head), "a\n");
        assert_eq!(reads.read(last), "é");
        assert!(reads.unread.is_empty());
    }

    #[test]
    fn a_credential_split_across_reads_is_redacted_whole() {
        let credentials = Credentials::default();
        credentials.set("KEY", "sk-secret-1234");
        let mut reads = Reads::new(&credentials);
        assert_eq!(reads.read(b"key: sk-sec"), "key: ");
        assert_eq!(reads.read(b"ret-1234\r\n> "), "[redacted by agent]\n> ");
        // A whole credential that ends with another's start waits for what
        // follows, which may finish the other.
        credentials.set("OTHER", "sk-example-s");
        let mut reads = Reads::new(&credentials);
        assert_eq!(reads.read(b"sk-example-s"), "");
        assert_eq!(reads.read(b"\n> "), "[redacted by agent]\n> ");
        // A command's end holds nothing back.
        assert_eq!(Reads::new(&credentials).end(b"sk-"), "sk-");
    }

    #[test]
    fn reads_cut_anywhere_redact_as_the_whole() {
        let credentials = Credentials::default();
        credentials.set("KEY", "sk-secret-1234");
        let typed = "$ export MY_PASSWORD=abcd1234efgh\r\n$ echo $KEY\r\nsk-secret-1234\r\n\
            {\"token\": \"zz9zz9zz9zz9\"}\r\nPassword: hunter22x\r\n$ ";
        let typed_lines = String::from_utf8(lines(typed.as_bytes())).unwrap();
        let whole = credentials.redact(typed_lines);
        for cut in 1..typed.len() {
            for second in [cut + 1, cut + 7, typed.len()] {
                let second = second.min(typed.len());
                let bytes = typed.as_bytes();
                let mut reads = Reads::new(&credentials);
                let mut shown = reads.read(&bytes[..cut]);
                shown += &reads.read(&bytes[cut..second]);
                shown += &reads.end(&bytes[second..]);
                assert_eq!(shown, whole, "cut at {cut} and {second}");
            }
        }
    }

    #[test]
    fn output_after_a_gap_is_redacted_afresh() {
        let credentials = Credentials::default();
        credentials.set("KEY", "sk-secret-1234");
        let mut state = super::State {
            unread: Vec::new(),
            redacting: Redacting::new(credentials.clone()),
            dropped: 0,
            end: None,
            used: tokio::time::Instant::now(),
        };
        // A credential's start, held at the read's end.
        assert!(!state.push(b"key sk-sec"));
        assert_eq!(text(&mut state.unread, &mut state.redacting), "key ");
        // It is dropped with the gap: what is kept reads as a text of its
        // own, and a whole credential in it is still redacted.
        assert!(!state.push(&vec![b'x'; super::PREVIEW_BYTES]));
        assert!(state.push(b"sk-secret-1234\n"));
        let shown = text(&mut state.unread, &mut state.redacting);
        assert!(!shown.starts_with("sk-sec"), "{shown}");
        assert!(shown.ends_with("x[redacted by agent]\n"), "{shown}");
    }

    #[test]
    fn carriage_returns_before_a_newline_go_in_one_pass() {
        let many = format!("{}\n", "\r".repeat(60_000));
        assert_eq!(lines(many.as_bytes()), b"\n");
        assert_eq!(lines(b"a\rb\r\r\nc\r"), b"a\rb\nc\r");
    }

    /// A terminal that ended stays readable until its handle's result is
    /// recorded, so a parked poll that wakes in between reads its end
    /// instead of finding it gone.
    #[tokio::test]
    async fn a_terminal_a_pull_came_before_never_starts() {
        use super::Registry;
        let registry = Registry::new("echo").unwrap();
        let cord = registry.cord();
        registry.end_running();
        let mark = std::env::temp_dir().join(format!("pulled-{}", std::process::id()));
        let (done, ended) = tokio::sync::oneshot::channel();
        let refused = registry
            .terminal(
                1,
                8,
                format!("touch {}", mark.display()),
                std::env::temp_dir(),
                None,
                Vec::new(),
                None,
                Some((cord, registry.stopper(8))),
                done,
            )
            .await
            .unwrap_err();
        assert_eq!(refused.code, "daemon_paused");
        assert_eq!(ended.await.unwrap().unwrap_err().code, "daemon_paused");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!mark.exists());
    }

    #[tokio::test]
    async fn a_terminal_its_agent_killed_before_it_started_never_starts() {
        use super::Registry;
        let registry = Registry::new("echo").unwrap();
        let stopper = registry.stopper(9);
        // Killed by its handle while it was readied: the kill finds it.
        assert!(registry.stop(9));
        let mark = std::env::temp_dir().join(format!("killed-{}", std::process::id()));
        let (done, ended) = tokio::sync::oneshot::channel();
        let refused = registry
            .terminal(
                1,
                9,
                format!("touch {}", mark.display()),
                std::env::temp_dir(),
                None,
                Vec::new(),
                None,
                Some((registry.cord(), stopper)),
                done,
            )
            .await
            .unwrap_err();
        assert_eq!(refused.code, "stopped");
        assert!(
            refused
                .detail
                .as_deref()
                .unwrap_or("")
                .contains("did not run"),
            "{refused:?}"
        );
        assert_eq!(ended.await.unwrap().unwrap_err().code, "stopped");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!mark.exists());
        assert!(!registry.stop(9), "nothing is left to kill");
    }

    #[tokio::test]
    async fn a_terminal_the_daemons_stop_came_before_never_starts() {
        use super::Registry;
        let registry = Registry::new("echo").unwrap();
        registry.end_background();
        let mark = std::env::temp_dir().join(format!("stopping-{}", std::process::id()));
        let (done, ended) = tokio::sync::oneshot::channel();
        let refused = registry
            .terminal(
                1,
                12,
                format!("touch {}", mark.display()),
                std::env::temp_dir(),
                None,
                Vec::new(),
                None,
                Some((registry.cord(), registry.stopper(12))),
                done,
            )
            .await
            .unwrap_err();
        assert_eq!(refused.code, "daemon_shutdown");
        assert_eq!(ended.await.unwrap().unwrap_err().code, "daemon_shutdown");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!mark.exists());
    }

    #[tokio::test]
    async fn a_started_lifted_terminal_is_killed_by_its_handle_as_a_terminal() {
        use super::Registry;
        let registry = Registry::new("echo").unwrap();
        let (done, _ended) = tokio::sync::oneshot::channel();
        registry
            .terminal(
                1,
                10,
                "sleep 30".into(),
                std::env::temp_dir(),
                None,
                Vec::new(),
                None,
                Some((registry.cord(), registry.stopper(10))),
                done,
            )
            .await
            .unwrap();
        // Handed over once registered: a kill by its handle goes to the
        // terminal, not to its place among background commands.
        assert!(!registry.stop(10));
        assert!(registry.terminals.lock().unwrap().contains_key(&10));
        // Which a kill that missed its place finds, and ends.
        assert!(registry.end_terminal(10));
    }

    #[tokio::test]
    async fn an_ended_terminal_reports_its_end_until_its_result_is_recorded() {
        use super::Registry;
        let registry = Registry::new("echo").unwrap();
        let (done, recorded) = tokio::sync::oneshot::channel();
        let started = registry
            .terminal(
                1,
                7,
                "printf hi; exit 3".into(),
                std::env::temp_dir(),
                Some(5_000),
                Vec::new(),
                None,
                None,
                done,
            )
            .await
            .unwrap();
        assert!(
            started.output.contains("\"exit_code\":3"),
            "{}",
            started.output
        );
        let result = recorded.await.unwrap().unwrap();
        assert!(result.output.contains("\"exit_code\":3"));
        // Its result is on its way to the store: a poll still reads the end.
        let read = registry.poll_end(1, 7, None).unwrap();
        assert!(read.output.contains("\"exit_code\":3"), "{}", read.output);
        // Another bot's poll does not.
        assert!(registry.poll_end(2, 7, None).is_err());
        // A write that finds it ended reports the end and types nothing.
        let typed = registry
            .write_stdin(1, 7, "x\n", None, false, None)
            .await
            .unwrap();
        assert!(typed.output.contains("\"exit_code\":3"), "{}", typed.output);
        // Once it is recorded, the terminal goes, and the result tells.
        registry.forget_terminal(7);
        assert!(registry.poll_end(1, 7, None).is_err());
    }
}
