//! Framed `zstd` wire encoding for the daemon <-> client Unix socket.
//!
//! Frame layout: `[flags: u8][len: u32 BE][payload: len bytes]`
//! - `flags = 0x00`: raw UTF-8 containing one or more `\n`-terminated JSON lines.
//! - `flags = 0x01`: single level-1 zstd frame decompressing to one or more
//!   `\n`-terminated JSON lines.
//!
//! Compression contexts are reused via process-global single slots rather than
//! stored per connection, so idle connections hold zero compression state.
use std::io::{self, Cursor, Read};
use std::sync::Mutex;
use tokio::io::{AsyncRead, AsyncReadExt};

/// Wire encoding name advertised in `ready.wire` and requested in `hello.wire`.
pub const WIRE_ZSTD: &str = "zstd";
/// Payload is raw UTF-8 JSONL bytes.
pub const FLAG_RAW: u8 = 0x00;
/// Payload is a single zstd-compressed frame of UTF-8 JSONL bytes.
pub const FLAG_ZSTD: u8 = 0x01;
/// Frame header length: 1-byte flags + 4-byte big-endian payload length.
pub const HEADER_LEN: usize = 5;
/// Payloads shorter than this stay uncompressed (`FLAG_RAW`).
pub const COMPRESS_MIN: usize = 192;
/// Fast zstd compression level (~400–600 MB/s).
pub const LEVEL: i32 = 1;
/// Target upper bound for coalescing queued daemon output packets into one frame.
pub const MAX_BATCH: usize = 256 * 1024;
/// Daemon payloads at or above this size offload zstd work to a blocking thread.
pub const OFFLOAD_MIN: usize = 64 * 1024;
/// Maximum daemon -> client frame size (matches `output::MAX_EVENT`).
pub const MAX_DAEMON_FRAME: usize = 1024 * 1024;

static COMPRESSOR: Mutex<Option<zstd::bulk::Compressor<'static>>> = Mutex::new(None);
static DECOMPRESSOR: Mutex<Option<zstd::bulk::Decompressor<'static>>> = Mutex::new(None);

fn take_compressor() -> io::Result<zstd::bulk::Compressor<'static>> {
    if let Some(compressor) = COMPRESSOR.lock().unwrap_or_else(|e| e.into_inner()).take() {
        return Ok(compressor);
    }
    zstd::bulk::Compressor::new(LEVEL)
}

fn return_compressor(compressor: zstd::bulk::Compressor<'static>) {
    let mut slot = COMPRESSOR.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_none() {
        *slot = Some(compressor);
    }
}

fn take_decompressor() -> io::Result<zstd::bulk::Decompressor<'static>> {
    if let Some(decompressor) = DECOMPRESSOR
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        return Ok(decompressor);
    }
    zstd::bulk::Decompressor::new()
}

fn return_decompressor(decompressor: zstd::bulk::Decompressor<'static>) {
    let mut slot = DECOMPRESSOR.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_none() {
        *slot = Some(decompressor);
    }
}

/// Encode `raw` into one wire frame `[flags: u8][len: u32 BE][payload]`.
/// Uses `FLAG_ZSTD` at level 1 when `raw.len() >= COMPRESS_MIN` and
/// compression strictly shrinks the payload; otherwise uses `FLAG_RAW`.
pub fn encode(raw: &[u8]) -> Vec<u8> {
    assert!(
        u32::try_from(raw.len()).is_ok(),
        "wire frame exceeds u32::MAX"
    );
    if raw.len() >= COMPRESS_MIN
        && let Ok(mut compressor) = take_compressor()
    {
        let bound = zstd::compress_bound(raw.len());
        let mut buf = Vec::with_capacity(HEADER_LEN + bound);
        buf.resize(HEADER_LEN, 0);
        let mut cursor = Cursor::new(buf);
        cursor.set_position(HEADER_LEN as u64);
        let compressed = compressor.compress_to_buffer(raw, &mut cursor);
        return_compressor(compressor);
        let mut buf = cursor.into_inner();
        if let Ok(written) = compressed
            && written < raw.len()
        {
            buf[0] = FLAG_ZSTD;
            buf[1..HEADER_LEN].copy_from_slice(&(written as u32).to_be_bytes());
            return buf;
        }
        buf.truncate(HEADER_LEN);
        buf[0] = FLAG_RAW;
        buf[1..HEADER_LEN].copy_from_slice(&(raw.len() as u32).to_be_bytes());
        buf.extend_from_slice(raw);
        return buf;
    }
    let mut buf = Vec::with_capacity(HEADER_LEN + raw.len());
    buf.push(FLAG_RAW);
    buf.extend_from_slice(&(raw.len() as u32).to_be_bytes());
    buf.extend_from_slice(raw);
    buf
}

