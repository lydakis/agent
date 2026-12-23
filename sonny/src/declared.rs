//! The tools Sonny declares for the bots it opens: the daemon shows them to
//! the model and records each call, with a fixed result or with the one
//! Sonny's lookout answers (`served`), and Sonny gives the calls their
//! meaning. A bot reacts to the person, asks them to decide something,
//! keeps its plan where they see it, keeps notes in the margin beside the
//! conversation, and puts windows and panes where they look; a lead also
//! resolves its tasks, makes projects and subscribes to the lookout, a
//! task resolves itself, and every agent starts and removes tasks, as deep
//! as the daemon lets a line go.
//!
//! Sonny declares them once, as six tool sets the daemon keeps
//! (`declare_set`), and a bot follows the sets of its role by name: a
//! tool added to a set reaches every bot that follows it at its next
//! turn, with no write to any bot.
use crate::served::Role;
use serde_json::{Value, json};

/// Memory and problem reports, which every agent of Sonny's has.
pub const BASE: &str = "sonny";
/// `exec`, in a set of its own: both its texts together are most of what
/// a set may take.
pub const EXEC: &str = "sonny.exec";
/// The browser and the desktop.
pub const ACTS: &str = "sonny.acts";
/// What reaches the person and other agents: reactions, asks, the plan,
/// the margin, live panes, follows, showing an agent, automations and the
/// commons while it is on.
pub const AGENT: &str = "sonny.agent";
/// Starting and removing tasks, and workflows.
pub const TASKS: &str = "sonny.tasks";
/// Making projects: a lead's alone, which no bot it makes takes.
pub const LEAD: &str = "sonny.lead";

/// Every set, in the order a bot follows them.
pub const ALL: [&str; 6] = [BASE, EXEC, ACTS, AGENT, TASKS, LEAD];

/// The sets whose tools act outside the agent's sandbox, which a gate
/// Sonny sets names (`served::GATED`, by set).
pub const GATED: [&str; 4] = [EXEC, ACTS, TASKS, LEAD];

/// The set of Sonny's that has the gated tool `tool` (`served::GATED`).
pub fn set_of(tool: &str) -> Option<&'static str> {
    use crate::served as s;
    Some(match tool {
        s::EXEC => EXEC,
        s::BROWSER | s::DESKTOP => ACTS,
        s::START | s::REMOVE | s::WORKFLOW => TASKS,
        s::PROJECT => LEAD,
        _ => return None,
    })
}

/// The sets a bot in `role` follows: a workflow's worker the first three,
/// a task the first five, a lead all six.
pub fn sets_of(role: Role) -> &'static [&'static str] {
    match (role.lead, role.worker) {
        (true, _) => &ALL,
        (false, true) => &ALL[..3],
        (false, false) => &ALL[..5],
    }
}

/// One of Sonny's sets, as `declare_set` takes it.
#[derive(Debug, Clone, PartialEq)]
pub struct Set {
    pub name: &'static str,
    pub tools: Vec<Value>,
    /// Whether a bot made by one that follows it follows it too.
    pub inherit: bool,
}

/// Sonny's six sets, built from the files of the moment: a set with no
/// tools (`exec` with no MCP server and no code mode) is declared empty,
/// which removes it.
pub fn sets() -> Vec<Set> {
    let set = |name, tools: Vec<Value>| Set {
        name,
        tools: tools.into_iter().map(kinded).collect(),
        inherit: name != LEAD,
    };
    let mut agent = own();
    agent.extend(crate::served::agent_tools());
    let base = vec![crate::served::memory(), crate::problems::tool()];
    let acts: Vec<Value> = (crate::browser::tool().into_iter())
        .chain(crate::desktop::tool())
        .collect();
    let tasks = crate::served::task_tools();
    let lead = vec![crate::served::project()];
    // `exec` describes those of the rest code mode keeps for scripts.
    let others: Vec<Value> = [&base, &acts, &agent, &tasks, &lead]
        .into_iter()
        .flatten()
        .cloned()
        .collect();
    vec![
        set(BASE, base),
        set(EXEC, exec(&others).into_iter().collect()),
        set(ACTS, acts),
        set(AGENT, agent),
        set(TASKS, tasks),
        set(LEAD, lead),
    ]
}

