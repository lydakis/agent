//! Reading aloud through Amazon Polly: `StartSpeechSynthesisStream`, an
//! HTTP/2 POST whose body and response both stay open, each carrying AWS
//! event-stream messages, as a Nova Sonic connection does (sonic.rs). One
//! stream speaks a reading, or the part of it that fits: the words go up as
//! `TextEvent`s of at most 3,000 characters, Polly's limit, then a
//! `CloseStreamEvent`, and the speech comes down as `AudioEvent`s (16 kHz
//! PCM) until a `StreamClosedEvent`. The request is signed as the AWS SDKs
//! sign it (an empty payload's digest, the generative engine and the voice
//! in its headers), and each event in turn, chained to it.
//!
//! Polly ends a stream ten minutes after it opens, so a stream takes only
//! the pieces it can send within [`Endpoint::send_for`]; the reading goes
//! on from the next piece on a new stream.
use crate::eventstream::{Decoder, Message, Signer, Value as Header};
use crate::log::note;
use crate::sonic::Failure;
use agent_client::aws::{Aws, Keys};
use bytes::Bytes;
use futures_util::StreamExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};
use tokio::sync::mpsc;
use tokio::time::Instant;

/// The speech's rate, as Polly is asked for it.
pub const RATE: u32 = 16_000;
/// The most characters one `TextEvent` takes.
pub const PIECE_CHARS: usize = 3_000;

/// Where streams go: Polly in one region, or a stand-in.
pub struct Endpoint {
    pub base: url::Url,
    pub http: reqwest::Client,
    pub aws: Arc<Aws>,
    /// How long after it opens a stream is still sent pieces: well inside
    /// Polly's ten minutes, so the speech for the last has time to come.
    pub send_for: Duration,
}

impl Endpoint {
    pub fn new(region: &str, aws: Arc<Aws>) -> Result<Endpoint, String> {
        let base = url::Url::parse(&format!("https://polly.{region}.amazonaws.com"))
            .map_err(|e| e.to_string())?;
        Ok(Endpoint {
            base,
            http: crate::sonic::client()?,
            aws,
            send_for: Duration::from_secs(9 * 60),
        })
    }

    /// Starts a stream that speaks `pieces` in `voice`: what it says comes
    /// down [`Stream::down`]. Dropped, it ends.
    pub fn speak(self: &Arc<Self>, voice: &str, pieces: Vec<String>) -> Stream {
        let (tx, down) = mpsc::unbounded_channel();
        let endpoint = Arc::clone(self);
        let voice = voice.to_owned();
        let task = tokio::spawn(async move {
            if let Err(failure) = endpoint.stream(&voice, pieces, &tx).await {
                let _ = tx.send(Down::Failed(failure));
            }
        });
        Stream { down, task }
    }

    async fn stream(
        &self,
        voice: &str,
        pieces: Vec<String>,
        tx: &mpsc::UnboundedSender<Down>,
    ) -> Result<(), Failure> {
        let keys = (self.aws.current().await)
            .map_err(|e| Failure::new("polly_no_credentials", e.detail.unwrap_or(e.code)))?;
        let mut url = self.base.clone();
        url.set_path("/v1/synthesisStream");
        let empty = agent_client::aws::digest(b"");
        let (headers, seed) = self
            .aws
            .sign_seeded(&keys, "POST", &url, SystemTime::now(), &empty);
        // One message at a time: a piece counts as sent once the
        // connection takes it.
        let (body_tx, body_rx) = mpsc::channel::<Bytes>(1);
        let body = futures_util::stream::unfold(body_rx, |mut rx| async move {
            (rx.recv().await).map(|bytes| (Ok::<_, std::io::Error>(bytes), rx))
        });
        let mut request = (self.http.post(url))
            .header("content-type", "application/vnd.amazon.eventstream")
            .header("x-amzn-Engine", "generative")
            .header("x-amzn-OutputFormat", "pcm")
            .header("x-amzn-SampleRate", RATE.to_string())
            .header("x-amzn-VoiceId", voice)
            .body(reqwest::Body::wrap_stream(body));
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let sent = Arc::new(AtomicUsize::new(0));
        let up = Up {
            body: body_tx,
            aws: Arc::clone(&self.aws),
            keys,
            signer: Signer::new(seed),
        };
        let up = tokio::spawn(up.send(pieces, self.send_for, Arc::clone(&sent)));
        let response =
            (request.send().await).map_err(|e| Failure::new("polly_failed", e.to_string()));
        let read = match response {
            Ok(response) if response.status().is_success() => read_down(response, tx).await,
            Ok(response) => Err(refused(response).await),
            Err(failure) => Err(failure),
        };
        // Polly is done with this stream: pieces still unsent wait for the
        // next.
        up.abort();
        read?;
        let _ = tx.send(Down::Closed {
            sent: sent.load(Ordering::Acquire),
        });
        Ok(())
    }
}

