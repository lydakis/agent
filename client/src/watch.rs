//! Files and folders the kernel tells about when they may have changed:
//! inotify on Linux and kqueue on macOS, so a watch costs nothing between
//! changes (no polling). The daemon watches its providers' config
//! ([`file`]); Sonny's lookout watches the follows folder ([`Folder`]).
//!
//! A notice says only that something may have changed; the reader compares
//! what it reads now with what it read last. Any number of changes before
//! the reader looks are one notice.
//!
//! The kernel queues a notice in the write itself (the rename that puts a
//! file in place, or the close that ends a write), before the writer goes
//! on. So whatever a writer finished before it told anyone, by a socket or
//! otherwise, is in the queue when the telling arrives: [`Folder::take`]
//! reads the queue without waiting.
//!
//! On Linux a folder's watch also names an entry whose permissions or
//! times changed. On macOS it says only that an entry came, went or was
//! renamed over, never which; and a file edited in place (`>>` by hand) or
//! whose permissions changed is told only where the file itself is
//! watched, as [`file`] does.
use std::collections::HashSet;
use std::ffi::OsString;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc;

/// A receiver told, at most one notice pending, each time `path` may have
/// changed. The folder is watched, not only the file, since an editor or a
/// settings writer usually replaces a file by renaming another over it.
/// None where the platform has no watch or the folder cannot be watched;
/// the file is then read at start only.
pub async fn file(path: &Path) -> Option<mpsc::Receiver<()>> {
    // What touches the filesystem runs off the runtime thread; only the
    // descriptor's registration with the runtime stays on it.
    let given = path.to_owned();
    let prepared = tokio::task::spawn_blocking(move || imp::prepare(&given))
        .await
        .ok()?
        .ok()?;
    let (sender, receiver) = mpsc::channel(1);
    imp::spawn(path.to_owned(), prepared, sender).ok()?;
    Some(receiver)
}

/// What changed in a watched folder since the last look.
#[derive(Debug, PartialEq, Eq)]
pub enum Changed {
    /// Nothing.
    None,
    /// The entries of these names: written, renamed in or out, or removed.
    Names(HashSet<OsString>),
    /// Any of them: the kernel did not say which (macOS, or a queue that
    /// overflowed), so every entry is to be looked at.
    Any,
    /// The watch ended, as when the folder was removed or moved: every
    /// entry is to be looked at, and the folder watched again if it can be.
    Ended,
}

/// A folder's watch for a loop that polls its own descriptor (as Sonny's
/// scheduler does with `poll(2)`), without a tokio runtime.
pub struct Dir {
    fd: OwnedFd,
    /// The macOS watch needs the folder open as long as it watches.
    #[cfg(target_os = "macos")]
    _folder: OwnedFd,
}

impl Dir {
    /// The folder watched, or why not: a platform with no watch, or a
    /// folder that cannot be watched.
    pub fn new(folder: &Path) -> std::io::Result<Self> {
        imp::dir(folder)
    }

    /// Takes every notice queued, without waiting.
    pub fn take(&self) -> Changed {
        imp::take_dir(self)
    }
}

impl AsRawFd for Dir {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.fd.as_raw_fd()
    }
}

/// A folder's watch: a descriptor the kernel makes readable once a change
/// is queued, and read without waiting by [`Folder::take`]. Entries inside
/// a folder within it are not told.
pub struct Folder {
    fd: Arc<AsyncFd<OwnedFd>>,
    /// The macOS watch needs the folder open as long as it watches.
    #[cfg(target_os = "macos")]
    _folder: OwnedFd,
}

impl Folder {
    /// The folder watched, or why not: a platform with no watch, or a
    /// folder that cannot be watched. Must run on the runtime.
    pub fn new(folder: &Path) -> std::io::Result<Folder> {
        imp::folder(folder)
    }

    /// What to wait on: readable once a change is queued. Clear its
    /// readiness before [`Folder::take`], so a change after the take makes
    /// it readable again.
    pub fn ready(&self) -> Arc<AsyncFd<OwnedFd>> {
        self.fd.clone()
    }

    /// Takes every notice queued, without waiting.
    pub fn take(&self) -> Changed {
        imp::take(self)
    }
}

/// What changed among a [`Paths`] watcher's watched paths since the last look.
#[derive(Debug, PartialEq, Eq)]
pub enum PathEvents {
    /// Nothing.
    None,
    /// These keys' paths (or an ancestor or link target they depend on) may
    /// have changed.
    Keys(HashSet<String>),
    /// Any of them: the kernel queue overflowed, so every path is to be
    /// looked at.
    All,
    /// The watcher descriptor failed and must be replaced.
    Ended,
}

/// Many watched paths (files, folders, links, or paths not yet created) on
/// one kernel descriptor, polled with `poll(2)` without a tokio runtime.
pub struct Paths {
    inner: imp::Paths,
}

impl Paths {
    /// A new watcher holding one kernel descriptor, or why not on this
    /// platform.
    pub fn new() -> std::io::Result<Self> {
        Ok(Self {
            inner: imp::Paths::new()?,
        })
    }

    /// Watch `path` under `key`, replacing any earlier watch for `key`.
    /// When `path`'s parent does not exist yet, watches its nearest existing
    /// ancestor so creating the missing folders wakes `key`.
    pub fn set(&mut self, key: &str, path: &Path) -> std::io::Result<()> {
        self.inner.set(key, path)
    }

