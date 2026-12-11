//! `~/.agent/keys/env`: provider keys kept out of shell profiles, as
//! `KEY=VALUE` lines readable only by their owner. The `agent` CLI adds them
//! over the environment of a daemon it starts, and only then, so every
//! starter (Sonny, an automation's check, a script, cron) gives the daemon
//! the same keys; the daemon never reads the file, and it starts with its
//! folder, `~/.agent/keys`, `--unreadable`, so no sandboxed command, nor the
//! `read` tool for a sandboxed bot, reads it either. A folder, not the file:
//! the file is saved whole through a file staged beside it, which a command
//! would read as well, and a rename over a file takes its Linux mask down.
//! As Codex keeps `~/.codex/.env` from setting `CODEX_` names, names starting
//! `AGENT_` (any case) are passed over: they are Agent's own settings, and
//! providers live in `~/.agent/config.toml`.
use std::path::{Path, PathBuf};

/// Keys, not documents: bounds the read that starts every daemon.
pub const MAX: u64 = 64 * 1024;

/// `~/.agent/keys`, the folder the keys file is in and staged in, which
/// no sandboxed command reads.
pub fn folder() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".agent/keys"))
}

pub fn path() -> Option<PathBuf> {
    folder().map(|folder| folder.join("env"))
}

/// `~/.agent/keys/chatgpt.json`, the ChatGPT sign-in, kept with the keys
/// so no sandboxed command reads its tokens.
pub fn chatgpt_login() -> Option<PathBuf> {
    folder().map(|folder| folder.join("chatgpt.json"))
}

/// Moves a ChatGPT sign-in saved before it was kept with the keys,
/// `~/.agent/chatgpt.json`, and the host id beside it, into
/// `~/.agent/keys`, so signing in again is not needed. Where both places
/// hold a sign-in, the one written last is kept. Run where a sign-in is
/// read or written: the daemon's start, `agent login chatgpt`, Sonny's
/// setup. A file `AGENT_CHATGPT_LOGIN` names is the person's own, so with
/// it set nothing moves.
pub fn move_chatgpt_login() -> std::io::Result<()> {
    let named = std::env::var_os("AGENT_CHATGPT_LOGIN").is_some_and(|path| !path.is_empty());
    match std::env::var_os("HOME") {
        Some(home) if !named => move_login(&PathBuf::from(home).join(".agent")),
        _ => Ok(()),
    }
}

/// [`move_chatgpt_login`] in the state folder `old`.
fn move_login(old: &Path) -> std::io::Result<()> {
    let keys = old.join("keys");
    let login = old.join("chatgpt.json");
    if !login.is_file() {
        return Ok(());
    }
    std::fs::create_dir_all(&keys)?;
    let kept = keys.join("chatgpt.json");
    let written = |path: &Path| std::fs::metadata(path).and_then(|m| m.modified()).ok();
    if written(&kept).is_some_and(|kept| written(&login).is_none_or(|login| login <= kept)) {
        std::fs::remove_file(&login)?;
    } else {
        std::fs::rename(&login, &kept)?;
    }
    let host = old.join("host-id");
    if host.is_file() && !keys.join("host-id").exists() {
        std::fs::rename(&host, keys.join("host-id"))?;
    }
    let _ = std::fs::remove_file(old.join("chatgpt.json.lock"));
    Ok(())
}

/// `KEY=VALUE` lines, `export` optional, `#` comments, and values optionally
/// in matching quotes. A missing file is empty. One others can read, or a line
/// that is not an assignment, is refused by path and line, never by value.
pub fn read(path: &Path) -> Result<Vec<(String, String)>, String> {
    parse(path, &read_text(path)?)
}

fn read_text(path: &Path) -> Result<String, String> {
    use std::io::Read;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let unreadable =
        |error: std::io::Error| format!("env_file_unreadable: {}: {error}", path.display());
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
        Err(error) => return Err(unreadable(error)),
    };
    let invalid = || {
        format!(
            "env_file_invalid: {} must be a regular file of at most {MAX} bytes",
            path.display()
        )
    };
    let metadata = file.metadata().map_err(unreadable)?;
    if !metadata.is_file() || metadata.len() > MAX {
        return Err(invalid());
    }
    if metadata.permissions().mode() & 0o077 != 0 {
        return Err(format!(
            "env_file_permissions: {} is readable by others; chmod 600 it",
            path.display()
        ));
    }
    let mut text = String::new();
    file.take(MAX + 1)
        .read_to_string(&mut text)
        .map_err(unreadable)?;
    if text.len() as u64 > MAX {
        return Err(invalid());
    }
    Ok(text)
}

