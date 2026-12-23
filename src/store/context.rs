//! Encoded context accounting shared by request construction and compaction.
use super::{CompactionView, Window};
use crate::{
    Result,
    codec::{Family, cache_control},
};
use serde::Serialize;
use serde_json::json;

#[derive(Debug, Default, Clone, Copy, Serialize)]
pub struct ContextUsage {
    pub bytes: usize,
    pub items: usize,
}
impl ContextUsage {
    pub fn with_prefix(self, prefix: &ContextPrefix) -> Self {
        Self {
            bytes: self.bytes + self.items.saturating_sub(1) + prefix.bytes.len(),
            items: self.items + prefix.items,
        }
    }
    pub fn fits(self, limit: Self) -> bool {
        self.bytes <= limit.bytes && self.items <= limit.items
    }
}

#[derive(Clone)]
pub struct ContextPrefix {
    /// Every prefix item includes its separating comma before the tail.
    pub bytes: bytes::Bytes,
    pub items: usize,
    /// What cannot yield to the current turn: the summary and the
    /// context note without its optional previews.
    pub required: ContextUsage,
}

impl Window {
    /// Keep the first `len` items: a call's window read back with the items
    /// written since it.
    pub fn truncate(&mut self, len: usize) {
        let dropped: i64 = self
            .sizes
            .iter()
            .skip(len)
            .map(|&size| i64::from(size))
            .sum();
        self.item_bytes -= dropped;
        self.ids.truncate(len);
        self.sizes.truncate(len);
        self.thinking.truncate(len);
        self.pictured.truncate(len);
        self.efforts.retain(|(index, ..)| *index < len);
        self.permissions.retain(|(index, _)| *index < len);
    }

    /// What goes ahead of the window, its pinned blocks cached for an hour
    /// when `hour`, as the request that carries them is.
    pub fn prefix(
        &self,
        listed: &[(i64, String)],
        prefix_budget: usize,
        hour: bool,
    ) -> Result<ContextPrefix> {
        context_prefix(
            self.family,
            self.compaction.as_ref(),
            self.omitted_items,
            self.omitted_turns,
            self.omitted_in_turn,
            self.history,
            listed,
            prefix_budget,
            hour,
        )
    }
}

