//! AWS event-stream messages (`application/vnd.amazon.eventstream`), the
//! frames Bedrock Runtime's bidirectional stream carries both ways, as
//! aws-smithy-eventstream reads and writes them: a prelude (total length,
//! headers length, the prelude's CRC32), typed headers, the payload, and a
//! CRC32 of everything before it. Events going up are signed one by one,
//! each chained to the last ([`Signer`]), as aws-sigv4 signs them.
use agent_client::aws::{Aws, Keys};
use std::time::{SystemTime, UNIX_EPOCH};

/// The largest message either side sends: the protocol's own limit.
pub const MAX_MESSAGE: usize = 16 << 20;
const PRELUDE: usize = 12;

/// One header's value. Only the types the stream uses are written; every
/// type is read, so a header we never look at never fails a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Bool(bool),
    Byte(i8),
    Short(i16),
    Int(i32),
    Long(i64),
    Bytes(Vec<u8>),
    String(String),
    /// Milliseconds since the epoch.
    Timestamp(i64),
    Uuid([u8; 16]),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Message {
    pub headers: Vec<(String, Value)>,
    pub payload: Vec<u8>,
}

impl Message {
    pub fn header(&self, name: &str) -> Option<&Value> {
        (self.headers.iter()).find_map(|(key, value)| (key == name).then_some(value))
    }

    /// A header's value when it is a string.
    pub fn text(&self, name: &str) -> Option<&str> {
        match self.header(name)? {
            Value::String(text) => Some(text),
            _ => None,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut headers = Vec::new();
        for (name, value) in &self.headers {
            write_header(&mut headers, name, value);
        }
        let total = PRELUDE + headers.len() + self.payload.len() + 4;
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&(total as u32).to_be_bytes());
        out.extend_from_slice(&(headers.len() as u32).to_be_bytes());
        let prelude_crc = crc32fast::hash(&out);
        out.extend_from_slice(&prelude_crc.to_be_bytes());
        out.extend_from_slice(&headers);
        out.extend_from_slice(&self.payload);
        let crc = crc32fast::hash(&out);
        out.extend_from_slice(&crc.to_be_bytes());
        out
    }
}

/// The encoding of headers alone, as a signature takes `:date`.
#[cfg(test)]
pub fn encode_headers(headers: &[(String, Value)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, value) in headers {
        write_header(&mut out, name, value);
    }
    out
}

fn write_header(out: &mut Vec<u8>, name: &str, value: &Value) {
    out.push(name.len() as u8);
    out.extend_from_slice(name.as_bytes());
    match value {
        Value::Bool(true) => out.push(0),
        Value::Bool(false) => out.push(1),
        Value::Byte(byte) => {
            out.push(2);
            out.push(*byte as u8);
        }
        Value::Short(n) => {
            out.push(3);
            out.extend_from_slice(&n.to_be_bytes());
        }
        Value::Int(n) => {
            out.push(4);
            out.extend_from_slice(&n.to_be_bytes());
        }
        Value::Long(n) => {
            out.push(5);
            out.extend_from_slice(&n.to_be_bytes());
        }
        Value::Bytes(bytes) => {
            out.push(6);
            out.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
            out.extend_from_slice(bytes);
        }
        Value::String(text) => {
            out.push(7);
            out.extend_from_slice(&(text.len() as u16).to_be_bytes());
            out.extend_from_slice(text.as_bytes());
        }
        Value::Timestamp(ms) => {
            out.push(8);
            out.extend_from_slice(&ms.to_be_bytes());
        }
        Value::Uuid(id) => {
            out.push(9);
            out.extend_from_slice(id);
        }
    }
}

/// Why bytes are not a message.
#[derive(Debug, PartialEq, Eq)]
pub enum Broken {
    Length,
    PreludeCrc,
    MessageCrc,
    Header,
}

/// Reads messages out of bytes as they come, whatever their pieces.
#[derive(Default)]
pub struct Decoder {
    held: Vec<u8>,
    cursor: usize,
}

