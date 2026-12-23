//! Sonny's home is `~/.sonny`: every `agent` it starts is told so, and a
//! fresh HOME gets no `~/.agent`.
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

fn temp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sonny-home-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn script(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// An `agent` that writes the environment it got to `seen` beside it.
fn fake_agent(dir: &Path) -> PathBuf {
    let agent = dir.join("agent");
    script(
        &agent,
        &format!("#!/bin/sh\nenv > '{}'\n", dir.join("seen").display()),
    );
    agent
}

fn sonny(home: &Path, agent: &Path) -> std::process::Command {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_sonny"));
    command
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("AGENT_BIN", agent);
    command
}

/// The two variables `agent` got, in name order: `env` lists them in no
/// order of its own (macOS and Linux differ).
fn seen(dir: &Path) -> Vec<String> {
    let seen = std::fs::read_to_string(dir.join("seen")).unwrap();
    let mut seen: Vec<String> = (seen.lines())
        .filter(|line| line.starts_with("AGENT_HOME=") || line.starts_with("AGENT_CLIENT_TABLE="))
        .map(str::to_owned)
        .collect();
    seen.sort();
    seen
}

#[test]
fn sonny_agent_runs_agent_on_sonnys_home_whatever_the_shell_set() {
    let dir = temp("agent");
    let home = dir.join("home");
    std::fs::create_dir(&home).unwrap();
    let agent = fake_agent(&dir);
    let ran = agent_client::process::output(
        sonny(&home, &agent)
            .args(["agent", "ls"])
            .env("AGENT_HOME", dir.join("elsewhere")),
    )
    .unwrap();
    assert!(ran.status.success(), "{ran:?}");
    let home = home.join(".sonny").display().to_string();
    assert_eq!(
        seen(&dir),
        [
            "AGENT_CLIENT_TABLE=sonny".into(),
            format!("AGENT_HOME={home}")
        ]
    );
    assert!(!dir.join("home/.agent").exists());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_process_a_daemon_started_keeps_its_daemons_home() {
    let dir = temp("daemon");
    let agent = fake_agent(&dir);
    let given = dir.join("given");
    let ran = agent_client::process::output(
        sonny(&dir, &agent)
            .args(["agent", "ls"])
            .env("AGENT_BOT_ID", "7")
            .env("AGENT_HOME", &given),
    )
    .unwrap();
    assert!(ran.status.success(), "{ran:?}");
    let given = given.display().to_string();
    assert_eq!(
        seen(&dir),
        [
            "AGENT_CLIENT_TABLE=sonny".into(),
            format!("AGENT_HOME={given}")
        ]
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// `sonny boot` starts the daemon as a trigger's fire does, with the login
/// shell's environment in place of its own: Sonny's variables still go.
#[test]
fn a_daemon_started_with_the_login_environment_gets_sonnys_home() {
    let dir = temp("login");
    let home = dir.join("home");
    std::fs::create_dir(&home).unwrap();
    let agent = fake_agent(&dir);
    let shell = dir.join("shell");
    script(
        &shell,
        "#!/bin/sh\necho __sonny_login_environment__\nexec /usr/bin/env -i HOME=\"$HOME\" PATH=/usr/bin:/bin /usr/bin/env -0\n",
    );
    let ran = agent_client::process::output(sonny(&home, &agent).arg("boot").env("SHELL", &shell))
        .unwrap();
    assert!(ran.status.success(), "{ran:?}");
    let home = home.join(".sonny");
    assert_eq!(
        seen(&dir),
        [
            "AGENT_CLIENT_TABLE=sonny".into(),
            format!("AGENT_HOME={}", home.display())
        ]
    );
    assert!(!dir.join("home/.agent").exists());
    std::fs::remove_dir_all(dir).unwrap();
}