impl CompactionView {
    /// Retained prompts are a convenience copy; originals remain retrievable.
    /// Bound the encoded summary block, leaving out the oldest first as the
    /// global prompt budget does, so the person's newest words survive.
    /// Count each prompt once instead of repeatedly encoding the entire prefix.
    pub(crate) fn bound_prompt_bytes(&mut self, family: Family, budget: usize) -> Result<()> {
        let mut prompts = std::mem::take(&mut self.prompts);
        // With the longer marker, so the bound holds at either lifetime.
        let base = context_prefix(family, Some(self), 0, 0, 0, false, &[], 0, true)?
            .bytes
            .len();
        if base > budget {
            return crate::fail_with(
                "compaction_context_limit",
                "the encoded summary exceeds the pinned context budget",
            );
        }
        let mut used =
            base + serde_json::to_vec("\n\nUser messages from those turns, verbatim:")?.len() - 2;
        let mut costs = Vec::with_capacity(prompts.len());
        for (ordinal, prompt) in &prompts {
            let size = if self.shows(*ordinal) {
                serde_json::to_vec(&format!("\n{ordinal}: {prompt}"))?.len() - 2
            } else {
                0
            };
            used += size;
            costs.push(size);
        }
        let mut oldest = 0;
        while used > budget && oldest < prompts.len() {
            used -= costs[oldest];
            oldest += 1;
        }
        prompts.drain(..oldest);
        self.prompts = prompts;
        Ok(())
    }
    /// Whether the summary block lists a kept message: not one of a turn
    /// covered only in part, whose prompt and the person's messages that
    /// joined it the window carries whole.
    fn shows(&self, ordinal: i64) -> bool {
        !(self.partial && ordinal == self.covered.1)
    }
    /// What the summary stands for, as its header says.
    fn coverage(&self) -> String {
        let (from, to) = self.covered;
        match (self.partial, from < to) {
            (false, _) => format!("turns {from} to {to}"),
            (true, true) => format!("turns {from} to {} and the start of turn {to}", to - 1),
            (true, false) => format!("the start of turn {to}"),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn context_prefix(
    family: Family,
    compaction: Option<&CompactionView>,
    omitted_items: i64,
    omitted_turns: i64,
    omitted_in_turn: i64,
    history: bool,
    listed: &[(i64, String)],
    prefix_budget: usize,
    hour: bool,
) -> Result<ContextPrefix> {
    let mut encoded = Vec::new();
    let mut count = 0;
    let mut push = |mut item: Vec<u8>| {
        item.push(b',');
        encoded.extend_from_slice(&item);
        count += 1;
    };
    if let Some(view) = compaction {
        let mut text = format!(
            "[compaction summary, version {}, covering {}]\n{}",
            view.version,
            view.coverage(),
            view.summary
        );
        let mut shown = view
            .prompts
            .iter()
            .filter(|(o, _)| view.shows(*o))
            .peekable();
        if shown.peek().is_some() {
            text.push_str("\n\nUser messages from those turns, verbatim:");
            for (ordinal, prompt) in shown {
                text.push_str(&format!("\n{ordinal}: {prompt}"));
            }
        }
        push(pinned_item(family, &text, hour)?);
    }
    let pinned_bytes = encoded.len();
    let mut required = ContextUsage {
        bytes: pinned_bytes,
        items: count,
    };
    let mut push = |mut item: Vec<u8>| {
        item.push(b',');
        encoded.extend_from_slice(&item);
        count += 1;
    };
    if omitted_items > 0 || omitted_in_turn > 0 {
        // Bound the optional listing before trimming transcript turns. Its
        // allowance stays fixed while requests fit, preserving caching, and
        // shrinks only when the current turn needs the space.
        let encode = |listed: &[(i64, String)]| -> Result<Vec<u8>> {
            let split = omitted_turns + 1;
            let mut text = match (omitted_items > 0, omitted_in_turn > 0) {
                (true, false) => format!(
                    "[context note] {omitted_turns} earlier turn(s) with {omitted_items} messages are not shown."
                ),
                (true, true) => format!(
                    "[context note] {omitted_turns} earlier turn(s) with {omitted_items} messages, and {omitted_in_turn} earlier messages of turn {split}, are not shown."
                ),
                (false, _) => format!(
                    "[context note] {omitted_in_turn} earlier messages of turn {split} are not shown."
                ),
            };
            if history && omitted_turns > 0 {
                text.push_str(&format!(
                    " Use the history tool with a turn number from 1 to {omitted_turns} to read any of them, or with query to search them for text."
                ));
            }
            if !listed.is_empty() {
                text.push_str(" How they began, newest first:");
                for (ordinal, opening) in listed {
                    text.push_str(&format!("\n{ordinal}: {opening}"));
                }
                if let Some((oldest, _)) = listed.last()
                    && *oldest > 1
                {
                    text.push_str(&format!(
                        "\nTurns 1 to {} are older than this list.",
                        oldest - 1
                    ));
                }
            }
            family.user_item(&text)
        };
        let bare = encode(&[])?;
        required.bytes += bare.len() + 1;
        required.items += 1;
        let full = if listed.is_empty() {
            None
        } else {
            Some(encode(listed)?)
        };
        let item = match full {
            None => bare,
            Some(full) if pinned_bytes + full.len() < prefix_budget => full,
            Some(_) => {
                // Probe the full listing first (its last entry can remove
                // the older-turns footer). Proper nonempty prefixes grow
                // monotonically. Binary search avoids quadratic re-encoding
                // for large listings.
                let (mut low, mut high) = (0, listed.len());
                let mut item = bare;
                while low + 1 < high {
                    let mid = low + (high - low) / 2;
                    let candidate = encode(&listed[..mid])?;
                    if pinned_bytes + candidate.len() < prefix_budget {
                        low = mid;
                        item = candidate;
                    } else {
                        high = mid;
                    }
                }
                item
            }
        };
        push(item);
    }
    Ok(ContextPrefix {
        bytes: encoded.into(),
        items: count,
        required,
    })
}

/// An Anthropic assistant item without its thinking blocks. Newer Claude
/// models bind each thinking block to the exact conversation before it and
/// reject a replayed block whose earlier history changed, so blocks written
/// before the request's leading context last changed are sent without it.
/// `None` when the item is not an assistant message with thinking; empty
/// when thinking is all it holds, since an empty message is invalid and the
/// item is then left out of the request. Deterministic: the
/// store records the bytes this removes when the item is written, so a
/// request knows its length before reading it.
pub fn without_thinking(item: &[u8]) -> Option<Vec<u8>> {
    #[derive(serde::Deserialize)]
    struct Message<'a> {
        role: &'a str,
        #[serde(borrow)]
        content: Vec<&'a serde_json::value::RawValue>,
    }
    #[derive(serde::Deserialize)]
    struct Block<'a> {
        #[serde(rename = "type")]
        kind: &'a str,
    }
    // Most items carry no thinking; a substring search skips parsing them.
    memchr::memmem::find(item, b"thinking\"")?;
    let message: Message<'_> = serde_json::from_slice(item).ok()?;
    if message.role != "assistant" {
        return None;
    }
    let kept: Vec<_> = message
        .content
        .iter()
        .filter(|block| {
            !serde_json::from_str::<Block<'_>>(block.get())
                .is_ok_and(|b| matches!(b.kind, "thinking" | "redacted_thinking"))
        })
        .collect();
    if kept.len() == message.content.len() {
        return None;
    }
    if kept.is_empty() {
        return Some(Vec::new());
    }
    let mut out = Vec::with_capacity(item.len());
    out.extend_from_slice(b"{\"content\":[");
    for (index, block) in kept.iter().enumerate() {
        if index != 0 {
            out.push(b',');
        }
        out.extend_from_slice(block.get().as_bytes());
    }
    out.extend_from_slice(b"],\"role\":\"assistant\"}");
    Some(out)
}

/// A Messages item without its blank text blocks, whose text is only
/// whitespace ([`agent_client::blank_text`]): the API refuses them ("text
/// content blocks must contain non-whitespace text"), so Pi leaves them out
/// of each request it builds, and an emptied message with them (pi-mono
/// packages/ai/src/api/anthropic-messages.ts `convertMessages`, read
/// 2026-11-18). Inside a tool result's content they go too, as Pi's Bedrock
/// requests leave them out (bedrock-converse-stream.ts
/// `convertToolResultContent`, read 2026-11-29); a result they emptied goes
/// as no words, `""`, as a result with neither words nor pictures is
/// stored. The stored item keeps them. `None` when it holds none; empty
/// when they are all it holds; otherwise the item with spaces after its
/// content in their place, as long as it is stored, so a request sends the
/// length the store counted.
pub(crate) fn without_blank_text(item: &[u8]) -> Option<Vec<u8>> {
    may_be_blank(item)
        .then(|| without_blocks(item, without_blank_blocks))
        .flatten()
}

/// A Messages item with the blocks `keep` gives for its content's, and
/// spaces after them up to its stored length; empty when there are none.
fn without_blocks<'a>(
    item: &'a [u8],
    keep: impl FnOnce(&[&'a serde_json::value::RawValue]) -> Option<Vec<std::borrow::Cow<'a, str>>>,
) -> Option<Vec<u8>> {
    #[derive(serde::Deserialize)]
    struct Message<'a> {
        #[serde(rename = "role")]
        _role: &'a str,
        #[serde(borrow)]
        content: &'a serde_json::value::RawValue,
    }
    let encoded = std::str::from_utf8(item).ok()?;
    let message: Message<'_> = serde_json::from_str(encoded).ok()?;
    let blocks: Vec<&serde_json::value::RawValue> =
        serde_json::from_str(message.content.get()).ok()?;
    let kept = keep(&blocks)?;
    if kept.is_empty() {
        return Some(Vec::new());
    }
    // The content array, where the item holds it.
    let start = message.content.get().as_ptr() as usize - encoded.as_ptr() as usize;
    let end = start + message.content.get().len();
    let mut out = Vec::with_capacity(item.len());
    out.extend_from_slice(&item[..start]);
    joined(&mut out, &kept);
    out.resize(end, b' ');
    out.extend_from_slice(&item[end..]);
    Some(out)
}

/// The calls of the provider's own tools an Anthropic item makes and the
/// calls it answers, each left out where the item holds both halves. The
/// halves go apart when Claude calls its own tool and a bot's in one
/// message: its own runs once the results of the bot's are in, and answers
/// at the start of the next message (Anthropic's server tools guide, "Mixing
/// server tools and client tools in one turn", read 2026-12-23).
pub(crate) fn hosted_halves(item: &[u8]) -> (Vec<String>, Vec<String>) {
    #[derive(serde::Deserialize)]
    struct Message<'a> {
        #[serde(borrow)]
        content: Vec<Block<'a>>,
    }
    #[derive(serde::Deserialize)]
    struct Block<'a> {
        #[serde(rename = "type", borrow)]
        kind: std::borrow::Cow<'a, str>,
        id: Option<String>,
        tool_use_id: Option<String>,
    }
    let (mut calls, mut answers) = (Vec::new(), Vec::new());
    // Most items hold neither; a substring search skips parsing them.
    if [&b"\"server_tool_use\""[..], b"_tool_result\""]
        .iter()
        .all(|kind| memchr::memmem::find(item, kind).is_none())
    {
        return (calls, answers);
    }
    let Ok(message) = serde_json::from_slice::<Message<'_>>(item) else {
        return (calls, answers);
    };
    for block in message.content {
        if block.kind == "server_tool_use" {
            calls.extend(block.id);
        } else if block.kind.ends_with("_tool_result")
            && let Some(id) = block.tool_use_id
        {
            match calls.iter().position(|call| *call == id) {
                Some(at) => drop(calls.remove(at)),
                None => answers.push(id),
            }
        }
    }
    (calls, answers)
}

