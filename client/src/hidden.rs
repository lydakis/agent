//! The folders kept from agents: no sandboxed command reads, writes, links
//! or renames what is in them, and nothing read for an agent outside its
//! sandbox (the daemon's `read` tool, a client's template `file()`) gives
//! it back. `keys` in the agent's home, the keys the CLI starts the daemon
//! with and the ChatGPT sign-ins, is always one, and so is `keys` in the
//! other home of a person who runs agent alone and Sonny too (`~/.agent`,
//! `~/.sonny`), where it is there, whichever daemon runs. So is `programs`,
//! the programs Sonny's tool host runs as the person; the person adds more
//! as `[sandbox] unreadable`.
use std::path::PathBuf;

/// The keys of both homes, Sonny's programs and the folders `config`
/// lists, as named: the agent CLI starts the daemon with each as
/// `--unreadable`, which makes the missing.
pub fn folders(config: &crate::config::Config) -> Vec<PathBuf> {
    keys()
        .into_iter()
        .chain(crate::config::programs())
        .chain(crate::config::unreadable(config))
        .collect()
}

/// `keys` in the agent's home, and in the other of `~/.agent` and
/// `~/.sonny` where it is there, so none is made for a person who has one.
fn keys() -> Vec<PathBuf> {
    let mut keys: Vec<PathBuf> = crate::env_file::folder().into_iter().collect();
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from);
    for other in home
        .iter()
        .flat_map(|home| [".agent", ".sonny"].map(|name| home.join(name).join("keys")))
    {
        if !keys.contains(&other) && other.is_dir() {
            keys.push(other);
        }
    }
    keys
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
    fn the_other_homes_keys_are_kept_from_agents_once_they_are_there() {
        // This test binary's own home, never the person's.
        let home = crate::test_home::made().unwrap();
        let (own, other) = (home.join(".agent/keys"), home.join(".sonny/keys"));
        assert_eq!(super::keys(), std::slice::from_ref(&own));
        std::fs::create_dir_all(&other).unwrap();
        assert_eq!(super::keys(), [own, other]);
        std::fs::remove_dir_all(home.join(".sonny")).unwrap();
    }
}
