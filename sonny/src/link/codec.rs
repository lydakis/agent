//! A link's binary frames (`PROTOCOL = 2`).
//!
//! Wire format on both SSH stdio and local Unix link sockets:
//!   `[flags: u8][len: u32 BE][payload: len bytes]`
//!
//! Flags:
//! - `0x00` (`FLAG_JSON`): uncompressed JSON bytes
//! - `0x01` (`FLAG_JSON_ZSTD`): zstd-compressed JSON bytes
//! - `0x02` (`FLAG_BINARY`): `[meta_len: u32 BE][meta_json][raw_binary]`
//! - `0x03` (`FLAG_BINARY_ZSTD`): `[meta_len: u32 BE][meta_json][zstd(raw_binary)]`
//!
//! Small frames stay inline. Large frames reserve room before encoding,
//! and share a process-wide CPU limit with large decodes and compression.
use super::{LINE_BYTES, Message, SMALL};
use serde_json::Value;
use std::{io, sync::Arc, sync::LazyLock};
use tokio::sync::Semaphore;

/// Wire frame header: `[flags: u8][len: u32 BE]`.
pub(super) const HEADER_BYTES: usize = 5;
/// Sub-header inside binary-attached frames: `[meta_len: u32 BE]`.
pub(super) const META_LEN_BYTES: usize = 4;

pub(super) const FLAG_JSON: u8 = 0x00;
pub(super) const FLAG_JSON_ZSTD: u8 = 0x01;
pub(super) const FLAG_BINARY: u8 = 0x02;
pub(super) const FLAG_BINARY_ZSTD: u8 = 0x03;

/// Minimum payload size before zstd compression is attempted.
pub(super) const COMPRESS_MIN: usize = 512;
/// Zstd compression level (1..=3): fast enough to avoid bottlenecking
/// bulk transfers while shrinking text, code, JSON, and PCM audio.
const ZSTD_LEVEL: i32 = 1;
/// Maximum zstd window log accepted during decompression (64 MiB),
/// preventing a crafted frame header from requesting gigabytes of window.
const MAX_WINDOW_LOG: u32 = 26;
/// Probe size used to skip full zstd compression on incompressible
/// binary blobs larger than `PROBE_MIN`.
const PROBE_BYTES: usize = 16 << 10;
const PROBE_MIN: usize = 32 << 10;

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

/// One encoded `PROTOCOL = 2` frame ready to write to the wire.
///
/// For JSON frames (`0x00`, `0x01`), `body` is empty and `head` holds the
/// complete `[flags][len][payload]`.
/// For binary-attached frames (`0x02`, `0x03`), `head` holds
/// `[flags][len][meta_len][meta_json]` and `body` holds the raw or
/// zstd-compressed attachment, so the relay can rewrite `head` (adding or
/// removing `"id"`) without copying or re-compressing `body`.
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

/// Returns true when `bytes` begins with the magic header of an already
/// compressed format (images, archives, compressed streams, media), so
/// zstd can be skipped immediately without spending CPU.
fn looks_incompressible(bytes: &[u8]) -> bool {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.starts_with(b"\xff\xd8\xff")
        || bytes.starts_with(b"GIF87a")
        || bytes.starts_with(b"GIF89a")
        || bytes.starts_with(b"\x1f\x8b")
        || bytes.starts_with(b"\x28\xb5\x2f\xfd")
        || bytes.starts_with(b"PK\x03\x04")
        || bytes.starts_with(b"BZh")
        || bytes.starts_with(b"\xfd7zXZ\x00")
        || bytes.starts_with(b"\x04\x22\x4d\x18")
        || bytes.starts_with(b"OggS")
        || bytes.starts_with(b"fLaC")
        || bytes.starts_with(b"ID3")
        || bytes.starts_with(b"\x1a\x45\xdf\xa3")
    {
        return true;
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return true;
    }
    if bytes.len() >= 8 && &bytes[4..8] == b"ftyp" {
        return true;
    }
    false
}

