//! Pictures in the transcript: an SVG a reply carries in a ```svg fence,
//! drawn with resvg and shown through Kitty graphics. The image is sent
//! the first time a frame shows it and placed with Unicode placeholder
//! cells, so it is text to the terminal and scrolls, and stays, with the
//! rest of the history.
use ratatui::{
    buffer::Buffer,
    style::{Color, Stylize},
    text::{Line, Span},
};
use resvg::{tiny_skia, usvg};
use std::{
    collections::{HashMap, VecDeque},
    io::Write,
    sync::{Arc, Mutex, OnceLock, atomic::AtomicU32, atomic::Ordering},
};

/// The most rows a picture takes.
pub const ROWS: u32 = 30;
/// A cell this tall or more is in a Retina screen's own pixels, and the
/// image is drawn at its size; a shorter one (8×16 is what Rex answers
/// before it lays a block out) is drawn at twice it, to stay sharp. A
/// picture twice as large as it needs to be is four times the data.
const RETINA_CELL: u32 = 24;

/// The diacritics that number a placeholder's row and column, from the
/// Kitty protocol's table (rowcolumn-diacritics.txt), first 128 of 297:
/// a picture as wide as the conversation's prose, or a pane's.
const DIACRITICS: [char; 128] = [
    '\u{0305}', '\u{030D}', '\u{030E}', '\u{0310}', '\u{0312}', '\u{033D}', '\u{033E}', '\u{033F}',
    '\u{0346}', '\u{034A}', '\u{034B}', '\u{034C}', '\u{0350}', '\u{0351}', '\u{0352}', '\u{0357}',
    '\u{035B}', '\u{0363}', '\u{0364}', '\u{0365}', '\u{0366}', '\u{0367}', '\u{0368}', '\u{0369}',
    '\u{036A}', '\u{036B}', '\u{036C}', '\u{036D}', '\u{036E}', '\u{036F}', '\u{0483}', '\u{0484}',
    '\u{0485}', '\u{0486}', '\u{0487}', '\u{0592}', '\u{0593}', '\u{0594}', '\u{0595}', '\u{0597}',
    '\u{0598}', '\u{0599}', '\u{059C}', '\u{059D}', '\u{059E}', '\u{059F}', '\u{05A0}', '\u{05A1}',
    '\u{05A8}', '\u{05A9}', '\u{05AB}', '\u{05AC}', '\u{05AF}', '\u{05C4}', '\u{0610}', '\u{0611}',
    '\u{0612}', '\u{0613}', '\u{0614}', '\u{0615}', '\u{0616}', '\u{0617}', '\u{0657}', '\u{0658}',
    '\u{0659}', '\u{065A}', '\u{065B}', '\u{065D}', '\u{065E}', '\u{06D6}', '\u{06D7}', '\u{06D8}',
    '\u{06D9}', '\u{06DA}', '\u{06DB}', '\u{06DC}', '\u{06DF}', '\u{06E0}', '\u{06E1}', '\u{06E2}',
    '\u{06E4}', '\u{06E7}', '\u{06E8}', '\u{06EB}', '\u{06EC}', '\u{0730}', '\u{0732}', '\u{0733}',
    '\u{0735}', '\u{0736}', '\u{073A}', '\u{073D}', '\u{073F}', '\u{0740}', '\u{0741}', '\u{0743}',
    '\u{0745}', '\u{0747}', '\u{0749}', '\u{074A}', '\u{07EB}', '\u{07EC}', '\u{07ED}', '\u{07EE}',
    '\u{07EF}', '\u{07F0}', '\u{07F1}', '\u{07F3}', '\u{0816}', '\u{0817}', '\u{0818}', '\u{0819}',
    '\u{081B}', '\u{081C}', '\u{081D}', '\u{081E}', '\u{081F}', '\u{0820}', '\u{0821}', '\u{0822}',
    '\u{0823}', '\u{0825}', '\u{0826}', '\u{0827}', '\u{0829}', '\u{082A}', '\u{082B}', '\u{082C}',
];

pub const PLACEHOLDER: char = '\u{10EEEE}';

/// The font text inside an SVG falls back to where the system has none
/// for it: Inter, cut to Latin, Greek, punctuation, arrows, math, box
/// drawing and shapes (vendor/INTER-LICENSE), about 80 KB. A headless box
/// can have no fonts at all, and an SVG's text then drew nothing.
const FALLBACK: &[u8] = include_bytes!("../vendor/inter.otf");

/// System fonts, read once, for text inside an SVG, with [`FALLBACK`]
/// standing in for each generic family the system has no face for: a
/// family an SVG names that is not here falls back to serif, as usvg
/// does, which then still draws.
fn fonts() -> Arc<usvg::fontdb::Database> {
    static FONTS: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
    FONTS
        .get_or_init(|| {
            let mut db = usvg::fontdb::Database::new();
            db.load_system_fonts();
            with_fallback(&mut db);
            Arc::new(db)
        })
        .clone()
}

