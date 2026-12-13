//! How Sonny's colors meet the terminal's theme. The sixteen colors carry
//! meaning and the theme decides how they look; what Sonny works out for
//! itself starts from the theme's own colors, as the terminal answered
//! them ([`crate::term::theme`]). Muted text, drawn dim, becomes a gray
//! between the theme's foreground and background that still reads, as
//! Codex draws its secondary text: dim's strength is each terminal's own,
//! and in some themes dim text reads at under 2:1. With `NO_COLOR` set
//! (no-color.org) no color is drawn at all, and bold, dim, underline and
//! reverse carry what is left; every colored mark has its own shape.
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use ratatui::{
    buffer::{Buffer, Cell},
    style::{Color, Modifier},
};

use crate::term::Rgb;

/// `NO_COLOR` is set and not empty.
pub fn no_color() -> bool {
    static NO_COLOR: OnceLock<bool> = OnceLock::new();
    *NO_COLOR.get_or_init(|| std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty()))
}

/// The blocks that fill part of a cell from its bottom or its left.
const PARTS: [&str; 14] = [
    "▁", "▂", "▃", "▄", "▅", "▆", "▇", "▏", "▎", "▍", "▌", "▋", "▊", "▉",
];

/// What a frame's cells become before they are written.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Look {
    /// As drawn: the theme's colors are not known.
    Drawn,
    /// Dim text in the default color drawn in this gray.
    Muted(Rgb),
    /// No color.
    Plain,
}

impl Look {
    pub fn now() -> Look {
        if no_color() {
            return Look::Plain;
        }
        let theme = crate::term::theme();
        match (theme.foreground, theme.background) {
            (Some(foreground), Some(background)) => Look::Muted(muted(foreground, background)),
            _ => Look::Drawn,
        }
    }

    pub fn finish(self, buffer: &mut Buffer) {
        buffer.content.iter_mut().for_each(|cell| self.cell(cell));
    }

    pub fn cell(self, cell: &mut Cell) {
        // The band as it is now: rows hold its role, not a color.
        if cell.bg == BAND {
            cell.bg = band();
        }
        // A quote's bar is a tinted blank, so a copy takes no mark; with
        // no color to tint it, the bar's mark is drawn in its place.
        if cell.bg == QUOTE {
            match self {
                Look::Plain => {
                    cell.set_symbol("▌");
                    cell.bg = Color::Reset;
                    cell.modifier.insert(Modifier::DIM);
                }
                _ => cell.bg = quote(),
            }
        }
        // A project's bar, as a quote's is: its color as the theme is now,
        // or, with no color, the quote's mark.
        if let Some(slot) = bar_slot(cell.bg) {
            match self {
                Look::Plain => {
                    cell.set_symbol("▌");
                    cell.bg = Color::Reset;
                    cell.modifier.insert(Modifier::DIM);
                }
                _ => cell.bg = project(slot),
            }
        }
        // A hue on a muted row (the footer's branch, an agent's name) is a
        // short mark meant to read: dim over it falls under 3:1 in many
        // themes, so the hue is drawn as it is and the words round it
        // stay muted.
        let dim = cell.modifier.contains(Modifier::DIM);
        let hued = !matches!(cell.fg, Color::Reset | Color::Rgb(..))
            && !cell.symbol().contains(crate::image::PLACEHOLDER);
        match self {
            Look::Drawn | Look::Muted(_) if dim && hued => cell.modifier.remove(Modifier::DIM),
            Look::Drawn => {}
            Look::Muted((r, g, b)) => {
                if dim && cell.fg == Color::Reset {
                    cell.fg = Color::Rgb(r, g, b);
                    cell.modifier.remove(Modifier::DIM);
                }
            }
            // A picture's placeholder cells name it by their color, a
            // linked one behind its link's escape.
            Look::Plain if cell.symbol().contains(crate::image::PLACEHOLDER) => {}
            Look::Plain => {
                // A part block on a colored background (a stacked bar's
                // step) fills its cell: without the background it would
                // read as a gap.
                if cell.bg != Color::Reset && PARTS.contains(&cell.symbol()) {
                    cell.set_symbol("█");
                }
                cell.fg = Color::Reset;
                cell.bg = Color::Reset;
            }
        }
    }
}

/// The gray muted text takes: the foreground taken toward the background
/// no further than keeps 4.5:1 (WCAG's for text), or, in a theme whose own
/// text reads at under 6:1, three quarters of that, so muted still differs
/// from the rest.
pub fn muted(foreground: Rgb, background: Rgb) -> Rgb {
    let floor = (contrast(foreground, background) * 0.75).min(4.5);
    let mut weight = 0.55;
    loop {
        let gray = blend(foreground, background, weight);
        if weight >= 1.0 || contrast(gray, background) >= floor {
            return gray;
        }
        weight += 0.05;
    }
}

