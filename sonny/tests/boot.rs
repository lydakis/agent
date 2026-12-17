//! `sonny boot`, which starts the daemon in the person's login environment.
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

#[test]
fn a_login_start_tells_the_daemon_sonny_s_table_whatever_the_profile_says() {
    let home =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("sonny-boot-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(home.join(".agent")).unwrap();
    // The person's profile drops what Sonny set.
    std::fs::write(home.join(".profile"), "unset AGENT_CLIENT_TABLE\n").unwrap();
    let agent = home.join("agent");
    std::fs::write(
        &agent,
        "#!/bin/sh\n[ \"$1\" != start ] || printf %s \"$AGENT_CLIENT_TABLE\" > \"$HOME/told\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
    let ran = agent_client::process::output(
        std::process::Command::new(env!("CARGO_BIN_EXE_sonny"))
            .arg("boot")
            .env("HOME", &home)
            .env("SHELL", "/bin/sh")
            .env("AGENT_BIN", &agent)
            .env_remove("AGENT_CLIENT_TABLE")
            .env_remove("AGENT_STORE")
            .env_remove("AGENT_SOCKET")
            .env_remove("ENV"),
    )
    .unwrap();
    assert!(ran.status.success(), "{ran:?}");
    assert_eq!(std::fs::read_to_string(home.join("told")).unwrap(), "sonny");
    std::fs::remove_dir_all(&home).unwrap();
}