/// [`FALLBACK`] in `db`, for each generic family `db` has no face for.
fn with_fallback(db: &mut usvg::fontdb::Database) {
    use usvg::fontdb::{Family, Query};
    let missing: Vec<Family> = [
        Family::Serif,
        Family::SansSerif,
        Family::Monospace,
        Family::Cursive,
        Family::Fantasy,
    ]
    .into_iter()
    .filter(|family| {
        db.query(&Query {
            families: &[*family],
            ..Query::default()
        })
        .is_none()
    })
    .collect();
    if missing.is_empty() {
        return;
    }
    db.load_font_source(usvg::fontdb::Source::Binary(Arc::new(FALLBACK)));
    let name = "Inter";
    for family in missing {
        match family {
            Family::Serif => db.set_serif_family(name),
            Family::SansSerif => db.set_sans_serif_family(name),
            Family::Monospace => db.set_monospace_family(name),
            Family::Cursive => db.set_cursive_family(name),
            _ => db.set_fantasy_family(name),
        }
    }
}

/// The system fonts read now, off the thread that draws.
pub fn preload() {
    fonts();
}

/// A new image id, at most 24 bits, as a placeholder's colour carries it:
/// the process in the top 8, so another Sonny in the same terminal likely
/// differs, and a count in the low 16, so pictures still in scrollback
/// keep theirs for the first 65,535.
fn next_id() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let base = (std::process::id() % 255 + 1) << 16;
    base | (NEXT.fetch_add(1, Ordering::Relaxed) % 0xFFFF + 1)
}

/// A picture ready to show: its PNG, the cells it fills, and whether it
/// was cut short.
#[derive(Clone)]
pub struct Drawn {
    pub png: Vec<u8>,
    pub cols: u32,
    pub rows: u32,
    pub cut: bool,
}

/// The rows of cells that show the picture, sent to the terminal by
/// [`send_shown`] the first time a frame draws one of them.
pub fn show(drawn: Drawn) -> Vec<Line<'static>> {
    let id = next_id();
    let rows = placeholders(id, drawn.cols, drawn.rows);
    // Counted, never shown: nothing kept to send.
    if crate::term::measured() {
        return rows;
    }
    let mut waiting = WAITING.lock().unwrap_or_else(|e| e.into_inner());
    waiting.get_or_insert_with(Waiting::default).add(id, drawn);
    rows
}

/// How many bytes of pictures not yet shown are kept; past it the oldest
/// are sent now, as every picture was before, so rows dropped or a pane
/// left behind never hold their pictures here for good.
const WAITING_BYTES: usize = 64 << 20;

/// Pictures made and not yet sent, by image id: a long history's are
/// many, and only those scrolled to are sent.
static WAITING: Mutex<Option<Waiting>> = Mutex::new(None);

#[derive(Default)]
struct Waiting {
    pictures: HashMap<u32, Drawn>,
    /// The ids in the order made, sent ones among them until pruned.
    order: VecDeque<u32>,
    bytes: usize,
}

impl Waiting {
    fn add(&mut self, id: u32, drawn: Drawn) {
        self.bytes += drawn.png.len();
        self.order.push_back(id);
        if let Some(old) = self.pictures.insert(id, drawn) {
            self.bytes -= old.png.len();
        }
        while self.bytes > WAITING_BYTES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.send(oldest);
        }
        if self.order.len() > 2 * self.pictures.len() + 16 {
            let pictures = &self.pictures;
            self.order.retain(|id| pictures.contains_key(id));
        }
    }

    fn send(&mut self, id: u32) {
        if let Some(drawn) = self.pictures.remove(&id) {
            self.bytes -= drawn.png.len();
            // A picture the terminal would not take shows as its cells.
            let _ = send(id, drawn.cols, drawn.rows, &drawn.png);
        }
    }
}

/// Send the pictures `buf` shows that the terminal does not have yet,
/// before the frame that shows them is written.
pub fn send_shown(buf: &Buffer) {
    let mut waiting = WAITING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(waiting) = waiting.as_mut().filter(|w| !w.pictures.is_empty()) else {
        return;
    };
    for cell in &buf.content {
        if !cell.symbol().starts_with(PLACEHOLDER) {
            continue;
        }
        let Color::Rgb(r, g, b) = cell.fg else {
            continue;
        };
        waiting.send(u32::from_be_bytes([0, r, g, b]));
    }
}

/// What a picture shown with [`show_linked`] opens, by its image id.
static SOURCES: Mutex<Option<HashMap<u32, String>>> = Mutex::new(None);

