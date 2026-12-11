//! Programs started responsible for themselves. macOS grants a permission
//! such as Accessibility or Screen Recording to the process it holds
//! responsible, which is not the one asking: a program started from a
//! terminal is the terminal's, and so is everything under it, Sonny's
//! daemon and tool host included when one was started there. So a grant
//! to agent-desktop itself, the one its guide asks for, would never count,
//! and which app needs it would depend on where the daemon happened to
//! start. Started with its responsibility disclaimed, as Chromium, LLDB
//! and terminals start their children, a program is its own: what is
//! granted to it is what it is allowed. Elsewhere no permission follows a
//! parent, and it starts as any other.
use std::ffi::OsStr;
use std::path::Path;

/// What a program printed, and whether it exited with success.
pub struct Output {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub success: bool,
}

/// A variable to set to a value, or with none, to take away.
pub type Change<'a> = (&'a str, Option<&'a OsStr>);

/// Run `program` with `args` in `dir`, with no input, with this process's
/// variables as `changes` changes them, to its end; it is killed if this
/// is dropped first.
pub async fn output(
    program: &Path,
    args: &[String],
    dir: &Path,
    changes: &[Change<'_>],
) -> std::io::Result<Output> {
    #[cfg(target_os = "macos")]
    {
        own::output(program, args, dir, changes).await
    }
    #[cfg(not(target_os = "macos"))]
    {
        let mut command = tokio::process::Command::new(program);
        command
            .args(args)
            .current_dir(dir)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        for (name, value) in changes {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        let out = agent_client::process::output_tokio(&mut command).await?;
        Ok(Output {
            stdout: out.stdout,
            stderr: out.stderr,
            success: out.status.success(),
        })
    }
}

/// A program started with pipes to its input and from its output, its
/// errors dropped; killed, if still running, when this is dropped.
pub struct Piped {
    pub stdin: Box<dyn tokio::io::AsyncWrite + Unpin + Send>,
    pub stdout: Box<dyn tokio::io::AsyncRead + Unpin + Send>,
    /// What kills it when dropped.
    _running: Box<dyn std::any::Any + Send>,
}

/// Start `program` with `args` in `dir`, responsible for itself as
/// [`output`] starts one, its input and output piped to this process for
/// as long as it runs.
pub fn piped(
    program: &Path,
    args: &[String],
    dir: &Path,
    changes: &[Change<'_>],
) -> std::io::Result<Piped> {
    #[cfg(target_os = "macos")]
    {
        let (pid, stdin, stdout) = own::piped(program, args, dir, changes)?;
        let reaped = own::Reaped(pid);
        Ok(Piped {
            stdin: Box::new(tokio::net::unix::pipe::Sender::from_owned_fd(stdin)?),
            stdout: Box::new(tokio::net::unix::pipe::Receiver::from_owned_fd(stdout)?),
            _running: Box::new(reaped),
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let mut command = tokio::process::Command::new(program);
        command
            .args(args)
            .current_dir(dir)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        for (name, value) in changes {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        let mut child = agent_client::process::spawn_tokio(&mut command)?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(std::io::Error::other("no pipes"));
        };
        Ok(Piped {
            stdin: Box::new(stdin),
            stdout: Box::new(stdout),
            _running: Box::new(child),
        })
    }
}

/// `name=value` for each of this process's variables as `changes` changes
/// them.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn environment(changes: &[Change<'_>]) -> Vec<std::ffi::OsString> {
    let set = changes.iter().filter_map(|(name, value)| {
        value.map(|value| (OsStr::new(name).to_owned(), value.to_owned()))
    });
    std::env::vars_os()
        .filter(|(name, _)| {
            !changes
                .iter()
                .any(|(changed, _)| OsStr::new(changed) == name)
        })
        .chain(set)
        .map(|(name, value)| {
            let mut pair = name;
            pair.push("=");
            pair.push(value);
            pair
        })
        .collect()
}

#[cfg(target_os = "macos")]
mod own {
    use super::Output;
    use std::ffi::{CString, OsString};
    use std::io::Read;
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    unsafe extern "C" {
        // libSystem's, declared in its spawn_private.h.
        fn responsibility_spawnattrs_setdisclaim(
            attrs: *mut libc::posix_spawnattr_t,
            disclaim: libc::c_int,
        ) -> libc::c_int;
    }

    fn check(code: libc::c_int) -> std::io::Result<()> {
        match code {
            0 => Ok(()),
            code => Err(std::io::Error::from_raw_os_error(code)),
        }
    }

    fn c(bytes: &[u8]) -> std::io::Result<CString> {
        CString::new(bytes).map_err(|_| std::io::Error::other("a NUL byte in an argument"))
    }

    /// The program, started; `None` once it has been waited for.
    struct Started(Arc<Mutex<Option<libc::pid_t>>>);

    impl Drop for Started {
        /// Killed if not yet ended: until it is waited for, its ID is its
        /// own, so no other process gets the signal.
        fn drop(&mut self) {
            if let Some(pid) = *self.0.lock().unwrap_or_else(|e| e.into_inner()) {
                // SAFETY: the lock keeps the child from being reaped while it is signaled.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
    }

    /// Start `program`, responsible for itself, with its output on two
    /// pipes and nothing else of this process's open in it.
    fn spawn(
        program: &Path,
        args: &[String],
        dir: &Path,
        changes: &[super::Change<'_>],
    ) -> std::io::Result<(libc::pid_t, OwnedFd, OwnedFd)> {
        let (pid, _, out, err) = spawn_with(program, args, dir, changes, false)?;
        Ok((pid, out, err.expect("its errors are piped")))
    }

    /// Start `program`, responsible for itself: its output on a pipe and,
    /// with `input`, its input on one and its errors dropped, else its
    /// input empty and its errors on a pipe; nothing else of this
    /// process's open in it.
    #[allow(clippy::type_complexity)]
    fn spawn_with(
        program: &Path,
        args: &[String],
        dir: &Path,
        changes: &[super::Change<'_>],
        input: bool,
    ) -> std::io::Result<(libc::pid_t, Option<OwnedFd>, OwnedFd, Option<OwnedFd>)> {
        let path = c(program.as_os_str().as_bytes())?;
        let mut argv = vec![path.clone()];
        for arg in args {
            argv.push(c(arg.as_bytes())?);
        }
        let envp: Vec<CString> = (super::environment(changes).iter())
            .map(|pair: &OsString| c(pair.as_bytes()))
            .collect::<Result<_, _>>()?;
        let pointers = |strings: &[CString]| -> Vec<*mut libc::c_char> {
            (strings.iter().map(|s| s.as_ptr() as *mut libc::c_char))
                .chain(std::iter::once(std::ptr::null_mut()))
                .collect()
        };
        let (argv_p, envp_p) = (pointers(&argv), pointers(&envp));
        let null = c(b"/dev/null")?;
        let dir = c(dir.as_os_str().as_bytes())?;
        let (out_r, out_w) = agent_client::process::pipe()?;
        // With input piped, errors go nowhere; else input is empty and
        // errors are kept.
        let (in_r, in_w) = match input {
            true => {
                let (r, w) = agent_client::process::pipe()?;
                (Some(r), Some(w))
            }
            false => (None, None),
        };
        let (err_r, err_w) = match input {
            true => (None, None),
            false => {
                let (r, w) = agent_client::process::pipe()?;
                (Some(r), Some(w))
            }
        };
        // SAFETY: the initialized spawn objects are destroyed after use. The file
        // descriptors, C strings and null-terminated pointer arrays outlive spawn.
        unsafe {
            let mut actions: libc::posix_spawn_file_actions_t = std::ptr::null_mut();
            check(libc::posix_spawn_file_actions_init(&mut actions))?;
            let mut attrs: libc::posix_spawnattr_t = std::ptr::null_mut();
            if let Err(e) = check(libc::posix_spawnattr_init(&mut attrs)) {
                libc::posix_spawn_file_actions_destroy(&mut actions);
                return Err(e);
            }
            let started = (|| -> std::io::Result<libc::pid_t> {
                match &in_r {
                    Some(in_r) => check(libc::posix_spawn_file_actions_adddup2(
                        &mut actions,
                        in_r.as_raw_fd(),
                        0,
                    ))?,
                    None => check(libc::posix_spawn_file_actions_addopen(
                        &mut actions,
                        0,
                        null.as_ptr(),
                        libc::O_RDONLY,
                        0,
                    ))?,
                }
                check(libc::posix_spawn_file_actions_adddup2(
                    &mut actions,
                    out_w.as_raw_fd(),
                    1,
                ))?;
                match &err_w {
                    Some(err_w) => check(libc::posix_spawn_file_actions_adddup2(
                        &mut actions,
                        err_w.as_raw_fd(),
                        2,
                    ))?,
                    None => check(libc::posix_spawn_file_actions_addopen(
                        &mut actions,
                        2,
                        null.as_ptr(),
                        libc::O_WRONLY,
                        0,
                    ))?,
                }
                check(libc::posix_spawn_file_actions_addchdir_np(
                    &mut actions,
                    dir.as_ptr(),
                ))?;
                // As a program starts: no signal blocked or ignored, as
                // this one ignores SIGPIPE.
                let mut none: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut none);
                check(libc::posix_spawnattr_setsigmask(&mut attrs, &none))?;
                let mut every: libc::sigset_t = std::mem::zeroed();
                libc::sigfillset(&mut every);
                check(libc::posix_spawnattr_setsigdefault(&mut attrs, &every))?;
                let flags = libc::POSIX_SPAWN_SETSIGMASK
                    | libc::POSIX_SPAWN_SETSIGDEF
                    | libc::POSIX_SPAWN_CLOEXEC_DEFAULT;
                check(libc::posix_spawnattr_setflags(&mut attrs, flags as _))?;
                check(responsibility_spawnattrs_setdisclaim(&mut attrs, 1))?;
                let mut pid: libc::pid_t = 0;
                let _held = agent_client::process::held();
                check(libc::posix_spawn(
                    &mut pid,
                    path.as_ptr(),
                    &actions,
                    &attrs,
                    argv_p.as_ptr(),
                    envp_p.as_ptr(),
                ))?;
                Ok(pid)
            })();
            libc::posix_spawn_file_actions_destroy(&mut actions);
            libc::posix_spawnattr_destroy(&mut attrs);
            Ok((
                started?,
                in_w.map(Into::into),
                out_r.into(),
                err_r.map(Into::into),
            ))
        }
    }

    /// A program started by [`piped`]: killed if still running when
    /// dropped, then waited for, so its ID is never another's when
    /// signaled and it is never left a zombie.
    pub struct Reaped(pub libc::pid_t);

    impl Drop for Reaped {
        fn drop(&mut self) {
            let pid = self.0;
            // SAFETY: not yet waited for, the ID is still this child's.
            unsafe { libc::kill(pid, libc::SIGKILL) };
            std::thread::spawn(move || {
                let mut status = 0;
                // SAFETY: status is writable; pid is this process's child.
                while unsafe { libc::waitpid(pid, &mut status, 0) } < 0
                    && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                {
                }
            });
        }
    }

    /// Start `program`, responsible for itself, with its input and output
    /// on pipes to this process.
    pub fn piped(
        program: &Path,
        args: &[String],
        dir: &Path,
        changes: &[super::Change<'_>],
    ) -> std::io::Result<(libc::pid_t, OwnedFd, OwnedFd)> {
        let (pid, input, out, _) = spawn_with(program, args, dir, changes, true)?;
        let input = input.expect("its input is piped");
        Ok((pid, input, out))
    }

    fn drain(end: OwnedFd) -> tokio::task::JoinHandle<std::io::Result<Vec<u8>>> {
        tokio::task::spawn_blocking(move || {
            let mut read = Vec::new();
            std::fs::File::from(end).read_to_end(&mut read)?;
            Ok(read)
        })
    }

    pub async fn output(
        program: &Path,
        args: &[String],
        dir: &Path,
        changes: &[super::Change<'_>],
    ) -> std::io::Result<Output> {
        let (pid, out, err) = spawn(program, args, dir, changes)?;
        let started = Started(Arc::new(Mutex::new(Some(pid))));
        let held = started.0.clone();
        let waited = tokio::task::spawn_blocking(move || -> std::io::Result<i32> {
            // Ended but not yet waited for, so its ID stays its own while
            // a drop may still signal it.
            let mut info = std::mem::MaybeUninit::uninit();
            loop {
                // SAFETY: waitid writes one siginfo_t into the provided storage.
                let code = unsafe {
                    libc::waitid(
                        libc::P_PID,
                        pid as libc::id_t,
                        info.as_mut_ptr(),
                        libc::WEXITED | libc::WNOWAIT,
                    )
                };
                if code == 0 {
                    break;
                }
                let e = std::io::Error::last_os_error();
                if e.kind() != std::io::ErrorKind::Interrupted {
                    if e.raw_os_error() == Some(libc::ECHILD) {
                        *held.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    }
                    return Err(e);
                }
            }
            let mut held = held.lock().unwrap_or_else(|e| e.into_inner());
            let mut status = 0;
            loop {
                // SAFETY: status is writable and pid is the child reported by waitid.
                if unsafe { libc::waitpid(pid, &mut status, 0) } == pid {
                    *held = None;
                    return Ok(status);
                }
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::Interrupted {
                    *held = None;
                    return Err(error);
                }
            }
        });
        let (stdout, stderr) = (drain(out), drain(err));
        let status = waited.await.map_err(std::io::Error::other)??;
        drop(started);
        Ok(Output {
            stdout: stdout.await.map_err(std::io::Error::other)??,
            stderr: stderr.await.map_err(std::io::Error::other)??,
            success: libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::ffi::OsStr;

        unsafe extern "C" {
            fn responsibility_get_pid_responsible_for_pid(pid: libc::pid_t) -> libc::pid_t;
        }

        #[tokio::test]
        async fn a_program_started_is_responsible_for_itself_and_says_what_it_printed() {
            // HOME, which every test run has, to see one taken away.
            assert!(std::env::var_os("HOME").is_some());
            // The program says its ID once it has printed, and then waits
            // to be let go, so it is looked at while it runs, its ID still
            // its own, however slow the machine is to start it.
            let dir = std::env::temp_dir().join(format!("responsible-own-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let (up, go) = (dir.join("up"), dir.join("go"));
            for fifo in [&up, &go] {
                let path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
                // SAFETY: a NUL-terminated path and a mode.
                assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
            }
            let script = format!(
                "echo $$ $(pwd) ${{HOME-unset}} ${{SONNY_GIVEN-unset}}; echo said >&2; \
                 echo $$ > '{}'; read _ < '{}'; exit 3",
                up.display(),
                go.display()
            );
            let args = vec!["-c".to_owned(), script];
            let ran = tokio::spawn(async move {
                let changes = [("HOME", None), ("SONNY_GIVEN", Some(OsStr::new("given")))];
                output(Path::new("/bin/sh"), &args, Path::new("/"), &changes).await
            });
            let said = tokio::task::spawn_blocking(move || std::fs::read_to_string(up))
                .await
                .unwrap()
                .unwrap();
            let pid: libc::pid_t = said.trim().parse().unwrap();
            let mut parent = None;
            for line in agent_client::process::output(
                std::process::Command::new("/bin/ps").args(["-axo", "pid=,ppid="]),
            )
            .unwrap()
            .stdout
            .split(|b| *b == b'\n')
            {
                let line = String::from_utf8_lossy(line);
                let words: Vec<&str> = line.split_whitespace().collect();
                if words.first() == Some(&pid.to_string().as_str()) {
                    parent = words.get(1).and_then(|w| w.parse::<u32>().ok());
                }
            }
            assert_eq!(
                parent,
                Some(std::process::id()),
                "the program runs under this one"
            );
            assert_eq!(
                // SAFETY: this lookup takes only a process ID.
                unsafe { responsibility_get_pid_responsible_for_pid(pid) },
                pid
            );
            std::fs::write(&go, "\n").unwrap();
            let ran = ran.await.unwrap().unwrap();
            assert_eq!(
                String::from_utf8_lossy(&ran.stdout),
                format!("{pid} / unset given\n")
            );
            assert_eq!(ran.stderr, b"said\n");
            assert!(!ran.success);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn a_program_piped_is_responsible_for_itself() {
            use std::io::{BufRead, Write};
            let args = vec!["-c".to_owned(), "echo $$; cat".to_owned()];
            let (pid, input, out) =
                piped(Path::new("/bin/sh"), &args, Path::new("/"), &[]).unwrap();
            let reaped = Reaped(pid);
            let mut out = std::io::BufReader::new(std::fs::File::from(out));
            let mut said = String::new();
            out.read_line(&mut said).unwrap();
            assert_eq!(said.trim(), pid.to_string());
            assert_eq!(
                // SAFETY: this lookup takes only a process ID.
                unsafe { responsibility_get_pid_responsible_for_pid(pid) },
                pid
            );
            let mut input = std::fs::File::from(input);
            input.write_all(b"back\n").unwrap();
            said.clear();
            out.read_line(&mut said).unwrap();
            assert_eq!(said, "back\n");
            drop(reaped);
        }

        #[tokio::test]
        async fn a_program_dropped_before_its_end_is_killed() {
            let args = ["30".to_owned()];
            let ran = output(Path::new("/bin/sleep"), &args, Path::new("/"), &[]);
            let started = std::time::Instant::now();
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(200), ran)
                    .await
                    .is_err()
            );
            // Its drop killed it: nothing under this process sleeps on.
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let listed = agent_client::process::output(
                std::process::Command::new("/bin/ps").args(["-axo", "ppid=,command="]),
            )
            .unwrap()
            .stdout;
            let me = std::process::id().to_string();
            assert!(
                !String::from_utf8_lossy(&listed)
                    .lines()
                    .any(|line| line.trim_start().starts_with(&format!("{me} "))
                        && line.contains("/bin/sleep 30")),
                "{}",
                String::from_utf8_lossy(&listed)
            );
            assert!(started.elapsed() < std::time::Duration::from_secs(5));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn a_program_piped_hears_what_is_written_and_is_killed_when_dropped() {
        let args = vec!["-c".to_owned(), "echo $$; cat".to_owned()];
        let changes = [("SONNY_GIVEN", Some(OsStr::new("given")))];
        let mut running = piped(Path::new("/bin/sh"), &args, Path::new("/"), &changes).unwrap();
        let mut out = tokio::io::BufReader::new(&mut running.stdout);
        let mut pid = String::new();
        out.read_line(&mut pid).await.unwrap();
        let pid: i32 = pid.trim().parse().unwrap();
        running.stdin.write_all(b"back\n").await.unwrap();
        running.stdin.flush().await.unwrap();
        let mut said = String::new();
        out.read_line(&mut said).await.unwrap();
        assert_eq!(said, "back\n");
        drop(running);
        // Killed, then waited for: gone, not a zombie.
        let gone = std::time::Instant::now() + std::time::Duration::from_secs(5);
        // SAFETY: signal 0 only asks whether the process is there.
        while unsafe { libc::kill(pid, 0) } == 0 {
            assert!(std::time::Instant::now() < gone, "{pid} still runs");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
}
