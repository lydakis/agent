//! Addresses the person can click: rows written into the scrollback are
//! drawn again over themselves with an OSC 8 hyperlink around each web
//! address, each path of a file that is there, and the underlined text of
//! a markdown link to either, which terminals open on a click (Cmd-click
//! in most, Ctrl-click in Herdr). Ratatui drops control characters from
//! text, so the escapes go on the cells once the rows are drawn, and only
//! those cells are written again.
use ratatui::{
    buffer::{Buffer, Cell},
    style::{Color, Modifier},
    text::{Line, Span},
};
use std::path::Path;
use unicode_width::UnicodeWidthStr;

/// Where a link shows: its row, and its first column and the one after its
/// last.
type Part = (usize, usize, usize);

/// How a drawn row goes on from the row above it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Goes {
    /// The columns of the row's lead (an indent, a card's or a quote's
    /// bar) when the line above was wrapped onto it.
    pub lead: Option<usize>,
    /// A word cut at the end of the row above goes on in it.
    pub cut: bool,
    /// The table cells a word cut in the row above goes on in, each its
    /// first column and how wide its column is.
    pub cells: Vec<(usize, usize)>,
}

impl Goes {
    /// How `line` goes on from the line above it, as wrapping marked it.
    pub fn of(line: &Line) -> Self {
        Goes {
            lead: crate::transcript::lead(line),
            cut: line.alignment == Some(crate::transcript::CUT),
            cells: cell_cuts(line),
        }
    }
}

/// The mark a table's row carries where a word cut at the end of its cell
/// in the row above goes on, `width` columns wide: an empty span, which
/// draws nothing, hidden and blinking fast, never drawn either, its width
/// its underline's color. None for a column wider than that says.
pub fn cell_cut(width: usize) -> Option<Span<'static>> {
    let style = ratatui::style::Style::new()
        .underline_color(Color::Indexed(u8::try_from(width).ok()?))
        .add_modifier(Modifier::HIDDEN | Modifier::RAPID_BLINK);
    Some(Span::styled("", style))
}

/// The cells of `line` that [`cell_cut`] marks: each one's first column
/// and its width.
fn cell_cuts(line: &Line) -> Vec<(usize, usize)> {
    let mut cuts = Vec::new();
    let mut column = 0;
    for span in &line.spans {
        let marks = Modifier::HIDDEN | Modifier::RAPID_BLINK;
        if span.content.is_empty()
            && span.style.add_modifier.contains(marks)
            && let Some(Color::Indexed(width)) = span.style.underline_color
        {
            cuts.push((column, width as usize));
        }
        column += span.content.width();
    }
    cuts
}

