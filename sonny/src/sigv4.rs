//! MCP servers over HTTP: rmcp's own streamable-HTTP client over reqwest,
//! with what Sonny adds to a request just before it goes. A request of the
//! events extension names its event in the `Mcp-Name` header, as the
//! extension asks, which rmcp does only for methods of its own. For servers
//! behind AWS IAM (`sigv4` and `region` in a server's config), each request
//! is signed with AWS Signature Version 4, as AWS's MCP proxy
//! (mcp-proxy-for-aws) signs its own. The body's SHA-256 is signed, which
//! API Gateway's IAM auth requires and every service takes. Keys come from
//! the AWS chain, or the one profile a server's `profile` names, through
//! the runtime's own signer ([`agent_client::aws`]),
//! are held in memory only, and are re-resolved before they expire. Tools
//! and the events extension both travel this way, being requests to the
//! same server.
use agent_client::aws::{self, Aws};
use agent_client::config::Sigv4;
use reqwest::header::{HeaderName, HeaderValue};
use rmcp::model::{ClientJsonRpcMessage, ClientRequest};
use rmcp::transport::streamable_http_client::{
    SseError, StreamableHttpClient, StreamableHttpError, StreamableHttpPostResponse,
    StreamableHttpResponseLimits,
};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

type Failed = StreamableHttpError<reqwest::Error>;

/// rmcp's reqwest client, naming each event request's event, with a
/// signer before it for a server behind AWS IAM.
#[derive(Clone)]
pub struct Http {
    http: reqwest::Client,
    aws: Option<Arc<Aws>>,
}

impl Http {
    pub fn new(sigv4: Option<&Sigv4>) -> Result<Http, String> {
        // Pool idle keep-alive connections with TCP_NODELAY so MCP calls and
        // event polls reuse TCP/TLS handshakes without hitting Linux Nagle +
        // Delayed ACK stalls. Signed requests forbid redirects: a signature
        // is for one host and path, and its session token goes nowhere else.
        let redirect = match sigv4 {
            Some(_) => reqwest::redirect::Policy::none(),
            None => same_origin(),
        };
        let http = reqwest::Client::builder()
            .pool_max_idle_per_host(4)
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_nodelay(true)
            .redirect(redirect)
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Http {
            http,
            aws: sigv4.map(signer),
        })
    }

    /// Sign a request of `method` to `uri` whose body is `body`, when it is
    /// signed, adding the headers that carry the signature to `headers`.
    async fn sign(
        &self,
        method: &str,
        uri: &str,
        body: &[u8],
        headers: &mut HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), Failed> {
        let Some(aws) = &self.aws else {
            return Ok(());
        };
        let refused = |why: String| StreamableHttpError::Io(std::io::Error::other(why));
        let url = url::Url::parse(uri).map_err(|e| refused(format!("{uri}: {e}")))?;
        let keys = aws.current().await.map_err(|e| refused(e.to_string()))?;
        let payload = aws::digest(body);
        for (name, value) in aws.sign(&keys, method, &url, SystemTime::now(), &payload) {
            let mut value = HeaderValue::from_str(&value)
                .map_err(|_| refused(format!("{name} is not a header value")))?;
            // Kept out of any debug print of the request.
            value.set_sensitive(matches!(name, "authorization" | "x-amz-security-token"));
            headers.insert(HeaderName::from_static(name), value);
        }
        Ok(())
    }
}

/// The redirects rmcp's own client follows: a 307 or 308 to the same
/// origin, which keep the body, ten at most.
fn same_origin() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let kept = matches!(attempt.status().as_u16(), 307 | 308);
        let same = (attempt.previous().first())
            .is_some_and(|first| first.origin() == attempt.url().origin());
        match (kept && same, attempt.previous().len() > 10) {
            (false, _) => attempt.stop(),
            (true, true) => attempt.error("more than 10 redirects"),
            (true, false) => attempt.follow(),
        }
    })
}

/// The `Mcp-Name` header a request of the events extension carries: the
/// name of its event, in the extension's Base64 form when it is not plain
/// ASCII a header holds as it is.
fn named(message: &ClientJsonRpcMessage) -> Option<HeaderValue> {
    let ClientJsonRpcMessage::Request(request) = message else {
        return None;
    };
    let ClientRequest::CustomRequest(custom) = &request.request else {
        return None;
    };
    if !custom.method.starts_with("events/") {
        return None;
    }
    let name = custom.params.as_ref()?["name"].as_str()?;
    let plain = name.bytes().all(|byte| (b' '..=b'~').contains(&byte))
        && name.trim_matches([' ', '\t']) == name
        && !name.starts_with("=?base64?");
    let value = match plain {
        true => name.to_owned(),
        false => {
            use base64::Engine;
            let encoded = base64::engine::general_purpose::STANDARD.encode(name);
            format!("=?base64?{encoded}?=")
        }
    };
    HeaderValue::from_str(&value).ok()
}