/// Validate a 5-byte frame header and return `(flags, payload_len)`.
pub fn parse_header(header: [u8; HEADER_LEN], max_wire: usize) -> io::Result<(u8, usize)> {
    let flags = header[0];
    if flags != FLAG_RAW && flags != FLAG_ZSTD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid wire frame flags: {flags:#04x}"),
        ));
    }
    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len > max_wire {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("wire frame length {len} exceeds limit {max_wire}"),
        ));
    }
    Ok((flags, len))
}

/// Decode an owned frame payload, enforcing `max_decompressed` to prevent
/// decompression bombs. Raw frames are returned without copying.
pub fn decode_owned(flags: u8, payload: Vec<u8>, max_decompressed: usize) -> io::Result<Vec<u8>> {
    match flags {
        FLAG_RAW => {
            if payload.len() > max_decompressed {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "raw frame length {} exceeds limit {max_decompressed}",
                        payload.len()
                    ),
                ));
            }
            Ok(payload)
        }
        FLAG_ZSTD => {
            if let Some(needed) = zstd::bulk::Decompressor::upper_bound(&payload)
                && needed > max_decompressed
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "zstd frame decompressed size {needed} exceeds limit {max_decompressed}"
                    ),
                ));
            }
            let mut decompressor = take_decompressor()?;
            let decoded = decompressor.decompress(&payload, max_decompressed);
            return_decompressor(decompressor);
            let out = decoded?;
            if out.len() > max_decompressed {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "zstd frame decompressed size {} exceeds limit {max_decompressed}",
                        out.len()
                    ),
                ));
            }
            Ok(out)
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid wire frame flags: {flags:#04x}"),
        )),
    }
}

/// Read one wire frame asynchronously, returning `Ok(None)` on clean EOF at a
/// frame boundary. Enforces `max_wire` before allocating and `max_decompressed`
/// before/during decompression.
pub async fn read_frame_async<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_wire: usize,
    max_decompressed: usize,
) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0u8; HEADER_LEN];
    let mut read = 0;
    while read < HEADER_LEN {
        let n = reader.read(&mut header[read..]).await?;
        if n == 0 {
            if read == 0 {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated wire frame header",
            ));
        }
        read += n;
    }
    let (flags, len) = parse_header(header, max_wire)?;
    if len == 0 {
        return Ok(Some(Vec::new()));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    decode_owned(flags, payload, max_decompressed).map(Some)
}

