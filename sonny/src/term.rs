//! What the terminal can do, asked at start: its background (OSC 11, or
//! the colour scheme it reports, mode 2031), so tints read on light and
//! dark; its theme's foreground, red and green (OSC 10 and 4), which
//! Sonny's own grays and tints start from; whether it draws Kitty
//! graphics; its cell size in pixels, so an image fills whole cells; and
//! whether it joins an emoji's parts into one character (mode 2027), as
//! a skin tone onto the hand it colours. The terminal's light and dark is
//! followed as it switches: by the colour-scheme reports it sends once
//! asked (mode 2031, as Ghostty, kitty, foot and Herdr do), each followed
//! by asking its colours again, which are asked again too as the window
//! comes to the front; and for a terminal on this Mac that sends none but
//! follows the Mac's appearance (Rex does), by the Mac's.
use std::{
    io::Write,
    sync::{
        Arc, LazyLock, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

struct Probe {
    graphics: bool,
    /// A cell's width and height in pixels, as answered at start.
    cell: (u32, u32),
}

static PROBE: OnceLock<Probe> = OnceLock::new();
/// The theme as the terminal said it: the one window's, read by every
/// frame.
static SEEN: Seen = Seen::new();
/// The terminal answers its colors, or may: it answered its background at
/// start or since, or had not finished answering when the start's wait
/// ran out (as a tab opened behind others may not yet). Its colors are
/// asked again as it switches and as the window comes to the front; a
/// terminal that answered everything else at start but not its
/// background is not asked again.
static ANSWERS: AtomicBool = AtomicBool::new(false);
/// What asks a terminal for its colors: background first, so its answer
/// says which background the rest belong to.
const ASK_COLORS: &str = "\x1b]11;?\x1b\\\x1b]10;?\x1b\\\x1b]4;1;?\x1b\\\x1b]4;2;?\x1b\\";
/// Sonny turned the terminal's grapheme clustering on, to be turned off
/// again as it leaves.
static CLUSTERED: AtomicBool = AtomicBool::new(false);

pub type Rgb = (u8, u8, u8);

/// The theme's own colors, each as the terminal last answered it on the
/// background it shows now; none it did not answer there.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Theme {
    pub foreground: Option<Rgb>,
    pub background: Option<Rgb>,
    pub red: Option<Rgb>,
    pub green: Option<Rgb>,
}

const FOREGROUND: usize = 0;
const BACKGROUND: usize = 1;
const RED: usize = 2;
const GREEN: usize = 3;
const KNOWN: u32 = 1 << 24;

/// Whether the background is light, and the theme's colors as last
/// answered on a dark background and on a light one (foreground,
/// background, red, green; each `KNOWN | rgb`, 0 when not answered
/// there), so what one background answered is known again whenever the
/// terminal is back on it. Atomics: a frame reads them for each banded
/// cell.
struct Seen {
    light: AtomicBool,
    colors: [[AtomicU32; 4]; 2],
    /// The theme changed since [`Seen::switched`] was last asked.
    switched: AtomicBool,
}

impl Seen {
    const fn new() -> Seen {
        Seen {
            light: AtomicBool::new(true),
            colors: [const { [const { AtomicU32::new(0) }; 4] }; 2],
            switched: AtomicBool::new(false),
        }
    }

    fn light(&self) -> bool {
        self.light.load(Ordering::Relaxed)
    }

    fn theme(&self) -> Theme {
        let side = &self.colors[usize::from(self.light())];
        let color = |slot: usize| unpack(side[slot].load(Ordering::Relaxed));
        Theme {
            foreground: color(FOREGROUND),
            background: color(BACKGROUND),
            red: color(RED),
            green: color(GREEN),
        }
    }

    fn switched(&self) -> bool {
        self.switched.swap(false, Ordering::Relaxed)
    }

    /// The background is `light` now: a switch when it was not.
    fn switch(&self, light: bool) {
        if self.light.swap(light, Ordering::Relaxed) != light {
            self.switched.store(true, Ordering::Relaxed);
        }
    }

    /// `rgb` is the color in `slot` on the background `light`: a switch
    /// when it changed on the background shown now.
    fn keep(&self, light: bool, slot: usize, rgb: Option<Rgb>) {
        let before = self.colors[usize::from(light)][slot].swap(pack(rgb), Ordering::Relaxed);
        if before != pack(rgb) && light == self.light() {
            self.switched.store(true, Ordering::Relaxed);
        }
    }

    /// The theme the terminal answered at start, on a background `light`.
    fn start(&self, light: bool, theme: Theme) {
        self.light.store(light, Ordering::Relaxed);
        for (slot, rgb) in [
            (FOREGROUND, theme.foreground),
            (BACKGROUND, theme.background),
            (RED, theme.red),
            (GREEN, theme.green),
        ] {
            self.keep(light, slot, rgb);
        }
        self.switched.store(false, Ordering::Relaxed);
    }

    /// A terminal's answer as Sonny runs: a colour-scheme report switches
    /// the background, and is true as the colors that go with it are to be
    /// asked; a background's answer says light or dark and is kept with
    /// it; the foreground, red and green after it are kept with that one.
    fn heard(&self, reply: &str) -> bool {
        if let Some(light) = scheme(reply) {
            self.switch(light);
            return true;
        }
        let rgb = |answer: &str| {
            color(reply, answer).map(|(r, g, b)| {
                let byte = |v: f32| (v * 255.0).round() as u8;
                (luminance((r, g, b)) > 0.5, (byte(r), byte(g), byte(b)))
            })
        };
        if let Some((light, background)) = rgb("]11;") {
            self.switch(light);
            self.keep(light, BACKGROUND, Some(background));
        }
        for (answer, slot) in [("]10;", FOREGROUND), ("]4;1;", RED), ("]4;2;", GREEN)] {
            if let Some((_, color)) = rgb(answer) {
                self.keep(self.light(), slot, Some(color));
            }
        }
        false
    }
}

fn pack(rgb: Option<Rgb>) -> u32 {
    rgb.map_or(0, |(r, g, b)| {
        KNOWN | u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b)
    })
}

