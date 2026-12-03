//! PROTOTYPE, not for merge: a word index over history items, so
//! `history_search` finds whole words and ids without reading the history.
//!
//! One contentless FTS5 table, `history_words`, holds a row per node (its
//! rowid is the node's id). The text is the node's item as `history_read`
//! pages it (pictures' bytes and replay-only state out, a declined item as
//! it was first written), with its JSON escapes decoded, so `\nerror` is
//! the word `error`. A node belongs to one tree (its root's id), and every
//! word is indexed under its tree's key: a search reads only the words of
//! the tree its bot's history is in, however many other bots the store
//! holds, and a prefix (`error*`) merges only that tree's words. A match
//! is then checked against the bot's own chain (forks share a tree) and
//! against the view's text, as the scan does.
use crate::Result;
use rusqlite::{Connection, params};
use std::sync::atomic::{AtomicBool, Ordering};

/// Whether the store has the index; set when a store is opened or the
/// index is built.
pub static INDEXED: AtomicBool = AtomicBool::new(false);
/// For measuring: searches read the history as before, index or not.
pub static SCAN_ONLY: AtomicBool = AtomicBool::new(false);
/// Bytes of a word kept in the index: longer words (a base64 run, a
/// minified line) are cut, in the text and in a query alike, so a search
/// for one still finds it, as a prefix.
const WORD_BYTES: usize = 48;

/// Which index this process uses: the word index, or (AGENT_PROTO_TOKENIZE
/// =trigram) FTS5's trigram index over the view's JSON text as it is.
pub fn trigram() -> bool {
    std::env::var("AGENT_PROTO_TOKENIZE").is_ok_and(|t| t == "trigram")
}
pub fn table() -> &'static str {
    if trigram() { "history_trigrams" } else { "history_words" }
}

pub fn detail() -> String {
    std::env::var("AGENT_PROTO_DETAIL").unwrap_or_else(|_| "full".into())
}

pub fn create(conn: &Connection) -> Result<()> {
    conn.execute_batch(&format!(
        "CREATE VIRTUAL TABLE IF NOT EXISTS {} USING fts5(words, content='',
            contentless_delete=1, tokenize='{}', detail={})",
        table(),
        std::env::var("AGENT_PROTO_TOKENIZE").unwrap_or_else(|_| "unicode61".into()),
        detail()
    ))?;
    INDEXED.store(true, Ordering::Relaxed);
    Ok(())
}

pub fn exists(conn: &Connection) -> Result<bool> {
    let yes = conn
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)",
        )?
        .query_row([table()], |r| r.get(0))?;
    INDEXED.store(yes, Ordering::Relaxed);
    Ok(yes)
}

/// A tree's key: its root's id in base 36, eight characters.
fn key(tree: i64) -> String {
    let mut n = tree as u64;
    let mut out = [b'0'; 8];
    for at in (0..8).rev() {
        let d = (n % 36) as u8;
        out[at] = if d < 10 { b'0' + d } else { b'a' + d - 10 };
        n /= 36;
    }
    String::from_utf8(out.to_vec()).unwrap()
}

/// The words of `text` as unicode61 splits them: runs of letters and
/// numbers, folded to lower case, each cut to `WORD_BYTES`.
pub fn words(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut w = w.to_lowercase();
            if w.len() > WORD_BYTES {
                let mut end = WORD_BYTES;
                while !w.is_char_boundary(end) {
                    end -= 1;
                }
                w.truncate(end);
            }
            w
        })
}

/// JSON text with its escapes decoded, so escaped whitespace separates
/// words as it does in the value.
pub fn unescaped(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    let mut chars = json.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('u') => {
                let hex: String = chars.by_ref().take(4).collect();
                match u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                    Some(c) => out.push(c),
                    None => out.push(' '),
                }
            }
            Some('n' | 't' | 'r' | 'b' | 'f') => out.push(' '),
            Some(c) => out.push(c),
            None => {}
        }
    }
    out
}

/// What the index holds for a node of `tree` whose view is `view`.
pub fn indexed(tree: i64, view: &str) -> String {
    if trigram() {
        // The view's text as it is: a query matches it as the scan does.
        return view.to_string();
    }
    let key = if std::env::var_os("AGENT_PROTO_NOKEY").is_some() { String::new() } else { key(tree) };
    let text = unescaped(view);
    let mut out = String::with_capacity(text.len() + text.len() / 4);
    for w in words(&text) {
        out.push_str(&key);
        out.push_str(&w);
        out.push(' ');
    }
    out
}

/// The FTS5 query for `query` in `tree`: its words in order, the last a
/// prefix, or None when it has no word.
pub fn query(tree: i64, query: &str) -> Option<String> {
    if trigram() {
        // Every three characters of the query; fewer than three, no index.
        let chars: Vec<char> = query.chars().collect();
        if chars.len() < 3 {
            return None;
        }
        let mut grams: Vec<String> = chars
            .windows(3)
            .map(|w| format!("\"{}\"", w.iter().collect::<String>().replace('"', "\"\"")))
            .collect();
        grams.sort();
        grams.dedup();
        return Some(grams.join(" AND "));
    }
    let key = key(tree);
    let words: Vec<String> = words(query).map(|w| format!("{key}{w}")).collect();
    if words.is_empty() {
        return None;
    }
    // Without positions (detail=none or column) a phrase is not kept:
    // every word must be there, and the view's text decides.
    let detail = detail();
    Some(if detail == "full" {
        format!("\"{}\" *", words.join(" "))
    } else {
        let last = words.len() - 1;
        words
            .iter()
            .enumerate()
            .map(|(i, w)| if i == last { format!("\"{w}\" *") } else { format!("\"{w}\"") })
            .collect::<Vec<_>>()
            .join(" AND ")
    })
}

pub fn insert(conn: &Connection, node: i64, tree: i64, view: &str) -> Result<()> {
    if std::env::var_os("AGENT_PROTO_DRY").is_some() {
        std::hint::black_box(indexed(tree, view));
        return Ok(());
    }
    conn.prepare_cached(&format!("INSERT INTO {}(rowid,words) VALUES (?,?)", table()))?
        .execute(params![node, indexed(tree, view)])?;
    Ok(())
}

pub fn delete(conn: &Connection, node: i64) -> Result<()> {
    if INDEXED.load(Ordering::Relaxed) {
        conn.prepare_cached(&format!("DELETE FROM {} WHERE rowid=?", table()))?
            .execute([node])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn words_split_and_fold_as_unicode61() {
        let text = unescaped(r#"{"output":"line\nError: toolu_01ABC failedé"}"#);
        let w: Vec<_> = words(&text).collect();
        assert_eq!(w, ["output", "line", "error", "toolu", "01abc", "failedé"]);
        assert_eq!(key(35), "0000000z");
        assert_eq!(query(1, "toolu_01AB").unwrap(), "\"00000001toolu 0000000101ab\" *");
        assert_eq!(query(1, "->"), None);
    }
}
