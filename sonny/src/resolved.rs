//! Done is closed. An agent is done once it is closed, as the daemon
//! closes it: by itself, naming its own name alone to `close_agent`, which
//! lets the turn closing it run on to its end; by the agent that made it,
//! a task by its lead; by `remove_task`; or by the person. Its history
//! stays, and a message that opens a turn of its own opens it again. Every
//! surface reads done from the daemon (a row's `closed_ms`), so it holds
//! with no window open and one word means it everywhere. `/status` files a
//! closed agent under Done, out of the way, and closing ends its follows,
//! so news does not open it again unasked.
//!
//! The `mark_done` tool Sonny once declared is gone: its calls still read
//! in old histories ([`OLD`]).
use serde_json::Value;
use std::collections::HashSet;

/// The daemon's tool an agent closes itself or another with.
pub const TOOL: &str = "close_agent";

/// Whether a `close_agent` call with `arguments`, made by `bot`, closes
/// `bot` itself: its own name, whole, alone, as the daemon closes it.
pub fn itself(arguments: &Value, bot: &str) -> bool {
    match (arguments["name"].as_str(), arguments["names"].as_array()) {
        (Some(name), None) => name == bot,
        (None, Some(names)) => names.len() == 1 && names[0] == bot,
        _ => false,
    }
}

/// The agents a `close_agent` call's `output` says it closed, each by its
/// name: those it refused stay open.
pub fn closed_by(output: &str) -> Vec<String> {
    let output: Value = serde_json::from_str(output).unwrap_or_default();
    (output["closed"].as_array().into_iter().flatten())
        .filter_map(|closed| Some(closed["bot"].as_str()?.to_owned()))
        .collect()
}

/// Whether an agent is done: closed, and no turn of its runs, as the turn
/// that closed it may run on to its end.
pub fn done(closed: bool, running: bool) -> bool {
    closed && !running
}

/// Whether the daemon's record or row `record` says the agent is closed.
pub fn closed(record: &Value) -> bool {
    !record["closed_ms"].is_null()
}

/// Agents' turns that closed themselves, followed in the daemon's events:
/// a `close_agent` call naming its own agent alone that did not fail.
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Own {
    /// Calls under way, by bot and call.
    calls: HashSet<(String, String)>,
    /// Turns that closed their bot, by bot and turn.
    turns: HashSet<(String, i64)>,
}

impl Own {
    /// Follow `event`, of any bot but `lead`.
    pub fn event(&mut self, event: &Value, lead: &str) {
        let (Some(bot), Some(turn)) = (event["bot"].as_str(), event["turn"].as_i64()) else {
            return;
        };
        let data = &event["data"];
        let call = (
            bot.to_owned(),
            data["call_id"].as_str().unwrap_or("").to_owned(),
        );
        match event["event"].as_str() {
            Some("tool_started") if data["name"] == TOOL && bot != lead => {
                let arguments = data["arguments"]
                    .as_str()
                    .and_then(|a| serde_json::from_str(a).ok())
                    .unwrap_or(Value::Null);
                if itself(&arguments, bot) {
                    self.calls.insert(call);
                }
            }
            Some("tool_completed") if self.calls.remove(&call) && data["failed"] != true => {
                self.turns.insert((bot.to_owned(), turn));
            }
            _ => {}
        }
    }

    /// Whether `bot`'s turn `turn` closed it, asked once it ended.
    pub fn ended(&mut self, bot: &str, turn: i64) -> bool {
        self.turns.remove(&(bot.to_owned(), turn))
    }

    pub fn is_empty(&self) -> bool {
        self.calls.is_empty() && self.turns.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_close_names_its_own_agent_only_alone_and_whole() {
        let by = |arguments: Value| itself(&arguments, "calc.fix");
        assert!(by(json!({"name": "calc.fix"})));
        assert!(by(json!({"names": ["calc.fix"]})));
        assert!(!by(json!({"name": "fix"})));
        assert!(!by(json!({"names": ["calc.fix", "calc.docs"]})));
        assert!(!by(json!({"name": "calc.*"})));
        assert!(!by(json!({})));
        // What a call closed is what its output says, not what it named.
        let output = json!({"closed": [{"bot": "calc.fix", "was_open": true}],
            "refused": [{"bot": "calc.fix.help", "error": "not_permitted"}]});
        assert_eq!(closed_by(&output.to_string()), ["calc.fix"]);
        assert!(closed_by("not json").is_empty());
    }

    #[test]
    fn done_is_closed_once_its_turn_ends() {
        assert!(done(true, false));
        assert!(!done(true, true));
        assert!(!done(false, false));
        assert!(closed(&json!({"closed_ms": 1})));
        assert!(!closed(&json!({"closed_ms": null})));
        assert!(!closed(&json!({})));
    }

    #[test]
    fn an_agent_turn_that_closed_itself_is_followed_in_events() {
        let mut own = Own::default();
        let ev = |bot: &str, turn: i64, kind: &str, data: Value| json!({"bot": bot, "turn": turn, "event": kind, "data": data});
        let started = |call: &str, arguments: &str| json!({"name": TOOL, "call_id": call, "arguments": arguments});
        for (bot, turn, call, arguments, failed) in [
            ("calc.fix", 5, "c1", "{\"name\":\"calc.fix\"}", false),
            ("calc.docs", 6, "c1", "{\"name\":\"calc.fix\"}", false),
            ("calc.bench", 7, "c1", "{\"name\":\"calc.bench\"}", true),
            ("calc.lead", 8, "c1", "{\"name\":\"calc.lead\"}", false),
        ] {
            own.event(
                &ev(bot, turn, "tool_started", started(call, arguments)),
                "calc.lead",
            );
            own.event(
                &ev(
                    bot,
                    turn,
                    "tool_completed",
                    json!({"call_id": call, "failed": failed}),
                ),
                "calc.lead",
            );
        }
        assert!(own.ended("calc.fix", 5));
        assert!(!own.ended("calc.fix", 5));
        // Another agent named, a failed call, the lead itself: none.
        assert!(!own.ended("calc.docs", 6));
        assert!(!own.ended("calc.bench", 7));
        assert!(!own.ended("calc.lead", 8));
    }
}
