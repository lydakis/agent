//! What a human-facing client tells a new bot. The daemon stores whatever
//! text it is given and never composes any; this is where clients agree on
//! the composition, so a bot created from Sonny or the CLI with `--agents`
//! reads the same way.
//!
//! Layers, in this order: the harness preamble (that other agents are
//! reached through the bot's tools), every AGENTS.md and `.agents/AGENTS.md`
//! from the workspace up to the filesystem root plus the user's global one,
//! an index of skills the bot can open with its `read` tool and of profiles
//! it can start peers in, the memory indexes the client names, and the
//! bot's own role when it is started in one.
//! The text is a stable prefix on purpose: it rides the provider's prompt
//! cache after the first turn, so it changes only when a file changes.
use std::path::{Path, PathBuf};

/// The daemon refuses instructions above 64 KiB; stay under it with room
/// for the prompt cache to matter.
pub const MAX_INSTRUCTIONS: usize = 60 * 1024;

/// What every bot a human-facing client makes is told first: that other
/// agents are reached through its tools. The tools' own descriptions carry
/// the rest; no command line or program path is taught.
pub const PREAMBLE: &str = "Other agents on this machine are reached through your tools. \
list_agents finds them by name and says what each is doing and which agent made it. \
send_message gives one a message by its whole name and returns a handle; wait on that handle returns the turn's status and final text. \
history reads an agent's turns, a running one included. \
$AGENT_BOT in your shell is your own name, and $AGENT_PARENT, when set, names the agent that created you, which send_message reaches. \
Your final reply reaches whoever waits on your turn.";

/// The prompt-cache lifetime human-facing clients make a bot with: an hour
/// for Claude, on Anthropic's API and on Bedrock, where a lead or monitor that
/// rests past five minutes would otherwise send its whole context again
/// uncached. An hour's writes cost twice the input rate instead of 1.25 times,
/// and a read a tenth. The daemon keeps five minutes for Bedrock models that
/// take no hour. OpenAI's own longer lifetime, `12h`, is a bot's choice;
/// clients give it none by default.
pub fn cache_ttl(model: &str) -> Option<&'static str> {
    let claude = model.starts_with("anthropic/") || model.starts_with("bedrock/");
    claude.then_some("1h")
}

/// What human-facing clients tell a new bot's summarizer at compaction. The daemon has
/// no such text; a bot created without any never compacts.
pub const DEFAULT_COMPACTION_INSTRUCTIONS: &str = "You are summarizing the earlier part of an agent's conversation so the agent can continue \
with the summary in place of those turns. Any earlier summary is given first; merge it with the new turns, do not restart. \
Write, in order: the goal; every rule, constraint, or preference the user stated, verbatim where wording matters; \
what is done, in progress, and blocked; key decisions and why; files read or changed; open questions; next steps. \
Keep exact names, paths, commands, values, and error text. \
Mark each decision as the user's (quote their words and give when they said them), an agent's plan the user has not agreed to, or your inference. \
Give each statement of current state the time it was last checked. \
For each open item, keep the id or source that would close it. \
End with a list of what is not verified, for the agent to check before relying on it. \
Omit chatter, repeated tool output, and anything superseded. \
Reply with the summary only.";

/// Where a new bot's tool outputs cut for the model go whole by default:
/// the outputs folder beside its daemon's store.
pub fn outputs_beside(store: &Path) -> Option<String> {
    let store = std::path::absolute(store).ok()?;
    Some(store.parent()?.join("outputs").to_str()?.to_owned())
}

/// [`outputs_beside`] the store a client reaches by default:
/// `AGENT_STORE`, else `~/.agent/state.sqlite`.
pub fn default_outputs() -> Option<String> {
    let store = match std::env::var_os("AGENT_STORE") {
        Some(store) => PathBuf::from(store),
        None => PathBuf::from(std::env::var_os("HOME")?).join(".agent/state.sqlite"),
    };
    outputs_beside(&store)
}

/// One instruction file that went into the text, for the client to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub path: PathBuf,
    pub bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instructions {
    pub text: String,
    pub sources: Vec<Source>,
    /// The memory indexes that went into the text; one that does not
    /// exist is not listed.
    pub memory: Vec<Source>,
    pub skills: Vec<Skill>,
    pub profiles: Vec<Entry>,
    /// What [`instructions_leaving_out`] could not use and left out, each
    /// with why; always empty from [`instructions`], which fails instead.
    pub left_out: Vec<Failure>,
}

/// What composing does with a file it cannot use: fails on it, or leaves
/// it out and says so.
enum Leave {
    Refuse,
    Out(Vec<Failure>),
}
impl Leave {
    /// `failure` as an error, or noted and passed over.
    fn out(&mut self, failure: Failure) -> Result<(), Failure> {
        match self {
            Leave::Refuse => Err(failure),
            Leave::Out(left) => {
                left.push(failure);
                Ok(())
            }
        }
    }
}

/// Why the text could not be composed. Both are reported, never worked
/// around: a bot created without a rule it should have had is worse than
/// no bot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    TooLong {
        path: PathBuf,
        total: usize,
    },
    /// A skills or profiles folder with more entries than an index visits.
    TooMany {
        path: PathBuf,
    },
    Unreadable {
        path: PathBuf,
        reason: String,
    },
    /// A profile or skill another names (or the one asked for) is in
    /// neither folder. `kind` is `profile` or `skill`.
    Missing {
        name: String,
        kind: &'static str,
    },
    /// A profile whose `extends` or `skills` cannot be followed.
    Invalid {
        path: PathBuf,
        reason: String,
    },
}
impl Failure {
    /// A stable code for programs, in the daemon's error style.
    pub fn code(&self) -> &'static str {
        match self {
            Failure::TooLong { .. } | Failure::TooMany { .. } => "instructions_limit",
            Failure::Unreadable { .. } => "instructions_unreadable",
            Failure::Missing { kind: "skill", .. } => "skill_not_found",
            Failure::Missing { .. } => "profile_not_found",
            Failure::Invalid { .. } => "profile_invalid",
        }
    }
}
impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::TooLong { path, total } => write!(
                f,
                "instructions would be {total} bytes with {}, above {MAX_INSTRUCTIONS}",
                path.display()
            ),
            Failure::TooMany { path } => write!(
                f,
                "more than {MAX_ENTRIES} entries in the skills or profiles folders, at {}",
                path.display()
            ),
            Failure::Unreadable { path, reason } => {
                write!(f, "cannot read {}: {reason}", path.display())
            }
            Failure::Missing {
                name,
                kind: "skill",
            } => write!(
                f,
                "no .agents/skills/{name}/SKILL.md in the workspace or ~/.agents/skills"
            ),
            Failure::Missing { name, .. } => write!(
                f,
                "no .agents/agents/{name}.md in the workspace or ~/.agents/agents"
            ),
            Failure::Invalid { path, reason } => write!(f, "{}: {reason}", path.display()),
        }
    }
}

fn home() -> Option<PathBuf> {
    // This crate's tests never read the person's own skills, roles or memory.
    if cfg!(test) {
        return Some(std::env::temp_dir().join("agent-client-tests-home"));
    }
    std::env::var_os("HOME").map(PathBuf::from)
}

std::thread_local! {
    /// The folders kept from agents while [`hiding`] composes.
    static HIDDEN: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Run `compose` on this thread with each file it reads refused when what
/// was opened is in one of `hidden` ([`crate::hidden::holds`]), by their
/// real paths: what a bot's folder links to there (an `AGENTS.md`, a
/// skill, a profile) would otherwise be read into its instructions or
/// another's, outside any sandbox.
pub fn hiding<T>(hidden: &[PathBuf], compose: impl FnOnce() -> T) -> T {
    struct Restore(Vec<PathBuf>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let before = std::mem::take(&mut self.0);
            HIDDEN.with(|hidden| *hidden.borrow_mut() = before);
        }
    }
    let _restore = Restore(HIDDEN.with(|held| held.replace(hidden.to_vec())));
    compose()
}

std::thread_local! {
    /// Where [`noting`] keeps the path this thread waits on the file
    /// system for.
    static WAITING: std::cell::RefCell<Option<Waiting>> = const { std::cell::RefCell::new(None) };
}

/// The path a composition waits on its file system for, while it waits:
/// shared with whoever waits for the composition.
pub type Waiting = std::sync::Arc<std::sync::Mutex<Option<PathBuf>>>;

/// Run `compose` on this thread with the path each read waits on kept in
/// `waiting` until the file system answers it. A read that never comes
/// back (a mount whose server is gone) holds the thread, and whoever waits
/// for it can say where.
pub fn noting<T>(waiting: Waiting, compose: impl FnOnce() -> T) -> T {
    struct Restore(Option<Waiting>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let before = self.0.take();
            WAITING.with(|waiting| *waiting.borrow_mut() = before);
        }
    }
    let _restore = Restore(WAITING.with(|held| held.replace(Some(waiting))));
    compose()
}

/// `path` noted as the one this thread waits on, until the result drops.
fn waiting_on(path: &Path) -> impl Drop {
    struct Answered(Option<Waiting>);
    impl Drop for Answered {
        fn drop(&mut self) {
            if let Some(waiting) = &self.0 {
                *waiting.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
        }
    }
    let waiting = WAITING.with(|waiting| waiting.borrow().clone());
    if let Some(waiting) = &waiting {
        *waiting.lock().unwrap_or_else(|e| e.into_inner()) = Some(path.to_path_buf());
    }
    Answered(waiting)
}

/// `path` opened to read, when it is a regular file. It is opened without
/// waiting: a FIFO, a socket or a device named like an instructions file
/// would hold the read until something outside answered it.
fn open_file(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("it is not a regular file"));
    }
    Ok(file)
}

/// The first `limit + 1` bytes at most: enough to know whether a file
/// fits in `limit`. Nothing beyond that is ever read, so a runaway file
/// fails before it fills memory.
fn read_head(path: &Path, limit: usize) -> Result<Vec<u8>, Failure> {
    use std::io::Read;
    let _waiting = waiting_on(path);
    let unreadable = |error: std::io::Error| Failure::Unreadable {
        path: path.to_path_buf(),
        reason: error.to_string(),
    };
    let file = open_file(path).map_err(unreadable)?;
    if HIDDEN.with(|hidden| crate::hidden::holds(&hidden.borrow(), &file)) {
        return Err(Failure::Unreadable {
            path: path.to_path_buf(),
            reason: "it is kept unreadable from agents".into(),
        });
    }
    // Sized from the file's length, so the read takes one buffer rather
    // than growing one read at a time.
    let size = file.metadata().map_or(0, |meta| meta.len() as usize);
    let mut bytes = Vec::with_capacity(size.min(limit) + 1);
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(unreadable)?;
    Ok(bytes)
}

/// A whole file of at most `limit` bytes, or `None` when it holds more.
fn read_bounded(path: &Path, limit: usize) -> Result<Option<String>, Failure> {
    let bytes = read_head(path, limit)?;
    if bytes.len() > limit {
        return Ok(None);
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|e| Failure::Unreadable {
            path: path.to_path_buf(),
            reason: e.utf8_error().to_string(),
        })
}

/// The head of a skill or profile file: at most this much is read to index it.
const SKILL_HEAD: usize = 4096;
/// Directory entries one index visits, indexed or not, so a folder full of
/// other files cannot make every composition slow.
const MAX_ENTRIES: usize = 4096;

/// AGENTS.md files that apply to `workspace`: the global one first, then
/// from the filesystem root down to the workspace, so the nearest file is
/// read last and wins where they disagree. Each folder contributes its
/// `AGENTS.md` and then its `.agents/AGENTS.md`. A file reached twice, such
/// as the home folder's `.agents/AGENTS.md` (the global one) or a link to
/// its folder's `AGENTS.md`, is read once, at its first place.
pub fn agents_files(workspace: &Path) -> Result<Vec<PathBuf>, Failure> {
    agents_files_from(workspace, home().as_deref())
}

fn agents_files_from(workspace: &Path, home: Option<&Path>) -> Result<Vec<PathBuf>, Failure> {
    agents_files_in(workspace, home, &mut Leave::Refuse)
}

fn agents_files_in(
    workspace: &Path,
    home: Option<&Path>,
    leave: &mut Leave,
) -> Result<Vec<PathBuf>, Failure> {
    let mut chain = Vec::new();
    let start = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    for dir in start.ancestors() {
        // Read in reverse: the global file, then from the root down, each
        // folder's `AGENTS.md` before its `.agents/AGENTS.md`.
        chain.push(dir.join(".agents").join("AGENTS.md"));
        chain.push(dir.join("AGENTS.md"));
    }
    if let Some(home) = home {
        chain.push(home.join(".agents").join("AGENTS.md"));
    }
    let mut files = Vec::new();
    let mut seen = Vec::new();
    for file in chain.into_iter().rev() {
        match is_file(&file) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(failure) => {
                leave.out(failure)?;
                continue;
            }
        }
        let real = std::fs::canonicalize(&file).unwrap_or_else(|_| file.clone());
        if !seen.contains(&real) {
            seen.push(real);
            files.push(file);
        }
    }
    Ok(files)
}

/// The fields a skill or profile file may declare in YAML front matter
/// between `---` lines. Only these are read; any other key is ignored, so
/// files written for other harnesses load as they are.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Front {
    pub name: Option<String>,
    pub description: Option<String>,
    pub model: Option<String>,
    pub tools: Option<Vec<String>>,
    /// The sandbox its agent starts in, by the daemon's names
    /// ([`SANDBOXES`]), as a Codex role's `config_file` sets `sandbox_mode`.
    pub sandbox: Option<String>,
    /// A profile this one builds on: its body comes first, its model,
    /// tools and sandbox stand where this one names none, and its skills
    /// are carried with this one's.
    pub extends: Option<String>,
    /// Skills whose whole text a profile carries, as a Claude Code
    /// subagent's `skills` preloads them.
    pub skills: Option<Vec<String>>,
    /// Tools its agent goes without, whoever else gives them, as a Claude
    /// Code subagent's `disallowedTools` removes them: written as `tools`
    /// is, an entry's `(specifier)` removing the whole tool.
    pub disallowed_tools: Option<Vec<String>>,
}

fn unquote(value: &str) -> String {
    let value = value.trim();
    for q in ['"', '\''] {
        if value.len() >= 2 && value.starts_with(q) && value.ends_with(q) {
            return value[1..value.len() - 1].to_owned();
        }
    }
    value.to_owned()
}

/// `value` without a YAML comment: a `#` at its start or after whitespace,
/// outside quotes.
fn uncomment(value: &str) -> &str {
    let mut quote = None;
    let mut after_space = true;
    for (i, c) in value.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '#' && after_space => return value[..i].trim_end(),
            None if c == '"' || c == '\'' => quote = Some(c),
            None => {}
        }
        after_space = c.is_whitespace();
    }
    value
}

/// A `disallowedTools` entry's tool: `Bash(git push *)` names `Bash`, as
/// Claude Code removes the whole tool for an entry with a specifier.
fn tool_of(entry: String) -> String {
    match entry.split_once('(') {
        Some((tool, _)) if entry.ends_with(')') => tool.trim().to_owned(),
        _ => entry,
    }
}

/// `items`, a comma-separated line, split at the commas outside an entry's
/// `(specifier)`.
fn entries(items: &str) -> Vec<&str> {
    let (mut entries, mut depth, mut from) = (Vec::new(), 0usize, 0);
    for (i, c) in items.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                entries.push(&items[from..i]);
                from = i + 1;
            }
            _ => {}
        }
    }
    entries.push(&items[from..]);
    entries
}

