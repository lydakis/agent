//! Providers bound again when the config file they came from changes, as
//! nginx reloads: the new set is built and checked beside the old, then
//! swapped in whole, with the file's `[fallbacks]`. Turns already running
//! keep the providers and fallbacks they started with (each holds its own
//! copy of the set) and finish on them; turns that start after the swap use
//! the new ones. A binding whose spec is unchanged is kept as it is, with
//! its pacing, sockets, keys and listings; so is each instance of a
//! provider whose own spec is unchanged. An edit that does not parse or
//! bind, or that removes a provider agents still name or binds it to another
//! API family, or that `[fallbacks]` still send declined requests to, is
//! refused whole and the old set stays. Nothing runs between changes: the
//! file is watched by the kernel (`agent_client::watch::file`).
use super::{Binder, ProviderSpec};
use agent_runtime::{
    Error, Result,
    provider::{Fallbacks, Provider},
    store::Store,
};
use serde_json::{Value, json};
use std::{collections::HashMap, path::PathBuf, sync::Arc};
use tokio::sync::mpsc;

/// The most agents a refused removal names; it counts them all.
const NAMED: usize = 20;

pub struct Reload {
    pub config: PathBuf,
    pub binder: Binder,
    /// The specs bound now, in order, as given.
    pub specs: Vec<String>,
    /// `ready.providers` as it stands.
    pub bindings: serde_json::Map<String, Value>,
    /// A build running beside the run loop, and whether the file changed
    /// again while it ran.
    pub building: bool,
    pub again: bool,
    /// The model list refresh the last set started, cancelled when a newer
    /// set starts its own, so a slow listing never lands over a newer one.
    pub refreshing: Option<tokio::task::AbortHandle>,
    /// The last reload's outcome, for `stats`.
    pub last: Value,
    /// The daemon's `[fallbacks]` as they stand: a provider one names
    /// stays in use.
    pub fallbacks: Arc<Fallbacks>,
}

/// A new set of providers, built and checked, waiting to be swapped in.
pub struct Built {
    pub specs: Vec<String>,
    pub providers: HashMap<String, Provider>,
    pub bindings: serde_json::Map<String, Value>,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<String>,
    /// What the in-use check covered, asked again just before the swap.
    pub unusable: Vec<String>,
    /// The file's `[fallbacks]`, swapped in with the providers.
    pub fallbacks: Arc<Fallbacks>,
}

impl Built {
    /// Whether a provider was bound, rebound or dropped, not only the
    /// fallbacks changed.
    pub fn rebound(&self) -> bool {
        !(self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty())
    }
}

/// The specs the config file names now, as a client starting the daemon
/// would read them: its `provider`, else the providers whose well-known
/// key variable the daemon was started with; and its `[fallbacks]`, as a
/// client passes them (`serve --fallbacks`).
fn specs(config: &std::path::Path) -> Result<(Vec<String>, Fallbacks)> {
    let read =
        agent_client::config::read(config).map_err(|error| match error.split_once(": ") {
            Some((code, detail)) => Error::with(code, detail),
            None => Error::with("config_invalid", error),
        })?;
    let specs = crate::client::environment_providers(&|name| std::env::var(name).ok(), &|| {
        Ok(read.provider.clone())
    })?;
    let given: Vec<String> = (read.fallbacks.iter())
        .map(|(pattern, model)| format!("{pattern}={model}"))
        .collect();
    Ok((specs, Fallbacks::parse(given.iter().map(String::as_str))?))
}

impl Reload {
    /// Builds the set the file names now beside the run loop and sends it,
    /// or why it was refused, to `done`; nothing when it names the set
    /// bound now.
    pub fn start(
        &mut self,
        current: Arc<HashMap<String, Provider>>,
        store: Store,
        done: mpsc::UnboundedSender<Result<Option<Built>>>,
    ) {
        if self.building {
            self.again = true;
            return;
        }
        self.building = true;
        let (config, binder) = (self.config.clone(), self.binder.clone());
        let (bound, bindings) = (self.specs.clone(), self.bindings.clone());
        let fallbacks = self.fallbacks.clone();
        tokio::spawn(async move {
            let built = build(config, binder, bound, bindings, current, store, &fallbacks).await;
            let _ = done.send(built);
        });
    }

