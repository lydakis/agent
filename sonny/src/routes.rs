//! Transitive question routes are narrower than saved definitions. Only
//! explicit lead names can form edges; validate the subscribers in one
//! batched read when this graph or a lead's lifetime changes.
use crate::{lookout::subs, project, standing};
use agent_client::Client;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Eq)]
struct Edge {
    owner: Option<i64>,
    close: subs::Generation,
    survives: bool,
    targets: Vec<String>,
}

#[derive(Default, Debug, PartialEq, Eq)]
pub(super) struct Graph {
    root: String,
    stamps: Vec<(PathBuf, Option<crate::kept::Stamp>)>,
    edges: BTreeMap<String, Vec<Edge>>,
}

impl Graph {
    pub fn read(store: &Path, lineage: Option<&str>, lead: &str) -> Self {
        let mut graph = Graph {
            root: lead.into(),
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
                let targets: Vec<_> = sub
                    .tasks_of
                    .into_iter()
                    .chain(sub.agents)
                    .filter(|name| name != &bot && !name.contains('*') && project::is_lead(name))
                    .collect();
                if targets.is_empty() {
                    continue;
                }
                todo.extend(targets.iter().cloned());
                graph.edges.entry(bot.clone()).or_default().push(Edge {
                    owner: sub.owner,
                    close,
                    survives: sub.outlives_close,
                    targets,
                });
            }
        }
        graph
    }

    pub fn unchanged(&self) -> bool {
        !self.stamps.is_empty()
            && self
                .stamps
                .iter()
                .all(|(path, stamp)| crate::kept::stamp(path) == *stamp)
    }

    pub fn contains(&self, bot: &str) -> bool {
        self.edges.contains_key(bot)
    }

    pub fn empty(&self) -> bool {
        self.edges.is_empty()
    }

    pub async fn resolve(&self, client: &Client) -> Option<Vec<String>> {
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
        self.unchanged().then(|| self.verified(&rows))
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
                todo.extend(&edge.targets);
            }
        }
        seen.remove(&self.root);
        seen.into_iter().cloned().collect()
    }
}
