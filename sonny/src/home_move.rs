//! The one-time move of an install from `~/.agent`, the home Sonny shared
//! with agent before 0.13.0, to Sonny's own `~/.sonny`.
//!
//! The first Sonny to start after the upgrade does it before it reads any
//! setting or starts a daemon; any other waits on a lock on HOME. It stops
//! the daemons on the old home's stores and the scheduler, renames the
//! folder in one step, folds Sonny's own `sonny/` folder up into it, and
//! points what names the old place at the new one: git's links to task
//! worktrees, the paths the stores keep (`agent store rehome`), path values
//! in `config.toml`, the automations' definitions and Sonny's few records
//! that keep a path. Then it starts again what it stopped. There is no copy
//! and no background work: upgrades stop rather than slow down.
//!
//! A marker in the home, `.moving`, moves with the rename and names each
//! step done after it, so a move cut short resumes. A step that fails after
//! the rename undoes the steps done, in reverse, and renames the folder
//! back. Paths in Sonny's own files are rewritten wherever they stand, in
//! a command too; the person's files elsewhere are not: the
//! upgrade step `sonny-home` asks the lead to list them for the person.
use std::path::{Path, PathBuf};

/// The record in Sonny's `migrated` file that this home was moved, which
/// the upgrade step `sonny-home` is asked for after.
pub const MOVED: &str = "sonny-home";

/// The folders of Sonny's that keep each agent's files by its
/// [`crate::reactions::key`], which names its store's path.
const KEYED: [&str; 4] = ["reactions", "answered", "zen", "margin"];

/// The marker's line for a store rehomed, before its path.
const REHOMED: &str = "rehomed ";

/// The marker, in the home being moved: each step done, a line each.
const MARKER: &str = ".moving";

/// Left in the new home for the next window to say once.
const NOTICE: &str = ".moved";

/// The folder of Sonny's own files in the old home, folded into the new.
const SONNY: &str = "sonny";

/// How long a daemon shut down may hold its store's lock.
const STOPPING: std::time::Duration = std::time::Duration::from_secs(2);

/// How long the move waits for automations' fires already running.
const FIRES: std::time::Duration = std::time::Duration::from_secs(180);

/// A (from, to) of paths.
type Pair<'a> = (&'a Path, &'a Path);

/// The detached commands running on a store.
type Detached<'a> = dyn Fn(&Path) -> Result<Vec<String>, String> + 'a;

/// End the processes holding a lock, but this one.
type End<'a> = dyn Fn(&Path) -> Result<(), String> + 'a;

/// Whether the fire of an automation, by its name, waits out a pause.
type Waits<'a> = dyn Fn(&str) -> bool + 'a;

/// The pause held on a store, as who pulled it and why, if one is.
type Paused<'a> = dyn Fn(&Path) -> Result<Option<String>, String> + 'a;

/// `agent store rehome` on a store, for each pair.
type Rehome<'a> = dyn Fn(&Path, &[Pair]) -> Result<(), String> + 'a;

/// What the move does outside the two folders, which tests stand in for:
/// the daemons and the scheduler it stops and starts, and agent's rewrite
/// of a store's paths.
pub(crate) struct Outside<'a> {
    /// Shut down the daemon holding `store`, which listens on `socket`.
    pub stop: &'a dyn Fn(&Path, &Path) -> Result<(), String>,
    /// The detached commands running on `store`, each as `agent ps`
    /// names it.
    pub detached: &'a Detached<'a>,
    /// The pause held on `store`, which the fires on it wait out.
    pub paused: &'a Paused<'a>,
    /// End the processes holding the lock at `path`, but this one.
    pub end: &'a End<'a>,
    /// Start the daemon of `store` on `socket` again.
    pub start: &'a dyn Fn(&Path, &Path) -> Result<(), String>,
    /// Rewrite the paths `store` keeps from under each `from` to under its
    /// `to`, the first pair a path is under.
    pub rehome: &'a Rehome<'a>,
    /// Have the system let go of this HOME's scheduler.
    pub let_go: &'a dyn Fn(),
    /// Have the system stop this HOME's scheduler, its job kept as it is.
    pub hold: &'a dyn Fn(),
    /// Start the scheduler held again as it was: a move refused before
    /// the rename leaves the old home's automations as they were.
    pub put_back: &'a dyn Fn(),
    /// Set the scheduler up again.
    pub schedule: &'a dyn Fn(),
}

/// Move this HOME's install, when it has one to move. A process a daemon
/// started (its companions, its agents' shells, the tool calls they make)
/// never moves it: the move would stop that daemon under it. The scheduler
/// moves it before it fires anything, so it keeps its own job through the
/// move; when the move fails it lets go of that job too, which its system
/// would otherwise start again and again.
pub fn at_start(scheduler: bool) -> Result<(), String> {
    let under_daemon = ["AGENT_COMPANION", "AGENT_BOT_ID"]
        .iter()
        .any(|name| std::env::var_os(name).is_some());
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Ok(());
    };
    if under_daemon {
        return Ok(());
    }
    let outside = Outside {
        stop: &stop,
        detached: &detached,
        paused: &paused,
        end: &end,
        start: &|store, socket| {
            // Started by the system, with none of the login's settings, as
            // an automation's daemon is.
            let login = scheduler || std::env::var_os(crate::scheduler::LOCK_FD).is_some();
            crate::start_daemon(store, socket, login).map_err(|e| e.to_string())?;
            // The companions it brings back may be an older Sonny's, which
            // look for the old home: this one's replace them, as a window's
            // start does.
            crate::add_companions(socket)
        },
        rehome: &rehome,
        let_go: &|| {
            if !scheduler {
                crate::scheduler::let_go_here(&home)
            }
        },
        hold: &|| {
            if !scheduler {
                crate::scheduler::hold_here(&home)
            }
        },
        put_back: &|| {
            if !scheduler {
                crate::scheduler::put_back_here(&home)
            }
        },
        // The scheduler is running already; loading its job again would
        // stop it here. Its file is written for the next login or load,
        // which would find the old home's program gone.
        schedule: &|| match scheduler {
            true => {
                if let Err(error) = crate::scheduler::rewrite_job() {
                    eprintln!("sonny: {error}");
                }
            }
            false => crate::scheduler::at_start(),
        },
    };
    let new = home.join(".sonny");
    let moving = !new.join(NOTICE).exists();
    move_in(&home, &outside, own_fire()).inspect_err(|error| {
        if scheduler {
            // Said before the system stops this process.
            eprintln!("sonny: {error}");
            crate::scheduler::let_go_here(&home);
        }
    })?;
    // The memory skills name the old home's `~/.agent/memory`: written
    // again before an automation's agent reads one, not only when a window
    // opens. Files alone, nothing started: this process is still one
    // thread, as what it does next with its environment needs.
    if moving && new.join(NOTICE).exists() {
        crate::skills::install("memory", include_str!("../skills/memory/SKILL.md"));
        crate::skills::install(
            "memory-cleanup",
            include_str!("../skills/memory-cleanup/SKILL.md"),
        );
    }
    Ok(())
}

/// `args` with each path from before the move where the move put it, and
/// a `--socket` where its store's daemon listens now: a window reopened as
/// it was, or a fire of an automation the move rewrote, by a Sonny from
/// before or by one that ran before the move, still names the old home.
pub fn carried(args: &[String]) -> Option<Vec<String>> {
    carried_in(Path::new(&std::env::var_os("HOME")?), args)
}

/// The daemon `AGENT_STORE` and `AGENT_SOCKET` name, as [`carried`] has
/// a `--store` and `--socket`: what an automation gives its command.
pub fn carried_environment() -> Vec<(&'static str, String)> {
    let given = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
    match (std::env::var_os("HOME"), given("AGENT_STORE")) {
        (Some(home), Some(store)) => environment_in(Path::new(&home), store, given("AGENT_SOCKET")),
        _ => Vec::new(),
    }
}

/// [`carried_environment`], for `home`.
fn environment_in(
    home: &Path,
    store: String,
    socket: Option<String>,
) -> Vec<(&'static str, String)> {
    let mut args = vec![String::new(), "--store".into(), store];
    args.extend(
        socket
            .into_iter()
            .flat_map(|socket| ["--socket".into(), socket]),
    );
    let moved = carried_in(home, &args).unwrap_or_default();
    ["AGENT_STORE", "AGENT_SOCKET"]
        .into_iter()
        .zip(moved.into_iter().skip(2).step_by(2))
        .collect()
}

/// [`carried`], for `home`.
fn carried_in(home: &Path, args: &[String]) -> Option<Vec<String>> {
    let pairs = Homes::of(home).pairs;
    let moved = |path: &Path| relocated(path, &pairs).filter(|to| !path.exists() && to.exists());
    let mut carried = args.to_vec();
    let (mut store, mut socket) = (None, None);
    for (at, flag) in args.iter().enumerate() {
        let Some(path) = args.get(at + 1).map(Path::new) else {
            break;
        };
        match flag.as_str() {
            "--socket" => socket = Some(at + 1),
            flag if PATH_FLAGS.contains(&flag) || HANDED.contains(&flag) => {
                if let Some(to) = moved(path) {
                    carried[at + 1] = to.to_string_lossy().into_owned();
                    if flag == "--store" {
                        store = Some(path);
                    }
                }
            }
            _ => {}
        }
    }
    if let (Some(store), Some(at)) = (store, socket) {
        let to = moved_socket(store, Path::new(&args[at]), &pairs)?;
        carried[at] = to.to_string_lossy().into_owned();
    }
    (carried != args).then_some(carried)
}

/// What a window says once after the move, the first to ask.
pub fn notice() -> Option<String> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let told = home.join(".sonny").join(NOTICE);
    let taken = told.with_extension(format!("{}", std::process::id()));
    std::fs::rename(&told, &taken).ok()?;
    let _ = std::fs::remove_file(taken);
    Some("Sonny's home moved from ~/.agent to ~/.sonny".to_owned())
}

/// The shell startup files the upgrade step `sonny-home` looks through.
const STARTUP: [&str; 7] = [
    ".zshrc",
    ".zprofile",
    ".zshenv",
    ".bashrc",
    ".bash_profile",
    ".profile",
    ".config/fish/config.fish",
];

/// Whether the upgrade step `sonny-home` is done: nothing was moved here,
/// or none of the person's shell startup files names the old home.
pub fn nothing_names_old_home() -> bool {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return true;
    };
    let homes = Homes::of(&home);
    !crate::upgrade::done(&homes.new.join("migrated"), MOVED)
        || STARTUP.iter().all(|file| {
            std::fs::read_to_string(home.join(file)).map_or(true, |text| {
                relocated_text(&text, &homes.pairs) == text
                    && !["$HOME/.agent", "${HOME}/.agent"]
                        .iter()
                        .any(|old| text.contains(old))
            })
        })
}

/// The two homes of the HOME `home`, by its path and its real path when
/// they differ: the paths kept by what the move rewrites may name either.
struct Homes {
    old: PathBuf,
    new: PathBuf,
    /// The two homes, (old, new), as the kept paths may name them: by
    /// HOME's path, its real path, and `~/`.
    roots: Vec<(String, String)>,
    /// Each (from, to) the move rewrites, the narrowest first: what was in
    /// Sonny's own folder goes where [`fold`] puts it.
    pairs: Vec<(String, String)>,
}

