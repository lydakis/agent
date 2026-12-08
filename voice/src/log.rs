//! The helper's log: a file for each `/voice`, in `~/.agent/sonny/voice`,
//! readable by the person alone. The helper's stderr is pointed at it, so
//! what the helper notes and what its audio half writes to stderr land in
//! one place, each of the helper's lines stamped with the local time.
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

/// Points this process's stderr at a new log, named for when it started,
/// `role` and this process. Where none can be made, stderr stays as it was.
pub fn open(role: &str) {
    let Some(agent) = agent_client::config::home() else {
        return;
    };
    let dir = agent.join("sonny/voice");
    let made = std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir);
    let name = format!(
        "{}-{role}-{}.log",
        stamp("%Y%m%d-%H%M%S"),
        std::process::id()
    );
    let file = made.and_then(|()| {
        std::fs::OpenOptions::new()
            .append(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join(name))
    });
    if let Ok(file) = file {
        // SAFETY: both descriptors are open; fd 2 now names the file too,
        // and stays open once `file` is dropped.
        unsafe { libc::dup2(file.as_raw_fd(), 2) };
    }
}

/// One line of the log: the time, then `text`.
pub fn line(text: &str) {
    eprintln!("{} {text}", stamp("%Y-%m-%d %H:%M:%S"));
}

/// Notes a line in the log, as `format!` writes it.
macro_rules! note {
    ($($arg:tt)*) => { $crate::log::line(&format!($($arg)*)) };
}
pub(crate) use note;

/// Now in local time, as `strftime` writes `format`.
fn stamp(format: &str) -> String {
    let format = std::ffi::CString::new(format).unwrap_or_default();
    let mut out = [0u8; 64];
    // SAFETY: `localtime_r` fills the zeroed struct it is given, and
    // `strftime` writes at most `out.len()` bytes into `out`.
    let written = unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        libc::strftime(out.as_mut_ptr().cast(), out.len(), format.as_ptr(), &tm)
    };
    String::from_utf8_lossy(&out[..written]).into_owned()
}

/// How long `took` was, as the log says it: `412 ms`, `12.3 s`, `6 min 2 s`.
pub fn took(took: std::time::Duration) -> String {
    match took.as_millis() {
        ms if ms < 1000 => format!("{ms} ms"),
        ms if ms < 60_000 => format!("{:.1} s", ms as f64 / 1000.0),
        ms => format!("{} min {} s", ms / 60_000, ms % 60_000 / 1000),
    }
}
