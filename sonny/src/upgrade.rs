//! One-off work an upgrade brings, each retired two releases after it
//! ships. What needs judgment, or reaches what is the person's own (what
//! they wrote in a setting's value or a command, skills they changed,
//! hosts this machine knows), is a step: words in `sonny/upgrades/ID.md`
//! that the upgrade note hands the folder's lead, as release notes hand an
//! operator, with a check in code that says when it is done. What a script
//! does the same everywhere (a rewrite of Sonny's own files, or a key
//! renamed in the person's config, kept only when the file reads as the
//! same settings after) is a migration: code that runs once, through
//! [`once`]. The store's schema is neither; its migrations stay in the
//! daemon for good, since each new store replays them.
//!
//! Neither stays: each names the release it retires at, and a test fails
//! once Sonny's version reaches it, as Chromium's flags fail a test past
//! their expiry milestone. A person who skips more releases than that gets
//! what a new install gets.
use std::path::Path;

/// Something an upgrade asks the folder's lead to do for the person.
pub struct Step {
    /// Its name, as `sonny/upgrades/ID.md` and `~/.sonny/tried` have it.
    pub id: &'static str,
    /// Its file: a first line `Feature: ROW`, naming the row of the feature
    /// register it belongs to by the row's first words, then what to do,
    /// for the agent.
    pub text: &'static str,
    /// Whether it is done, or there is nothing to do: until then it rides
    /// each upgrade's note, once for each Sonny.
    pub done: fn() -> bool,
    /// The release it is deleted in, two after the one it ships in: a test
    /// fails from then on.
    #[cfg_attr(not(test), allow(dead_code))]
    pub retire: &'static str,
}

impl Step {
    /// What it asks, without its first line.
    pub fn body(&self) -> &'static str {
        self.text
            .split_once('\n')
            .map_or("", |(_, rest)| rest)
            .trim()
    }

    /// The register row it belongs to, by the row's first words.
    #[cfg(test)]
    pub fn feature(&self) -> Option<&'static str> {
        let first = self.text.lines().next()?;
        Some(first.strip_prefix("Feature: ")?.trim())
    }
}

/// What this Sonny's upgrade asks agents to do. A new one is a file in
/// `sonny/upgrades` and a row here, named in its feature's history.
pub const STEPS: &[Step] = &[
    // Personal voice profiles were installed one .agent too deep. A profile
    // in either directory can hold the person's edits (0.12.11).
    Step {
        id: "voice-profile-location",
        text: include_str!("../upgrades/voice-profile-location.md"),
        done: || {
            agent_client::config::home()
                .is_none_or(|agent| matches!(agent.join(".agents/voice").try_exists(), Ok(false)))
        },
        retire: "0.14.0",
    },
    // Sonny's home moved from ~/.agent to ~/.sonny; what of the person's
    // own still names the old place is theirs to change (0.13.0).
    Step {
        id: crate::home_move::MOVED,
        text: include_str!("../upgrades/sonny-home.md"),
        done: crate::home_move::nothing_names_old_home,
        retire: "0.15.0",
    },
];

/// Something Sonny does once itself, by [`once`], for as long as it is
/// listed.
pub struct Migration {
    pub id: &'static str,
    /// The release it is deleted in, two after the one it ships in: a test
    /// fails from then on.
    #[cfg_attr(not(test), allow(dead_code))]
    pub retire: &'static str,
}

