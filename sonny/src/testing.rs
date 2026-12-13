//! Helpers for tests that run stand-in programs, and the tests' own home.
use std::{io::Write, path::Path, process::Command};

// Sonny finds nearly everything under `$HOME`: the tests get a fresh one,
// so none reads the person's settings or writes among their things.
agent_client::test_home!();

/// A fresh store folder owned and removed by the test home. Never use
/// or clean up a path already occupied when the test starts.
pub fn follow_dir() -> std::path::PathBuf {
    use std::os::unix::fs::DirBuilderExt;
    let dir = agent_client::test_home::made()
        .unwrap()
        .join(crate::unique("follow"));
    std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    dir
}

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