/// The cells of `buf` that show a link, each part's first cell opening its
/// hyperlink and its last closing it, by column and row. An address or
/// path that runs to a row's end goes on past the lead and the indent of
/// each row `goes` says a word was cut onto, and every part opens the
/// whole address. One with a character an address does not hold as such,
/// like `é`, is left unlinked rather than linked short. `file` is where a
/// word that may be a path opens, if it is one.
pub fn cells(
    buf: &Buffer,
    goes: &[Goes],
    file: impl Fn(&str) -> Option<String>,
) -> Vec<(u16, u16, Cell)> {
    let area = buf.area;
    let at = |x: usize, y: usize| &buf[(area.x + x as u16, area.y + y as u16)];
    let rows: Vec<Vec<&str>> = (0..area.height as usize)
        .map(|y| {
            (0..area.width as usize)
                .map(|x| at(x, y).symbol())
                .collect()
        })
        .collect();
    // Where each row's text starts: past its lead, when it has one.
    let lead = |y: usize| {
        let lead = goes.get(y).and_then(|goes| goes.lead).unwrap_or(0);
        lead.min(rows[y].len())
    };
    // Where in row `y` a word cut at `(from, to)` of the row above goes
    // on: past the lead of a row it was cut onto, or in a table's cell it
    // fills.
    let goes_on = |y: usize, from: usize, to: usize| -> Option<usize> {
        let goes = goes.get(y)?;
        let row = &rows[y - 1];
        if goes.cut && row[to..].iter().all(|s| *s == " ") {
            let lead = lead(y);
            return Some(lead + rows[y][lead..].iter().take_while(|s| **s == " ").count());
        }
        (goes.cells.iter())
            .find(|(column, width)| {
                let end = (column + width).min(row.len());
                *column <= from && to <= end && row[to..end].iter().all(|s| *s == " ")
            })
            .map(|(column, width)| {
                let end = (column + width).min(rows[y].len());
                column
                    + rows[y][*column..end]
                        .iter()
                        .take_while(|s| **s == " ")
                        .count()
            })
    };
    let mut links: Vec<(Vec<Part>, String)> = Vec::new();
    // The columns of each row read already as the rest of a word above:
    // the row's search passes over them, and over them alone, as a
    // table's row has words of other cells either side.
    let mut taken: Vec<Vec<(usize, usize)>> = vec![Vec::new(); rows.len()];
    for y in 0..rows.len() {
        let row = &rows[y];
        let mut x = 0;
        while let Some(start) = (x..row.len()).find(|&at| run(row, at) > at) {
            if let Some(&(_, to)) = taken[y]
                .iter()
                .find(|(from, to)| (*from..*to).contains(&start))
            {
                x = to;
                continue;
            }
            let end = run(row, start);
            x = end;
            let mut parts = vec![(y, start, end)];
            let mut word: String = row[start..end].concat();
            // Cut at a row's end, or a cell's: the rest goes on after the
            // next row's lead and indent, or in the cell under it.
            let (mut last_row, mut last_start, mut last_end) = (y, start, end);
            while last_row + 1 < rows.len()
                && let Some(from) = goes_on(last_row + 1, last_start, last_end)
            {
                let next = &rows[last_row + 1];
                let to = run(next, from);
                if to == from {
                    break;
                }
                word.push_str(&next[from..to].concat());
                parts.push((last_row + 1, from, to));
                (last_row, last_start, last_end) = (last_row + 1, from, to);
                taken[last_row].push((from, to));
            }
            if !ends(&rows[last_row], last_end) {
                continue;
            }
            // A web address where one starts; a `file://` address when the
            // file it names is there; else a path once what opens and
            // closes around it is off.
            let (lead, target, kept) = match (web(&word), scheme(&word, &["file://"])) {
                (Some(lead), _) => {
                    let url = trim(&word[lead..]);
                    (lead, url.clone(), url.len())
                }
                (None, Some(lead)) => {
                    let url = trim(&word[lead..]);
                    match file_address(&url) {
                        Some(target) => (lead, target, url.len()),
                        None => continue,
                    }
                }
                (None, None) => {
                    let lead = word.len() - word.trim_start_matches(['(', '[', '{', '\'']).len();
                    let path = trim(&word[lead..]);
                    // A name's or a path's own `'s` is no part of it, unless
                    // a file's name ends so.
                    let opens = |path: String| file(&path).map(|target| (target, path.len()));
                    let found = opens(path.clone()).or_else(|| {
                        let short = path.strip_suffix("'s")?;
                        opens(trim(short))
                    });
                    match found {
                        Some((target, kept)) => (lead, target, kept),
                        None => continue,
                    }
                }
            };
            shorten(&mut parts, lead, word.len() - lead - kept);
            if !parts.is_empty() {
                links.push((parts, target));
            }
        }
    }
    // A markdown link's text, underlined, before the address it is drawn
    // with in brackets: `text (address)`.
    let underlined = |x: usize, y: usize| at(x, y).modifier.contains(Modifier::UNDERLINED);
    for (parts, _) in &mut links {
        let (y, start, _) = parts[0];
        let (last_y, _, last_end) = parts[parts.len() - 1];
        if start == 0 || rows[y][start - 1] != "(" || rows[last_y].get(last_end) != Some(&")") {
            continue;
        }
        parts.splice(0..0, label(&rows, &lead, start - 1, y, &underlined));
    }
    let mut out = Vec::new();
    for (parts, target) in links {
        for (y, from, to) in parts {
            for x in from..to {
                let mut cell = at(x, y).clone();
                let mut symbol = cell.symbol().to_owned();
                if x == from {
                    symbol = format!("\x1b]8;;{target}\x1b\\{symbol}");
                }
                if x + 1 == to {
                    symbol.push_str("\x1b]8;;\x1b\\");
                }
                cell.set_symbol(&symbol);
                out.push((area.x + x as u16, area.y + y as u16, cell));
            }
        }
    }
    out
}

/// The underlined text that ends just before the `(` at `open` of row `y`,
/// a space apart, or at the end of the row above when the bracket starts
/// its row: each row of it, the first first. A text wrapped over rows goes
/// on at the end of the row above where it starts a row, past its `lead`.
fn label(
    rows: &[Vec<&str>],
    lead: &dyn Fn(usize) -> usize,
    open: usize,
    y: usize,
    underlined: &dyn Fn(usize, usize) -> bool,
) -> Vec<Part> {
    let starts_row = |y: usize, x: usize| {
        let lead = lead(y).min(x);
        rows[y][lead..x].iter().all(|s| *s == " ")
    };
    let last_drawn = |y: usize| rows[y].iter().rposition(|s| *s != " ");
    let mut end = if open >= 2 && rows[y][open - 1] == " " && underlined(open - 2, y) {
        Some((y, open - 1))
    } else if y > 0 && starts_row(y, open) {
        last_drawn(y - 1)
            .filter(|&x| underlined(x, y - 1))
            .map(|x| (y - 1, x + 1))
    } else {
        None
    };
    let mut parts = Vec::new();
    while let Some((y, to)) = end.take() {
        let mut from = to;
        while from > 0 && underlined(from - 1, y) {
            from -= 1;
        }
        parts.insert(0, (y, from, to));
        if y > 0 && from > 0 && starts_row(y, from) {
            end = last_drawn(y - 1)
                .filter(|&x| underlined(x, y - 1))
                .map(|x| (y - 1, x + 1));
        }
    }
    parts
}

/// What a click on an agent's name does: opens it in the pane.
pub const AGENT: &str = "sonny:agent/";

/// Whether `word` may be an agent's name, as the daemon names bots (1 to
/// 128 of `A-Z a-z 0-9 . _ -`) and as a project names its agents: a
/// project and a name a dot apart (`calc.neg`, `_tools.lead`), a letter in
/// it, and no dot at either end. So `e.g` may be and is asked, and a
/// version (`0.7.0`) or a plain word is not.
pub fn may_name(word: &str) -> bool {
    let bytes = word.as_bytes();
    (3..=128).contains(&bytes.len())
        && word.contains('.')
        && !word.contains("..")
        && bytes.iter().any(u8::is_ascii_alphabetic)
        && bytes[0] != b'.'
        && bytes[bytes.len() - 1] != b'.'
        && (bytes.iter()).all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(b))
}

