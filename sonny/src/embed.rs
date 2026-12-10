//! A program run on a terminal of Sonny's own and drawn in a pane: the
//! side chat's Sonny, beside the conversation instead of over it. Its
//! output is read as a terminal reads it (vt100), and keys, pastes and
//! the mouse go to it as a terminal would send them. What it asks the
//! terminal (the theme's colors and its light or dark, the cursor, which
//! terminal this is) is answered here with what the terminal Sonny runs in
//! said, as that terminal would; and once it asks for color-scheme
//! reports (mode 2031), each switch between light and dark that terminal
//! makes, and each color it answers anew, is reported to it, so it follows
//! the theme as the main window does. What it copies (OSC 52) is kept for
//! Sonny to put on the clipboard, as the terminal Sonny runs in would
//! have.
use std::io::{Read, Write};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use crate::term::{Rgb, Theme};

use portable_pty::{CommandBuilder, MasterPty, PtySize};
use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind},
    layout::Rect,
    style::{Color, Modifier, Style},
};

pub struct Embedded {
    parser: Arc<Mutex<vt100::Parser>>,
    /// What goes to the program: keys, pastes and answers, written in
    /// order on a thread of its own, so a program that stops reading holds
    /// that thread, never the window.
    writer: std::sync::mpsc::Sender<Vec<u8>>,
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    size: (u16, u16),
    copied: Arc<Mutex<Vec<String>>>,
    opened: Arc<Mutex<Option<Opened>>>,
    /// The program gave the keys back since last asked ([`give_back`]).
    left: Arc<AtomicBool>,
    /// The program asked for color-scheme reports (mode 2031).
    follows: Arc<AtomicBool>,
    /// The program, an agent's Sonny, holds work ending it would lose
    /// ([`keeps`]).
    kept: Arc<AtomicBool>,
    /// A key, a paste or the mouse sent since the program last said
    /// whether it holds such work: it may hold what was sent, not yet read.
    unheard: Arc<AtomicBool>,
    /// The light or dark and the colors the program was last told of.
    told: (bool, Theme),
}