/// Every migration, through [`once`] or where it is read, so none outlives
/// its release.
pub const MIGRATIONS: &[Migration] = &[
    // Sonny's home moves from ~/.agent, which it shared with agent, to its
    // own ~/.sonny, once, before anything reads it (0.13.0).
    Migration {
        id: crate::home_move::MOVED,
        retire: "0.15.0",
    },
    // Sonny's nightly memory cleanup, an automation before, moves to its
    // own job on the scheduler, keeping its time, model and daemon
    // (0.11.0).
    Migration {
        id: crate::cleanup::MOVED,
        retire: "0.13.0",
    },
    // An automation that started an agent of its own messages the agent
    // it started, and the flags automations no longer take go (0.11.0).
    Migration {
        id: crate::trigger::START_GONE,
        retire: "0.13.0",
    },
    // Every agent Sonny declared its tools on follows Sonny's tool sets
    // instead, keeping exactly the tools it has; the record is beside the
    // store, which `release/store_down.py` clears going back. Retire
    // the tool-sets: preflight and its downgrade filter with this step.
    Migration {
        id: crate::declared::ONTO_SETS,
        retire: "0.15.0",
    },
    // What each agent's history said of its asks before Sonny wrote
    // relations (the person's answers, the agent's closes, the asks
    // taken) is written as relations once a store, by the tool host; the
    // record is beside the store, which `release/store_down.py` clears
    // going back. What reads around it goes with it, saying so: `related`
    // heard by the follows.
    Migration {
        id: crate::asks::RELATED,
        retire: "0.15.0",
    },
    // Every ask a store's relations hold open is flagged so once
    // (`asks::raise_open`), as no relation raised the flag before; the
    // record is beside the store, which `release/store_down.py` clears
    // going back.
    Migration {
        id: crate::asks::FLAGGED,
        retire: "0.15.0",
    },
    // The questions the sky, the store's follow and `/switch` kept read
    // beside a store go, as every surface reads them from the store's
    // relations.
    Migration {
        id: crate::QUESTION_READS_GONE,
        retire: "0.15.0",
    },
    // The person's reactions the windows kept in files are written as
    // relations about their replies once a store, likewise.
    Migration {
        id: crate::reactions::RELATED,
        retire: "0.15.0",
    },
    // Every agent that made another before the tool host had makers
    // follow what they made follows it, once a store, by the tool host;
    // one that is no lead, until it closes, which 0.12.15's step,
    // `maker-follows`, had outlive the close.
    Migration {
        id: crate::tool_host::MAKERS_FOLLOW,
        retire: "0.14.0",
    },
    // Every open agent reads its own secrets and its project's by its
    // `readable` setting once a store, by the tool host, as each agent
    // made since does as it is made.
    Migration {
        id: crate::secrets::READABLE,
        retire: "0.14.0",
    },
    // What each agent's history did to its margin (each `margin` call
    // taken, each note the person took away) is written as relations
    // once a store, by the tool host, ending with `margin::READY` on each
    // agent; the tool host writes an agent's first if it answers that
    // agent's margin before the pass reaches it. What reads around it
    // goes with it: `READY` and `margin::backfill_bot` in `answer`.
    Migration {
        id: crate::margin::BACKFILLED,
        retire: "0.15.0",
    },
];

/// The migrations of Sonny's own files in this HOME, at a window's start
/// and `sonny upgrade`'s, before either starts the daemon or its
/// companions on this build. Once done, each costs a read of its record.
pub fn at_start() {
    if let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) {
        crate::trigger::start_gone(&home);
    }
}

/// Whether `record` says `id` is done.
pub(crate) fn done(record: &Path, id: &str) -> bool {
    lines(record).iter().any(|line| line == id)
}

/// `run` once for each `record`: a file of the ids done, a line each,
/// beside the state they changed (`~/.sonny/migrated`, or one
/// beside a store for what is the store's). What fails, `run` answering
/// false, runs again next time. Whether `id` is done now.
pub fn once(record: &Path, id: &str, run: impl FnOnce() -> bool) -> bool {
    debug_assert!(
        MIGRATIONS.iter().any(|m| m.id == id),
        "{id} is not in upgrade::MIGRATIONS"
    );
    run_once(record, id, run)
}

fn run_once(record: &Path, id: &str, run: impl FnOnce() -> bool) -> bool {
    if done(record, id) {
        return true;
    }
    if !run() {
        return false;
    }
    add(record, &[id.to_owned()]);
    true
}