fn valid(key: &str) -> bool {
    key.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn parse(path: &Path, text: &str) -> Result<Vec<(String, String)>, String> {
    let mut environment = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
        let Some((key, value)) = line
            .split_once('=')
            .map(|(key, value)| (key.trim_end(), value))
            .filter(|(key, _)| valid(key))
        else {
            return Err(format!(
                "env_file_invalid: {} line {}: expected KEY=VALUE",
                path.display(),
                index + 1
            ));
        };
        let value = value.trim();
        let value = ['"', '\'']
            .iter()
            .find_map(|quote| {
                value
                    .strip_prefix(*quote)
                    .and_then(|inner| inner.strip_suffix(*quote))
            })
            .unwrap_or(value);
        environment.push((key.to_owned(), value.to_owned()));
    }
    Ok(environment)
}

/// Whether `key` is one of Agent's own names, which the file never sets.
pub fn refused(key: &str) -> bool {
    key.get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("AGENT_"))
}

/// What a daemon the CLI starts gets over the CLI's environment: the file's
/// assignments but Agent's own names ([`refused`]), an empty value
/// unsetting its name.
pub fn for_daemon() -> Result<Vec<(String, String)>, String> {
    let Some(file) = path() else {
        return Ok(Vec::new());
    };
    let mut pairs = read(&file)?;
    pairs.retain(|(key, _)| !refused(key));
    Ok(pairs)
}

/// What a program Sonny starts sees as `name`: the file's value over this
/// process's own, as it is applied to them, an empty one unsetting it;
/// this process's own alone for one of Agent's names ([`refused`]).
pub fn var(name: &str) -> Option<String> {
    let kept = path()
        .filter(|_| !refused(name))
        .and_then(|file| read(&file).ok())
        .and_then(|pairs| pairs.into_iter().rev().find(|(key, _)| key == name));
    match kept {
        Some((_, value)) => Some(value),
        None => std::env::var(name).ok(),
    }
    .filter(|value| !value.is_empty())
}