/// Compress `raw` with zstd when it is at least [`COMPRESS_MIN`] bytes,
/// appears compressible, and compresses strictly smaller than `raw` (and
/// within `max_out`). Shrinks the returned vector to its compressed length
/// so unused `compress_bound` capacity is freed immediately.
fn maybe_compress(raw: &[u8], max_out: usize, check_magic: bool) -> Option<Vec<u8>> {
    if raw.len() < COMPRESS_MIN || (check_magic && looks_incompressible(raw)) {
        return None;
    }
    if check_magic && raw.len() >= PROBE_MIN {
        let probe = zstd::bulk::compress(&raw[..PROBE_BYTES], ZSTD_LEVEL).ok()?;
        if probe.len() >= PROBE_BYTES * 95 / 100 {
            return None;
        }
    }
    let mut compressed = zstd::bulk::compress(raw, ZSTD_LEVEL).ok()?;
    if compressed.len() < raw.len() && compressed.len() <= max_out {
        compressed.shrink_to_fit();
        Some(compressed)
    } else {
        None
    }
}

/// Decompress `input` with zstd, rejecting any output larger than `limit`
/// incrementally so a decompression bomb never allocates past `limit`.
pub(super) fn decompress_bounded(input: &[u8], limit: usize) -> io::Result<Vec<u8>> {
    use io::Read;
    if input.is_empty() {
        return Err(invalid_frame("empty compressed link payload"));
    }
    let mut decoder = zstd::stream::read::Decoder::new(input)?;
    decoder.window_log_max(MAX_WINDOW_LOG)?;
    let mut out = Vec::new();
    let mut buf = [0u8; 16 << 10];
    loop {
        let n = decoder.read(&mut buf)?;
        if n == 0 {
            return Ok(out);
        }
        let end = out.len() + n;
        if end > limit {
            return Err(too_long());
        }
        if end > out.capacity() {
            let next = end.max(2 * out.capacity()).min(limit);
            out.reserve_exact(next - out.len());
        }
        out.extend_from_slice(&buf[..n]);
    }
}

/// Try to decompress `input` inline up to `limit.min(SMALL)`.
/// Returns `Ok(Some(bytes))` if decompression completes within that cap,
/// `Ok(None)` if it needs more than `SMALL` bytes (so the caller can
/// acquire a bulk slot and offload to [`work`]), or `Err` on invalid data
/// or exceeding `limit`.
pub(super) fn try_decompress_small(input: &[u8], limit: usize) -> io::Result<Option<Vec<u8>>> {
    use io::Read;
    if input.is_empty() {
        return Err(invalid_frame("empty compressed link payload"));
    }
    let cap = limit.min(SMALL);
    let mut decoder = zstd::stream::read::Decoder::new(input)?;
    decoder.window_log_max(MAX_WINDOW_LOG)?;
    let mut out = Vec::new();
    let mut buf = [0u8; 8 << 10];
    loop {
        let n = decoder.read(&mut buf)?;
        if n == 0 {
            return Ok(Some(out));
        }
        let end = out.len() + n;
        if end > limit {
            return Err(too_long());
        }
        if end > cap {
            return Ok(None);
        }
        if end > out.capacity() {
            let next = end.max(2 * out.capacity()).min(cap);
            out.reserve_exact(next - out.len());
        }
        out.extend_from_slice(&buf[..n]);
    }
}

/// Encode a pure JSON value into a `FLAG_JSON` or `FLAG_JSON_ZSTD` frame
/// bounded by `limit` total bytes (including header) on both raw and wire.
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
    let raw_len = out.bytes.len() - HEADER_BYTES;
    if let Some(compressed) =
        maybe_compress(&out.bytes[HEADER_BYTES..], limit - HEADER_BYTES, false)
    {
        let mut head = Vec::with_capacity(HEADER_BYTES + compressed.len());
        head.push(FLAG_JSON_ZSTD);
        head.extend_from_slice(&(compressed.len() as u32).to_be_bytes());
        head.extend_from_slice(&compressed);
        return Ok(EncodedFrame {
            head,
            body: Vec::new(),
        });
    }
    out.bytes[0] = FLAG_JSON;
    out.bytes[1..HEADER_BYTES].copy_from_slice(&(raw_len as u32).to_be_bytes());
    Ok(EncodedFrame {
        head: out.bytes,
        body: Vec::new(),
    })
}

