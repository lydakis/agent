//! What a close ends of an agent's follows, and the note that tells it.
use super::startup::PAGE;
use super::{Client, Pages, Path, PathBuf, Value, json, say};
use crate::lookout::{sources, subs};

/// The origin of the note telling a closed agent which of its follows
/// ended.
pub const ORIGIN: &str = "sonny.close";

/// The follows of `bot` end, or at each connect of the tool host every
/// agent's, for a close it missed or whose ending was cut short: but those
/// that outlive a close, and only of an agent the daemon lists closed. One
/// opened again since keeps them. The daemon is asked only of those that
/// hold one that ends.
pub(super) async fn settle(client: &Client, store: PathBuf, bot: Option<String>) {
    let read = store.clone();
    let held = tokio::task::spawn_blocking(move || match bot {
        Some(bot) => {
            let follows = subs::read(&read, &bot);
            vec![(bot, follows)]
        }
        None => subs::all(&read),
    });
    let mut held = held.await.unwrap_or_default();
    for (_, follows) in &mut held {
        follows.retain(|sub| !sub.outlives_close);
    }
    held.retain(|(_, follows)| !follows.is_empty());
    for held in held.chunks(PAGE) {
        let names: Vec<&str> = held.iter().map(|(name, _)| name.as_str()).collect();
        let mut pages = Pages::default();
        while let Ok(Some(bots)) = pages.next(client, Some(&names)).await {
            for bot in bots.iter().filter(|bot| !bot["closed_ms"].is_null()) {
                if let Some((_, follows)) = held.iter().find(|(name, _)| bot["name"] == **name) {
                    end(client, &store, bot, follows).await;
                }
            }
        }
    }
}

/// Tell the closed `bot` which of `follows` it holds end, then end them: a
/// stop between tells it again under the same request, which names the
/// close, so it reads it once. The note is attached: it stays closed, and
/// reads it with whatever opens it again. A note refused ends them all the
/// same.
async fn end(client: &Client, store: &Path, bot: &Value, follows: &[subs::Sub]) {
    let mut follows = follows.to_vec();
    follows.retain(|sub| sub.held_by(bot));
    let (Some(name), false) = (bot["name"].as_str(), follows.is_empty()) else {
        return;
    };
    let submit = json!({"bot": name, "bot_id": bot["bot_id"],
        "request_id": format!("closed.{}.{}", bot["bot_id"], bot["closed_ms"]),
        "prompt": note(&follows), "delivery": "attach", "origin": ORIGIN});
    let told = client.request("submit", submit).await;
    if client.is_closed() {
        return;
    }
    let names: Vec<String> = follows.iter().map(|sub| sub.name.clone()).collect();
    let (store, subscriber) = (store.to_owned(), name.to_owned());
    let ended = tokio::task::spawn_blocking(move || {
        (follows.iter()).try_for_each(|sub| subs::end(&store, &subscriber, sub).map(drop))
    });
    say(
        json!({"event": "follows_ended", "bot": name, "follows": names,
        "why": "its subscriber was closed", "untold": told.err().map(|error| error.code),
        "error": ended.await.map_err(|error| error.to_string()).and_then(|ended| ended).err()}),
    );
}

/// The words a closed bot is told: each of `follows`, and what it watched.
/// Those of the commons that end, as work's thread does, are not the ones
/// that stay.
fn note(follows: &[subs::Sub]) -> String {
    let ended: Vec<String> = (follows.iter())
        .map(|sub| {
            let watched: Vec<String> = (sub.tasks_of.iter().map(|bot| format!("tasks of {bot}")))
                .chain(sub.agents.iter().cloned())
                .chain(sub.sources.iter().map(|source| format!("source {source}")))
                .collect();
            format!("{} ({})", sub.name, watched.join(", "))
        })
        .collect();
    let commons = |source: &String| sources::named(source).0 == crate::config_file::COMMONS_SOURCE;
    let other = match (follows.iter()).any(|sub| sub.sources.iter().any(commons)) {
        true => "other ",
        false => "",
    };
    format!(
        "You were closed, and these follows of yours ended: {}. Your {other}commons follows stay.",
        ended.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// `shop.fix`'s follows as its file holds them after a close, and the
    /// notes the daemon was sent, each answered as `answer` says.
    async fn after(bot: Option<&str>, answer: Value) -> (Vec<String>, Vec<Value>) {
        let scratch = agent_client::test_home::Scratch::new().unwrap();
        let store = scratch.path().join("state.sqlite");
        let add = |bot: &str, id: i64, sub: Value| {
            let sources = ["ci".into(), "commons".into()];
            subs::change(&store, bot, Some(id), Some(&sub), None, &sources).unwrap();
        };
        add(
            "shop.fix",
            2,
            json!({"name": "leads", "agents": ["shop.lead"]}),
        );
        add(
            "shop.fix",
            2,
            json!({"name": "both", "sources": ["ci", "commons:t2"]}),
        );
        subs::ensure(&store, "shop.fix", subs::Sub::commons("t1", Some(2))).unwrap();
        // One another bot of the name held, which isn't this one's to end.
        let other = subs::Sub {
            owner: Some(9),
            ..subs::Sub::maker("shop.fix")
        };
        subs::ensure(&store, "shop.fix", other).unwrap();
        add(
            "shop.lead",
            1,
            json!({"name": "fix", "agents": ["shop.fix"]}),
        );
        let sent = Arc::new(Mutex::new(Vec::new()));
        let heard = sent.clone();
        let client = crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
            Some("bots") => json!({"next_after": null, "bots": [
                {"name": "shop.fix", "bot_id": 2, "closed_ms": 1_000},
                {"name": "shop.lead", "bot_id": 1}]}),
            _ => {
                heard.lock().unwrap().push(asked.clone());
                answer.clone()
            }
        })
        .await;
        settle(&client, store.clone(), bot.map(str::to_owned)).await;
        // Told once: with nothing left to end, it is told nothing.
        settle(&client, store.clone(), None).await;
        assert_eq!(subs::read(&store, "shop.lead").len(), 1);
        let left = subs::read(&store, "shop.fix");
        let sent = sent.lock().unwrap().clone();
        (left.into_iter().map(|sub| sub.name).collect(), sent)
    }

    #[tokio::test]
    async fn a_closed_agent_is_told_what_ended_once_and_keeps_what_outlives_a_close() {
        // As it closes, as a connect finds it closed, and refused the note.
        for (bot, answer) in [
            (Some("shop.fix"), json!({})),
            (None, json!({})),
            (
                None,
                json!({"error": "budget_exhausted", "detail": "spent"}),
            ),
        ] {
            let (left, sent) = after(bot, answer).await;
            assert_eq!(left, ["tasks", "commons.t1"]);
            assert_eq!(sent.len(), 1, "{sent:?}");
            let note = &sent[0];
            assert_eq!(
                (&note["request_id"], &note["delivery"], &note["origin"]),
                (&json!("closed.2.1000"), &json!("attach"), &json!(ORIGIN))
            );
            assert_eq!(
                note["prompt"],
                "You were closed, and these follows of yours ended: leads (shop.lead), \
                 both (source ci, source commons:t2). Your other commons follows stay."
            );
        }
    }

    #[test]
    fn the_note_says_its_commons_follows_stay_when_none_of_them_ended() {
        let sub = subs::Sub::maker("shop.fix");
        assert_eq!(
            note(&[sub]),
            "You were closed, and these follows of yours ended: tasks (tasks of shop.fix). \
             Your commons follows stay."
        );
    }
}
