//! Starting a program, one start at a time in this process.
//!
//! On macOS a pipe or socket is made first and only then kept from the
//! programs started after it (Linux makes both in one step). A program
//! another thread starts in that moment keeps that end open, and so does
//! every program it starts: the stdout a caller reads to its end never
//! ends while that one lives, and a stdin never closes. So every program
//! is started, and every pipe made, while `held`; what a start waits on
//! is only another start, never a program running. Go starts its
//! programs the same way (`syscall.ForkLock`).
#![allow(clippy::disallowed_methods)]

use std::io;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::{Mutex, MutexGuard};

/// Held while a program starts or a pipe is made, for a start another
/// crate does (an MCP server's, a terminal's).
pub fn held() -> MutexGuard<'static, ()> {
    static STARTING: Mutex<()> = Mutex::new(());
    STARTING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `command` started: `Command::spawn`.
pub fn spawn(command: &mut Command) -> io::Result<Child> {
    let _held = held();
    command.spawn()
}

/// `command` run to its end, what it said read: `Command::output`, its
/// stdin closed, its stdout and stderr read.
pub fn output(command: &mut Command) -> io::Result<Output> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    spawn(command)?.wait_with_output()
}

/// `command` run to its end: `Command::status`.
pub fn status(command: &mut Command) -> io::Result<ExitStatus> {
    spawn(command)?.wait()
}

/// A pipe: `std::io::pipe`.
pub fn pipe() -> io::Result<(io::PipeReader, io::PipeWriter)> {
    let _held = held();
    io::pipe()
}

/// `spawn` for tokio's `Command`.
pub fn spawn_tokio(command: &mut tokio::process::Command) -> io::Result<tokio::process::Child> {
    let _held = held();
    command.spawn()
}

/// `output` for tokio's `Command`.
pub async fn output_tokio(command: &mut tokio::process::Command) -> io::Result<Output> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    spawn_tokio(command)?.wait_with_output().await
}

/// `status` for tokio's `Command`.
pub async fn status_tokio(command: &mut tokio::process::Command) -> io::Result<ExitStatus> {
    spawn_tokio(command)?.wait().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn a_program_starts_only_once_no_other_start_holds_the_gate() {
        static LET_GO: AtomicBool = AtomicBool::new(false);
        let (holding, held_now) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _held = held();
            holding.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(100));
            LET_GO.store(true, Ordering::SeqCst);
        });
        held_now.recv().unwrap();
        let ran = status(&mut Command::new("true")).unwrap();
        assert!(
            LET_GO.load(Ordering::SeqCst),
            "started while another start held the gate"
        );
        assert!(ran.success());
        holder.join().unwrap();
    }
}
