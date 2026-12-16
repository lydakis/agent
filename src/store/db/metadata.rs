//! Metadata: what a client keeps on a bot, under keys it names, such as
//! a title it shows. The daemon never reads it on a turn: it keeps it,
//! lists it with the bot, finds bots by one key and value, and copies it
//! to forks. What a bot holds is also kept on its row, as one object, so
//! a page of `bots` reads it with the rest of the row.
//!
//! Every change is kept too, in `metadata_changes`: one sent with a
//! message rides on it, by the message's id; one made alone is a row of
//! its own. A deleted bot's metadata and changes go with it.

use super::epoch_ms;
use crate::{Error, Result, fail_with};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// Changes to a bot's metadata, by key: a value as JSON text sets the key,
/// `None` removes it.
pub type Metadata = BTreeMap<String, Option<String>>;

/// The most bytes a key may have.
pub const KEY_BYTES: usize = 64;
/// The most bytes a bot's metadata may hold, its keys and values as JSON
/// text together.
pub const BYTES: usize = 4096;
/// The most bytes a bot's metadata takes as a JSON object: a key and
/// value of one byte each are six with their quotes, colon and comma.
pub const JSON_BYTES: usize = 3 * BYTES + 2;
/// The most bytes the changes of one message or `configure` take as a
/// JSON object: keys and values set as [`JSON_BYTES`], and keys removed,
/// a one-byte key being nine with its quotes, colon, `null` and comma.
pub const CHANGES_JSON_BYTES: usize = JSON_BYTES + 9 * BYTES;

/// `given`, as a client sends it, checked: each key 1 to 64 of
/// `A-Z a-z 0-9 . _ -`, and a `null` value removing its key. Keys and
/// values set that come to more than [`BYTES`], or keys removed that do,
/// are refused as they are read, so a large payload costs no more than
/// the limit.
pub fn checked(given: Map<String, Value>) -> Result<Metadata> {
    // Keys removed have room of their own: a bot holds no more of them.
    let (mut room, mut removing) = (BYTES, BYTES);
    given
        .into_iter()
        .map(|(key, value)| {
            let valid = !key.is_empty()
                && key.len() <= KEY_BYTES
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
            if !valid {
                return Err(Error::with(
                    "invalid_metadata",
                    format!("a metadata key is 1 to {KEY_BYTES} of A-Z a-z 0-9 . _ -"),
                ));
            }
            if value.is_null() {
                removing = removing
                    .checked_sub(key.len())
                    .ok_or_else(|| too_large(None))?;
                return Ok((key, None));
            }
            room = room.saturating_sub(key.len());
            let mut text = Vec::new();
            serde_json::to_writer(Writer(&mut text, &mut room), &value)
                .map_err(|_| too_large(None))?;
            Ok((key, Some(String::from_utf8(text).expect("JSON is UTF-8"))))
        })
        .collect()
}

/// A writer that fails once its room, the bytes left, is spent.
struct Writer<'a>(&'a mut Vec<u8>, &'a mut usize);

impl std::io::Write for Writer<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        *self.1 = self
            .1
            .checked_sub(bytes.len())
            .ok_or(std::io::ErrorKind::FileTooLarge)?;
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Metadata refused for holding more than [`BYTES`], `bytes` when known.
fn too_large(bytes: Option<i64>) -> Error {
    let error = Error::with(
        "metadata_limit",
        format!("a bot's metadata may hold up to {BYTES} bytes, its keys and values"),
    );
    match bytes {
        Some(bytes) => error.facts(serde_json::json!({"bytes":bytes})),
        None => error,
    }
}

/// One key and its value, which `bots` finds bots by.
pub fn wanted(given: Map<String, Value>) -> Result<(String, String)> {
    let mut checked = checked(given)?.into_iter();
    match (checked.next(), checked.next()) {
        (Some((key, Some(value))), None) => Ok((key, value)),
        _ => fail_with(
            "invalid_bot_filter",
            "metadata names one key and the value it has",
        ),
    }
}