/// [`show`], a click on the picture opening `url`: the file it was drawn
/// from, shown bigger in the pane.
pub fn show_linked(drawn: Drawn, url: Option<String>) -> Vec<Line<'static>> {
    let rows = show(drawn);
    if crate::term::measured() {
        return rows;
    }
    if let (Some(url), Some(id)) = (url, rows.first().and_then(|row| id(row.spans.get(1)?))) {
        let mut sources = SOURCES.lock().unwrap_or_else(|e| e.into_inner());
        sources.get_or_insert_with(HashMap::new).insert(id, url);
    }
    rows
}

/// The image a span of placeholder cells shows, by the id its colour
/// carries.
pub fn id(span: &Span) -> Option<u32> {
    match (span.content.starts_with(PLACEHOLDER), span.style.fg) {
        (true, Some(Color::Rgb(r, g, b))) => Some(u32::from_be_bytes([0, r, g, b])),
        _ => None,
    }
}

/// The rows a picture `id` of `cols`×`rows` cells is shown in, opening
/// `url`, as [`show_linked`] leaves them, nothing sent.
#[cfg(test)]
pub fn linked_rows(id: u32, cols: u32, rows: u32, url: &str) -> Vec<Line<'static>> {
    let mut sources = SOURCES.lock().unwrap_or_else(|e| e.into_inner());
    sources
        .get_or_insert_with(HashMap::new)
        .insert(id, url.to_owned());
    placeholders(id, cols, rows)
}

/// What a click on the picture `id` opens, if it was shown with one.
pub fn source(id: u32) -> Option<String> {
    let sources = SOURCES.lock().unwrap_or_else(|e| e.into_inner());
    sources.as_ref()?.get(&id).cloned()
}

/// The most rows a picture takes shown on its own in the pane: the
/// window's height less the pane's title and a row or two around it.
pub fn tall() -> u32 {
    let rows = crate::term::size().map_or(ROWS, |size| size.rows as u32);
    rows.saturating_sub(6).clamp(ROWS, DIACRITICS.len() as u32)
}

/// The most of a picture file read.
const MOST_BYTES: u64 = 64 << 20;
/// The most pixels a side of a picture file may have to be read.
const MOST_SIDE: u32 = 16_384;

/// A PNG, JPEG, GIF (its first frame) or WebP file drawn at its own size
/// when it fits, else as wide as `width` allows and at most `most_rows`
/// tall.
pub fn file(path: &std::path::Path, width: usize, most_rows: u32) -> Result<Drawn, String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(MOST_BYTES).read_to_end(&mut bytes))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    raster(&bytes, width, most_rows)
}

/// Encode raw pixels as a compact PNG (`CompressionType::Best` +
/// `FilterType::Adaptive`) for Kitty graphics wire output.
fn encode_png(
    bytes: &[u8],
    width: u32,
    height: u32,
    color: image::ExtendedColorType,
) -> Result<Vec<u8>, String> {
    use image::ImageEncoder;
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    let mut png = Vec::new();
    PngEncoder::new_with_quality(&mut png, CompressionType::Best, FilterType::Adaptive)
        .write_image(bytes, width, height, color)
        .map_err(|e| e.to_string())?;
    Ok(png)
}

/// Encode `pixmap` as a compact PNG: 24-bit RGB when every pixel is opaque,
/// else 32-bit RGBA after demultiplying alpha.
fn encode_pixmap_png(pixmap: tiny_skia::Pixmap) -> Result<Vec<u8>, String> {
    let (width, height) = (pixmap.width(), pixmap.height());
    if pixmap.pixels().iter().all(|p| p.is_opaque()) {
        let mut rgb = Vec::with_capacity((width as usize) * (height as usize) * 3);
        for pixel in pixmap.pixels() {
            rgb.extend_from_slice(&[pixel.red(), pixel.green(), pixel.blue()]);
        }
        encode_png(&rgb, width, height, image::ExtendedColorType::Rgb8)
    } else {
        let rgba = pixmap.take_demultiplied();
        encode_png(&rgba, width, height, image::ExtendedColorType::Rgba8)
    }
}

