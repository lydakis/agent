//! The synthetic conversation for the opt-in ChatGPT diagnostic.
use serde_json::{Value, json};

pub const EFFORTS: [&str; 3] = ["high", "disabled", "high"];
pub const REPLY: &str = "OK";

/// Add the prompt to the conversation but the clock only to this request.
/// The caller appends the verified output to `history` in the order received.
pub fn request(history: &mut Vec<Value>, effort: &str, now: u64, seconds: u64) -> Value {
    history.push(json!({"role":"user","content":format!("Reply with the single word {REPLY}.")}));
    let mut input = history.clone();
    if effort == "disabled" {
        let until = now + seconds;
        let note = format!(
            "<persistent_mode>Current Unix time {now}; deadline {until}.</persistent_mode>"
        );
        input.push(json!({"role":"developer","content":note}));
    }
    let mut body = json!({
        "model":"gpt-6.3-astra", "stream":true, "store":false, "tools":[],
        "include":["reasoning.encrypted_content"], "reasoning":{"effort":effort}
    });
    body["input"] = Value::Array(input);
    body
}