impl Decoder {
    pub fn push(&mut self, bytes: &[u8]) {
        if self.cursor > 0 && (self.cursor >= 4096 || self.cursor * 2 >= self.held.len()) {
            self.held.drain(..self.cursor);
            self.cursor = 0;
        }
        self.held.extend_from_slice(bytes);
    }

    /// The next whole message, if one has come.
    pub fn next(&mut self) -> Result<Option<Message>, Broken> {
        let buf = &self.held[self.cursor..];
        if buf.len() < PRELUDE {
            return Ok(None);
        }
        let total = u32::from_be_bytes(buf[0..4].try_into().unwrap()) as usize;
        let headers_len = u32::from_be_bytes(buf[4..8].try_into().unwrap()) as usize;
        let prelude_crc = u32::from_be_bytes(buf[8..12].try_into().unwrap());
        if crc32fast::hash(&buf[..8]) != prelude_crc {
            return Err(Broken::PreludeCrc);
        }
        if total > MAX_MESSAGE || total < PRELUDE + 4 + headers_len {
            return Err(Broken::Length);
        }
        if buf.len() < total {
            return Ok(None);
        }
        let whole = &buf[..total];
        let crc = u32::from_be_bytes(whole[total - 4..].try_into().unwrap());
        let valid_crc = crc32fast::hash(&whole[..total - 4]) == crc;
        let parsed = if valid_crc {
            match read_headers(&whole[PRELUDE..PRELUDE + headers_len]) {
                Ok(headers) => Ok(Message {
                    headers,
                    payload: whole[PRELUDE + headers_len..total - 4].to_vec(),
                }),
                Err(e) => Err(e),
            }
        } else {
            Err(Broken::MessageCrc)
        };
        self.cursor += total;
        if self.cursor == self.held.len() {
            self.held.clear();
            self.cursor = 0;
        }
        parsed.map(Some)
    }
}

fn read_headers(mut bytes: &[u8]) -> Result<Vec<(String, Value)>, Broken> {
    fn take<'a>(bytes: &mut &'a [u8], n: usize) -> Result<&'a [u8], Broken> {
        if bytes.len() < n {
            return Err(Broken::Header);
        }
        let (head, rest) = bytes.split_at(n);
        *bytes = rest;
        Ok(head)
    }
    let mut headers = Vec::new();
    while !bytes.is_empty() {
        let len = take(&mut bytes, 1)?[0] as usize;
        let name =
            String::from_utf8(take(&mut bytes, len)?.to_vec()).map_err(|_| Broken::Header)?;
        let kind = take(&mut bytes, 1)?[0];
        let sized = |bytes: &mut &[u8]| -> Result<Vec<u8>, Broken> {
            let n = u16::from_be_bytes(take(bytes, 2)?.try_into().unwrap()) as usize;
            Ok(take(bytes, n)?.to_vec())
        };
        let value = match kind {
            0 => Value::Bool(true),
            1 => Value::Bool(false),
            2 => Value::Byte(take(&mut bytes, 1)?[0] as i8),
            3 => Value::Short(i16::from_be_bytes(take(&mut bytes, 2)?.try_into().unwrap())),
            4 => Value::Int(i32::from_be_bytes(take(&mut bytes, 4)?.try_into().unwrap())),
            5 => Value::Long(i64::from_be_bytes(take(&mut bytes, 8)?.try_into().unwrap())),
            6 => Value::Bytes(sized(&mut bytes)?),
            7 => Value::String(String::from_utf8(sized(&mut bytes)?).map_err(|_| Broken::Header)?),
            8 => Value::Timestamp(i64::from_be_bytes(take(&mut bytes, 8)?.try_into().unwrap())),
            9 => Value::Uuid(take(&mut bytes, 16)?.try_into().unwrap()),
            _ => return Err(Broken::Header),
        };
        headers.push((name, value));
    }
    Ok(headers)
}

/// Signs the events of one stream in turn, each chained to the one before,
/// the first to the request's own signature.
pub struct Signer {
    prior: String,
}

impl Signer {
    pub fn new(seed: String) -> Self {
        Signer { prior: seed }
    }