/// Split front matter from the body, reading the subset of YAML agent files
/// use. Scalars are one line or a `|`/`>` block below the key, joined by
/// spaces; `tools`, `disallowedTools` and `skills` are a comma-separated
/// line, a `[a, b]` flow list, or `- a` items below it. Comments are
/// dropped.
pub fn front_matter(text: &str) -> (Front, &str) {
    let mut front = Front::default();
    let Some(rest) = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
    else {
        return (front, text);
    };
    let (block, body) = match rest.find("\n---") {
        Some(end) => {
            let after = &rest[end + 4..];
            (&rest[..end], after.split_once('\n').map_or("", |(_, b)| b))
        }
        // Unclosed: the whole head is front matter; a cut head has no body.
        None => (rest, ""),
    };
    // The list whose `- a` items the lines below its key hold.
    let mut in_list: Option<&mut Option<Vec<String>>> = None;
    let (mut tools, mut skills, mut disallowed) = (None, None, None);
    let mut lines = block.lines().peekable();
    while let Some(line) = lines.next() {
        if uncomment(line).trim().is_empty() {
            continue;
        }
        if let Some(list) = in_list.as_mut()
            && let Some(item) = line.trim_start().strip_prefix("- ")
        {
            list.get_or_insert_with(Vec::new)
                .push(unquote(uncomment(item)));
            continue;
        }
        in_list = None;
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if line.starts_with(char::is_whitespace) {
            continue;
        }
        let value = uncomment(value.trim());
        let scalar = |lines: &mut std::iter::Peekable<std::str::Lines>| {
            if !value.starts_with(['|', '>']) {
                return unquote(value);
            }
            let mut text = Vec::new();
            while let Some(next) =
                lines.next_if(|l| l.trim().is_empty() || l.starts_with(char::is_whitespace))
            {
                if !next.trim().is_empty() {
                    text.push(next.trim());
                }
            }
            text.join(" ")
        };
        let list = match key.trim() {
            "name" => {
                front.name = Some(scalar(&mut lines));
                continue;
            }
            "description" => {
                front.description = Some(scalar(&mut lines));
                continue;
            }
            "model" => {
                front.model = Some(scalar(&mut lines));
                continue;
            }
            "sandbox" => {
                front.sandbox = Some(scalar(&mut lines));
                continue;
            }
            "extends" => {
                front.extends = Some(scalar(&mut lines));
                continue;
            }
            "tools" => &mut tools,
            "skills" => &mut skills,
            "disallowedTools" => &mut disallowed,
            _ => continue,
        };
        if value.is_empty() {
            *list = Some(Vec::new());
            in_list = Some(list);
        } else {
            let items = value.trim_start_matches('[').trim_end_matches(']');
            let split: Vec<&str> = match key.trim() {
                "disallowedTools" => entries(items),
                _ => items.split(',').collect(),
            };
            *list = Some(
                split
                    .into_iter()
                    .map(unquote)
                    .filter(|t| !t.is_empty())
                    .collect(),
            );
        }
    }
    front.tools = tools;
    front.skills = skills;
    front.disallowed_tools = disallowed.map(|entries| {
        (entries.into_iter())
            .map(tool_of)
            .filter(|tool| !tool.is_empty())
            .collect()
    });
    (front, body)
}

/// An entry of the skills or profiles index: a file the bot can open, or a
/// role it can start a peer in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub path: PathBuf,
    /// The `description` in its front matter, or its first non-empty line,
    /// stripped of heading marks.
    pub summary: String,
}
pub type Skill = Entry;

/// The skills a bot in `workspace` is offered, as its instructions index
/// them.
pub fn skills(workspace: &Path) -> Result<Vec<Skill>, Failure> {
    index(search(workspace, Kind::Skills), Kind::Skills, usize::MAX)
}

/// Roles a client starts its own bots in: Sonny's lead, and the task
/// text Sonny tells every other agent it starts. A `.agents/agents` file
/// of one of these names replaces the client's text for that role, so it
/// is not a role to start a peer in, and the Profiles index leaves it out,
/// as it leaves out a profile that `extends` one: a variant a lead or its
/// tasks are set to run as.
pub const CLIENT_ROLES: [&str; 2] = ["lead", "task"];

/// Whether a profile file's stem is a client role. Case is ignored: on a
/// case-insensitive filesystem (macOS's default) `Lead.md` is the
/// file `profile(_, "lead")` reads.
fn client_role(stem: &str) -> bool {
    CLIENT_ROLES
        .iter()
        .any(|role| role.eq_ignore_ascii_case(stem))
}

/// Skills are folders `<name>/SKILL.md` in `<workspace>/.agents/skills`, then
/// `~/.agents/skills`, the layout agentskills.io describes. Profiles are
/// `<name>.md` files in `.agents/agents` in the same two places. The
/// workspace's wins on a clash.
#[derive(Clone, Copy)]
enum Kind {
    Skills,
    Profiles,
}
impl Kind {
    fn dir(self) -> &'static str {
        match self {
            Kind::Skills => "skills",
            Kind::Profiles => "agents",
        }
    }
    fn header(self) -> String {
        match self {
            Kind::Skills => {
                "\n\n# Skills\n\nRead a skill file with the read tool when its subject comes up.\n"
                    .into()
            }
            Kind::Profiles => "\n\n# Profiles\n\nThe roles a new agent can be started in.\n".into(),
        }
    }
    /// The name an entry of this directory would index under. Only a name
    /// --profile accepts is offered as a role; the index leaves a client's
    /// own out.
    fn name(self, path: &Path) -> Option<String> {
        let name = path.file_name()?.to_str()?;
        match self {
            Kind::Skills => Some(name.to_owned()),
            Kind::Profiles => name
                .strip_suffix(".md")
                .filter(|stem| profile_name(stem))
                .map(str::to_owned),
        }
    }
    /// The file the entry stands for, if it is one.
    fn file(self, path: &Path) -> Result<Option<PathBuf>, Failure> {
        let file = match self {
            Kind::Skills => path.join("SKILL.md"),
            Kind::Profiles => path.to_path_buf(),
        };
        // The index names what the folders hold; whether a role fits a bot's
        // instructions is known only when it is composed, and --profile then
        // fails with instructions_limit rather than cutting it.
        Ok(is_file(&file)?.then_some(file))
    }
}

/// Whether `path` is a file. Only an absent path is not one; any other error
/// is reported, so an unreadable workspace file never lets the user's file of
/// the same name stand in for it.
fn is_file(path: &Path) -> Result<bool, Failure> {
    let _waiting = waiting_on(path);
    match std::fs::metadata(path) {
        Ok(meta) => Ok(meta.is_file()),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            not_dangling(path)?;
            Ok(false)
        }
        Err(error) => Err(Failure::Unreadable {
            path: path.to_path_buf(),
            reason: error.to_string(),
        }),
    }
}

/// Called when `path` does not resolve. A link to a missing target, at
/// `path` or at the nearest part of it that exists (a dangling `.agents` or
/// skill folder), is present, so it is an error, not an absence another
/// folder's file may stand in for. Usually one extra lookup: the parent.
fn not_dangling(path: &Path) -> Result<(), Failure> {
    for part in path.ancestors() {
        let Ok(meta) = std::fs::symlink_metadata(part) else {
            continue;
        };
        if meta.file_type().is_symlink() && std::fs::metadata(part).is_err() {
            return Err(Failure::Unreadable {
                path: part.to_path_buf(),
                reason: "a link to a missing file".into(),
            });
        }
        return Ok(());
    }
    Ok(())
}

/// The memory indexes a new bot in `workspace` starts with: the person's
/// `~/.agents/memory/MEMORY.md`, then, when the workspace is in a project,
/// `~/.agents/memory/projects/NAME/MEMORY.md`. The memory script keeps
/// both.
pub fn memory_indexes(workspace: &Path) -> Result<Vec<PathBuf>, Failure> {
    memory_indexes_from(workspace, home().as_deref())
}

fn memory_indexes_from(workspace: &Path, home: Option<&Path>) -> Result<Vec<PathBuf>, Failure> {
    let Some(home) = home else {
        return Ok(Vec::new());
    };
    let project = project_from(workspace, Some(home))?;
    Ok(indexes_of(
        project.map(|(name, _)| name).as_deref(),
        Some(home),
    ))
}

/// The memory indexes a new bot of the project named `project` starts
/// with, as [`memory_indexes`] finds them for a folder in it: for a
/// project's lead, whose folder has no project file until it is made, and
/// would otherwise take the memory of a project above it.
pub fn project_memory_indexes(project: &str) -> Vec<PathBuf> {
    indexes_of(Some(project), home().as_deref())
}

fn indexes_of(project: Option<&str>, home: Option<&Path>) -> Vec<PathBuf> {
    let Some(home) = home else {
        return Vec::new();
    };
    let root = home.join(".agents/memory");
    let mut found = vec![root.join("MEMORY.md")];
    if let Some(name) = project {
        found.push(root.join("projects").join(name).join("MEMORY.md"));
    }
    found
}

/// The project `dir` belongs to: the name in the nearest
/// `.agents/project.toml` at or above it, looking no higher than its
/// repository's top, and taking the home folder's only for the home folder
/// itself: a repository, or a folder, under another project's is a project
/// of its own. A task's worktree is another checkout of its project's
/// repository, where that file may not be committed or may differ, so a
/// folder in one is looked up at the same place in the repository's main
/// checkout first.
pub fn project(dir: &Path) -> Result<Option<String>, Failure> {
    Ok(project_from(dir, home().as_deref())?.map(|(name, _)| name))
}

/// The project `dir` is in, as [`project`] finds it, and the folder whose
/// `.agents/project.toml` names it: the one its coordinator works in.
pub fn project_root(dir: &Path) -> Result<Option<(String, PathBuf)>, Failure> {
    project_from(dir, home().as_deref())
}

fn project_from(dir: &Path, home: Option<&Path>) -> Result<Option<(String, PathBuf)>, Failure> {
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let home = home.map(|h| h.canonicalize().unwrap_or_else(|_| h.to_path_buf()));
    let main = main_checkout(&dir);
    for start in main.iter().chain(std::iter::once(&dir)) {
        for at in start.ancestors() {
            if home.as_deref() == Some(at) && at != start.as_path() {
                break;
            }
            let path = at.join(".agents/project.toml");
            if !is_file(&path)? {
                if git_entry(at) {
                    break;
                }
                continue;
            }
            let unreadable = |reason: String| Failure::Unreadable {
                path: path.clone(),
                reason,
            };
            let text = read_bounded(&path, 64 * 1024)?
                .ok_or_else(|| unreadable("larger than 64 KiB".into()))?;
            let table: toml::Table = text
                .parse()
                .map_err(|e: toml::de::Error| unreadable(e.message().to_owned()))?;
            return match table.get("name") {
                Some(toml::Value::String(name)) if project_name(name) => {
                    Ok(Some((name.clone(), at.to_path_buf())))
                }
                _ => Err(unreadable(
                    "name must be 1-64 of A-Z a-z 0-9 - _ ., not starting or ending with .".into(),
                )),
            };
        }
    }
    Ok(None)
}

/// Whether `at` is the top of a git checkout: its `.git` is a file (a
/// linked worktree's or a submodule's), or a folder git could read, with
/// `HEAD` in it. An empty `.git` folder is not one: a sandbox on Linux
/// makes one on the host, to mount over, in every writable folder that has
/// none while its command runs (#635). Codex reads it the same way
/// (`find_ancestor_git_entry`).
pub fn git_entry(at: &Path) -> bool {
    let dot = at.join(".git");
    match std::fs::symlink_metadata(&dot) {
        Ok(meta) if meta.is_dir() => std::fs::symlink_metadata(dot.join("HEAD")).is_ok(),
        Ok(_) => true,
        Err(_) => false,
    }
}

/// The top of the git checkout `dir` is in, as the main checkout's when it
/// is a linked worktree, looking no higher than the home folder (the home
/// folder's own only for the home folder itself), as [`project`] looks.
pub fn checkout(dir: &Path) -> Option<PathBuf> {
    checkout_from(dir, home().as_deref())
}

fn checkout_from(dir: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let home = home.map(|h| h.canonicalize().unwrap_or_else(|_| h.to_path_buf()));
    for at in dir.ancestors() {
        if home.as_deref() == Some(at) && at != dir.as_path() {
            return None;
        }
        if git_entry(at) {
            return Some(main_checkout(at).unwrap_or_else(|| at.to_path_buf()));
        }
    }
    None
}

fn project_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        && !name.starts_with('.')
        && !name.ends_with('.')
}

/// The most of a worktree's `.git` file or its `commondir` that is read:
/// each names one folder.
const GIT_FILE: usize = 4096;

/// The same place as `dir` in its repository's main checkout, when `dir` is
/// in a linked worktree: its `.git` is a file naming the worktree's git
/// folder, whose `commondir` names the main checkout's `.git`. Read from
/// the files rather than by running git, so composing spawns nothing.
fn main_checkout(dir: &Path) -> Option<PathBuf> {
    for top in dir.ancestors() {
        if !git_entry(top) {
            continue;
        }
        let dot = top.join(".git");
        let Ok(meta) = std::fs::symlink_metadata(&dot) else {
            continue;
        };
        if !meta.is_file() {
            return None;
        }
        let text = read_bounded(&dot, GIT_FILE).ok()??;
        let gitdir = top.join(text.strip_prefix("gitdir: ")?.trim());
        let common = read_bounded(&gitdir.join("commondir"), GIT_FILE).ok()??;
        let common = gitdir.join(common.trim()).canonicalize().ok()?;
        if common.file_name()? != ".git" {
            return None;
        }
        return Some(common.parent()?.join(dir.strip_prefix(top).ok()?));
    }
    None
}

fn entry_row(entry: &Entry) -> String {
    format!(
        "\n- {}: {} ({})",
        entry.name,
        entry.summary,
        entry.path.display()
    )
}

/// How short each summary may become, in characters, before entries are
/// left out: Codex trims its skill descriptions before it drops skills.
/// The skills list and each memory index's head shorten by these steps.
pub(crate) const SUMMARY_STEPS: [usize; 4] = [160, 80, 40, 0];

/// The first of [`SUMMARY_STEPS`] at which a list takes at most `room`
/// bytes, `size` saying how many it takes when each summary keeps that many
/// characters; none when not even bare names fit. Steps after the one
/// that fits are never sized.
pub(crate) fn summary_step(room: usize, mut size: impl FnMut(usize) -> usize) -> Option<usize> {
    SUMMARY_STEPS.into_iter().find(|&chars| size(chars) <= room)
}

/// A list of `entries` within `room` bytes, with the entries it lists:
/// whole when it fits; else each summary shortened, step by step; else
/// without summaries and without the last entries by name, with a line
/// saying how many were left out. Empty when not even that fits.
fn fit(kind: Kind, entries: Vec<Entry>, room: usize) -> (String, Vec<Entry>) {
    if entries.is_empty() {
        return (String::new(), entries);
    }
    let header = kind.header();
    let block = |entries: &[Entry], chars: usize| {
        let mut block = header.clone();
        for entry in entries {
            block.push_str(&entry_row(&Entry {
                summary: entry.summary.chars().take(chars).collect(),
                ..entry.clone()
            }));
        }
        block
    };
    // The step that fits is the last one rendered.
    let mut whole = String::new();
    if let Some(chars) = summary_step(room, |chars| {
        whole = block(&entries, chars);
        whole.len()
    }) {
        let kept = (entries.into_iter())
            .map(|entry| Entry {
                summary: entry.summary.chars().take(chars).collect(),
                ..entry
            })
            .collect();
        return (whole, kept);
    }
    let total = entries.len();
    let mut kept = entries;
    for entry in &mut kept {
        entry.summary.clear();
    }
    let note = |left: usize| format!("\n- {left}{NOT_LISTED}");
    let mut listed = block(&kept, 0);
    while !kept.is_empty() && listed.len() + note(total - kept.len()).len() > room {
        let gone = kept.pop().expect("an entry");
        listed.truncate(listed.len() - entry_row(&gone).len());
    }
    if kept.is_empty() {
        return (String::new(), kept);
    }
    listed.push_str(&note(total - kept.len()));
    (listed, kept)
}

/// How a list's last row, after the entries it names, says how many it
/// leaves out.
const NOT_LISTED: &str = " more not listed, for room; list the folders above to see them all.";

fn search(workspace: &Path, kind: Kind) -> Vec<PathBuf> {
    // Visit the winning directory first, so a later directory can only add
    // entries. A budget failure can never be undone by an override.
    let mut dirs = vec![workspace.join(".agents").join(kind.dir())];
    // A workspace that is the home folder is searched once.
    if let Some(h) = home()
        && !matches!(
            (std::fs::canonicalize(&h), std::fs::canonicalize(workspace)),
            (Ok(a), Ok(b)) if a == b
        )
    {
        dirs.push(h.join(".agents").join(kind.dir()));
    }
    dirs
}

fn index(dirs: Vec<PathBuf>, kind: Kind, budget: usize) -> Result<Vec<Entry>, Failure> {
    scan(dirs, kind, budget, true, &mut Leave::Refuse)
}

/// Every profile file the person can start an agent in from `workspace`,
/// as a client lists them to pick from: the folder's, then the person's,
/// client roles and their variants among them, which the Profiles index
/// leaves out. [`lineage`] says what each is built on.
pub fn profiles(workspace: &Path) -> Result<Vec<Entry>, Failure> {
    scan(
        search(workspace, Kind::Profiles),
        Kind::Profiles,
        usize::MAX,
        false,
        &mut Leave::Refuse,
    )
}

