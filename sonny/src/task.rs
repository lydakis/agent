//! A lead's tasks, each in a folder of its own: the `start_task` tool Sonny
//! answers makes the task a git worktree, then starts it there with the
//! daemon's `agent run`. A worktree starts at the last commit on a branch
//! of its own, with clones of the lead's build folders where the disk makes
//! them copy-on-write (seed.rs); outside git, the task shares the lead's
//! folder. With `own_folder`, the task gets an empty folder of its own
//! instead and makes there what it works in, as the person's tooling makes
//! a workspace, reading the lead's folder where it is. A task that could
//! not start leaves no folder behind, and the `remove_task` tool takes away
//! one that is done.
use agent_client::Client;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The task's folder, how its work comes back, and what undoes it.
struct Place {
    dir: PathBuf,
    /// The folder whose rules, roles and memory the task is told: the
    /// lead's, or its copy.
    told: PathBuf,
    note: Option<String>,
    undo: Undo,
    /// The lead's folder the task's is a copy of, and the copy's top: a
    /// brief that names a path in the one names it in the other.
    copy: Option<(PathBuf, PathBuf)>,
}

/// What a start that failed takes away: only what it made.
enum Undo {
    Nothing,
    Worktree {
        here: PathBuf,
        path: PathBuf,
        branch: String,
    },
    /// An empty folder of the task's own, and Sonny's record of it.
    Folder {
        path: PathBuf,
        record: PathBuf,
    },
}

/// A `start_task` call.
pub struct Start {
    pub name: String,
    /// What the task is for, in a few words the person knows the work by,
    /// noted beside its name; none for one the person starts, which shows
    /// its name.
    pub title: Option<String>,
    /// Everything the task needs.
    pub brief: String,
    pub profile: Option<String>,
    /// One of the person's `/permissions` rows to hold the task in, at
    /// least as tightly as its starter is held; without one, it works in
    /// its starter's sandbox, under its starter's gate.
    pub permissions: Option<String>,
    pub setup: bool,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub speed: Option<String>,
    /// An empty folder of the task's own, rather than a worktree or, outside
    /// git, the lead's folder itself.
    pub own_folder: bool,
    /// The lead's folder itself, rather than a worktree of it, as a
    /// project's tasks all work when its `task_in` says so.
    pub here: bool,
    /// A folder inside the lead's that the task works at instead of the
    /// lead's own, such as a repository it holds, of which the task then
    /// gets a worktree.
    pub folder: Option<String>,
    /// The task starting this one as its own helper, which builds on its
    /// work: in the repository it works in, unless `folder` or
    /// `own_folder` says otherwise, from the last commit on its branch.
    pub builds_on: Option<String>,
    /// What the agent commands run with beyond Sonny's own environment,
    /// when a window of Sonny's starts the task rather than an agent's
    /// shell, which has them already: the daemon it starts the task on,
    /// and the lead's model, effort and speed, which it inherits.
    pub env: Vec<(String, String)>,
    /// The lead a window of Sonny's starts the task for, which makes it
    /// that lead's task while its brief stays the person's words; an
    /// agent's shell starts tasks as its own agent.
    pub made_by: Option<String>,
    /// The daemon's providers, as its `ready` names them, from which the
    /// tools a task gets by default are known: null when none were read.
    pub providers: Value,
    /// The board the task works from, which it follows and its brief
    /// names.
    pub board: Option<String>,
}