/// Sets each of `pairs` in the file at `path`, made readable only by its
/// owner when it is new: earlier lines naming one of them are dropped,
/// every other line is kept as it was, and the file is replaced whole.
pub fn set(path: &Path, pairs: &[(&str, &str)]) -> Result<(), String> {
    // Lock the directory across the read and rename. Replacing the file
    // changes its inode, so a lock on the file would not serialize edits.
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let failed =
        |error: std::io::Error| format!("env_file_unwritable: {}: {error}", path.display());
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(failed)?;
    let lock = std::fs::File::open(dir).map_err(failed)?;
    lock.lock().map_err(failed)?;
    let text = read_text(path)?;
    parse(path, &text)?;
    let named = |line: &str| {
        let line = line.trim();
        let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
        line.split_once('=')
            .is_some_and(|(key, _)| pairs.iter().any(|(name, _)| *name == key.trim_end()))
    };
    let mut kept: String = text
        .lines()
        .filter(|line| !named(line))
        .flat_map(|line| [line, "\n"])
        .collect();
    for (key, value) in pairs {
        if !valid(key) {
            return Err(String::from("env_file_invalid: invalid variable name"));
        }
        if value.contains(['\n', '\r']) {
            return Err(format!("env_file_invalid: {key} holds a line break"));
        }
        kept.push_str(&format!("{key}={}\n", value.trim()));
    }
    if kept.len() as u64 > MAX {
        return Err(format!(
            "env_file_invalid: {} must be a regular file of at most {MAX} bytes",
            path.display()
        ));
    }
    crate::files::replace_mode(path, kept.as_bytes(), 0o600)
        .map_err(|error| format!("env_file_unwritable: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sign-in saved before it was kept with the keys moves there with
    /// its host id; where both places hold one, the newer stays.
    #[test]
    fn an_old_chatgpt_login_moves_in_with_the_keys() {
        let root = std::env::temp_dir().join(format!("agent-client-login-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let (login, kept) = (root.join("chatgpt.json"), root.join("keys/chatgpt.json"));
        std::fs::write(&login, "old").unwrap();
        std::fs::write(root.join("host-id"), "host").unwrap();
        move_login(&root).unwrap();
        assert!(!login.exists());
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "old");
        assert_eq!(
            std::fs::read_to_string(root.join("keys/host-id")).unwrap(),
            "host"
        );
        // An older sign-in left behind goes; the kept one stays.
        std::fs::write(&login, "stale").unwrap();
        let earlier = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&login)
            .unwrap()
            .set_modified(earlier)
            .unwrap();
        move_login(&root).unwrap();
        assert!(!login.exists());
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "old");
        // A newer one, written by a daemon still running the old place, wins.
        std::fs::write(&login, "newer").unwrap();
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&login)
            .unwrap()
            .set_modified(later)
            .unwrap();
        move_login(&root).unwrap();
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "newer");
        // Nothing to move: nothing changes.
        move_login(&root).unwrap();
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "newer");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_env_file_takes_assignments_and_refuses_anything_else() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("agent-client-env-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("env");
        assert_eq!(read(&file).unwrap(), vec![]);
        std::fs::write(
            &file,
            "# keys\n\nOPENAI_API_KEY=sk-1\nexport ANTHROPIC_API_KEY = \"a b\"\nX='q'\nEMPTY=\nURL=a=b\n",
        )
        .unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let pairs = |list: &[(&str, &str)]| {
            list.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            read(&file).unwrap(),
            pairs(&[
                ("OPENAI_API_KEY", "sk-1"),
                ("ANTHROPIC_API_KEY", "a b"),
                ("X", "q"),
                ("EMPTY", ""),
                ("URL", "a=b"),
            ])
        );
        std::fs::write(&file, "OK=1\nsk-secret\n").unwrap();
        let error = read(&file).unwrap_err();
        assert!(
            error.starts_with("env_file_invalid: ")
                && error.ends_with("line 2: expected KEY=VALUE"),
            "{error}"
        );
        assert!(!error.contains("sk-secret"));
        std::fs::write(&file, "1X=1\n").unwrap();
        assert!(read(&file).is_err());
        std::fs::write(&file, "X=".repeat(40_000)).unwrap();
        assert!(read(&file).unwrap_err().starts_with("env_file_invalid: "));
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert!(read(&file).unwrap_err().starts_with("env_file_invalid: "));
        std::fs::remove_dir(&file).unwrap();
        std::fs::write(&file, "OK=1\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            read(&file)
                .unwrap_err()
                .starts_with("env_file_permissions: ")
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn agent_s_own_names_are_never_taken_from_the_file() {
        for name in ["AGENT_PROVIDER", "agent_bin", "Agent_Store"] {
            assert!(refused(name), "{name}");
        }
        for name in ["AGENT", "AGENTS_KEY", "MY_AGENT_KEY", "OPENAI_API_KEY", ""] {
            assert!(!refused(name), "{name}");
        }
    }

    #[test]
    fn setting_keys_replaces_theirs_and_keeps_every_other_line() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("agent-client-set-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let file = root.join("env");
        set(&file, &[("AGENT_PROVIDER", "bedrock")]).unwrap();
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // The folder it made with the file is its owner's alone too.
        assert_eq!(
            std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o700
        );
        std::fs::write(&file, "# mine\nexport AGENT_MODEL=a/b\nOTHER=1\n").unwrap();
        set(&file, &[("AGENT_MODEL", "c/d"), ("AWS_PROFILE", " dev ")]).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "# mine\nOTHER=1\nAGENT_MODEL=c/d\nAWS_PROFILE=dev\n"
        );
        assert!(set(&file, &[("KEY", "a\nb")]).is_err());
        let before = std::fs::read(&file).unwrap();
        assert!(set(&file, &[("invalid key", "value")]).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), before);
        std::thread::scope(|scope| {
            for key in ["FIRST", "SECOND", "THIRD", "FOURTH"] {
                let file = &file;
                scope.spawn(move || set(file, &[(key, "kept")]).unwrap());
            }
        });
        assert_eq!(
            read(&file)
                .unwrap()
                .iter()
                .filter(|(_, v)| v == "kept")
                .count(),
            4
        );
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            set(&file, &[("KEY", "1")])
                .unwrap_err()
                .starts_with("env_file_permissions: ")
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