/// [`file`], from the file's bytes.
pub fn raster(bytes: &[u8], width: usize, most_rows: u32) -> Result<Drawn, String> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MOST_SIDE);
    limits.max_image_height = Some(MOST_SIDE);
    reader.limits(limits);
    let decoded = reader.decode().map_err(|e| e.to_string())?;
    let (w, h) = image::GenericImageView::dimensions(&decoded);
    if w == 0 || h == 0 {
        return Err("an empty picture".into());
    }
    let (cell_w, cell_h) = crate::term::cell();
    let (cols, rows) = fit_in(
        w as f32,
        h as f32,
        (cell_w, cell_h),
        now(width),
        most_rows,
        false,
    );
    // As many pixels as the cells hold at the scale they are drawn, and
    // never more than the picture has.
    let up = up(cell_h);
    let (room_w, room_h) = (cols * cell_w * up, rows * cell_h * up);
    let fit = (room_w as f32 / w as f32).min(room_h as f32 / h as f32);
    // Never more pixels than the picture has: a small one keeps its own,
    // on a canvas as much smaller than the cells.
    let scale = fit.min(1.0);
    let shrink = fit.max(1.0);
    let (to_w, to_h) = (
        ((w as f32 * scale).round() as u32).max(1),
        ((h as f32 * scale).round() as u32).max(1),
    );
    // Drawn on a clear canvas the shape of the cells, so the whole cells
    // it is rounded up to pad it rather than stretch it.
    let canvas_w = ((room_w as f32 / shrink).round() as u32).max(to_w);
    let canvas_h = ((room_h as f32 / shrink).round() as u32).max(to_h);
    let padded = (canvas_w, canvas_h) != (to_w, to_h);
    let png = if !padded && !decoded.color().has_alpha() {
        let rgb = decoded.into_rgb8();
        let rgb = match (to_w, to_h) == (w, h) {
            true => rgb,
            false => {
                image::imageops::resize(&rgb, to_w, to_h, image::imageops::FilterType::Triangle)
            }
        };
        encode_png(rgb.as_raw(), to_w, to_h, image::ExtendedColorType::Rgb8)?
    } else {
        let picture = decoded.into_rgba8();
        let picture = match (to_w, to_h) == (w, h) {
            true => picture,
            false => {
                image::imageops::resize(&picture, to_w, to_h, image::imageops::FilterType::Triangle)
            }
        };
        let picture = if padded {
            let mut canvas = image::RgbaImage::new(canvas_w, canvas_h);
            image::imageops::overlay(
                &mut canvas,
                &picture,
                ((canvas_w - to_w) / 2) as i64,
                ((canvas_h - to_h) / 2) as i64,
            );
            canvas
        } else {
            picture
        };
        if !padded && picture.pixels().all(|p| p.0[3] == 255) {
            let mut rgb = Vec::with_capacity((to_w as usize) * (to_h as usize) * 3);
            for pixel in picture.pixels() {
                rgb.extend_from_slice(&pixel.0[..3]);
            }
            encode_png(&rgb, to_w, to_h, image::ExtendedColorType::Rgb8)?
        } else {
            encode_png(
                picture.as_raw(),
                canvas_w,
                canvas_h,
                image::ExtendedColorType::Rgba8,
            )?
        }
    };
    Ok(Drawn {
        png,
        cols,
        rows,
        cut: false,
    })
}

/// The pane's width as it is now, should it have narrowed since `width`
/// was read: a picture wider than its pane wraps into nonsense.
pub fn now(width: usize) -> usize {
    crate::term::size().map_or(width, |size| width.min(size.columns as usize))
}

/// How many of a picture's pixels a cell is wide, at the scale it is drawn.
fn up(cell_h: u32) -> u32 {
    if cell_h >= RETINA_CELL { 1 } else { 2 }
}

/// The columns a page is laid out across, in CSS pixels at twice that in
/// the screen's: as wide as the pane, within reason.
pub fn page_width(width: usize) -> u32 {
    let (cell_w, cell_h) = crate::term::cell();
    let cols = (width.saturating_sub(4) as u32).clamp(1, DIACRITICS.len() as u32);
    (cols * cell_w * up(cell_h) / 2).clamp(320, 960)
}

/// A page's picture, its blank end cut off
/// and drawn at its own size: as wide as it is, and its top [`ROWS`] rows
/// when it is longer. Says whether it was cut.
pub fn page(png: &[u8], width: usize) -> Result<Drawn, String> {
    page_in(png, width, ROWS)
}

/// [`page`], at most `most_rows` tall.
pub fn page_in(png: &[u8], width: usize, most_rows: u32) -> Result<Drawn, String> {
    let width = now(width);
    let shot = tiny_skia::Pixmap::decode_png(png).map_err(|e| e.to_string())?;
    let (w, h) = trimmed(&shot);
    let (cell_w, cell_h) = crate::term::cell();
    let (cw, ch) = (cell_w * up(cell_h), cell_h * up(cell_h));
    let most_cols = (width.saturating_sub(4) as u32).clamp(1, DIACRITICS.len() as u32);
    let cols = w.div_ceil(cw).clamp(1, most_cols);
    let scale = (cols * cw) as f32 / w as f32;
    let scale = scale.min(1.0);
    let tall = ((h as f32 * scale) as u32).div_ceil(ch).max(1);
    let rows = tall.min(most_rows.min(DIACRITICS.len() as u32));
    let mut canvas = tiny_skia::Pixmap::new(cols * cw, rows * ch).ok_or("image too large")?;
    canvas.draw_pixmap(
        0,
        0,
        shot.as_ref(),
        &tiny_skia::PixmapPaint {
            quality: tiny_skia::FilterQuality::Bicubic,
            ..Default::default()
        },
        tiny_skia::Transform::from_scale(scale, scale),
        None,
    );
    let png = encode_pixmap_png(canvas)?;
    Ok(Drawn {
        png,
        cols,
        rows,
        cut: tall > rows,
    })
}

