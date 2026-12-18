//! Secrets the person gives an agent without its conversation holding
//! them, as T3 Code's `request_secret` with its `file` delivery: the
//! agent calls [`TOOL`], Sonny shows a card where the person types the
//! value hidden, and saves it to a file of the person's alone, under the
//! state folder the agent shares with its lead ([`crate::state`]). The
//! agent hears where it went, or that they declined, as their next
//! message; the value never goes to the daemon, so no history, log or
//! store holds it. The agent's commands can read the file, as any other
//! agent of the person's can: it is theirs, on their machine.
//!
//! A file stays until the person removes it ([`remove`]), and a new
//! request with the same label replaces it.
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};

/// The name of the tool an agent asks with.
pub const TOOL: &str = "request_secret";
/// The kind of the relation the person's answer carries about the call:
/// its body says whether they saved or declined ([`Outcome`]).
pub const ANSWERED: &str = "secret";
/// The folder in a state folder that holds the saved secrets.
const FOLDER: &str = "secrets";
/// The most values one card asks for, as T3 Code's.
const FIELDS: usize = 8;

/// What an agent asked for.
#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    /// The call that asked, as [`id`] names it.
    pub id: String,
    /// The card's title, which names the file.
    pub label: String,
    /// What it is for and where to get it, as the agent wrote it.
    pub reason: String,
    /// The page where the person gets it, http or https.
    pub url: Option<String>,
    /// Several values in one card, a file each; none for one value.
    pub fields: Vec<Field>,
}

/// One of several values a card asks for.
#[derive(Clone, Debug, PartialEq)]
pub struct Field {
    /// Its file's name.
    pub name: String,
    /// What the person types there.
    pub label: String,
}

/// What the person did with a card.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Outcome {
    Saved,
    Declined,
}

/// A request's identity, `secret:TURN/CALL`, as an ask's is
/// ([`crate::asks::id`]).
pub fn id(turn: i64, call: &str) -> String {
    format!("secret:{turn}/{call}")
}

/// The tool as Sonny declares it on an agent, answered by its tool host.
pub fn tool() -> Value {
    json!({
        "name": TOOL,
        "description": "Ask the person for a value only they have, such as an API key, a password \
            or a webhook secret, in a card where they type it hidden. Sonny saves it to a file \
            only this machine's user can read, which your commands can read, and your \
            conversation keeps only where it went. Their answer comes as their next message: \
            the file, or a file for each field, or that they declined. A request with the same \
            label replaces the file an earlier one saved.",
        "parameters": {
            "type": "object",
            "properties": {
                "label": {"type": "string",
                    "description": "The card's title, such as \"Payments test key\", which names the file."},
                "reason": {"type": "string",
                    "description": "What it is for and where to get it, shown as you write it."},
                "url": {"type": "string",
                    "description": "The page where they get or set it up, http or https, shown as the full address."},
                "fields": {"type": "array", "minItems": 1, "maxItems": FIELDS,
                    "description": "Several values in one card, such as a user and a password.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": {"type": "string", "pattern": "^[A-Za-z][A-Za-z0-9_]{0,31}$",
                                "description": "Its file's name."},
                            "label": {"type": "string", "description": "What they type there."}
                        },
                        "required": ["name", "label"],
                        "additionalProperties": false
                    }}
            },
            "required": ["label", "reason"],
            "additionalProperties": false
        },
        "answered_by": crate::served::TAG
    })
}

/// The request a call with `arguments` made, as request `id`, or what is
/// wrong with it.
pub fn call(id: &str, arguments: &Value) -> Result<Request, String> {
    let text = |value: &Value| value.as_str().map(str::trim).unwrap_or_default().to_owned();
    let label = text(&arguments["label"]);
    if name(&label).is_empty() {
        return Err("invalid_arguments: label, with a letter or a digit".into());
    }
    let reason = text(&arguments["reason"]);
    if reason.is_empty() {
        return Err("invalid_arguments: what it is for, in reason".into());
    }
    let web =
        |url: &str| url::Url::parse(url).is_ok_and(|url| ["http", "https"].contains(&url.scheme()));
    let url = match arguments["url"].as_str().map(str::trim) {
        None if arguments["url"].is_null() => None,
        Some(url) if web(url) => Some(url.to_owned()),
        _ => return Err("invalid_arguments: url is an http or https address".into()),
    };
    let mut fields: Vec<Field> = Vec::new();
    for field in arguments["fields"].as_array().into_iter().flatten() {
        let (name, label) = (text(&field["name"]), text(&field["label"]));
        let named = (name.len() <= 32)
            && name.starts_with(|c: char| c.is_ascii_alphabetic())
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !named || label.is_empty() || fields.iter().any(|f| f.name == name) {
            return Err(
                "invalid_arguments: each field has its own name, a letter then letters, digits \
                 or _, and a label"
                    .into(),
            );
        }
        fields.push(Field { name, label });
    }
    if fields.len() > FIELDS {
        return Err(format!("invalid_arguments: at most {FIELDS} fields"));
    }
    Ok(Request {
        id: id.to_owned(),
        label,
        reason,
        url,
        fields,
    })
}