/// Build the `[flags][len][meta_len][meta_json]` header for a binary frame
/// whose attachment `body` is already in its wire form (`FLAG_BINARY` or
/// `FLAG_BINARY_ZSTD`).
fn build_binary_head(
    value: &Value,
    flags: u8,
    body_len: usize,
    meta_initial: usize,
    limit: usize,
) -> io::Result<Vec<u8>> {
    let prefix = HEADER_BYTES + META_LEN_BYTES;
    let max_head = limit.checked_sub(body_len).ok_or_else(too_long)?;
    if max_head < prefix {
        return Err(too_long());
    }
    let mut out = Buffer {
        bytes: Vec::with_capacity((prefix + meta_initial).min(max_head)),
        limit: max_head,
    };
    out.bytes
        .extend_from_slice(&[flags, 0, 0, 0, 0, 0, 0, 0, 0]);
    serde_json::to_writer(&mut out, value).map_err(io::Error::from)?;
    let meta_len = out.bytes.len() - prefix;
    let payload_len = META_LEN_BYTES + meta_len + body_len;
    out.bytes[0] = flags;
    out.bytes[1..HEADER_BYTES].copy_from_slice(&(payload_len as u32).to_be_bytes());
    out.bytes[HEADER_BYTES..prefix].copy_from_slice(&(meta_len as u32).to_be_bytes());
    Ok(out.bytes)
}

/// Finalize a binary frame after `head` was built for uncompressed `bin`,
/// switching to `FLAG_BINARY_ZSTD` when compression shrinks the attachment.
fn finish_binary_frame(mut head: Vec<u8>, mut bin: Vec<u8>, limit: usize) -> EncodedFrame {
    let prefix = HEADER_BYTES + META_LEN_BYTES;
    let meta_len = head.len() - prefix;
    let body = match maybe_compress(&bin, limit - head.len(), true) {
        Some(compressed) => {
            let payload_len = META_LEN_BYTES + meta_len + compressed.len();
            head[0] = FLAG_BINARY_ZSTD;
            head[1..HEADER_BYTES].copy_from_slice(&(payload_len as u32).to_be_bytes());
            compressed
        }
        None => {
            if head.capacity() + bin.capacity() > limit {
                bin.shrink_to_fit();
            }
            bin
        }
    };
    EncodedFrame { head, body }
}

/// Encode a JSON + raw binary attachment into `FLAG_BINARY` or
/// `FLAG_BINARY_ZSTD`, bounded by `limit` total bytes on both raw and wire.
fn encode_binary(
    value: &Value,
    bin: Vec<u8>,
    meta_initial: usize,
    limit: usize,
) -> io::Result<EncodedFrame> {
    let head = build_binary_head(value, FLAG_BINARY, bin.len(), meta_initial, limit)?;
    Ok(finish_binary_frame(head, bin, limit))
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
    /// A binary-attached frame forwarded by `sonny link serve` whose `body`
    /// stays untouched (already raw or zstd-compressed) while only `value`
    /// (the small metadata JSON) was updated.
    RelayBinary {
        value: Value,
        flags: u8,
        body: Vec<u8>,
    },
}

