//! Ownership of the rendezvous path is independent of database ownership.
use agent_runtime::{Error, Result, fail, fail_with};
use std::{
    fs::{File, OpenOptions},
    os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::net::{UnixListener, UnixStream};

/// How long a bot's socket keeps listening after the last command or turn
/// that could use it is gone, so back-to-back commands don't bind again.
const LISTEN_GRACE: Duration = Duration::from_secs(30);

/// Each sandboxed bot's own socket, in a private folder: opened
/// when one of its commands needs it, listening while any of its live turns
/// or running commands holds a share, and closed a grace after the last one
/// goes, as systemd's socket activation keeps a unit's socket, or when the
/// bot is deleted. Connections already accepted keep their sessions.
/// A connection on it is a session answered as that bot. A command run for
/// a call is handed connections bound to that call instead, opened inside
/// the daemon ([`launch`]); `left` is told of each such command that leaves
/// the foreground once a call it made was taken up.
/// Each host the proxy lets through or refuses for a call goes to
/// `reached`, by its turn and call.
pub fn capabilities(
    socket: &Path,
    sender: super::session::Sender,
    next: std::sync::Arc<std::sync::atomic::AtomicU64>,
    left: tokio::sync::mpsc::UnboundedSender<(i64, String)>,
    reached: tokio::sync::mpsc::UnboundedSender<(i64, String, Reached)>,
) -> agent_runtime::sandbox::Capabilities {
    let mut capabilities = capabilities_with(socket, sender.clone(), next.clone(), LISTEN_GRACE);
    capabilities.launch = Some(launch(sender, next, left));
    capabilities.reached = Some(std::sync::Arc::new(move |turn, call: &str, heard| {
        let _ = reached.send((turn, call.to_owned(), heard));
    }));
    capabilities
}

type Reached = agent_runtime::sandbox::proxy::Reached;

/// What binds a command's connections to the call it runs for: for each
/// command, a [`Launch`](agent_runtime::sandbox::Launch) and what opens
/// each connection it asks for, a pair whose daemon end is a session of
/// that launch's own, as a broker opens a renderer's channel already bound
/// to it. `left` hears of the command leaving the foreground by its turn
/// and call.
#[allow(clippy::type_complexity)]
fn launch(
    sender: super::session::Sender,
    next: std::sync::Arc<std::sync::atomic::AtomicU64>,
    left: tokio::sync::mpsc::UnboundedSender<(i64, String)>,
) -> std::sync::Arc<
    dyn Fn(
            i64,
            i64,
            String,
        ) -> (
            agent_runtime::sandbox::Opener,
            agent_runtime::sandbox::Foreground,
        ) + Send
        + Sync,
> {
    let sender = std::sync::Arc::new(sender);
    std::sync::Arc::new(move |bot, turn, call| {
        let left = left.clone();
        let launch = agent_runtime::sandbox::Launch::new(bot, turn, call, move |launch| {
            let _ = left.send((launch.turn, launch.call.clone()));
        });
        let (sender, next, bound) = (sender.clone(), next.clone(), launch.clone());
        let opener = agent_runtime::sandbox::Opener(std::sync::Arc::new(move || {
            let (sender, next, launch) = (sender.clone(), next.clone(), bound.clone());
            Box::pin(async move {
                let (ours, theirs) = UnixStream::pair().ok()?;
                if !super::session::open_launched(ours, &sender, &next, launch).await {
                    return None;
                }
                // Handed blocking, as a connection made in the command
                // would be.
                let theirs = theirs.into_std().ok()?;
                theirs.set_nonblocking(false).ok()?;
                Some(theirs)
            })
        }));
        (opener, agent_runtime::sandbox::Foreground(launch))
    })
}

/// One bot's listening socket, and the share that keeps it open.
struct Open {
    path: PathBuf,
    accepting: tokio::task::AbortHandle,
    share: std::sync::Weak<Share>,
    /// Which share last opened it, so a grace that ends after a new share
    /// was taken leaves it listening.
    generation: u64,
}
type Opened = std::sync::Arc<std::sync::Mutex<Option<std::collections::HashMap<i64, Open>>>>;

/// A share in one bot's socket; the last one dropped starts its grace.
struct Share {
    bot: i64,
    generation: u64,
    expiries: std::sync::Arc<Expiries>,
}

impl Drop for Share {
    fn drop(&mut self) {
        self.expiries.push(self.bot, self.generation);
    }
}

/// When each bot's socket may close: one queue for every bot, in the order
/// the grace started, which is the order it ends since every grace is the
/// same. One task sleeps until the first, so a fleet's socket graces take
/// no task or timer each.
struct Expiries {
    due: std::sync::Mutex<std::collections::VecDeque<(tokio::time::Instant, i64, u64)>>,
    pushed: tokio::sync::Notify,
    grace: Duration,
}

impl Expiries {
    fn push(&self, bot: i64, generation: u64) {
        let deadline = tokio::time::Instant::now() + self.grace;
        let mut due = self.due.lock().unwrap_or_else(|e| e.into_inner());
        due.push_back((deadline, bot, generation));
        if due.len() == 1 {
            self.pushed.notify_one();
        }
    }

    /// Close each socket whose grace has ended with no share taken since.
    /// The check and the unlink run off the runtime thread, under the lock
    /// an open takes, so a socket opened again in the meantime is not the
    /// one removed.
    async fn run(self: std::sync::Arc<Self>, opened: Opened) {
        loop {
            let first = self
                .due
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .front()
                .map(|(deadline, ..)| *deadline);
            match first {
                None => self.pushed.notified().await,
                Some(deadline) => tokio::time::sleep_until(deadline).await,
            }
            let now = tokio::time::Instant::now();
            let ended: Vec<(i64, u64)> = {
                let mut due = self.due.lock().unwrap_or_else(|e| e.into_inner());
                let ready = due.partition_point(|(deadline, ..)| *deadline <= now);
                due.drain(..ready)
                    .map(|(_, bot, generation)| (bot, generation))
                    .collect()
            };
            if ended.is_empty() {
                continue;
            }
            let opened = opened.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let mut opened = opened.lock().unwrap_or_else(|e| e.into_inner());
                let Some(map) = opened.as_mut() else {
                    return;
                };
                for (bot, generation) in ended {
                    if map.get(&bot).is_some_and(|open| {
                        open.generation == generation && open.share.strong_count() == 0
                    }) && let Some(open) = map.remove(&bot)
                    {
                        open.accepting.abort();
                        let _ = std::fs::remove_file(open.path);
                    }
                }
            })
            .await;
        }
    }
}