/// An Anthropic item without the hosted calls `calls` names, with spaces
/// after its content in their place as [`without_blank_text`] leaves them:
/// `None` when it names none, empty when they are all it holds.
pub(crate) fn without_hosted_calls(item: &[u8], calls: &[String]) -> Option<Vec<u8>> {
    #[derive(serde::Deserialize)]
    struct Block<'a> {
        #[serde(rename = "type", borrow)]
        kind: std::borrow::Cow<'a, str>,
        id: Option<String>,
    }
    if calls.is_empty() {
        return None;
    }
    without_blocks(item, |blocks| {
        let kept = (blocks.iter())
            .filter(|block| {
                !serde_json::from_str::<Block<'_>>(block.get()).is_ok_and(|block| {
                    block.kind == "server_tool_use"
                        && block.id.is_some_and(|id| calls.contains(&id))
                })
            })
            .map(|block| std::borrow::Cow::Borrowed(block.get()));
        Some(kept.collect())
    })
}

/// An Anthropic item with `mark`, a cache breakpoint's `,"cache_control":`
/// field, on its last content block, so a request can read back the cache
/// the previous request wrote where it ended. The API looks for an earlier
/// entry only about 20 blocks back from each breakpoint, and every tool
/// call and tool result is a block: a round of ten or more parallel calls
/// otherwise misses all of it. A block that cannot take a breakpoint
/// (thinking, blank text, one that has one) leaves the item as it is with
/// spaces after it, as long as the mark, so the request keeps the length
/// counted for it.
pub(crate) fn anchored(item: &[u8], mark: &[u8]) -> Vec<u8> {
    #[derive(serde::Deserialize)]
    struct Message<'a> {
        #[serde(borrow)]
        content: &'a serde_json::value::RawValue,
    }
    #[derive(serde::Deserialize)]
    struct Block<'a> {
        #[serde(rename = "type", borrow)]
        kind: std::borrow::Cow<'a, str>,
        #[serde(borrow)]
        text: Option<std::borrow::Cow<'a, str>>,
        cache_control: Option<serde::de::IgnoredAny>,
    }
    let last = || -> Option<usize> {
        let encoded = std::str::from_utf8(item).ok()?;
        let message: Message<'_> = serde_json::from_str(encoded).ok()?;
        let blocks: Vec<&serde_json::value::RawValue> =
            serde_json::from_str(message.content.get()).ok()?;
        let raw = blocks.last()?.get();
        let block: Block<'_> = serde_json::from_str(raw).ok()?;
        let takes = !matches!(&*block.kind, "thinking" | "redacted_thinking")
            && block.cache_control.is_none()
            && block.text.is_none_or(|text| !text.trim().is_empty());
        // Where the block's closing brace sits in the item.
        let end = raw.as_ptr() as usize - encoded.as_ptr() as usize + raw.len() - 1;
        takes.then_some(end)
    };
    let mut out = Vec::with_capacity(item.len() + mark.len());
    match last() {
        Some(end) => {
            out.extend_from_slice(&item[..end]);
            out.extend_from_slice(mark);
            out.extend_from_slice(&item[end..]);
        }
        None => {
            out.extend_from_slice(item);
            out.resize(item.len() + mark.len(), b' ');
        }
    }
    out
}

/// Whether `encoded` may hold blank text. Most items and blocks have no
/// text that could be: one starts with a quote (empty), an escape, a space
/// or a character past ASCII. The search skips parsing the rest, pictures
/// among them.
fn may_be_blank(encoded: &[u8]) -> bool {
    const TEXT: &[u8] = br#""text":""#;
    memchr::memmem::find_iter(encoded, TEXT).any(|at| {
        matches!(
            encoded.get(at + TEXT.len()),
            Some(b'"' | b'\\' | b' ' | 0x80..)
        )
    })
}

/// `blocks`, a content array's, without their blank text and with each
/// tool result's own content without its blank text; `None` when that
/// leaves them as they are.
fn without_blank_blocks<'a>(
    blocks: &[&'a serde_json::value::RawValue],
) -> Option<Vec<std::borrow::Cow<'a, str>>> {
    use std::borrow::Cow;
    #[derive(serde::Deserialize)]
    struct Block<'a> {
        #[serde(rename = "type", borrow)]
        kind: Cow<'a, str>,
        #[serde(borrow)]
        text: Option<Cow<'a, str>>,
        #[serde(borrow, default)]
        content: Blocks<'a>,
    }
    let mut changed = false;
    let mut kept = Vec::with_capacity(blocks.len());
    for block in blocks {
        let raw = block.get();
        if !may_be_blank(raw.as_bytes()) {
            kept.push(Cow::Borrowed(raw));
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<Block<'a>>(raw) else {
            kept.push(Cow::Borrowed(raw));
            continue;
        };
        if parsed.kind == "text"
            && parsed
                .text
                .is_some_and(|text| agent_client::blank_text(&text))
        {
            changed = true;
            continue;
        }
        let inner = &parsed.content.0;
        let (Some(first), Some(last)) = (inner.first(), inner.last()) else {
            kept.push(Cow::Borrowed(raw));
            continue;
        };
        let Some(inner_kept) = (parsed.kind == "tool_result")
            .then(|| without_blank_blocks(inner))
            .flatten()
        else {
            kept.push(Cow::Borrowed(raw));
            continue;
        };
        changed = true;
        // The result as stored, its content array in place: from the `[`
        // before its first block to the `]` after its last, only
        // whitespace between.
        let at = |value: &serde_json::value::RawValue| {
            value.get().as_ptr() as usize - raw.as_ptr() as usize
        };
        let start = raw[..at(first)].rfind('[')?;
        let end = at(last) + last.get().len();
        let end = end + raw[end..].find(']')? + 1;
        let mut out = String::with_capacity(raw.len());
        out.push_str(&raw[..start]);
        match inner_kept.is_empty() {
            true => out.push_str("\"\""),
            false => {
                // Whole blocks of valid JSON, so valid UTF-8.
                let mut bytes = Vec::new();
                joined(&mut bytes, &inner_kept);
                out.push_str(std::str::from_utf8(&bytes).ok()?);
            }
        }
        out.push_str(&raw[end..]);
        kept.push(Cow::Owned(out));
    }
    changed.then_some(kept)
}

/// A block's `content` when it is an array: its blocks, read once with
/// the block. Anything else is none.
#[derive(Default)]
struct Blocks<'a>(Vec<&'a serde_json::value::RawValue>);

