use super::Database;
use crate::{Result, fail_with};
use rusqlite::params;
use serde_json::{Value, json};
use std::collections::HashSet;

/// Limit reader time even when none of the messages came from another bot.
const SCAN: usize = 2048;
const PAGE_BYTES: usize = 128 * 1024;

impl Database {
    /// The newest retained accepted/steered event per directed bot pair on
    /// this page. A client taking several pages keeps the first of each pair.
    pub fn message_pairs(
        &self,
        before_ms: i64,
        before: Option<i64>,
        limit: usize,
    ) -> Result<Value> {
        if !(1..=1024).contains(&limit) || before.is_some_and(|at| at < 1) {
            return fail_with(
                "invalid_pair_page",
                "limit must be 1 to 1024 and before a positive cursor",
            );
        }
        let snapshot = self.conn.unchecked_transaction()?;
        let top = match before {
            Some(at) => at - 1,
            None => self.cursor_since(before_ms)?,
        };
        // Two ordered walks of the existing index, merged on cursor. Selecting
        // only the sender and message avoids reading prompt text into Rust.
        let mut stmt = snapshot.prepare_cached(
            "SELECT id,bot,turn,kind,written_ms,json_extract(data,'$.from'),json_extract(data,'$.message')
             FROM events INDEXED BY events_kind_bot_cursor WHERE kind='accepted' AND id<=?1
             UNION ALL
             SELECT id,bot,turn,kind,written_ms,json_extract(data,'$.from'),json_extract(data,'$.message')
             FROM events INDEXED BY events_kind_bot_cursor WHERE kind='steered' AND id<=?1
             ORDER BY id DESC LIMIT ?2"
        )?;
        let mut rows = stmt.query(params![top, SCAN as i64])?;
        let mut seen = HashSet::new();
        let mut events = Vec::new();
        let mut bytes = 0;
        let mut before = None;
        for _ in 0..SCAN {
            let Some(row) = rows.next()? else {
                before = None;
                break;
            };
            let cursor: i64 = row.get(0)?;
            let written: Option<i64> = row.get(4)?;
            if let Some(at) = written.filter(|at| *at < before_ms)
                && let Some(raw) = row.get::<_, Option<String>>(5)?
            {
                let from: Value = serde_json::from_str(&raw)?;
                let bot: String = row.get(1)?;
                if let Some(by) = from["bot"].as_str()
                    && seen.insert((bot.clone(), by.to_owned()))
                {
                    let event = json!({"cursor":cursor, "bot":bot, "turn":row.get::<_, Option<i64>>(2)?,
                        "event":row.get::<_, String>(3)?, "written_ms":at,
                        "data":{"from":from,"message":row.get::<_, Option<i64>>(6)?}});
                    bytes += crate::output::encoded_len(&event)? + 1;
                    if bytes > PAGE_BYTES {
                        if events.is_empty() {
                            return fail_with(
                                "event_page_item_limit",
                                "one pair exceeds the page limit",
                            );
                        }
                        break;
                    }
                    events.push(event);
                }
            }
            before = Some(cursor);
            if events.len() == limit {
                break;
            }
        }
        drop(rows);
        drop(stmt);
        snapshot.commit()?;
        let mut page = json!({"next_before": before});
        page["events"] = Value::Array(events);
        Ok(page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn newest_directed_pairs_respect_the_cutoff_and_retained_events() {
        let db = Database::initialize(Connection::open_in_memory().unwrap()).unwrap();
        db.conn
            .execute_batch(
                r#"PRAGMA foreign_keys=OFF;
            INSERT INTO events(id,bot,turn,kind,data,written_ms) VALUES
            (1,'B',1,'accepted','{"from":{"bot":"A"}}',NULL),
            (2,'A',2,'steered','{"from":{"bot":"B"}}',10),
            (3,'B',3,'accepted','{"from":{"bot":"A"}}',10),
            (4,'B',4,'steered','{"from":{"bot":"A","turn":2},"message":6}',12),
            (5,'B',5,'accepted','{}',12),
            (6,'C',6,'queued','{"from":{"bot":"A"}}',12),
            (7,'C',7,'accepted','{"from":{"bot":"A"}}',13);"#,
            )
            .unwrap();
        let page = db.message_pairs(13, None, 10).unwrap();
        assert_eq!(
            page["events"][0],
            json!({"event":"steered","bot":"B","turn":4,"cursor":4,
            "written_ms":12,"data":{"from":{"bot":"A","turn":2},"message":6}})
        );
        assert_eq!(page["events"][1]["cursor"], 2);
        assert_eq!(page["events"].as_array().unwrap().len(), 2);
        assert!(page["next_before"].is_null());
        db.conn
            .execute("DELETE FROM events WHERE id=4", [])
            .unwrap();
        assert_eq!(
            db.message_pairs(13, None, 1).unwrap()["events"][0]["cursor"],
            3
        );
        assert!(
            db.message_pairs(10, None, 10).unwrap()["events"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_byte_limited_page_resumes_at_the_first_send_that_did_not_fit() {
        let db = Database::initialize(Connection::open_in_memory().unwrap()).unwrap();
        db.conn.execute_batch("PRAGMA foreign_keys=OFF;
            WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<1024)
            INSERT INTO events(id,bot,kind,data,written_ms)
            SELECT i,printf('bot%0100d',i),'steered',json_object('from',json_object('bot','source')),i FROM n;").unwrap();
        let first = db.message_pairs(i64::MAX, None, 1024).unwrap();
        let events = first["events"].as_array().unwrap();
        assert!(!events.is_empty() && events.len() < 1024);
        let before = first["next_before"].as_i64().unwrap();
        assert_eq!(events.last().unwrap()["cursor"], before);
        let next = db.message_pairs(i64::MAX, Some(before), 1024).unwrap();
        assert_eq!(next["events"][0]["cursor"], before - 1);
    }

    #[test]
    fn empty_sparse_pages_still_advance() {
        let db = Database::initialize(Connection::open_in_memory().unwrap()).unwrap();
        db.conn.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
        db.conn
            .execute(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<=?1)
            INSERT INTO events(id,bot,kind,data,written_ms) SELECT i,'B','accepted',
            CASE WHEN i=1 THEN '{\"from\":{\"bot\":\"A\"}}' ELSE '{}' END,i FROM n",
                [SCAN as i64],
            )
            .unwrap();
        let page = db.message_pairs(i64::MAX, None, 4).unwrap();
        assert_eq!(page, json!({"events":[],"next_before":2}));
        let page = db.message_pairs(i64::MAX, Some(2), 4).unwrap();
        assert_eq!(page["events"][0]["cursor"], 1);
        assert!(page["next_before"].is_null());
    }
}