/// A stream speaking: dropped, it ends.
pub struct Stream {
    pub down: mpsc::UnboundedReceiver<Down>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// What comes down a stream.
#[derive(Debug, PartialEq)]
pub enum Down {
    /// Speech, at [`RATE`].
    Audio(Vec<i16>),
    /// Polly is done: all the speech for the first `sent` pieces came.
    Closed {
        sent: usize,
    },
    Failed(Failure),
}

/// The events going up one stream, each signed in turn.
struct Up {
    body: mpsc::Sender<Bytes>,
    aws: Arc<Aws>,
    keys: Arc<Keys>,
    signer: Signer,
}

impl Up {
    /// Sends `pieces` as text, at least the first, until `send_for` is
    /// past, counting each in `sent`, then closes the stream.
    async fn send(mut self, pieces: Vec<String>, send_for: Duration, sent: Arc<AtomicUsize>) {
        let opened = Instant::now();
        for (at, piece) in pieces.iter().enumerate() {
            if at > 0 && opened.elapsed() >= send_for {
                break;
            }
            let text = serde_json::json!({"Text": piece, "TextType": "text"});
            if !self.event("TextEvent", text.to_string().into_bytes()).await {
                return;
            }
            sent.fetch_add(1, Ordering::Release);
        }
        if self.event("CloseStreamEvent", b"{}".to_vec()).await {
            self.signed(None).await;
        }
    }

    async fn event(&mut self, kind: &str, payload: Vec<u8>) -> bool {
        let message = Message {
            headers: vec![
                (":message-type".into(), Header::String("event".into())),
                (":event-type".into(), Header::String(kind.into())),
                (
                    ":content-type".into(),
                    Header::String("application/json".into()),
                ),
            ],
            payload,
        };
        self.signed(Some(&message.encode())).await
    }

    /// `inner` signed and sent; `None` sends the empty message that ends
    /// the stream.
    async fn signed(&mut self, inner: Option<&[u8]>) -> bool {
        let signed = (self.signer).wrap(&self.aws, &self.keys, SystemTime::now(), inner);
        self.body.send(Bytes::from(signed)).await.is_ok()
    }
}

/// The speech until Polly closes the stream; an exception it names fails
/// it.
async fn read_down(
    response: reqwest::Response,
    tx: &mpsc::UnboundedSender<Down>,
) -> Result<(), Failure> {
    let mut stream = response.bytes_stream();
    let mut decoder = Decoder::default();
    // A sample split between two events.
    let mut odd: Option<u8> = None;
    loop {
        match stream.next().await {
            Some(Ok(bytes)) => decoder.push(&bytes),
            Some(Err(e)) => return Err(Failure::new("polly_failed", e.to_string())),
            None => {
                let detail = "Polly's stream ended before Polly closed it";
                return Err(Failure::new("polly_failed", detail));
            }
        }
        loop {
            let message = match decoder.next() {
                Ok(Some(message)) => message,
                Ok(None) => break,
                Err(broken) => {
                    note!("Polly sent a {broken:?} event-stream message");
                    let detail = format!("Polly sent a {broken:?} message");
                    return Err(Failure::new("polly_failed", detail));
                }
            };
            match (message.text(":message-type"), message.text(":event-type")) {
                (Some("event"), Some("AudioEvent")) => {
                    let mut bytes = message.payload;
                    if let Some(first) = odd.take() {
                        bytes.insert(0, first);
                    }
                    if bytes.len() % 2 == 1 {
                        odd = bytes.pop();
                    }
                    let _ = tx.send(Down::Audio(crate::audio::from_bytes(&bytes)));
                }
                (Some("event"), Some("StreamClosedEvent")) => return Ok(()),
                (Some("exception" | "error"), _) => return Err(exception(&message)),
                _ => {}
            }
        }
    }
}

/// The code the window knows for Polly's error type `kind`, else the HTTP
/// status: by type and status alone, never by words.
fn code(kind: &str, status: u16) -> &'static str {
    match kind {
        "AccessDeniedException"
        | "UnrecognizedClientException"
        | "InvalidSignatureException"
        | "IncompleteSignatureException"
        | "MissingAuthenticationTokenException"
        | "ExpiredTokenException" => "polly_denied",
        // The voice isn't a generative one, or not in this region.
        "ValidationException" | "ResourceNotFoundException" | "ConflictException" => {
            "polly_unavailable"
        }
        "ThrottlingException" => "polly_throttled",
        "" => match status {
            401 | 403 => "polly_denied",
            404 => "polly_unavailable",
            429 => "polly_throttled",
            _ => "polly_failed",
        },
        _ => "polly_failed",
    }
}

