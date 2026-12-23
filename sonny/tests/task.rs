//! The `start_task` and `remove_task` tools end to end, as the lookout
//! runs them (`sonny tool NAME`), with a stand-in for the daemon's
//! `agent`: a task gets a worktree, is started there with what the lead
//! asked for, and a start that fails leaves no folder behind.
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Lab {
    scratch: PathBuf,
    home: PathBuf,
    repo: PathBuf,
    agent: PathBuf,
    /// The stand-in daemon's socket the calls ask.
    socket: PathBuf,
    /// The agent whose call the lookout runs: the lead, unless a test
    /// says another.
    bot: std::cell::RefCell<String>,
    /// The model the calling agent runs, AGENT_MODEL, when a test sets it.
    model: std::cell::RefCell<Option<String>>,
    /// The speed its turn runs at, when faster than standard.
    speed: std::cell::RefCell<Option<String>>,
    /// The agent's home, AGENT_HOME, when a test names one.
    own: std::cell::RefCell<Option<PathBuf>>,
}

/// A stand-in for the daemon at a socket of its own: it lists the agents
/// `run.log.ls` holds as its `bots` answers, with the calling agent
/// (`run.log.bot`) when that names none, as the stand-in `agent ls` lists
/// them, those whose metadata holds the key and value asked for when a
/// listing asks, and refuses whatever else it is asked.
fn daemon(scratch: &Path) -> PathBuf {
    use std::io::{BufRead, Write};
    static STARTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    // Short, as a socket's path must be.
    let socket = std::env::temp_dir().join(format!(
        "sonny-lab-{}-{}.sock",
        std::process::id(),
        STARTED.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    ));
    let _ = std::fs::remove_file(&socket);
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let log = scratch.join("run.log");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let log = log.clone();
            std::thread::spawn(move || {
                let mut write = stream.try_clone().unwrap();
                let ready = serde_json::json!({"event": "ready",
                    "protocol": agent_client::PROTOCOL, "providers": {}});
                let _ = writeln!(write, "{ready}");
                for line in std::io::BufReader::new(stream).lines() {
                    let Ok(line) = line else { return };
                    let asked: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let mut answer = match asked["op"].as_str() {
                        Some("bots") => {
                            let read = |end: &str| std::fs::read_to_string(log.with_extension(end));
                            let listed = read("log.ls").unwrap_or_default();
                            let mut bots: Vec<serde_json::Value> =
                                serde_json::from_str(&listed).unwrap_or_default();
                            let name = asked["name"].as_str().unwrap_or_default();
                            if read("log.bot").is_ok_and(|bot| bot == name)
                                && !bots.iter().any(|bot| bot["name"] == name)
                            {
                                bots = vec![serde_json::json!({"name": name, "bot_id": 1})];
                            }
                            // Those holding the one key and value asked for.
                            if let Some((key, value)) = (asked["metadata"].as_object())
                                .and_then(|wanted| wanted.iter().next())
                            {
                                bots.retain(|bot| &bot["metadata"][key] == value);
                            }
                            serde_json::json!({"result": {"bots": bots, "next_after": null}})
                        }
                        // Nothing waits on a verdict or the person, and
                        // no command runs.
                        Some("approvals") => serde_json::json!({"result": {"approvals": []}}),
                        Some("flagged") => {
                            serde_json::json!({"result": {"flagged": [], "next_after": null}})
                        }
                        Some("processes") => {
                            serde_json::json!({"result": {"processes": [], "next_after": null}})
                        }
                        _ => serde_json::json!({"error": "unknown_op", "message": "lab"}),
                    };
                    answer["id"] = asked["id"].clone();
                    if writeln!(write, "{answer}").is_err() {
                        return;
                    }
                }
            });
        }
    });
    socket
}

impl Lab {
    /// A repository with a commit and an uncommitted edit under `src`,
    /// and an `agent` that logs what `run` was given.
    fn new(test: &str) -> Lab {
        // Outside the temporary folders, which every sandbox writes.
        let scratch = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("sonny-task-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        for dir in ["home", "repo/src"] {
            std::fs::create_dir_all(scratch.join(dir)).unwrap();
        }
        let scratch = std::fs::canonicalize(scratch).unwrap();
        let agent = scratch.join("agent");
        std::fs::write(
            &agent,
            "#!/bin/sh\ncase \"$1\" in\n\
             run) [ ! -e \"$AGENT_LOG.refuse\" ] || { cat \"$AGENT_LOG.refuse\" >&2; exit 1; }; \
             for a in \"$@\"; do if [ \"$a\" = - ]; then cat; echo; else printf '%s\\n' \"$a\"; fi; done > \"$AGENT_LOG\"; printf %s \"$AGENT_CLIENT_TABLE\" > \"$AGENT_LOG.client\"; [ -z \"$AGENT_FAIL\" ] || exit 1; echo '{\"handle\":\"h\"}';;\n\
             ls) if [ \"$3\" = \"$AGENT_BOT\" ] && ! grep -qs \"\\\"name\\\":\\\"$3\\\"\" \"$AGENT_LOG.ls\"; then printf '[{\"name\":\"%s\",\"bot_id\":1}]' \"$3\"; else cat \"$AGENT_LOG.ls\" 2>/dev/null || echo '[]'; fi;;\n\
             inspect) cat \"$AGENT_LOG.inspect\" 2>/dev/null || exit 1;;\n\
             turns) cat \"$AGENT_LOG.turns\" 2>/dev/null || echo '[]';;\n\
             messages) cat \"$AGENT_LOG.messages\" 2>/dev/null || echo '[]';;\n\
             close) printf '%s\\n' \"$@\" > \"$AGENT_LOG.close\";;\n\
             rm) printf '%s\\n' \"$@\" > \"$AGENT_LOG.rm\";;\nesac\n",
        )
        .unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let socket = daemon(&scratch);
        let lab = Lab {
            home: scratch.join("home"),
            repo: scratch.join("repo"),
            scratch,
            agent,
            socket,
            bot: std::cell::RefCell::new("demo.lead".into()),
            model: std::cell::RefCell::new(None),
            speed: std::cell::RefCell::new(None),
            own: std::cell::RefCell::new(None),
        };
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.name", "t"],
            &["config", "user.email", "t@example.com"],
        ] {
            lab.git(&lab.repo, args);
        }
        std::fs::write(lab.repo.join("src/lib.rs"), "one\n").unwrap();
        lab.git(&lab.repo, &["add", "."]);
        lab.git(&lab.repo, &["commit", "-qm", "one"]);
        std::fs::write(lab.repo.join("src/lib.rs"), "two\n").unwrap();
        lab
    }

    fn run(&self, dir: &Path, program: &str, args: &[&str], fail: bool) -> (bool, String, String) {
        self.run_with(dir, program, args, fail, None)
    }

    fn run_with(
        &self,
        dir: &Path,
        program: &str,
        args: &[&str],
        fail: bool,
        stdin: Option<&str>,
    ) -> (bool, String, String) {
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(dir)
            .env("PWD", dir)
            // The lab's folders are in this repository's build folder:
            // git finds no repository above them.
            .env("GIT_CEILING_DIRECTORIES", env!("CARGO_TARGET_TMPDIR"))
            .env("AGENT_BOT", self.bot.borrow().as_str())
            .env("AGENT_BOT_ID", "1")
            .env("HOME", &self.home)
            .env_remove("XDG_STATE_HOME")
            // What an agent's shell would add of its own daemon and turn.
            .env_remove("AGENT_SOCKET")
            .env_remove("AGENT_TURN")
            .env_remove("AGENT_CLIENT_TABLE")
            .env("AGENT_BIN", &self.agent)
            .env("AGENT_LOG", self.scratch.join("run.log"))
            .env("AGENT_STORE", self.store())
            .env("AGENT_CALL", "call-1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            // Keys the lookout that runs these calls may hold.
            .env("OPENAI_API_KEY", "sk-lab")
            .env("LAB_TOKEN", "t-lab")
            .env("AWS_SECRET_ACCESS_KEY", "aws-lab");
        if fail {
            command.env("AGENT_FAIL", "1");
        }
        match self.own.borrow().as_deref() {
            Some(own) => command.env("AGENT_HOME", own),
            None => command.env_remove("AGENT_HOME"),
        };
        match self.model.borrow().as_deref() {
            Some(model) => command.env("AGENT_MODEL", model),
            None => command.env_remove("AGENT_MODEL"),
        };
        if stdin.is_some() {
            command.stdin(std::process::Stdio::piped());
        }
        let mut child = agent_client::process::spawn(
            command
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped()),
        )
        .unwrap();
        if let Some(stdin) = stdin {
            use std::io::Write;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(stdin.as_bytes())
                .unwrap();
        }
        let output = child.wait_with_output().unwrap();
        let text = |bytes: Vec<u8>| String::from_utf8_lossy(&bytes).trim().to_owned();
        (
            output.status.success(),
            text(output.stdout),
            text(output.stderr),
        )
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let (ok, out, err) = self.run(dir, "git", args, false);
        assert!(ok, "git {args:?}: {err}");
        out
    }

    /// A call of one of Sonny's tools, run in `dir` as the lookout runs it
    /// for the lead `demo.lead`: whether it was answered with a result, and
    /// the result, or the error's detail.
    fn tool(
        &self,
        dir: &Path,
        name: &str,
        arguments: serde_json::Value,
        fail: bool,
    ) -> (bool, String) {
        // Who calls, as the tool host gives it with the call, beside the
        // shell's variables the process runs with.
        let invocation = serde_json::json!({
            "bot": self.bot.borrow().as_str(),
            "bot_id": 1,
            "call": "call-1",
            "model": self.model.borrow().clone().unwrap_or_default(),
            "speed": self.speed.borrow().clone(),
            "pwd": dir,
            "folder": std::fs::canonicalize(dir).unwrap(),
            "store": self.store(),
            "socket": self.socket,
        });
        // The stand-in daemon lists the caller as `agent ls` did.
        std::fs::write(self.scratch.join("run.log.bot"), self.bot.borrow().as_str()).unwrap();
        let given = serde_json::json!({"invocation": invocation, "arguments": arguments});
        let (ok, out, err) = self.run_with(
            dir,
            env!("CARGO_BIN_EXE_sonny"),
            &["tool", name],
            fail,
            Some(&given.to_string()),
        );
        assert!(ok, "{err}");
        let answer: serde_json::Value =
            serde_json::from_str(&out).unwrap_or_else(|_| panic!("{out}\n{err}"));
        match answer["output"].as_str() {
            Some(output) => (true, output.to_owned()),
            None => {
                assert!(answer["error"]["code"].is_string(), "{answer}");
                (
                    false,
                    answer["error"]["detail"].as_str().unwrap().to_owned(),
                )
            }
        }
    }

    /// The lead starts demo.fix from its folder's `src`.
    fn task(&self, fail: bool, setup: bool) -> (bool, String) {
        let start = serde_json::json!({"title": "Synthetic work", "name": "demo.fix", "brief": "fix it", "setup": setup});
        self.tool(&self.repo.join("src"), "start_task", start, fail)
    }

    fn remove(&self, dir: &Path, discard: bool) -> (bool, String) {
        let call = serde_json::json!({"task": "demo.fix", "discard": discard});
        self.tool(dir, "remove_task", call, false)
    }

    /// How the agent was last closed, as `agent close` was run: its
    /// arguments, one a line; none when it was not.
    fn done(&self, _task: &str) -> Option<String> {
        std::fs::read_to_string(self.scratch.join("run.log.close")).ok()
    }

    /// The daemon's store the lookout and these calls name.
    fn store(&self) -> PathBuf {
        self.scratch.join("state.sqlite")
    }

    /// The profile the last task `agent run` started was given to keep
    /// (`--profile-name`), which the daemon keeps on it, when `run` started
    /// `task`.
    fn profile(&self, task: &str) -> Option<String> {
        let ran = self.ran();
        let at = ran.iter().position(|arg| arg == "--bot")?;
        if ran.get(at + 1).map(String::as_str) != Some(task) {
            return None;
        }
        let at = ran.iter().position(|arg| arg == "--profile-name")?;
        ran.get(at + 1).cloned()
    }

    /// What `agent run` was given, one argument a line.
    fn ran(&self) -> Vec<String> {
        let log = std::fs::read_to_string(self.scratch.join("run.log")).unwrap();
        log.lines().map(str::to_owned).collect()
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.scratch);
    }
}

