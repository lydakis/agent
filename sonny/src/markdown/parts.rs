//! `/parts` reads one completed reply on demand. The picker keeps its
//! source alive, not a copy of every block, while the conversation moves.
use super::{CodeBlockKind, Event, Fence, Parser, Tag, TagEnd};
use crate::{hint, links, list, pane, reading, title};
use ratatui::text::Line;
use std::{collections::HashSet, ops::Range, path::Path, sync::Arc, time::Instant};
use tokio::sync::{Notify, oneshot};
use unicode_width::UnicodeWidthStr;

pub enum Target {
    File(String),
    /// The block's code, in pieces that join without a quote's `>` or an
    /// item's indentation between them.
    Code(Vec<Piece>),
}

pub enum Piece {
    /// A run of the original.
    Source(Range<usize>),
    /// What the parser made that the original does not hold as it is:
    /// what is left of a tab once a list item takes its columns.
    Made(String),
}

/// The code `pieces` of `source` hold.
pub fn joined(source: &str, pieces: &[Piece]) -> String {
    (pieces.iter())
        .map(|piece| match piece {
            Piece::Source(range) => &source[range.clone()],
            Piece::Made(text) => text,
        })
        .collect()
}

struct Part {
    /// What the row is: the file as cited, or the block's first line.
    name: String,
    /// `file`, the fence's language, or `code`.
    kind: String,
    /// The lines a block copies; none for a file.
    lines: usize,
    target: Target,
}

/// A whole fence, cut from the original, not from the parser's normalized
/// text. A top-level one is copied whole, its indentation kept. One in a
/// list or a quote is the parser's lines of it, its line endings put
/// back. A fence nothing closes runs to the end of its container and
/// is skipped.
fn code(source: &str, range: Range<usize>, mut pieces: Vec<Piece>, nested: bool) -> Option<Part> {
    let fence = Fence::opened_by(&source[range.clone()])?;
    let end = pieces.iter().rev().find_map(|piece| match piece {
        Piece::Source(range) => Some(range.end),
        Piece::Made(_) => None,
    })?;
    // Only a closing fence follows its code: one nothing closes ends with it.
    if source[end..range.end].trim().is_empty() {
        return None;
    }
    if !nested {
        let start = range.start + source[range].find('\n')? + 1;
        pieces = vec![Piece::Source(start..end)];
    }
    let code = joined(source, &pieces);
    let first = code.lines().map(str::trim).find(|line| !line.is_empty())?;
    let kind = match fence.lang.as_str() {
        "" => "code".into(),
        name => preview(name, 10),
    };
    Some(Part {
        name: preview(first, 100),
        kind,
        lines: code.matches('\n').count(),
        target: Target::Code(pieces),
    })
}

/// Bound both bytes and cells, even for a long run of combining marks,
/// cut at a word.
fn preview(text: &str, width: usize) -> String {
    let sample: String = text
        .chars()
        .take(width * 2)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    title::cut(&sample, width)
}

// Keep both the number of filesystem lookups and the work a keystroke
// can do in the shared fuzzy picker bounded, even for a generated report.
const LIMIT: usize = 512;
type Read = Result<Vec<Part>, &'static str>;
const TOO_MANY: &str = "too many parts to list; /copy takes the whole reply";