impl Payload {
    fn encode(self, initial: usize, limit: usize) -> io::Result<EncodedFrame> {
        match self {
            Self::Owned(Message { value, bin }) if bin.is_empty() => {
                encode_json(&value, initial, limit)
            }
            Self::Owned(Message { value, bin }) => encode_binary(&value, bin, initial, limit),
            Self::Shared(value) => encode_json(&value, initial, limit),
            Self::RelayBinary {
                value,
                flags,
                mut body,
            } => {
                let head = build_binary_head(&value, flags, body.len(), initial, limit)?;
                if head.capacity() + body.capacity() > limit {
                    body.shrink_to_fit();
                }
                Ok(EncodedFrame { head, body })
            }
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
    /// Small frame (`<= SMALL`), already encoded inline.
    Small(EncodedFrame),
    /// Large relayed binary frame (`> SMALL`) whose tiny metadata was
    /// rewritten inline without copying or re-compressing its attachment.
    ReadyLarge(EncodedFrame),
    /// Large frame requiring a codec worker after acquiring `reserve` room.
    Large {
        payload: Payload,
        initial: usize,
        reserve: usize,
    },
}

impl Frame {
    pub(super) fn prepare(payload: Payload) -> io::Result<Self> {
        match payload {
            Payload::RelayBinary {
                value,
                flags,
                mut body,
            } => {
                let mut bounds = Bounds::default();
                bounds.visit(&value);
                let prefix = HEADER_BYTES + META_LEN_BYTES;
                let min = prefix.saturating_add(bounds.min).saturating_add(body.len());
                if min > LINE_BYTES {
                    return Err(too_long());
                }
                if min <= SMALL {
                    match build_binary_head(&value, flags, body.len(), bounds.min, SMALL) {
                        Ok(head) => {
                            if head.capacity() + body.capacity() > LINE_BYTES {
                                body.shrink_to_fit();
                            }
                            return Ok(Self::Small(EncodedFrame { head, body }));
                        }
                        Err(e) if e.kind() == io::ErrorKind::InvalidData => {}
                        Err(e) => return Err(e),
                    }
                }
                // Metadata is almost always tiny (~50 bytes): rewrite head
                // inline without touching a codec worker or copying `body`.
                if bounds.min <= SMALL {
                    match build_binary_head(
                        &value,
                        flags,
                        body.len(),
                        bounds.min,
                        LINE_BYTES.min(prefix + SMALL + body.len()),
                    ) {
                        Ok(head) => {
                            if head.capacity() + body.capacity() > LINE_BYTES {
                                body.shrink_to_fit();
                            }
                            return Ok(Self::ReadyLarge(EncodedFrame { head, body }));
                        }
                        Err(e) if e.kind() == io::ErrorKind::InvalidData => {}
                        Err(e) => return Err(e),
                    }
                }
                let max = prefix
                    .saturating_add(bounds.max)
                    .saturating_add(body.len())
                    .min(LINE_BYTES);
                Ok(Self::Large {
                    payload: Payload::RelayBinary { value, flags, body },
                    initial: bounds.min,
                    reserve: max,
                })
            }
            Payload::Owned(Message { value, bin }) if !bin.is_empty() => {
                let mut bounds = Bounds::default();
                bounds.visit(&value);
                let prefix = HEADER_BYTES + META_LEN_BYTES;
                let min = prefix.saturating_add(bounds.min).saturating_add(bin.len());
                if min > LINE_BYTES {
                    return Err(too_long());
                }
                if min <= SMALL {
                    match build_binary_head(&value, FLAG_BINARY, bin.len(), bounds.min, SMALL) {
                        Ok(head) => return Ok(Self::Small(finish_binary_frame(head, bin, SMALL))),
                        Err(e) if e.kind() == io::ErrorKind::InvalidData => {}
                        Err(e) => return Err(e),
                    }
                }
                let max = prefix
                    .saturating_add(bounds.max)
                    .saturating_add(bin.len())
                    .min(LINE_BYTES);
                Ok(Self::Large {
                    payload: Payload::Owned(Message { value, bin }),
                    initial: bounds.min,
                    reserve: max,
                })
            }
            payload => {
                let value = match &payload {
                    Payload::Owned(msg) => &msg.value,
                    Payload::Shared(val) => val.as_ref(),
                    Payload::RelayBinary { .. } => unreachable!(),
                };
                let mut bounds = Bounds::default();
                bounds.add(HEADER_BYTES, HEADER_BYTES);
                bounds.visit(value);
                if bounds.min > LINE_BYTES {
                    return Err(too_long());
                }
                if bounds.min <= SMALL {
                    match encode_json(value, bounds.min, SMALL) {
                        Ok(frame) => return Ok(Self::Small(frame)),
                        Err(e) if e.kind() == io::ErrorKind::InvalidData => {}
                        Err(e) => return Err(e),
                    }
                }
                Ok(Self::Large {
                    payload,
                    initial: bounds.min,
                    reserve: bounds.max.min(LINE_BYTES),
                })
            }
        }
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
    async fn priority_and_limits_enforce_uncompressed_and_wire_bounds() {
        for raw_len in [SMALL - 1, SMALL, SMALL + 1, LINE_BYTES - 1, LINE_BYTES] {
            // Raw frame = HEADER_BYTES (5) + 2 quotes + chars.
            let value = Value::String("x".repeat(raw_len - HEADER_BYTES - 2));
            let frame = match Frame::prepare(Payload::Owned(Message::json(value))).unwrap() {
                Frame::Small(frame) => {
                    assert!(raw_len <= SMALL);
                    frame
                }
                Frame::Large {
                    payload,
                    initial,
                    reserve,
                } => {
                    assert!(raw_len > SMALL);
                    large(payload, initial, reserve, ()).await.unwrap().0
                }
                Frame::ReadyLarge(_) => panic!("unexpected ReadyLarge for pure JSON"),
            };
            // Repetitive strings >= 512 bytes compress via zstd (`FLAG_JSON_ZSTD`).
            assert_eq!(frame.flags(), FLAG_JSON_ZSTD);
            assert!(frame.wire_len() < raw_len / 10);
        }
        // Exceeding LINE_BYTES uncompressed is rejected even though it would compress.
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
        // Escaped strings overflowing SMALL move to the bulk lane.
        let escaped = Value::String("\n".repeat(SMALL / 2));
        let Frame::Large {
            payload,
            initial,
            reserve,
        } = Frame::prepare(Payload::Owned(Message::json(escaped.clone()))).unwrap()
        else {
            panic!("escaped frame belongs in the bulk queue");
        };
        let (frame, ()) = large(payload, initial, reserve, ()).await.unwrap();
        assert_eq!(frame.flags(), FLAG_JSON_ZSTD);
        let decompressed = decompress_bounded(&frame.head[HEADER_BYTES..], LINE_BYTES).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&decompressed).unwrap(),
            escaped
        );
        assert!(encode_json(&Value::String("\n".repeat(100)), 0, 200).is_err());
    }

    #[test]
    fn small_json_stays_uncompressed_and_compressible_json_uses_zstd() {
        let small = encode_json(&json!({"ping": true}), 32, LINE_BYTES).unwrap();
        assert_eq!(small.flags(), FLAG_JSON);
        assert_eq!(&small.head[HEADER_BYTES..], br#"{"ping":true}"#);

        let text = "fn main() { println!(\"hello world\"); }\n".repeat(100);
        let big = encode_json(&json!({"output": text}), 64, LINE_BYTES).unwrap();
        assert_eq!(big.flags(), FLAG_JSON_ZSTD);
        assert!(big.wire_len() * 4 < text.len());
    }

    #[test]
    fn decompression_bomb_is_rejected_at_limit() {
        let zeros = vec![0u8; 4 << 20];
        let bomb = zstd::bulk::compress(&zeros, 3).unwrap();
        assert!(bomb.len() < 1024, "4 MiB of zeros compresses tiny");
        let err = decompress_bounded(&bomb, 64 << 10).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(try_decompress_small(&bomb, 64 << 10).is_err());
        assert!(try_decompress_small(&bomb, 8 << 20).unwrap().is_none());
    }
}
