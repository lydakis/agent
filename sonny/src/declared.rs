//! The tools Sonny declares on the bots it opens: the daemon shows them to
//! the model and records each call, with a fixed result or with the one
//! Sonny's lookout answers (`served`), and Sonny gives the calls their
//! meaning. A bot reacts to the person, asks them to decide something,
//! keeps its plan where they see it, keeps notes in the margin beside the
//! conversation, and puts windows and panes where they look; a lead also
//! resolves its tasks, makes projects and subscribes to the lookout, a
//! task resolves itself, and every agent starts and removes tasks, as deep
//! as the daemon lets a line go.
use crate::served::Role;
use serde_json::{Map, Value, json};

/// The most tools a bot may have declared, and the most bytes they take,
/// as the daemon counts them.
const MAX_DECLARED: usize = 32;
const DECLARED_BYTES: usize = 64 * 1024;

/// The result the daemon keeps for a declared tool that names none, and
/// `inspect` reads back.
const RESULT: &str = "ok";

/// Sonny's tools, as it declares them on a bot in `role`: a workflow's
/// worker, which no one talks to, goes without those that reach the
/// person.
pub fn tools(role: Role) -> Vec<Value> {
    if role.worker {
        return crate::served::tools(role).into_iter().map(kinded).collect();
    }
    let mut tools = own();
    tools.extend(crate::served::tools(role));
    tools.into_iter().map(kinded).collect()
}

/// Sonny's tools, built once for each role they are asked for in and
/// read after: what a pass over every agent builds once for all of them,
/// rather than twice an agent. Built from the files of the moment it
/// first builds a role's, and kept as they were then.
#[derive(Default)]
pub struct Built {
    /// [`tools`] in each role, by [`Built::at`].
    roles: [std::sync::OnceLock<Vec<Value>>; 8],
    /// The names of every tool of Sonny's, the commons' too.
    names: std::sync::OnceLock<std::collections::HashSet<String>>,
}

impl Built {
    /// One that has `all`, [`tools`] in [`Role::ALL`], built already.
    pub fn with_all(all: Vec<Value>) -> Built {
        let built = Built::default();
        let _ = built.roles[Built::at(Role::ALL)].set(all);
        built
    }

    /// [`tools`] in `role`.
    pub fn tools(&self, role: Role) -> &[Value] {
        self.roles[Built::at(role)].get_or_init(|| tools(role))
    }

    fn at(role: Role) -> usize {
        usize::from(role.lead) * 4 + usize::from(role.worker) * 2 + usize::from(role.escalates)
    }

    /// Whether `tool` is one of Sonny's by its name: one this build
    /// declares in any role, or the commons, Sonny's while it is off too.
    fn sonnys(&self, tool: &Value) -> bool {
        let names = self.names.get_or_init(|| {
            (self.tools(Role::ALL).iter())
                .chain([&crate::served::commons()])
                .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
                .collect()
        });
        (tool["name"].as_str()).is_some_and(|name| names.contains(name))
    }
}

/// The tools Sonny declares that no host answers, those every bot but a
/// worker has before the ones it serves ([`crate::served::tools`]): built
/// from no file, so a script's every call can read their names.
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

