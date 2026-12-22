//! Responses over WebSocket. Each bot keeps one connection across its calls,
//! and the server keeps that connection's latest response in memory, so a
//! call that extends the bot's previous request sends only the new items with
//! `previous_response_id`. The store stays the only history: the cached
//! response is an optimization the runtime may lose at any time, and every
//! call that is not an exact extension sends the full input.
use super::{Delta, EVENT_BYTES, Frame, responses};
use crate::{Error, Result};
use futures_util::{SinkExt, StreamExt};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::{
    self, Message, client::IntoClientRequest, protocol::WebSocketConfig,
};

/// The server closes a connection at 60 minutes; one this old is not reused,
/// so a call never starts on a connection about to be cut.
const MAX_AGE: Duration = Duration::from_secs(55 * 60);
/// An idle bot's connection is closed after this, like an idle pooled one.
const IDLE: Duration = Duration::from_secs(60);
/// How often idle and aged connections are looked for.
const SWEEP: Duration = Duration::from_secs(5);
const CONNECT: Duration = Duration::from_secs(10);
/// Codex sends this with every socket; OpenAI's guide names no header.
const BETA: &str = "responses_websockets=2026-02-06";

trait Io: AsyncRead + AsyncWrite + Send {}
impl<T: AsyncRead + AsyncWrite + Send> Io for T {}
type Socket = WebSocketStream<Pin<Box<dyn Io>>>;

pub(super) struct Session {
    socket: Socket,
    opened: Instant,
    used: Instant,
    last: Option<Last>,
    /// The provider's count of open connections, held or checked out.
    live: Arc<AtomicUsize>,
    /// A hash of the login the upgrade carried, 0 when none: a connection is
    /// not reused once the login changes.
    pub(super) auth: u64,
}
impl Drop for Session {
    fn drop(&mut self) {
        self.live.fetch_sub(1, Ordering::Relaxed);
    }
}

/// What the server holds for this connection: the previous response, and the
/// request it answered.
struct Last {
    response: String,
    /// Digest of every request field but the input, and of the context bytes
    /// ahead of the window items.
    key: u64,
    /// Window ids the server has seen, input and output. Only armed once the
    /// caller has recorded the response's items and named their ids.
    baseline: Vec<i64>,
    armed: bool,
}

/// A request's position in its bot's history; see [`super::Chain`].
pub(super) struct Plan {
    pub previous: Option<String>,
    /// Window ids already on the server; the input is the ids after them.
    pub skip: usize,
}

pub struct Sockets {
    by_bot: Mutex<HashMap<Box<str>, Session>>,
    /// The most idle connections kept: a quarter of the open-file limit, so
    /// a large fleet's idle ones leave room for everything else.
    max_idle: usize,
    live: Arc<AtomicUsize>,
    tls: Arc<rustls::ClientConfig>,
}

impl Sockets {
    /// Idle and aged connections are closed by a task that holds only a weak
    /// reference, so it ends with the provider.
    pub fn new() -> Result<Arc<Self>> {
        let limit = crate::open_files::limit().unwrap_or(1024);
        Self::keeping((limit / 4).max(1) as usize)
    }