/// The width and height a screenshot keeps once the rows and columns at
/// its right and bottom that are all its background are dropped.
fn trimmed(shot: &tiny_skia::Pixmap) -> (u32, u32) {
    let (w, h) = (shot.width(), shot.height());
    let pixels = shot.pixels();
    let at = |x: u32, y: u32| pixels[(y * w + x) as usize];
    let background = at(w - 1, h - 1);
    let last_row = (0..h)
        .rev()
        .find(|&y| (0..w).any(|x| at(x, y) != background))
        .unwrap_or(0);
    let last_col = (0..w)
        .rev()
        .find(|&x| (0..=last_row).any(|y| at(x, y) != background))
        .unwrap_or(0);
    // A margin as wide as the page's own, about 16 CSS pixels.
    ((last_col + 32).min(w), (last_row + 32).min(h))
}

/// The SVG as a PNG that fills `cols`×`rows` cells.
pub fn render(text: &str, width: usize) -> Result<Drawn, String> {
    render_in(text, width, ROWS, false)
}

/// [`render`], at most `most_rows` tall; with `grow`, as large as that
/// and `width` let it be, as a drawing is shown on its own in the pane.
pub fn render_in(text: &str, width: usize, most_rows: u32, grow: bool) -> Result<Drawn, String> {
    let width = now(width);
    let mut options = usvg::Options {
        fontdb: fonts(),
        ..usvg::Options::default()
    };
    options.font_family = "Helvetica".into();
    let tree = usvg::Tree::from_str(text, &options).map_err(|e| e.to_string())?;
    let size = tree.size();
    let (cell_w, cell_h) = crate::term::cell();
    let (cols, rows) = fit_in(
        size.width(),
        size.height(),
        (cell_w, cell_h),
        width,
        most_rows,
        grow,
    );
    let up = up(cell_h);
    let (px_w, px_h) = (cols * cell_w * up, rows * cell_h * up);
    let mut pixmap = tiny_skia::Pixmap::new(px_w, px_h).ok_or("image too large")?;
    let scale = (px_w as f32 / size.width()).min(px_h as f32 / size.height());
    let (dx, dy) = (
        (px_w as f32 - size.width() * scale) / 2.0,
        (px_h as f32 - size.height() * scale) / 2.0,
    );
    let transform = tiny_skia::Transform::from_scale(scale, scale).post_translate(dx, dy);
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    let png = encode_pixmap_png(pixmap)?;
    Ok(Drawn {
        png,
        cols,
        rows,
        cut: false,
    })
}

/// Cells for a picture of `w`×`h` pixels: its own size when it fits, else
/// as wide as the pane allows, and no more than [`ROWS`] tall.
#[cfg(test)]
fn fit(w: f32, h: f32, cell: (u32, u32), width: usize) -> (u32, u32) {
    fit_in(w, h, cell, width, ROWS, false)
}

/// [`fit`], at most `most_rows` tall.
fn fit_in(
    w: f32,
    h: f32,
    (cell_w, cell_h): (u32, u32),
    width: usize,
    most_rows: u32,
    grow: bool,
) -> (u32, u32) {
    let most_cols = (width.saturating_sub(4) as u32).clamp(1, DIACRITICS.len() as u32);
    let own = (w / cell_w as f32).ceil() as u32;
    let mut cols = if grow {
        most_cols
    } else {
        own.clamp(1, most_cols)
    };
    let mut rows = ((cols * cell_w) as f32 * h / w / cell_h as f32).ceil() as u32;
    let most_rows = most_rows.clamp(1, DIACRITICS.len() as u32);
    if rows > most_rows {
        rows = most_rows;
        cols = (((rows * cell_h) as f32 * w / h) / cell_w as f32).ceil() as u32;
        cols = cols.clamp(1, most_cols);
    }
    (cols, rows.max(1))
}