/// Start the task `start` asks for in `project`, whose lead's folder is
/// `here`, for `starter`, the lead or a task of its line, whose mode it
/// works in, and say what started and how its work comes back.
pub fn start(here: &Path, project: &str, starter: &str, start: &Start) -> Result<String, String> {
    let short = start.name.trim();
    // A lead's name is never a task's.
    if short == "lead" || short.starts_with("lead.") || crate::project::is_lead(short) {
        return Err(format!(
            "{short:?} names a lead; give the task a name of its own"
        ));
    }
    let name = match short.strip_prefix(&format!("{project}.")) {
        Some(_) => short.to_owned(),
        None => format!("{project}.{short}"),
    };
    let name = name.as_str();
    if short.is_empty() || !branch_name(name) {
        return Err(format!("{short:?} is not a name a git branch can have"));
    }
    // An agent given other work moves to a folder NAME@TASK, which no
    // task's name may be.
    if short.contains('@') {
        return Err(format!(
            "{short:?} has an @; give the task a name without one"
        ));
    }
    // A workflow's workers are named so, and are no tasks.
    if crate::workflow::is_worker(name) {
        return Err(format!(
            "names starting {} are a workflow's agents'; give the task another",
            crate::workflow::WORKER
        ));
    }
    if start.brief.trim().is_empty() {
        return Err("a task starts with a brief".into());
    }
    // A folder another daemon's task works in is that task's, however its
    // name matches: never this one's to take over.
    if let Some(other) = other_store(name, started_on(start).as_deref()) {
        return Err(another_store(name, &other));
    }
    // The daemon's binary in an agent's shell; in a terminal, the one
    // Sonny would start.
    let agent = crate::agent_bin_or_missing()?;
    // A task cleaned up keeps its agent, and so its name; one that can't
    // be read is left to the start, which says what it found.
    if bot_record(&agent, &start.env, name).is_some_and(|bot| bot["name"] == name) {
        return Err(format!(
            "{name} is a task already, done or not: message it to give it more work, or give \
             this one another name"
        ));
    }
    let mut command = std::process::Command::new(&agent);
    command.envs(start.env.iter().map(|(key, value)| (key, value)));
    let config = crate::config_file::load()?;

    let info = crate::project::read(here)?;
    let mut flags = match &start.profile {
        Some(role) => vec!["--profile".to_owned(), role.clone()],
        None => vec!["--agents".to_owned()],
    };
    if let Some(model) = start.model.clone().filter(|m| !m.is_empty()) {
        flags.extend(["--model".to_owned(), model]);
    }
    if let Some(effort) = start.effort.clone().filter(|e| !e.is_empty()) {
        flags.extend(["--effort".to_owned(), effort]);
    }
    if let Some(speed) = start.speed.clone().filter(|s| !s.is_empty()) {
        flags.extend(["--speed".to_owned(), speed]);
    }
    // The lead's mode, whose sandbox the task works in, and Sonny's git for
    // it in a sandbox too unless the lead has none; and the lead's state
    // folder, which the task writes as the lead does.
    let lead = bot_record(&agent, &start.env, starter);
    // The task a helper builds on, by its folder's name: its own, or the
    // one it moved to once given other work.
    let worktrees = worktrees_in(&home_dir()?);
    let builds_on = (start.builds_on.as_deref()).map(|task| {
        (lead.as_ref())
            .and_then(|lead| moved_to(lead, &worktrees))
            .filter(|key| key.split_once('@').is_some_and(|(owner, _)| owner == task))
            .unwrap_or_else(|| task.to_owned())
    });
    // A helper works in the repository inside the lead's folder that its
    // task works in, unless told another.
    let theirs = match (&builds_on, start.own_folder) {
        (Some(task), false) if start.folder.is_none() => match recorded(task) {
            Some((source, Made::Worktree(repo))) if same(&source, here) => Some(repo),
            _ => None,
        },
        _ => None,
    };
    let theirs = theirs.map(|repo| repo.to_string_lossy().into_owned());
    let folder = (start.folder.as_deref())
        .or(theirs.as_deref())
        .filter(|f| !f.trim().is_empty());
    if folder.is_some() && (start.own_folder || info["task_in"] == "project") {
        return Err(match start.own_folder {
            true => "folder and own_folder each give the task its folder; give one".into(),
            false => "this project's tasks all work in this folder; start it without folder".into(),
        });
    }
    // Where in the lead's folder the task works: the lead's own place, or
    // the folder inside it named.
    let at = match folder {
        Some(folder) => {
            let at = inside(here, folder)?;
            // A repository's, which the task gets a worktree of: never
            // the lead's folder by another name, nor a folder git keeps,
            // which a task working in would write past what keeps it.
            if git(&at, &["rev-parse", "--show-toplevel"]).is_err() {
                return Err(format!(
                    "{folder} is not in a git repository; give folder only for one, whose \
                     worktree the task gets"
                ));
            }
            at
        }
        None => here.to_owned(),
    };
    // The worktree of the task a helper builds on, whose files it starts
    // with as they were at its last commit: files a task wrote.
    let mut helped = None;
    let mut written = false;
    let held = (lead.as_ref())
        .and_then(crate::approvals::mode)
        .unwrap_or_else(crate::approvals::default);
    // A row asked for holds it at least as tightly as its starter, or the
    // start is refused, never made looser in silence.
    let (mode, picked) = match start.permissions.as_deref().map(str::trim) {
        Some(row) => {
            let Some(found) = crate::approvals::find(row) else {
                return Err(format!(
                    "{row:?} is no /permissions mode; the modes are {}",
                    crate::approvals::names().join(", ")
                ));
            };
            if let Some(why) =
                (lead.as_ref()).and_then(|lead| crate::approvals::looser(&found, lead))
            {
                return Err(why);
            }
            (found.name, Some(found))
        }
        None => (held, None),
    };
    let state = match &lead {
        Some(lead) => crate::state::of(lead, starter),
        None => crate::state::folder(starter),
    };
    let confine = crate::approvals::sandbox(mode, here, None)
        .get("sandbox")
        .and_then(Value::as_str)
        != Some("danger-full-access");
    let mut place = match () {
        () if info["task_in"] == "project" => in_place(here, name, true),
        () if start.here && folder.is_none() => in_place(here, name, false),
        () if start.own_folder => own_folder(here, name)?,
        () => {
            // On the last commit of the branch of the task it helps, in
            // the repository the helper is made of, when it has one there.
            let base = (builds_on.as_deref()).and_then(|task| branch_of(&at, task));
            if let (Some(task), Some(_)) = (&builds_on, &base) {
                helped = worktree_of(&at, task);
                written = true;
            }
            worktree(&at, name, base.as_deref().unwrap_or("HEAD"), confine)?
        }
    };
    in_worktree(&place, &at)?;
    // A task given a folder writes the git folder of the repository its
    // worktree was made of, which must be inside the lead's, as the
    // lead's own is: not a repository elsewhere that a link or a `.git`
    // file there names, whenever it was put there.
    if at != here
        && let Some((_, path)) = &place.copy
    {
        let common = git(
            path,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .ok()
        .and_then(|dir| std::fs::canonicalize(dir).ok());
        let base = std::fs::canonicalize(here).unwrap_or_else(|_| here.to_owned());
        if !common.is_some_and(|common| common.starts_with(&base)) {
            undo(&place.undo);
            return Err(format!(
                "the repository at {} keeps its git folder outside this folder; start the \
                 task from a folder holding it",
                at.display()
            ));
        }
    }
    // A task in a folder inside the lead's is told the rules of the
    // folders above it too, which its worktree is not inside.
    // Recorded as the lead's, like an own folder, so its memory is the
    // lead's project's, whatever project the repository's folder is in,
    // with the checkout it was made from, which removes it.
    let mut recorded = None;
    // A worktree made now is this task's alone: a record a task of this
    // name left with its branch kept, removed on another daemon, is not
    // its own.
    let fresh = matches!(place.undo, Undo::Worktree { .. });
    if fresh
        && at == here
        && let Ok(record) = record_of(name)
    {
        let _ = std::fs::remove_file(record);
    }
    if at != here {
        place.told = at.clone();
        if let (Some((top, _)), Ok(record)) = (&place.copy, record_of(name))
            && (fresh || !record.exists())
        {
            let text = format!("{}\n{}\n", here.display(), top.display());
            let wrote = std::fs::create_dir_all(record.parent().unwrap_or(Path::new("/")))
                .and_then(|()| std::fs::write(&record, text));
            if let Err(e) = wrote {
                undo(&place.undo);
                return Err(format!("{}: {e}", record.display()));
            }
            recorded = Some(record);
        }
    }
    // Only a run that started can have made the task, which then keeps
    // its folder; anything that failed before leaves nothing behind.
    let failed = |place: &Place, ran: bool, error: String| {
        if !ran || !listed_on(&agent, &start.env, name) {
            undo(&place.undo);
            if let Some(record) = &recorded {
                let _ = std::fs::remove_file(record);
            }
        }
        Err(error)
    };
    // The lead's folder's setup script, run in the task's own folder, as
    // for a worktree; a task in the lead's folder has nothing to set up.
    // Never a repository's inside it: its `.agents`, unlike the lead's, is
    // no more kept from the lead's sandbox than the rest of it, and the
    // script runs outside any.
    // A helper's files on its task's branch are what a task wrote, so
    // setup never runs on them: the agent runs it in its own.
    let script = here.join(".agents/setup");
    if start.setup
        && written
        && script.exists()
        && let Some(note) = place.note.as_mut()
    {
        note.push_str(
            "; .agents/setup did not run on these files, which a task wrote: the task can \
             run it there if the work needs it",
        );
    }
    if start.setup && !written && place.dir != at && script.exists() {
        // Its output is not kept, however long a build runs: only the last
        // lines of its errors, which a failure shows.
        let mut setup = Command::new(&script);
        // The folder's own code, run outside any sandbox: none of the
        // keys Agent keeps, as a bot's shell has none.
        for key in kept_keys() {
            setup.env_remove(key);
        }
        setup
            .current_dir(&place.dir)
            .env("AGENT_SOURCE", &at)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let ran = run_keeping_tail(&mut setup);
        match ran {
            Ok((status, _)) if status.success() => {}
            Ok((_, tail)) => {
                let error = format!("{} failed:\n{}", script.display(), tail.join("\n"));
                return failed(&place, false, error);
            }
            Err(e) => return failed(&place, false, format!("{}: {e}", script.display())),
        }
    }
    // A new worktree takes clones of the lead's build folders only once
    // setup has run: setup runs outside any sandbox and must not run what
    // the lead's folders hold. A task's helper takes none: Sonny
    // writes nothing of its own among files a task wrote, whose links
    // could lead it out.
    if let (Undo::Worktree { path, .. }, Some((top, _)), false) =
        (&place.undo, &place.copy, written)
    {
        let seeded = crate::seed::seed(top, path);
        // Named so the person knows why the first build is quicker.
        if let (false, Some(note)) = (seeded.is_empty(), place.note.as_mut()) {
            let folders: Vec<_> = seeded.iter().map(|f| f.to_string_lossy()).collect();
            note.push_str(&format!(
                "; it starts with copy-on-write clones of {}",
                folders.join(", ")
            ));
        }
    }
    let lead_picks = Picks {
        model: env_of(start, "AGENT_MODEL"),
        effort: env_of(start, "AGENT_EFFORT"),
        speed: env_of(start, "AGENT_SPEED"),
    };
    let task_picks = Picks {
        model: None,
        effort: config.sonny.task_effort,
        speed: config.sonny.task_speed,
    };
    let flags: Vec<&String> = flags.iter().collect();
    // Roles are the lead's project's, which `info` names, as its files are
    // now: the ones the lead or the person picked from, even uncommitted,
    // never a worktree's copy as of its last commit, nor a folder inside.
    let roles = here;
    // The role first, so its model is named before the defaults fill one,
    // as `spawn_agent` and `agent run --profile` take it.
    let (flags, role_sandbox, taken) = match told(&place.told, roles, here, &info, &flags) {
        Ok(told) => told,
        Err(error) => return failed(&place, false, error),
    };
    let flags: Vec<&String> = flags.iter().collect();
    let mut flags = with_defaults(&info, &flags, lead_picks, task_picks);
    with_cache(&mut flags);
    let search = (
        config.agent.web_search,
        config.agent.web_search_off.as_slice(),
    );
    let taken = taken.unwrap_or_default();
    if let Err(error) = profile_flags(&mut flags, &taken, &start.providers, search) {
        return failed(&place, false, error);
    }
    // A task works in its lead's mode's sandbox: confined to its folder,
    // committing to its repository and running the commands the config
    // lets out of it, or, in `full`, unconfined, as nothing would answer a
    // call that asks to leave. Without a row of its own, no more than its
    // starter has; with one, under the gate the row adds to its starter's.
    let mut sandbox = crate::approvals::sandbox(mode, &place.dir, state.as_deref());
    match (&picked, &lead) {
        (None, Some(lead)) => crate::approvals::within(&mut sandbox, lead),
        (Some(row), lead) => {
            if let Some(approval) = crate::approvals::added(row, lead.as_ref()) {
                flags.extend(["--approval".to_owned(), approval.to_owned()]);
                let list = approved(row, &flags, lead.as_ref(), &taken, &start.providers, search);
                flags.extend(list.into_iter().flatten());
            }
        }
        (None, None) => {}
    }
    // The profile's own sandbox, never looser than the one it would get.
    if let Some(mode) = &role_sandbox
        && let Err(why) = agent_client::policy::with_sandbox(&mut sandbox, mode)
    {
        return failed(&place, false, format!("invalid_setting: {why}"));
    }
    for (key, value) in sandbox {
        // Asked for as the gate's `--approval never`.
        if key == "approval_policy" {
            continue;
        }
        let flag = match key.as_str() {
            "unix_sockets" => "--unix-socket".to_owned(),
            key => format!("--{key}"),
        };
        match value {
            Value::String(value) => flags.extend([flag, value]),
            Value::Bool(true) => flags.push(flag),
            Value::Array(values) => {
                for value in values.iter().filter_map(Value::as_str) {
                    flags.extend([flag.clone(), value.to_owned()]);
                }
            }
            _ => {}
        }
    }
    // The agents of its project, which its agent tools list and name.
    if let Some(namespace) = crate::project::namespace(name) {
        flags.extend(["--namespace".to_owned(), namespace.to_owned()]);
    }
    // What Sonny keeps on it: its title, the task it works on (the name
    // without the number one of a task's several agents ends in) and its
    // board.
    let task = match name.rsplit_once('.') {
        Some((task, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => task,
        _ => name,
    };
    flags.extend(["--metadata".to_owned(), metadata(task, start).to_string()]);
    // The profile it runs as, kept on it: the one asked for, else what the
    // project tells every task.
    if let Some(profile) =
        (start.profile.clone()).or_else(|| crate::project::task_profile(&info).ok())
    {
        flags.extend(["--profile-name".to_owned(), profile]);
    }
    // A path in the lead's folder would have the task write there instead
    // of in its copy, where nothing keeps it apart from the lead's work.
    let mut brief = vec![start.brief.clone()];
    let pwd = shell_pwd(start);
    let pwd = pwd.as_deref();
    // A helper's are where they were in its task's worktree.
    if let (Some(top), Some((_, worktree))) = (&helped, &place.copy) {
        brief = in_copy(&brief, top, worktree, pwd).0;
    }
    let (brief, moved) = match &place.copy {
        Some((from, to)) => in_copy(&brief, from, to, pwd),
        None => (brief, 0),
    };
    let mut brief = brief.join(" ");
    if let Some(board) = &start.board {
        brief.push_str(&board_line(board));
    }
    // The commons threads that share the brief's words, named under it.
    let brief = match (crate::commons::pointer_on(), std::env::var_os("HOME")) {
        (true, Some(home)) => crate::commons::pointed(
            Path::new(&home),
            &brief,
            env_of(start, crate::commons::POINTER_ENV),
        ),
        _ => brief,
    };
    let run = |mut command: Command, flags: &[String]| {
        command.args(["run", "--detach", "--new"]);
        if let Some(lead) = &start.made_by {
            for key in ["AGENT_BOT", "AGENT_BOT_ID", "AGENT_TURN"] {
                command.env_remove(key);
            }
            command.args(["--created-by", lead]);
        }
        // The brief goes in on stdin, never as an argument: Linux refuses an
        // argument of 128 KiB or more, and a pasted brief can be longer.
        agent_client::process::spawn(
            command
                .args(["--bot", name, "--workspace"])
                .arg(&place.dir)
                .args(flags)
                .args(["--", "-"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )
        .and_then(|child| given(child, brief.clone()))
    };
    let output = match run(command, &flags) {
        Ok(output) if output.status.success() => output,
        Ok(output) => {
            let said = String::from_utf8_lossy(&output.stderr);
            return failed(
                &place,
                true,
                format!("{name} did not start: {}", said.trim()),
            );
        }
        Err(e) => {
            return failed(&place, false, format!("running {}: {e}", agent.display()));
        }
    };
    let store = started_on(start);
    // Which daemon's task its folder in `~/.agent/worktrees` is, so no
    // other daemon's lead takes it over or counts it gone.
    if let Some(store) = &store
        && home_dir().is_ok_and(|home| place.dir.starts_with(worktrees_in(&home)))
    {
        let _ = record_store(name, store);
    }
    // Room for the folder it made, as `[sonny] task_worktrees` keeps the
    // newest, once it started, so a start that fails takes nothing away;
    // one in a folder already there makes none.
    let keep = config.sonny.task_worktrees;
    let made = matches!(place.undo, Undo::Worktree { .. } | Undo::Folder { .. });
    let removed = match (&store, home_dir()) {
        (Some(store), Ok(home)) if made && place.dir.starts_with(worktrees_in(&home)) => {
            let socket = env_of(start, "AGENT_SOCKET").map(PathBuf::from);
            match crate::daemon_paths(Some(store.clone()), socket) {
                Ok((store, socket)) => make_room(name, (&store, &socket), keep),
                Err(_) => Vec::new(),
            }
        }
        _ => Vec::new(),
    };
    if let Some(store) = &store {
        // Followed by the id it started with, which no agent given its
        // name later has: the board's work reaches it as it moves.
        let started: Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
        if let (Some(id), Some(board)) = (started["bot_id"].as_i64(), &start.board) {
            let follow = crate::board::works_from(board, Some(id));
            let _ = crate::lookout::subs::ensure(store, name, follow);
        }
    }
    let mut said = vec![format!(
        "Started {name}: {}",
        String::from_utf8_lossy(&output.stdout).trim()
    )];
    said.extend(place.note.clone());
    if !removed.is_empty() {
        said.push(format!(
            "Past [sonny] task_worktrees ({keep}), removed the worktrees of the least recently \
             active tasks, which stay open, each made again from its branch when work reaches \
             it: {}.",
            removed.join(", ")
        ));
    }
    if let (Some((from, to)), 1..) = (&place.copy, moved) {
        said.push(format!(
            "The brief named {} {moved} time{}; it names the task's copy {} instead.",
            shell_quote(from),
            if moved == 1 { "" } else { "s" },
            shell_quote(to)
        ));
    }
    Ok(said.join("\n"))
}

/// The metadata Sonny keeps on an agent `start` puts on `task`: its
/// title, its task and its board.
fn metadata(task: &str, start: &Start) -> Value {
    let mut kept = json!({TASK: task});
    if let Some(title) = &start.title {
        kept[crate::title::KEY] = json!(title);
    }
    if let Some(board) = &start.board {
        kept[BOARD] = json!(board);
    }
    kept
}

/// The key of an agent's metadata naming the task it works on, which
/// its task's other agents share.
pub const TASK: &str = "sonny.task";
/// The key naming the board a task's agent works from.
pub const BOARD: &str = "sonny.board";

/// Put the agent `bot`, one of `starter`'s in `project` whose lead's
/// folder is `here`, on the task `task` (whole) that `start` describes:
/// while it is idle, it moves to a fresh worktree on a new branch from
/// the last commit, `BOT@TASK`, its old folder and branch left as they
/// are, and takes the brief, with the task's title and board kept on it,
/// in one message, `earlier` kept as the titles of its tasks before. Outside
/// git, or where the project's tasks share its folder, it stays where it is.
pub fn give(
    here: &Path,
    project: &str,
    bot: &str,
    task: &str,
    start: &Start,
    earlier: &[String],
) -> Result<String, String> {
    let agent = crate::agent_bin_or_missing()?;
    let Some(record) = bot_record(&agent, &start.env, bot).filter(|record| record["name"] == bot)
    else {
        return Err(format!("{bot} is no agent of this daemon"));
    };
    // A lead keeps its project's folder.
    if crate::project::is_lead_record(&record) {
        return Err(format!(
            "{bot} is a project's lead, which works in the project's folder: message it"
        ));
    }
    if let Some(turn) = record["running_turn"].as_i64() {
        return Err(format!(
            "{bot} is in turn {turn}: give it this work once it is idle, or message it"
        ));
    }
    if start.brief.trim().is_empty() {
        return Err("a task starts with a brief".into());
    }
    // Its sandbox lets it write the repository it works in: one working in
    // another is started anew there instead.
    let elsewhere = (record["workspace"].as_str())
        .and_then(|dir| crate::approvals::repository(Path::new(dir)))
        .is_some_and(|theirs| {
            crate::approvals::repository(here).is_some_and(|ours| ours != theirs)
        });
    if elsewhere {
        return Err(format!(
            "{bot} works in another repository: start a new task for this one, or message it"
        ));
    }
    let info = crate::project::read(here)?;
    let shared =
        info["task_in"] == "project" || git(here, &["rev-parse", "--show-toplevel"]).is_err();
    // A key no agent's name is, and no folder or branch has yet.
    let short = task.strip_prefix(&format!("{project}.")).unwrap_or(task);
    let home = home_dir()?;
    let taken = |key: &str| {
        worktrees_in(&home).join(key).exists()
            || git(
                here,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("refs/heads/agent/{key}"),
                ],
            )
            .is_ok()
    };
    let key = (1..)
        .map(|n| match n {
            1 => format!("{bot}@{short}"),
            n => format!("{bot}@{short}-{n}"),
        })
        .find(|key| !taken(key))
        .unwrap_or_default();
    if !shared && !branch_name(&key) {
        return Err(format!("{key:?} is not a name a git branch can have"));
    }
    let mode = crate::approvals::mode(&record).unwrap_or_else(crate::approvals::default);
    let confine = crate::approvals::sandbox(mode, here, None)
        .get("sandbox")
        .and_then(Value::as_str)
        != Some("danger-full-access");
    let place = match shared {
        true => None,
        false => Some(worktree(here, &key, "HEAD", confine)?),
    };
    if let Some(place) = &place {
        in_worktree(place, here)?;
    }
    let store = started_on(start);
    // Its store noted first, so a folder whose agent moved in is never
    // another daemon's to take, even if Sonny stops before it hears back.
    if let (Some(store), Some(_)) = (&store, &place) {
        let _ = record_store(&key, store);
    }
    let pwd = shell_pwd(start);
    let (brief, _) = match place.as_ref().and_then(|place| place.copy.as_ref()) {
        Some((from, to)) => in_copy(std::slice::from_ref(&start.brief), from, to, pwd.as_deref()),
        None => (vec![start.brief.clone()], 0),
    };
    let mut brief = brief.join(" ");
    if let Some(board) = &start.board {
        brief.push_str(&board_line(board));
    }
    let mut command = Command::new(&agent);
    command
        .envs(start.env.iter().map(|(key, value)| (key, value)))
        .args(["run", "--detach", "--delivery", "reject", "--bot", bot]);
    if let Some(place) = &place {
        command.arg("--workspace").arg(&place.dir);
    }
    // A board it worked from before goes, unless this task has one.
    let mut kept = metadata(task, start);
    if start.board.is_none() {
        kept[BOARD] = Value::Null;
    }
    if !earlier.is_empty() {
        kept[crate::title::EARLIER] = json!(earlier);
    }
    command.args(["--metadata", &kept.to_string(), "--", "-"]);
    let ran = agent_client::process::spawn(
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )
    .and_then(|child| given(child, brief));
    let output = match ran {
        Ok(output) if output.status.success() => output,
        failed => {
            // Undone only when the daemon says the agent is not in it: an
            // answer lost after the move leaves the agent there.
            if let Some(place) = &place
                && bot_record(&agent, &start.env, bot)
                    .is_some_and(|now| now["workspace"].as_str() != place.dir.to_str())
            {
                undo(&place.undo);
            }
            return Err(match failed {
                Ok(output) => format!(
                    "{bot} did not take {task}: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
                Err(e) => format!("running {}: {e}", agent.display()),
            });
        }
    };
    if let Some(store) = &store {
        crate::board::left(store, bot, start.board.as_deref());
    }
    if let (Some(store), Some(board)) = (&store, &start.board) {
        let follow = crate::board::works_from(board, record["bot_id"].as_i64());
        let _ = crate::lookout::subs::ensure(store, bot, follow);
    }
    let mut said = vec![format!(
        "{bot} took {task}: {}",
        String::from_utf8_lossy(&output.stdout).trim()
    )];
    if let Some(place) = &place {
        said.push(format!(
            "It works in {} on agent/{key}; its folder before stays as it was.",
            place.dir.display()
        ));
    }
    // Room for the folder it moved to, as a start makes it.
    let keep = crate::config_file::load()?.sonny.task_worktrees;
    let removed = match (&store, &place) {
        (Some(store), Some(_)) => {
            let socket = env_of(start, "AGENT_SOCKET").map(PathBuf::from);
            match crate::daemon_paths(Some(store.clone()), socket) {
                Ok((store, socket)) => make_room(&key, (&store, &socket), keep),
                Err(_) => Vec::new(),
            }
        }
        _ => Vec::new(),
    };
    if !removed.is_empty() {
        said.push(format!(
            "Past [sonny] task_worktrees ({keep}), removed the worktrees of the least recently \
             active tasks, which stay open, each made again from its branch when work reaches \
             it: {}.",
            removed.join(", ")
        ));
    }
    Ok(said.join("\n"))
}

/// The task's folder in its worktree, made where the commit has none, and
/// checked to be the worktree's own; the worktree undone when it is not.
/// `at` is the lead's folder the task works from.
fn in_worktree(place: &Place, at: &Path) -> Result<(), String> {
    // A worktree's files come from commits a task can write, which may
    // make the lead's subfolder a link out of it: the task would then work
    // wherever it leads, with the sandbox's leave to write there. So each
    // folder down to the task's is opened without following a link, and
    // made when the commit has none, as when its last file was removed.
    if let Undo::Worktree { path, .. } = &place.undo {
        let below = place.dir.strip_prefix(path).ok().and_then(|below| {
            (below.components())
                .map(|part| match part {
                    std::path::Component::Normal(part) => Some(part),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()
        });
        let made = match below {
            Some(parts) => crate::git::folders(path, &parts, true).map_err(|e| e.to_string()),
            None => Err("not a folder inside it".to_owned()),
        };
        if let Err(e) = made {
            undo(&place.undo);
            return Err(format!(
                "{}: the task's folder in its worktree {}, leading out of it or no folder: {e}",
                place.dir.display(),
                path.display()
            ));
        }
    }
    // The task's folder in its worktree is the worktree's own, not one a
    // link committed in its place leads out of it to.
    if let Some((_, path)) = &place.copy {
        let tree = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        if !std::fs::canonicalize(&place.dir).is_ok_and(|dir| dir.starts_with(&tree)) {
            undo(&place.undo);
            return Err(format!(
                "{} is a link in the repository's last commit, leading out of it; start the \
                 task from a folder that is not",
                at.display()
            ));
        }
    }
    Ok(())
}

/// Whether two paths name one folder, links followed.
fn same(one: &Path, other: &Path) -> bool {
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_owned());
    real(one) == real(other)
}

/// The branch Sonny made the task `name` in the repository at `here`, on
/// which a task it starts begins, so it builds on its work; `None` for a
/// task Sonny made none there.
fn branch_of(here: &Path, name: &str) -> Option<String> {
    let branch = format!("agent/{name}");
    git(
        here,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .ok()?;
    Some(branch)
}

/// The tasks whose names start `prefix` with a branch checked out in the
/// repository at `here`.
pub(crate) fn worker_trees(here: &Path, prefix: &str) -> std::collections::BTreeSet<String> {
    let list = git(here, &["worktree", "list", "--porcelain"]).unwrap_or_default();
    (list.lines())
        .filter_map(|line| line.strip_prefix("branch refs/heads/agent/"))
        .filter(|name| name.starts_with(prefix))
        .map(str::to_owned)
        .collect()
}

/// Where the task `name`'s branch is checked out, in the repository at
/// `here`.
pub(crate) fn worktree_of(here: &Path, name: &str) -> Option<PathBuf> {
    let list = git(here, &["worktree", "list", "--porcelain"]).ok()?;
    let branch = format!("branch refs/heads/agent/{name}");
    (list.split("\n\n"))
        .find(|entry| entry.lines().any(|line| line == branch))
        .and_then(|entry| {
            entry
                .lines()
                .find_map(|line| line.strip_prefix("worktree "))
        })
        .map(PathBuf::from)
}

/// Whether git would take `name` for the branch `agent/NAME`.
fn branch_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && agent_client::process::status(
            Command::new("git")
                .args(["check-ref-format", "--branch", &format!("agent/{name}")])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        )
        .is_ok_and(|status| status.success())
}

/// What `child` makes of `input` on its stdin, written from a thread of
/// its own so a child that answers before reading it all never waits on
/// this one.
fn given(mut child: std::process::Child, input: String) -> std::io::Result<std::process::Output> {
    use std::io::Write;
    let writer = (child.stdin.take()).map(|mut stdin| {
        std::thread::spawn(move || {
            let _ = stdin.write_all(input.as_bytes());
        })
    });
    let output = child.wait_with_output();
    if let Some(writer) = writer {
        let _ = writer.join();
    }
    output
}

/// The store of the daemon a task is started on, beside which its title
/// and folder are noted: the one `start.env` names over Sonny's own.
fn started_on(start: &Start) -> Option<PathBuf> {
    crate::daemon_paths(env_of(start, "AGENT_STORE").map(PathBuf::from), None)
        .ok()
        .map(|(store, _)| store)
}

/// `key` as the task's agent commands see it: as `start` sets it, else as
/// Sonny has it.
/// The shell's own name for where it is, which may go through a link:
/// the one the start names, else this process's, when it is where it says.
fn shell_pwd(start: &Start) -> Option<PathBuf> {
    if let Some((_, pwd)) = start.env.iter().find(|(key, _)| key == "PWD") {
        return Some(PathBuf::from(pwd));
    }
    let (pwd, here) = (std::env::var_os("PWD")?, std::env::current_dir().ok()?);
    let pwd = PathBuf::from(pwd);
    (std::fs::canonicalize(&pwd).ok()? == std::fs::canonicalize(here).ok()?).then_some(pwd)
}

fn env_of(start: &Start, key: &str) -> Option<String> {
    (start.env.iter().find(|(k, _)| k == key))
        .map(|(_, value)| value.clone())
        .or_else(|| std::env::var(key).ok())
}

/// A model, effort and speed a task may start with.
#[derive(Default)]
pub(crate) struct Picks {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub speed: Option<String>,
}

/// The declarations `maker` passes on to the agents it makes.
fn passed_on(maker: Option<&Value>) -> impl Iterator<Item = &Value> + Clone {
    (maker.map(|maker| &maker["declared"]))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|tool| tool["inherit"] != false && tool["inherit"] != 0)
}

/// The run flags with `--tools` naming the daemon's tools a task whose
/// profile takes `taken` away gets, those `--tools` names, else its
/// model's defaults, none of them taken, and `--without` naming the tools
/// it goes without of those its maker passes on, Sonny's included: it
/// follows its maker's sets but those. Its own can't be known without the
/// daemon's providers or a model, and then it is not started: it would
/// get what its profile takes away.
fn profile_flags(
    flags: &mut Vec<String>,
    taken: &[String],
    providers: &Value,
    (search, off): (agent_client::config::WebSearch, &[String]),
) -> Result<(), String> {
    let at = |flags: &[String], name: &str| {
        flags.iter().position(|flag| {
            flag == name || flag.strip_prefix(name).is_some_and(|r| r.starts_with('='))
        })
    };
    let value = |flags: &[String], at: usize| match flags[at].split_once('=') {
        Some((_, value)) => value.to_owned(),
        None => flags.get(at + 1).cloned().unwrap_or_default(),
    };
    let own: Option<Vec<String>> = match at(flags, "--tools") {
        Some(named) => {
            let tools = value(flags, named);
            let width = if flags[named].contains('=') { 1 } else { 2 };
            flags.drain(named..(named + width).min(flags.len()));
            Some(
                (tools.split(','))
                    .filter(|t| !t.is_empty())
                    .map(str::to_owned)
                    .collect(),
            )
        }
        // Its model's defaults, which the CLI gives it, whole.
        None if taken.is_empty() => None,
        None => {
            let model = at(flags, "--model").map(|named| value(flags, named));
            match model.filter(|_| providers.is_object()) {
                Some(model) => Some(
                    agent_client::default_tools(providers, &model, search, off)
                        .into_iter()
                        .map(str::to_owned)
                        .collect(),
                ),
                None => {
                    return Err(format!(
                        "its profile takes away {}, and the tools it would get without them can't be told here",
                        taken.join(", ")
                    ));
                }
            }
        }
    };
    if let Some(own) = own {
        let mut tools: Vec<String> = Vec::new();
        for name in own {
            if !taken.contains(&name) && !tools.contains(&name) {
                tools.push(name);
            }
        }
        flags.extend(["--tools".to_owned(), tools.join(",")]);
    }
    // By name: an entry that is no tool's name, such as a command
    // pattern, takes none away.
    let named: Vec<&str> = (taken.iter())
        .map(String::as_str)
        .filter(|name| crate::declared::tool_named(name))
        .collect();
    flags.extend(["--without".to_owned(), named.join(",")]);
    Ok(())
}

/// The `--approve` list for the gate a task in `row` adds to its maker's,
/// as Sonny gates the row: the tools it will have, its own as the CLI picks
/// them (`--tools`, else its model's defaults) and the ones it inherits
/// from `maker` that Sonny gates, but those the row leaves ungated, such
/// as reads, and those its profile takes away (`taken`). A name `--tools`
/// gives that `maker` passes on is one it inherits. None when its tools
/// can't be known here, which leaves the list to the CLI.
fn approved(
    row: &crate::approvals::Mode,
    flags: &[String],
    maker: Option<&Value>,
    taken: &[String],
    providers: &Value,
    (search, off): (agent_client::config::WebSearch, &[String]),
) -> Option<[String; 2]> {
    let named = |name: &str| {
        let at = flags.iter().position(|flag| {
            flag == name || flag.strip_prefix(name).is_some_and(|r| r.starts_with('='))
        })?;
        match flags[at].split_once('=') {
            Some((_, value)) => Some(value.to_owned()),
            None => flags.get(at + 1).cloned(),
        }
    };
    // Its maker's declarations, those it passes on, but those taken away.
    let inherited: Vec<Value> = passed_on(maker)
        .filter(|tool| !taken.iter().any(|name| tool["name"] == name.as_str()))
        .cloned()
        .collect();
    let own: Vec<String> = match named("--tools") {
        Some(tools) => tools
            .split(',')
            .filter(|t| !t.is_empty() && !passed_on(maker).any(|tool| tool["name"] == *t))
            .map(str::to_owned)
            .collect(),
        None if providers.is_object() => {
            agent_client::default_tools(providers, &named("--model")?, search, off)
                .into_iter()
                .map(str::to_owned)
                .collect()
        }
        None => return None,
    };
    // Of those, the ones Sonny gates by name: a tool of a set no bot it
    // makes follows (a lead's) is not passed on.
    let mut tools = own;
    for name in inherited.iter().filter_map(|tool| tool["name"].as_str()) {
        if crate::served::GATED.contains(&name)
            && crate::declared::set_of(name) != Some(crate::declared::LEAD)
            && !tools.iter().any(|have| have == name)
        {
            tools.push(name.to_owned());
        }
    }
    let gate = crate::approvals::gate(row.name, &tools);
    let approve: Vec<&str> = (gate.get("approve").and_then(Value::as_array))
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    (!approve.is_empty()).then(|| ["--approve".to_owned(), approve.join(",")])
}

/// The run flags with the task's model, effort and speed, as [`picks`]
/// gives them, unless they name their own, as the call or its role
/// (--profile, which `told` names first) does. Standard needs no flag.
fn with_defaults(info: &Value, flags: &[&String], lead: Picks, task: Picks) -> Vec<String> {
    let mut flags: Vec<String> = flags.iter().map(|flag| flag.to_string()).collect();
    // A value flag is --flag VALUE or --flag=VALUE.
    let value = |flags: &[String], name: &str| -> Option<Option<String>> {
        let at = flags.iter().position(|flag| {
            flag == name || flag.strip_prefix(name).is_some_and(|r| r.starts_with('='))
        })?;
        Some(match flags[at].split_once('=') {
            Some((_, value)) => Some(value.to_owned()),
            None => flags.get(at + 1).cloned(),
        })
    };
    let (model, effort, speed) = (
        value(&flags, "--model"),
        value(&flags, "--effort"),
        value(&flags, "--speed"),
    );
    let named = Picks {
        model: model.clone().flatten(),
        effort: effort.clone().flatten(),
        speed: speed.clone().flatten(),
    };
    let picked = picks(info, named, lead, task);
    if let (None, Some(model)) = (model, picked.model) {
        flags.extend(["--model".to_owned(), model]);
    }
    if let (None, Some(effort)) = (effort, picked.effort) {
        flags.extend(["--effort".to_owned(), effort]);
    }
    if let (None, Some(speed)) = (speed, picked.speed.filter(|speed| speed != "standard")) {
        flags.extend(["--speed".to_owned(), speed]);
    }
    flags
}

/// The model, effort and speed a task starts with, and a workflow's
/// worker, with its caller as the lead: each `named` names, else the
/// project's `task_model` (`info`), else the lead's (`lead`); the
/// project's `task_effort`, else the config's `[sonny] task_effort`
/// (`task`), else the lead's own when the task runs its model; and the
/// speed the same way, from `task_speed` and `[sonny] task_speed`.
pub(crate) fn picks(info: &Value, named: Picks, lead: Picks, task: Picks) -> Picks {
    let project = |key: &str| info[key].as_str().map(str::to_owned);
    let model = (named.model)
        .or_else(|| project("task_model"))
        .or(lead.model.clone());
    let leads = model.is_some() && model == lead.model;
    let effort = (named.effort)
        .or_else(|| project("task_effort"))
        .or(task.effort)
        .or(lead.effort.filter(|_| leads));
    let speed = (named.speed)
        .or_else(|| project("task_speed"))
        .or(task.speed)
        .or(lead.speed.filter(|_| leads));
    Picks {
        model,
        effort,
        speed,
    }
}

/// The run flags with the prompt-cache lifetime Sonny gives the model it
/// names, unless they name their own, as a bot Sonny makes has it.
fn with_cache(flags: &mut Vec<String>) {
    let named = |name: &str| {
        let at = flags.iter().position(|flag| {
            flag == name || flag.strip_prefix(name).is_some_and(|r| r.starts_with('='))
        })?;
        Some(match flags[at].split_once('=') {
            Some((_, value)) => value.to_owned(),
            None => flags.get(at + 1).cloned().unwrap_or_default(),
        })
    };
    if named("--cache-ttl").is_some() {
        return;
    }
    if let Some(ttl) = named("--model").and_then(|model| agent_client::policy::cache_ttl(&model)) {
        flags.extend(["--cache-ttl".to_owned(), ttl.to_owned()]);
    }
}

/// What [`told`] gives: the run flags, and its role's sandbox and the
/// tools it takes away.
type Told = (Vec<String>, Option<String>, Option<Vec<String>>);

/// The run flags with what `--agents` or `--profile ROLE` would compose
/// for a task in `dir` given as `--instructions`, with what every task is
/// told (`task.md`, or the task profile the project `info` or the config
/// names) after it, and the role's model and tools unless the flags name
/// their own, so the role's model comes before the project's `task_model`
/// and the lead's, which `with_defaults` fills after; and the role's
/// sandbox and the tools it takes away, or with no role named, those the
/// task profile takes away ([`profile_flags`] takes them once the model is
/// known). Roles are found from `roles`. Other flags pass as
/// they are.
fn told(
    dir: &Path,
    roles: &Path,
    lead: &Path,
    info: &Value,
    flags: &[&String],
) -> Result<Told, String> {
    let mut kept = Vec::new();
    let (mut agents, mut profile) = (false, None);
    let mut flags = flags.iter().map(|flag| flag.as_str());
    while let Some(flag) = flags.next() {
        match flag {
            "--agents" => agents = true,
            "--profile" => profile = Some(flags.next().ok_or("--profile needs a ROLE")?),
            _ => match flag.strip_prefix("--profile=") {
                Some(role) => profile = Some(role),
                None => kept.push(flag.to_owned()),
            },
        }
    }
    if !agents && profile.is_none() {
        return Ok((kept, None, None));
    }
    // A value flag is --flag VALUE or --flag=VALUE.
    let named = |flag: &str| {
        (kept.iter()).any(|k| k.split_once('=').map_or(k.as_str(), |(name, _)| name) == flag)
    };
    if named("--instructions") || named("--instructions-file") {
        return Err("--agents and --profile compose instructions; --instructions sets them".into());
    }
    // What every task is told comes after any role, so its body is never
    // the role's too; its model and tools still apply when it is named.
    let task = crate::project::task_profile(info)?;
    let role = match profile {
        Some(name) => Some(crate::project::profile(roles, name)?),
        None => None,
    };
    // The same profile when it is the same file (a case-insensitive
    // filesystem gives `Worker` and `worker` one), or the same built-in.
    let told_after = |role: &&agent_client::policy::Profile| match &role.path {
        None => role.name == task,
        Some(path) => crate::project::profile(roles, &task).is_ok_and(|task| {
            let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
            task.path.is_some_and(|other| real(&other) == real(path))
        }),
    };
    // The memory of the lead's project, wherever the task works.
    let memory = agent_client::policy::memory_indexes(lead).map_err(|e| e.to_string())?;
    let instructions = crate::project::composed_as_task(
        dir,
        roles,
        info,
        role.as_ref().filter(|r| !told_after(r)),
        &memory,
    )?;
    let mut added = Vec::new();
    if let Some(role) = &role {
        if let Some(model) = role.model.as_ref().filter(|_| !named("--model")) {
            added.extend(["--model".to_owned(), model.clone()]);
        }
        if let Some(tools) = role.tools.as_ref().filter(|_| !named("--tools")) {
            added.extend(["--tools".to_owned(), tools.join(",")]);
        }
    }
    added.extend(["--instructions".to_owned(), instructions]);
    kept.extend(added);
    // What it goes without is its role's, or with none named, the task
    // profile's, which it is told and runs as.
    let (sandbox, taken) = match role {
        Some(role) => (role.sandbox, role.disallowed_tools),
        None => (None, crate::project::disallowed_tools(roles, &task)?),
    };
    Ok((kept, sandbox, taken))
}

/// `brief` with each path in the folder `from` turned into the same path
/// in its copy `to`, and how many were. A folder has more names than its
/// own: the one the lead's shell was given (`$PWD`, through a link), a
/// link in the home to it or a folder holding it (`~/projects` for
/// `/Volumes/projects`), each also from `~`, and macOS's `/tmp` for
/// `/private/tmp`.
fn in_copy(brief: &[String], from: &Path, to: &Path, pwd: Option<&Path>) -> (Vec<String>, usize) {
    let names = names(from, pwd);
    let to = to.to_string_lossy();
    let mut moved = 0;
    let brief = brief
        .iter()
        .map(|arg| {
            let (arg, count) = replace_paths(arg, &names, &to);
            moved += count;
            arg
        })
        .collect();
    (brief, moved)
}

/// Every name of the folder `from` a brief might use, longest first.
fn names(from: &Path, pwd: Option<&Path>) -> Vec<String> {
    let mut names = vec![from.to_path_buf()];
    let canonical = std::fs::canonicalize(from).unwrap_or_else(|_| from.to_owned());
    names.push(canonical.clone());
    // The shell's own name for where it is, which may go through a link.
    if let Some(pwd) = pwd {
        let here = std::fs::canonicalize(pwd).unwrap_or_default();
        if let Ok(below) = here.strip_prefix(&canonical) {
            let mut top = pwd.to_path_buf();
            for _ in below.components() {
                top.pop();
            }
            // Entered through a link to a folder inside it, what is left names
            // something else.
            if std::fs::canonicalize(&top).is_ok_and(|real| real == canonical) {
                names.push(top);
            }
        }
    }
    let home = home_dir().ok();
    // Links in the home to the folder, or to a folder holding it.
    if let Some(entries) = home.as_ref().and_then(|home| std::fs::read_dir(home).ok()) {
        for entry in entries.flatten() {
            let link = entry.path();
            if !entry.file_type().is_ok_and(|kind| kind.is_symlink()) {
                continue;
            }
            if let Ok(target) = std::fs::canonicalize(&link)
                && let Ok(below) = canonical.strip_prefix(&target)
            {
                names.push(within(&link, below));
            }
        }
    }
    let mut names: Vec<String> = names
        .iter()
        .flat_map(|name| {
            let name = name.to_string_lossy().into_owned();
            // macOS's `/tmp` and `/var` are `/private/tmp` and `/private/var`;
            // other folders under `/private` have no such second name.
            let short = name
                .strip_prefix("/private")
                .filter(|rest| rest.starts_with('/'))
                .filter(|rest| {
                    std::fs::canonicalize(rest)
                        .is_ok_and(|real| Some(real) == std::fs::canonicalize(&name).ok())
                });
            [Some(name.clone()), short.map(str::to_owned)]
        })
        .flatten()
        .collect();
    if let Some(home) = home
        .as_ref()
        .map(|home| home.to_string_lossy().into_owned())
    {
        let tilde: Vec<String> = names
            .iter()
            .filter_map(|name| name.strip_prefix(&home))
            .filter(|rest| rest.starts_with('/'))
            .map(|rest| format!("~{rest}"))
            .collect();
        names.extend(tilde);
    }
    names.retain(|name| name.len() > 1);
    names.sort_by_key(|name| std::cmp::Reverse(name.len()));
    names.dedup();
    names
}

/// `text` with each of `names` that stands as a whole path, or as the
/// start of one, turned into `to`; and how many were.
fn replace_paths(text: &str, names: &[String], to: &str) -> (String, usize) {
    // A name inside a longer one (`/proj` in `/projects`, `/proj+old` or
    // `/x/proj`) is another path. Names end at spaces and at what sets a path
    // apart in prose and commands: quotes, brackets, `=`, `:` and the like.
    let part_of_name = |c: char| {
        !c.is_whitespace()
            && !matches!(
                c,
                '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>'
            )
            && !matches!(c, ',' | ';' | ':' | '=' | '|' | '&' | '!' | '?' | '*')
    };
    let mut out = String::with_capacity(text.len());
    let mut count = 0;
    let mut rest = text;
    'scan: while !rest.is_empty() {
        let at_start = out.chars().next_back().is_none_or(|c| !part_of_name(c));
        if at_start {
            for name in names {
                if let Some(after) = rest.strip_prefix(name.as_str())
                    && ends_name(after, part_of_name)
                    && stays_inside(after, part_of_name)
                {
                    out.push_str(to);
                    count += 1;
                    rest = after;
                    continue 'scan;
                }
            }
        }
        let c = rest.chars().next().unwrap();
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    (out, count)
}

/// Whether the rest of a path, `after` the folder's name, stays inside the
/// folder: `/work/repo/../notes.md` names a file beside it, not in it.
fn stays_inside(after: &str, part_of_name: impl Fn(char) -> bool) -> bool {
    let end = after
        .find(|c: char| !part_of_name(c))
        .unwrap_or(after.len());
    let mut depth = 0usize;
    for part in after[..end].split('/') {
        match part {
            "" | "." => {}
            ".." => match depth.checked_sub(1) {
                Some(up) => depth = up,
                None => return false,
            },
            _ => depth += 1,
        }
    }
    true
}

/// Whether a name ends where `after` starts: at a `/` going on below it,
/// or at anything not part of a path, a sentence's last `.` or `,` too.
fn ends_name(after: &str, part_of_name: impl Fn(char) -> bool) -> bool {
    let mut chars = after.chars();
    match chars.next() {
        None | Some('/') => true,
        Some('.' | ',') => chars.next().is_none_or(char::is_whitespace),
        Some(c) => !part_of_name(c),
    }
}

/// The bot `name` as `inspect` gives it: none when it can't be read.
fn bot_record(agent: &Path, env: &[(String, String)], name: &str) -> Option<Value> {
    let output = agent_client::process::output(
        Command::new(agent)
            .envs(env.iter().map(|(key, value)| (key, value)))
            .args(["inspect", "--bot", name])
            .stdin(Stdio::null()),
    )
    .ok()?;
    serde_json::from_slice(&output.stdout).ok()
}

/// The tasks `starter` started in `project` that are still there, as the
/// daemon lists the bots of the project: none when it cannot say.
pub async fn still_there(client: &Client, project: &str, starter: &str) -> Vec<Value> {
    match listed(client, &format!("{project}.*")).await {
        Some(bots) => own(&bots, starter),
        None => Vec::new(),
    }
}

/// The folders Sonny made the tasks of `project`, from its lead's folder
/// `here`, whose task is no longer there, removed some other way than
/// `remove_task`, such as by `agent rm`: each by name and
/// the space it takes. Found without running anything in them: by their records, or
/// for the worktrees of `here`'s repository, by its list of them. None
/// when the agents can't be listed, so a task still there is never
/// counted gone.
pub async fn left_behind(client: &Client, here: &Path, project: &str) -> Vec<(String, Size)> {
    let Ok(home) = home_dir() else {
        return Vec::new();
    };
    let Some(bots) = listed(client, &format!("{project}.*")).await else {
        return Vec::new();
    };
    let folders = worktrees_in(&home);
    // This daemon's store, the one `client` reaches.
    let store = crate::daemon_paths(None, None).ok().map(|(store, _)| store);
    let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let here = real(here);
    // The worktrees git lists for the lead's repository, by their real paths.
    let worktrees: Vec<PathBuf> = git(&here, &["worktree", "list", "--porcelain"])
        .map(|list| {
            list.lines()
                .filter_map(|line| line.strip_prefix("worktree "))
                .map(|path| real(Path::new(path)))
                .collect()
        })
        .unwrap_or_default();
    let mut left = Vec::new();
    for entry in std::fs::read_dir(&folders).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(&format!("{project}."))
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
            || bots.iter().any(|bot| {
                bot["name"]
                    == name
                        .split_once('@')
                        .map_or(name.as_str(), |(owner, _)| owner)
            })
            || other_store(&name, store.as_deref()).is_some()
        {
            continue;
        }
        let path = entry.path();
        let ours = match recorded(&name) {
            Some((source, _)) => source == here,
            None => worktrees.contains(&real(&path)),
        };
        if ours {
            left.push((name, size(&path)));
        }
    }
    left.sort();
    left
}

/// The space a folder's files take, and whether all were counted: a
/// walk stops after [`SIZE_ENTRIES`], so a large build folder never
/// holds up a start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Size {
    pub bytes: u64,
    pub whole: bool,
}

const SIZE_ENTRIES: usize = 200_000;

/// What `dir` holds, links not followed.
fn size(dir: &Path) -> Size {
    let mut size = Size {
        bytes: 0,
        whole: true,
    };
    let mut folders = vec![dir.to_owned()];
    let mut seen = 0;
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            seen += 1;
            if seen > SIZE_ENTRIES {
                size.whole = false;
                return size;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                folders.push(entry.path());
            } else if meta.is_file() {
                size.bytes += meta.len();
            }
        }
    }
    size
}

impl std::fmt::Display for Size {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let over = if self.whole { "" } else { "over " };
        let bytes = self.bytes as f64;
        match self.bytes {
            0..1_000_000 => write!(f, "{over}{:.0} KB", bytes / 1e3),
            1_000_000..1_000_000_000 => write!(f, "{over}{:.0} MB", bytes / 1e6),
            _ => write!(f, "{over}{:.1} GB", bytes / 1e9),
        }
    }
}