    /// `inner`, encoded, wrapped in the signed message that carries it up;
    /// `None` signs the empty message that ends the stream.
    pub fn wrap(
        &mut self,
        aws: &Aws,
        keys: &Keys,
        now: SystemTime,
        inner: Option<&[u8]>,
    ) -> Vec<u8> {
        let secs = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let whole = UNIX_EPOCH + std::time::Duration::from_secs(secs);
        let ms = (secs as i64 * 1000).to_be_bytes();
        // Encoded `:date` header: 1-byte name len (5) + ":date" + type 8 (Timestamp) + i64 ms.
        let mut date_hdr = [0u8; 15];
        date_hdr[0] = 5;
        date_hdr[1..6].copy_from_slice(b":date");
        date_hdr[6] = 8;
        date_hdr[7..15].copy_from_slice(&ms);
        let payload = inner.unwrap_or_default();
        let signature = aws.sign_event(keys, whole, &self.prior, &date_hdr, payload);
        let sig_bytes = hex_bytes_32(&signature);
        self.prior = signature;
        // Headers: `:chunk-signature` (1 + 16 + 1 + 2 + 32 = 52 bytes) + `:date` (15 bytes) = 67 bytes.
        const HEADERS_LEN: usize = 52 + 15;
        let total = PRELUDE + HEADERS_LEN + payload.len() + 4;
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&(total as u32).to_be_bytes());
        out.extend_from_slice(&(HEADERS_LEN as u32).to_be_bytes());
        let prelude_crc = crc32fast::hash(&out);
        out.extend_from_slice(&prelude_crc.to_be_bytes());
        out.push(16);
        out.extend_from_slice(b":chunk-signature");
        out.push(6);
        out.extend_from_slice(&32u16.to_be_bytes());
        out.extend_from_slice(&sig_bytes);
        out.extend_from_slice(&date_hdr);
        out.extend_from_slice(payload);
        let crc = crc32fast::hash(&out);
        out.extend_from_slice(&crc.to_be_bytes());
        out
    }
}

fn hex_bytes_32(hex: &str) -> [u8; 32] {
    let mut out = [0u8; 32];
    let bytes = hex.as_bytes();
    let nibble = |b: u8| match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => 0,
    };
    for (i, slot) in out.iter_mut().enumerate() {
        if 2 * i + 1 < bytes.len() {
            *slot = (nibble(bytes[2 * i]) << 4) | nibble(bytes[2 * i + 1]);
        }
    }
    out
}