/// Transmit the PNG, kept by the terminal as a virtual placement of
/// `cols`×`rows` cells, in chunks the protocol allows.
fn send(id: u32, cols: u32, rows: u32, png: &[u8]) -> std::io::Result<()> {
    use base64::Engine;
    let data = base64::engine::general_purpose::STANDARD.encode(png);
    let chunks: Vec<&[u8]> = data.as_bytes().chunks(4096).collect();
    let mut out = Vec::with_capacity(data.len() + chunks.len() * 16 + 64);
    for (i, chunk) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len());
        if i == 0 {
            write!(
                out,
                "\x1b_Ga=T,U=1,q=2,f=100,i={id},c={cols},r={rows},m={more};"
            )?;
        } else {
            write!(out, "\x1b_Gm={more};")?;
        }
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\x1b\\");
    }
    let mut stdout = std::io::stdout();
    stdout.write_all(&out)?;
    stdout.flush()
}

/// Rows of placeholder cells, each naming its row and column, coloured
/// with the image's id so the terminal knows which image they show.
fn placeholders(id: u32, cols: u32, rows: u32) -> Vec<Line<'static>> {
    let colour = Color::Rgb((id >> 16) as u8, (id >> 8) as u8, id as u8);
    (0..rows as usize)
        .map(|row| {
            let cells: String = (0..cols as usize)
                .flat_map(|col| [PLACEHOLDER, DIACRITICS[row], DIACRITICS[col]])
                .collect();
            Line::from(vec![Span::raw("  "), Span::raw(cells).fg(colour)])
        })
        .collect()
}

/// What a file is to [`bigger`], by its extension.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    /// A picture, opened as it is.
    Picture,
    /// A page, opened as it is, in the browser.
    Page,
    /// An SVG or a Mermaid diagram, drawn large first.
    Svg,
    Mermaid,
}

/// The kind of picture or drawing a file with `extension` is, if one.
pub fn bigger_kind(extension: &str) -> Option<Kind> {
    match extension {
        "png" | "jpg" | "jpeg" | "gif" | "webp" => Some(Kind::Picture),
        "html" | "htm" => Some(Kind::Page),
        "svg" => Some(Kind::Svg),
        "mmd" | "mermaid" => Some(Kind::Mermaid),
        _ => None,
    }
}

/// The long side of a drawing opened bigger, in pixels: larger than a
/// screen, so the app it opens in can zoom in on it.
const BIG: f32 = 2_400.0;

/// The file to open `path` bigger with, in the app the system opens it
/// in: a picture or a page as it is; an SVG or a Mermaid diagram drawn
/// as a large PNG, as it reads in the pane, on the terminal's own
/// background, kept beside the others Sonny draws.
pub fn bigger(path: &std::path::Path) -> Result<std::path::PathBuf, String> {
    let extension = (path.extension().and_then(|e| e.to_str()))
        .unwrap_or_default()
        .to_lowercase();
    let kind = bigger_kind(&extension).ok_or("not a picture or a drawing")?;
    if matches!(kind, Kind::Picture | Kind::Page) {
        return Ok(path.to_owned());
    }
    // Only a regular file, and only so much of it: a pipe could wait
    // forever for a writer.
    let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() || meta.len() > MOST_BYTES {
        return Err(format!("{} is not a drawing Sonny reads", path.display()));
    }
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let svg = match kind {
        Kind::Mermaid => crate::mermaid::svg(&text)?,
        _ => text,
    };
    let background = background();
    let out = {
        use std::hash::{Hash, Hasher};
        let dir = crate::html::pages_made()?;
        let mut hasher = std::hash::DefaultHasher::new();
        (&svg, background, "bigger").hash(&mut hasher);
        dir.join(format!("{:016x}.png", hasher.finish()))
    };
    if !out.is_file() {
        crate::cache::write_new(&out, large(&svg, background)?).map_err(|e| e.to_string())?;
    }
    Ok(out)
}

/// The terminal's background, as it said it, or white or near-black.
fn background() -> (u8, u8, u8) {
    match (crate::term::theme().background, crate::term::light()) {
        (Some(rgb), _) => rgb,
        (None, true) => (255, 255, 255),
        (None, false) => (24, 24, 24),
    }
}