fn capabilities_with(
    socket: &Path,
    sender: super::session::Sender,
    next: std::sync::Arc<std::sync::atomic::AtomicU64>,
    grace: Duration,
) -> agent_runtime::sandbox::Capabilities {
    let folder = agent_runtime::sandbox::bots_folder(socket);
    let runtime = tokio::runtime::Handle::current();
    // The folder is made ready by the first bot to need it, once the
    // daemon owns its socket.
    let opened: Opened = std::sync::Arc::default();
    let expiries = std::sync::Arc::new(Expiries {
        due: Default::default(),
        pushed: tokio::sync::Notify::new(),
        grace,
    });
    runtime.spawn(expiries.clone().run(opened.clone()));
    let generations = std::sync::atomic::AtomicU64::new(0);
    let (place, own) = (folder.clone(), socket.to_owned());
    let closing = opened.clone();
    agent_runtime::sandbox::Capabilities {
        folder,
        close: std::sync::Arc::new(move |bot| {
            let mut opened = closing.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(open) = opened.as_mut().and_then(|opened| opened.remove(&bot)) {
                open.accepting.abort();
                let _ = std::fs::remove_file(open.path);
            }
        }),
        open: std::sync::Arc::new(move |bot| {
            let mut guard = opened.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                prepare(&place, &own)?;
            }
            let map = guard.get_or_insert_default();
            let share = |generation| {
                std::sync::Arc::new(Share {
                    bot,
                    generation,
                    expiries: expiries.clone(),
                })
            };
            let generation = generations.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if let Some(open) = map.get_mut(&bot) {
                let held = match open.share.upgrade() {
                    Some(held) => held,
                    None => {
                        let held = share(generation);
                        open.share = std::sync::Arc::downgrade(&held);
                        open.generation = generation;
                        held
                    }
                };
                return Ok((open.path.clone(), agent_runtime::sandbox::Listening(held)));
            }
            let path = place.join(bot.to_string());
            let listener = std::os::unix::net::UnixListener::bind(&path)
                .map_err(|_| Error::new("socket_bind_failed"))?;
            listener.set_nonblocking(true)?;
            let listener = {
                let _entered = runtime.enter();
                UnixListener::from_std(listener)?
            };
            let accepting = runtime.spawn(super::session::accept(
                listener,
                sender.clone(),
                next.clone(),
                Some(bot),
                None,
            ));
            let held = share(generation);
            map.insert(
                bot,
                Open {
                    path: path.clone(),
                    accepting: accepting.abort_handle(),
                    share: std::sync::Arc::downgrade(&held),
                    generation,
                },
            );
            Ok((path, agent_runtime::sandbox::Listening(held)))
        }),
        launch: None,
        reached: None,
    }
}

