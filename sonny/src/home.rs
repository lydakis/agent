//! The person's home kept off the machine: `~/.agents` (memory, skills,
//! profiles) and `~/.sonny/config.toml`, copied into a git repository,
//! `~/agent-home`, and pushed every ten minutes by Sonny's scheduler,
//! so a machine that dies takes at most that much with it. Keys
//! (`~/.sonny/keys/env`), logins and the daemon's store stay out. The triggers
//! go as a list to read, `triggers.json`: each is tied to an agent of the
//! store, so after a restore each folder's lead sets up again those the
//! person asked for.
//!
//! `sonny setup backup URL` sets it up, and restores a home the repository
//! already holds, which is how a new machine starts; `sonny backup sync`
//! is what the scheduler runs, and `sonny backup status` says how the last one went.
//!
//! Memory is copied without its own `.git`: a commit inside
//! `~/.agents/memory` would make `memory changed` find nothing and skip the
//! nightly cleanup.
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

/// How often the scheduler runs a sync.
pub const EVERY_SECONDS: u32 = 600;
/// Names never copied, at any depth: a repository's own, and what memory
/// keeps out of its history (a lock, read counts, an open cleanup that
/// names a commit the copy does not have).
const SKIP: [&str; 5] = [".git", ".lock", ".reads", ".cleanup", ".DS_Store"];
/// The list of triggers the copy holds, to read: tied to agents of this
/// machine's store, they are set up again by each folder's lead after a
/// restore, never by Sonny.
const AUTOMATIONS: &str = "automations.json";
pub const USAGE: &str = "usage: backup sync | backup status\n       setup backup [URL]";

/// Where the home, its copy and what its syncs did live.
pub struct Places {
    /// The HOME they are under.
    home: PathBuf,
    agents: PathBuf,
    config: PathBuf,
    repo: PathBuf,
    state: PathBuf,
}

impl Places {
    pub fn home() -> Result<Self, String> {
        let home = PathBuf::from(std::env::var_os("HOME").ok_or("set HOME")?);
        Ok(Self {
            home: home.clone(),
            agents: home.join(".agents"),
            config: agent_client::config::home_in(&home).join("config.toml"),
            repo: home.join("agent-home"),
            state: agent_client::config::home_in(&home).join("home.json"),
        })
    }
}

/// `sonny backup ARGS`: one JSON value on stdout, or a typed error on stderr.
pub fn cli(args: &[String]) -> i32 {
    let done = Places::home().and_then(|places| match args {
        [verb] if verb == "sync" => sync(&places, None),
        // Sonny's scheduler's run: git with the login shell's environment,
        // which holds the person's SSH agent and credential helpers.
        [verb, job] if verb == "sync" && job == "--job" => {
            let environment = crate::login::environment();
            sync_job(&places, environment.as_deref())
        }
        [verb] if verb == "status" => Ok(status(&places)),
        _ => Err(format!("usage: {USAGE}")),
    });
    match done {
        Ok(value) => {
            println!("{value}");
            0
        }
        Err(error) => {
            eprintln!("{}", error_json(&error));
            1
        }
    }
}

fn error_json(message: &str) -> Value {
    match message.split_once(": ") {
        Some((code, detail))
            if !code.is_empty() && code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') =>
        {
            json!({"error": code, "detail": detail})
        }
        _ => json!({"error": "backup_failed", "detail": message}),
    }
}

/// Set up for this setup step: a repository with a remote that setup has
/// synced from, as a clone made by hand has not: it has had no home
/// restored and no first sync, and the scheduler won't sync it.
pub fn done(places: &Places) -> bool {
    timed(places) && origin(&places.repo, None).is_some()
}

/// Whether the scheduler runs a sync now: backup is set up here and the
/// last sync is ten minutes old. Read without running git, as the
/// scheduler asks every minute.
pub fn due(places: &Places, now_ms: u128) -> bool {
    timed(places)
        && last(places)
            .and_then(|last| last["at_ms"].as_u64())
            .is_some_and(|at| {
                now_ms.saturating_sub(u128::from(at)) >= u128::from(EVERY_SECONDS) * 1000
            })
}

/// Whether the scheduler keeps the backup: `~/agent-home` is a repository
/// and a sync ran, as setup runs the first after restoring. A clone put
/// there by hand is not set up: a sync from it would push this machine's
/// home over the one it holds, before setup restored it.
fn timed(places: &Places) -> bool {
    agent_client::policy::git_entry(&places.repo) && last(places).is_some()
}

/// What the last sync did, with whether backup is set up.
pub fn status(places: &Places) -> Value {
    let last = last(places);
    json!({
        "set_up": done(places),
        "repo": places.repo,
        "remote": origin(&places.repo, None),
        "last": last,
    })
}

/// `sonny setup backup [URL]`: clone or adopt `~/agent-home`, restore the
/// home it holds when this machine has never synced, set up the scheduler and
/// run the first sync.
pub fn set_up(places: &Places, url: Option<&str>) -> Result<(), String> {
    let url = match url {
        Some(url) => url.to_owned(),
        None => {
            if !crate::setup::interactive() {
                return Err("usage: setup backup URL".into());
            }
            println!(
                "Back up memory, skills, profiles and config.toml to a private git repository.\nKeys in ~/.sonny/keys/env, logins and chat history stay on this machine.\n"
            );
            crate::setup::line(
                "Repository URL (an empty private repository, or one this set up before): ",
            )?
        }
    };
    if url.is_empty() {
        return Err("setup cancelled".into());
    }
    let restored = adopt(places, &url, None)?;
    if restored {
        println!(
            "Restored {} and {} from {url}.",
            crate::tilde(&places.agents.to_string_lossy()),
            crate::tilde(&places.config.to_string_lossy())
        );
    }
    // The first backup before the scheduler, so a machine whose scheduler
    // cannot run is still backed up once.
    let synced = sync(places, None)?;
    if let Err(error) = crate::scheduler::ensure() {
        println!("Backed up once to {url}, but not again on a timer.");
        return Err(error);
    }
    println!(
        "Backing up to {url} every {} minutes{}.",
        EVERY_SECONDS / 60,
        match synced["config_skipped"].as_str() {
            Some(why) => format!(", without config.toml: {why}"),
            None => String::new(),
        }
    );
    Ok(())
}

/// Make `places.repo` a clone of `url`, or check the one there is; then
/// restore what it holds if this machine never synced. Whether it restored.
fn adopt(places: &Places, url: &str, env: Option<&[(OsString, OsString)]>) -> Result<bool, String> {
    if places.repo.exists() {
        match origin(&places.repo, env) {
            Some(had) if had == url => {}
            Some(had) => {
                return Err(format!(
                    "backup_other_repo: {} already backs up to {had}",
                    places.repo.display()
                ));
            }
            None if agent_client::policy::git_entry(&places.repo) => {
                git(&places.repo, &["remote", "add", "origin", url], env)?;
            }
            None => {
                return Err(format!(
                    "backup_not_a_repo: {} is there and is not a git repository",
                    places.repo.display()
                ));
            }
        }
    } else {
        let parent = places.repo.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let name = places
            .repo
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        git(parent, &["clone", "--quiet", url, &name], env)?;
    }
    // Memory is private to the person, and so is its copy.
    private(&places.repo).map_err(|e| e.to_string())?;
    if ever_synced(places) {
        return Ok(false);
    }
    // Only what the remote holds is restored: a first sync that failed
    // part way left this machine's own copy in the clone, which is no
    // backup, and an empty remote holds nothing.
    if !from_remote(&places.repo, env)? {
        return Ok(false);
    }
    let held = places.repo.join("agents");
    let config = places.repo.join("config.toml");
    if held.is_dir() {
        mirror(&held, &places.agents, false, &Default::default())?;
    }
    if config.is_file() {
        if let Some(dir) = places.config.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        if places.config.is_file() && !same(&config, &places.config) {
            let kept = places.config.with_extension("toml.before-restore");
            std::fs::rename(&places.config, &kept).map_err(|e| e.to_string())?;
            println!(
                "Kept this machine's config as {}.",
                crate::tilde(&kept.to_string_lossy())
            );
        }
        std::fs::copy(&config, &places.config).map_err(|e| e.to_string())?;
        private(&places.config).map_err(|e| e.to_string())?;
    }
    let triggers = std::fs::read(places.repo.join(AUTOMATIONS)).ok();
    crate::trigger::restore(&places.home, triggers.as_deref())?;
    if triggers.is_some() {
        println!("Each folder's lead will set up its automations again when you next open it.");
    }
    Ok(held.is_dir() || config.is_file() || triggers.is_some())
}