/// The agents named in what is drawn, as the daemon answered: a word that
/// may be a name is asked about once, and opens the agent once it is one,
/// as GitHub links an `@name` only when that account is there.
#[derive(Default)]
pub struct Names {
    /// Each word asked about: an agent's name, or when it was found not
    /// to be one.
    known: std::collections::HashMap<String, Option<std::time::Instant>>,
    /// The words to ask about.
    wanted: Vec<String>,
}

/// How many words are kept known: past it they are asked about again.
const NAMES_KEPT: usize = 4096;
/// How long a word is taken for no agent's name: an agent may be made
/// with it later, or the daemon may not have answered.
const NOT_NAMES_KEPT: std::time::Duration = std::time::Duration::from_secs(30);

impl Names {
    /// Where `word` opens, if it names an agent; one not yet asked about
    /// is asked about next.
    pub fn link(&mut self, word: &str) -> Option<String> {
        if !may_name(word) {
            return None;
        }
        match self.known.get(word) {
            Some(None) => Some(format!("{AGENT}{word}")),
            Some(Some(at)) if at.elapsed() < NOT_NAMES_KEPT => None,
            _ => {
                if !self.wanted.iter().any(|wanted| wanted == word) {
                    self.wanted.push(word.to_owned());
                }
                None
            }
        }
    }

    /// The words to ask the daemon about, taken.
    pub fn wanted(&mut self) -> Vec<String> {
        std::mem::take(&mut self.wanted)
    }

    /// What the daemon said of `word`.
    pub fn learn(&mut self, word: String, agent: bool) {
        if self.known.len() >= NAMES_KEPT {
            self.known.clear();
        }
        let not = (!agent).then(std::time::Instant::now);
        self.known.insert(word, not);
    }
}

/// Whether `c` may be part of an agent's name.
pub fn name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')
}

/// Each agent a card's rows name: its row, the columns it runs over, and
/// the bot it opens.
pub type Agents = Vec<(usize, u16, u16, String)>;

/// `rows` with each of `names` drawn in the agents' color where the words
/// before it, on its row or ending the row before, are ones `after` says
/// lead to an agent, as a link draws it: [`agents_on`] finds them there.
pub fn name_agents(
    rows: Vec<Line<'static>>,
    names: &[&str],
    after: impl Fn(&str) -> bool,
) -> Vec<Line<'static>> {
    // Each name looked up by its length where a word starts, the longest
    // first, not every name tried at every character: a card of thousands
    // of agents is read through once.
    let set: std::collections::HashSet<&str> = (names.iter().copied())
        .filter(|name| !name.is_empty())
        .collect();
    let mut lengths: Vec<usize> = set.iter().map(|name| name.len()).collect();
    lengths.sort_unstable_by(|a, b| b.cmp(a));
    lengths.dedup();
    let mut before = String::new();
    let mut out = Vec::new();
    for row in rows {
        let mut said = before.clone();
        let mut spans = Vec::new();
        let (style, alignment) = (row.style, row.alignment);
        for span in row.spans {
            // An empty span is the row's own (a wrap's lead): kept.
            if span.content.is_empty() {
                spans.push(span);
                continue;
            }
            let style = span.style;
            let text = span.content.into_owned();
            let mut from = 0;
            let mut at = 0;
            while at < text.len() {
                // The longest name that fits: `lead review` over `lead`.
                let found = (!text[..at].ends_with(name_char))
                    .then(|| {
                        lengths.iter().find_map(|&len| {
                            let name = *set.get(text.get(at..at + len)?)?;
                            (!text[at + len..].starts_with(name_char)).then_some(name)
                        })
                    })
                    .flatten()
                    .filter(|_| {
                        let context = format!("{said}{}", &text[..at]);
                        after(&format!("{} ", context.trim_end()))
                    });
                match found {
                    Some(name) => {
                        if from < at {
                            spans.push(Span::styled(text[from..at].to_owned(), style));
                        }
                        let blue = style.fg(Color::Blue).remove_modifier(Modifier::DIM);
                        spans.push(Span::styled(name.to_owned(), blue));
                        at += name.len();
                        from = at;
                    }
                    None => at += text[at..].chars().next().map_or(1, char::len_utf8),
                }
            }
            if from < text.len() {
                spans.push(Span::styled(text[from..].to_owned(), style));
            }
            said.push_str(&text);
        }
        // A row's last words may lead to a name the next row starts with.
        before = format!("{} ", said.trim_end());
        let mut line = Line::from(spans).style(style);
        line.alignment = alignment;
        out.push(line);
    }
    out
}

