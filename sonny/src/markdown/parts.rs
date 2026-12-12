//! `/parts` reads one completed reply on demand. The picker keeps its
//! source alive, not a copy of every block, while the conversation moves.
use super::{CodeBlockKind, Event, Fence, Parser, Tag, TagEnd};
use crate::{hint, links, list, pane, reading, transcript};
use ratatui::text::Line;
use std::{collections::HashSet, ops::Range, path::Path, sync::Arc, time::Instant};
use tokio::sync::{Notify, oneshot};
use unicode_width::UnicodeWidthStr;

pub enum Target {
    File(String),
    Code(Range<usize>),
}

struct Part {
    kind: String,
    preview: String,
    target: Target,
}

/// A whole top-level fence, cut from the original, not from the parser's
/// normalized text. A container prefix (a quote, a list) would leave
/// Markdown in the clipboard. An unclosed fence runs to the end of input.
fn code(source: &str, range: Range<usize>) -> Option<Part> {
    let block = &source[range.clone()];
    let (head, rest) = block.split_once('\n')?;
    let fence = Fence::opened_by(head)?;
    let (body, close) = rest.strip_suffix('\n').unwrap_or(rest).rsplit_once('\n')?;
    if !fence.closed_by(close) {
        return None;
    }
    let first = body.lines().map(str::trim).find(|line| !line.is_empty())?;
    let start = range.start + head.len() + 1;
    let kind = match fence.lang.as_str() {
        "" => "code".into(),
        name => preview(name, 10),
    };
    Some(Part {
        kind,
        preview: preview(first, 100),
        target: Target::Code(start..start + body.len() + 1),
    })
}

/// Bound both bytes and cells, even for a long run of combining marks.
fn preview(text: &str, width: usize) -> String {
    let sample: String = text
        .chars()
        .take(width * 2)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    transcript::cut(&sample, width)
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
    for (event, range) in Parser::new_ext(source, super::options()).into_offset_iter() {
        // Skip code contents and link labels, including file-looking text
        // whose destination is actually a web page.
        if let Some(end) = skip {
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
                kind: "file".into(),
                preview: preview(word, 100),
                target: Target::File(url),
            });
            Ok(())
        };
        match event {
            Event::Start(Tag::List(_) | Tag::BlockQuote(_) | Tag::FootnoteDefinition(_)) => {
                nested += 1
            }
            Event::End(TagEnd::List(_) | TagEnd::BlockQuote(_) | TagEnd::FootnoteDefinition) => {
                nested -= 1
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                skip = Some(TagEnd::CodeBlock);
                if nested == 0
                    && matches!(kind, CodeBlockKind::Fenced(_))
                    && let Some(block) = code(source, range)
                {
                    parts.push(block);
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
                .map(|part| (part.kind.clone(), part.preview.clone()))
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
        let items: Vec<_> = shown[window]
            .iter()
            .map(|(at, found)| {
                let part = &self.parts[*at];
                list::Item::new(&part.kind, &part.preview).found(found)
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

    #[test]
    fn copy_the_source_not_the_wrapped_preview_or_a_nested_or_unclosed_fence() {
        let reply = concat!(
            "````rust\r\n    let x = 1;  \r\n\r\n```\r\n````\r\n",
            "  ~~~sh\n  echo ok\n  ~~~~\n",
            "    indented prose\n\n",
            "> ```sh\n> quoted\n> ```\n\n",
            "- ```sh\n  nested\n  ```\n\n",
            "```\n\n```\n",
            "```sh\nunfinished\n",
        );
        let parts = read(reply, Path::new("/")).unwrap();
        let blocks: Vec<_> = parts
            .iter()
            .map(|part| {
                let Target::Code(range) = &part.target else {
                    panic!("only code expected")
                };
                (part.kind.as_str(), &reply[range.clone()])
            })
            .collect();
        assert_eq!(
            blocks,
            [
                ("rust", "    let x = 1;  \r\n\r\n```\r\n"),
                ("sh", "  echo ok\n")
            ]
        );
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
        assert!(part.preview.width() <= 100 && part.preview.ends_with('…'));
        let Target::Code(range) = part.target else {
            panic!()
        };
        assert_eq!(&reply[range], format!("{line}\n"));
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