/// `changes` as a client sent them, `null` for a key removed.
pub(super) fn echoed(changes: &Metadata) -> Result<Value> {
    let mut echoed = Map::new();
    for (key, value) in changes {
        let value = match value {
            Some(text) => serde_json::from_str(text)?,
            None => Value::Null,
        };
        echoed.insert(key.clone(), value);
    }
    Ok(Value::Object(echoed))
}

/// Make `changes` to `bot`'s metadata, refused whole if it would hold
/// more than [`BYTES`]. Kept in its changes with `message`, the message
/// it was sent with, as sent; made alone, only if it changed anything.
/// Whether it did.
pub(super) fn set(
    conn: &Connection,
    bot: i64,
    changes: &Metadata,
    message: Option<i64>,
) -> Result<bool> {
    let mut changed = false;
    for (key, value) in changes {
        changed |= match value {
            Some(value) => conn
                .prepare_cached(
                    "INSERT INTO metadata(bot_id,key,value) VALUES (?1,?2,?3)
                     ON CONFLICT(bot_id,key) DO UPDATE SET value=?3 WHERE value IS NOT ?3",
                )?
                .execute(params![bot, key, value])?,
            None => conn
                .prepare_cached("DELETE FROM metadata WHERE bot_id=? AND key=?")?
                .execute(params![bot, key])?,
        } > 0;
    }
    if changed {
        let bytes: i64 = conn
            .prepare_cached(
                "SELECT IFNULL(SUM(length(CAST(key AS BLOB))+length(CAST(value AS BLOB))),0)
                 FROM metadata WHERE bot_id=?",
            )?
            .query_row([bot], |r| r.get(0))?;
        if bytes > BYTES as i64 {
            return Err(too_large(Some(bytes)));
        }
        keep(conn, bot)?;
    }
    if changed || message.is_some() {
        conn.prepare_cached(
            "INSERT INTO metadata_changes(bot_id,message,changes,written_ms) VALUES (?,?,?,?)",
        )?
        .execute(params![
            bot,
            message,
            echoed(changes)?.to_string(),
            epoch_ms()
        ])?;
    }
    Ok(changed)
}

/// The changes `message` was sent with, if any.
pub(super) fn of_message(conn: &Connection, message: i64) -> Result<Option<Metadata>> {
    let changes: Option<String> = conn
        .prepare_cached("SELECT changes FROM metadata_changes WHERE message=?")?
        .query_row([message], |r| r.get(0))
        .optional()?;
    changes
        .map(|text| match serde_json::from_str(&text)? {
            Value::Object(given) => checked(given),
            _ => fail_with("storage_error", "metadata changes are an object"),
        })
        .transpose()
}

/// `bot`'s metadata, or none when it holds none.
pub(super) fn of(conn: &Connection, bot: i64) -> Result<Option<Value>> {
    let held: Option<String> = conn
        .prepare_cached("SELECT metadata FROM bots WHERE id=?")?
        .query_row([bot], |r| r.get(0))
        .optional()?
        .flatten();
    Ok(held.map(|text| serde_json::from_str(&text)).transpose()?)
}

/// What `bot` holds, as one object kept on its row for a page of `bots`
/// to read with it, `NULL` when it holds nothing.
fn keep(conn: &Connection, bot: i64) -> Result<()> {
    conn.prepare_cached(
        "UPDATE bots SET metadata=(SELECT json_group_object(key,json(value)) FROM metadata
            WHERE bot_id=?1 HAVING count(*)) WHERE id=?1",
    )?
    .execute([bot])?;
    Ok(())
}

/// `source`'s metadata copied to `fork`, kept as `fork`'s first change.
pub(super) fn forked(conn: &Connection, source: i64, fork: i64) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO metadata(bot_id,key,value) SELECT ?2,key,value FROM metadata WHERE bot_id=?1",
    )?
    .execute(params![source, fork])?;
    keep(conn, fork)?;
    conn.prepare_cached(
        "INSERT INTO metadata_changes(bot_id,message,changes,written_ms)
         SELECT ?1,NULL,json_group_object(key,json(value)),?2 FROM metadata WHERE bot_id=?1
         HAVING count(*)",
    )?
    .execute(params![fork, epoch_ms()])?;
    Ok(())
}