/// A beat of the pulse: shown this long, then a gap, so a beat is
/// half a second and two come a second, under the three flashes a second
/// WCAG 2.3.1 allows.
const BEAT: Duration = Duration::from_millis(500);
const BEAT_ON: Duration = Duration::from_millis(320);
/// Beats in a pulse: enough to catch the eye from across the screen,
/// as a dock icon's bounce does, and over in a second and a half.
const BEATS: u32 = 3;

/// Whether a pulse that began `since` ago is on a beat now: a one-shot,
/// strong while it lasts and then gone for good, never a loop.
pub fn beat(since: Duration) -> bool {
    since < BEAT * BEATS && since.as_millis() % BEAT.as_millis() < BEAT_ON.as_millis()
}

/// Whether a pulse that began `since` ago is still beating, on a beat
/// or between two.
pub fn beating(since: Duration) -> bool {
    since < BEAT * BEATS
}

/// A count that pulses once each time it rises, as what needs the person
/// does when something new comes to need them; steady as it falls or holds.
#[derive(Clone, Copy, Default)]
pub struct Pulse {
    seen: usize,
    at: Option<Instant>,
}

impl Pulse {
    /// The count as it is `now`.
    pub fn see(&mut self, count: usize, now: Instant) {
        if count > self.seen {
            self.at = Some(now);
        }
        self.seen = count;
    }

    /// Still beating `now`, whether on a beat or between two.
    pub fn moving(&self, now: Instant) -> bool {
        self.at
            .is_some_and(|at| now.saturating_duration_since(at) < BEAT * BEATS)
    }

    /// On a beat `now`.
    pub fn on(&self, now: Instant) -> bool {
        self.at
            .is_some_and(|at| beat(now.saturating_duration_since(at)))
    }
}

/// The band as a row holds it: a role, not a color, made the theme's band
/// ([`band`]) as each frame is finished ([`Look::cell`]), as a stylesheet's
/// variable is read when the page is painted. Rows drawn before the theme
/// switched between light and dark so take the new band at once, while a
/// turn is still running and before anything is drawn again. An RGB too
/// dark for any theme's band to be: one row drawn without a frame's look
/// would show near black, not a band that passes for right.
pub const BAND: Color = Color::Rgb(2, 1, 3);

/// The band the person's own messages sit on, as Codex and Claude Code
/// tint the user's cell: the theme's foreground a little over its
/// background, so it reads in every theme; a fixed gray with no hue of
/// its own when the terminal did not say its colors, as after it switched
/// to the other of light and dark.
pub fn band() -> Color {
    let theme = crate::term::theme();
    let light = crate::term::light();
    match (theme.foreground, theme.background) {
        (Some(foreground), Some(background)) => {
            let (r, g, b) = blend(foreground, background, if light { 0.06 } else { 0.09 });
            Color::Rgb(r, g, b)
        }
        _ if light => Color::Rgb(238, 238, 238),
        _ => Color::Rgb(40, 40, 40),
    }
}

/// A quote's bar as a cell holds it, a role as [`BAND`] is: a blank
/// tinted [`quote`] as each frame is finished, so a copy of the quote,
/// Sonny's own or the terminal's, takes its words and no bar.
pub const QUOTE: Color = Color::Rgb(3, 1, 2);

/// The tint of a quote's bar: faint, as structure that isn't text is;
/// a fixed gray with no hue of its own when the terminal did not say its
/// colors.
pub fn quote() -> Color {
    match faint() {
        Some(color) => color,
        None if crate::term::light() => Color::Rgb(200, 200, 200),
        None => Color::Rgb(90, 90, 90),
    }
}

/// A project's bar as a cell holds it, a role as [`QUOTE`] is: one of
/// six, by its place in [`agent_client::config::PROJECT_COLORS`], tinted
/// [`project`] as each frame is finished.
pub fn bar(slot: u8) -> Color {
    Color::Rgb(4, 1, slot % HUES.len() as u8)
}

/// A row's first cell made the bar of the project at `slot`, where it is
/// a blank or a plain bullet: a mark of its own (a call's colored dot, a
/// card's side, `↳`) stays, the bar going on above and below it.
pub fn bar_cell(cell: &mut Cell, slot: u8) {
    if matches!(cell.symbol(), " " | "•") && matches!(cell.fg, Color::Reset) {
        cell.set_symbol(" ");
        cell.bg = bar(slot);
    }
}

