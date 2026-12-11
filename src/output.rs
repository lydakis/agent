//! Bounded JSONL output for one client session. A stdout session drains on a
//! dedicated thread; a socket session drains on a task. Producers either wait
//! for capacity (`send`) or fail immediately (`try_send`) so a slow subscriber
//! never blocks another bot's turn.
use crate::{Error, Result};
use bytes::Bytes;
use serde_json::Value;
use std::io::Write;
use std::sync::Arc;
use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch},
};

/// What a session may have queued, in bytes, as NATS and Redis bound a
/// slow consumer: a burst of many small events fits as well as a few large
/// ones, where a count of messages would close a session holding little.
const QUEUE_BYTES: usize = 2 * 1024 * 1024;
/// What a queued packet costs besides its bytes, so a flood of tiny ones
/// is bounded too.
pub const PACKET_BYTES: usize = 64;
pub const MAX_EVENT: usize = 1024 * 1024;
/// A refusal's detail is at most about this long in a response. A detail
/// can echo what the client sent, up to a whole request line; its middle is
/// elided so the refusal always fits, and its start and end, where the
/// value and the rule are named, survive.
pub const DETAIL_LIMIT: usize = 4096;
type Packet = (Bytes, OwnedSemaphorePermit, Option<oneshot::Sender<()>>);

/// A request's result: a value, or a value's JSON as its reader wrote it,
/// which goes out as written. A page measured as it is read is written as
/// it is measured, and encoded once.
#[derive(Debug)]
pub enum Reply {
    Value(Value),
    /// The JSON text of one value, as `serde_json` writes it.
    Json(Vec<u8>),
}
impl From<Value> for Reply {
    fn from(value: Value) -> Self {
        Reply::Value(value)
    }
}