/// Make the clone at `repo` hold the remote's last commit and nothing
/// else, as it is before a restore. Whether the remote holds a commit.
fn from_remote(repo: &Path, env: Option<&[(OsString, OsString)]>) -> Result<bool, String> {
    git(repo, &["fetch", "--quiet", "origin"], env)?;
    // A clone has `origin/HEAD`; a repository given a remote finds it now.
    // An empty remote has neither.
    let _ = git(repo, &["remote", "set-head", "origin", "--auto"], env);
    let Ok(head) = git(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "refs/remotes/origin/HEAD",
        ],
        env,
    ) else {
        return Ok(false);
    };
    git(repo, &["reset", "--quiet", "--hard", head.trim()], env)?;
    git(repo, &["clean", "--quiet", "-ffdx"], env)?;
    Ok(true)
}

/// Whether a sync from this machine ever went through: a machine that only
/// tried, before setup or while offline, still restores first, so its
/// first real sync does not push its fresh home over the one it backs up.
fn ever_synced(places: &Places) -> bool {
    last(places).is_some_and(|last| last["ok_ms"].is_u64())
}

fn last(places: &Places) -> Option<Value> {
    std::fs::read(&places.state)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
}

/// Copy the home into the repository, commit and push, whole. Nothing to
/// commit and nothing unpushed is a sync too. What the person or setup runs.
pub fn sync(places: &Places, env: Option<&[(OsString, OsString)]>) -> Result<Value, String> {
    sync_as(places, env, false)
}

/// The scheduler's sync every ten minutes: a home that reads as it did
/// when the last sync went through, with its copy as that sync left it, is
/// that sync again, with no file read and no git run, so an idle machine's
/// costs a walk of stats. Once a day it is whole all the same, so what no
/// stamp sees (a hand edit in the copy's files, say) is put right within
/// the day.
pub fn sync_job(places: &Places, env: Option<&[(OsString, OsString)]>) -> Result<Value, String> {
    sync_as(places, env, true)
}

/// How long the scheduler's syncs may go without a whole one.
const WHOLE_EVERY_MS: u128 = 24 * 60 * 60 * 1000;

fn sync_as(
    places: &Places,
    env: Option<&[(OsString, OsString)]>,
    idle_may_skip: bool,
) -> Result<Value, String> {
    // Stamped before anything is read, so a change during the sync is the
    // next one's.
    let home = stamp_home(places);
    let had = last(places);
    let now = now_ms();
    let skip = |home: &u64, had: &Value| {
        idle_may_skip
            && went_through(had)
            && (had["whole_ms"].as_u64())
                .is_some_and(|at| now.saturating_sub(u128::from(at)) < WHOLE_EVERY_MS)
            && had["stamp"] == stamps(home, places)
    };
    let (result, whole) = match (&home, &had) {
        (Some(home), Some(had)) if skip(home, had) => (
            Ok(json!({"committed": false, "commit": had["commit"],
                "config_skipped": had["config_skipped"], "unchanged": true})),
            had["whole_ms"].clone(),
        ),
        _ => (sync_once(places, env), json!(now)),
    };
    let mut record = match &result {
        Ok(done) => done.clone(),
        Err(error) => error_json(error),
    };
    if result.is_ok()
        && let Some(home) = &home
    {
        record["stamp"] = stamps(home, places);
        record["whole_ms"] = whole;
    }
    record["at_ms"] = json!(now);
    record["ok_ms"] = match &result {
        Ok(_) => json!(now),
        // A failed sync keeps when the last one went through.
        Err(_) => last(places).map_or(Value::Null, |last| last["ok_ms"].clone()),
    };
    if let Some(dir) = places.state.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&places.state, format!("{record}\n"));
    result
}

/// Whether the sync `had` went through: one that failed keeps when the
/// last that did went.
fn went_through(had: &Value) -> bool {
    had["ok_ms"].is_u64() && had["ok_ms"] == had["at_ms"]
}

/// What a sync reads, stamped without reading it: each entry of `.agents`
/// it would copy (its kind, size, time and mode, a link's target),
/// `config.toml`, and the list of triggers it would write. None while any
/// of it changed too lately to tell from a change in the same tick, so the
/// sync then is whole, as Git reads a racily clean file again.
fn stamp_home(places: &Places) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    walk_stamps(&places.agents, Path::new(""), &mut hash)?;
    let config = crate::kept::stamp(&places.config);
    if config.is_some_and(|config| !config.settled()) {
        return None;
    }
    config.hash(&mut hash);
    triggers_list(places).ok()?.hash(&mut hash);
    Some(hash.finish())
}

fn walk_stamps(dir: &Path, at: &Path, hash: &mut impl std::hash::Hasher) -> Option<()> {
    use std::hash::Hash;
    use std::os::unix::fs::MetadataExt;
    let Ok(entries) = std::fs::read_dir(dir) else {
        // None there is a home with none; one that cannot be read is no
        // proof of anything.
        return (!dir.exists()).then_some(());
    };
    let settled = std::time::SystemTime::now().checked_sub(std::time::Duration::from_secs(2))?;
    let mut entries: Vec<std::fs::DirEntry> = entries.collect::<Result<_, _>>().ok()?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name();
        if SKIP.iter().any(|skip| name == *skip) {
            continue;
        }
        // Not followed: a link is stamped as a link, with its target.
        let meta = entry.metadata().ok()?;
        let modified = meta.modified().ok()?;
        if modified >= settled {
            return None;
        }
        let path = at.join(&name);
        // The inode's change time too: a copy that keeps its source's time
        // over a file of the same size changes nothing else.
        let changed = (meta.ctime(), meta.ctime_nsec());
        (&path, meta.mode(), meta.len(), modified, changed).hash(hash);
        if meta.file_type().is_symlink() {
            std::fs::read_link(entry.path()).ok()?.hash(hash);
        } else if meta.is_dir() {
            walk_stamps(&entry.path(), &path, hash)?;
        }
    }
    Some(())
}

/// The home's stamp with its copy's, as a sync record keeps them: the
/// copy's index and HEAD, which git changes when anyone adds, commits or
/// moves in it, here or by hand; its own ignore rules, which say what a
/// sync leaves out; and its config, which names where it pushes.
fn stamps(home: &u64, places: &Places) -> Value {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    for file in [
        ".git/index",
        ".git/HEAD",
        ".git/config",
        ".git/info/exclude",
        ".gitignore",
    ] {
        crate::kept::stamp(&places.repo.join(file)).hash(&mut hash);
    }
    json!(format!("{home:016x}-{:016x}", hash.finish()))
}