#[test]
fn a_task_starts_in_a_worktree_of_its_own_by_default() {
    let lab = Lab::new("worktree");
    let (ok, said) = lab.task(false, false);
    assert!(ok, "{said}");
    let worktree = lab.home.join(".agent/worktrees/demo.fix");
    let workspace = worktree.join("src").to_string_lossy().into_owned();
    let expected = [
        "run",
        "--detach",
        "--new",
        "--bot",
        "demo.fix",
        "--workspace",
        &workspace,
        "--instructions",
    ];
    // What --agents composes, given as the task's instructions, with who
    // it works for after it.
    let ran = lab.ran();
    assert_eq!(ran[..expected.len()], expected);
    assert_eq!(ran[ran.len() - 2..], ["--", "fix it"]);
    let told = ran[expected.len()..ran.len() - 2].join("\n");
    assert!(told.contains("The person you work for"), "{told}");
    assert!(said.contains("\"handle\""), "{said}");
    // From the last commit, on its own branch.
    assert_eq!(
        std::fs::read_to_string(worktree.join("src/lib.rs")).unwrap(),
        "one\n"
    );
    assert_eq!(
        lab.git(&worktree, &["branch", "--show-current"]),
        "agent/demo.fix"
    );
    // Kept on it as running what the project tells every task, for
    // /status, /usage and the footer.
    assert_eq!(lab.profile("demo.fix").as_deref(), Some("task"));
}

#[test]
fn a_task_s_agent_leaves_sonny_s_settings_to_sonny() {
    let lab = Lab::new("client-table");
    let config = lab.home.join(".agent/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, "[sonny]\ntask_effort = \"high\"\n").unwrap();
    let (ok, said) = lab.task(false, false);
    assert!(ok, "{said}");
    assert!(lab.ran().contains(&"high".to_owned()), "{:?}", lab.ran());
    let client = std::fs::read_to_string(lab.scratch.join("run.log.client")).unwrap();
    assert_eq!(client, "sonny");
}

#[test]
fn a_task_s_worktree_and_records_are_in_the_home_agent_home_names() {
    let lab = Lab::new("own-home");
    let own = lab.scratch.join("apps/.sonny");
    *lab.own.borrow_mut() = Some(own.clone());
    let (ok, said) = lab.task(false, false);
    assert!(ok, "{said}");
    let worktree = own.join("worktrees/demo.fix");
    assert_eq!(
        std::fs::read_to_string(worktree.join("src/lib.rs")).unwrap(),
        "one\n"
    );
    assert!(own.join("worktrees/.stores/demo.fix").exists());
    assert!(!lab.home.join(".agent").exists());
    let (ok, said) = lab.remove(&lab.repo, true);
    assert!(ok, "{said}");
    assert!(!worktree.exists());
}

#[test]
fn a_start_lists_the_folders_the_lead_s_gone_tasks_left() {
    let lab = Lab::new("left");
    let src = lab.repo.join("src");
    let listed = |names: &[&str]| {
        let bots: Vec<_> = names
            .iter()
            .map(|name| serde_json::json!({"name": name}))
            .collect();
        std::fs::write(
            lab.scratch.join("run.log.ls"),
            serde_json::to_string(&bots).unwrap(),
        )
        .unwrap();
    };
    let start = |name: &str, own: bool| {
        let call = serde_json::json!({"title": "Synthetic work", "name": name, "brief": "b", "own_folder": own});
        let (ok, said) = lab.tool(&src, "start_task", call, false);
        assert!(ok, "{said}");
        said
    };
    listed(&["demo.old"]);
    start("old", false);
    std::fs::write(
        lab.home.join(".agent/worktrees/demo.old/big"),
        vec![0; 2_000_000],
    )
    .unwrap();
    listed(&["demo.old", "demo.mine"]);
    let said = start("mine", true);
    assert!(!said.contains("no longer there"), "{said}");
    // Pruned, its agents leave their folders, which the next start lists,
    // the one started now not among them.
    listed(&["demo.new"]);
    let said = start("new", false);
    assert!(
        said.contains(
            "Folders left by your tasks no longer there: demo.mine (0 KB), demo.old (2 MB)"
        ),
        "{said}"
    );
    // Another repository's tasks are its lead's to list.
    let other = lab.scratch.join("other");
    std::fs::create_dir_all(&other).unwrap();
    lab.git(&other, &["init", "-q"]);
    lab.git(&other, &["commit", "-q", "--allow-empty", "-m", "one"]);
    listed(&["demo.new", "demo.else"]);
    let call = serde_json::json!({"title": "Synthetic work", "name": "else", "brief": "b"});
    let (ok, said) = lab.tool(&other, "start_task", call, false);
    assert!(ok && !said.contains("no longer there"), "{said}");
    // remove_task clears them, with its checks.
    let (ok, said) = lab.tool(
        &src,
        "remove_task",
        serde_json::json!({"task": "old"}),
        false,
    );
    assert!(!ok && said.contains("uncommitted changes"), "{said}");
    for (task, discard) in [("old", true), ("mine", true)] {
        let call = serde_json::json!({"task": task, "discard": discard});
        let (ok, said) = lab.tool(&src, "remove_task", call, false);
        assert!(ok, "{said}");
    }
    listed(&["demo.new", "demo.last"]);
    let said = start("last", false);
    assert!(!said.contains("no longer there"), "{said}");
}

