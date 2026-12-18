//! A single page at a time. A closed agent can have a history, hold a
//! declaration and be another's maker, so none of these walks is open-only.
use super::{Client, Given, Instant, Path, Tally, Value, apply_config, json, say, settle_asks};
use std::collections::HashSet;

pub(super) const PAGE: usize = 256;

/// The daemon's `bots`, a keyset page at a time.
#[derive(Default)]
pub(crate) struct Pages {
    after: Option<String>,
    finished: bool,
    /// The listing's filters, such as `{"open": true}`; none is every bot.
    filter: Value,
}

impl Pages {
    pub(crate) fn filtered(filter: Value) -> Self {
        Self {
            filter,
            ..Self::default()
        }
    }

    pub(crate) async fn next(
        &mut self,
        client: &Client,
        names: Option<&[&str]>,
    ) -> Result<Option<Vec<Value>>, ()> {
        if self.finished {
            return Ok(None);
        }
        let mut query = json!({"after": self.after, "limit": PAGE});
        for (key, value) in self.filter.as_object().into_iter().flatten() {
            query[key] = value.clone();
        }
        if let Some(names) = names {
            query["names"] = json!(names);
        }
        let mut page = client.request("bots", query).await.map_err(|_| ())?;
        let Value::Array(rows) = page["bots"].take() else {
            return Err(());
        };
        match page["next_after"].take() {
            Value::String(next) => self.after = Some(next),
            _ => self.finished = true,
        }
        Ok(Some(rows))
    }
}

/// One walk for the outstanding history imports. Finish one agent
/// before taking the next; a failed consumer does not retire its marker
/// or prevent another from retiring its own. An interrupted page leaves
/// all unfinished steps replayable. No task outlives this connection.
pub(super) async fn histories(client: &Client, record: &Path, home: Option<&Path>, store: &Path) {
    let asks = !crate::upgrade::done(record, crate::asks::RELATED);
    let margins = !crate::upgrade::done(record, crate::margin::BACKFILLED);
    let reactions = home.filter(|_| !crate::upgrade::done(record, crate::reactions::RELATED));
    // Once the questions have been imported, a reconnect need not wait
    // on some other migration to withdraw a missed close.
    if !asks {
        settle_asks(client, record, false).await;
    }
    if !asks && !margins && reactions.is_none() {
        return;
    }
    let started = Instant::now();
    let (mut questions_ok, mut margins_ok, mut reactions_ok) = (asks, margins, reactions.is_some());
    let mut pages = Pages::default();
    loop {
        let rows = match pages.next(client, None).await {
            Ok(Some(rows)) => rows,
            Ok(None) => break,
            Err(()) => return,
        };
        for bot in rows {
            let (questions, notes, emoji) = tokio::join!(
                async {
                    !asks || crate::asks::backfill_bot(client, bot["name"].as_str().unwrap()).await
                },
                async { !margins || crate::margin::backfill_bot(client, &bot).await },
                async {
                    match reactions {
                        Some(home) => {
                            crate::reactions::backfill_bot(client, home, store, &bot).await
                        }
                        None => true,
                    }
                },
            );
            questions_ok &= questions;
            margins_ok &= notes;
            reactions_ok &= emoji;
        }
    }
    let results = [
        (questions_ok, crate::asks::RELATED, "asks_related"),
        (margins_ok, crate::margin::BACKFILLED, "margin_related"),
        (reactions_ok, crate::reactions::RELATED, "reactions_related"),
    ];
    let completed: Vec<_> = results
        .iter()
        .filter(|(ok, _, _)| *ok)
        .map(|(_, marker, _)| (*marker).to_owned())
        .collect();
    if completed.is_empty() {
        return;
    }
    if let Err(error) = crate::upgrade::record_steps(record, completed).await {
        say(json!({"event":"migration_unwritten","error":error}));
        return;
    }
    for (ok, _, event) in results {
        if ok {
            say(json!({"event":event, "ms":started.elapsed().as_millis() as u64}));
        }
    }
    if questions_ok {
        settle_asks(client, record, true).await;
    }
}

/// A creator need not be on its child's page, or open. Resolve these
/// names through the daemon's indexed lookup and compare incarnations.
/// Even a short response must be followed to the end: an unread creator
/// is not evidence that its child is an orphan.
pub(super) async fn creators(client: &Client, bots: &[Value]) -> Result<HashSet<i64>, ()> {
    // Even another row in a retry batch can be stale by now. Look
    // up every named maker, never treating a saved identity as live.
    let mut live = HashSet::new();
    let mut names = Vec::new();
    for bot in bots {
        if bot["created_by_id"].is_i64() {
            names.push(bot["created_by"].as_str().ok_or(())?);
        }
    }
    if !names.is_empty() {
        names.sort_unstable();
        names.dedup();
        let mut pages = Pages::default();
        while let Some(rows) = pages.next(client, Some(&names)).await? {
            live.extend(rows.iter().filter_map(|row| row["bot_id"].as_i64()));
        }
    }
    Ok(live)
}

/// Preserve the fast retry for a few busy agents. If there are more
/// than one page can hold, reconcile again instead of retaining a fleet.
#[derive(Default)]
pub(super) struct Pending {
    pub(super) busy: Vec<Value>,
    pub(super) rescan: bool,
}

impl Pending {
    pub(super) fn retry(&mut self, bot: &Value) {
        if self.busy.len() == PAGE {
            self.rescan = true;
            self.busy.clear();
        } else if !self.rescan {
            self.busy
                .push(json!({"name":bot["name"], "bot_id":bot["bot_id"],
                "created_by":bot["created_by"], "created_by_id":bot["created_by_id"]}));
        }
    }
}

/// A fresh sweep unless the only work is a short list of retries. The
/// agents in use go first, the open ones and those with a turn in the
/// last week (as a project is idle after), then every other, each once:
/// none at work waits behind a fleet closed for weeks. Keep the existing
/// one-inspect lookahead within each page.
pub(super) async fn refresh(
    client: &Client,
    config: &agent_client::config::Config,
    prices: Option<&[(String, agent_client::config::Prices)]>,
    rules: Option<&agent_client::rules::Policy>,
    pending: &mut Pending,
    tally: &mut Tally,
) {
    let prior = std::mem::take(pending);
    let page = async |bots: Vec<Value>, tally: &mut Tally, pending: &mut Pending| {
        tally.bots += bots.len();
        let Ok(live) = creators(client, &bots).await else {
            tally.failed += 1;
            tally.incomplete = true;
            pending.rescan = true;
            return;
        };
        let given = Given {
            config,
            prices,
            rules,
            live: &live,
        };
        apply_config(client, &given, bots, tally, pending).await;
    };
    if !prior.rescan && !prior.busy.is_empty() {
        page(prior.busy, tally, pending).await;
        return;
    }
    let since = crate::fuzzy::now_ms().saturating_sub(crate::projects::IDLE_AFTER_MS as i64);
    let mut seen = HashSet::new();
    for filter in [
        json!({"open": true}),
        json!({"turn_since_ms": since}),
        Value::Null,
    ] {
        let mut pages = Pages::filtered(filter);
        loop {
            let rows = match pages.next(client, None).await {
                Ok(Some(rows)) => rows,
                Ok(None) => break,
                Err(()) => {
                    tally.failed += 1;
                    tally.incomplete = true;
                    pending.rescan = true;
                    return;
                }
            };
            let bots: Vec<Value> = (rows.into_iter())
                .filter(|bot| seen.insert(bot["bot_id"].as_i64()))
                .collect();
            page(bots, tally, pending).await;
        }
    }
}