/// The tool host's answer to a call: the request is checked and shown;
/// the person's answer comes later, as their message.
pub fn served(arguments: &Value, turn: i64, call: &str) -> Result<String, String> {
    let request = self::call(&id(turn, call), arguments)?;
    Ok(json!({"id": request.id,
        "next": "Shown to the person. Their answer comes as their next message."})
    .to_string())
}

/// The file or folder a request labeled `label` saves to: its letters and
/// digits, lowercased, the rest one `-` between them. Empty when it has
/// none.
pub fn name(label: &str) -> String {
    let lower = label.to_ascii_lowercase();
    let words: Vec<&str> = (lower.split(|c: char| !c.is_ascii_alphanumeric()))
        .filter(|word| !word.is_empty())
        .collect();
    let mut name = words.join("-");
    name.truncate(64);
    name.trim_end_matches('-').to_owned()
}

/// Save `values`, one for each of `request`'s fields or the one value, in
/// the state folder `state`: a file of the person's alone, or a folder of
/// files, one a field, in place of what an earlier request with the
/// same label saved. Each is written whole beside it first, then moved
/// in, so a command never reads half of one. The paths, in the order of
/// the values.
pub fn save(state: &Path, request: &Request, values: &[String]) -> std::io::Result<Vec<PathBuf>> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let wanted = request.fields.len().max(1);
    if values.len() != wanted || values.iter().any(String::is_empty) {
        return Err(std::io::Error::other(format!("{wanted} values to save")));
    }
    let folder = folder(state)?;
    let name = name(&request.label);
    let partial = folder.join(format!(".{name}.{}", std::process::id()));
    remove_path(&partial)?;
    let write = |path: &Path, value: &str| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(value.as_bytes())?;
        file.sync_all()
    };
    let at = folder.join(&name);
    let paths = match request.fields.is_empty() {
        true => {
            write(&partial, &values[0])?;
            vec![at.clone()]
        }
        false => {
            std::fs::DirBuilder::new().mode(0o700).create(&partial)?;
            for (field, value) in request.fields.iter().zip(values) {
                write(&partial.join(&field.name), value)?;
            }
            (request.fields.iter())
                .map(|field| at.join(&field.name))
                .collect()
        }
    };
    // A folder takes no other's place, so what was there goes first.
    remove_path(&at)?;
    std::fs::rename(&partial, &at)?;
    Ok(paths)
}

/// The secrets folder in the state folder `state`, made for the person
/// alone. An agent writes its state folder, so one it put there that is
/// no folder of its own, such as a link to another, is refused: a save
/// replaces what is in it.
fn folder(state: &Path) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let folder = state.join(FOLDER);
    match std::fs::DirBuilder::new().mode(0o700).create(&folder) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    if !std::fs::symlink_metadata(&folder)?.is_dir() {
        return Err(std::io::Error::other(format!(
            "{} is not a folder",
            folder.display()
        )));
    }
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700))?;
    Ok(folder)
}

/// Take away `path`, a file, a link or a folder with what is in it, if
/// there is one.
fn remove_path(path: &Path) -> std::io::Result<()> {
    let removed = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) => Err(e),
    };
    match removed {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

/// A secret saved in a state folder: its name, the fields of one saved
/// as a folder, and when it was saved.
#[derive(Clone, Debug, PartialEq)]
pub struct Saved {
    pub name: String,
    pub fields: Vec<String>,
    pub at: Option<std::time::SystemTime>,
}

/// The secrets saved in the state folder `state`, by name.
pub fn saved(state: &Path) -> Vec<Saved> {
    let names = |dir: &Path| -> Vec<String> {
        let mut names: Vec<String> = (std::fs::read_dir(dir).into_iter().flatten().flatten())
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| !name.starts_with('.'))
            .collect();
        names.sort();
        names
    };
    let folder = state.join(FOLDER);
    (names(&folder).into_iter())
        .map(|name| {
            let path = folder.join(&name);
            let meta = std::fs::symlink_metadata(&path).ok();
            Saved {
                fields: match meta.as_ref().is_some_and(|meta| meta.is_dir()) {
                    true => names(&path),
                    false => Vec::new(),
                },
                at: meta.and_then(|meta| meta.modified().ok()),
                name,
            }
        })
        .collect()
}