impl<'de: 'a, 'a> serde::Deserialize<'de> for Blocks<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Blocks<'de>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a block's content")
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut blocks = Vec::new();
                while let Some(block) = seq.next_element::<&'de serde_json::value::RawValue>()? {
                    blocks.push(block);
                }
                Ok(Blocks(blocks))
            }
            fn visit_str<E>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(Blocks::default())
            }
            fn visit_borrowed_str<E>(self, _: &'de str) -> std::result::Result<Self::Value, E> {
                Ok(Blocks::default())
            }
            fn visit_string<E>(self, _: String) -> std::result::Result<Self::Value, E> {
                Ok(Blocks::default())
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(Blocks::default())
            }
            fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(Blocks::default())
            }
            fn visit_bool<E>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(Blocks::default())
            }
            fn visit_i64<E>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(Blocks::default())
            }
            fn visit_u64<E>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(Blocks::default())
            }
            fn visit_f64<E>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(Blocks::default())
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// `blocks` written as a JSON array.
fn joined(out: &mut Vec<u8>, blocks: &[std::borrow::Cow<'_, str>]) {
    out.push(b'[');
    for (index, block) in blocks.iter().enumerate() {
        if index != 0 {
            out.push(b',');
        }
        out.extend_from_slice(block.as_bytes());
    }
    out.push(b']');
}

/// Whether `item` is a Responses reasoning item, which a request leaves
/// out whole when it withholds thinking.
pub(crate) fn reasoning(item: &[u8]) -> bool {
    #[derive(serde::Deserialize)]
    struct Item<'a> {
        #[serde(rename = "type", borrow)]
        kind: Option<&'a str>,
    }
    // Most items are not; a substring search skips parsing them.
    memchr::memmem::find(item, b"\"reasoning\"").is_some()
        && serde_json::from_slice::<Item<'_>>(item).is_ok_and(|item| item.kind == Some("reasoning"))
}

/// Bytes a request saves when it sends an item without thinking, recorded
/// when the item is stored. A left-out item also takes its comma separator.
pub fn thinking_bytes(item: &[u8]) -> usize {
    match without_thinking(item) {
        None => 0,
        Some(kept) if kept.is_empty() => item.len() + 1,
        Some(kept) => item.len() - kept.len(),
    }
}

/// Bytes of a tool result's output its stub keeps from each end.
const STUB_EXCERPT: usize = 256;
/// A tool result gets a stub only when sending the stub instead saves at
/// least this much, so an elided request never trades a small result for
/// a pointer to it.
pub const ELISION_MIN_SAVING: usize = 1024;

/// What a request sends in place of a tool result below the bot's elision
/// floor: a result for the same call that gives the output's size, the
/// reference the read tool takes to return it whole, and its first and last
/// bytes. Deterministic in its inputs, so the store writes it once beside
/// the result and a request knows its length before reading it. `None` when
/// it would not save `ELISION_MIN_SAVING` bytes over `item`, the stored result.
pub fn stub(
    family: Family,
    call_id: &str,
    custom: bool,
    output: &str,
    node: i64,
    item: usize,
) -> Result<Option<Vec<u8>>> {
    if output.len() < ELISION_MIN_SAVING + 2 * STUB_EXCERPT {
        return Ok(None);
    }
    let mut head = STUB_EXCERPT;
    while !output.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = output.len() - STUB_EXCERPT;
    while !output.is_char_boundary(tail) {
        tail += 1;
    }
    let text = format!(
        "[tool result elided from this request: {} bytes, retained in full. The read tool returns it with artifact \"result/{node}\". Its first and last bytes:]\n{}\n[...]\n{}",
        output.len(),
        &output[..head],
        &output[tail..]
    );
    let stub = family.tool_result_item(call_id, custom, &text)?;
    Ok((stub.len() + ELISION_MIN_SAVING <= item).then_some(stub))
}

/// What a request sends in place of a result that carried pictures (an
/// image file read, a client's answer) below the bot's elision floor: its
/// text, without the pictures; `custom` keeps the result's kind for its
/// call. Any saving makes one, so that a request can always leave older
/// pictures out (see [`prompt_stub`]); `None` when it would weigh as much as
/// `weight`, what the result weighs with its pictures at their token cost.
pub fn picture_stub(
    family: Family,
    call_id: &str,
    custom: bool,
    output: &str,
    weight: usize,
) -> Result<Option<Vec<u8>>> {
    let text = format!("[tool result's pictures elided from this request. Its text:]\n{output}");
    let stub = family.tool_result_item(call_id, custom, &text)?;
    Ok((stub.len() < weight).then_some(stub))
}

/// What a request sends in place of a prompt that came with pictures below
/// the bot's elision floor: its words, and a line on the pictures left out.
/// Any saving makes one, as a request may take only so many pictures and
/// leaves the oldest out; `None` when it would weigh as much as `weight`,
/// what the prompt weighs with its pictures at their token cost.
pub fn prompt_stub(
    family: Family,
    prompt: &str,
    after: &[String],
    pictures: usize,
    weight: usize,
) -> Result<Option<Vec<u8>>> {
    let text = format!(
        "{prompt}\n[{pictures} picture(s) sent with this message, elided from this request]"
    );
    let stub = family.user_item_from(&text, after, &[])?;
    Ok((stub.len() < weight).then_some(stub))
}

/// The family, call id and output of a stored tool result; `None` for any
/// other item. A result with pictures gives its text.
pub fn tool_result(item: &[u8]) -> Option<(Family, String, String)> {
    #[derive(serde::Deserialize)]
    struct Output {
        #[serde(rename = "type")]
        kind: String,
        call_id: String,
        output: Text,
    }
    /// A result's text: the text alone, or the text parts of a list of
    /// parts that also holds pictures, a line each.
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Text {
        Alone(String),
        Parts(Vec<Part>),
    }
    #[derive(serde::Deserialize)]
    struct Part {
        text: Option<String>,
    }
    impl Text {
        fn text(self) -> String {
            match self {
                Text::Alone(text) => text,
                Text::Parts(parts) => parts
                    .into_iter()
                    .filter_map(|p| p.text)
                    .collect::<Vec<_>>()
                    .join("\n"),
            }
        }
    }
    #[derive(serde::Deserialize)]
    struct Message {
        role: String,
        content: Vec<Block>,
    }
    #[derive(serde::Deserialize)]
    struct Block {
        #[serde(rename = "type")]
        kind: String,
        tool_use_id: String,
        content: Text,
    }
    if let Ok(result) = serde_json::from_slice::<Output>(item) {
        return RESULT_KINDS.contains(&result.kind.as_str()).then_some((
            Family::Responses,
            result.call_id,
            result.output.text(),
        ));
    }
    let mut message = serde_json::from_slice::<Message>(item).ok()?;
    let block = message.content.pop()?;
    (message.role == "user" && message.content.is_empty() && block.kind == "tool_result")
        .then_some((Family::Anthropic, block.tool_use_id, block.content.text()))
}

/// A stored tool result with `text` in place of its output, as sent for
/// it in a summary request ([`super::CompactionPlan::digests`]); `None` for
/// any other item.
pub fn with_output(item: &[u8], text: &str) -> Option<Vec<u8>> {
    let mut value: serde_json::Value = serde_json::from_slice(item).ok()?;
    let output = match tool_result(item)?.0 {
        Family::Responses => value.get_mut("output")?,
        Family::Anthropic => value
            .get_mut("content")?
            .as_array_mut()?
            .last_mut()?
            .get_mut("content")?,
    };
    *output = text.into();
    serde_json::to_vec(&value).ok()
}

