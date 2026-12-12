// Test-only adapter: read the cells the application actually drew.
use ratatui::{buffer::Buffer, layout::Rect, style::Modifier, text::Line};

pub fn save(name: &str, buf: &Buffer) {
    assert!(std::env::var("REVISION").unwrap().starts_with(env!("SONNY_COMMIT")));
    let rows: Vec<Vec<_>> = (0..buf.area.height)
        .map(|y| {
            (0..buf.area.width)
                .map(|x| {
                    let c = &buf[(x, y)];
                    let has = |m| c.modifier.contains(m);
                    serde_json::json!([
                        c.symbol(), format!("{:?}", c.fg), format!("{:?}", c.bg),
                        has(Modifier::BOLD), has(Modifier::DIM), has(Modifier::UNDERLINED),
                        has(Modifier::REVERSED), has(Modifier::ITALIC)
                    ])
                })
                .collect()
        })
        .collect();
    let bytes = serde_json::to_vec(&rows).unwrap();
    std::fs::write(format!("{name}.json"), bytes).unwrap();
}

pub fn rows(name: &str, lines: Vec<Line<'static>>, width: u16) {
    let area = Rect::new(0, 0, width, lines.len().try_into().unwrap());
    let mut buf = Buffer::empty(area);
    let mut screen = crate::screen::Screen::default();
    screen.push(lines);
    screen.render(area, &mut buf, |_| None);
    save(name, &buf);
}