/// Why Polly refused the request, by the error type it names
/// (`x-amzn-errortype`); its own words are the detail.
async fn refused(response: reqwest::Response) -> Failure {
    let status = response.status();
    let kind = (response.headers().get("x-amzn-errortype"))
        .and_then(|value| value.to_str().ok())
        .map(|value| value.split(':').next().unwrap_or(value).to_owned())
        .unwrap_or_default();
    let body = response.bytes().await.unwrap_or_default();
    let detail = crate::sonic::message(&body).unwrap_or_else(|| match kind.is_empty() {
        true => format!("Polly answered {status}"),
        false => format!("Polly answered {status} ({kind})"),
    });
    note!("Polly refused the stream: {status} {kind}: {detail}");
    Failure::new(code(&kind, status.as_u16()), detail)
}

/// A failure the stream named by its exception type; its `message`,
/// Polly's own words, is the detail.
fn exception(message: &Message) -> Failure {
    let kind = (message.text(":exception-type"))
        .or_else(|| message.text(":error-code"))
        .unwrap_or("unknown");
    let said = crate::sonic::message(&message.payload).unwrap_or_else(|| kind.to_owned());
    note!("Polly ended the stream: {kind}: {said}");
    Failure::new(code(kind, 0), said)
}

/// `text` in pieces of at most [`PIECE_CHARS`] characters, each ending at
/// the last paragraph break that fits, else the last sentence's end, else
/// the last space, else cut where it must be. Nothing is left out: the
/// pieces joined are `text`.
pub fn pieces(text: &str) -> Vec<String> {
    let mut pieces = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let fits = match rest.char_indices().nth(PIECE_CHARS) {
            Some((at, _)) => at,
            None => {
                pieces.push(rest.to_owned());
                break;
            }
        };
        let head = &rest[..fits];
        let sentence = |head: &str| {
            (head.char_indices().rev())
                .find(|&(at, c)| {
                    matches!(c, '.' | '!' | '?') && head[at + 1..].starts_with(char::is_whitespace)
                })
                .map(|(at, _)| at + 1)
        };
        let cut = (head.rfind("\n\n").map(|at| at + 2))
            .or_else(|| sentence(head))
            .or_else(|| {
                (head.char_indices().rev())
                    .find(|&(_, c)| c.is_whitespace())
                    .map(|(at, c)| at + c.len_utf8())
            })
            .filter(|&at| at > 0)
            .unwrap_or(fits);
        pieces.push(rest[..cut].to_owned());
        rest = &rest[cut..];
    }
    pieces
}

#[cfg(test)]
mod tests {
    use super::*;

    fn joined(pieces: &[String]) -> String {
        pieces.concat()
    }

    #[test]
    fn text_goes_in_pieces_cut_at_a_paragraph_else_a_sentence_else_a_space() {
        assert!(pieces("").is_empty());
        assert_eq!(pieces("Short."), ["Short."]);
        // A paragraph break that fits wins over sentences after it.
        let text = format!(
            "{}\n\n{} Two. {}",
            "a".repeat(1000),
            "b".repeat(1000),
            "c".repeat(1500)
        );
        let cut = pieces(&text);
        assert_eq!(cut[0], format!("{}\n\n", "a".repeat(1000)));
        assert_eq!(joined(&cut), text);
        // No paragraph: the last sentence's end.
        let text = format!(
            "{}. {}? {}",
            "a".repeat(1000),
            "b".repeat(1000),
            "c".repeat(1500)
        );
        let cut = pieces(&text);
        assert_eq!(
            cut[0],
            format!("{}. {}?", "a".repeat(1000), "b".repeat(1000))
        );
        assert_eq!(joined(&cut), text);
        // A dot inside a word is no sentence's end: the last space.
        let text = format!("{} v1.2{}", "a".repeat(10), "b".repeat(3000));
        assert_eq!(pieces(&text)[0], format!("{} ", "a".repeat(10)));
        // A space of more than one byte is cut after, whole.
        let text = format!("{}\u{a0}{}", "a".repeat(1000), "b".repeat(2500));
        let cut = pieces(&text);
        assert_eq!(cut[0], format!("{}\u{a0}", "a".repeat(1000)));
        assert_eq!(joined(&cut), text);
        // One long word is cut where it must be, by characters, not bytes.
        let text = "é".repeat(PIECE_CHARS * 2 + 1);
        let cut = pieces(&text);
        assert_eq!(cut.len(), 3);
        assert!(cut.iter().all(|piece| piece.chars().count() <= PIECE_CHARS));
        assert_eq!(joined(&cut), text);
    }

    #[test]
    fn errors_are_told_by_type_and_status_never_by_words() {
        assert_eq!(code("AccessDeniedException", 403), "polly_denied");
        assert_eq!(code("UnrecognizedClientException", 403), "polly_denied");
        assert_eq!(code("ValidationException", 400), "polly_unavailable");
        assert_eq!(code("ThrottlingException", 400), "polly_throttled");
        assert_eq!(code("ServiceFailureException", 500), "polly_failed");
        assert_eq!(code("ServiceQuotaExceededException", 402), "polly_failed");
        assert_eq!(code("", 403), "polly_denied");
        assert_eq!(code("", 429), "polly_throttled");
        assert_eq!(code("", 502), "polly_failed");
    }
}
