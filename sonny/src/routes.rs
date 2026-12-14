//! Transitive question routes are narrower than saved definitions. Only
//! explicit lead names can form edges; validate the subscribers in one
//! batched read when this graph or a lead's lifetime changes.
use crate::{lookout::subs, project, standing};
use agent_client::Client;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Edge {
    owner: Option<i64>,
    close: subs::Generation,
    survives: bool,
    target: String,
}

/// The last few lead lifecycle notices in the shared question feed.
/// A window that missed more checks all its routes. Fingerprint
/// collisions only cause an extra validation, never a missed change.
#[derive(Default, Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Changes {
    pub epoch: u64,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    recent: Vec<u32>,
}

impl Changes {
    pub fn seeded(epoch: u64) -> Self {
        Self {
            epoch,
            ..Self::default()
        }
    }

    pub fn note(&mut self, bot: &str) {
        self.epoch = self.epoch.wrapping_add(1);
        if self.recent.len() == 8 {
            self.recent.remove(0);
        }
        self.recent.push(crate::name_key(bot) as u32);
    }

    pub fn affects(&self, epoch: u64, graph: &Graph) -> bool {
        let gap = self.epoch.wrapping_sub(epoch);
        if gap == 0 {
            return false;
        }
        if epoch == 0 || gap > self.recent.len() as u64 {
            return true;
        }
        let changed = &self.recent[self.recent.len() - gap as usize..];
        graph
            .edges
            .keys()
            .any(|bot| changed.contains(&(crate::name_key(bot) as u32)))
    }
}

/// One short job on the existing blocking pool; no polling task, timer
/// or extra channel. Reuse the window's tick for an unchanged result.
pub(super) struct Scan(tokio::task::JoinHandle<Arc<Graph>>);

impl Scan {
    pub fn ready(&mut self) -> Option<Result<Arc<Graph>, tokio::task::JoinError>> {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        match std::pin::Pin::new(&mut self.0).poll(&mut cx) {
            std::task::Poll::Ready(result) => Some(result),
            std::task::Poll::Pending => None,
        }
    }
    pub async fn finish(self) -> Result<Arc<Graph>, tokio::task::JoinError> {
        self.0.await
    }
}

#[derive(Default, Debug)]
pub(super) struct Graph {
    root: String,
    store: PathBuf,
    lineage: Option<String>,
    stamps: Vec<(PathBuf, Option<crate::kept::Stamp>)>,
    edges: BTreeMap<String, BTreeSet<Edge>>,
}

impl Graph {
    pub fn read(store: &Path, lineage: Option<&str>, lead: &str) -> Self {
        let mut graph = Graph {
            root: lead.into(),
            store: store.into(),
            lineage: lineage.map(str::to_owned),
            ..Self::default()
        };
        let mut seen = BTreeSet::new();
        let mut todo = vec![lead.to_owned()];
        while let Some(bot) = todo.pop() {
            if !seen.insert(bot.clone()) {
                continue;
            }
            let path = subs::dir(store).join(format!("{bot}.json"));
            graph.stamps.push((path.clone(), crate::kept::stamp(&path)));
            let (saved, close) = subs::active(store, &bot, lineage);
            for sub in saved {
                for target in
                    sub.tasks_of.into_iter().chain(sub.agents).filter(|name| {
                        name != &bot && !name.contains('*') && project::is_lead(name)
                    })
                {
                    todo.push(target.clone());
                    graph.edges.entry(bot.clone()).or_default().insert(Edge {
                        owner: sub.owner,
                        close,
                        survives: sub.outlives_close,
                        target,
                    });
                }
            }
        }
        graph
    }

