//! One connection to Amazon Nova Sonic: `InvokeModelWithBidirectionalStream`
//! on Bedrock Runtime, an HTTP/2 POST whose body and response both stay
//! open, each carrying AWS event-stream messages. The request is signed
//! with SigV4 as the AWS SDKs sign it (an empty payload's digest), and each
//! event going up is signed in turn, chained to the request's signature.
//! Each connection lasts at most eight minutes; the session opens the next.
use crate::eventstream::{self, Decoder, Signer};
use crate::log::note;
use agent_client::aws::{Aws, Keys};
use base64::Engine;
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::Value;
use std::sync::Arc;
use std::time::SystemTime;
use tokio::sync::mpsc;

/// The regions Nova Sonic runs in: in-region only, no inference profiles.
pub const REGIONS: [&str; 4] = ["us-east-1", "us-west-2", "eu-north-1", "ap-northeast-1"];

/// Why a connection failed or ended, as a code the window knows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub code: &'static str,
    pub detail: String,
}

impl Failure {
    pub fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Failure {
            code,
            detail: detail.into(),
        }
    }
}

/// What comes down a connection.
#[derive(Debug)]
pub enum Down {
    /// One output event, its JSON as Sonic wrote it (`{"event": {...}}`).
    Event(Value),
    Failed(Failure),
    /// The response ended without a word.
    Closed,
}

/// Where connections go: Bedrock Runtime in one region, or a stand-in.
pub struct Endpoint {
    pub base: url::Url,
    pub http: reqwest::Client,
    pub aws: Arc<Aws>,
}

/// An HTTP client for connections: HTTP/2 only, no redirects (a signature
/// is for one host and path), pooling idle HTTP/2 connections with PING
/// keepalives so renewals and agent switches reuse warm TLS+H2 state.
pub fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .http2_prior_knowledge()
        .http2_keep_alive_interval(std::time::Duration::from_secs(30))
        .http2_keep_alive_timeout(std::time::Duration::from_secs(10))
        .http2_keep_alive_while_idle(true)
        .pool_idle_timeout(std::time::Duration::from_secs(90))
        .pool_max_idle_per_host(4)
        .tcp_nodelay(true)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())
}

impl Endpoint {
    pub fn bedrock(region: &str, aws: Arc<Aws>) -> Result<Endpoint, String> {
        let base = url::Url::parse(&format!("https://bedrock-runtime.{region}.amazonaws.com"))
            .map_err(|e| e.to_string())?;
        Ok(Endpoint {
            base,
            http: client()?,
            aws,
        })
    }

    /// Opens a connection to `model`, `setup` its first events. It is open
    /// once the response's headers came back with 200; events sent before
    /// then wait in order. The setup goes up before then: Bedrock may hold
    /// its answer until the session is started.
    pub async fn open(
        &self,
        model: &str,
        setup: &[Value],
        prefetched: Option<tokio::sync::oneshot::Receiver<agent_client::aws::Result<()>>>,
    ) -> Result<Connection, Failure> {
        // Mic permission can take longer than the lifetime of the keys.
        // Keep the prefetch error, but always sign with the current keys.
        if let Some(rx) = prefetched
            && let Ok(Err(e)) = rx.await
        {
            return Err(Failure::new("no_credentials", e.detail.unwrap_or(e.code)));
        }
        let keys = self
            .aws
            .current()
            .await
            .map_err(|e| Failure::new("no_credentials", e.detail.unwrap_or(e.code)))?;
        let mut url = self.base.clone();
        url.set_path(&format!(
            "/model/{}/invoke-with-bidirectional-stream",
            path_label(model)
        ));
        let empty = agent_client::aws::digest(b"");
        let (headers, seed) = self
            .aws
            .sign_seeded(&keys, "POST", &url, SystemTime::now(), &empty);
        let (body_tx, body_rx) = mpsc::channel::<Bytes>(64);
        let body = futures_util::stream::unfold(body_rx, |mut rx| async move {
            rx.recv()
                .await
                .map(|bytes| (Ok::<_, std::io::Error>(bytes), rx))
        });
        let mut request = self
            .http
            .post(url)
            .header("content-type", "application/vnd.amazon.eventstream")
            .header("accept", "application/vnd.amazon.eventstream")
            .body(reqwest::Body::wrap_stream(body));
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let (up_tx, up_rx) = mpsc::unbounded_channel();
        let up = tokio::spawn(send_up(
            up_rx,
            body_tx,
            Arc::clone(&self.aws),
            keys,
            Signer::new(seed),
        ));
        for event in setup {
            let _ = up_tx.send(Up::Event(serde_json::to_vec(event).unwrap_or_default()));
        }
        let response = request
            .send()
            .await
            .map_err(|e| Failure::new("network", e.to_string()))?;
        if !response.status().is_success() {
            return Err(refused(response).await);
        }
        let (down_tx, down_rx) = mpsc::unbounded_channel();
        let down = tokio::spawn(read_down(response, down_tx));
        Ok(Connection {
            up: up_tx,
            down: down_rx,
            tasks: [up, down],
        })
    }
}

