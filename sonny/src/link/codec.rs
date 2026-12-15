//! A link's frames (`PROTOCOL = 2`), on SSH stdio and on local link
//! sockets alike: `[kind: u8][len: u32 BE][payload: len bytes]`.
//!
//! - [`FLAG_JSON`]: the payload is one JSON value.
//! - [`FLAG_BINARY`]: `[meta_len: u32 BE][meta: JSON][bytes]`, a JSON value
//!   and the raw bytes of what it carries (a file, a picture, audio), which
//!   JSON would have held as base64, a third larger and decoded again at
//!   every hop.
//!
//! Small frames stay inline. Large frames reserve room before encoding,
//! and share a process-wide CPU limit with large decodes.
use super::{LINE_BYTES, Message, SMALL};
use serde_json::Value;
use std::{io, sync::Arc, sync::LazyLock};
use tokio::sync::Semaphore;

/// A frame's header: `[kind: u8][len: u32 BE]`.
pub(super) const HEADER_BYTES: usize = 5;
/// A binary frame's own header: `[meta_len: u32 BE]`.
pub(super) const META_LEN_BYTES: usize = 4;

pub(super) const FLAG_JSON: u8 = 0;
pub(super) const FLAG_BINARY: u8 = 1;

static WORKERS: LazyLock<Semaphore> = LazyLock::new(|| {
    Semaphore::new(std::thread::available_parallelism().map_or(1, |n| n.get().min(2)))
});

pub(super) async fn work<T: Send + 'static>(
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let permit = WORKERS.acquire().await.expect("link codec stays open");
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        f()
    })
    .await?
}

pub(super) fn too_long() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "link message exceeds the frame limit",
    )
}

pub(super) fn invalid_frame(detail: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, detail)
}

/// The other end speaks another link protocol, this one.
#[derive(Debug)]
pub(super) struct OtherProtocol(pub(super) u64);

impl std::fmt::Display for OtherProtocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the other end speaks link protocol {}: run the same Sonny on both",
            self.0
        )
    }
}

impl std::error::Error for OtherProtocol {}

/// One frame ready to write: `head` is a JSON frame whole, or a binary
/// frame up to its bytes, which are `body`, so the relay rewrites only
/// the head (adding or removing `"id"`) and never copies the bytes.
pub(crate) struct EncodedFrame {
    pub(super) head: Vec<u8>,
    pub(super) body: Vec<u8>,
}

impl EncodedFrame {
    pub(super) fn wire_len(&self) -> usize {
        self.head.len() + self.body.len()
    }

    pub(super) fn capacity(&self) -> usize {
        self.head.capacity() + self.body.capacity()
    }

    #[cfg(test)]
    pub(super) fn flags(&self) -> u8 {
        self.head[0]
    }

    #[cfg(test)]
    pub(super) fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.wire_len());
        out.extend_from_slice(&self.head);
        out.extend_from_slice(&self.body);
        out
    }
}

struct Buffer {
    bytes: Vec<u8>,
    limit: usize,
}