/// The lines of `path`, none when it is missing.
pub fn lines(path: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines().map(str::to_owned).collect()
}

/// The tool-sets migration's original holdings, between its two walks.
/// Recomputing them after a crash would count newly granted tools as
/// previously held. Not a second marker: the same record replaces this
/// line with ONTO_SETS atomically on completion. Retire with ONTO_SETS.
const HELD: &str = "tool-sets:";

fn read_record(path: &Path) -> Result<Vec<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text.lines().map(str::to_owned).collect()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.to_string()),
    }
}

pub(crate) fn held_tools(
    path: &Path,
) -> Result<Option<std::collections::BTreeSet<String>>, String> {
    let lines = read_record(path)?;
    let mut saved = lines.iter().filter_map(|line| line.strip_prefix(HELD));
    let Some(first) = saved.next() else {
        return Ok(None);
    };
    if saved.next().is_some() {
        return Err("duplicate tool-sets preflight".into());
    }
    let names: std::collections::BTreeSet<String> =
        serde_json::from_str(first).map_err(|e| format!("tool-sets preflight: {e}"))?;
    if names.iter().any(|name| !crate::declared::tool_named(name)) {
        return Err("invalid tool name in tool-sets preflight".into());
    }
    Ok(Some(names))
}

pub(crate) async fn remember_tools(
    path: &Path,
    tools: &std::collections::BTreeSet<String>,
) -> Result<(), String> {
    record_steps(path, vec![format!("{HELD}{}", serde_json::json!(tools))]).await
}

/// The tool host owns the store's record. Its two startup walks can
/// finish together. Serialize the complete read/modify/fsync/replace off
/// the host thread, including a write still finishing after disconnect.
pub(crate) async fn record_steps(path: &Path, steps: Vec<String>) -> Result<(), String> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        static WRITING: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = WRITING.lock().map_err(|e| e.to_string())?;
        let mut all = read_record(&path)?;
        for step in steps {
            if step == crate::declared::ONTO_SETS {
                all.retain(|line| !line.starts_with(HELD));
            } else if step == crate::asks::RELATED {
                // If a previous flags marker survived without its import,
                // reconnect must re-raise even after a crash in between.
                all.retain(|line| line != crate::asks::FLAGGED);
            } else if step.starts_with(HELD)
                && all.iter().any(|line| {
                    line.starts_with(HELD) && line != &step || line == crate::declared::ONTO_SETS
                })
            {
                return Err("tool-sets preflight already recorded".into());
            }
            if !all.contains(&step) {
                all.push(step);
            }
        }
        let text: String = all.iter().map(|line| format!("{line}\n")).collect();
        agent_client::files::replace_mode(&path, text.as_bytes(), 0o644)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Each of `new` among the lines of `path`, written when one is new.
pub fn add(path: &Path, new: &[String]) {
    let mut all = lines(path);
    let before = all.len();
    for line in new {
        if !all.contains(line) {
            all.push(line.clone());
        }
    }
    if all.len() > before {
        let text: String = all.iter().map(|line| format!("{line}\n")).collect();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = agent_client::files::replace_mode(path, text.as_bytes(), 0o644);
    }
}

/// `a.b.c` as numbers, a part that is not one as 0.
#[cfg(test)]
fn version(text: &str) -> [u64; 3] {
    let mut parts = text.split('.').map(|part| part.parse().unwrap_or(0));
    [(); 3].map(|_| parts.next().unwrap_or(0))
}