/// Read one wire frame synchronously, returning `Ok(None)` on clean EOF at a
/// frame boundary. Enforces `max_wire` before allocating and `max_decompressed`
/// before/during decompression.
pub fn read_frame_sync<R: Read>(
    reader: &mut R,
    max_wire: usize,
    max_decompressed: usize,
) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0u8; HEADER_LEN];
    let mut read = 0;
    while read < HEADER_LEN {
        match reader.read(&mut header[read..]) {
            Ok(0) => {
                if read == 0 {
                    return Ok(None);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated wire frame header",
                ));
            }
            Ok(n) => read += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    let (flags, len) = parse_header(header, max_wire)?;
    if len == 0 {
        return Ok(Some(Vec::new()));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    decode_owned(flags, payload, max_decompressed).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_payload_stays_raw_and_round_trips() {
        let raw = b"{\"id\":1,\"op\":\"stats\"}\n";
        assert!(raw.len() < COMPRESS_MIN);
        let frame = encode(raw);
        assert_eq!(frame[0], FLAG_RAW);
        assert_eq!(frame.len(), HEADER_LEN + raw.len());
        let mut cursor = Cursor::new(frame);
        let decoded = read_frame_sync(&mut cursor, 4096, 4096).unwrap().unwrap();
        assert_eq!(decoded, raw);
        assert!(read_frame_sync(&mut cursor, 4096, 4096).unwrap().is_none());
    }

    #[test]
    fn large_json_payload_compresses_past_75_percent_and_round_trips() {
        let mut raw = Vec::new();
        for n in 0..200 {
            raw.extend_from_slice(
                format!(
                    "{{\"event\":\"text_delta\",\"bot\":\"project.worker-{}\",\"turn\":42,\"cursor\":{},\"data\":{{\"text\":\"processing batch item\"}}}}\n",
                    n % 10,
                    1000 + n
                )
                .as_bytes(),
            );
        }
        let frame = encode(&raw);
        assert_eq!(frame[0], FLAG_ZSTD);
        let ratio = 1.0 - (frame.len() as f64 / raw.len() as f64);
        assert!(
            ratio >= 0.75,
            "expected >= 75% reduction, got {:.1}% ({} -> {})",
            ratio * 100.0,
            raw.len(),
            frame.len()
        );
        let mut cursor = Cursor::new(frame);
        let decoded = read_frame_sync(&mut cursor, raw.len(), raw.len())
            .unwrap()
            .unwrap();
        assert_eq!(decoded, raw);
    }

    #[test]
    fn incompressible_payload_falls_back_to_raw() {
        // Deterministic high-entropy bytes that zstd cannot shrink.
        let mut raw = Vec::with_capacity(512);
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..512 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            raw.push((state & 0xff) as u8);
        }
        let frame = encode(&raw);
        assert_eq!(frame[0], FLAG_RAW);
        assert_eq!(frame.len(), HEADER_LEN + raw.len());
        let mut cursor = Cursor::new(frame);
        let decoded = read_frame_sync(&mut cursor, 1024, 1024).unwrap().unwrap();
        assert_eq!(decoded, raw);
    }

    #[test]
    fn rejects_oversized_wire_frame_and_decompression_bombs() {
        // 1. Header declares wire length past max_wire.
        let mut bad_header = Vec::new();
        bad_header.push(FLAG_RAW);
        bad_header.extend_from_slice(&(2048u32).to_be_bytes());
        let err = read_frame_sync(&mut Cursor::new(&bad_header), 1024, 1024).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // 2. Invalid flags byte.
        let bad_flags = [0x02, 0, 0, 0, 4, b'a', b'b', b'c', b'd'];
        let err = read_frame_sync(&mut Cursor::new(&bad_flags), 1024, 1024).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // 3. Decompression bomb WITH content size header (small wire len, huge output).
        let huge = vec![b'a'; 128 * 1024];
        let frame = encode(&huge);
        assert_eq!(frame[0], FLAG_ZSTD);
        assert!(frame.len() < 256);
        let err = read_frame_sync(&mut Cursor::new(&frame), 4096, 4096).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // 4. Decompression bomb WITHOUT content size header (streaming zstd encoder).
        let mut stream_packed = Vec::new();
        {
            let mut enc = zstd::stream::write::Encoder::new(&mut stream_packed, 1).unwrap();
            io::Write::write_all(&mut enc, &huge).unwrap();
            enc.finish().unwrap();
        }
        assert!(zstd::bulk::Decompressor::upper_bound(&stream_packed).is_none());
        let mut bomb_frame = Vec::with_capacity(HEADER_LEN + stream_packed.len());
        bomb_frame.push(FLAG_ZSTD);
        bomb_frame.extend_from_slice(&(stream_packed.len() as u32).to_be_bytes());
        bomb_frame.extend_from_slice(&stream_packed);
        assert!(read_frame_sync(&mut Cursor::new(&bomb_frame), 4096, 4096).is_err());
    }

    #[tokio::test]
    async fn async_reader_handles_multiple_frames_and_clean_eof() {
        let first = b"{\"id\":1,\"result\":{}}\n";
        let second = format!("{{\"id\":2,\"result\":\"{}\"}}\n", "z".repeat(4096));
        let mut wire = encode(first);
        wire.extend_from_slice(&encode(second.as_bytes()));
        let mut cursor = Cursor::new(wire);
        assert_eq!(
            read_frame_async(&mut cursor, MAX_DAEMON_FRAME, MAX_DAEMON_FRAME)
                .await
                .unwrap()
                .unwrap(),
            first
        );
        assert_eq!(
            read_frame_async(&mut cursor, MAX_DAEMON_FRAME, MAX_DAEMON_FRAME)
                .await
                .unwrap()
                .unwrap(),
            second.as_bytes()
        );
        assert!(
            read_frame_async(&mut cursor, MAX_DAEMON_FRAME, MAX_DAEMON_FRAME)
                .await
                .unwrap()
                .is_none()
        );
    }
}