/// `tools`, Sonny's, without those a profile's `disallowedTools`
/// (`disallowed`) take away.
pub fn without(tools: Vec<Value>, disallowed: Option<&[String]>) -> Vec<Value> {
    (tools.into_iter())
        .filter(|tool| {
            agent_client::policy::allows(disallowed, tool["name"].as_str().unwrap_or_default())
        })
        .collect()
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

/// Whether two tools are one as the daemon keeps them, and `inspect`
/// reads them back: a tool that names no result has the daemon's. What a
/// bot has is compared so, so one read back after its tools were declared
/// has nothing to declare again.
fn same(a: &Value, b: &Value) -> bool {
    let (Some(a), Some(b)) = (a.as_object(), b.as_object()) else {
        return a == b;
    };
    fn result(tool: &Map<String, Value>) -> Option<&str> {
        tool.get("result").map_or(Some(RESULT), Value::as_str)
    }
    let rest = |tool: &Map<String, Value>| tool.len() - usize::from(tool.contains_key("result"));
    a["name"] == b["name"]
        && result(a) == result(b)
        && rest(a) == rest(b)
        && (a.iter()).all(|(key, value)| key == "result" || b.get(key) == Some(value))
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

/// The tools the bot `record` describes, in `role`, should declare: its
/// own with Sonny's but those its profile takes away, or `None` when it
/// has those already, or when they would not fit beside its own
/// ([`too_many`] says so). `maker` gives the bot that made a bot, as
/// [`lead_by`] takes it, to find the lead whose folder its profile is in.
pub fn declare(
    record: &Value,
    role: Role,
    maker: &dyn Fn(&Value) -> Option<Value>,
) -> Option<Value> {
    let declared = wanted(record, role, maker, &Built::default())?;
    fits(&declared).then_some(Value::Array(declared))
}

/// `declared`, a bot's tools, with Sonny's `exec` as an agent held by
/// `settings` is shown it: with `tools.shell`'s fields for leaving the
/// sandbox when they put it in one. `None` when it has that one already,
/// or no `exec` of Sonny's.
pub fn held(declared: &Value, settings: &Value) -> Option<Value> {
    let tools = declared.as_array()?;
    let at = (tools.iter()).position(|tool| {
        tool["name"] == crate::served::EXEC && tool["answered_by"] == crate::served::TAG
    })?;
    let exec = kinded(crate::exec::tool(Role::TASK.within(settings).escalates)?);
    (!same(&tools[at], &exec)).then(|| {
        let mut tools = tools.clone();
        tools[at] = exec;
        Value::Array(tools)
    })
}

/// Why the bot `record` describes cannot take this build's tools in
/// `role`: its own beside Sonny's are past what the daemon takes. `None`
/// when they fit, or it has them already.
pub fn too_many(
    record: &Value,
    role: Role,
    maker: &dyn Fn(&Value) -> Option<Value>,
) -> Option<String> {
    let declared = wanted(record, role, maker, &Built::default())?;
    (!fits(&declared)).then(|| too_large(&declared))
}

/// What [`too_many`] says of `declared`, past what the daemon takes.
fn too_large(declared: &[Value]) -> String {
    let bytes = serde_json::to_vec(declared).map_or(0, |json| json.len());
    format!(
        "{} tools of {bytes} bytes, past the {MAX_DECLARED} tools and {DECLARED_BYTES} bytes an agent takes",
        declared.len()
    )
}

/// The tools [`declare`] would give the bot `record` describes, in
/// `role`, fitting or not, of those `built`; `None` when it has them
/// already.
fn wanted(
    record: &Value,
    role: Role,
    maker: &dyn Fn(&Value) -> Option<Value>,
    built: &Built,
) -> Option<Vec<Value>> {
    let declared: &[Value] = record["declared"].as_array().map_or(&[], Vec::as_slice);
    let mut ours: Vec<&Value> = built
        .tools(role.within(&record["settings"]))
        .iter()
        .collect();
    // A gate Sonny did not set, as another client's tag or several, is
    // not one Sonny can add its gated tools to, so that bot goes without
    // them rather than run them unjudged.
    if crate::approvals::mode(record).is_none() {
        ours.retain(|tool| {
            !(tool["name"].as_str()).is_some_and(|name| crate::served::GATED.contains(&name))
        });
    }
    // A tool it would be given that it has none of, it goes without when
    // its profile takes it away, as its profile reads now; when that can't
    // be told, it is given none it has none of. Its profile is read only
    // then: a bot that has every tool by name reads nothing.
    let has = |tool: &Value| declared.iter().any(|have| have["name"] == tool["name"]);
    if !ours.iter().all(|tool| has(tool)) {
        match taken_away(record, maker) {
            Ok(taken) => ours.retain(|tool| {
                agent_client::policy::allows(
                    taken.as_deref(),
                    tool["name"].as_str().unwrap_or_default(),
                )
            }),
            Err(_) => ours.retain(|tool| has(tool)),
        }
    }
    // The commons is Sonny's while it is off, too, so it gives way, and
    // so does any tool Sonny answers that this build no longer declares.
    let sonnys = |other: &Value| other["answered_by"] == crate::served::TAG || built.sonnys(other);
    if ours
        .iter()
        .all(|tool| declared.iter().any(|have| same(have, tool)))
        && declared
            .iter()
            .all(|other| ours.iter().any(|tool| same(other, tool)) || !sonnys(other))
    {
        return None;
    }
    // Any of Sonny's there gives way to these: a lead's only on a lead.
    let mut declared: Vec<Value> = (declared.iter())
        .filter(|other| !sonnys(other))
        .cloned()
        .collect();
    declared.extend(ours.into_iter().cloned());
    Some(declared)
}

/// Whether `declared` is within what the daemon takes of a bot's tools.
fn fits(declared: &[Value]) -> bool {
    let bytes = serde_json::to_vec(declared).map_or(usize::MAX, |json| json.len());
    declared.len() <= MAX_DECLARED && bytes <= DECLARED_BYTES
}

/// The `configure` fields that bring a bot Sonny declared on before up
/// to this build's tools, as opening its window would, or `None` when it
/// has them or never had Sonny's (a tool Sonny's lookout answers): so an agent no one opens since an
/// upgrade, such as a task out of sight, gets a tool added since. A lead
/// stays a lead, by the tool only a lead has; any other bot takes a
/// task's; and a tool Sonny gates is gated as the bot's mode gates the
/// rest. Why not, when its own beside Sonny's are past what the daemon
/// takes ([`too_many`]).
pub fn refresh(
    record: &Value,
    maker: &dyn Fn(&Value) -> Option<Value>,
    built: &Built,
) -> Result<Option<Map<String, Value>>, String> {
    // Sonny's own by a tool its lookout answers, not by a name another
    // client's tool could share.
    let Some(declared) = record["declared"].as_array() else {
        return Ok(None);
    };
    if !declared
        .iter()
        .any(|tool| tool["answered_by"] == crate::served::TAG)
    {
        return Ok(None);
    }
    // A workflow's worker stays one, by its name.
    let role = match (record["name"].as_str()).is_some_and(crate::workflow::is_worker) {
        true => Role::WORKER,
        false => declared_role(declared),
    };
    // Read once: what it should declare, and why not when it can't.
    let Some(declare) = wanted(record, role, maker, built) else {
        return Ok(None);
    };
    if !fits(&declare) {
        return Err(too_large(&declare));
    }
    Ok(Some(given(record, Value::Array(declare))))
}

/// The role of a bot Sonny declared `declared` on: a lead by the tool only
/// a lead has; any other, a task's.
pub fn declared_role(declared: &[Value]) -> Role {
    match declared
        .iter()
        .any(|tool| tool["name"] == crate::served::PROJECT)
    {
        true => Role::LEAD,
        false => Role::TASK,
    }
}

/// The `configure` fields that `declare` the tools of the bot `record`
/// describes, with the approvals its mode gives the ones Sonny gates.
fn given(record: &Value, declare: Value) -> Map<String, Value> {
    let mut fields = Map::new();
    if let Some(mode) = crate::approvals::mode(record).filter(|mode| *mode != "full") {
        let tools: Vec<String> = (record["tools"].as_array().into_iter().flatten())
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        fields.extend(crate::approvals::gate(
            mode,
            &crate::approvals::gateable(&tools, &declare),
        ));
    }
    fields.insert("declare".into(), declare);
    fields.insert("bot".into(), record["name"].clone());
    fields.insert("bot_id".into(), json!(record["bot_id"]));
    fields
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// No maker found: every record here is a lead's, or made by none.
    fn nobody(_: &Value) -> Option<Value> {
        None
    }
    fn declare(record: &Value, role: Role) -> Option<Value> {
        super::declare(record, role, &nobody)
    }
    fn too_many(record: &Value, role: Role) -> Option<String> {
        super::too_many(record, role, &nobody)
    }
    fn refresh(record: &Value) -> Result<Option<Map<String, Value>>, String> {
        super::refresh(record, &nobody, &Built::default())
    }

    /// A lead, and any other agent: a task of it, or a task of that task's,
    /// as a record with no sandbox in its settings holds them.
    fn a_lead() -> Role {
        Role::LEAD.within(&Value::Null)
    }
    fn a_task() -> Role {
        Role::TASK.within(&Value::Null)
    }
    fn a_helper() -> Role {
        Role::TASK.within(&Value::Null)
    }

    /// An agent's `exec` shows the shell's fields for leaving a sandbox
    /// while its row puts it in one, and loses them when a row lets it
    /// out, as its daemon declares the shell to it.
    #[test]
    fn exec_shows_the_shell_s_way_out_only_while_its_agent_is_in_a_sandbox() {
        let (confined, free) = (
            json!({"sandbox": "workspace-write"}),
            json!({"sandbox": "danger-full-access"}),
        );
        assert!(Role::TASK.within(&confined).escalates);
        assert!(
            Role::TASK
                .within(&json!({"sandbox": "read-only"}))
                .escalates
        );
        assert!(!Role::TASK.within(&free).escalates);
        let exec = |tools: &Value| -> String {
            let tools = tools.as_array().unwrap();
            let exec = tools
                .iter()
                .find(|tool| tool["name"] == crate::served::EXEC);
            exec.unwrap()["description"].as_str().unwrap().to_owned()
        };
        let declared = json!(tools(Role::TASK.within(&confined)));
        assert!(exec(&declared).contains("sandbox_permissions?"));
        assert_eq!(held(&declared, &confined), None);
        let out = held(&declared, &free).unwrap();
        assert!(!exec(&out).contains("sandbox_permissions"));
        assert_eq!(out, json!(tools(Role::TASK.within(&free))));
        assert_eq!(held(&out, &confined), Some(declared.clone()));
        // Opened under a row that lets it out, it is declared that way.
        let record = json!({"declared": declared, "settings": free});
        assert!(!exec(&declare(&record, Role::TASK).unwrap()).contains("sandbox_permissions"));
    }

    /// Sonny's tools as the daemon keeps them, every field it fills in
    /// named, are the ones Sonny declares: a bot read back after they were
    /// declared has nothing to declare again.
    #[test]
    fn tools_read_back_from_the_daemon_are_not_declared_again() {
        for role in [Role::LEAD, Role::TASK, Role::WORKER] {
            let declared = declare(&json!({}), role).unwrap();
            // The daemon gives a tool that names no result its own.
            let read: Vec<Value> = (declared.as_array().unwrap().iter())
                .map(|tool| {
                    let mut tool = tool.clone();
                    let fields = tool.as_object_mut().unwrap();
                    fields.entry("result").or_insert(json!("ok"));
                    tool
                })
                .collect();
            assert_ne!(json!(read), declared);
            let again = declare(&json!({"declared": read}), role);
            assert_eq!(again, None);
        }
    }

    #[test]
    fn tools_past_the_daemon_s_cap_are_said_not_skipped() {
        let own = |bytes: usize| {
            json!({"name": "notes", "description": "d".repeat(bytes),
                "parameters": {"type": "object"}, "result": "ok"})
        };
        let small = json!({"declared": [own(10)]});
        assert!(declare(&small, a_lead()).is_some());
        assert_eq!(too_many(&small, a_lead()), None);
        let large = json!({"declared": [own(DECLARED_BYTES)]});
        assert_eq!(declare(&large, a_lead()), None);
        let why = too_many(&large, a_lead()).unwrap();
        assert!(why.contains("bytes an agent takes"), "{why}");
        // A task, at every size around the cap: what does not fit is
        // always said, with the tools `declare` would give.
        let fitted = declare(&json!({"declared": [own(0)]}), a_task()).unwrap();
        let base = serde_json::to_vec(&fitted).unwrap().len();
        let edge = DECLARED_BYTES - base;
        for bytes in edge - 300..edge + 300 {
            let task = json!({"declared": [own(bytes)]});
            let skipped = declare(&task, a_task()).is_none();
            assert_eq!(skipped, too_many(&task, a_task()).is_some(), "{bytes}");
        }
        assert_eq!(
            declared_role(&[json!({"name": crate::served::PROJECT})]),
            Role::LEAD
        );
        assert_eq!(declared_role(&[]), Role::TASK);
    }

    #[test]
    fn a_workflow_s_worker_starts_no_agents_and_stays_a_worker() {
        let names = |tools: Vec<Value>| -> Vec<String> {
            (tools.iter())
                .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
                .collect()
        };
        let worker = names(tools(Role::WORKER));
        assert!(worker.contains(&crate::served::MEMORY.to_owned()));
        for none in [
            crate::served::START,
            crate::served::REMOVE,
            crate::served::WORKFLOW,
            crate::reactions::TOOL,
            crate::asks::TOOL,
            "mark_done",
        ] {
            assert!(!worker.contains(&none.to_owned()), "{none}");
        }
        // A task runs workflows, while they are on.
        assert_eq!(
            names(tools(Role::TASK)).contains(&crate::served::WORKFLOW.to_owned()),
            crate::workflow::on()
        );
        // A lead made it, yet it marks nothing done, and a refresh keeps it
        // a worker.
        let record = json!({"name": "shop.wf-1a2b3c4d-0a1b2c3d4e5f", "created_by": "shop.lead",
            "declared": tools(Role::WORKER.within(&Value::Null))});
        assert_eq!(role(&record), Role::WORKER);
        assert_eq!(declare(&record, Role::WORKER), None);
        assert!(refresh(&record).unwrap().is_none_or(
            |fields| fields["declare"] == json!(tools(Role::WORKER.within(&Value::Null)))
        ));
    }

    #[test]
    fn a_bot_is_given_sonnys_tools_beside_its_own_once() {
        let other = json!({"name": "notes", "description": "d", "parameters": {"type": "object"},
            "result": "ok"});
        // A lead's fit beside a few of its own, by count and by size.
        let lead = declare(
            &json!({"declared": [other.clone(), other.clone()]}),
            a_lead(),
        )
        .unwrap();
        // Sonny's own take at most half of the daemon's budget, the rest
        // left to the agent's: `exec` aside, which code mode always
        // declares and whose servers' declarations have their own budget,
        // and with it at its fullest, the agent still has 12 KiB of its own.
        let size = |tools: &[&Value]| serde_json::to_vec(tools).unwrap().len();
        let sonnys: Vec<&Value> = lead.as_array().unwrap().iter().collect();
        let (exec, own): (Vec<&Value>, Vec<&Value>) = sonnys
            .iter()
            .partition(|tool| tool["name"] == crate::exec::NAME);
        assert!(
            size(&own) <= DECLARED_BYTES / 2,
            "{} over {}",
            size(&own),
            DECLARED_BYTES / 2
        );
        let fullest = size(&sonnys) + crate::exec::DECLARATIONS;
        assert!(
            exec.len() <= 1 && fullest + 12 * 1024 <= DECLARED_BYTES,
            "{fullest}"
        );
        let wanted = declare(&json!({"declared": [other]}), a_helper()).unwrap();
        let mut all = vec![other];
        all.extend(tools(a_helper()));
        assert_eq!(wanted, Value::Array(all));
        assert_eq!(declare(&json!({"declared": wanted}), a_helper()), None);
        // An older wording of one of Sonny's is replaced.
        let old = json!({"name": "react", "description": "old", "parameters": {"type": "object"},
            "result": "ok"});
        assert_eq!(
            declare(&json!({"declared": [old]}), a_helper()),
            Some(Value::Array(tools(a_helper())))
        );
        // A bot gated as Sonny does not gate goes without the tools Sonny
        // gates, and loses them if it had them.
        let names = |declared: Value| -> Vec<String> {
            (declared.as_array().into_iter().flatten())
                .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
                .collect()
        };
        for gates in [
            json!([{"tag": "ci", "tools": ["shell"]}]),
            json!([{"tag": "auto", "tools": ["shell"]}, {"tag": "ci", "tools": ["shell"]}]),
        ] {
            let custom = declare(
                &json!({"gates": gates, "declared": tools(a_lead())}),
                a_lead(),
            )
            .unwrap();
            let custom = names(custom);
            assert!(custom.contains(&"show_agent".to_owned()), "{custom:?}");
            for gated in crate::served::GATED {
                assert!(!custom.contains(&gated.to_owned()), "{gated} in {custom:?}");
            }
        }
        let auto = json!({"gates": [{"tag": "auto", "tools": ["shell"]}]});
        assert!(names(declare(&auto, a_lead()).unwrap()).contains(&"start_task".to_owned()));
        // A bot whose own tools leave no room keeps them as they are.
        let full: Vec<Value> = (0..30)
            .map(|n| {
                json!({"name": format!("t{n}"), "description": "d",
                "parameters": {"type": "object"}, "result": "ok"})
            })
            .collect();
        assert_eq!(declare(&json!({"declared": full}), a_helper()), None);
        let big = json!({"name": "big", "description": "d".repeat(63 * 1024),
            "parameters": {"type": "object"}, "result": "ok"});
        assert_eq!(declare(&json!({"declared": [big]}), a_helper()), None);
    }

    #[test]
    fn an_agent_sonny_declared_on_before_takes_this_build_s_tools() {
        let names = |fields: &Map<String, Value>| -> Vec<String> {
            (fields["declare"].as_array().unwrap().iter())
                .map(|tool| tool["name"].as_str().unwrap().to_owned())
                .collect()
        };
        // Another client's bot, or one with no tools declared, is left alone.
        let other = json!({"name": "x", "declared": [{"name": "theirs"}]});
        assert_eq!(refresh(&other), Ok(None));
        // Nor is one whose tool only shares a name with one of Sonny's.
        let named =
            json!({"name": "x", "declared": [{"name": crate::served::MEMORY, "result": "ok"}]});
        assert_eq!(refresh(&named), Ok(None));
        assert_eq!(refresh(&json!({"name": "x"})), Ok(None));
        // A lead from an older build, missing a tool: it stays a lead.
        let mut old: Vec<Value> = tools(a_lead());
        old.pop();
        let lead = json!({"name": "calc.lead", "bot_id": 7, "workspace": "/synthetic/calc",
            "declared": old});
        let fields = refresh(&lead).unwrap().unwrap();
        assert_eq!(fields["bot"], "calc.lead");
        assert_eq!(fields["bot_id"], 7);
        assert!(names(&fields).contains(&crate::served::START.to_owned()));
        assert!(!fields.contains_key("approve"));
        let mut current = lead.clone();
        current["declared"] = fields["declare"].clone();
        assert_eq!(refresh(&current), Ok(None));
        // A task under auto: its new tools are gated as the rest are.
        let mut old: Vec<Value> = tools(a_helper());
        old.retain(|tool| tool["name"] != crate::served::REMOVE);
        let task = json!({"name": "calc.fix", "bot_id": 8, "created_by": "calc.lead",
            "tools": ["shell", "read"], "declared": old,
            "gates": [{"tag": "auto", "tools": ["shell"]}]});
        let fields = refresh(&task).unwrap().unwrap();
        // Every agent starts tasks, as deep as the daemon lets it.
        assert!(names(&fields).contains(&crate::served::START.to_owned()));
        assert!(!names(&fields).contains(&crate::served::PROJECT.to_owned()));
        let approve = fields["approve"].as_array().unwrap();
        assert!(approve.iter().any(|tool| tool == "shell"));
        assert!(approve.iter().any(|tool| tool == crate::served::REMOVE));
    }

    /// A pass over every agent builds Sonny's tools once for all of them:
    /// what each agent is given from that one build is what it is given
    /// from a build of its own, whatever its role, sandbox, gate or tools.
    #[test]
    fn one_build_for_every_agent_gives_each_what_its_own_build_does() {
        let confined = json!({"sandbox": "workspace-write"});
        let free = json!({"sandbox": "danger-full-access"});
        let old = |role: Role, drop: &str| -> Vec<Value> {
            let mut tools = tools(role);
            tools.retain(|tool| tool["name"] != drop);
            tools
        };
        let theirs = json!({"name": "theirs", "description": "Another client's."});
        let mut with_theirs = old(a_task(), crate::served::REMOVE);
        with_theirs.push(theirs.clone());
        let records = [
            // Leads and tasks, in and out of a sandbox, each missing a tool.
            json!({"name": "calc.lead", "bot_id": 1, "workspace": "/synthetic/calc",
                "settings": confined, "declared": old(Role::LEAD.within(&confined), crate::served::START)}),
            json!({"name": "calc.lead", "bot_id": 2, "workspace": "/synthetic/calc",
                "settings": free, "declared": old(Role::LEAD.within(&free), crate::served::MEMORY)}),
            json!({"name": "calc.fix", "bot_id": 3, "settings": confined,
                "declared": old(Role::TASK.within(&confined), crate::served::REMOVE)}),
            json!({"name": "calc.fix", "bot_id": 4, "settings": free,
                "declared": old(Role::TASK.within(&free), crate::served::REMOVE)}),
            // A worker, and one under auto, whose new tools are gated.
            json!({"name": "calc.wf-1-a", "bot_id": 5, "settings": confined,
                "declared": old(Role::WORKER.within(&confined), crate::served::MEMORY)}),
            json!({"name": "calc.fix", "bot_id": 6, "tools": ["shell", "read"],
                "gates": [{"tag": "auto", "tools": ["shell"]}],
                "declared": old(a_task(), crate::served::REMOVE)}),
            // Another client's tool beside Sonny's stays.
            json!({"name": "calc.fix", "bot_id": 7, "declared": with_theirs}),
            // Up to date already, in a sandbox and out.
            json!({"name": "calc.fix", "bot_id": 8, "settings": confined,
                "declared": tools(Role::TASK.within(&confined))}),
            json!({"name": "calc.lead", "bot_id": 9, "workspace": "/synthetic/calc",
                "settings": free, "declared": tools(Role::LEAD.within(&free))}),
        ];
        let once = Built::default();
        let mut refreshed = Vec::new();
        for record in &records {
            let alone = refresh(record);
            assert_eq!(super::refresh(record, &nobody, &once), alone, "{record}");
            refreshed.push(alone.as_ref().is_ok_and(Option::is_some));
        }
        // Each but the up-to-date lead is given something, the task with
        // no gate of Sonny's losing the tools Sonny gates.
        assert_eq!(
            refreshed,
            [true, true, true, true, true, true, true, true, false]
        );
        // Built once a role, whichever asked first.
        for role in [Role::LEAD, Role::TASK, Role::WORKER, Role::ALL] {
            for settings in [&confined, &free] {
                let role = role.within(settings);
                assert_eq!(once.tools(role), tools(role).as_slice());
            }
        }
        assert_eq!(
            Built::with_all(tools(Role::ALL)).tools(Role::ALL),
            tools(Role::ALL)
        );
    }

    #[test]
    fn tools_a_profile_takes_away_are_never_declared_nor_given_back() {
        let dir = std::env::temp_dir().join(format!("sonny-taken-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".agents/agents")).unwrap();
        std::fs::write(
            dir.join(".agents/agents/reader.md"),
            "---\ndisallowedTools: memory, commons, follows, automations\n---\nRead.",
        )
        .unwrap();
        std::fs::write(
            dir.join(".agents/agents/plain.md"),
            "---\ntools: [read]\n---\nDo.",
        )
        .unwrap();
        let taken = [
            crate::served::MEMORY,
            crate::served::COMMONS,
            crate::served::FOLLOWS,
            crate::served::AUTOMATIONS,
        ];
        let names = |tools: &Value| -> Vec<String> {
            (tools.as_array().unwrap().iter())
                .map(|tool| tool["name"].as_str().unwrap().to_owned())
                .collect()
        };
        // A lead made in the profile: Sonny's tools but those taken away.
        let lead = json!({"name": "calc.lead", "bot_id": 7, "workspace": dir, "profile": "reader"});
        let given = declare(&lead, a_lead()).unwrap();
        for tool in taken {
            assert!(!names(&given).contains(&tool.to_owned()), "{tool}");
        }
        for tool in [
            crate::served::START,
            crate::served::SHOW,
            crate::served::PROJECT,
        ] {
            assert!(names(&given).contains(&tool.to_owned()), "{tool}");
        }
        // Holding them, it is given nothing back, opened or refreshed.
        let mut held = lead.clone();
        held["declared"] = given.clone();
        assert_eq!(declare(&held, a_lead()), None);
        assert_eq!(refresh(&held), Ok(None));
        // A task its lead made, from an older build: the tool added since
        // comes, read in its lead's folder, never one taken away.
        let mut old = without(tools(a_task()), Some(&taken.map(str::to_owned)));
        old.retain(|tool| tool["name"] != crate::served::REMOVE);
        let task = json!({"name": "calc.read", "bot_id": 8, "created_by": "calc.lead",
            "created_by_id": 7, "workspace": dir.join("elsewhere"), "profile": "reader",
            "declared": old});
        let maker = |at: &Value| (at["created_by"] == "calc.lead").then(|| lead.clone());
        let fields = super::refresh(&task, &maker, &Built::default())
            .unwrap()
            .unwrap();
        let declared = names(&fields["declare"]);
        assert!(declared.contains(&crate::served::REMOVE.to_owned()));
        for tool in taken {
            assert!(!declared.contains(&tool.to_owned()), "{tool}");
        }
        // Its lead gone, what it takes away can't be told: it is given no
        // tool it has none of.
        assert_eq!(refresh(&task), Ok(None));
        // A profile without the key gives what no profile does.
        let plain = json!({"name": "calc.lead", "bot_id": 7, "workspace": dir, "profile": "plain"});
        let none = json!({"name": "calc.lead", "bot_id": 7, "workspace": dir});
        assert_eq!(declare(&plain, a_lead()), declare(&none, a_lead()));
        assert_eq!(
            names(&declare(&plain, a_lead()).unwrap()),
            names(&json!(tools(a_lead())))
        );
        // A lead that names no profile runs as its project's lead profile,
        // the folder's `lead.md` here, and goes without what it takes away.
        std::fs::write(
            dir.join(".agents/agents/lead.md"),
            "---\nextends: lead\ndisallowedTools: [commons, memory]\n---\nLead.",
        )
        .unwrap();
        let given = declare(&none, a_lead()).unwrap();
        assert!(!names(&given).contains(&crate::served::MEMORY.to_owned()));
        assert!(names(&given).contains(&crate::served::FOLLOWS.to_owned()));
        let mut held = none.clone();
        held["declared"] = given;
        assert_eq!(declare(&held, a_lead()), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_tool_sonny_answered_that_this_build_dropped_goes_with_the_refresh() {
        let mut old: Vec<Value> = tools(a_lead());
        old.push(json!({"name": "goal", "parameters": {"type": "object"},
            "answered_by": crate::served::TAG}));
        old.push(json!({"name": "theirs", "result": "ok"}));
        let fields = refresh(&json!({"name": "calc.lead", "bot_id": 7, "declared": old}))
            .unwrap()
            .unwrap();
        let names: Vec<&str> = (fields["declare"].as_array().unwrap().iter())
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert!(!names.contains(&"goal"));
        assert!(names.contains(&"theirs"));
    }

    #[test]
    fn every_agent_starts_tasks_and_a_lead_alone_makes_projects() {
        let named = |role: Role, name: &str| -> Option<Value> {
            tools(role).into_iter().find(|tool| tool["name"] == name)
        };
        // Start and removal reach every generation: the daemon bounds how
        // deep a line goes, and says so when a start goes past it.
        for name in [crate::served::START, crate::served::REMOVE] {
            for role in [a_lead(), a_task(), a_helper()] {
                assert_eq!(named(role, name).unwrap().get("inherit"), None);
            }
        }
        // Making projects is a lead's alone, and never passed on.
        assert_eq!(
            named(a_lead(), crate::served::PROJECT).unwrap()["inherit"],
            false
        );
        assert_eq!(named(a_task(), crate::served::PROJECT), None);
        assert_eq!(role(&json!({"name": "shop.lead"})), Role::LEAD);
        assert_eq!(role(&json!({"name": "shop.lead.web"})), Role::LEAD);
        assert_eq!(role(&json!({"name": "shop.fix"})), Role::TASK);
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

    #[test]
    fn no_agent_is_given_mark_done_and_one_that_has_it_gives_it_up() {
        // Done is closed, with the daemon's close_agent: Sonny declares no
        // tool of its own for it.
        for role in [a_lead(), a_task(), a_helper()] {
            assert!(!tools(role).iter().any(|t| t["name"] == "mark_done"));
        }
        let old = json!({"name": "mark_done", "description": "d",
            "parameters": {"type": "object"}, "answered_by": crate::served::TAG});
        let mut lead = tools(a_lead());
        lead.push(old.clone());
        assert_eq!(
            declare(&json!({"declared": lead}), a_lead()),
            Some(Value::Array(tools(a_lead())))
        );
        let task = json!({"created_by": "calc.lead", "declared": [old]});
        assert_eq!(
            declare(&task, a_helper()),
            Some(Value::Array(tools(a_helper())))
        );
    }
}