/// Each step and migration past its release, with what to do about it.
#[cfg(test)]
fn overdue(now: &str, steps: &[Step], migrations: &[Migration]) -> Vec<String> {
    let now = version(now);
    let steps = steps
        .iter()
        .map(|s| (s.id, s.retire, "STEPS and its file in sonny/upgrades"));
    let migrations =
        (migrations.iter()).map(|m| (m.id, m.retire, "MIGRATIONS and the code that runs it"));
    steps
        .chain(migrations)
        .filter(|(_, retire, _)| version(retire) <= now)
        .map(|(id, retire, what)| {
            format!("{id} retires at {retire}: delete it from upgrade::{what}")
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The listing the migrations read keeps only what they read of each
    /// agent, over every page.
    /// A store with no mark beside it closes nothing: the marks' migration
    /// is done with no listing, and a window lists nothing for it alone.
    /// Windows that open together list the agents for the migrations once
    /// between them: one runs them while the others leave them, and none
    /// lists them again once they are done.
    /// The lookout passes events on and does nothing else (AGENTS.md): no
    /// migration runs in it, nor any of the work they do.
    #[test]
    fn the_lookout_runs_no_migration() {
        let files = [
            ("mod.rs", include_str!("lookout/mod.rs")),
            ("sources.rs", include_str!("lookout/sources.rs")),
            ("activity.rs", include_str!("lookout/activity.rs")),
            ("memory.rs", include_str!("lookout/memory.rs")),
            ("pattern.rs", include_str!("lookout/pattern.rs")),
        ];
        let named = ["upgrade::"];
        for (file, text) in files {
            for name in named {
                assert!(!text.contains(name), "lookout/{file} runs {name}");
            }
        }
    }

    /// The store's file migrations run at Sonny's start, once each.
    #[test]
    fn nothing_outlives_its_release() {
        let overdue = overdue(env!("CARGO_PKG_VERSION"), STEPS, MIGRATIONS);
        assert!(overdue.is_empty(), "{}", overdue.join("\n"));
    }

    #[test]
    fn a_release_retires_what_names_it() {
        let step = Step {
            id: "move",
            text: "Feature: Commons\nMove it.",
            done: || true,
            retire: "0.9.0",
        };
        let migration = Migration {
            id: "copy",
            retire: "0.10.0",
        };
        let steps = [step];
        let migrations = [migration];
        assert!(overdue("0.8.3", &steps, &migrations).is_empty());
        assert_eq!(
            overdue("0.9.0", &steps, &migrations),
            ["move retires at 0.9.0: delete it from upgrade::STEPS and its file in sonny/upgrades"]
        );
        assert_eq!(overdue("1.0.0", &steps, &migrations).len(), 2);
        // Ten after nine, not before it.
        assert!(version("0.10.0") > version("0.9.0"));
    }

    #[test]
    fn every_step_names_its_feature_and_says_what_to_do() {
        let features = include_str!("../FEATURES.md");
        let mut ids = std::collections::HashSet::new();
        for step in STEPS {
            assert!(ids.insert(step.id), "{} twice", step.id);
            let feature = step.feature().unwrap_or_else(|| {
                panic!("sonny/upgrades/{}.md starts with `Feature: ROW`", step.id)
            });
            assert!(
                features.contains(&format!("| {feature}")),
                "{}: no feature register row starts with {feature:?}",
                step.id
            );
            assert!(
                features.contains(&format!("upgrade step `{}`", step.id)),
                "{}: its row's history names it as upgrade step `{}`",
                step.id,
                step.id
            );
            assert!(!step.body().is_empty(), "{} says what to do", step.id);
        }
        let mut ids = std::collections::HashSet::new();
        for migration in MIGRATIONS {
            assert!(ids.insert(migration.id), "{} twice", migration.id);
        }
    }

    #[test]
    fn a_migration_runs_once_and_again_after_failing() {
        let dir = std::env::temp_dir().join(format!("sonny-once-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let record = dir.join("migrated");
        let run = |answer: bool| {
            let ran = std::cell::Cell::new(false);
            let done = run_once(&record, "copy", || {
                ran.set(true);
                answer
            });
            (ran.get(), done)
        };
        assert_eq!(run(false), (true, false));
        assert_eq!(run(true), (true, true));
        assert_eq!(run(true), (false, true));
        assert_eq!(lines(&record), ["copy"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