/// The entries in `dirs`, the first directory's winning a clash; with
/// `hide`, client roles and their variants left out. One `leave` leaves
/// out is still the first directory's: the same name in a later one never
/// stands in for it.
fn scan(
    dirs: Vec<PathBuf>,
    kind: Kind,
    budget: usize,
    hide: bool,
    leave: &mut Leave,
) -> Result<Vec<Entry>, Failure> {
    let mut found = std::collections::BTreeMap::<String, Entry>::new();
    // Entries left out, by name, so no later directory's stands in.
    let mut broken = std::collections::BTreeSet::<String>::new();
    // Profiles that build on a client role: that role's variants, set as
    // a lead's or task's role, not roles to start a peer in.
    let mut hidden = std::collections::BTreeSet::<String>::new();
    // What each indexed profile extends, to hide variants of variants.
    let mut bases = std::collections::BTreeMap::<String, String>::new();
    let mut used = 0usize;
    let mut visited = 0usize;
    'dirs: for dir in dirs {
        let listed = {
            let _waiting = waiting_on(&dir);
            std::fs::read_dir(&dir)
        };
        let entries = match listed {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if let Err(failure) = not_dangling(&dir) {
                    leave.out(failure)?;
                }
                continue;
            }
            Err(error) => {
                leave.out(Failure::Unreadable {
                    path: dir,
                    reason: error.to_string(),
                })?;
                continue;
            }
        };
        // Do not collect directory contents: the index must fit before any
        // more paths or file heads are read. Final ordering is bounded above.
        for entry in entries {
            visited += 1;
            if visited > MAX_ENTRIES {
                // Left out, what was indexed stands and no more is read.
                leave.out(Failure::TooMany { path: dir })?;
                break 'dirs;
            }
            let path = match entry {
                Ok(entry) => entry.path(),
                Err(error) => {
                    leave.out(Failure::Unreadable {
                        path: dir.clone(),
                        reason: error.to_string(),
                    })?;
                    continue;
                }
            };
            // A shadowed entry is skipped before its file is probed, so an
            // override can never be undone by the file it overrides.
            let Some(name) = kind.name(&path) else {
                continue;
            };
            // A client role's own file is no role to start a peer in.
            if hide && matches!(kind, Kind::Profiles) && client_role(&name) {
                continue;
            }
            if found.contains_key(&name) || hidden.contains(&name) || broken.contains(&name) {
                continue;
            }
            let file = match kind.file(&path) {
                Ok(Some(file)) => file,
                Ok(None) => continue,
                Err(failure) => {
                    leave.out(failure)?;
                    broken.insert(name);
                    continue;
                }
            };
            let mut entry = Entry {
                name,
                path: file,
                summary: String::new(),
            };
            let too_long = |size| Failure::TooLong {
                path: entry.path.clone(),
                total: MAX_INSTRUCTIONS.saturating_sub(budget) + size,
            };
            let minimum = used + entry_row(&entry).len();
            if minimum > budget {
                return Err(too_long(minimum));
            }
            let read = read_head(&entry.path, SKILL_HEAD).and_then(|mut bytes| {
                bytes.truncate(SKILL_HEAD);
                match String::from_utf8(bytes) {
                    Ok(text) => Ok(text),
                    Err(error) if error.utf8_error().error_len().is_none() => {
                        let valid = error.utf8_error().valid_up_to();
                        Ok(String::from_utf8_lossy(&error.into_bytes()[..valid]).into_owned())
                    }
                    Err(error) => Err(Failure::Unreadable {
                        path: entry.path.clone(),
                        reason: error.utf8_error().to_string(),
                    }),
                }
            });
            let text = match read {
                Ok(text) => text,
                Err(failure) => {
                    leave.out(failure)?;
                    broken.insert(entry.name);
                    continue;
                }
            };
            let (front, body) = front_matter(&text);
            if hide
                && matches!(kind, Kind::Profiles)
                && front.extends.as_deref().is_some_and(client_role)
            {
                hidden.insert(entry.name);
                continue;
            }
            if let Some(base) = front.extends.filter(|b| *b != entry.name) {
                bases.insert(entry.name.clone(), base);
            }
            let summary = front.description.filter(|d| !d.is_empty()).or_else(|| {
                body.lines()
                    .map(|l| l.trim().trim_start_matches('#').trim())
                    .find(|l| !l.is_empty())
                    .map(str::to_owned)
            });
            entry.summary = summary
                .map(|s| s.chars().take(160).collect())
                .unwrap_or_default();
            used += entry_row(&entry).len();
            if used > budget {
                return Err(too_long(used));
            }
            found.insert(entry.name.clone(), entry);
        }
    }
    // A profile that extends a hidden one is a client role's variant too;
    // none is hidden when every profile is listed.
    loop {
        let more: Vec<String> = (bases.iter())
            .filter(|(name, base)| found.contains_key(*name) && hidden.contains(*base))
            .map(|(name, _)| name.clone())
            .collect();
        if more.is_empty() {
            break;
        }
        for name in more {
            found.remove(&name);
            hidden.insert(name);
        }
    }
    Ok(found.into_values().collect())
}

/// A role a bot is started in: the body of `.agents/agents/<name>.md`, and
/// the model, tools, tools taken away and sandbox its front matter names,
/// if any. A profile that `extends` another has that one's body first and
/// its model, tools, tools taken away and sandbox where it names none; the
/// skills either names follow, each whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub name: String,
    /// None for a role a client ships built in.
    pub path: Option<PathBuf>,
    pub model: Option<String>,
    pub tools: Option<Vec<String>>,
    /// Its `disallowedTools`: tools its agent goes without, whichever
    /// gives them, the daemon or its client; a name no tool has is passed
    /// over. Taken away first, as Claude Code takes them, so one `tools`
    /// names as well is gone too.
    pub disallowed_tools: Option<Vec<String>>,
    /// One of [`SANDBOXES`] once composed ([`profile_with`] refuses any
    /// other); [`with_sandbox`] puts a bot's settings in it.
    pub sandbox: Option<String>,
    pub body: String,
}
impl Profile {
    /// One file's role as it reads, its `extends` and `skills` not followed.
    pub fn parse(name: &str, path: Option<PathBuf>, text: &str) -> Profile {
        let (front, body) = front_matter(text);
        Profile {
            name: name.to_owned(),
            path,
            model: front.model.filter(|m| !m.is_empty()),
            tools: front.tools,
            disallowed_tools: front.disallowed_tools,
            sandbox: front.sandbox.filter(|s| !s.is_empty()),
            body: body.trim().to_owned(),
        }
    }

    /// Whether its agent may have the tool `name`: none its
    /// `disallowedTools` names.
    pub fn allows(&self, name: &str) -> bool {
        allows(self.disallowed_tools.as_deref(), name)
    }
}

/// Whether a profile whose `disallowedTools` are `disallowed` lets its
/// agent have the tool `name`.
pub fn allows(disallowed: Option<&[String]>, name: &str) -> bool {
    !disallowed.is_some_and(|taken| taken.iter().any(|tool| tool == name))
}

/// The sandboxes a profile's `sandbox` names, strictest first: the
/// daemon's names for them, which are Codex's `sandbox_mode`'s.
pub const SANDBOXES: [&str; 3] = ["read-only", "workspace-write", "danger-full-access"];

/// `settings`, a new bot's as `create` takes them, in the sandbox
/// `sandbox` a profile names, one of [`SANDBOXES`]: theirs where it is
/// as strict, else the profile's; a `read-only` profile's writes no
/// folder and reaches no network or socket, though theirs did. One looser
/// than theirs is refused, saying both, as the daemon refuses a bot
/// looser than its maker; no
/// sandbox in them is the loosest, and takes the profile's whatever it is,
/// so a maker's own sandbox, which the daemon applies after, refuses one
/// looser than that instead of holding the bot to it unasked.
pub fn with_sandbox(
    settings: &mut serde_json::Map<String, serde_json::Value>,
    sandbox: &str,
) -> Result<(), String> {
    let theirs = settings.get("sandbox").and_then(|s| s.as_str());
    let rank = |mode: Option<&str>| {
        (SANDBOXES.iter())
            .position(|known| Some(*known) == mode)
            .unwrap_or(SANDBOXES.len() - 1)
    };
    let (mine, held) = (rank(Some(sandbox)), rank(theirs));
    if mine > held {
        return Err(format!(
            "sandbox: the profile's {sandbox} is looser than {}",
            theirs.unwrap_or("none")
        ));
    }
    if mine < held || theirs.is_none() {
        settings.insert("sandbox".into(), sandbox.into());
    }
    // Read-only reaches no socket or domain its maker's settings named
    // either.
    if sandbox == "read-only" {
        for key in ["writable", "network", "unix_sockets", "domains"] {
            settings.remove(key);
        }
    }
    Ok(())
}

/// A profile name is one file name, nothing that could reach another folder,
/// and a word a shell passes unquoted.
pub fn profile_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// The most profiles one role is made of, itself included.
const MAX_EXTENDS: usize = 8;

/// The profile named `name` for a bot in `workspace`: the workspace's own
/// file, else the user's; `None` when neither exists.
pub fn profile(workspace: &Path, name: &str) -> Result<Option<Profile>, Failure> {
    profile_with(workspace, name, &[], &[])
}

/// [`profile`], with the roles a client ships (`(name, text)`) after the
/// person's: one of these names is never `None`. `skills` are the client's
/// own skills (`(name, SKILL.md)`), the same way after the person's.
///
/// A profile builds on another with `extends: NAME` in its front matter.
/// Extending its own name builds on the file of that name it shadows: a
/// folder's `lead.md` on the person's, the person's on the client's.
/// `skills: [a, b]` adds each skill's whole text after the body.
pub fn profile_with(
    workspace: &Path,
    name: &str,
    builtins: &[(&str, &str)],
    skills: &[(&str, &str)],
) -> Result<Option<Profile>, Failure> {
    profile_in(
        &layers(workspace),
        &search(workspace, Kind::Skills),
        name,
        builtins,
        skills,
    )
}

/// [`profile_with`] from the client's own roles and skills alone, none of
/// the person's files read: the role a client falls back to when the
/// person's for `name` cannot be used, and says so.
pub fn shipped_profile(
    name: &str,
    builtins: &[(&str, &str)],
    skills: &[(&str, &str)],
) -> Result<Option<Profile>, Failure> {
    profile_in(&[None], &[], name, builtins, skills)
}

fn profile_in(
    layers: &[Option<PathBuf>],
    skill_dirs: &[PathBuf],
    name: &str,
    builtins: &[(&str, &str)],
    skills: &[(&str, &str)],
) -> Result<Option<Profile>, Failure> {
    let Some(chain) = chain(layers, name, builtins)? else {
        return Ok(None);
    };
    let mut used: usize = chain.iter().map(|(profile, _)| profile.body.len()).sum();
    // The base first: each profile adds to what it extends.
    let mut role = chain[0].0.clone();
    role.name = name.to_owned();
    role.model = None;
    role.tools = None;
    role.disallowed_tools = None;
    role.sandbox = None;
    let mut bodies = Vec::new();
    let shipped = skills;
    let mut skills: Vec<String> = Vec::new();
    for (profile, front) in chain.iter().rev() {
        if !profile.body.is_empty() {
            bodies.push(profile.body.clone());
        }
        role.model = profile.model.clone().or(role.model);
        role.tools = profile.tools.clone().or(role.tools);
        role.disallowed_tools = (profile.disallowed_tools.clone()).or(role.disallowed_tools);
        if let Some(sandbox) = &profile.sandbox {
            if !SANDBOXES.contains(&sandbox.as_str()) {
                return Err(Failure::Invalid {
                    path: (profile.path.clone()).unwrap_or_else(|| profile.name.clone().into()),
                    reason: format!("sandbox {sandbox:?} is not one of {}", SANDBOXES.join(", ")),
                });
            }
            role.sandbox = Some(sandbox.clone());
        }
        for skill in front.skills.iter().flatten() {
            if !skills.contains(skill) {
                skills.push(skill.clone());
            }
        }
    }
    for skill in &skills {
        let room = MAX_INSTRUCTIONS.saturating_sub(used);
        let text = skill_text(skill_dirs, skill, room, shipped)?;
        used += text.len();
        bodies.push(format!("## Skill: {skill}\n\n{text}"));
    }
    role.body = bodies.join("\n\n");
    Ok(Some(role))
}

/// The `disallowedTools` of the profile `name` in `workspace`, as
/// [`profile_with`] composes them with what it extends, read without its
/// body's skills: `None` when it names none. A profile there is none of is
/// [`Failure::Missing`].
pub fn disallowed_tools(
    workspace: &Path,
    name: &str,
    builtins: &[(&str, &str)],
) -> Result<Option<Vec<String>>, Failure> {
    let Some(chain) = chain(&layers(workspace), name, builtins)? else {
        return Err(Failure::Missing {
            name: name.to_owned(),
            kind: "profile",
        });
    };
    Ok((chain.into_iter().rev()).fold(None, |taken, (profile, _)| {
        profile.disallowed_tools.or(taken)
    }))
}

/// The profiles `name` is built from in `workspace`, by name, itself first
/// and what it extends after, as [`profile_with`] follows them: a name
/// extending its own builds on the file it shadows. Empty when there is
/// no profile `name`.
pub fn lineage(
    workspace: &Path,
    name: &str,
    builtins: &[(&str, &str)],
) -> Result<Vec<String>, Failure> {
    Ok((chain(&layers(workspace), name, builtins)?
        .unwrap_or_default()
        .into_iter())
    .map(|(profile, _)| profile.name)
    .collect())
}

/// Where profiles are looked for from `workspace`: the folder's, the
/// person's, then (`None`) the client's own roles, the layer below.
fn layers(workspace: &Path) -> Vec<Option<PathBuf>> {
    let mut layers: Vec<Option<PathBuf>> = search(workspace, Kind::Profiles)
        .into_iter()
        .map(Some)
        .collect();
    layers.push(None);
    layers
}

/// The files `name` is built from, itself first, each with its front
/// matter; `None` when there is no profile `name`.
fn chain(
    layers: &[Option<PathBuf>],
    name: &str,
    builtins: &[(&str, &str)],
) -> Result<Option<Vec<(Profile, Front)>>, Failure> {
    let mut chain: Vec<(Profile, Front)> = Vec::new();
    let mut seen: Vec<(String, usize)> = Vec::new();
    // What the role's files hold so far: none is read past what could
    // still fit in a bot's instructions.
    let mut used = 0usize;
    let (mut want, mut from) = (name.to_owned(), 0);
    loop {
        if !profile_name(&want) {
            return Err(Failure::Invalid {
                path: chain
                    .last()
                    .and_then(|(p, _)| p.path.clone())
                    .unwrap_or_else(|| want.clone().into()),
                reason: format!(
                    "{want:?} is not a profile name: letters, digits, '-', '_' and '.'"
                ),
            });
        }
        let room = MAX_INSTRUCTIONS.saturating_sub(used);
        let Some((layer, profile, front)) = find(layers, &want, from, builtins, room)? else {
            if chain.is_empty() {
                return Ok(None);
            }
            return Err(Failure::Missing {
                name: want,
                kind: "profile",
            });
        };
        if seen.contains(&(want.clone(), layer)) || chain.len() == MAX_EXTENDS {
            let mut names: Vec<_> = chain.iter().map(|(p, _)| p.name.as_str()).collect();
            names.push(&want);
            return Err(Failure::Invalid {
                path: profile.path.clone().unwrap_or_else(|| want.clone().into()),
                reason: format!(
                    "extends goes round or deeper than {MAX_EXTENDS}: {}",
                    names.join(" -> ")
                ),
            });
        }
        seen.push((want.clone(), layer));
        used += profile.body.len();
        let base = front.extends.clone().filter(|b| !b.is_empty());
        chain.push((profile, front));
        match base {
            None => break,
            // Its own name: the file it shadows.
            Some(base) if base == want => from = layer + 1,
            Some(base) => (want, from) = (base, 0),
        }
    }
    Ok(Some(chain))
}

/// The first profile named `name` at `from` or a later layer, with the layer
/// it is in and its front matter.
fn find(
    layers: &[Option<PathBuf>],
    name: &str,
    from: usize,
    builtins: &[(&str, &str)],
    room: usize,
) -> Result<Option<(usize, Profile, Front)>, Failure> {
    for (at, layer) in layers.iter().enumerate().skip(from) {
        let Some(dir) = layer else {
            let Some((_, text)) = builtins.iter().find(|(n, _)| *n == name) else {
                continue;
            };
            return Ok(Some((
                at,
                Profile::parse(name, None, text),
                front_matter(text).0,
            )));
        };
        let path = dir.join(format!("{name}.md"));
        if !is_file(&path)? {
            continue;
        }
        let text = role_file(&path, room)?;
        let front = front_matter(&text).0;
        return Ok(Some((at, Profile::parse(name, Some(path), &text), front)));
    }
    Ok(None)
}

/// A profile's or skill's whole file, if it fits in `room`. An unclosed
/// head would read the whole file as front matter and start the bot
/// without its text.
fn role_file(path: &Path, room: usize) -> Result<String, Failure> {
    let Some(text) = read_bounded(path, room)? else {
        return Err(Failure::TooLong {
            total: MAX_INSTRUCTIONS - room
                + std::fs::metadata(path).map_or(room + 1, |m| m.len() as usize),
            path: path.to_path_buf(),
        });
    };
    if (text.starts_with("---\n") || text.starts_with("---\r\n")) && !text[3..].contains("\n---") {
        return Err(Failure::Unreadable {
            path: path.to_path_buf(),
            reason: "front matter opened with --- is not closed".into(),
        });
    }
    Ok(text)
}