/// Of `bots`, those `lead` made itself, side chats left out.
fn own(bots: &[Value], lead: &str) -> Vec<Value> {
    (bots.iter())
        .filter(|bot| bot["created_by"] == lead && bot["expire_ms"].is_null())
        // A workflow's workers are its run's, not tasks.
        .filter(|bot| !bot["name"].as_str().is_some_and(crate::workflow::is_worker))
        .cloned()
        .collect()
}

/// The line a task working from `board` finds under its brief.
pub fn board_line(board: &str) -> String {
    format!(
        "\n\nYou work from the board {board}: the commons tool with filter \
         {{\"board\": [\"{board}\"], \"state\": [\"open\"]}} lists its open work. Take one with a \
         reply doing take, close it with done and what you made, then take the next; you hear \
         of work opening there. The commons skill's Boards section says more."
    )
}

/// The agents of the task `name`, closed ones too, each by its number,
/// 0 for one that has none (an agent given the task's work, or its one
/// agent): those whose metadata names the task, and those started as its
/// numbered agents before metadata, by name. With them, the highest
/// number an agent of the name has, its agents given other work too, so a
/// new one takes a number none has.
pub async fn agents_of(client: &Client, name: &str) -> (Vec<(u64, Value)>, u64) {
    let numbered = format!("{name}.*");
    let (kept, named) = tokio::join!(
        every(client, json!({"metadata": {TASK: name}})),
        listed(client, &numbered)
    );
    let number = |bot: &Value| {
        (bot["name"].as_str()?.strip_prefix(name)?.strip_prefix('.'))
            .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))?
            .parse()
            .ok()
    };
    // A side chat carries its agent's metadata, and is no member.
    let mut agents: Vec<(u64, Value)> = (kept.into_iter().flatten())
        .filter(|bot| bot["expire_ms"].is_null())
        .map(|bot| (number(&bot).unwrap_or(0), bot))
        .collect();
    // By name, only those started before metadata: one whose metadata
    // names a task is that task's.
    let mut highest = 0;
    for bot in named.into_iter().flatten() {
        highest = highest.max(number(&bot).unwrap_or(0));
        if let Some(n) = number(&bot)
            && bot["metadata"][TASK].is_null()
            && !agents.iter().any(|(_, kept)| kept["name"] == bot["name"])
        {
            agents.push((n, bot));
        }
    }
    agents.sort_by_key(|(n, _)| *n);
    let highest = highest.max(agents.last().map_or(0, |(n, _)| *n));
    (agents, highest)
}