fn bar_slot(color: Color) -> Option<u8> {
    match color {
        Color::Rgb(4, 1, slot) if usize::from(slot) < HUES.len() => Some(slot),
        _ => None,
    }
}

/// The six project colors' hues, in OKLCH degrees, in
/// [`agent_client::config::PROJECT_COLORS`]' order: halfway between the
/// hues the terminal's six colors mean things in (red 29, yellow 95, green
/// 142, cyan 195, blue 264, magenta 328), so a project never reads as an
/// error, a warning or a link.
const HUES: [f32; 6] = [168.0, 296.0, 62.0, 230.0, 118.0, 358.0];
/// Their chroma: muted, as structure is, still told apart.
const CHROMA: f32 = 0.12;
/// What a bar reads at against the background: WCAG's 3:1 for what
/// isn't text.
const BAR: f32 = 3.0;

/// The color of the project at `slot`, for the theme as it is now: its
/// hue, from the background's side, at the first lightness that reads
/// [`BAR`] against the background. Worked out once for each background.
pub fn project(slot: u8) -> Color {
    thread_local! {
        static MADE: std::cell::Cell<Option<(Rgb, [Rgb; 6])>> = const { std::cell::Cell::new(None) };
    }
    let theme = crate::term::theme();
    let (background, foreground) = match (theme.background, theme.foreground) {
        (Some(background), Some(foreground)) => (background, foreground),
        _ if crate::term::light() => ((255, 255, 255), (0, 0, 0)),
        _ => ((0, 0, 0), (255, 255, 255)),
    };
    let colors = MADE.with(|made| match made.get() {
        Some((on, colors)) if on == background => colors,
        _ => {
            let colors = HUES.map(|hue| hued(hue, foreground, background));
            made.set(Some((background, colors)));
            colors
        }
    });
    let (r, g, b) = colors[usize::from(slot) % colors.len()];
    Color::Rgb(r, g, b)
}

/// `hue` at the lightness nearest the background that reads [`BAR`]
/// against it, its chroma eased into what sRGB shows; the foreground when
/// none does.
fn hued(hue: f32, foreground: Rgb, background: Rgb) -> Rgb {
    let light = contrast(background, (0, 0, 0)) > contrast(foreground, (0, 0, 0));
    for step in 0..=200 {
        let lightness = match light {
            true => 1.0 - step as f32 / 200.0,
            false => step as f32 / 200.0,
        };
        let mut chroma = CHROMA;
        let mut rgb = oklch(lightness, chroma, hue);
        while rgb.is_none() && chroma > 0.01 {
            chroma -= 0.005;
            rgb = oklch(lightness, chroma, hue);
        }
        let rgb = rgb.unwrap_or_else(|| oklch_clipped(lightness, chroma, hue));
        if contrast(rgb, background) >= BAR {
            return rgb;
        }
    }
    foreground
}

/// OKLCH to sRGB (Björn Ottosson's), none when it falls outside.
fn oklch(lightness: f32, chroma: f32, hue: f32) -> Option<Rgb> {
    let linear = oklch_linear(lightness, chroma, hue);
    linear
        .iter()
        .all(|c| (-1e-4..=1.0 + 1e-4).contains(c))
        .then(|| encode(linear))
}

fn oklch_clipped(lightness: f32, chroma: f32, hue: f32) -> Rgb {
    encode(oklch_linear(lightness, chroma, hue))
}

fn oklch_linear(lightness: f32, chroma: f32, hue: f32) -> [f32; 3] {
    let (a, b) = (
        chroma * hue.to_radians().cos(),
        chroma * hue.to_radians().sin(),
    );
    let l = (lightness + 0.396_337_78 * a + 0.215_803_76 * b).powi(3);
    let m = (lightness - 0.105_561_346 * a - 0.063_854_17 * b).powi(3);
    let s = (lightness - 0.089_484_18 * a - 1.291_485_5 * b).powi(3);
    [
        4.076_741_7 * l - 3.307_711_6 * m + 0.230_969_94 * s,
        -1.268_438 * l + 2.609_757_4 * m - 0.341_319_38 * s,
        -0.004_196_086_3 * l - 0.703_418_6 * m + 1.707_614_7 * s,
    ]
}

fn encode([r, g, b]: [f32; 3]) -> Rgb {
    let gamma = |c: f32| {
        let c = match c <= 0.003_130_8 {
            true => 12.92 * c,
            false => 1.055 * c.max(0.0).powf(1.0 / 2.4) - 0.055,
        };
        (c * 255.0).round().clamp(0.0, 255.0) as u8
    };
    (gamma(r), gamma(g), gamma(b))
}