/// One signer for each service, region, profile and kept AWS variables in
/// this process, so a server connected again, or several signed for the same,
/// reuse the keys the AWS CLI gave rather than ask it again. The AWS
/// variables in ~/.agent/keys/env (where setup keeps `AWS_PROFILE`) stand
/// over Sonny's environment, as they do for the daemon it starts and for
/// a bearer token's variable; kept anew there, they make a new signer.
fn signer(sigv4: &Sigv4) -> Arc<Aws> {
    type Signers = BTreeMap<(String, String, Option<String>, Vec<(String, String)>), Arc<Aws>>;
    static SIGNERS: Mutex<Signers> = Mutex::new(BTreeMap::new());
    let kept: Vec<(String, String)> = agent_client::env_file::path()
        .and_then(|file| agent_client::env_file::read(&file).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|(name, _)| name.starts_with("AWS_"))
        .collect();
    let mut signers = SIGNERS.lock().unwrap_or_else(|e| e.into_inner());
    let signer = signers
        .entry((
            sigv4.service.clone(),
            sigv4.region.clone(),
            sigv4.profile.clone(),
            kept,
        ))
        .or_insert_with_key(|(service, region, profile, kept)| {
            Arc::new(Aws::new(
                region.clone(),
                service,
                profile.as_deref(),
                None,
                kept.clone(),
            ))
        });
    Arc::clone(signer)
}

impl StreamableHttpClient for Http {
    type Error = reqwest::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, Failed> {
        self.post_message_with_response_limits(
            uri,
            message,
            session_id,
            auth_header,
            custom_headers,
            StreamableHttpResponseLimits::default(),
        )
        .await
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<StreamableHttpPostResponse, Failed> {
        let mut limits = StreamableHttpResponseLimits::default();
        limits.max_sse_event_size = max_sse_event_size;
        self.post_message_with_response_limits(
            uri,
            message,
            session_id,
            auth_header,
            custom_headers,
            limits,
        )
        .await
    }

    async fn post_message_with_response_limits(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        mut custom_headers: HashMap<HeaderName, HeaderValue>,
        limits: StreamableHttpResponseLimits,
    ) -> Result<StreamableHttpPostResponse, Failed> {
        if let Some(name) = named(&message) {
            custom_headers.insert(HeaderName::from_static("mcp-name"), name);
        }
        if self.aws.is_some() {
            // The bytes reqwest sends for it: its `json` is serde_json's to_vec.
            let body = serde_json::to_vec(&message)?;
            self.sign("POST", &uri, &body, &mut custom_headers).await?;
        }
        self.http
            .post_message_with_response_limits(
                uri,
                message,
                session_id,
                auth_header,
                custom_headers,
                limits,
            )
            .await
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_header: Option<String>,
        mut custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), Failed> {
        self.sign("DELETE", &uri, b"", &mut custom_headers).await?;
        self.http
            .delete_session(uri, session_id, auth_header, custom_headers)
            .await
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<futures_core::stream::BoxStream<'static, Result<sse_stream::Sse, SseError>>, Failed>
    {
        self.get_stream_with_max_sse_event_size(
            uri,
            session_id,
            last_event_id,
            auth_header,
            custom_headers,
            StreamableHttpResponseLimits::default().max_sse_event_size,
        )
        .await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        mut custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<futures_core::stream::BoxStream<'static, Result<sse_stream::Sse, SseError>>, Failed>
    {
        self.sign("GET", &uri, b"", &mut custom_headers).await?;
        self.http
            .get_stream_with_max_sse_event_size(
                uri,
                session_id,
                last_event_id,
                auth_header,
                custom_headers,
                max_sse_event_size,
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::{CustomRequest, RequestId};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    fn asking(method: &str, params: serde_json::Value) -> ClientJsonRpcMessage {
        let request = CustomRequest::new(method, Some(params));
        ClientJsonRpcMessage::request(ClientRequest::CustomRequest(request), RequestId::Number(1))
    }

    #[test]
    fn an_event_request_names_its_event_in_base64_when_a_header_cannot_hold_it() {
        let name = |method, params| named(&asking(method, params));
        assert_eq!(
            name("events/poll", json!({"name": "ci.failed"})).unwrap(),
            "ci.failed"
        );
        assert_eq!(
            name("events/stream", json!({"name": "café"})).unwrap(),
            "=?base64?Y2Fmw6k=?="
        );
        assert_eq!(
            name("events/poll", json!({"name": " padded"})).unwrap(),
            "=?base64?IHBhZGRlZA==?="
        );
        assert!(name("events/list", json!({})).is_none());
        assert!(name("tools/call", json!({"name": "echo"})).is_none());
    }

    #[tokio::test]
    async fn an_http_client_reuses_its_connection_across_requests() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&accepted);
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                seen.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut reader = BufReader::new(read);
                    loop {
                        let mut content_length = 0usize;
                        let mut line = String::new();
                        match reader.read_line(&mut line).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {}
                        }
                        loop {
                            line.clear();
                            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                                return;
                            }
                            if line == "\r\n" || line == "\n" {
                                break;
                            }
                            if let Some((k, v)) = line.split_once(':')
                                && k.eq_ignore_ascii_case("content-length")
                            {
                                content_length = v.trim().parse().unwrap_or(0);
                            }
                        }
                        let mut body = vec![0u8; content_length];
                        if reader.read_exact(&mut body).await.is_err() {
                            break;
                        }
                        let reply = b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n";
                        if write.write_all(reply).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let client = Http::new(None).unwrap();
        let uri: Arc<str> = format!("http://{addr}/mcp").into();
        for n in 0..5 {
            let reply = client
                .post_message(
                    Arc::clone(&uri),
                    asking("tools/call", json!({"n": n})),
                    None,
                    None,
                    HashMap::new(),
                )
                .await
                .unwrap();
            assert!(matches!(reply, StreamableHttpPostResponse::Accepted));
        }
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
        server.abort();
    }
}