/// The message one event goes up in, before it is signed: its JSON as
/// Bedrock's `chunk` shape (`{"bytes": base64}`).
pub fn chunk(event_json: &[u8]) -> Message {
    use base64::Engine;
    let encoded_len = base64::encoded_len(event_json.len(), true).unwrap_or(0);
    let mut payload = vec![0u8; 10 + encoded_len + 2];
    payload[..10].copy_from_slice(br#"{"bytes":""#);
    let written = base64::engine::general_purpose::STANDARD
        .encode_slice(event_json, &mut payload[10..10 + encoded_len])
        .unwrap_or(0);
    payload[10 + written..10 + written + 2].copy_from_slice(br#""}"#);
    payload.truncate(10 + written + 2);
    Message {
        headers: vec![
            (":message-type".into(), Value::String("event".into())),
            (":event-type".into(), Value::String("chunk".into())),
            (
                ":content-type".into(),
                Value::String("application/json".into()),
            ),
        ],
        payload,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn signer_keys() -> (Aws, Keys) {
        let keys = Keys::new(
            "AKIDEXAMPLE".into(),
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
            None,
        );
        (Aws::fixed("us-east-1", "bedrock", keys.clone()), keys)
    }

    // Bytes and signatures from the AWS SDK for Rust itself (aws-sigv4
    // 1.6.6 `sign_message` / `sign_empty_message`, aws-smithy-eventstream
    // 0.60 `write_message_to`), for the same event, keys, time and seed.
    const INNER: &str = "0000006b0000004b6ace012d0d3a6d6573736167652d747970650700056576656e740b3a6576656e742d747970650700056368756e6b0d3a636f6e74656e742d747970650700106170706c69636174696f6e2f6a736f6e7b226279746573223a226533303d227dd1a879ad";
    const OUTER: &str = "000000be0000004325007936103a6368756e6b2d7369676e61747572650600200e362e006e93cb1ee2b854666f27f1e36683ddf1bdaed2adec8a6a25e9085065053a6461746508000001a0d5ffa8a80000006b0000004b6ace012d0d3a6d6573736167652d747970650700056576656e740b3a6576656e742d747970650700056368756e6b0d3a636f6e74656e742d747970650700106170706c69636174696f6e2f6a736f6e7b226279746573223a226533303d227dd1a879ad209a6839";
    const END: &str = "0000005300000043f5447a58103a6368756e6b2d7369676e6174757265060020a0fdbb7c8460e5f41ecea8318947837ebb54cce2c2bbaa224a4d79b799c75596053a6461746508000001a0d5ffa8a89c44efe3";

    #[test]
    fn an_event_is_encoded_and_signed_byte_for_byte_as_the_aws_sdk_does() {
        let inner = chunk(b"{}").encode();
        assert_eq!(hex(&inner), INNER);
        let (aws, keys) = signer_keys();
        let mut signer = Signer::new("a".repeat(64));
        let at = UNIX_EPOCH + Duration::new(1_790_296_697, 500_000_000);
        assert_eq!(hex(&signer.wrap(&aws, &keys, at, Some(&inner))), OUTER);
        assert_eq!(hex(&signer.wrap(&aws, &keys, at, None)), END);
    }

    #[test]
    fn messages_are_read_back_whatever_pieces_they_come_in() {
        let bytes: Vec<u8> = (0..OUTER.len() / 2)
            .map(|i| u8::from_str_radix(&OUTER[2 * i..2 * i + 2], 16).unwrap())
            .collect();
        let mut decoder = Decoder::default();
        for piece in bytes.chunks(7) {
            assert_eq!(decoder.next(), Ok(None));
            decoder.push(piece);
        }
        let outer = decoder.next().unwrap().unwrap();
        assert_eq!(
            outer.header(":date"),
            Some(&Value::Timestamp(1_790_296_697_000))
        );
        let mut again = Decoder::default();
        again.push(&outer.payload);
        let inner = again.next().unwrap().unwrap();
        assert_eq!(inner.text(":event-type"), Some("chunk"));
        assert_eq!(inner.payload, br#"{"bytes":"e30="}"#);
        assert_eq!(decoder.next(), Ok(None));
    }

    #[test]
    fn a_damaged_message_is_refused() {
        let mut bytes = chunk(b"{}").encode();
        let last = bytes.len() - 5;
        bytes[last] ^= 1;
        let mut decoder = Decoder::default();
        decoder.push(&bytes);
        assert_eq!(decoder.next(), Err(Broken::MessageCrc));
        let mut decoder = Decoder::default();
        decoder.push(&[0, 0, 0, 16, 0, 0, 0, 0, 1, 2, 3, 4]);
        assert_eq!(decoder.next(), Err(Broken::PreludeCrc));
    }

    /// What a minute of mic costs to send: 1,875 frames of 32 ms, each
    /// base64'd into its event, framed and signed. `cargo test --release
    /// -p sonny-voice -- --ignored --nocapture send_cost`
    #[test]
    #[ignore]
    fn send_cost() {
        use base64::Engine;
        let (aws, keys) = signer_keys();
        let mut signer = Signer::new("a".repeat(64));
        let frame = vec![7u8; 1024];
        let started = std::time::Instant::now();
        let mut bytes = 0;
        for _ in 0..1875 {
            let b64 = base64::engine::general_purpose::STANDARD.encode(&frame);
            let event = serde_json::json!({"event": {"audioInput": {"promptName": "p", "contentName": "c", "content": b64}}});
            let inner = chunk(&serde_json::to_vec(&event).unwrap()).encode();
            bytes += signer
                .wrap(&aws, &keys, SystemTime::now(), Some(&inner))
                .len();
        }
        let spent = started.elapsed().as_secs_f64();
        println!(
            "send: {spent:.4} s of one core for 60 s of mic, {} KB up ({:.1} KB/s)",
            bytes / 1024,
            bytes as f64 / 1024.0 / 60.0
        );
    }
}