impl Embedded {
    /// `command` started on a terminal `rows` by `cols`, its screen read
    /// on a thread that calls `drawn` after each read. What it asks of the
    /// theme is answered with what Sonny's own terminal says as it asks.
    pub fn spawn(
        command: CommandBuilder,
        rows: u16,
        cols: u16,
        drawn: impl Fn() + Send + 'static,
    ) -> Result<Self, String> {
        let (rows, cols) = (rows.max(2), cols.max(10));
        // Its terminal's two ends are made, as a pipe is, and it starts,
        // while no other start can catch them (`agent_client::process`).
        let held = agent_client::process::held();
        let pty = portable_pty::native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| e.to_string())?;
        let child = pty
            .slave
            .spawn_command(command)
            .map_err(|e| e.to_string())?;
        drop(held);
        drop(pty.slave);
        let mut reader = pty.master.try_clone_reader().map_err(|e| e.to_string())?;
        let mut input = pty.master.take_writer().map_err(|e| e.to_string())?;
        let (writer, written) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            while let Ok(bytes) = written.recv() {
                if input
                    .write_all(&bytes)
                    .and_then(|()| input.flush())
                    .is_err()
                {
                    break;
                }
            }
        });
        let parser = Arc::new(Mutex::new(vt100::Parser::new(
            nonzero(rows),
            nonzero(cols),
            0,
        )));
        let copied = Arc::new(Mutex::new(Vec::new()));
        let opened = Arc::new(Mutex::new(None));
        let (screen, replies, copies) = (parser.clone(), writer.clone(), copied.clone());
        let opens = opened.clone();
        let left = Arc::new(AtomicBool::new(false));
        let leaves = left.clone();
        let follows = Arc::new(AtomicBool::new(false));
        let following = follows.clone();
        let kept = Arc::new(AtomicBool::new(false));
        let keeping = kept.clone();
        let unheard = Arc::new(AtomicBool::new(false));
        let hearing = unheard.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 16 * 1024];
            // The start of a question a read cut off, kept for the next.
            let mut held = Vec::new();
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let Ok(mut parser) = screen.lock() else {
                    break;
                };
                let mut read = std::mem::take(&mut held);
                read.extend_from_slice(&buf[..n]);
                let (cut, rest) = pieces(&read);
                let mut answers = Vec::new();
                for piece in cut {
                    match piece {
                        Piece::Output(bytes) => parser.process(bytes),
                        Piece::Asked(query) => answers.push(answer(
                            query,
                            &parser,
                            crate::term::light(),
                            crate::term::theme(),
                        )),
                        Piece::Follows(on) => following.store(on, Ordering::Relaxed),
                        Piece::Keeps(on) => {
                            keeping.store(on, Ordering::Relaxed);
                            hearing.store(false, Ordering::Relaxed);
                        }
                        Piece::Leaves => leaves.store(true, Ordering::Relaxed),
                        Piece::Copied(payload) => {
                            if let Some(text) = copy_text(payload)
                                && let Ok(mut copies) = copies.lock()
                            {
                                copies.push(text);
                            }
                        }
                        Piece::Opens(asked) => {
                            let (bot, land, turn) = match asked.strip_suffix(LAND) {
                                Some(bot) => (bot, true, None),
                                None => match turn_of(asked) {
                                    Some((bot, turn)) => (bot, false, Some(turn)),
                                    None => (asked, false, None),
                                },
                            };
                            if let Some(bot) = agent_name(bot)
                                && let Ok(mut opened) = opens.lock()
                            {
                                *opened = Some((bot, land, turn));
                            }
                        }
                    }
                }
                drop(parser);
                held = rest.to_vec();
                for answer in answers {
                    let _ = replies.send(answer);
                }
                drawn();
            }
            drawn();
        });
        Ok(Self {
            parser,
            writer,
            master: pty.master,
            child,
            size: (rows, cols),
            copied,
            opened,
            left,
            follows,
            kept,
            unheard,
            told: (crate::term::light(), crate::term::theme()),
        })
    }

    /// The program told, once it asked for color-scheme reports, that the
    /// terminal Sonny runs in is `now` light or dark with these colors,
    /// when that changed since it was last told: as a terminal reports a
    /// switch, so it asks the colors that go with it, answered with these.
    /// Whether it was told.
    fn tell(&mut self, now: (bool, Theme)) -> bool {
        if now == self.told || !self.follows.load(Ordering::Relaxed) {
            return false;
        }
        self.told = now;
        self.send(scheme(now.0).as_bytes());
        true
    }

    /// The agent the program, an agent's Sonny, asked to show in its
    /// place since last asked ([`open_here`]), if it asked, and whether it
    /// lands on what that agent needs, or on the start of a turn.
    pub fn opened(&self) -> Option<Opened> {
        self.opened.lock().ok().and_then(|mut opened| opened.take())
    }

    /// Whether the program, an agent's Sonny, holds work ending it would
    /// lose, as it last said ([`keeps`]), or was sent a key, a paste or the
    /// mouse it has not said that of since: it says so after each it reads.
    pub fn keeps(&self) -> bool {
        self.kept.load(Ordering::Relaxed) || self.unheard.load(Ordering::Relaxed)
    }

    /// Whether the program, an agent's Sonny, gave the keys back since
    /// last asked ([`give_back`]).
    pub fn left(&self) -> bool {
        self.left.swap(false, Ordering::Relaxed)
    }

    /// What the program copied since last asked, oldest first.
    pub fn copied(&self) -> Vec<String> {
        self.copied
            .lock()
            .map(|mut copied| std::mem::take(&mut *copied))
            .unwrap_or_default()
    }

    /// Whether the program has ended.
    pub fn ended(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    fn send(&self, bytes: &[u8]) {
        let _ = self.writer.send(bytes.to_vec());
    }

    /// The person's input sent: unheard until the program says whether it
    /// holds work again ([`Embedded::keeps`]).
    fn input(&self, bytes: &[u8]) {
        self.unheard.store(true, Ordering::Relaxed);
        self.send(bytes);
    }

    /// A key, as a terminal sends it.
    pub fn key(&self, key: KeyEvent) {
        let application = self
            .parser
            .lock()
            .is_ok_and(|p| p.screen().application_cursor());
        if let Some(bytes) = key_bytes(key, application) {
            self.input(&bytes);
        }
    }

    /// Pasted text, bracketed when the program asked for that.
    pub fn paste(&self, text: &str) {
        let bracketed = self
            .parser
            .lock()
            .is_ok_and(|p| p.screen().bracketed_paste());
        let mut bytes = Vec::new();
        if bracketed {
            bytes.extend_from_slice(b"\x1b[200~");
        }
        bytes.extend_from_slice(text.as_bytes());
        if bracketed {
            bytes.extend_from_slice(b"\x1b[201~");
        }
        self.input(&bytes);
    }

    /// The mouse over the program's screen, whose first cell is at
    /// `(x, y)`, sent when it asked for the mouse; whether it did.
    pub fn mouse(&self, mouse: MouseEvent, x: u16, y: u16) -> bool {
        let wanted = self
            .parser
            .lock()
            .is_ok_and(|p| p.screen().mouse_protocol_mode() != vt100::MouseProtocolMode::None);
        if !wanted {
            return false;
        }
        let (column, row) = (
            mouse.column.saturating_sub(x) + 1,
            mouse.row.saturating_sub(y) + 1,
        );
        let mut code = match mouse.kind {
            MouseEventKind::Down(button) | MouseEventKind::Up(button) => match button {
                MouseButton::Left => 0,
                MouseButton::Middle => 1,
                MouseButton::Right => 2,
            },
            MouseEventKind::Drag(button) => {
                32 + match button {
                    MouseButton::Left => 0,
                    MouseButton::Middle => 1,
                    MouseButton::Right => 2,
                }
            }
            MouseEventKind::Moved => 35,
            MouseEventKind::ScrollUp => 64,
            MouseEventKind::ScrollDown => 65,
            MouseEventKind::ScrollLeft => 66,
            MouseEventKind::ScrollRight => 67,
        };
        if mouse.modifiers.contains(KeyModifiers::SHIFT) {
            code += 4;
        }
        if mouse.modifiers.contains(KeyModifiers::ALT) {
            code += 8;
        }
        if mouse.modifiers.contains(KeyModifiers::CONTROL) {
            code += 16;
        }
        let end = match mouse.kind {
            MouseEventKind::Up(_) => 'm',
            _ => 'M',
        };
        self.input(format!("\x1b[<{code};{column};{row}{end}").as_bytes());
        true
    }

    /// The program's screen drawn in `area`, the terminal it runs on made
    /// that size first; and where its cursor is, if it shows one.
    pub fn render(&mut self, area: Rect, buf: &mut Buffer) -> Option<(u16, u16)> {
        if area.width == 0 || area.height == 0 {
            return None;
        }
        // Drawn again as the terminal switches: its theme told first.
        self.tell((crate::term::light(), crate::term::theme()));
        let size = (area.height, area.width);
        if size != self.size {
            self.size = size;
            let _ = self.master.resize(PtySize {
                rows: size.0,
                cols: size.1,
                pixel_width: 0,
                pixel_height: 0,
            });
            if let Ok(mut parser) = self.parser.lock() {
                parser.set_size(nonzero(size.0), nonzero(size.1));
            }
        }
        let parser = self.parser.lock().ok()?;
        let screen = parser.screen();
        for row in 0..area.height {
            for col in 0..area.width {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                let at = &mut buf[(area.x + col, area.y + row)];
                let text = cell.contents();
                at.set_symbol(if text.is_empty() { " " } else { text });
                let mut style = Style::new()
                    .fg(color(cell.fgcolor()))
                    .bg(color(cell.bgcolor()));
                if cell.bold() {
                    style = style.add_modifier(Modifier::BOLD);
                }
                // Quiet text stays quiet in the pane, as in the window.
                if cell.dim() {
                    style = style.add_modifier(Modifier::DIM);
                }
                if cell.italic() {
                    style = style.add_modifier(Modifier::ITALIC);
                }
                if cell.underline() {
                    style = style.add_modifier(Modifier::UNDERLINED);
                }
                if cell.inverse() {
                    style = style.add_modifier(Modifier::REVERSED);
                }
                at.set_style(style);
            }
        }
        if screen.hide_cursor() {
            return None;
        }
        let (row, col) = screen.cursor_position();
        Some((
            area.x + col.min(area.width - 1),
            area.y + row.min(area.height - 1),
        ))
    }
}

