#![cfg(unix)]
// The libc calls signal or inspect processes these tests started.
#![allow(clippy::undocumented_unsafe_blocks)]
use agent_runtime::tools::{Credentials, Prepared, Registry};
use serde_json::{Value, json};
use std::collections::HashMap;

// The tests' own home: the sandbox keeps its lock files under `~/.agent`.
agent_client::test_home!();

// A process that has exited but is not reaped yet, as under an init that
// does not reap orphans, still answers a signal: on Linux it is gone.
fn alive(pid: i32) -> std::io::Result<bool> {
    if unsafe { libc::kill(pid, 0) } != 0 {
        let error = std::io::Error::last_os_error();
        return if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(false)
        } else {
            Err(error)
        };
    }
    if cfg!(target_os = "linux") {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
        let state = stat
            .rsplit_once(')')
            .and_then(|(_, tail)| tail.split_whitespace().next())
            .ok_or(std::io::ErrorKind::InvalidData)?;
        return Ok(state != "Z");
    }
    Ok(true)
}

// Never recheck a PID known to be gone. In particular, a zombie can be
// reaped between the next signal probe and the read of its state.
async fn wait_gone(
    waits: usize,
    mut probe: impl FnMut() -> std::io::Result<bool>,
) -> Result<(), String> {
    let mut status = probe();
    for _ in 0..waits {
        if matches!(status, Ok(false)) {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        status = probe();
    }
    match status {
        Ok(false) => Ok(()),
        Ok(true) => Err("still running".into()),
        Err(error) => Err(format!("status unknown: {error}")),
    }
}

#[tokio::test(start_paused = true)]
async fn an_observed_exit_is_final_but_an_unknown_status_is_not() {
    use std::io::Error;

    // The signal probe succeeds, the zombie is reaped, and the stat
    // read fails: unknown, not an exit. Stop at the first definite exit.
    let unknown = || Err(Error::from_raw_os_error(libc::ENOENT));
    let mut observations = [Ok(true), unknown(), Ok(false)].into_iter();
    wait_gone(500, || {
        observations.next().expect("checked again after exit")
    })
    .await
    .unwrap();
    assert_eq!(observations.len(), 0);

    // Keep the last observation after the full wait, even if every one
    // before it saw a live process.
    let mut seen = 0;
    let start = tokio::time::Instant::now();
    let error = wait_gone(500, || {
        seen += 1;
        Ok(true)
    })
    .await
    .unwrap_err();
    assert_eq!(seen, 501);
    assert!(start.elapsed() >= std::time::Duration::from_secs(5));
    assert!(error.contains("still running"));
    assert!(wait_gone(1, unknown).await.unwrap_err().contains("unknown"));
    let mut last = [Ok(true), Ok(false)].into_iter();
    wait_gone(1, || last.next().unwrap()).await.unwrap();
}

#[tokio::test]
async fn a_command_that_returns_ends_what_it_left_running() {
    let tools = Registry::new("echo,shell").unwrap();
    let dir = std::env::temp_dir().join(format!("agent-shell-left-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // The job it leaves holds the command's pipes open for as long as it
    // runs: the command's own return ends the call, not the pipes' end.
    let prepared = tools
        .prepare(
            "shell",
            &json!({"command":"sleep 300 & echo $! > pid; echo started","timeout_ms":20000})
                .to_string(),
        )
        .unwrap();
    let output: Value = serde_json::from_str(
        &tools
            .execute(prepared, &dir, &[], None)
            .await
            .unwrap()
            .output,
    )
    .unwrap();
    assert_eq!(output["exit_code"], 0, "{output}");
    assert_ne!(output["timed_out"], true, "{output}");
    assert_eq!(output["stdout"], "started\n");
    // The job went with the command's group.
    let pid: i32 = std::fs::read_to_string(dir.join("pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    wait_gone(500, || alive(pid))
        .await
        .unwrap_or_else(|why| panic!("job {pid} after its command: {why}"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn shell_preserves_exit_status_and_separate_outputs() {
    let tools = Registry::new("echo,shell").unwrap();
    let cwd = std::env::temp_dir();
    let prepared = tools
        .prepare(
            "shell",
            &json!({"command":"printf out; printf err >&2; exit 7","timeout_ms":1000}).to_string(),
        )
        .unwrap();
    let output: Value = serde_json::from_str(
        &tools
            .execute(prepared, &cwd, &[], None)
            .await
            .unwrap()
            .output,
    )
    .unwrap();
    assert_eq!(output["stdout"], "out");
    assert_eq!(output["stderr"], "err");
    assert_eq!(output["exit_code"], 7);
    assert!(output["wall_time_ms"].is_u64());
    // No command has a terminal, text is UTF-8 (one character, not two
    // bytes, to wc), and what the caller sets still wins.
    let prepared = tools
        .prepare(
            "shell",
            &json!({"command":"printf '%s %s %s %s %s %s %s %s %s ' \"$TERM\" \"$NO_COLOR\" \"$PAGER\" \"$GIT_PAGER\" \"$GH_PAGER\" \"$AI_AGENT\" \"$LANG\" \"$LC_CTYPE\" \"$LC_ALL\"; printf '\\303\\251' | wc -m | tr -d ' '"})
                .to_string(),
        )
        .unwrap();
    let env = [
        ("PAGER".to_owned(), "less".to_owned()),
        ("LANG".to_owned(), "en_US.UTF-8".to_owned()),
    ];
    let output: Value = serde_json::from_str(
        &tools
            .execute(prepared, &cwd, &env, None)
            .await
            .unwrap()
            .output,
    )
    .unwrap();
    assert_eq!(
        output["stdout"],
        "dumb 1 less cat cat agent en_US.UTF-8 C.UTF-8 C.UTF-8 1\n"
    );
    assert!(
        Registry::new("echo")
            .unwrap()
            .prepare("shell", r#"{"command":"true"}"#)
            .is_err()
    );
    assert!(
        tools
            .prepare("shell", r#"{"command":"true","timeout_ms":0}"#)
            .is_err()
    );
}

/// A command has no bound of its own, as in Codex; the system's limit on
/// one argument (128 KiB on Linux) is the one it meets, named.
#[cfg(unix)]
#[tokio::test]
async fn a_command_is_bounded_only_by_the_system() {
    let tools = Registry::new("shell").unwrap();
    let cwd = std::env::temp_dir();
    let run = |bytes: usize| {
        let command = format!(": {}; echo ran", "x".repeat(bytes));
        tools
            .prepare("shell", &json!({"command": command}).to_string())
            .unwrap()
    };
    let output: Value = serde_json::from_str(
        &tools
            .execute(run(100_000), &cwd, &[], None)
            .await
            .unwrap()
            .output,
    )
    .unwrap();
    assert_eq!(output["stdout"], "ran\n");
    #[cfg(target_os = "linux")]
    {
        let error = tools
            .execute(run(200_000), &cwd, &[], None)
            .await
            .unwrap_err();
        assert_eq!(error.code, "command_too_long");
    }
}

/// A terminal takes input of any length, as Codex's write_stdin does, so
/// long as the program reads it on.
#[cfg(unix)]
#[tokio::test]
async fn a_terminal_takes_a_long_write() {
    let tools = Registry::all().unwrap();
    let (done, _end) = tokio::sync::oneshot::channel();
    tools
        .terminal(
            1,
            1,
            "wc -c".into(),
            std::env::temp_dir(),
            Some(100),
            Vec::new(),
            None,
            None,
            done,
        )
        .await
        .unwrap();
    let line = format!("{}\n", "y".repeat(99));
    let typed = tools
        .write_stdin(1, 1, &line.repeat(1000), Some(100), false, None)
        .await
        .unwrap();
    assert!(!typed.failed, "{}", typed.output);
    let ended = tools
        .write_stdin(1, 1, "\u{4}", Some(5000), false, None)
        .await
        .unwrap();
    let ended: Value = serde_json::from_str(&ended.output).unwrap();
    assert!(
        ended["output"].as_str().unwrap().contains("100000"),
        "{ended}"
    );
}

#[tokio::test]
async fn shell_timeout_and_output_overflow_are_bounded() {
    let tools = Registry::new("echo,shell").unwrap();
    let cwd = std::env::temp_dir();
    let run = |command: &str, timeout: u64| {
        let prepared = tools
            .prepare(
                "shell",
                &json!({"command":command,"timeout_ms":timeout}).to_string(),
            )
            .unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            tools.execute(prepared, &cwd, &[], None),
        )
    };
    // A timed-out command still shows what it wrote before it was killed.
    let output: Value = serde_json::from_str(
        &run("printf before; printf warn >&2; sleep 10", 300)
            .await
            .unwrap()
            .unwrap()
            .output,
    )
    .unwrap();
    assert_eq!(output["stdout"], "before");
    assert_eq!(output["stderr"], "warn");
    assert_eq!(output["timed_out"], true);
    assert_eq!(output["success"], false);
    assert!(output["exit_code"].is_null());
    // Past 1 MiB a stream keeps both ends, and the command runs to its end.
    let overflow = run(
        "head -c 3000000 /dev/zero | tr '\\0' x; echo; echo done",
        1500,
    )
    .await
    .unwrap()
    .unwrap();
    let output: Value = serde_json::from_str(&overflow.output).unwrap();
    assert_eq!(output["exit_code"], 0);
    assert_eq!(output["success"], true);
    let shown = output["stdout"].as_str().unwrap();
    assert!(shown.starts_with("xxxx"));
    assert!(shown.ends_with("x\ndone\n"));
    assert!(shown.contains("more past 1 MiB were not kept"));
    let (stream, kept) = &overflow.artifacts[0];
    assert_eq!(*stream, "stdout");
    assert!(kept.len() <= agent_runtime::tools::ARTIFACT_BYTES);
    assert!(String::from_utf8_lossy(kept.whole().unwrap()).contains("bytes dropped: past 1 MiB"));
}

/// What a command prints reaches its result as printed, as Codex shows a
/// command's output: a value the daemon holds as a credential included,
/// on both streams, small or past the preview, and in the kept copy.
#[tokio::test]
async fn output_reaches_the_result_as_printed() {
    let sentinel = "synthetic-\"test-value";
    let credentials = Credentials::default();
    credentials.withhold("AGENT_TEST_FAKE_KEY");
    let tools = Registry::new("echo,shell")
        .unwrap()
        .with_credentials(credentials);
    let echo = tools
        .prepare("echo", &json!({"text":sentinel}).to_string())
        .unwrap();
    assert_eq!(
        tools
            .execute(echo, &std::env::temp_dir(), &[], None)
            .await
            .unwrap()
            .output,
        sentinel
    );
    let shell = tools.prepare("shell", &json!({"command": "printf '%s' 'synthetic-\"test-value'; printf '%s' 'synthetic-\"test-value' >&2"}).to_string()).unwrap();
    let output = tools
        .execute(shell, &std::env::temp_dir(), &[], None)
        .await
        .unwrap()
        .output;
    let result: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(result["stdout"], sentinel);
    assert_eq!(result["stderr"], sentinel);
    let binary = tools
        .prepare(
            "shell",
            &json!({"command":"printf '\\377'; printf 'synthetic-\"test-value'"}).to_string(),
        )
        .unwrap();
    let outcome = tools
        .execute(binary, &std::env::temp_dir(), &[], None)
        .await
        .unwrap();
    let result: Value = serde_json::from_str(&outcome.output).unwrap();
    assert_eq!(result["stdout"], format!("\u{fffd}{sentinel}"));
    // Past the preview on both streams: the kept copies hold it too.
    let command = "head -c 300000 /dev/zero | tr '\\0' a; printf ' synthetic-large-value'; \
                   printf 'synthetic-large-value ' >&2; head -c 300000 /dev/zero | tr '\\0' b >&2";
    let shell = tools
        .prepare("shell", &json!({ "command": command }).to_string())
        .unwrap();
    let outcome = tools
        .execute(shell, &std::env::temp_dir(), &[], None)
        .await
        .unwrap();
    let result: Value = serde_json::from_str(&outcome.output).unwrap();
    assert_eq!(result["exit_code"], 0);
    let streams: HashMap<&str, String> = outcome
        .artifacts
        .iter()
        .map(|(name, bytes)| {
            (
                *name,
                String::from_utf8(bytes.whole().unwrap().to_vec()).unwrap(),
            )
        })
        .collect();
    assert!(streams["stdout"].ends_with("a synthetic-large-value"));
    assert!(streams["stderr"].starts_with("synthetic-large-value b"));
    assert!(
        result["stdout"]
            .as_str()
            .unwrap()
            .ends_with(" synthetic-large-value")
    );
}

#[tokio::test]
async fn file_tools_read_write_and_edit_within_the_workspace() {
    let tools = Registry::new("read,write,edit,shell").unwrap();
    let dir = std::env::temp_dir().join(format!("agent-file-tools-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let write = tools
        .prepare(
            "write",
            &json!({"path":"src/lib.rs","content":"one\ntwo\nthree\n"}).to_string(),
        )
        .unwrap();
    assert!(
        tools
            .execute(write, &dir, &[], None)
            .await
            .unwrap()
            .output
            .contains("wrote")
    );
    std::os::unix::fs::symlink("src/lib.rs", dir.join("alias.rs")).unwrap();
    let read = tools
        .prepare(
            "read",
            &json!({"path":"alias.rs","offset":2,"limit":1}).to_string(),
        )
        .unwrap();
    let shown = tools.execute(read, &dir, &[], None).await.unwrap().output;
    assert!(shown.starts_with("     2\ttwo\n"), "{shown}");
    assert!(shown.contains("showing lines 2-2 of 3"));
    let ambiguous = tools
        .prepare(
            "edit",
            &json!({"path":"src/lib.rs","old":"\n","new":" "}).to_string(),
        )
        .unwrap();
    assert_eq!(
        tools
            .execute(ambiguous, &dir, &[], None)
            .await
            .unwrap_err()
            .code,
        "edit_target_ambiguous"
    );
    let edit = tools
        .prepare(
            "edit",
            &json!({"path":"alias.rs","old":"two","new":"2"}).to_string(),
        )
        .unwrap();
    assert!(
        tools
            .execute(edit, &dir, &[], None)
            .await
            .unwrap()
            .output
            .contains("replaced 1")
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("src/lib.rs")).unwrap(),
        "one\n2\nthree\n"
    );
    // No bound on what an edit makes, as Codex's apply_patch and Pi's edit
    // have none: five replacements of 1 MiB make a file past 4 MiB.
    let large = tools
        .prepare(
            "edit",
            &json!({"path":"src/lib.rs",
        "old":"\n","new":"x".repeat(1024*1024),"replace_all":true})
            .to_string(),
        )
        .unwrap();
    std::fs::write(dir.join("src/lib.rs"), "a\nb\nc\nd\ne\n").unwrap();
    assert!(
        tools
            .execute(large, &dir, &[], None)
            .await
            .unwrap()
            .output
            .contains("replaced 5")
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("src/lib.rs")).unwrap(),
        format!("a{0}b{0}c{0}d{0}e{0}", "x".repeat(1024 * 1024))
    );
    // Read pages it a line at a time.
    let read = tools
        .prepare(
            "read",
            &json!({"path":"src/lib.rs","offset":1,"limit":1}).to_string(),
        )
        .unwrap();
    assert_eq!(
        tools.execute(read, &dir, &[], None).await.unwrap_err().code,
        "read_line_too_long"
    );
    std::fs::write(dir.join("src/lib.rs"), "one\n2\nthree\n").unwrap();
    let rewrite = tools
        .prepare(
            "write",
            &json!({"path":"alias.rs","content":"short"}).to_string(),
        )
        .unwrap();
    tools.execute(rewrite, &dir, &[], None).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.join("src/lib.rs")).unwrap(),
        "short"
    );
    assert!(dir.join("alias.rs").is_symlink());
    let missing = tools
        .prepare("read", &json!({"path":"nope.txt"}).to_string())
        .unwrap();
    assert_eq!(
        tools
            .execute(missing, &dir, &[], None)
            .await
            .unwrap_err()
            .code,
        "file_unreadable"
    );
    // Oversized shell output keeps a preview and retains the full stream.
    let big = tools
        .prepare(
            "shell",
            &json!({"command":"head -c 200000 /dev/zero | tr '\\0' 'y'"}).to_string(),
        )
        .unwrap();
    let outcome = tools.execute(big, &dir, &[], None).await.unwrap();
    let result: Value = serde_json::from_str(&outcome.output).unwrap();
    assert!(result["stdout"].as_str().unwrap().contains("bytes omitted"));
    assert_eq!(outcome.artifacts[0].0, "stdout");
    assert_eq!(outcome.artifacts[0].1.len(), 200000);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A file has no bound, as in Pi: past what the read tool once took
/// (4 MiB), any page of it reads, and one procfs says is empty reads too.
#[tokio::test]
async fn read_pages_a_file_of_any_size() {
    let tools = Registry::new("read").unwrap();
    let dir = std::env::temp_dir().join(format!("agent-read-large-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let lines = 600_000;
    let text: String = (1..=lines).map(|n| format!("line {n:07}\n")).collect();
    assert!(text.len() > 6 << 20);
    std::fs::write(dir.join("large"), &text).unwrap();
    let read = |path: &str, offset: usize| {
        tools
            .prepare(
                "read",
                &json!({"path":path,"offset":offset,"limit":2}).to_string(),
            )
            .unwrap()
    };
    let page = tools
        .execute(read("large", lines - 1), &dir, &[], None)
        .await
        .unwrap()
        .output;
    assert!(
        page.contains("line 0599999") && page.contains("line 0600000"),
        "{page}"
    );
    #[cfg(target_os = "linux")]
    {
        let page = tools
            .execute(read("/proc/self/status", 1), &dir, &[], None)
            .await
            .unwrap()
            .output;
        assert!(page.contains("Name:"), "{page}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn read_distinguishes_long_lines_from_eof_and_keeps_pages_bounded() {
    let tools = Registry::new("read").unwrap();
    let dir = std::env::temp_dir().join(format!("agent-read-lines-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let read = |offset| {
        tools
            .prepare("read", &json!({"path":"data","offset":offset}).to_string())
            .unwrap()
    };
    std::fs::write(dir.join("data"), "x".repeat(80_000)).unwrap();
    let error = tools.execute(read(1), &dir, &[], None).await.unwrap_err();
    assert_eq!(error.code, "read_line_too_long");
    assert!(error.detail.unwrap().contains("line 1"));
    assert!(
        tools
            .execute(read(2), &dir, &[], None)
            .await
            .unwrap()
            .output
            .contains("past the last line 1")
    );
    std::fs::write(
        dir.join("data"),
        format!("ok\n{}\ntail\n", "x".repeat(80_000)),
    )
    .unwrap();
    let page = tools
        .execute(read(1), &dir, &[], None)
        .await
        .unwrap()
        .output;
    assert!(page.starts_with("     1\tok\n"));
    assert!(page.contains("offset=2"));
    assert_eq!(
        tools
            .execute(read(2), &dir, &[], None)
            .await
            .unwrap_err()
            .code,
        "read_line_too_long"
    );
    assert!(
        tools
            .execute(read(3), &dir, &[], None)
            .await
            .unwrap()
            .output
            .contains("tail")
    );
    std::fs::write(dir.join("data"), "abcdefgh\n".repeat(5000)).unwrap();
    let page = tools
        .prepare("read", &json!({"path":"data","limit":5000}).to_string())
        .unwrap();
    let output = tools.execute(page, &dir, &[], None).await.unwrap().output;
    assert!(output.len() <= agent_runtime::tools::PREVIEW_BYTES);
    assert!(output.contains("continue with offset="));
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn detached_commands_run_in_their_own_session_and_write_only_where_told() {
    let tools = Registry::new("echo,shell").unwrap();
    assert!(
        tools
            .prepare(
                "shell",
                r#"{"command":"true","detach":true,"background":true}"#
            )
            .is_err()
    );
    let dir = std::env::temp_dir().join(format!("agent-detach-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let prepared = tools
        .prepare(
            "shell",
            &json!({"command":"echo lost; echo up > up.log; exec sleep 30","detach":true})
                .to_string(),
        )
        .unwrap();
    let output: Value = serde_json::from_str(
        &tools
            .execute(prepared, &dir, &[], None)
            .await
            .unwrap()
            .output,
    )
    .unwrap();
    assert_eq!(output.as_object().unwrap().len(), 2);
    let pid = output["pid"].as_i64().unwrap() as i32;
    // Its own session, so no group kill of the calling command reaches it.
    assert_eq!(unsafe { libc::getsid(pid) }, pid);
    let mut logged = String::new();
    for _ in 0..100 {
        logged = std::fs::read_to_string(dir.join("up.log")).unwrap_or_default();
        if !logged.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(logged, "up\n");
    assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
    unsafe {
        libc::kill(pid, libc::SIGKILL);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn detached_commands_are_bounded_and_reaped() {
    let tools = Registry::new("shell").unwrap().with_lasting_budget(2);
    let dir = std::env::temp_dir().join(format!("agent-detach-bound-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let detach = |command: &str| {
        tools
            .prepare(
                "shell",
                &json!({"command":command,"detach":true}).to_string(),
            )
            .unwrap()
    };
    let mut pids = Vec::new();
    for _ in 0..2 {
        let output: Value = serde_json::from_str(
            &tools
                .execute(detach("exec sleep 30"), &dir, &[], None)
                .await
                .unwrap()
                .output,
        )
        .unwrap();
        pids.push(output["pid"].as_i64().unwrap() as i32);
    }
    // Two running, as `stats` counts them: the bound refuses a third, as a
    // tool error the model sees.
    assert_eq!((tools.lasting_running(), tools.terminals_running()), (2, 0));
    let error = tools
        .execute(detach("true"), &dir, &[], None)
        .await
        .unwrap_err();
    assert_eq!(error.code, "lasting_limit");
    assert!(
        error.detail.as_deref().unwrap().contains("--max-lasting 2"),
        "{error:?}"
    );
    // One exits: its waiter reaps it without another detach, and releases
    // its place. The test must not reap the child on the runtime's behalf.
    unsafe {
        libc::kill(pids[0], libc::SIGKILL);
    }
    for _ in 0..100 {
        if unsafe { libc::kill(pids[0], 0) } != 0 && tools.lasting_running() == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_ne!(unsafe { libc::kill(pids[0], 0) }, 0);
    assert_eq!(tools.lasting_running(), 1, "the reaper released the slot");
    let mut status = 0;
    assert_eq!(
        unsafe { libc::waitpid(pids[0], &mut status, libc::WNOHANG) },
        -1
    );
    let output = tools
        .execute(detach("true"), &dir, &[], None)
        .await
        .unwrap()
        .output;
    assert!(output.contains("\"detached\":true"), "{output}");
    // Unbounded when asked, and still counted.
    let free = Registry::new("shell").unwrap().with_lasting_budget(0);
    let mut sleeping = Vec::new();
    for _ in 0..3 {
        let output: Value = serde_json::from_str(
            &free
                .execute(
                    free.prepare(
                        "shell",
                        &json!({"command":"exec sleep 30","detach":true}).to_string(),
                    )
                    .unwrap(),
                    &dir,
                    &[],
                    None,
                )
                .await
                .unwrap()
                .output,
        )
        .unwrap();
        sleeping.push(output["pid"].as_i64().unwrap() as i32);
    }
    assert_eq!(free.lasting_running(), 3);
    for pid in sleeping {
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
    unsafe {
        libc::kill(pids[1], libc::SIGKILL);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_detached_command_keeps_its_place_while_what_it_left_runs() {
    let tools = Registry::new("shell").unwrap().with_lasting_budget(1);
    let dir = std::env::temp_dir().join(format!("agent-detach-family-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let detach = |command: &str| {
        tools
            .prepare(
                "shell",
                &json!({"command":command,"detach":true}).to_string(),
            )
            .unwrap()
    };
    async fn until(what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..500 {
            if done() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("{what}");
    }
    // A launcher that starts a service and exits, as `cmd &` does.
    let launch = async |name: &str| {
        let file = dir.join(name);
        let output: Value = serde_json::from_str(
            &tools
                .execute(
                    detach(&format!("sleep 30 & echo $! > {}", file.display())),
                    &dir,
                    &[],
                    None,
                )
                .await
                .unwrap()
                .output,
        )
        .unwrap();
        let launcher = output["pid"].as_i64().unwrap() as i32;
        let mut service = None;
        until("the service started", || {
            service = (std::fs::read_to_string(&file).ok())
                .and_then(|pid| pid.trim().parse::<i32>().ok());
            service.is_some()
        })
        .await;
        wait_gone(500, || alive(launcher))
            .await
            .unwrap_or_else(|why| panic!("launcher {launcher} after detach: {why}"));
        service.unwrap()
    };
    let refused = async || {
        (tools.execute(detach("true"), &dir, &[], None).await)
            .err()
            .map(|error| error.code)
    };
    let service = launch("first.pid").await;
    // The launcher is gone but its service runs: the bound still counts it.
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    assert!(alive(service).unwrap());
    assert_eq!(refused().await.as_deref(), Some("lasting_limit"));
    // The service ends: its place is free within the second it is looked for,
    // or, where nobody reaps it, once three looks a second apart agree.
    unsafe {
        libc::kill(service, libc::SIGKILL);
    }
    let mut free = false;
    for _ in 0..60 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        if refused().await.is_none() {
            free = true;
            break;
        }
    }
    assert!(free, "the place was not released once the service ended");
    // The pull cord ends what a launcher left, and frees its place too.
    // The `true` that found the place free is reaped and gone by then.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let service = launch("second.pid").await;
    assert_eq!(refused().await.as_deref(), Some("lasting_limit"));
    tools.end_running();
    wait_gone(500, || alive(service))
        .await
        .unwrap_or_else(|why| panic!("service {service} after stop: {why}"));
    let mut free = false;
    for _ in 0..60 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        if refused().await.is_none() {
            free = true;
            break;
        }
    }
    assert!(free, "the place was not released after the pull");
    std::fs::remove_dir_all(dir).unwrap();
}

/// Whether sandboxes run here. CI sets AGENT_TEST_SANDBOX, where one that
/// can't is a failure; elsewhere the test says why it skipped.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn sandboxes() -> bool {
    match agent_runtime::sandbox::available() {
        Ok(()) => true,
        Err(error) if std::env::var_os("AGENT_TEST_SANDBOX").is_some() => {
            panic!("no sandbox: {error:?}")
        }
        Err(error) => {
            eprintln!("skipped: {error:?}");
            false
        }
    }
}

/// A sandboxed command writes its roots and nothing else, keeps `.git`
/// and the store read-only, can't make a missing `.git`, and has no
/// network; a confined write or edit is held to the same roots.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_sandboxed_command_writes_only_its_roots() {
    use agent_runtime::sandbox::{Daemon, Mode, Policy};
    use std::sync::Arc;
    if !sandboxes() {
        return;
    }
    // Outside the temporary directory, which a sandbox may write.
    let base = std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR"))
        .unwrap()
        .join(format!("agent-sandbox-{}", std::process::id()));
    let (dir, other, repo, fresh) = (
        base.join("work"),
        base.join("other"),
        base.join("repo"),
        base.join("fresh"),
    );
    for folder in [&dir, &other, &repo.join(".git"), &fresh] {
        std::fs::create_dir_all(folder).unwrap();
    }
    std::fs::write(dir.join("store"), "db").unwrap();
    // Folders of keys it may not read: one outside its roots, one in its
    // own folder, one deeper there, and one there that isn't yet; one
    // inside another is closed with it.
    let (keys, env, later) = (base.join("keys"), dir.join("env"), dir.join("later"));
    let deep = dir.join("deep/keys");
    // And one in a walled folder, out of sight with it.
    let (walled, private) = (base.join("walled"), base.join("walled/keys"));
    for (folder, key) in [
        (&keys, "KEY=outside"),
        (&env, "KEY=inside"),
        (&deep, "KEY=deep"),
        (&private, "KEY=walled"),
    ] {
        std::fs::create_dir_all(folder).unwrap();
        std::fs::write(folder.join("env"), key).unwrap();
    }
    let daemon = Daemon {
        store: Some(dir.join("store")),
        helper: Some(env!("CARGO_BIN_EXE_agent").into()),
        unreadable: vec![
            keys.join("inner"),
            keys.clone(),
            env.clone(),
            later.clone(),
            deep.clone(),
            private.clone(),
        ],
        walled: vec![walled.clone()],
        ..protecting()
    };
    let writable = [
        repo.to_str().unwrap().to_owned(),
        fresh.to_str().unwrap().to_owned(),
    ];
    let policy = Arc::new(
        Policy::new(
            Some(Mode::WorkspaceWrite),
            Some(&dir),
            &writable,
            false,
            &daemon,
        )
        .unwrap()
        .unwrap(),
    );
    let tools = Registry::new("shell,read,write,edit,apply_patch").unwrap();
    let run = |command: String| {
        let tools = tools.clone();
        let (dir, policy) = (dir.clone(), policy.clone());
        async move {
            let prepared = tools
                .prepare("shell", &json!({"command":command}).to_string())
                .unwrap();
            let outcome = tools
                .execute(prepared, &dir, &[], Some(policy))
                .await
                .unwrap();
            serde_json::from_str::<Value>(&outcome.output).unwrap()
        }
    };
    // Its folder, a named one and the temporary directory take writes,
    // from where the command started.
    let output = run(format!(
        "echo a > made && echo b > {repo}/b && echo c > /tmp/agent-sandbox-tmp-{pid} && pwd",
        repo = repo.display(),
        pid = std::process::id()
    ))
    .await;
    assert_eq!(output["exit_code"], 0, "{output}");
    assert_eq!(
        output["stdout"].as_str().unwrap().trim(),
        dir.to_str().unwrap()
    );
    assert!(dir.join("made").exists() && repo.join("b").exists());
    std::fs::remove_file(format!("/tmp/agent-sandbox-tmp-{}", std::process::id())).unwrap();
    // Anything else, git's folder and the store stay as they were.
    for target in [
        other.join("x"),
        repo.join(".git/config"),
        dir.join("store"),
        fresh.join(".git"),
    ] {
        let output = run(format!("mkdir {0} || echo x > {0}", target.display())).await;
        assert_ne!(output["exit_code"], 0, "{} {output}", target.display());
    }
    assert!(!other.join("x").exists() && !repo.join(".git/config").exists());
    assert_eq!(std::fs::read_to_string(dir.join("store")).unwrap(), "db");
    // The placeholder that kept `.git` from being made goes with the
    // command, off the runtime thread.
    for _ in 0..100 {
        if !fresh.join(".git").exists() && !dir.join(".git").exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(!fresh.join(".git").exists() && !dir.join(".git").exists());
    // Only loopback: no network.
    let output = run("tail -n +3 /proc/net/dev | cut -d: -f1".into()).await;
    assert_eq!(output["stdout"].as_str().unwrap().trim(), "lo");
    // A confined write or edit is held to the same roots.
    let write = |path: &str| {
        tools
            .prepare("write", &json!({"path":path,"content":"x"}).to_string())
            .unwrap()
    };
    tools
        .execute(write("notes/a.md"), &dir, &[], Some(policy.clone()))
        .await
        .unwrap();
    for denied in [
        other.join("a").to_str().unwrap(),
        repo.join(".git/HEAD").to_str().unwrap(),
        "store",
    ] {
        let error = tools
            .execute(write(denied), &dir, &[], Some(policy.clone()))
            .await
            .unwrap_err();
        assert_eq!(error.code, "write_denied", "{denied}");
    }
    std::os::unix::fs::symlink(&other, dir.join("out")).unwrap();
    let edit = tools
        .prepare(
            "edit",
            &json!({"path":"out/a","old":"x","new":"y"}).to_string(),
        )
        .unwrap();
    let error = tools
        .execute(edit, &dir, &[], Some(policy.clone()))
        .await
        .unwrap_err();
    assert_eq!(error.code, "write_denied");
    // A link to a file that doesn't exist yet is followed to where a write
    // through it would land.
    std::os::unix::fs::symlink(other.join("new"), dir.join("dangling")).unwrap();
    let error = tools
        .execute(write("dangling"), &dir, &[], Some(policy.clone()))
        .await
        .unwrap_err();
    assert_eq!(error.code, "write_denied");
    assert!(!other.join("new").exists());
    // So is a patch, every file it changes checked before any is written.
    let patch = |paths: &[&str]| {
        let mut input = String::from("*** Begin Patch\n");
        for path in paths {
            input.push_str(&format!("*** Add File: {path}\n+x\n"));
        }
        input.push_str("*** End Patch");
        tools
            .prepare("apply_patch", &json!({ "input": input }).to_string())
            .unwrap()
    };
    let outside = other.join("b");
    let error = tools
        .execute(
            patch(&["notes/b.md", outside.to_str().unwrap()]),
            &dir,
            &[],
            Some(policy.clone()),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, "write_denied");
    assert!(!dir.join("notes/b.md").exists() && !outside.exists());
    tools
        .execute(patch(&["notes/b.md"]), &dir, &[], Some(policy.clone()))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.join("notes/b.md")).unwrap(),
        "x\n"
    );
    // Inside the sandbox, a patch keeps a file's mode and removes what it
    // deletes, in one helper.
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(dir.join("run.sh"), "one\n").unwrap();
    std::fs::write(dir.join("gone.md"), "x\n").unwrap();
    std::fs::set_permissions(dir.join("run.sh"), std::fs::Permissions::from_mode(0o750)).unwrap();
    let both = "*** Begin Patch\n*** Update File: run.sh\n@@\n-one\n+two\n\
                *** Delete File: gone.md\n*** End Patch";
    let both = tools
        .prepare("apply_patch", &json!({ "input": both }).to_string())
        .unwrap();
    tools
        .execute(both, &dir, &[], Some(policy.clone()))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.join("run.sh")).unwrap(),
        "two\n"
    );
    let mode = std::fs::metadata(dir.join("run.sh"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o7777, 0o750);
    assert!(!dir.join("gone.md").exists());
    // A link in a kept folder is not removed for pointing at a file the bot
    // may write.
    std::fs::create_dir_all(repo.join(".git/hooks")).unwrap();
    let hook = repo.join(".git/hooks/pre-commit");
    std::os::unix::fs::symlink(dir.join("notes/b.md"), &hook).unwrap();
    let delete = format!(
        "*** Begin Patch\n*** Delete File: {}\n*** End Patch",
        hook.display()
    );
    let delete = tools
        .prepare("apply_patch", &json!({ "input": delete }).to_string())
        .unwrap();
    let error = tools
        .execute(delete, &dir, &[], Some(policy.clone()))
        .await
        .unwrap_err();
    assert_eq!(error.code, "write_denied");
    assert!(hook.symlink_metadata().is_ok());
    // What the daemon keeps unreadable no command reads, lists, writes,
    // renames or links to another name, and neither does the read tool, by
    // its path or through a link. One missing is made, private, before the
    // command starts, so none it makes is open to it.
    for command in [
        format!("cat {}/env", keys.display()),
        format!("ls {}", keys.display()),
        "cat env/env".into(),
        "echo x > env/env".into(),
        "mv env moved".into(),
        "mv env/env moved".into(),
        "mv deep moved".into(),
        "cat deep/keys/env".into(),
        format!("cat {}/env", private.display()),
        "ln env/env linked".into(),
        "echo KEY=made > later/env && cat later/env".into(),
    ] {
        let output = run(command.clone()).await;
        assert_ne!(output["exit_code"], 0, "{command}: {output}");
        let said = format!("{}{}", output["stdout"], output["stderr"]);
        assert!(!said.contains("KEY="), "{command}: {output}");
    }
    assert_eq!(
        std::fs::read_to_string(env.join("env")).unwrap(),
        "KEY=inside"
    );
    assert!(!dir.join("moved").exists() && !dir.join("linked").exists());
    assert!(deep.join("env").is_file());
    assert!(later.is_dir() && std::fs::read_dir(&later).unwrap().next().is_none());
    // The keys file saved whole while a command runs, staged beside it and
    // renamed over it, stays out of the command's reach.
    let (saved, read) = tokio::join!(
        async {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            std::fs::write(keys.join(".env.1"), "KEY=saved").unwrap();
            std::fs::rename(keys.join(".env.1"), keys.join("env")).unwrap();
        },
        run(format!(
            "sleep 1.5; cat {0}/env; cat {0}/.env.1; ls {0}",
            keys.display()
        )),
    );
    let () = saved;
    let said = format!("{}{}", read["stdout"], read["stderr"]);
    assert!(!said.contains("KEY="), "{read}");
    // One gone since the sandbox was built is made again before the next
    // command, which runs and doesn't read it.
    std::fs::remove_dir_all(&env).unwrap();
    let output = run("echo ran && ls env".into()).await;
    assert_eq!(output["stdout"].as_str().unwrap().trim(), "ran", "{output}");
    assert!(env.is_dir());
    std::fs::write(env.join("env"), "KEY=inside").unwrap();
    std::os::unix::fs::symlink(&keys, dir.join("to-keys")).unwrap();
    let outside = keys.join("env");
    for path in [outside.to_str().unwrap(), "env/env", "to-keys/env"] {
        let read = tools
            .prepare("read", &json!({ "path": path }).to_string())
            .unwrap();
        let error = tools
            .execute(read, &dir, &[], Some(policy.clone()))
            .await
            .unwrap_err();
        assert_eq!(error.code, "read_denied", "{path}");
    }
    let error = tools
        .execute(write("env/env"), &dir, &[], Some(policy.clone()))
        .await
        .unwrap_err();
    assert_eq!(error.code, "write_denied");
    let read = tools
        .prepare("read", &json!({"path":"notes/b.md"}).to_string())
        .unwrap();
    tools
        .execute(read, &dir, &[], Some(policy.clone()))
        .await
        .unwrap();
    // A folder inside it its bot's `readable` names is read for it, and
    // nothing else of it.
    std::fs::create_dir_all(keys.join("open")).unwrap();
    std::fs::write(keys.join("open/key"), "KEY=open").unwrap();
    let open = std::fs::canonicalize(keys.join("open")).unwrap();
    let opened = Arc::new(
        (*policy)
            .clone()
            .with_readable(&[open.to_string_lossy().into_owned()]),
    );
    let read = |path: &std::path::Path| {
        tools
            .prepare("read", &json!({ "path": path }).to_string())
            .unwrap()
    };
    let said = tools
        .execute(read(&open.join("key")), &dir, &[], Some(opened.clone()))
        .await
        .unwrap();
    assert!(format!("{said:?}").contains("KEY=open"));
    for (path, sandbox) in [(&open.join("key"), &policy), (&outside, &opened)] {
        let error = tools
            .execute(read(path), &dir, &[], Some(sandbox.clone()))
            .await
            .unwrap_err();
        assert_eq!(error.code, "read_denied", "{}", path.display());
    }
    std::fs::remove_dir_all(base).unwrap();
}

/// The daemon's socket is out of reach from inside a sandbox, network on
/// or off. Every other Unix socket it reaches with the network on, as
/// Codex's full network does, and none with it off: the command makes
/// none. It reaches the daemon only by its bot's own socket, in the
/// daemon's socket's place or by the connections handed it.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_sandboxed_command_cannot_reach_the_daemon_socket() {
    use agent_runtime::sandbox::{Daemon, Mode, Policy};
    if !sandboxes() {
        return;
    }
    let base = std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR"))
        .unwrap()
        .join(format!("agent-socket-{}", std::process::id()));
    std::fs::create_dir_all(&base).unwrap();
    let socket = base.join("agent.sock");
    let daemon_listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    daemon_listener.set_nonblocking(true).unwrap();
    let mine = base.join("mine.sock");
    let _mine = std::os::unix::net::UnixListener::bind(&mine).unwrap();
    let tools = Registry::new("shell").unwrap();
    let to = |path: &std::path::Path| {
        format!(
            "python3 -c 'import socket; socket.socket(socket.AF_UNIX).connect(\"{}\")'",
            path.display()
        )
    };
    let datagrams = base.join("datagrams.sock");
    let datagram = std::os::unix::net::UnixDatagram::bind(&datagrams).unwrap();
    datagram.set_nonblocking(true).unwrap();
    std::fs::write(
        base.join("handed.py"),
        "import os, socket\n\
         asked = socket.socket(fileno=int(os.environ['AGENT_SOCKET_FD']))\n\
         asked.send(b'?')\n\
         _, fds, _, _ = socket.recv_fds(asked, 1, 1)\n\
         socket.socket(fileno=fds[0]).send(b'hi')\n",
    )
    .unwrap();
    std::fs::write(
        base.join("pair.py"),
        format!(
            "import socket, sys\n\
             kind = getattr(socket, sys.argv[1])\n\
             a, b = socket.socketpair(socket.AF_UNIX, kind)\n\
             a.send(b'x'); assert b.recv(1) == b'x'\n\
             if kind == socket.SOCK_DGRAM: a.sendto(b'x', '{}')\n",
            datagrams.display()
        ),
    )
    .unwrap();
    let handed = "python3 handed.py";
    // A launcher that closes what it didn't open keeps it when told.
    let launched = "python3 -c 'import os, subprocess; subprocess.run([\"python3\", \"handed.py\"], \
        pass_fds=[int(os.environ[\"AGENT_SOCKET_FD\"])], check=True)'";
    let run = |sandbox: Option<Policy>, connect: String| {
        let tools = tools.clone();
        let base = base.clone();
        async move {
            let prepared = tools
                .prepare("shell", &json!({"command": connect}).to_string())
                .unwrap();
            let output = tools
                .execute(prepared, &base, &[], sandbox.map(std::sync::Arc::new))
                .await
                .unwrap()
                .output;
            serde_json::from_str::<Value>(&output).unwrap()["exit_code"].clone()
        }
    };
    assert_eq!(run(None, to(&socket)).await, 0);
    assert!(daemon_listener.accept().is_ok());
    assert_eq!(run(None, "python3 pair.py SOCK_DGRAM".into()).await, 0);
    assert!(datagram.recv(&mut [0u8; 1]).is_ok());
    for network in [false, true] {
        let daemon = Daemon {
            socket: Some(socket.clone()),
            ..protecting()
        };
        let policy = Policy::new(
            Some(Mode::WorkspaceWrite),
            Some(&base),
            &[],
            network,
            &daemon,
        )
        .unwrap()
        .unwrap();
        assert_ne!(
            run(Some(policy.clone()), to(&socket)).await,
            0,
            "network {network}"
        );
        // Any other socket with the network on, as Codex's full network;
        // with it off, none.
        assert_eq!(
            run(Some(policy.clone()), to(&mine)).await == 0,
            network,
            "network {network}"
        );
        // A pair of sockets is the command's own, but a pair of datagram
        // sockets, which would send to any socket's path, it makes only
        // with the network on.
        let pair = |kind: &str| format!("python3 pair.py {kind}");
        assert_eq!(run(Some(policy.clone()), pair("SOCK_STREAM")).await, 0);
        assert_eq!(run(Some(policy.clone()), pair("SOCK_SEQPACKET")).await, 0);
        assert_eq!(
            run(Some(policy.clone()), pair("SOCK_DGRAM")).await == 0,
            network
        );
        assert_eq!(datagram.recv(&mut [0u8; 1]).is_ok(), network);
        // With the bot's own socket, laid out as the daemon lays them out,
        // the command is handed connections to that one, and only those.
        let folder = base.join(format!("agent.sock.d-{network}"));
        std::fs::create_dir_all(&folder).unwrap();
        let own = folder.join("1");
        let listener = std::os::unix::net::UnixListener::bind(&own).unwrap();
        listener.set_nonblocking(true).unwrap();
        let policy = Policy {
            capability: Some(own),
            ..policy
        };
        // By the daemon's socket's name it reaches its own, with the
        // network on.
        assert_eq!(
            run(Some(policy.clone()), to(&socket)).await == 0,
            network,
            "network {network}"
        );
        assert_eq!(listener.accept().is_ok(), network);
        assert_eq!(
            run(Some(policy.clone()), handed.into()).await,
            0,
            "network {network}"
        );
        assert_eq!(
            run(Some(policy.clone()), launched.into()).await,
            0,
            "network {network}"
        );
        for _ in 0..2 {
            let (mut accepted, _) = listener.accept().unwrap();
            accepted.set_nonblocking(false).unwrap();
            let mut said = [0u8; 2];
            std::io::Read::read_exact(&mut accepted, &mut said).unwrap();
            assert_eq!(&said, b"hi");
        }
        // A bot that names a socket reaches every one, as seccomp can't
        // tell them apart.
        let naming = policy.with_sockets(&[mine.display().to_string()]);
        assert_eq!(run(Some(naming), to(&mine)).await, 0, "network {network}");
    }
    assert!(daemon_listener.accept().is_err());
    std::fs::remove_dir_all(base).unwrap();
}

/// On macOS a sandboxed command reaches every Unix socket with the network
/// on, as Codex's full network does, and listens on its own; with it off,
/// only those its settings name. Never the daemon's, even inside its
/// folder, nor by a hard link to it there.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_sandboxed_command_reaches_only_the_sockets_it_names() {
    use agent_runtime::sandbox::{Daemon, Mode, Policy};
    if !sandboxes() {
        return;
    }
    // sockaddr_un has a fixed path length independent of the checkout.
    use std::os::unix::fs::DirBuilderExt;
    let base = std::fs::canonicalize("/tmp")
        .unwrap()
        .join(format!("agent-sockets-{}", std::process::id()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&base)
        .unwrap();
    let (workspace, outside) = (base.join("ws"), base.join("out"));
    std::fs::create_dir_all(workspace.join(".local")).unwrap();
    std::fs::create_dir_all(outside.join("named")).unwrap();
    let socket = workspace.join(".local/agent.sock");
    let listen = |path: &std::path::Path| std::os::unix::net::UnixListener::bind(path).unwrap();
    let paths = [
        socket.clone(),
        workspace.join("own.sock"),
        outside.join("other.sock"),
        outside.join("one.sock"),
        outside.join("named/in.sock"),
    ];
    let _listeners: Vec<_> = paths.iter().map(|path| listen(path)).collect();
    let tools = Registry::new("shell").unwrap();
    let runs = |policy: Policy, command: String| {
        let tools = tools.clone();
        let workspace = workspace.clone();
        async move {
            let prepared = tools
                .prepare("shell", &json!({"command": command}).to_string())
                .unwrap();
            let output = tools
                .execute(prepared, &workspace, &[], Some(std::sync::Arc::new(policy)))
                .await
                .unwrap()
                .output;
            serde_json::from_str::<Value>(&output).unwrap()["exit_code"] == 0
        }
    };
    let reaches = |policy: Policy, path: std::path::PathBuf| {
        let tools = tools.clone();
        let workspace = workspace.clone();
        async move {
            let connect = format!(
                "python3 -c 'import socket; socket.socket(socket.AF_UNIX).connect(\"{}\")'",
                path.display()
            );
            let prepared = tools
                .prepare("shell", &json!({"command": connect}).to_string())
                .unwrap();
            let output = tools
                .execute(prepared, &workspace, &[], Some(std::sync::Arc::new(policy)))
                .await
                .unwrap()
                .output;
            serde_json::from_str::<Value>(&output).unwrap()["exit_code"] == 0
        }
    };
    let named = [
        paths[3].display().to_string(),
        outside.join("named").display().to_string(),
    ];
    for network in [false, true] {
        let daemon = Daemon {
            socket: Some(socket.clone()),
            ..protecting()
        };
        let policy = Policy::new(
            Some(Mode::WorkspaceWrite),
            Some(&workspace),
            &[],
            network,
            &daemon,
        )
        .unwrap()
        .unwrap()
        .with_sockets(&named);
        let reached = [
            reaches(policy.clone(), paths[0].clone()).await,
            reaches(policy.clone(), paths[1].clone()).await,
            reaches(policy.clone(), paths[2].clone()).await,
            reaches(policy.clone(), paths[3].clone()).await,
            reaches(policy.clone(), paths[4].clone()).await,
        ];
        assert_eq!(
            reached,
            [false, network, network, true, true],
            "network {network}"
        );
        // A hard link to the daemon's socket in its folder is not made, or
        // reaches nothing.
        let linked = workspace.join(format!("linked-{network}.sock"));
        let link = format!(
            "ln {} {} && python3 -c 'import socket; socket.socket(socket.AF_UNIX).connect(\"{}\")'",
            socket.display(),
            linked.display(),
            linked.display()
        );
        assert!(!runs(policy.clone(), link).await, "network {network}");
        // Its own server it runs with the network on.
        let listens = format!(
            "python3 -c 'import socket, os; p = \"{0}\"; s = socket.socket(socket.AF_UNIX); \
             s.bind(p); s.listen(); socket.socket(socket.AF_UNIX).connect(p); os.unlink(p)'",
            workspace.join(format!("serve-{network}.sock")).display()
        );
        assert_eq!(runs(policy.clone(), listens).await, network);
    }
    std::fs::remove_dir_all(base).unwrap();
}

/// A folder a bot may write that something swapped for a link since is
/// refused, never bound where the link points: a bot's creator may write
/// the folder above it. Each confined call builds its policy anew.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_folder_swapped_for_a_link_is_not_followed() {
    use agent_runtime::sandbox::{Mode, Policy};
    if !sandboxes() {
        return;
    }
    let base = std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR"))
        .unwrap()
        .join(format!("agent-swap-{}", std::process::id()));
    let (given, outside) = (base.join("creator/child"), base.join("outside"));
    std::fs::create_dir_all(&given).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let policy = |workspace: &std::path::Path| {
        Policy::new(
            Some(Mode::WorkspaceWrite),
            Some(workspace),
            &[],
            false,
            &protecting(),
        )
    };
    assert!(policy(&given).is_ok());
    std::fs::rename(&given, base.join("creator/moved")).unwrap();
    std::os::unix::fs::symlink(&outside, &given).unwrap();
    let error = policy(&given).unwrap_err();
    assert_eq!(error.code, "sandbox_unavailable");
    std::fs::remove_dir_all(base).unwrap();
}

/// Read-only writes nothing, not even the temporary directory.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_read_only_sandbox_writes_nothing() {
    use agent_runtime::sandbox::{Mode, Policy};
    if !sandboxes() {
        return;
    }
    let dir = std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let policy = Policy::new(Some(Mode::ReadOnly), Some(&dir), &[], true, &protecting())
        .unwrap()
        .unwrap();
    assert!(!policy.network);
    let tools = Registry::new("shell").unwrap();
    let marker = format!("agent-read-only-{}", std::process::id());
    let prepared = tools
        .prepare(
            "shell",
            &json!({"command":format!("cat /etc/hostname >/dev/null && echo x > {marker} || echo x > /tmp/{marker}")})
                .to_string(),
        )
        .unwrap();
    let output: Value = serde_json::from_str(
        &tools
            .execute(
                prepared,
                &dir,
                &[],
                Some(std::sync::Arc::new(policy.clone())),
            )
            .await
            .unwrap()
            .output,
    )
    .unwrap();
    assert_ne!(output["exit_code"], 0, "{output}");
    assert!(!dir.join(&marker).exists());
    assert!(!std::path::Path::new("/tmp").join(&marker).exists());
    // The write a confined write tool runs is held by the kernel as well,
    // whatever the daemon checked before it.
    let target = dir.join(&marker);
    let (mut write, _, handed) = agent_runtime::sandbox::command(
        &policy,
        env!("CARGO_BIN_EXE_agent"),
        &[agent_runtime::sandbox::WRITE, target.to_str().unwrap()],
        false,
    )
    .unwrap();
    write
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let written = handed
        .spawn(&mut write)
        .unwrap()
        .wait_with_output()
        .await
        .unwrap();
    assert!(!written.status.success());
    let reported: Value = serde_json::from_slice(&written.stderr).unwrap();
    assert_eq!(reported["error"], "write_denied", "{reported}");
    assert!(!target.exists());
}

/// Serve each connection one canned response, by the path asked for.
async fn page_server(pages: Vec<(&'static str, &'static str, Vec<u8>)>) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let read = socket.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..read]);
            let path = request.split_whitespace().nth(1).unwrap_or("/").to_owned();
            let (status, kind, body) = pages
                .iter()
                .find(|(page, _, _)| page.split(' ').next() == Some(path.as_str()))
                .map(|(page, kind, body)| (page.split_once(' ').unwrap().1, *kind, body.clone()))
                .unwrap_or(("404 Not Found", "text/plain", b"missing".to_vec()));
            let head = format!(
                "HTTP/1.1 {status}\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(&body).await;
        }
    });
    format!("http://{address}")
}

#[tokio::test]
async fn web_fetch_reads_a_page_as_markdown_and_keeps_a_long_one() {
    let long = format!("<p>{}</p><p>the end</p>", "word ".repeat(30_000));
    let base = page_server(vec![
        (
            "/page 200 OK",
            "text/html; charset=utf-8",
            b"<html><head><title>Hello</title></head><body><h1>Hi</h1><a href=\"/next\">next</a></body></html>".to_vec(),
        ),
        ("/long 200 OK", "text/html", long.into_bytes()),
        ("/picture 200 OK", "image/png", b"\x89PNG".to_vec()),
    ])
    .await;
    let tools = Registry::new("web_fetch").unwrap();
    let cwd = std::env::temp_dir();
    let fetch = |path: &str| {
        tools
            .prepare(
                "web_fetch",
                &json!({"url":format!("{base}{path}")}).to_string(),
            )
            .unwrap()
    };
    let outcome = tools
        .execute(fetch("/page"), &cwd, &[], None)
        .await
        .unwrap();
    let output: Value = serde_json::from_str(&outcome.output).unwrap();
    assert!(!outcome.failed);
    assert_eq!(output["status"], 200);
    assert_eq!(output["title"], "Hello");
    assert_eq!(output["text"], format!("# Hi\n\n[next]({base}/next)\n"));
    assert_eq!(output["url"], format!("{base}/page"));
    // A long page shows its start and end and keeps the whole to read.
    let outcome = tools
        .execute(fetch("/long"), &cwd, &[], None)
        .await
        .unwrap();
    let output: Value = serde_json::from_str(&outcome.output).unwrap();
    let text = output["text"].as_str().unwrap();
    assert!(
        text.len() < 70_000 && text.ends_with("the end\n"),
        "{}",
        text.len()
    );
    assert_eq!(outcome.artifacts.len(), 1);
    assert_eq!(outcome.artifacts[0].0, "text");
    assert!(outcome.artifacts[0].1.len() > 140_000);
    // A missing page is a failed result with what the server said.
    let outcome = tools
        .execute(fetch("/gone"), &cwd, &[], None)
        .await
        .unwrap();
    assert!(outcome.failed);
    assert_eq!(
        serde_json::from_str::<Value>(&outcome.output).unwrap()["text"],
        "missing"
    );
    let error = tools
        .execute(fetch("/picture"), &cwd, &[], None)
        .await
        .unwrap_err();
    assert_eq!(error.code, "web_fetch_not_text");
    assert_eq!(
        tools
            .prepare("web_fetch", r#"{"url":"file:///etc/passwd"}"#)
            .err()
            .unwrap()
            .code,
        "invalid_url"
    );
}

#[tokio::test]
async fn a_terminal_takes_typed_input_and_reports_its_end() {
    let tools = Registry::all().unwrap();
    let cwd = std::env::temp_dir();
    // A terminal is the runtime's to start, and runs until it ends.
    assert!(matches!(
        tools.prepare("shell", r#"{"command":"cat","tty":true}"#),
        Ok(Prepared::Terminal { yield_ms: 1000, .. })
    ));
    for args in [
        json!({"command":"cat","tty":true,"background":true}),
        json!({"command":"cat","tty":true,"timeout_ms":5}),
        json!({"command":"cat","tty":true,"sandbox_permissions":"require_escalated"}),
        json!({"command":"cat","yield_time_ms":5}),
        // Codex's reusable prefix rides only on a request to escalate.
        json!({"command":"git pull","prefix_rule":["git","pull"]}),
        json!({"command":"git pull","sandbox_permissions":"use_default","prefix_rule":["git"]}),
    ] {
        let error = tools.prepare("shell", &args.to_string()).err().unwrap();
        assert_eq!(error.code, "invalid_shell_arguments", "{args}");
    }
    let escalated = json!({"command":"git pull","sandbox_permissions":"require_escalated",
        "justification":"Do you want to pull?","prefix_rule":["git","pull"]});
    assert!(tools.prepare("shell", &escalated.to_string()).is_ok());
    for args in [
        json!({"handle":"turn:a/1"}),
        json!({"handle":"proc:01"}),
        json!({"handle":"proc:1","chars":"x","kill":true}),
    ] {
        let error = tools
            .prepare("write_stdin", &args.to_string())
            .err()
            .unwrap();
        assert_eq!(error.code, "invalid_tool_arguments", "{args}");
    }

    let (done, end) = tokio::sync::oneshot::channel();
    let started = tools
        .terminal(
            1,
            1,
            "test -t 0 && echo tty; read -p 'name? ' name; echo \"hi $name\"; exit 3".into(),
            cwd.clone(),
            Some(2000),
            Vec::new(),
            None,
            None,
            done,
        )
        .await
        .unwrap();
    let started: Value = serde_json::from_str(&started.output).unwrap();
    assert_eq!(started["handle"], "proc:1");
    assert_eq!(started["running"], true);
    assert_eq!(started["output"], "tty\nname? ");
    // Only its own bot types into it.
    let error = tools
        .write_stdin(2, 1, "x\n", None, false, None)
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, "terminal_not_running");
    let typed = tools
        .write_stdin(1, 1, "bob\n", Some(5000), false, None)
        .await
        .unwrap();
    assert!(typed.failed);
    let typed: Value = serde_json::from_str(&typed.output).unwrap();
    assert_eq!(typed["output"], "bob\nhi bob\n");
    assert_eq!(typed["exit_code"], 3);
    assert!(typed.get("running").is_none());
    // Its handle reports the end too.
    let end: Value = serde_json::from_str(&end.await.unwrap().unwrap().output).unwrap();
    assert_eq!(end["exit_code"], 3);
    assert!(end.get("handle").is_none());
    // Until its handle's result is recorded, a read still finds its end;
    // then the terminal goes.
    let read: Value = serde_json::from_str(
        &tools
            .write_stdin(1, 1, "", None, false, None)
            .await
            .unwrap()
            .output,
    )
    .unwrap();
    assert_eq!(read["exit_code"], 3);
    tools.forget_terminal(1);
    let error = tools
        .write_stdin(1, 1, "", None, false, None)
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, "terminal_not_running");

    // Ctrl-C reaches the program, as at a terminal; kill ends what ignores it.
    let (done, _end) = tokio::sync::oneshot::channel();
    tools
        .terminal(
            1,
            2,
            "cat".into(),
            cwd.clone(),
            Some(0),
            Vec::new(),
            None,
            None,
            done,
        )
        .await
        .unwrap();
    let interrupted = tools
        .write_stdin(1, 2, "\u{3}", Some(5000), false, None)
        .await
        .unwrap();
    let interrupted: Value = serde_json::from_str(&interrupted.output).unwrap();
    assert_eq!(interrupted["signal"], libc::SIGINT);
    // Started with no wait, as a lifted call's is, it reads nothing yet
    // and leaves what it writes for the next read.
    let (done, _end) = tokio::sync::oneshot::channel();
    let started = tools
        .terminal(
            1,
            4,
            "printf 'kept\\n'; sleep 60".into(),
            cwd.clone(),
            None,
            Vec::new(),
            None,
            None,
            done,
        )
        .await
        .unwrap();
    let started: Value = serde_json::from_str(&started.output).unwrap();
    assert_eq!(
        (&started["handle"], &started["output"]),
        (&json!("proc:4"), &json!(""))
    );
    let mut read = String::new();
    for _ in 0..50 {
        let polled = tools
            .write_stdin(1, 4, "", Some(100), false, None)
            .await
            .unwrap();
        let polled: Value = serde_json::from_str(&polled.output).unwrap();
        read.push_str(polled["output"].as_str().unwrap());
        if read.contains("kept") {
            break;
        }
    }
    assert_eq!(read, "kept\n");
    tools.write_stdin(1, 4, "", None, true, None).await.unwrap();
    let (done, _end) = tokio::sync::oneshot::channel();
    tools
        .terminal(
            1,
            3,
            "trap '' INT; sleep 60".into(),
            cwd.clone(),
            Some(0),
            Vec::new(),
            None,
            None,
            done,
        )
        .await
        .unwrap();
    // Input typed after its bot's sandbox changed would run outside the
    // new one: the terminal ends instead.
    let confined = std::sync::Arc::new(agent_runtime::sandbox::Policy {
        roots: Vec::new(),
        network: false,
        socket: None,
        capability: None,
        listening: None,
        launched: None,
        helper: None,
        sockets: Vec::new(),
        walled: Vec::new(),
        owned: Vec::new(),
        daemons: Vec::new(),
        unreadable: Vec::new(),
        readable: Vec::new(),
        domains: Default::default(),
        recorder: None,
        rebuild: None,
    });
    let error = tools
        .write_stdin(1, 3, "x\n", None, false, Some(confined))
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, "terminal_sandbox_changed");
    let (done, _end) = tokio::sync::oneshot::channel();
    tools
        .terminal(
            1,
            4,
            "trap '' INT; sleep 60".into(),
            cwd.clone(),
            Some(0),
            Vec::new(),
            None,
            None,
            done,
        )
        .await
        .unwrap();
    let killed = tools.write_stdin(1, 4, "", None, true, None).await.unwrap();
    let killed: Value = serde_json::from_str(&killed.output).unwrap();
    // Asked to stop first, as Codex stops a cancelled command.
    assert_eq!(killed["signal"], libc::SIGTERM);
}

/// The daemon as the CLI starts it, protecting what its client names.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn protecting() -> agent_runtime::sandbox::Daemon {
    agent_runtime::sandbox::Daemon {
        protected: agent_client::PROTECTED.map(String::from).to_vec(),
        protected_existing: agent_client::PROTECTED_EXISTING.map(String::from).to_vec(),
        ..Default::default()
    }
}

#[cfg(unix)]
#[tokio::test]
async fn terminals_hold_a_lasting_permit_and_end_their_whole_session() {
    let cwd = std::env::temp_dir();
    let tools = Registry::all().unwrap().with_lasting_budget(2);
    let start = |owner: i64, handle: i64, command: &str| {
        let (done, end) = tokio::sync::oneshot::channel();
        let started = tools.terminal(
            owner,
            handle,
            command.into(),
            cwd.clone(),
            Some(1000),
            Vec::new(),
            None,
            None,
            done,
        );
        (started, end)
    };
    // A shell with job control puts its jobs in groups of their own; one
    // ignores SIGHUP. Killing the terminal still ends it.
    let (started, end) = start(
        1,
        1,
        "set -m; (trap '' HUP; exec sleep 300) & echo \"job=$!\"; sleep 300",
    );
    let started: Value = serde_json::from_str(&started.await.unwrap().output).unwrap();
    let job: i32 = started["output"]
        .as_str()
        .unwrap()
        .trim()
        .strip_prefix("job=")
        .unwrap()
        .parse()
        .unwrap();
    assert!(alive(job).unwrap());
    let (started, _second) = start(1, 2, "sleep 300");
    started.await.unwrap();
    // Both permits held: another terminal or a detached command is refused,
    // naming what holds them.
    let (refused, _) = start(2, 3, "sleep 300");
    let error = refused.await.err().unwrap();
    assert_eq!(error.code, "lasting_limit");
    assert!(
        error
            .detail
            .as_deref()
            .unwrap()
            .contains("2 terminals and 0 detached"),
        "{error:?}"
    );
    let detach = tools
        .prepare(
            "shell",
            &json!({"command":"true","detach":true}).to_string(),
        )
        .unwrap();
    let error = tools.execute(detach, &cwd, &[], None).await.unwrap_err();
    assert_eq!(error.code, "lasting_limit");
    tools.write_stdin(1, 1, "", None, true, None).await.unwrap();
    end.await.unwrap().unwrap();
    wait_gone(300, || alive(job))
        .await
        .unwrap_or_else(|why| panic!("job {job} after its terminal: {why}"));
    // Its permit is free again.
    let (started, _third) = start(2, 3, "sleep 300");
    started.await.unwrap();
    tools.end_terminals();

    // A bot at its share of terminals ends its least recently used before
    // the next one starts, so the next one finds that permit free.
    let share = 64;
    let tools = Registry::all().unwrap().with_lasting_budget(share);
    let mut ends = Vec::new();
    for handle in 1..=share as i64 + 1 {
        let (done, end) = tokio::sync::oneshot::channel();
        tools
            .terminal(
                1,
                handle,
                "sleep 300".into(),
                cwd.clone(),
                Some(0),
                Vec::new(),
                None,
                None,
                done,
            )
            .await
            .unwrap();
        ends.push(end);
    }
    let first: Value =
        serde_json::from_str(&ends.remove(0).await.unwrap().unwrap().output).unwrap();
    // Pruned is stopped: SIGTERM first, which sleep does not survive.
    assert_eq!(first["signal"], libc::SIGTERM);
    tools.forget_terminal(1);
    let error = tools
        .write_stdin(1, 1, "", None, false, None)
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, "terminal_not_running");
    tools.end_terminals();
}

/// A detached command started on a handle ends by it, says how it ended
/// when it ends on its own, and a later registry, as a daemon started
/// again is, finds it by its pid and start and stops it too.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn a_tracked_detached_command_stops_on_its_handle_and_is_found_again() {
    use agent_runtime::tools::Detached;
    use std::time::Duration;
    use tokio::sync::oneshot;
    let tools = Registry::new("shell").unwrap().with_lasting_budget(4);
    let dir = std::env::temp_dir().join(format!("agent-detach-tracked-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let gone = async |pid: i32| {
        for _ in 0..500 {
            if unsafe { libc::kill(pid, 0) } != 0 {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    };
    // Its own end: how its leader exited.
    let (done, ended) = oneshot::channel();
    tools
        .detached(
            tools.cord(),
            tools.stopper(1),
            "exit 3",
            &dir,
            &[],
            None,
            done,
        )
        .await
        .unwrap();
    let outcome = ended.await.unwrap().unwrap();
    let output: Value = serde_json::from_str(&outcome.output).unwrap();
    assert_eq!(
        (output["exit_code"].as_i64(), outcome.failed),
        (Some(3), true)
    );
    // Stopped on its handle, with what it started.
    let (done, ended) = oneshot::channel();
    let started = tools
        .detached(
            tools.cord(),
            tools.stopper(2),
            "exec sleep 30",
            &dir,
            &[],
            None,
            done,
        )
        .await
        .unwrap();
    let pid = started.pid as i32;
    assert_eq!(unsafe { libc::getsid(pid) }, pid);
    if cfg!(any(target_os = "linux", target_os = "macos")) {
        assert!(started.since.is_some());
    }
    assert!(tools.stop(2));
    assert_eq!(ended.await.unwrap().unwrap_err().code, "stopped");
    assert!(gone(pid).await, "the stopped command still runs");
    assert!(!tools.stop(2), "a stopped handle stops nothing again");
    // A command that does not start says so on its handle too.
    let (done, ended) = oneshot::channel();
    let missing = dir.join("missing");
    let error = tools
        .detached(
            tools.cord(),
            tools.stopper(3),
            "true",
            &missing,
            &[],
            None,
            done,
        )
        .await
        .unwrap_err();
    assert_eq!(ended.await.unwrap().unwrap_err(), error);
    // A pause after the start was decided, before it ran, refuses it.
    let (done, ended) = oneshot::channel();
    let paused = Registry::new("shell").unwrap();
    let cord_paused = paused.cord();
    paused.end_running();
    let error = paused
        .detached(
            cord_paused,
            paused.stopper(3),
            "true",
            &dir,
            &[],
            None,
            done,
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, "daemon_paused");
    assert_eq!(ended.await.unwrap().unwrap_err(), error);
    // A stop on its handle before it started: it never runs.
    let (done, ended) = oneshot::channel();
    let marker = dir.join("ran");
    let stopper = tools.stopper(10);
    assert!(tools.stop(10));
    let error = tools
        .detached(tools.cord(), stopper, "touch ran", &dir, &[], None, done)
        .await
        .unwrap_err();
    assert_eq!(error.code, "stopped");
    assert_eq!(ended.await.unwrap().unwrap_err(), error);
    assert!(!marker.exists());
    // Found again by a later registry.
    let (done, first_end) = oneshot::channel();
    let first = tools
        .detached(
            tools.cord(),
            tools.stopper(4),
            "exec sleep 30",
            &dir,
            &[],
            None,
            done,
        )
        .await
        .unwrap();
    let later = Registry::new("shell").unwrap();
    // A process given its pid that started at another time is not it.
    // One not found is told ended at once.
    let unwatched =
        async |ended: oneshot::Receiver<agent_runtime::Result<agent_runtime::tools::Outcome>>| {
            let outcome = ended.await.unwrap().unwrap();
            let output: Value = serde_json::from_str(&outcome.output).unwrap();
            output["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("while no daemon watched it"))
        };
    let other = Detached {
        pid: first.pid,
        since: first.since.map(|since| since + 1),
    };
    if first.since.is_some() {
        let (done, ended) = oneshot::channel();
        later
            .adopt(later.stopper(4), other, false, Duration::ZERO, done)
            .await;
        assert!(unwatched(ended).await);
    }
    let (done, ended) = oneshot::channel();
    later
        .adopt(later.stopper(4), first, false, Duration::from_secs(5), done)
        .await;
    assert_eq!(later.lasting_running(), 1);
    assert!(later.stop(4));
    assert_eq!(ended.await.unwrap().unwrap_err().code, "stopped");
    assert!(gone(first.pid as i32).await);
    // The registry that started it sees its end as an end by a signal.
    let output: Value = serde_json::from_str(&first_end.await.unwrap().unwrap().output).unwrap();
    assert_eq!(output["exit_code"], Value::Null);
    // One that has ended is not found again.
    let (done, ended) = oneshot::channel();
    later
        .adopt(later.stopper(5), first, false, Duration::ZERO, done)
        .await;
    assert!(unwatched(ended).await);
    assert_eq!(later.lasting_running(), 0);
    // A group whose leader has gone is not taken for the command: its id
    // may have gone to another group while no daemon watched.
    let (done, _) = oneshot::channel();
    let led = tools
        .detached(
            tools.cord(),
            tools.stopper(6),
            "sleep 30 & exit 0",
            &dir,
            &[],
            None,
            done,
        )
        .await
        .unwrap();
    assert!(gone(led.pid as i32).await, "the leader still runs");
    let (done, ended) = oneshot::channel();
    later
        .adopt(later.stopper(6), led, false, Duration::ZERO, done)
        .await;
    assert!(unwatched(ended).await);
    assert!(tools.stop(6));
    // Commands found again past a bound lowered meanwhile keep their
    // places: no new one starts until enough of them end.
    let lower = Registry::new("shell").unwrap().with_lasting_budget(1);
    let mut found = Vec::new();
    for id in [7, 8] {
        let (done, _) = oneshot::channel();
        let started = tools
            .detached(
                tools.cord(),
                tools.stopper(id),
                "exec sleep 30",
                &dir,
                &[],
                None,
                done,
            )
            .await
            .unwrap();
        let (done, ended) = oneshot::channel();
        lower
            .adopt(lower.stopper(id), started, false, Duration::ZERO, done)
            .await;
        found.push((id, started, ended));
    }
    assert_eq!(lower.lasting_running(), 2);
    let full = async || {
        let (done, _) = oneshot::channel();
        lower
            .detached(
                lower.cord(),
                lower.stopper(9),
                "true",
                &dir,
                &[],
                None,
                done,
            )
            .await
    };
    let settles = async |running: usize| {
        for _ in 0..500 {
            if lower.lasting_running() == running {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    };
    assert_eq!(full().await.unwrap_err().code, "lasting_limit");
    for (id, started, ended) in found {
        assert!(lower.stop(id));
        assert_eq!(ended.await.unwrap().unwrap_err().code, "stopped");
        assert!(gone(started.pid as i32).await);
        tools.stop(id);
        if id == 7 {
            // The other one takes the slot this one freed, not a new one.
            assert!(settles(1).await);
            assert_eq!(full().await.unwrap_err().code, "lasting_limit");
        }
    }
    assert!(settles(0).await);
    assert!(full().await.is_ok());
    std::fs::remove_dir_all(dir).unwrap();
}

/// A detached command's shell records how it exited beside the store, as
/// podman's conmon does, so a later registry, as a daemon started again
/// is, which is not its parent, still reports its exit code: sandboxed or
/// not. With nothing recorded, it says the status was lost.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn a_detached_command_found_again_keeps_its_exit_code() {
    use agent_runtime::sandbox::{Daemon, Mode, Policy};
    let dir = std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR"))
        .unwrap()
        .join(format!("agent-detach-exit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let daemon = Daemon {
        store: Some(dir.join("store")),
        ..protecting()
    };
    detached_exit_codes(&dir, &daemon, None).await;
    if sandboxes() {
        let policy = Policy::new(Some(Mode::WorkspaceWrite), Some(&dir), &[], false, &daemon)
            .unwrap()
            .unwrap();
        detached_exit_codes(&dir, &daemon, Some(std::sync::Arc::new(policy))).await;
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn detached_exit_codes(
    dir: &std::path::Path,
    daemon: &agent_runtime::sandbox::Daemon,
    sandbox: Option<std::sync::Arc<agent_runtime::sandbox::Policy>>,
) {
    use std::time::Duration;
    use tokio::sync::oneshot;
    let registry = || {
        Registry::new("shell")
            .unwrap()
            .with_lasting_budget(8)
            .with_daemon(daemon.clone())
    };
    let (tools, later) = (registry(), registry());
    let start = async |id: i64, command: &str| {
        let (done, ended) = oneshot::channel();
        let started = tools
            .detached(
                tools.cord(),
                tools.stopper(id),
                command,
                dir,
                // An errexit the environment sets ends neither shell
                // before the status is written; the command keeps it.
                &[("SHELLOPTS".to_owned(), "errexit".to_owned())],
                sandbox.clone(),
                done,
            )
            .await
            .unwrap();
        (started, ended)
    };
    let found = async |id: i64, started, done| {
        later
            .adopt(
                later.stopper(id),
                started,
                sandbox.is_some(),
                Duration::ZERO,
                done,
            )
            .await
    };
    let output =
        async |ended: oneshot::Receiver<agent_runtime::Result<agent_runtime::tools::Outcome>>| {
            let outcome = ended.await.unwrap().unwrap();
            let output: Value = serde_json::from_str(&outcome.output).unwrap();
            (output, outcome.failed)
        };
    let code = |output: &Value| (output["exit_code"].as_i64(), output["success"].as_bool());
    let _ = std::fs::remove_file(dir.join("written"));
    let mut runs = Vec::new();
    for (id, command) in [
        (1, "sleep 1; exit 3"),
        (2, "sleep 1; kill -9 $$"),
        (3, "sleep 1"),
        (4, "sleep 1; echo out > written"),
        (5, "sleep 1; exit 3"),
        (7, "sleep 1; false; exit 0"),
        (9, "sleep 1; exit 3"),
    ] {
        runs.push((id, start(id, command).await.0));
    }
    // One an earlier daemon started records nothing.
    std::fs::remove_file(later.exit_file(5).unwrap()).unwrap();
    // One whose record grew past a status is read as none.
    std::fs::write(later.exit_file(9).unwrap(), vec![b' '; 1 << 20]).unwrap();
    // All found again while they run, then each ends.
    let mut found_again = Vec::new();
    for (id, started) in runs {
        let (done, ended) = oneshot::channel();
        found(id, started, done).await;
        found_again.push(ended);
    }
    let mut ended = Vec::new();
    for receiver in found_again {
        ended.push(output(receiver).await);
    }
    assert_eq!(code(&ended[0].0), (Some(3), Some(false)));
    assert!(ended[0].1);
    // Ended by a signal, as its shell reports one.
    assert_eq!(code(&ended[1].0), (Some(128 + 9), Some(false)));
    assert_eq!(code(&ended[2].0), (Some(0), Some(true)));
    assert!(!ended[2].1);
    assert_eq!(code(&ended[3].0), (Some(0), Some(true)));
    assert_eq!(
        std::fs::read_to_string(dir.join("written")).unwrap(),
        "out\n"
    );
    assert_eq!(code(&ended[4].0), (None, None));
    assert_eq!(ended[4].0["detail"], "its exit status was not recorded");
    assert_eq!(code(&ended[5].0), (Some(1), Some(false)));
    assert_eq!(code(&ended[6].0), (None, None));
    // One that ended before a later registry looked is told so, with its
    // exit code; the registry that started it reports the same.
    let (started, parent) = start(6, "exit 6").await;
    assert_eq!(code(&output(parent).await.0), (Some(6), Some(false)));
    let (done, ended) = oneshot::channel();
    found(6, started, done).await;
    let (unwatched, failed) = output(ended).await;
    assert_eq!((code(&unwatched), failed), ((Some(6), Some(false)), true));
    assert!(
        unwatched["detail"]
            .as_str()
            .unwrap()
            .contains("while no daemon watched it")
    );
    // A link planted in a record's place is never followed.
    let target = dir.join("target");
    std::fs::write(&target, "kept").unwrap();
    let planted = later.exit_file(8).unwrap();
    let _ = std::fs::remove_file(&planted);
    std::os::unix::fs::symlink(&target, &planted).unwrap();
    let (_, parent) = start(8, "exit 2").await;
    assert_eq!(code(&output(parent).await.0), (Some(2), Some(false)));
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "kept");
    std::fs::remove_file(planted).unwrap();
}

/// A command stopped, in the foreground, the background, a terminal or
/// detached, is sent SIGTERM and given its grace before SIGKILL, as Codex
/// stops a cancelled command: one that cleans up on SIGTERM gets to. One
/// that reaches its timeout is killed at once, as Codex and Pi kill one,
/// and cleans up nothing; one that ignores SIGTERM still ends.
async fn stopped_commands_get_sigterm_first(
    dir: &std::path::Path,
    sandbox: Option<std::sync::Arc<agent_runtime::sandbox::Policy>>,
) {
    use std::time::Duration;
    use tokio::sync::oneshot;
    let tools = Registry::new("shell").unwrap().with_lasting_budget(4);
    // Writes NAME once SIGTERM comes, after NAME.ready says it waits. It
    // waits in `wait`, which a trapped signal ends at once: a shell runs a
    // trap only once its foreground command ends, and a `sleep` it starts
    // just after the signal holds the trap off until it is done, eating
    // into the grace.
    let trapping = |name: &str| {
        format!(
            "trap 'echo cleaned > {name}; exit 0' TERM; touch {name}.ready; \
             sleep 300 & wait"
        )
    };
    let until = async |path: std::path::PathBuf| {
        for _ in 0..500 {
            if path.exists() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    };
    let ready = |name: &str| until(dir.join(format!("{name}.ready")));
    let cleaned = |name: &str| until(dir.join(name));
    // Each way of stopping is tried on up to three fresh commands, and
    // passes once one's handler runs: a busy machine can leave a command no
    // time to run in the grace, but one never sent SIGTERM fails all three.
    let tries = |way: &'static str| (1..=3).map(move |n| format!("{way}{n}"));
    // In the foreground, stopped by its future's drop: an interrupt.
    let mut handled = false;
    for name in tries("foreground") {
        let prepared = tools
            .prepare(
                "shell",
                &json!({"command":trapping(&name),"timeout_ms":60000}).to_string(),
            )
            .unwrap();
        let running = tokio::spawn({
            let (tools, dir, sandbox) = (tools.clone(), dir.to_owned(), sandbox.clone());
            async move { tools.execute(prepared, &dir, &[], sandbox).await }
        });
        assert!(ready(&name).await);
        running.abort();
        let _ = running.await;
        if cleaned(&name).await {
            handled = true;
            break;
        }
    }
    assert!(handled, "no SIGTERM in the foreground");
    // In the background, stopped by kill=true on its handle.
    let mut handled = false;
    for name in tries("background") {
        let (done, ended) = oneshot::channel();
        tools.background(
            tools.cord(),
            tools.stopper(1),
            7,
            trapping(&name),
            dir.to_owned(),
            None,
            Vec::new(),
            sandbox.clone(),
            tools.queue().unwrap(),
            done,
            None,
        );
        assert!(ready(&name).await);
        assert!(tools.stop(1));
        assert_eq!(ended.await.unwrap().unwrap_err().code, "stopped");
        if cleaned(&name).await {
            handled = true;
            break;
        }
    }
    assert!(handled, "no SIGTERM in the background");
    // In a terminal, stopped by kill=true.
    let mut ends = Vec::new();
    for name in tries("terminal") {
        let (done, ended) = oneshot::channel();
        tools
            .terminal(
                7,
                2,
                trapping(&name),
                dir.to_owned(),
                Some(0),
                Vec::new(),
                sandbox.clone(),
                None,
                done,
            )
            .await
            .unwrap();
        assert!(ready(&name).await);
        tools
            .write_stdin(7, 2, "", Some(0), true, sandbox.clone())
            .await
            .unwrap();
        ends.push(ended.await.unwrap().unwrap().output);
        if cleaned(&name).await {
            ends.clear();
            break;
        }
    }
    assert!(ends.is_empty(), "no SIGTERM in a terminal: {ends:?}");
    // Detached, stopped on its handle, under the shell that records its
    // exit status: that shell outlasts the handler and records its end.
    let tools = tools.with_daemon(agent_runtime::sandbox::Daemon {
        store: Some(dir.join("store")),
        ..protecting()
    });
    let mut handled = false;
    for name in tries("detached") {
        let (done, ended) = oneshot::channel();
        tools
            .detached(
                tools.cord(),
                tools.stopper(3),
                &trapping(&name),
                dir,
                &[],
                sandbox.clone(),
                done,
            )
            .await
            .unwrap();
        assert!(ready(&name).await);
        assert!(tools.stop(3));
        assert_eq!(ended.await.unwrap().unwrap_err().code, "stopped");
        if cleaned(&name).await {
            let record = std::fs::read_to_string(tools.exit_file(3).unwrap()).unwrap();
            assert_eq!(
                record, "0\n",
                "the stop's SIGTERM ended the recording shell"
            );
            handled = true;
            break;
        }
    }
    assert!(handled, "no SIGTERM when detached");
    // At its timeout: killed at once, its handler never run.
    let prepared = tools
        .prepare(
            "shell",
            &json!({"command":trapping("timeout"),"timeout_ms":500}).to_string(),
        )
        .unwrap();
    let output: Value = serde_json::from_str(
        &tools
            .execute(prepared, dir, &[], sandbox.clone())
            .await
            .unwrap()
            .output,
    )
    .unwrap();
    assert_eq!(output["timed_out"], true, "{output}");
    assert!(dir.join("timeout.ready").exists());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!dir.join("timeout").exists(), "a timeout sent SIGTERM");
    // One that ignores SIGTERM ends at the grace's end all the same.
    let (done, ended) = oneshot::channel();
    tools.background(
        tools.cord(),
        tools.stopper(4),
        7,
        "trap '' TERM; touch deaf.ready; exec sleep 300".into(),
        dir.to_owned(),
        None,
        Vec::new(),
        sandbox.clone(),
        tools.queue().unwrap(),
        done,
        None,
    );
    assert!(ready("deaf").await);
    // Its slot of the process budget is held until it ends.
    let started = std::time::Instant::now();
    assert!(tools.stop(4));
    assert_eq!(ended.await.unwrap().unwrap_err().code, "stopped");
    let ran = tools
        .prepare("shell", &json!({"command":"echo deaf-gone"}).to_string())
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        tools.execute(ran, dir, &[], sandbox.clone()),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(started.elapsed() < Duration::from_secs(10));
    tools.end_terminals();
}

#[tokio::test]
async fn a_stopped_command_gets_sigterm_before_sigkill() {
    use std::time::Duration;
    let dir = std::env::temp_dir().join(format!("agent-stop-term-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    stopped_commands_get_sigterm_first(&dir, None).await;
    // Outside a sandbox the one that ignores SIGTERM can be seen to go,
    // holding its process slot until it has.
    let tools = Registry::new("shell").unwrap().with_process_budget(1);
    let (done, ended) = tokio::sync::oneshot::channel();
    tools.background(
        tools.cord(),
        tools.stopper(1),
        7,
        "trap '' TERM; echo $$ > deaf.pid; exec sleep 300".into(),
        dir.clone(),
        None,
        Vec::new(),
        None,
        tools.queue().unwrap(),
        done,
        None,
    );
    let pid_file = dir.join("deaf.pid");
    let mut pid = None;
    for _ in 0..500 {
        if let Some(read) = std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|pid| pid.trim().parse::<i32>().ok())
        {
            pid = Some(read);
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let pid = pid.expect("it never started");
    assert!(tools.stop(1));
    ended.await.unwrap().unwrap_err();
    assert!(tools.try_slot().is_none(), "its slot went before it did");
    let mut gone = false;
    for _ in 0..500 {
        let zombie = std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            stat.rsplit_once(')')
                .is_some_and(|(_, r)| r.trim_start().starts_with('Z'))
        });
        if unsafe { libc::kill(pid, 0) } != 0 || zombie {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(gone, "a command that ignores SIGTERM outlived its stop");
    let mut freed = false;
    for _ in 0..500 {
        if tools.try_slot().is_some() {
            freed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(freed, "its slot was not given back once it ended");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_stopped_sandboxed_command_gets_sigterm_before_sigkill() {
    use agent_runtime::sandbox::{Mode, Policy};
    if !sandboxes() {
        return;
    }
    let dir = std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR"))
        .unwrap()
        .join(format!("agent-stop-term-sandboxed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let policy = Policy::new(
        Some(Mode::WorkspaceWrite),
        Some(&dir),
        &[],
        false,
        &protecting(),
    )
    .unwrap()
    .unwrap();
    stopped_commands_get_sigterm_first(&dir, Some(std::sync::Arc::new(policy))).await;
    let _ = std::fs::remove_dir_all(&dir);
}