/// The daemon's records of the agents `name` matches, as `agent ls
/// --name` lists them, or None when it can't be read.
async fn listed(client: &Client, name: &str) -> Option<Vec<Value>> {
    every(client, json!({"name": name})).await
}

/// Every page of `bots` for `filter`, or None when it can't be read.
async fn every(client: &Client, filter: Value) -> Option<Vec<Value>> {
    let (mut bots, mut after) = (Vec::new(), Value::Null);
    loop {
        let mut ask = filter.clone();
        ask["after"] = after;
        ask["limit"] = json!(256);
        let page = client.request("bots", ask).await.ok()?;
        bots.extend(page["bots"].as_array()?.iter().cloned());
        after = page["next_after"].clone();
        if after.is_null() {
            return Some(bots);
        }
    }
}

/// Whether the agent `name`, which the daemon knew as `id` when given,
/// is closed or no longer there, as the daemon lists it: a board's item
/// it holds is then another's to take over. False when the daemon can't
/// be read, so no claim is taken from an agent still working.
pub async fn gone(client: &Client, name: &str, id: Option<i64>) -> bool {
    (listed(client, name).await).is_some_and(|bots| gone_from(&bots, name, id))
}

/// The profile the agent `name` runs as, on its record.
pub async fn profile(client: &Client, name: &str, id: Option<i64>) -> Option<String> {
    let bots = listed(client, name).await?;
    let bot = find(&bots, name, id)?;
    bot["profile"].as_str().map(str::to_owned)
}

/// The record of `name`, the one known as `id` when given.
fn find<'a>(bots: &'a [Value], name: &str, id: Option<i64>) -> Option<&'a Value> {
    (bots.iter()).find(|bot| {
        bot["name"] == name && id.is_none_or(|id| bot["bot_id"].as_i64().is_none_or(|i| i == id))
    })
}

/// [`gone`], from the daemon's listing `bots`.
fn gone_from(bots: &[Value], name: &str, id: Option<i64>) -> bool {
    find(bots, name, id).is_none_or(|bot| !bot["closed_ms"].is_null())
}

/// Whether the daemon `env` names, or this shell's, lists `name`: so when
/// it can't be read, to keep a task's folder. One whose start failed after
/// it was made keeps its folder, since a retry continues it there.
fn listed_on(agent: &Path, env: &[(String, String)], name: &str) -> bool {
    let Ok(output) = agent_client::process::output(
        Command::new(agent)
            .envs(env.iter().map(|(key, value)| (key, value)))
            .args(["ls", "--name", name])
            .stdin(Stdio::null()),
    ) else {
        return true;
    };
    match serde_json::from_slice::<Value>(&output.stdout) {
        Ok(Value::Array(bots)) => bots.iter().any(|bot| bot["name"] == name),
        // Unreadable: keep the folder rather than lose a task's work.
        _ => true,
    }
}

fn undo(undo: &Undo) {
    match undo {
        Undo::Nothing => {}
        Undo::Worktree { here, path, branch } => crate::git::unwind(here, path, branch),
        Undo::Folder { path, record } => {
            let _ = std::fs::remove_dir_all(path);
            let _ = std::fs::remove_file(record);
        }
    }
}

/// The lead's folder itself for the task `name`: as every task of the
/// project works, or `all` false, as the person asked for this one.
fn in_place(here: &Path, name: &str, all: bool) -> Place {
    Place {
        dir: here.to_owned(),
        told: here.to_owned(),
        note: Some(match all {
            true => {
                format!("{name}: works in this folder itself, as every task of this project does")
            }
            false => format!("{name}: works in this folder itself, beside its lead"),
        }),
        undo: Undo::Nothing,
        copy: None,
    }
}

fn home_dir() -> Result<PathBuf, String> {
    Ok(PathBuf::from(
        std::env::var_os("HOME").ok_or("HOME is not set")?,
    ))
}

/// Where tasks' worktrees are made: `worktrees` in the agent's home, for a
/// person whose `$HOME` is `home`.
fn worktrees_in(home: &Path) -> PathBuf {
    agent_client::config::home_in(home).join("worktrees")
}

/// The folder `folder` names inside `here`, by its real path: relative to
/// `here`, or absolute.
fn inside(here: &Path, folder: &str) -> Result<PathBuf, String> {
    let real = std::fs::canonicalize(here.join(folder)).map_err(|e| format!("{folder}: {e}"))?;
    let base = std::fs::canonicalize(here).unwrap_or_else(|_| here.to_owned());
    if !real.is_dir() || !real.starts_with(&base) {
        return Err(format!(
            "{folder} is not a folder inside {}",
            base.display()
        ));
    }
    Ok(real)
}

/// The checkout to run git in for the worktree `path`: `here`'s own, when
/// `path` is a worktree of its repository.
fn repository_of(here: &Path, path: &Path) -> Option<PathBuf> {
    let common = |dir: &Path| {
        git(
            dir,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .ok()
        .and_then(|dir| std::fs::canonicalize(dir).ok())
    };
    if let Some(mine) = common(here)
        && common(path) == Some(mine)
    {
        let top = git(here, &["rev-parse", "--show-toplevel"]).ok()?;
        return std::fs::canonicalize(top).ok();
    }
    None
}

/// Where Sonny records the lead's folder each task with a folder of its
/// own, or a worktree of a repository inside the lead's, was started
/// from, by the task's name: under a name no task's folder can have, as a
/// branch's part never starts with a dot.
fn record_of(name: &str) -> Result<PathBuf, String> {
    Ok(worktrees_in(&home_dir()?).join(".folders").join(name))
}

/// Where Sonny records which daemon's task each folder it made in
/// `~/.agent/worktrees` is, by the store that daemon serves: task names
/// are a project's and a task's, the same on every daemon of the person's,
/// and their folders one place for all.
fn store_record_of(name: &str) -> Result<PathBuf, String> {
    Ok(store_record_in(&home_dir()?, name))
}

fn store_record_in(home: &Path, name: &str) -> PathBuf {
    worktrees_in(home).join(".stores").join(name)
}

fn record_store(name: &str, store: &Path) -> std::io::Result<()> {
    record_store_in(&home_dir().map_err(std::io::Error::other)?, name, store)
}

fn record_store_in(home: &Path, name: &str, store: &Path) -> std::io::Result<()> {
    let record = store_record_in(home, name);
    std::fs::create_dir_all(record.parent().unwrap_or(Path::new("/")))?;
    std::fs::write(record, format!("{}\n", store.display()))
}

/// The store of the other daemon whose task the folder `name` is, when it
/// is there and recorded as another's than `store`'s.
fn other_store(name: &str, store: Option<&Path>) -> Option<PathBuf> {
    other_store_in(&home_dir().ok()?, name, store)
}

fn other_store_in(home: &Path, name: &str, store: Option<&Path>) -> Option<PathBuf> {
    let text = std::fs::read_to_string(store_record_in(home, name)).ok()?;
    let theirs = PathBuf::from(text.trim_end_matches('\n'));
    let folder = worktrees_in(home).join(name);
    let same = |store: &Path| {
        let canonical = |path: &Path| agent_client::socket::canonical_store(path).ok();
        store == theirs || canonical(store).is_some_and(|ours| Some(ours) == canonical(&theirs))
    };
    (folder.exists() && !store.is_some_and(same)).then_some(theirs)
}

fn another_store(name: &str, store: &Path) -> String {
    format!(
        "{name}'s folder is a task's of the daemon serving {}, not this one's; give this \
         task another name, or remove that one from a window on that daemon",
        store.display()
    )
}

/// What Sonny made a task it keeps a record of: recorded, as whatever the
/// task makes in its folder, a repository too, cannot tell.
#[derive(PartialEq)]
enum Made {
    /// An empty folder of its own.
    Own,
    /// A worktree of the repository checked out at this folder inside the
    /// lead's.
    Worktree(PathBuf),
}

/// The lead's folder the task `name` was started from, as Sonny recorded
/// it, and what Sonny made it.
fn recorded(name: &str) -> Option<(PathBuf, Made)> {
    recorded_in(&home_dir().ok()?, name)
}

fn recorded_in(home: &Path, name: &str) -> Option<(PathBuf, Made)> {
    let text = std::fs::read_to_string(worktrees_in(home).join(".folders").join(name)).ok()?;
    let mut lines = text.lines();
    let source = PathBuf::from(lines.next()?);
    let made = match lines.next()? {
        "own" => Made::Own,
        repo => Made::Worktree(PathBuf::from(repo)),
    };
    Some((source, made))
}

fn source_of(name: &str) -> Option<PathBuf> {
    recorded(name).map(|(source, _)| source)
}

/// The lead's folder a task's folder at or above `dir` was made from, when
/// Sonny recorded it, whose project the task works for.
pub fn source_folder(dir: &Path) -> Option<PathBuf> {
    let tasks = worktrees_in(&home_dir().ok()?);
    let tasks = std::fs::canonicalize(&tasks).unwrap_or(tasks);
    let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_owned());
    let name = dir.strip_prefix(&tasks).ok()?.components().next()?;
    source_of(name.as_os_str().to_str()?)
}

/// An empty folder of the task's own, beside the worktrees: what it works
/// in, such as a workspace the person's tooling makes, it makes there, and
/// it reads `here` where it is.
fn own_folder(here: &Path, name: &str) -> Result<Place, String> {
    let path = worktrees_in(&home_dir()?).join(name);
    let record = record_of(name)?;
    let undo = if path.exists() {
        // Left by a task of this name before: its own only if it was
        // started from this folder.
        if recorded(name) != Some((here.to_owned(), Made::Own)) {
            return Err(format!(
                "{} exists and is not the folder of a task of this one; pick another name",
                path.display()
            ));
        }
        Undo::Nothing
    } else {
        let made = std::fs::create_dir_all(&path)
            .and_then(|()| std::fs::create_dir_all(record.parent().unwrap_or(Path::new("/"))))
            .and_then(|()| std::fs::write(&record, format!("{}\nown\n", here.display())));
        let undo = Undo::Folder {
            path: path.clone(),
            record,
        };
        if let Err(e) = made {
            self::undo(&undo);
            return Err(format!("{}: {e}", path.display()));
        }
        undo
    };
    Ok(Place {
        dir: path.clone(),
        told: here.to_owned(),
        note: Some(format!(
            "{name}: works in {}, an empty folder of its own; it reads this folder, {}, where \
             it is, and makes in its own what it changes, as its brief says how",
            shell_quote(&path),
            shell_quote(here)
        )),
        undo,
        copy: None,
    })
}