/// How faint structure reads against the background: below muted text's
/// 4.5:1 on purpose, as the context that marks and names already repeat.
const FAINT: f32 = 2.2;

/// Structure that isn't text, as the sky's lines and trails: the theme's
/// foreground taken toward its background until it reads at about 2.2:1,
/// measured as muted is, since plain dim vanishes in some themes. Plain dim
/// where the theme's colors are not known, or with `NO_COLOR`.
pub fn faint() -> Option<Color> {
    if no_color() {
        return None;
    }
    let theme = crate::term::theme();
    let (r, g, b) = faded(theme.foreground?, theme.background?);
    Some(Color::Rgb(r, g, b))
}

fn faded(foreground: Rgb, background: Rgb) -> Rgb {
    let mut weight = 1.0;
    while weight > 0.05
        && contrast(blend(foreground, background, weight - 0.02), background) >= FAINT
    {
        weight -= 0.02;
    }
    blend(foreground, background, weight)
}

/// `weight` of `a` over `b`.
pub fn blend(a: Rgb, b: Rgb, weight: f32) -> Rgb {
    let mix = |a: u8, b: u8| (f32::from(a) * weight + f32::from(b) * (1.0 - weight)).round() as u8;
    (mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

/// WCAG's contrast ratio between two colors, 1 to 21.
pub fn contrast(a: Rgb, b: Rgb) -> f32 {
    let luminance = |(r, g, b): Rgb| {
        let linear = |c: u8| {
            let c = f32::from(c) / 255.0;
            if c <= 0.039_28 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
    };
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pulse_beats_three_times_when_its_count_rises_and_then_holds() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut pulse = Pulse::default();
        pulse.see(0, start);
        assert!(!pulse.on(start));
        pulse.see(1, start);
        let times = [0, 400, 500, 900, 1000, 1400, 1500, 2000];
        let beats: Vec<bool> = times.map(|ms| pulse.on(at(ms))).into();
        assert_eq!(beats, [true, false, true, false, true, false, false, false]);
        // Held or falling, it stays steady; a new rise pulses again.
        pulse.see(1, at(2000));
        pulse.see(0, at(2000));
        assert!(!pulse.on(at(2000)));
        pulse.see(1, at(3000));
        assert!(pulse.on(at(3000)));
    }

    #[test]
    fn muted_text_reads_and_still_differs_from_the_rest() {
        // Catppuccin Mocha, and Solarized Dark, whose own text is 4.7:1.
        for (foreground, background) in [
            ((0xcd, 0xd6, 0xf4), (0x1e, 0x1e, 0x2e)),
            ((0x83, 0x94, 0x96), (0x00, 0x2b, 0x36)),
            ((0x00, 0x00, 0x00), (0xff, 0xff, 0xff)),
        ] {
            let gray = muted(foreground, background);
            let (text, muted) = (contrast(foreground, background), contrast(gray, background));
            assert!(
                muted >= (text * 0.75).min(4.5),
                "{gray:?} on {background:?}"
            );
            assert!(muted < text, "{gray:?} on {background:?}");
        }
    }

    #[test]
    fn faint_structure_reads_at_its_floor_in_every_theme() {
        // Flexoki Dark, Catppuccin Latte, Solarized Dark.
        for (foreground, background) in [
            ((0xce, 0xcd, 0xc3), (0x10, 0x0f, 0x0f)),
            ((0x4c, 0x4f, 0x69), (0xef, 0xf1, 0xf5)),
            ((0x83, 0x94, 0x96), (0x00, 0x2b, 0x36)),
        ] {
            let gray = faded(foreground, background);
            let ratio = contrast(gray, background);
            assert!((FAINT..FAINT + 0.4).contains(&ratio), "{gray:?}: {ratio}");
            assert!(ratio < contrast(muted(foreground, background), background));
        }
    }

    #[test]
    fn dim_default_text_becomes_the_gray_and_a_hue_on_it_reads() {
        let fresh = || {
            let mut buffer = Buffer::empty(ratatui::layout::Rect::new(0, 0, 3, 1));
            buffer[(0, 0)].set_symbol("a").modifier = Modifier::DIM;
            buffer[(1, 0)].set_symbol("b").set_fg(Color::Green).modifier = Modifier::DIM;
            buffer[(2, 0)].set_symbol("c").set_bg(Color::Yellow);
            buffer
        };
        let mut buffer = fresh();
        Look::Muted((1, 2, 3)).finish(&mut buffer);
        assert_eq!(buffer[(0, 0)].fg, Color::Rgb(1, 2, 3));
        assert!(!buffer[(0, 0)].modifier.contains(Modifier::DIM));
        assert_eq!(buffer[(1, 0)].fg, Color::Green);
        assert!(!buffer[(1, 0)].modifier.contains(Modifier::DIM));
        // Where the theme's colors are not known, the hue too.
        let mut buffer = fresh();
        Look::Drawn.finish(&mut buffer);
        assert!(buffer[(0, 0)].modifier.contains(Modifier::DIM));
        assert!(!buffer[(1, 0)].modifier.contains(Modifier::DIM));

        let mut buffer = fresh();
        Look::Plain.finish(&mut buffer);
        assert_eq!(buffer[(1, 0)].fg, Color::Reset);
        assert_eq!(buffer[(2, 0)].symbol(), "c");
        assert!(buffer[(1, 0)].modifier.contains(Modifier::DIM));
        assert_eq!(buffer[(2, 0)].bg, Color::Reset);
    }

    #[test]
    fn the_band_a_row_holds_is_the_theme_band_as_the_frame_is_finished() {
        let fresh = || {
            let mut buffer = Buffer::empty(ratatui::layout::Rect::new(0, 0, 2, 1));
            buffer[(0, 0)].set_symbol("a").set_bg(BAND);
            buffer[(1, 0)].set_symbol("b").set_bg(Color::Rgb(9, 9, 9));
            buffer
        };
        for look in [Look::Drawn, Look::Muted((1, 2, 3))] {
            let mut buffer = fresh();
            look.finish(&mut buffer);
            assert_eq!(buffer[(0, 0)].bg, band(), "{look:?}");
            assert_ne!(buffer[(0, 0)].bg, BAND);
            assert_eq!(buffer[(1, 0)].bg, Color::Rgb(9, 9, 9), "other colors stay");
        }
        let mut buffer = fresh();
        Look::Plain.finish(&mut buffer);
        assert_eq!(buffer[(0, 0)].bg, Color::Reset);
    }

    #[test]
    fn without_color_a_stacked_step_fills_its_cell_and_a_picture_keeps_its_id() {
        let mut buffer = Buffer::empty(ratatui::layout::Rect::new(0, 0, 3, 1));
        buffer[(0, 0)]
            .set_symbol("▃")
            .set_fg(Color::Magenta)
            .set_bg(Color::Cyan);
        buffer[(1, 0)].set_symbol("▃").set_fg(Color::Magenta);
        let linked = format!("\x1b]8;;file:///a.png\x1b\\{}", crate::image::PLACEHOLDER);
        buffer[(2, 0)]
            .set_symbol(&linked)
            .set_fg(Color::Rgb(0, 0, 7));
        Look::Plain.finish(&mut buffer);
        assert_eq!(buffer[(0, 0)].symbol(), "█");
        assert_eq!(buffer[(1, 0)].symbol(), "▃");
        assert_eq!(buffer[(2, 0)].fg, Color::Rgb(0, 0, 7));
    }

    #[test]
    fn project_colors_read_as_bars_and_stay_apart_in_light_and_dark() {
        for (foreground, background) in [
            ((16, 15, 15), (255, 252, 240)),
            ((206, 205, 195), (16, 15, 15)),
            ((0, 0, 0), (255, 255, 255)),
            ((255, 255, 255), (0, 0, 0)),
        ] {
            let colors = HUES.map(|hue| hued(hue, foreground, background));
            for (n, color) in colors.iter().enumerate() {
                assert!(contrast(*color, background) >= BAR, "{n} on {background:?}");
                assert_ne!(*color, foreground, "{n} found no lightness");
                for other in &colors[n + 1..] {
                    assert_ne!(color, other);
                }
            }
        }
    }

    #[test]
    fn a_project_bar_is_its_color_or_without_color_the_quote_mark() {
        assert_eq!(bar_slot(bar(5)), Some(5));
        assert_eq!(bar_slot(bar(6)), Some(0));
        assert_eq!(bar_slot(QUOTE), None);
        let mut buffer = Buffer::empty(ratatui::layout::Rect::new(0, 0, 1, 1));
        buffer[(0, 0)].set_bg(bar(2));
        Look::Plain.finish(&mut buffer);
        assert_eq!(buffer[(0, 0)].symbol(), "▌");
        assert_eq!(buffer[(0, 0)].bg, Color::Reset);
        let mut buffer = Buffer::empty(ratatui::layout::Rect::new(0, 0, 1, 1));
        buffer[(0, 0)].set_bg(bar(2));
        Look::Drawn.finish(&mut buffer);
        assert_eq!(buffer[(0, 0)].bg, project(2));
        assert!(bar_slot(buffer[(0, 0)].bg).is_none());
    }
}
