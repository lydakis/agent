//! One mic per machine: the audio half holds `sonny/voice.lock` in the agent's home
//! (an advisory lock that ends with its process, the holder's pid inside).
//! The newest `/voice` wins: a helper that finds the lock held leaves its
//! window's name beside the lock (`voice.next`) and tells the holder
//! (SIGUSR1), whose session ends with `moved` naming it, and takes the
//! lock once the holder has let go.
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

/// How long a holder has to let go once told.
const LET_GO: Duration = Duration::from_secs(3);
/// The longest name kept for the holder to read.
const NAME_BYTES: usize = 256;

/// The held lock; let go when dropped or when the process ends.
pub struct MicLock {
    _file: File,
}

fn try_lock(file: &File) -> std::io::Result<bool> {
    // SAFETY: flock on a descriptor this file owns for the call's length.
    match unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } {
        0 => Ok(true),
        _ => match std::io::Error::last_os_error() {
            e if e.raw_os_error() == Some(libc::EWOULDBLOCK) => Ok(false),
            e => Err(e),
        },
    }
}

/// Where a taker leaves its name for the holder it tells to let go.
fn next_of(path: &Path) -> std::path::PathBuf {
    path.with_extension("next")
}

/// Leaves `name` for the holder at `path`, or none: written whole, then
/// renamed into place, so the holder never reads half of one.
fn leave_name(path: &Path, name: Option<&str>) {
    let next = next_of(path);
    let Some(name) = name else {
        let _ = std::fs::remove_file(&next);
        return;
    };
    let partial = path.with_extension(format!("next.{}", std::process::id()));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC)
        .open(&partial)
        .and_then(|mut file| file.write_all(name.as_bytes()));
    match written {
        Ok(()) => {
            if std::fs::rename(&partial, &next).is_err() {
                let _ = std::fs::remove_file(&partial);
            }
        }
        Err(_) => {
            let _ = std::fs::remove_file(&partial);
            let _ = std::fs::remove_file(&next);
        }
    }
}

/// The name the helper that took the mic at `path` left, if it left one.
pub fn taker(path: &Path) -> Option<String> {
    let mut name = String::new();
    File::open(next_of(path))
        .ok()?
        .take(NAME_BYTES as u64)
        .read_to_string(&mut name)
        .ok()?;
    Some(name).filter(|name| !name.is_empty())
}

/// Takes the mic lock at `path`, telling its holder to let go first, and
/// leaving it `name`, the agent this helper's window shows. Install the
/// SIGUSR1 handler (see [`moved`]) before calling this, so a newer helper
/// never ends this one by the signal's default.
pub fn take(path: &Path, name: Option<&str>) -> Result<MicLock, String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let held = |e: std::io::Error| format!("{}: {e}", path.display());
    if !try_lock(&file).map_err(held)? {
        let mut text = String::new();
        let _ = file.read_to_string(&mut text);
        if let Ok(pid) = text.trim().parse::<libc::pid_t>()
            && pid > 0
            && pid != std::process::id() as libc::pid_t
        {
            leave_name(path, name.filter(|name| name.len() <= NAME_BYTES));
            // SAFETY: a signal to the process the lock file names.
            unsafe { libc::kill(pid, libc::SIGUSR1) };
        }
        let until = Instant::now() + LET_GO;
        while !try_lock(&file).map_err(held)? {
            if Instant::now() >= until {
                return Err(format!("the mic is still held by {}", text.trim()));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
    file.set_len(0).map_err(held)?;
    file.rewind().map_err(held)?;
    write!(file, "{}", std::process::id()).map_err(held)?;
    Ok(MicLock { _file: file })
}

/// Waits for a newer helper to ask for the mic. Call before [`take`].
pub fn moved() -> std::io::Result<impl std::future::Future<Output = ()>> {
    let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined1())?;
    Ok(async move {
        signal.recv().await;
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_newest_taker_tells_the_holder_and_gets_the_lock_once_let_go() {
        let dir = std::env::temp_dir().join(format!("sonny-voice-lock-{}", std::process::id()));
        let path = dir.join("voice.lock");
        let told = moved().unwrap();
        let first = take(&path, Some("lead")).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            std::process::id().to_string()
        );
        // A second taker in this process: the holder is this process, so it
        // is not signalled, and the lock is let go when the first is dropped.
        let path2 = path.clone();
        let second = std::thread::spawn(move || take(&path2, Some("lead")));
        std::thread::sleep(Duration::from_millis(100));
        drop(first);
        assert!(second.join().unwrap().is_ok());
        drop(told);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_holder_reads_the_name_its_taker_left_and_none_after_a_nameless_one() {
        let dir = std::env::temp_dir().join(format!("sonny-voice-next-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("voice.lock");
        assert_eq!(taker(&path), None);
        leave_name(&path, Some("reviewer"));
        assert_eq!(taker(&path).as_deref(), Some("reviewer"));
        leave_name(&path, None);
        assert_eq!(taker(&path), None);
        let names: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
        assert!(names.is_empty(), "no partial name left behind");
        let _ = std::fs::remove_dir_all(dir);
    }
}