    /// Records what a finished build came to; the caller swaps an applied
    /// set in. Whether another build should start, for a change made
    /// while this one ran.
    pub fn finished(&mut self, outcome: &Result<Option<Built>>) -> bool {
        self.building = false;
        let at = super::now_ms();
        match outcome {
            Ok(None) => {}
            Ok(Some(built)) => {
                self.specs = built.specs.clone();
                self.bindings = built.bindings.clone();
                self.fallbacks = built.fallbacks.clone();
                self.last = json!({"at_ms": at, "status": "applied",
                    "added": built.added, "removed": built.removed, "changed": built.changed,
                    "fallbacks": built.fallbacks.json()});
            }
            Err(error) => {
                self.last = json!({"at_ms": at, "status": "refused",
                    "error": error.code, "detail": error.detail, "facts": error.facts});
            }
        }
        std::mem::take(&mut self.again)
    }
}

async fn build(
    config: PathBuf,
    binder: Binder,
    bound: Vec<String>,
    bindings: serde_json::Map<String, Value>,
    current: Arc<HashMap<String, Provider>>,
    store: Store,
    fallbacks: &Fallbacks,
) -> Result<Option<Built>> {
    let config_for_read = config.clone();
    let (specs, read_fallbacks) = tokio::task::spawn_blocking(move || specs(&config_for_read))
        .await
        .map_err(|_| Error::new("provider_reload_failed"))??;
    if specs == bound && read_fallbacks.json() == fallbacks.json() {
        return Ok(None);
    }
    let fallbacks = read_fallbacks;
    if specs.is_empty() {
        return Err(Error::with(
            "no_providers",
            format!("{} names no provider", config.display()),
        ));
    }
    let parsed = {
        let specs = specs.clone();
        tokio::task::spawn_blocking(move || {
            specs
                .iter()
                .map(|spec| ProviderSpec::parse(spec))
                .collect::<Result<Vec<_>>>()
        })
        .await
        .map_err(|_| Error::new("provider_reload_failed"))??
    };
    // A spec's instance is what comes before its `=`, and its name what
    // comes before an `@` in that, as `ProviderSpec` reads them.
    let was: HashMap<&str, &String> = bound
        .iter()
        .map(|spec| {
            (
                spec.split_once('=').map_or(spec.as_str(), |(at, _)| at),
                spec,
            )
        })
        .collect();
    let mut named: Vec<(String, super::Instances)> = Vec::new();
    let (mut added, mut changed) = (Vec::new(), Vec::new());
    let aws_start = agent_runtime::provider::aws::Start::new();
    for spec in &parsed {
        let instance = spec.instance();
        let kept = (was
            .get(instance.as_str())
            .is_some_and(|text| **text == spec.spec))
        .then(|| kept(&current, &bindings, &spec.name, &instance))
        .flatten();
        let (provider, binding) = match kept {
            Some(kept) => kept,
            None => {
                match was.contains_key(instance.as_str()) {
                    true => changed.push(instance.clone()),
                    false => added.push(instance.clone()),
                }
                binder.bind(spec, &aws_start).await.map_err(|error| {
                    Error::with(
                        &error.code,
                        match &error.detail {
                            Some(detail) => format!("{instance}: {detail}"),
                            None => instance.clone(),
                        },
                    )
                })?
            }
        };
        match named.iter_mut().find(|(name, _)| *name == spec.name) {
            Some((_, bound)) if bound.iter().any(|(was, _, _)| *was == instance) => {
                return Err(Error::with("duplicate_provider", instance));
            }
            Some((_, bound)) => bound.push((instance, provider, binding)),
            None => named.push((spec.name.clone(), vec![(instance, provider, binding)])),
        }
    }
    let mut providers = HashMap::new();
    let mut new_bindings = serde_json::Map::new();
    // Names kept but bound to another API family: what was stored for
    // their agents is no longer theirs to send, as if they were removed.
    let mut retyped = Vec::new();
    for (name, bound) in named {
        let (provider, binding) = super::over_instances(bound)?;
        if current
            .get(&name)
            .is_some_and(|was| was.family() != provider.family())
        {
            retyped.push(name.clone());
        }
        providers.insert(name.clone(), provider);
        new_bindings.insert(name, binding);
    }
    // Instances gone, an account of a name kept among them; and the names
    // gone whole, which agents may still use.
    let now: std::collections::HashSet<String> =
        parsed.iter().map(|spec| spec.instance()).collect();
    let mut removed: Vec<String> = (was.keys())
        .filter(|instance| !now.contains(**instance))
        .map(|instance| (*instance).to_owned())
        .collect();
    removed.sort();
    let gone: std::collections::BTreeSet<&str> = (was.keys())
        .map(|instance| instance.split_once('@').map_or(*instance, |(name, _)| name))
        .filter(|name| !providers.contains_key(*name))
        .collect();
    let mut unusable: Vec<String> = gone.into_iter().map(str::to_owned).collect();
    unusable.extend(retyped);
    unusable.sort();
    let named = fallbacks.on(&unusable);
    if !named.is_empty() {
        let shown: Vec<String> = (named.iter())
            .map(|(pattern, model)| format!("{pattern} = {}", model.as_str().unwrap_or_default()))
            .collect();
        return Err(Error {
            code: "provider_in_use".into(),
            detail: Some(format!(
                "[fallbacks] still send declined requests to {}: {}; change them too",
                unusable.join(", "),
                shown.join(", "),
            )),
            facts: match json!({"providers": unusable, "fallbacks": named}) {
                Value::Object(facts) => Some(Box::new(facts)),
                _ => None,
            },
        });
    }
    unused(&store, &unusable).await?;
    Ok(Some(Built {
        specs,
        providers,
        bindings: new_bindings,
        added,
        removed,
        changed,
        unusable,
        fallbacks: Arc::new(fallbacks),
    }))
}