impl Homes {
    fn of(home: &Path) -> Self {
        let mut roots = Vec::new();
        let real = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_owned());
        for home in [home, real.as_path()] {
            let root = (
                home.join(".agent").to_string_lossy().into_owned(),
                home.join(".sonny").to_string_lossy().into_owned(),
            );
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
        roots.push(("~/.agent".into(), "~/.sonny".into()));
        let pairs = (roots.iter())
            .flat_map(|(old, new)| {
                [
                    (
                        format!("{old}/{SONNY}/links"),
                        format!("{new}/{}", folded("links")),
                    ),
                    (format!("{old}/{SONNY}"), new.clone()),
                    (old.clone(), new.clone()),
                ]
            })
            .collect();
        Self {
            old: home.join(".agent"),
            new: home.join(".sonny"),
            roots,
            pairs,
        }
    }

    /// The pairs the other way, to undo: each name [`fold`] moved, as the
    /// marker has them, back into Sonny's own folder.
    fn back(&self, marker: &Path) -> Vec<(String, String)> {
        let names: Vec<String> = (crate::upgrade::lines(marker).into_iter())
            .filter_map(|line| Some(line.strip_prefix("folded ")?.to_owned()))
            .collect();
        (self.roots.iter())
            .flat_map(|(old, new)| {
                (names.iter())
                    .map(move |name| {
                        (
                            format!("{new}/{}", folded(name)),
                            format!("{old}/{SONNY}/{name}"),
                        )
                    })
                    .chain([(new.clone(), old.clone())])
            })
            .collect()
    }

    /// The absolute pairs, as paths.
    fn paths(pairs: &[(String, String)]) -> impl Iterator<Item = (&Path, &Path)> {
        (pairs.iter())
            .filter(|(from, _)| from.starts_with('/'))
            .map(|(from, to)| (Path::new(from.as_str()), Path::new(to.as_str())))
    }
}

/// What a start finds.
#[derive(Debug, PartialEq)]
enum Found {
    /// Nothing of Sonny's in `~/.agent`, or a move done.
    Nothing,
    /// An install to move.
    Move,
    /// A move cut short after its rename.
    Resume,
}

pub(crate) fn move_in(
    home: &Path,
    outside: &Outside,
    mine: Option<(u64, u64)>,
) -> Result<(), String> {
    let homes = Homes::of(home);
    // Once moved, what every start pays: two lookups.
    if std::fs::symlink_metadata(&homes.old).is_err() && !homes.new.join(MARKER).exists() {
        return Ok(());
    }
    // Opened as a folder: no file is left in HOME.
    let lock = std::fs::File::open(home).map_err(|e| format!("{}: {e}", home.display()))?;
    lock.lock()
        .map_err(|e| format!("{}: {e}", home.display()))?;
    // A move refused before anything changed leaves the automations
    // running on the home as it is. Once the move has begun they stop
    // until a start finishes it: none could run on a home half moved.
    found(home, &homes).and_then(|found| match found {
        Found::Nothing => Ok(()),
        Found::Resume => {
            finish(&homes, outside, &[]).inspect_err(|_| (outside.let_go)())?;
            // What it stopped before it was cut short is started by
            // whatever needs it; the scheduler is this start's to bring back.
            (outside.schedule)();
            Ok(())
        }
        Found::Move => move_now(&homes, outside, mine),
    })
}

fn found(home: &Path, homes: &Homes) -> Result<Found, String> {
    if homes.new.join(MARKER).exists() {
        return Ok(Found::Resume);
    }
    let Ok(old) = std::fs::symlink_metadata(&homes.old) else {
        return Ok(Found::Nothing);
    };
    if !sonnys(&homes.old) {
        return Ok(Found::Nothing);
    }
    let both = || {
        format!(
            "Sonny's home moves from {} to {}, and both are there; keep the one you use, move \
             the other away, and start Sonny again",
            homes.old.display(),
            homes.new.display()
        )
    };
    if std::fs::symlink_metadata(&homes.new).is_ok() {
        return Err(both());
    }
    if old.file_type().is_symlink() {
        return Err(format!(
            "Sonny's home moves from {} to {} by one rename, and {} is a link; put the folder \
             it names in the link's place, on the disk of {}, and start Sonny again",
            homes.old.display(),
            homes.new.display(),
            homes.old.display(),
            home.display()
        ));
    }
    use std::os::unix::fs::MetadataExt;
    let disk = std::fs::metadata(home).map_err(|e| format!("{}: {e}", home.display()))?;
    if old.dev() != disk.dev() {
        return Err(format!(
            "Sonny's home moves from {} to {} by one rename, and {} is on another disk than {}; \
             bring it to that disk, where it is now, and start Sonny again",
            homes.old.display(),
            homes.new.display(),
            homes.old.display(),
            home.display()
        ));
    }
    Ok(Found::Move)
}

/// Whether `old` holds anything of Sonny's: its folder, automations, or
/// its table in the settings. One without is a standalone agent's. Its
/// folder's `programs` alone is not: a daemon of an earlier release makes
/// it to wall it off, and a Sonny of one still open installs there again
/// what any Sonny installs anew.
fn sonnys(old: &Path) -> bool {
    std::fs::read_dir(old.join(SONNY))
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| entry.file_name() != "programs")
        || old.join("automations").is_dir()
        || std::fs::read_to_string(old.join("config.toml"))
            .ok()
            .and_then(|text| text.parse::<toml::Table>().ok())
            .is_some_and(|table| table.contains_key("sonny"))
}

/// Stop what runs on the old home, rename it, and finish. On a failure
/// the daemons it stopped stay stopped, for whatever needs one to start:
/// the next start tries again, and the error says what it waits for.
fn move_now(homes: &Homes, outside: &Outside, mine: Option<(u64, u64)>) -> Result<(), String> {
    let listed = daemons(&homes.old);
    let not_moved = |why: String| {
        format!(
            "Sonny's home was not moved to {}: {why}",
            homes.new.display()
        )
    };
    // A daemon of an earlier release elsewhere reads the old list of
    // daemons to keep the others' stores from its sandbox, and would find
    // none once it moved. Asked of first, so nothing is stopped for it.
    // In the home by either spelling of it: a daemon names its store by
    // its real path.
    let within = |store: &Path| relocated(store, &homes.pairs).is_some();
    let running =
        |inside: bool| (listed.iter()).find(|(store, _)| within(store) == inside && held(store));
    let still = |store: &Path| {
        not_moved(format!(
            "a daemon still runs on {}; shut it down (agent shutdown --store {}) and start \
             Sonny again",
            store.display(),
            store.display()
        ))
    };
    if let Some((store, _)) = running(false) {
        return Err(still(store));
    }
    // A detached command outlives its daemon, walled off by the old
    // paths alone: it would reach the daemon started again at the new.
    for (store, _) in &listed {
        if within(store) && held(store) {
            let detached = (outside.detached)(store).map_err(&not_moved)?;
            if let Some(first) = detached.first() {
                return Err(not_moved(format!(
                    "{} detached command{} still run{} on {} ({first}); stop {} (agent ps --store \
                     {} lists them, agent stop ends one) and start Sonny again",
                    detached.len(),
                    if detached.len() == 1 { "" } else { "s" },
                    if detached.len() == 1 { "s" } else { "" },
                    store.display(),
                    if detached.len() == 1 { "it" } else { "them" },
                    store.display()
                )));
            }
        }
    }
    // No fire starts from here, and the fires running end before their
    // daemons stop: one stopped under a fire would be started again by
    // it. Until the rename, a refusal sets the automations up again.
    (outside.hold)();
    let refused = |why: String| {
        (outside.put_back)();
        not_moved(why)
    };
    // A paused daemon holds every fire on it until a person resumes it,
    // which the move would wait out in vain. Those fires have sent
    // nothing: each ends and is asked for again, so it goes from the new
    // home, where the pause, kept in the store, holds it as before. A fire
    // on a daemon not paused is waited for.
    let mut paused = Vec::new();
    for (store, socket) in &listed {
        if within(store) && held(store) && (outside.paused)(store).map_err(&refused)?.is_some() {
            paused.push((same(store), same(socket)));
        }
    }
    let waits = |name: &str| {
        let (store, socket) = target(&homes.old, name);
        (paused.iter()).any(|(s, k)| store.as_ref() == Some(s) || socket.as_ref() == Some(k))
    };
    let end = (!paused.is_empty()).then_some((&waits as &Waits, outside.end));
    let mut ended = Vec::new();
    let drained = fires(&homes.old, mine, end, &mut ended);
    // Asked for again whatever came of the rest: a fire ended stays ended,
    // and the scheduler put back would not run its time again.
    let automations = homes.old.join("automations");
    let places = crate::trigger::Places {
        jobs: automations.join("jobs"),
        state: automations,
    };
    let asked = (ended.iter()).try_for_each(|name| crate::trigger::ask_after_move(&places, name));
    drained.and(asked).map_err(&refused)?;
    let mut stopped = Vec::new();
    for (store, socket) in &listed {
        if within(store) && held(store) {
            (outside.stop)(store, socket).map_err(|e| {
                refused(format!(
                    "shutting down the daemon on {} failed ({e}); shut it down (agent shutdown \
                     --store {}) and start Sonny again",
                    store.display(),
                    store.display()
                ))
            })?;
            stopped.push((store, socket));
        }
    }
    // A daemon lets go of its lock as its process ends, a moment after it
    // said it shut down; so does a process forked meanwhile, until it runs
    // what it started.
    let gone = std::time::Instant::now() + STOPPING;
    while running(true).is_some() && std::time::Instant::now() < gone {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    if let Some((store, _)) = running(true) {
        (outside.put_back)();
        return Err(still(store));
    }
    let marker = homes.old.join(MARKER);
    std::fs::write(&marker, "")
        .map_err(|e| not_moved(format!("{}: {e}; start Sonny again", marker.display())))?;
    std::fs::rename(&homes.old, &homes.new).map_err(|e| {
        let _ = std::fs::remove_file(&marker);
        not_moved(format!(
            "renaming {}: {e}; start Sonny again",
            homes.old.display()
        ))
    })?;
    finish(homes, outside, &listed)?;
    // What it stopped starts again where it is now, on its socket.
    for (store, socket) in stopped {
        if let Some(moved) = relocated(store, &homes.pairs)
            && let Some(socket) = moved_socket(store, socket, &homes.pairs)
        {
            let _ = (outside.start)(&moved, &socket);
        }
    }
    (outside.schedule)();
    Ok(())
}

/// Every step after the rename not done yet, each recorded in the marker
/// as it is done; on a failure, those done undone and the folder renamed
/// back. `listed` names the daemons' stores as the old list had them,
/// read again from the moved list on a resume.
fn finish(homes: &Homes, outside: &Outside, listed: &[(PathBuf, PathBuf)]) -> Result<(), String> {
    let marker = homes.new.join(MARKER);
    let listed = match listed.is_empty() {
        true => daemons(&homes.new),
        false => listed.to_owned(),
    };
    // Where each store is once moved; one in Sonny's own folder is there
    // only once it is folded.
    let mut stores: Vec<PathBuf> = (listed.iter())
        .map(|(store, _)| relocated(store, &homes.pairs).unwrap_or_else(|| store.clone()))
        .collect();
    stores.sort();
    stores.dedup();
    // The stores in the home, by their place in it: what the reactions'
    // files are named by.
    let inside: Vec<PathBuf> = (stores.iter())
        .filter_map(|store| {
            let within = |(_, new): &(String, String)| store.strip_prefix(new).ok();
            Some(homes.roots.iter().find_map(within)?.to_owned())
        })
        .collect();
    let steps: [Step; 6] = [
        ("fold", "folding sonny/ into it", &|_| {
            fold(&homes.new, &marker)
        }),
        (
            "worktrees",
            "repairing the task worktrees' git links",
            &|pairs| repair(&homes.new.join("worktrees"), pairs),
        ),
        // Each store recorded as it is done: one is a long rewrite, done
        // once, and undone alone.
        ("stores", "rewriting the paths the stores keep", &|pairs| {
            let done = crate::upgrade::lines(&marker);
            for store in stores.iter().filter(|store| store.exists()) {
                let line = format!("{REHOMED}{}", store.display());
                if !done.contains(&line) {
                    (outside.rehome)(store, &Homes::paths(pairs).collect::<Vec<_>>())?;
                    crate::upgrade::add(&marker, &[line]);
                }
            }
            Ok(())
        }),
        ("config", "rewriting the paths in config.toml", &|pairs| {
            config(&homes.new.join("config.toml"), pairs)
        }),
        ("automations", "rewriting the automations", &|pairs| {
            automations(&homes.new.join("automations/jobs"), pairs)
        }),
        ("records", "rewriting Sonny's records", &|pairs| {
            records(&homes.new, &inside, pairs)
        }),
    ];
    let done = crate::upgrade::lines(&marker);
    for (at, (name, words, step)) in steps.iter().enumerate() {
        if done.iter().any(|line| line == name) {
            continue;
        }
        if let Err(error) = step(&homes.pairs) {
            // The failing step too: what it did before it failed is undone,
            // and each step undone where it did nothing changes nothing.
            return Err(match undo(homes, outside, &steps[..=at]) {
                Ok(()) => format!(
                    "Sonny's home was not moved to {}: {words} failed ({error}), and all is \
                     back in {}; fix that and start Sonny again",
                    homes.new.display(),
                    homes.old.display()
                ),
                Err(undone) => format!(
                    "Sonny's home was moved to {}, but {words} failed ({error}) and moving it \
                     back failed too ({undone}); start Sonny again to finish the move",
                    homes.new.display()
                ),
            });
        }
        crate::upgrade::add(&marker, &[(*name).to_owned()]);
    }
    let _ = std::fs::write(homes.new.join(NOTICE), "");
    crate::upgrade::add(&homes.new.join("migrated"), &[MOVED.to_owned()]);
    std::fs::remove_file(&marker).map_err(|e| format!("{}: {e}", marker.display()))
}

/// A step after the rename: its name in the marker, what it does in the
/// person's words, and the step itself, given the (from, to) of the paths.
type Step<'a> = (
    &'a str,
    &'a str,
    &'a dyn Fn(&[(String, String)]) -> Result<(), String>,
);