/// `exec` as `others`, Sonny's other tools, have it described, with the
/// text an agent in a sandbox is shown, the shell's fields for leaving
/// it, as `description_sandboxed`.
pub fn exec(others: &[Value]) -> Option<Value> {
    let mut exec = crate::exec::tool(false, others)?;
    if let Some(confined) = crate::exec::tool(true, others)
        && confined["description"] != exec["description"]
    {
        exec["description_sandboxed"] = confined["description"].clone();
    }
    Some(exec)
}

/// The tools a bot in `role` has of Sonny's sets, in the order it follows
/// them, as the daemon resolves them: a later set's tool of a name taking
/// an earlier one's place.
pub fn tools(role: Role) -> Vec<Value> {
    let followed = sets_of(role);
    let mut tools: Vec<Value> = Vec::new();
    for set in sets()
        .into_iter()
        .filter(|set| followed.contains(&set.name))
    {
        for tool in set.tools {
            match tools.iter().position(|have| have["name"] == tool["name"]) {
                Some(at) => tools[at] = tool,
                None => tools.push(tool),
            }
        }
    }
    tools
}

/// The tools Sonny declares that no host answers, those every bot but a
/// worker has: built from no file, so a script's every call can read
/// their names.
fn own() -> Vec<Value> {
    vec![
        crate::reactions::tool(),
        crate::asks::tool(),
        crate::asks::close_tool(),
        crate::secrets::tool(),
        crate::plan::tool(),
        crate::margin::tool(),
        crate::live::tool(),
        crate::end_turn::tool(),
    ]
}

/// The names of [`own`]'s tools.
pub fn own_names() -> Vec<Value> {
    own().into_iter().map(|tool| tool["name"].clone()).collect()
}

/// `tool` with the kind its calls' rows in the agent's audit trail name:
/// what it does, in the trail's words. Memory is files; a script's calls
/// are MCP's, and the browser and the desktop their own; the rest work
/// with agents and the person.
fn kinded(mut tool: Value) -> Value {
    let kind = match tool["name"].as_str().unwrap_or_default() {
        crate::served::MEMORY => "file",
        crate::served::EXEC => "mcp",
        crate::served::BROWSER => "browser",
        crate::served::DESKTOP => "desktop",
        _ => "agents",
    };
    tool["kind"] = json!(kind);
    tool
}

/// The `create` fields that have a bot in `role` follow Sonny's sets, and
/// take of them all but those `disallowed` (a profile's
/// `disallowedTools`) names.
pub fn chosen(role: Role, disallowed: Option<&[String]>) -> serde_json::Map<String, Value> {
    let mut fields = serde_json::Map::new();
    fields.insert("sets".into(), json!(sets_of(role)));
    let names: Vec<&String> = (disallowed.into_iter().flatten())
        .filter(|name| tool_named(name))
        .collect();
    if !names.is_empty() {
        fields.insert("select".into(), json!({"remove": names}));
    }
    fields
}