fn sync_once(places: &Places, env: Option<&[(OsString, OsString)]>) -> Result<Value, String> {
    let repo = &places.repo;
    if origin(repo, env).is_none() {
        return Err("backup_unset: run `sonny setup backup URL` first".into());
    }
    if places.agents.is_dir() {
        let left_out = ignored(repo, "agents", &places.agents, env)?;
        mirror(&places.agents, &repo.join("agents"), true, &left_out)?;
    }
    let mut skipped = None;
    if let Ok(text) = std::fs::read_to_string(&places.config) {
        match secret_in(&text) {
            Some(key) => {
                skipped = Some(format!(
                    "{key} holds a literal secret; move it to ~/.sonny/keys/env"
                ));
            }
            None if !same(&places.config, &repo.join("config.toml")) => {
                std::fs::write(repo.join("config.toml"), text).map_err(|e| e.to_string())?;
            }
            None => {}
        }
    }
    keep_triggers(places)?;
    git(repo, &["add", "--all"], env)?;
    let changed = !git(repo, &["status", "--porcelain"], env)?
        .trim()
        .is_empty();
    if changed {
        let mut args = vec![];
        // A new machine whose git has no identity yet still backs up.
        for (key, stand_in) in [
            ("user.name", "user.name=Sonny"),
            ("user.email", "user.email=sonny@localhost"),
        ] {
            if git(repo, &["config", key], env).is_err() {
                args.extend(["-c", stand_in]);
            }
        }
        args.extend(["commit", "--quiet", "--message", "Back up home"]);
        git(repo, &args, env)?;
    }
    if changed || unpushed(repo, env) {
        git(
            repo,
            &["push", "--quiet", "--set-upstream", "origin", "HEAD"],
            env,
        )?;
    }
    let commit = git(repo, &["rev-parse", "--short", "HEAD"], env).ok();
    Ok(json!({
        "committed": changed,
        "commit": commit.map(|c| c.trim().to_owned()),
        "config_skipped": skipped,
    }))
}

/// The copy's list of triggers made what this HOME's are, written only
/// when it changed, and gone with the last of them.
fn keep_triggers(places: &Places) -> Result<(), String> {
    let held = places.repo.join(AUTOMATIONS);
    let Some(text) = triggers_list(places)? else {
        return match std::fs::remove_file(&held) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
            _ => Ok(()),
        };
    };
    if std::fs::read(&held).ok().as_deref() != Some(text.as_bytes()) {
        std::fs::write(&held, text).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The list of triggers the copy holds, as its file's text; none when
/// there are none.
fn triggers_list(places: &Places) -> Result<Option<String>, String> {
    let mut list = crate::trigger::backed_up(&crate::trigger::Places::under(&places.home));
    // What a restore brought for leads not opened since stays backed up,
    // under any trigger of the same name set up here since.
    for row in crate::trigger::pending_restored(&places.home) {
        if !list.iter().any(|kept| kept["name"] == row["name"]) {
            list.push(row);
        }
    }
    list.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    if list.is_empty() {
        return Ok(None);
    }
    let text = serde_json::to_string_pretty(&list).map_err(|e| e.to_string())? + "\n";
    Ok(Some(text))
}

/// Whether the branch has commits its upstream lacks, or no upstream.
fn unpushed(repo: &Path, env: Option<&[(OsString, OsString)]>) -> bool {
    match git(repo, &["rev-list", "--count", "@{upstream}..HEAD"], env) {
        Ok(count) => count.trim() != "0",
        // No upstream yet, or a branch with no commit: push to set it.
        Err(_) => git(repo, &["rev-parse", "--verify", "--quiet", "HEAD"], env).is_ok(),
    }
}

/// The repository's `origin` URL, if it is one with a remote.
fn origin(repo: &Path, env: Option<&[(OsString, OsString)]>) -> Option<String> {
    if !agent_client::policy::git_entry(repo) {
        return None;
    }
    git(repo, &["remote", "get-url", "origin"], env)
        .ok()
        .map(|url| url.trim().to_owned())
        .filter(|url| !url.is_empty())
}

/// `git -C dir ARGS`, its output, or its error as `backup_git_failed`.
fn git(dir: &Path, args: &[&str], env: Option<&[(OsString, OsString)]>) -> Result<String, String> {
    let (status, out, err) = run_git(dir, args, env, None)?;
    match status == Some(0) {
        true => Ok(String::from_utf8_lossy(&out).into_owned()),
        false => Err(format!(
            "backup_git_failed: git {}: {}",
            args.iter().find(|a| !a.starts_with('-')).unwrap_or(&""),
            err.trim()
        )),
    }
}

/// `git -C dir ARGS` with `input` on its stdin: its exit code, stdout and
/// stderr.
fn run_git(
    dir: &Path,
    args: &[&str],
    env: Option<&[(OsString, OsString)]>,
    input: Option<&[u8]>,
) -> Result<(Option<i32>, Vec<u8>, String), String> {
    use std::io::Write;
    let mut command = std::process::Command::new("git");
    if let Some(env) = env {
        command.env_clear().envs(env.iter().map(|(k, v)| (k, v)));
    }
    for key in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
        command.env_remove(key);
    }
    let mut child = agent_client::process::spawn(
        command
            .arg("-C")
            .arg(dir)
            // The person's own git settings must not sign, run hooks, change
            // line endings or leave files out here, as for memory's history:
            // the backup holds every file byte for byte. Their credentials
            // still push.
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.autocrlf=false",
                "-c",
                "core.excludesFile=/dev/null",
                "-c",
                "core.attributesFile=/dev/null",
            ])
            .args(args)
            .stdin(match input {
                Some(_) => std::process::Stdio::piped(),
                None => std::process::Stdio::null(),
            })
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped()),
    )
    .map_err(|e| format!("backup_git_failed: git: {e}"))?;
    // Written beside the reads: git answers as it reads, and an answer that
    // fills its pipe stops it reading.
    let writer = match (input, child.stdin.take()) {
        (Some(bytes), Some(mut stdin)) => {
            let bytes = bytes.to_owned();
            Some(std::thread::spawn(move || stdin.write_all(&bytes)))
        }
        _ => None,
    };
    let out = child
        .wait_with_output()
        .map_err(|e| format!("backup_git_failed: git: {e}"))?;
    if let Some(writer) = writer {
        match writer.join() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(format!("backup_git_failed: git: {e}")),
            Err(_) => return Err("backup_git_failed: git: its input was not written".into()),
        }
    }
    Ok((
        out.status.code(),
        out.stdout,
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

/// What under `from` the ignore files leave out, as paths relative to
/// `from`, so the copy at `at` (a folder of the repository) never holds it:
/// walked a level at a time, asking git once a level, and never into a
/// folder left out. The rules are the ones coming in: each folder's
/// `.gitignore` is copied from `from` before its level is asked, and what
/// the copy has where `from` now has a folder goes, as the copy would.
fn ignored(
    repo: &Path,
    at: &str,
    from: &Path,
    env: Option<&[(OsString, OsString)]>,
) -> Result<std::collections::HashSet<PathBuf>, String> {
    let mut left_out = std::collections::HashSet::new();
    let mut level = vec![PathBuf::new()];
    let copy = repo.join(at);
    let fail = |e: std::io::Error| format!("backup_copy_failed: {e}");
    while !level.is_empty() {
        let mut asked = Vec::new();
        for dir in &level {
            let (here, there) = (from.join(dir), copy.join(dir));
            if !std::fs::symlink_metadata(&there).is_ok_and(|m| m.is_dir()) {
                let _ = std::fs::remove_file(&there);
            }
            // A copy that is not a plain file (a link, say) goes first, so
            // the rules never land wherever it points.
            let (rules, kept) = (here.join(".gitignore"), there.join(".gitignore"));
            let plain = std::fs::symlink_metadata(&rules).is_ok_and(|m| m.is_file());
            match std::fs::symlink_metadata(&kept) {
                Ok(m) if m.is_dir() => std::fs::remove_dir_all(&kept).map_err(fail)?,
                Ok(m) if !(plain && m.is_file()) => std::fs::remove_file(&kept).map_err(fail)?,
                _ => {}
            }
            if plain {
                std::fs::create_dir_all(&there).map_err(fail)?;
                std::fs::copy(&rules, &kept).map_err(fail)?;
            }
        }
        for dir in &level {
            let Ok(entries) = std::fs::read_dir(from.join(dir)) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                if SKIP.iter().any(|skip| name == *skip) {
                    continue;
                }
                let folder = entry.file_type().is_ok_and(|kind| kind.is_dir());
                asked.push((dir.join(&name), folder));
            }
        }
        if asked.is_empty() {
            break;
        }
        // A folder is asked with its slash, so a pattern only for folders
        // (`monitor/`) matches it. Git judges a path by what the copy has
        // there too, so what changed kind goes first, as the copy would
        // replace it: what is not a folder where the home has one, and a
        // folder where the home has none (else `cache/` would leave out the
        // home's file `cache`). Paths end in NUL, as git then reads and
        // writes them unquoted.
        for (path, folder) in &asked {
            let there = copy.join(path);
            match std::fs::symlink_metadata(&there) {
                Ok(m) if *folder && !m.is_dir() => std::fs::remove_file(&there).map_err(fail)?,
                Ok(m) if !*folder && m.is_dir() => std::fs::remove_dir_all(&there).map_err(fail)?,
                _ => {}
            }
        }
        // Byte for byte: a name that is not UTF-8 is still the name a rule
        // names.
        use std::os::unix::ffi::OsStrExt;
        let full = |path: &Path| {
            let mut bytes = format!("{at}/").into_bytes();
            bytes.extend_from_slice(path.as_os_str().as_bytes());
            bytes
        };
        let mut input = Vec::new();
        for (path, folder) in &asked {
            input.extend(full(path));
            if *folder {
                input.push(b'/');
            }
            input.push(0);
        }
        // Tracked or not: a file the ignore files name now is left out
        // from now on.
        let (status, out, err) = run_git(
            repo,
            &["check-ignore", "--no-index", "--stdin", "-z"],
            env,
            Some(&input),
        )?;
        // 1 is none of them.
        if !matches!(status, Some(0 | 1)) {
            return Err(format!(
                "backup_git_failed: git check-ignore: {}",
                err.trim()
            ));
        }
        let named: std::collections::HashSet<&[u8]> = (out.split(|b| *b == 0))
            .filter(|path| !path.is_empty())
            .map(|path| path.strip_suffix(b"/").unwrap_or(path))
            .collect();
        level = Vec::new();
        for (path, folder) in asked {
            if named.contains(full(&path).as_slice()) {
                left_out.insert(path);
            } else if folder {
                level.push(path);
            }
        }
    }
    Ok(left_out)
}

/// Make `to` hold what `from` holds, leaving out `SKIP` and what `left_out`
/// names (paths relative to `from`); with `delete`, also remove what `from`
/// no longer has or leaves out. Links are copied as links; what is neither
/// a file, a folder nor a link (a socket, a pipe) is no backup's.
fn mirror(
    from: &Path,
    to: &Path,
    delete: bool,
    left_out: &std::collections::HashSet<PathBuf>,
) -> Result<(), String> {
    mirror_at(from, to, delete, Path::new(""), left_out)
}

fn mirror_at(
    from: &Path,
    to: &Path,
    delete: bool,
    at: &Path,
    left_out: &std::collections::HashSet<PathBuf>,
) -> Result<(), String> {
    let fail =
        |path: &Path, e: std::io::Error| format!("backup_copy_failed: {}: {e}", path.display());
    std::fs::create_dir_all(to).map_err(|e| fail(to, e))?;
    private(to).map_err(|e| fail(to, e))?;
    let mut kept = std::collections::HashSet::new();
    for entry in std::fs::read_dir(from).map_err(|e| fail(from, e))? {
        let entry = entry.map_err(|e| fail(from, e))?;
        let name = entry.file_name();
        if SKIP.iter().any(|skip| name == *skip) || left_out.contains(&at.join(&name)) {
            continue;
        }
        let (source, target) = (entry.path(), to.join(&name));
        let kind = entry.file_type().map_err(|e| fail(&source, e))?;
        if kind.is_symlink() {
            let link = std::fs::read_link(&source).map_err(|e| fail(&source, e))?;
            if std::fs::read_link(&target).ok().as_ref() != Some(&link) {
                remove(&target).map_err(|e| fail(&target, e))?;
                std::os::unix::fs::symlink(&link, &target).map_err(|e| fail(&target, e))?;
            }
        } else if kind.is_dir() {
            if std::fs::symlink_metadata(&target).is_ok_and(|m| !m.is_dir()) {
                remove(&target).map_err(|e| fail(&target, e))?;
            }
            mirror_at(&source, &target, delete, &at.join(&name), left_out)?;
        } else if kind.is_file() {
            // A link or folder in its place is replaced even when what it
            // leads to reads the same.
            let file = std::fs::symlink_metadata(&target).is_ok_and(|m| m.is_file());
            if !file {
                remove(&target).map_err(|e| fail(&target, e))?;
            }
            if !file || !same(&source, &target) {
                std::fs::copy(&source, &target).map_err(|e| fail(&target, e))?;
                // Changed now: macOS's copy keeps the source's time, and git
                // takes a file of the same size and time as unchanged.
                let copied = std::fs::File::open(&target).map_err(|e| fail(&target, e))?;
                copied
                    .set_modified(std::time::SystemTime::now())
                    .map_err(|e| fail(&target, e))?;
            }
            own_bits(&source, &target).map_err(|e| fail(&target, e))?;
        } else {
            continue;
        }
        kept.insert(name);
    }
    if delete {
        for entry in std::fs::read_dir(to).map_err(|e| fail(to, e))? {
            let entry = entry.map_err(|e| fail(to, e))?;
            let name = entry.file_name();
            if !kept.contains(&name) && !SKIP.iter().any(|skip| name == *skip) {
                remove(&entry.path()).map_err(|e| fail(&entry.path(), e))?;
            }
        }
    }
    Ok(())
}

/// Only the person may read it, as memory keeps its files: the owner's own
/// bits stay, so a skill's script still runs.
fn private(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)?.permissions().mode();
    if mode & 0o077 != 0 {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & 0o700))?;
    }
    Ok(())
}