fn read(source: &str, workspace: &Path) -> Read {
    let mut checked = HashSet::new();
    let mut parts = Vec::new();
    let mut files = HashSet::new();
    let mut skip = None;
    let mut nested = 0;
    let mut footnote = false;
    // A fence being read: where it is, whether in a list or a quote, and
    // its code as the parser gave it.
    let mut block: Option<(Range<usize>, bool, Vec<Piece>)> = None;
    for (event, range) in Parser::new_ext(source, super::options()).into_offset_iter() {
        // Skip code contents and link labels, including file-looking text
        // whose destination is actually a web page.
        if let Some(end) = skip {
            match (&event, &mut block) {
                (Event::Text(text), Some((_, _, pieces))) => match pieces.last_mut() {
                    _ if **text != source[range.clone()] => {
                        pieces.push(Piece::Made(text.to_string()))
                    }
                    // The parser leaves out a line's `\r`.
                    Some(Piece::Source(last))
                        if matches!(&source[last.end..range.start], "" | "\r") =>
                    {
                        last.end = range.end
                    }
                    _ => pieces.push(Piece::Source(range)),
                },
                (Event::End(TagEnd::CodeBlock), Some(_)) => {
                    let (at, nested, lines) = block.take().unwrap();
                    parts.extend(code(source, at, lines, nested));
                    if parts.len() > LIMIT {
                        return Err(TOO_MANY);
                    }
                }
                _ => {}
            }
            if event == Event::End(end) {
                skip = None;
            }
            continue;
        }
        let mut file = |word: &str| -> Result<(), &'static str> {
            if word.len() > 1024 || !word.contains(['/', '.']) || word.contains(char::is_control) {
                return Ok(());
            }
            if !checked.insert(word.to_owned()) {
                return Ok(());
            }
            if checked.len() > LIMIT {
                return Err(TOO_MANY);
            }
            let Some(url) = (match word.starts_with("file://") {
                true => links::file_address(word),
                false => links::file_line(workspace, word),
            }) else {
                return Ok(());
            };
            if !files.insert(url.clone())
                || !pane::file_url(&url).is_some_and(|(path, _)| path.is_file())
            {
                return Ok(());
            }
            parts.push(Part {
                name: preview(word, 100),
                kind: "file".into(),
                lines: 0,
                target: Target::File(url),
            });
            Ok(())
        };
        match event {
            Event::Start(Tag::List(_) | Tag::BlockQuote(_)) => nested += 1,
            Event::End(TagEnd::List(_) | TagEnd::BlockQuote(_)) => nested -= 1,
            Event::Start(Tag::FootnoteDefinition(_)) => footnote = true,
            Event::End(TagEnd::FootnoteDefinition) => footnote = false,
            Event::Start(Tag::CodeBlock(kind)) => {
                skip = Some(TagEnd::CodeBlock);
                if !footnote && matches!(kind, CodeBlockKind::Fenced(_)) {
                    block = Some((range, nested > 0, vec![]));
                }
            }
            Event::Start(Tag::Link { dest_url, .. }) => {
                file(&dest_url)?;
                skip = Some(TagEnd::Link);
            }
            Event::Start(Tag::Image { .. }) => skip = Some(TagEnd::Image),
            Event::Code(path) => file(&path)?,
            Event::Text(text) => {
                for word in text
                    .split_whitespace()
                    .filter(|word| word.len() <= 1024 && word.contains(['/', '.']))
                {
                    file(&links::trim(word.trim_start_matches(['(', '[', '{', '\''])))?;
                }
            }
            _ => {}
        }
        if parts.len() > LIMIT {
            return Err(TOO_MANY);
        }
    }
    Ok(parts)
}

pub struct Picker {
    pub source: Arc<String>,
    pub list: list::Picker,
    parts: Vec<Part>,
    reading: Option<(Instant, oneshot::Receiver<Read>)>,
}

impl Picker {
    pub fn open(source: Arc<String>, workspace: String, woken: Arc<Notify>) -> Self {
        let (send, receive) = oneshot::channel();
        let reply = source.clone();
        tokio::task::spawn_blocking(move || {
            let _ = send.send(read(&reply, Path::new(&workspace)));
            woken.notify_one();
        });
        Self {
            source,
            list: list::Picker::new(vec![], 0),
            parts: vec![],
            reading: Some((Instant::now(), receive)),
        }
    }

    #[cfg(test)]
    pub fn waiting(&self) -> bool {
        self.reading.is_some()
    }