/// The bots' socket folder, the daemon user's alone (whoever owns the
/// daemon's `socket`), with a previous daemon's sockets gone. Another user's
/// folder could hand one bot another's socket, so it is refused.
fn prepare(folder: &Path, socket: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    match std::fs::symlink_metadata(folder) {
        Ok(found) => {
            if !found.is_dir()
                || found.uid() != std::fs::symlink_metadata(socket)?.uid()
                || found.permissions().mode() & 0o077 != 0
            {
                return fail_with(
                    "sandbox_unavailable",
                    format!(
                        "{} must be a folder only the daemon's user may use",
                        folder.display()
                    ),
                );
            }
            for entry in std::fs::read_dir(folder)? {
                let entry = entry?;
                if entry.file_type()?.is_socket() {
                    std::fs::remove_file(entry.path())?;
                }
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(std::fs::DirBuilder::new().mode(0o700).create(folder)?)
        }
        Err(error) => Err(error.into()),
    }
}

/// Listen on `path`, owner-only from the moment the name exists. Whoever
/// can connect has every bot, so a chmod after a bind in place would leave
/// an instant in which another user's connect lands in the backlog and is
/// accepted later. The socket is bound in a folder only the owner may enter
/// (`agent_client::socket::staged`, beside it, under the owner lock), made
/// `0600` there and renamed into place, as the bots' own sockets live in a
/// private folder. No umask is set: it is the whole process's, and a
/// folder another thread made while it was `177` could not be entered.
fn bind_owner_only(path: &Path) -> Result<UnixListener> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let (folder, staged) = agent_client::socket::staged(path);
    if std::os::unix::net::SocketAddr::from_pathname(&staged).is_err() {
        return fail_with(
            "socket_bind_failed",
            format!(
                "{} is too long: the daemon binds at {} first",
                path.display(),
                staged.display()
            ),
        );
    }
    clear_staging(&folder, &staged)?;
    std::fs::DirBuilder::new().mode(0o700).create(&folder)?;
    // The mode as asked, whatever the umask took from it.
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700))?;
    let bound = UnixListener::bind(&staged)
        .map_err(|_| Error::new("socket_bind_failed"))
        .and_then(|listener| {
            std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600))?;
            std::fs::rename(&staged, path)?;
            Ok(listener)
        });
    let _ = std::fs::remove_file(&staged);
    let _ = std::fs::remove_dir(&folder);
    bound
}

