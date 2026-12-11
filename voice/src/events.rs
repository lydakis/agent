//! The input events a Sonic session is made of, as AWS documents them for
//! Nova 2 Sonic: `sessionStart`, `promptStart`, then content blocks
//! (`contentStart`, their content, `contentEnd`), then `promptEnd` and
//! `sessionEnd`. Each is one JSON object under `event`.
use crate::frames::{Silence, Tool};
use serde_json::{Value, json};

pub fn session_start(silence: Silence) -> Value {
    json!({"event": {"sessionStart": {
        "inferenceConfiguration": {"maxTokens": 2048, "topP": 0.9, "temperature": 0.7},
        "turnDetectionConfiguration": {"endpointingSensitivity": silence.sensitivity()},
    }}})
}

pub fn prompt_start(prompt: &str, voice: &str, tools: &[Tool]) -> Value {
    let tools: Vec<Value> = (tools.iter())
        .map(|tool| {
            json!({"toolSpec": {
                "name": tool.name,
                "description": tool.description,
                "inputSchema": {"json": tool.input_schema.to_string()},
            }})
        })
        .collect();
    json!({"event": {"promptStart": {
        "promptName": prompt,
        "textOutputConfiguration": {"mediaType": "text/plain"},
        "audioOutputConfiguration": {
            "mediaType": "audio/lpcm", "sampleRateHertz": 24000, "sampleSizeBits": 16,
            "channelCount": 1, "voiceId": voice, "encoding": "base64", "audioType": "SPEECH",
        },
        "toolUseOutputConfiguration": {"mediaType": "application/json"},
        "toolConfiguration": {"tools": tools},
    }}})
}

/// The most one `textInput` carries: longer text goes in several within
/// its block, as AWS asks of chat history.
pub const TEXT_INPUT_BYTES: usize = 50 * 1024;

/// A text block: the system prompt (`SYSTEM`), history (`USER` or
/// `ASSISTANT`, not interactive), or text mid-session (`USER`,
/// interactive).
pub fn text(prompt: &str, content: &str, role: &str, interactive: bool, text: &str) -> Vec<Value> {
    let mut events = vec![json!({"event": {"contentStart": {
        "promptName": prompt, "contentName": content, "type": "TEXT",
        "interactive": interactive, "role": role,
        "textInputConfiguration": {"mediaType": "text/plain"},
    }}})];
    let mut rest = text;
    loop {
        let mut end = rest.len().min(TEXT_INPUT_BYTES);
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        events.push(json!({"event": {"textInput": {
            "promptName": prompt, "contentName": content, "content": &rest[..end],
        }}}));
        rest = &rest[end..];
        if rest.is_empty() {
            break;
        }
    }
    events.push(content_end(prompt, content));
    events
}

pub fn audio_start(prompt: &str, content: &str) -> Value {
    json!({"event": {"contentStart": {
        "promptName": prompt, "contentName": content, "type": "AUDIO",
        "interactive": true, "role": "USER",
        "audioInputConfiguration": {
            "mediaType": "audio/lpcm", "sampleRateHertz": 16000, "sampleSizeBits": 16,
            "channelCount": 1, "audioType": "SPEECH", "encoding": "base64",
        },
    }}})
}

pub fn audio_input(prompt: &str, content: &str, base64: &str) -> Value {
    json!({"event": {"audioInput": {"promptName": prompt, "contentName": content, "content": base64}}})
}

pub fn tool_result(prompt: &str, content: &str, tool_use: &str, result: &str) -> [Value; 3] {
    [
        json!({"event": {"contentStart": {
            "promptName": prompt, "contentName": content, "interactive": false,
            "type": "TOOL", "role": "TOOL",
            "toolResultInputConfiguration": {
                "toolUseId": tool_use, "type": "TEXT",
                "textInputConfiguration": {"mediaType": "text/plain"},
            },
        }}}),
        json!({"event": {"toolResult": {"promptName": prompt, "contentName": content, "content": result}}}),
        content_end(prompt, content),
    ]
}

pub fn content_end(prompt: &str, content: &str) -> Value {
    json!({"event": {"contentEnd": {"promptName": prompt, "contentName": content}}})
}

/// What closes a session whose audio block is `audio`.
pub fn close(prompt: &str, audio: &str) -> [Value; 3] {
    [
        content_end(prompt, audio),
        json!({"event": {"promptEnd": {"promptName": prompt}}}),
        json!({"event": {"sessionEnd": {}}}),
    ]
}

/// A tool's result as Sonic takes it: a JSON object, stringified.
pub fn result_json(content: &str) -> String {
    json!({"result": content}).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_s_schema_goes_as_a_json_string() {
        let tool = Tool {
            name: "send".into(),
            description: "d".into(),
            input_schema: json!({"type": "object", "properties": {}}),
        };
        let start = prompt_start("p", "matthew", &[tool]);
        let spec = &start["event"]["promptStart"]["toolConfiguration"]["tools"][0]["toolSpec"];
        assert_eq!(
            spec["inputSchema"]["json"],
            r#"{"properties":{},"type":"object"}"#
        );
        assert_eq!(
            start["event"]["promptStart"]["audioOutputConfiguration"]["voiceId"],
            "matthew"
        );
    }
}