fn unpack(packed: u32) -> Option<Rgb> {
    (packed & KNOWN != 0).then_some(((packed >> 16) as u8, (packed >> 8) as u8, packed as u8))
}

pub fn theme() -> Theme {
    SEEN.theme()
}

pub fn light() -> bool {
    if let Some(drawn) = AS_ASKED.get() {
        return drawn.light;
    }
    SEEN.light()
}

/// What a picture is drawn for: the terminal as it was when the picture
/// was asked for, so one drawn later, beside the loop, is drawn as its
/// cache key says, whatever changed meanwhile.
#[derive(Clone, Copy, Debug)]
pub struct Drawn {
    light: bool,
    cell: (u32, u32),
    size: Option<Size>,
}

thread_local! {
    static AS_ASKED: std::cell::Cell<Option<Drawn>> = const { std::cell::Cell::new(None) };
}

/// The terminal as pictures are drawn for now.
pub fn drawn() -> Drawn {
    Drawn {
        light: light(),
        cell: cell(),
        size: size().ok(),
    }
}

/// `draw` run with [`light`], [`cell`] and [`size`] answering as they did
/// when `drawn` was taken.
pub fn drawn_as<T>(drawn: Drawn, draw: impl FnOnce() -> T) -> T {
    let was = AS_ASKED.replace(Some(drawn));
    let out = draw();
    AS_ASKED.set(was);
    out
}

/// Whether the theme changed since asked: its background between light
/// and dark, or a color it answered anew.
pub fn switched() -> bool {
    SEEN.switched()
}

/// A terminal's answer as Sonny runs (crossterm's `Event::Reply`), kept;
/// a colour-scheme report asks the colors that go with it.
pub fn heard(reply: &str) {
    if color(reply, "]11;").is_some() {
        ANSWERS.store(true, Ordering::Relaxed);
    }
    if SEEN.heard(reply) {
        ask();
    }
}

/// Whether images can be drawn: Kitty graphics answered OK, or rows are
/// being counted ([`measuring`]).
pub fn graphics() -> bool {
    measured() || PROBE.get().is_some_and(|p| p.graphics) || cfg!(test) && DRAWS.get()
}

