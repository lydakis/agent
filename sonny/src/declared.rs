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
    vec![
        set(BASE, vec![crate::served::memory(), crate::problems::tool()]),
        set(
            EXEC,
            crate::exec::tool(false)
                .map(sandboxed)
                .into_iter()
                .collect(),
        ),
        set(
            ACTS,
            (crate::browser::tool().into_iter())
                .chain(crate::desktop::tool())
                .collect(),
        ),
        set(AGENT, agent),
        set(TASKS, crate::served::task_tools()),
        set(LEAD, vec![crate::served::project()]),
    ]
}

/// `exec` with the text an agent in a sandbox is shown, the shell's
/// fields for leaving it, as `description_sandboxed`.
fn sandboxed(mut exec: Value) -> Value {
    if let Some(confined) = crate::exec::tool(true)
        && confined["description"] != exec["description"]
    {
        exec["description_sandboxed"] = confined["description"].clone();
    }
    exec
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
/// before onto its sets ([`crate::upgrade::once`]).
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
/// that some other agent has, as `others` counts the agents holding each
/// name. A tool it lacks that no other agent has, it took no other way
/// before: the tool host gave it any it had none of but those its
/// profile takes away, as `taken` reads them, and none when that can't be
/// told; so it goes without those still. `taken` is read only for such a
/// tool. Its own list keeps what it holds that is not Sonny's; a gate
/// Sonny set (its one gate, tagged as Sonny tags them) names the gated
/// sets too. `None` for an agent that holds no tool Sonny answers.
pub fn onto_sets(
    record: &Value,
    sets: &[Set],
    others: &std::collections::HashMap<String, usize>,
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
        let goes = others.get(name).is_some_and(|n| *n > 0)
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
    // Sonny's gate, the one an agent it made has: it holds the daemon's
    // tools it names, and the gated sets.
    if let [gate] = record["gates"].as_array().map(Vec::as_slice).unwrap_or(&[])
        && matches!(gate["tag"].as_str(), Some("auto" | "manual"))
    {
        let tools: Vec<&Value> = (gate["tools"].as_array().into_iter().flatten())
            .filter(|tool| !tool.as_str().is_some_and(|name| names.contains(name)))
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

/// The tools the profile of the bot `record` describes takes away, as it
/// reads now in the folder its line's profiles come from: its lead's,
/// which `maker` finds as [`lead_by`] does, or its own when no agent made
/// it. Its profile is the one its record names, or for a lead that names
/// none, its project's lead profile, which it is told. `None` when it runs
/// as no profile or takes nothing away; an error when that can't be told:
/// its profile is gone, or its lead.
fn taken_away(
    record: &Value,
    maker: &dyn Fn(&Value) -> Option<Value>,
) -> Result<Option<Vec<String>>, String> {
    let named = record["profile"].as_str();
    let lead = crate::project::is_lead_record(record);
    if named.is_none() && !lead {
        return Ok(None);
    }
    let folder = match lead_by(record, maker) {
        Some(lead) => lead["workspace"].clone(),
        None if !record["created_by"].is_string() => record["workspace"].clone(),
        None => return Err("the lead whose folder its profile is read in is gone".into()),
    };
    let folder = std::path::Path::new(folder.as_str().ok_or("no folder")?);
    let name = match named {
        Some(name) => name.to_owned(),
        None => crate::project::lead_profile(&crate::project::read(folder)?)?,
    };
    crate::project::disallowed_tools(folder, &name)
}

/// Move every agent Sonny declared on before onto `sets`, closed ones
/// too, by [`onto_sets`]: the listing gives each agent's gates and the
/// digest of its tools, and one agent of each digest is read for the
/// tools, so a fleet whose agents share a few lists is read a few times;
/// then one `configure` each, a busy agent's kept for its turn's end.
/// Whether every one was taken, so a step that failed for one runs again.
pub async fn move_onto(client: &agent_client::Client, sets: &[Set]) -> bool {
    let (bots, whole) = crate::lookout::listed(client).await;
    if !whole {
        return false;
    }
    let mut lists: std::collections::HashMap<String, Value> = Default::default();
    for bot in &bots {
        let Some(digest) = bot["declared_digest"].as_str() else {
            continue;
        };
        if lists.contains_key(digest) {
            continue;
        }
        match client
            .request(
                "inspect",
                json!({"bot": bot["name"], "bot_id": bot["bot_id"]}),
            )
            .await
        {
            Ok(record) if record["declared_digest"] == digest => {
                lists.insert(digest.to_owned(), record["declared"].clone());
            }
            // Gone or changed since it was listed: the next agent of
            // its list is read for it.
            Ok(_) => {}
            Err(error) if error.code == "bot_not_found" => {}
            Err(_) => return false,
        }
    }
    let mut all = true;
    let mut holding: std::collections::HashMap<String, usize> = Default::default();
    let mut records = Vec::new();
    for bot in &bots {
        let Some(digest) = bot["declared_digest"].as_str() else {
            continue;
        };
        // A list no agent of it still had when read: the step runs again.
        let Some(declared) = lists.get(digest) else {
            all = false;
            continue;
        };
        for tool in declared.as_array().into_iter().flatten() {
            if let Some(name) = tool["name"].as_str() {
                *holding.entry(name.to_owned()).or_default() += 1;
            }
        }
        let mut record = bot.clone();
        record["declared"] = declared.clone();
        records.push(record);
    }
    // Each agent by name, to find the lead whose folder its profile is in.
    let by_name: std::collections::HashMap<&str, &Value> = (bots.iter())
        .filter_map(|bot| Some((bot["name"].as_str()?, bot)))
        .collect();
    for record in &records {
        let maker = |at: &Value| {
            by_name
                .get(at["created_by"].as_str()?)
                .map(|bot| (*bot).clone())
        };
        let Some(fields) = onto_sets(record, sets, &holding, || taken_away(record, &maker)) else {
            continue;
        };
        if let Err(error) = client.request("configure", Value::Object(fields)).await {
            all &= error.code == "bot_not_found";
        }
    }
    all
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
        let Some(open) = crate::exec::tool(false) else {
            return;
        };
        let confined = crate::exec::tool(true).unwrap();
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
        let others: std::collections::HashMap<String, usize> = [
            (crate::served::FOLLOWS.to_owned(), 1),
            (crate::served::PROJECT.to_owned(), 1),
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
        let every: std::collections::HashMap<String, usize> = (sets().iter())
            .flat_map(|set| set.tools.iter())
            .filter_map(|tool| Some((tool["name"].as_str()?.to_owned(), 1)))
            .collect();
        let read = std::cell::Cell::new(false);
        onto_sets(&lead, &sets(), &every, || {
            read.set(true);
            Ok(None)
        });
        assert!(!read.get());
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