/// A git worktree on branch agent/NAME at the last commit, in the lead's
/// subfolder of it. Outside git, the lead's folder, which the task shares.
///
/// `confine`: git runs in a sandbox, as for a lead with one.
fn worktree(here: &Path, name: &str, base: &str, confine: bool) -> Result<Place, String> {
    if git(here, &["rev-parse", "--show-toplevel"]).is_err() {
        return Ok(Place {
            note: Some(format!(
                "{name}: works in this folder itself, shared with you and its other tasks, since \
                 it is not a git repository; a task that needs a copy of its own, such as a \
                 workspace its tooling makes, takes own_folder"
            )),
            ..in_place(here, name, true)
        });
    }
    let top = PathBuf::from(git(here, &["rev-parse", "--show-toplevel"])?);
    let prefix = git(here, &["rev-parse", "--show-prefix"])?;
    let path = worktrees_in(&home_dir()?).join(name);
    let branch = format!("agent/{name}");
    let undo = if path.exists() {
        // Left by a task of this name before: its own only if it is a
        // worktree of this repository on the task's branch. A folder of a
        // task's own is not, and Sonny runs no git in what the task made.
        if recorded(name).is_some_and(|(_, made)| made == Made::Own) || !ours(here, &path, &branch)
        {
            return Err(format!(
                "{} exists and is not this repository's worktree on {branch}; pick another name",
                path.display()
            ));
        }
        Undo::Nothing
    } else if crate::git::plain(
        here,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .is_ok()
    {
        // Kept from a task of this name removed before, with commits not
        // merged: not this start's to make, nor to delete if it fails.
        return Err(format!(
            "branch {branch} already exists, kept from a task of this name; pick another name, \
             or delete it with `git branch -D {branch}` once its work is merged or not wanted"
        ));
    } else {
        let target = path.to_string_lossy();
        let args = ["worktree", "add", "-q", "-b", &branch, &target, base];
        let undo = Undo::Worktree {
            here: here.to_owned(),
            path: path.clone(),
            branch: branch.clone(),
        };
        match confine {
            true => {
                if let Err(e) = add_confined(sandboxer(), here, &branch, &path, Some(base)) {
                    self::undo(&undo);
                    let _ = std::fs::remove_dir_all(&path);
                    return Err(e);
                }
            }
            false => {
                // git takes back a worktree it could not finish, not the
                // branch it made for it.
                if let Err(e) = git(here, &args) {
                    self::undo(&undo);
                    let _ = std::fs::remove_dir_all(&path);
                    return Err(e);
                }
            }
        }
        undo
    };
    let dir = within(&path, Path::new(prefix.trim_end_matches('/')));
    Ok(Place {
        told: dir.clone(),
        dir,
        note: Some(format!(
            "{name}: a worktree at {} on branch {branch}, from the last commit (uncommitted \
             changes here are not in it); its commits are on {branch} here as it makes \
             them",
            shell_quote(&path)
        )),
        undo,
        copy: Some((top, path)),
    })
}

/// A worktree of `here`'s repository for the workflow worker `name`, on
/// the branch agent/NAME from the last commit, as a task's is made, or the
/// one it was given before, when its run is picked up again: the folder
/// it works at in it. Outside git, `here` itself. Taken away once its run
/// ends, as `remove_task` takes a task's, its branch kept while it holds
/// commits not merged.
pub(crate) fn worker_tree(here: &Path, name: &str, confine: bool) -> Result<PathBuf, String> {
    if let Some(path) = worktree_of(here, name) {
        let prefix = git(here, &["rev-parse", "--show-prefix"]).unwrap_or_default();
        let dir = within(&path, Path::new(prefix.trim_end_matches('/')));
        return inside_tree(&path, dir);
    }
    let place = worktree(here, name, "HEAD", confine)?;
    match &place.undo {
        Undo::Worktree { path, .. } => {
            inside_tree(path, place.dir.clone()).inspect_err(|_| undo(&place.undo))
        }
        _ => Ok(place.dir),
    }
}

/// What [`restore_in`] found of a task's worktree.
#[derive(Debug, PartialEq)]
pub(crate) enum Again {
    /// There: never gone, or made again meanwhile by another caller.
    There,
    /// Made again at its path from its branch, in the repository at this
    /// folder.
    Restored(PathBuf),
}

/// Why a task's worktree is not made again.
#[derive(Debug, PartialEq)]
pub(crate) enum Lost {
    /// Not a worktree Sonny makes again: a folder of the task's own,
    /// another daemon's task's, or its task's folder there without the
    /// folder asked for.
    NotOurs,
    /// No repository it can be of holds its branch any more.
    NoBranch,
    /// git could not make it: what it said.
    Failed(String),
}

/// The worktree of the task `name`, removed past `[sonny] task_worktrees`
/// with its branch kept, made again at its path in `home`'s
/// `~/.agent/worktrees` from the branch `agent/NAME`, as the Codex app
/// restores a worktree it cleaned up: `workspace` is the folder in it its
/// agent works at, made too when the branch's last commit has none. The
/// branch is looked for in the repository Sonny recorded the task made of,
/// else in the folders of `places` (the agents above it), the first that
/// holds it. As a task's worktree is made: git in the sandbox with
/// `confine`, none of the repository's code run outside it, and no setup,
/// since the branch's files are what a task wrote. One at a time, by the
/// task's lock beside the worktrees, so callers at once make it once; it is then the
/// daemon's at `store`, and counts toward `task_worktrees` again.
pub(crate) fn restore_in<P>(
    home: &Path,
    name: &str,
    workspace: &Path,
    places: &[PathBuf],
    confine: bool,
    store: &Path,
    admit: impl FnOnce() -> P,
) -> Result<Again, Lost> {
    let folders = worktrees_in(home);
    let path = folders.join(name);
    let branch = format!("agent/{name}");
    // Its own lock, so a checkout that hangs holds up no other task's.
    let lock = folders.join(".restoring").join(name);
    let _lock = locked(&lock).map_err(Lost::Failed)?;
    if workspace.is_dir() {
        return Ok(Again::There);
    }
    if path.exists() {
        return Err(Lost::NotOurs);
    }
    // Recorded as another daemon's task's.
    if let Ok(text) = std::fs::read_to_string(store_record_in(home, name)) {
        let theirs = PathBuf::from(text.trim_end_matches('\n'));
        let canonical = |path: &Path| agent_client::socket::canonical_store(path).ok();
        let same = theirs == store
            || canonical(store).is_some_and(|ours| Some(ours) == canonical(&theirs));
        if !same {
            return Err(Lost::NotOurs);
        }
    }
    let mut places = places.to_vec();
    match recorded_in(home, name) {
        Some((_, Made::Own)) => return Err(Lost::NotOurs),
        Some((_, Made::Worktree(repo))) => places.insert(0, repo),
        None => {}
    }
    // Its git runs in a place among the processes Sonny runs for agents,
    // waited for only once the folder is its to make.
    let _place = admit();
    let held = format!("refs/heads/{branch}");
    let Some(here) =
        (places.iter()).find(|dir| git(dir, &["rev-parse", "--verify", "--quiet", &held]).is_ok())
    else {
        return Err(Lost::NoBranch);
    };
    let repo = PathBuf::from(git(here, &["rev-parse", "--show-toplevel"]).map_err(Lost::Failed)?);
    let target = path.to_string_lossy();
    // A registration left of it, as when its folder was deleted by hand,
    // which git adds no worktree over, is let go first.
    let _ = git(&repo, &["worktree", "remove", "--force", &target]);
    let unwind = |e: String| {
        let _ = git(
            &repo,
            &["worktree", "remove", "--force", "--force", &target],
        );
        let _ = std::fs::remove_dir_all(&path);
        Lost::Failed(e)
    };
    match confine {
        true => add_confined(sandboxer(), &repo, &branch, &path, None),
        false => git(&repo, &["worktree", "add", "-q", &target, &branch]).map(drop),
    }
    .map_err(unwind)?;
    // The folder in it as the worktree is spelled: the daemon records a
    // workspace by its real path, which a link in the home's path makes
    // other than the worktree's.
    let real = std::fs::canonicalize(&path).map_err(|e| unwind(format!("{target}: {e}")))?;
    let at = match workspace.strip_prefix(&real) {
        Ok(below) => path.join(below),
        Err(_) => workspace.to_owned(),
    };
    inside_tree(&path, at).map_err(unwind)?;
    let _ = record_store_in(home, name, store);
    Ok(Again::Restored(repo))
}

/// `file`, made when missing, locked for this caller alone until the file
/// it gives back closes.
fn locked(file: &Path) -> Result<std::fs::File, String> {
    use std::os::fd::AsRawFd;
    let failed = |e: std::io::Error| format!("{}: {e}", file.display());
    std::fs::create_dir_all(file.parent().unwrap_or(Path::new("/"))).map_err(failed)?;
    let opened = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(file)
        .map_err(failed)?;
    // SAFETY: flock on a descriptor `opened` owns and keeps open; closing
    // it lets go.
    match unsafe { libc::flock(opened.as_raw_fd(), libc::LOCK_EX) } {
        0 => Ok(opened),
        _ => Err(failed(std::io::Error::last_os_error())),
    }
}

/// `dir`, a folder in the worktree at `tree`, as a task's is checked: each
/// folder down to it opened without following a link, and made when the
/// commit has none, and it, followed, still inside the worktree.
fn inside_tree(tree: &Path, dir: PathBuf) -> Result<PathBuf, String> {
    let parts = (dir.strip_prefix(tree).ok()).and_then(|below| {
        (below.components())
            .map(|part| match part {
                std::path::Component::Normal(part) => Some(part),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()
    });
    let made = match parts {
        Some(parts) => crate::git::folders(tree, &parts, true).map_err(|e| e.to_string()),
        None => Err("not a folder inside it".to_owned()),
    };
    let real = std::fs::canonicalize(tree).unwrap_or_else(|_| tree.to_owned());
    match made {
        Ok(_) if std::fs::canonicalize(&dir).is_ok_and(|d| d.starts_with(&real)) => Ok(dir),
        Ok(_) => Err(format!(
            "{} is a link in the repository's last commit, leading out of its worktree",
            dir.display()
        )),
        Err(e) => Err(format!(
            "{}: the folder in its worktree {}, leading out of it or no folder: {e}",
            dir.display(),
            tree.display()
        )),
    }
}

/// Whether a worktree holds a submodule checked out, which git will not
/// remove unless forced, since the submodule's repository goes with it.
/// Git's own check (`validate_no_submodules`), run in the sandbox, as
/// removal skips git's with `--force`: a `modules` folder in the
/// worktree's git folder, or a submodule in its index with a `.git`.
fn has_submodules(path: &Path) -> Result<bool, String> {
    let git_dir = confined(path, &["rev-parse", "--absolute-git-dir"], &[])?;
    if Path::new(&git_dir).join("modules").is_dir() {
        return Ok(true);
    }
    let staged = confined_bytes(
        path,
        &["--no-optional-locks", "ls-files", "--stage", "-z"],
        &[],
    )?;
    // By the bytes of each name, which need not be UTF-8.
    use std::os::unix::ffi::OsStrExt;
    Ok(staged
        .split(|byte| *byte == 0)
        .filter_map(|entry| entry.strip_prefix(b"160000 "))
        .filter_map(|entry| Some(&entry[entry.iter().position(|byte| *byte == b'\t')? + 1..]))
        .any(|name| agent_client::policy::git_entry(&path.join(std::ffi::OsStr::from_bytes(name)))))
}

/// A worktree of `here`'s repository at `path` on `branch`, made new from
/// `base`, or, with none, the branch already there, made by git running
/// none of the repository's code (no checkout, hook or
/// fsmonitor), then checked out with `agent` (none: no sandbox here) in
/// the sandbox, writing only the worktree and its own git folder, off the
/// network (an LFS file comes from the objects the repository holds). The
/// checkout is what runs the repository's filters and its post-checkout
/// hook, which a repository an agent made inside the lead's folder holds
/// as the agent wrote them. The shared git folder is never written from
/// the sandbox, so its config need not be one the sandbox can keep
/// read-only, as one that includes other files is not.
fn add_confined(
    agent: Option<&Path>,
    here: &Path,
    branch: &str,
    path: &Path,
    base: Option<&str>,
) -> Result<(), String> {
    let target = path.to_string_lossy();
    let add = ["worktree", "add", "-q", "--no-checkout"];
    let add: Vec<&str> = match base {
        Some(base) => [&add[..], &["-b", branch, &target, base]].concat(),
        None => [&add[..], &[&*target, branch]].concat(),
    };
    crate::git::plain(here, &add)?;
    let own = crate::git::plain(path, &["rev-parse", "--absolute-git-dir"])?;
    let own = std::fs::canonicalize(own.trim()).map_err(|e| format!("{own}: {e}"))?;
    // The folders a sandbox keeps read-only at its top, agents' settings,
    // that the commit holds: git writes them as the commit has them, which
    // a repository's hook or filter could write too, as it could any
    // tracked file. Not `.git`, Sonny's own link to the worktree's folder.
    let mut tracked = Vec::new();
    for name in agent_client::PROTECTED
        .iter()
        .filter(|name| **name != ".git")
    {
        let listed =
            crate::git::plain(path, &["ls-tree", "-d", "--name-only", "HEAD", "--", name])?;
        if listed.lines().any(|line| line == *name) {
            let folder = path.join(name);
            std::fs::create_dir_all(&folder).map_err(|e| format!("{}: {e}", folder.display()))?;
            tracked.push(folder);
        }
    }
    let mut writable = vec![path, own.as_path()];
    writable.extend(tracked.iter().map(PathBuf::as_path));
    confined_in(agent, path, &["checkout", "-f", "-q"], &writable).map(drop)
}

/// The bot `name` as the daemon lists it.
pub async fn record_of_bot(client: &Client, name: &str) -> Option<Value> {
    let bots = listed(client, name).await?;
    bots.into_iter().find(|bot| bot["name"] == name)
}

/// Whether `path` is a worktree of the repository `here` is in, on `branch`.
fn ours(here: &Path, path: &Path, branch: &str) -> bool {
    let common = |dir: &Path| {
        git(
            dir,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .ok()
        .and_then(|dir| std::fs::canonicalize(dir).ok())
    };
    common(path).is_some_and(|theirs| common(here) == Some(theirs))
        && git(path, &["branch", "--show-current"]).is_ok_and(|current| current == branch)
}

/// git in `dir` as Sonny runs it outside a sandbox: none of the
/// repository's hooks, fsmonitor or transports runs ([`crate::git::plain`]).
pub fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    crate::git::plain(dir, args)
}

/// git in `dir`, a repository an agent may have written, run as an
/// agent's command is: git runs a repository's hooks and the programs its
/// config names (an fsmonitor, a filter), even to list its files, so in a
/// sandbox writing only `writable` (none: read-only), off the network and
/// so every Unix socket, the daemon's too, as Codex's agents run git
/// (#597). As Sonny itself on a machine with no sandbox, where no agent is
/// confined either.
pub fn confined(dir: &Path, args: &[&str], writable: &[&Path]) -> Result<String, String> {
    let out = confined_bytes(dir, args, writable)?;
    Ok(String::from_utf8_lossy(&out).trim().to_owned())
}

/// [`confined`]'s output as git wrote it, for output split on NULs.
pub fn confined_bytes(dir: &Path, args: &[&str], writable: &[&Path]) -> Result<Vec<u8>, String> {
    confined_in(sandboxer(), dir, args, writable)
}

/// [`confined_bytes`] with Agent's binary `agent` running the sandbox, or
/// none.
fn confined_in(
    agent: Option<&Path>,
    dir: &Path,
    args: &[&str],
    writable: &[&Path],
) -> Result<Vec<u8>, String> {
    let git = crate::git::git_program();
    let mut command = match agent {
        Some(agent) => {
            let mut command = Command::new(agent);
            command.arg("sandbox");
            for path in writable {
                command.arg("--writable").arg(path);
            }
            command.arg("--").arg(git);
            command
        }
        None => Command::new(git),
    };
    command
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    // None of the keys Agent keeps, as a bot's shell has none.
    for key in kept_keys() {
        command.env_remove(key);
    }
    // git about `dir` alone: a hook's `GIT_DIR` and the like would name
    // another repository.
    for key in crate::git::LOCATING {
        command.env_remove(key);
    }
    let output =
        agent_client::process::output(&mut command).map_err(|e| format!("running git: {e}"))?;
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git {}: {}", args.join(" "), said.trim()));
    }
    Ok(output.stdout)
}

/// Agent's binary, when it runs a sandbox on this machine, found once: one
/// that ran git in it, which says its version.
fn sandboxer() -> Option<&'static Path> {
    static FOUND: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    FOUND
        .get_or_init(|| {
            let agent = crate::agent_bin()?;
            agent_client::process::output(
                Command::new(&agent)
                    .args(["sandbox", "--"])
                    .arg(crate::git::git_program())
                    .arg("--version")
                    .stdin(Stdio::null()),
            )
            .is_ok_and(|out| out.status.success() && out.stdout.starts_with(b"git version"))
            .then_some(agent)
        })
        .as_deref()
}

/// The folder in `copy` at `prefix`, without the trailing slash an empty
/// one would add.
fn within(copy: &Path, prefix: &Path) -> PathBuf {
    match prefix.as_os_str().is_empty() {
        true => copy.to_owned(),
        false => copy.join(prefix),
    }
}

/// The provider credentials this process may hold, as the daemon keeps
/// them from a bot's shell: the well-known keys, Bedrock's, the key a
/// provider in `AGENT_PROVIDER` names, and what `~/.agent/keys/env` sets.
pub(crate) fn kept_keys() -> Vec<String> {
    let mut keys: Vec<String> = [
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "OPENROUTER_API_KEY",
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_SESSION_TOKEN",
        "AWS_BEARER_TOKEN_BEDROCK",
    ]
    .map(String::from)
    .into();
    keys.extend(provider_keys(
        &std::env::var("AGENT_PROVIDER").unwrap_or_default(),
    ));
    if let Some(file) = agent_client::env_file::path()
        && let Ok(set) = agent_client::env_file::read(&file)
    {
        keys.extend(set.iter().map(|(key, _)| key.clone()));
        let named = set.iter().find(|(key, _)| key == "AGENT_PROVIDER");
        keys.extend(
            named
                .map(|(_, specs)| provider_keys(specs))
                .unwrap_or_default(),
        );
    }
    keys
}

/// The key variables `NAME=FAMILY,URL,KEY_ENV` specs name.
fn provider_keys(specs: &str) -> Vec<String> {
    (specs.split_whitespace())
        .filter_map(|spec| spec.split(',').nth(2))
        .filter(|key| !key.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Run `command`, its errors piped, to its exit, with the last lines of
/// its errors ([`tail`]). A process it leaves running in the background
/// may hold the pipe open for as long as it runs: once `command` exits,
/// what was read within a second is what is kept, and the reading goes on
/// in the background until the pipe closes.
fn run_keeping_tail(
    command: &mut Command,
) -> std::io::Result<(std::process::ExitStatus, Vec<String>)> {
    let mut child = agent_client::process::spawn(command)?;
    let lines = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
    let (read, done) = std::sync::mpsc::channel::<()>();
    if let Some(stderr) = child.stderr.take() {
        let lines = lines.clone();
        std::thread::spawn(move || {
            tail_into(stderr, &lines);
            drop(read);
        });
    } else {
        drop(read);
    }
    let status = child.wait()?;
    let _ = done.recv_timeout(std::time::Duration::from_secs(1));
    let kept = lines.lock().map(|l| l.iter().cloned().collect());
    Ok((status, kept.unwrap_or_default()))
}

/// The last 20 lines with words `stream` writes, each cut to 1000 bytes,
/// read to its end without keeping the rest.
#[cfg(test)]
fn tail(stream: impl std::io::Read) -> Vec<String> {
    let lines = std::sync::Mutex::new(std::collections::VecDeque::new());
    tail_into(stream, &lines);
    lines.into_inner().unwrap().into()
}

/// [`tail`], kept in `lines` as it is read.
fn tail_into(
    stream: impl std::io::Read,
    lines: &std::sync::Mutex<std::collections::VecDeque<String>>,
) {
    use std::io::BufRead;
    let mut reader = std::io::BufReader::new(stream);
    let mut line = Vec::new();
    loop {
        line.clear();
        // A longer line is read as several.
        match std::io::Read::take(&mut reader, 1000).read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let text = String::from_utf8_lossy(&line).trim_end().to_owned();
        if text.is_empty() {
            continue;
        }
        let Ok(mut lines) = lines.lock() else { return };
        if lines.len() == 20 {
            lines.pop_front();
        }
        lines.push_back(text);
    }
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', r"'\''"))
}

/// A `remove_task` call: close the task, done, as `close_agent` does, and
/// remove the worktree Sonny made it, once its changes are committed, its
/// branch kept unless merged; a folder of its own only with `discard`, once
/// the task says its work is pushed. `discard` removes them anyway. The
/// agent and its history stay: only the person deletes those, by hand. A
/// task still working is left as it is. For a task no longer there, removes
/// the folder it left. Says what was done and what was kept; it is closed
/// first, so it is done, on the daemon at `store` and `socket`. Without
/// `close`, only its folder goes, with the same checks: the task stays
/// open with its follows, its worktree made again from its branch when
/// work reaches it (`restore`).
pub fn remove(
    here: &Path,
    asked: &str,
    discard: bool,
    close: bool,
    (store, socket): (&Path, &Path),
) -> Result<String, String> {
    let agent = crate::agent_bin_or_missing()?;
    // The agent, and the folder to remove: closing it, the one it works
    // in, its own or the NAME@TASK one it moved to once given other work;
    // otherwise the folder named, its agent's only while the agent works
    // there, and none of a NAME@TASK folder's closes it.
    let worktrees = worktrees_in(&home_dir()?);
    let (name, given) = match asked.split_once('@') {
        Some((owner, _)) => (owner, true),
        None => (asked, false),
    };
    let close = close && !given;
    let found = listing(&agent, (store, socket), name)?;
    let moved = (found.as_ref()).and_then(|bot| moved_to(bot, &worktrees));
    let key = match (close, &moved) {
        (true, Some(moved))
            if moved
                .split_once('@')
                .is_some_and(|(owner, _)| owner == name) =>
        {
            moved.clone()
        }
        _ => asked.to_owned(),
    };
    let key = key.as_str();
    let found = found.filter(|_| moved.as_deref().is_none_or(|moved| moved == key));
    let branch = format!("agent/{key}");
    let path = worktrees.join(key);
    if let Some(other) = other_store(key, Some(store)) {
        return Err(another_store(key, &other));
    }
    let (worktree, folder) = match (path.exists(), recorded(key)) {
        (false, _) => (None, None),
        (true, Some((source, _))) if source != here => {
            return Err(format!(
                "{} is the folder of a task of {}; run this there",
                path.display(),
                source.display()
            ));
        }
        (true, Some((_, Made::Own))) => (None, Some(path)),
        (true, Some((_, Made::Worktree(repo)))) if ours(&repo, &path, &branch) => {
            (Some((repo, path)), None)
        }
        (true, None)
            if let Some(repo) = repository_of(here, &path)
                && ours(&repo, &path, &branch) =>
        {
            (Some((repo, path)), None)
        }
        (true, _) => {
            return Err(format!(
                "{} is not this repository's worktree on {branch}; run this in the repository \
                 the task was started from",
                path.display()
            ));
        }
    };
    // What would be lost, checked before anything changes.
    if !discard {
        kept(
            key,
            worktree.as_ref().map(|(_, path)| path.as_path()),
            folder.is_some(),
        )?;
    }
    // Its newest turns while it is there: one not finished, running or
    // waiting to, keeps the task as it is.
    let bot = found;
    // The turn the daemon says runs, however many messages steered into it
    // since, each a turn of its own already ended.
    if let Some(running) = bot.as_ref().and_then(|bot| bot["running_turn"].as_i64()) {
        return Err(busy(name, running));
    }
    // A message still in line, waiting for room or behind a hold, would
    // start in the folder this removes.
    if bot.is_some()
        && let Some(waiting) =
            (messages_of(&agent, (store, socket), name)?.iter()).find(|message| {
                matches!(
                    message["status"].as_str(),
                    Some("queued" | "attached" | "ready")
                )
            })
    {
        return Err(in_line(name, waiting["message"].as_i64().unwrap_or(0)));
    }
    let turns = match bot {
        Some(_) => Some(turns_of(&agent, (store, socket), name)?),
        None => None,
    };
    if let Some(turn) = (turns.iter().flatten()).find(|turn| turn["finished_ms"].is_null()) {
        return Err(busy(name, turn["turn"].as_i64().unwrap_or(0)));
    }
    // Done first, so a removal cut short leaves a task done, which a call
    // again tidies: closed, by its identity, so one made again under the
    // name is left open.
    if close && let Some(bot) = &bot {
        self::close(&agent, (store, socket), name, bot["bot_id"].as_i64())?;
    }
    let did = |what: &str| match (close, &turns) {
        (true, Some(_)) => format!("Closed {name} and {what} its"),
        _ => format!("{} {name}'s", capitalized(what)),
    };
    if let Some((repo, path)) = &worktree {
        // Checked for changes and submodules above, in the sandbox: git's own check would
        // run the repository's fsmonitor and filters as the person, so it
        // is skipped (`--force`, which still keeps a locked worktree), and
        // no hook runs.
        let path = path.to_string_lossy();
        crate::git::plain(repo, &["worktree", "remove", "--force", &path])?;
        if let Ok(record) = store_record_of(key) {
            let _ = std::fs::remove_file(record);
        }
        let delete = if discard { "-D" } else { "-d" };
        let ours = git(here, &["rev-parse", "--show-toplevel"])
            .ok()
            .and_then(|top| std::fs::canonicalize(top).ok())
            .is_some_and(|top| &top == repo);
        let did = did("removed");
        // The lead's folder it was started from stays recorded with the
        // branch kept, which its worktree is made again from when its
        // agent runs again (`restore`).
        if crate::git::plain(repo, &["branch", delete, &branch]).is_err() {
            return Ok(match ours {
                true => format!(
                    "{did} worktree. {branch} is kept, since it has commits not merged here; \
                     `git branch -D {branch}` deletes it."
                ),
                false => format!(
                    "{did} worktree. {branch} is kept in {}, since it has commits not merged \
                     there; `git -C {} branch -D {branch}` deletes it.",
                    repo.display(),
                    shell_quote(repo)
                ),
            });
        }
        if let Ok(record) = record_of(key) {
            let _ = std::fs::remove_file(record);
        }
        return Ok(format!("{did} worktree."));
    }
    if let Some(path) = &folder {
        std::fs::remove_dir_all(path).map_err(|e| format!("{}: {e}", path.display()))?;
        if let Ok(record) = record_of(key) {
            let _ = std::fs::remove_file(record);
        }
        if let Ok(record) = store_record_of(key) {
            let _ = std::fs::remove_file(record);
        }
        return Ok(format!("{} folder.", did("deleted")));
    }
    match (close, turns) {
        (true, Some(_)) => Ok(format!("Closed {name}.")),
        (false, Some(_)) => Err(format!("{name} has no folder to remove")),
        (_, None) => Err(format!("no task or folder of a task is named {name}")),
    }
}

/// The folder in `worktrees` that `bot` works in, by its name there, if
/// it works in one.
fn moved_to(bot: &Value, worktrees: &Path) -> Option<String> {
    let dir = Path::new(bot["workspace"].as_str()?);
    let real = std::fs::canonicalize(worktrees).ok();
    let below =
        (dir.strip_prefix(worktrees).ok()).or_else(|| dir.strip_prefix(real.as_deref()?).ok())?;
    Some(below.components().next()?.as_os_str().to_str()?.to_owned())
}

/// Why `name`'s folder is kept from a removal without `discard`: a
/// worktree at `worktree` with uncommitted changes or submodules checked
/// out, or a `folder` of its own, which Sonny cannot check.
fn kept(name: &str, worktree: Option<&Path>, folder: bool) -> Result<(), String> {
    if let Some(path) = worktree
        && !confined(
            path,
            &[
                "--no-optional-locks",
                "status",
                "--porcelain",
                "--untracked-files=all",
                "--ignore-submodules=none",
            ],
            &[],
        )?
        .is_empty()
    {
        return Err(format!(
            "{name}'s worktree has uncommitted changes; commit them, or with discard, it is \
             removed anyway"
        ));
    }
    if let Some(path) = worktree
        && has_submodules(path)?
    {
        return Err(format!(
            "{name}'s worktree has submodules checked out, whose repositories go with it; \
             push their work, then with discard it is removed anyway"
        ));
    }
    // What the task made there, Sonny cannot check without running it:
    // a repository's own settings name programs git runs as the person,
    // outside the task's sandbox. So the task says, not Sonny.
    if folder {
        return Err(format!(
            "{name}'s folder holds what it made, which Sonny cannot check for work not \
             committed or pushed without running it; ask {name} whether its work is pushed, \
             then remove it with discard"
        ));
    }
    Ok(())
}

/// One of a store's task folders, as a start weighs it against
/// `[sonny] task_worktrees`.
struct Found {
    name: String,
    /// The task as the daemon lists it: none once it is gone.
    bot: Option<Value>,
    /// A folder of the task's own, which only `discard` removes.
    own: bool,
    /// An agent works in it now: a turn or a command of its own task's
    /// or another's, as a side chat's or one started in place there.
    used: bool,
}

impl Found {
    /// When it was last active: its last turn's end, or never.
    fn last(&self) -> i64 {
        (self.bot.as_ref())
            .and_then(|bot| bot["last"]["finished_ms"].as_i64())
            .unwrap_or(0)
    }

    /// Working, worked in, or a folder of its own: kept before anything
    /// is read.
    fn held(&self) -> bool {
        self.own
            || self.used
            || (self.bot.as_ref())
                .is_some_and(|bot| !bot["running_turn"].is_null() || !bot["waiting_on"].is_null())
    }
}

/// The folders of `store`'s tasks in `home`'s `~/.agent/worktrees`, but
/// `new`'s: each by name, and whether a record says it is `store`'s (one
/// made before records were kept has none). Read from the folder and
/// its records alone, so the count is cheap however many agents the
/// store holds. A workflow's workers are its run's, and another daemon's
/// folders that daemon's.
fn task_folders(home: &Path, store: &Path, new: &str) -> Vec<(String, bool)> {
    let folders = worktrees_in(home);
    let mut found = Vec::new();
    for entry in std::fs::read_dir(&folders).into_iter().flatten().flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.starts_with('.')
            || name == new
            || crate::workflow::is_worker(&name)
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
            || other_store_in(home, &name, Some(store)).is_some()
        {
            continue;
        }
        let recorded = store_record_in(home, &name).exists();
        found.push((name, recorded));
    }
    found.sort();
    found
}

/// The repository checked out where the worktree at `path` was made: its
/// `.git` file names the worktree's folder inside that repository's git
/// folder, read without running git. `remove` checks it is that
/// repository's worktree before taking anything.
fn repository_of_worktree(path: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(path.join(".git")).ok()?;
    let gitdir = PathBuf::from(text.strip_prefix("gitdir: ")?.trim_end());
    let common = gitdir.parent()?.parent()?;
    (common.file_name()? == ".git").then(|| common.parent().map(Path::to_owned))?
}

/// Of `found`, the least recently active removed until `room` are left,
/// those held, needing the person (`asks`) or that `remove` refuses
/// passed over for the next: the names removed, oldest first. With none
/// to remove, none is.
fn prune(
    mut found: Vec<Found>,
    room: usize,
    asks: &mut dyn FnMut(&Found) -> bool,
    remove: &mut dyn FnMut(&Found) -> Result<(), String>,
) -> Vec<String> {
    let Some(need) = found.len().checked_sub(room).filter(|need| *need > 0) else {
        return Vec::new();
    };
    found.sort_by(|one, other| (one.last(), &one.name).cmp(&(other.last(), &other.name)));
    let mut removed = Vec::new();
    for task in &found {
        if removed.len() == need {
            break;
        }
        if task.held() || asks(task) || remove(task).is_err() {
            continue;
        }
        removed.push(task.name.clone());
    }
    removed
}

/// Room for the folder Sonny just made the task `new`, as Codex's app
/// keeps its newest worktrees: past `keep` task folders on the daemon at
/// `store` and `socket`, the folders of the least recently active are
/// removed as `remove_task` removes them, but their tasks stay open with
/// their follows, until `keep` are left with `new`'s. Never one working, with a call waiting on its
/// verdict or a question open, with uncommitted
/// changes or submodules, of its own, or another daemon's: the next is
/// taken instead, and with none, nothing is. The names removed.
fn make_room(new: &str, (store, socket): (&Path, &Path), keep: u64) -> Vec<String> {
    let Ok(home) = home_dir() else {
        return Vec::new();
    };
    let room = usize::try_from(keep.saturating_sub(1)).unwrap_or(usize::MAX);
    let folders = task_folders(&home, store, new);
    if folders.len() <= room {
        return Vec::new();
    }
    // Its own thread, whose runtime reads the daemon whether or not the
    // start runs in one.
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return Vec::new();
                };
                let Ok((client, _events)) = runtime.block_on(agent_client::Client::connect(socket))
                else {
                    return Vec::new();
                };
                let mut found = Vec::new();
                let worktrees = worktrees_in(&home);
                for (name, recorded) in folders {
                    // Its agent's while the agent works in it: NAME's, or
                    // NAME@TASK's once NAME moved there for other work. A
                    // folder its agent moved out of is no one's.
                    let owner = name
                        .split_once('@')
                        .map_or(name.as_str(), |(owner, _)| owner);
                    let asked = json!({"name": owner, "limit": 1});
                    let Ok(page) = runtime.block_on(client.request("bots", asked)) else {
                        runtime.block_on(client.close());
                        return Vec::new();
                    };
                    let bot = (page["bots"].as_array().into_iter().flatten())
                        .find(|bot| {
                            bot["name"] == owner
                                && moved_to(bot, &worktrees).is_none_or(|key| key == name)
                        })
                        .cloned();
                    // Unrecorded and not on this daemon: maybe another's,
                    // from before records were kept.
                    if bot.is_none() && !recorded {
                        continue;
                    }
                    let own = recorded_own(&name);
                    found.push(Found {
                        name,
                        bot,
                        own,
                        used: false,
                    });
                }
                // The folders the agents at work now work in, whichever
                // agent's they are.
                let Some(used) = runtime.block_on(at_work(&client)) else {
                    runtime.block_on(client.close());
                    return Vec::new();
                };
                let real = |path: &Path| std::fs::canonicalize(path).ok();
                for task in &mut found {
                    let folder = real(&worktrees.join(&task.name));
                    task.used = (used.iter()).any(|dir| {
                        dir.starts_with(worktrees.join(&task.name))
                            || folder.as_ref().is_some_and(|folder| {
                                real(dir).is_some_and(|dir| dir.starts_with(folder))
                            })
                    });
                }
                let mut asks = |task: &Found| {
                    let Some(bot) = &task.bot else {
                        return false;
                    };
                    // A call still waiting on its verdict, as a lifted one
                    // does past its turn, would run in the folder taken.
                    let asked = json!({"bot": bot["name"], "limit": 1});
                    match runtime.block_on(client.request("approvals", asked)) {
                        Ok(page) if page["approvals"].as_array().is_some_and(Vec::is_empty) => {}
                        _ => return true,
                    }
                    let name = bot["name"].as_str().unwrap_or_default();
                    match runtime.block_on(crate::needs::scan(&client, name)) {
                        Some(seen) => !seen.open(crate::resolved::closed(bot), false).is_empty(),
                        // Unread, it may be waiting on the person.
                        None => true,
                    }
                };
                let mut take = |task: &Found| {
                    let path = worktrees_in(&home).join(&task.name);
                    let here = (source_of(&task.name))
                        .or_else(|| repository_of_worktree(&path))
                        .ok_or_else(|| format!("{}: no repository", task.name))?;
                    remove(&here, &task.name, false, false, (store, socket)).map(drop)
                };
                let removed = prune(found, room, &mut asks, &mut take);
                runtime.block_on(client.close());
                removed
            })
            .join()
            .unwrap_or_default()
    })
}