thread_local! {
    static MEASURING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// A test's window that draws pictures, as Kitty's does.
    static DRAWS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// This thread drawn for as a terminal that draws pictures, until `false`.
#[cfg(test)]
pub fn draws_pictures(draws: bool) {
    DRAWS.set(draws);
}

/// `count` run as a terminal that draws pictures lays rows out, its cells
/// 8×16, whatever this one is or whether there is one: so rows counted by
/// the tool host, which has no terminal, are the same in every window.
pub fn measuring<T>(count: impl FnOnce() -> T) -> T {
    let was = MEASURING.replace(true);
    let counted = count();
    MEASURING.set(was);
    counted
}

/// Whether rows are being counted, not drawn.
pub fn measured() -> bool {
    MEASURING.get()
}

/// Whether a web link may show its words alone, the terminal opening them
/// on a click, as Codex decides it (`web_link_display`): run straight in a
/// terminal Codex knows opens links, not through tmux, Zellij or screen,
/// with stdout a terminal. Elsewhere the address stays, so the words never
/// hide the only address there is to use. Always while rows are counted
/// ([`measuring`]), so a count is the same everywhere; otherwise never in
/// tests, whatever terminal runs them.
pub fn link_words() -> bool {
    static DIRECT: OnceLock<bool> = OnceLock::new();
    measured()
        || !cfg!(test)
            && *DIRECT.get_or_init(|| {
                use std::io::IsTerminal;
                std::io::stdout().is_terminal() && opens_links(|key| std::env::var(key).ok())
            })
}

/// Whether the terminal the environment `var` names opens links shown by
/// their words: Codex's terminals, found as Codex finds them.
fn opens_links(var: impl Fn(&str) -> Option<String>) -> bool {
    let set = |key: &str| var(key).is_some_and(|value| !value.trim().is_empty());
    let term = var("TERM").unwrap_or_default();
    let multiplexed = [
        "TMUX",
        "TMUX_PANE",
        "ZELLIJ",
        "ZELLIJ_SESSION_NAME",
        "ZELLIJ_VERSION",
    ];
    if var("STY").is_some()
        || multiplexed.into_iter().any(set)
        || term == "dumb"
        || term.starts_with("screen")
        || term.starts_with("tmux")
    {
        return false;
    }
    if let Some(program) =
        var("TERM_PROGRAM").filter(|p| !p.trim().is_empty() && !p.eq_ignore_ascii_case("tmux"))
    {
        let name: String = (program.trim().chars())
            .filter(|c| !matches!(c, ' ' | '-' | '_' | '.'))
            .map(|c| c.to_ascii_lowercase())
            .collect();
        return matches!(
            name.as_str(),
            "ghostty"
                | "rex"
                | "orca"
                | "iterm"
                | "iterm2"
                | "itermapp"
                | "vscode"
                | "wezterm"
                | "kitty"
                | "alacritty"
                | "konsole"
                | "gnometerminal"
                | "vte"
                | "windowsterminal"
        );
    }
    let named = [
        "WEZTERM_VERSION",
        "ITERM_SESSION_ID",
        "ITERM_PROFILE",
        "ITERM_PROFILE_NAME",
        "KITTY_WINDOW_ID",
        "ALACRITTY_SOCKET",
        "KONSOLE_VERSION",
        "GNOME_TERMINAL_SCREEN",
        "VTE_VERSION",
        "WT_SESSION",
    ];
    set("GHOSTTY_RESOURCES_DIR")
        || named.into_iter().any(|key| var(key).is_some())
        || term.contains("kitty")
        || [
            "alacritty",
            "xterm-ghostty",
            "xterm-rex",
            "wezterm",
            "wezterm-mux",
        ]
        .contains(&&*term)
}

/// A cell's size in pixels: as the terminal gives it now with the window
/// size, else as it answered at start (Rex answers 8×16 for a block it has
/// not laid out yet, and the real size once it has); 8×16 while rows are
/// counted.
pub fn cell() -> (u32, u32) {
    if let Some(drawn) = AS_ASKED.get() {
        return drawn.cell;
    }
    if measured() {
        return (8, 16);
    }
    if let Ok(size) = size()
        && size.columns > 0
        && size.rows > 0
        && size.width >= size.columns
        && size.height >= size.rows
    {
        return (
            (size.width / size.columns) as u32,
            (size.height / size.rows) as u32,
        );
    }
    PROBE.get().map_or((8, 16), |p| p.cell)
}

/// Wait, up to two seconds, for the pane's size in pixels, which Rex
/// fills in only once it has laid a new block out (80×24 and no pixels
/// until then): pictures drawn before it are sized for a pane that is not
/// there.
pub async fn laid_out() {
    if !graphics() {
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        // Read anew each time, as nothing here waits for the signal its
        // resize sends.
        resized();
        if size().is_ok_and(|size| size.width > 0) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Ask the terminal. Call in raw mode, before anything else reads input:
/// the answers arrive on stdin.
pub fn detect() {
    let reply = query().unwrap_or_default();
    let mac = appearance();
    let light = parse(&reply)
        .map(|rgb| luminance(rgb) > 0.5)
        .or_else(|| scheme(&reply))
        .or_else(colorfgbg)
        .or(mac)
        .unwrap_or(true);
    let theme = answered(&reply);
    ANSWERS.store(asks_again(&reply), Ordering::Relaxed);
    SEEN.start(light, theme);
    let _ = PROBE.set(Probe {
        graphics: reply.contains("_Gi=31;OK"),
        cell: cell_size(&reply).unwrap_or((8, 16)),
    });
    // A terminal that can cluster but has it off draws 👍🏻 as 👍 and a
    // swatch, wider than Sonny lays it out, and the cell after it then
    // covers the swatch: turned on, as Zellij does, so an emoji takes the
    // cells Sonny gives it.
    if clustering(&reply) == Some(false) {
        let mut stdout = std::io::stdout();
        if write!(stdout, "\x1b[?2027h")
            .and_then(|()| stdout.flush())
            .is_ok()
        {
            CLUSTERED.store(true, Ordering::Relaxed);
        }
    }
    // A terminal on this Mac that matches its appearance now, and sends no
    // colour-scheme reports, is taken to follow it, as Rex can.
    if mac == Some(light)
        && scheme(&reply).is_none()
        && std::env::var_os("SSH_CONNECTION").is_none()
    {
        std::thread::spawn(|| {
            loop {
                std::thread::sleep(Duration::from_secs(3));
                if let Some(now) = appearance() {
                    SEEN.switch(now);
                }
            }
        });
    }
}

/// Ask the terminal for its colour-scheme reports (mode 2031), or stop:
/// on while Sonny has the screen, as a report is input. A terminal that
/// does not know the mode ignores it.
pub fn follow(on: bool) {
    let mut stdout = std::io::stdout();
    let _ = write!(stdout, "\x1b[?2031{}", if on { 'h' } else { 'l' });
    let _ = stdout.flush();
}

/// Ask the terminal for its colors again, when it answers them or may
/// ([`ANSWERS`]): as the window comes to the front, where a terminal that
/// sends no colour-scheme reports may have switched meanwhile, or not yet
/// have answered at all. The answers come as
/// input, read by [`heard`].
pub fn ask() {
    if !ANSWERS.load(Ordering::Relaxed) {
        return;
    }
    let mut stdout = std::io::stdout();
    let _ = stdout
        .write_all(ASK_COLORS.as_bytes())
        .and_then(|()| stdout.flush());
}

/// The window's size, in cells and in pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Size {
    pub columns: u16,
    pub rows: u16,
    /// Its pixels, 0 by 0 where the terminal does not say them.
    pub width: u16,
    pub height: u16,
}

/// The window's size as last read, and whether it may have changed since.
struct Kept {
    size: Option<Size>,
}

impl Kept {
    /// The size kept, read again with `read` when there is none yet or it
    /// is `stale`. A read that fails keeps nothing, so the next reads again.
    fn get(
        &mut self,
        stale: bool,
        read: impl FnOnce() -> std::io::Result<Size>,
    ) -> std::io::Result<Size> {
        match self.size {
            Some(size) if !stale => Ok(size),
            _ => {
                self.size = None;
                let size = read()?;
                self.size = Some(size);
                Ok(size)
            }
        }
    }
}

static KEPT: Mutex<Kept> = Mutex::new(Kept { size: None });

/// Set when the window may have changed size since it was last read: by
/// the kernel's SIGWINCH as it resizes the terminal, by SIGCONT as the
/// process goes on after a stop (a resize meanwhile went to the shell),
/// and by [`resized`]. None when the signals could not be watched: the
/// size is then read every time.
static STALE: LazyLock<Option<Arc<AtomicBool>>> = LazyLock::new(|| {
    let stale = Arc::new(AtomicBool::new(true));
    #[cfg(unix)]
    for signal in [signal_hook::consts::SIGWINCH, signal_hook::consts::SIGCONT] {
        signal_hook::flag::register(signal, Arc::clone(&stale)).ok()?;
    }
    Some(stale)
});

/// The window's size, read from the terminal only once it may have
/// changed: crossterm opens /dev/tty for each read, and a frame took the
/// size five times, ten frames a second, in every window.
pub fn size() -> std::io::Result<Size> {
    if let Some(drawn) = AS_ASKED.get() {
        return drawn
            .size
            .ok_or_else(|| std::io::Error::other("no size when asked"));
    }
    let mut kept = KEPT.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    // Taken before the read, so a resize during it is read next time.
    let stale = STALE
        .as_ref()
        .is_none_or(|stale| stale.swap(false, Ordering::AcqRel));
    kept.get(stale, read_size)
}

/// The window may have changed size: the next [`size`] reads it. For
/// what the signals do not cover, as a full repaint the person asked for.
pub fn resized() {
    if let Some(stale) = STALE.as_ref() {
        stale.store(true, Ordering::Release);
    }
}

/// The window's size as the terminal says it now: its cells and pixels
/// with one ioctl, else its cells as crossterm finds them otherwise.
fn read_size() -> std::io::Result<Size> {
    use ratatui::crossterm::terminal;
    match terminal::window_size() {
        Ok(size) if size.columns > 0 && size.rows > 0 => Ok(Size {
            columns: size.columns,
            rows: size.rows,
            width: size.width,
            height: size.height,
        }),
        _ => terminal::size().map(|(columns, rows)| Size {
            columns,
            rows,
            ..Size::default()
        }),
    }
}

/// The terminal as Sonny found it: grapheme clustering off again when
/// [`detect`] turned it on. Call on leaving, with the screen given back.
pub fn restore() {
    if CLUSTERED.swap(false, Ordering::Relaxed) {
        let mut stdout = std::io::stdout();
        let _ = write!(stdout, "\x1b[?2027l");
        let _ = stdout.flush();
    }
}

/// Whether the terminal's grapheme clustering (mode 2027) is on, as its
/// answer to DECRQM, `CSI ? 2027 ; Ps $ y`, says: none for a terminal
/// that does not know the mode or cannot change it.
fn clustering(reply: &str) -> Option<bool> {
    let at = reply.find("\x1b[?2027;")? + "\x1b[?2027;".len();
    match reply.get(at..)?.split_once("$y")?.0 {
        "1" => Some(true),
        "2" => Some(false),
        _ => None,
    }
}

/// The Mac's appearance: light unless `AppleInterfaceStyle` says Dark.
#[cfg(target_os = "macos")]
fn appearance() -> Option<bool> {
    Some(!crate::mac::dark())
}

#[cfg(not(target_os = "macos"))]
fn appearance() -> Option<bool> {
    None
}

/// The colour scheme a terminal reports (mode 2031): `CSI ? 997 ; 1 n`
/// is dark, `2` light.
fn scheme(reply: &str) -> Option<bool> {
    let at = reply.find("\x1b[?997;")? + "\x1b[?997;".len();
    match reply.as_bytes().get(at)? {
        b'1' => Some(false),
        b'2' => Some(true),
        _ => None,
    }
}

/// `COLORFGBG` (`15;0` is light on dark), when set.
fn colorfgbg() -> Option<bool> {
    let colours = std::env::var("COLORFGBG").ok()?;
    let background = colours.rsplit(';').next()?.parse::<u8>().ok()?;
    Some(matches!(background, 7 | 15))
}

/// OSC 11 and 10, red and green (OSC 4), a Kitty graphics query, the
/// cell size and the colour scheme, whether emoji are clustered (DECRQM
/// 2027), then DA1, which every terminal answers, so the wait ends as
/// soon as the rest is in.
fn query() -> Option<String> {
    let mut stdout = std::io::stdout();
    write!(
        stdout,
        "\x1b]11;?\x1b\\\x1b]10;?\x1b\\\x1b]4;1;?\x1b\\\x1b]4;2;?\x1b\\\
         \x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[16t\x1b[?996n\x1b[?2027$p\x1b[c"
    )
    .ok()?;
    stdout.flush().ok()?;
    let deadline = Instant::now() + Duration::from_millis(300);
    let mut got = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let mut poll = libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd, and its count is 1.
        let ready = unsafe { libc::poll(&mut poll, 1, left.as_millis() as libc::c_int) };
        if ready <= 0 {
            break;
        }
        let mut buf = [0u8; 256];
        // SAFETY: `buf` is writable for its whole length.
        let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            break;
        }
        got.extend_from_slice(&buf[..n as usize]);
        if finished(&got) {
            break;
        }
    }
    Some(String::from_utf8_lossy(&got).into_owned())
}

