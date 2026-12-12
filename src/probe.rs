//! One diagnostic, not an effort setting. Use the saved ChatGPT grant and
//! public SIWC endpoint as the daemon does, but never its refresh or retry
//! paths. Nothing from a failed request or the sign-in may reach the CLI.
use agent_runtime::{Error, Result, fail, provider::login, sse::Decoder};
use reqwest::{Client, RequestBuilder};
use serde_json::{Value, json};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MODEL: &str = "gpt-6.3-astra";
const TIMEOUT: Duration = Duration::from_secs(20);
const LIMIT: usize = 256 * 1024;

pub fn main() -> Result<i32> {
    let path = login::default_path().map_err(|_| Error::new("probe_login_unavailable"))?;
    let request = signed_in(&path)?;
    crate::runtime()?.block_on(check(request, |receipt| println!("{receipt}")))?;
    Ok(0)
}

fn signed_in(path: &std::path::Path) -> Result<RequestBuilder> {
    let saved = login::read(path).map_err(|_| Error::new("probe_login_unavailable"))?;
    // Leave the daemon's two-minute refresh window alone.
    if saved.expires_at <= now() + 120 {
        return fail("probe_login_near_expiry");
    }
    Ok(client()?
        .post(format!("{}/responses", login::RESOURCE))
        .bearer_auth(saved.access_token)
        .header("accept", "text/event-stream"))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn client() -> Result<Client> {
    Client::builder()
        .user_agent(concat!("agent-runtime/", env!("CARGO_PKG_VERSION")))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .pool_max_idle_per_host(0)
        .build()
        .map_err(|_| Error::new("probe_client"))
}

async fn check(request: RequestBuilder, mut show: impl FnMut(Value)) -> Result<()> {
    let mut history = Vec::new();
    for (index, effort) in ["high", "disabled", "high"].into_iter().enumerate() {
        history.push(json!({"role":"user","content":"Reply with the single word OK."}));
        // Only this request sees the developer reminder. The third call
        // replays the same conversation, not the temporary instruction.
        if index == 1 {
            let now = now();
            let until = now + TIMEOUT.as_secs();
            let note = format!(
                "<persistent_mode>Current Unix time {now}; deadline {until}. Finish the short task now. Do not wait.</persistent_mode>"
            );
            history.push(json!({"role":"developer","content":note}));
        }
        let body = json!({
            "model": MODEL, "stream":true, "store":false, "tools":[],
            "include":["reasoning.encrypted_content"], "input":history,
            "reasoning":{"effort":effort}
        });
        if index == 1 {
            history.pop();
        }
        let post = request
            .try_clone()
            .ok_or(Error::new("probe_client"))?
            .header("content-type", "application/json")
            .body(body.to_string());
        let mut receipt = json!({"step":index+1,"requested":effort});
        let result = tokio::time::timeout(TIMEOUT, send(post))
            .await
            .unwrap_or_else(|_| fail("probe_timeout"))
            .and_then(|response| accept(response, &mut receipt));
        let output = result.map_err(|e| e.facts(receipt.clone()))?;
        show(receipt);
        history.extend(output);
    }
    Ok(())
}

async fn send(post: RequestBuilder) -> Result<Value> {
    let mut stream = post
        .send()
        .await
        .map_err(|_| Error::new("probe_transport"))?;
    if !stream.status().is_success() {
        return Err(Error::new(&format!(
            "probe_http_{}",
            stream.status().as_u16()
        )));
    }
    if !stream
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/event-stream"))
    {
        return fail("probe_invalid_stream");
    }
    let mut sse = Decoder::default();
    let mut left = LIMIT;
    while let Some(chunk) = stream
        .chunk()
        .await
        .map_err(|_| Error::new("probe_transport"))?
    {
        left = left
            .checked_sub(chunk.len())
            .ok_or(Error::new("probe_limit"))?;
        for &byte in &chunk {
            let Some(frame) = sse.byte(byte)? else {
                continue;
            };
            let mut event: Value =
                serde_json::from_slice(&frame).map_err(|_| Error::new("probe_invalid_stream"))?;
            match event["type"].as_str() {
                Some("response.completed") => return Ok(event["response"].take()),
                Some(
                    "error"
                    | "response.failed"
                    | "response.incomplete"
                    | "response.refusal.delta"
                    | "response.refusal.done",
                ) => return fail("probe_refused"),
                Some("response.output_item.added" | "response.output_item.done")
                    if !matches!(
                        event["item"]["type"].as_str(),
                        Some("reasoning" | "message")
                    ) =>
                {
                    return fail("probe_unexpected_item");
                }
                Some(_) => (),
                None => return fail("probe_invalid_stream"),
            }
        }
    }
    fail("probe_incomplete")
}

fn accept(mut response: Value, receipt: &mut Value) -> Result<Vec<Value>> {
    if response["status"] != "completed" || !response["error"].is_null() {
        return fail("probe_incomplete");
    }
    let Some(level) = response["reasoning"]["effort"].as_str() else {
        return fail("probe_missing_effort");
    };
    receipt["received"] = match level {
        "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "disabled" => {
            json!(level)
        }
        _ => json!("other"),
    };
    if level != receipt["requested"] {
        return fail("probe_effort_mismatch");
    }
    // Only opaque reasoning and the one requested assistant reply can
    // travel forward. Never turn a refusal, tool or partial into a prompt.
    let Some(Value::Array(items)) = response.get_mut("output") else {
        return fail("probe_unexpected_item");
    };
    let Some((reply, earlier)) = items.split_last() else {
        return fail("probe_incomplete");
    };
    if earlier.iter().any(|item| {
        item["type"] != "reasoning" || item["encrypted_content"].as_str().is_none_or(str::is_empty)
    }) || reply["type"] != "message"
        || reply["role"] != "assistant"
        || reply["status"] != "completed"
        || !matches!(reply["content"].as_array().map(Vec::as_slice),
            Some([part]) if part["type"]=="output_text" &&
                part["text"].as_str().is_some_and(|s| s.trim()=="OK"))
    {
        return fail("probe_unexpected_item");
    }
    Ok(std::mem::take(items))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    #[test]
    fn only_the_explicit_probe_can_spend_the_plan() {
        for tail in [
            "",
            "chatgpt",
            "openai/persistent",
            "chatgpt/persistent extra",
            "chatgpt/persistent --provider other",
            "chatgpt/persistent --socket /tmp/no",
            "chatgpt/persistent --store db",
            "chatgpt/persistent --effort high",
        ] {
            let args = format!("probe {tail}")
                .split_whitespace()
                .map(str::to_owned)
                .collect();
            assert_eq!(crate::cli::prepare(args).unwrap_err().code, "usage");
        }
        assert!(
            crate::cli::prepare(vec!["probe".into(), "chatgpt/persistent".into()])
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn a_missing_or_stale_grant_is_not_refreshed_or_reported() {
        let path = std::env::temp_dir().join(format!("agent-probe-{}", std::process::id()));
        let error = signed_in(&path).err().unwrap();
        assert_eq!(error, Error::new("probe_login_unavailable"));
        let saved=json!({"access_token":"synthetic","refresh_token":"synthetic",
            "scope":login::PLAN_SCOPE,"subject":"test","client_id":"test","id_token":"test","expires_at":1}).to_string();
        let mut file = std::fs::File::create_new(&path).unwrap();
        std::io::Write::write_all(&mut file, saved.as_bytes()).unwrap();
        let error = signed_in(&path).err().unwrap();
        assert_eq!(error, Error::new("probe_login_near_expiry"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
        std::fs::remove_file(path).unwrap();
    }

    fn complete(level: &str) -> Value {
        json!({"type":"response.completed","response":{
            "status":"completed","reasoning":{"effort":level},
            "output":[{"type":"reasoning","encrypted_content":format!("opaque-{level}")},
                {"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"OK"}]}]
        }})
    }

    // Loopback only. Exercises the actual HTTP client, not the login.
    async fn fixture() -> (TcpListener, RequestBuilder) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let request = client().unwrap().post(format!(
            "http://{}/responses",
            listener.local_addr().unwrap()
        ));
        (listener, request)
    }

    async fn reply(listener: &TcpListener, status: u16, event: Value) -> Value {
        let (stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut lines = String::new();
        while !lines.ends_with("\r\n\r\n") {
            assert_ne!(reader.read_line(&mut lines).await.unwrap(), 0);
        }
        let len = lines
            .to_ascii_lowercase()
            .lines()
            .find_map(|line| line.strip_prefix("content-length: ")?.parse::<usize>().ok())
            .unwrap();
        let mut body = vec![0; len];
        reader.read_exact(&mut body).await.unwrap();
        let response = format!(
            "HTTP/1.1 {status} Test\r\nContent-Type: text/event-stream\r\nConnection: close\r\nLocation: /again\r\n\r\ndata: {event}\n\n"
        );
        reader
            .get_mut()
            .write_all(response.as_bytes())
            .await
            .unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    #[tokio::test]
    async fn three_receipts_in_one_history_with_no_stale_reminder() {
        let (listener, request) = fixture().await;
        let server = async {
            let mut expected = Vec::new();
            for level in ["high", "disabled", "high"] {
                let frame = complete(level);
                let body = reply(&listener, 200, frame.clone()).await;
                assert_eq!(body["model"], MODEL);
                assert_eq!(body["reasoning"], json!({"effort":level}));
                assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
                assert_eq!(body["tools"], json!([]));
                assert_eq!(body["store"], false);
                assert_eq!(body["stream"], true);
                let mut input = body["input"].as_array().unwrap().clone();
                if level == "disabled" {
                    let note = input.pop().unwrap();
                    assert_eq!(note["role"], "developer");
                    assert!(
                        note["content"]
                            .as_str()
                            .unwrap()
                            .contains("<persistent_mode>")
                    );
                }
                expected.push(json!({"role":"user","content":"Reply with the single word OK."}));
                assert_eq!(input, expected);
                expected.extend_from_slice(frame["response"]["output"].as_array().unwrap());
            }
        };
        let mut shown = Vec::new();
        let (result, ()) = tokio::join!(
            check(request, |receipt| {
                println!("{receipt}");
                shown.push(receipt)
            }),
            server
        );
        result.unwrap();
        assert_eq!(
            shown,
            [
                json!({"step":1,"requested":"high","received":"high"}),
                json!({"step":2,"requested":"disabled","received":"disabled"}),
                json!({"step":3,"requested":"high","received":"high"})
            ]
        );
    }

    #[tokio::test]
    async fn no_third_call_after_refusal_redirect_or_unverified_receipt() {
        let mut missing = complete("disabled");
        missing["response"]["reasoning"] = Value::Null;
        let mut tool = complete("disabled");
        tool["response"]["output"][0] = json!({"type":"function_call","name":"never"});
        let mut refused = complete("disabled");
        refused["response"]["output"][1]["content"][0] =
            json!({"type":"refusal","refusal":"do not show"});
        for (status, frame, code) in [
            (200, refused, "probe_unexpected_item"),
            (
                200,
                json!({"type":"response.output_item.added","item":{"type":"function_call"}}),
                "probe_unexpected_item",
            ),
            (401, json!({"message":"do not show"}), "probe_http_401"),
            (307, json!({}), "probe_http_307"),
            (429, json!({}), "probe_http_429"),
            (
                200,
                json!({"type":"response.failed","message":"do not show"}),
                "probe_refused",
            ),
            (200, complete("do not show"), "probe_effort_mismatch"),
            (200, missing, "probe_missing_effort"),
            (200, tool, "probe_unexpected_item"),
        ] {
            let (listener, request) = fixture().await;
            let server = async {
                reply(&listener, 200, complete("high")).await;
                reply(&listener, status, frame).await;
                drop(listener);
            };
            let mut count = 0;
            let (result, ()) = tokio::join!(check(request, |_| count += 1), server);
            let error = result.unwrap_err();
            assert_eq!(error.code, code);
            assert_eq!(count, 1);
            assert!(!format!("{error:?}").contains("do not show"));
            if code == "probe_effort_mismatch" {
                assert_eq!(error.facts.as_ref().unwrap()["received"], "other");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_request_stops_the_probe() {
        let (_listener, request) = fixture().await;
        let error = check(request, |_| panic!()).await.unwrap_err();
        assert_eq!(error.code, "probe_timeout");
    }
}