/// The folders the daemon's agents at work now work in, every page of
/// them: those with a turn running, and those with a command still
/// running after its turn ended, as one started in the background does.
/// A few, however many agents the store holds; none when they can't be
/// read.
async fn at_work(client: &agent_client::Client) -> Option<Vec<PathBuf>> {
    let (mut dirs, mut after) = (Vec::new(), Value::Null);
    // Each turn at work, by its agent: the folder it works in is its own.
    let mut running = std::collections::BTreeSet::new();
    let workspace = |bot: &Value| {
        (bot["workspace"].as_str())
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
    };
    loop {
        let mut asked = json!({"active": true, "limit": 256});
        if !after.is_null() {
            asked["after"] = after;
        }
        let page = client.request("bots", asked).await.ok()?;
        for bot in page["bots"].as_array().into_iter().flatten() {
            dirs.extend(workspace(bot));
            // Its running turn's own, which a message naming another
            // folder, queued meanwhile, leaves as it is.
            if let (Some(name), Some(turn)) = (bot["name"].as_str(), bot["running_turn"].as_i64()) {
                running.insert((name.to_owned(), turn));
            }
        }
        after = page["next_after"].clone();
        if after.is_null() {
            break;
        }
    }
    // Each command by its agent and the turn that started it, which
    // names the folder it runs in, whatever the agent works in since.
    loop {
        let mut asked = json!({});
        if !after.is_null() {
            asked["after"] = after;
        }
        let page = client.request("processes", asked).await.ok()?;
        running.extend(
            (page["processes"].as_array().into_iter().flatten()).filter_map(|process| {
                Some((
                    process["bot"].as_str()?.to_owned(),
                    process["turn"].as_i64()?,
                ))
            }),
        );
        after = page["next_after"].clone();
        if after.is_null() {
            break;
        }
    }
    let mut bots = std::collections::BTreeSet::new();
    for (bot, turn) in running {
        let asked = json!({"bot": bot, "turn": turn, "bytes": 1});
        let read = client.request("prompts", asked).await.ok()?;
        dirs.extend(workspace(&read));
        bots.insert(bot);
    }
    for bot in bots {
        let page = (client
            .request("bots", json!({"name": bot, "limit": 1}))
            .await)
            .ok()?;
        dirs.extend(
            (page["bots"].as_array().into_iter().flatten())
                .filter(|listed| listed["name"] == bot.as_str())
                .filter_map(workspace),
        );
    }
    Some(dirs)
}

/// Whether Sonny made `name` a folder of its own.
fn recorded_own(name: &str) -> bool {
    recorded(name).is_some_and(|(_, made)| made == Made::Own)
}

