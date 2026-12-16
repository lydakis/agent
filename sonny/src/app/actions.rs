//! Actions taken by the person. Use the same host-owned operations and
//! approval identities as the terminal window.
use super::*;
use std::path::PathBuf;

pub(super) async fn approvals(client: &Client, bot: &str) -> Result<Vec<Value>, String> {
    let mut after = Value::Null;
    let mut calls = Vec::new();
    loop {
        let mut args = json!({"bot":bot,"limit":64});
        if !after.is_null() {
            args["after"] = after;
        }
        let mut page = client
            .request("approvals", args)
            .await
            .map_err(|e| e.to_string())?;
        for call in page["approvals"].as_array_mut().into_iter().flatten() {
            if call["bot"] != bot || !needs::person_call(call) {
                continue;
            }
            crate::whole_arguments(client, bot, call).await;
            crate::approvals::offer(call);
            calls.push(call.take());
        }
        after = page["next_after"].take();
        if after.is_null() {
            return Ok(calls);
        }
    }
}

pub(super) fn card(call: &Value) -> Value {
    json!({"turn":call["turn"],"call":call["call_id"],"token":call["request"],
        "tool":call["tool"].as_str().or_else(||call["name"].as_str()).unwrap_or("Tool request"),
        "arguments":serde_json::to_string_pretty(&call["arguments"]).unwrap_or_default(),
        "incomplete":call["incomplete"]==true,"reason":call["asked"][0]["reason"],
        "always":crate::approvals::always(call).map(|prefix|crate::approvals::shown(&prefix))})
}

pub(super) async fn decide(
    client: &Client,
    target: &Target,
    turn: i64,
    id: &str,
    token: i64,
    decision: &str,
) -> Result<Value, String> {
    lookup(client, target).await?;
    let call = approvals(client, &target.name)
        .await?
        .into_iter()
        .find(|c| c["turn"] == turn && c["call_id"] == id && c["request"] == token)
        .ok_or("Approval changed or already answered")?;
    lookup(client, target).await?;
    let choice = match decision {
        "deny" => "deny",
        _ if call["incomplete"] == true => return Err("Could not read complete arguments".into()),
        "allow" => "allow",
        "always" => {
            let prefix = crate::approvals::always(&call).ok_or("No reusable rule for this call")?;
            crate::approvals::allow_always(&prefix)?;
            "allow"
        }
        _ => return Err("Unknown approval decision".into()),
    };
    client.request("answer",json!({"bot":target.name,"turn":turn,"call_id":id,"request":call["request"],"tag":crate::person_gate(&call),"decision":choice,"by":"sonny-mac"})).await.map_err(|e|e.to_string())?;
    Ok(json!({"store":target.store,"accepted":true}))
}

pub(super) async fn start(
    client: &Client,
    target: &Target,
    name: String,
    brief: Option<String>,
) -> Result<Value, String> {
    let agent = lookup(client, target).await?;
    if agent["lead"] != true {
        return Err("Choose a lead first".into());
    }
    let dir = PathBuf::from(agent["folder"].as_str().ok_or("Missing project folder")?);
    if !dir.is_absolute() || !dir.is_dir() {
        return Err("Project folder unavailable".into());
    }
    if name.trim().is_empty() || name.contains('.') {
        return Err("Use a short name within the project".into());
    }
    let record = client
        .request("inspect", json!({"bot":target.name}))
        .await
        .map_err(|e| e.to_string())?;
    lookup(client, target).await?;
    let model = record["provider"]
        .as_str()
        .zip(record["model"].as_str())
        .map(|(provider, model)| format!("{provider}/{model}"));
    let bot = if let Some(brief) = brief {
        if brief.trim().is_empty() {
            return Err("A task needs a brief".into());
        }
        let project = agent["project"]
            .as_str()
            .ok_or("Unknown project")?
            .to_owned();
        let starter = target.name.clone();
        let (store, socket) = crate::daemon_paths(None, None)?;
        let mut env = vec![
            ("AGENT_STORE".into(), store.display().to_string()),
            ("AGENT_SOCKET".into(), socket.display().to_string()),
        ];
        if let Some(model) = model {
            env.push(("AGENT_MODEL".into(), model));
        }
        if let Some(effort) = record["effort"].as_str() {
            env.push(("AGENT_EFFORT".into(), effort.into()));
        }
        env.push((
            "AGENT_SPEED".into(),
            crate::speed(&record).unwrap_or_else(|| "standard".into()),
        ));
        let start = crate::task::Start {
            name: name.clone(),
            title: None,
            brief,
            // Named, as the terminal names it, so the default task
            // profile's model, tools and sandbox apply.
            profile: Some(project::task_profile(&project::read(&dir)?)?),
            permissions: None,
            setup: false,
            model: None,
            effort: None,
            speed: None,
            own_folder: false,
            here: false,
            folder: None,
            builds_on: None,
            env,
            made_by: Some(starter.clone()),
            providers: Value::Null,
            board: None,
        };
        tokio::task::spawn_blocking(move || {
            crate::task::start(&dir, &project, &starter, &start)
                .map(|_| format!("{project}.{name}"))
        })
        .await
        .map_err(|e| e.to_string())??
    } else {
        if !project::lead_named(&name) {
            return Err("Use a short lowercase lead name with letters, numbers or hyphens".into());
        }
        if project::folder_project(&dir)?.0 != agent["project"] {
            return Err("This folder no longer names the selected project".into());
        }
        let lead = project::open(
            client,
            &dir,
            model.as_deref(),
            &project::Pick::New(Some(name)),
        )
        .await?;
        if !lead.new {
            return Err("That lead already exists".into());
        }
        lead.bot
    };
    let rows = client
        .request("bots", json!({"names":[bot]}))
        .await
        .map_err(|e| e.to_string())?;
    let created =
        summary(&rows["bots"][0]).ok_or("Created, but no longer listed. Check Projects.")?;
    Ok(json!({"store":target.store,"agent":created}))
}

pub(super) fn post(thread: String, title: Option<String>, text: String) -> Result<(), String> {
    let home = PathBuf::from(std::env::var_os("HOME").ok_or("Missing HOME")?);
    let who = crate::board::Caller {
        name: "person",
        reader: "person",
        id: None,
        model: None,
        project: None,
        profile: None,
        lead: false,
        folder: None,
    };
    let args = match title {
        Some(title) => json!({"post":{"name":thread,"title":title,"text":text}}),
        None => json!({"reply":{"thread":thread,"text":text}}),
    };
    commons::call_as(&home, &who, &args, &|_, _| false)?;
    Ok(())
}