#[test]
fn a_brief_that_names_the_lead_s_folder_names_the_task_s_copy() {
    let lab = Lab::new("brief");
    // A link in the home to the repository, as `~/projects` is to
    // `/Volumes/projects`.
    std::os::unix::fs::symlink(&lab.repo, lab.home.join("link")).unwrap();
    let repo = lab.repo.to_string_lossy();
    let brief = format!("edit {repo}/src/lib.rs and ~/link/src, keep {repo}2/x");
    let start = serde_json::json!({"title": "Synthetic work", "name": "fix", "brief": brief});
    let (ok, said) = lab.tool(&lab.repo.join("src"), "start_task", start, false);
    assert!(ok, "{said}");
    let copy = lab.home.join(".agent/worktrees/demo.fix");
    let copy = copy.to_string_lossy();
    assert_eq!(
        lab.ran().last().unwrap(),
        &format!("edit {copy}/src/lib.rs and {copy}/src, keep {repo}2/x")
    );
    assert!(said.contains("2 times"), "{said}");
}

#[test]
fn a_task_runs_at_the_speed_of_the_lead_s_turn() {
    let lab = Lab::new("speed");
    *lab.model.borrow_mut() = Some("a/lead".into());
    // A fast lead whose turn runs at standard starts a standard task.
    let log = lab.scratch.join("run.log");
    let at = |suffix: &str| PathBuf::from(format!("{}.{suffix}", log.display()));
    std::fs::write(
        at("inspect"),
        r#"{"name":"demo.lead","settings":{"speed":"fast"}}"#,
    )
    .unwrap();
    let (ok, said) = lab.task(false, false);
    assert!(ok, "{said}");
    assert!(!lab.ran().iter().any(|a| a == "--speed"), "{:?}", lab.ran());
    let (ok, said) = lab.remove(&lab.repo, true);
    assert!(ok, "{said}");
    // A turn at fast starts a fast one.
    *lab.speed.borrow_mut() = Some("fast".into());
    let (ok, said) = lab.task(false, false);
    assert!(ok, "{said}");
    let ran = lab.ran();
    let speed = ran.iter().position(|a| a == "--speed").expect("a speed");
    assert_eq!(ran[speed + 1], "fast");
    assert!(!said.contains("standard speed"), "{said}");
}

#[test]
fn a_task_runs_at_the_speed_its_start_names() {
    let lab = Lab::new("named-speed");
    *lab.model.borrow_mut() = Some("a/lead".into());
    *lab.speed.borrow_mut() = Some("fast".into());
    let start = serde_json::json!({"title": "Synthetic work", "name": "demo.fix", "brief": "fix it",
        "speed": "ultrafast"});
    let (ok, said) = lab.tool(&lab.repo.join("src"), "start_task", start, false);
    assert!(ok, "{said}");
    let ran = lab.ran();
    let at: Vec<usize> = (ran.iter().enumerate())
        .filter(|(_, a)| *a == "--speed")
        .map(|(i, _)| i)
        .collect();
    assert_eq!(at.len(), 1, "{ran:?}");
    assert_eq!(ran[at[0] + 1], "ultrafast");
}

#[test]
fn a_task_that_does_not_start_leaves_no_worktree_or_branch() {
    let lab = Lab::new("worktree-fails");
    let (ok, said) = lab.task(true, false);
    assert!(!ok, "{said}");
    assert!(!lab.home.join(".agent/worktrees/demo.fix").exists());
    assert_eq!(
        lab.git(&lab.repo, &["branch", "--list", "agent/demo.fix"]),
        ""
    );
}

#[test]
fn a_task_whose_agent_cannot_run_leaves_no_worktree() {
    let mut lab = Lab::new("no-agent");
    lab.agent = lab.scratch.join("missing");
    let (ok, said) = lab.task(false, false);
    assert!(!ok, "{said}");
    assert!(!lab.home.join(".agent/worktrees/demo.fix").exists());
}

#[test]
fn a_worktree_left_by_another_repository_is_not_taken_over() {
    let lab = Lab::new("other-repo");
    let other = lab.scratch.join("other");
    std::fs::create_dir_all(&other).unwrap();
    lab.git(&other, &["init", "-q", "-b", "main"]);
    lab.git(&other, &["commit", "-q", "--allow-empty", "-m", "other"]);
    let worktree = lab.home.join(".agent/worktrees/demo.fix");
    let target = worktree.to_string_lossy().into_owned();
    lab.git(
        &other,
        &["worktree", "add", "-q", "-b", "agent/demo.fix", &target],
    );
    let (ok, said) = lab.task(false, false);
    assert!(!ok, "{said}");
    assert!(said.contains("pick another name"), "{said}");
    assert!(!lab.scratch.join("run.log").exists());
    // One of this repository's, as a task of this name left it, is reused.
    std::fs::remove_dir_all(&worktree).unwrap();
    lab.git(
        &lab.repo,
        &["worktree", "add", "-q", "-b", "agent/demo.fix", &target],
    );
    let (ok, said) = lab.task(false, false);
    assert!(ok, "{said}");
}