/// `steps` undone, newest first, and the folder renamed back: worktrees
/// repaired once they are back where git last knew them.
fn undo(homes: &Homes, outside: &Outside, steps: &[Step]) -> Result<(), String> {
    let marker = homes.new.join(MARKER);
    let back = homes.back(&marker);
    // The marker says what is still done as each is undone: a step's line
    // goes first, as doing it again is harmless, and a store's or a
    // folded name's once it is back. An undo cut short resumes forward.
    for (name, _, step) in steps.iter().rev() {
        forget(&marker, name);
        match *name {
            "fold" => unfold(&homes.new, &marker)?,
            "worktrees" => {}
            "stores" => {
                let back: Vec<_> = Homes::paths(&back).collect();
                for line in crate::upgrade::lines(&marker) {
                    if let Some(store) = line.strip_prefix(REHOMED) {
                        (outside.rehome)(Path::new(store), &back)?;
                        forget(&marker, &line);
                    }
                }
            }
            _ => step(&back)?,
        }
    }
    std::fs::rename(&homes.new, &homes.old)
        .map_err(|e| format!("{} to {}: {e}", homes.new.display(), homes.old.display()))?;
    if steps.iter().any(|(name, _, _)| *name == "worktrees") {
        repair(&homes.old.join("worktrees"), &back)?;
    }
    let _ = std::fs::remove_file(homes.old.join(MARKER));
    Ok(())
}

/// Where the daemon of `store`, which listened on `socket`, listens once
/// moved: its new store's own socket when `socket` was the old's, else
/// `socket`, moved with the home when it was in it.
fn moved_socket(store: &Path, socket: &Path, pairs: &[(String, String)]) -> Option<PathBuf> {
    let default = |store: &Path| agent_client::socket::default_socket(store).ok();
    match default(store).is_some_and(|own| own == socket) {
        true => default(&relocated(store, pairs)?),
        false => Some(relocated(socket, pairs).unwrap_or_else(|| socket.to_owned())),
    }
}

/// `path` under the `to` of the pair whose `from` it is at or under.
fn relocated(path: &Path, pairs: &[(String, String)]) -> Option<PathBuf> {
    Homes::paths(pairs).find_map(|(from, to)| Some(to.join(path.strip_prefix(from).ok()?)))
}

/// `text` with every path at or under a `from` of `pairs` under its `to`:
/// a `from` counts only as a whole path, not the start of a longer name.
fn relocated_text(text: &str, pairs: &[(String, String)]) -> String {
    let name = |c: char| c.is_alphanumeric() || matches!(c, '.' | '_' | '-');
    let mut text = text.to_owned();
    for (from, to) in pairs {
        let mut out = String::with_capacity(text.len());
        let mut rest = text.as_str();
        while let Some(at) = rest.find(from.as_str()) {
            out.push_str(&rest[..at]);
            let before = out.chars().last();
            let after = rest[at + from.len()..].chars().next();
            let whole = !before.is_some_and(|c| name(c) || c == '/') && !after.is_some_and(name);
            out.push_str(if whole { to } else { from });
            rest = &rest[at + from.len()..];
        }
        out.push_str(rest);
        text = out;
    }
    text
}

/// Each daemon the home's list of daemons names, as a release before
/// 0.13.0 kept it, and each of the person's list whose store is in the
/// home (one an upgrade started there already), by its store and socket;
/// and the home's own store's when it has one and is not listed.
fn daemons(home: &Path) -> Vec<(PathBuf, PathBuf)> {
    let real = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_owned());
    let lists = [(home.join("run/daemons"), false)]
        .into_iter()
        .chain(agent_client::config::daemons().map(|list| (list, true)));
    let mut listed: Vec<(PathBuf, PathBuf)> = lists
        .flat_map(|(list, shared)| {
            let entries = std::fs::read_dir(list).into_iter().flatten().flatten();
            entries.map(move |entry| (entry.path(), shared))
        })
        .filter(|(path, _)| path.extension().is_some_and(|e| e == "json"))
        .filter_map(|(path, shared)| {
            let known: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
            let store = PathBuf::from(known["store"].as_str()?);
            if shared && !(store.starts_with(home) || store.starts_with(&real)) {
                return None;
            }
            let socket = match known["socket"].as_str() {
                Some(socket) => PathBuf::from(socket),
                None => agent_client::socket::default_socket(&store).ok()?,
            };
            Some((store, socket))
        })
        .collect();
    let own = home.join("state.sqlite");
    // Only when not listed: a listed one keeps the socket it was given.
    if let Ok(store) = agent_client::socket::canonical_store(&own)
        && own.exists()
        && !listed.iter().any(|(listed, _)| *listed == store)
        && let Ok(socket) = agent_client::socket::default_socket(&store)
    {
        listed.push((store, socket));
    }
    listed.sort();
    listed.dedup_by(|a, b| a.0 == b.0);
    listed
}

/// Whether a daemon holds `store`: the lock each takes beside it.
fn held(store: &Path) -> bool {
    let mut lock = store.as_os_str().to_owned();
    lock.push(".owner-lock");
    std::fs::File::open(lock).is_ok_and(|file| {
        matches!(
            file.try_lock_shared(),
            Err(std::fs::TryLockError::WouldBlock)
        )
    })
}

/// The lock of the automation whose fire this process is, by its file's
/// device and inode, which the move does not wait on.
fn own_fire() -> Option<(u64, u64)> {
    fire_lock(
        std::env::var(crate::scheduler::LOCK_FD)
            .ok()?
            .parse()
            .ok()?,
    )
}

/// [`own_fire`] of the descriptor `fd`.
fn fire_lock(fd: i32) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: the descriptor is only looked at, through a File that is
    // never dropped, so it stays this process's.
    let file = std::mem::ManuallyDrop::new(unsafe {
        <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(fd)
    });
    let meta = file.metadata().ok()?;
    // Kept from what the move starts, a daemon above all, which would
    // hold the automation's lock for as long as it runs.
    // SAFETY: a flag set on a descriptor this process has.
    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    Some((meta.dev(), meta.ino()))
}