/// A model id as a path label: percent-encoded as the SDKs encode one
/// (`:` and all), so SigV4's double encoding matches theirs.
fn path_label(model: &str) -> String {
    let mut out = String::with_capacity(model.len());
    for byte in model.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Why Bedrock refused the request, by the error type it names
/// (`x-amzn-errortype`), never by its words; its words, its `message`,
/// are the detail.
async fn refused(response: reqwest::Response) -> Failure {
    let status = response.status();
    let kind = (response.headers().get("x-amzn-errortype"))
        .and_then(|value| value.to_str().ok())
        .map(|value| value.split(':').next().unwrap_or(value).to_owned())
        .unwrap_or_default();
    let code = match kind.as_str() {
        "AccessDeniedException"
        | "UnrecognizedClientException"
        | "InvalidSignatureException"
        | "ExpiredTokenException" => "access_denied",
        "ValidationException" => "refused",
        "ResourceNotFoundException" | "ModelNotReadyException" => "model_unavailable",
        "ThrottlingException" | "ServiceQuotaExceededException" => "throttled",
        _ => match status.as_u16() {
            401 | 403 => "access_denied",
            404 => "model_unavailable",
            429 => "throttled",
            _ => "network",
        },
    };
    let body = response.bytes().await.unwrap_or_default();
    let detail = match (message(&body), kind.is_empty()) {
        (Some(message), _) => message,
        (None, true) => format!("Bedrock answered {status}"),
        (None, false) => format!("Bedrock answered {status} ({kind})"),
    };
    note!("Bedrock refused the connection: {status} {kind}: {detail}");
    Failure::new(code, detail)
}

/// The `message` an AWS error's JSON body or exception carries.
pub(crate) fn message(body: &[u8]) -> Option<String> {
    let body: Value = serde_json::from_slice(body).ok()?;
    let message = (body.get("message").or_else(|| body.get("Message")))?.as_str()?;
    Some(message.trim().to_owned()).filter(|message| !message.is_empty())
}

/// What goes up a connection.
enum Up {
    Event(Vec<u8>),
    End,
}

async fn send_up(
    mut rx: mpsc::UnboundedReceiver<Up>,
    body: mpsc::Sender<Bytes>,
    aws: Arc<Aws>,
    keys: Arc<Keys>,
    mut signer: Signer,
) {
    while let Some(up) = rx.recv().await {
        let (inner, last) = match up {
            Up::Event(json) => (Some(eventstream::chunk(&json).encode()), false),
            Up::End => (None, true),
        };
        let signed = signer.wrap(&aws, &keys, SystemTime::now(), inner.as_deref());
        if body.send(Bytes::from(signed)).await.is_err() || last {
            return;
        }
    }
}

async fn read_down(response: reqwest::Response, tx: mpsc::UnboundedSender<Down>) {
    let mut stream = response.bytes_stream();
    let mut decoder = Decoder::default();
    loop {
        let bytes = match stream.next().await {
            Some(Ok(bytes)) => bytes,
            Some(Err(e)) => {
                let _ = tx.send(Down::Failed(Failure::new("network", e.to_string())));
                return;
            }
            None => {
                let _ = tx.send(Down::Closed);
                return;
            }
        };
        decoder.push(&bytes);
        loop {
            let message = match decoder.next() {
                Ok(Some(message)) => message,
                Ok(None) => break,
                Err(broken) => {
                    note!("Sonic sent a {broken:?} event-stream message");
                    let failure = Failure::new("unreadable", format!("a {broken:?} message"));
                    let _ = tx.send(Down::Failed(failure));
                    return;
                }
            };
            let down = match message.text(":message-type") {
                Some("event") if message.text(":event-type") == Some("chunk") => {
                    match event_of(&message.payload) {
                        Some(event) => Down::Event(event),
                        None => {
                            let event = String::from_utf8_lossy(&message.payload);
                            note!("Sonic sent an event that can't be read: {event}");
                            Down::Failed(Failure::new("unreadable", "an event that can't be read"))
                        }
                    }
                }
                Some("event") => continue,
                Some("exception") | Some("error") => Down::Failed(exception(&message)),
                _ => continue,
            };
            let failed = matches!(down, Down::Failed(_));
            if tx.send(down).is_err() || failed {
                return;
            }
        }
    }
}

/// An event's JSON out of its `{"bytes": base64}` chunk.
fn event_of(payload: &[u8]) -> Option<Value> {
    let chunk: Value = serde_json::from_slice(payload).ok()?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(chunk.get("bytes")?.as_str()?)
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// A failure the stream named, by its exception type; its `message`,
/// Sonic's own words, is the detail. Sonic refuses what it was sent with
/// `validationException`, as when no audio reached it for 55 seconds.
fn exception(message: &eventstream::Message) -> Failure {
    let kind = (message.text(":exception-type"))
        .or_else(|| message.text(":error-code"))
        .unwrap_or("unknown");
    let code = match kind {
        "throttlingException" | "serviceQuotaExceededException" => "throttled",
        "validationException" => "refused",
        "accessDeniedException" => "access_denied",
        _ => "failed",
    };
    let said = self::message(&message.payload).unwrap_or_else(|| kind.to_owned());
    note!("Sonic ended the stream: {kind}: {said}");
    Failure::new(code, said)
}

/// An open connection.
pub struct Connection {
    up: mpsc::UnboundedSender<Up>,
    pub down: mpsc::UnboundedReceiver<Down>,
    tasks: [tokio::task::JoinHandle<()>; 2],
}

impl Connection {
    pub fn send(&self, event: &Value) {
        let _ = self
            .up
            .send(Up::Event(serde_json::to_vec(event).unwrap_or_default()));
    }

    /// Ends the stream going up; what comes down still comes until Sonic
    /// ends it.
    pub fn end(&self) {
        let _ = self.up.send(Up::End);
    }

    /// Waits, at most `within`, for an ended stream's last events to go up
    /// and for Sonic to end its side.
    pub async fn finish(&mut self, within: std::time::Duration) {
        let _ = tokio::time::timeout(within, async {
            let _ = (&mut self.tasks[0]).await;
            while let Some(Down::Event(_)) = self.down.recv().await {}
        })
        .await;
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_model_id_is_encoded_as_a_path_label() {
        assert_eq!(path_label("amazon.nova-2-5-sonic"), "amazon.nova-2-5-sonic");
        assert_eq!(
            path_label("amazon.nova-sonic-v1:0"),
            "amazon.nova-sonic-v1%3A0"
        );
    }

    #[test]
    fn a_chunk_s_event_is_its_base64_json() {
        let event = event_of(br#"{"bytes":"eyJldmVudCI6e319"}"#).unwrap();
        assert_eq!(event, serde_json::json!({"event": {}}));
        assert_eq!(event_of(b"{}"), None);
    }
}