impl io::Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let end = self.bytes.len() + bytes.len();
        if end > self.limit {
            return Err(too_long());
        }
        if end > self.bytes.capacity() {
            let next = end.max(2 * self.bytes.capacity()).min(self.limit);
            self.bytes.reserve_exact(next - self.bytes.len());
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A JSON frame of `value`, at most `limit` bytes with its header.
fn encode_json(value: &Value, initial: usize, limit: usize) -> io::Result<EncodedFrame> {
    if limit < HEADER_BYTES {
        return Err(too_long());
    }
    let mut out = Buffer {
        bytes: Vec::with_capacity(initial.max(HEADER_BYTES).min(limit)),
        limit,
    };
    out.bytes.extend_from_slice(&[FLAG_JSON, 0, 0, 0, 0]);
    serde_json::to_writer(&mut out, value).map_err(io::Error::from)?;
    let len = out.bytes.len() - HEADER_BYTES;
    out.bytes[1..HEADER_BYTES].copy_from_slice(&(len as u32).to_be_bytes());
    Ok(EncodedFrame {
        head: out.bytes,
        body: Vec::new(),
    })
}

/// A binary frame's head for `value` beside `bin_len` bytes, at most
/// `limit` bytes with them.
fn binary_head(
    value: &Value,
    bin_len: usize,
    meta_initial: usize,
    limit: usize,
) -> io::Result<Vec<u8>> {
    let prefix = HEADER_BYTES + META_LEN_BYTES;
    let max_head = limit.checked_sub(bin_len).ok_or_else(too_long)?;
    if max_head < prefix {
        return Err(too_long());
    }
    let mut out = Buffer {
        bytes: Vec::with_capacity((prefix + meta_initial).min(max_head)),
        limit: max_head,
    };
    out.bytes
        .extend_from_slice(&[FLAG_BINARY, 0, 0, 0, 0, 0, 0, 0, 0]);
    serde_json::to_writer(&mut out, value).map_err(io::Error::from)?;
    let meta_len = out.bytes.len() - prefix;
    let len = META_LEN_BYTES + meta_len + bin_len;
    out.bytes[1..HEADER_BYTES].copy_from_slice(&(len as u32).to_be_bytes());
    out.bytes[HEADER_BYTES..prefix].copy_from_slice(&(meta_len as u32).to_be_bytes());
    Ok(out.bytes)
}

/// `head` and the bytes after it, sent as they are. What waits to be sent
/// is counted by capacity, so it holds no more than it sends.
fn with_body(head: Vec<u8>, mut bin: Vec<u8>) -> EncodedFrame {
    if head.capacity() + bin.capacity() > LINE_BYTES {
        bin.shrink_to_fit();
    }
    EncodedFrame { head, body: bin }
}

fn encode_binary(
    value: &Value,
    bin: Vec<u8>,
    meta_initial: usize,
    limit: usize,
) -> io::Result<EncodedFrame> {
    let head = binary_head(value, bin.len(), meta_initial, limit)?;
    Ok(with_body(head, bin))
}

/// Encode a fixed-size control message (no binary attachment) inline.
pub(super) fn encode_control(value: &Value) -> EncodedFrame {
    encode_json(value, 64, LINE_BYTES).expect("control frame fits in memory")
}

/// Encode a message inline (used for live voice frames on the fast lane).
pub(super) fn encode_inline(msg: Message) -> io::Result<EncodedFrame> {
    if msg.bin.is_empty() {
        encode_json(&msg.value, 64, LINE_BYTES)
    } else {
        encode_binary(&msg.value, msg.bin, 64, LINE_BYTES)
    }
}

/// What [`Frame::prepare`] accepts to encode for the wire.
pub(super) enum Payload {
    Owned(Message),
    Shared(Arc<Value>),
}

impl Payload {
    fn encode(self, initial: usize, limit: usize) -> io::Result<EncodedFrame> {
        match self {
            Self::Owned(Message { value, bin }) if bin.is_empty() => {
                encode_json(&value, initial, limit)
            }
            Self::Owned(Message { value, bin }) => encode_binary(&value, bin, initial, limit),
            Self::Shared(value) => encode_json(&value, initial, limit),
        }
    }
}

#[derive(Default)]
struct Bounds {
    min: usize,
    max: usize,
    nodes: usize,
}

impl Bounds {
    fn add(&mut self, min: usize, max: usize) {
        self.min = self.min.saturating_add(min);
        self.max = self.max.saturating_add(max);
    }

    fn string(&mut self, s: &str) {
        let n = s.len();
        self.add(2 + n, 2 + n.saturating_mul(6));
    }

    // After a frame is known to be large, inspect only a bounded number
    // of fields for a tighter reservation. Children of wide objects and
    // arrays need at least one byte each, even before their separators.
    fn visit(&mut self, value: &Value) -> bool {
        self.nodes += 1;
        if self.min > SMALL && self.nodes > 256 {
            self.max = LINE_BYTES;
            return false;
        }
        match value {
            Value::Null | Value::Bool(true) => self.add(4, 4),
            Value::Bool(false) => self.add(5, 5),
            Value::Number(n) => {
                let bytes = n.as_str().len();
                self.add(bytes, bytes);
            }
            Value::String(s) => self.string(s),
            Value::Array(values) => {
                let punctuation = 2 + values.len().saturating_sub(1);
                self.add(punctuation, punctuation);
                return values.iter().all(|v| self.visit(v));
            }
            Value::Object(fields) => {
                let punctuation = 2 + fields.len().saturating_sub(1) + fields.len();
                self.add(punctuation, punctuation);
                return fields.iter().all(|(key, v)| {
                    self.string(key);
                    self.visit(v)
                });
            }
        }
        true
    }
}

pub(super) enum Frame {
    /// A frame of `SMALL` bytes or fewer, encoded inline.
    Small(EncodedFrame),
    /// A larger frame whose bytes ride along as they are, its small JSON
    /// written inline: nothing of its size is encoded.
    ReadyLarge(EncodedFrame),
    /// A larger frame for a codec worker, once `reserve` bytes are free.
    Large {
        payload: Payload,
        initial: usize,
        reserve: usize,
    },
}

impl Frame {
    pub(super) fn prepare(payload: Payload) -> io::Result<Self> {
        let (value, bin) = match &payload {
            Payload::Owned(msg) => (&msg.value, msg.bin.len()),
            Payload::Shared(value) => (value.as_ref(), 0),
        };
        let head = match bin {
            0 => HEADER_BYTES,
            _ => HEADER_BYTES + META_LEN_BYTES,
        };
        let mut bounds = Bounds::default();
        bounds.visit(value);
        let min = head.saturating_add(bounds.min).saturating_add(bin);
        if min > LINE_BYTES {
            return Err(too_long());
        }
        // Inline when the whole frame is small, or when only its JSON is
        // written and that is small: its bytes ride along as they are.
        if min <= SMALL || (bin > 0 && bounds.min <= SMALL) {
            let limit = match min <= SMALL {
                true => SMALL,
                false => LINE_BYTES.min(head + SMALL + bin),
            };
            let written = match bin {
                0 => encode_json(value, min, limit).map(|frame| frame.head),
                _ => binary_head(value, bin, bounds.min, limit),
            };
            match written {
                Ok(written) => {
                    let frame = match payload {
                        Payload::Owned(Message { bin, .. }) if !bin.is_empty() => {
                            with_body(written, bin)
                        }
                        _ => EncodedFrame {
                            head: written,
                            body: Vec::new(),
                        },
                    };
                    return Ok(match min <= SMALL {
                        true => Self::Small(frame),
                        false => Self::ReadyLarge(frame),
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::InvalidData => {}
                Err(e) => return Err(e),
            }
        }
        Ok(Self::Large {
            payload,
            initial: match bin {
                0 => min,
                _ => bounds.min,
            },
            reserve: head
                .saturating_add(bounds.max)
                .saturating_add(bin)
                .min(LINE_BYTES),
        })
    }
}

// Keep any admission permit with the work even if the waiter is dropped.
pub(super) async fn large<P: Send + 'static>(
    payload: Payload,
    initial: usize,
    reserve: usize,
    permit: P,
) -> io::Result<(EncodedFrame, P)> {
    work(move || Ok((payload.encode(initial, reserve)?, permit))).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn priority_and_limits_use_wire_bytes_including_escapes_and_header() {
        for length in [SMALL - 1, SMALL, SMALL + 1, LINE_BYTES - 1, LINE_BYTES] {
            // A header, two quotes and the characters.
            let value = Value::String("x".repeat(length - HEADER_BYTES - 2));
            let frame = match Frame::prepare(Payload::Owned(Message::json(value))).unwrap() {
                Frame::Small(frame) => {
                    assert!(length <= SMALL);
                    frame
                }
                Frame::Large {
                    payload,
                    initial,
                    reserve,
                } => {
                    assert!(length > SMALL);
                    large(payload, initial, reserve, ()).await.unwrap().0
                }
                Frame::ReadyLarge(_) => panic!("JSON alone is encoded by a worker"),
            };
            assert_eq!(frame.flags(), FLAG_JSON);
            assert_eq!(frame.wire_len(), length);
            let len = u32::from_be_bytes(frame.head[1..HEADER_BYTES].try_into().unwrap());
            assert_eq!(len as usize, length - HEADER_BYTES);
        }
        assert!(
            Frame::prepare(Payload::Owned(Message::json(Value::String(
                "x".repeat(LINE_BYTES - HEADER_BYTES - 1)
            ))))
            .is_err()
        );
        // Arbitrary-precision numbers keep their entire wire lexeme.
        let digits = "9".repeat(SMALL);
        let number = serde_json::from_str::<Value>(&digits).unwrap();
        assert!(matches!(
            Frame::prepare(Payload::Owned(Message::json(number))).unwrap(),
            Frame::Large { .. }
        ));
        let escaped = Value::String("\n".repeat(SMALL / 2));
        let expected = serde_json::to_vec(&escaped).unwrap();
        let Frame::Large {
            payload,
            initial,
            reserve,
        } = Frame::prepare(Payload::Owned(Message::json(escaped))).unwrap()
        else {
            panic!("escaped frame belongs in the bulk queue");
        };
        let (frame, ()) = large(payload, initial, reserve, ()).await.unwrap();
        assert_eq!(&frame.head[HEADER_BYTES..], expected);
        assert!(encode_json(&Value::String("\n".repeat(100)), 0, 200).is_err());
    }

    #[test]
    fn bytes_ride_beside_their_json_as_they_are() {
        let small = Frame::prepare(Payload::Owned(Message::with_bin(
            json!({"a": 1}),
            vec![7; 3],
        )));
        let Ok(Frame::Small(small)) = small else {
            panic!("a small frame is encoded inline");
        };
        assert_eq!(
            small.to_bytes(),
            [
                &[FLAG_BINARY, 0, 0, 0, 14, 0, 0, 0, 7][..],
                br#"{"a":1}"#,
                &[7, 7, 7]
            ]
            .concat()
        );
        // Bytes past SMALL beside small JSON: only the head is written.
        let bin = vec![1; SMALL * 4];
        let ptr = bin.as_ptr();
        let big = Frame::prepare(Payload::Owned(Message::with_bin(json!({"a": 1}), bin)));
        let Ok(Frame::ReadyLarge(big)) = big else {
            panic!("bytes beside small JSON need no worker");
        };
        assert_eq!(big.body.as_ptr(), ptr, "the bytes are not copied");
        assert_eq!(
            big.wire_len(),
            HEADER_BYTES + META_LEN_BYTES + 7 + SMALL * 4
        );
        assert!(
            Frame::prepare(Payload::Owned(Message::with_bin(
                json!({}),
                vec![0; LINE_BYTES]
            )))
            .is_err()
        );
    }
}
