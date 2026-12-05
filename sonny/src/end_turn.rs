//! The tool an agent ends its turn with when it has nothing more to say.
//! Its fixed result carries the daemon's end mark (`ends_turn`), so a
//! round of it alone ends the turn with no further model call, as Pi's
//! `terminate` does. The daemon answers it; Sonny gives it no meaning of
//! its own, and the lookout tells such a turn as `ended`, its reply empty.
use serde_json::{Value, json};

pub const TOOL: &str = "end_turn";

/// The tool as Sonny declares it on every agent but a workflow's worker.
pub fn tool() -> Value {
    json!({
        "name": TOOL,
        "description": "End your turn now, with nothing more to say. Call it alone: beside another \
            call it ends nothing.",
        "parameters": {"type": "object", "properties": {}, "additionalProperties": false},
        "result": "Turn ended.",
        "ends_turn": true
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_is_answered_by_the_daemon_with_the_end_mark() {
        let tool = tool();
        assert_eq!(tool["ends_turn"], true);
        assert!(tool["answered_by"].is_null());
        assert!(tool["result"].is_string());
    }
}
