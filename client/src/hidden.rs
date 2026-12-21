//! The folders kept from agents: no sandboxed command reads, writes, links
//! or renames what is in them, and nothing read for an agent outside its
//! sandbox (the daemon's `read` tool, a client's template `file()`) gives
//! it back. `keys` in the agent's home, the keys the CLI starts the daemon
//! with and the ChatGPT sign-ins, is always one, and so are `programs`, the
//! programs Sonny's tool host runs as the person, and `secrets`, the
//! secrets the person gives agents, each of which reads its own again by
//! its `readable` setting; so are all three in the other home
//! ([`crate::config::homes`]) where they are there. The person adds more as
//! `[sandbox] unreadable`.
use std::path::PathBuf;

/// The keys, programs and secrets of both homes and the folders `config`
/// lists, as named: the agent CLI starts the daemon with each as
/// `--unreadable`, which makes the missing.
pub fn folders(config: &crate::config::Config) -> Vec<PathBuf> {
    own()
        .into_iter()
        .chain(crate::config::unreadable(config))
        .collect()
}

/// `keys`, `programs` and `secrets` in the agent's home, and in the other
/// home where each is there, so none is made in another program's home.
fn own() -> Vec<PathBuf> {
    let mut own: Vec<PathBuf> = (crate::env_file::folder().into_iter())
        .chain(crate::config::programs())
        .chain(crate::config::secrets())
        .collect();
    for home in crate::config::homes().into_iter().skip(1) {
        let there = ["keys", "programs", "secrets"].map(|name| home.join(name));
        own.extend(there.into_iter().filter(|folder| folder.is_dir()));
    }
    own
}

/// [`folders`] for the person's config as it reads now, each by its real
/// path, as the daemon knows them; with a config that doesn't read, the
/// ones always kept.
pub fn known() -> Vec<PathBuf> {
    let config = crate::config::load().unwrap_or_default();
    (folders(&config).into_iter())
        .map(|folder| std::fs::canonicalize(&folder).unwrap_or(folder))
        .collect()
}

/// Whether the file open as `file` is, or is in, one of `hidden`, known by
/// their real paths. The file opened is judged, not the path it was opened
/// by, so no link, swapped or not, reaches one; a file whose place the
/// system can't say counts as in one.
pub fn holds(hidden: &[PathBuf], file: &impl std::os::fd::AsRawFd) -> bool {
    !hidden.is_empty()
        && opened(file).is_none_or(|opened| hidden.iter().any(|folder| opened.starts_with(folder)))
}

/// The path the kernel holds for an open file: where it is, whatever
/// links led to it or were swapped since. `None` where the system can't
/// say.
#[cfg(target_os = "linux")]
pub fn opened(file: &impl std::os::fd::AsRawFd) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).ok()
}

#[cfg(target_os = "macos")]
pub fn opened(file: &impl std::os::fd::AsRawFd) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut path = [0u8; libc::PATH_MAX as usize];
    // SAFETY: F_GETPATH writes at most MAXPATHLEN (PATH_MAX) bytes,
    // NUL-terminated, into the buffer.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, path.as_mut_ptr()) } == -1 {
        return None;
    }
    let end = path.iter().position(|byte| *byte == 0)?;
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(&path[..end])))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn opened(_: &impl std::os::fd::AsRawFd) -> Option<PathBuf> {
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_other_homes_keys_programs_and_secrets_are_kept_from_agents_once_there() {
        // This test binary's own home, never the person's.
        let home = crate::test_home::made().unwrap();
        let names = ["keys", "programs", "secrets"];
        let mine = names.map(|name| home.join(".agent").join(name));
        assert_eq!(super::own(), mine);
        // A home with none: nothing in it is named, so nothing made.
        std::fs::create_dir(home.join(".sonny")).unwrap();
        let homes = [home.join(".agent"), home.join(".sonny")];
        assert_eq!(crate::config::homes(), homes);
        assert_eq!(super::own(), mine);
        let other = names.map(|name| home.join(".sonny").join(name));
        for folder in &other {
            std::fs::create_dir(folder).unwrap();
        }
        assert_eq!(super::own(), [mine, other].concat());
        std::fs::remove_dir_all(home.join(".sonny")).unwrap();
    }
}