#[test]
fn setup_runs_in_the_tasks_folder_and_a_failing_one_starts_nothing() {
    let lab = Lab::new("setup");
    let setup = lab.repo.join("src/.agents/setup");
    std::fs::create_dir_all(setup.parent().unwrap()).unwrap();
    std::fs::write(
        &setup,
        "#!/bin/sh\necho \"$AGENT_SOURCE\" > from\n\
         echo \"${OPENAI_API_KEY:-none} ${LAB_TOKEN:-none} ${AWS_SECRET_ACCESS_KEY:-none}\" > keys\nexit \"${SETUP_EXIT:-0}\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(lab.home.join(".agent/keys")).unwrap();
    let env = lab.home.join(".agent/keys/env");
    std::fs::write(&env, "LAB_TOKEN=t-lab\n").unwrap();
    std::fs::set_permissions(&env, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::set_permissions(&setup, std::fs::Permissions::from_mode(0o755)).unwrap();
    lab.git(&lab.repo, &["add", "."]);
    lab.git(&lab.repo, &["commit", "-qm", "setup"]);
    let (ok, said) = lab.task(false, true);
    assert!(ok, "{said}");
    let folder = lab.home.join(".agent/worktrees/demo.fix/src");
    let from = std::fs::read_to_string(folder.join("from")).unwrap();
    assert_eq!(from.trim(), lab.repo.join("src").to_string_lossy());
    // The folder's own code sees none of the keys Agent keeps.
    let keys = std::fs::read_to_string(folder.join("keys")).unwrap();
    assert_eq!(keys.trim(), "none none none");
    // Setup is Sonny's, never the run's.
    assert!(!lab.ran().contains(&"--setup".to_owned()));
}

#[test]
fn a_task_starts_with_the_agent_installed_beside_sonny() {
    let lab = Lab::new("terminal");
    // Installed as Homebrew lays it out: bin/sonny, and libexec/agent.
    for dir in ["bin", "libexec"] {
        std::fs::create_dir_all(lab.scratch.join(dir)).unwrap();
    }
    let sonny = lab.scratch.join("bin/sonny");
    if std::fs::hard_link(env!("CARGO_BIN_EXE_sonny"), &sonny).is_err() {
        std::fs::copy(env!("CARGO_BIN_EXE_sonny"), &sonny).unwrap();
    }
    std::fs::rename(&lab.agent, lab.scratch.join("libexec/agent")).unwrap();
    let mut child = agent_client::process::spawn(
        Command::new(&sonny)
            .args(["tool", "start_task"])
            .current_dir(&lab.repo)
            .env("GIT_CEILING_DIRECTORIES", env!("CARGO_TARGET_TMPDIR"))
            .env("HOME", &lab.home)
            .env_remove("AGENT_HOME")
            .env_remove("XDG_STATE_HOME")
            // Run from an agent's shell, the store and socket would be its
            // daemon's: the lab's are found from its home.
            .env_remove("AGENT_STORE")
            .env_remove("AGENT_SOCKET")
            .env("AGENT_BOT", "demo.lead")
            .env_remove("AGENT_BIN")
            .env("AGENT_LOG", lab.scratch.join("run.log"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped()),
    )
    .unwrap();
    use std::io::Write;
    let start = serde_json::json!({"title": "Synthetic work", "name": "fix", "brief": "fix it"});
    let invocation = serde_json::json!({
        "bot": "demo.lead",
        "pwd": &lab.repo,
        "folder": std::fs::canonicalize(&lab.repo).unwrap(),
    });
    let given = serde_json::json!({"invocation": invocation, "arguments": start});
    child
        .stdin
        .take()
        .unwrap()
        .write_all(given.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("\"output\""),
        "{output:?}"
    );
    assert_eq!(lab.ran()[4], "demo.fix");
}

#[test]
fn a_done_worktree_task_is_closed_and_its_worktree_removed_with_its_merged_branch() {
    let lab = Lab::new("rm-worktree");
    let (ok, said) = lab.task(false, false);
    assert!(ok, "{said}");
    let worktree = lab.home.join(".agent/worktrees/demo.fix");
    std::fs::write(lab.scratch.join("run.log.ls"), r#"[{"name":"demo.fix"}]"#).unwrap();
    // Work not committed yet keeps it.
    std::fs::write(worktree.join("new.txt"), "x\n").unwrap();
    let (ok, err) = lab.remove(&lab.repo, false);
    assert!(!ok && err.contains("uncommitted changes"), "{err}");
    assert!(worktree.exists() && lab.done("demo.fix").is_none());
    std::fs::remove_file(worktree.join("new.txt")).unwrap();
    // So does a message waiting in line to run, with no turn going.
    let messages = lab.scratch.join("run.log.messages");
    std::fs::write(
        &messages,
        serde_json::json!([{"message": 9, "status": "queued", "turn": null},
        {"message": 7, "status": "taken", "turn": 7}])
        .to_string(),
    )
    .unwrap();
    let (ok, err) = lab.remove(&lab.repo, false);
    assert!(!ok && err.contains("its message 9 waits in line"), "{err}");
    assert!(
        err.contains("agent interrupt --bot demo.fix --turn 9"),
        "{err}"
    );
    assert!(worktree.exists() && lab.done("demo.fix").is_none());
    std::fs::remove_file(&messages).unwrap();
    let turns = |list: serde_json::Value| {
        std::fs::write(lab.scratch.join("run.log.turns"), list.to_string()).unwrap()
    };
    // The turn the daemon says runs keeps it too, however many messages
    // steered into it since, each a turn already ended.
    let ls = lab.scratch.join("run.log.ls");
    std::fs::write(&ls, r#"[{"name":"demo.fix","running_turn":3}]"#).unwrap();
    let (ok, err) = lab.remove(&lab.repo, false);
    assert!(!ok && err.contains("its turn 3 has not ended"), "{err}");
    assert!(worktree.exists() && lab.done("demo.fix").is_none());
    std::fs::write(
        &ls,
        r#"[{"name":"demo.fix","bot_id":4,"running_turn":null}]"#,
    )
    .unwrap();
    turns(
        serde_json::json!([{"turn": 9, "status": "completed", "finished_ms": 8},
        {"turn": 7, "status": "completed", "finished_ms": 5}]),
    );
    let (ok, said) = lab.remove(&lab.repo, false);
    assert!(ok, "{said}");
    assert_eq!(said, "Closed demo.fix and removed its worktree.");
    assert!(!worktree.exists());
    // Its agent and history stay: nothing deletes them.
    assert!(!lab.scratch.join("run.log.rm").exists());
    // Done: closed, by its identity, as close_agent closes it.
    assert_eq!(
        lab.done("demo.fix").as_deref(),
        Some("close\n--bot\ndemo.fix\n--bot-id\n4\n")
    );
    // Its branch had nothing more than this one, so it went too.
    assert_eq!(
        lab.git(&lab.repo, &["branch", "--list", "agent/demo.fix"]),
        ""
    );
    // Called again, it is done still, with nothing left to tidy.
    let (ok, said) = lab.remove(&lab.repo, false);
    assert_eq!((ok, said.as_str()), (true, "Closed demo.fix."));
    // Its name stays its own: a start of another task of that name is refused.
    std::fs::write(
        lab.scratch.join("run.log.inspect"),
        r#"{"name":"demo.fix"}"#,
    )
    .unwrap();
    let (ok, err) = lab.task(false, false);
    assert!(!ok && err.contains("demo.fix is a task already"), "{err}");
    assert!(!worktree.exists());
}

#[test]
fn past_task_worktrees_a_start_frees_an_idle_task_s_folder_and_leaves_it_open() {
    let lab = Lab::new("make-room");
    std::fs::create_dir_all(lab.home.join(".agent")).unwrap();
    std::fs::write(
        lab.home.join(".agent/config.toml"),
        "[sonny]\ntask_worktrees = 2\n",
    )
    .unwrap();
    let src = lab.repo.join("src");
    let start = |name: &str| {
        let call = serde_json::json!({"title": "Synthetic work", "name": name, "brief": "b"});
        let (ok, said) = lab.tool(&src, "start_task", call, false);
        assert!(ok, "{said}");
        said
    };
    // demo.review is idle, waiting on its pull request's review, with a
    // commit not merged; demo.busy finished later.
    let listed = serde_json::json!([
        {"name": "demo.review", "bot_id": 4, "running_turn": null, "waiting_on": null,
            "last": {"turn": 2, "finished_ms": 10}},
        {"name": "demo.busy", "bot_id": 5, "running_turn": null, "waiting_on": null,
            "last": {"turn": 3, "finished_ms": 20}},
        {"name": "demo.next", "bot_id": 6},
    ]);
    std::fs::write(lab.scratch.join("run.log.ls"), listed.to_string()).unwrap();
    start("review");
    let review = lab.home.join(".agent/worktrees/demo.review");
    std::fs::write(review.join("fix.txt"), "fix\n").unwrap();
    lab.git(&review, &["add", "."]);
    lab.git(&review, &["commit", "-qm", "fix"]);
    let said = start("busy");
    assert!(!said.contains("task_worktrees"), "{said}");
    // A third folder is one past the limit: the least recently active
    // task's folder goes, and the task stays open, so its follows stay.
    let said = start("next");
    assert!(
        said.contains("removed the worktrees of the least recently active tasks, which stay open")
            && said.ends_with(": demo.review."),
        "{said}"
    );
    assert!(!review.exists());
    assert!(lab.home.join(".agent/worktrees/demo.busy").exists());
    assert_eq!(lab.done("demo.review"), None, "closed");
    // Its branch keeps its work, which its folder is made again from.
    assert_eq!(
        lab.git(
            &lab.repo,
            &["log", "-1", "--format=%s", "agent/demo.review"]
        ),
        "fix"
    );
    // remove_task still closes it, with no folder left to remove.
    let call = serde_json::json!({"task": "demo.review"});
    let (ok, said) = lab.tool(&src, "remove_task", call, false);
    assert_eq!((ok, said.as_str()), (true, "Closed demo.review."));
}

#[test]
fn a_task_outside_git_is_removed() {
    let lab = Lab::new("rm-outside");
    let workspace = lab.scratch.join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let start =
        serde_json::json!({"title": "Synthetic work", "name": "demo.fix", "brief": "fix it"});
    let (ok, said) = lab.tool(&workspace, "start_task", start, false);
    assert!(ok, "{said}");
    let listed = serde_json::json!([{"name": "demo.fix", "bot_id": 5, "workspace": workspace}]);
    std::fs::write(lab.scratch.join("run.log.ls"), listed.to_string()).unwrap();
    let (ok, said) = lab.remove(&workspace, false);
    assert_eq!((ok, said.as_str()), (true, "Closed demo.fix."));
    assert!(lab.done("demo.fix").is_some());
    assert!(!lab.scratch.join("run.log.rm").exists());
    // A name that is no task and left no folder is said to be none.
    let call = serde_json::json!({"task": "demo.gone"});
    let (ok, said) = lab.tool(&workspace, "remove_task", call, false);
    assert!(
        !ok && said.contains("no task or folder of a task is named demo.gone"),
        "{said}"
    );
}

#[test]
fn a_task_outside_git_works_in_an_empty_folder_of_its_own() {
    let lab = Lab::new("own-folder");
    // A workspace that is no repository, holding one.
    let ws = lab.scratch.join("ws");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(ws.join("AGENTS.md"), "Build with the workspace tool.\n").unwrap();
    std::fs::rename(&lab.repo, ws.join("src/api")).unwrap();
    // By default, a task shares the folder, and is told so.
    let shared =
        serde_json::json!({"title": "Synthetic work", "name": "edit", "brief": "edit the deck"});
    let (ok, said) = lab.tool(&ws, "start_task", shared, false);
    assert!(ok, "{said}");
    assert!(
        said.contains("works in this folder itself, shared"),
        "{said}"
    );
    assert_eq!(
        lab.ran()[6],
        std::fs::canonicalize(&ws).unwrap().to_string_lossy()
    );
    // It writes its lead's state folder, as a task in a repository does.
    let state = std::fs::canonicalize(lab.home.join(".local/state/sonny/agents/demo.lead"))
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let shared_ran = lab.ran();
    assert!(
        (shared_ran.windows(2)).any(|pair| pair[0] == "--writable" && pair[1] == state),
        "{shared_ran:?}"
    );
    let start = serde_json::json!({"title": "Synthetic work", "name": "fix", "brief": "fix it", "own_folder": true});
    let (ok, said) = lab.tool(&ws, "start_task", start.clone(), false);
    assert!(ok, "{said}");
    assert!(said.contains("an empty folder of its own"), "{said}");
    let folder = lab.home.join(".agent/worktrees/demo.fix");
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
    let ran = lab.ran();
    let after = |flag: &str| {
        let at = ran.iter().position(|arg| arg == flag).unwrap();
        ran[at + 1].clone()
    };
    assert_eq!(after("--workspace"), folder.to_string_lossy());
    // Told the rules of the lead's folder, not of its empty one.
    assert!(ran.join("\n").contains("Build with the workspace tool."));
    // It writes no folder but its own, Sonny's zen folder every sandboxed
    // row writes, and its lead's state folder, made for the lead alone.
    let writable: Vec<&String> = (ran.iter().zip(ran.iter().skip(1)))
        .filter(|(flag, _)| *flag == "--writable")
        .map(|(_, folder)| folder)
        .collect();
    assert!(writable.contains(&&state), "{ran:?}");
    assert!(
        (writable.iter()).all(|folder| folder.ends_with(".agent/sonny/zen") || **folder == state),
        "{ran:?}"
    );
    // The lead's folder is as it was.
    assert!(!ws.join(".git").exists());
    // Another folder's task of this name does not take it over.
    let other = lab.scratch.join("other");
    std::fs::create_dir_all(&other).unwrap();
    let (ok, said) = lab.tool(&other, "start_task", start.clone(), false);
    assert!(!ok && said.contains("pick another name"), "{said}");
    // One started again from this folder keeps it.
    let (ok, said) = lab.tool(&ws, "start_task", start, false);
    assert!(ok, "{said}");
}

#[test]
fn a_task_s_own_folder_is_removed_only_with_discard() {
    let lab = Lab::new("rm-folder");
    let ws = lab.scratch.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let start = serde_json::json!({"title": "Synthetic work", "name": "fix", "brief": "fix it", "own_folder": true});
    let (ok, said) = lab.tool(&ws, "start_task", start.clone(), false);
    assert!(ok, "{said}");
    let folder = lab.home.join(".agent/worktrees/demo.fix");
    // The task makes a repository there, at its top, whose settings name
    // a program git would run: Sonny runs nothing in it, and asks for
    // discard.
    let repo = folder.clone();
    lab.git(&repo, &["init", "-q", "-b", "main"]);
    let ran = lab.scratch.join("fsmonitor-ran");
    let hook = lab.scratch.join("fsmonitor");
    std::fs::write(&hook, format!("#!/bin/sh\ntouch {}\n", ran.display())).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    lab.git(&repo, &["config", "core.fsmonitor", hook.to_str().unwrap()]);
    std::fs::write(lab.scratch.join("run.log.ls"), r#"[{"name":"demo.fix"}]"#).unwrap();
    let (ok, err) = lab.remove(&ws, false);
    assert!(!ok && err.contains("with discard"), "{err}");
    assert!(folder.exists() && lab.done("demo.fix").is_none());
    // Removed from another folder, it is refused, and a task of that name
    // started there is not given it.
    let (ok, err) = lab.remove(&lab.repo, true);
    assert!(!ok && err.contains("run this there"), "{err}");
    let (ok, err) = lab.tool(
        &lab.repo,
        "start_task",
        serde_json::json!({"title": "Synthetic work", "name": "fix", "brief": "x"}),
        false,
    );
    assert!(!ok && err.contains("pick another name"), "{err}");
    let (ok, err) = lab.remove(&ws, true);
    assert!(ok, "{err}");
    assert!(!folder.exists());
    assert!(!lab.home.join(".agent/worktrees/.folders/demo.fix").exists());
    assert!(!ran.exists());
}

#[test]
fn a_task_given_a_repository_in_the_lead_s_folder_gets_a_worktree_of_it() {
    let lab = Lab::new("nested");
    let ws = lab.scratch.join("ws");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(ws.join("AGENTS.md"), "Build with the workspace tool.\n").unwrap();
    let api = ws.join("src/api");
    std::fs::rename(&lab.repo, &api).unwrap();
    // Setup is the lead's folder's, never one the repository holds, which
    // the lead's sandbox does not keep it from writing.
    let planted = lab.scratch.join("planted");
    for (dir, script) in [
        (
            ws.clone(),
            "#!/bin/sh\necho \"$AGENT_SOURCE\" > from\n".to_owned(),
        ),
        (
            api.clone(),
            format!("#!/bin/sh\ntouch {}\n", planted.display()),
        ),
    ] {
        let setup = dir.join(".agents/setup");
        std::fs::create_dir_all(setup.parent().unwrap()).unwrap();
        std::fs::write(&setup, script).unwrap();
        std::fs::set_permissions(&setup, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let start = serde_json::json!({"title": "Synthetic work", "name": "fix", "brief": format!("fix {}/src/lib.rs", api.display()),
        "folder": "src/api", "setup": true});
    let (ok, said) = lab.tool(&ws, "start_task", start, false);
    assert!(ok, "{said}");
    let worktree = lab.home.join(".agent/worktrees/demo.fix");
    assert!(said.contains("a worktree at"), "{said}");
    let from = std::fs::read_to_string(worktree.join("from")).unwrap();
    assert_eq!(
        from.trim(),
        std::fs::canonicalize(&api).unwrap().to_string_lossy()
    );
    assert!(!planted.exists());
    std::fs::remove_file(worktree.join("from")).unwrap();
    let ran = lab.ran();
    assert_eq!(ran[6], worktree.to_string_lossy());
    assert_eq!(
        lab.git(&worktree, &["branch", "--show-current"]),
        "agent/demo.fix"
    );
    // Told the workspace's rules above the repository too, and the brief
    // names the copy.
    assert!(ran.join("\n").contains("Build with the workspace tool."));
    assert_eq!(
        ran.last().unwrap(),
        &format!("fix {}/src/lib.rs", worktree.display())
    );
    // A role is the lead's project's, found from its folder, not the
    // repository's.
    std::fs::create_dir_all(ws.join(".agents/agents")).unwrap();
    std::fs::write(
        ws.join(".agents/agents/worker.md"),
        "Work as the workspace's worker.\n",
    )
    .unwrap();
    let role = serde_json::json!({"title": "Synthetic work", "name": "role", "brief": "b", "folder": "src/api",
        "profile": "worker"});
    let (ok, said) = lab.tool(&ws, "start_task", role, false);
    assert!(ok, "{said}");
    let told = lab.ran().join("\n");
    assert!(told.contains("Work as the workspace's worker."), "{told}");
    assert!(told.contains("Build with the workspace tool."), "{told}");
    assert_eq!(lab.profile("demo.role").as_deref(), Some("worker"));
    let (ok, err) = lab.tool(
        &ws,
        "remove_task",
        serde_json::json!({"task": "demo.role", "discard": true}),
        false,
    );
    assert!(ok, "{err}");
    // A folder outside the lead's is refused.
    let away = serde_json::json!({"title": "Synthetic work", "name": "away", "brief": "b", "folder": "../"});
    let (ok, said) = lab.tool(&ws, "start_task", away, false);
    assert!(!ok && said.contains("not a folder inside"), "{said}");
    // As is one in no repository, or in what git keeps.
    for folder in ["src", "src/api/.git/hooks"] {
        let away = serde_json::json!({"title": "Synthetic work", "name": "away", "brief": "b", "folder": folder});
        let (ok, said) = lab.tool(&ws, "start_task", away, false);
        assert!(
            !ok && said.contains("not in a git repository"),
            "{folder}: {said}"
        );
    }
    assert!(!lab.home.join(".agent/worktrees/demo.away").exists());
    // As is one the last commit has as a link out of the repository,
    // whatever is there now.
    std::os::unix::fs::symlink(&lab.scratch, api.join("out")).unwrap();
    lab.git(&api, &["add", "out"]);
    lab.git(&api, &["commit", "-qm", "out"]);
    std::fs::remove_file(api.join("out")).unwrap();
    std::fs::create_dir(api.join("out")).unwrap();
    let away = serde_json::json!({"title": "Synthetic work", "name": "away", "brief": "b", "folder": "src/api/out"});
    let (ok, said) = lab.tool(&ws, "start_task", away, false);
    assert!(!ok && said.contains("leading out of it"), "{said}");
    assert!(!lab.home.join(".agent/worktrees/demo.away").exists());
    assert_eq!(lab.git(&api, &["branch", "--list", "agent/demo.away"]), "");
    // Recorded as the lead's, for its project's memory.
    let record = lab.home.join(".agent/worktrees/.folders/demo.fix");
    assert_eq!(
        std::fs::read_to_string(&record).unwrap().lines().next(),
        Some(&*std::fs::canonicalize(&ws).unwrap().to_string_lossy())
    );
    // Removed from the lead's folder, with its merged branch.
    let (ok, err) = lab.remove(&ws, false);
    assert!(ok, "{err}");
    assert!(!worktree.exists() && !record.exists());
    assert_eq!(lab.git(&api, &["branch", "--list", "agent/demo.fix"]), "");
}

#[test]
fn a_task_removed_with_its_branch_kept_keeps_the_record_of_its_repository() {
    let lab = Lab::new("kept-record");
    let ws = lab.scratch.join("ws");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    let api = ws.join("src/api");
    std::fs::rename(&lab.repo, &api).unwrap();
    let start = serde_json::json!({"title": "Synthetic work", "name": "fix", "brief": "fix it",
        "folder": "src/api"});
    let (ok, said) = lab.tool(&ws, "start_task", start, false);
    assert!(ok, "{said}");
    let worktree = lab.home.join(".agent/worktrees/demo.fix");
    // A commit of its own, not merged.
    std::fs::write(worktree.join("b.txt"), "b\n").unwrap();
    lab.git(&worktree, &["add", "b.txt"]);
    lab.git(&worktree, &["commit", "-qm", "b"]);
    let (ok, said) = lab.remove(&ws, false);
    assert!(ok && said.contains("agent/demo.fix is kept"), "{said}");
    assert!(!worktree.exists());
    // The repository it was a worktree of stays recorded with its branch,
    // which its worktree is made again from when its agent runs again.
    let record = lab.home.join(".agent/worktrees/.folders/demo.fix");
    let record = std::fs::read_to_string(&record).unwrap();
    assert_eq!(
        record.lines().nth(1),
        Some(&*api.to_string_lossy()),
        "{record}"
    );
}

#[test]
fn a_new_worktree_drops_a_record_a_removed_task_of_its_name_left() {
    let lab = Lab::new("stale-record");
    // Left by a task of this name removed on another daemon, its branch
    // kept in a repository elsewhere.
    let record = lab.home.join(".agent/worktrees/.folders/demo.fix");
    std::fs::create_dir_all(record.parent().unwrap()).unwrap();
    std::fs::write(&record, "/elsewhere/ws\n/elsewhere/ws/api\n").unwrap();
    let (ok, said) = lab.task(false, false);
    assert!(ok, "{said}");
    assert!(!record.exists());
}

#[test]
fn a_task_given_a_linked_checkout_in_the_lead_s_folder_is_removed_from_it() {
    let lab = Lab::new("linked");
    let ws = lab.scratch.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    // A checkout of a repository whose git folder is outside the lead's
    // folder is refused: the task would write that folder.
    let away = ws.join("away");
    let target = away.to_string_lossy().into_owned();
    lab.git(&lab.repo, &["worktree", "add", "-q", "-b", "away", &target]);
    let start = serde_json::json!({"title": "Synthetic work", "name": "fix", "brief": "fix it", "folder": "away"});
    let (ok, said) = lab.tool(&ws, "start_task", start, false);
    assert!(!ok && said.contains("outside this folder"), "{said}");
    let worktree = lab.home.join(".agent/worktrees/demo.fix");
    assert!(!worktree.exists());
    assert_eq!(
        lab.git(&lab.repo, &["branch", "--list", "agent/demo.fix"]),
        ""
    );
    // One whose repository is inside it is started, and removed from the
    // checkout it was made of.
    let main = ws.join("main");
    std::fs::rename(&lab.repo, &main).unwrap();
    lab.git(&main, &["worktree", "repair"]);
    let web = ws.join("web");
    let target = web.to_string_lossy().into_owned();
    lab.git(&main, &["worktree", "add", "-q", "-b", "web", &target]);
    let start = serde_json::json!({"title": "Synthetic work", "name": "fix", "brief": "fix it", "folder": "web"});
    let (ok, said) = lab.tool(&ws, "start_task", start, false);
    assert!(ok, "{said}");
    assert!(worktree.join(".git").exists());
    let (ok, err) = lab.remove(&ws, false);
    assert!(ok, "{err}");
    assert!(!worktree.exists());
    assert_eq!(lab.git(&web, &["branch", "--list", "agent/demo.fix"]), "");
}

#[test]
fn a_task_s_worktree_with_a_submodule_is_removed_only_with_discard() {
    let lab = Lab::new("rm-submodule");
    let (ok, said) = lab.task(false, false);
    assert!(ok, "{said}");
    let worktree = lab.home.join(".agent/worktrees/demo.fix");
    let other = lab.scratch.join("other");
    std::fs::create_dir_all(&other).unwrap();
    lab.git(&other, &["init", "-q", "-b", "main"]);
    std::fs::write(other.join("a.txt"), "a\n").unwrap();
    lab.git(&other, &["add", "a.txt"]);
    lab.git(&other, &["commit", "-q", "-m", "a"]);
    let other = other.to_string_lossy().into_owned();
    let add = ["-c", "protocol.file.allow=always", "submodule", "add", "-q"];
    lab.git(&worktree, &[&add[..], &[&other, "sub"]].concat());
    lab.git(&worktree, &["commit", "-q", "-m", "sub"]);
    // Work in it that status is told to hide is still not lost.
    lab.git(&worktree, &["config", "submodule.sub.ignore", "all"]);
    std::fs::write(worktree.join("sub/a.txt"), "changed\n").unwrap();
    let (ok, err) = lab.remove(&lab.repo, false);
    assert!(!ok && err.contains("uncommitted changes"), "{err}");
    // Clean, its repository would still go with it, as git says.
    std::fs::write(worktree.join("sub/a.txt"), "a\n").unwrap();
    let (ok, err) = lab.remove(&lab.repo, false);
    assert!(!ok && err.contains("submodules"), "{err}");
    assert!(worktree.join("sub/a.txt").exists());
    let (ok, err) = lab.remove(&lab.repo, true);
    assert!(ok, "{err}");
    assert!(!worktree.exists());
}

#[test]
fn a_task_named_for_a_kept_branch_does_not_start_or_delete_it() {
    let lab = Lab::new("kept-branch");
    lab.git(&lab.repo, &["branch", "agent/demo.fix"]);
    let (ok, said) = lab.task(false, false);
    assert!(!ok && said.contains("already exists"), "{said}");
    assert_eq!(
        lab.git(&lab.repo, &["branch", "--list", "agent/demo.fix"]),
        "agent/demo.fix"
    );
    assert!(!lab.home.join(".agent/worktrees/demo.fix").exists());
}

#[test]
fn a_task_of_a_lead_in_a_submodule_is_removed_with_its_worktree() {
    let lab = Lab::new("submodule");
    let main = lab.scratch.join("main");
    std::fs::create_dir_all(&main).unwrap();
    lab.git(&main, &["init", "-q", "-b", "main"]);
    let repo = lab.repo.to_string_lossy().into_owned();
    lab.git(
        &main,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &repo,
            "sub",
        ],
    );
    let sub = main.join("sub");
    let start = serde_json::json!({"title": "Synthetic work", "name": "fix", "brief": "fix it"});
    let (ok, said) = lab.tool(&sub, "start_task", start, false);
    assert!(ok, "{said}");
    let worktree = lab.home.join(".agent/worktrees/demo.fix");
    assert!(worktree.join(".git").exists());
    let (ok, err) = lab.remove(&sub, false);
    assert!(ok, "{err}");
    assert!(!worktree.exists());
}

#[test]
fn a_task_starts_its_own_helper_on_its_branch_as_deep_as_the_config_lets_it() {
    let lab = Lab::new("helper");
    let src = lab.repo.join("src");
    let (ok, said) = lab.task(false, false);
    assert!(ok, "{said}");
    let fix = lab.home.join(".agent/worktrees/demo.fix");
    std::fs::write(fix.join("src/lib.rs"), "fixed\n").unwrap();
    lab.git(&fix, &["commit", "-qam", "fixed"]);
    let listed = |bots: serde_json::Value| {
        std::fs::write(lab.scratch.join("run.log.ls"), bots.to_string()).unwrap();
    };
    let lead = serde_json::json!({"name": "demo.lead", "bot_id": 1, "workspace": src});
    let task = serde_json::json!({"name": "demo.fix", "bot_id": 2, "created_by": "demo.lead",
        "created_by_id": 1, "workspace": fix.join("src")});
    listed(serde_json::json!([lead, task]));
    // The lead's setup, which runs outside any sandbox, never runs on the
    // files a task wrote.
    let setup = src.join(".agents/setup");
    std::fs::create_dir_all(setup.parent().unwrap()).unwrap();
    std::fs::write(&setup, "#!/bin/sh\ntouch ran\n").unwrap();
    std::fs::set_permissions(&setup, std::fs::Permissions::from_mode(0o755)).unwrap();
    // The lead's task starts a helper from where it works, in its lead's
    // project and repository, on its own branch's last commit.
    *lab.bot.borrow_mut() = "demo.fix".into();
    let brief = format!("review {}", fix.join("src/lib.rs").display());
    let call = serde_json::json!({"title": "Synthetic work", "name": "review", "brief": brief, "setup": true});
    let (ok, said) = lab.tool(&fix.join("src"), "start_task", call, false);
    assert!(ok, "{said}");
    assert!(said.contains(".agents/setup did not run"), "{said}");
    let review = lab.home.join(".agent/worktrees/demo.review");
    assert_eq!(
        std::fs::read_to_string(review.join("src/lib.rs")).unwrap(),
        "fixed\n"
    );
    // A path in the task's worktree names the helper's copy.
    let told = lab.ran().last().cloned().unwrap();
    assert_eq!(
        told,
        format!("review {}", review.join("src/lib.rs").display())
    );
    assert!(!review.join("src/ran").exists());
    assert_eq!(
        lab.git(&review, &["branch", "--show-current"]),
        "agent/demo.review"
    );
    let ran = lab.ran();
    assert_eq!(ran[3..5], ["--bot", "demo.review"]);
    // Its helper, two below the lead, asks the daemon for one of its own,
    // which refuses it past its max_depth: the call says what the daemon
    // said, and leaves no folder behind.
    let helper = serde_json::json!({"name": "demo.review", "bot_id": 3, "created_by": "demo.fix",
        "created_by_id": 2, "workspace": review.join("src"), "depth": 2});
    listed(serde_json::json!([lead, task, helper]));
    *lab.bot.borrow_mut() = "demo.review".into();
    let refused = lab.scratch.join("run.log.refuse");
    std::fs::write(
        &refused,
        r#"{"error":"depth_limit","detail":"demo.deeper would be 3 generations below the bot that starts its line; max_depth is 2","depth":3,"max_depth":2}"#,
    )
    .unwrap();
    let call = serde_json::json!({"title": "Synthetic work", "name": "deeper", "brief": "b"});
    let (ok, said) = lab.tool(&review.join("src"), "start_task", call.clone(), false);
    assert!(!ok);
    assert!(said.contains("depth_limit"), "{said}");
    assert!(said.contains("max_depth is 2"), "{said}");
    assert!(!lab.home.join(".agent/worktrees/demo.deeper").exists());
    // Nor removes what it did not start.
    let call = serde_json::json!({"task": "fix"});
    let (ok, said) = lab.tool(&review.join("src"), "remove_task", call, false);
    assert!(!ok);
    assert!(said.contains("not a task you or yours started"), "{said}");
    assert!(fix.exists());
    // With a daemon that lets lines go deeper, it does.
    std::fs::remove_file(&refused).unwrap();
    let call = serde_json::json!({"title": "Synthetic work", "name": "deeper", "brief": "b"});
    let (ok, said) = lab.tool(&review.join("src"), "start_task", call, false);
    assert!(ok, "{said}");
    assert!(lab.home.join(".agent/worktrees/demo.deeper").exists());
    // A side chat of the task starts none: the task starts its own.
    let side = serde_json::json!({"name": "demo.fix.side-a1", "bot_id": 4,
        "created_by": "demo.fix", "created_by_id": 2, "expire_ms": 1,
        "workspace": fix.join("src")});
    listed(serde_json::json!([lead, task, helper, side]));
    *lab.bot.borrow_mut() = "demo.fix.side-a1".into();
    let call = serde_json::json!({"title": "Synthetic work", "name": "peek", "brief": "b"});
    let (ok, said) = lab.tool(&fix.join("src"), "start_task", call, false);
    assert!(!ok);
    assert!(
        said.contains("ask in demo.fix's own conversation"),
        "{said}"
    );
    assert!(!lab.home.join(".agent/worktrees/demo.peek").exists());
    // A task that took the name of a removed one owns nothing it made.
    let renamed = serde_json::json!({"name": "demo.fix", "bot_id": 9,
        "created_by": "demo.lead", "created_by_id": 1, "workspace": fix.join("src")});
    listed(serde_json::json!([lead, renamed, helper]));
    *lab.bot.borrow_mut() = "demo.fix".into();
    let call = serde_json::json!({"task": "review"});
    let (ok, said) = lab.tool(&fix.join("src"), "remove_task", call, false);
    assert!(!ok);
    assert!(said.contains("not a task you or yours started"), "{said}");
    listed(serde_json::json!([lead, task, helper]));
    // The task removes the helper it started, from its lead's repository.
    *lab.bot.borrow_mut() = "demo.fix".into();
    let call = serde_json::json!({"task": "review"});
    let (ok, said) = lab.tool(&fix.join("src"), "remove_task", call, false);
    assert!(ok, "{said}");
    assert!(!review.exists());
}

#[test]
fn a_helper_of_a_task_in_a_repository_inside_the_lead_s_folder_starts_on_its_branch_there() {
    let lab = Lab::new("nested-helper");
    let ws = lab.scratch.join("ws");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    let api = ws.join("src/api");
    std::fs::rename(&lab.repo, &api).unwrap();
    let start = serde_json::json!({"title": "Synthetic work", "name": "fix", "brief": "b", "folder": "src/api"});
    let (ok, said) = lab.tool(&ws, "start_task", start, false);
    assert!(ok, "{said}");
    let fix = lab.home.join(".agent/worktrees/demo.fix");
    std::fs::write(fix.join("src/lib.rs"), "fixed\n").unwrap();
    lab.git(&fix, &["commit", "-qam", "fixed"]);
    let lead = serde_json::json!({"name": "demo.lead", "bot_id": 1, "workspace": ws});
    let task = serde_json::json!({"name": "demo.fix", "bot_id": 5, "created_by": "demo.lead",
        "created_by_id": 1, "workspace": fix});
    std::fs::write(
        lab.scratch.join("run.log.ls"),
        serde_json::json!([lead, task]).to_string(),
    )
    .unwrap();
    // Named no folder, the helper works in the task's repository, from
    // its branch.
    *lab.bot.borrow_mut() = "demo.fix".into();
    let call =
        serde_json::json!({"title": "Synthetic work", "name": "review", "brief": "review it"});
    let (ok, said) = lab.tool(&fix, "start_task", call, false);
    assert!(ok, "{said}");
    let review = lab.home.join(".agent/worktrees/demo.review");
    assert_eq!(
        std::fs::read_to_string(review.join("src/lib.rs")).unwrap(),
        "fixed\n"
    );
    let task = serde_json::json!({"name": "demo.fix", "bot_id": 5,
        "created_by": "demo.lead", "workspace": fix});
    // And the task removes its helper from there.
    let helper = serde_json::json!({"name": "demo.review", "bot_id": 6, "created_by": "demo.fix",
        "created_by_id": 5});
    std::fs::write(
        lab.scratch.join("run.log.ls"),
        serde_json::json!([lead, task, helper]).to_string(),
    )
    .unwrap();
    let call = serde_json::json!({"task": "review"});
    let (ok, said) = lab.tool(&fix, "remove_task", call, false);
    assert!(ok, "{said}");
    assert!(!review.exists());
}

/// The JSON `agent run` was given after `flag`.
fn after(ran: &[String], flag: &str) -> serde_json::Value {
    let at = ran.iter().position(|arg| arg == flag).unwrap();
    serde_json::from_str(&ran[at + 1]).unwrap()
}

#[test]
fn a_task_s_title_and_task_are_kept_in_its_agent_s_metadata() {
    let lab = Lab::new("metadata");
    let (ok, said) = lab.task(false, false);
    assert!(ok, "{said}");
    assert_eq!(
        after(&lab.ran(), "--metadata"),
        serde_json::json!({"sonny.title": "Synthetic work", "sonny.task": "demo.fix"})
    );
    // Sonny writes no title beside the store.
    assert!(!lab.scratch.join("state.sqlite.titles").exists());
}

#[test]
fn an_agent_given_other_work_moves_to_a_fresh_worktree_and_leaves_its_folder() {
    let lab = Lab::new("give");
    let (ok, said) = lab.task(false, false);
    assert!(ok, "{said}");
    let old = lab.home.join(".agent/worktrees/demo.fix");
    // Work it left uncommitted stays where it was.
    std::fs::write(old.join("left.txt"), "x\n").unwrap();
    let record = |extra: serde_json::Value| {
        let mut bot = serde_json::json!({"name": "demo.fix", "bot_id": 4,
            "created_by": "demo.lead", "workspace": old.join("src")});
        for (key, value) in extra.as_object().unwrap() {
            bot[key] = value.clone();
        }
        std::fs::write(lab.scratch.join("run.log.inspect"), bot.to_string()).unwrap();
        std::fs::write(
            lab.scratch.join("run.log.ls"),
            serde_json::json!([bot]).to_string(),
        )
        .unwrap();
    };
    let give = |extra: serde_json::Value| {
        let mut call = serde_json::json!({"name": "docs", "agent": "demo.fix",
            "title": "Write the docs", "brief": "write the docs"});
        for (key, value) in extra.as_object().unwrap() {
            call[key] = value.clone();
        }
        lab.tool(&lab.repo.join("src"), "start_task", call, false)
    };
    // Its work still open, it takes more only for a reason.
    record(serde_json::json!({}));
    let (ok, err) = give(serde_json::json!({}));
    assert!(
        !ok && err.contains("demo.fix still holds its work"),
        "{err}"
    );
    // Never mid-turn.
    record(serde_json::json!({"running_turn": 3}));
    let (ok, err) = give(serde_json::json!({"reason": "it knows the code"}));
    assert!(!ok && err.contains("demo.fix is in turn 3"), "{err}");
    // It keeps its own profile.
    record(serde_json::json!({"closed_ms": 5}));
    let (ok, err) = give(serde_json::json!({"profile": "task"}));
    assert!(!ok && err.contains("give agent without profile"), "{err}");
    let (ok, said) = give(serde_json::json!({}));
    assert!(ok, "{said}");
    let moved = lab.home.join(".agent/worktrees/demo.fix@docs");
    let ran = lab.ran();
    let workspace = moved.join("src").to_string_lossy().into_owned();
    assert_eq!(
        ran[..8],
        [
            "run",
            "--detach",
            "--delivery",
            "reject",
            "--bot",
            "demo.fix",
            "--workspace",
            &workspace
        ]
    );
    assert_eq!(
        after(&ran, "--metadata"),
        // No board on this task: a board it worked from before goes.
        serde_json::json!({"sonny.title": "Write the docs", "sonny.task": "demo.docs", "sonny.board": null})
    );
    assert_eq!(ran[ran.len() - 2..], ["--", "write the docs"]);
    // A fresh worktree from the last commit, on a branch of its own.
    assert_eq!(
        std::fs::read_to_string(moved.join("src/lib.rs")).unwrap(),
        "one\n"
    );
    assert_eq!(
        lab.git(&moved, &["branch", "--show-current"]),
        "agent/demo.fix@docs"
    );
    assert!(old.join("left.txt").exists());
    assert_eq!(
        lab.git(&old, &["branch", "--show-current"]),
        "agent/demo.fix"
    );
    // Removed, it is closed and the folder it works in goes; the one it
    // left keeps its uncommitted work.
    record(serde_json::json!({"workspace": moved.join("src")}));
    let (ok, said) = lab.remove(&lab.repo, false);
    assert!(ok, "{said}");
    assert!(!moved.exists() && old.join("left.txt").exists());
    assert!(lab.done("demo.fix").is_some());
}

#[test]
fn an_open_agent_given_other_work_stops_hearing_the_board_it_worked_from() {
    let lab = Lab::new("give-board");
    let (ok, said) = lab.task(false, false);
    assert!(ok, "{said}");
    let old = lab.home.join(".agent/worktrees/demo.fix");
    let bot = serde_json::json!({"name": "demo.fix", "bot_id": 4,
        "created_by": "demo.lead", "workspace": old});
    std::fs::write(lab.scratch.join("run.log.inspect"), bot.to_string()).unwrap();
    std::fs::write(
        lab.scratch.join("run.log.ls"),
        serde_json::json!([bot]).to_string(),
    )
    .unwrap();
    // Sonny's follow of its task's board, a thread it holds work in there,
    // and one it added itself.
    let follows = lab.store().with_extension("sqlite.lookout");
    std::fs::create_dir_all(&follows).unwrap();
    let file = follows.join("demo.fix.json");
    std::fs::write(
        &file,
        serde_json::json!({"subscriptions": [
            {"name": "board.demo.a", "sources": ["commons"], "bot_id": 4,
                "filter": {"board": ["demo/a"], "event": ["opened", "dropped"]},
                "about": "you work from the board demo/a"},
            {"name": "commons.t1", "sources": ["commons"], "bot_id": 4,
                "filter": {"thread": ["t1"]}, "about": "you hold this work"},
            {"name": "ci", "sources": ["commons"], "bot_id": 4},
        ]})
        .to_string(),
    )
    .unwrap();
    let call = serde_json::json!({"name": "docs", "agent": "demo.fix",
        "title": "Write the docs", "brief": "write the docs", "reason": "it knows the code"});
    let (ok, said) = lab.tool(&lab.repo.join("src"), "start_task", call, false);
    assert!(ok, "{said}");
    let kept: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    let names: Vec<&str> = (kept["subscriptions"].as_array().unwrap().iter())
        .map(|sub| sub["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["commons.t1", "ci"], "{kept}");
}

#[test]
fn a_refused_start_lists_the_titles_an_agent_had_before() {
    let lab = Lab::new("earlier");
    let (ok, said) = lab.task(false, false);
    assert!(ok, "{said}");
    let old = lab.home.join(".agent/worktrees/demo.fix");
    let record = |metadata: serde_json::Value, closed_ms: Option<i64>| {
        let bot = serde_json::json!({"name": "demo.fix", "bot_id": 4, "created_by": "demo.lead",
            "workspace": old.join("src"), "closed_ms": closed_ms, "metadata": metadata});
        std::fs::write(lab.scratch.join("run.log.inspect"), bot.to_string()).unwrap();
        std::fs::write(
            lab.scratch.join("run.log.ls"),
            serde_json::json!([bot]).to_string(),
        )
        .unwrap();
    };
    let start =
        |call: serde_json::Value| lab.tool(&lab.repo.join("src"), "start_task", call, false);
    let give = |name: &str, title: &str| {
        start(serde_json::json!({"name": name, "agent": "demo.fix", "title": title, "brief": "go"}))
    };
    let earlier = || after(&lab.ran(), "--metadata")["sonny.earlier"].clone();
    // Given a second task, it keeps the title of its first.
    record(
        serde_json::json!({"sonny.title": "Fix the rounding"}),
        Some(5),
    );
    let (ok, said) = give("docs", "Write the docs");
    assert!(ok, "{said}");
    assert_eq!(earlier(), serde_json::json!(["Fix the rounding"]));
    // The latest first, three of them.
    record(
        serde_json::json!({"sonny.title": "Write the docs",
            "sonny.earlier": ["Fix the rounding", "Two", "Three"]}),
        Some(6),
    );
    let (ok, said) = give("bench", "Run the bench");
    assert!(ok, "{said}");
    assert_eq!(
        earlier(),
        serde_json::json!(["Write the docs", "Fix the rounding", "Two"])
    );
    // Both refusals name them after its title.
    record(
        serde_json::json!({"sonny.title": "Run the bench",
            "sonny.earlier": ["Write the docs", "Fix the rounding"]}),
        None,
    );
    let listed = "demo.fix (idle): Run the bench (earlier: Write the docs; Fix the rounding)";
    let (ok, err) = give("more", "More work");
    assert!(!ok && err.contains(listed), "{err}");
    let (ok, err) =
        start(serde_json::json!({"name": "other", "title": "Other work", "brief": "go"}));
    assert!(!ok && err.contains(listed), "{err}");
}

#[test]
fn a_task_s_name_has_no_at() {
    let lab = Lab::new("at");
    let start =
        serde_json::json!({"title": "Synthetic work", "name": "fix@docs", "brief": "fix it"});
    let (ok, err) = lab.tool(&lab.repo.join("src"), "start_task", start, false);
    assert!(!ok && err.contains("has an @"), "{err}");
}
