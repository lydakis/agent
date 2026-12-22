//! Helpers for tests that run stand-in programs, and the tests' own home.
use std::{io::Write, path::Path, process::Command};

// Sonny finds nearly everything under `$HOME`: the tests get a fresh one,
// so none reads the person's settings or writes among their things.
agent_client::test_home!();

/// Write `text` to `path` as an executable script, from a child process.
/// A file this process held open for writing would pass to any child
/// another test forks meanwhile, until that child execs, and running the
/// script then fails with "Text file busy".
pub fn script(path: &Path, text: &str) {
    let mut sh = agent_client::process::spawn(
        Command::new("sh")
            .args(["-c", r#"cat > "$0" && chmod 755 "$0""#])
            .arg(path)
            .stdin(std::process::Stdio::piped()),
    )
    .unwrap();
    sh.stdin.take().unwrap().write_all(text.as_bytes()).unwrap();
    assert!(sh.wait().unwrap().success());
}

/// Each test creates the child itself, with its own layout and permissions.
/// Keep the guard until its users have gone. Short for Unix socket paths.
pub fn fixture() -> (agent_client::test_home::Scratch, std::path::PathBuf) {
    let root = agent_client::test_home::Scratch::new().unwrap();
    let dir = root.path().join("t");
    (root, dir)
}

/// Where a test checked removal, fail on a missing directory or failed cleanup.
pub fn cleaned(root: agent_client::test_home::Scratch, dir: &Path) {
    assert!(dir.symlink_metadata().unwrap().is_dir());
    let owned = root.path().to_owned();
    drop(root);
    assert_eq!(
        owned.symlink_metadata().unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
}

#[test]
fn parallel_fixtures_can_use_the_same_child_and_clean_it_independently() {
    let (first, a) = fixture();
    assert!(!a.try_exists().unwrap());
    std::fs::create_dir(&a).unwrap();
    std::fs::write(a.join("state"), "first").unwrap();
    let (second, b) = fixture();
    assert_eq!(a.file_name(), b.file_name());
    assert!(!b.try_exists().unwrap());
    std::fs::create_dir(&b).unwrap();
    std::fs::write(b.join("state"), "second").unwrap();
    cleaned(first, &a);
    assert_eq!(std::fs::read(b.join("state")).unwrap(), b"second");
    cleaned(second, &b);
}

/// The CPU time this thread has used. A test of what something costs
/// compares it rather than the time on the clock, which also counts the
/// time a busy runner gave this thread's CPU to the tests beside it.
pub(crate) fn thread_time() -> std::time::Duration {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a valid timespec for the call to fill.
    let read = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut now) };
    assert_eq!(read, 0, "{}", std::io::Error::last_os_error());
    std::time::Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
}