/// Where [`name_agents`] drew each of `names` (as drawn, with its bot)
/// on `rows`.
pub fn agents_on(rows: &[Line<'static>], names: &[(String, String)]) -> Agents {
    let mut links = Agents::new();
    for (y, row) in rows.iter().enumerate() {
        let mut column = 0;
        for span in &row.spans {
            let wide = span.content.width();
            // A row's own name, bold, is its row's link already; one
            // [`name_agents`] drew, which takes away the row's mute, is a
            // name it leads to, bold or not (`question from lead`).
            if span.style.fg == Some(Color::Blue)
                && (!span.style.add_modifier.contains(Modifier::BOLD)
                    || span.style.sub_modifier.contains(Modifier::DIM))
                && let Some((_, bot)) = names.iter().find(|(name, _)| *name == span.content)
            {
                links.push((y, column as u16, (column + wide) as u16, bot.clone()));
            }
            column += wide;
        }
    }
    links
}

/// Where a web address starts in `word`, if one does: not inside a word,
/// as in `xhttps://`.
fn web(word: &str) -> Option<usize> {
    scheme(word, &["https://", "http://"])
}

/// Where an address of one of `schemes` starts in `word`, if one does:
/// not inside a word.
fn scheme(word: &str, schemes: &[&str]) -> Option<usize> {
    let at = schemes
        .iter()
        .filter_map(|scheme| word.find(scheme))
        .min()?;
    (at == 0 || !word[..at].ends_with(|c: char| c.is_ascii_alphanumeric())).then_some(at)
}

/// `parts` without `lead` cells at the start and `over` at the end.
fn shorten(parts: &mut Vec<Part>, mut lead: usize, mut over: usize) {
    while lead > 0 && !parts.is_empty() {
        let first = &mut parts[0];
        let take = lead.min(first.2 - first.1);
        first.1 += take;
        lead -= take;
        if first.1 == first.2 {
            parts.remove(0);
        }
    }
    while over > 0 && !parts.is_empty() {
        let last = parts.last_mut().unwrap();
        let take = over.min(last.2 - last.1);
        last.2 -= take;
        over -= take;
        if last.2 == last.1 {
            parts.pop();
        }
    }
}

/// How many `(root, path)` existence checks are kept cached before evicting.
const FILE_CACHE_MAX: usize = 2_048;
/// How long a `(root, path)` existence check stays cached.
const FILE_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(2);

/// Bounded short-TTL cache for `(root, path) -> Option<String>` link checks so
/// rapid scrolling/streaming over repeated paths avoids redundant `stat()` calls.
#[derive(Default)]
struct FileCache {
    roots: std::collections::HashMap<
        std::path::PathBuf,
        std::collections::HashMap<String, (std::time::Instant, Option<String>)>,
    >,
    count: usize,
}

impl FileCache {
    fn lookup(
        &mut self,
        root: &Path,
        path: &str,
        now: std::time::Instant,
        resolve: impl FnOnce() -> Option<String>,
    ) -> Option<String> {
        if let Some((at, cached)) = self.roots.get(root).and_then(|inner| inner.get(path))
            && now >= *at
            && now.duration_since(*at) < FILE_CACHE_TTL
        {
            return cached.clone();
        }
        if self.count >= FILE_CACHE_MAX {
            self.evict(now);
        }
        let value = resolve();
        let inner = self.roots.entry(root.to_path_buf()).or_default();
        if inner
            .insert(path.to_owned(), (now, value.clone()))
            .is_none()
        {
            self.count += 1;
        }
        value
    }

    fn evict(&mut self, now: std::time::Instant) {
        let mut kept = 0usize;
        self.roots.retain(|_, inner| {
            inner.retain(|_, (at, _)| now >= *at && now.duration_since(*at) < FILE_CACHE_TTL);
            kept += inner.len();
            !inner.is_empty()
        });
        if kept >= FILE_CACHE_MAX {
            self.roots.clear();
            self.count = 0;
        } else {
            self.count = kept;
        }
    }
}

thread_local! {
    static FILE_CACHE: std::cell::RefCell<FileCache> =
        std::cell::RefCell::new(FileCache::default());
}

fn cached_file(
    root: &Path,
    path: &str,
    resolve: impl FnOnce() -> Option<String>,
) -> Option<String> {
    let now = std::time::Instant::now();
    FILE_CACHE.with(|cache| cache.borrow_mut().lookup(root, path, now, resolve))
}

/// Where `word` opens, if it names a file or folder that is there:
/// relative to `workspace`, absolute, or under `~/`, with any `:LINE`,
/// `:LINE:COL` or `#L…` after it left off. A `file://` address.
pub fn file(workspace: &Path, word: &str) -> Option<String> {
    let path = word.split('#').next().unwrap_or(word);
    let mut path = path;
    for _ in 0..2 {
        if let Some((head, tail)) = path.rsplit_once(':')
            && !tail.is_empty()
            && tail.bytes().all(|b| b.is_ascii_digit())
        {
            path = head;
        }
    }
    // A word with no folder in it or file kind after a dot is not a path,
    // nor is one that is only dots, or an address of another kind.
    if !(path.contains('/') || path.contains('.'))
        || !path.contains(|c: char| c.is_ascii_alphanumeric())
        || path.contains("://")
        || path.len() > 1024
    {
        return None;
    }
    if let Some(rest) = path.strip_prefix("~/") {
        let home = std::path::PathBuf::from(std::env::var_os("HOME")?);
        return cached_file(&home, rest, || {
            let full = home.join(rest);
            (full.is_absolute() && full.exists())
                .then(|| file_url(&full))
                .flatten()
        });
    }
    let rel = Path::new(path);
    if rel.is_absolute() {
        return cached_file(Path::new(""), path, || {
            rel.exists().then(|| file_url(rel)).flatten()
        });
    }
    cached_file(workspace, path, || {
        let full = workspace.join(path);
        (full.is_absolute() && full.exists())
            .then(|| file_url(&full))
            .flatten()
    })
}

/// Where a `file://` address opens, if the file or folder it names is
/// there on this machine: `file:///PATH` or `file://localhost/PATH`, its
/// escapes read back as the path's own characters (an escaped `#` or
/// `:12` is part of the name, not a line), its `#L…` line kept. An
/// address on another host opens nothing.
fn file_address(url: &str) -> Option<String> {
    let rest = url.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    if !rest.starts_with('/') {
        return None;
    }
    let (path, line) = crate::pane::file_url(&format!("file://{rest}"))?;
    let url = match path.to_str() {
        Some(key) => cached_file(Path::new(""), key, || {
            path.exists().then(|| file_url(&path)).flatten()
        })?,
        None => {
            if !path.exists() {
                return None;
            }
            file_url(&path)?
        }
    };
    Some(match line {
        Some(line) => format!("{url}#L{line}"),
        None => url,
    })
}

/// The `file://` address of the absolute path `full`, every byte but
/// the plainest escaped, so a space, `#` or `%` in it stays the file's.
pub fn file_url(full: &Path) -> Option<String> {
    let mut url = String::from("file://");
    for byte in full.to_str()?.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            url.push(byte as char);
        } else {
            url.push_str(&format!("%{byte:02X}"));
        }
    }
    Some(url)
}