/// The body of the skill `name` a profile carries, if it fits in `room`:
/// the first of `dirs` that has it (the workspace's, else the user's),
/// else the client's own.
fn skill_text(
    dirs: &[PathBuf],
    name: &str,
    room: usize,
    shipped: &[(&str, &str)],
) -> Result<String, Failure> {
    if !profile_name(name) {
        return Err(Failure::Invalid {
            path: name.into(),
            reason: format!("{name:?} is not a skill name"),
        });
    }
    for dir in dirs {
        let path = dir.join(name).join("SKILL.md");
        if !is_file(&path)? {
            continue;
        }
        let text = role_file(&path, room)?;
        return Ok(front_matter(&text).1.trim().to_owned());
    }
    // The client's own: the layer below the person's.
    if let Some((_, text)) = shipped.iter().find(|(n, _)| *n == name) {
        let body = front_matter(text).1.trim();
        if body.len() > room {
            return Err(Failure::TooLong {
                path: name.into(),
                total: MAX_INSTRUCTIONS - room + body.len(),
            });
        }
        return Ok(body.to_owned());
    }
    Err(Failure::Missing {
        name: name.to_owned(),
        kind: "skill",
    })
}

/// Append `path` to `text` under `header`, unless it is empty, leaving
/// `reserve` bytes of the budget for what must follow. Reads no more than
/// what could still fit, so a file past the budget fails on its size, not
/// after being copied into memory.
fn append(
    text: &mut String,
    path: PathBuf,
    header: &str,
    reserve: usize,
) -> Result<Option<Source>, Failure> {
    let room = MAX_INSTRUCTIONS.saturating_sub(text.len() + header.len() + reserve);
    let Some(body) = read_bounded(&path, room)? else {
        let size = std::fs::metadata(&path).map_or(room + 1, |m| m.len() as usize);
        return Err(Failure::TooLong {
            path,
            total: text.len() + header.len() + size + reserve,
        });
    };
    push(text, path, header, &body, reserve)
}

/// A memory index as composing reads it: at most [`MEMORY_READ`], enough
/// for thousands of facts; past that, only those count toward the facts
/// its head leaves out.
fn read_index(path: &Path) -> Result<String, Failure> {
    let mut bytes = read_head(path, MEMORY_READ)?;
    if bytes.len() > MEMORY_READ {
        let end = bytes
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |at| at + 1);
        bytes.truncate(end);
    }
    String::from_utf8(bytes).map_err(|e| Failure::Unreadable {
        path: path.to_path_buf(),
        reason: e.utf8_error().to_string(),
    })
}

/// Append the memory indexes' heads ([`crate::memory::head`]): an index
/// holds every fact, and a new bot starts with the most needed and
/// searches for the rest, each live fact's description filled from
/// `workspace` as it is now. Each head takes at most [`HEAD`], and
/// together they take at most the room `text` has beside `reserve`: when
/// they do not fit, the indexes share that room evenly, the smaller head
/// whole when it fits its share and what it leaves going to the other, and
/// a head past its share shortens by [`crate::memory::head`]'s steps, as
/// Codex cuts an AGENTS.md to its budget rather than dropping it. Only an
/// index whose head fits no room at all, not even the line saying how
/// many facts it leaves out, is left out.
///
/// [`HEAD`]: crate::memory::HEAD
fn append_memory(
    text: &mut String,
    memory: &[PathBuf],
    workspace: &Path,
    reserve: usize,
    leave: &mut Leave,
) -> Result<Vec<Source>, Failure> {
    // Each index there is, read, with its head at full size.
    let mut heads = Vec::new();
    for path in memory {
        let read = match std::fs::symlink_metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                not_dangling(path).map(|()| None)
            }
            _ => read_index(path).map(Some),
        };
        match read {
            Ok(Some(index)) => {
                let head = crate::memory::head(&index, workspace);
                heads.push((path.clone(), index, head));
            }
            Ok(None) => {}
            Err(failure) => leave.out(failure)?,
        }
    }
    // What one takes in the instructions, its separator included.
    let taken = |head: &str| match head.trim() {
        "" => 0,
        body => MEMORY_HEADER.len() + body.len(),
    };
    let room = MAX_INSTRUCTIONS.saturating_sub(text.len() + reserve);
    if heads.iter().map(|(_, _, head)| taken(head)).sum::<usize>() > room {
        // Smallest first: each takes an even share of what is left.
        let mut order: Vec<usize> = (0..heads.len()).collect();
        order.sort_by_key(|&at| taken(&heads[at].2));
        let mut left = room;
        for (done, &at) in order.iter().enumerate() {
            let share = left / (order.len() - done);
            let (path, index, head) = &mut heads[at];
            if taken(head) > share {
                let fits = share.saturating_sub(MEMORY_HEADER.len());
                match crate::memory::head_within(index, workspace, fits) {
                    Some(shorter) => *head = shorter,
                    // Not even its closing line fits: left out whole.
                    None => {
                        leave.out(Failure::TooLong {
                            path: path.clone(),
                            total: text.len() + taken(head) + reserve,
                        })?;
                        head.clear();
                        continue;
                    }
                }
            }
            left -= taken(head);
        }
    }
    let mut sources = Vec::new();
    for (path, _, head) in heads {
        // Each fits now, so only one left out above is empty.
        sources.extend(push(text, path, MEMORY_HEADER, &head, reserve)?);
    }
    Ok(sources)
}

/// What comes before each memory index's head: an index carries its own
/// heading.
const MEMORY_HEADER: &str = "\n\n";

/// How much of a memory index composing reads.
const MEMORY_READ: usize = 4 * 1024 * 1024;

/// Push `body` read from `path` under `header`, unless it is empty, or fail
/// when it does not fit beside `reserve`.
fn push(
    text: &mut String,
    path: PathBuf,
    header: &str,
    body: &str,
    reserve: usize,
) -> Result<Option<Source>, Failure> {
    let body = body.trim();
    if body.is_empty() {
        return Ok(None);
    }
    let block = format!("{header}{body}");
    if text.len() + block.len() + reserve > MAX_INSTRUCTIONS {
        return Err(Failure::TooLong {
            path,
            total: text.len() + block.len() + reserve,
        });
    }
    text.push_str(&block);
    Ok(Some(Source {
        path,
        bytes: body.len(),
    }))
}

/// What heads an AGENTS.md file, and a role, in a bot's instructions.
const AGENTS_HEADING: &str = "\n\n# Instructions from ";
const ROLE_HEADING: &str = "\n\n# Role: ";

fn agents_header(path: &Path) -> String {
    format!("{AGENTS_HEADING}{}\n\n", path.display())
}

/// The AGENTS.md files that apply to `workspace`, with their text, when
/// `instructions`, a bot's, hold them all as they read now: what the bot
/// was given, unchanged since. The files must be the whole of what it was
/// given, with no file before them and, right after the last, the end or
/// a heading only composing writes, so a file cut short, added, or removed
/// since reads as changed, and then none is returned. Memory never marks
/// that end: agents write it, so an index could be made to read as the
/// paragraphs cut from a file. Where memory is all that follows, none is
/// returned.
pub fn given_agents_files(workspace: &Path, instructions: &str) -> Vec<(PathBuf, String)> {
    // A file that cannot be read, which [`instructions_leaving_out`] left
    // out, is no file of the run: the rest must still read as given, whole
    // and together, so one the bot was given that can no longer be read
    // breaks the run and none is returned.
    let Ok(paths) = agents_files_in(workspace, home().as_deref(), &mut Leave::Out(Vec::new()))
    else {
        return Vec::new();
    };
    let mut files = Vec::new();
    let mut blocks = String::new();
    for path in paths {
        let Ok(Some(body)) = read_bounded(&path, MAX_INSTRUCTIONS) else {
            continue;
        };
        let body = body.trim();
        // An empty file is given no section.
        if body.is_empty() {
            continue;
        }
        blocks.push_str(&agents_header(&path));
        blocks.push_str(body);
        files.push((path, body.to_owned()));
    }
    if files.is_empty() {
        return files;
    }
    // What the instructions compose after the files: the skills or
    // profiles list, or the role, which comes last, so no list follows it.
    let lists = [Kind::Skills.header(), Kind::Profiles.header()];
    let follows = |rest: &str| {
        rest.is_empty()
            || lists.iter().any(|header| rest.starts_with(header.as_str()))
            || (rest.starts_with(ROLE_HEADING)
                && !lists.iter().any(|header| rest.contains(header.as_str())))
    };
    let given = instructions.match_indices(&blocks).any(|(at, _)| {
        !instructions[..at].contains(AGENTS_HEADING) && follows(&instructions[at + blocks.len()..])
    });
    match given {
        true => files,
        false => Vec::new(),
    }
}

/// The full text for a new bot in `workspace`, in `role` when given, with
/// the `memory` indexes the client keeps. Fails rather than truncates when
/// the files do not fit: a silently shortened AGENTS.md is worse than none.
pub fn instructions(
    workspace: &Path,
    role: Option<&Profile>,
    memory: &[PathBuf],
) -> Result<Instructions, Failure> {
    compose(workspace, role, memory, Leave::Refuse, 0)
}

/// [`instructions`], with room left for `end` bytes the caller puts after
/// them, as Sonny tells a task what every task is told: the end counts as
/// the role does, so memory and the lists shorten to make room for it and
/// the whole stays within [`MAX_INSTRUCTIONS`]. With room for both, the
/// text is what [`instructions`] composes.
pub fn instructions_before(
    workspace: &Path,
    role: Option<&Profile>,
    memory: &[PathBuf],
    end: usize,
) -> Result<Instructions, Failure> {
    compose(workspace, role, memory, Leave::Refuse, end)
}

/// [`instructions`], with each AGENTS.md, memory index, skill or profile
/// it cannot read, or that does not fit, left out whole and listed in
/// `left_out`, for a client that opens anyway and tells the bot and the
/// person what is missing. Never cut: a file goes in whole or not at all.
/// Fails only on the role, which a bot is not made without.
pub fn instructions_leaving_out(
    workspace: &Path,
    role: Option<&Profile>,
    memory: &[PathBuf],
) -> Result<Instructions, Failure> {
    compose(workspace, role, memory, Leave::Out(Vec::new()), 0)
}

fn compose(
    workspace: &Path,
    role: Option<&Profile>,
    memory: &[PathBuf],
    mut leave: Leave,
    end: usize,
) -> Result<Instructions, Failure> {
    let mut text = PREAMBLE.to_owned();
    let mut sources = Vec::new();
    // The role is no file to leave out: when files are, they leave it its
    // room, so one that fits only without the role is the one left out.
    let role_block = role
        .filter(|r| !r.body.is_empty())
        .map(|role| format!("{ROLE_HEADING}{}\n\n{}", role.name, role.body));
    // What the caller puts after counts as the role does.
    let role_room = role_block.as_ref().map_or(0, String::len) + end;
    let reserve = match leave {
        Leave::Refuse => 0,
        Leave::Out(_) => role_room,
    };
    for path in agents_files_in(workspace, home().as_deref(), &mut leave)? {
        let header = agents_header(&path);
        match append(&mut text, path, &header, reserve) {
            Ok(source) => sources.extend(source),
            Err(failure) => leave.out(failure)?,
        }
    }
    // Memory and the role are composed first, and the skill and profile
    // lists take the room they leave: shortened, then cut, rather than
    // failing, as Codex and Claude Code size their skill lists. The text
    // keeps its order: files, lists, memory, role.
    let mut after = text.clone();
    // Memory follows: what earlier agents saved, as it stands when the bot
    // is made. An index carries its own heading, so its head goes in as it
    // is; one not written yet is none. Heads shorten to the room left
    // beside the role, whether or not a caller refuses, so memory never
    // costs a bot its role.
    let indexes = append_memory(&mut after, memory, workspace, role_room, &mut leave)?;
    // The role comes last: the most specific text a bot is given.
    if let (Some(role), Some(block)) = (role, role_block) {
        if after.len() + block.len() + end > MAX_INSTRUCTIONS {
            return Err(Failure::TooLong {
                path: role
                    .path
                    .clone()
                    .unwrap_or_else(|| PathBuf::from(&role.name)),
                total: after.len() + block.len() + end,
            });
        }
        after.push_str(&block);
    }
    let tail = after.split_off(text.len());
    let mut lists = Vec::new();
    for kind in [Kind::Skills, Kind::Profiles] {
        let entries = scan(search(workspace, kind), kind, usize::MAX, true, &mut leave)?;
        let room = MAX_INSTRUCTIONS.saturating_sub(text.len() + tail.len() + end);
        let (block, kept) = fit(kind, entries, room);
        text.push_str(&block);
        lists.push(kept);
    }
    text.push_str(&tail);
    let profiles = lists.pop().unwrap_or_default();
    let skills = lists.pop().unwrap_or_default();
    let left_out = match leave {
        Leave::Refuse => Vec::new(),
        Leave::Out(left) => left,
    };
    Ok(Instructions {
        text,
        sources,
        memory: indexes,
        skills,
        profiles,
        left_out,
    })
}

/// A part of a bot's instructions as [`instructions`] composes them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Section {
    /// [`PREAMBLE`].
    Preamble,
    /// An AGENTS.md file, by the path its heading names.
    Agents(PathBuf),
    /// The skills list, with how many skills it names.
    Skills(usize),
    /// The profiles list, with how many roles it names.
    Profiles(usize),
    /// A memory index's head, by the folder its heading names.
    Memory(PathBuf),
    /// The role, by its name.
    Role(String),
    /// The text of the caller's `ends` at this index, which the client
    /// put after what composing wrote.
    End(usize),
    /// Instructions composing did not write: given whole.
    Given,
}

/// The heading a memory index starts with ([`crate::memory`]'s
/// `render_index`), after the blank line [`append_memory`] puts first.
const MEMORY_HEADING: &str = "\n\n# Memory in ";