    /// Stop watching `key`, freeing any kernel watch no other key uses.
    pub fn remove(&mut self, key: &str) {
        self.inner.remove(key);
    }

    /// Takes every notice queued, without waiting.
    pub fn take(&mut self) -> PathEvents {
        self.inner.take()
    }
}

impl AsRawFd for Paths {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.inner.as_raw_fd()
    }
}

/// Tells the receiver without waiting: one pending notice covers any number
/// of changes, since each reads the file whole.
fn notify(sender: &mpsc::Sender<()>) -> bool {
    !matches!(
        sender.try_send(()),
        Err(mpsc::error::TrySendError::Closed(_))
    )
}

fn split(path: &Path) -> std::io::Result<(PathBuf, OsString)> {
    match (path.parent(), path.file_name()) {
        (Some(folder), Some(name)) if !folder.as_os_str().is_empty() => {
            Ok((folder.to_owned(), name.to_owned()))
        }
        _ => Err(std::io::Error::from(std::io::ErrorKind::InvalidInput)),
    }
}

/// The nearest existing ancestor folder of `path` and the missing entry
/// directly inside it, so watching the ancestor wakes when that entry appears.
fn ancestor(path: &Path) -> Option<(PathBuf, OsString)> {
    let mut cur = path;
    loop {
        let parent = cur.parent()?;
        let name = cur.file_name()?;
        if parent.as_os_str().is_empty() {
            return None;
        }
        if std::fs::metadata(parent).is_ok_and(|m| m.is_dir()) {
            return Some((parent.to_owned(), name.to_owned()));
        }
        cur = parent;
    }
}

fn c_path(path: &Path) -> std::io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))
}