/// The instance `instance` of `name` as the set bound now holds it, with
/// its binding: one of several, or the name's one.
fn kept(
    current: &HashMap<String, Provider>,
    bindings: &serde_json::Map<String, Value>,
    name: &str,
    instance: &str,
) -> Option<(Provider, Value)> {
    let (provider, binding) = current.get(name).zip(bindings.get(name))?;
    match binding.get("instances") {
        Some(each) => {
            // A named singleton is advertised under its account too, but
            // the runtime uses the provider directly until it has a peer.
            let provider = if each.as_object()?.len() == 1 {
                provider
            } else {
                provider
                    .bound_instances()
                    .into_iter()
                    .find(|(bound, _)| *bound == instance)?
                    .1
            };
            Some((provider.clone(), each.get(instance)?.clone()))
        }
        None => Some((provider.clone(), binding.clone())),
    }
}

/// Refuses with `provider_in_use`, naming them, while agents or unfinished
/// turns still use any of `unusable`: providers a new set removes or binds
/// to another API family.
pub async fn unused(store: &Store, unusable: &[String]) -> Result<()> {
    if unusable.is_empty() {
        return Ok(());
    }
    let names = unusable.to_vec();
    let agents = store
        .op("bots_on_providers", move |db| db.bots_on_providers(&names))
        .await?;
    if agents.is_empty() {
        return Ok(());
    }
    let shown: Vec<&str> = agents.iter().take(NAMED).map(String::as_str).collect();
    let more = match agents.len() - shown.len() {
        0 => String::new(),
        more => format!(" and {more} more"),
    };
    Err(Error {
        code: "provider_in_use".into(),
        detail: Some(format!(
            "{} still run on {}: {}{more}; move or remove them first",
            if agents.len() == 1 {
                "1 agent"
            } else {
                "agents"
            },
            unusable.join(", "),
            shown.join(", "),
        )),
        facts: match json!({"providers": unusable, "agents": shown, "count": agents.len()}) {
            Value::Object(facts) => Some(Box::new(facts)),
            _ => None,
        },
    })
}