/// `svg` as a PNG whose long side is [`BIG`], a margin around it, on
/// `background`.
fn large(svg: &str, (r, g, b): (u8, u8, u8)) -> Result<Vec<u8>, String> {
    let mut options = usvg::Options {
        fontdb: fonts(),
        ..usvg::Options::default()
    };
    options.font_family = "Helvetica".into();
    let tree = usvg::Tree::from_str(svg, &options).map_err(|e| e.to_string())?;
    let size = tree.size();
    let scale = BIG / size.width().max(size.height());
    let margin = BIG / 40.0;
    let (w, h) = (
        (size.width() * scale + 2.0 * margin).ceil() as u32,
        (size.height() * scale + 2.0 * margin).ceil() as u32,
    );
    let mut pixmap = tiny_skia::Pixmap::new(w, h).ok_or("image too large")?;
    pixmap.fill(tiny_skia::Color::from_rgba8(r, g, b, 255));
    let transform = tiny_skia::Transform::from_scale(scale, scale).post_translate(margin, margin);
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    encode_pixmap_png(pixmap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_svgs_text_draws_on_a_system_with_no_fonts() {
        // The family a diagram names, as mermaid's: on no system here.
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="40">
            <text x="10" y="30" font-family="trebuchet ms" font-size="20">Hello</text></svg>"#;
        let inked = |db: usvg::fontdb::Database| {
            let options = usvg::Options {
                fontdb: Arc::new(db),
                font_family: "Helvetica".into(),
                ..usvg::Options::default()
            };
            let tree = usvg::Tree::from_str(svg, &options).unwrap();
            let mut pixmap = tiny_skia::Pixmap::new(200, 40).unwrap();
            resvg::render(&tree, tiny_skia::Transform::default(), &mut pixmap.as_mut());
            pixmap.pixels().iter().filter(|p| p.alpha() > 0).count()
        };
        assert_eq!(inked(usvg::fontdb::Database::new()), 0);
        let mut db = usvg::fontdb::Database::new();
        with_fallback(&mut db);
        assert!(inked(db) > 100);
        // A system with a face for every family keeps its own.
        let mut db = usvg::fontdb::Database::new();
        with_fallback(&mut db);
        let faces = db.len();
        with_fallback(&mut db);
        assert_eq!(db.len(), faces);
    }

    #[test]
    fn a_drawing_opens_bigger_as_a_large_png_and_a_picture_as_itself() {
        let dir = std::env::temp_dir().join(format!("sonny-bigger-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let svg = dir.join("box.svg");
        std::fs::write(
            &svg,
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="160" height="80">
            <rect width="160" height="80" fill="orange"/></svg>"#,
        )
        .unwrap();
        let png = bigger(&svg).unwrap();
        let drawn = image::open(&png).unwrap();
        // The long side BIG, a margin of BIG/40 each side.
        assert_eq!((drawn.width(), drawn.height()), (2_520, 1_320));
        // A picture, or a page, is opened as it is.
        let picture = dir.join("shot.PNG");
        assert_eq!(bigger(&picture).unwrap(), picture);
        assert_eq!(bigger(&dir.join("a.html")).unwrap(), dir.join("a.html"));
        assert!(bigger(&dir.join("notes.md")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_picture_fits_the_pane_and_keeps_its_shape() {
        // 800×400 in a 60-column pane of 8×16 cells: as wide as it may be.
        assert_eq!(fit(800.0, 400.0, (8, 16), 60), (56, 14));
        // Small enough to show at its own size.
        assert_eq!(fit(80.0, 32.0, (8, 16), 60), (10, 2));
        // Tall ones stop at ROWS.
        let (cols, rows) = fit(100.0, 2000.0, (8, 16), 60);
        assert_eq!(rows, ROWS);
        assert!(cols < 10, "{cols}");
    }

    #[test]
    fn an_svg_renders_to_a_png_of_whole_cells() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="160" height="80">
            <rect width="160" height="80" fill="orange"/></svg>"#;
        let Drawn {
            png, cols, rows, ..
        } = render(svg, 80).unwrap();
        assert_eq!((cols, rows), (20, 5));
        assert!(png.starts_with(b"\x89PNG"));
        assert!(render("<svg", 80).is_err());
    }

    #[test]
    fn kitty_wire_pngs_use_compact_rgb_when_opaque_and_keep_alpha_when_needed() {
        // Textured multi-color opaque RGBA image that aligns exactly to whole
        // cells (320×160 at 8×16 cells, 2× scale -> 20×5 cells, no padding).
        let mut seed = 0x51a7_c3e1_u32;
        let opaque_rgba = image::RgbaImage::from_fn(320, 160, |x, y| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let grain = ((seed >> 24) & 0x1f) as u8;
            let r = ((x * 220 / 320) as u8).saturating_add(grain);
            let g = ((y * 220 / 160) as u8).saturating_add(grain / 2);
            let b = ((((x ^ y) * 3) & 0xdf) as u8).saturating_add(grain / 3);
            image::Rgba([r, g, b, 255])
        });
        let mut fast_rgba_png = Vec::new();
        image::DynamicImage::ImageRgba8(opaque_rgba.clone())
            .write_to(
                &mut std::io::Cursor::new(&mut fast_rgba_png),
                image::ImageFormat::Png,
            )
            .unwrap();
        let drawn = raster(&fast_rgba_png, 80, ROWS).unwrap();
        let decoded = image::load_from_memory(&drawn.png).unwrap();
        assert_eq!(decoded.color(), image::ColorType::Rgb8);
        assert_eq!((decoded.width(), decoded.height()), (320, 160));
        assert_eq!(decoded.into_rgba8(), opaque_rgba);
        assert!(
            drawn.png.len() < fast_rgba_png.len() * 85 / 100,
            "compact RGB PNG ({}) should be significantly smaller than default RGBA PNG ({})",
            drawn.png.len(),
            fast_rgba_png.len()
        );

        // Transparent image preserves every pixel + alpha identically while still compressing better.
        let mut seed = 0x51a7_c3e1_u32;
        let alpha_rgba = image::RgbaImage::from_fn(320, 160, |x, y| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let grain = ((seed >> 24) & 0x1f) as u8;
            let a = if x < 80 {
                0
            } else if x < 160 {
                128
            } else {
                255
            };
            image::Rgba([
                ((x * 220 / 320) as u8).saturating_add(grain),
                ((y * 220 / 160) as u8).saturating_add(grain / 2),
                ((((x ^ y) * 3) & 0xdf) as u8).saturating_add(grain / 3),
                a,
            ])
        });
        let mut fast_alpha_png = Vec::new();
        image::DynamicImage::ImageRgba8(alpha_rgba.clone())
            .write_to(
                &mut std::io::Cursor::new(&mut fast_alpha_png),
                image::ImageFormat::Png,
            )
            .unwrap();
        let drawn_alpha = raster(&fast_alpha_png, 80, ROWS).unwrap();
        let decoded_alpha = image::load_from_memory(&drawn_alpha.png).unwrap();
        assert_eq!(decoded_alpha.color(), image::ColorType::Rgba8);
        assert_eq!(decoded_alpha.into_rgba8(), alpha_rgba);
        assert!(
            drawn_alpha.png.len() < fast_alpha_png.len(),
            "Best+Adaptive RGBA PNG ({}) should be smaller than default RGBA PNG ({})",
            drawn_alpha.png.len(),
            fast_alpha_png.len()
        );
    }

    #[test]
    fn a_picture_file_is_drawn_no_larger_than_it_is_and_fits_the_pane() {
        let encoded = |w: u32, h: u32| {
            let mut png = Vec::new();
            image::DynamicImage::ImageRgba8(image::RgbaImage::new(w, h))
                .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
                .unwrap();
            png
        };
        // 8×16 cells, drawn at twice that: 160×80 pixels is 20×5 cells.
        let small = raster(&encoded(160, 80), 80, ROWS).unwrap();
        assert_eq!((small.cols, small.rows), (20, 5));
        let shot = image::load_from_memory(&small.png).unwrap();
        assert_eq!((shot.width(), shot.height()), (160, 80));
        // Rounded up to whole cells, it is padded, not stretched: 160×81
        // takes 20×6 cells, a canvas of 160×96 with the picture whole in it.
        let odd = raster(&encoded(160, 81), 80, ROWS).unwrap();
        assert_eq!((odd.cols, odd.rows), (20, 6));
        let shot = image::load_from_memory(&odd.png).unwrap();
        assert_eq!((shot.width(), shot.height()), (160, 96));
        // A wide one narrows to the pane, keeping its shape.
        let wide = raster(&encoded(4000, 1000), 60, ROWS).unwrap();
        assert_eq!((wide.cols, wide.rows), (56, 7));
        // A tall one stops at the rows it may take.
        let tall = raster(&encoded(100, 4000), 60, 40).unwrap();
        assert_eq!(tall.rows, 40);
        // A drawing shown on its own grows to the pane.
        assert_eq!(fit_in(80.0, 32.0, (8, 16), 60, ROWS, true), (56, 12));
        assert!(raster(b"not a picture", 60, ROWS).is_err());
    }

    #[test]
    fn a_linked_picture_opens_what_it_was_drawn_from() {
        let rows = placeholders(0x00FE_0102, 3, 2);
        let id = id(&rows[0].spans[1]).unwrap();
        assert_eq!(id, 0x00FE_0102);
        assert_eq!(source(id), None);
        SOURCES
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .insert(id, "file:///w/a.mmd".into());
        assert_eq!(source(id).as_deref(), Some("file:///w/a.mmd"));
        assert_eq!(super::id(&rows[0].spans[0]), None);
    }

    #[test]
    fn placeholder_rows_are_one_cell_per_column() {
        let rows = placeholders(0x0001_0203, 5, 2);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].width(), 2 + 5);
        assert_eq!(rows[1].spans[1].style.fg, Some(Color::Rgb(1, 2, 3)));
        assert!(
            rows[1].spans[1]
                .content
                .starts_with("\u{10EEEE}\u{030D}\u{0305}")
        );
    }
}
