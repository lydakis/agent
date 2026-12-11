//! `sonny scheduler` started for a HOME already gone.

#[test]
fn a_scheduler_started_for_a_home_already_gone_makes_it_no_more() {
    let home = std::env::temp_dir().join(format!("sonny-gone-home-{}", std::process::id()));
    assert!(!home.exists());
    let ran = agent_client::process::output(
        std::process::Command::new(env!("CARGO_BIN_EXE_sonny"))
            .arg("scheduler")
            .env("HOME", &home)
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME"),
    )
    .unwrap();
    assert!(ran.status.success(), "{ran:?}");
    assert!(
        String::from_utf8_lossy(&ran.stderr).contains("home_gone"),
        "{ran:?}"
    );
    assert!(!home.exists(), "its HOME is not made again");
}

struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for(
    limit: std::time::Duration,
    mut ready: impl FnMut() -> bool,
) -> Option<std::time::Duration> {
    let started = std::time::Instant::now();
    while started.elapsed() < limit {
        if ready() {
            return Some(started.elapsed());
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    None
}

#[test]
fn a_file_trigger_fires_promptly_and_handles_missing_and_recreated_paths() {
    let home = std::env::temp_dir().join(format!("sonny-watch-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let jobs = home.join(".agent/automations/jobs");
    let ring = home.join(".agent/automations/.ring");
    std::fs::create_dir_all(&jobs).unwrap();

    let watched = home.join("nested/deep/notes.md");
    let marker = home.join("fires");
    let def = format!(
        r#"{{"program":["/bin/sh","-c","printf x >> '{}'"],"generation":"g1","watch":"{}"}}"#,
        marker.display(),
        watched.display()
    );
    std::fs::write(jobs.join("w.json"), def).unwrap();

    let child = KillOnDrop(
        agent_client::process::spawn(
            std::process::Command::new(env!("CARGO_BIN_EXE_sonny"))
                .arg("scheduler")
                .env("HOME", &home)
                .env_remove("XDG_CONFIG_HOME")
                .env_remove("XDG_DATA_HOME")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null()),
        )
        .unwrap(),
    );

    assert!(
        wait_for(std::time::Duration::from_secs(5), || ring.exists()).is_some(),
        "scheduler did not open its doorbell"
    );
    // Let the initial pass register watches and park in poll(2).
    std::thread::sleep(std::time::Duration::from_millis(120));
    assert!(!marker.exists(), "should not fire before path exists");

    let count = || std::fs::read(&marker).map(|b| b.len()).unwrap_or(0);

    // Creating missing parent dirs and writing the file fires well under 2s.
    std::fs::create_dir_all(watched.parent().unwrap()).unwrap();
    std::fs::write(&watched, "v1\n").unwrap();
    let first = wait_for(std::time::Duration::from_millis(1200), || count() >= 1);
    assert!(
        first.is_some(),
        "file creation did not fire promptly via OS watch"
    );

    // Wait past AGAIN_AFTER (1s), then modify in place -> fires promptly.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    std::fs::write(&watched, "v2\n").unwrap();
    let second = wait_for(std::time::Duration::from_millis(1200), || count() >= 2);
    assert!(
        second.is_some(),
        "in-place write did not fire promptly via OS watch"
    );

    // Delete the whole parent tree -> fires promptly, then recreating fires again.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    std::fs::remove_dir_all(home.join("nested")).unwrap();
    let third = wait_for(std::time::Duration::from_millis(1200), || count() >= 3);
    assert!(
        third.is_some(),
        "parent deletion did not fire promptly via OS watch"
    );

    std::thread::sleep(std::time::Duration::from_millis(1100));
    std::fs::create_dir_all(watched.parent().unwrap()).unwrap();
    std::fs::write(&watched, "v3\n").unwrap();
    let fourth = wait_for(std::time::Duration::from_millis(1200), || count() >= 4);
    assert!(
        fourth.is_some(),
        "recreation after parent deletion did not fire promptly via OS watch"
    );

    drop(child);
    let _ = std::fs::remove_dir_all(&home);
}