#[cfg(target_os = "linux")]
mod imp {
    use super::{
        AsRawFd, AsyncFd, Changed, Dir, Folder, OwnedFd, PathEvents, ancestor, c_path, notify,
        split,
    };
    use std::collections::{HashMap, HashSet};
    use std::ffi::OsString;
    use std::os::fd::{FromRawFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use tokio::sync::mpsc;

    /// A write closed, or an entry moved in, moved out or removed in a
    /// folder: never a plain modify, so a write is told once, as it ends,
    /// and a log appended beside it costs no wakeup.
    const ENTRIES: u32 =
        libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_MOVED_FROM | libc::IN_DELETE;

    fn inotify() -> std::io::Result<OwnedFd> {
        // SAFETY: inotify_init1 takes flags only and returns a new fd or -1.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: fd was just returned to this process and is owned here.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// Watches `folder` for `mask`: the watch descriptor.
    fn watch(fd: RawFd, folder: &Path, mask: u32) -> std::io::Result<i32> {
        let folder = c_path(folder)?;
        // SAFETY: fd is a live inotify fd and folder a NUL-terminated path.
        let wd = unsafe { libc::inotify_add_watch(fd, folder.as_ptr(), mask) };
        if wd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(wd)
    }

    /// Every event queued, read without waiting, each handed to `each` as
    /// its watch, mask and name: an error but the queue running dry.
    fn read(fd: RawFd, mut each: impl FnMut(i32, u32, &[u8])) -> std::io::Result<()> {
        // Room for many events at once; each is a header and a name.
        let mut buffer = [0u8; 16 * 1024];
        loop {
            // SAFETY: buffer is writable for its length.
            let read = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
            if read < 0 {
                let error = std::io::Error::last_os_error();
                match error.kind() {
                    std::io::ErrorKind::WouldBlock => return Ok(()),
                    std::io::ErrorKind::Interrupted => continue,
                    _ => return Err(error),
                }
            }
            let read = read as usize;
            let mut at = 0;
            const HEADER: usize = std::mem::size_of::<libc::inotify_event>();
            while at + HEADER <= read {
                // SAFETY: the kernel wrote a whole event at `at`; it may be
                // unaligned, so it is read unaligned.
                let event: libc::inotify_event =
                    unsafe { std::ptr::read_unaligned(buffer[at..].as_ptr().cast()) };
                let end = (at + HEADER + event.len as usize).min(read);
                let named = &buffer[at + HEADER..end];
                let named = &named[..named.iter().position(|b| *b == 0).unwrap_or(named.len())];
                at = end;
                each(event.wd, event.mask, named);
            }
        }
    }

    pub(super) fn dir(folder: &Path) -> std::io::Result<Dir> {
        let fd = inotify()?;
        // An entry's permissions put right is a change too: a file that
        // could not be read is read again.
        let entries = ENTRIES | libc::IN_ATTRIB;
        let mask = entries | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_ONLYDIR;
        watch(fd.as_raw_fd(), folder, mask)?;
        Ok(Dir { fd })
    }

    fn take_fd(fd: RawFd) -> Changed {
        let mut names = HashSet::new();
        let (mut any, mut ended) = (false, false);
        let read = read(fd, |_, mask, named| {
            let gone = libc::IN_IGNORED | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF;
            if mask & gone != 0 {
                ended = true;
            } else if mask & libc::IN_Q_OVERFLOW != 0 {
                any = true;
            } else if !named.is_empty() {
                names.insert(OsString::from(std::ffi::OsStr::from_bytes(named)));
            }
        });
        match (read.is_err() || ended, any, names.is_empty()) {
            (true, ..) => Changed::Ended,
            (_, true, _) => Changed::Any,
            (_, _, true) => Changed::None,
            _ => Changed::Names(names),
        }
    }

    pub(super) fn take_dir(dir: &Dir) -> Changed {
        take_fd(dir.fd.as_raw_fd())
    }

    pub(super) fn folder(folder: &Path) -> std::io::Result<Folder> {
        let Dir { fd } = dir(folder)?;
        // SAFETY: the OwnedFd is open, and it keeps the one descriptor
        // until the AsyncFd that owns it drops.
        let fd = unsafe { AsyncFd::register_with_interest(fd, tokio::io::Interest::READABLE) }
            .map_err(std::io::Error::from)?;
        Ok(Folder { fd: Arc::new(fd) })
    }

    pub(super) fn take(folder: &Folder) -> Changed {
        take_fd(folder.fd.get_ref().as_raw_fd())
    }

    const PATH_MASK: u32 =
        ENTRIES | libc::IN_CREATE | libc::IN_ATTRIB | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF;

    pub(super) struct Paths {
        fd: OwnedFd,
        /// Per watch descriptor: `(key, entry_name_filter)` pairs. `None`
        /// filter matches any change inside a watched folder itself.
        by_wd: HashMap<i32, Vec<(String, Option<OsString>)>>,
        by_key: HashMap<String, Vec<i32>>,
    }

    impl Paths {
        pub(super) fn new() -> std::io::Result<Self> {
            Ok(Self {
                fd: inotify()?,
                by_wd: HashMap::new(),
                by_key: HashMap::new(),
            })
        }

        pub(super) fn set(&mut self, key: &str, path: &Path) -> std::io::Result<()> {
            // Collect desired `(folder, entry_filter)` targets for `path`.
            let mut want: Vec<(PathBuf, Option<OsString>)> = Vec::new();
            let mut is_dir = false;
            if let Some((parent, name)) = ancestor(path) {
                let exact_parent = path.parent().is_some_and(|p| p == parent);
                want.push((parent, Some(name)));
                if exact_parent {
                    is_dir = std::fs::metadata(path).is_ok_and(|m| m.is_dir());
                    if is_dir {
                        want.push((path.to_owned(), None));
                    }
                }
            } else if std::fs::metadata(path).is_ok_and(|m| m.is_dir()) {
                is_dir = true;
                want.push((path.to_owned(), None));
            } else {
                return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
            }
            // Symlink target: edits through a link change the target without
            // touching the link's own parent folder.
            if let Ok(resolved) = std::fs::canonicalize(path)
                && resolved != path
            {
                if let Ok((folder, name)) = split(&resolved) {
                    want.push((folder, Some(name)));
                }
                if is_dir || std::fs::metadata(&resolved).is_ok_and(|m| m.is_dir()) {
                    want.push((resolved, None));
                }
            }

            // Register new watches before removing old ones so shared or
            // unchanged folders never have an unwatched gap.
            let raw = self.fd.as_raw_fd();
            let mut added: Vec<(i32, Option<OsString>)> = Vec::with_capacity(want.len());
            for (i, (dir, filter)) in want.iter().enumerate() {
                match watch(raw, dir, PATH_MASK) {
                    Ok(wd) => {
                        if !added.iter().any(|(w, f)| *w == wd && f == filter) {
                            added.push((wd, filter.clone()));
                        }
                    }
                    Err(err) if i == 0 => {
                        // Primary watch failed: clean up nothing added yet.
                        return Err(err);
                    }
                    // Secondary watch (e.g. symlink target or dir gone mid-sync):
                    // keep the primary watch.
                    Err(_) => {}
                }
            }

            let old_wds = self.by_key.remove(key).unwrap_or_default();
            for &wd in &old_wds {
                if let Some(entries) = self.by_wd.get_mut(&wd) {
                    entries.retain(|(k, _)| k != key);
                }
            }
            let mut new_wds = Vec::with_capacity(added.len());
            for (wd, filter) in added {
                self.by_wd
                    .entry(wd)
                    .or_default()
                    .push((key.to_owned(), filter));
                if !new_wds.contains(&wd) {
                    new_wds.push(wd);
                }
            }
            self.by_key.insert(key.to_owned(), new_wds);
            for wd in old_wds {
                if self.by_wd.get(&wd).is_some_and(Vec::is_empty) {
                    self.by_wd.remove(&wd);
                    // SAFETY: raw is a live inotify fd owned by self.
                    unsafe { libc::inotify_rm_watch(raw, wd) };
                }
            }
            Ok(())
        }

        pub(super) fn remove(&mut self, key: &str) {
            let Some(wds) = self.by_key.remove(key) else {
                return;
            };
            let raw = self.fd.as_raw_fd();
            for wd in wds {
                if let Some(entries) = self.by_wd.get_mut(&wd) {
                    entries.retain(|(k, _)| k != key);
                    if entries.is_empty() {
                        self.by_wd.remove(&wd);
                        // SAFETY: raw is a live inotify fd owned by self.
                        unsafe { libc::inotify_rm_watch(raw, wd) };
                    }
                }
            }
        }

        pub(super) fn take(&mut self) -> PathEvents {
            let mut keys = HashSet::new();
            let mut all = false;
            let mut gone_wds = Vec::new();
            let raw = self.fd.as_raw_fd();
            let res = read(raw, |wd, mask, named| {
                if mask & libc::IN_Q_OVERFLOW != 0 {
                    all = true;
                    return;
                }
                let gone = libc::IN_IGNORED | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF;
                if mask & gone != 0 {
                    if let Some(entries) = self.by_wd.get(&wd) {
                        for (k, _) in entries {
                            keys.insert(k.clone());
                        }
                    }
                    if mask & libc::IN_IGNORED != 0 {
                        gone_wds.push(wd);
                    }
                    return;
                }
                let Some(entries) = self.by_wd.get(&wd) else {
                    return;
                };
                let named_os = std::ffi::OsStr::from_bytes(named);
                for (k, filter) in entries {
                    if filter.is_none() || filter.as_deref() == Some(named_os) {
                        keys.insert(k.clone());
                    }
                }
            });
            for wd in gone_wds {
                if let Some(entries) = self.by_wd.remove(&wd) {
                    for (k, _) in entries {
                        if let Some(wds) = self.by_key.get_mut(&k) {
                            wds.retain(|&w| w != wd);
                        }
                    }
                }
            }
            if res.is_err() {
                return PathEvents::Ended;
            }
            if all {
                return PathEvents::All;
            }
            if keys.is_empty() {
                PathEvents::None
            } else {
                PathEvents::Keys(keys)
            }
        }

        pub(super) fn as_raw_fd(&self) -> RawFd {
            self.fd.as_raw_fd()
        }
    }

    /// Watches the folder `path` is in for entries named as it is: the
    /// watch descriptor and the name.
    fn add(fd: RawFd, path: &Path) -> std::io::Result<(i32, OsString)> {
        let (folder, name) = split(path)?;
        Ok((watch(fd, &folder, ENTRIES | libc::IN_CREATE)?, name))
    }

    /// The descriptor and its watches, made off the runtime thread: adding
    /// a watch resolves a path.
    pub struct Prepared {
        fd: OwnedFd,
        names: HashMap<i32, Vec<OsString>>,
        own: i32,
        target: Option<PathBuf>,
    }

    pub fn prepare(path: &Path) -> std::io::Result<Prepared> {
        let fd = inotify()?;
        // The name given, which a link swapped or a file renamed over
        // changes, and what it resolves to, which an edit through a link
        // (into a dotfiles checkout) changes without touching the name.
        let mut names: HashMap<i32, Vec<OsString>> = HashMap::new();
        let (own, name) = add(fd.as_raw_fd(), path)?;
        names.entry(own).or_default().push(name);
        let target = std::fs::canonicalize(path).ok();
        if let Some(resolved) = &target
            && let Ok((wd, name)) = add(fd.as_raw_fd(), resolved)
        {
            names.entry(wd).or_default().push(name);
        }
        Ok(Prepared {
            fd,
            names,
            own,
            target,
        })
    }

    pub fn spawn(
        path: PathBuf,
        prepared: Prepared,
        sender: mpsc::Sender<()>,
    ) -> std::io::Result<()> {
        let Prepared {
            fd,
            mut names,
            own,
            mut target,
        } = prepared;
        // SAFETY: the OwnedFd is open, and it keeps the one descriptor
        // until the AsyncFd that owns it drops.
        let fd = unsafe { AsyncFd::register_with_interest(fd, tokio::io::Interest::READABLE) }
            .map_err(std::io::Error::from)?;
        tokio::spawn(async move {
            loop {
                let Ok(mut ready) = fd.readable().await else {
                    return;
                };
                let (mut changed, mut gone) = (false, false);
                let read = read(fd.get_ref().as_raw_fd(), |wd, mask, named| {
                    if mask & libc::IN_Q_OVERFLOW != 0 {
                        changed = true;
                        return;
                    }
                    if mask & libc::IN_IGNORED != 0 {
                        names.remove(&wd);
                        // The folder of the name given went away: nothing
                        // more will come.
                        gone |= wd == own;
                        return;
                    }
                    changed |= names
                        .get(&wd)
                        .is_some_and(|names| names.iter().any(|name| named == name.as_bytes()));
                });
                if read.is_err() || gone {
                    return;
                }
                ready.clear_ready();
                if !changed {
                    continue;
                }
                // The link may name another file now: watch that one too.
                // Resolving and watching touch the filesystem: off the
                // runtime thread. The descriptor outlives the wait.
                let (raw, given, was) = (fd.get_ref().as_raw_fd(), path.clone(), target.clone());
                let found = tokio::task::spawn_blocking(move || {
                    let resolved = std::fs::canonicalize(&given).ok()?;
                    let added = (Some(&resolved) != was.as_ref())
                        .then(|| add(raw, &resolved).ok())
                        .flatten();
                    Some((resolved, added))
                })
                .await
                .ok()
                .flatten();
                if let Some((resolved, added)) = found {
                    target = Some(resolved);
                    if let Some((wd, name)) = added {
                        let names = names.entry(wd).or_default();
                        if !names.contains(&name) {
                            names.push(name);
                        }
                    }
                }
                if !notify(&sender) {
                    return;
                }
            }
        });
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::{
        AsRawFd, AsyncFd, Changed, Dir, Folder, OwnedFd, PathEvents, ancestor, c_path, notify,
        split,
    };
    use std::collections::{HashMap, HashSet};
    use std::os::fd::{FromRawFd, RawFd};
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use tokio::sync::mpsc;

    fn open_events(path: &Path) -> std::io::Result<OwnedFd> {
        let path = c_path(path)?;
        // SAFETY: path is NUL-terminated; O_EVTONLY opens for events only.
        let fd = unsafe { libc::open(path.as_ptr(), libc::O_EVTONLY | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: fd was just returned to this process and is owned here.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn kqueue() -> std::io::Result<OwnedFd> {
        // SAFETY: kqueue takes no arguments and returns a new fd or -1.
        let queue = unsafe { libc::kqueue() };
        if queue < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: queue was just returned to this process and is owned here.
        let queue = unsafe { OwnedFd::from_raw_fd(queue) };
        // SAFETY: fcntl on a live fd this process owns.
        unsafe {
            let flags = libc::fcntl(queue.as_raw_fd(), libc::F_GETFD);
            libc::fcntl(queue.as_raw_fd(), libc::F_SETFD, flags | libc::FD_CLOEXEC);
            let flags = libc::fcntl(queue.as_raw_fd(), libc::F_GETFL);
            libc::fcntl(queue.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        Ok(queue)
    }

    fn register(queue: &OwnedFd, watched: &OwnedFd, flags: u32) -> std::io::Result<()> {
        // SAFETY: an all-zero kevent is valid; the fields set below follow.
        let mut change: libc::kevent = unsafe { std::mem::zeroed() };
        change.ident = watched.as_raw_fd() as libc::uintptr_t;
        change.filter = libc::EVFILT_VNODE;
        change.flags = libc::EV_ADD | libc::EV_CLEAR;
        change.fflags = flags;
        // SAFETY: one change in, no events out, on a live kqueue.
        let added = unsafe {
            libc::kevent(
                queue.as_raw_fd(),
                &change,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        match added {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        }
    }

    /// Takes every event the queue holds without waiting, calling `each` with
    /// each event's descriptor and flags. Returns false if the queue failed.
    fn drain_each(queue: &OwnedFd, mut each: impl FnMut(RawFd, u32)) -> bool {
        // SAFETY: an all-zero kevent array is valid output space.
        let mut events: [libc::kevent; 16] = unsafe { std::mem::zeroed() };
        let none = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        loop {
            // SAFETY: no changes in, up to 16 events out, no wait.
            let count = unsafe {
                libc::kevent(
                    queue.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    events.len() as libc::c_int,
                    &none,
                )
            };
            match count {
                ..0 if std::io::Error::last_os_error().kind()
                    == std::io::ErrorKind::Interrupted =>
                {
                    continue;
                }
                ..0 => return false,
                0 => return true,
                _ => {
                    for event in &events[..count as usize] {
                        each(event.ident as RawFd, event.fflags | libc::NOTE_WRITE);
                    }
                }
            }
        }
    }

    /// Takes every event the queue holds without waiting: what they said,
    /// all their flags together (0 for none), or none if the queue failed.
    fn drain(queue: &OwnedFd) -> Option<u32> {
        let mut said = 0;
        drain_each(queue, |_, flags| said |= flags).then_some(said)
    }

    /// The folder itself removed, moved or unmounted.
    const GONE: u32 = libc::NOTE_DELETE | libc::NOTE_RENAME | libc::NOTE_REVOKE;

    pub(super) fn dir(folder: &Path) -> std::io::Result<Dir> {
        let opened = open_events(folder)?;
        let queue = kqueue()?;
        // An entry came, went or was renamed over (the folder's write).
        register(&queue, &opened, libc::NOTE_WRITE | GONE)?;
        Ok(Dir {
            fd: queue,
            _folder: opened,
        })
    }

    fn take_queue(queue: &OwnedFd) -> Changed {
        match drain(queue) {
            None => Changed::Ended,
            Some(said) if said & GONE != 0 => Changed::Ended,
            Some(0) => Changed::None,
            Some(_) => Changed::Any,
        }
    }

    pub(super) fn take_dir(dir: &Dir) -> Changed {
        take_queue(&dir.fd)
    }

    pub(super) fn folder(folder: &Path) -> std::io::Result<Folder> {
        let Dir { fd, _folder } = dir(folder)?;
        // SAFETY: the OwnedFd is open, and it keeps the one descriptor
        // until the AsyncFd that owns it drops. Readable only: a kqueue
        // has no write side, and asking for one fails the registration.
        let fd = unsafe { AsyncFd::register_with_interest(fd, tokio::io::Interest::READABLE) }
            .map_err(std::io::Error::from)?;
        Ok(Folder {
            fd: Arc::new(fd),
            _folder,
        })
    }

    pub(super) fn take(folder: &Folder) -> Changed {
        take_queue(folder.fd.get_ref())
    }

    const FILE: u32 = libc::NOTE_WRITE
        | libc::NOTE_EXTEND
        | libc::NOTE_ATTRIB
        | libc::NOTE_DELETE
        | libc::NOTE_RENAME;

    #[allow(clippy::unnecessary_cast)]
    fn fd_identity(fd: RawFd) -> Option<(u64, u64)> {
        // SAFETY: zeroed stat is valid output space for fstat on an open fd.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } == 0 {
            Some((st.st_dev as u64, st.st_ino as u64))
        } else {
            None
        }
    }

    struct WatchedNode {
        fd: OwnedFd,
        identity: Option<(u64, u64)>,
        keys: HashSet<String>,
    }

    pub(super) struct Paths {
        queue: OwnedFd,
        by_path: HashMap<PathBuf, WatchedNode>,
        by_fd: HashMap<RawFd, PathBuf>,
        by_key: HashMap<String, Vec<PathBuf>>,
    }

    impl Paths {
        pub(super) fn new() -> std::io::Result<Self> {
            Ok(Self {
                queue: kqueue()?,
                by_path: HashMap::new(),
                by_fd: HashMap::new(),
                by_key: HashMap::new(),
            })
        }

        fn watch_node(&mut self, path: &Path, flags: u32, key: &str) -> std::io::Result<()> {
            let now_id = std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()));
            let stale = self
                .by_path
                .get(path)
                .is_some_and(|node| node.identity != now_id);
            if stale && let Some(mut old) = self.by_path.remove(path) {
                self.by_fd.remove(&old.fd.as_raw_fd());
                let fd = open_events(path)?;
                register(&self.queue, &fd, flags)?;
                let raw = fd.as_raw_fd();
                old.identity = fd_identity(raw);
                old.fd = fd;
                old.keys.insert(key.to_owned());
                self.by_fd.insert(raw, path.to_owned());
                self.by_path.insert(path.to_owned(), old);
                return Ok(());
            }
            if let Some(node) = self.by_path.get_mut(path) {
                node.keys.insert(key.to_owned());
                return Ok(());
            }
            let fd = open_events(path)?;
            register(&self.queue, &fd, flags)?;
            let raw = fd.as_raw_fd();
            let identity = fd_identity(raw);
            let mut keys = HashSet::new();
            keys.insert(key.to_owned());
            self.by_fd.insert(raw, path.to_owned());
            self.by_path
                .insert(path.to_owned(), WatchedNode { fd, identity, keys });
            Ok(())
        }

        pub(super) fn set(&mut self, key: &str, path: &Path) -> std::io::Result<()> {
            let mut want: Vec<(PathBuf, u32)> = Vec::new();
            if let Some((parent, _)) = ancestor(path) {
                let exact_parent = path.parent().is_some_and(|p| p == parent);
                want.push((parent, libc::NOTE_WRITE | GONE));
                if exact_parent && std::fs::metadata(path).is_ok() {
                    want.push((path.to_owned(), FILE | libc::NOTE_REVOKE));
                }
            } else if std::fs::metadata(path).is_ok() {
                want.push((path.to_owned(), FILE | libc::NOTE_REVOKE));
            } else {
                return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
            }

            let mut added = Vec::with_capacity(want.len());
            for (i, (target, flags)) in want.iter().enumerate() {
                match self.watch_node(target, *flags, key) {
                    Ok(()) => added.push(target.clone()),
                    Err(err) if i == 0 => return Err(err),
                    Err(_) => {}
                }
            }
            let old = self
                .by_key
                .insert(key.to_owned(), added.clone())
                .unwrap_or_default();
            for p in old {
                if added.contains(&p) {
                    continue;
                }
                if let Some(node) = self.by_path.get_mut(&p) {
                    node.keys.remove(key);
                    if node.keys.is_empty()
                        && let Some(removed) = self.by_path.remove(&p)
                    {
                        self.by_fd.remove(&removed.fd.as_raw_fd());
                    }
                }
            }
            Ok(())
        }

        pub(super) fn remove(&mut self, key: &str) {
            let Some(paths) = self.by_key.remove(key) else {
                return;
            };
            for p in paths {
                if let Some(node) = self.by_path.get_mut(&p) {
                    node.keys.remove(key);
                    if node.keys.is_empty()
                        && let Some(removed) = self.by_path.remove(&p)
                    {
                        self.by_fd.remove(&removed.fd.as_raw_fd());
                    }
                }
            }
        }

        pub(super) fn take(&mut self) -> PathEvents {
            let mut keys = HashSet::new();
            let ok = drain_each(&self.queue, |fd, _| {
                if let Some(path) = self.by_fd.get(&fd)
                    && let Some(node) = self.by_path.get(path)
                {
                    for k in &node.keys {
                        keys.insert(k.clone());
                    }
                }
            });
            if !ok {
                return PathEvents::Ended;
            }
            if keys.is_empty() {
                PathEvents::None
            } else {
                PathEvents::Keys(keys)
            }
        }

        pub(super) fn as_raw_fd(&self) -> RawFd {
            self.queue.as_raw_fd()
        }
    }

    /// The queue and the descriptors it watches, made off the runtime
    /// thread: opening them resolves paths.
    pub struct Prepared {
        queue: OwnedFd,
        folder: OwnedFd,
        file: Option<OwnedFd>,
    }

    pub fn prepare(path: &Path) -> std::io::Result<Prepared> {
        let (folder, _) = split(path)?;
        let queue = kqueue()?;
        // The folder's entries (a file renamed into place), and the file
        // itself while it is there (written in place). The file is opened
        // through a link, so an edit to the file a link names is told too,
        // and a file renamed over that one ends its watch and is reopened.
        let folder = open_events(&folder)?;
        register(&queue, &folder, libc::NOTE_WRITE)?;
        let file = open_events(path).ok();
        if let Some(file) = &file {
            register(&queue, file, FILE)?;
        }
        Ok(Prepared {
            queue,
            folder,
            file,
        })
    }

    pub fn spawn(
        path: PathBuf,
        prepared: Prepared,
        sender: mpsc::Sender<()>,
    ) -> std::io::Result<()> {
        let Prepared {
            queue,
            folder,
            mut file,
        } = prepared;
        // SAFETY: the OwnedFd is open, and it keeps the one descriptor
        // until the AsyncFd that owns it drops. Readable only: a kqueue
        // has no write side, and asking for one fails the registration.
        let queue =
            unsafe { AsyncFd::register_with_interest(queue, tokio::io::Interest::READABLE) }
                .map_err(std::io::Error::from)?;
        tokio::spawn(async move {
            let _folder = folder;
            loop {
                let Ok(mut ready) = queue.readable().await else {
                    return;
                };
                let Some(said) = drain(queue.get_ref()) else {
                    return;
                };
                ready.clear_ready();
                drop(ready);
                if said != 0 {
                    // A write in place is told as it happens, not as it
                    // ends: let it finish before the file is read.
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    // The file may be another inode now: watch the one
                    // there, the old one's watch ending as it closes.
                    drop(file.take());
                    // Opening resolves the path: off the runtime thread.
                    let given = path.clone();
                    file = tokio::task::spawn_blocking(move || open_events(&given).ok())
                        .await
                        .ok()
                        .flatten();
                    if let Some(file) = &file
                        && register(queue.get_ref(), file, FILE).is_err()
                    {
                        return;
                    }
                    if !notify(&sender) {
                        return;
                    }
                }
            }
        });
        Ok(())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod imp {
    use super::{Changed, Dir, Folder, PathEvents};
    use std::os::fd::RawFd;
    use std::path::{Path, PathBuf};
    use tokio::sync::mpsc;

    pub struct Prepared;

    pub fn prepare(_: &Path) -> std::io::Result<Prepared> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }

    pub fn spawn(_: PathBuf, _: Prepared, _: mpsc::Sender<()>) -> std::io::Result<()> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }

    pub(super) fn dir(_: &Path) -> std::io::Result<Dir> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }

    pub(super) fn take_dir(_: &Dir) -> Changed {
        Changed::None
    }

    pub(super) fn folder(_: &Path) -> std::io::Result<Folder> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }

    pub(super) fn take(_: &Folder) -> Changed {
        Changed::None
    }

    pub(super) struct Paths;

    impl Paths {
        pub(super) fn new() -> std::io::Result<Self> {
            Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
        }
        pub(super) fn set(&mut self, _: &str, _: &Path) -> std::io::Result<()> {
            Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
        }
        pub(super) fn remove(&mut self, _: &str) {}
        pub(super) fn take(&mut self) -> PathEvents {
            PathEvents::None
        }
        pub(super) fn as_raw_fd(&self) -> RawFd {
            -1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Changed, Folder};
    use std::time::Duration;

    async fn told(receiver: &mut tokio::sync::mpsc::Receiver<()>) -> bool {
        // A watcher that ended closes the channel, which tells nothing.
        matches!(
            tokio::time::timeout(Duration::from_secs(5), receiver.recv()).await,
            Ok(Some(()))
        )
    }

    async fn drained(receiver: &mut tokio::sync::mpsc::Receiver<()>) {
        while matches!(
            tokio::time::timeout(Duration::from_millis(200), receiver.recv()).await,
            Ok(Some(()))
        ) {}
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("watch-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn a_write_in_place_and_a_rename_over_the_file_are_both_told() {
        let dir = scratch("file");
        let path = dir.join("config.toml");
        std::fs::write(&path, "a = 1\n").unwrap();
        let mut receiver = super::file(&path).await.unwrap();
        std::fs::write(&path, "a = 2\n").unwrap();
        assert!(told(&mut receiver).await, "write in place");
        // Drain what one write may have told twice.
        drained(&mut receiver).await;
        std::fs::write(dir.join(".config.toml.tmp"), "a = 3\n").unwrap();
        std::fs::rename(dir.join(".config.toml.tmp"), &path).unwrap();
        assert!(told(&mut receiver).await, "rename over");
        drained(&mut receiver).await;
        // A rewrite after the rename is still told: the new file is watched.
        std::fs::write(&path, "a = 4\n").unwrap();
        assert!(told(&mut receiver).await, "write after rename");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn an_edit_to_the_file_a_link_names_is_told() {
        let dir = scratch("link");
        std::fs::create_dir_all(dir.join("home")).unwrap();
        std::fs::create_dir_all(dir.join("dotfiles")).unwrap();
        let target = dir.join("dotfiles/config.toml");
        std::fs::write(&target, "a = 1\n").unwrap();
        let path = dir.join("home/config.toml");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let mut receiver = super::file(&path).await.unwrap();
        std::fs::write(&target, "a = 2\n").unwrap();
        assert!(told(&mut receiver).await, "write to the target");
        drained(&mut receiver).await;
        // The link pointed elsewhere: edits there are told from then on.
        let other = dir.join("dotfiles/other.toml");
        std::fs::write(&other, "a = 3\n").unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&other, &path).unwrap();
        assert!(told(&mut receiver).await, "link swapped");
        drained(&mut receiver).await;
        std::fs::write(&other, "a = 4\n").unwrap();
        assert!(told(&mut receiver).await, "write to the new target");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// What the folder's watch says once it is readable, or within a second.
    async fn taken(folder: &Folder) -> Changed {
        let ready = folder.ready();
        if let Ok(Ok(mut guard)) =
            tokio::time::timeout(Duration::from_secs(1), ready.readable()).await
        {
            guard.clear_ready();
        }
        folder.take()
    }

    fn named(names: &[&str]) -> Changed {
        Changed::Names(names.iter().map(Into::into).collect())
    }

    /// What a folder's watch says of a change to `names`: the names where
    /// the kernel says them, else that something changed.
    fn said(names: &[&str]) -> Changed {
        match cfg!(target_os = "linux") {
            true => named(names),
            false => Changed::Any,
        }
    }

    #[tokio::test]
    async fn an_entry_renamed_into_a_folder_is_queued_by_the_rename_itself() {
        let dir = scratch("folder");
        let folder = Folder::new(&dir).unwrap();
        assert_eq!(folder.take(), Changed::None);
        std::fs::write(dir.join("a.json.7.partial"), "{}").unwrap();
        std::fs::rename(dir.join("a.json.7.partial"), dir.join("a.json")).unwrap();
        // Read with no wait: the rename queued it. The partial's write
        // closed, then it moved away as a.json came.
        assert_eq!(folder.take(), said(&["a.json.7.partial", "a.json"]));
        // Many changes before a look are one.
        for name in ["b", "c", "b"] {
            std::fs::write(dir.join(name), "{}").unwrap();
        }
        assert_eq!(taken(&folder).await, said(&["b", "c"]));
        assert_eq!(folder.take(), Changed::None);
        // A folder inside is not watched.
        std::fs::create_dir_all(dir.join("inner")).unwrap();
        let _ = folder.take();
        std::fs::write(dir.join("inner").join("a.json"), "{}").unwrap();
        assert_eq!(folder.take(), Changed::None);
        // A removal is told.
        std::fs::remove_file(dir.join("a.json")).unwrap();
        assert_eq!(folder.take(), said(&["a.json"]));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_entry_edited_in_place_is_named_on_linux() {
        let dir = scratch("in-place");
        std::fs::write(dir.join("x.json"), "{}").unwrap();
        let folder = Folder::new(&dir).unwrap();
        use std::io::Write;
        let mut file = (std::fs::OpenOptions::new().append(true))
            .open(dir.join("x.json"))
            .unwrap();
        file.write_all(b"\n").unwrap();
        drop(file);
        assert_eq!(folder.take(), named(&["x.json"]));
        // And one whose permissions changed, as one put right that could
        // not be read.
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(dir.join("x.json"), mode).unwrap();
        assert_eq!(folder.take(), named(&["x.json"]));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_watched_folder_removed_ends_its_watch() {
        let dir = scratch("gone");
        let folder = Folder::new(&dir).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(taken(&folder).await, Changed::Ended);
    }

    #[test]
    fn dir_and_paths_report_changes_without_tokio() {
        use super::{Dir, PathEvents, Paths};
        let dir = scratch("paths");
        let jobs = dir.join("jobs");
        std::fs::create_dir_all(&jobs).unwrap();
        let jobs_watch = Dir::new(&jobs).unwrap();
        assert_eq!(jobs_watch.take(), Changed::None);
        std::fs::write(jobs.join("a.json"), "{}").unwrap();
        assert_eq!(jobs_watch.take(), said(&["a.json"]));
        assert_eq!(jobs_watch.take(), Changed::None);

        let mut paths = Paths::new().unwrap();
        let file = dir.join("notes.md");
        std::fs::write(&file, "v1\n").unwrap();
        let inbox = dir.join("inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        let future = dir.join("nested/deep/file.txt");

        paths.set("file", &file).unwrap();
        paths.set("inbox", &inbox).unwrap();
        paths.set("future", &future).unwrap();
        assert_eq!(paths.take(), PathEvents::None);

        // Unrelated sibling in the same folder wakes no key on Linux.
        std::fs::write(dir.join("other.txt"), "noise").unwrap();
        if cfg!(target_os = "linux") {
            assert_eq!(paths.take(), PathEvents::None);
        } else {
            let _ = paths.take();
        }

        // Write in place wakes only "file".
        std::fs::write(&file, "v2\n").unwrap();
        assert_eq!(paths.take(), PathEvents::Keys(["file".to_owned()].into()));

        // Entry inside watched directory wakes "inbox".
        std::fs::write(inbox.join("item"), "1").unwrap();
        assert_eq!(paths.take(), PathEvents::Keys(["inbox".to_owned()].into()));

        // Creating missing ancestor chain wakes "future"; re-syncing watches the leaf.
        std::fs::create_dir_all(future.parent().unwrap()).unwrap();
        if cfg!(target_os = "linux") {
            assert_eq!(paths.take(), PathEvents::Keys(["future".to_owned()].into()));
        } else {
            let PathEvents::Keys(keys) = paths.take() else {
                panic!("expected Keys containing future");
            };
            assert!(keys.contains("future"), "{keys:?}");
        }
        paths.set("future", &future).unwrap();
        let _ = paths.take();
        std::fs::write(&future, "born\n").unwrap();
        assert_eq!(paths.take(), PathEvents::Keys(["future".to_owned()].into()));

        // Removed key stops firing.
        paths.remove("file");
        let _ = paths.take();
        std::fs::write(&file, "v3\n").unwrap();
        assert_eq!(paths.take(), PathEvents::None);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