    /// Cache refreshed stamps even if a sibling follow changed but
    /// every actual route is identical. No daemon operation in this pass.
    pub fn scan(
        self: &Arc<Self>,
        store: PathBuf,
        lineage: Option<&str>,
        root: &str,
        woken: Option<Arc<tokio::sync::Notify>>,
    ) -> Scan {
        let previous = self.clone();
        let root = root.to_owned();
        let lineage = lineage.map(str::to_owned);
        Scan(tokio::task::spawn_blocking(move || {
            if previous.root == root && previous.lineage == lineage && previous.unchanged() {
                return previous;
            }
            let store = agent_client::socket::canonical_store(&store).unwrap_or(store);
            let next = Arc::new(Self::read(&store, lineage.as_deref(), &root));
            if let Some(woken) = woken
                && !next.same(&previous)
            {
                woken.notify_one();
            }
            next
        }))
    }

    pub fn same(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
            || self.root == other.root && self.lineage == other.lineage && self.edges == other.edges
    }

    /// Adding a new route does not revoke the proof for any existing
    /// route. Keep those visible until the additional edges are checked.
    pub fn keeps(&self, prior: &Self) -> bool {
        self.root == prior.root
            && self.lineage == prior.lineage
            && prior
                .edges
                .iter()
                .all(|(bot, was)| self.edges.get(bot).is_some_and(|now| was.is_subset(now)))
    }

    fn unchanged(&self) -> bool {
        !self.stamps.is_empty()
            && self
                .stamps
                .iter()
                .all(|(path, stamp)| crate::kept::stamp(path) == *stamp)
    }

    pub fn may_cover(&self, bot: &str) -> bool {
        self.edges
            .values()
            .flatten()
            .map(|edge| &edge.target)
            .any(|lead| {
                project::lead_project(lead).is_some_and(|project| {
                    bot.strip_prefix(project)
                        .is_some_and(|suffix| suffix.starts_with('.'))
                })
            })
    }

    pub fn contains(&self, bot: &str) -> bool {
        self.edges.contains_key(bot)
    }

    pub fn empty(&self) -> bool {
        self.edges.is_empty()
    }

    /// Last step of the batch, after all project and call listings.
    /// A file edit that didn't change a single edge can be ignored.
    pub async fn current(self: &Arc<Self>) -> bool {
        if self.empty() {
            return true;
        }
        let graph = self.clone();
        tokio::task::spawn_blocking(move || {
            graph.unchanged()
                || graph.same(&Self::read(
                    &graph.store,
                    graph.lineage.as_deref(),
                    &graph.root,
                ))
        })
        .await
        .unwrap_or(false)
    }

    pub async fn resolve(&self, client: &Client) -> Option<Vec<String>> {
        if self.lineage.as_deref() != client.store() {
            return None;
        }
        let names: Vec<_> = self
            .edges
            .iter()
            .filter(|(_, edges)| {
                edges
                    .iter()
                    .any(|edge| !edge.survives || edge.owner.is_some())
            })
            .map(|(name, _)| name.clone())
            .collect();
        let rows = standing::rows(client, &names).await.ok()?;
        Some(self.verified(&rows))
    }

    pub fn verified(&self, rows: &[standing::Agent]) -> Vec<String> {
        let listed: BTreeMap<_, _> = rows.iter().map(|row| (&row.name, row)).collect();
        let mut seen = BTreeSet::new();
        let mut todo = vec![&self.root];
        while let Some(bot) = todo.pop() {
            if !seen.insert(bot) {
                continue;
            }
            for edge in self.edges.get(bot).into_iter().flatten() {
                if !edge.survives || edge.owner.is_some() {
                    let Some(row) = listed.get(bot) else {
                        continue;
                    };
                    let Some(id) = row.bot_id else {
                        continue;
                    };
                    if edge.owner.is_some_and(|owner| owner != id)
                        || !edge.survives
                            && (row.closed
                                || edge.close != row.last_close_cursor.map(|cursor| (id, cursor)))
                    {
                        continue;
                    }
                }
                todo.push(&edge.target);
            }
        }
        seen.remove(&self.root);
        seen.into_iter().cloned().collect()
    }
}