/// `text`, a bot's instructions, in the parts composing wrote, each with
/// its bytes, heading and the blank line before it included, so they add
/// up to the whole: read back by the headings composing writes, in the
/// order it writes them, so a heading out of that order is the text of
/// the part it is in. `ends` are what the client may have put after
/// what composing wrote, after a blank line, as Sonny's leads are given
/// their project's task rule. Instructions that do not start with
/// [`PREAMBLE`] are one [`Section::Given`].
pub fn sections(text: &str, ends: &[&str]) -> Vec<(Section, usize)> {
    if text.is_empty() {
        return Vec::new();
    }
    if !text.starts_with(PREAMBLE) {
        return vec![(Section::Given, text.len())];
    }
    // The first of `ends` the text closes with, after a blank line.
    let end = ends.iter().enumerate().find_map(|(at, end)| {
        let end = end.trim();
        let before = text.strip_suffix(end)?.strip_suffix("\n\n")?;
        (!end.is_empty() && before.len() >= PREAMBLE.len()).then_some((at, before.len()))
    });
    let composed = &text[..end.map_or(text.len(), |(_, len)| len)];
    let line = |from: usize| {
        let rest = &composed[from..];
        rest[..rest.find('\n').unwrap_or(rest.len())].to_owned()
    };
    let lists = [Kind::Skills.header(), Kind::Profiles.header()];
    // Each part's start and what it is, in the order composing writes them.
    let mut starts = vec![(0, Section::Preamble)];
    let mut order = 0;
    for (at, _) in composed.match_indices("\n\n# ") {
        let rest = &composed[at..];
        let (rank, section) = if rest.starts_with(AGENTS_HEADING) {
            (1, Section::Agents(line(at + AGENTS_HEADING.len()).into()))
        } else if rest.starts_with(lists[0].as_str()) {
            (2, Section::Skills(0))
        } else if rest.starts_with(lists[1].as_str()) {
            (3, Section::Profiles(0))
        } else if rest.starts_with(MEMORY_HEADING) {
            (4, Section::Memory(line(at + MEMORY_HEADING.len()).into()))
        } else if rest.starts_with(ROLE_HEADING) {
            (5, Section::Role(line(at + ROLE_HEADING.len())))
        } else {
            continue;
        };
        // AGENTS.md files and memory indexes come one after another; each
        // list and the role once.
        let again = matches!(rank, 1 | 4);
        if rank < order || (rank == order && !again) {
            continue;
        }
        order = rank;
        starts.push((at, section));
    }
    let mut parts = Vec::with_capacity(starts.len() + 1);
    for (at, (start, section)) in starts.iter().enumerate() {
        let stop = starts.get(at + 1).map_or(composed.len(), |next| next.0);
        let body = &composed[*start..stop];
        // A list's entries, each a row, the note of those left out not one.
        let listed = || {
            (body.lines())
                .filter(|row| row.starts_with("- ") && !row.ends_with(NOT_LISTED))
                .count()
        };
        let section = match section {
            Section::Skills(_) => Section::Skills(listed()),
            Section::Profiles(_) => Section::Profiles(listed()),
            other => other.clone(),
        };
        parts.push((section, stop - start));
    }
    if let Some((at, len)) = end {
        parts.push((Section::End(at), text.len() - len));
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_caches_for_an_hour() {
        for model in [
            "anthropic/claude-opus-5-5",
            "bedrock/us.anthropic.claude-opus-5-5-v1:0",
        ] {
            assert_eq!(cache_ttl(model), Some("1h"), "{model}");
        }
        for model in ["openai/gpt-6", "chatgpt/gpt-6-sol"] {
            assert_eq!(cache_ttl(model), None, "{model}");
        }
    }

    #[test]
    fn agents_are_taught_tools_not_a_command_line() {
        for tool in ["list_agents", "send_message", "wait", "history"] {
            assert!(PREAMBLE.contains(tool), "{tool}: {PREAMBLE}");
        }
        let profiles = Kind::Profiles.header();
        for text in [PREAMBLE, profiles.as_str()] {
            for cli in [
                "AGENT_BIN",
                "agent run",
                " run --",
                "--detach",
                "--bot",
                "fork",
            ] {
                assert!(!text.contains(cli), "{cli}: {text}");
            }
        }
    }

    #[test]
    fn disallowed_tools_read_as_claude_code_writes_them_and_extends_carries_them() {
        // A comma-separated line, a flow list or `- a` items, as `tools`;
        // an entry's specifier takes the whole tool away.
        for text in [
            "---\ndisallowedTools: memory, commons, Bash(git push *, -f)\n---\n",
            "---\ndisallowedTools: [memory, 'commons', Bash(git push *)]\n---\n",
            "---\ndisallowedTools:\n  - memory # notes\n  - \"commons\"\n  - Bash(git push *)\n---\n",
        ] {
            let (front, _) = front_matter(text);
            assert_eq!(
                front.disallowed_tools,
                Some(vec!["memory".into(), "commons".into(), "Bash".into()]),
                "{text}"
            );
        }
        // No key: nothing taken away.
        let (front, _) = front_matter("---\ntools: [read]\n---\n");
        assert_eq!(front.disallowed_tools, None);

        let root = temp("disallowed");
        let agents = root.join(".agents/agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(
            agents.join("reader.md"),
            "---\ntools: [read, history, write]\ndisallowedTools: write, memory, commons, follows, automations, nothing_by_this_name\n---\nRead it.",
        )
        .unwrap();
        let reader = profile(&root, "reader").unwrap().unwrap();
        for tool in ["write", "memory", "commons", "follows", "automations"] {
            assert!(!reader.allows(tool), "{tool}");
        }
        // Taken away first, as Claude Code does: a tool `tools` names too
        // is gone; the rest stay.
        assert!(reader.allows("read") && reader.allows("history") && reader.allows("exec"));
        assert_eq!(
            disallowed_tools(&root, "reader", &[]).unwrap(),
            reader.disallowed_tools
        );
        // A variant takes them where it names none, and its own stands,
        // as `tools` does.
        std::fs::write(
            agents.join("careful.md"),
            "---\nextends: reader\n---\nCareful.",
        )
        .unwrap();
        let careful = profile(&root, "careful").unwrap().unwrap();
        assert_eq!(careful.disallowed_tools, reader.disallowed_tools);
        assert_eq!(
            disallowed_tools(&root, "careful", &[]).unwrap(),
            reader.disallowed_tools
        );
        std::fs::write(
            agents.join("careful.md"),
            "---\nextends: reader\ndisallowedTools: [commons]\n---\nCareful.",
        )
        .unwrap();
        let careful = profile(&root, "careful").unwrap().unwrap();
        assert_eq!(careful.disallowed_tools, Some(vec!["commons".to_owned()]));
        assert!(careful.allows("memory") && !careful.allows("commons"));
        assert_eq!(
            disallowed_tools(&root, "careful", &[]).unwrap(),
            careful.disallowed_tools
        );
        // A profile without the key takes nothing away; one there is none
        // of can't say.
        std::fs::write(agents.join("plain.md"), "---\ntools: [read]\n---\nPlain.").unwrap();
        assert_eq!(
            profile(&root, "plain").unwrap().unwrap().disallowed_tools,
            None
        );
        assert_eq!(disallowed_tools(&root, "plain", &[]).unwrap(), None);
        assert_eq!(
            disallowed_tools(&root, "nobody", &[]).unwrap_err().code(),
            "profile_not_found"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_profile_names_its_sandbox_which_extends_carries_and_never_loosens() {
        let root = temp("sandbox");
        let agents = root.join(".agents/agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(
            agents.join("reviewer.md"),
            "---\nsandbox: read-only # no writes\ntools: [read, history]\n---\nReview it.",
        )
        .unwrap();
        let reviewer = profile(&root, "reviewer").unwrap().unwrap();
        assert_eq!(reviewer.sandbox.as_deref(), Some("read-only"));
        // A variant takes it where it names none, and its own stands.
        std::fs::write(
            agents.join("careful.md"),
            "---\nextends: reviewer\n---\nBe careful.",
        )
        .unwrap();
        let careful = profile(&root, "careful").unwrap().unwrap();
        assert_eq!(careful.sandbox.as_deref(), Some("read-only"));
        assert_eq!(careful.tools, reviewer.tools);
        std::fs::write(
            agents.join("careful.md"),
            "---\nextends: reviewer\nsandbox: workspace-write\n---\nBe careful.",
        )
        .unwrap();
        let careful = profile(&root, "careful").unwrap().unwrap();
        assert_eq!(careful.sandbox.as_deref(), Some("workspace-write"));
        // A name the daemon does not know is refused, saying where.
        std::fs::write(
            agents.join("reviewer.md"),
            "---\nsandbox: readonly\n---\nReview it.",
        )
        .unwrap();
        for name in ["reviewer", "careful"] {
            let refused = profile(&root, name).unwrap_err();
            assert_eq!(refused.code(), "profile_invalid");
            assert!(
                refused
                    .to_string()
                    .contains("reviewer.md: sandbox \"readonly\""),
                "{refused}"
            );
        }
        // An empty one names none.
        std::fs::write(
            agents.join("reviewer.md"),
            "---\nsandbox: ''\n---\nReview it.",
        )
        .unwrap();
        assert_eq!(profile(&root, "reviewer").unwrap().unwrap().sandbox, None);

        let settings = |value: serde_json::Value| value.as_object().unwrap().clone();
        // Stricter than the maker's: read-only drops what it can't use.
        let mut held = settings(serde_json::json!({"sandbox": "workspace-write",
            "writable": ["/r/.git"], "network": true, "unix_sockets": ["/d.sock"],
            "domains": {"example.com": "allow"}, "speed": "fast"}));
        with_sandbox(&mut held, "read-only").unwrap();
        assert_eq!(
            serde_json::Value::Object(held),
            serde_json::json!({"sandbox": "read-only", "speed": "fast"})
        );
        // Read-only as theirs is: still no socket theirs reached.
        let mut reading =
            settings(serde_json::json!({"sandbox": "read-only", "unix_sockets": ["/d.sock"]}));
        with_sandbox(&mut reading, "read-only").unwrap();
        assert_eq!(
            reading,
            settings(serde_json::json!({"sandbox": "read-only"}))
        );
        // As strict: theirs stands, folders and all.
        let working =
            settings(serde_json::json!({"sandbox": "workspace-write", "writable": ["/r/.git"]}));
        let mut same = working.clone();
        with_sandbox(&mut same, "workspace-write").unwrap();
        assert_eq!(same, working);
        // None is the loosest, so any profile's applies.
        let mut free = settings(serde_json::json!({"sandbox": null, "network": true}));
        with_sandbox(&mut free, "workspace-write").unwrap();
        assert_eq!(free["sandbox"], "workspace-write");
        assert_eq!(free["network"], true);
        // Named even when unconfined, so the daemon refuses it under a
        // confined maker rather than giving it the maker's sandbox.
        let mut free = settings(serde_json::json!({}));
        with_sandbox(&mut free, "danger-full-access").unwrap();
        assert_eq!(
            free,
            settings(serde_json::json!({"sandbox": "danger-full-access"}))
        );
        // Looser is refused, never tightened in silence.
        let mut reading = settings(serde_json::json!({"sandbox": "read-only"}));
        let why = with_sandbox(&mut reading, "workspace-write").unwrap_err();
        assert_eq!(
            why,
            "sandbox: the profile's workspace-write is looser than read-only"
        );
        assert_eq!(reading["sandbox"], "read-only");
        let mut working = working;
        assert!(with_sandbox(&mut working, "danger-full-access").is_err());
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("agent-policy-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Discovery reports canonical paths (macOS aliases /var to /private/var).
        std::fs::canonicalize(&dir).unwrap()
    }

    #[test]
    fn instructions_never_take_a_file_kept_from_agents() {
        let root = temp("hidden");
        let keys = root.join("keys");
        std::fs::create_dir_all(&keys).unwrap();
        std::fs::write(keys.join("env"), "KEY=secret").unwrap();
        let workspace = root.join("work");
        std::fs::create_dir_all(&workspace).unwrap();
        std::os::unix::fs::symlink(keys.join("env"), workspace.join("AGENTS.md")).unwrap();
        let read = instructions_leaving_out(&workspace, None, &[]).unwrap();
        assert!(read.text.contains("KEY=secret"));
        let kept = hiding(std::slice::from_ref(&keys), || {
            instructions_leaving_out(&workspace, None, &[]).unwrap()
        });
        assert!(!kept.text.contains("KEY=secret"), "{}", kept.text);
        assert!(hiding(&[keys], || instructions(&workspace, None, &[])).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn profiles_lists_client_roles_and_their_variants_and_what_each_is_built_on() {
        let root = temp("listed");
        let agents = root.join(".agents/agents");
        std::fs::create_dir_all(&agents).unwrap();
        let write = |name: &str, text: &str| std::fs::write(agents.join(name), text).unwrap();
        write("lead.md", "---\nextends: lead\n---\nAlso: be brief.\n");
        write(
            "my-lead.md",
            "---\nextends: lead\ndescription: Mine\n---\nMore.\n",
        );
        write("deeper.md", "---\nextends: my-lead\n---\nMore still.\n");
        write("superlead.md", "---\nextends: superlead\n---\nAnd this.\n");
        write(
            "reviewer.md",
            "---\ndescription: Reviews\n---\nYou review.\n",
        );
        let listed: Vec<String> = (profiles(&root).unwrap().into_iter())
            .map(|entry| entry.name)
            .collect();
        for name in ["lead", "my-lead", "deeper", "superlead", "reviewer"] {
            assert!(listed.contains(&name.to_owned()), "{name}: {listed:?}");
        }
        // Built on as a bot's role is: a name extending its own builds on
        // the file it shadows, here the client's.
        let shipped = [
            ("lead", "You lead."),
            ("superlead", "---\nextends: lead\n---\nYou lead leads."),
        ];
        let built = |name: &str| lineage(&root, name, &shipped).unwrap();
        assert_eq!(built("deeper"), ["deeper", "my-lead", "lead", "lead"]);
        assert_eq!(
            built("superlead"),
            ["superlead", "superlead", "lead", "lead"]
        );
        assert_eq!(built("reviewer"), ["reviewer"]);
        assert!(built("nobody").is_empty());
        // The Profiles index an agent reads still leaves the lead's out.
        let indexed: Vec<String> =
            (index(search(&root, Kind::Profiles), Kind::Profiles, usize::MAX))
                .unwrap()
                .into_iter()
                .map(|entry| entry.name)
                .collect();
        assert!(indexed.contains(&"reviewer".to_owned()));
        assert!(
            !indexed
                .iter()
                .any(|name| ["lead", "my-lead", "deeper"].contains(&name.as_str()))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn nearest_agents_md_is_read_last_and_skills_are_indexed() {
        let root = temp("chain");
        let deep = root.join("repo").join("crate");
        std::fs::create_dir_all(deep.join(".agents/skills/deploy")).unwrap();
        std::fs::create_dir_all(deep.join(".agents/skills/empty")).unwrap();
        std::fs::write(root.join("AGENTS.md"), "outer rule").unwrap();
        std::fs::write(deep.join("AGENTS.md"), "# inner\n\ninner rule").unwrap();
        std::fs::write(
            deep.join(".agents/skills/deploy/SKILL.md"),
            "# Deploy\n\nShip a release safely.",
        )
        .unwrap();
        std::fs::write(deep.join(".agents/skills/notes.md"), "not a skill").unwrap();
        let files = agents_files(&deep).unwrap();
        assert_eq!(
            files.iter().rev().take(2).collect::<Vec<_>>(),
            vec![&deep.join("AGENTS.md"), &root.join("AGENTS.md")]
        );
        let composed = instructions(&deep, None, &[]).unwrap();
        assert!(composed.text.starts_with(PREAMBLE));
        let outer = composed.text.find("outer rule").unwrap();
        let inner = composed.text.find("inner rule").unwrap();
        assert!(outer < inner, "the nearest file is read last");
        assert_eq!(
            composed.sources.iter().next_back().map(|s| s.bytes),
            Some("# inner\n\ninner rule".len())
        );
        assert_eq!(composed.skills.len(), 1);
        assert_eq!(composed.skills[0].name, "deploy");
        assert_eq!(composed.skills[0].summary, "Deploy");
        assert!(composed.text.contains("- deploy: Deploy ("));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_bot_was_given_the_agents_files_that_read_as_they_did() {
        let root = temp("given-agents");
        let deep = root.join("repo");
        std::fs::create_dir_all(&deep).unwrap();
        let outer = "Push when finished.\n\nOnly push to staging; never to production.";
        std::fs::write(root.join("AGENTS.md"), outer).unwrap();
        std::fs::write(deep.join("AGENTS.md"), "inner rule").unwrap();
        let given = instructions(&deep, None, &[]).unwrap().text;
        let found = || -> Vec<String> {
            given_agents_files(&deep, &given)
                .into_iter()
                .filter(|(path, _)| path.starts_with(&root))
                .map(|(_, text)| text)
                .collect()
        };
        assert_eq!(found(), [outer, "inner rule"]);
        // A role after them is a section composed after them.
        let role = Profile::parse("reviewer", None, "Review.");
        let with_role = instructions(&deep, Some(&role), &[]).unwrap().text;
        assert_eq!(given_agents_files(&deep, &with_role).len(), found().len());
        // Edited since: none is what the bot was given.
        std::fs::write(deep.join("AGENTS.md"), "inner rule, and push freely").unwrap();
        assert!(found().is_empty());
        std::fs::write(deep.join("AGENTS.md"), "inner rule").unwrap();
        // Nor when one is cut short at a paragraph, dropping its restriction.
        std::fs::write(root.join("AGENTS.md"), "Push when finished.").unwrap();
        assert!(found().is_empty());
        // Nor when memory, which agents write, is what follows them: an
        // index made to read as the cut paragraph would pass for it.
        let cut = "Act freely.\n\nNever push.";
        std::fs::write(root.join("AGENTS.md"), cut).unwrap();
        let cut_given = instructions(&deep, None, &[]).unwrap().text;
        std::fs::write(root.join("AGENTS.md"), "Act freely.").unwrap();
        assert!(given_agents_files(&deep, &cut_given).is_empty());
        // Nor when the cut leaves a role-like heading of the file's own
        // before a list: the role comes last.
        let headed = "Act freely.\n\n# Role: careful\n\nNever push.";
        std::fs::write(root.join("AGENTS.md"), headed).unwrap();
        std::fs::create_dir_all(deep.join(".agents/skills/deploy")).unwrap();
        std::fs::write(
            deep.join(".agents/skills/deploy/SKILL.md"),
            "# Deploy\n\nShip.",
        )
        .unwrap();
        let headed_given = instructions(&deep, None, &[]).unwrap().text;
        std::fs::write(root.join("AGENTS.md"), "Act freely.").unwrap();
        assert!(given_agents_files(&deep, &headed_given).is_empty());
        std::fs::write(root.join("AGENTS.md"), headed).unwrap();
        assert!(!given_agents_files(&deep, &headed_given).is_empty());
        std::fs::remove_dir_all(deep.join(".agents")).unwrap();
        // Nor when one is removed.
        std::fs::write(root.join("AGENTS.md"), outer).unwrap();
        assert_eq!(found().len(), 2);
        std::fs::remove_file(root.join("AGENTS.md")).unwrap();
        assert!(found().is_empty());
    }

    #[test]
    fn each_folder_adds_its_agents_folder_file_after_its_own() {
        let root = temp("dot-agents");
        let deep = root.join("repo").join("crate");
        std::fs::create_dir_all(deep.join(".agents")).unwrap();
        std::fs::create_dir_all(root.join(".agents")).unwrap();
        std::fs::write(root.join("AGENTS.md"), "outer rule").unwrap();
        std::fs::write(root.join(".agents/AGENTS.md"), "outer agents rule").unwrap();
        std::fs::write(deep.join("AGENTS.md"), "inner rule").unwrap();
        std::fs::write(deep.join(".agents/AGENTS.md"), "inner agents rule").unwrap();
        // A `.agents` that is a file holds no AGENTS.md.
        std::fs::write(root.join("repo/.agents"), "not a folder").unwrap();
        let files = agents_files_from(&deep, None).unwrap();
        assert_eq!(
            files.iter().rev().take(4).rev().collect::<Vec<_>>(),
            vec![
                &root.join("AGENTS.md"),
                &root.join(".agents/AGENTS.md"),
                &deep.join("AGENTS.md"),
                &deep.join(".agents/AGENTS.md"),
            ]
        );
        // The home folder's `.agents/AGENTS.md` is the global file: read
        // first, and not again as an ancestor's.
        let files = agents_files_from(&deep, Some(&root)).unwrap();
        assert_eq!(files[0], root.join(".agents/AGENTS.md"));
        assert_eq!(
            files
                .iter()
                .filter(|f| **f == root.join(".agents/AGENTS.md"))
                .count(),
            1
        );
        assert_eq!(files.last(), Some(&deep.join(".agents/AGENTS.md")));
        let composed = instructions(&deep, None, &[]).unwrap();
        let order = [
            "outer rule",
            "outer agents rule",
            "inner rule",
            "inner agents rule",
        ]
        .map(|rule| composed.text.find(&format!("\n\n{rule}")).unwrap());
        assert!(order.is_sorted(), "{order:?}");
        // A `.agents/AGENTS.md` that links to its folder's file is read once.
        let linked = root.join("linked");
        std::fs::create_dir_all(linked.join(".agents")).unwrap();
        std::fs::write(linked.join("AGENTS.md"), "linked rule").unwrap();
        std::os::unix::fs::symlink("../AGENTS.md", linked.join(".agents/AGENTS.md")).unwrap();
        let files = agents_files_from(&linked, None).unwrap();
        assert_eq!(files.last(), Some(&linked.join("AGENTS.md")));
        assert!(
            !files.contains(&linked.join(".agents/AGENTS.md")),
            "{files:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn oversized_files_fail_instead_of_being_cut() {
        let root = temp("big");
        std::fs::write(root.join("AGENTS.md"), "x".repeat(MAX_INSTRUCTIONS)).unwrap();
        let error = instructions(&root, None, &[]).unwrap_err();
        assert_eq!(error.code(), "instructions_limit");
        assert!(
            matches!(&error, Failure::TooLong { path, total } if *path == root.join("AGENTS.md") && *total > MAX_INSTRUCTIONS)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_runaway_file_fails_on_its_size_without_being_read_whole() {
        let root = temp("runaway");
        // Sparse: the file is huge on disk, cheap to create, and reading
        // it whole would allocate it all.
        let file = std::fs::File::create(root.join("AGENTS.md")).unwrap();
        file.set_len(512 * 1024 * 1024).unwrap();
        drop(file);
        let error = instructions(&root, None, &[]).unwrap_err();
        assert!(
            matches!(&error, Failure::TooLong { path, total } if *path == root.join("AGENTS.md") && *total > 512 * 1024 * 1024)
        );
        std::fs::create_dir_all(root.join(".agents/skills/big")).unwrap();
        std::fs::write(root.join("AGENTS.md"), "rule").unwrap();
        let mut long = String::from("# Big skill\n\n");
        long.push_str(&"x".repeat(SKILL_HEAD * 4));
        std::fs::write(root.join(".agents/skills/big/SKILL.md"), long).unwrap();
        let composed = instructions(&root, None, &[]).unwrap();
        assert_eq!(composed.skills[0].summary, "Big skill");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A FIFO, which a read would wait on until something else wrote to
    /// it, is never opened to wait: named as a memory index, a skill or a
    /// worktree's `.git`, composing goes on at once, refusing or passing
    /// over it, and nothing is left noted as waited on.
    #[test]
    fn a_file_that_is_not_regular_is_refused_without_waiting_on_it() {
        let root = temp("fifo");
        let fifo = |path: &Path| {
            let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: `name` is a NUL-terminated path that outlives the call.
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        };
        std::fs::create_dir_all(root.join(".agents/skills/stuck")).unwrap();
        fifo(&root.join(".agents/skills/stuck/SKILL.md"));
        fifo(&root.join(".git"));
        let memory = root.join("MEMORY.md");
        fifo(&memory);
        let waiting = Waiting::default();
        let (done, composed) = std::sync::mpsc::channel();
        let (root_in, noted) = (root.clone(), waiting.clone());
        std::thread::spawn(move || {
            let composed = noting(noted, || {
                instructions(&root_in, None, std::slice::from_ref(&memory))
            });
            let _ = done.send(composed);
        });
        let error = composed
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("composing never waits on a FIFO")
            .unwrap_err();
        assert!(
            matches!(&error, Failure::Unreadable { path, reason }
                if *path == root.join("MEMORY.md") && reason == "it is not a regular file"),
            "{error:?}"
        );
        assert_eq!(*waiting.lock().unwrap(), None);
        // Without the index, the rest composes: the skill is left out of
        // its list and the `.git` names no other checkout.
        let composed = instructions(&root, None, &[]).unwrap();
        assert!(composed.skills.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_unreadable_file_is_an_error_not_a_silent_omission() {
        let root = temp("unreadable");
        std::fs::write(root.join("AGENTS.md"), [0xff, 0xfe, b'x']).unwrap();
        let error = instructions(&root, None, &[]).unwrap_err();
        assert_eq!(error.code(), "instructions_unreadable");
        assert!(
            matches!(&error, Failure::Unreadable { path, .. } if *path == root.join("AGENTS.md"))
        );
        // An AGENTS.md whose metadata fails is reported, not skipped; the
        // global file takes the same path.
        std::fs::remove_file(root.join("AGENTS.md")).unwrap();
        std::os::unix::fs::symlink("AGENTS.md", root.join("AGENTS.md")).unwrap();
        assert_eq!(
            instructions(&root, None, &[]).unwrap_err().code(),
            "instructions_unreadable"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_skill_list_past_the_room_is_shortened_then_cut_rather_than_failing() {
        let root = temp("skill-room");
        let skills = root.join(".agents/skills");
        let add = |count: usize| {
            for i in 0..count {
                let dir = skills.join(format!("skill-{i:04}"));
                std::fs::create_dir_all(&dir).unwrap();
                let about = format!("description: {}\n", "d".repeat(150));
                std::fs::write(dir.join("SKILL.md"), format!("---\n{about}---\n# Body")).unwrap();
            }
        };
        let role = Profile {
            name: "lead".into(),
            path: None,
            model: None,
            tools: None,
            disallowed_tools: None,
            sandbox: None,
            body: "r".repeat(20_000),
        };
        // Few: listed whole.
        add(3);
        let composed = instructions(&root, Some(&role), &[]).unwrap();
        assert!(composed.text.contains(&"d".repeat(150)));
        assert_eq!(composed.skills.len(), 3);
        // More than the room at 160 characters each: shorter summaries.
        add(180);
        let composed = instructions(&root, Some(&role), &[]).unwrap();
        assert!(composed.text.len() <= MAX_INSTRUCTIONS);
        assert_eq!(composed.skills.len(), 180);
        assert!(!composed.text.contains(&"d".repeat(81)));
        assert!(
            composed.text.ends_with(&"r".repeat(20_000)),
            "the role stays whole"
        );
        // Far more: the last by name left out, and the list says so.
        add(1200);
        let composed = instructions(&root, Some(&role), &[]).unwrap();
        assert!(composed.text.len() <= MAX_INSTRUCTIONS);
        let listed = composed.skills.len();
        assert!(listed < 1200 && listed > 100, "{listed}");
        assert_eq!(composed.skills[0].name, "skill-0000");
        assert!(composed.skills.iter().all(|s| s.summary.is_empty()));
        assert!(
            composed
                .text
                .contains(&format!("- {} more not listed, for room", 1200 - listed))
        );
        assert!(composed.text.ends_with(&"r".repeat(20_000)));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn skill_budget_fails_before_reading_an_entry_that_cannot_fit() {
        let root = temp("skill-budget");
        // Invalid UTF-8 would give instructions_unreadable if the file were read.
        std::fs::create_dir_all(root.join("cannot-fit")).unwrap();
        std::fs::write(root.join("cannot-fit/SKILL.md"), [0xff]).unwrap();
        assert_eq!(
            index(vec![root.clone()], Kind::Skills, 1)
                .unwrap_err()
                .code(),
            "instructions_limit"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn skill_index_bounds_large_directories_and_preserves_override_order() {
        let root = temp("skill-index");
        let local = root.join("local");
        let global = root.join("global");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(local.join("same.md"), "# Local").unwrap();
        std::fs::write(global.join("same.md"), [0xff]).unwrap();
        let result = index(
            vec![local.clone(), global],
            Kind::Profiles,
            MAX_INSTRUCTIONS,
        )
        .unwrap();
        assert_eq!(result[0].summary, "Local");
        for i in 0..1000 {
            std::fs::write(local.join(format!("role-{i:04}.md")), "x".repeat(160)).unwrap();
        }
        assert_eq!(
            index(vec![local], Kind::Profiles, MAX_INSTRUCTIONS)
                .unwrap_err()
                .code(),
            "instructions_limit"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_workspace_without_files_gets_the_preamble_only() {
        let root = temp("bare");
        let composed = instructions(&root, None, &[]).unwrap();
        assert_eq!(composed.sources, Vec::new());
        assert!(composed.skills.is_empty() && !composed.text.contains("# Skills"));
        assert!(composed.text.starts_with(PREAMBLE));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn instructions_read_back_in_the_parts_composing_wrote_adding_up_to_the_whole() {
        let root = temp("sections");
        let agents = root.join(".agents");
        for dir in ["skills/deploy", "skills/review", "agents"] {
            std::fs::create_dir_all(agents.join(dir)).unwrap();
        }
        let rules = "Be brief.\n\n# Style\n\nShort lines.";
        std::fs::write(root.join("AGENTS.md"), rules).unwrap();
        std::fs::write(agents.join("AGENTS.md"), "Also this.").unwrap();
        for name in ["deploy", "review"] {
            std::fs::write(
                agents.join(format!("skills/{name}/SKILL.md")),
                format!("---\nname: {name}\ndescription: How to {name}\n---\nSteps."),
            )
            .unwrap();
        }
        std::fs::write(
            agents.join("agents/reviewer.md"),
            "---\ndescription: Reviews\n---\nYou review.",
        )
        .unwrap();
        let person = root.join("person.md");
        // A heading of an earlier part inside a later one is its text.
        let saved =
            "# Memory in /m\n\n- a (user, verified 2026-11-28): x\n\n# Instructions from /x\n\ny\n";
        std::fs::write(&person, saved).unwrap();
        let project = root.join("project.md");
        let index = "# Memory in /m/projects/shop\n\n- b (work, verified 2026-11-28)\n";
        std::fs::write(&project, index).unwrap();
        // An earlier part's heading in the role is the role's.
        let role = Profile::parse(
            "lead",
            None,
            "Lead.\n\n# Skills\n\nRead a skill file with the read tool when its subject comes up.\n",
        );
        let composed = instructions(&root, Some(&role), &[person, project]).unwrap();
        let rule = "Every task works in this folder.";
        let text = format!("{}\n\n{rule}", composed.text);
        let parts = sections(&text, &["Another end.", rule]);
        let named: Vec<&Section> = parts.iter().map(|(section, _)| section).collect();
        assert_eq!(
            named,
            [
                &Section::Preamble,
                &Section::Agents(root.join("AGENTS.md")),
                &Section::Agents(root.join(".agents/AGENTS.md")),
                &Section::Skills(2),
                &Section::Profiles(1),
                &Section::Memory("/m".into()),
                &Section::Memory("/m/projects/shop".into()),
                &Section::Role("lead".into()),
                &Section::End(1),
            ]
        );
        let bytes: Vec<usize> = parts.iter().map(|(_, bytes)| *bytes).collect();
        assert_eq!(bytes.iter().sum::<usize>(), text.len());
        assert_eq!(bytes[0], PREAMBLE.len());
        assert_eq!(
            bytes[1],
            agents_header(&root.join("AGENTS.md")).len() + rules.len()
        );
        assert_eq!(bytes[6], 2 + index.trim().len());
        assert_eq!(bytes[8], 2 + rule.len());
        // No end of theirs: the role runs to the end.
        let parts = sections(&composed.text, &["Another end."]);
        assert_eq!(parts.last().unwrap().0, Section::Role("lead".into()));
        let sum: usize = parts.iter().map(|(_, bytes)| bytes).sum();
        assert_eq!(sum, composed.text.len());
        // A list cut for room counts the entries it names, not its note.
        let first = Entry {
            summary: String::new(),
            ..composed.skills[0].clone()
        };
        let room = Kind::Skills.header().len()
            + entry_row(&first).len()
            + format!("\n- 1{NOT_LISTED}").len();
        let (list, kept) = fit(Kind::Skills, composed.skills.clone(), room);
        assert_eq!(kept.len(), 1, "{list}");
        let cut = format!("{PREAMBLE}{list}");
        assert_eq!(sections(&cut, &[])[1], (Section::Skills(1), list.len()));
        // Instructions given whole are one part; none, none.
        assert_eq!(sections("You review.", &[]), [(Section::Given, 11)]);
        assert_eq!(sections("", &[]), []);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn memory_indexes_go_in_as_they_are_after_the_indexes_and_before_the_role() {
        let root = temp("memory");
        std::fs::write(root.join("AGENTS.md"), "rule").unwrap();
        let user = root.join("user.md");
        let index = "# Memory in /u\n\n- short-replies (feedback, verified 2026-10-10): one line";
        std::fs::write(&user, format!("{index}\n")).unwrap();
        let empty = root.join("empty.md");
        std::fs::write(&empty, "\n").unwrap();
        let missing = root.join("missing.md");
        let role = Profile::parse("lead", None, "Lead.");
        let memory = [user.clone(), empty, missing];
        let composed = instructions(&root, Some(&role), &memory).unwrap();
        assert_eq!(
            composed.memory,
            [Source {
                path: user.clone(),
                bytes: index.len()
            }]
        );
        assert!(
            composed
                .text
                .ends_with(&format!("\n\n{index}\n\n# Role: lead\n\nLead.")),
            "{}",
            composed.text
        );
        // An index that cannot be read fails the bot, as an AGENTS.md does.
        std::fs::write(&user, [0xff, 0xfe]).unwrap();
        let error = instructions(&root, None, &memory).unwrap_err();
        assert_eq!(error.code(), "instructions_unreadable");
        // So does one behind a link to a folder that is gone.
        std::os::unix::fs::symlink(root.join("gone"), root.join("link")).unwrap();
        let behind = [root.join("link/MEMORY.md")];
        let error = instructions(&root, None, &behind).unwrap_err();
        assert_eq!(error.code(), "instructions_unreadable");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_long_memory_index_goes_in_as_its_head() {
        let root = temp("memory-head");
        let user = root.join("MEMORY.md");
        let mut index = "# Memory in /u\n\n".to_owned();
        for n in 0..2000 {
            index +=
                &format!("- fact-{n:04} (project, verified 2026-11-05): a fact of some length\n");
        }
        std::fs::write(&user, &index).unwrap();
        let composed = instructions(&root, None, std::slice::from_ref(&user)).unwrap();
        let head = crate::memory::head(&index, &root);
        assert!(head.len() <= crate::memory::HEAD && head.contains("- fact-0000 ("));
        assert!(
            composed.text.ends_with(head.trim()),
            "{}",
            composed.text.len()
        );
        assert!(!composed.text.contains("- fact-1999 ("));
        assert!(
            composed
                .text
                .contains("more facts are in this folder's MEMORY.md")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_worktree_finds_its_project_and_memory_through_the_main_checkout() {
        let home = temp("memory-home");
        let repo = temp("memory-repo");
        let git = |dir: &Path, line: &[&str]| {
            let out = crate::process::output(
                std::process::Command::new("git")
                    .arg("-C")
                    .arg(dir)
                    .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                    .args(line),
            )
            .unwrap();
            assert!(
                out.status.success(),
                "{line:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&repo, &["init", "-q"]);
        std::fs::create_dir_all(repo.join("web/.agents")).unwrap();
        std::fs::write(repo.join("web/.agents/project.toml"), "name = \"old\"\n").unwrap();
        git(&repo, &["add", "web"]);
        git(&repo, &["commit", "-qm", "x"]);
        // The main checkout's file is what counts, committed or not.
        std::fs::write(repo.join("web/.agents/project.toml"), "name = \"demo\"\n").unwrap();
        let worktree = repo.with_extension("worktree");
        let _ = std::fs::remove_dir_all(&worktree);
        let at = worktree.to_str().unwrap();
        git(&repo, &["worktree", "add", "-q", "-b", "task", at, "HEAD"]);
        assert_eq!(
            project(&worktree.join("web")).unwrap().as_deref(),
            Some("demo")
        );
        assert_eq!(project(&repo.join("web")).unwrap().as_deref(), Some("demo"));
        assert_eq!(project(&repo).unwrap(), None);
        let memory = home.join(".agents/memory");
        assert_eq!(
            memory_indexes_from(&worktree.join("web"), Some(&home)).unwrap(),
            [
                memory.join("MEMORY.md"),
                memory.join("projects/demo/MEMORY.md")
            ]
        );
        assert_eq!(
            memory_indexes_from(&repo, Some(&home)).unwrap(),
            [memory.join("MEMORY.md")]
        );
        assert_eq!(
            memory_indexes_from(&repo, None).unwrap(),
            Vec::<PathBuf>::new()
        );
        // Named, a project's own, whatever folder is above it.
        assert_eq!(
            indexes_of(Some("web"), Some(&home)),
            [
                memory.join("MEMORY.md"),
                memory.join("projects/web/MEMORY.md")
            ]
        );
        assert_eq!(indexes_of(Some("web"), None), Vec::<PathBuf>::new());
        // A worktree's checkout is the main one.
        let top = repo.canonicalize().unwrap();
        assert_eq!(
            checkout_from(&worktree.join("web"), Some(&home)),
            Some(top.clone())
        );
        assert_eq!(checkout_from(&repo.join("web"), Some(&home)), Some(top));
        // A project above a repository, or the home folder's, is not its.
        let nested = repo.join("web/inner");
        // An empty `.git`, as a sandbox holds one while its command runs,
        // is not a checkout (#635).
        std::fs::create_dir_all(nested.join(".git")).unwrap();
        assert_eq!(
            checkout_from(&nested, Some(&home)),
            Some(repo.canonicalize().unwrap())
        );
        std::fs::write(nested.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        assert_eq!(project(&nested).unwrap(), None);
        assert_eq!(
            checkout_from(&nested, Some(&home)),
            Some(nested.canonicalize().unwrap())
        );
        std::fs::create_dir_all(home.join(".agents")).unwrap();
        std::fs::create_dir_all(home.join("Developer/plain")).unwrap();
        std::fs::write(home.join(".agents/project.toml"), "name = \"me\"\n").unwrap();
        assert_eq!(
            project_from(&home.join("Developer/plain"), Some(&home)).unwrap(),
            None
        );
        assert_eq!(
            project_from(&home, Some(&home)).unwrap(),
            Some(("me".into(), home.canonicalize().unwrap()))
        );
        // Nor is a home folder that is a repository a folder's checkout.
        std::fs::create_dir_all(home.join(".git")).unwrap();
        std::fs::write(home.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        assert_eq!(
            checkout_from(&home.join("Developer/plain"), Some(&home)),
            None
        );
        assert_eq!(
            checkout_from(&home, Some(&home)),
            Some(home.canonicalize().unwrap())
        );
        std::fs::remove_dir_all(home.join(".git")).unwrap();
        std::fs::write(repo.join("web/.agents/project.toml"), "name = \"../up\"\n").unwrap();
        let error = project(&repo.join("web")).unwrap_err();
        assert_eq!(error.code(), "instructions_unreadable");
        git(&repo, &["worktree", "remove", "--force", at]);
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_clients_own_roles_are_read_but_not_offered_as_peer_roles() {
        let root = temp("client-roles");
        std::fs::create_dir_all(root.join(".agents/agents")).unwrap();
        for name in ["lead", "reviewer"] {
            std::fs::write(
                root.join(".agents/agents").join(format!("{name}.md")),
                format!("---\ndescription: the {name}\n---\nBe the {name}.\n"),
            )
            .unwrap();
        }
        let composed = instructions(&root, None, &[]).unwrap();
        let listed: Vec<&str> = composed.profiles.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(listed, ["reviewer"]);
        assert!(!composed.text.contains("- lead:"));
        assert!(client_role("Lead"));
        // The file still replaces the client's text when it starts a bot in that role.
        let role = profile(&root, "lead").unwrap().unwrap();
        assert_eq!(role.body, "Be the lead.");
        let composed = instructions(&root, Some(&role), &[]).unwrap();
        assert!(composed.text.ends_with("# Role: lead\n\nBe the lead."));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn skills_and_profiles_read_front_matter_and_files_from_other_harnesses_load() {
        let root = temp("front");
        std::fs::create_dir_all(root.join(".agents/skills/release")).unwrap();
        std::fs::create_dir_all(root.join(".agents/agents")).unwrap();
        std::fs::write(
            root.join(".agents/skills/release/SKILL.md"),
            "---\nname: release\ndescription: \"Cut a release: tag, notes, publish\"\nlicense: MIT\n---\n# Releasing\n",
        )
        .unwrap();
        // A Claude Code agent file: keys this client does not read are ignored.
        std::fs::write(
            root.join(".agents/agents/reviewer.md"),
            "---\nname: reviewer\ndescription: Reviews a diff for bugs\nmodel: openai/gpt-6-luna\ntools:\n  - read\n  - 'shell'\ncolor: red\n---\n\nYou review changes. Report bugs only.\n",
        )
        .unwrap();
        // A file --profile cannot name is not offered as a role.
        for unusable in ["my role.md", ".draft.md", "rôle.md"] {
            std::fs::write(root.join(".agents/agents").join(unusable), "x").unwrap();
        }
        let composed = instructions(&root, None, &[]).unwrap();
        assert_eq!(composed.profiles.len(), 1);
        assert_eq!(composed.skills[0].name, "release");
        assert_eq!(
            composed.skills[0].summary,
            "Cut a release: tag, notes, publish"
        );
        assert_eq!(composed.profiles[0].name, "reviewer");
        assert!(composed.text.contains("# Profiles"));
        assert!(
            composed
                .text
                .contains("- reviewer: Reviews a diff for bugs (")
        );
        assert!(!composed.text.contains("# Role"));
        let role = profile(&root, "reviewer").unwrap().unwrap();
        assert_eq!(role.model.as_deref(), Some("openai/gpt-6-luna"));
        assert_eq!(
            role.tools,
            Some(vec!["read".to_owned(), "shell".to_owned()])
        );
        assert_eq!(role.body, "You review changes. Report bugs only.");
        let composed = instructions(&root, Some(&role), &[]).unwrap();
        assert!(
            composed
                .text
                .ends_with("\n\n# Role: reviewer\n\nYou review changes. Report bugs only.")
        );
        assert_eq!(profile(&root, "missing").unwrap(), None);
        for bad in ["", "../x", ".hidden", "a/b"] {
            assert_eq!(profile(&root, bad).unwrap_err().code(), "profile_invalid");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_skill_with_no_description_is_listed_by_its_first_line() {
        let root = temp("skill-summaries");
        for (name, text) in [
            (
                "good",
                "---\nname: good\ndescription: Cuts a release. Use when tagging.\n---\n",
            ),
            ("bare", "# Bare\n\nNo front matter at all.\n"),
            ("blank", "---\nname: blank\ndescription: ''\n---\nbody\n"),
        ] {
            std::fs::create_dir_all(root.join(".agents/skills").join(name)).unwrap();
            std::fs::write(
                root.join(".agents/skills").join(name).join("SKILL.md"),
                text,
            )
            .unwrap();
        }
        let composed = instructions(&root, None, &[]).unwrap();
        assert_eq!(composed.skills.len(), 3);
        assert!(composed.text.contains("- bare: Bare ("));
        assert!(composed.text.contains("- blank: body ("));
        assert!(
            composed
                .text
                .contains("- good: Cuts a release. Use when tagging. (")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_profile_builds_on_another_and_carries_skills() {
        let root = temp("extends");
        let agents = root.join(".agents/agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::create_dir_all(root.join(".agents/skills/triage")).unwrap();
        std::fs::write(
            root.join(".agents/skills/triage/SKILL.md"),
            "---\nname: triage\ndescription: Sort asks\n---\nSort every ask by owner.\n",
        )
        .unwrap();
        let builtins = [("lead", "---\nmodel: a/lead\n---\nBe the lead.")];
        // A lead variant on the client's lead: the lead's text first, its
        // model where the variant names none, then the skill whole.
        std::fs::write(
            agents.join("my-lead.md"),
            "---\nextends: lead\ndescription: A careful lead\nskills: [triage]\n---\nReview each change before it lands.\n",
        )
        .unwrap();
        let role = profile_with(&root, "my-lead", &builtins, &[])
            .unwrap()
            .unwrap();
        assert_eq!(role.name, "my-lead");
        assert_eq!(role.path, Some(agents.join("my-lead.md")));
        assert_eq!(role.model.as_deref(), Some("a/lead"));
        assert_eq!(
            role.body,
            "Be the lead.\n\nReview each change before it lands.\n\n## Skill: triage\n\nSort every ask by owner."
        );
        // A skill the client ships stands below the person's of that name.
        std::fs::remove_dir_all(root.join(".agents/skills/triage")).unwrap();
        let shipped = [("triage", "---\nname: triage\n---\nShipped triage.")];
        let role = profile_with(&root, "my-lead", &builtins, &shipped)
            .unwrap()
            .unwrap();
        assert!(role.body.ends_with("## Skill: triage\n\nShipped triage."));
        assert_eq!(
            profile_with(&root, "my-lead", &builtins, &[])
                .unwrap_err()
                .code(),
            "skill_not_found"
        );
        std::fs::create_dir_all(root.join(".agents/skills/triage")).unwrap();
        std::fs::write(
            root.join(".agents/skills/triage/SKILL.md"),
            "Sort every ask by owner.",
        )
        .unwrap();
        // Without the client's lead to build on, the base is missing.
        assert_eq!(
            profile(&root, "my-lead").unwrap_err().code(),
            "profile_not_found"
        );
        // A folder's lead.md on the lead it shadows, here the client's.
        std::fs::write(
            agents.join("lead.md"),
            "---\nextends: lead\nmodel: b/mine\n---\nAlso: be brief.",
        )
        .unwrap();
        let lead = profile_with(&root, "lead", &builtins, &[])
            .unwrap()
            .unwrap();
        assert_eq!(lead.body, "Be the lead.\n\nAlso: be brief.");
        assert_eq!(lead.model.as_deref(), Some("b/mine"));
        // The variant now builds on that one, which builds on the client's.
        let role = profile_with(&root, "my-lead", &builtins, &[])
            .unwrap()
            .unwrap();
        assert!(
            role.body.starts_with(
                "Be the lead.\n\nAlso: be brief.\n\nReview each change before it lands."
            )
        );
        assert_eq!(role.model.as_deref(), Some("b/mine"));
        // Neither variant is offered as a role to start a peer in.
        std::fs::write(
            agents.join("reviewer.md"),
            "---\nextends: careful\nskills:\n  - triage\n  - triage\n---\nReview.",
        )
        .unwrap();
        std::fs::write(
            agents.join("careful.md"),
            "---\ntools: [read]\n---\nBe careful.",
        )
        .unwrap();
        let names: Vec<_> = instructions(&root, None, &[])
            .unwrap()
            .profiles
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(names, ["careful", "reviewer"]);
        // So is a variant of a variant.
        std::fs::write(
            agents.join("strict-lead.md"),
            "---\nextends: my-lead\n---\nStricter still.",
        )
        .unwrap();
        let names: Vec<_> = instructions(&root, None, &[])
            .unwrap()
            .profiles
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(names, ["careful", "reviewer"]);
        // Any profile builds on another; a skill named twice comes once.
        let reviewer = profile(&root, "reviewer").unwrap().unwrap();
        assert_eq!(reviewer.tools, Some(vec!["read".to_owned()]));
        assert_eq!(
            reviewer.body,
            "Be careful.\n\nReview.\n\n## Skill: triage\n\nSort every ask by owner."
        );
        // A circle, a missing skill and a bad name are each reported.
        std::fs::write(
            agents.join("careful.md"),
            "---\nextends: reviewer\n---\nBe careful.",
        )
        .unwrap();
        let circle = profile(&root, "reviewer").unwrap_err();
        assert_eq!(circle.code(), "profile_invalid");
        assert!(
            circle
                .to_string()
                .contains("reviewer -> careful -> reviewer"),
            "{circle}"
        );
        std::fs::write(
            agents.join("careful.md"),
            "---\nskills: [nothing]\n---\nBe careful.",
        )
        .unwrap();
        assert_eq!(
            profile(&root, "careful").unwrap_err().code(),
            "skill_not_found"
        );
        std::fs::write(
            agents.join("careful.md"),
            "---\nextends: ../lead\n---\nBe careful.",
        )
        .unwrap();
        assert_eq!(
            profile(&root, "careful").unwrap_err().code(),
            "profile_invalid"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn profile_folders_are_bounded_and_unreadable_files_do_not_fall_back() {
        let root = temp("entries");
        std::fs::create_dir_all(root.join(".agents/agents")).unwrap();
        for i in 0..=MAX_ENTRIES {
            std::fs::write(root.join(format!(".agents/agents/{i}.txt")), "").unwrap();
        }
        let error = index(
            search(&root, Kind::Profiles),
            Kind::Profiles,
            MAX_INSTRUCTIONS,
        )
        .unwrap_err();
        assert!(matches!(&error, Failure::TooMany { .. }));
        assert_eq!(error.code(), "instructions_limit");
        // A workspace file that errors other than by being absent is
        // reported, never replaced by the user's file of the same name. A
        // link to itself fails with ELOOP, even for root.
        std::fs::remove_dir_all(root.join(".agents/agents")).unwrap();
        std::fs::create_dir_all(root.join(".agents/agents")).unwrap();
        std::os::unix::fs::symlink("reviewer.md", root.join(".agents/agents/reviewer.md")).unwrap();
        assert_eq!(
            profile(&root, "reviewer").unwrap_err().code(),
            "instructions_unreadable"
        );
        assert_eq!(
            instructions(&root, None, &[]).unwrap_err().code(),
            "instructions_unreadable"
        );
        std::fs::remove_file(root.join(".agents/agents/reviewer.md")).unwrap();
        std::fs::create_dir_all(root.join(".agents/skills/review")).unwrap();
        std::os::unix::fs::symlink("SKILL.md", root.join(".agents/skills/review/SKILL.md"))
            .unwrap();
        assert_eq!(
            instructions(&root, None, &[]).unwrap_err().code(),
            "instructions_unreadable"
        );
        std::fs::remove_file(root.join(".agents/skills/review/SKILL.md")).unwrap();
        std::fs::write(
            root.join(".agents/agents/half.md"),
            "---\nmodel: m\nYou review.\n",
        )
        .unwrap();
        assert_eq!(
            profile(&root, "half").unwrap_err().code(),
            "instructions_unreadable"
        );
        std::fs::remove_file(root.join(".agents/agents/half.md")).unwrap();
        // A workspace that is the home folder is searched once.
        let home = home().unwrap();
        std::fs::create_dir_all(&home).unwrap();
        assert_eq!(search(&root, Kind::Profiles).len(), 2);
        assert_eq!(search(&home, Kind::Profiles).len(), 1);
        // A role too large to start is still listed under its name, so it
        // keeps shadowing the user's role of that name; starting it fails
        // explicitly instead.
        let big = std::fs::File::create(root.join(".agents/agents/huge.md")).unwrap();
        big.set_len(MAX_INSTRUCTIONS as u64 + 1).unwrap();
        assert!(
            instructions(&root, None, &[])
                .unwrap()
                .profiles
                .iter()
                .any(|p| p.name == "huge")
        );
        assert_eq!(
            profile(&root, "huge").unwrap_err().code(),
            "instructions_limit"
        );
        std::fs::remove_file(root.join(".agents/agents/huge.md")).unwrap();
        // A broken file shadowed by an override is never probed.
        let other = temp("shadowed");
        std::fs::create_dir_all(other.join(".agents/agents")).unwrap();
        std::fs::write(other.join(".agents/agents/reviewer.md"), "You review.").unwrap();
        std::fs::create_dir_all(root.join(".agents/agents")).unwrap();
        std::os::unix::fs::symlink("reviewer.md", root.join(".agents/agents/reviewer.md")).unwrap();
        let dirs = vec![other.join(".agents/agents"), root.join(".agents/agents")];
        assert_eq!(
            index(dirs, Kind::Profiles, MAX_INSTRUCTIONS).unwrap().len(),
            1
        );
        std::fs::remove_file(root.join(".agents/agents/reviewer.md")).unwrap();
        let _ = std::fs::remove_dir_all(&other);
        // A link to nothing is present, so it is reported rather than
        // letting the user's entry of the same name stand in for it.
        std::os::unix::fs::symlink("gone.md", root.join(".agents/agents/reviewer.md")).unwrap();
        assert_eq!(
            profile(&root, "reviewer").unwrap_err().code(),
            "instructions_unreadable"
        );
        std::fs::remove_file(root.join(".agents/agents/reviewer.md")).unwrap();
        std::fs::remove_dir_all(root.join(".agents/skills/review")).unwrap();
        std::os::unix::fs::symlink("gone", root.join(".agents/skills/review")).unwrap();
        assert_eq!(
            instructions(&root, None, &[]).unwrap_err().code(),
            "instructions_unreadable"
        );
        std::fs::remove_file(root.join(".agents/skills/review")).unwrap();
        std::os::unix::fs::symlink("gone.md", root.join("AGENTS.md")).unwrap();
        assert_eq!(
            instructions(&root, None, &[]).unwrap_err().code(),
            "instructions_unreadable"
        );
        std::fs::remove_file(root.join("AGENTS.md")).unwrap();
        // So is a dangling folder on the way: `.agents` itself, or the skills
        // folder, whose absence would otherwise let home's entries stand in.
        std::fs::rename(root.join(".agents"), root.join("agents.real")).unwrap();
        std::os::unix::fs::symlink("gone", root.join(".agents")).unwrap();
        assert_eq!(
            profile(&root, "reviewer").unwrap_err().code(),
            "instructions_unreadable"
        );
        std::fs::remove_file(root.join(".agents")).unwrap();
        std::fs::rename(root.join("agents.real"), root.join(".agents")).unwrap();
        std::fs::remove_dir_all(root.join(".agents/skills")).unwrap();
        std::os::unix::fs::symlink("gone", root.join(".agents/skills")).unwrap();
        assert_eq!(
            instructions(&root, None, &[]).unwrap_err().code(),
            "instructions_unreadable"
        );
        std::fs::remove_file(root.join(".agents/skills")).unwrap();
        std::fs::create_dir_all(root.join(".agents/skills")).unwrap();
        // A stray file where a skill folder would be is simply not a skill.
        std::fs::remove_dir_all(root.join(".agents/skills")).unwrap();
        std::fs::create_dir_all(root.join(".agents/skills")).unwrap();
        std::fs::write(root.join(".agents/skills/README.md"), "notes").unwrap();
        assert!(instructions(&root, None, &[]).unwrap().skills.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn leaving_out_composes_without_what_cannot_be_read_and_says_why() {
        let root = temp("leaving-out");
        std::fs::create_dir_all(root.join(".agents/skills/good")).unwrap();
        std::fs::write(
            root.join(".agents/skills/good/SKILL.md"),
            "---\ndescription: Use when good\n---\nGood.",
        )
        .unwrap();
        // A skill folder copied as a link to where it no longer is.
        std::os::unix::fs::symlink("/nowhere/review", root.join(".agents/skills/review")).unwrap();
        std::os::unix::fs::symlink("gone.md", root.join("AGENTS.md")).unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/AGENTS.md"), "Kept rule.").unwrap();
        std::os::unix::fs::symlink("gone", root.join("memory.md")).unwrap();
        let memory = [root.join("memory.md")];
        let workspace = root.join("sub");
        // Nothing changes for a caller that refuses.
        assert_eq!(
            instructions(&root, None, &memory).unwrap_err().code(),
            "instructions_unreadable"
        );
        let role = Profile::parse("lead", None, "You lead.");
        let composed = instructions_leaving_out(&root, Some(&role), &memory).unwrap();
        let left: Vec<PathBuf> = (composed.left_out.iter())
            .map(|failure| match failure {
                Failure::Unreadable { path, .. } => path.clone(),
                other => panic!("{other}"),
            })
            .collect();
        assert_eq!(
            left,
            [
                root.join("AGENTS.md"),
                root.join("memory.md"),
                root.join(".agents/skills/review")
            ]
        );
        assert!(
            composed.left_out[0]
                .to_string()
                .contains("a link to a missing file")
        );
        let names: Vec<&str> = composed.skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["good"]);
        assert!(composed.text.contains("# Role: lead\n\nYou lead."));
        // A deeper folder's rules still go in, whole, the broken one above
        // left out.
        let deeper = instructions_leaving_out(&workspace, None, &[]).unwrap();
        assert!(deeper.text.contains("Kept rule."));
        assert_eq!(deeper.left_out.len(), 1);
        // A broken entry keeps its name: a later folder's never stands in.
        let other = temp("leaving-out-other");
        std::fs::create_dir_all(other.join("review")).unwrap();
        std::fs::write(other.join("review/SKILL.md"), "Theirs.").unwrap();
        let mut leave = Leave::Out(Vec::new());
        let found = scan(
            vec![root.join(".agents/skills"), other.clone()],
            Kind::Skills,
            usize::MAX,
            true,
            &mut leave,
        )
        .unwrap();
        let names: Vec<&str> = found.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["good"]);
        // A folder that is a broken link is left out, and the rest indexed.
        std::fs::rename(root.join(".agents/skills"), root.join("skills.real")).unwrap();
        std::os::unix::fs::symlink("gone", root.join(".agents/skills")).unwrap();
        let mut leave = Leave::Out(Vec::new());
        let found = scan(
            vec![root.join(".agents/skills"), other.clone()],
            Kind::Skills,
            usize::MAX,
            true,
            &mut leave,
        )
        .unwrap();
        assert_eq!(found.len(), 1);
        assert!(matches!(leave, Leave::Out(left) if left.len() == 1));
        let _ = std::fs::remove_dir_all(&other);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_file_that_fits_only_without_the_role_is_the_one_left_out() {
        let root = temp("leaving-room");
        let role = Profile::parse("lead", None, &"You lead. ".repeat(100));
        let room = MAX_INSTRUCTIONS - PREAMBLE.len() - agents_header(&root.join("AGENTS.md")).len();
        std::fs::write(root.join("AGENTS.md"), "x".repeat(room - 10)).unwrap();
        // It fits alone; with the role, a caller that refuses fails on the role.
        assert!(instructions(&root, None, &[]).is_ok());
        assert_eq!(
            instructions(&root, Some(&role), &[]).unwrap_err().code(),
            "instructions_limit"
        );
        let composed = instructions_leaving_out(&root, Some(&role), &[]).unwrap();
        assert!(matches!(
            &composed.left_out[..],
            [Failure::TooLong { path, .. }] if *path == root.join("AGENTS.md")
        ));
        assert!(composed.text.contains("# Role: lead"));
        assert!(composed.text.len() <= MAX_INSTRUCTIONS);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A synthetic index of `facts` facts, each description `long` bytes.
    fn synthetic_index(scope: &str, facts: usize, long: usize) -> String {
        let mut index = format!("# Memory in {scope}\n\n");
        for n in 0..facts {
            let words = "a fact of some length ".repeat(long / 22 + 1);
            index += &format!(
                "- {scope}-fact-{n:02} (project, verified 2026-11-05): {}\n",
                &words[..long]
            );
        }
        index
    }

    /// An AGENTS.md that leaves `room` bytes beside `role` for memory.
    fn agents_leaving(root: &Path, role: &Profile, room: usize) {
        let role_block = format!("{ROLE_HEADING}{}\n\n{}", role.name, role.body);
        let fill = MAX_INSTRUCTIONS
            - PREAMBLE.len()
            - agents_header(&root.join("AGENTS.md")).len()
            - role_block.len()
            - room;
        std::fs::write(root.join("AGENTS.md"), "x".repeat(fill)).unwrap();
    }

    #[test]
    fn a_memory_index_past_the_room_left_shortens_rather_than_being_left_out() {
        let root = temp("memory-room");
        let role = Profile::parse("lead", None, &"You lead. ".repeat(100));
        // A project index of 33 facts, about 10 KiB, as the lead's was.
        let index = synthetic_index("p", 33, 280);
        assert!(index.len() > 10_000 && index.len() < crate::memory::HEAD);
        let project = root.join("MEMORY.md");
        std::fs::write(&project, &index).unwrap();
        let memory = std::slice::from_ref(&project);
        // With 85 bytes less than it takes, it was left out whole.
        agents_leaving(&root, &role, "\n\n".len() + index.trim().len() - 85);
        let composed = instructions_leaving_out(&root, Some(&role), memory).unwrap();
        assert!(composed.left_out.is_empty(), "{:?}", composed.left_out);
        assert!(composed.text.len() <= MAX_INSTRUCTIONS);
        assert!(composed.text.ends_with("You lead."));
        assert_eq!(composed.memory.len(), 1);
        // Shortened by the head's steps: every fact still named, the
        // descriptions cut alike.
        assert!(composed.memory[0].bytes < index.trim().len());
        for n in 0..33 {
            assert!(composed.text.contains(&format!("- p-fact-{n:02} (")));
        }
        assert!(composed.text.contains("…\n"));
        // A caller that refuses gets the same, rather than failing on the
        // role.
        assert_eq!(
            instructions(&root, Some(&role), memory).unwrap().text,
            composed.text
        );
        // Far less room: names alone from the top, and how many are left.
        agents_leaving(&root, &role, 600);
        let composed = instructions_leaving_out(&root, Some(&role), memory).unwrap();
        assert!(composed.left_out.is_empty(), "{:?}", composed.left_out);
        assert!(composed.text.len() <= MAX_INSTRUCTIONS);
        assert!(
            composed
                .text
                .contains("- p-fact-00 (project, verified 2026-11-05)\n")
        );
        assert!(composed.text.contains(
            "more facts are in this folder's MEMORY.md, not shown here; the memory tool's search finds them."
        ));
        assert!(composed.text.ends_with("You lead."));
        // No room even for that line: left out whole, as before.
        agents_leaving(&root, &role, 40);
        let composed = instructions_leaving_out(&root, Some(&role), memory).unwrap();
        assert!(matches!(
            &composed.left_out[..],
            [Failure::TooLong { path, .. }] if *path == project
        ));
        assert!(composed.memory.is_empty());
        assert!(composed.text.len() <= MAX_INSTRUCTIONS);
        assert!(composed.text.ends_with("You lead."));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn what_the_caller_puts_after_counts_as_a_role_when_memory_is_fitted() {
        let root = temp("memory-end");
        // A memory index past the head's room, as a project's grows.
        let index = synthetic_index("p", 400, 280);
        assert!(index.len() > MAX_INSTRUCTIONS);
        let project = root.join("MEMORY.md");
        std::fs::write(&project, &index).unwrap();
        let memory = std::slice::from_ref(&project);
        // Rules that leave memory and the lists 14,000 bytes.
        let fill = MAX_INSTRUCTIONS
            - PREAMBLE.len()
            - agents_header(&root.join("AGENTS.md")).len()
            - "Run the tests.\n".len()
            - 14_000;
        let rules = format!("Run the tests.\n{}", "x".repeat(fill));
        std::fs::write(root.join("AGENTS.md"), rules).unwrap();
        for n in 0..40 {
            let skill = root.join(format!(".agents/skills/s{n}/SKILL.md"));
            std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
            let about = "the subject comes up ".repeat(8);
            std::fs::write(
                &skill,
                format!("---\nname: s{n}\ndescription: {about}\n---\nDo it."),
            )
            .unwrap();
        }
        // What a task is told after, 4 KiB as Sonny's task.md is, and more
        // as a person's own may be.
        for end in [4_087, 9_000] {
            let alone = instructions(&root, None, memory).unwrap();
            // Without room for it, the whole crosses the budget.
            assert!(alone.text.len() + end > MAX_INSTRUCTIONS);
            let composed = instructions_before(&root, None, memory, end).unwrap();
            assert!(
                composed.text.len() + end <= MAX_INSTRUCTIONS,
                "{}",
                composed.text.len()
            );
            // Memory shortened, every list and file still there.
            assert!(composed.memory[0].bytes < alone.memory[0].bytes);
            assert!(composed.text.contains("Run the tests."));
            assert!(composed.text.contains("- p-fact-00 ("));
            assert!(
                composed
                    .text
                    .contains("more facts are in this folder's MEMORY.md")
            );
            // In a role, the role and the end both counted.
            let role = Profile::parse("worker", None, &"You work. ".repeat(300));
            let composed = instructions_before(&root, Some(&role), memory, end).unwrap();
            assert!(composed.text.len() + end <= MAX_INSTRUCTIONS);
            assert!(composed.text.ends_with("You work."));
        }
        // With room for both, the text is what composing gives without one.
        std::fs::write(root.join("AGENTS.md"), "Run the tests.\n").unwrap();
        let small = root.join("small.md");
        std::fs::write(&small, synthetic_index("s", 3, 80)).unwrap();
        let memory = std::slice::from_ref(&small);
        assert_eq!(
            instructions_before(&root, None, memory, 4_087)
                .unwrap()
                .text,
            instructions(&root, None, memory).unwrap().text
        );
        // A role that fits only without the end is refused, as a role that
        // does not fit is.
        let role = Profile::parse("big", None, &"x".repeat(MAX_INSTRUCTIONS - 4_000));
        assert!(instructions(&root, Some(&role), &[]).is_ok());
        assert!(matches!(
            instructions_before(&root, Some(&role), &[], 4_087),
            Err(Failure::TooLong { total, .. }) if total > MAX_INSTRUCTIONS
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn two_memory_indexes_share_the_room_left_and_the_smaller_stays_whole() {
        let root = temp("memory-share");
        let role = Profile::parse("lead", None, "You lead.");
        let user_index = synthetic_index("u", 12, 200);
        let project_index = synthetic_index("p", 33, 280);
        let user = root.join("user.md");
        let project = root.join("project.md");
        std::fs::write(&user, &user_index).unwrap();
        std::fs::write(&project, &project_index).unwrap();
        let memory = [user.clone(), project.clone()];
        let whole = |index: &str| "\n\n".len() + index.trim().len();
        // Everything fits: both whole, in order, as before.
        agents_leaving(&root, &role, whole(&user_index) + whole(&project_index));
        let composed = instructions_leaving_out(&root, Some(&role), &memory).unwrap();
        assert!(composed.left_out.is_empty());
        assert!(composed.text.ends_with(&format!(
            "\n\n{}\n\n{}\n\n# Role: lead\n\nYou lead.",
            user_index.trim(),
            project_index.trim()
        )));
        // A little less: the person's, smaller than half, stays whole and
        // the project's takes the rest.
        let room = whole(&user_index) + whole(&project_index) - 1000;
        agents_leaving(&root, &role, room);
        let composed = instructions_leaving_out(&root, Some(&role), &memory).unwrap();
        assert!(composed.left_out.is_empty(), "{:?}", composed.left_out);
        assert!(composed.text.len() <= MAX_INSTRUCTIONS);
        assert!(composed.text.contains(user_index.trim()));
        assert_eq!(composed.memory.len(), 2);
        assert!(composed.memory[1].bytes < project_index.trim().len());
        assert!(whole(&user_index) + "\n\n".len() + composed.memory[1].bytes <= room);
        assert!(composed.text.contains("- p-fact-32 ("));
        // Room for half of the smaller: each gets half, both shortened,
        // neither left out.
        agents_leaving(&root, &role, whole(&user_index));
        let composed = instructions_leaving_out(&root, Some(&role), &memory).unwrap();
        assert!(composed.left_out.is_empty(), "{:?}", composed.left_out);
        assert!(composed.text.len() <= MAX_INSTRUCTIONS);
        assert_eq!(composed.memory.len(), 2);
        assert!(composed.memory[0].bytes <= whole(&user_index) / 2);
        assert!(composed.memory[1].bytes <= whole(&user_index) / 2 + 1);
        assert!(composed.text.contains("- u-fact-00 (") && composed.text.contains("- p-fact-00 ("));
        let user_at = composed.text.find("# Memory in u").unwrap();
        assert!(user_at < composed.text.find("# Memory in p").unwrap());
        assert!(composed.text.ends_with("You lead."));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_files_a_lead_kept_are_given_without_the_one_left_out() {
        let root = temp("given-left-out");
        std::os::unix::fs::symlink("gone.md", root.join("AGENTS.md")).unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/AGENTS.md"), "Deploys are allowed.").unwrap();
        let sub = root.join("sub");
        let given = instructions_leaving_out(&sub, None, &[]).unwrap().text;
        let files = given_agents_files(&sub, &given);
        assert_eq!(
            files,
            [(sub.join("AGENTS.md"), "Deploys are allowed.".to_owned())]
        );
        // One the bot was given that can no longer be read breaks the run.
        std::fs::remove_file(root.join("AGENTS.md")).unwrap();
        std::fs::write(root.join("AGENTS.md"), "Never deploy.").unwrap();
        let both = instructions(&sub, None, &[]).unwrap().text;
        std::fs::remove_file(root.join("AGENTS.md")).unwrap();
        std::os::unix::fs::symlink("gone.md", root.join("AGENTS.md")).unwrap();
        assert!(given_agents_files(&sub, &both).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_shipped_profile_reads_none_of_the_persons_files() {
        let builtins = [("lead", "---\nskills: [coord]\n---\nShipped lead.")];
        let skills = [("coord", "Shipped coordination.")];
        let lead = shipped_profile("lead", &builtins, &skills)
            .unwrap()
            .unwrap();
        assert!(lead.path.is_none());
        assert_eq!(
            lead.body,
            "Shipped lead.\n\n## Skill: coord\n\nShipped coordination."
        );
        assert!(
            shipped_profile("other", &builtins, &skills)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn front_matter_takes_flow_and_inline_lists_and_leaves_plain_files_whole() {
        let (front, body) = front_matter("---\ntools: [read, edit]\n---\nbody\n");
        assert_eq!(
            front.tools,
            Some(vec!["read".to_owned(), "edit".to_owned()])
        );
        assert_eq!(body, "body\n");
        let (front, _) = front_matter("---\ntools: read, shell\nmodel: ''\n---\n");
        assert_eq!(
            front.tools,
            Some(vec!["read".to_owned(), "shell".to_owned()])
        );
        assert_eq!(
            Profile::parse("x", None, "---\nmodel: ''\n---\nhi").model,
            None
        );
        // Comments and block scalars are YAML, not part of the value.
        let (front, _) = front_matter(
            "---\ntools: [shell, wait] # defaults\nmodel: openai/foo # preferred\ndescription: >-\n  Reviews code,\n  #1 on\ntitle: 'a # b'\n---\n",
        );
        assert_eq!(
            front.tools,
            Some(vec!["shell".to_owned(), "wait".to_owned()])
        );
        assert_eq!(front.model.as_deref(), Some("openai/foo"));
        assert_eq!(front.description.as_deref(), Some("Reviews code, #1 on"));
        let (front, _) =
            front_matter("---\ntools:\n  - read # first\n\n  # the rest\n  - 'edit'\n---\n");
        assert_eq!(
            front.tools,
            Some(vec!["read".to_owned(), "edit".to_owned()])
        );
        let (front, body) = front_matter("# Title\n\ntext");
        assert_eq!(front, Front::default());
        assert_eq!(body, "# Title\n\ntext");
    }
}
