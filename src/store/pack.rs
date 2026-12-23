//! Packed messages: an agent that has had no turn for a week has the items
//! of its turns kept as zstd frames, as Codex packs a rollout nobody has
//! touched for seven days (codex-rs/rollout: zstd, level 3, in the
//! background, and unpacked when read), and so are the arguments and
//! outputs of the steps its scripts ran in those turns. Packing is
//! lossless: every read gets the item back byte for byte, through the SQL
//! function `unpack` (see `unpacked!` in db.rs). An item is kept packed
//! only when that is smaller; nothing is cut, summarized, or left out.
use crate::{Error, Result};
use rusqlite::{Connection, functions::FunctionFlags};

/// Codex's level for the rollouts it packs.
const LEVEL: i32 = 3;
/// How long an agent goes without a turn before its items are packed:
/// Codex's seven days.
pub const IDLE_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// The bytes of items one batch reads, packs and writes, past its first
/// item: what a batch holds in memory, and what one writer job rewrites,
/// stay bounded however long a history is. At 1 MiB a writer job takes a
/// few milliseconds, so turns beside packing barely wait, and memory freed
/// after packing stays small (8 MiB left the daemon tens of MiB larger).
pub const BATCH_BYTES: usize = 1024 * 1024;

/// `item` packed, when that is smaller.
pub fn pack(packer: &mut zstd::bulk::Compressor<'_>, item: &[u8]) -> Result<Option<Vec<u8>>> {
    let packed = packer.compress(item)?;
    Ok((packed.len() < item.len()).then_some(packed))
}

/// A packer at Codex's level, for one batch.
pub fn packer() -> Result<zstd::bulk::Compressor<'static>> {
    Ok(zstd::bulk::Compressor::new(LEVEL)?)
}

/// The item `packed` holds, `len` bytes long.
pub fn unpack(packed: &[u8], len: usize) -> Result<Vec<u8>> {
    let item = zstd::bulk::decompress(packed, len)?;
    if item.len() != len {
        return Err(Error::new("store_item_unreadable"));
    }
    Ok(item)
}

/// A packed node's stored length as a size: a negative one is a corrupt row,
/// unreadable as SQL `unpack` finds it, not a length to allocate.
pub fn stored_len(len: i64) -> Result<usize> {
    usize::try_from(len).map_err(|_| Error::new("store_item_unreadable"))
}

/// The item `packed` holds, `len` bytes long, unpacked into `into` through
/// `unpacker`, made on first use, so a batch of reads makes one zstd context.
pub fn unpack_into<'a>(
    unpacker: &mut Option<zstd::bulk::Decompressor<'static>>,
    packed: &[u8],
    len: usize,
    into: &'a mut Vec<u8>,
) -> Result<&'a [u8]> {
    let unpacker = match unpacker {
        Some(unpacker) => unpacker,
        None => unpacker.insert(zstd::bulk::Decompressor::new()?),
    };
    into.clear();
    into.try_reserve(len)
        .map_err(|_| Error::new("store_item_unreadable"))?;
    if unpacker.decompress_to_buffer(packed, into)? != len {
        return Err(Error::new("store_item_unreadable"));
    }
    Ok(into)
}

/// `plain`, a file, packed into `into` as one zstd frame at Codex's level,
/// with its checksum and length, streamed on a worker per core as `zstd
/// -T0` does: what is held stays a few buffers' worth for each worker
/// however large the file. `into` is synced before this returns.
pub fn pack_file(plain: &std::path::Path, into: std::fs::File) -> std::io::Result<()> {
    let source = std::fs::File::open(plain)?;
    let size = source.metadata()?.len();
    let workers = std::thread::available_parallelism().map_or(1, |cores| cores.get());
    let mut packer = zstd::stream::write::Encoder::new(into, LEVEL)?;
    packer.multithread(workers as u32)?;
    packer.include_checksum(true)?;
    packer.set_pledged_src_size(Some(size))?;
    std::io::copy(
        &mut std::io::BufReader::with_capacity(1 << 20, source),
        &mut packer,
    )?;
    packer.finish()?.sync_all()
}