    fn keeping(max_idle: usize) -> Result<Arc<Self>> {
        // The upgrade is an HTTP/1.1 request; HTTP/2 would refuse it.
        let tls = super::tls_config(&[b"http/1.1"])?;
        let sockets = Arc::new(Self {
            by_bot: Mutex::new(HashMap::new()),
            max_idle,
            live: Arc::new(AtomicUsize::new(0)),
            tls: Arc::new(tls),
        });
        let weak = Arc::downgrade(&sockets);
        tokio::runtime::Handle::try_current()
            .map_err(|_| Error::new("http_client_init"))?
            .spawn(async move {
                let mut tick = tokio::time::interval(SWEEP);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tick.tick().await;
                    let Some(sockets) = weak.upgrade() else { break };
                    sockets.sweep(Instant::now());
                }
            });
        Ok(sockets)
    }

    /// Open connections, idle or in a call, for `stats`.
    pub fn open(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }

    /// Close connections idle past the bound or near the server's age limit.
    /// They are dropped after the lock is released.
    fn sweep(&self, now: Instant) {
        let mut closed = Vec::new();
        {
            let mut by_bot = self.by_bot.lock().unwrap();
            let stale: Vec<Box<str>> = by_bot
                .iter()
                .filter(|(_, session)| {
                    now.duration_since(session.used) >= IDLE
                        || now.duration_since(session.opened) >= MAX_AGE
                })
                .map(|(bot, _)| bot.clone())
                .collect();
            for bot in stale {
                closed.extend(by_bot.remove(&bot));
            }
        }
        drop(closed);
    }

    /// Close a deleted bot's connection now rather than at the next sweep.
    pub(super) fn forget(&self, bot: &str) {
        let closed = self.by_bot.lock().unwrap().remove(bot);
        drop(closed);
    }

    /// Take a bot's connection for one call, unless it is near the age limit.
    pub(super) fn take(&self, bot: &str) -> Option<Session> {
        let session = self.by_bot.lock().unwrap().remove(bot)?;
        (session.opened.elapsed() < MAX_AGE).then_some(session)
    }

    pub(super) fn put(&self, bot: &str, mut session: Session) {
        session.used = Instant::now();
        let mut by_bot = self.by_bot.lock().unwrap();
        let mut closed = by_bot.insert(bot.into(), session);
        // Past the most kept, the one idle longest closes, after the lock.
        if by_bot.len() > self.max_idle {
            let oldest = (by_bot.iter())
                .min_by_key(|(_, session)| session.used)
                .map(|(bot, _)| bot.clone());
            closed = oldest.and_then(|bot| by_bot.remove(&bot));
        }
        drop(by_bot);
        drop(closed);
    }

    /// The caller recorded the last response's items as these window ids, so
    /// the next request that extends them can send only what follows.
    pub(super) fn recorded(&self, bot: &str, ids: &[i64]) {
        let mut by_bot = self.by_bot.lock().unwrap();
        if let Some(last) = by_bot
            .get_mut(bot)
            .and_then(|session| session.last.as_mut())
            .filter(|last| !last.armed)
        {
            last.baseline.extend_from_slice(ids);
            last.armed = true;
        }
    }

    /// Open a connection. A refused upgrade carries its status and headers,
    /// so a 429's `retry-after` paces the pool as on the HTTP path.
    pub(super) async fn connect(
        &self,
        url: &reqwest::Url,
        headers: &[(&'static str, &str)],
    ) -> std::result::Result<(Session, HeaderMap), Failure> {
        self.open_socket(url, headers)
            .await
            .map_err(|error| match error {
                Opening::Refused(failure) => failure,
                Opening::Failed(error) => Failure::transport(error),
            })
    }

    async fn open_socket(
        &self,
        url: &reqwest::Url,
        headers: &[(&'static str, &str)],
    ) -> std::result::Result<(Session, HeaderMap), Opening> {
        let secure = url.scheme() == "https";
        let host = (url.host_str()).ok_or(Error::with("invalid_provider_url", "no host"))?;
        let port =
            (url.port_or_known_default()).ok_or(Error::with("invalid_provider_url", "no port"))?;
        let tcp = tokio::time::timeout(CONNECT, tokio::net::TcpStream::connect((host, port)))
            .await
            .map_err(|_| Error::new("provider_connection_timeout"))?
            .map_err(|error| Error::with("provider_connection_failed", error.kind().to_string()))?;
        let _ = tcp.set_nodelay(true);
        let io: Pin<Box<dyn Io>> = if secure {
            let name = rustls::pki_types::ServerName::try_from(host.to_owned()).map_err(|_| {
                Error::with("invalid_provider_url", "the host is no TLS server name")
            })?;
            let tls = tokio::time::timeout(
                CONNECT,
                tokio_rustls::TlsConnector::from(self.tls.clone()).connect(name, tcp),
            )
            .await
            .map_err(|_| Error::new("provider_connection_timeout"))?
            .map_err(|error| Error::with("provider_connection_tls", error.kind().to_string()))?;
            Box::pin(tls)
        } else {
            Box::pin(tcp)
        };
        let mut target = url.clone();
        let _ = target.set_scheme(if secure { "wss" } else { "ws" });
        let mut request = target
            .as_str()
            .into_client_request()
            .map_err(|_| Error::with("invalid_provider_url", "no WebSocket request can name it"))?;
        for (name, value) in headers.iter().copied().chain([("openai-beta", BETA)]) {
            request.headers_mut().insert(
                HeaderName::from_static(name),
                HeaderValue::from_str(value).map_err(|_| Error::new("invalid_provider_header"))?,
            );
        }
        let (socket, response) = tokio::time::timeout(
            CONNECT,
            tokio_tungstenite::client_async_with_config(
                request,
                io,
                Some(WebSocketConfig::default().max_message_size(Some(EVENT_BYTES))),
            ),
        )
        .await
        .map_err(|_| Error::new("provider_connection_timeout"))?
        .map_err(|error| match error {
            tungstenite::Error::Http(response) => {
                let status = response.status().as_u16();
                let quota = status == 429
                    && response.body().as_deref().is_some_and(|body| {
                        let body = String::from_utf8_lossy(body);
                        body.contains("insufficient_quota")
                            || body.contains("subscription_sharing_usage_limit_exceeded")
                    });
                Opening::Refused(Failure {
                    error: Error {
                        code: if quota {
                            "provider_quota_exhausted".into()
                        } else {
                            format!("provider_http_{status}")
                        },
                        detail: None,
                        facts: None,
                    },
                    dead: true,
                    refused: true,
                    status: (!quota).then_some(status),
                    headers: Some(Box::new(response.headers().clone())),
                })
            }
            _ => Opening::Failed(Error::new("provider_connection_handshake")),
        })?;
        let now = Instant::now();
        self.live.fetch_add(1, Ordering::Relaxed);
        Ok((
            Session {
                socket,
                opened: now,
                used: now,
                last: None,
                live: self.live.clone(),
                auth: 0,
            },
            response.headers().clone(),
        ))
    }
}

impl Session {
    /// Continue from the previous response when this request has the same
    /// fields and context head and its window extends what the server saw.
    pub(super) fn plan(&self, key: u64, ids: Option<&[i64]>) -> Plan {
        plan(self.last.as_ref(), key, ids)
    }

    /// A failed call leaves nothing to continue from, unless the provider
    /// refused it outright for another reason than a lost response: no
    /// response was made, so the connection still holds the previous one and
    /// a retry can continue from it.
    pub(super) fn failed(&mut self, failure: &Failure) {
        if !failure.refused
            || failure.dead
            || failure.error.code == "provider_previous_response_not_found"
        {
            self.last = None;
        }
    }

    /// Remember a completed response. A request without window ids (a
    /// summary over a span) leaves nothing to continue from.
    pub(super) fn completed(&mut self, response: Option<&str>, key: u64, ids: Option<&[i64]>) {
        self.last = response.zip(ids).map(|(response, ids)| Last {
            response: response.to_owned(),
            key,
            baseline: ids.to_vec(),
            armed: false,
        });
    }

    /// Send one `response.create` and read its events until the terminal one.
    /// The stall bound covers the write, since a peer that stops reading
    /// blocks it, and only the model's output renews it, as over HTTP. The
    /// startup permit is released when the first event arrives.
    pub(super) async fn exchange<F, Fut>(
        &mut self,
        text: String,
        parser: &mut responses::State,
        delta: &mut F,
        stall: Duration,
        admission: &mut Option<tokio::sync::SemaphorePermit<'_>>,
        sent: Option<&super::Sent>,
    ) -> std::result::Result<(), Failure>
    where
        F: FnMut(Delta) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        match tokio::time::timeout(stall, self.socket.send(Message::text(text))).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err(Failure::unsent(Error::new("provider_stream_failed"))),
            // Part of the request may have reached the provider.
            Err(_) => return Err(Failure::transport(Error::new("provider_stream_stalled"))),
        }
        let deadline = tokio::time::sleep(stall);
        tokio::pin!(deadline);
        // Events since the model's last output, which a stall names.
        let mut quiet = 0;
        while !parser.done() {
            let message = tokio::select! {
                message = self.socket.next() => message,
                () = &mut deadline => return Err(Failure::transport(super::stalled(stall, quiet))),
            };
            let text = match message {
                // Startup is bounded until the provider answers, as on HTTP;
                // a control frame is the connection's, not an answer.
                Some(Ok(Message::Text(text))) => {
                    admission.take();
                    text
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => continue,
                Some(Ok(Message::Binary(_))) => {
                    return Err(Failure::transport(Error::new("provider_unexpected_binary")));
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                    return Err(Failure::transport(Error::new("provider_stream_failed")));
                }
            };
            let frame = (parser.frame(text.as_bytes()))
                .map_err(|error| Failure::event(error, text.as_str()))?;
            if let Some(sent) = sent {
                sent.progress.wrote(&frame);
            }
            match frame {
                Frame::Delta(part) => delta(part).await.map_err(Failure::call)?,
                Frame::Output(..) => {}
                Frame::Quiet => {
                    quiet += 1;
                    continue;
                }
            }
            quiet = 0;
            if let Some(sent) = sent {
                sent.progress.touch();
            }
            deadline.as_mut().reset(tokio::time::Instant::now() + stall);
        }
        Ok(())
    }
}

enum Opening {
    Refused(Failure),
    Failed(Error),
}
impl From<Error> for Opening {
    fn from(error: Error) -> Self {
        Opening::Failed(error)
    }
}

/// Why a call on a socket failed, and whether the connection is still usable.
pub(super) struct Failure {
    pub error: Error,
    /// The connection is broken or closing; drop it.
    pub dead: bool,
    /// The provider refused the request before any inference.
    pub refused: bool,
    /// Status and headers an error event carried, for pacing.
    pub status: Option<u16>,
    pub headers: Option<Box<HeaderMap>>,
}
impl Failure {
    fn transport(error: Error) -> Self {
        Self {
            error,
            dead: true,
            refused: false,
            status: None,
            headers: None,
        }
    }
    /// The request could not be written, as when the provider had closed an
    /// idle connection: no inference ran, so it costs nothing.
    fn unsent(error: Error) -> Self {
        Self {
            refused: true,
            ..Self::transport(error)
        }
    }
    /// The caller's own failure, such as a closed event consumer. The
    /// response is still streaming, so the connection cannot be reused.
    fn call(error: Error) -> Self {
        Self {
            error,
            dead: true,
            refused: false,
            status: None,
            headers: None,
        }
    }
    /// A failed event. Only a terminal event (`error`, `response.failed`,
    /// `response.incomplete`) leaves the connection idle and reusable; any
    /// other failure stops reading mid-response. The socket wraps HTTP-level
    /// refusals in an `error` event with a status and headers; two codes are
    /// about the connection, not the request, and get their own error codes.
    fn event(error: Error, text: &str) -> Self {
        let value: Value = serde_json::from_str(text).unwrap_or(Value::Null);
        let mut failure = Self::call(error);
        failure.dead = !matches!(
            value["type"].as_str(),
            Some("error" | "response.failed" | "response.incomplete")
        );
        if value["type"] != "error" {
            return failure;
        }
        // An `error` event ends the request before any output. Its code is
        // nested under `error` or, as the stream parser also accepts, at the
        // top level.
        failure.refused = true;
        let code = value["error"]["code"]
            .as_str()
            .or_else(|| value["code"].as_str());
        let quota = code.is_some_and(super::quota)
            || value["error"]["type"].as_str().is_some_and(super::quota);
        if quota {
            failure.error.code = "provider_quota_exhausted".into();
            return failure;
        }
        match code {
            Some("previous_response_not_found") => {
                failure.error = Error::new("provider_previous_response_not_found");
                return failure;
            }
            // Past the window whatever status wraps it, as on HTTP.
            Some(code) if super::context_full(code) => {
                failure.error.code = super::CONTEXT_FULL.into();
                return failure;
            }
            Some("websocket_connection_limit_reached") => {
                failure.error = Error::new("provider_socket_expired");
                failure.dead = true;
                return failure;
            }
            _ => {}
        }
        failure.status = value["status"]
            .as_u64()
            .or_else(|| value["status_code"].as_u64())
            .and_then(|status| u16::try_from(status).ok());
        failure.headers = value["headers"].as_object().map(|headers| {
            Box::new(
                headers
                    .iter()
                    .filter_map(|(name, value)| {
                        let value = match value {
                            Value::String(value) => value.clone(),
                            Value::Number(value) => value.to_string(),
                            _ => return None,
                        };
                        Some((
                            HeaderName::from_bytes(name.as_bytes()).ok()?,
                            HeaderValue::from_str(&value).ok()?,
                        ))
                    })
                    .collect(),
            )
        });
        // A rate limit keeps the parser's classification, and so does a
        // policy's refusal. As on HTTP, a validation error identifying
        // the effort is final, not a generic 400 to retry with less history.
        if let Some(status) = failure.status.filter(|status| !(200..300).contains(status))
            && !matches!(
                failure.error.code.as_str(),
                "provider_rate_limited" | "provider_refusal"
            )
            && !(matches!(status, 400 | 422) && failure.error.code == "provider_effort_refused")
        {
            failure.error.code = format!("provider_http_{status}");
        }
        if let Some(headers) = failure.headers.as_deref() {
            failure.error = super::waits(failure.error, headers);
        }
        failure
    }
}

fn plan(last: Option<&Last>, key: u64, ids: Option<&[i64]>) -> Plan {
    match (last, ids) {
        (Some(last), Some(ids))
            if last.armed && last.key == key && ids.starts_with(&last.baseline) =>
        {
            Plan {
                previous: Some(last.response.clone()),
                skip: last.baseline.len(),
            }
        }
        _ => Plan {
            previous: None,
            skip: 0,
        },
    }
}

/// Digest of a request's non-input fields, the lead and the context ahead
/// of its window, and the elision floor its items were read under: moving
/// the floor rewrites items the server already holds.
pub(super) fn key(fields: &[u8], lead: &[u8], head: &[u8], elided: i64) -> u64 {
    let mut hasher = std::hash::DefaultHasher::new();
    fields.hash(&mut hasher);
    lead.hash(&mut hasher);
    head.hash(&mut hasher);
    elided.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_exact_extension_of_a_recorded_response_continues() {
        let last = |armed| {
            Some(Last {
                response: "resp_1".into(),
                key: 7,
                baseline: vec![1, 2, 3],
                armed,
            })
        };
        let continued = plan(last(true).as_ref(), 7, Some(&[1, 2, 3, 4]));
        assert_eq!(
            (continued.previous.as_deref(), continued.skip),
            (Some("resp_1"), 3)
        );
        // Not yet recorded, other fields or context head, a window that
        // dropped or rewrote an item, a request with no window, nothing held.
        for (last, key, ids) in [
            (last(false), 7, Some(&[1, 2, 3, 4][..])),
            (last(true), 8, Some(&[1, 2, 3, 4][..])),
            (last(true), 7, Some(&[2, 3, 4][..])),
            (last(true), 7, Some(&[1, 2, 9, 4][..])),
            (last(true), 7, None),
            (None, 7, Some(&[1, 2, 3, 4][..])),
        ] {
            let full = plan(last.as_ref(), key, ids);
            assert_eq!((full.previous, full.skip), (None, 0));
        }
    }

    #[test]
    fn connection_error_events_get_their_own_codes() {
        let missing = Failure::event(
            Error::new("provider_incomplete"),
            r#"{"type":"error","status":400,"error":{"code":"previous_response_not_found","message":"Previous response with id 'resp_1' not found."}}"#,
        );
        assert_eq!(missing.error.code, "provider_previous_response_not_found");
        assert!(!missing.dead);
        for top in [
            r#"{"type":"error","code":"previous_response_not_found","message":"Previous response with id 'resp_1' not found."}"#,
            r#"{"type":"error","code":"websocket_connection_limit_reached","message":"Reconnect."}"#,
        ] {
            let failure = Failure::event(Error::new("provider_incomplete"), top);
            assert_ne!(failure.error.code, "provider_incomplete", "{top}");
        }
        let expired = Failure::event(
            Error::new("provider_incomplete"),
            r#"{"type":"error","status":400,"error":{"code":"websocket_connection_limit_reached"}}"#,
        );
        assert_eq!(expired.error.code, "provider_socket_expired");
        assert!(expired.dead);
        let quota = Failure::event(
            Error::new("provider_incomplete"),
            r#"{"type":"error","status":429,"error":{"code":"insufficient_quota"}}"#,
        );
        assert_eq!(quota.error.code, "provider_quota_exhausted");
        assert!(quota.status.is_none());
        // Past the window, not the 400 that wraps it.
        let full = Failure::event(
            Error::new("provider_incomplete"),
            r#"{"type":"error","status":400,"error":{"code":"context_length_exceeded","message":"Your input exceeds the context window of this model."}}"#,
        );
        assert_eq!(full.error.code, super::super::CONTEXT_FULL);
        assert!((full.refused, full.dead) == (true, false));
        // A failure mid-response leaves events in flight on the connection.
        let midway = Failure::event(
            Error::new("output_limit"),
            r#"{"type":"response.output_text.delta","delta":"x"}"#,
        );
        assert!(midway.dead);
        let failed = Failure::event(
            Error::new("provider_incomplete"),
            r#"{"type":"response.failed","response":{"status":"failed"}}"#,
        );
        assert!(!failed.dead);
        let limited = Failure::event(
            Error::new("provider_incomplete"),
            r#"{"type":"error","status":429,"error":{"code":"other"},"headers":{"retry-after":"2","x-ratelimit-limit-requests":10}}"#,
        );
        assert_eq!(limited.error.code, "provider_http_429");
        let headers = limited.headers.unwrap();
        assert_eq!(headers["retry-after"], "2");
        assert_eq!(headers["x-ratelimit-limit-requests"], "10");
    }

    #[test]
    fn effort_refusals_are_final_with_or_without_an_http_status() {
        for text in [
            r#"{"type":"error","status":400,"error":{"param":"reasoning.effort","message":"Unsupported value: max"}}"#,
            r#"{"type":"error","status_code":422,"param":"effort","message":"Unsupported value"}"#,
            r#"{"type":"response.failed","response":{"error":{"param":"reasoning.effort","message":"Unsupported value"}}}"#,
        ] {
            let error = super::super::responses::State::default()
                .frame(text.as_bytes())
                .unwrap_err();
            assert_eq!(error.code, "provider_effort_refused");
            assert_eq!(
                Failure::event(error, text).error.code,
                "provider_effort_refused"
            );
        }
    }

    /// A policy's refusal wrapped in an error event with a status stays a
    /// refusal, as on HTTP and inside a stream.
    #[test]
    fn a_policy_refusal_keeps_its_type_over_the_status_that_wraps_it() {
        let text = r#"{"type":"error","status":400,"error":{"code":"content_policy_violation","message":"Declined."}}"#;
        let error = super::super::responses::State::default()
            .frame(text.as_bytes())
            .unwrap_err();
        let failure = Failure::event(error, text);
        assert_eq!(failure.error.code, "provider_refusal");
        assert_eq!(failure.error.facts.unwrap()["category"], "content_policy");
        assert!((failure.refused, failure.dead) == (true, false));
    }

    #[test]
    fn an_overloaded_status_closes_the_pool_as_on_http() {
        let pace = super::super::pace::Pace::default();
        let overloaded = Failure::event(
            Error::new("provider_incomplete"),
            r#"{"type":"error","status":529,"error":{"code":"overloaded"},"headers":{"retry-after":"30"}}"#,
        );
        assert_eq!(overloaded.error.code, "provider_http_529");
        super::super::limit(&pace, &overloaded, false);
        assert!(pace.snapshot().4);
    }

    #[tokio::test]
    async fn past_the_most_kept_the_one_idle_longest_closes() {
        let sockets = Sockets::keeping(2).unwrap();
        let session = || {
            let live = sockets.live.clone();
            async move {
                let (client, _server) = tokio::io::duplex(64);
                let socket = WebSocketStream::from_raw_socket(
                    Box::pin(client) as Pin<Box<dyn Io>>,
                    tungstenite::protocol::Role::Client,
                    None,
                )
                .await;
                live.fetch_add(1, Ordering::Relaxed);
                let now = Instant::now();
                Session {
                    socket,
                    opened: now,
                    used: now,
                    last: None,
                    live,
                    auth: 0,
                }
            }
        };
        // One in a call is never closed for room.
        let calling = session().await;
        sockets.put("a", session().await);
        sockets.put("b", session().await);
        let a = sockets.take("a").unwrap();
        sockets.put("a", a);
        sockets.put("c", session().await);
        assert_eq!(sockets.open(), 3);
        assert!(sockets.take("b").is_none());
        drop((sockets.take("a").unwrap(), sockets.take("c").unwrap()));
        assert_eq!(sockets.open(), 1);
        drop(calling);
        assert_eq!(sockets.open(), 0);
    }
}