/// An event encoded once as its JSON line, no longer than `MAX_EVENT`.
/// Every session it goes to queues the same bytes, each charged their
/// cost against its own budget, so one event reaching many followers is
/// encoded once and copied never.
#[derive(Clone, Debug)]
pub struct Frame(Bytes);
impl Frame {
    pub fn encode(event: &Value) -> Result<Self> {
        let mut bytes = serde_json::to_vec(event)?;
        bytes.push(b'\n');
        if bytes.len() > MAX_EVENT {
            return crate::fail("event_size_limit");
        }
        Ok(Self(bytes.into()))
    }
    /// A line its caller wrote as JSON, ending in its newline.
    pub fn line(bytes: Vec<u8>) -> Result<Self> {
        Self::from_bytes(bytes.into())
    }
    /// A line already held in [`Bytes`], ending in its newline, wrapped
    /// without copying.
    pub fn from_bytes(bytes: Bytes) -> Result<Self> {
        if bytes.len() > MAX_EVENT || bytes.last() != Some(&b'\n') {
            return crate::fail("event_size_limit");
        }
        Ok(Self(bytes))
    }
    /// A JSON object line with `"following": pattern` spliced before its
    /// closing `}\n`, without parsing the line into a `Value`.
    pub fn with_following(line: &[u8], pattern: &str) -> Result<Self> {
        let Some(body) = line.strip_suffix(b"}\n") else {
            return crate::fail("invalid_event");
        };
        if !body.starts_with(b"{") {
            return crate::fail("invalid_event");
        }
        // Minimum added bytes: optional ',', `"following":`, quotes around
        // `pattern`, and `}\n`. Fail before allocating when already over.
        let comma = usize::from(body.len() > 1);
        let min_len = body
            .len()
            .saturating_add(comma)
            .saturating_add(16)
            .saturating_add(pattern.len());
        if min_len > MAX_EVENT {
            return crate::fail("event_size_limit");
        }
        let mut out = Vec::with_capacity(min_len);
        out.extend_from_slice(body);
        if comma == 1 {
            out.push(b',');
        }
        out.extend_from_slice(br#""following":"#);
        serde_json::to_writer(&mut out, pattern)?;
        out.extend_from_slice(b"}\n");
        Self::line(out)
    }
    /// Its bytes, newline included.
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    /// The line itself.
    pub fn bytes(&self) -> &[u8] {
        &self.0
    }
    /// What it takes from a session's budget.
    fn cost(&self) -> u32 {
        cost(&self.0)
    }
}

/// What an in-process session was sent, each a JSON line.
pub struct Lines(mpsc::UnboundedReceiver<Packet>);
impl Lines {
    /// The next line, or `None` once the session's output is gone.
    pub async fn next(&mut self) -> Option<Bytes> {
        let (bytes, _permit, flushed) = self.0.recv().await?;
        if let Some(flushed) = flushed {
            let _ = flushed.send(());
        }
        Some(bytes)
    }
}

#[derive(Clone)]
pub struct Output {
    sender: mpsc::UnboundedSender<Packet>,
    budget: Arc<Semaphore>,
    closed: watch::Sender<bool>,
    /// The session's program and the events delivered to it.
    tally: Arc<Tally>,
}

/// What `stats` counts of a session as others write to it: the program it
/// names itself as, by its place among the names the daemon has heard
/// ([`PROGRAMS`]), 0, unnamed, until it says; and the events delivered to
/// it.
#[derive(Default)]
pub struct Tally {
    program: std::sync::atomic::AtomicU8,
    delivered: std::sync::atomic::AtomicU64,
}
impl Tally {
    pub fn program(&self) -> usize {
        self.program.load(std::sync::atomic::Ordering::Relaxed) as usize
    }
    pub fn delivered(&self) -> u64 {
        self.delivered.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// How many program names the daemon counts sessions under: unnamed, a
/// bot's own socket, those clients give in `hello` as first heard, and
/// one for every name past those.
pub const PROGRAMS: usize = 16;

/// `detail` cut to `DETAIL_LIMIT`, keeping its start and end.
pub fn bounded(detail: String) -> String {
    if detail.len() <= DETAIL_LIMIT {
        return detail;
    }
    let mut head = DETAIL_LIMIT / 2;
    while !detail.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = detail.len() - DETAIL_LIMIT / 2;
    while !detail.is_char_boundary(tail) {
        tail += 1;
    }
    format!("{}…{}", &detail[..head], &detail[tail..])
}

impl Output {
    fn channel() -> (Self, mpsc::UnboundedReceiver<Packet>) {
        // The byte budget bounds it.
        let (sender, receiver) = mpsc::unbounded_channel::<Packet>();
        let budget = Arc::new(Semaphore::new(QUEUE_BYTES));
        let (closed, _) = watch::channel(false);
        (
            Self {
                sender,
                budget,
                closed,
                tally: Arc::default(),
            },
            receiver,
        )
    }

    /// The program the session named itself as, by its place among the
    /// names the daemon has heard.
    pub fn program(&self) -> usize {
        self.tally.program()
    }
    /// Name the session's program, by its place among the names the
    /// daemon has heard.
    pub fn name_program(&self, program: usize) {
        (self.tally.program).store(program as u8, std::sync::atomic::Ordering::Relaxed);
    }
    /// One event delivered to the session.
    pub fn delivered(&self) {
        (self.tally.delivered).fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    /// The session's program and deliveries, as they go on counting.
    pub fn tally(&self) -> Arc<Tally> {
        self.tally.clone()
    }

    pub fn stdout() -> (Self, std::thread::JoinHandle<Result<()>>) {
        let (output, mut receiver) = Self::channel();
        let worker = std::thread::spawn(move || {
            let stdout = std::io::stdout();
            let mut writer = stdout.lock();
            while let Some((bytes, _permit, flushed)) = receiver.blocking_recv() {
                // A reader that stopped reading ends the command quietly.
                if let Err(error) = writer.write_all(&bytes).and_then(|()| writer.flush()) {
                    if error.kind() == std::io::ErrorKind::BrokenPipe {
                        std::process::exit(0);
                    }
                    return Err(error.into());
                }
                if let Some(flushed) = flushed {
                    let _ = flushed.send(());
                }
            }
            Ok(())
        });
        (output, worker)
    }

    /// A session read inside the daemon: what it would write, line by
    /// line, for a client that is part of it, such as a bot's own tools.
    pub fn in_process() -> (Self, Lines) {
        let (output, receiver) = Self::channel();
        (output, Lines(receiver))
    }

    /// Drain to an async writer; the session ends when writing fails.
    pub fn writer<W: AsyncWrite + Unpin + Send + 'static>(mut writer: W) -> Self {
        let (output, mut receiver) = Self::channel();
        let mut closed = output.closed.subscribe();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = async {
                    if closed.wait_for(|closed| *closed).await.is_err() {
                        // Dropping the last producer must still drain its
                        // accepted packets. Only explicit close aborts I/O.
                        std::future::pending::<()>().await;
                    }
                } => {}
                _ = async {
                    while let Some((bytes, _permit, flushed)) = receiver.recv().await {
                        if writer.write_all(&bytes).await.is_err() {
                            break;
                        }
                        if let Some(flushed) = flushed { let _ = flushed.send(()); }
                    }
                } => {}
            }
        });
        output
    }