/// Remove the secret `name` saved in the state folder `state`.
pub fn remove(state: &Path, name: &str) -> std::io::Result<()> {
    if name.is_empty() || name.starts_with('.') || name.contains('/') {
        return Err(std::io::Error::other(format!("no secret is named {name}")));
    }
    let path = state.join(FOLDER).join(name);
    std::fs::symlink_metadata(&path)?;
    remove_path(&path)
}

/// The person's message answering `request`: where its values went, or
/// that they declined.
pub fn answer(request: &Request, saved: Option<&[PathBuf]>) -> String {
    let what = match saved {
        Some(paths) => {
            let paths: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
            format!("saved to {}", paths.join(", "))
        }
        None => "declined".to_owned(),
    };
    format!("You asked for {} ({}): {what}.", request.label, request.id)
}

/// The relation the person's answer carries about the call at `node`
/// that asked `request`.
pub fn relation(request: &Request, node: i64, outcome: Outcome) -> Value {
    let call = request.id.split_once('/').map_or("", |(_, call)| call);
    json!({"kind": ANSWERED, "target": {"node": node, "call_id": call},
    "body": {"outcome": match outcome {
        Outcome::Saved => "saved",
        Outcome::Declined => "declined",
    }}})
}

/// What the person did with the request a call `item` made, read from
/// the relations its entry carries about it ([`crate::asks::related_to`]):
/// none while it waits for them.
pub fn outcome_of(item: &Value) -> Option<Outcome> {
    let answered = (item["relations"].as_array().into_iter().flatten())
        .find(|relation| relation["kind"] == ANSWERED)?;
    match answered["body"]["outcome"].as_str()? {
        "saved" => Some(Outcome::Saved),
        "declined" => Some(Outcome::Declined),
        _ => None,
    }
}