/// Wait for the automations' fires running now to end, but this one's:
/// each holds its lock until it does.
fn fires(
    old: &Path,
    mine: Option<(u64, u64)>,
    end: Option<(&Waits, &End)>,
    ended: &mut Vec<String>,
) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let deadline = std::time::Instant::now() + FIRES;
    let locks = old.join("automations/.scheduler");
    for entry in std::fs::read_dir(&locks).into_iter().flatten().flatten() {
        let path = entry.path();
        let Ok(file) = std::fs::File::open(&path) else {
            continue;
        };
        let ours = file.metadata().ok().map(|m| (m.dev(), m.ino()));
        if path.extension().is_none_or(|e| e != "lock") || ours == mine {
            continue;
        }
        let name = path.file_stem().unwrap_or_default().to_string_lossy();
        if let Some((waits, end)) = end
            && waits(&name)
            && let Err(std::fs::TryLockError::WouldBlock) = file.try_lock()
        {
            end(&path)?;
            ended.push(name.clone().into_owned());
        }
        while let Err(std::fs::TryLockError::WouldBlock) = file.try_lock() {
            if std::time::Instant::now() > deadline {
                return Err(format!(
                    "an automation's fire still runs ({name}); start Sonny again once it ends"
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
    Ok(())
}

/// A path as the file system names it, for comparing two spellings.
fn same(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

/// The store and socket the automation `name` of the home `old` fires at,
/// from its definition's `--store` and `--socket`.
fn target(old: &Path, name: &str) -> (Option<PathBuf>, Option<PathBuf>) {
    let job = old.join("automations/jobs").join(format!("{name}.json"));
    let program = std::fs::read_to_string(job)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .map(|job| job["program"].clone());
    let args: Vec<&str> = (program
        .as_ref()
        .and_then(|p| p.as_array())
        .into_iter()
        .flatten())
    .filter_map(|arg| arg.as_str())
    .collect();
    let given = |flag: &str| {
        let at = args.iter().position(|arg| *arg == flag)?;
        args.get(at + 1).map(|value| same(Path::new(value)))
    };
    (given("--store"), given("--socket"))
}

/// The name a file of Sonny's folder takes in the new home: its own, but
/// for `links`, whose name is the link sockets' there.
fn folded(name: &str) -> &str {
    match name {
        "links" => "linked",
        name => name,
    }
}

/// Sonny's own folder in `home` folded up into it, a rename each, each
/// recorded in `marker` so it can be undone.
fn fold(home: &Path, marker: &Path) -> Result<(), String> {
    let inner = home.join(SONNY);
    let Ok(entries) = std::fs::read_dir(&inner) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name
            .to_str()
            .ok_or_else(|| format!("{}: a name that is not UTF-8", entry.path().display()))?;
        let to = home.join(folded(name));
        if std::fs::symlink_metadata(&to).is_ok() {
            return Err(format!(
                "{} and {} are both there",
                entry.path().display(),
                to.display()
            ));
        }
        std::fs::rename(entry.path(), &to).map_err(|e| format!("{}: {e}", to.display()))?;
        crate::upgrade::add(marker, &[format!("folded {name}")]);
    }
    std::fs::remove_dir(&inner).map_err(|e| format!("{}: {e}", inner.display()))
}

/// What [`fold`] moved, back in Sonny's own folder.
fn unfold(home: &Path, marker: &Path) -> Result<(), String> {
    let inner = home.join(SONNY);
    for line in crate::upgrade::lines(marker) {
        let Some(name) = line.strip_prefix("folded ") else {
            continue;
        };
        let from = home.join(folded(name));
        if std::fs::symlink_metadata(&from).is_err() {
            continue;
        }
        std::fs::create_dir_all(&inner).map_err(|e| format!("{}: {e}", inner.display()))?;
        std::fs::rename(&from, inner.join(name)).map_err(|e| format!("{}: {e}", from.display()))?;
        forget(marker, &line);
    }
    Ok(())
}

/// `line` taken out of the marker `marker`.
fn forget(marker: &Path, line: &str) {
    let lines = crate::upgrade::lines(marker);
    if lines.iter().any(|kept| kept == line) {
        let text: String = (lines.iter())
            .filter(|kept| *kept != line)
            .map(|kept| format!("{kept}\n"))
            .collect();
        let _ = std::fs::write(marker, text);
    }
}

/// Git's links to each worktree in `worktrees` made again where it is now,
/// a `git worktree repair` for each repository's worktrees together; a
/// repository that was in the home is where `pairs` moved it.
fn repair(worktrees: &Path, pairs: &[(String, String)]) -> Result<(), String> {
    let mut repositories: std::collections::BTreeMap<PathBuf, Vec<PathBuf>> = Default::default();
    let mut admins = Vec::new();
    for entry in std::fs::read_dir(worktrees).into_iter().flatten().flatten() {
        let dir = entry.path();
        // A worktree's `.git` is a file naming its folder in the
        // repository's: `.git/worktrees/NAME`.
        let Ok(text) = std::fs::read_to_string(dir.join(".git")) else {
            continue;
        };
        let Some(admin) = text.trim().strip_prefix("gitdir: ").map(PathBuf::from) else {
            continue;
        };
        // A repository in the home, such as a task's own, moved with it.
        let admin = relocated(&admin, pairs).unwrap_or(admin);
        // A repository removed since has nothing to repair.
        let Some(common) = admin.parent().and_then(Path::parent).filter(|c| c.is_dir()) else {
            continue;
        };
        repositories.entry(common.to_owned()).or_default().push(dir);
        admins.push(admin);
    }
    // A worktree made inside a task's folder, deeper than its own: found
    // by its repository's folder for it, which names where it is.
    for (common, listed) in repositories.iter_mut() {
        let folders = std::fs::read_dir(common.join("worktrees"))
            .into_iter()
            .flatten();
        for admin in folders.flatten().map(|entry| entry.path()) {
            let Ok(text) = std::fs::read_to_string(admin.join("gitdir")) else {
                continue;
            };
            let Some(dir) = relocated(&admin.join(text.trim()), pairs)
                .and_then(|git| Some(git.parent()?.to_owned()))
                .filter(|dir| dir.is_dir() && !listed.contains(dir))
            else {
                continue;
            };
            listed.push(dir);
            admins.push(admin);
        }
    }
    // Repaired from the repository's side, which mends both ends.
    for (common, worktrees) in &repositories {
        let out = agent_client::process::output(
            std::process::Command::new("git")
                .arg("--git-dir")
                .arg(common)
                .args(["worktree", "repair"])
                .args(worktrees),
        )
        .map_err(|e| format!("git worktree repair: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "git worktree repair in {}: {}",
                worktrees[0].display(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
    }
    // A submodule checked out in a worktree is kept in the worktree's
    // folder in the repository, its `core.worktree` naming its checkout.
    let mut configs: Vec<PathBuf> = admins.iter().map(|admin| admin.join("modules")).collect();
    while let Some(dir) = configs.pop() {
        for path in std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
        {
            if path.file_name().is_some_and(|name| name == "config") && path.is_file() {
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                let moved = checkout_moved(&text, &dir, pairs);
                if moved != text {
                    write(&path, &moved)?;
                }
            } else if path.is_dir() && !path.is_symlink() {
                configs.push(path);
            }
        }
    }
    Ok(())
}

/// A submodule's git `config` in `dir` with its `core.worktree`, which git
/// writes relative to `dir`, named where `pairs` moved it.
fn checkout_moved(text: &str, dir: &Path, pairs: &[(String, String)]) -> String {
    let lines = text.split_inclusive('\n').map(|line| {
        let Some((key, value)) = line.split_once('=') else {
            return line.to_owned();
        };
        if key.trim() != "worktree" {
            return line.to_owned();
        }
        // The path as written, its `..` taken away: the checkout is gone
        // from where it names.
        let mut path = PathBuf::new();
        for part in dir.join(value.trim()).components() {
            match part {
                std::path::Component::ParentDir => _ = path.pop(),
                part => path.push(part),
            }
        }
        match relocated(&path, pairs) {
            Some(moved) => format!("{key}= {}\n", moved.display()),
            None => line.to_owned(),
        }
    });
    lines.collect()
}

/// The path values in the settings at `file` that name a place in the old
/// home, named in the new, each where it is, comments and all. A file that
/// does not read, or whose values are written in a way a plain change of
/// the quoted text would not reach, is left as it is.
fn config(file: &Path, pairs: &[(String, String)]) -> Result<(), String> {
    let Ok(text) = std::fs::read_to_string(file) else {
        return Ok(());
    };
    let Ok(table) = text.parse::<toml::Table>() else {
        return Ok(());
    };
    let mut want = toml::Value::Table(table);
    let mut changes = Vec::new();
    fn each(value: &mut toml::Value, change: &mut dyn FnMut(&mut String)) {
        match value {
            toml::Value::String(text) => change(text),
            toml::Value::Array(values) => values.iter_mut().for_each(|v| each(v, change)),
            toml::Value::Table(table) => table.iter_mut().for_each(|(_, v)| each(v, change)),
            _ => {}
        }
    }
    each(&mut want, &mut |value| {
        // A path anywhere in a value, a command's included: what it names
        // is gone from the old home.
        let moved = relocated_text(value, pairs);
        if moved != *value {
            changes.push((value.clone(), moved.clone()));
            *value = moved;
        }
    });
    if changes.is_empty() {
        return Ok(());
    }
    let mut changed = text;
    for (was, now) in &changes {
        for quote in ['"', '\''] {
            changed = changed.replace(
                &format!("{quote}{was}{quote}"),
                &format!("{quote}{now}{quote}"),
            );
        }
    }
    if changed.parse::<toml::Table>().map(toml::Value::Table).ok() != Some(want) {
        return Ok(());
    }
    write(file, &changed)
}

/// `text` written over `file`, keeping its mode.
fn write(file: &Path, text: &str) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(file).map_or(0o600, |m| m.permissions().mode() & 0o7777);
    agent_client::files::replace_mode(file, text.as_bytes(), mode)
}

/// The flags of an automation's program, and the job's own key, that hold
/// a path; its `--if` is the writer's command, left as it is.
const PATH_FLAGS: [&str; 5] = ["--store", "--socket", "--dir", "--commit", "--file"];

/// The files a window hands the one it reopens as: its draft and its
/// first message, kept beside the store.
const HANDED: [&str; 2] = ["--draft-file", "--send-file"];

/// Each automation's definition in `jobs` naming its paths in the new home:
/// a socket that was its store's own is the moved store's own.
fn automations(jobs: &Path, pairs: &[(String, String)]) -> Result<(), String> {
    for entry in std::fs::read_dir(jobs).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(mut job) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let moved = |value: &str| relocated(Path::new(value), pairs);
        let Some(program) = job["program"].as_array_mut() else {
            continue;
        };
        let value = |program: &[serde_json::Value], flag: &str| {
            let at = program.iter().position(|arg| arg == flag)?;
            Some(PathBuf::from(program.get(at + 1)?.as_str()?))
        };
        let store = value(program, "--store");
        let socket = |socket: &str| match &store {
            Some(store) => moved_socket(store, Path::new(socket), pairs),
            None => moved(socket),
        };
        let mut changed = false;
        for at in 1..program.len() {
            let Some(flag) =
                (program[at - 1].as_str()).filter(|f| PATH_FLAGS.contains(f) || *f == "--if")
            else {
                continue;
            };
            let now = match flag {
                "--socket" => program[at].as_str().and_then(socket),
                // The command that decides a fire, as the config's are.
                "--if" => program[at]
                    .as_str()
                    .map(|gate| relocated_text(gate, pairs).into()),
                _ => program[at].as_str().and_then(moved),
            };
            if let Some(now) = now.filter(|now| program[at] != now.to_string_lossy().as_ref()) {
                program[at] = serde_json::json!(now);
                changed = true;
            }
        }
        // The daemon a job reaches by its environment (the memory
        // cleanup's): its store and socket, as by the flags.
        let store = job["environment"]["AGENT_STORE"]
            .as_str()
            .map(PathBuf::from);
        if let Some(environment) = job["environment"].as_object_mut() {
            for (name, value) in environment.iter_mut() {
                let Some(was) = value.as_str() else {
                    continue;
                };
                let now = match (name.as_str(), &store) {
                    ("AGENT_SOCKET", Some(store)) => moved_socket(store, Path::new(was), pairs),
                    _ => moved(was),
                };
                if let Some(now) = now.filter(|now| now.as_os_str() != was) {
                    *value = serde_json::json!(now);
                    changed = true;
                }
            }
        }
        if let Some(now) = job["watch"].as_str().and_then(moved) {
            job["watch"] = serde_json::json!(now);
            changed = true;
        }
        if changed {
            write(&path, &format!("{job}\n"))?;
        }
    }
    Ok(())
}

/// Sonny's records that keep a path in the home: which store each task's
/// folder is of, and which folder and repository it was started from, and the
/// sockets `away` and the haiku keep; and the
/// reactions' files, named by a hash of their store's path, for each of
/// `stores`, a store's place in the home.
fn records(home: &Path, stores: &[PathBuf], pairs: &[(String, String)]) -> Result<(), String> {
    let kept = (["worktrees/.stores", "worktrees/.folders"].iter())
        .flat_map(|records| std::fs::read_dir(home.join(records)))
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .chain(["away", "haiku.json", "haikus.jsonl"].map(|name| home.join(name)));
    // A store whose path is too long for a socket address has its default
    // socket in /tmp, named by a hash of the store's path.
    let default = |store: &Path| agent_client::socket::default_socket(store).ok();
    let sockets: Vec<_> = (stores.iter())
        .flat_map(|store| {
            Homes::paths(pairs).map(move |(from, to)| (from.join(store), to.join(store)))
        })
        .filter_map(|(was, now)| Some((default(&was)?, default(&now)?)))
        .filter(|(was, _)| relocated(was, pairs).is_none())
        .map(|(was, now)| {
            (
                was.to_string_lossy().into_owned(),
                now.to_string_lossy().into_owned(),
            )
        })
        .collect();
    for file in kept {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        let moved = (sockets.iter()).fold(text.clone(), |text, (was, now)| text.replace(was, now));
        let moved = relocated_text(&moved, pairs);
        if moved != text {
            write(&file, &moved)?;
        }
    }
    let hash = |store: &Path| {
        crate::reactions::key(store, 0)
            .trim_end_matches("-0")
            .to_owned()
    };
    for store in stores {
        for (from, to) in Homes::paths(pairs) {
            let (was, now) = (hash(&from.join(store)), hash(&to.join(store)));
            // What each agent keeps by its store's path and its id.
            for kept in KEYED.map(|folder| home.join(folder)) {
                for entry in std::fs::read_dir(&kept).into_iter().flatten().flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if let Some(rest) = name.strip_prefix(&format!("{was}-")) {
                        let to = kept.join(format!("{now}-{rest}"));
                        std::fs::rename(entry.path(), &to)
                            .map_err(|e| format!("{}: {e}", to.display()))?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Shut down the daemon on `store`, as `agent shutdown` does: an older
/// one is sent SIGTERM and waited for.
fn stop(store: &Path, socket: &Path) -> Result<(), String> {
    let agent = crate::agent_bin_or_missing()?;
    agent_run(
        std::process::Command::new(&agent)
            .arg("shutdown")
            .arg("--store")
            .arg(store)
            .arg("--socket")
            .arg(socket),
    )
}

/// The detached commands running on `store`, as its daemon records them
/// there: read from the store rather than asked of the daemon, which may be
/// of an earlier release that this one's agent does not speak to. Read
/// only of a store a daemon holds, which records each one's end as it
/// comes.
fn detached(store: &Path) -> Result<Vec<String>, String> {
    let failed = |e: rusqlite::Error| format!("reading {}: {e}", store.display());
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY;
    let db = rusqlite::Connection::open_with_flags(store, flags).map_err(failed)?;
    db.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(failed)?;
    // A store from before detached commands has none.
    let kept: i64 = db
        .query_row(
            "SELECT count(*) FROM pragma_table_info('processes') WHERE name='detached'",
            [],
            |r| r.get(0),
        )
        .map_err(failed)?;
    if kept == 0 {
        return Ok(Vec::new());
    }
    let mut rows = db
        .prepare(
            "SELECT id,ifnull(bot,''),ifnull(command,'') FROM processes
             WHERE status='running' AND detached IS NOT NULL ORDER BY bot,id",
        )
        .map_err(failed)?;
    let listed = rows
        .query_map([], |r| {
            Ok(format!(
                "proc:{} of {}: {}",
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?
            ))
        })
        .map_err(failed)?;
    listed.collect::<rusqlite::Result<_>>().map_err(failed)
}

/// The pause held on `store`, read from it as [`detached`] is: who pulled
/// it and why.
fn paused(store: &Path) -> Result<Option<String>, String> {
    let failed = |e: rusqlite::Error| format!("reading {}: {e}", store.display());
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY;
    let db = rusqlite::Connection::open_with_flags(store, flags).map_err(failed)?;
    db.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(failed)?;
    let has = |table: &str| -> Result<bool, String> {
        let found: i64 = db
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?1",
                [table],
                |r| r.get(0),
            )
            .map_err(failed)?;
        Ok(found > 0)
    };
    // Kept once lifted since schema 72; a single row before that.
    let held = match (has("pauses")?, has("pause")?) {
        (true, _) => "SELECT pulled_by,reason FROM pauses WHERE resumed_ms IS NULL",
        (false, true) => "SELECT pulled_by,reason FROM pause",
        (false, false) => return Ok(None),
    };
    let mut rows = db.prepare(held).map_err(failed)?;
    let mut held = rows
        .query_map([], |r| {
            let by: Option<String> = r.get(0)?;
            let why: Option<String> = r.get(1)?;
            Ok(format!(
                "{}: {}",
                by.unwrap_or_default(),
                why.unwrap_or_default()
            ))
        })
        .map_err(failed)?;
    held.next().transpose().map_err(failed)
}

/// End each process but this one holding the lock at `path`: on Linux
/// those with it open under `/proc`, on macOS those `lsof` names.
fn end(path: &Path) -> Result<(), String> {
    let me = std::process::id();
    for pid in holders(path)? {
        if pid != me {
            // SAFETY: a signal to a process id, which has no memory effects.
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn holders(path: &Path) -> Result<Vec<u32>, String> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let wanted = (meta.dev(), meta.ino());
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
            continue;
        };
        let fds = entry.path().join("fd");
        let open = std::fs::read_dir(&fds).into_iter().flatten().flatten();
        if open
            .filter_map(|fd| std::fs::metadata(fd.path()).ok())
            .any(|m| (m.dev(), m.ino()) == wanted)
        {
            found.push(pid);
        }
    }
    Ok(found)
}

#[cfg(not(target_os = "linux"))]
fn holders(path: &Path) -> Result<Vec<u32>, String> {
    // `-t` prints only process ids, one a line; none found exits 1.
    let out = std::process::Command::new("/usr/sbin/lsof")
        .arg("-t")
        .arg("--")
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("lsof: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(text
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect())
}

/// `agent store rehome` on `store`, every pair in one pass.
fn rehome(store: &Path, pairs: &[Pair]) -> Result<(), String> {
    let mut command = std::process::Command::new(crate::agent_bin_or_missing()?);
    command.args(["store", "rehome", "--store"]).arg(store);
    for (from, to) in pairs {
        command.arg("--from").arg(from).arg("--to").arg(to);
    }
    agent_run(&mut command)
}

/// `command` run to its end; what it said on failure.
fn agent_run(command: &mut std::process::Command) -> Result<(), String> {
    let out = agent_client::process::output(command).map_err(|e| e.to_string())?;
    match out.status.success() {
        true => Ok(()),
        false => Err(agent_error(&out.stderr)),
    }
}

/// What agent wrote on failure, in the words of its error's `detail` (or
/// its code) rather than the whole of the JSON it writes.
fn agent_error(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr).trim().to_owned();
    let error = (std::iter::once(text.as_str()).chain(text.lines().rev()))
        .find_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .and_then(|error| {
            let said = error.get("detail").or_else(|| error.get("error"))?;
            Some(said.as_str()?.to_owned())
        });
    error.unwrap_or(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// A HOME of its own, removed after.
    struct Home(PathBuf);

    impl Home {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("sonny-move-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Home(std::fs::canonicalize(dir).unwrap())
        }
        fn old(&self) -> PathBuf {
            self.0.join(".agent")
        }
        fn new_home(&self) -> PathBuf {
            self.0.join(".sonny")
        }
        fn put(&self, path: &str, text: &str) {
            let path = self.0.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        fn read(&self, path: &str) -> String {
            std::fs::read_to_string(self.0.join(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
        }
        fn git(&self, dir: &Path, args: &[&str]) -> String {
            let out = agent_client::process::output(
                std::process::Command::new("git")
                    .arg("-C")
                    .arg(dir)
                    .args(args)
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_AUTHOR_NAME", "t")
                    .env("GIT_AUTHOR_EMAIL", "t@example.com")
                    .env("GIT_COMMITTER_NAME", "t")
                    .env("GIT_COMMITTER_EMAIL", "t@example.com"),
            )
            .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8_lossy(&out.stdout).into_owned()
        }

        /// An install of Sonny's as 0.12 laid it out: its own folder, a
        /// store, settings naming places in it, an automation, a task's
        /// worktree with work not committed, and a reaction.
        fn shared_install(&self) {
            let home = self.0.display();
            self.put(".agent/sonny/FEATURES.md", "features");
            self.put(".agent/sonny/links/mine.json", "{}");
            self.put(".agent/sonny/secrets/agents/a/token", "s3cret");
            self.put(".agent/links/sock", "");
            self.put(".agent/state.sqlite", "store");
            self.put(
                ".agent/config.toml",
                &format!(
                    "# my settings\nprices = \"~/.agent/prices.toml\" # mine\n\n[sandbox]\n\
                     unreadable = ['{home}/.agent/keys', \"~/.agentx\"]\n\n[sonny]\nlead_effort = \"high\"\n\n\
                     [sonny.sources.gh]\ncommand = \"feed --keys {home}/.agent/keys/env -q\"\n"
                ),
            );
            let store = format!("{home}/.agent/state.sqlite");
            let job = serde_json::json!({
                "program": ["/bin/sonny", "--trigger-fire", "--name", "a",
                    "--dir", format!("{home}/.agent/worktrees/demo.fix"),
                    "--if", "test -f ~/.agent/flag",
                    "--store", store, "--socket", format!("{store}.sock"), "--", "hi"],
                "environment": {}, "calendar": [],
            });
            self.put(".agent/automations/jobs/a.json", &format!("{job}\n"));
            let socket = agent_client::socket::default_socket(Path::new(&store)).unwrap();
            let cleanup = serde_json::json!({
                "program": ["/bin/sonny", "memory", "cleanup", "run"],
                "environment": {"AGENT_STORE": store, "AGENT_SOCKET": socket, "LANG": "C"},
                "calendar": [],
            });
            self.put(
                ".agent/automations/jobs/cleanup.json",
                &format!("{cleanup}\n"),
            );
            self.put(".agent/worktrees/.stores/demo.fix", &format!("{store}\n"));
            let haiku = serde_json::json!({"socket": socket, "text": "snow"});
            self.put(".agent/sonny/haikus.jsonl", &format!("{haiku}\n{haiku}\n"));
            let key = crate::reactions::key(Path::new(&store), 7);
            for kept in [
                format!("reactions/{key}.json"),
                format!("answered/{key}/1.json"),
                format!("zen/{key}"),
                format!("margin/{key}.json"),
            ] {
                self.put(&format!(".agent/sonny/{kept}"), "{}");
            }
            let repo = self.0.join("repo");
            std::fs::create_dir_all(&repo).unwrap();
            self.git(&repo, &["init", "-q"]);
            std::fs::write(repo.join("a"), "1").unwrap();
            self.git(&repo, &["add", "a"]);
            self.git(&repo, &["commit", "-qm", "one"]);
            let worktree = self.old().join("worktrees/demo.fix");
            self.git(
                &repo,
                &["worktree", "add", "-q", worktree.to_str().unwrap()],
            );
            std::fs::write(worktree.join("a"), "2").unwrap();
            // A worktree made inside the task's folder, which the task's
            // repository ignores.
            std::fs::write(repo.join(".git/info/exclude"), ".local/\n").unwrap();
            let nested = worktree.join(".local/voice");
            self.git(
                &repo,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "--detach",
                    nested.to_str().unwrap(),
                ],
            );
            // The task checks out a submodule, kept in the repository's
            // folder for the worktree.
            let sub = self.0.join("sub");
            std::fs::create_dir_all(&sub).unwrap();
            self.git(&sub, &["init", "-q"]);
            self.git(&sub, &["commit", "-q", "--allow-empty", "-m", "one"]);
            let url = sub.to_str().unwrap();
            let allow = ["-c", "protocol.file.allow=always"];
            self.git(
                &worktree,
                &[&allow[..], &["submodule", "-q", "add", url, "sub"]].concat(),
            );
            // A task's own repository, in the home, and a task of it.
            let own = self.old().join("worktrees/own");
            std::fs::create_dir_all(&own).unwrap();
            self.git(&own, &["init", "-q"]);
            self.git(&own, &["commit", "-q", "--allow-empty", "-m", "one"]);
            let task = self.old().join("worktrees/own.fix");
            self.git(&own, &["worktree", "add", "-q", task.to_str().unwrap()]);
            let record = format!("{}\n{}\n", own.display(), own.display());
            self.put(".agent/worktrees/.folders/own.fix", &record);
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// What the stand-ins were asked.
    #[derive(Default)]
    struct Asked {
        said: RefCell<Vec<String>>,
        /// A store's rehome to the new home fails while its path holds
        /// this.
        refuse: RefCell<Option<String>>,
        /// A store's rehome back fails while its path holds this.
        refuse_back: RefCell<Option<String>>,
        /// The detached commands each daemon says it runs.
        detached: RefCell<Vec<String>>,
        /// The pause each store holds.
        paused: RefCell<Option<String>>,
        /// The fire's lock that ending its holders lets go of.
        fire: RefCell<Option<std::fs::File>>,
        /// The daemon's lock, which stopping it lets go of.
        daemon: RefCell<Option<std::fs::File>>,
        /// Shutting a daemon down fails.
        stop_fails: std::cell::Cell<bool>,
    }

    fn moved(home: &Home, asked: &Asked) -> Result<(), String> {
        let say = |line: String| asked.said.borrow_mut().push(line);
        let outside = Outside {
            detached: &|_| Ok(asked.detached.borrow().clone()),
            paused: &|_| Ok(asked.paused.borrow().clone()),
            end: &|lock| {
                say(format!(
                    "end {}",
                    lock.file_name().unwrap().to_string_lossy()
                ));
                asked.fire.borrow_mut().take();
                Ok(())
            },
            stop: &|store, _| {
                say(format!("stop {}", store.display()));
                if asked.stop_fails.get() {
                    return Err("timed out".into());
                }
                asked.daemon.borrow_mut().take();
                Ok(())
            },
            start: &|store, _| {
                say(format!("start {}", store.display()));
                Ok(())
            },
            rehome: &|store, pairs| {
                say(format!("rehome {} {}", store.display(), said(pairs)));
                let forward = pairs[0].1.starts_with(home.new_home());
                let refuse = match forward {
                    true => asked.refuse.borrow().clone(),
                    false => asked.refuse_back.borrow().clone(),
                };
                match refuse {
                    Some(text) if store.to_string_lossy().contains(&text) => {
                        Err("store_busy".into())
                    }
                    _ => Ok(()),
                }
            },
            let_go: &|| say("let go".into()),
            hold: &|| say("hold".into()),
            put_back: &|| say("put back".into()),
            schedule: &|| say("schedule".into()),
        };
        move_in(&home.0, &outside, None)
    }

    /// The pairs a rehome was given, as the stand-in says them.
    fn said(pairs: &[Pair]) -> String {
        let pairs = pairs
            .iter()
            .map(|(from, to)| format!("{}>{}", from.display(), to.display()));
        pairs.collect::<Vec<_>>().join(" ")
    }

    fn assert_moved(home: &Home) {
        let new = home.new_home();
        assert!(std::fs::symlink_metadata(home.old()).is_err());
        assert_eq!(home.read(".sonny/FEATURES.md"), "features");
        assert!(new.join("linked/mine.json").exists() && new.join("links/sock").exists());
        assert_eq!(home.read(".sonny/secrets/agents/a/token"), "s3cret");
        assert!(!new.join(SONNY).exists() && !new.join(MARKER).exists());
        let config = home.read(".sonny/config.toml");
        assert!(config.starts_with("# my settings\nprices = \"~/.sonny/prices.toml\" # mine\n"));
        assert!(config.contains(&format!("['{}/keys', \"~/.agentx\"]", new.display())));
        let command = format!("command = \"feed --keys {}/keys/env -q\"", new.display());
        assert!(config.contains(&command), "{config}");
        let job = home.read(".sonny/automations/jobs/a.json");
        let store = format!("{}/state.sqlite", new.display());
        assert!(
            job.contains(&format!(
                "\"--store\",\"{store}\",\"--socket\",\"{store}.sock\""
            )),
            "{job}"
        );
        assert!(job.contains(&format!("{}/worktrees/demo.fix", new.display())));
        let cleanup: serde_json::Value =
            serde_json::from_str(&home.read(".sonny/automations/jobs/cleanup.json")).unwrap();
        let socket = agent_client::socket::default_socket(Path::new(&store)).unwrap();
        assert_eq!(cleanup["environment"]["AGENT_STORE"], store);
        assert_eq!(
            cleanup["environment"]["AGENT_SOCKET"],
            socket.to_string_lossy().as_ref()
        );
        assert_eq!(cleanup["environment"]["LANG"], "C");
        assert!(job.contains("test -f ~/.sonny/flag"), "{job}");
        assert_eq!(
            home.read(".sonny/worktrees/.stores/demo.fix"),
            format!("{store}\n")
        );
        let haiku = serde_json::json!({"socket": socket, "text": "snow"});
        assert_eq!(
            home.read(".sonny/haikus.jsonl"),
            format!("{haiku}\n{haiku}\n")
        );
        let key = crate::reactions::key(Path::new(&store), 7);
        for kept in [
            format!("reactions/{key}.json"),
            format!("answered/{key}/1.json"),
            format!("zen/{key}"),
            format!("margin/{key}.json"),
        ] {
            assert!(new.join(&kept).exists(), "{kept}");
        }
        let worktree = new.join("worktrees/demo.fix");
        assert_eq!(
            home.git(&worktree.join("sub"), &["status", "--porcelain"]),
            ""
        );
        assert_eq!(
            home.git(&worktree, &["status", "--porcelain"]),
            "A  .gitmodules\n M a\nA  sub\n"
        );
        let listed = home.git(&home.0.join("repo"), &["worktree", "list", "--porcelain"]);
        let nested = worktree.join(".local/voice");
        for dir in [&worktree, &nested] {
            assert!(
                listed.contains(&format!("worktree {}\n", dir.display())),
                "{listed}"
            );
        }
        assert_eq!(home.git(&nested, &["status", "--porcelain"]), "");
        let task = new.join("worktrees/own.fix");
        assert_eq!(home.git(&task, &["status", "--porcelain"]), "");
        let own = new.join("worktrees/own").display().to_string();
        assert_eq!(
            home.read(".sonny/worktrees/.folders/own.fix"),
            format!("{own}\n{own}\n")
        );
        let listed = home.git(
            &new.join("worktrees/own"),
            &["worktree", "list", "--porcelain"],
        );
        assert!(
            listed.contains(&format!("worktree {}\n", task.display())),
            "{listed}"
        );
        assert!(crate::upgrade::done(&new.join("migrated"), MOVED));
    }

    #[test]
    fn a_shared_install_moves_once_by_one_rename() {
        use std::os::unix::fs::MetadataExt;
        let home = Home::new("shared");
        home.shared_install();
        let inode = std::fs::metadata(home.old().join("state.sqlite"))
            .unwrap()
            .ino();
        let asked = Asked::default();
        moved(&home, &asked).unwrap();
        assert_moved(&home);
        // The same store file, so what is keyed on it stays.
        let store = home.new_home().join("state.sqlite");
        assert_eq!(std::fs::metadata(&store).unwrap().ino(), inode);
        let (old, new) = (home.old(), home.new_home());
        let pairs = [
            (old.join("sonny/links"), new.join("linked")),
            (old.join("sonny"), new.clone()),
            (old.clone(), new.clone()),
        ];
        let pairs: Vec<_> = pairs
            .iter()
            .map(|(from, to)| (from.as_path(), to.as_path()))
            .collect();
        assert_eq!(
            *asked.said.borrow(),
            [
                "hold".to_owned(),
                format!("rehome {} {}", store.display(), said(&pairs)),
                "schedule".to_owned(),
            ]
        );
        // Said once, by the first window to ask.
        assert!(home.new_home().join(NOTICE).exists());
        // Once moved, a start does nothing.
        moved(&home, &asked).unwrap();
        assert_eq!(asked.said.borrow().len(), 3);
    }

    #[test]
    fn a_standalone_agent_s_home_is_left_alone() {
        let home = Home::new("standalone");
        home.put(".agent/config.toml", "model = \"a/b\"\n");
        home.put(".agent/state.sqlite", "store");
        home.put(".agent/sonny/programs/names/sonny-daemon", "");
        let asked = Asked::default();
        moved(&home, &asked).unwrap();
        assert!(home.old().join("state.sqlite").exists() && !home.new_home().exists());
        assert!(asked.said.borrow().is_empty());
        // Beside a moved Sonny too.
        std::fs::create_dir_all(home.new_home()).unwrap();
        moved(&home, &asked).unwrap();
    }

    #[test]
    fn it_stops_rather_than_guess() {
        let home = Home::new("guess");
        home.put(".agent/sonny/FEATURES.md", "features");
        home.put(".sonny/config.toml", "");
        let asked = Asked::default();
        let both = moved(&home, &asked).unwrap_err();
        assert!(both.contains("both are there"), "{both}");
        std::fs::remove_dir_all(home.new_home()).unwrap();
        // A link to the folder elsewhere.
        std::fs::rename(home.old(), home.0.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(home.0.join("elsewhere"), home.old()).unwrap();
        let link = moved(&home, &asked).unwrap_err();
        assert!(link.contains("is a link"), "{link}");
        assert!(!home.new_home().exists());
        // Nothing changed, so the automations go on as they were.
        assert!(asked.said.borrow().is_empty());
    }

    #[test]
    fn its_daemon_is_stopped_and_started_again_where_it_moved() {
        let home = Home::new("daemons");
        home.shared_install();
        let store = home.old().join("state.sqlite");
        let lock = std::fs::File::create(home.0.join(".agent/state.sqlite.owner-lock")).unwrap();
        lock.lock().unwrap();
        // Its socket is one the person chose, inside the home.
        let socket = home.old().join("run/mine.sock");
        let entry = serde_json::json!({"store": store, "socket": socket});
        home.put(".agent/run/daemons/1.json", &entry.to_string());
        let asked = Asked::default();
        let say = |line: String| asked.said.borrow_mut().push(line);
        let outside = Outside {
            detached: &|_| Ok(Vec::new()),
            paused: &|_| Ok(None),
            end: &|_| Ok(()),
            stop: &|store, socket| {
                lock.unlock().unwrap();
                say(format!("stop {} {}", store.display(), socket.display()));
                Ok(())
            },
            start: &|store, socket| {
                say(format!("start {} {}", store.display(), socket.display()));
                Ok(())
            },
            rehome: &|_, _| Ok(()),
            // No fire starts once the daemon is stopped, to start it again.
            let_go: &|| say("let go".into()),
            hold: &|| say("hold".into()),
            put_back: &|| say("put back".into()),
            schedule: &|| say("schedule".into()),
        };
        move_in(&home.0, &outside, None).unwrap();
        let new = home.new_home().join("state.sqlite");
        assert_eq!(
            *asked.said.borrow(),
            [
                "hold".to_owned(),
                format!("stop {} {}", store.display(), socket.display()),
                format!(
                    "start {} {}",
                    new.display(),
                    home.new_home().join("run/mine.sock").display()
                ),
                "schedule".to_owned(),
            ]
        );
    }

    #[test]
    fn a_daemon_named_by_the_home_s_real_path_is_the_home_s() {
        let home = Home::new("real");
        home.shared_install();
        // HOME is a link to the real folder, where the daemon names its store.
        let link = home.0.with_extension("link");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&home.0, &link).unwrap();
        let store = home.old().join("state.sqlite");
        let lock = std::fs::File::create(home.0.join(".agent/state.sqlite.owner-lock")).unwrap();
        lock.lock().unwrap();
        let asked = Asked::default();
        let say = |line: String| asked.said.borrow_mut().push(line);
        let outside = Outside {
            detached: &|_| Ok(Vec::new()),
            paused: &|_| Ok(None),
            end: &|_| Ok(()),
            stop: &|store, _| {
                lock.unlock().unwrap();
                say(format!("stop {}", store.display()));
                Ok(())
            },
            start: &|store, _| {
                say(format!("start {}", store.display()));
                Ok(())
            },
            rehome: &|_, _| Ok(()),
            let_go: &|| {},
            hold: &|| {},
            put_back: &|| {},
            schedule: &|| {},
        };
        move_in(&link, &outside, None).unwrap();
        let _ = std::fs::remove_file(&link);
        let new = home.new_home().join("state.sqlite");
        // Its records are named by the moved store's real path.
        let key = crate::reactions::key(&new, 7);
        assert!(
            home.new_home()
                .join(format!("reactions/{key}.json"))
                .exists()
        );
        assert_eq!(
            *asked.said.borrow(),
            [
                format!("stop {}", store.display()),
                format!("start {}", new.display())
            ]
        );
    }

    #[test]
    fn a_detached_command_stops_the_move_before_anything_changes() {
        let home = Home::new("detached");
        home.shared_install();
        let lock = std::fs::File::create(home.0.join(".agent/state.sqlite.owner-lock")).unwrap();
        lock.lock().unwrap();
        let asked = Asked::default();
        *asked.detached.borrow_mut() = vec!["proc:3 of calc.lead: serve".into()];
        let error = moved(&home, &asked).unwrap_err();
        assert!(
            error.contains("1 detached command still runs")
                && error.contains("proc:3 of calc.lead"),
            "{error}"
        );
        // Nothing stopped, nothing moved; the automations go on.
        assert!(asked.said.borrow().is_empty());
        assert!(home.old().join("sonny").exists() && !home.new_home().exists());
    }

    /// The install's daemon running, its lock held by `asked`.
    fn running(home: &Home, asked: &Asked) {
        let daemon = std::fs::File::create(home.0.join(".agent/state.sqlite.owner-lock")).unwrap();
        daemon.lock().unwrap();
        *asked.daemon.borrow_mut() = Some(daemon);
    }

    /// A fire of automation `name` running, its lock held by `asked`.
    fn firing(home: &Home, asked: &Asked, name: &str) {
        let dir = home.old().join("automations/.scheduler");
        std::fs::create_dir_all(&dir).unwrap();
        let lock = std::fs::File::create(dir.join(format!("{name}.lock"))).unwrap();
        lock.lock().unwrap();
        *asked.fire.borrow_mut() = Some(lock);
    }

    #[test]
    fn fires_waiting_on_a_paused_daemon_end_and_the_move_goes_on() {
        let home = Home::new("paused");
        home.shared_install();
        let asked = Asked::default();
        running(&home, &asked);
        *asked.paused.borrow_mut() = Some("george: saving tokens".into());
        firing(&home, &asked, "a");
        // A fire on another daemon, not paused, is waited for.
        let other = home.0.join("other.sqlite").display().to_string();
        home.put(
            ".agent/automations/jobs/b.json",
            &serde_json::json!({"program": ["/bin/sonny", "--trigger-fire", "--name", "b",
                "--store", other, "--", "hi"]})
            .to_string(),
        );
        let lock = std::fs::File::create(home.old().join("automations/.scheduler/b.lock")).unwrap();
        lock.lock().unwrap();
        let fire = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(400));
            drop(lock);
        });
        let started = std::time::Instant::now();
        moved(&home, &asked).unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        fire.join().unwrap();
        let said = asked.said.borrow();
        assert_eq!(said[..2], ["hold", "end a.lock"]);
        assert!(said[2].starts_with("stop "), "{said:?}");
        assert!(home.new_home().join("state.sqlite").exists() && !home.old().exists());
        assert!(!said.iter().any(|line| line == "end b.lock"), "{said:?}");
        // Not lost: asked for again, it goes from the new home.
        let asks = home.new_home().join("automations/a.asks");
        assert_eq!(std::fs::read_dir(&asks).unwrap().count(), 1);
        // Not asked twice when the fire held an ask of its own.
        let home = Home::new("paused-asked");
        home.shared_install();
        let asked = Asked::default();
        running(&home, &asked);
        *asked.paused.borrow_mut() = Some("george: saving tokens".into());
        firing(&home, &asked, "a");
        home.put(".agent/automations/a.taking/1.2.3", "");
        moved(&home, &asked).unwrap();
        assert!(!home.new_home().join("automations/a.asks").exists());
    }

    #[test]
    fn a_fire_running_on_a_daemon_not_paused_is_waited_for() {
        let home = Home::new("unpaused");
        home.shared_install();
        let asked = Asked::default();
        running(&home, &asked);
        let dir = home.old().join("automations/.scheduler");
        std::fs::create_dir_all(&dir).unwrap();
        let lock = std::fs::File::create(dir.join("a.lock")).unwrap();
        lock.lock().unwrap();
        let fire = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(400));
            drop(lock);
        });
        moved(&home, &asked).unwrap();
        fire.join().unwrap();
        let said = asked.said.borrow();
        assert!(
            !said.iter().any(|line| line.starts_with("end ")),
            "{said:?}"
        );
        assert_eq!(said[0], "hold");
    }

    #[test]
    fn a_move_refused_once_under_way_puts_the_old_scheduler_back_as_it_was() {
        let home = Home::new("put-back");
        home.shared_install();
        let asked = Asked::default();
        running(&home, &asked);
        asked.stop_fails.set(true);
        let error = moved(&home, &asked).unwrap_err();
        assert!(error.contains("shutting down the daemon"), "{error}");
        // Its job as it was, not the new home's: nothing is made there,
        // which the next start would find beside the old.
        let said = asked.said.borrow();
        assert_eq!(said[0], "hold");
        assert_eq!(said.last().map(String::as_str), Some("put back"));
        assert!(
            !said
                .iter()
                .any(|line| line == "schedule" || line == "let go")
        );
        assert!(home.old().join("sonny").exists() && !home.new_home().exists());
    }

    #[test]
    fn a_pause_is_read_from_the_store_and_its_lock_holders_end() {
        let home = Home::new("pause-store");
        let store = home.0.join("state.sqlite");
        let db = rusqlite::Connection::open(&store).unwrap();
        assert_eq!(paused(&store).unwrap(), None);
        // Before schema 72: one row while held.
        db.execute_batch("CREATE TABLE pause(reason TEXT, pulled_by TEXT, at_ms INTEGER);")
            .unwrap();
        assert_eq!(paused(&store).unwrap(), None);
        db.execute_batch("INSERT INTO pause VALUES('old','ann',1);")
            .unwrap();
        assert_eq!(paused(&store).unwrap().as_deref(), Some("ann: old"));
        db.execute_batch(
            "DROP TABLE pause;
             CREATE TABLE pauses(id INTEGER PRIMARY KEY, reason TEXT, pulled_by TEXT,
               at_ms INTEGER, parked TEXT, resumed_by TEXT, resumed_ms INTEGER);
             INSERT INTO pauses VALUES(1,'lifted','ann',1,NULL,'ann',2);",
        )
        .unwrap();
        assert_eq!(paused(&store).unwrap(), None);
        db.execute_batch("INSERT INTO pauses VALUES(2,'saving tokens','george',3,NULL,NULL,NULL);")
            .unwrap();
        assert_eq!(
            paused(&store).unwrap().as_deref(),
            Some("george: saving tokens")
        );
        // A process with the lock open ends; this one, which has it open
        // too, goes on.
        let lock = home.0.join("a.lock");
        let file = std::fs::File::create(&lock).unwrap();
        let mut child = agent_client::process::spawn(
            std::process::Command::new("sleep")
                .arg("60")
                .stdin(file.try_clone().unwrap()),
        )
        .unwrap();
        let mut found = false;
        for _ in 0..50 {
            found = holders(&lock).unwrap().contains(&child.id());
            if found {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(found, "{:?}", holders(&lock));
        end(&lock).unwrap();
        let status = child.wait().unwrap();
        assert!(!status.success());
    }

    #[test]
    fn detached_commands_are_read_from_the_store_whatever_its_daemon_speaks() {
        let home = Home::new("detached-store");
        let store = home.0.join("state.sqlite");
        // A store from before detached commands has none.
        let db = rusqlite::Connection::open(&store).unwrap();
        db.execute_batch("CREATE TABLE processes(id INTEGER PRIMARY KEY, status TEXT, bot TEXT);")
            .unwrap();
        assert_eq!(detached(&store).unwrap(), Vec::<String>::new());
        db.execute_batch(
            "ALTER TABLE processes ADD COLUMN command TEXT;
             ALTER TABLE processes ADD COLUMN detached TEXT;
             INSERT INTO processes VALUES
               (3,'running','calc.lead','serve','{\"pid\":9}'),
               (4,'running','calc.lead','sleep 9',NULL),
               (5,'done','calc.lead','serve','{\"pid\":8}');",
        )
        .unwrap();
        assert_eq!(detached(&store).unwrap(), ["proc:3 of calc.lead: serve"]);
        // What agent says on failure, as a sentence.
        let mismatch = br#"{"detail":"the daemon speaks protocol 136, this agent 148","error":"daemon_protocol_mismatch","daemon":{"bots":[]}}"#;
        assert_eq!(
            agent_error(mismatch),
            "the daemon speaks protocol 136, this agent 148"
        );
        assert_eq!(agent_error(b"killed\n"), "killed");
    }

    #[test]
    fn a_daemon_still_running_elsewhere_stops_it_before_anything_changes() {
        let home = Home::new("elsewhere");
        home.shared_install();
        let other = home.0.join("other.sqlite");
        std::fs::write(&other, "").unwrap();
        let entry = serde_json::json!({"store": other, "socket": home.0.join("other.sock")});
        home.put(".agent/run/daemons/1.json", &entry.to_string());
        let lock = std::fs::File::create(home.0.join("other.sqlite.owner-lock")).unwrap();
        lock.lock().unwrap();
        let asked = Asked::default();
        let error = moved(&home, &asked).unwrap_err();
        assert!(error.contains(&other.display().to_string()), "{error}");
        assert!(home.old().join("sonny").exists() && !home.new_home().exists());
        // Nothing was stopped for it, the automations included.
        assert!(asked.said.borrow().is_empty());
        // Once it stops, the move goes on, and that store's paths are
        // rewritten too.
        lock.unlock().unwrap();
        moved(&home, &asked).unwrap();
        assert_moved(&home);
        assert!(
            asked
                .said
                .borrow()
                .iter()
                .any(|l| l.starts_with(&format!("rehome {}", other.display())))
        );
    }

    #[test]
    fn a_failure_after_the_rename_puts_everything_back() {
        let home = Home::new("back");
        home.shared_install();
        let before = |home: &Home| {
            [
                "config.toml",
                "automations/jobs/a.json",
                "worktrees/.stores/demo.fix",
            ]
            .map(|file| home.read(&format!(".agent/{file}")))
        };
        let kept = before(&home);
        let asked = Asked::default();
        *asked.refuse.borrow_mut() = Some(String::new());
        let error = moved(&home, &asked).unwrap_err();
        // What failed, and what to do, in the words the person sees.
        assert!(
            error.contains("was not moved")
                && error.contains("rewriting the paths the stores keep failed (store_busy)")
                && error.ends_with("fix that and start Sonny again"),
            "{error}"
        );
        // The automations stay stopped, and nothing is started again.
        let said = asked.said.take();
        assert_eq!(said.iter().filter(|line| *line == "hold").count(), 1);
        assert!(
            !said
                .iter()
                .any(|line| line.starts_with("start") || line == "schedule")
        );
        assert!(!home.new_home().exists() && !home.old().join(MARKER).exists());
        assert_eq!(before(&home), kept);
        assert!(home.old().join("sonny/links/mine.json").exists());
        let store = home.old().join("state.sqlite");
        let key = crate::reactions::key(&store, 7);
        assert!(
            home.old()
                .join(format!("sonny/reactions/{key}.json"))
                .exists()
        );
        let worktree = home.old().join("worktrees/demo.fix");
        assert_eq!(
            home.git(&worktree, &["status", "--porcelain"]),
            "A  .gitmodules\n M a\nA  sub\n"
        );
        let listed = home.git(&home.0.join("repo"), &["worktree", "list", "--porcelain"]);
        let nested = worktree.join(".local/voice");
        assert!(
            listed.contains(&format!("worktree {}\n", nested.display())),
            "{listed}"
        );
        for kept in [format!("answered/{key}/1.json"), format!("zen/{key}")] {
            assert!(home.old().join("sonny").join(&kept).exists(), "{kept}");
        }
        // And the next start moves it.
        *asked.refuse.borrow_mut() = None;
        moved(&home, &asked).unwrap();
        assert_moved(&home);
    }

    #[test]
    fn a_move_cut_short_resumes_where_it_stopped() {
        // Cut short right after the rename, then after each step.
        for done in 0..=5 {
            let home = Home::new(&format!("resume{done}"));
            home.shared_install();
            // Moved by hand as far as `done` steps.
            let homes = Homes::of(&home.0);
            std::fs::write(home.old().join(MARKER), "").unwrap();
            std::fs::rename(home.old(), home.new_home()).unwrap();
            let marker = home.new_home().join(MARKER);
            if done > 0 {
                fold(&home.new_home(), &marker).unwrap();
            }
            if done > 1 {
                repair(&home.new_home().join("worktrees"), &homes.pairs).unwrap();
            }
            let names = ["fold", "worktrees", "stores", "config", "automations"];
            for (at, name) in names.iter().enumerate().take(done) {
                match at {
                    3 => config(&home.new_home().join("config.toml"), &homes.pairs).unwrap(),
                    4 => automations(&home.new_home().join("automations/jobs"), &homes.pairs)
                        .unwrap(),
                    _ => {}
                }
                crate::upgrade::add(&marker, &[(*name).to_owned()]);
            }
            let asked = Asked::default();
            moved(&home, &asked).unwrap();
            assert_moved(&home);
            let rehomed = asked
                .said
                .borrow()
                .iter()
                .filter(|l| l.starts_with("rehome"))
                .count();
            assert_eq!(rehomed, usize::from(done < 3), "after {done} steps");
        }
    }

    #[test]
    fn a_store_rehomed_before_another_failed_is_put_back() {
        let home = Home::new("stores");
        home.shared_install();
        let other = home.old().join("other.sqlite");
        std::fs::write(&other, "").unwrap();
        let entry = serde_json::json!({"store": other, "socket": home.0.join("o.sock")});
        home.put(".agent/run/daemons/1.json", &entry.to_string());
        let asked = Asked::default();
        *asked.refuse.borrow_mut() = Some("state.sqlite".into());
        moved(&home, &asked).unwrap_err();
        let rehomed: Vec<String> = (asked.said.take().into_iter())
            .filter_map(|line| Some(line.strip_prefix("rehome ")?.split(' ').next()?.to_owned()))
            .collect();
        let (other, own) = (
            home.new_home().join("other.sqlite"),
            home.new_home().join("state.sqlite"),
        );
        // `other` first, then the home's own, which fails; `other` back.
        let names = [&other, &own, &other].map(|store| store.display().to_string());
        assert_eq!(rehomed, names);
        assert!(!home.new_home().exists());
    }

    #[test]
    fn an_undo_cut_short_resumes_forward_from_what_is_still_done() {
        let home = Home::new("undo");
        home.shared_install();
        let other = home.old().join("other.sqlite");
        std::fs::write(&other, "").unwrap();
        let entry = serde_json::json!({"store": other, "socket": home.0.join("o.sock")});
        home.put(".agent/run/daemons/1.json", &entry.to_string());
        let asked = Asked::default();
        *asked.refuse.borrow_mut() = Some("state.sqlite".into());
        *asked.refuse_back.borrow_mut() = Some("other.sqlite".into());
        let stuck = moved(&home, &asked).unwrap_err();
        assert!(stuck.contains("moving it back failed too"), "{stuck}");
        // `other` is still rewritten, and the marker says so.
        let marker = crate::upgrade::lines(&home.new_home().join(MARKER));
        let line = format!(
            "{REHOMED}{}",
            home.new_home().join("other.sqlite").display()
        );
        assert!(marker.contains(&line), "{marker:?}");
        *asked.refuse.borrow_mut() = None;
        *asked.refuse_back.borrow_mut() = None;
        asked.said.take();
        moved(&home, &asked).unwrap();
        assert_moved(&home);
        // Only the store not rewritten is rewritten at the resume.
        let rehomed: Vec<String> = (asked.said.take().into_iter())
            .filter_map(|line| Some(line.strip_prefix("rehome ")?.split(' ').next()?.to_owned()))
            .collect();
        assert_eq!(
            rehomed,
            [home.new_home().join("state.sqlite").display().to_string()]
        );
    }

    #[test]
    fn a_fire_s_lock_is_kept_from_what_the_move_starts() {
        use std::os::fd::AsRawFd;
        let file = std::fs::File::open("/dev/null").unwrap();
        let fd = file.as_raw_fd();
        // SAFETY: flags of a descriptor this test owns.
        unsafe { libc::fcntl(fd, libc::F_SETFD, 0) };
        assert!(fire_lock(fd).is_some());
        // SAFETY: as above.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert_eq!(flags & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
    }

    #[test]
    fn a_store_in_sonny_s_own_folder_is_rewritten_where_it_is_folded() {
        let home = Home::new("folded");
        home.shared_install();
        let store = home.old().join("sonny/lookout.sqlite");
        std::fs::write(&store, "").unwrap();
        let entry = serde_json::json!({"store": store, "socket": home.0.join("l.sock")});
        home.put(".agent/run/daemons/1.json", &entry.to_string());
        let asked = Asked::default();
        moved(&home, &asked).unwrap();
        let folded = home.new_home().join("lookout.sqlite").display().to_string();
        assert!(
            (asked.said.borrow().iter()).any(|line| line.starts_with(&format!("rehome {folded} "))),
            "{:?}",
            asked.said.borrow()
        );
    }

    #[test]
    fn a_window_reopened_on_the_old_home_opens_on_the_new() {
        let home = Home::new("carried");
        let old = home.old().join("state.sqlite");
        let new = home.new_home().join("state.sqlite");
        let socket = |store: &Path| {
            let socket = agent_client::socket::default_socket(store).unwrap();
            socket.to_string_lossy().into_owned()
        };
        let given = |store: &Path, socket: String| -> Vec<String> {
            let store = store.to_string_lossy().into_owned();
            [
                "sonny",
                "--store",
                &store,
                "--socket",
                &socket,
                "--agent",
                "calc.lead",
            ]
            .map(String::from)
            .to_vec()
        };
        home.put(".sonny/state.sqlite", "store");
        assert_eq!(
            carried_in(&home.0, &given(&old, socket(&old))),
            Some(given(&new, socket(&new)))
        );
        // A socket the person chose moves with the home.
        let mine = home
            .old()
            .join("run/mine.sock")
            .to_string_lossy()
            .into_owned();
        let theirs = home
            .new_home()
            .join("run/mine.sock")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            carried_in(&home.0, &given(&old, mine)),
            Some(given(&new, theirs))
        );
        // An automation's daemon, given in its environment.
        let path = |path: &Path| path.to_string_lossy().into_owned();
        assert_eq!(
            environment_in(&home.0, path(&old), Some(socket(&old))),
            [("AGENT_STORE", path(&new)), ("AGENT_SOCKET", socket(&new))]
        );
        assert_eq!(
            environment_in(&home.0, path(&old), None),
            [("AGENT_STORE", path(&new))]
        );
        assert!(environment_in(&home.0, path(&new), Some(socket(&new))).is_empty());
        // A reopened window's draft, beside its store.
        home.put(".sonny/state.sqlite.drafts/1", "words");
        let draft = |dir: &Path| -> Vec<String> {
            let file = dir
                .join("state.sqlite.drafts/1")
                .to_string_lossy()
                .into_owned();
            ["sonny", "--draft-file", &file].map(String::from).to_vec()
        };
        assert_eq!(
            carried_in(&home.0, &draft(&home.old())),
            Some(draft(&home.new_home()))
        );
        // A fire's folder too.
        let fire = |dir: &Path| -> Vec<String> {
            let dir = dir.to_string_lossy().into_owned();
            ["sonny", "--trigger-fire", "--dir", &dir]
                .map(String::from)
                .to_vec()
        };
        home.put(".sonny/worktrees/demo.fix/a", "");
        let dir = home.old().join("worktrees/demo.fix");
        let moved = home.new_home().join("worktrees/demo.fix");
        assert_eq!(carried_in(&home.0, &fire(&dir)), Some(fire(&moved)));
        // Nothing to move: the new home's, or an old one still there.
        assert_eq!(carried_in(&home.0, &given(&new, socket(&new))), None);
        home.put(".agent/state.sqlite", "store");
        assert_eq!(carried_in(&home.0, &given(&old, socket(&old))), None);
    }

    #[test]
    fn a_path_moves_only_as_a_whole() {
        let pairs = vec![("/h/.agent".to_owned(), "/h/.sonny".to_owned())];
        assert_eq!(
            relocated_text(
                "/h/.agent /h/.agent/a \"/h/.agent\" /h/.agentx /x/h/.agent /h/.agent.b",
                &pairs
            ),
            "/h/.sonny /h/.sonny/a \"/h/.sonny\" /h/.agentx /x/h/.agent /h/.agent.b"
        );
        assert_eq!(
            relocated(Path::new("/h/.agent/a"), &pairs),
            Some(PathBuf::from("/h/.sonny/a"))
        );
        assert_eq!(relocated(Path::new("/h/.agentx/a"), &pairs), None);
        // What was in Sonny's own folder goes where the fold put it.
        let homes = Homes::of(Path::new("/h"));
        for (path, now) in [
            (
                "/h/.agent/sonny/programs/names/sonny-lookout",
                "/h/.sonny/programs/names/sonny-lookout",
            ),
            ("/h/.agent/sonny/links/a.json", "/h/.sonny/linked/a.json"),
            ("/h/.agent/links/sock", "/h/.sonny/links/sock"),
        ] {
            assert_eq!(
                relocated(Path::new(path), &homes.pairs),
                Some(PathBuf::from(now))
            );
            assert_eq!(relocated_text(path, &homes.pairs), now);
        }
    }
}
