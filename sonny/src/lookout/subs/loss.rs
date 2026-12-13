//! The latest close in a subscriber file. Only the active subscriptions
//! reach the lookout. A receipt is data for its owner, never work to do.
use super::{Sub, held, read_whole, write};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub(crate) struct Owner {
    pub(super) store: String,
    pub(super) id: i64,
}
impl Owner {
    pub(crate) fn new(store: &str, id: i64) -> Self {
        Self {
            store: store.into(),
            id,
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct Receipt {
    pub(super) owner: Owner,
    cursor: i64,
    at_ms: i64,
    partial: bool,
    lost: Vec<Value>,
}

#[derive(Clone, Copy)]
pub(crate) struct Close {
    cursor: i64,
    previous: Option<i64>,
    at_ms: i64,
}
impl Close {
    pub(crate) fn of(event: &Value, bot: &str, owner: &Owner, cursor: i64) -> Option<Self> {
        let data = &event["data"];
        if cursor <= 0
            || event["cursor"] != cursor
            || event["event"] != "closed"
            || event["bot"] != bot
            || data["bot_id"] != owner.id
        {
            return None;
        }
        let previous = match data.get("previous_close_cursor")? {
            Value::Null => None,
            v => Some(v.as_i64().filter(|&p| p > 0 && p < cursor)?),
        };
        Some(Self {
            cursor,
            previous,
            at_ms: data["closed_ms"].as_i64()?,
        })
    }
}

pub(super) const STALE: &str = "The agent or its close changed; read follows again.";

/// The exact identity and close marker the tool host already read for
/// its caller. Only calls that can touch follows need it.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub(crate) struct Fence {
    pub(crate) owner: Owner,
    pub(crate) cursor: Option<i64>,
    pub(super) closed: bool,
}
impl Fence {
    pub(crate) fn listed(store: Option<&str>, bot: &Value) -> Option<Self> {
        Some(Self {
            owner: Owner::new(store?, bot["bot_id"].as_i64()?),
            cursor: bot["last_close_cursor"].as_i64(),
            closed: !bot["closed_ms"].is_null(),
        })
    }

    pub(crate) fn for_bot(&self, bot: &Value) -> Option<Self> {
        Self::listed(Some(&self.owner.store), bot)
    }

    /// Checked again under the writer lock. A tool overtaken by
    /// retirement cannot create a new follow in the next lifetime.
    pub(super) fn check(&self, last: Option<&Receipt>) -> Result<(), String> {
        match last {
            None if self.cursor.is_none() => Ok(()),
            Some(last) if self.owner == last.owner && self.cursor == Some(last.cursor) => Ok(()),
            Some(last)
                if self.cursor.is_none()
                    && last.owner.store == self.owner.store
                    && last.owner.id < self.owner.id =>
            {
                Ok(())
            }
            _ => Err(STALE.into()),
        }
    }

    /// The target of a board handoff is not the caller. Require the
    /// exact live holder, not just the name from the old work item.
    pub(crate) async fn holder(&self, socket: &Path, holder: &Value) -> Option<Self> {
        let name = holder["name"].as_str()?;
        let id = holder["id"].as_i64()?;
        let (client, _events) = agent_client::Client::connect(socket).await.ok()?;
        if client.store() != Some(self.owner.store.as_str()) {
            return None;
        }
        let page = client
            .request("bots", json!({"name":name,"limit":1}))
            .await
            .ok()?;
        let bot = &page["bots"][0];
        if bot["name"] != name || bot["bot_id"] != id || !bot["closed_ms"].is_null() {
            return None;
        }
        Self::listed(client.store(), bot)
    }

    /// Called by Sonny's one-call process before a follow edit or read.
    /// Common case: no close, or the matching stream event already landed.
    pub(crate) async fn prepare(
        &self,
        store: &Path,
        socket: &Path,
        bot: &str,
    ) -> Result<(), String> {
        if self.closed {
            return Err(STALE.into());
        }
        if !super::plain(bot, super::BOT_NAME_MAX) {
            return Ok(());
        }
        let Some(cursor) = self.cursor else {
            return Ok(());
        };
        if self.check(read_whole(store, bot)?.last.as_ref()).is_ok() {
            return Ok(());
        }
        let (client, _events) = agent_client::Client::connect(socket)
            .await
            .map_err(|e| e.to_string())?;
        reconcile(&client, store, bot, &self.owner, cursor).await?;
        self.check(read_whole(store, bot)?.last.as_ref())
    }
}

/// Only the one-call process looks up history. A live close may have
/// landed since its listing. Never hold the edit lock over a request.
async fn reconcile(
    client: &agent_client::Client,
    store: &Path,
    bot: &str,
    owner: &Owner,
    cursor: i64,
) -> Result<bool, String> {
    if cursor <= 0 || client.store() != Some(owner.store.as_str()) {
        return Err(STALE.into());
    }
    if read_whole(store, bot)?
        .last
        .is_some_and(|last| last.owner == *owner && last.cursor >= cursor)
    {
        return Ok(false);
    }
    let page = client
        .request("events", json!({"bot":bot,"after":cursor-1,"limit":1}))
        .await
        .map_err(|e| e.to_string())?;
    let close = Close::of(&page["events"][0], bot, owner, cursor).ok_or(STALE)?;
    advance(store, bot, owner, close, None)
}

type Spent<'a> = dyn Fn(&Sub) -> Option<u64> + 'a;

/// Replace both halves of the subscriber file in one rename. No event
/// payloads are copied. If several closes went unseen, a change made
/// after one would first have recorded its cursor: anything still here
/// from before that gap was not lost at this *latest* close.
pub(crate) fn advance(
    store: &Path,
    bot: &str,
    owner: &Owner,
    close: Close,
    spent: Option<&Spent<'_>>,
) -> Result<bool, String> {
    let _lock = held(store)?;
    let mut book = read_whole(store, bot)?;
    if book
        .active
        .iter()
        .any(|s| s.owner.is_some_and(|id| id > owner.id))
    {
        return Err(STALE.into());
    }
    if book
        .authored
        .values()
        .any(|proven| proven.store != owner.store)
    {
        return Err(STALE.into());
    }
    let previous = match &book.last {
        Some(last) if last.owner == *owner && last.cursor >= close.cursor => return Ok(false),
        Some(last) if last.owner == *owner => Some(last.cursor),
        Some(last) if last.owner.store != owner.store || last.owner.id > owner.id => {
            return Err(STALE.into());
        }
        _ => None,
    };
    let mut lost = Vec::new();
    let mut partial = previous != close.previous;
    let before = book.active.len();
    book.active.retain(|sub| {
        if sub.outlives_close || sub.owner.is_some_and(|id| id != owner.id) {
            return true;
        }
        // Only exact, live definitions are attributed to this close.
        if previous != close.previous || sub.over(close.at_ms.div_euclid(1000)) {
            return false;
        }
        if sub.owner != Some(owner.id) || book.authored.get(&sub.name) != Some(owner) {
            partial = true;
            return false;
        }
        let mut row = json!({"definition":sub.to_json()});
        if let Some(runs) = sub.runs {
            row["runs_left"] = match spent.and_then(|count| count(sub)) {
                Some(n) if n >= runs => return false,
                Some(n) => json!(runs - n),
                None => json!("unknown"),
            };
        }
        lost.push(row);
        false
    });
    let changed = before != book.active.len();
    book.last = Some(Receipt {
        owner: owner.clone(),
        cursor: close.cursor,
        at_ms: close.at_ms,
        partial,
        lost,
    });
    write(store, bot, &book)?;
    Ok(changed)
}

pub(crate) fn lost(
    store: &Path,
    bot: &str,
    owner: &Owner,
    cursor: Option<i64>,
    from: usize,
) -> Result<Value, String> {
    if !super::plain(bot, super::BOT_NAME_MAX) {
        return Err("not a bot name".into());
    }
    let book = read_whole(store, bot)?;
    let Some(last) = book.last else {
        if cursor.is_some() {
            return Err(STALE.into());
        }
        return Ok(json!({"lost":[],"close_cursor":null,"history":"unknown"}));
    };
    if last.owner.store == owner.store && last.owner.id < owner.id && cursor.is_none() {
        return Ok(json!({"lost":[],"close_cursor":null,"history":"unknown"}));
    }
    if last.owner != *owner || Some(last.cursor) != cursor {
        return Err(STALE.into());
    }
    let now = (super::super::epoch_ms() / 1000) as i64;
    let active: std::collections::HashSet<&str> = book
        .active
        .iter()
        .filter(|s| s.owner.is_none_or(|id| id == owner.id))
        .map(|s| s.name.as_str())
        .collect();
    let mut rows = last.lost;
    for row in &mut rows {
        let sub = Sub::from_json(&row["definition"]).ok_or("unreadable previous follow")?;
        if sub.owner != Some(owner.id) || sub.outlives_close {
            return Err(STALE.into());
        }
        row["active"] = json!(active.contains(sub.name.as_str()));
        if sub.over(now) {
            row["expired"] = json!(true);
        }
    }
    let mut said = json!({"close_cursor":last.cursor,"closed_ms":last.at_ms,
        "history":if last.partial{"partial"}else{"recorded"}});
    crate::served::paged(&mut said, "lost", rows, from, crate::served::PAGE_BYTES);
    Ok(said)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lookout::subs::{self, Sub};

    const BOT: &str = "shop.job";
    fn close(cursor: i64, previous: Option<i64>) -> Close {
        Close {
            cursor,
            previous,
            at_ms: 1_900_000_000_000,
        }
    }
    fn place(case: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sonny-loss-{case}-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        dir.join("store.sqlite")
    }
    fn add(store: &Path, name: &str, runs: Option<u64>) -> Sub {
        let mut sub = subs::parse(&json!({"name":name,"sources":["builds:main"],"quiet":"30m",
            "digest":"15m","filter":{"state":["failed"]},"steer":{"urgent":[true]}}))
        .unwrap();
        sub.owner = Some(7);
        sub.runs = runs;
        sub.made = runs.map(|_| 19);
        let cursor = read_whole(store, BOT).unwrap().last.map(|r| r.cursor);
        let fence = Fence {
            owner: Owner::new("store", 7),
            closed: false,
            cursor,
        };
        subs::ensure_at(store, BOT, sub.clone(), Some(&fence)).unwrap();
        sub
    }

    #[test]
    fn first_read_retires_only_mortal_follows_and_a_late_close_leaves_new_ones() {
        let store = place("first");
        let owner = Owner::new("store", 7);
        let prior = add(&store, "mine", None);
        let keep = Sub::commons("here", Some(7));
        subs::ensure(&store, BOT, keep.clone()).unwrap();
        add(&store, "removed", None);
        subs::remove(&store, BOT, "removed").unwrap();
        let mut old = prior.clone();
        old.name = "over".into();
        old.until = Some("2020-01-01 12:00".into());
        subs::ensure(&store, BOT, old).unwrap();
        let first = close(21, None);
        assert!(advance(&store, BOT, &owner, first, None).unwrap());
        let got = lost(&store, BOT, &owner, Some(21), 0).unwrap();
        assert_eq!(got["lost"].as_array().unwrap().len(), 1);
        assert_eq!(got["lost"][0]["definition"], prior.to_json());
        assert_eq!(got["close_cursor"], 21);
        assert_eq!(subs::read(&store, BOT), [keep]);
        let after = add(&store, "mine", None);
        assert!(!advance(&store, BOT, &owner, first, None).unwrap());
        assert!(subs::read(&store, BOT).contains(&after));
        assert_eq!(
            lost(&store, BOT, &owner, Some(21), 0).unwrap()["lost"][0]["active"],
            true
        );
        let next = close(58, Some(21));
        assert!(advance(&store, BOT, &owner, next, None).unwrap());
        assert!(!advance(&store, BOT, &owner, first, None).unwrap());
        assert_eq!(
            lost(&store, BOT, &owner, Some(58), 0).unwrap()["close_cursor"],
            58
        );
        assert!(lost(&store, BOT, &owner, Some(21), 0).is_err());
        std::fs::remove_dir_all(store.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_saved_definition_cannot_route_or_be_removed_across_a_close() {
        let store = place("selected");
        let prior = add(&store, "mine", None);
        let listing = |id: i64, cursor: Option<i64>| {
            Fence::listed(
                Some("store"),
                &json!({"bot_id":id,"last_close_cursor":cursor}),
            )
            .unwrap()
        };
        let before = listing(7, None);
        let reopened = listing(7, Some(21));
        let select = |sub: &Sub| {
            let book = subs::all_for(&store, Some("store")).pop().unwrap();
            assert!(book.subs.contains(sub));
            subs::Selection::new("store", book.stamp.unwrap(), sub.clone())
        };
        let selected = select(&prior);
        assert_eq!(subs::current(&store, BOT, &before), [prior.clone()]);
        assert!(subs::current(&store, BOT, &reopened).is_empty());
        assert!(subs::current(&store, BOT, &listing(8, None)).is_empty());
        assert!(selected.remove(&store, BOT, &reopened).is_err());
        assert!(selected.remove(&store, BOT, &listing(8, None)).is_err());
        advance(&store, BOT, &before.owner, close(21, None), None).unwrap();
        let again = add(&store, "mine", None);
        assert_eq!(again, prior);
        assert!(selected.remove(&store, BOT, &reopened).is_err());
        assert_eq!(subs::current(&store, BOT, &reopened), [again.clone()]);
        select(&again).remove(&store, BOT, &reopened).unwrap();
        assert!(subs::current(&store, BOT, &reopened).is_empty());
        let got = lost(&store, BOT, &before.owner, Some(21), 0).unwrap();
        assert_eq!(got["lost"][0]["definition"], prior.to_json());
        assert_eq!(got["lost"][0]["active"], false);
        std::fs::remove_dir_all(store.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_survivor_can_be_removed_while_the_missed_close_remains_unread() {
        let store = place("stop-survivor");
        let keep = Sub::commons("thread", Some(7));
        subs::ensure(&store, BOT, keep.clone()).unwrap();
        let book = subs::all_for(&store, Some("store")).pop().unwrap();
        let selected = subs::Selection::new("store", book.stamp.unwrap(), keep);
        let closed = |store, id| Fence {
            owner: Owner::new(store, id),
            closed: true,
            cursor: Some(21),
        };
        assert!(selected.remove(&store, BOT, &closed("store", 8)).is_err());
        assert!(selected.remove(&store, BOT, &closed("other", 7)).is_err());
        // With no authored neighbour or receipt yet, the selected
        // store alone must fence an old view.
        let prior = add(&store, "mine", None);
        let book = subs::all_for(&store, Some("store")).pop().unwrap();
        let selected = subs::Selection::new(
            "store",
            book.stamp.unwrap(),
            Sub::commons("thread", Some(7)),
        );
        selected.remove(&store, BOT, &closed("store", 7)).unwrap();
        assert_eq!(subs::read(&store, BOT), [prior.clone()]);
        let owner = Owner::new("store", 7);
        advance(&store, BOT, &owner, close(21, None), None).unwrap();
        assert_eq!(
            lost(&store, BOT, &owner, Some(21), 0).unwrap()["lost"][0]["definition"],
            prior.to_json()
        );
        std::fs::remove_dir_all(store.parent().unwrap()).unwrap();
    }

    #[test]
    fn missed_cycles_and_recycled_ids_do_not_invent_a_loss() {
        let store = place("identity");
        let owner = Owner::new("store", 7);
        add(&store, "before", None);
        advance(&store, BOT, &owner, close(29, Some(12)), None).unwrap();
        let reply = lost(&store, BOT, &owner, Some(29), 0).unwrap();
        assert_eq!(reply["lost"], json!([]));
        assert!(subs::read(&store, BOT).is_empty());
        add(&store, "current", None);
        advance(&store, BOT, &owner, close(47, Some(29)), None).unwrap();
        for other in [Owner::new("new-store", 7), Owner::new("store", 9)] {
            assert!(lost(&store, BOT, &other, Some(47), 0).is_err());
        }
        assert_eq!(
            lost(&store, BOT, &owner, Some(47), 0).unwrap()["lost"][0]["definition"]["name"],
            "current"
        );
        subs::forget(&store, BOT, Some(7)).unwrap();
        assert!(!subs::file(&store, BOT).exists());
        std::fs::remove_dir_all(store.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_new_follow_does_not_vouch_for_older_definitions_or_a_replaced_store() {
        let store = place("unmarked");
        let owner = Owner::new("store", 7);
        let unmarked = crate::board::follow("shop/a", Some(7));
        subs::ensure(&store, BOT, unmarked.clone()).unwrap();
        let unknown = lost(&store, BOT, &owner, None, 0).unwrap();
        assert_eq!(unknown["history"], "unknown");
        let added = add(&store, "authored", None);
        let other = Owner::new("other", 7);
        let replacement = Fence {
            owner: other.clone(),
            cursor: None,
            closed: false,
        };
        assert!(subs::listing(&store, BOT, Some(7), &[], 0, Some(&replacement)).is_err());
        assert!(subs::read_one(&store, BOT, Some(7), "authored", &[], Some(&replacement)).is_err());
        assert!(subs::active(&store, BOT, Some("other")).0.is_empty());
        assert!(subs::all_for(&store, Some("other")).is_empty());
        assert!(advance(&store, BOT, &other, close(18, None), None).is_err());
        advance(&store, BOT, &owner, close(19, None), None).unwrap();
        let got = lost(&store, BOT, &owner, Some(19), 0).unwrap();
        assert_eq!(got["history"], "partial");
        assert_eq!(got["lost"].as_array().unwrap().len(), 1);
        assert_eq!(got["lost"][0]["definition"], added.to_json());
        advance(&store, BOT, &owner, close(24, Some(19)), None).unwrap();
        let empty = lost(&store, BOT, &owner, Some(24), 0).unwrap();
        assert_eq!(empty["history"], "recorded");
        assert_eq!(empty["lost"], json!([]));
        std::fs::remove_dir_all(store.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_stale_tool_cannot_plant_an_edit_after_a_close_or_strand_a_new_owner() {
        let store = place("fence");
        let original = Owner::new("store", 7);
        add(&store, "prior", None);
        advance(&store, BOT, &original, close(23, None), None).unwrap();
        let now = |id| Fence::listed(Some("store"), &json!({"bot_id":id})).unwrap();
        let write = |id| {
            subs::change_at(
                &store,
                BOT,
                Some(id),
                Some(&json!({"name":"new","agents":["shop.*"]})),
                None,
                &[],
                Some(&now(id)),
            )
        };
        assert!(write(7).is_err());
        let old = crate::board::post_follow("work", Some(7), crate::board::HOLDS);
        let posted = crate::board::post_follow("work", Some(7), crate::board::POSTED);
        assert!(subs::put_at(&store, BOT, old.clone(), Some(&now(7))).is_err());
        assert!(subs::ensure_at(&store, BOT, old.clone(), Some(&now(7))).is_err());
        assert!(!subs::replace_if(&store, BOT, old, posted, None).unwrap());
        assert!(subs::read(&store, BOT).is_empty());
        let new = Owner::new("store", 9);
        assert_eq!(lost(&store, BOT, &new, None, 0).unwrap()["lost"], json!([]));
        assert_eq!(write(9).unwrap()["added"], true);
        assert!(write(7).is_err());
        assert_eq!(subs::read(&store, BOT)[0].owner, Some(9));
        assert!(lost(&store, BOT, &original, Some(23), 0).is_err());
        std::fs::remove_dir_all(store.parent().unwrap()).unwrap();
    }

    #[test]
    fn charges_are_per_incarnation_and_uncertain_is_not_a_fresh_budget() {
        let store = place("runs");
        let owner = Owner::new("store", 7);
        let known = add(&store, "remaining", Some(3));
        let done = add(&store, "spent", Some(1));
        add(&store, "uncertain", Some(4));
        let spent = |sub: &Sub| {
            if sub == &known || sub == &done {
                Some(1)
            } else {
                None
            }
        };
        advance(&store, BOT, &owner, close(22, None), Some(&spent)).unwrap();
        let got = lost(&store, BOT, &owner, Some(22), 0).unwrap();
        let lines = got["lost"].as_array().unwrap();
        assert_eq!(lines.len(), 2);
        let one = |name: &str| {
            lines
                .iter()
                .find(|line| line["definition"]["name"] == name)
                .unwrap()
        };
        assert_eq!(one("remaining")["runs_left"], 2);
        assert_eq!(one("remaining")["definition"]["runs"], 3);
        assert_eq!(one("uncertain")["runs_left"], "unknown");
        assert!(one("uncertain").get("add").is_none());
        std::fs::remove_dir_all(store.parent().unwrap()).unwrap();
    }
}