/// Give `bot` the person's answer to `request`, made by the call at
/// `node`: with `values`, saved in the state folder `state` first, then
/// the message saying where; with none, that they declined. Sent once,
/// whichever window sends it, as an ask's answer is
/// ([`crate::submit_once`]).
pub async fn give(
    client: &agent_client::Client,
    bot: &str,
    request: &Request,
    node: i64,
    state: &Path,
    values: Option<Vec<String>>,
) -> Result<Value, String> {
    let saved = match values {
        Some(values) => {
            let (state, request) = (state.to_owned(), request.clone());
            let saved = tokio::task::spawn_blocking(move || save(&state, &request, &values))
                .await
                .map_err(|e| e.to_string())?;
            Some(saved.map_err(|e| format!("could not save it: {e}"))?)
        }
        None => None,
    };
    let outcome = match saved {
        Some(_) => Outcome::Saved,
        None => Outcome::Declined,
    };
    let submitted = json!({"bot": bot, "prompt": answer(request, saved.as_deref()),
        "delivery": "steer", "relates_to": relation(request, node, outcome)});
    (crate::submit_once(client, &request.id, submitted).await).map_err(|error| {
        match error.code.as_str() {
            "idempotency_conflict" => "that request was answered already".to_owned(),
            _ => error.to_string(),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn state() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sonny-secrets-{}-{}",
            std::process::id(),
            crate::unique("t")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn a_call_is_checked_as_the_tool_says() {
        let asked = json!({"label": " Stripe test key ", "reason": "Charges in tests.",
            "url": "https://dashboard.stripe.com/test/apikeys"});
        let request = call("secret:4/c1", &asked).unwrap();
        assert_eq!(request.label, "Stripe test key");
        assert_eq!(
            request.url.as_deref(),
            Some("https://dashboard.stripe.com/test/apikeys")
        );
        assert!(request.fields.is_empty());
        for (wrong, field) in [
            (json!({"label": "!!", "reason": "x"}), "label"),
            (json!({"label": "Key", "reason": " "}), "reason"),
            (
                json!({"label": "Key", "reason": "x", "url": "file:///etc/passwd"}),
                "url",
            ),
            (
                json!({"label": "Key", "reason": "x", "url": "javascript:alert(1)"}),
                "url",
            ),
            (
                json!({"label": "Key", "reason": "x",
                "fields": [{"name": "user", "label": "User"}, {"name": "user", "label": "Again"}]}),
                "field",
            ),
            (
                json!({"label": "Key", "reason": "x", "fields": [{"name": "../up", "label": "Up"}]}),
                "field",
            ),
        ] {
            let error = call("secret:4/c1", &wrong).unwrap_err();
            assert!(error.contains(field), "{wrong} -> {error}");
        }
        let said: Value = serde_json::from_str(
            &served(&json!({"label": "Key", "reason": "x"}), 4, "c1").unwrap(),
        )
        .unwrap();
        assert_eq!(said["id"], "secret:4/c1");
    }

    #[test]
    fn a_label_names_one_file() {
        assert_eq!(name("Stripe test key"), "stripe-test-key");
        assert_eq!(name("  GitHub / webhook__secret "), "github-webhook-secret");
        assert_eq!(name("../../etc"), "etc");
        assert_eq!(name("ключ"), "");
        assert!(name(&"a b ".repeat(40)).len() <= 64);
        assert!(!name(&"a b ".repeat(40)).ends_with('-'));
    }

    #[test]
    fn a_value_is_saved_for_the_person_alone_and_replaced_by_the_next() {
        let state = state();
        let request = call(
            "secret:4/c1",
            &json!({"label": "Stripe test key", "reason": "x"}),
        )
        .unwrap();
        let paths = save(&state, &request, &["sk_test_1 ".into()]).unwrap();
        assert_eq!(paths, vec![state.join("secrets/stripe-test-key")]);
        // Kept as typed: a space in a password is part of it.
        assert_eq!(std::fs::read_to_string(&paths[0]).unwrap(), "sk_test_1 ");
        assert_eq!(mode(&paths[0]), 0o600);
        assert_eq!(mode(&state.join("secrets")), 0o700);
        save(&state, &request, &["sk_test_2".into()]).unwrap();
        assert_eq!(std::fs::read_to_string(&paths[0]).unwrap(), "sk_test_2");
        // Nothing half-written is left beside it.
        assert_eq!(saved(&state).len(), 1);
        assert!(save(&state, &request, &[String::new()]).is_err());
        assert!(save(&state, &request, &["a".into(), "b".into()]).is_err());
    }

    #[test]
    fn fields_are_saved_as_a_folder_listed_and_removed() {
        let state = state();
        let one = call(
            "secret:4/c1",
            &json!({"label": "GitHub login", "reason": "x"}),
        )
        .unwrap();
        save(&state, &one, &["old".into()]).unwrap();
        let two = call("secret:5/c2", &json!({"label": "GitHub login", "reason": "x",
            "fields": [{"name": "user", "label": "User"}, {"name": "password", "label": "Password"}]}))
        .unwrap();
        let paths = save(&state, &two, &["octo".into(), "hunter2".into()]).unwrap();
        let at = state.join("secrets/github-login");
        assert_eq!(paths, vec![at.join("user"), at.join("password")]);
        assert_eq!(mode(&at), 0o700);
        assert_eq!(
            std::fs::read_to_string(at.join("password")).unwrap(),
            "hunter2"
        );
        assert_eq!(mode(&at.join("password")), 0o600);
        let listed = saved(&state);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "github-login");
        assert_eq!(listed[0].fields, vec!["password", "user"]);
        assert!(remove(&state, "../secrets").is_err());
        assert!(remove(&state, "nothing").is_err());
        remove(&state, "github-login").unwrap();
        assert!(saved(&state).is_empty());
    }

    #[test]
    fn a_secrets_folder_that_is_a_link_is_refused() {
        let (state, elsewhere) = (state(), state());
        std::fs::write(elsewhere.join("stripe-test-key"), "keep").unwrap();
        std::os::unix::fs::symlink(&elsewhere, state.join("secrets")).unwrap();
        let request = call(
            "secret:4/c1",
            &json!({"label": "Stripe test key", "reason": "x"}),
        )
        .unwrap();
        assert!(save(&state, &request, &["sk".into()]).is_err());
        assert_eq!(
            std::fs::read_to_string(elsewhere.join("stripe-test-key")).unwrap(),
            "keep"
        );
    }

    #[test]
    fn the_answer_says_where_and_its_relation_how() {
        let request = call(
            "secret:4/c1",
            &json!({"label": "Stripe test key", "reason": "x"}),
        )
        .unwrap();
        let path = PathBuf::from("/s/secrets/stripe-test-key");
        assert_eq!(
            answer(&request, Some(&[path])),
            "You asked for Stripe test key (secret:4/c1): saved to /s/secrets/stripe-test-key."
        );
        assert_eq!(
            answer(&request, None),
            "You asked for Stripe test key (secret:4/c1): declined."
        );
        // An answer never reads as an ask's.
        assert_eq!(crate::asks::answered(&answer(&request, None)), None);
        let related = relation(&request, 7, Outcome::Declined);
        assert_eq!(related["target"], json!({"node": 7, "call_id": "c1"}));
        let item = json!({"type": "function_call", "name": TOOL, "relations": [related]});
        assert_eq!(outcome_of(&item), Some(Outcome::Declined));
        assert_eq!(
            outcome_of(&json!({"type": "function_call", "name": TOOL})),
            None
        );
    }
}