/// Remove a staging folder a daemon that died mid-bind left: one that is
/// ours alone and holds nothing but its socket. Anything else there is not
/// a bind's to delete, so the bind is refused and it is left as it is.
fn clear_staging(folder: &Path, staged: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let found = match std::fs::symlink_metadata(folder) {
        Ok(found) => found,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    // SAFETY: geteuid takes no arguments and cannot fail.
    let uid = unsafe { libc::geteuid() };
    let ours = found.is_dir() && found.uid() == uid && found.permissions().mode() & 0o077 == 0;
    let only_its_socket = ours
        && std::fs::read_dir(folder)?.all(|entry| {
            entry.is_ok_and(|entry| {
                entry.path() == staged && entry.file_type().is_ok_and(|kind| kind.is_socket())
            })
        });
    if !only_its_socket {
        return fail_with(
            "socket_bind_failed",
            format!("{} is in the way of the daemon's socket", folder.display()),
        );
    }
    match std::fs::remove_file(staged) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(std::fs::remove_dir(folder)?)
}

/// `lock` once its holder lets it go, by `until`. The wait is the kernel's,
/// on a thread of its own rather than the runtime's; one given up on lets
/// the lock go as soon as it has it.
async fn awaited(lock: File, until: tokio::time::Instant) -> Result<File> {
    let (sender, taken) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("agent-socket-owner".into())
        .spawn(move || {
            let held = loop {
                match lock.lock() {
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    held => break held,
                }
            };
            let _ = sender.send(held.map(|()| lock));
        })?;
    match tokio::time::timeout_at(until, taken).await {
        Ok(Ok(Ok(lock))) => Ok(lock),
        Ok(Ok(Err(error))) => Err(error.into()),
        Ok(Err(_)) | Err(_) => fail("socket_already_owned"),
    }
}

pub struct Owner {
    path: PathBuf,
    identity: (u64, u64),
    _lock: File,
}
impl Owner {
    /// Own `path` and listen on it. With `until`, a lock another daemon
    /// holds is waited for until then rather than refused: the daemon this
    /// one replaces, which lets the socket go as it exits.
    pub async fn bind(
        path: &Path,
        until: Option<tokio::time::Instant>,
    ) -> Result<(Self, UnixListener)> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let path = std::fs::canonicalize(parent)?
            .join(path.file_name().ok_or(Error::new("invalid_socket_path"))?);
        let mut lock_path = path.as_os_str().to_os_string();
        lock_path.push(".owner-lock");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(lock_path)?;
        let lock = match (lock.try_lock(), until) {
            (Ok(()), _) => lock,
            (Err(_), None) => return fail("socket_already_owned"),
            (Err(_), Some(until)) => awaited(lock, until).await?,
        };
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) => {
                if !metadata.file_type().is_socket() {
                    return fail("socket_path_not_socket");
                }
                match tokio::time::timeout(Duration::from_millis(250), UnixStream::connect(&path))
                    .await
                {
                    Ok(Err(error)) if error.kind() == std::io::ErrorKind::ConnectionRefused => {
                        std::fs::remove_file(&path)?;
                    }
                    // An unresponsive or foreign listener must not be displaced.
                    _ => return fail("socket_already_owned"),
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let listener = bind_owner_only(&path)?;
        let metadata = std::fs::symlink_metadata(&path)?;
        Ok((
            Self {
                path,
                identity: (metadata.dev(), metadata.ino()),
                _lock: lock,
            },
            listener,
        ))
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        if let Ok(metadata) = std::fs::symlink_metadata(&self.path)
            && metadata.file_type().is_socket()
            && (metadata.dev(), metadata.ino()) == self.identity
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_socket_is_its_owner_s_alone_and_the_umask_is_untouched() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| {
            std::fs::symlink_metadata(path)
                .unwrap()
                .permissions()
                .mode()
        };
        let directory =
            std::env::temp_dir().join(format!("agent-socket-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let before = directory.join("before");
        File::create(&before).unwrap();
        let path = directory.join("endpoint");
        let (owner, listener) = Owner::bind(&path, None).await.unwrap();
        assert_eq!(mode(&path) & 0o777, 0o600);
        assert_eq!(mode(&directory.join("endpoint.owner-lock")) & 0o777, 0o600);
        assert!(!directory.join("endpoint.b").exists());
        assert!(UnixStream::connect(&path).await.is_ok());
        // What the process makes afterwards takes the umask it had.
        let after = directory.join("after");
        File::create(&after).unwrap();
        assert_eq!(mode(&after), mode(&before));
        drop((owner, listener));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn a_bot_s_socket_listens_while_a_share_lives_and_a_grace_after() {
        let directory =
            Path::new("/tmp").join(format!("agent-socket-shares-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let name = "s".repeat(98 - directory.as_os_str().len() - 1);
        let socket = directory.join(name);
        let _daemon = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let (sender, _receiver) = super::super::session::channel(64);
        let grace = Duration::from_millis(200);
        let capabilities = capabilities_with(&socket, sender, Default::default(), grace);
        assert_ne!(capabilities.folder.parent(), socket.parent());
        let (path, first) = (capabilities.open)(7).unwrap();
        let (again, second) = (capabilities.open)(7).unwrap();
        assert_eq!(path, again);
        assert!(UnixStream::connect(&path).await.is_ok());
        // One share gone: the other keeps it listening past the grace.
        drop(first);
        tokio::time::sleep(grace * 2).await;
        assert!(UnixStream::connect(&path).await.is_ok());
        // A share taken again within the grace keeps it too, and the same
        // listener serves it.
        drop(second);
        tokio::time::sleep(grace / 4).await;
        let (_, third) = (capabilities.open)(7).unwrap();
        tokio::time::sleep(grace * 2).await;
        assert!(UnixStream::connect(&path).await.is_ok());
        // The last share gone: closed after the grace, and opened again on
        // the next use.
        drop(third);
        tokio::time::sleep(grace / 4).await;
        assert!(UnixStream::connect(&path).await.is_ok());
        tokio::time::sleep(grace * 2).await;
        assert!(UnixStream::connect(&path).await.is_err());
        assert!(!path.exists());
        let (path, fourth) = (capabilities.open)(7).unwrap();
        assert!(UnixStream::connect(&path).await.is_ok());
        // Deletion closes it at once, shares or not.
        (capabilities.close)(7);
        assert!(UnixStream::connect(&path).await.is_err());
        drop(fourth);
        std::fs::remove_dir(&capabilities.folder).unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn shutdown_does_not_unlink_a_replacement_socket() {
        let directory =
            std::env::temp_dir().join(format!("agent-socket-owner-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("endpoint");
        let (owner, listener) = Owner::bind(&path, None).await.unwrap();
        let original = directory.join("original");
        std::fs::rename(&path, &original).unwrap();
        let replacement = UnixListener::bind(&path).unwrap();
        drop(owner);
        assert!(UnixStream::connect(&path).await.is_ok());
        drop((listener, replacement));
        std::fs::remove_dir_all(directory).unwrap();
    }

    /// Binding never sets the process's umask, which every thread shares:
    /// a folder another test made while it was `177` was `0600` and could
    /// not be entered (main, 11-21). Linux shows the mask without setting it.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn binding_leaves_the_process_umask_alone() {
        let umask = || {
            std::fs::read_to_string("/proc/self/status")
                .unwrap()
                .lines()
                .find_map(|line| line.strip_prefix("Umask:").map(|m| m.trim().to_owned()))
                .unwrap()
        };
        let directory =
            std::env::temp_dir().join(format!("agent-socket-umask-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let before = umask();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watcher = {
            let (done, before) = (done.clone(), before.clone());
            std::thread::spawn(move || {
                let mut seen = std::collections::BTreeSet::new();
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    seen.insert(umask());
                }
                seen.remove(&before);
                seen
            })
        };
        for n in 0..500 {
            drop(
                Owner::bind(&directory.join(format!("e{n}")), None)
                    .await
                    .unwrap(),
            );
        }
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(watcher.join().unwrap(), Default::default());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn a_stale_staging_folder_is_cleared_and_anything_else_there_is_left() {
        let directory =
            std::env::temp_dir().join(format!("agent-socket-staging-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        // A daemon that died mid-bind: its private folder and socket.
        let path = directory.join("endpoint");
        let (folder, staged) = agent_client::socket::staged(&path);
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&folder)
                .unwrap();
        }
        drop(std::os::unix::net::UnixListener::bind(&staged).unwrap());
        let bound = Owner::bind(&path, None).await.unwrap();
        assert!(!folder.exists());
        drop(bound);
        // Someone's own folder by that name is never deleted.
        let other = directory.join("other");
        let (theirs, _) = agent_client::socket::staged(&other);
        std::fs::create_dir(&theirs).unwrap();
        std::fs::write(theirs.join("notes"), "keep").unwrap();
        let refused = Owner::bind(&other, None).await.err().unwrap();
        assert_eq!(refused.code, "socket_bind_failed");
        assert_eq!(
            std::fs::read_to_string(theirs.join("notes")).unwrap(),
            "keep"
        );
        // Nor a file.
        let file = directory.join("file");
        let (blocking, _) = agent_client::socket::staged(&file);
        std::fs::write(&blocking, "keep").unwrap();
        assert!(Owner::bind(&file, None).await.is_err());
        assert_eq!(std::fs::read_to_string(&blocking).unwrap(), "keep");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn a_socket_with_no_room_to_stage_is_refused_by_name() {
        let directory = Path::new("/tmp").join(format!("agent-socket-room-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        // Fits the address limit itself, not with the staging folder.
        let limit = if cfg!(target_os = "linux") { 107 } else { 103 };
        let name = "s".repeat(limit - directory.as_os_str().len() - 1);
        let path = directory.join(name);
        assert!(std::os::unix::net::SocketAddr::from_pathname(&path).is_ok());
        let refused = Owner::bind(&path, None).await.err().unwrap();
        assert_eq!(refused.code, "socket_bind_failed");
        assert!(refused.to_string().contains("too long"), "{refused}");
        std::fs::remove_dir_all(directory).unwrap();
    }
}