/// The start's answers are all in: DA1's, `ESC [ ? … c`, comes last.
fn finished(got: &[u8]) -> bool {
    find(got, b"\x1b[?").is_some_and(|at| got[at..].contains(&b'c'))
}

/// Whether to ask the terminal's colors again as it switches and comes to
/// the front: it answered its background at start, or the wait ran out
/// before it answered at all, as for a tab opened behind others; not when
/// it answered the rest and said nothing of its colors.
fn asks_again(reply: &str) -> bool {
    parse(reply).is_some() || !finished(reply.as_bytes())
}

/// `ESC [ 6 ; height ; width t`.
fn cell_size(reply: &str) -> Option<(u32, u32)> {
    let rest = reply.split("\x1b[6;").nth(1)?;
    let (sizes, _) = rest.split_once('t')?;
    let (height, width) = sizes.split_once(';')?;
    let (width, height) = (width.parse().ok()?, height.parse().ok()?);
    (width > 0 && height > 0).then_some((width, height))
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// `ESC ] 11 ; rgb:RRRR/GGGG/BBBB` (each 1 to 4 hex digits) as 0..1.
fn parse(reply: &str) -> Option<(f32, f32, f32)> {
    color(reply, "]11;")
}

/// The colors the reply names.
fn answered(reply: &str) -> Theme {
    let rgb = |answer: &str| {
        color(reply, answer).map(|(r, g, b)| {
            let byte = |v: f32| (v * 255.0).round() as u8;
            (byte(r), byte(g), byte(b))
        })
    };
    Theme {
        foreground: rgb("]10;"),
        background: rgb("]11;"),
        red: rgb("]4;1;"),
        green: rgb("]4;2;"),
    }
}

/// The color an OSC answer starting `answer` names, as 0..1.
fn color(reply: &str, answer: &str) -> Option<(f32, f32, f32)> {
    let rgb = reply.split(answer).nth(1)?.strip_prefix("rgb:")?;
    let mut parts = rgb.split('/').map(|part| {
        let hex: String = part.chars().take_while(char::is_ascii_hexdigit).collect();
        let max = (16u32.pow(hex.len() as u32) - 1) as f32;
        u32::from_str_radix(&hex, 16).ok().map(|v| v as f32 / max)
    });
    Some((parts.next()??, parts.next()??, parts.next()??))
}

fn luminance((r, g, b): (f32, f32, f32)) -> f32 {
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

/// Ask for a copy where the terminal is, not necessarily on this Mac.
pub fn copy(text: &str) {
    // A test run's terminal keeps its own clipboard.
    if cfg!(test) {
        return;
    }
    copy_to(
        text,
        cfg!(target_os = "macos"),
        |key| std::env::var_os(key),
        pbcopy,
        std::io::stdout(),
    );
}

fn copy_to(
    text: &str,
    mac: bool,
    var: impl Fn(&str) -> Option<std::ffi::OsString>,
    local: impl FnOnce(&str) -> bool,
    mut stdout: impl Write,
) {
    if mac && var("SSH_CONNECTION").is_none() && !crate::rex::direct(&var) && local(text) {
        return;
    }
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    let _ = write!(stdout, "\x1b]52;c;{encoded}\x07");
    let _ = stdout.flush();
}

/// As soon as pbcopy starts it owns this copy: never send it twice.
fn pbcopy(text: &str) -> bool {
    let Ok(mut child) = agent_client::process::spawn(
        std::process::Command::new("/usr/bin/pbcopy").stdin(std::process::Stdio::piped()),
    ) else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(text.as_bytes());
    }
    let _ = child.wait();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_goes_to_one_clipboard_with_the_same_bytes_over_ssh_and_rex() {
        const TEXT: &str = "hello, café\n";
        const OSC: &[u8] = b"\x1b]52;c;aGVsbG8sIGNhZsOpCg==\x07";
        let check = |mac, vars: &[(&str, &str)], expect_local: bool, started: bool| {
            let mut local = None;
            let mut terminal = Vec::new();
            copy_to(
                TEXT,
                mac,
                |key| {
                    vars.iter()
                        .find(|(name, _)| key == *name)
                        .map(|(_, value)| value.into())
                },
                |text| {
                    local = Some(text.to_owned());
                    started
                },
                &mut terminal,
            );
            assert_eq!(local.as_deref(), expect_local.then_some(TEXT), "{vars:?}");
            assert_eq!(
                terminal,
                if expect_local && started {
                    &[][..]
                } else {
                    OSC
                },
                "{vars:?}"
            );
        };
        let ssh = ("SSH_CONNECTION", "client 12 host 22");
        let block = ("REX_BLOCK", "block:123");
        let rex = ("TERM_PROGRAM", "rex");
        check(true, &[], true, true);
        check(true, &[], true, false); // Couldn't start pbcopy.
        check(false, &[], false, true);
        check(true, &[ssh], false, true);
        check(true, &[("SSH_CONNECTION", "")], false, true);
        check(true, &[("SSH_CONNECTION", ""), rex, block], false, true);
        check(true, &[rex, block], false, true);
        check(true, &[ssh, rex, block], false, true);
        check(true, &[ssh, rex, block, ("TMUX", "nested")], false, true);
        check(true, &[block], true, true);
        check(true, &[rex, ("REX_BLOCK", "")], true, true);
        check(true, &[rex, ("REX_SERVER", "host")], true, true);
        check(true, &[block, ("TERM_PROGRAM", "tmux")], true, true);
        for key in ["TMUX", "STY", "ZELLIJ", "HERDR_PANE_ID", "CMUX_SURFACE_ID"] {
            check(true, &[rex, block, (key, "nested")], true, true);
            check(true, &[rex, block, (key, "")], false, true);
        }
    }

    #[test]
    fn links_show_their_words_alone_only_where_codex_knows_the_terminal_opens_them() {
        let opens = |vars: &[(&str, &str)]| {
            opens_links(|key| {
                (vars.iter())
                    .find(|(name, _)| key == *name)
                    .map(|(_, value)| (*value).to_owned())
            })
        };
        for program in [
            "ghostty",
            "rex",
            "iTerm.app",
            "vscode",
            "WezTerm",
            "gnome-terminal",
        ] {
            assert!(opens(&[("TERM_PROGRAM", program)]), "{program}");
        }
        for program in ["Apple_Terminal", "WarpTerminal", "dumb", "something"] {
            assert!(!opens(&[("TERM_PROGRAM", program)]), "{program}");
        }
        // A name the program gives hides what else is set, as in Codex.
        assert!(!opens(&[
            ("TERM_PROGRAM", "Apple_Terminal"),
            ("KITTY_WINDOW_ID", "1")
        ]));
        assert!(opens(&[("TERM_PROGRAM", ""), ("KITTY_WINDOW_ID", "1")]));
        assert!(opens(&[("TERM_PROGRAM", "tmux"), ("WT_SESSION", "x")]));
        assert!(opens(&[("ITERM_SESSION_ID", "")]));
        assert!(!opens(&[("GHOSTTY_RESOURCES_DIR", "")]));
        assert!(opens(&[("TERM", "xterm-ghostty")]));
        assert!(opens(&[("TERM", "xterm-kitty")]));
        assert!(!opens(&[("TERM", "xterm-256color")]));
        assert!(!opens(&[]));
        // Behind a multiplexer, never: the address may be all there is.
        let ghostty = ("TERM_PROGRAM", "ghostty");
        for (key, value) in [
            ("TMUX", "/tmp/tmux"),
            ("TMUX_PANE", "%1"),
            ("ZELLIJ", "0"),
            ("STY", ""),
            ("TERM", "screen-256color"),
            ("TERM", "tmux-256color"),
            ("TERM", "dumb"),
        ] {
            assert!(!opens(&[ghostty, (key, value)]), "{key}={value}");
        }
        assert!(opens(&[ghostty, ("TMUX", " ")]));
        // Counted rows show words alone wherever they are counted.
        assert!(measuring(link_words));
    }

    #[test]
    fn the_size_is_read_again_only_once_it_may_have_changed() {
        let mut kept = Kept { size: None };
        let reads = std::cell::Cell::new(0);
        let read = |columns| {
            let reads = &reads;
            move || -> std::io::Result<Size> {
                reads.set(reads.get() + 1);
                Ok(Size {
                    columns,
                    rows: 24,
                    ..Size::default()
                })
            }
        };
        // None yet: read, though nothing said it changed.
        assert_eq!(kept.get(false, read(80)).unwrap().columns, 80);
        assert_eq!(kept.get(false, read(100)).unwrap().columns, 80);
        assert_eq!(reads.get(), 1);
        assert_eq!(kept.get(true, read(100)).unwrap().columns, 100);
        // A read that fails keeps nothing: the next one reads again.
        let failed = kept.get(true, || Err(std::io::Error::other("no tty")));
        assert!(failed.is_err());
        assert_eq!(kept.get(false, read(90)).unwrap().columns, 90);
        assert_eq!(reads.get(), 3);
    }

    #[test]
    fn the_theme_follows_what_the_terminal_reports_and_answers() {
        let seen = Seen::new();
        let dark = Theme {
            foreground: Some((0xce, 0xcd, 0xc3)),
            background: Some((0x10, 0x0f, 0x0f)),
            ..Theme::default()
        };
        seen.start(false, dark);
        assert!(!seen.switched());
        assert_eq!(seen.theme(), dark);
        // The terminal reports light: switched, its colors asked, and not
        // known there until it answers them.
        assert!(seen.heard("\x1b[?997;2n"));
        assert!(seen.light() && seen.switched());
        assert_eq!(seen.theme(), Theme::default());
        assert!(!seen.heard("\x1b]11;rgb:ffff/fcfc/f0f0\x1b\\"));
        seen.heard("\x1b]10;rgb:10/0f/0f\x07");
        assert!(seen.switched());
        assert_eq!(seen.theme().background, Some((0xff, 0xfc, 0xf0)));
        assert_eq!(seen.theme().foreground, Some((0x10, 0x0f, 0x0f)));
        // The same answer again changes nothing.
        seen.heard("\x1b]10;rgb:10/0f/0f\x07");
        assert!(!seen.switched());
        // Back to dark by the background's own answer, as asked when the
        // window comes to the front: what dark answered before holds again.
        seen.heard("\x1b]11;rgb:1010/0f0f/0f0f\x1b\\");
        assert!(!seen.light() && seen.switched());
        assert_eq!(seen.theme(), dark);
        // A report that names neither is no switch.
        seen.heard("\x1b[?997;3n");
        assert!(!seen.switched());
    }

    #[test]
    fn colors_are_asked_again_unless_the_terminal_finished_without_them() {
        // Answered: asked again as the window comes to the front.
        assert!(asks_again(
            "\x1b]11;rgb:fefe/fcfc/f1f1\x1b\\\x1b]10;rgb:10/0f/0f\x07\x1b[?62;22c"
        ));
        // Nothing by the time the wait ran out, or part of the answers: the
        // terminal had not finished, and is asked again.
        assert!(asks_again(""));
        assert!(asks_again("\x1b_Gi=31;OK\x1b\\"));
        // Every other answer in, DA1 last, and no colors: it has none to
        // give, and is not asked again.
        assert!(!asks_again("\x1b[?997;2n\x1b[?2027;2$y\x1b[?62;22c"));
    }

    #[test]
    fn a_color_packs_and_unpacks() {
        for rgb in [
            None,
            Some((0, 0, 0)),
            Some((255, 255, 255)),
            Some((1, 2, 3)),
        ] {
            assert_eq!(unpack(pack(rgb)), rgb);
        }
    }

    #[test]
    fn grapheme_clustering_reads_as_on_off_or_unknown() {
        let reply = |ps: &str| format!("\x1b[?997;1n\x1b[?2027;{ps}$y\x1b[?62;22c");
        assert_eq!(clustering(&reply("1")), Some(true));
        assert_eq!(clustering(&reply("2")), Some(false));
        // Not known, or set for good either way: nothing to change.
        for ps in ["0", "3", "4"] {
            assert_eq!(clustering(&reply(ps)), None, "{ps}");
        }
        assert_eq!(clustering("\x1b[?2027;2"), None);
    }

    #[test]
    fn a_background_reads_as_light_or_dark() {
        let light = parse("\x1b]11;rgb:fdfd/f9f9/eded\x1b\\\x1b[?62;22c").unwrap();
        assert!(luminance(light) > 0.5);
        let dark = parse("\x1b]11;rgb:1e/1e/2e\x07").unwrap();
        assert!(luminance(dark) < 0.5);
        assert!(parse("\x1b[?62;22c").is_none());
        let reply = "\x1b]11;rgb:1e1e/1e1e/2e2e\x1b\\\x1b]10;rgb:cd/d6/f4\x07\
                     \x1b]4;1;rgb:f3f3/8b8b/a8a8\x1b\\\x1b[?62;22c";
        assert_eq!(clustering(reply), None);
        assert_eq!(
            answered(reply),
            Theme {
                foreground: Some((0xcd, 0xd6, 0xf4)),
                background: Some((0x1e, 0x1e, 0x2e)),
                red: Some((0xf3, 0x8b, 0xa8)),
                green: None,
            }
        );
        assert_eq!(
            cell_size("\x1b_Gi=31;OK\x1b\\\x1b[6;18;9t\x1b[?62;22c"),
            Some((9, 18))
        );
    }
}