    /// Close a socket even if its writer is blocked. EOF is the reliable
    /// overload signal; it does not depend on space in the event queue.
    pub fn close(&self) {
        self.budget.close();
        self.closed.send_replace(true);
    }

    /// Observe closure without retaining a sender to the output worker.
    /// The stdio owner must exit when closed, since a blocking stdout write
    /// cannot be cancelled by the socket writer's async close path.
    pub fn subscribe_closed(&self) -> watch::Receiver<bool> {
        self.closed.subscribe()
    }

    /// Wait until accepted packets have been written, before ending the runtime.
    pub async fn drain(&self) -> Result<()> {
        let (done, drained) = oneshot::channel();
        let permit = self
            .budget
            .clone()
            .acquire_many_owned(0)
            .await
            .map_err(|_| Error::new("output_closed"))?;
        self.sender
            .send((Bytes::new(), permit, Some(done)))
            .map_err(|_| Error::new("output_closed"))?;
        drained.await.map_err(|_| Error::new("output_closed"))
    }

    fn response(id: Value, result: Result<Value>) -> Value {
        match result {
            Ok(result) => serde_json::json!({"id":id.clone(),"result":result}),
            Err(error) => {
                let mut response = error.facts.map(|facts| *facts).unwrap_or_default();
                response.insert("id".into(), id);
                response.insert("error".into(), error.code.into());
                response.insert("detail".into(), error.detail.map(bounded).into());
                Value::Object(response)
            }
        }
    }

