//! What a close ends of an agent's follows, and the note that tells it.
use super::startup::PAGE;
use super::{Client, Pages, Path, PathBuf, json, say};
use crate::lookout::{sources, subs};

/// The origin of the note telling a closed agent which of its follows
/// ended.
pub const ORIGIN: &str = "sonny.close";

/// `bot` closed at `at_ms`: its follows end, but those that outlive a
/// close. One whose close ends none asks the daemon nothing.
pub(super) async fn closed(client: &Client, store: PathBuf, bot: String, at_ms: i64) {
    if ending(&store, &bot).await.is_empty() {
        return;
    }
    if let Ok(record) = client.request("inspect", json!({"bot": bot})).await {
        end(client, store, &bot, record["bot_id"].as_i64(), at_ms).await;
    }
}

/// [`closed`] for every agent closed still: at each connect of the tool
/// host, for a close it missed or whose ending was cut short.
pub(super) async fn all(client: &Client, store: PathBuf) {
    let read = store.clone();
    let held = tokio::task::spawn_blocking(move || subs::all(&read)).await;
    let names: Vec<String> = (held.unwrap_or_default().into_iter())
        .filter(|(_, subs)| subs.iter().any(|sub| !sub.outlives_close))
        .map(|(name, _)| name)
        .collect();
    for names in names.chunks(PAGE) {
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut pages = Pages::default();
        while let Ok(Some(bots)) = pages.next(client, Some(&names)).await {
            for bot in &bots {
                if let (Some(name), Some(at_ms)) = (bot["name"].as_str(), bot["closed_ms"].as_i64())
                {
                    end(client, store.clone(), name, bot["bot_id"].as_i64(), at_ms).await;
                }
            }
        }
    }
}

/// The follows of `bot`'s file that end at its close, whichever bot of
/// the name holds them.
async fn ending(store: &Path, bot: &str) -> Vec<subs::Sub> {
    let (store, bot) = (store.to_owned(), bot.to_owned());
    let read = tokio::task::spawn_blocking(move || subs::read(&store, &bot)).await;
    let mut follows = read.unwrap_or_default();
    follows.retain(|sub| !sub.outlives_close);
    follows
}

/// Tell the bot of `id` what its close at `at_ms` ends, then end it: a stop
/// between tells it again under the same request, which names the close, so
/// it reads it once. The note is attached: it stays closed, and reads it
/// with whatever opens it again. A note refused ends them all the same.
async fn end(client: &Client, store: PathBuf, bot: &str, id: Option<i64>, at_ms: i64) {
    let mut follows = ending(&store, bot).await;
    follows.retain(|sub| sub.held_by(&json!({"bot_id": id})));
    let (Some(id), false) = (id, follows.is_empty()) else {
        return;
    };
    let submit = json!({"bot": bot, "bot_id": id, "request_id": format!("closed.{id}.{at_ms}"),
        "prompt": note(&follows), "delivery": "attach", "origin": ORIGIN});
    let told = client.request("submit", submit).await;
    if client.is_closed() {
        return;
    }
    let names: Vec<String> = follows.iter().map(|sub| sub.name.clone()).collect();
    let name = bot.to_owned();
    let ended = tokio::task::spawn_blocking(move || {
        (follows.iter()).try_for_each(|sub| subs::end(&store, &name, sub).map(drop))
    });
    say(
        json!({"event": "follows_ended", "bot": bot, "follows": names,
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
    async fn after(
        close: bool,
        answer: serde_json::Value,
    ) -> (Vec<String>, Vec<serde_json::Value>) {
        let scratch = agent_client::test_home::Scratch::new().unwrap();
        let store = scratch.path().join("state.sqlite");
        let add = |bot: &str, id: i64, sub: serde_json::Value| {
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
            Some("inspect") => json!({"bot_id": 2}),
            Some("bots") => json!({"next_after": null, "bots": [
                {"name": "shop.fix", "bot_id": 2, "closed_ms": 1_000},
                {"name": "shop.lead", "bot_id": 1}]}),
            _ => {
                heard.lock().unwrap().push(asked.clone());
                answer.clone()
            }
        })
        .await;
        match close {
            true => closed(&client, store.clone(), "shop.fix".into(), 1_000).await,
            false => all(&client, store.clone()).await,
        }
        // Told once: a second close with nothing left to end tells nothing.
        closed(&client, store.clone(), "shop.fix".into(), 2_000).await;
        assert_eq!(subs::read(&store, "shop.lead").len(), 1);
        let left = subs::read(&store, "shop.fix");
        let sent = sent.lock().unwrap().clone();
        (left.into_iter().map(|sub| sub.name).collect(), sent)
    }

    #[tokio::test]
    async fn a_closed_agent_is_told_what_ended_once_and_keeps_what_outlives_a_close() {
        // As it closes, as a connect finds it closed, and refused the note.
        for (close, answer) in [
            (true, json!({})),
            (false, json!({})),
            (
                true,
                json!({"error": "budget_exhausted", "detail": "spent"}),
            ),
        ] {
            let (left, sent) = after(close, answer).await;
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