/// Whether a profile's `disallowedTools` entry names a tool, as the
/// daemon takes a name: 1 to 64 letters, digits, `_` or `-`. One that is
/// no name, such as a command pattern (`Bash(git push *)`), takes no tool
/// away.
pub fn tool_named(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && (name.bytes()).all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The name of the one-time step that moves the agents Sonny declared on
/// before onto its sets ([`crate::upgrade::MIGRATIONS`]).
pub const ONTO_SETS: &str = "tool-sets";

/// The names of every tool of Sonny's, by `sets`, the commons' too, while
/// it is off as well: what an agent holds that is Sonny's.
fn sonnys(sets: &[Set]) -> std::collections::HashSet<String> {
    (sets.iter().flat_map(|set| set.tools.iter()))
        .chain([&crate::served::commons()])
        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
        .collect()
}

/// The `configure` that moves the agent `record` describes, which holds a
/// tool Sonny answers, onto Sonny's `sets`, keeping exactly the tools of
/// Sonny's it has: it follows its role's sets, the role told as the tool
/// host told it (a workflow's worker by its name, a lead by the tool only
/// a lead has, else a task), and removes each of their tools it lacks
/// that some other agent has, as `others` names those tools. A tool it
/// lacks that no other agent has, it took no other way before: the tool
/// host gave it any it had none of but those its
/// profile takes away, as `taken` reads them, and none when that can't be
/// told; so it goes without those still. `taken` is read only for such a
/// tool. Its own list keeps what it holds that is not Sonny's; a gate
/// Sonny set (its one gate, tagged as Sonny tags them) names the gated
/// sets, and of its tools those the agent keeps. `None` for an agent that
/// holds no tool Sonny answers.
pub fn onto_sets(
    record: &Value,
    sets: &[Set],
    others: &std::collections::BTreeSet<String>,
    taken: impl FnOnce() -> Result<Option<Vec<String>>, String>,
) -> Option<serde_json::Map<String, Value>> {
    let declared = record["declared"].as_array()?;
    if !(declared.iter()).any(|tool| tool["answered_by"] == crate::served::TAG) {
        return None;
    }
    let role = match (record["name"].as_str()).is_some_and(crate::workflow::is_worker) {
        true => Role::WORKER,
        false
            if declared
                .iter()
                .any(|tool| tool["name"] == crate::served::PROJECT) =>
        {
            Role::LEAD
        }
        false => Role::TASK,
    };
    let followed = sets_of(role);
    let names = sonnys(sets);
    let has = |name: &str| declared.iter().any(|tool| tool["name"] == name);
    let mut remove: Vec<&str> = Vec::new();
    let mut taken = Some(taken);
    let mut profile: Option<Result<Option<Vec<String>>, String>> = None;
    for tool in (sets.iter())
        .filter(|set| followed.contains(&set.name))
        .flat_map(|set| set.tools.iter())
    {
        let name = tool["name"].as_str().unwrap_or_default();
        if has(name) || remove.contains(&name) {
            continue;
        }
        let goes = others.contains(name)
            || match profile.get_or_insert_with(|| taken.take().map_or(Ok(None), |read| read())) {
                Ok(taken) => !agent_client::policy::allows(taken.as_deref(), name),
                Err(_) => true,
            };
        if goes {
            remove.push(name);
        }
    }
    let own: Vec<&Value> = (declared.iter())
        .filter(|tool| {
            tool["answered_by"] != crate::served::TAG
                && !(tool["name"].as_str()).is_some_and(|name| names.contains(name))
        })
        .collect();
    let mut fields = serde_json::Map::new();
    fields.insert("bot".into(), record["name"].clone());
    fields.insert("bot_id".into(), record["bot_id"].clone());
    fields.insert("sets".into(), json!(followed));
    if !remove.is_empty() {
        fields.insert("select".into(), json!({"remove": remove}));
    }
    fields.insert("declare".into(), json!(own));
    // Sonny's gate, the one an agent it made has. The daemon refuses one
    // that names a tool the agent goes without, such as one Sonny no
    // longer has.
    if let [gate] = record["gates"].as_array().map(Vec::as_slice).unwrap_or(&[])
        && matches!(gate["tag"].as_str(), Some("auto" | "manual"))
    {
        let tools: Vec<&Value> = (gate["tools"].as_array().into_iter().flatten())
            .filter(|tool| {
                (record["tools"].as_array()).is_some_and(|tools| tools.contains(tool))
                    || own.iter().any(|kept| kept["name"] == **tool)
            })
            .collect();
        fields.insert("approve".into(), json!(tools));
        fields.insert("approve_sets".into(), json!(GATED));
        fields.insert("approver".into(), gate["tag"].clone());
        if !gate["expire_ms"].is_null() {
            fields.insert("approve_expire_ms".into(), gate["expire_ms"].clone());
        }
    }
    Some(fields)
}

/// A profile comes from the lead's folder. Resolve the chain only for a
/// profiled agent, one indexed name at a time, without keeping all makers.
/// A recycled name is not a maker. A failed read must not be treated as
/// a missing lead (which would take tools away on conversion).
async fn profile_lead(client: &agent_client::Client, record: &Value) -> Result<Option<Value>, ()> {
    if !record["profile"].is_string() || !record["created_by"].is_string() {
        return Ok(None);
    }
    let mut next = record["created_by"].clone();
    let mut expected = record["created_by_id"].clone();
    for _ in 1..256 {
        let Some(name) = next.as_str() else {
            break;
        };
        let mut pages = crate::tool_host::Pages::default();
        let Some(mut rows) = pages.next(client, Some(&[name])).await? else {
            break;
        };
        let Some(mut maker) = rows.pop() else {
            break;
        };
        if maker["name"] != next || !expected.is_null() && maker["bot_id"] != expected {
            break;
        }
        if crate::project::is_lead_record(&maker) {
            return Ok(Some(maker));
        }
        next = maker["created_by"].take();
        expected = maker["created_by_id"].take();
    }
    Ok(None)
}

/// A profile that cannot be read grants nothing new.
fn taken_away(record: &Value, lead: Option<&Value>) -> Result<Option<Vec<String>>, String> {
    let named = record["profile"].as_str();
    if named.is_none() && !crate::project::is_lead_record(record) {
        return Ok(None);
    }
    let owner = match lead {
        Some(lead) => lead,
        None if !record["created_by"].is_string() => record,
        None => return Err("the lead whose folder its profile is read in is gone".into()),
    };
    let folder = std::path::Path::new(owner["workspace"].as_str().ok_or("no folder")?);
    let name = match named {
        Some(name) => name.to_owned(),
        None => crate::project::lead_profile(&crate::project::read(folder)?)?,
    };
    crate::project::disallowed_tools(folder, &name)
}

/// Keep the most recent list, not one schema per digest or a copy per
/// agent. Even the same digest across page boundaries costs one inspect.
/// Interleaved lists may be read again; each is checked against the
/// incarnation and the digest the page named.
#[derive(Default)]
struct LastList {
    digest: String,
    declared: Value,
}

impl LastList {
    async fn read(&mut self, client: &agent_client::Client, bot: &Value) -> Result<(), ()> {
        let digest = bot["declared_digest"].as_str().ok_or(())?;
        if self.digest != digest || self.declared.is_null() {
            let mut record = client
                .request(
                    "inspect",
                    json!({"bot":bot["name"], "bot_id":bot["bot_id"]}),
                )
                .await
                .map_err(|_| ())?;
            if record["declared_digest"] != digest || !record["declared"].is_array() {
                return Err(());
            }
            self.digest = digest.to_owned();
            self.declared = record["declared"].take();
        }
        Ok(())
    }
}

/// First learn which of Sonny's tools anyone holds, **including closed
/// agents**. Only these names affect removal decisions. A later page can
/// change the very first decision, so do not configure during this walk.
async fn convert(
    client: &agent_client::Client,
    sets: &[Set],
    record: &std::path::Path,
) -> Result<(), String> {
    let mut list = LastList::default();
    let saved = crate::upgrade::held_tools(record)?;
    let holding = if let Some(saved) = saved {
        saved
    } else {
        let names = sonnys(sets);
        let mut holding = std::collections::BTreeSet::new();
        let mut migrate = false;
        let mut pages = crate::tool_host::Pages::default();
        while let Some(rows) = pages
            .next(client, None)
            .await
            .map_err(|()| "agent listing interrupted")?
        {
            for bot in rows {
                if bot["declared_digest"].is_null() {
                    continue;
                }
                list.read(client, &bot)
                    .await
                    .map_err(|()| "declaration unavailable")?;
                for tool in list.declared.as_array().ok_or("missing declarations")? {
                    migrate |= tool["answered_by"] == crate::served::TAG;
                    if let Some(name) = tool["name"].as_str()
                        && names.contains(name)
                    {
                        holding.insert(name.to_owned());
                    }
                }
            }
        }
        if !migrate {
            return Ok(());
        }
        holding
    };
    // A previous attempt may have renamed successfully but failed to
    // sync its directory. Require a durable publish even in that case.
    crate::upgrade::remember_tools(record, &holding).await?;

    // Re-read current rows (especially gates), not a fleet of saved ones.
    // An interrupted walk retries against the same original holdings.
    let mut pages = crate::tool_host::Pages::default();
    while let Some(rows) = pages
        .next(client, None)
        .await
        .map_err(|()| "agent listing interrupted")?
    {
        for mut bot in rows {
            if bot["declared_digest"].is_null() {
                continue;
            }
            list.read(client, &bot)
                .await
                .map_err(|()| "declaration unavailable")?;
            let declared = list.declared.as_array().ok_or("missing declarations")?;
            if !declared
                .iter()
                .any(|tool| tool["answered_by"] == crate::served::TAG)
            {
                continue;
            }
            let lead = profile_lead(client, &bot)
                .await
                .map_err(|()| "maker lookup interrupted")?;
            bot["declared"] = list.declared.take();
            let fields = onto_sets(&bot, sets, &holding, || taken_away(&bot, lead.as_ref()));
            list.declared = bot["declared"].take();
            let Some(fields) = fields else {
                continue;
            };
            if let Err(error) = client.request("configure", Value::Object(fields)).await
                && error.code != "bot_not_found"
            {
                return Err(error.code);
            }
        }
    }
    Ok(())
}

/// Move each Sonny declaration onto its role's sets once a store.
pub async fn move_onto(
    client: &agent_client::Client,
    sets: &[Set],
    record: &std::path::Path,
) -> bool {
    let done = async {
        convert(client, sets, record).await?;
        crate::upgrade::record_steps(record, vec![ONTO_SETS.to_owned()]).await
    }
    .await;
    if let Err(error) = done {
        crate::lookout::say(json!({"event":"tool_sets_incomplete","error":error}));
        return false;
    }
    true
}

/// The lead whose line the bot `record` describes is in: the nearest of
/// its makers that leads, with `maker` giving the bot that made a bot, as
/// a listing of every bot already read does, or the CLI. `None` for a
/// line no lead heads, such as one an agent the person made with `--new`
/// starts, or one whose maker is gone.
pub fn lead_by(record: &Value, maker: impl Fn(&Value) -> Option<Value>) -> Option<Value> {
    let mut at = record.clone();
    // A line of agents each made by the one before; a cycle the store
    // cannot hold, but a bound all the same.
    for _ in 0..256 {
        if crate::project::is_lead_record(&at) {
            return Some(at);
        }
        if !at["created_by"].is_string() {
            return None;
        }
        // The maker by the id it made it with, not another of its name.
        match maker(&at) {
            Some(next)
                if at["created_by_id"].is_null()
                    || next["bot_id"].is_null()
                    || next["bot_id"] == at["created_by_id"] =>
            {
                at = next
            }
            _ => return None,
        }
    }
    None
}

/// The role of the bot `record` describes: a lead's or a workflow
/// worker's, by its name, or a task's.
pub fn role(record: &Value) -> Role {
    let name = record["name"].as_str().unwrap_or_default();
    match (
        crate::project::is_lead(name),
        crate::workflow::is_worker(name),
    ) {
        (true, _) => Role::LEAD,
        (false, true) => Role::WORKER,
        (false, false) => Role::TASK,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn names(tools: &[Value]) -> Vec<String> {
        (tools.iter())
            .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
            .collect()
    }

    /// An agent's `exec` shows the shell's fields for leaving a sandbox
    /// while it works in one: one definition, with the text for a
    /// sandbox beside the other, which the daemon shows in its place.
    #[test]
    fn exec_carries_the_text_an_agent_in_a_sandbox_is_shown() {
        let others: Vec<Value> = (sets().into_iter())
            .filter(|set| set.name != EXEC)
            .flat_map(|set| set.tools)
            .collect();
        let Some(open) = crate::exec::tool(false, &others) else {
            return;
        };
        let confined = crate::exec::tool(true, &others).unwrap();
        let [exec] = &sets()
            .into_iter()
            .find(|set| set.name == EXEC)
            .unwrap()
            .tools[..]
        else {
            panic!("one exec");
        };
        assert_eq!(exec["description"], open["description"]);
        assert_eq!(exec["description_sandboxed"], confined["description"]);
        assert!(
            exec["description_sandboxed"]
                .as_str()
                .unwrap()
                .contains("sandbox_permissions?")
        );
    }

    #[test]
    fn a_role_is_the_sets_it_follows() {
        let worker = names(&tools(Role::WORKER));
        assert!(worker.contains(&crate::served::MEMORY.to_owned()));
        assert!(worker.contains(&crate::problems::TOOL.to_owned()));
        for none in [
            crate::served::START,
            crate::served::REMOVE,
            crate::served::WORKFLOW,
            crate::served::PROJECT,
            crate::reactions::TOOL,
            crate::asks::TOOL,
            "mark_done",
        ] {
            assert!(!worker.contains(&none.to_owned()), "{none}");
        }
        let task = names(&tools(Role::TASK));
        assert!(task.contains(&crate::served::START.to_owned()));
        assert!(task.contains(&crate::reactions::TOOL.to_owned()));
        assert!(!task.contains(&crate::served::PROJECT.to_owned()));
        assert_eq!(
            task.contains(&crate::served::WORKFLOW.to_owned()),
            crate::workflow::on()
        );
        let lead = names(&tools(Role::LEAD));
        assert!(lead.contains(&crate::served::PROJECT.to_owned()));
        // Making projects is a lead's alone: its set is never passed on,
        // and no tool says so itself.
        let sets = sets();
        for set in &sets {
            assert_eq!(set.inherit, set.name != LEAD, "{}", set.name);
            for tool in &set.tools {
                assert_eq!(tool.get("inherit"), None, "{}", tool["name"]);
            }
        }
        assert_eq!(role(&json!({"name": "shop.lead"})), Role::LEAD);
        assert_eq!(role(&json!({"name": "shop.lead.web"})), Role::LEAD);
        assert_eq!(role(&json!({"name": "shop.fix"})), Role::TASK);
    }

    /// The sets a gate names hold every tool that acts outside a sandbox,
    /// and no other.
    #[test]
    fn the_gated_sets_hold_the_gated_tools() {
        for set in sets() {
            for tool in &set.tools {
                let name = tool["name"].as_str().unwrap();
                assert_eq!(
                    GATED.contains(&set.name),
                    crate::served::GATED.contains(&name),
                    "{name} in {}",
                    set.name
                );
            }
        }
    }

    #[test]
    fn each_gated_tool_s_set_is_the_one_that_has_it() {
        for tool in crate::served::GATED {
            assert!(GATED.contains(&set_of(tool).unwrap()), "{tool}");
        }
        for set in sets() {
            for tool in &set.tools {
                let name = tool["name"].as_str().unwrap();
                if let Some(of) = set_of(name) {
                    assert_eq!(of, set.name, "{name}");
                }
            }
        }
    }

    #[test]
    fn each_set_fits_what_the_daemon_takes_of_one() {
        for set in sets() {
            let bytes = serde_json::to_vec(&set.tools).unwrap().len();
            assert!(
                set.tools.len() <= 32 && bytes <= 64 * 1024,
                "{}: {bytes}",
                set.name
            );
        }
    }

    #[test]
    fn a_profile_s_disallowed_tools_are_removed_from_what_it_follows() {
        let fields = chosen(Role::TASK, Some(&["memory".to_owned()]));
        assert_eq!(fields["sets"], json!(&ALL[..5]));
        assert_eq!(fields["select"], json!({"remove": ["memory"]}));
        assert!(!chosen(Role::LEAD, Some(&[])).contains_key("select"));
        assert!(!chosen(Role::WORKER, None).contains_key("select"));
    }

    #[test]
    fn moved_onto_sets_an_agent_goes_without_what_its_profile_took_away() {
        let ours = |name: &str| json!({"name": name, "answered_by": crate::served::TAG});
        let lead = json!({"name": "calc.lead", "bot_id": 1,
            "declared": [ours(crate::served::FOLLOWS), ours(crate::served::PROJECT)]});
        let others: std::collections::BTreeSet<String> = [
            crate::served::FOLLOWS.to_owned(),
            crate::served::PROJECT.to_owned(),
        ]
        .into();
        let removed = |fields: serde_json::Map<String, Value>| -> Vec<String> {
            (fields
                .get("select")
                .map_or(&[][..], |select| select["remove"].as_array().unwrap()))
            .iter()
            .map(|name| name.as_str().unwrap().to_owned())
            .collect()
        };
        // No other agent has memory: new, it comes; taken away by its
        // profile, it stays away, as it did.
        let taken = || Ok(Some(vec![crate::served::MEMORY.to_owned()]));
        let fields = onto_sets(&lead, &sets(), &others, taken).unwrap();
        assert!(removed(fields).contains(&crate::served::MEMORY.to_owned()));
        let fields = onto_sets(&lead, &sets(), &others, || Ok(None)).unwrap();
        assert!(!removed(fields).contains(&crate::served::MEMORY.to_owned()));
        // When its profile can't be told, it is given none it had none of.
        let fields = onto_sets(&lead, &sets(), &others, || Err("gone".into())).unwrap();
        let removed = removed(fields);
        assert!(removed.contains(&crate::served::MEMORY.to_owned()));
        assert!(!removed.contains(&crate::served::FOLLOWS.to_owned()));
        // Its profile is read only for a tool no other agent has.
        let every: std::collections::BTreeSet<String> = (sets().iter())
            .flat_map(|set| set.tools.iter())
            .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
            .collect();
        let read = std::cell::Cell::new(false);
        onto_sets(&lead, &sets(), &every, || {
            read.set(true);
            Ok(None)
        });
        assert!(!read.get());
    }

    #[test]
    fn moved_onto_sets_a_gate_names_only_tools_the_agent_keeps() {
        let ours = |name: &str| json!({"name": name, "answered_by": crate::served::TAG});
        // `gone_tool` is one Sonny no longer has: the agent's list, then
        // its gate, go without it. `deploy` is another client's.
        let task = json!({"name": "calc.fix", "bot_id": 1, "tools": ["shell", "edit"],
            "declared": [ours(crate::served::EXEC), ours("gone_tool"), {"name": "deploy"}],
            "gates": [{"tag": "auto",
                "tools": ["shell", crate::served::EXEC, "gone_tool", "deploy"]}]});
        let fields = onto_sets(&task, &sets(), &Default::default(), || Ok(None)).unwrap();
        assert_eq!(fields["declare"], json!([{"name": "deploy"}]));
        assert_eq!(fields["approve"], json!(["shell", "deploy"]));
        assert_eq!(fields["approve_sets"], json!(GATED));
        assert_eq!(fields["approver"], "auto");
    }

    #[tokio::test]
    async fn profile_lookup_follows_closed_makers_by_incarnation_not_reused_names() {
        let client = crate::tests::daemon_answering(|q| {
            assert_eq!(q["op"], "bots");
            assert_ne!(q["open"], true);
            let bot = match q["names"][0].as_str().unwrap() {
                "shop.task" => json!({"name":"shop.task","bot_id":2,
                    "created_by":"shop.lead", "created_by_id":1}),
                "shop.lead" => json!({"name":"shop.lead","bot_id":1,
                    "workspace":"/synthetic","closed_ms":10}),
                _ => unreachable!(),
            };
            json!({"bots":[bot],"next_after":null})
        })
        .await;
        let mut bot = json!({"name":"shop.child","profile":"notes",
            "created_by":"shop.task","created_by_id":2});
        let lead = profile_lead(&client, &bot).await.unwrap().unwrap();
        assert_eq!(lead["workspace"], "/synthetic");
        bot["created_by_id"] = json!(9);
        assert!(profile_lead(&client, &bot).await.unwrap().is_none());
        assert!(taken_away(&bot, None).is_err());
    }

    #[test]
    fn a_line_s_lead_is_its_nearest_maker_that_leads() {
        let bots = [
            json!({"name": "shop.lead", "bot_id": 1}),
            json!({"name": "shop.fix", "bot_id": 2, "created_by": "shop.lead", "created_by_id": 1}),
            json!({"name": "shop.check", "bot_id": 3, "created_by": "shop.fix", "created_by_id": 2}),
        ];
        let maker = |bots: &[Value]| {
            let bots = bots.to_vec();
            move |at: &Value| bots.iter().find(|b| b["name"] == at["created_by"]).cloned()
        };
        let lead = |record: &Value, bots: &[Value]| {
            lead_by(record, maker(bots)).map(|lead| lead["name"].clone())
        };
        assert_eq!(lead(&bots[2], &bots), Some(json!("shop.lead")));
        assert_eq!(lead(&bots[0], &bots), Some(json!("shop.lead")));
        // Its task removed, a helper has no lead.
        let without = [bots[0].clone(), bots[2].clone()];
        assert_eq!(lead(&bots[2], &without), None);
        // Nor through another that took its task's name.
        let renamed = json!({"name": "shop.fix", "bot_id": 9, "created_by": "shop.lead",
            "created_by_id": 1});
        let reused = [bots[0].clone(), renamed, bots[2].clone()];
        assert_eq!(lead(&bots[2], &reused), None);
        // One the person made, which no agent made, heads no lead's line.
        let theirs = json!({"name": "shop.solo", "bot_id": 4});
        assert_eq!(lead(&theirs, &bots), None);
    }
}