impl Drop for Embedded {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

/// A size the parser takes, one row or column at least.
fn nonzero(n: u16) -> std::num::NonZeroU16 {
    std::num::NonZeroU16::new(n).unwrap_or(std::num::NonZeroU16::MIN)
}

fn color(color: vt100::Color) -> Color {
    match color {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(n) => Color::Indexed(n),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

/// What a terminal is asked that this one answers.
#[derive(Debug, PartialEq, Clone, Copy)]
enum Query {
    /// OSC 11: the background color.
    Background,
    /// OSC 10: the foreground color.
    Foreground,
    /// OSC 4's colors 1 and 2: the theme's red and green.
    Red,
    Green,
    /// DSR 996: the color scheme, light or dark.
    Scheme,
    /// DA1: which terminal this is.
    Device,
    /// DSR 6: where the cursor is.
    Cursor,
}

#[derive(Debug, PartialEq)]
enum Piece<'a> {
    Output(&'a [u8]),
    Asked(Query),
    /// Color-scheme reports (mode 2031) asked for, or stopped.
    Follows(bool),
    /// OSC 52's `c;BASE64`: text the program put on the clipboard.
    Copied(&'a [u8]),
    /// [`OPEN`]'s agent: the one the program asks to show in its place.
    Opens(&'a [u8]),
    /// [`LEAVE`]: the program gives the keys back.
    Leaves,
    /// [`KEEPS`]: the program holds work ending it would lose, or none now.
    Keeps(bool),
}

/// Where OSC 52, a copy to the clipboard, starts.
const COPY: &[u8] = b"\x1b]52;";
/// The longest copy waited for over reads; a longer one is let through.
const MOST_COPIED: usize = 8 << 20;
/// An agent a program asked to show in its place: its name, whether it
/// lands on what the agent needs, and the turn it lands on, if one.
pub type Opened = (String, bool, Option<i64>);

/// Where an agent's Sonny drawn in a pane asks the Sonny it is drawn in
/// to show another agent there instead (`/switch` in the pane): an OSC of
/// Sonny's own, `OPEN` `AGENT` and ST, which no terminal reads.
const OPEN: &[u8] = b"\x1b]7700;open=";
/// After the agent's name in an [`OPEN`]: it lands on what the agent
/// needs, as one gone to from its row in `/status` or by `alt+n` does.
const LAND: &[u8] = b";land";
/// After the agent's name in an [`OPEN`], instead: it lands on the start
/// of this turn, as one a `/problems` report names.
const TURN: &[u8] = b";turn=";
/// The longest agent name an [`OPEN`] carries.
const MOST_OPENED: usize = 256;

/// Sonny's own too: the keys given back to the Sonny this one is drawn
/// in, which no terminal reads.
const LEAVE: &[u8] = b"\x1b]7700;keys\x1b\\";

/// Gives the keys back to the Sonny this one is drawn in, as `esc` with
/// nothing left to do here and `tab` with nothing typed do: its
/// conversation has them again. A terminal ignores it.
pub fn give_back() {
    #[cfg(test)]
    GAVE_BACK.fetch_add(1, Ordering::Relaxed);
    #[cfg(not(test))]
    {
        let mut stdout = std::io::stdout();
        let _ = stdout.write_all(LEAVE);
        let _ = stdout.flush();
    }
}

/// How often a test's Sonny gave the keys back.
#[cfg(test)]
pub static GAVE_BACK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Asks the Sonny this one is drawn in to show `bot` in its place, as
/// a click on an agent's name opens it there, landing on what it needs
/// with `land`, else on the start of `turn`; a terminal ignores it.
pub fn open_here(bot: &str, land: bool, turn: Option<i64>) {
    let land = match (land, turn) {
        (true, _) => ";land".to_owned(),
        (false, Some(turn)) => format!(";turn={turn}"),
        (false, None) => String::new(),
    };
    // A test says nothing to the terminal it is run in: what it asked is
    // kept for it to read.
    #[cfg(test)]
    if let Ok(mut asked) = OPENED_HERE.lock() {
        asked.push(format!("{bot}{land}"));
        return;
    }
    let mut stdout = std::io::stdout();
    let _ = write!(stdout, "\x1b]7700;open={bot}{land}\x1b\\");
    let _ = stdout.flush();
}

/// What a test's Sonny asked the one it is drawn in to show.
#[cfg(test)]
pub static OPENED_HERE: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// The agent's name and the turn an [`OPEN`] carried after it ([`TURN`]).
fn turn_of(asked: &[u8]) -> Option<(&[u8], i64)> {
    let at = asked
        .windows(TURN.len())
        .rposition(|window| window == TURN)?;
    let turn = std::str::from_utf8(&asked[at + TURN.len()..])
        .ok()?
        .parse()
        .ok()?;
    Some((&asked[..at], turn))
}

/// An agent's name an [`OPEN`] carried, if it reads as one.
fn agent_name(bytes: &[u8]) -> Option<String> {
    let name = std::str::from_utf8(bytes).ok()?;
    let fits = !name.is_empty()
        && name.len() <= MOST_OPENED
        && (name.chars()).all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
    fits.then(|| name.to_owned())
}

const ASKS: [(&[u8], Query); 11] = [
    (b"\x1b]11;?\x1b\\", Query::Background),
    (b"\x1b]11;?\x07", Query::Background),
    (b"\x1b]10;?\x1b\\", Query::Foreground),
    (b"\x1b]10;?\x07", Query::Foreground),
    (b"\x1b]4;1;?\x1b\\", Query::Red),
    (b"\x1b]4;1;?\x07", Query::Red),
    (b"\x1b]4;2;?\x1b\\", Query::Green),
    (b"\x1b]4;2;?\x07", Query::Green),
    (b"\x1b[?996n", Query::Scheme),
    (b"\x1b[c", Query::Device),
    (b"\x1b[6n", Query::Cursor),
];

/// Color-scheme reports (mode 2031) asked for, and stopped.
const FOLLOWS: [(&[u8], bool); 2] = [(b"\x1b[?2031h", true), (b"\x1b[?2031l", false)];

/// Sonny's own, which no terminal reads: an agent's Sonny drawn in a pane
/// holds work ending it would lose, or none now.
const KEEPS: [(&[u8], bool); 2] = [
    (b"\x1b]7700;keep=1\x1b\\", true),
    (b"\x1b]7700;keep=0\x1b\\", false),
];

/// Tells the Sonny this one is drawn in whether it holds work ending it
/// would lose (words not sent, a command of the person's running, or an
/// agent in its own pane that holds such), so the pane keeps it running
/// while out of view rather than ending it with that; told again after each
/// key, click or paste read, so that one knows what it sent was read. A
/// terminal ignores it.
pub fn keeps(on: bool) {
    #[cfg(test)]
    {
        let _ = on;
    }
    #[cfg(not(test))]
    {
        let mut stdout = std::io::stdout();
        let _ = stdout.write_all(KEEPS[usize::from(!on)].0);
        let _ = stdout.flush();
    }
}

/// Output cut where it asks the terminal something or copies, so each is
/// handled after the output before it, as a terminal would; and the end
/// of it that may be the start of one the next read finishes, held back.
fn pieces(bytes: &[u8]) -> (Vec<Piece<'_>>, &[u8]) {
    let starts = || {
        (ASKS.iter().map(|(seq, _)| *seq))
            .chain(FOLLOWS.iter().map(|(seq, _)| *seq))
            .chain(KEEPS.iter().map(|(seq, _)| *seq))
            .chain([COPY, OPEN, LEAVE])
    };
    let longest = starts().map(<[u8]>::len).max().unwrap_or(0);
    let held = (bytes.len().saturating_sub(longest - 1)..bytes.len())
        .find(|&at| {
            starts().any(|seq| seq.len() > bytes.len() - at && seq.starts_with(&bytes[at..]))
        })
        .unwrap_or(bytes.len());
    let mut out = Vec::new();
    let mut from = 0;
    let mut at = 0;
    while at < held {
        if bytes[at] != 0x1b {
            at += 1;
            continue;
        }
        if let Some((seq, query)) = ASKS.iter().find(|(seq, _)| bytes[at..].starts_with(seq)) {
            if from < at {
                out.push(Piece::Output(&bytes[from..at]));
            }
            out.push(Piece::Asked(*query));
            at += seq.len();
            from = at;
            continue;
        }
        if let Some((seq, on)) = FOLLOWS.iter().find(|(seq, _)| bytes[at..].starts_with(seq)) {
            if from < at {
                out.push(Piece::Output(&bytes[from..at]));
            }
            out.push(Piece::Follows(*on));
            at += seq.len();
            from = at;
            continue;
        }
        if let Some((seq, on)) = KEEPS.iter().find(|(seq, _)| bytes[at..].starts_with(seq)) {
            if from < at {
                out.push(Piece::Output(&bytes[from..at]));
            }
            out.push(Piece::Keeps(*on));
            at += seq.len();
            from = at;
            continue;
        }
        if bytes[at..].starts_with(LEAVE) {
            if from < at {
                out.push(Piece::Output(&bytes[from..at]));
            }
            out.push(Piece::Leaves);
            at += LEAVE.len();
            from = at;
            continue;
        }
        let osc = [(COPY, MOST_COPIED), (OPEN, MOST_OPENED)]
            .into_iter()
            .find(|(start, _)| bytes[at..].starts_with(start));
        if let Some((start, most)) = osc {
            let body = &bytes[at + start.len()..];
            // Ended by BEL or ST; base64 has neither.
            let end = body.iter().position(|&b| b == 0x07 || b == 0x1b);
            let ended = end.and_then(|end| match body[end] {
                0x07 => Some((end, 1)),
                _ => body.get(end + 1).map(|_| (end, 2)),
            });
            match ended {
                Some((end, closing)) => {
                    if from < at {
                        out.push(Piece::Output(&bytes[from..at]));
                    }
                    out.push(match start == COPY {
                        true => Piece::Copied(&body[..end]),
                        false => Piece::Opens(&body[..end]),
                    });
                    let (more, rest) = pieces(&body[end + closing..]);
                    out.extend(more);
                    return (out, rest);
                }
                // The rest of it is for a later read.
                None if body.len() < most => {
                    if from < at {
                        out.push(Piece::Output(&bytes[from..at]));
                    }
                    return (out, &bytes[at..]);
                }
                None => {}
            }
        }
        at += 1;
    }
    if from < held {
        out.push(Piece::Output(&bytes[from..held]));
    }
    (out, &bytes[held..])
}

/// The text of OSC 52's `c;BASE64`; none when it asks what is on the
/// clipboard instead (`c;?`) or is not base64.
fn copy_text(payload: &[u8]) -> Option<String> {
    use base64::Engine;
    let (_, data) = std::str::from_utf8(payload).ok()?.rsplit_once(';')?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The answer to `query` from a terminal that is `light` or dark with
/// `theme`'s colors: none for a color it did not say, as a terminal that
/// does not know the question; white or black for a background it did not
/// say.
fn answer(query: Query, parser: &vt100::Parser, light: bool, theme: Theme) -> Vec<u8> {
    let white_or_black = if light { (255, 255, 255) } else { (0, 0, 0) };
    match query {
        Query::Background => osc("11", Some(theme.background.unwrap_or(white_or_black))),
        Query::Foreground => osc("10", theme.foreground),
        Query::Red => osc("4;1", theme.red),
        Query::Green => osc("4;2", theme.green),
        Query::Scheme => scheme(light).into_bytes(),
        Query::Device => b"\x1b[?62;22c".to_vec(),
        Query::Cursor => {
            let (row, col) = parser.screen().cursor_position();
            format!("\x1b[{};{}R", row + 1, col + 1).into_bytes()
        }
    }
}

/// An OSC color's answer, `ESC ] CODE ; rgb:RRRR/GGGG/BBBB ST`, as xterm
/// gives it; none for no color.
fn osc(code: &str, rgb: Option<Rgb>) -> Vec<u8> {
    rgb.map_or_else(Vec::new, |(r, g, b)| {
        format!("\x1b]{code};rgb:{r:02x}{r:02x}/{g:02x}{g:02x}/{b:02x}{b:02x}\x1b\\").into_bytes()
    })
}

/// A color-scheme report (mode 2031): `CSI ? 997 ; 1 n` dark, `2` light.
fn scheme(light: bool) -> String {
    format!("\x1b[?997;{}n", if light { 2 } else { 1 })
}

/// A key as an xterm sends it; `application` is the cursor keys' mode
/// the program set.
fn key_bytes(key: KeyEvent, application: bool) -> Option<Vec<u8>> {
    let mods = key.modifiers;
    let (ctrl, alt, shift) = (
        mods.contains(KeyModifiers::CONTROL),
        mods.contains(KeyModifiers::ALT),
        mods.contains(KeyModifiers::SHIFT),
    );
    // xterm's modifier parameter: 1 plus shift 1, alt 2, ctrl 4.
    let modifier = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(ctrl);
    let csi = |end: char| match modifier {
        1 if application => format!("\x1bO{end}").into_bytes(),
        1 => format!("\x1b[{end}").into_bytes(),
        m => format!("\x1b[1;{m}{end}").into_bytes(),
    };
    let tilde = |n: u8| match modifier {
        1 => format!("\x1b[{n}~").into_bytes(),
        m => format!("\x1b[{n};{m}~").into_bytes(),
    };
    let mut bytes = match key.code {
        // Cmd (Super) has no xterm form; as the kitty keyboard protocol
        // sends it, so Cmd+C still copies there.
        KeyCode::Char(c) if mods.contains(KeyModifiers::SUPER) => {
            return Some(format!("\x1b[{};{}u", c as u32, modifier + 8).into_bytes());
        }
        KeyCode::Char(c) if ctrl => {
            let byte = match c.to_ascii_lowercase() {
                c @ 'a'..='z' => c as u8 - b'a' + 1,
                ' ' | '@' | '2' => 0,
                '[' | '3' => 0x1b,
                '\\' | '4' => 0x1c,
                ']' | '5' => 0x1d,
                '^' | '6' => 0x1e,
                '_' | '7' | '/' => 0x1f,
                _ => return None,
            };
            vec![byte]
        }
        KeyCode::Char(c) => c.to_string().into_bytes(),
        // As the kitty keyboard protocol sends it, which tells it apart.
        KeyCode::Enter if shift => {
            return Some(format!("\x1b[13;{}u", if alt { 4 } else { 2 }).into_bytes());
        }
        KeyCode::Enter => b"\r".to_vec(),
        KeyCode::Tab => b"\t".to_vec(),
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        // As the kitty keyboard protocol sends it, which keeps the Ctrl
        // a word's deletion needs.
        KeyCode::Backspace if ctrl => return Some(format!("\x1b[127;{modifier}u").into_bytes()),
        KeyCode::Backspace => b"\x7f".to_vec(),
        KeyCode::Esc => b"\x1b".to_vec(),
        KeyCode::Up => return Some(csi('A')),
        KeyCode::Down => return Some(csi('B')),
        KeyCode::Right => return Some(csi('C')),
        KeyCode::Left => return Some(csi('D')),
        KeyCode::Home => return Some(csi('H')),
        KeyCode::End => return Some(csi('F')),
        KeyCode::Insert => return Some(tilde(2)),
        KeyCode::Delete => return Some(tilde(3)),
        KeyCode::PageUp => return Some(tilde(5)),
        KeyCode::PageDown => return Some(tilde(6)),
        _ => return None,
    };
    // Alt sends Esc first, before the key.
    if alt && key.code != KeyCode::BackTab {
        bytes.insert(0, 0x1b);
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn questions_are_cut_out_of_the_output_in_order() {
        let (cut, rest) = pieces(b"ab\x1b]11;?\x1b\\cd\x1b[cef\x1b[6n");
        assert!(rest.is_empty());
        assert_eq!(
            cut,
            [
                Piece::Output(b"ab"),
                Piece::Asked(Query::Background),
                Piece::Output(b"cd"),
                Piece::Asked(Query::Device),
                Piece::Output(b"ef"),
                Piece::Asked(Query::Cursor),
            ]
        );
        // Other sequences pass through whole.
        assert_eq!(pieces(b"\x1b[2J").0, [Piece::Output(b"\x1b[2J")]);
        // A question a read cuts off waits for the rest.
        let (cut, rest) = pieces(b"ab\x1b[6");
        assert_eq!((cut, rest), (vec![Piece::Output(b"ab")], &b"\x1b[6"[..]));
        let (cut, rest) = pieces(b"\x1b[6n");
        assert_eq!((cut, rest), (vec![Piece::Asked(Query::Cursor)], &b""[..]));
    }

    #[test]
    fn copies_are_kept_for_the_clipboard() {
        let (cut, rest) = pieces(b"a\x1b]52;c;aGk=\x07b\x1b]52;c;eW8=\x1b\\\x1b[6n");
        assert!(rest.is_empty());
        assert_eq!(
            cut,
            [
                Piece::Output(b"a"),
                Piece::Copied(b"c;aGk="),
                Piece::Output(b"b"),
                Piece::Copied(b"c;eW8="),
                Piece::Asked(Query::Cursor),
            ]
        );
        assert_eq!(copy_text(b"c;aGk=").as_deref(), Some("hi"));
        assert_eq!(copy_text(b"c;?"), None);
        // A copy a read cuts off, anywhere, waits for the rest.
        assert_eq!(
            pieces(b"a\x1b]5"),
            (vec![Piece::Output(b"a")], &b"\x1b]5"[..])
        );
        let (cut, rest) = pieces(b"a\x1b]52;c;aG");
        assert_eq!(
            (cut, rest),
            (vec![Piece::Output(b"a")], &b"\x1b]52;c;aG"[..])
        );
        let (cut, rest) = pieces(b"\x1b]52;c;aGk=\x1b");
        assert_eq!((cut, rest), (vec![], &b"\x1b]52;c;aGk=\x1b"[..]));
    }

    #[test]
    fn an_agent_asked_for_is_kept_for_the_sonny_it_is_drawn_in() {
        let (cut, rest) = pieces(b"a\x1b]7700;open=shop.fix\x1b\\b\x1b]7700;open=x\x07");
        assert!(rest.is_empty());
        assert_eq!(
            cut,
            [
                Piece::Output(b"a"),
                Piece::Opens(b"shop.fix"),
                Piece::Output(b"b"),
                Piece::Opens(b"x"),
            ]
        );
        assert_eq!(agent_name(b"shop.fix-2_a"), Some("shop.fix-2_a".to_owned()));
        // Only a name: nothing that could be read as more than one.
        assert_eq!(agent_name(b""), None);
        assert_eq!(agent_name(b"a b"), None);
        assert_eq!(agent_name(b"a\x1b[2J"), None);
        assert_eq!(agent_name(&[b'a'; MOST_OPENED + 1]), None);
        // One a read cuts off waits for the rest.
        let (cut, rest) = pieces(b"a\x1b]7700;open=sh");
        assert_eq!(
            (cut, rest),
            (vec![Piece::Output(b"a")], &b"\x1b]7700;open=sh"[..])
        );
    }

    #[test]
    fn a_program_says_whether_it_holds_work_ending_it_would_lose() {
        let (cut, rest) = pieces(b"a\x1b]7700;keep=1\x1b\\b\x1b]7700;keep=0\x1b\\");
        assert!(rest.is_empty());
        assert_eq!(
            cut,
            [
                Piece::Output(b"a"),
                Piece::Keeps(true),
                Piece::Output(b"b"),
                Piece::Keeps(false),
            ]
        );
        // One a read cuts off waits for the rest.
        let (cut, rest) = pieces(b"a\x1b]7700;kee");
        assert_eq!(
            (cut, rest),
            (vec![Piece::Output(b"a")], &b"\x1b]7700;kee"[..])
        );
        // A paste sent and not yet answered for may be held: kept until
        // the program says, after reading it, that it holds none.
        let mut command = CommandBuilder::new("sh");
        command.args([
            "-c",
            "read line; printf '\\033]7700;keep=0\\033\\\\'; exec sleep 30",
        ]);
        let program = Embedded::spawn(command, 5, 20, || {}).unwrap();
        assert!(!program.keeps());
        program.paste("fix the build\n");
        assert!(program.keeps());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while program.keeps() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!program.keeps());
    }

    #[test]
    fn an_ask_to_show_an_agent_on_a_turn_carries_the_turn() {
        assert_eq!(turn_of(b"shop.fix;turn=42"), Some((&b"shop.fix"[..], 42)));
        assert_eq!(turn_of(b"shop.fix"), None);
        assert_eq!(turn_of(b"shop.fix;turn=x"), None);
    }

    #[test]
    fn a_program_s_ask_to_show_an_agent_is_read_once() {
        // It stays on after asking: macOS drops what a terminal holds
        // unread once its program's side closes, as a printf's at once.
        let mut command = CommandBuilder::new("sh");
        command.args([
            "-c",
            "printf 'hi\\033]7700;open=shop.fix\\033\\\\\\033]7700;open=shop.web;land\\033\\\\'; exec sleep 30",
        ]);
        let program = Embedded::spawn(command, 5, 20, || {}).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let opened = loop {
            match program.opened() {
                Some(bot) => break bot,
                None if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10))
                }
                None => panic!("never asked"),
            }
        };
        // The last asked wins, its landing with it.
        assert_eq!(opened, ("shop.web".to_owned(), true, None));
        assert_eq!(program.opened(), None);
    }

    /// A program that stops reading what it is sent never holds the
    /// window: a paste far past what its terminal holds unread returns at
    /// once, as do the keys after it.
    #[test]
    fn a_program_that_reads_nothing_never_holds_the_window() {
        let mut command = CommandBuilder::new("sh");
        command.args(["-c", "exec sleep 30"]);
        let program = Embedded::spawn(command, 5, 20, || {}).unwrap();
        let began = std::time::Instant::now();
        program.paste(&"x".repeat(4 << 20));
        for _ in 0..100 {
            program.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        }
        let took = began.elapsed();
        assert!(took < std::time::Duration::from_secs(2), "held {took:?}");
    }

    #[test]
    fn a_program_gives_the_keys_back() {
        let (pieces, rest) = pieces(b"a\x1b]7700;keysb\x1b]7700;keys\x1b\\c\x1b]77");
        assert!(matches!(
            pieces[..],
            [
                Piece::Output(b"a\x1b]7700;keysb"),
                Piece::Leaves,
                Piece::Output(b"c")
            ]
        ));
        assert_eq!(rest, b"\x1b]77");
    }

    #[test]
    fn the_cursor_is_where_the_output_left_it() {
        let mut parser = vt100::Parser::new(nonzero(10), nonzero(20), 0);
        parser.process(b"\x1b[3;5H");
        let theme = Theme::default();
        assert_eq!(answer(Query::Cursor, &parser, true, theme), b"\x1b[3;5R");
    }

    #[test]
    fn the_theme_is_answered_as_the_terminal_sonny_runs_in_said_it() {
        let (cut, rest) = pieces(
            b"\x1b]11;?\x1b\\\x1b]10;?\x1b\\\x1b]4;1;?\x1b\\\x1b]4;2;?\x07\x1b[?996na\x1b[?2031hb\x1b[?2031l",
        );
        assert!(rest.is_empty());
        assert_eq!(
            cut,
            [
                Piece::Asked(Query::Background),
                Piece::Asked(Query::Foreground),
                Piece::Asked(Query::Red),
                Piece::Asked(Query::Green),
                Piece::Asked(Query::Scheme),
                Piece::Output(b"a"),
                Piece::Follows(true),
                Piece::Output(b"b"),
                Piece::Follows(false),
            ]
        );
        // A mode a read cuts off waits for the rest.
        assert_eq!(
            pieces(b"a\x1b[?203"),
            (vec![Piece::Output(b"a")], &b"\x1b[?203"[..])
        );
        let parser = vt100::Parser::new(nonzero(10), nonzero(20), 0);
        let dark = Theme {
            foreground: Some((0xdd, 0xdd, 0xdd)),
            background: Some((0x1e, 0x1e, 0x2e)),
            red: Some((0xf3, 0x8b, 0xa8)),
            green: None,
        };
        let asked = |query, light, theme| answer(query, &parser, light, theme);
        assert_eq!(
            asked(Query::Background, false, dark),
            b"\x1b]11;rgb:1e1e/1e1e/2e2e\x1b\\"
        );
        assert_eq!(
            asked(Query::Foreground, false, dark),
            b"\x1b]10;rgb:dddd/dddd/dddd\x1b\\"
        );
        assert_eq!(
            asked(Query::Red, false, dark),
            b"\x1b]4;1;rgb:f3f3/8b8b/a8a8\x1b\\"
        );
        // A color not said is not answered; a background not said is
        // white or black.
        assert!(asked(Query::Green, false, dark).is_empty());
        assert_eq!(
            asked(Query::Background, true, Theme::default()),
            b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\"
        );
        assert_eq!(asked(Query::Scheme, false, dark), b"\x1b[?997;1n");
        assert_eq!(asked(Query::Scheme, true, dark), b"\x1b[?997;2n");
    }

    #[test]
    fn a_program_that_follows_the_theme_is_told_each_switch() {
        // It asks for reports, then shows the first it is sent.
        let mut command = CommandBuilder::new("sh");
        command.args([
            "-c",
            "stty raw -echo; printf '\\033[?2031h'; head -c 9 | tr '\\033' E; exec sleep 30",
        ]);
        let mut program = Embedded::spawn(command, 5, 20, || {}).unwrap();
        let light = (true, Theme::default());
        let dark = (false, Theme::default());
        program.told = light;
        // Nothing changed: nothing to tell.
        assert!(!program.tell(light));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !program.tell(dark) {
            assert!(std::time::Instant::now() < deadline, "never asked");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // Told once.
        assert!(!program.tell(dark));
        let shown = loop {
            let screen = program.parser.lock().unwrap().screen().contents();
            if screen.contains("997") || std::time::Instant::now() >= deadline {
                break screen;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert!(shown.contains("E[?997;1n"), "{shown:?}");
    }

    #[test]
    fn keys_go_as_an_xterm_sends_them() {
        let key = |code, mods| key_bytes(KeyEvent::new(code, mods), false).unwrap();
        assert_eq!(key(KeyCode::Char('a'), KeyModifiers::NONE), b"a");
        assert_eq!(key(KeyCode::Char('c'), KeyModifiers::CONTROL), [3]);
        assert_eq!(key(KeyCode::Char('b'), KeyModifiers::ALT), b"\x1bb");
        assert_eq!(key(KeyCode::Up, KeyModifiers::NONE), b"\x1b[A");
        assert_eq!(key(KeyCode::Left, KeyModifiers::ALT), b"\x1b[1;3D");
        assert_eq!(key(KeyCode::Enter, KeyModifiers::SHIFT), b"\x1b[13;2u");
        assert_eq!(
            key(KeyCode::Backspace, KeyModifiers::CONTROL),
            b"\x1b[127;5u"
        );
        assert_eq!(key(KeyCode::Backspace, KeyModifiers::ALT), b"\x1b\x7f");
        assert_eq!(key(KeyCode::Char('c'), KeyModifiers::SUPER), b"\x1b[99;9u");
        // Alt+Enter is a new line in Sonny's composer, as Shift+Enter is.
        assert_eq!(key(KeyCode::Enter, KeyModifiers::ALT), b"\x1b\r");
        assert_eq!(key(KeyCode::PageUp, KeyModifiers::NONE), b"\x1b[5~");
        assert_eq!(
            key_bytes(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), true).unwrap(),
            b"\x1bOA"
        );
    }
}