/// `target` with `source`'s owner bits and no others, whether or not its
/// bytes changed: a script made executable is executable in the copy.
fn own_bits(source: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(source)?.permissions().mode() & 0o700;
    if std::fs::metadata(target)?.permissions().mode() & 0o777 != mode {
        std::fs::set_permissions(target, std::fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

fn remove(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Two files with the same bytes.
fn same(a: &Path, b: &Path) -> bool {
    match (std::fs::read(a), std::fs::read(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// The first key of `config` that holds a secret itself rather than
/// naming the variable it is in: any MCP server's `http_headers`, a
/// string under a key named like a token, key, secret or password, or
/// such a flag's value in an argument list (`--api-key K`,
/// `--token=K`, `Bearer K`). Config that does not parse is held back
/// too.
fn secret_in(config: &str) -> Option<String> {
    let Ok(value) = toml::from_str::<toml::Table>(config) else {
        return Some("config.toml (it does not parse)".into());
    };
    fn secretish(key: &str) -> bool {
        let key = key.to_ascii_lowercase().replace('-', "_");
        !["_env_var", "_env", "_file", "_path"]
            .iter()
            .any(|end| key.ends_with(end))
            && [
                "token",
                "api_key",
                "apikey",
                "secret",
                "password",
                "passwd",
                "private",
                "credential",
            ]
            .iter()
            .any(|word| key.contains(word))
    }
    // Text that carries a secret whatever its key: an `Authorization`
    // header's value, given whole, or a URL with a password or a token
    // in its query.
    fn carries(text: &str) -> bool {
        let lower = text.to_ascii_lowercase();
        let header = ["bearer ", "basic ", "token "].iter().any(|scheme| {
            (lower.match_indices(scheme)).any(|(at, _)| {
                (at == 0 || !lower.as_bytes()[at - 1].is_ascii_alphanumeric())
                    && lower[at + scheme.len()..].trim().len() >= 8
            })
        });
        let url = url::Url::parse(text).is_ok_and(|url| {
            url.password().is_some_and(|password| !password.is_empty())
                || url
                    .query_pairs()
                    .any(|(key, value)| secretish(&key) && !value.is_empty())
        });
        header || url
    }
    fn walk(table: &toml::Table, path: &str) -> Option<String> {
        for (key, value) in table {
            let here = match path {
                "" => key.clone(),
                _ => format!("{path}.{key}"),
            };
            match value {
                toml::Value::Table(inner) if key == "http_headers" && !inner.is_empty() => {
                    return Some(here);
                }
                toml::Value::Table(inner) => {
                    if let Some(found) = walk(inner, &here) {
                        return Some(found);
                    }
                }
                toml::Value::String(text) if secretish(key) && !text.is_empty() => {
                    return Some(here);
                }
                toml::Value::String(text) if carries(text) => return Some(here),
                toml::Value::Array(items) => {
                    if let Some(found) = in_list(items, &here) {
                        return Some(found);
                    }
                }
                _ => {}
            }
        }
        None
    }
    fn in_list(items: &[toml::Value], path: &str) -> Option<String> {
        let mut flag = false;
        for (at, item) in items.iter().enumerate() {
            let here = format!("{path}[{at}]");
            match item {
                toml::Value::String(text) => {
                    let (name, given) = match text.split_once('=') {
                        Some((name, given)) if name.starts_with('-') => (name, Some(given)),
                        _ => (text.as_str(), None),
                    };
                    let named = name.starts_with('-') && secretish(name.trim_start_matches('-'));
                    let bearer = text.to_ascii_lowercase().starts_with("bearer ") || carries(text);
                    match given {
                        Some(given) if named && !given.is_empty() => return Some(here),
                        _ if bearer || (flag && !text.starts_with('-')) => return Some(here),
                        _ => flag = named && given.is_none(),
                    }
                }
                toml::Value::Table(inner) => {
                    flag = false;
                    if let Some(found) = walk(inner, &here) {
                        return Some(found);
                    }
                }
                toml::Value::Array(inner) => {
                    flag = false;
                    if let Some(found) = in_list(inner, &here) {
                        return Some(found);
                    }
                }
                _ => flag = false,
            }
        }
        None
    }
    walk(&value, "")
}

/// At Sonny's start: the job of its own an earlier Sonny kept let go of,
/// and the scheduler running while the backup is set up.
pub fn at_start() {
    let Ok(places) = Places::home() else {
        return;
    };
    std::thread::spawn(move || {
        if timed(&places)
            && let Err(error) = crate::scheduler::ring()
        {
            eprintln!("{}", error_json(&error));
        }
    });
}

pub(crate) fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sonny-home-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn places(root: &Path) -> Places {
        Places {
            home: root.join("home"),
            agents: root.join("home/.agents"),
            config: root.join("home/.agent/config.toml"),
            repo: root.join("home/agent-home"),
            state: root.join("home/.agent/home.json"),
        }
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn sh(dir: &Path, args: &[&str]) -> String {
        git(dir, args, None).unwrap()
    }

    #[test]
    fn a_mirror_leaves_out_repositories_and_memory_s_own_files_and_drops_what_went() {
        let root = scratch("mirror");
        let (from, to) = (root.join("from"), root.join("to"));
        write(&from.join("memory/a.md"), "a");
        write(&from.join("memory/.git/HEAD"), "ref");
        write(&from.join("memory/.reads"), "{}");
        write(&from.join("memory/.said"), "1");
        write(&from.join("skills/plan/SKILL.md"), "plan");
        std::os::unix::fs::symlink("plan", from.join("skills/link")).unwrap();
        write(&to.join("memory/gone.md"), "old");
        mirror(&from, &to, true, &Default::default()).unwrap();
        assert_eq!(
            std::fs::read_to_string(to.join("memory/a.md")).unwrap(),
            "a"
        );
        assert!(to.join("memory/.said").exists());
        assert!(!to.join("memory/.git").exists());
        assert!(!to.join("memory/.reads").exists());
        assert!(!to.join("memory/gone.md").exists());
        assert_eq!(
            std::fs::read_link(to.join("skills/link")).unwrap(),
            Path::new("plan")
        );
        // A script made executable, its bytes unchanged, is executable in the copy.
        {
            use std::os::unix::fs::PermissionsExt;
            let script = from.join("skills/plan/SKILL.md");
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
            mirror(&from, &to, true, &Default::default()).unwrap();
            let mode = std::fs::metadata(to.join("skills/plan/SKILL.md"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        // A link that became a file with the same bytes is a file in the copy.
        std::fs::remove_file(from.join("skills/link")).unwrap();
        write(&from.join("skills/link"), "plan");
        mirror(&from, &to, true, &Default::default()).unwrap();
        assert!(
            std::fs::symlink_metadata(to.join("skills/link"))
                .unwrap()
                .is_file()
        );
        // A restore adds and overwrites but removes nothing.
        write(&to.join("extra.md"), "x");
        mirror(&from, &to, false, &Default::default()).unwrap();
        assert!(to.join("extra.md").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn config_that_holds_a_secret_itself_is_held_back() {
        assert_eq!(
            secret_in("provider = \"chatgpt\"\n[sonny]\nlead_effort = \"medium\"\n"),
            None
        );
        assert_eq!(
            secret_in(
                "[sonny.mcp_servers.linear]\nurl = \"u\"\nbearer_token_env_var = \"LINEAR_TOKEN\"\n"
            ),
            None
        );
        assert_eq!(
            secret_in("[sonny.mcp_servers.x]\nurl = \"u\"\nhttp_headers = { Authorization = \"Bearer abc\" }\n")
                .as_deref(),
            Some("sonny.mcp_servers.x.http_headers")
        );
        assert_eq!(
            secret_in("[sonny.mcp_servers.y]\ncommand = \"y\"\nenv = { Y_API_KEY = \"k\" }\n")
                .as_deref(),
            Some("sonny.mcp_servers.y.env.Y_API_KEY")
        );
        assert_eq!(
            secret_in(
                "[sonny.mcp_servers.z]\ncommand = \"z\"\nenv = { SSH_PRIVATE_KEY = \"k\" }\n"
            )
            .as_deref(),
            Some("sonny.mcp_servers.z.env.SSH_PRIVATE_KEY")
        );
        let args = |list: &str| {
            secret_in(&format!(
                "[sonny.mcp_servers.a]\ncommand = \"a\"\nargs = {list}\n"
            ))
        };
        assert_eq!(
            args(r#"["--api-key", "k"]"#).as_deref(),
            Some("sonny.mcp_servers.a.args[1]")
        );
        assert_eq!(
            args(r#"["serve", "--token=k"]"#).as_deref(),
            Some("sonny.mcp_servers.a.args[1]")
        );
        assert_eq!(
            args(r#"["--header", "Bearer k"]"#).as_deref(),
            Some("sonny.mcp_servers.a.args[1]")
        );
        assert_eq!(
            args(r#"["--header", "Authorization: Bearer abcdefgh123"]"#).as_deref(),
            Some("sonny.mcp_servers.a.args[1]")
        );
        assert_eq!(
            args(r#"["https://me:hunter22@example.com/mcp"]"#).as_deref(),
            Some("sonny.mcp_servers.a.args[0]")
        );
        assert_eq!(
            args(r#"["https://example.com/mcp?api_key=abc123"]"#).as_deref(),
            Some("sonny.mcp_servers.a.args[0]")
        );
        assert!(
            secret_in("[sonny.mcp_servers.x]\nurl = \"https://me:hunter22@example.com/mcp\"\n")
                .is_some()
        );
        assert_eq!(
            args(r#"["https://example.com/mcp?team=eng", "--port", "3"]"#),
            None
        );
        assert_eq!(args(r#"["--token-file", "/run/t", "--port", "3"]"#), None);
        assert_eq!(args(r#"["--api-key", "--verbose"]"#), None);
        assert_eq!(args(r#"["-y", "@scope/server", "--read-only"]"#), None);
        assert!(secret_in("not = = toml").is_some());
    }

    #[test]
    fn a_sync_pushes_the_home_and_a_new_machine_restores_it() {
        let root = scratch("sync");
        let remote = root.join("remote.git");
        sh(&root, &["init", "--quiet", "--bare", "remote.git"]);
        let url = remote.to_string_lossy().into_owned();
        let first = places(&root.join("one"));
        write(&first.agents.join("memory/fact.md"), "fact");
        write(&first.agents.join("memory/.git/HEAD"), "ref");
        write(&first.config, "provider = \"chatgpt\"\n");
        assert!(
            !adopt(&first, &url, None).unwrap(),
            "an empty repository restores nothing"
        );
        sh(&first.repo, &["config", "user.email", "t@example.com"]);
        sh(&first.repo, &["config", "user.name", "T"]);
        let done = sync(&first, None).unwrap();
        assert_eq!(done["committed"], true);
        assert_eq!(sync(&first, None).unwrap()["committed"], false);
        assert!(first.state.exists());
        let held = sh(&remote, &["ls-tree", "-r", "--name-only", "HEAD"]);
        assert_eq!(
            held.lines().collect::<Vec<_>>(),
            ["agents/memory/fact.md", "config.toml"]
        );

        // Another machine, already set up with its own config.
        let second = places(&root.join("two"));
        write(&second.config, "provider = \"anthropic\"\n");
        assert!(adopt(&second, &url, None).unwrap());
        assert_eq!(
            std::fs::read_to_string(second.agents.join("memory/fact.md")).unwrap(),
            "fact"
        );
        assert_eq!(
            std::fs::read_to_string(&second.config).unwrap(),
            "provider = \"chatgpt\"\n"
        );
        assert!(second.config.with_extension("toml.before-restore").exists());
        // A second repository is refused rather than adopted.
        let other = format!("{url}-other");
        assert!(
            adopt(&second, &other, None)
                .unwrap_err()
                .starts_with("backup_other_repo: ")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_backup_lists_the_triggers_and_a_restore_leaves_them_for_the_leads() {
        let root = scratch("automations");
        let remote = root.join("remote.git");
        sh(&root, &["init", "--quiet", "--bare", "remote.git"]);
        let url = remote.to_string_lossy().into_owned();
        let first = places(&root.join("one"));
        write(&first.agents.join("memory/fact.md"), "fact");
        adopt(&first, &url, None).unwrap();
        sh(&first.repo, &["config", "user.email", "t@example.com"]);
        sh(&first.repo, &["config", "user.name", "T"]);
        let job = first.home.join(".agent/automations/jobs/p.digest.json");
        write(&job, "not a trigger");
        sync(&first, None).unwrap();
        assert!(
            !first.repo.join(AUTOMATIONS).exists(),
            "none that can be read, no list"
        );
        write(&job, &crate::trigger::tests::definition_of("p.digest"));
        sync(&first, None).unwrap();
        let held = std::fs::read_to_string(first.repo.join(AUTOMATIONS)).unwrap();
        assert!(held.contains("\"name\": \"p.digest\""), "{held}");
        assert_eq!(sync(&first, None).unwrap()["committed"], false, "unchanged");

        let second = places(&root.join("two"));
        assert!(adopt(&second, &url, None).unwrap());
        let restored = crate::trigger::restored_in(&second.home, "p").unwrap();
        assert!(restored.note().contains("p.digest"), "{}", restored.note());
        // Its sync before the lead opens keeps what the lead is yet to set
        // up, and once the lead was handed it, only what is set up here.
        sh(&second.repo, &["config", "user.email", "t@example.com"]);
        sh(&second.repo, &["config", "user.name", "T"]);
        // Its own remote, so the first machine's pushes below still go.
        sh(&root, &["init", "--quiet", "--bare", "remote-two.git"]);
        let two = root.join("remote-two.git").to_string_lossy().into_owned();
        sh(&second.repo, &["remote", "set-url", "origin", &two]);
        sync(&second, None).unwrap();
        let kept = std::fs::read_to_string(second.repo.join(AUTOMATIONS)).unwrap();
        assert!(kept.contains("\"name\": \"p.digest\""), "{kept}");
        restored.told();
        sync(&second, None).unwrap();
        assert!(!second.repo.join(AUTOMATIONS).exists());
        // The last one gone, the list goes too.
        std::fs::remove_file(&job).unwrap();
        sync(&first, None).unwrap();
        assert!(!first.repo.join(AUTOMATIONS).exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_person_s_global_ignores_leave_nothing_out() {
        let root = scratch("ignores");
        sh(&root, &["init", "--quiet", "--bare", "remote.git"]);
        write(&root.join("ignore"), "config.toml\n*.md\n");
        write(
            &root.join("gitconfig"),
            &format!(
                "[core]\nexcludesFile = {}\n[user]\nname = T\nemail = t@example.com\n",
                root.join("ignore").display()
            ),
        );
        let mut env: Vec<(OsString, OsString)> = std::env::vars_os()
            .filter(|(key, _)| key != "GIT_CONFIG_GLOBAL")
            .collect();
        env.push(("GIT_CONFIG_GLOBAL".into(), root.join("gitconfig").into()));
        let at = places(&root.join("one"));
        write(&at.agents.join("memory/fact.md"), "fact");
        write(&at.config, "provider = \"chatgpt\"\n");
        adopt(&at, &root.join("remote.git").to_string_lossy(), Some(&env)).unwrap();
        sync(&at, Some(&env)).unwrap();
        let held = sh(
            &root.join("remote.git"),
            &["ls-tree", "-r", "--name-only", "HEAD"],
        );
        assert_eq!(
            held.lines().collect::<Vec<_>>(),
            ["agents/memory/fact.md", "config.toml"]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_config_with_a_secret_is_left_out_while_memory_still_goes() {
        let root = scratch("secret");
        sh(&root, &["init", "--quiet", "--bare", "remote.git"]);
        let at = places(&root.join("one"));
        write(&at.agents.join("memory/fact.md"), "fact");
        write(
            &at.config,
            "[sonny.mcp_servers.x]\nurl = \"u\"\nhttp_headers = { A = \"b\" }\n",
        );
        adopt(&at, &root.join("remote.git").to_string_lossy(), None).unwrap();
        sh(&at.repo, &["config", "user.email", "t@example.com"]);
        sh(&at.repo, &["config", "user.name", "T"]);
        let done = sync(&at, None).unwrap();
        assert!(
            done["config_skipped"]
                .as_str()
                .unwrap()
                .starts_with("sonny.mcp_servers.x.http_headers")
        );
        assert!(!at.repo.join("config.toml").exists());
        assert!(at.repo.join("agents/memory/fact.md").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_machine_whose_syncs_never_went_through_restores_first_and_keeps_memory_private() {
        use std::os::unix::fs::PermissionsExt;
        let root = scratch("tried");
        sh(&root, &["init", "--quiet", "--bare", "remote.git"]);
        let url = root.join("remote.git").to_string_lossy().into_owned();
        let first = places(&root.join("one"));
        write(&first.agents.join("memory/fact.md"), "fact");
        adopt(&first, &url, None).unwrap();
        sh(&first.repo, &["config", "user.email", "t@example.com"]);
        sh(&first.repo, &["config", "user.name", "T"]);
        sync(&first, None).unwrap();

        // A new machine tried a sync before setup, and Sonny wrote its skills.
        let second = places(&root.join("two"));
        assert!(sync(&second, None).is_err());
        write(&second.agents.join("skills/plan/SKILL.md"), "plan");
        assert!(adopt(&second, &url, None).unwrap());
        let fact = second.agents.join("memory/fact.md");
        assert_eq!(std::fs::read_to_string(&fact).unwrap(), "fact");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&fact) & 0o077, 0, "{:o}", mode(&fact));
        assert_eq!(mode(&second.repo) & 0o077, 0);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_backup_of_config_alone_restores_it() {
        let root = scratch("config");
        sh(&root, &["init", "--quiet", "--bare", "remote.git"]);
        let url = root.join("remote.git").to_string_lossy().into_owned();
        let first = places(&root.join("one"));
        write(&first.config, "provider = \"chatgpt\"\n");
        adopt(&first, &url, None).unwrap();
        sh(&first.repo, &["config", "user.email", "t@example.com"]);
        sh(&first.repo, &["config", "user.name", "T"]);
        sync(&first, None).unwrap();
        let second = places(&root.join("two"));
        assert!(adopt(&second, &url, None).unwrap());
        assert_eq!(
            std::fs::read_to_string(&second.config).unwrap(),
            "provider = \"chatgpt\"\n"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_socket_in_the_home_is_left_out_of_the_copy() {
        let root = scratch("socket");
        let (from, to) = (root.join("from"), root.join("to"));
        write(&from.join("memory/a.md"), "a");
        let _listener =
            std::os::unix::net::UnixListener::bind(from.join("memory/daemon.sock")).unwrap();
        mirror(&from, &to, true, &Default::default()).unwrap();
        assert!(to.join("memory/a.md").exists());
        assert!(!to.join("memory/daemon.sock").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn what_the_repository_ignores_is_never_copied_and_a_copy_already_there_goes() {
        let root = scratch("ignored");
        sh(&root, &["init", "--quiet", "--bare", "remote.git"]);
        let at = places(&root.join("one"));
        write(&at.agents.join("memory/fact.md"), "fact");
        write(&at.agents.join("monitor/inbox/mail.json"), "mail");
        write(&at.agents.join("skills/plan/cache.tmp"), "tmp");
        adopt(&at, &root.join("remote.git").to_string_lossy(), None).unwrap();
        sh(&at.repo, &["config", "user.email", "t@example.com"]);
        sh(&at.repo, &["config", "user.name", "T"]);
        sync(&at, None).unwrap();
        assert!(at.repo.join("agents/monitor/inbox/mail.json").exists());
        // The agent that set it up leaves monitor content out.
        write(&at.repo.join(".gitignore"), "agents/monitor/\n*.tmp\n");
        sync(&at, None).unwrap();
        assert!(at.repo.join("agents/memory/fact.md").exists());
        assert!(!at.repo.join("agents/monitor").exists());
        assert!(!at.repo.join("agents/skills/plan/cache.tmp").exists());
        let held = sh(
            &root.join("remote.git"),
            &["ls-tree", "-r", "--name-only", "HEAD"],
        );
        assert_eq!(
            held.lines().collect::<Vec<_>>(),
            [".gitignore", "agents/memory/fact.md"]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_home_s_own_new_ignore_rules_hold_from_the_sync_that_brings_them() {
        let root = scratch("rules");
        sh(&root, &["init", "--quiet", "--bare", "remote.git"]);
        let at = places(&root.join("one"));
        write(&at.agents.join("memory/fact.md"), "fact");
        write(
            &at.agents.join("memory/café.md"),
            "kept until a rule names it",
        );
        std::fs::create_dir_all(at.agents.join("skills")).unwrap();
        std::os::unix::fs::symlink("/nowhere", at.agents.join("skills/plan")).unwrap();
        adopt(&at, &root.join("remote.git").to_string_lossy(), None).unwrap();
        sh(&at.repo, &["config", "user.email", "t@example.com"]);
        sh(&at.repo, &["config", "user.name", "T"]);
        sync(&at, None).unwrap();
        assert!(at.repo.join("agents/memory/café.md").exists());
        // A rule in the home, for a name git would quote, and a link that
        // became a folder.
        write(&at.agents.join("memory/café.md"), "a secret now");
        write(&at.agents.join("memory/.gitignore"), "café.md\n");
        std::fs::remove_file(at.agents.join("skills/plan")).unwrap();
        write(&at.agents.join("skills/plan/SKILL.md"), "plan");
        sync(&at, None).unwrap();
        let held = |what: &str| {
            sh(
                &root.join("remote.git"),
                &["log", "--all", "-p", "--", what],
            )
        };
        assert!(!held("agents/memory/café.md").contains("a secret now"));
        let tree = sh(
            &root.join("remote.git"),
            &["ls-tree", "-r", "--name-only", "-z", "HEAD"],
        );
        assert_eq!(
            tree.split('\0')
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>(),
            [
                "agents/memory/.gitignore",
                "agents/memory/fact.md",
                "agents/skills/plan/SKILL.md"
            ]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_rules_link_that_became_a_file_never_writes_where_it_pointed() {
        let root = scratch("rules-link");
        sh(&root, &["init", "--quiet", "--bare", "remote.git"]);
        let at = places(&root.join("one"));
        let outside = root.join("outside.txt");
        write(&outside, "untouched");
        write(&at.agents.join("memory/fact.md"), "fact");
        std::os::unix::fs::symlink(&outside, at.agents.join("memory/.gitignore")).unwrap();
        adopt(&at, &root.join("remote.git").to_string_lossy(), None).unwrap();
        sh(&at.repo, &["config", "user.email", "t@example.com"]);
        sh(&at.repo, &["config", "user.name", "T"]);
        sync(&at, None).unwrap();
        assert!(
            std::fs::symlink_metadata(at.repo.join("agents/memory/.gitignore"))
                .unwrap()
                .is_symlink()
        );
        // The home's link becomes rules of its own.
        std::fs::remove_file(at.agents.join("memory/.gitignore")).unwrap();
        write(&at.agents.join("memory/.gitignore"), "fact.md\n");
        sync(&at, None).unwrap();
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "untouched");
        assert!(!at.repo.join("agents/memory/fact.md").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_folder_that_became_a_file_is_kept_past_a_rule_for_folders() {
        let root = scratch("folder-file");
        sh(&root, &["init", "--quiet", "--bare", "remote.git"]);
        let at = places(&root.join("one"));
        write(&at.agents.join("cache/old.md"), "old");
        adopt(&at, &root.join("remote.git").to_string_lossy(), None).unwrap();
        sh(&at.repo, &["config", "user.email", "t@example.com"]);
        sh(&at.repo, &["config", "user.name", "T"]);
        sync(&at, None).unwrap();
        assert!(at.repo.join("agents/cache/old.md").exists());
        std::fs::remove_dir_all(at.agents.join("cache")).unwrap();
        write(&at.agents.join("cache"), "a file now");
        write(&at.agents.join(".gitignore"), "cache/\n");
        sync(&at, None).unwrap();
        assert_eq!(
            std::fs::read_to_string(at.repo.join("agents/cache")).unwrap(),
            "a file now"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    // macOS keeps only UTF-8 names, so there is no such name to make.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_that_is_not_utf8_is_checked_as_it_is() {
        use std::os::unix::ffi::OsStrExt;
        let root = scratch("raw-name");
        sh(&root, &["init", "--quiet", "--bare", "remote.git"]);
        let at = places(&root.join("one"));
        let name = std::ffi::OsStr::from_bytes(b"private-\xff.txt");
        write(&at.agents.join(name), "before");
        adopt(&at, &root.join("remote.git").to_string_lossy(), None).unwrap();
        sh(&at.repo, &["config", "user.email", "t@example.com"]);
        sh(&at.repo, &["config", "user.name", "T"]);
        sync(&at, None).unwrap();
        assert!(at.repo.join("agents").join(name).exists());
        write(&at.agents.join(name), "secret");
        write(&at.agents.join(".gitignore"), "private-*\n");
        sync(&at, None).unwrap();
        assert!(!at.repo.join("agents").join(name).exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn many_paths_at_one_level_are_checked_without_a_stall() {
        let root = scratch("many");
        sh(&root, &["init", "--quiet", "--bare", "remote.git"]);
        let at = places(&root.join("one"));
        for n in 0..3000 {
            write(
                &at.agents
                    .join(format!("cache/entry-with-a-long-name-{n:05}.tmp")),
                "",
            );
        }
        write(&at.agents.join("memory/fact.md"), "fact");
        adopt(&at, &root.join("remote.git").to_string_lossy(), None).unwrap();
        write(&at.repo.join(".gitignore"), "*.tmp\n");
        sh(&at.repo, &["config", "user.email", "t@example.com"]);
        sh(&at.repo, &["config", "user.name", "T"]);
        sync(&at, None).unwrap();
        let copied = std::fs::read_dir(at.repo.join("agents/cache")).map_or(0, |d| d.count());
        assert_eq!(copied, 0);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_first_sync_that_failed_part_way_restores_nothing_over_the_home() {
        let root = scratch("partial");
        sh(&root, &["init", "--quiet", "--bare", "remote.git"]);
        let url = root.join("remote.git").to_string_lossy().into_owned();
        let at = places(&root.join("one"));
        write(&at.agents.join("memory/fact.md"), "old");
        assert!(!adopt(&at, &url, None).unwrap());
        // The first sync copied an older home and failed before it pushed.
        mirror(
            &at.agents,
            &at.repo.join("agents"),
            true,
            &Default::default(),
        )
        .unwrap();
        write(&at.agents.join("memory/fact.md"), "new");
        assert!(!adopt(&at, &url, None).unwrap(), "the remote holds nothing");
        assert_eq!(
            std::fs::read_to_string(at.agents.join("memory/fact.md")).unwrap(),
            "new"
        );

        // With a backup there, a half-done copy gives way to what it holds.
        let first = places(&root.join("two"));
        write(&first.agents.join("memory/fact.md"), "backed up");
        adopt(&first, &url, None).unwrap();
        sh(&first.repo, &["config", "user.email", "t@example.com"]);
        sh(&first.repo, &["config", "user.name", "T"]);
        sync(&first, None).unwrap();
        write(&at.repo.join("agents/memory/stray.md"), "stray");
        assert!(adopt(&at, &url, None).unwrap());
        assert_eq!(
            std::fs::read_to_string(at.agents.join("memory/fact.md")).unwrap(),
            "backed up"
        );
        assert!(!at.agents.join("memory/stray.md").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_sync_before_setup_is_backup_unset() {
        let root = scratch("unset");
        let error = sync(&places(&root), None).unwrap_err();
        assert!(error.starts_with("backup_unset: "), "{error}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_clone_made_by_hand_is_not_set_up_until_setup_syncs_it() {
        let root = scratch("hand-clone");
        let places = places(&root);
        std::fs::create_dir_all(&places.repo).unwrap();
        for args in [
            &["init", "-q"][..],
            &[
                "remote",
                "add",
                "origin",
                "https://example.invalid/home.git",
            ],
        ] {
            let ran = agent_client::process::status(
                std::process::Command::new("git")
                    .arg("-C")
                    .arg(&places.repo)
                    .args(args),
            )
            .unwrap();
            assert!(ran.success());
        }
        assert!(!done(&places), "no first sync");
        write(&places.state, "{\"at_ms\": 1000000}");
        assert!(done(&places));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Every file and folder under `dir` as last changed a minute ago,
    /// past the racy window, as a home idle a while is.
    fn settle(dir: &Path) {
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                settle(&entry.path());
            } else if kind.is_file() {
                // Opened to read: git's objects are read-only, and the
                // owner may set a time without writing.
                let opened = std::fs::File::open(entry.path()).unwrap();
                opened.set_modified(past).unwrap();
            }
        }
        let opened = std::fs::File::options().read(true).open(dir).unwrap();
        opened.set_modified(past).unwrap();
    }

    #[test]
    fn an_idle_home_syncs_with_no_git_and_a_change_syncs_whole() {
        let root = scratch("idle");
        let remote = root.join("remote.git");
        sh(&root, &["init", "--quiet", "--bare", "remote.git"]);
        let url = remote.to_string_lossy().into_owned();
        let one = places(&root.join("one"));
        write(&one.agents.join("memory/fact.md"), "fact");
        write(&one.config, "provider = \"chatgpt\"\n");
        adopt(&one, &url, None).unwrap();
        sh(&one.repo, &["config", "user.email", "t@example.com"]);
        sh(&one.repo, &["config", "user.name", "T"]);
        // Just written: no stamp proves nothing changed since, so whole.
        assert_eq!(sync_job(&one, None).unwrap()["committed"], true);
        assert!(last(&one).unwrap()["stamp"].is_null());
        settle(&one.home);
        let whole = sync_job(&one, None).unwrap();
        assert_eq!(whole["unchanged"], Value::Null);
        assert!(last(&one).unwrap()["stamp"].is_string());
        // Nothing changed since: the last sync again, with no git run, as
        // one where no git can be found shows.
        let no_git = [(OsString::from("PATH"), OsString::from("/nonexistent"))];
        let idle = sync_job(&one, Some(&no_git)).unwrap();
        assert_eq!(idle["unchanged"], true);
        assert_eq!(idle["commit"], whole["commit"]);
        // A change in the home, its time set back too, is synced whole.
        write(&one.agents.join("memory/fact.md"), "fact, revised");
        settle(&one.home);
        let changed = sync_job(&one, None).unwrap();
        assert_eq!(changed["committed"], true);
        let held = sh(&remote, &["show", "HEAD:agents/memory/fact.md"]);
        assert_eq!(held, "fact, revised");
        // So is a copy changed by hand.
        settle(&one.home);
        sync_job(&one, None).unwrap();
        assert_eq!(sync_job(&one, None).unwrap()["unchanged"], true);
        sh(&one.repo, &["rm", "--quiet", "--cached", "config.toml"]);
        assert_eq!(sync_job(&one, None).unwrap()["unchanged"], Value::Null);
        // And so are the copy's own ignore rules, changed by hand.
        settle(&one.home);
        sync_job(&one, None).unwrap();
        assert_eq!(sync_job(&one, None).unwrap()["unchanged"], true);
        write(&one.repo.join(".gitignore"), "memory/d0/\n");
        assert_eq!(sync_job(&one, None).unwrap()["unchanged"], Value::Null);
        // And so is a file copied over with its time kept and the same
        // size, which changes only its inode's change time.
        settle(&one.home);
        sync_job(&one, None).unwrap();
        assert_eq!(sync_job(&one, None).unwrap()["unchanged"], true);
        let fact = one.agents.join("memory/fact.md");
        let kept = std::fs::metadata(&fact).unwrap().modified().unwrap();
        std::fs::write(&fact, "FACT, REVISED").unwrap();
        std::fs::File::open(&fact)
            .unwrap()
            .set_modified(kept)
            .unwrap();
        assert_eq!(sync_job(&one, None).unwrap()["committed"], true);
        // And so is a config whose permission was put right, which
        // changes neither its time nor its size.
        settle(&one.home);
        sync_job(&one, None).unwrap();
        assert_eq!(sync_job(&one, None).unwrap()["unchanged"], true);
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&one.config, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(sync_job(&one, None).unwrap()["unchanged"], Value::Null);
        // A file of the copy's own changed by hand, which no stamp sees, is
        // put right by the person's own sync, and by the first of the
        // scheduler's a day after the last whole one.
        settle(&one.home);
        sync_job(&one, None).unwrap();
        let copied = one.repo.join("agents/memory/fact.md");
        std::fs::remove_file(&copied).unwrap();
        assert_eq!(sync_job(&one, None).unwrap()["unchanged"], true);
        assert_eq!(sync(&one, None).unwrap()["unchanged"], Value::Null);
        assert!(copied.exists());
        settle(&one.home);
        sync_job(&one, None).unwrap();
        std::fs::remove_file(&copied).unwrap();
        let mut day_old = last(&one).unwrap();
        day_old["whole_ms"] = json!(now_ms() as u64 - 24 * 60 * 60 * 1000);
        write(&one.state, &day_old.to_string());
        assert_eq!(sync_job(&one, None).unwrap()["unchanged"], Value::Null);
        assert!(copied.exists());
        // And a sync that failed is followed by a whole one.
        settle(&one.home);
        sync_job(&one, None).unwrap();
        let mut failed = last(&one).unwrap();
        failed["ok_ms"] = json!(1);
        write(&one.state, &failed.to_string());
        assert_eq!(sync_job(&one, None).unwrap()["unchanged"], Value::Null);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_sync_is_due_ten_minutes_after_the_last() {
        let root = scratch("due");
        let places = places(&root);
        assert!(!due(&places, 1_000_000), "no repository, no sync");
        std::fs::create_dir_all(places.repo.join(".git")).unwrap();
        assert!(!due(&places, 1_000_000), "an empty .git is no repository");
        std::fs::write(places.repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        assert!(!due(&places, 1_000_000), "a clone setup never synced from");
        write(&places.state, "{\"at_ms\": 1000000}");
        assert!(!due(&places, 1_000_000 + 599_999));
        assert!(due(&places, 1_000_000 + 600_000));
    }
}