/// [`file`], with the line `word` names after the path, if any, as
/// `#L…`: where the full screen's preview of it opens.
pub fn file_line(workspace: &Path, word: &str) -> Option<String> {
    let url = file(workspace, word)?;
    let line = match word.split_once("#L") {
        Some((_, line)) => line.split(|c: char| !c.is_ascii_digit()).next(),
        None => {
            let numbers: Vec<&str> = (word.rsplit(':'))
                .take(2)
                .take_while(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
                .collect();
            numbers.last().copied()
        }
    };
    Some(match line.filter(|line| !line.is_empty()) {
        Some(line) => format!("{url}#L{line}"),
        None => url,
    })
}

/// Whether an address that [`run`] stopped at `end` of `row` ends there,
/// rather than at a character it holds that `run` does not follow.
fn ends(row: &[&str], end: usize) -> bool {
    row.get(end)
        .is_none_or(|symbol| symbol.is_ascii() || symbol.trim().is_empty())
}

/// Where the address starting at `start` ends: at a space, or at a
/// character an address does not hold or is not plain ASCII.
fn run(row: &[&str], start: usize) -> usize {
    (start..row.len())
        .find(|&at| {
            let symbol = row[at];
            symbol.chars().count() != 1
                || symbol
                    .chars()
                    .any(|c| c.is_whitespace() || !c.is_ascii_graphic() || "<>\"`".contains(c))
        })
        .unwrap_or(row.len())
}

/// The address without what ends its sentence: trailing punctuation, and
/// a closing bracket it does not open.
fn trim(url: &str) -> String {
    let mut url = url.to_owned();
    while let Some(last) = url.chars().last() {
        let opens = |open| url.matches(open).count() >= url.matches(last).count();
        let keep = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' => false,
            ')' => opens('('),
            ']' => opens('['),
            _ => true,
        };
        if keep {
            break;
        }
        url.pop();
    }
    url
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{layout::Rect, text::Line, widgets::Paragraph, widgets::Widget};

    #[test]
    fn a_rows_names_link_the_longest_bold_too_and_keep_the_row_as_it_was() {
        use ratatui::style::Stylize;
        let names = [
            ("lead".to_owned(), "calc.lead".to_owned()),
            ("lead review".to_owned(), "calc.lead.review".to_owned()),
        ];
        let shown = ["lead", "lead review"];
        let after = |said: &str| said.ends_with("on ") || said.ends_with("from ");
        // The longest name that fits, not the first that starts there.
        let rows = name_agents(vec![Line::from("waiting on lead review")], &shown, after);
        assert_eq!(
            agents_on(&rows, &names),
            [(0, 11, 22, "calc.lead.review".to_owned())]
        );
        // A bold name a row leads to opens; the row's own bold name does not.
        let row = Line::from(vec![
            Span::raw("lead").fg(Color::Blue).bold(),
            Span::raw(" · question from "),
            Span::raw("lead").bold(),
        ]);
        let rows = name_agents(vec![row], &shown, after);
        assert_eq!(
            agents_on(&rows, &names),
            [(0, 21, 25, "calc.lead".to_owned())]
        );
        // An empty span and the row's alignment are kept.
        let row = Line::from(vec![Span::raw(""), Span::raw("• from lead")]).centered();
        let rows = name_agents(vec![row], &shown, after);
        assert_eq!(rows[0].spans[0].content, "");
        assert_eq!(rows[0].alignment, Some(ratatui::layout::Alignment::Center));
    }

    fn drawn(rows: &[&str], width: u16) -> Buffer {
        draw(
            rows.iter().map(|r| Line::from(r.to_string())).collect(),
            width,
        )
    }

    fn draw(lines: Vec<Line<'static>>, width: u16) -> Buffer {
        let mut buf = Buffer::empty(Rect::new(0, 0, width, lines.len() as u16));
        Paragraph::new(lines).render(buf.area, &mut buf);
        buf
    }

    /// How each of `rows` goes on from the row above, as wrapping laid it.
    fn goes(rows: &[Line<'static>]) -> Vec<Goes> {
        rows.iter().map(Goes::of).collect()
    }

    /// Rows that go on from none above.
    fn apart(rows: usize) -> Vec<Goes> {
        vec![Goes::default(); rows]
    }

    /// Each link as its row, columns and address, the rows going on from
    /// the row above as `goes` says.
    fn links(buf: &Buffer, goes: &[Goes]) -> Vec<(u16, u16, u16, String)> {
        let mut out = Vec::new();
        for (x, y, cell) in cells(buf, goes, |_| None) {
            if let Some(rest) = cell.symbol().strip_prefix("\x1b]8;;") {
                let url = rest.split('\x1b').next().unwrap().to_owned();
                out.push((y, x, x, url));
            }
            if cell.symbol().ends_with("\x1b]8;;\x1b\\") {
                out.last_mut().unwrap().2 = x;
            }
        }
        out
    }

    #[test]
    fn an_address_in_a_row_is_linked_without_its_sentence_end() {
        let buf = drawn(
            &["• See https://github.com/lydakis/agent/pull/172. Or (https://x.io/a_(b))."],
            80,
        );
        assert_eq!(
            links(&buf, &apart(1)),
            [
                (
                    0,
                    6,
                    46,
                    "https://github.com/lydakis/agent/pull/172".to_owned()
                ),
                (0, 53, 70, "https://x.io/a_(b)".to_owned()),
            ]
        );
    }

    #[test]
    fn an_address_cut_over_rows_links_every_part() {
        let url = "https://example.com/a/very/long/path/that/takes/three/rows?x=1";
        let line = Line::from(format!("  see {url} then"));
        let rows = crate::transcript::wrap(line, 24, "".into(), "    ".into());
        let goes = goes(&rows);
        let cut: Vec<bool> = goes.iter().map(|goes| goes.cut).collect();
        assert_eq!(cut, [false, false, true, true, true]);
        let found = links(&draw(rows, 24), &goes);
        assert_eq!(
            found.iter().map(|(y, ..)| *y).collect::<Vec<_>>(),
            [1, 2, 3, 4]
        );
        assert!(found.iter().all(|link| link.3 == url), "{found:?}");
    }

    #[test]
    fn an_address_cut_over_rows_under_a_bar_links_every_part_whole() {
        // As a decision's card draws its why: a bar down its side, and an
        // address cut onto the row under it.
        let url = "https://example.com/a/very/long/path/that/takes/two/rows";
        let bar = || Span::raw("┃ ");
        let line = Line::from(format!("The diff is at {url} and it is long"));
        let rows = crate::transcript::wrap(line, 40, bar(), bar());
        let drawn: Vec<String> = rows.iter().map(|row| row.to_string()).collect();
        assert_eq!(
            drawn,
            [
                "┃ The diff is at ",
                "┃ https://example.com/a/very/long/path/t",
                "┃ hat/takes/two/rows and it is long",
            ]
        );
        let found = links(&draw(rows.clone(), 40), &goes(&rows));
        assert_eq!(
            found,
            [(1, 2, 39, url.to_owned()), (2, 2, 19, url.to_owned())],
            "both parts open the whole address, the bar no part of it"
        );
        // Under an indent past the bar too, as an option's explanation.
        let under = || Line::from(vec![bar(), Span::raw("   ")]);
        let line = Line::from(format!("Look at {url} then"));
        let rows = crate::transcript::wrap_lines(line, 40, under(), under());
        let found = links(&draw(rows.clone(), 40), &goes(&rows));
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(
            found.iter().all(|link| link.3 == url && link.1 == 5),
            "{found:?}"
        );
    }

    #[test]
    fn a_markdown_links_text_wrapped_under_a_bar_opens_its_address() {
        let line = Line::from(crate::transcript::inline(
            "See [the long pull request](https://example.com/p) now",
            Default::default(),
        ));
        let rows = crate::transcript::wrap(line, 22, "┃ ".into(), "┃ ".into());
        let drawn: Vec<String> = rows.iter().map(|row| row.to_string()).collect();
        assert_eq!(
            drawn,
            [
                "┃ See the long pull ",
                "┃ request ",
                "┃ (https://example.com",
                "┃ /p) now"
            ]
        );
        let found = links(&draw(rows.clone(), 22), &goes(&rows));
        let rows: Vec<u16> = found.iter().map(|link| link.0).collect();
        assert_eq!(rows, [0, 1, 2, 3]);
        assert_eq!((found[0].1, found[0].2), (6, 18), "from `the` to `pull`");
        assert!(found.iter().all(|link| link.3 == "https://example.com/p"));
    }

    /// `text` as a reply draws it, `width` wide.
    fn reply(text: &str, width: usize) -> (Buffer, Vec<Goes>) {
        let mut markdown = crate::transcript::Markdown::default();
        let rows =
            crate::transcript::markdown(&mut markdown, text, width, ("• ".into(), "  ".into()));
        (draw(rows.clone(), width as u16), goes(&rows))
    }

    #[test]
    fn an_address_cut_in_a_tables_cell_links_every_part_whole() {
        let url = "https://example.com/lydakis/agent/pull/1489/files#diff-0123456789abcdef";
        let (buf, goes) = reply(&format!("| PR | where |\n|---|---|\n| 1489 | {url} |"), 50);
        let rows: Vec<String> = (0..buf.area.height)
            .map(|y| {
                (0..50)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect();
        assert_eq!(
            rows[3..5],
            [
                "  │ 1489 │ https://example.com/lydakis/agent/pul │",
                "  │      │ l/1489/files#diff-0123456789abcdef    │",
            ]
        );
        // Each part, from its first column to its last, opens the whole.
        assert_eq!(
            links(&buf, &goes),
            [(3, 11, 47, url.to_owned()), (4, 11, 44, url.to_owned())]
        );
        // A word cut in a later cell leaves an address in an earlier one
        // on the row it goes on in.
        let (buf, goes) = reply(
            "| a | b |\n|---|---|\n| some explanation https://a.io | abcdefghijklmnopqrstuvwxyz0123 |",
            49,
        );
        let found = links(&buf, &goes);
        let urls: Vec<&str> = found.iter().map(|link| link.3.as_str()).collect();
        assert_eq!(urls, ["https://a.io"], "{found:?}");
        // A word that fits its cell, the next row's another: two links,
        // each its own.
        let (buf, goes) = reply("| a |\n|---|\n| https://a.io/xyz https://b.io |", 21);
        let found = links(&buf, &goes);
        let urls: Vec<&str> = found.iter().map(|link| link.3.as_str()).collect();
        assert_eq!(urls, ["https://a.io/xyz", "https://b.io"], "{found:?}");
    }

    #[test]
    fn an_address_at_a_row_end_takes_no_next_line_it_was_not_cut_into() {
        let buf = drawn(&["  https://example.com/123456789", "  Next step"], 31);
        assert_eq!(
            links(&buf, &apart(2)),
            [(0, 2, 30, "https://example.com/123456789".to_owned())]
        );
    }

    #[test]
    fn an_address_with_a_character_beyond_ascii_is_not_linked_short() {
        let buf = drawn(&["https://example.com/café and https://ok.io"], 50);
        assert_eq!(
            links(&buf, &apart(1)),
            [(0, 29, 41, "https://ok.io".to_owned())]
        );
        assert!(
            cells(&drawn(&["https://münchen.de/path"], 40), &apart(1), |_| {
                None
            })
            .is_empty()
        );
    }

    /// A markdown link's line as a reply draws it, wrapped to `width`.
    fn markdown(text: &str, width: usize) -> (Buffer, Vec<Goes>) {
        let line = Line::from(crate::transcript::inline(text, Default::default()));
        let rows = crate::transcript::wrap(line, width, "• ".into(), "  ".into());
        let goes = goes(&rows);
        (draw(rows, width as u16), goes)
    }

    #[test]
    fn a_markdown_links_text_opens_its_address() {
        let (buf, cut) = markdown("Opened [PR #231](https://example.com/pull/231).", 80);
        let url = "https://example.com/pull/231".to_owned();
        assert_eq!(
            links(&buf, &cut),
            [(0, 9, 15, url.clone()), (0, 18, 45, url)],
            "the underlined text and the address after it"
        );
        // Wrapped: its text over two rows, the address on the next.
        let (buf, cut) = markdown("See [the long pull request](https://example.com/p) now", 20);
        let rows: Vec<String> = (0..buf.area.height)
            .map(|y| (0..20).map(|x| buf[(x, y)].symbol()).collect())
            .collect();
        assert_eq!(
            rows,
            [
                "• See the long pull ",
                "  request           ",
                "  (https://example.c",
                "  om/p) now         "
            ]
        );
        let found = links(&buf, &cut);
        let rows: Vec<u16> = found.iter().map(|link| link.0).collect();
        assert_eq!(rows, [0, 1, 2, 3]);
        assert_eq!((found[0].1, found[0].2), (6, 18), "from `the` to `pull`");
        assert!(found.iter().all(|link| link.3 == "https://example.com/p"));
    }

    #[test]
    fn a_path_that_is_there_opens_as_a_file() {
        let dir = std::env::temp_dir().join(format!("sonny-links-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/main.rs"), "").unwrap();
        std::fs::write(dir.join("a b.md"), "").unwrap();
        let main = format!("file://{}/src/main.rs", dir.display());
        let opens = |text: &str, width: usize| {
            let (buf, cut) = markdown(text, width);
            cells(&buf, &cut, |word| file(&dir, word))
                .iter()
                .filter_map(|(x, _, cell)| {
                    let rest = cell.symbol().strip_prefix("\x1b]8;;")?;
                    Some((*x, rest.split('\x1b').next().unwrap().to_owned()))
                })
                .collect::<Vec<_>>()
        };
        // In code, with a line after it; and a markdown link's text.
        assert_eq!(
            opens("In `src/main.rs:12:3`, done.", 80),
            [(5, main.clone())]
        );
        assert_eq!(
            opens("See [main](src/main.rs).", 80),
            [(6, main.clone()), (12, main.clone())]
        );
        let absolute = format!("{}/src/main.rs#L4", dir.display());
        assert_eq!(opens(&absolute, absolute.len() + 2), [(2, main.clone())]);
        let wrapped = opens(&absolute, 20);
        assert!(wrapped.len() > 1, "the path wraps over several rows");
        assert!(wrapped.iter().all(|(x, target)| *x == 2 && target == &main));
        // Not there, not a path, or only part of a word.
        assert!(opens("src/gone.rs, e.g. 0.4.1 and .. or ./", 80).is_empty());
        assert_eq!(
            file(&dir, "a b.md"),
            Some(format!("file://{}/a%20b.md", dir.display()))
        );
        // For the preview, the line goes with it.
        let main = format!("file://{}/src/main.rs", dir.display());
        assert_eq!(
            file_line(&dir, "src/main.rs:12:3"),
            Some(format!("{main}#L12"))
        );
        assert_eq!(file_line(&dir, "src/main.rs:7"), Some(format!("{main}#L7")));
        assert_eq!(
            file_line(&dir, "src/main.rs#L40-L44"),
            Some(format!("{main}#L40"))
        );
        assert_eq!(file_line(&dir, "src/main.rs"), Some(main.clone()));
        // A `file://` address opens when its file is there: escapes read
        // back as the name's own characters, its line kept.
        let spaced = format!("file://{}/a%20b.md", dir.display());
        assert_eq!(
            opens(&format!("Wrote {spaced}."), 200),
            [(8, spaced.clone())]
        );
        assert_eq!(
            opens(&format!("{main}#L4"), 200),
            [(2, format!("{main}#L4"))]
        );
        let local = format!("file://localhost{}/src/main.rs", dir.display());
        assert_eq!(opens(&local, 200), [(2, main.clone())]);
        let gone = format!("file://{}/src/gone.rs", dir.display());
        assert!(opens(&format!("see {gone}"), 200).is_empty());
        assert!(opens(&format!("x{main}"), 200).is_empty(), "inside a word");
        // Another host's, or a relative one, is no file here.
        assert!(opens("file://host/src/main.rs", 200).is_empty());
        assert!(opens("file://src/main.rs", 200).is_empty());
        // `%23` and `%3A12` are the name's, not a line or a fragment.
        std::fs::write(dir.join("report#draft.md"), "").unwrap();
        let hashed = format!("file://{}/report%23draft.md", dir.display());
        assert_eq!(opens(&hashed, 200), [(2, hashed.clone())]);
        let colon = format!("file://{}/src/main.rs%3A12", dir.display());
        assert!(opens(&colon, 200).is_empty(), "no file is named main.rs:12");
        // A file's `'s` is no part of it, unless its name ends so.
        assert_eq!(opens("src/main.rs's tests", 80), [(2, main.clone())]);
        std::fs::write(dir.join("src/owner's"), "").unwrap();
        let owners = format!("file://{}/src/owner%27s", dir.display());
        assert_eq!(opens("see src/owner's", 80), [(6, owners)]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn text_without_an_address_has_no_links() {
        assert!(
            cells(
                &drawn(&["http is a protocol; xhttps://no"], 40),
                &apart(1),
                |_| None
            )
            .is_empty()
        );
    }

    #[test]
    fn a_word_may_be_an_agents_name_only_as_a_project_names_them() {
        for word in ["calc.neg", "shop.web.fix", "a1.b_2-c", "e.g", "_tools.lead"] {
            assert!(may_name(word), "{word}");
        }
        for word in [
            "neg",
            "0.7.0",
            ".hidden",
            "calc.",
            "calc..neg",
            "a/b.c",
            "x*.y",
            "ab",
        ] {
            assert!(!may_name(word), "{word}");
        }
    }

    #[test]
    fn a_name_is_asked_about_once_and_opens_once_it_is_an_agents() {
        let mut names = Names::default();
        assert_eq!(names.link("calc.neg"), None);
        assert_eq!(names.link("calc.neg"), None);
        assert_eq!(names.link("main.rs"), None);
        assert_eq!(names.link("plain"), None);
        assert_eq!(names.wanted(), ["calc.neg", "main.rs"]);
        assert!(names.wanted().is_empty());
        names.learn("calc.neg".into(), true);
        names.learn("main.rs".into(), false);
        assert_eq!(
            names.link("calc.neg").as_deref(),
            Some("sonny:agent/calc.neg")
        );
        assert_eq!(names.link("main.rs"), None);
        assert!(names.wanted().is_empty(), "not asked again at once");
        let long_ago = std::time::Instant::now() - NOT_NAMES_KEPT;
        names.known.insert("main.rs".into(), Some(long_ago));
        assert_eq!(names.link("main.rs"), None);
        assert_eq!(
            names.wanted(),
            ["main.rs"],
            "asked again once it was a while"
        );
    }

    #[test]
    fn file_cache_hits_expires_after_ttl_and_bounds_entries() {
        let mut cache = FileCache::default();
        let root = Path::new("/tmp/root");
        let t0 = std::time::Instant::now();
        let mut calls = 0usize;
        let first = cache.lookup(root, "src/lib.rs", t0, || {
            calls += 1;
            Some("file:///tmp/root/src/lib.rs".into())
        });
        assert_eq!(first.as_deref(), Some("file:///tmp/root/src/lib.rs"));
        assert_eq!(calls, 1);
        // Within TTL: cached hit does not invoke resolver again.
        let second = cache.lookup(
            root,
            "src/lib.rs",
            t0 + std::time::Duration::from_millis(500),
            || {
                calls += 1;
                None
            },
        );
        assert_eq!(second, first);
        assert_eq!(calls, 1);
        // Negative results are cached within TTL too.
        let miss = cache.lookup(root, "nope.rs", t0, || {
            calls += 1;
            None
        });
        assert_eq!(miss, None);
        assert_eq!(calls, 2);
        let miss2 = cache.lookup(
            root,
            "nope.rs",
            t0 + std::time::Duration::from_millis(500),
            || {
                calls += 1;
                Some("should-not-run".into())
            },
        );
        assert_eq!(miss2, None);
        assert_eq!(calls, 2);
        // Past TTL: entry expires and resolver runs again.
        let refreshed = cache.lookup(root, "src/lib.rs", t0 + FILE_CACHE_TTL, || {
            calls += 1;
            None
        });
        assert_eq!(refreshed, None);
        assert_eq!(calls, 3);
        // Bounded at FILE_CACHE_MAX: inserting past max evicts cleanly.
        let t1 = t0 + FILE_CACHE_TTL + std::time::Duration::from_secs(1);
        for i in 0..=FILE_CACHE_MAX + 10 {
            let _ = cache.lookup(root, &format!("f{i}.rs"), t1, || None);
        }
        assert!(cache.count <= FILE_CACHE_MAX);
    }

    #[test]
    fn file_lookup_serves_cached_result_without_restatting_within_ttl() {
        let dir = std::env::temp_dir().join(format!("sonny-link-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ephemeral.rs");
        std::fs::write(&path, "fn main() {}\n").unwrap();
        let expected = format!("file://{}/ephemeral.rs", dir.display());
        assert_eq!(file(&dir, "ephemeral.rs:10"), Some(expected.clone()));
        // Remove file: within TTL, the cached existence check returns the same URL
        // without re-statting (and shares the cache across line numbers).
        std::fs::remove_file(&path).unwrap();
        assert_eq!(file(&dir, "ephemeral.rs:42"), Some(expected));
        // Clear thread-local cache and verify it now sees the file is gone.
        FILE_CACHE.with(|cache| *cache.borrow_mut() = FileCache::default());
        assert_eq!(file(&dir, "ephemeral.rs:42"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