pub fn capitalized(word: &str) -> String {
    let mut chars = word.chars();
    chars.next().map_or(String::new(), |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// The newest turns of `name`, as `agent turns` at `daemon` lists them,
/// newest first.
fn turns_of(
    agent: &Path,
    (store, socket): (&Path, &Path),
    name: &str,
) -> Result<Vec<Value>, String> {
    let output = agent_client::process::output(
        std::process::Command::new(agent)
            .args(["turns", "--bot", name, "--newest", "--limit", "16"])
            .env("AGENT_STORE", store)
            .env("AGENT_SOCKET", socket)
            .stdin(Stdio::null()),
    )
    .map_err(|e| format!("running {}: {e}", agent.display()))?;
    let said = String::from_utf8_lossy(&output.stderr);
    match serde_json::from_slice::<Value>(&output.stdout) {
        Ok(Value::Array(turns)) if output.status.success() => Ok(turns),
        _ => Err(format!("{name}'s turns could not be read: {}", said.trim())),
    }
}

/// `name`'s newest messages, as `agent messages` at `daemon` lists them.
fn messages_of(
    agent: &Path,
    (store, socket): (&Path, &Path),
    name: &str,
) -> Result<Vec<Value>, String> {
    let output = agent_client::process::output(
        std::process::Command::new(agent)
            .args(["messages", "--bot", name, "--newest", "--limit", "16"])
            .env("AGENT_STORE", store)
            .env("AGENT_SOCKET", socket)
            .stdin(Stdio::null()),
    )
    .map_err(|e| format!("running {}: {e}", agent.display()))?;
    let said = String::from_utf8_lossy(&output.stderr);
    match serde_json::from_slice::<Value>(&output.stdout) {
        Ok(Value::Array(messages)) if output.status.success() => Ok(messages),
        _ => Err(format!(
            "{name}'s messages could not be read: {}",
            said.trim()
        )),
    }
}

/// Close `name`, the agent known as `id` when given, as `agent close` at
/// `daemon` closes it: done, its history kept.
fn close(
    agent: &Path,
    (store, socket): (&Path, &Path),
    name: &str,
    id: Option<i64>,
) -> Result<(), String> {
    let mut command = Command::new(agent);
    command.args(["close", "--bot", name]);
    if let Some(id) = id {
        command.args(["--bot-id", &id.to_string()]);
    }
    let output = agent_client::process::output(
        command
            .env("AGENT_STORE", store)
            .env("AGENT_SOCKET", socket)
            .stdin(Stdio::null()),
    )
    .map_err(|e| format!("running {}: {e}", agent.display()))?;
    match output.status.success() {
        true => Ok(()),
        false => Err(format!(
            "{name} could not be closed, so nothing was removed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
    }
}

/// The task `task` names in full, for the lead of `project`: a name past
/// the project's, or whole, or a lead's, which no task has, as it is. None
/// for an empty name or one with a `/`.
pub fn named(task: &str, project: &str) -> Option<String> {
    let task = task.trim();
    if task.is_empty() || task.contains('/') {
        return None;
    }
    Some(
        match task.starts_with(&format!("{project}.")) || crate::project::is_lead(task) {
            true => task.to_owned(),
            false => format!("{project}.{task}"),
        },
    )
}

/// `name` as `agent ls` at `daemon` lists it, none when it is not there.
fn listing(
    agent: &Path,
    (store, socket): (&Path, &Path),
    name: &str,
) -> Result<Option<Value>, String> {
    let output = agent_client::process::output(
        Command::new(agent)
            .args(["ls", "--name", name])
            .env("AGENT_STORE", store)
            .env("AGENT_SOCKET", socket)
            .stdin(Stdio::null()),
    )
    .map_err(|e| format!("running {}: {e}", agent.display()))?;
    match serde_json::from_slice::<Value>(&output.stdout) {
        Ok(Value::Array(bots)) => Ok(bots.into_iter().find(|bot| bot["name"] == name)),
        _ => Err(format!(
            "whether {name} is there could not be read: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
    }
}

/// Why `name`, whose turn `turn` has not ended, is left as it is: a task
/// is cleaned up once it is idle, which says how.
fn busy(name: &str, turn: i64) -> String {
    format!(
        "{name} was left as it is: its turn {turn} has not ended, and only an idle task is cleaned up. \
         Its update reaches you when the turn ends; clean it up then, or end the turn first \
         with `agent interrupt --bot {name}`"
    )
}

fn in_line(name: &str, message: i64) -> String {
    format!(
        "{name} was left as it is: its message {message} waits in line to run, and only an idle \
         task is cleaned up. Clean it up once that has run, or withdraw it first with \
         `agent interrupt --bot {name} --turn {message}`"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_holder_is_gone_once_closed_or_no_longer_listed() {
        let open = json!({"name": "shop.w1", "bot_id": 7, "status": "idle"});
        let closed = json!({"name": "shop.w1", "bot_id": 7, "closed_ms": 1});
        assert!(!gone_from(std::slice::from_ref(&open), "shop.w1", Some(7)));
        assert!(gone_from(&[closed], "shop.w1", Some(7)));
        assert!(gone_from(&[], "shop.w1", Some(7)));
        // Another agent given its name since is not the holder.
        assert!(gone_from(std::slice::from_ref(&open), "shop.w1", Some(8)));
        assert!(!gone_from(&[open], "shop.w1", None));
    }

    #[test]
    fn a_task_on_a_board_is_told_how_to_take_its_items() {
        let line = board_line("shop/errors");
        assert!(line.contains(r#"{"board": ["shop/errors"], "state": ["open"]}"#));
        assert!(line.contains("doing take"));
    }

    #[test]
    fn a_task_goes_without_what_its_profile_takes_away() {
        use agent_client::config::WebSearch;
        let off: Vec<String> = Vec::new();
        let search = (WebSearch::Disabled, off.as_slice());
        let providers = serde_json::json!({"openai": {"family": "responses", "web_search": false}});
        // Its lead passes on Sonny's tools, but one only a lead keeps.
        let maker = serde_json::json!({"declared": [{"name": "start_task"},
            {"name": "new_project", "inherit": false}, {"name": "memory"},
            {"name": "commons"}, {"name": "exec"}]});
        let taken: Vec<String> = ["memory", "commons", "write", "Bash(git push *)"]
            .map(str::to_owned)
            .to_vec();
        let tools = |flags: &[String]| -> Vec<String> {
            let at = flags.iter().position(|flag| flag == "--tools").unwrap();
            assert_eq!(
                flags
                    .iter()
                    .filter(|flag| flag.starts_with("--tools"))
                    .count(),
                1
            );
            flags[at + 1].split(',').map(str::to_owned).collect()
        };
        let without = |flags: &[String]| {
            let at = flags.iter().position(|flag| flag == "--without").unwrap();
            flags[at + 1].clone()
        };
        // The daemon's tools its profile names, none taken; of its lead's,
        // all but those taken.
        let mut flags: Vec<String> = ["--model", "openai/m", "--tools=read,write"]
            .map(str::to_owned)
            .to_vec();
        profile_flags(&mut flags, &taken, &providers, search).unwrap();
        assert_eq!(tools(&flags), ["read"]);
        assert_eq!(without(&flags), "memory,commons,write");
        assert_eq!(flags[..2], ["--model", "openai/m"]);
        // Naming none, its model's defaults, none taken.
        let mut flags: Vec<String> = ["--model", "openai/m"].map(str::to_owned).to_vec();
        profile_flags(&mut flags, &taken, &providers, search).unwrap();
        let expected: Vec<String> =
            agent_client::default_tools(&providers, "openai/m", WebSearch::Disabled, &off)
                .into_iter()
                .filter(|tool| *tool != "write")
                .map(str::to_owned)
                .collect();
        assert_eq!(tools(&flags), expected);
        // Without them known, it is not started.
        let mut flags: Vec<String> = ["--model", "openai/m"].map(str::to_owned).to_vec();
        let why = profile_flags(&mut flags, &taken, &Value::Null, search).unwrap_err();
        assert!(
            why.contains("memory, commons, write, Bash(git push *)"),
            "{why}"
        );
        // A profile that takes nothing leaves its tools to the CLI, and
        // goes without none of its lead's.
        let mut flags: Vec<String> = ["--model", "openai/m"].map(str::to_owned).to_vec();
        profile_flags(&mut flags, &[], &Value::Null, search).unwrap();
        assert!(!flags.iter().any(|flag| flag.starts_with("--tools")));
        assert_eq!(without(&flags), "");
        // Its gate holds none of them, nor Sonny's names as its own.
        let row = crate::approvals::find("ask").unwrap();
        let named: Vec<String> = ["--tools", "read,shell,start_task,exec"]
            .map(str::to_owned)
            .to_vec();
        let gated = |taken: &[String]| {
            let [_, list] =
                approved(&row, &named, Some(&maker), taken, &providers, search).unwrap();
            list
        };
        assert_eq!(gated(&["exec".to_owned()]), "shell,start_task");
        assert_eq!(gated(&[]), "shell,start_task,exec");
    }

    #[test]
    fn a_tighter_row_gates_the_task_as_sonny_gates_the_row() {
        use agent_client::config::WebSearch;
        let row = crate::approvals::find("ask").unwrap();
        let providers = serde_json::json!({"openai": {"family": "responses", "web_search": false}});
        let maker = serde_json::json!({"declared": [{"name": "start_task"},
            {"name": "new_project", "inherit": false}, {"name": "memory"}]});
        let flags: Vec<String> = ["--model", "openai/m"].map(str::to_owned).to_vec();
        let off: Vec<String> = Vec::new();
        let [flag, list] = approved(
            &row,
            &flags,
            Some(&maker),
            &[],
            &providers,
            (WebSearch::Disabled, &off),
        )
        .unwrap();
        assert_eq!(flag, "--approve");
        let list: Vec<&str> = list.split(',').collect();
        // Its own tools and the ones it inherits that Sonny gates, not
        // reads, nor what its maker keeps from it.
        for tool in ["shell", "write", "apply_patch", "start_task"] {
            assert!(list.contains(&tool), "{tool} not in {list:?}");
        }
        for tool in ["read", "wait", "history", "memory", "new_project"] {
            assert!(!list.contains(&tool), "{tool} in {list:?}");
        }
        // A role's tools are the ones it has.
        let named: Vec<String> = ["--tools", "read,shell"].map(str::to_owned).to_vec();
        let [_, list] = approved(
            &row,
            &named,
            None,
            &[],
            &Value::Null,
            (WebSearch::Disabled, &off),
        )
        .unwrap();
        assert_eq!(list, "shell");
        // Without the daemon's providers its tools aren't known here.
        assert!(
            approved(
                &row,
                &flags,
                None,
                &[],
                &Value::Null,
                (WebSearch::Disabled, &off)
            )
            .is_none()
        );
    }

    #[test]
    fn a_task_at_work_is_left_as_it_is_and_says_how_it_can_be_cleaned_up() {
        let said = busy("fix", 4);
        assert!(said.contains("its turn 4 has not ended"), "{said}");
        assert!(said.contains("`agent interrupt --bot fix`"), "{said}");
        assert_eq!(capitalized("removed"), "Removed");
    }

    /// Agent's binary built beside these tests, when it runs a sandbox
    /// here, and a folder beside it outside temporary storage, which every
    /// writable sandbox may write.
    fn sandbox_here(name: &str) -> Option<(PathBuf, PathBuf)> {
        let built = std::env::current_exe().ok()?.parent()?.parent()?.to_owned();
        let agent = built.join("agent");
        let runs = agent_client::process::status(
            Command::new(&agent)
                .args(["sandbox", "--", "true"])
                .stderr(Stdio::null()),
        )
        .is_ok_and(|status| status.success());
        let temporary = std::fs::canonicalize(std::env::temp_dir()).ok()?;
        let built = std::fs::canonicalize(&built).ok()?;
        if !runs || built.starts_with(&temporary) || built.starts_with("/tmp") {
            eprintln!("skipped: no sandbox here, or the build is in temporary storage");
            return None;
        }
        let dir = built.join(format!("sonny-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).ok()?;
        Some((agent, std::fs::canonicalize(&dir).ok()?))
    }

    fn repository(dir: &Path) -> PathBuf {
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["add", "a.txt"],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "-m",
                "a",
            ],
        ] {
            git(&repo, args).unwrap();
        }
        repo
    }

    #[test]
    fn a_task_folder_is_its_own_daemon_s_alone() {
        let home = std::env::temp_dir().join(format!("sonny-stores-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".agent/worktrees/shop.fix")).unwrap();
        let (main, side) = (home.join("main.sqlite"), home.join("side.sqlite"));
        // Unrecorded, as a folder made before: nobody else's.
        assert_eq!(other_store_in(&home, "shop.fix", Some(&main)), None);
        record_store_in(&home, "shop.fix", &side).unwrap();
        assert_eq!(
            other_store_in(&home, "shop.fix", Some(&main)),
            Some(side.clone())
        );
        assert_eq!(other_store_in(&home, "shop.fix", Some(&side)), None);
        // The same store by another spelling is the same daemon.
        let spelled = home.join(".agent/../side.sqlite");
        assert_eq!(other_store_in(&home, "shop.fix", Some(&spelled)), None);
        // A folder gone takes its claim with it.
        std::fs::remove_dir(home.join(".agent/worktrees/shop.fix")).unwrap();
        assert_eq!(other_store_in(&home, "shop.fix", Some(&main)), None);
        let said = another_store("shop.fix", &side);
        assert!(said.contains("another name"), "{said}");
        std::fs::remove_dir_all(home).unwrap();
    }

    fn found(name: &str, last: Option<i64>, running: bool, own: bool) -> Found {
        let bot = last.map(|last| {
            json!({"name": name, "running_turn": if running { json!(9) } else { Value::Null },
                "waiting_on": null, "last": {"turn": 1, "finished_ms": last}})
        });
        Found {
            name: name.into(),
            bot,
            own,
            used: false,
        }
    }

    #[test]
    fn past_the_limit_the_least_recently_active_folders_go_and_the_rest_are_passed_over() {
        let tasks = || {
            vec![
                found("shop.fresh", Some(200), false, false),
                found("shop.idle", Some(100), false, false),
                found("shop.working", Some(50), true, false),
                found("shop.dirty", Some(30), false, false),
                found("shop.asking", Some(20), false, false),
                found("shop.own", Some(10), false, true),
                found("shop.gone", None, false, false),
            ]
        };
        let mut asked = Vec::new();
        let mut asks = |task: &Found| {
            asked.push(task.name.clone());
            task.name == "shop.asking"
        };
        let mut tried = Vec::new();
        let mut remove = |task: &Found| {
            tried.push(task.name.clone());
            match task.name.as_str() {
                "shop.dirty" => Err("shop.dirty's worktree has uncommitted changes".into()),
                _ => Ok(()),
            }
        };
        // Least recently active first, by the last turn's end: one gone
        // first; one working, of its own, asking or refused passed over.
        assert_eq!(
            prune(tasks(), 5, &mut asks, &mut remove),
            ["shop.gone", "shop.idle"]
        );
        // Neither the working one nor the one of its own is read or tried.
        assert_eq!(
            asked,
            ["shop.gone", "shop.asking", "shop.dirty", "shop.idle"]
        );
        assert_eq!(tried, ["shop.gone", "shop.dirty", "shop.idle"]);
        // As many as qualify, never one held, when fewer than past it do.
        assert_eq!(
            prune(
                tasks(),
                0,
                &mut |_| false,
                &mut |task| match task.name.as_str() {
                    "shop.dirty" => Err(String::new()),
                    _ => Ok(()),
                }
            ),
            ["shop.gone", "shop.asking", "shop.idle", "shop.fresh"]
        );
        // Within the limit, nothing is read or taken.
        let mut none = |_: &Found| -> Result<(), String> { panic!("taken") };
        assert!(prune(tasks(), 7, &mut |_| panic!("read"), &mut none).is_empty());
        // With none to take, none is, and the start goes on: one another
        // agent works in is held as its own agent at work is.
        let held = vec![
            found("shop.working", Some(1), true, false),
            found("shop.own", Some(1), false, true),
            Found {
                used: true,
                ..found("shop.shared", Some(1), false, false)
            },
        ];
        assert!(prune(held, 0, &mut |_| false, &mut |_| Ok(())).is_empty());
    }

    #[test]
    fn a_store_s_task_folders_are_counted_from_its_folder_and_records() {
        let home = std::env::temp_dir().join(format!("sonny-keep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let folders = home.join(".agent/worktrees");
        for name in [
            "shop.old",
            "shop.ours",
            "shop.theirs",
            "shop.new",
            "shop.wf-run-key",
        ] {
            std::fs::create_dir_all(folders.join(name)).unwrap();
        }
        std::fs::create_dir_all(folders.join(".folders")).unwrap();
        std::fs::write(folders.join("shop.file"), "").unwrap();
        let (main, side) = (home.join("main.sqlite"), home.join("side.sqlite"));
        record_store_in(&home, "shop.ours", &main).unwrap();
        record_store_in(&home, "shop.theirs", &side).unwrap();
        // The new task's own, a workflow's worker, another daemon's, a
        // file and Sonny's records are not counted.
        assert_eq!(
            task_folders(&home, &main, "shop.new"),
            [
                ("shop.old".to_owned(), false),
                ("shop.ours".to_owned(), true)
            ]
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_worktree_with_work_not_committed_is_kept_and_names_its_repository() {
        let (fixture, dir) = crate::testing::fixture();
        let repo = repository(&dir);
        let tree = dir.join("tree");
        let target = tree.to_string_lossy();
        git(
            &repo,
            &["worktree", "add", "-q", "-b", "agent/shop.fix", &target],
        )
        .unwrap();
        let real = |path: &Path| std::fs::canonicalize(path).unwrap();
        assert_eq!(
            repository_of_worktree(&tree).map(|repo| real(&repo)),
            Some(real(&repo))
        );
        // The repository's own checkout is no worktree of another.
        assert_eq!(repository_of_worktree(&repo), None);
        assert_eq!(kept("shop.fix", Some(&tree), false), Ok(()));
        std::fs::write(tree.join("new.txt"), "new\n").unwrap();
        let said = kept("shop.fix", Some(&tree), false).unwrap_err();
        assert!(said.contains("uncommitted changes"), "{said}");
        let said = kept("shop.own", None, true).unwrap_err();
        assert!(said.contains("with discard"), "{said}");
        crate::testing::cleaned(fixture, &dir);
    }

    #[test]
    fn a_submodule_is_found_whatever_bytes_its_name_has() {
        use std::os::unix::ffi::OsStrExt;
        let dir = std::env::temp_dir().join(format!("sonny-submodule-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = repository(&dir);
        assert!(!has_submodules(&repo).unwrap());
        let head = git(&repo, &["rev-parse", "HEAD"]).unwrap();
        let name = std::ffi::OsStr::from_bytes(b"sub-\xff");
        let entry = format!("160000,{head},");
        let mut entry = std::ffi::OsString::from(entry);
        entry.push(name);
        let added = agent_client::process::status(
            Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["update-index", "--add", "--cacheinfo"])
                .arg(&entry),
        )
        .unwrap();
        assert!(added.success());
        assert!(!has_submodules(&repo).unwrap(), "not checked out");
        match std::fs::create_dir_all(repo.join(name).join(".git")) {
            // A file system that keeps names as UTF-8 (macOS's) holds no
            // such submodule to lose.
            Err(e) if e.raw_os_error() == Some(libc::EILSEQ) => {}
            made => {
                made.unwrap();
                std::fs::write(repo.join(name).join(".git/HEAD"), "ref: refs/heads/main\n")
                    .unwrap();
                assert!(has_submodules(&repo).unwrap());
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_an_agent_left_in_a_repository_runs_only_in_the_sandbox() {
        let Some((agent, dir)) = sandbox_here("confined") else {
            return;
        };
        let repo = repository(&dir);
        let marker = dir.join("ran");
        // An fsmonitor runs to list the files, even for `status`.
        let command = format!("touch {}; false", marker.display());
        git(&repo, &["config", "core.fsmonitor", &command]).unwrap();
        let status = ["--no-optional-locks", "status", "--porcelain"];
        git(&repo, &status).unwrap();
        assert!(!marker.exists(), "Sonny's own git runs none of it");
        confined_in(Some(&agent), &repo, &status, &[]).unwrap();
        assert!(!marker.exists(), "the sandbox keeps it from writing");
        git(&repo, &["config", "--unset", "core.fsmonitor"]).unwrap();

        // A hook runs on a worktree's checkout, writing only the worktree
        // and its own git folder, even where the repository's config
        // includes another file, which the sandbox can't keep read-only.
        git(&repo, &["config", "include.path", "shared.config"]).unwrap();
        let hook = repo.join(".git/hooks/post-checkout");
        std::fs::write(&hook, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let tree = dir.join("tree");
        // The hook's write fails, so git says the checkout failed.
        let made = add_confined(Some(&agent), &repo, "agent/t", &tree, Some("HEAD"));
        assert!(made.is_err_and(|e| e.contains("touch")), "the hook ran");
        assert!(tree.join("a.txt").is_file(), "the worktree is checked out");
        assert!(!marker.exists(), "the hook ran in the sandbox");
        std::fs::remove_file(&hook).unwrap();
        // Agents' settings the commit holds are checked out, though every
        // sandbox keeps them read-only at its top.
        std::fs::create_dir_all(repo.join(".agents")).unwrap();
        std::fs::write(repo.join(".agents/AGENTS.md"), "x\n").unwrap();
        git(&repo, &["add", ".agents"]).unwrap();
        let commit = [
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "-m",
            "b",
        ];
        git(&repo, &commit).unwrap();
        let other = dir.join("other");
        add_confined(Some(&agent), &repo, "agent/u", &other, Some("HEAD")).unwrap();
        assert!(other.join("a.txt").is_file());
        assert!(other.join(".agents/AGENTS.md").is_file());
        // Made again from the branch kept, as a removed task's is.
        let target = other.to_string_lossy();
        git(&repo, &["worktree", "remove", "--force", &target]).unwrap();
        add_confined(Some(&agent), &repo, "agent/u", &other, None).unwrap();
        assert_eq!(
            git(&other, &["branch", "--show-current"]).unwrap(),
            "agent/u"
        );
        assert!(other.join(".agents/AGENTS.md").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_worktree_recorded_by_its_real_path_is_made_again_through_a_linked_home() {
        let dir = std::env::temp_dir().join(format!("sonny-restore-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = repository(&dir);
        std::fs::create_dir_all(dir.join("real-home")).unwrap();
        let home = dir.join("home");
        std::os::unix::fs::symlink(dir.join("real-home"), &home).unwrap();
        let tree = home.join(".agent/worktrees/shop.link");
        let target = tree.to_string_lossy().into_owned();
        let add = ["worktree", "add", "-q", "-b", "agent/shop.link", &target];
        git(&repo, &add).unwrap();
        std::fs::create_dir_all(tree.join("sub")).unwrap();
        std::fs::write(tree.join("sub/b.txt"), "b\n").unwrap();
        git(&tree, &["add", "."]).unwrap();
        let commit = [
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "b",
        ];
        git(&tree, &commit).unwrap();
        // The daemon records the workspace by its real path.
        let workspace = std::fs::canonicalize(tree.join("sub")).unwrap();
        assert!(!workspace.starts_with(&home));
        git(&repo, &["worktree", "remove", "--force", &target]).unwrap();
        let store = dir.join("state.sqlite");
        let made = restore_in(
            &home,
            "shop.link",
            &workspace,
            &[repo],
            false,
            &store,
            || (),
        );
        assert!(matches!(made, Ok(Again::Restored(_))), "{made:?}");
        assert_eq!(
            std::fs::read_to_string(workspace.join("b.txt")).unwrap(),
            "b\n"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_removed_task_s_worktree_is_made_again_once_from_its_kept_branch() {
        let dir = std::env::temp_dir().join(format!("sonny-restore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (home, repo) = (dir.join("home"), repository(&dir));
        let store = dir.join("state.sqlite");
        let folders = home.join(".agent/worktrees");
        let tree = folders.join("shop.fix");
        let target = tree.to_string_lossy().into_owned();
        let add = ["worktree", "add", "-q", "-b", "agent/shop.fix", &target];
        git(&repo, &add).unwrap();
        // The task's commit, in the folder in it it works at.
        std::fs::create_dir_all(tree.join("sub")).unwrap();
        std::fs::write(tree.join("sub/b.txt"), "b\n").unwrap();
        git(&tree, &["add", "."]).unwrap();
        let commit = [
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "b",
        ];
        git(&tree, &commit).unwrap();
        // Removed past task_worktrees: its branch is kept, its commit not
        // merged.
        git(&repo, &["worktree", "remove", "--force", &target]).unwrap();
        let workspace = tree.join("sub");
        // Its branch is found in the first folder above it that holds it.
        let elsewhere = dir.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let places = [elsewhere, repo.clone()];
        // Each caller's git waits for a place in the budget, which only the
        // one that makes it takes.
        let places_taken = std::sync::atomic::AtomicUsize::new(0);
        let take = || {
            places_taken.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        };
        let again = || restore_in(&home, "shop.fix", &workspace, &places, false, &store, take);
        // Callers at once make it once; the rest find it there.
        let done: Vec<_> = std::thread::scope(|scope| {
            let callers: Vec<_> = (0..4).map(|_| scope.spawn(again)).collect();
            callers.into_iter().map(|c| c.join().unwrap()).collect()
        });
        let real = std::fs::canonicalize(&repo).unwrap();
        assert_eq!(
            done.iter()
                .filter(|d| **d == Ok(Again::Restored(real.clone())))
                .count(),
            1,
            "{done:?}"
        );
        assert_eq!(done.iter().filter(|d| **d == Ok(Again::There)).count(), 3);
        assert_eq!(places_taken.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            git(&tree, &["branch", "--show-current"]).unwrap(),
            "agent/shop.fix"
        );
        assert_eq!(
            std::fs::read_to_string(workspace.join("b.txt")).unwrap(),
            "b\n"
        );
        // The daemon's again, counted toward task_worktrees.
        assert_eq!(
            task_folders(&home, &store, "shop.new"),
            vec![("shop.fix".to_owned(), true)]
        );
        // A folder deleted by hand leaves git's record of it, let go first.
        std::fs::remove_dir_all(&tree).unwrap();
        assert_eq!(again(), Ok(Again::Restored(real)));
        // Another daemon's task's is not taken.
        git(&repo, &["worktree", "remove", "--force", &target]).unwrap();
        record_store_in(&home, "shop.fix", &dir.join("other.sqlite")).unwrap();
        let taken = places_taken.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(again(), Err(Lost::NotOurs));
        assert_eq!(
            places_taken.load(std::sync::atomic::Ordering::SeqCst),
            taken
        );
        record_store_in(&home, "shop.fix", &store).unwrap();
        // With its branch gone too, there is nothing to make it from.
        git(&repo, &["branch", "-D", "agent/shop.fix"]).unwrap();
        assert_eq!(again(), Err(Lost::NoBranch));
        assert!(!tree.exists());
        // Nor is a folder of a task's own, which was never a worktree.
        let own = folders.join(".folders/shop.own");
        std::fs::create_dir_all(own.parent().unwrap()).unwrap();
        std::fs::write(&own, format!("{}\nown\n", repo.display())).unwrap();
        let mine = folders.join("shop.own");
        assert_eq!(
            restore_in(&home, "shop.own", &mine, &places, false, &store, || ()),
            Err(Lost::NotOurs)
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_lead_s_tasks_still_there_are_those_it_made_itself() {
        use serde_json::json;
        let bots = [
            json!({"name": "shop.lead", "status": "running"}),
            json!({"name": "shop.fix", "status": "idle", "created_by": "shop.lead"}),
            json!({"name": "shop.docs", "status": "running", "created_by": "shop.lead"}),
            json!({"name": "shop.fix.check", "status": "idle", "created_by": "shop.fix"}),
            json!({"name": "shop.invoices", "status": "idle", "created_by": "shop.lead.billing"}),
            json!({"name": "shop.lead.side-1a2b3c", "status": "idle",
                "created_by": "shop.lead", "expire_ms": 900_000}),
        ];
        let names: Vec<Value> = (own(&bots, "shop.lead").iter())
            .map(|bot| bot["name"].clone())
            .collect();
        assert_eq!(names, [json!("shop.fix"), json!("shop.docs")]);
    }

    #[test]
    fn a_provider_spec_s_key_is_kept_from_setup() {
        assert_eq!(
            provider_keys("openai=responses,http://x/v1,WORK_KEY local=chat,http://y"),
            ["WORK_KEY"]
        );
    }

    #[test]
    fn a_setup_that_leaves_a_process_running_is_not_waited_on() {
        let started = std::time::Instant::now();
        let mut setup = Command::new("sh");
        setup
            .args(["-c", "sleep 30 & echo broke >&2; exit 3"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let (status, tail) = run_keeping_tail(&mut setup).unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert_eq!((status.code(), tail), (Some(3), vec!["broke".to_owned()]));
    }

    #[test]
    fn a_setup_s_errors_keep_only_their_last_lines() {
        let mut said: String = (1..=30).map(|n| format!("line {n}\n")).collect();
        said.push_str(&"x".repeat(2500));
        said.push_str("\n\n");
        let kept = tail(said.as_bytes());
        assert_eq!(kept.len(), 20);
        assert_eq!(kept[0], "line 14");
        assert_eq!(kept[16], "line 30");
        // A long line is kept in pieces of 1000 bytes.
        assert_eq!(
            kept[17..].iter().map(String::len).collect::<Vec<_>>(),
            [1000, 1000, 500]
        );
    }

    #[test]
    fn a_brief_names_the_copy_where_it_named_the_folder() {
        let names = ["/Volumes/projects".to_owned(), "~/projects".to_owned()];
        let to = "/Users/g/.agent/tasks/t";
        let said = "Write /Volumes/projects/notes.md and ~/projects/a, not /Volumes/projects2, \
                    /x/Volumes/projects or ~/projects2. Look in /Volumes/projects.";
        let (brief, count) = replace_paths(said, &names, to);
        assert_eq!(
            brief,
            "Write /Users/g/.agent/tasks/t/notes.md and /Users/g/.agent/tasks/t/a, not /Volumes/projects2, \
             /x/Volumes/projects or ~/projects2. Look in /Users/g/.agent/tasks/t."
        );
        assert_eq!(count, 3);
        assert_eq!(replace_paths("`/Volumes/projects`", &names, to).1, 1);
        // Paths that climb out of the folder name what is beside it.
        for beside in [
            "/Volumes/projects/../notes.md",
            "/Volumes/projects/a/../../b",
        ] {
            assert_eq!(replace_paths(beside, &names, to), (beside.to_owned(), 0));
        }
        assert_eq!(
            replace_paths("/Volumes/projects/a/../b", &names, to).0,
            "/Users/g/.agent/tasks/t/a/../b"
        );
        // Sibling folders whose names only start the same stay as they are.
        for sibling in [
            "/Volumes/projects+backup",
            "/Volumes/projects@old",
            "/Volumes/projects#2",
        ] {
            assert_eq!(replace_paths(sibling, &names, to), (sibling.to_owned(), 0));
        }
        assert_eq!(
            replace_paths(
                "--dir=/Volumes/projects:/Volumes/projects/b (see ~/projects)",
                &names,
                to
            )
            .0,
            "--dir=/Users/g/.agent/tasks/t:/Users/g/.agent/tasks/t/b (see /Users/g/.agent/tasks/t)"
        );
    }

    #[test]
    fn a_task_runs_as_the_person_set_tasks_up() {
        let run = |info: Value, flags: &[&str], task: Option<&str>| {
            let flags: Vec<String> = flags.iter().map(|f| f.to_string()).collect();
            let lead = Picks {
                model: Some("a/lead".to_owned()),
                effort: Some("high".to_owned()),
                speed: None,
            };
            let task = Picks {
                effort: task.map(str::to_owned),
                ..Picks::default()
            };
            with_defaults(&info, &flags.iter().collect::<Vec<_>>(), lead, task)
        };
        let none = serde_json::json!({});
        // Nothing set: the lead's own model and effort, as before.
        assert_eq!(
            run(none.clone(), &["--agents"], None),
            ["--agents", "--model", "a/lead", "--effort", "high"]
        );
        // The config's task effort over the lead's effort.
        assert_eq!(
            run(none.clone(), &[], Some("xhigh")),
            ["--model", "a/lead", "--effort", "xhigh"]
        );
        // The project's file over both.
        let file = serde_json::json!({"task_effort": "medium"});
        assert_eq!(
            run(file, &[], Some("xhigh")),
            ["--model", "a/lead", "--effort", "medium"]
        );
        // Another model leaves the lead's effort, which was set for its own.
        let file = serde_json::json!({"task_model": "b/other"});
        assert_eq!(run(file.clone(), &[], None), ["--model", "b/other"]);
        assert_eq!(
            run(file, &[], Some("low")),
            ["--model", "b/other", "--effort", "low"]
        );
        // What the lead names is kept.
        assert_eq!(
            run(
                none.clone(),
                &["--model=c/d", "--effort", "max"],
                Some("low")
            ),
            ["--model=c/d", "--effort", "max"]
        );
        assert_eq!(
            run(none, &["--model", "a/lead"], None),
            ["--model", "a/lead", "--effort", "high"]
        );
    }

    #[test]
    fn a_task_runs_its_profiles_model() {
        let dir = std::env::temp_dir().join(format!("sonny-task-model-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".agents/agents")).unwrap();
        std::fs::write(
            dir.join(".agents/agents/reviewer.md"),
            "---\nmodel: a/b\n---\nReview it.\n",
        )
        .unwrap();
        std::fs::write(dir.join(".agents/agents/plain.md"), "Do it.\n").unwrap();
        // As start_task runs them: the role first, then the defaults.
        let run = |info: Value, flags: &[&str]| {
            let flags: Vec<String> = flags.iter().map(|f| f.to_string()).collect();
            let (flags, _, _) =
                told(&dir, &dir, &dir, &info, &flags.iter().collect::<Vec<_>>()).unwrap();
            let lead = Picks {
                model: Some("x/y".to_owned()),
                effort: Some("high".to_owned()),
                speed: Some("fast".to_owned()),
            };
            let flags = with_defaults(
                &info,
                &flags.iter().collect::<Vec<_>>(),
                lead,
                Picks::default(),
            );
            let named = |name: &str| {
                let at = flags.iter().position(|f| f == name)?;
                Some(flags[at + 1].clone())
            };
            (named("--model"), named("--effort"), named("--speed"))
        };
        let none = serde_json::json!({"task_profile": "task"});
        let pinned = serde_json::json!({"task_profile": "task", "task_model": "p/q"});
        let some = |s: &str| Some(s.to_owned());
        // The profile's model over the lead's, which leaves the lead's
        // effort and speed, set for its own model.
        assert_eq!(
            run(none.clone(), &["--profile", "reviewer"]),
            (some("a/b"), None, None)
        );
        // A model named in the call over the profile's.
        assert_eq!(
            run(none.clone(), &["--profile", "reviewer", "--model", "c/d"]),
            (some("c/d"), None, None)
        );
        // The profile's model over the project's task_model.
        assert_eq!(
            run(pinned.clone(), &["--profile", "reviewer"]),
            (some("a/b"), None, None)
        );
        // A profile without a model: the project's task_model, else the
        // lead's, at the lead's effort and speed.
        assert_eq!(
            run(pinned, &["--profile", "plain"]),
            (some("p/q"), None, None)
        );
        assert_eq!(
            run(none.clone(), &["--profile", "plain"]),
            (some("x/y"), some("high"), some("fast"))
        );
        assert_eq!(
            run(none, &["--agents"]),
            (some("x/y"), some("high"), some("fast"))
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_task_runs_at_its_starters_speed_on_its_model() {
        let run = |info: Value, flags: &[&str], lead: Option<&str>, task: Option<&str>| {
            let flags: Vec<String> = flags.iter().map(|f| f.to_string()).collect();
            let lead = Picks {
                model: Some("a/lead".to_owned()),
                speed: lead.map(str::to_owned),
                ..Picks::default()
            };
            let task = Picks {
                speed: task.map(str::to_owned),
                ..Picks::default()
            };
            with_defaults(&info, &flags.iter().collect::<Vec<_>>(), lead, task)
        };
        let none = serde_json::json!({});
        // A fast lead's task on its model is fast too.
        assert_eq!(
            run(none.clone(), &[], Some("fast"), None),
            ["--model", "a/lead", "--speed", "fast"]
        );
        // Standard is the daemon's own: no flag.
        assert_eq!(
            run(none.clone(), &[], Some("standard"), None),
            ["--model", "a/lead"]
        );
        // Another model leaves the lead's speed, which its provider or
        // model may not serve.
        assert_eq!(
            run(none.clone(), &["--model", "b/other"], Some("fast"), None),
            ["--model", "b/other"]
        );
        let other = serde_json::json!({"task_model": "b/other"});
        assert_eq!(
            run(other.clone(), &[], Some("fast"), None),
            ["--model", "b/other"]
        );
        // The config's task speed applies on any model.
        assert_eq!(
            run(other, &[], Some("fast"), Some("ultrafast")),
            ["--model", "b/other", "--speed", "ultrafast"]
        );
        // The project's file over the config and the lead, standard too.
        let file = serde_json::json!({"task_speed": "standard"});
        assert_eq!(
            run(file, &[], Some("fast"), Some("ultrafast")),
            ["--model", "a/lead"]
        );
        let file = serde_json::json!({"task_speed": "ultrafast"});
        assert_eq!(
            run(file, &[], None, Some("fast")),
            ["--model", "a/lead", "--speed", "ultrafast"]
        );
    }

    #[test]
    fn a_task_is_started_on_the_store_its_window_names() {
        let dir = std::env::temp_dir().join(format!("sonny-task-store-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("state.sqlite");
        let start = Start {
            name: "fix".into(),
            title: Some("Fix the sums".into()),
            brief: String::new(),
            profile: None,
            permissions: None,
            setup: false,
            model: None,
            effort: None,
            speed: None,
            own_folder: false,
            here: false,
            folder: None,
            builds_on: None,
            env: vec![("AGENT_STORE".into(), store.to_string_lossy().into_owned())],
            made_by: None,
            providers: Value::Null,
            board: None,
        };
        // The store a window's `--store` names, not the one Sonny's own
        // environment would find.
        assert_eq!(
            started_on(&start),
            Some(agent_client::socket::canonical_store(&store).unwrap())
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_brief_longer_than_an_argument_may_be_reaches_the_task() {
        // Past Linux's 128 KiB for one argument.
        let brief = "word ".repeat(40_000);
        let child = agent_client::process::spawn(
            Command::new("wc")
                .arg("-c")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )
        .unwrap();
        let output = given(child, brief.clone()).unwrap();
        assert!(output.status.success());
        let counted = String::from_utf8_lossy(&output.stdout);
        assert_eq!(counted.trim(), brief.len().to_string());
    }

    #[test]
    fn a_claude_task_keeps_its_cache_for_an_hour() {
        let run = |flags: &[&str]| {
            let mut flags: Vec<String> = flags.iter().map(|f| f.to_string()).collect();
            with_cache(&mut flags);
            flags
        };
        assert_eq!(
            run(&["--model", "anthropic/claude-opus-5-5"]),
            ["--model", "anthropic/claude-opus-5-5", "--cache-ttl", "1h"]
        );
        assert_eq!(
            run(&["--model=bedrock/us.anthropic.claude-opus-5-5"]),
            [
                "--model=bedrock/us.anthropic.claude-opus-5-5",
                "--cache-ttl",
                "1h"
            ]
        );
        // Other providers have no such lifetime; one the lead names stays.
        assert_eq!(
            run(&["--model", "openai/gpt-6"]),
            ["--model", "openai/gpt-6"]
        );
        assert_eq!(
            run(&["--model", "anthropic/claude-opus-5-5", "--cache-ttl=5m"]),
            ["--model", "anthropic/claude-opus-5-5", "--cache-ttl=5m"]
        );
        assert_eq!(run(&[]), Vec::<String>::new());
    }

    #[test]
    fn a_task_is_told_who_it_works_for() {
        let dir = std::env::temp_dir().join(format!("sonny-task-told-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".agents/agents")).unwrap();
        std::fs::write(
            dir.join(".agents/agents/reviewer.md"),
            "---\nmodel: a/b\ntools: [shell, read]\n---\nReview it.\n",
        )
        .unwrap();
        let project = std::cell::RefCell::new(serde_json::json!({"task_profile": "task"}));
        let told = |flags: &[&str]| {
            let flags: Vec<String> = flags.iter().map(|f| f.to_string()).collect();
            told(
                &dir,
                &dir,
                &dir,
                &project.borrow(),
                &flags.iter().collect::<Vec<_>>(),
            )
            .map(|(flags, _, _)| flags)
        };
        let person = |flags: &[String]| {
            let at = flags.iter().position(|f| f == "--instructions").unwrap();
            assert!(flags[at + 1].ends_with("their latest words override both."));
            flags[at + 1].clone()
        };

        let flags = told(&["--agents", "--model", "x/y"]).unwrap();
        assert_eq!(flags[..2], ["--model", "x/y"]);
        assert!(!flags.contains(&"--agents".to_owned()));
        person(&flags);

        let flags = told(&["--profile", "reviewer"]).unwrap();
        assert_eq!(flags[..4], ["--model", "a/b", "--tools", "shell,read"]);
        assert!(person(&flags).contains("Review it."));
        // Its sandbox comes back beside the flags, for the task's settings.
        std::fs::write(
            dir.join(".agents/agents/reader.md"),
            "---\nextends: reviewer\nsandbox: read-only\n---\nRead it.\n",
        )
        .unwrap();
        let sandbox = |flags: &[&str]| {
            let flags: Vec<String> = flags.iter().map(|f| f.to_string()).collect();
            let flags: Vec<&String> = flags.iter().collect();
            super::told(&dir, &dir, &dir, &project.borrow(), &flags)
                .unwrap()
                .1
        };
        assert_eq!(
            sandbox(&["--profile", "reader"]).as_deref(),
            Some("read-only")
        );
        assert_eq!(sandbox(&["--profile", "reviewer"]), None);
        assert_eq!(sandbox(&["--agents"]), None);
        // And what it takes away, which its tools go without once its
        // model is known.
        std::fs::write(
            dir.join(".agents/agents/reader.md"),
            "---\nextends: reviewer\ndisallowedTools: memory, shell\n---\nRead it.\n",
        )
        .unwrap();
        let taken = |flags: &[&str]| {
            let flags: Vec<String> = flags.iter().map(|f| f.to_string()).collect();
            let flags: Vec<&String> = flags.iter().collect();
            super::told(&dir, &dir, &dir, &project.borrow(), &flags)
                .unwrap()
                .2
        };
        assert_eq!(
            taken(&["--profile", "reader"]),
            Some(vec!["memory".to_owned(), "shell".to_owned()])
        );
        assert_eq!(taken(&["--profile", "reviewer"]), None);
        // With none named, the task profile's, which every task runs as.
        assert_eq!(taken(&["--agents"]), None);
        std::fs::write(
            dir.join(".agents/agents/careful.md"),
            "---\nextends: task\ndisallowedTools: [commons]\n---\nCareful.\n",
        )
        .unwrap();
        *project.borrow_mut() = serde_json::json!({"task_profile": "careful"});
        assert_eq!(taken(&["--agents"]), Some(vec!["commons".to_owned()]));
        *project.borrow_mut() = serde_json::json!({"task_profile": "task"});
        std::fs::remove_file(dir.join(".agents/agents/careful.md")).unwrap();
        std::fs::remove_file(dir.join(".agents/agents/reader.md")).unwrap();
        // The task's own picks win over the role's.
        let flags = told(&["--profile", "reviewer", "--model", "x/y"]).unwrap();
        assert_eq!(flags[..4], ["--model", "x/y", "--tools", "shell,read"]);
        let flags = told(&["--profile=reviewer", "--model=x/y", "--tools=read"]).unwrap();
        assert_eq!(
            flags[..3],
            ["--model=x/y", "--tools=read", "--instructions"]
        );

        // The person's task.md replaces Sonny's, after any role, and once.
        std::fs::write(dir.join(".agents/agents/task.md"), "Be kind.\n").unwrap();
        let flags = told(&["--profile", "reviewer"]).unwrap();
        assert!(flags.last().unwrap().ends_with("Review it.\n\nBe kind."));
        let flags = told(&["--profile", "task"]).unwrap();
        assert_eq!(flags.last().unwrap().matches("Be kind.").count(), 1);
        std::fs::remove_file(dir.join(".agents/agents/task.md")).unwrap();

        // A project's tasks told another profile, which builds on Sonny's
        // task text, and is told once even when named as the role too.
        std::fs::write(
            dir.join(".agents/agents/worker.md"),
            "---\nextends: task\n---\nShip small.\n",
        )
        .unwrap();
        *project.borrow_mut() = serde_json::json!({"task_profile": "worker"});
        let flags = told(&["--agents"]).unwrap();
        let text = flags.last().unwrap();
        assert!(
            text.ends_with("their latest words override both.\n\nShip small."),
            "{text}"
        );
        std::fs::write(
            dir.join(".agents/agents/worker.md"),
            "---\nextends: task\ntools: [read]\n---\nShip small.\n",
        )
        .unwrap();
        let flags = told(&["--profile", "worker"]).unwrap();
        assert_eq!(flags[..2], ["--tools", "read"]);
        assert_eq!(flags.last().unwrap().matches("Ship small.").count(), 1);
        // `task` is then a role like any other, as is another file whose
        // name differs only in case, where the filesystem tells them apart.
        let flags = told(&["--profile", "task"]).unwrap();
        assert!(flags.last().unwrap().contains("# Role: task\n\n"));
        std::fs::write(dir.join(".agents/agents/Worker.md"), "Ship big.\n").unwrap();
        if std::fs::read_to_string(dir.join(".agents/agents/worker.md")).unwrap() != "Ship big.\n" {
            let flags = told(&["--profile", "Worker"]).unwrap();
            assert!(
                flags
                    .last()
                    .unwrap()
                    .contains("# Role: Worker\n\nShip big.")
            );
        }
        std::fs::remove_file(dir.join(".agents/agents/Worker.md")).unwrap();
        *project.borrow_mut() = serde_json::json!({"task_profile": "nobody"});
        assert!(
            told(&["--agents"])
                .unwrap_err()
                .starts_with("profile_not_found")
        );
        *project.borrow_mut() = serde_json::json!({"task_profile": "task"});

        assert_eq!(told(&["--model", "x/y"]).unwrap(), ["--model", "x/y"]);
        assert!(told(&["--profile", "nobody"]).is_err());
        assert!(told(&["--agents", "--instructions", "x"]).is_err());
        assert!(told(&["--agents", "--instructions-file=x"]).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