    /// Called beside the other reads. Esc or a change of view drops the
    /// receiver, so a late result can't reopen the list.
    pub fn fill(&mut self) -> Result<bool, &'static str> {
        let Some((_, receive)) = &mut self.reading else {
            return Ok(false);
        };
        self.parts = match receive.try_recv() {
            Ok(Ok(parts)) if parts.is_empty() => {
                return Err("no files or code blocks in the last reply");
            }
            Ok(parts) => parts?,
            Err(oneshot::error::TryRecvError::Empty) => return Ok(false),
            Err(_) => return Err("could not read the last reply"),
        };
        self.reading = None;
        self.list.refill(
            self.parts
                .iter()
                .map(|part| (part.name.clone(), part.kind.clone()))
                .collect(),
            0,
        );
        Ok(true)
    }

    pub fn take(mut self, at: usize) -> Target {
        self.parts.swap_remove(at).target
    }

    pub fn rows(&self, width: usize, room: usize) -> Vec<Line<'static>> {
        if let Some((at, _)) = self.reading {
            return vec![reading::line(at)];
        }
        let shown = self.list.shown();
        let pick = self.list.at();
        let window = list::window(shown.len(), pick, room);
        let first = window.start;
        let abouts: Vec<_> = (shown[window.clone()].iter())
            .map(|(at, _)| match &self.parts[*at] {
                Part {
                    kind, lines: 0 | 1, ..
                } => kind.clone(),
                Part { kind, lines, .. } => format!("{kind} · {lines} lines"),
            })
            .collect();
        // Too narrow, each name gives way at a word so its kind stays.
        let room =
            width.saturating_sub(6 + abouts.iter().map(|about| about.width()).max().unwrap_or(0));
        let items: Vec<_> = (shown[window].iter().zip(abouts))
            .map(|((at, found), about)| {
                let name = &self.parts[*at].name;
                let cut = title::cut(name, room);
                // No letter past the cut is bold, nor its `…`.
                let kept = cut
                    .chars()
                    .count()
                    .saturating_sub(usize::from(cut != *name));
                let found: Vec<_> = found.iter().copied().filter(|at| *at < kept).collect();
                list::Item::new(cut, about).found(&found)
            })
            .collect();
        let wide = items
            .iter()
            .map(|row| row.name.width())
            .max()
            .unwrap_or_default();
        list::lines_of(&items, first, pick, (wide, false), width)
    }

    pub fn keys(&self) -> hint::Keys {
        let keys = match self.list.chosen().map(|at| &self.parts[at].target) {
            Some(Target::File(_)) => hint::Keys::new().pick().enter(hint::Enter::Open),
            Some(Target::Code(_)) => hint::Keys::new().pick().enter(hint::Enter::Confirm("copy")),
            None => hint::Keys::new(),
        };
        keys.esc(hint::Esc::Close)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each block's kind, line count and the code it copies.
    fn blocks(reply: &str) -> Vec<(String, usize, String)> {
        let parts = read(reply, Path::new("/")).unwrap();
        (parts.into_iter())
            .map(|part| {
                let Target::Code(pieces) = part.target else {
                    panic!("only code expected")
                };
                (part.kind, part.lines, joined(reply, &pieces))
            })
            .collect()
    }

    #[test]
    fn copy_the_source_not_the_wrapped_preview_or_an_empty_or_unclosed_fence() {
        let reply = concat!(
            "````rust\r\n    let x = 1;  \r\n\r\n```\r\n````\r\n",
            "  ~~~sh\n  echo ok\n  ~~~~\n",
            "    indented prose\n\n",
            "```\n\n```\n",
            "```sh\nunfinished\n",
        );
        let blocks = blocks(reply);
        assert_eq!(
            blocks,
            [
                ("rust".into(), 3, "    let x = 1;  \r\n\r\n```\r\n".into()),
                ("sh".into(), 1, "  echo ok\n".into())
            ]
        );
    }

    #[test]
    fn a_block_in_a_list_item_or_a_quote_copies_without_their_marks() {
        let reply = concat!(
            "> ```sh\r\n> quoted\r\n>   two\r\n> ```\r\n\r\n",
            "1. Run it:\n\n   ```sh\n   cargo test tax\n   ```\n",
            "2. Then:\n   ```\n   one\n     deeper\n   ```\n\n",
            "- > ```py\n  > print(1)\n  > ```\n\n",
            // A tab across the item's margin keeps the columns it has left.
            "- ~~~py\n  if True:\r\n\tprint(1)\r\n  ~~~\n\n",
            // A tab across the margin can close one too.
            "- ```sh\n  echo ok\n\t```\n\n",
            "- ```sh\n  ```\n\n",
            "- ```sh\n  unfinished\n\nafter\n\n",
            "> ```sh\n> lazy\nafter\n> ```\n",
        );
        assert_eq!(
            blocks(reply),
            [
                ("sh".into(), 2, "quoted\r\n  two\r\n".into()),
                ("sh".into(), 1, "cargo test tax\n".into()),
                ("code".into(), 2, "one\n  deeper\n".into()),
                ("py".into(), 1, "print(1)\n".into()),
                ("py".into(), 2, "if True:\r\n  print(1)\r\n".into()),
                ("sh".into(), 1, "echo ok\n".into()),
            ]
        );
    }

    fn opened(reply: &str, workspace: &Path) -> Picker {
        let (send, receive) = oneshot::channel();
        send.send(read(reply, workspace)).ok();
        let mut picker = Picker {
            source: Arc::new(reply.into()),
            list: list::Picker::new(vec![], 0),
            parts: vec![],
            reading: Some((Instant::now(), receive)),
        };
        assert_eq!(picker.fill(), Ok(true));
        picker
    }

    /// Each row as drawn, and its bold words.
    fn drawn(picker: &Picker, width: usize) -> Vec<(String, Vec<String>)> {
        (picker.rows(width, 20).into_iter().skip(1))
            .map(|row| {
                let bold = (row.spans.iter())
                    .filter(|span| {
                        span.style
                            .add_modifier
                            .contains(ratatui::style::Modifier::BOLD)
                    })
                    .map(|span| span.content.to_string())
                    .collect();
                (row.to_string().trim_end().to_owned(), bold)
            })
            .collect()
    }

    #[test]
    fn the_content_leads_each_row_and_its_kind_follows_muted() {
        let root = std::env::temp_dir().join(format!("sonny-parts-rows-{}", std::process::id()));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/tax.rs"), "text").unwrap();
        let reply = "See src/tax.rs:40.\n\n```sh\ncargo test tax\n```\n\n\
            ```sh\ncargo test receipts\ncargo test totals\ncargo test rounding\n```\n";
        let mut picker = opened(reply, &root);
        let rows = drawn(&picker, 100);
        let lines: Vec<_> = rows.iter().map(|(line, _)| line.as_str()).collect();
        assert_eq!(
            lines,
            [
                "  src/tax.rs:40        file",
                "  cargo test tax       sh",
                "  cargo test receipts  sh · 3 lines",
            ]
        );
        // The name in the text's own weight, the kind muted; the pick
        // reversed whole.
        let row = &picker.rows(100, 20)[2];
        assert!(
            !row.spans[1]
                .style
                .add_modifier
                .contains(ratatui::style::Modifier::DIM)
        );
        assert!(
            row.spans[2]
                .style
                .add_modifier
                .contains(ratatui::style::Modifier::DIM)
        );
        let picked = &picker.rows(100, 20)[1];
        assert!((picked.spans[1..].iter()).all(|span| {
            span.style
                .add_modifier
                .contains(ratatui::style::Modifier::REVERSED)
        }));

        picker.list.narrow("rec".into());
        assert_eq!(
            drawn(&picker, 100),
            [(
                "  cargo test receipts  sh · 3 lines".into(),
                vec!["rec".into()]
            )]
        );
        // The kind still matches, with no letters bold.
        picker.list.narrow("sh".into());
        assert_eq!(
            drawn(&picker, 100),
            [
                ("  cargo test tax       sh".into(), vec![]),
                ("  cargo test receipts  sh · 3 lines".into(), vec![])
            ]
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn too_narrow_the_content_is_cut_at_a_word_and_the_kind_stays() {
        let reply = "```sh\ncargo test --workspace --all-features receipts_round_half_cents\n\
            cargo test totals\n```\n";
        let mut picker = opened(reply, Path::new("/"));
        let cut = |picker: &Picker, width| drawn(picker, width).remove(0).0;
        assert_eq!(
            cut(&picker, 60),
            "  cargo test --workspace --all-features…  sh · 2 lines"
        );
        assert_eq!(cut(&picker, 44), "  cargo test --workspace…  sh · 2 lines");
        // A letter found past the cut is not bold, nor the `…`.
        picker.list.narrow("rhc".into());
        assert_eq!(drawn(&picker, 44)[0].1, Vec::<String>::new());
        picker.list.narrow("all".into());
        assert_eq!(drawn(&picker, 60)[0].1, ["all"]);
    }

    #[test]
    fn a_generated_report_cannot_make_unbounded_picker_rows() {
        let report = "```\nline\n```\n".repeat(LIMIT + 1);
        assert!(matches!(read(&report, Path::new("/")), Err(TOO_MANY)));
    }

    #[test]
    fn a_short_unicode_preview_leaves_the_full_block_intact() {
        let line = "領収書e\u{301}".repeat(5000);
        let reply = format!("```\n{line}\n```");
        let mut parts = read(&reply, Path::new("/")).unwrap();
        let part = parts.pop().unwrap();
        assert_eq!(part.kind, "code");
        assert!(part.name.width() <= 100 && part.name.ends_with('…'));
        let Target::Code(pieces) = part.target else {
            panic!()
        };
        assert_eq!(joined(&reply, &pieces), format!("{line}\n"));
    }

    #[test]
    fn files_use_the_cited_targets_not_link_labels_code_or_web_addresses() {
        let root = std::env::temp_dir().join(format!("sonny-parts-files-{}", std::process::id()));
        std::fs::create_dir_all(root.join("src")).unwrap();
        for file in ["src/main.rs", "src/read me.md", "src/hidden.rs"] {
            std::fs::write(root.join(file), "text").unwrap();
        }
        let spaced = links::file_url(&root.join("src/read me.md")).unwrap();
        let reply = format!(
            "See (src/main.rs:7), `src/main.rs#L7`, [other](src/main.rs#L20), \
            [src/hidden.rs](https://example.org), {spaced} and src/missing.rs.\n\n\
            ```sh\ncat src/hidden.rs\n```\n"
        );
        let parts = read(&reply, &root).unwrap();
        assert_eq!(parts.len(), 4);
        let files: Vec<_> = parts
            .iter()
            .filter_map(|part| match &part.target {
                Target::File(url) => Some(url.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            files,
            [
                links::file_line(&root, "src/main.rs:7").unwrap(),
                links::file_line(&root, "src/main.rs:20").unwrap(),
                spaced
            ]
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