/// Whether the file `packed` (see [`pack_file`]) unpacks to exactly the
/// bytes of the file `plain`, read side by side a buffer at a time; the
/// frame's checksum is checked as it ends.
pub fn same_file(plain: &std::path::Path, packed: &std::path::Path) -> std::io::Result<bool> {
    use std::io::Read;
    /// Reads until `buffer` is full or the reader ends; how much it read.
    fn fill(reader: &mut impl Read, buffer: &mut [u8]) -> std::io::Result<usize> {
        let mut read = 0;
        while read < buffer.len() {
            match reader.read(&mut buffer[read..]) {
                Ok(0) => break,
                Ok(n) => read += n,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(read)
    }
    let mut plain = std::fs::File::open(plain)?;
    let mut unpacked = zstd::stream::read::Decoder::new(std::fs::File::open(packed)?)?;
    let (mut left, mut right) = (vec![0; 1 << 20], vec![0; 1 << 20]);
    loop {
        let read = fill(&mut plain, &mut left)?;
        if fill(&mut unpacked, &mut right)? != read || left[..read] != right[..read] {
            return Ok(false);
        }
        if read == 0 {
            return Ok(true);
        }
    }
}

/// `unpack(item,packed)` on `conn`: the item a packed node holds.
/// Reuses one zstd decompression context per connection, allocated lazily
/// on the first packed cell read so connections that never read packed rows
/// hold none.
pub fn unpacking(conn: &Connection) -> Result<()> {
    let unpacker = std::panic::AssertUnwindSafe(std::sync::Mutex::new(
        None::<zstd::bulk::Decompressor<'static>>,
    ));
    conn.create_scalar_function(
        "unpack",
        2,
        FunctionFlags::SQLITE_UTF8
            | FunctionFlags::SQLITE_DETERMINISTIC
            | FunctionFlags::SQLITE_INNOCUOUS,
        move |context| {
            let packed = context.get_raw(0).as_blob()?;
            let len = stored_len(context.get::<i64>(1)?)
                .map_err(|error| rusqlite::Error::UserFunctionError(Box::new(error)))?;
            let mut guard = unpacker.0.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            unpack_into(&mut guard, packed, len, &mut out)
                .map_err(|error| rusqlite::Error::UserFunctionError(Box::new(error)))?;
            Ok(out)
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_packed_file_reads_back_as_the_file_and_no_other() {
        let folder = std::env::temp_dir().join(format!("agent-pack-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let (plain, packed) = (folder.join("plain"), folder.join("packed"));
        // Past one buffer, so the reads side by side go round.
        let bytes: Vec<u8> = (0..3_000_000u32).map(|n| (n % 251) as u8).collect();
        std::fs::write(&plain, &bytes).unwrap();
        pack_file(&plain, std::fs::File::create(&packed).unwrap()).unwrap();
        assert!(std::fs::metadata(&packed).unwrap().len() < bytes.len() as u64);
        assert!(same_file(&plain, &packed).unwrap());
        assert_eq!(
            zstd::stream::decode_all(std::fs::File::open(&packed).unwrap()).unwrap(),
            bytes
        );
        // One byte changed, or one more at the end, is not the same.
        let mut changed = bytes.clone();
        changed[2_500_000] ^= 1;
        std::fs::write(&plain, &changed).unwrap();
        assert!(!same_file(&plain, &packed).unwrap());
        changed[2_500_000] ^= 1;
        changed.push(0);
        std::fs::write(&plain, &changed).unwrap();
        assert!(!same_file(&plain, &packed).unwrap());
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn an_item_reads_back_byte_for_byte() {
        let item = br#"{"type":"message","role":"user","content":[{"type":"input_text","text":"say it again, say it again, say it again"}]}"#;
        let packed = pack(&mut packer().unwrap(), item).unwrap().unwrap();
        assert!(packed.len() < item.len());
        assert_eq!(unpack(&packed, item.len()).unwrap(), item);
        let conn = Connection::open_in_memory().unwrap();
        unpacking(&conn).unwrap();
        let read: Vec<u8> = conn
            .query_row(
                "SELECT unpack(?1,?2)",
                rusqlite::params![packed, item.len() as i64],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(read, item);
    }

    #[test]
    fn an_item_packing_would_not_shrink_stays_plain() {
        assert_eq!(pack(&mut packer().unwrap(), b"{}").unwrap(), None);
    }

    #[test]
    fn a_wrong_length_is_refused() {
        let item = vec![b'a'; 4096];
        let packed = pack(&mut packer().unwrap(), &item).unwrap().unwrap();
        assert!(unpack(&packed, 4095).is_err());
    }

    #[test]
    fn unpack_udf_reuses_context_and_recovers_after_corrupt_inputs() {
        let conn = Connection::open_in_memory().unwrap();
        unpacking(&conn).unwrap();
        let mut comp = packer().unwrap();
        let payload_a = "alpha payload ".repeat(500);
        let payload_b = "beta payload ".repeat(900);
        let packed_a = pack(&mut comp, payload_a.as_bytes()).unwrap().unwrap();
        let packed_b = pack(&mut comp, payload_b.as_bytes()).unwrap().unwrap();

        let read = |blob: &[u8], len: i64| -> rusqlite::Result<Vec<u8>> {
            conn.query_row("SELECT unpack(?1, ?2)", rusqlite::params![blob, len], |r| {
                r.get(0)
            })
        };

        assert_eq!(
            read(&packed_a, payload_a.len() as i64).unwrap(),
            payload_a.as_bytes()
        );
        assert!(read(b"not-a-zstd-frame", 16).is_err());
        assert!(read(&packed_a, payload_a.len() as i64 - 1).is_err());
        assert!(read(&packed_a, -1).is_err());
        assert!(read(&packed_a, i64::MAX).is_err());
        assert_eq!(
            read(&packed_b, payload_b.len() as i64).unwrap(),
            payload_b.as_bytes()
        );
        assert_eq!(
            read(&packed_a, payload_a.len() as i64).unwrap(),
            payload_a.as_bytes()
        );
    }
}