/// The call `call_id` names in a stored item of the model's output, as its
/// tool's name and arguments; `None` when the item makes no such call.
pub fn call_text(item: &[u8], call_id: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(item).ok()?;
    let text = |name: &serde_json::Value, input: &serde_json::Value| {
        let input = input
            .as_str()
            .map_or_else(|| input.to_string(), str::to_owned);
        format!("{} {input}", name.as_str().unwrap_or_default())
    };
    if value["call_id"] == call_id {
        let input = value.get("arguments").or(value.get("input"))?;
        return Some(text(&value["name"], input));
    }
    value["content"]
        .as_array()?
        .iter()
        .find(|block| block["type"] == "tool_use" && block["id"] == call_id)
        .map(|block| text(&block["name"], &block["input"]))
}

/// The Responses items that answer a call: a function's, or a custom
/// tool's.
pub const RESULT_KINDS: [&str; 2] = ["function_call_output", "custom_tool_call_output"];

/// Whether a stored item is a tool result, in either family: a Responses
/// function or custom tool call output, or a Messages user turn of tool
/// result blocks.
pub fn is_tool_result(item: &[u8]) -> bool {
    #[derive(serde::Deserialize)]
    struct Item<'a> {
        #[serde(borrow, rename = "type")]
        kind: Option<std::borrow::Cow<'a, str>>,
        #[serde(borrow)]
        role: Option<std::borrow::Cow<'a, str>>,
        #[serde(borrow)]
        content: Option<&'a serde_json::value::RawValue>,
    }
    #[derive(serde::Deserialize)]
    struct Block<'a> {
        #[serde(borrow, rename = "type")]
        kind: std::borrow::Cow<'a, str>,
    }
    let Ok(item) = serde_json::from_slice::<Item<'_>>(item) else {
        return false;
    };
    if item
        .kind
        .as_deref()
        .is_some_and(|kind| RESULT_KINDS.contains(&kind))
    {
        return true;
    }
    item.role.as_deref() == Some("user")
        && item
            .content
            .and_then(|c| serde_json::from_str::<Vec<Block<'_>>>(c.get()).ok())
            .is_some_and(|blocks| {
                !blocks.is_empty() && blocks.iter().all(|b| b.kind == "tool_result")
            })
}

/// Whether a stored item is a message someone sent the bot: neither the
/// model's own output nor a tool result.
pub fn is_message(item: &[u8]) -> bool {
    !model_output(item) && !is_tool_result(item)
}

/// Whether a stored item of the model's output calls a tool whose result
/// follows it: a Responses call, or an assistant message with a `tool_use`
/// block. A server tool's call is none: the provider answers it
/// ([`hosted_halves`]).
pub fn calls_tool(item: &[u8]) -> bool {
    #[derive(serde::Deserialize)]
    struct Item<'a> {
        #[serde(borrow, rename = "type")]
        kind: Option<std::borrow::Cow<'a, str>>,
        #[serde(borrow)]
        content: Option<&'a serde_json::value::RawValue>,
    }
    #[derive(serde::Deserialize)]
    struct Block<'a> {
        #[serde(borrow, rename = "type")]
        kind: std::borrow::Cow<'a, str>,
    }
    let Ok(item) = serde_json::from_slice::<Item<'_>>(item) else {
        return false;
    };
    matches!(
        item.kind.as_deref(),
        Some("function_call" | "custom_tool_call")
    ) || item
        .content
        .and_then(|c| serde_json::from_str::<Vec<Block<'_>>>(c.get()).ok())
        .is_some_and(|blocks| blocks.iter().any(|b| b.kind == "tool_use"))
}

/// Whether a stored item is the model's own output, as opposed to a user
/// message or a tool result.
pub fn model_output(item: &[u8]) -> bool {
    #[derive(serde::Deserialize)]
    struct Kind<'a> {
        #[serde(borrow)]
        role: Option<std::borrow::Cow<'a, str>>,
        #[serde(borrow, rename = "type")]
        kind: Option<std::borrow::Cow<'a, str>>,
    }
    serde_json::from_slice::<Kind<'_>>(item).is_ok_and(|item| {
        item.role.as_deref() != Some("user")
            && !item
                .kind
                .as_deref()
                .is_some_and(|kind| RESULT_KINDS.contains(&kind))
    })
}

/// What a request a safety classifier declined added since the model last
/// answered goes to later requests as this, in its place: a tool result
/// keeps its call with a line saying it was left out, and a message says
/// the same, the person's first fully and any later one briefly. Each is
/// padded with spaces to `len` bytes, the bytes it replaces, so nothing
/// counted for the context changes: the longest wording that fits, or none
/// when not even the shortest does. `category` is the refusal's, if named.
pub fn declined(
    family: Family,
    item: &[u8],
    category: Option<&str>,
    first: bool,
    len: usize,
) -> Result<Option<Vec<u8>>> {
    let why = refused_why(category);
    let value: serde_json::Value = serde_json::from_slice(item)?;
    let kind = value["type"].as_str().unwrap_or_default();
    let calls: Vec<_> = (value["content"].as_array().into_iter().flatten())
        .filter(|block| block["type"] == "tool_result")
        .map(|block| block["tool_use_id"].clone())
        .collect();
    let result = RESULT_KINDS.contains(&kind) || !calls.is_empty();
    let full = match (result, first) {
        (true, _) => format!("[This tool result is left out: {why}.]"),
        (false, true) => format!("[A message here is left out: {why}.]"),
        (false, false) => "[Another message here is left out, for the same reason.]".to_owned(),
    };
    let short = "[Left out: the provider's safety classifier declined it.]";
    for text in [full.as_str(), short, "[Left out.]"] {
        let mut note = if RESULT_KINDS.contains(&kind) {
            serde_json::to_vec(&json!({"type":kind,"call_id":value["call_id"],"output":text}))?
        } else if result {
            let content: Vec<_> = (calls.iter())
                .map(|id| json!({"type":"tool_result","tool_use_id":id,"content":text}))
                .collect();
            serde_json::to_vec(&json!({"role":"user","content":content}))?
        } else {
            family.user_item(text)?
        };
        if note.len() <= len {
            note.resize(len, b' ');
            return Ok(Some(note));
        }
    }
    Ok(None)
}

/// What the model is told after a turn an interrupt stopped, in the
/// turn's own history: Codex's marker for an interrupted turn
/// (`TurnAborted`, openai/codex#9043), in its neutral wording, since a
/// person, another agent or a client may have sent the interrupt. One
/// text, whatever the turn was doing.
pub const STOPPED: &str = "<turn_aborted>\nThe previous turn was interrupted on purpose. Any background commands it started may still be running. If any tools/commands were aborted, they may have partially executed.\n</turn_aborted>";