    /// The response line for `result`: one written already goes inside it
    /// as it is, the same bytes its value would encode to.
    fn response_frame(id: &Value, result: Result<Reply>) -> Result<Frame> {
        match result {
            Ok(Reply::Json(json)) => {
                let mut line = Vec::with_capacity(json.len() + 32);
                line.extend_from_slice(br#"{"id":"#);
                serde_json::to_writer(&mut line, id)?;
                line.extend_from_slice(br#","result":"#);
                line.extend_from_slice(&json);
                line.extend_from_slice(b"}\n");
                Frame::line(line)
            }
            Ok(Reply::Value(value)) => Frame::encode(&Self::response(id.clone(), Ok(value))),
            Err(error) => Frame::encode(&Self::response(id.clone(), Err(error))),
        }
    }

    pub fn try_respond(&self, id: Value, result: Result<Value>) -> Result<()> {
        self.try_respond_reply(id, result.map(Reply::Value))
    }

    pub fn try_respond_reply(&self, id: Value, result: Result<Reply>) -> Result<()> {
        match Self::response_frame(&id, result).and_then(|frame| self.try_send_frame(&frame)) {
            Err(error) if error.code == "event_size_limit" => {
                self.try_send(serde_json::json!({"id":id,"error":"response_size_limit"}))
            }
            result => result,
        }
    }

    pub async fn respond(&self, id: Value, result: Result<Value>) -> Result<()> {
        self.respond_reply(id, result.map(Reply::Value)).await
    }

    pub async fn respond_reply(&self, id: Value, result: Result<Reply>) -> Result<()> {
        let sent = match Self::response_frame(&id, result) {
            Ok(frame) => self.send_frame(&frame).await,
            Err(error) => Err(error),
        };
        match sent {
            Err(error) if error.code == "event_size_limit" => {
                self.send(serde_json::json!({"id":id,"error":"response_size_limit"}))
                    .await
            }
            result => result,
        }
    }

    pub async fn send(&self, event: Value) -> Result<()> {
        self.send_ref(&event).await
    }

    /// `send` for an event the caller keeps: cancelled while it waits for
    /// room, it has queued nothing, and the event can be sent again.
    pub async fn send_ref(&self, event: &Value) -> Result<()> {
        self.send_frame(&Frame::encode(event)?).await
    }

    /// `send` for an event already encoded, as one going to many sessions.
    pub async fn send_frame(&self, frame: &Frame) -> Result<()> {
        let permit = self
            .budget
            .clone()
            .acquire_many_owned(frame.cost())
            .await
            .map_err(|_| Error::new("output_closed"))?;
        self.sender
            .send((frame.0.clone(), permit, None))
            .map_err(|_| Error::new("output_closed"))
    }

    /// Room for later events, one no larger than each of `upto`, waiting
    /// for it as `send` does, in one acquisition: a caller never holds part
    /// of the budget while it waits for more. `send_in` then sends into it
    /// without waiting, so an event whose content is settled under a lock
    /// still never fails for want of room. What is left unused goes back to
    /// the budget when the room is dropped.
    pub async fn reserve(&self, upto: &[Value]) -> Result<Room> {
        let mut total = 0u32;
        for event in upto {
            total += Frame::encode(event)?.cost();
        }
        let permit = self
            .budget
            .clone()
            .acquire_many_owned(total)
            .await
            .map_err(|_| Error::new("output_closed"))?;
        Ok(Room(permit))
    }

    /// Send `event` into `room`, never waiting, taking only what it costs.
    pub fn send_in(&self, room: &mut Room, event: &Value) -> Result<()> {
        let frame = Frame::encode(event)?;
        let permit = room
            .0
            .split(frame.cost() as usize)
            .ok_or_else(|| Error::new("output_room"))?;
        self.sender
            .send((frame.0, permit, None))
            .map_err(|_| Error::new("output_closed"))
    }

    /// The budget `try_send` would accept right now, in bytes, each packet
    /// counting `PACKET_BYTES` besides its own.
    pub fn room(&self) -> usize {
        self.budget.available_permits()
    }

    /// Never waits. `output_lagged` means the consumer has not kept up.
    pub fn try_send(&self, event: Value) -> Result<()> {
        self.try_send_frame(&Frame::encode(&event)?)
    }

    /// `try_send` for an event already encoded, as one going to many
    /// sessions: each queues the same bytes and is charged their cost.
    pub fn try_send_frame(&self, frame: &Frame) -> Result<()> {
        let permit = self
            .budget
            .clone()
            .try_acquire_many_owned(frame.cost())
            .map_err(|_| Error::new("output_lagged"))?;
        self.sender
            .send((frame.0.clone(), permit, None))
            .map_err(|_| Error::new("output_closed"))
    }
}

/// Budget set aside by [`Output::reserve`] for a few events.
pub struct Room(OwnedSemaphorePermit);

/// What a packet of `bytes` takes from the budget.
fn cost(bytes: &[u8]) -> u32 {
    (bytes.len() + PACKET_BYTES) as u32
}

/// Count encoded bytes without allocating another copy of a replay event.
pub fn encoded_len<T: serde::Serialize + ?Sized>(value: &T) -> Result<usize> {
    struct Counter(usize);
    impl Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn a_frame_sent_to_many_sessions_is_one_copy_charged_to_each() {
        let event = serde_json::json!({"event":"text_delta","data":{"text":"word"}});
        let frame = Frame::encode(&event).unwrap();
        let (first, mut first_lines) = Output::channel();
        let (second, mut second_lines) = Output::channel();
        first.try_send_frame(&frame).unwrap();
        second.send_frame(&frame).await.unwrap();
        let (a, _held, _) = first_lines.recv().await.unwrap();
        let (b, _held_too, _) = second_lines.recv().await.unwrap();
        assert_eq!(a.as_ptr(), b.as_ptr());
        assert_eq!(&a[..], &Frame::encode(&event).unwrap().0[..]);
        assert_eq!(first.room(), QUEUE_BYTES - a.len() - PACKET_BYTES);
        assert_eq!(second.room(), QUEUE_BYTES - a.len() - PACKET_BYTES);
    }
    #[tokio::test]
    async fn closing_a_stalled_socket_writer_releases_the_connection() {
        let (writer, mut reader) = tokio::io::duplex(16);
        let output = Output::writer(writer);
        output
            .send(serde_json::json!({"text":"x".repeat(1000)}))
            .await
            .unwrap();
        tokio::task::yield_now().await;
        output.close();
        let mut bytes = Vec::new();
        use tokio::io::AsyncReadExt;
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            reader.read_to_end(&mut bytes),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(output.send(serde_json::json!({})).await.is_err());
    }
    #[tokio::test]
    async fn a_refusal_echoing_a_whole_request_still_fits() {
        let (output, mut receiver) = Output::channel();
        let echoed = format!("é{}is not one of low, high", "x".repeat(MAX_EVENT));
        output
            .respond(
                serde_json::json!(7),
                Err(crate::Error::with("invalid_effort", echoed)
                    .facts(serde_json::json!({"efforts":["low","high"]}))),
            )
            .await
            .unwrap();
        let (bytes, _, _) = receiver.recv().await.unwrap();
        let response = serde_json::from_slice::<Value>(&bytes).unwrap();
        assert_eq!(response["error"], "invalid_effort");
        assert_eq!(response["efforts"], serde_json::json!(["low", "high"]));
        let detail = response["detail"].as_str().unwrap();
        assert!(detail.len() <= DETAIL_LIMIT + '…'.len_utf8());
        assert!(detail.starts_with("éx") && detail.ends_with("is not one of low, high"));
    }
    #[tokio::test]
    async fn oversized_response_is_correlated_and_does_not_close_output() {
        let (output, mut receiver) = Output::channel();
        output
            .respond(
                serde_json::json!(7),
                Ok(serde_json::json!("x".repeat(MAX_EVENT))),
            )
            .await
            .unwrap();
        let (bytes, permit, _) = receiver.recv().await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            serde_json::json!({"id":7,"error":"response_size_limit"})
        );
        drop(permit);
        output
            .respond(serde_json::json!(8), Ok(serde_json::json!("still here")))
            .await
            .unwrap();
        let (bytes, _, _) = receiver.recv().await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["result"],
            "still here"
        );
    }
    #[tokio::test]
    async fn many_small_events_fit_where_a_count_of_messages_would_not() {
        let (output, _receiver) = Output::channel();
        let event = serde_json::json!({"event":"text_delta","bot":"b","data":{"text":"word"}});
        for _ in 0..4096 {
            output.try_send(event.clone()).unwrap();
        }
        // The budget still ends it, counting each packet's cost.
        let fits = QUEUE_BYTES / (Frame::encode(&event).unwrap().0.len() + PACKET_BYTES);
        let error = (4096..=fits).find_map(|_| output.try_send(event.clone()).err());
        assert_eq!(error.unwrap().code, "output_lagged");
    }
    #[tokio::test]
    async fn slow_consumers_hold_byte_budget_until_packets_are_released() {
        let (output, mut receiver) = Output::channel();
        let event = serde_json::json!({"text":"x".repeat(750_000)});
        output.send(event.clone()).await.unwrap();
        output.send(event.clone()).await.unwrap();
        assert_eq!(
            output.try_send(event.clone()).unwrap_err().code,
            "output_lagged"
        );
        let blocked = output.send(event);
        tokio::pin!(blocked);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), &mut blocked)
                .await
                .is_err()
        );
        let packet = receiver.recv().await.unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), &mut blocked)
                .await
                .is_err()
        );
        drop(packet);
        tokio::time::timeout(std::time::Duration::from_secs(1), blocked)
            .await
            .unwrap()
            .unwrap();
    }
    #[test]
    fn frame_from_bytes_is_zero_copy_and_with_following_splices_cleanly() {
        let raw = Bytes::from_static(br#"{"bot":"shop.a","cursor":2,"event":"accepted"}"#);
        assert_eq!(Frame::from_bytes(raw).unwrap_err().code, "event_size_limit");

        let line = Bytes::from_static(br#"{"bot":"shop.a","cursor":2,"event":"accepted"}"#);
        let mut with_nl = line.to_vec();
        with_nl.push(b'\n');
        let bytes = Bytes::from(with_nl);
        let ptr = bytes.as_ptr();
        let frame = Frame::from_bytes(bytes).unwrap();
        assert_eq!(frame.bytes().as_ptr(), ptr);

        // Normal pattern, escaped pattern, Unicode pattern, and empty object.
        for pattern in ["shop.*", "a\"b\\c\n\t*", "α.*"] {
            let spliced = Frame::with_following(frame.bytes(), pattern).unwrap();
            assert!(spliced.bytes().ends_with(b"\n"));
            let mut expected: Value = serde_json::from_slice(frame.bytes()).unwrap();
            expected["following"] = Value::from(pattern);
            assert_eq!(
                serde_json::from_slice::<Value>(spliced.bytes()).unwrap(),
                expected
            );
        }
        let empty = Frame::with_following(b"{}\n", "p*").unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(empty.bytes()).unwrap(),
            serde_json::json!({"following": "p*"})
        );
        // Rejects lines that exceed MAX_EVENT once `"following"` is added.
        let near_limit = format!("{{\"t\":\"{}\"}}\n", "x".repeat(MAX_EVENT - 16));
        assert_eq!(
            Frame::with_following(near_limit.as_bytes(), "shop.*")
                .unwrap_err()
                .code,
            "event_size_limit"
        );
        // Rejects lines whose escaped pattern pushes them past MAX_EVENT.
        let room_for_raw = format!("{{\"t\":\"{}\"}}\n", "x".repeat(MAX_EVENT - 29));
        assert!(Frame::with_following(room_for_raw.as_bytes(), "aa").is_ok());
        assert_eq!(
            Frame::with_following(room_for_raw.as_bytes(), "\x01\x02")
                .unwrap_err()
                .code,
            "event_size_limit"
        );
    }
}