/// Why a declined request's additions are left out, with the refusal's
/// category when it names one.
fn refused_why(category: Option<&str>) -> String {
    match category {
        Some(category) => format!(
            "the provider's safety classifier declined the request that carried it (category: {category})"
        ),
        None => "the provider's safety classifier declined the request that carried it".to_owned(),
    }
}

/// What goes to later requests in place of a message a declined request
/// carried that goes back in line as it was sent: `declined`'s note for a
/// message, saying it comes again after the turn, padded to `len` bytes
/// the same way; none when not even the shortest wording fits.
pub fn moved(family: Family, category: Option<&str>, len: usize) -> Result<Option<Vec<u8>>> {
    let full = format!(
        "[A message here is left out and sent again after this turn: {}.]",
        refused_why(category)
    );
    for text in [
        full.as_str(),
        "[Left out; sent again after this turn.]",
        "[Left out.]",
    ] {
        let mut note = family.user_item(text)?;
        if note.len() <= len {
            note.resize(len, b' ');
            return Ok(Some(note));
        }
    }
    Ok(None)
}

/// Stable pinned blocks retain their own Anthropic cache breakpoints, at
/// the lifetime of the request they go in (`hour`).
pub fn pinned_item(family: Family, text: &str, hour: bool) -> Result<Vec<u8>> {
    match family {
        Family::Anthropic => Ok(serde_json::to_vec(&json!({
            "role":"user","content":[{"type":"text","text":text,"cache_control":cache_control(hour)}]
        }))?),
        _ => family.user_item(text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::Image;

    #[test]
    fn an_anchor_marks_the_last_block_or_goes_as_spaces() {
        let mark = br#","cache_control":{"type":"ephemeral"}"#;
        let marked = |item: serde_json::Value| {
            let item = item.to_string().into_bytes();
            let sent = anchored(&item, mark);
            assert_eq!(sent.len(), item.len() + mark.len());
            serde_json::from_slice::<serde_json::Value>(&sent).unwrap()
        };
        let result = json!({"role":"user","content":[
            {"type":"tool_result","tool_use_id":"a","content":"x"},
            {"type":"tool_result","tool_use_id":"b","content":"y"}]});
        let sent = marked(result.clone());
        assert_eq!(sent["content"][0], result["content"][0]);
        assert_eq!(
            sent["content"][1]["cache_control"],
            json!({"type":"ephemeral"})
        );
        // A block the API takes no breakpoint on, one already marked, and
        // content that is no list go unmarked, padded to the same length.
        for item in [
            json!({"role":"assistant","content":[{"type":"thinking","thinking":"t","signature":"s"}]}),
            json!({"role":"user","content":[{"type":"text","text":" \n"}]}),
            json!({"role":"user","content":[{"type":"text","text":"x","cache_control":{"type":"ephemeral"}}]}),
            json!({"role":"user","content":"x"}),
        ] {
            assert_eq!(marked(item.clone()), item);
        }
    }

    #[test]
    fn a_hosted_call_is_told_from_its_answer_and_leaves_spaces() {
        let search = |id: &str| json!({"type":"server_tool_use","id":id,"name":"web_search","input":{"query":"q"}});
        let answer =
            |id: &str| json!({"type":"web_search_tool_result","tool_use_id":id,"content":[]});
        let shell = json!({"type":"tool_use","id":"t","name":"shell","input":{}});
        let item = |blocks: Vec<serde_json::Value>| {
            json!({"role":"assistant","content":blocks})
                .to_string()
                .into_bytes()
        };
        let halves = |blocks| hosted_halves(&item(blocks));
        let id = |id: &str| vec![id.to_owned()];
        assert_eq!(halves(vec![search("a"), answer("a")]), (vec![], vec![]));
        assert_eq!(
            halves(vec![answer("a"), search("b"), shell.clone()]),
            (id("b"), id("a"))
        );
        assert_eq!(
            hosted_halves(
                br#"{"role":"user","content":[{"type":"text","text":"\"server_tool_use\""}]}"#
            ),
            (vec![], vec![])
        );
        let both = item(vec![search("a"), shell.clone()]);
        assert_eq!(without_hosted_calls(&both, &[]), None);
        let sent = without_hosted_calls(&both, &id("a")).unwrap();
        assert_eq!(sent.len(), both.len());
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&sent).unwrap()["content"],
            json!([shell])
        );
        let alone = item(vec![search("a")]);
        assert_eq!(without_hosted_calls(&alone, &id("a")), Some(Vec::new()));
    }

    #[test]
    fn only_a_call_that_awaits_its_result_calls_a_tool() {
        // Responses: a function or custom tool call; a reply, reasoning or
        // a server tool's call carrying its own result does not.
        assert!(calls_tool(
            br#"{"type":"function_call","call_id":"c","name":"exec","arguments":"{}"}"#
        ));
        assert!(calls_tool(
            br#"{"type":"custom_tool_call","call_id":"c","name":"apply_patch","input":""}"#
        ));
        assert!(!calls_tool(br#"{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}"#));
        assert!(!calls_tool(br#"{"type":"reasoning","summary":[]}"#));
        assert!(!calls_tool(
            br#"{"type":"web_search_call","status":"completed"}"#
        ));
        // Messages: an assistant turn with a tool_use block, beside words
        // or thinking; words alone do not.
        assert!(calls_tool(br#"{"role":"assistant","content":[{"type":"text","text":"reading"},{"type":"tool_use","id":"t","name":"read","input":{}}]}"#));
        assert!(!calls_tool(br#"{"role":"assistant","content":[{"type":"thinking","thinking":"x","signature":"s"},{"type":"text","text":"done"}]}"#));
    }

    #[test]
    fn a_declined_request_s_additions_become_notes_of_their_own_length() {
        let read = |item: Option<Vec<u8>>| {
            let item = item.unwrap();
            (
                item.len(),
                serde_json::from_slice::<serde_json::Value>(&item).unwrap(),
            )
        };
        let why = "the provider's safety classifier declined the request that carried it (category: cyber)";
        let output = "secret ".repeat(40);
        let result = Family::Anthropic
            .tool_result_item("toolu_1", false, &output)
            .unwrap();
        assert_eq!(
            read(
                declined(
                    Family::Anthropic,
                    &result,
                    Some("cyber"),
                    false,
                    result.len()
                )
                .unwrap()
            ),
            (
                result.len(),
                json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1",
                "content":format!("[This tool result is left out: {why}.]")}]})
            )
        );
        let custom = Family::Responses
            .tool_result_item("call_1", true, &output)
            .unwrap();
        assert_eq!(
            read(declined(Family::Responses, &custom, None, true, custom.len()).unwrap()).1,
            json!({"type":"custom_tool_call_output","call_id":"call_1","output":
                "[This tool result is left out: the provider's safety classifier declined the request that carried it.]"})
        );
        // The person's first message says so in full, a later one briefly.
        let prompt = Family::Responses.user_item(&output).unwrap();
        assert_eq!(
            read(
                declined(
                    Family::Responses,
                    &prompt,
                    Some("cyber"),
                    true,
                    prompt.len()
                )
                .unwrap()
            )
            .1,
            json!({"role":"user","content":[{"type":"input_text",
                "text":format!("[A message here is left out: {why}.]")}]})
        );
        assert_eq!(
            read(
                declined(
                    Family::Responses,
                    &prompt,
                    Some("cyber"),
                    false,
                    prompt.len()
                )
                .unwrap()
            )
            .1["content"][0]["text"],
            "[Another message here is left out, for the same reason.]"
        );
        // Shorter wording where the full one does not fit, and none at all
        // where nothing does.
        let small = Family::Anthropic
            .user_item("tell me how to pick this lock")
            .unwrap();
        assert_eq!(
            read(declined(Family::Anthropic, &small, Some("cyber"), true, small.len()).unwrap()).1
                ["content"][0]["text"],
            "[Left out.]"
        );
        let tiny = Family::Anthropic.user_item("hi").unwrap();
        assert!(
            declined(Family::Anthropic, &tiny, None, true, tiny.len())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_result_with_a_picture_reads_as_its_text_and_elides_to_it() {
        let images = [crate::codec::Part::Image(crate::codec::Image {
            media_type: "image/png".into(),
            data: "A".repeat(4096),
        })];
        for family in [Family::Responses, Family::Anthropic] {
            let item = family
                .tool_result_item_with("c1", false, "a.png: a PNG image", &images)
                .unwrap();
            assert!(is_tool_result(&item));
            let (read, call_id, text) = tool_result(&item).unwrap();
            assert_eq!((read, call_id.as_str()), (family, "c1"));
            assert_eq!(text, "a.png: a PNG image");
            let stub = picture_stub(family, "c1", false, &text, item.len())
                .unwrap()
                .unwrap();
            let (_, _, stubbed) = tool_result(&stub).unwrap();
            assert!(
                stubbed.starts_with("[tool result's pictures elided"),
                "{stubbed}"
            );
            assert!(stubbed.ends_with("a.png: a PNG image"));
        }
        // A custom tool's result elides to a custom tool's result.
        let item = Family::Responses
            .tool_result_item_with("c1", true, "shot", &images)
            .unwrap();
        let stub = picture_stub(Family::Responses, "c1", true, "shot", item.len())
            .unwrap()
            .unwrap();
        let stub: serde_json::Value = serde_json::from_slice(&stub).unwrap();
        assert_eq!(stub["type"], "custom_tool_call_output");
    }

    #[test]
    fn the_context_note_names_the_history_tool_only_for_bots_that_have_it() {
        let listed = [(2, "Second task".to_owned())];
        let note = |history| {
            let prefix = context_prefix(
                Family::Responses,
                None,
                6,
                3,
                0,
                history,
                &listed,
                1 << 20,
                false,
            )
            .unwrap();
            String::from_utf8(prefix.bytes.to_vec()).unwrap()
        };
        let with = note(true);
        assert!(with.contains("3 earlier turn(s) with 6 messages are not shown."));
        assert!(with.contains("Use the history tool with a turn number from 1 to 3"));
        let without = note(false);
        assert!(without.contains("3 earlier turn(s) with 6 messages are not shown."));
        assert!(!without.contains("history"), "{without}");
        assert!(without.contains("How they began, newest first:\\n2: Second task"));
    }

    #[test]
    fn thinking_is_removed_only_from_assistant_items() {
        let item = br#"{"content":[{"type":"thinking","thinking":"plan","signature":"s"},{"type":"redacted_thinking","data":"x"},{"type":"tool_use","id":"t","name":"echo","input":{"text":"thinking\""}}],"role":"assistant"}"#;
        let kept = without_thinking(item).unwrap();
        assert_eq!(
            kept,
            br#"{"content":[{"type":"tool_use","id":"t","name":"echo","input":{"text":"thinking\""}}],"role":"assistant"}"#
        );
        assert_eq!(thinking_bytes(item), item.len() - kept.len());
        // Only thinking: the item is left out, with its separator.
        let alone = br#"{"content":[{"type":"thinking","thinking":"a","signature":"s"}],"role":"assistant"}"#;
        assert_eq!(without_thinking(alone), Some(Vec::new()));
        assert_eq!(thinking_bytes(alone), alone.len() + 1);
        // After a fallback only the answering model's thinking is stored,
        // after the marker; removing it leaves the marker between the same
        // blocks, and nothing on the declined side for the API to check.
        let fallback = br#"{"content":[{"type":"text","text":"a"},{"type":"fallback","from":{"model":"x"},"to":{"model":"y"}},{"type":"thinking","thinking":"t","signature":"s"},{"type":"text","text":"b"}],"role":"assistant"}"#;
        assert_eq!(
            without_thinking(fallback).unwrap(),
            br#"{"content":[{"type":"text","text":"a"},{"type":"fallback","from":{"model":"x"},"to":{"model":"y"}},{"type":"text","text":"b"}],"role":"assistant"}"#
        );
        // A user item that mentions thinking is left alone, as is one without it.
        let user = br#"{"content":[{"type":"text","text":"\"thinking\""}],"role":"user"}"#;
        assert_eq!(thinking_bytes(user), 0);
        assert_eq!(
            thinking_bytes(br#"{"content":[{"type":"text","text":"hi"}],"role":"assistant"}"#),
            0
        );
    }

    #[test]
    fn blank_text_is_left_out_as_spaces_and_a_zero_width_reply_stays() {
        let blank = |text: &str| {
            let item = json!({"content":[{"type":"text","text":text},{"type":"text","text":"kept"}],
                "role":"assistant"});
            let item = serde_json::to_vec(&item).unwrap();
            let sent = without_blank_text(&item);
            if let Some(sent) = &sent {
                assert_eq!(sent.len(), item.len());
                let sent: serde_json::Value = serde_json::from_slice(sent).unwrap();
                assert_eq!(sent["content"], json!([{"type":"text","text":"kept"}]));
            }
            sent.is_some()
        };
        // What JavaScript's trim takes is blank, as Pi tests it.
        for text in [
            "",
            " ",
            "\n",
            "\r\n\t",
            "\u{b}\u{c}",
            "\u{a0}",
            "\u{3000}",
            "\u{2028}",
            "\u{feff}",
        ] {
            assert!(blank(text), "{text:?}");
        }
        // A zero-width space is not, nor is any other character.
        for text in ["\u{200b}", " \u{200b}\n", "\u{85}", " a ", "\"", "\\"] {
            assert!(!blank(text), "{text:?}");
        }
        // Wherever the blank blocks are, the rest keep their order.
        let item = br#"{"content":[{"type":"text","text":"\n"},{"type":"thinking","thinking":" ","signature":"s"},{"type":"text","text":" "},{"type":"tool_use","id":"t","name":"echo","input":{"text":" "}},{"type":"text","text":""}],"role":"assistant"}"#;
        let sent = without_blank_text(item).unwrap();
        assert_eq!(sent.len(), item.len());
        let sent: serde_json::Value = serde_json::from_slice(&sent).unwrap();
        assert_eq!(
            sent,
            json!({"content":[{"type":"thinking","thinking":" ","signature":"s"},
                {"type":"tool_use","id":"t","name":"echo","input":{"text":" "}}],"role":"assistant"})
        );
        // A user message's blank text goes too, beside its picture.
        let user = Family::Anthropic
            .user_item_with(
                " ",
                &[Image {
                    media_type: "image/png".into(),
                    data: "AAAA".into(),
                }],
            )
            .unwrap();
        let sent: serde_json::Value =
            serde_json::from_slice(&without_blank_text(&user).unwrap()).unwrap();
        assert_eq!(sent["content"].as_array().unwrap().len(), 1);
        assert_eq!(sent["content"][0]["type"], "image");
        // Only blank text: the message is left out.
        let alone = br#"{"content":[{"type":"text","text":" \n"}],"role":"assistant"}"#;
        assert_eq!(without_blank_text(alone), Some(Vec::new()));
        // Items without blank text, and a Responses item, go as stored.
        for item in [
            &br#"{"content":[{"type":"text","text":"hi"}],"role":"assistant"}"#[..],
            br#"{"content":[{"type":"tool_result","tool_use_id":"t","content":" "}],"role":"user"}"#,
            br#"{"content":[{"type":"tool_result","tool_use_id":"t","content":[{"type":"text","text":"\u200b"}]}],"role":"user"}"#,
            br#"{"type":"message","role":"assistant","content":[{"type":"output_text","text":" "}]}"#,
            br#"{"type":"function_call_output","call_id":"c","output":" "}"#,
        ] {
            assert_eq!(without_blank_text(item), None, "{}", String::from_utf8_lossy(item));
        }
    }
    #[test]
    fn blank_text_inside_a_tool_result_is_left_out_and_the_result_stays() {
        let sent = |item: &[u8]| {
            let sent = without_blank_text(item).unwrap();
            assert_eq!(sent.len(), item.len());
            serde_json::from_slice::<serde_json::Value>(&sent).unwrap()
        };
        let picture = Image {
            media_type: "image/png".into(),
            data: "AAAA".into(),
        };
        let png = json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"}});
        // A whitespace lead and a whitespace part beside a picture, as a
        // tool's result is stored with them.
        let item = Family::Anthropic
            .tool_result_item_with(
                "t",
                false,
                " \n",
                &[
                    crate::codec::Part::Image(picture.clone()),
                    crate::codec::Part::Text {
                        text: "\t\n ".into(),
                    },
                    crate::codec::Part::Text {
                        text: "kept".into(),
                    },
                ],
            )
            .unwrap();
        assert_eq!(
            sent(&item),
            json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"t",
                "content":[png, {"type":"text","text":"kept"}]}]})
        );
        // Its other fields and the blocks beside it stay as stored.
        let item = br#"{"content":[{"type":"text","text":" "},{"type":"tool_result","tool_use_id":"t","is_error":true,"content":[{"type":"text","text":"\u3000"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"}}]},{"type":"text","text":"after"}],"role":"user"}"#;
        assert_eq!(
            sent(item),
            json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"t","is_error":true,
                "content":[png]},{"type":"text","text":"after"}]})
        );
        // A result of blank text alone goes as no words.
        let item = br#"{"content":[{"type":"tool_result","tool_use_id":"t","content":[{"type":"text","text":" "},{"type":"text","text":"\n"}]}],"role":"user"}"#;
        assert_eq!(
            sent(item),
            json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":""}]})
        );
        // A Responses result translated for an Anthropic model, whose
        // words between pictures are blank.
        let responses = Family::Responses
            .tool_result_item_with(
                "c",
                false,
                "lead",
                &[
                    crate::codec::Part::Image(picture),
                    crate::codec::Part::Text { text: " ".into() },
                ],
            )
            .unwrap();
        let mut translator = crate::translate::Translator::new(
            Family::Responses,
            Family::Anthropic,
            Default::default(),
        );
        translator
            .item(br#"{"type":"function_call","call_id":"c","name":"exec","arguments":"{}"}"#)
            .unwrap();
        let translated = translator.item(&responses).unwrap();
        let [translated] = translated.as_slice() else {
            panic!("{translated:?}")
        };
        let sent = sent(translated);
        assert_eq!(
            sent["content"][0]["content"],
            json!([{"type":"text","text":"lead"}, png])
        );
    }

    #[test]
    fn byte_search_matches_text_search_and_edge_cases() {
        // Short buffers, boundary offsets (0..16), escaped quotes, and invalid UTF-8.
        for short in [
            &b""[..],
            b":",
            b"\"text\":\"",
            b"\"text\":\"a",
            b"{\"a\":1}",
            br#"{"content":[{"content":"{\"text\":\" \"}","type":"tool_result"}],"role":"user"}"#,
        ] {
            assert!(!may_be_blank(short), "{short:?}");
            assert_eq!(without_blank_text(short), None);
        }
        // Minimum length (9 bytes) and every offset.
        for pad in 0..16 {
            let prefix = "x".repeat(pad);
            for next in [b'"', b'\\', b' ', 0xc2] {
                let mut buf = format!("{prefix}\"text\":\"").into_bytes();
                buf.push(next);
                assert!(may_be_blank(&buf), "pad={pad} next={next:#x}");
            }
            let non_blank = format!("{prefix}\"text\":\"z\"").into_bytes();
            assert!(!may_be_blank(&non_blank), "pad={pad}");
        }
        // Invalid UTF-8 carrying `"text":" "` still returns None cleanly.
        let invalid_utf8 =
            b"\xff{\"content\":[{\"type\":\"text\",\"text\":\" \"}],\"role\":\"assistant\"}";
        assert!(may_be_blank(invalid_utf8));
        assert_eq!(without_blank_text(invalid_utf8), None);
        // Invalid UTF-8 carrying `thinking"` or `"reasoning"` still rejects cleanly.
        assert_eq!(
            without_thinking(b"\xff{\"role\":\"assistant\",\"content\":[{\"type\":\"thinking\"}]}"),
            None
        );
        assert!(!reasoning(b"\xff{\"type\":\"reasoning\"}"));
        // Valid reasoning and thinking items at every offset.
        for pad in 0..12 {
            let spaces = " ".repeat(pad);
            let r_item = format!("{spaces}{{\"type\":\"reasoning\",\"id\":\"r1\"}}");
            assert!(reasoning(r_item.as_bytes()), "pad={pad}");
            let non_r = format!("{spaces}{{\"type\":\"message\",\"text\":\"reasoning\"}}");
            assert!(!reasoning(non_r.as_bytes()), "pad={pad}");
            let t_item = format!(
                "{spaces}{{\"role\":\"assistant\",\"content\":[{{\"type\":\"thinking\",\"thinking\":\"x\"}},{{\"type\":\"text\",\"text\":\"ok\"}}]}}"
            );
            assert!(without_thinking(t_item.as_bytes()).is_some(), "pad={pad}");
        }
    }
}
