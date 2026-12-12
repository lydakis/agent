// Same size and events as the exact-fit regression, including on its parent.
#[test]
fn visual_exact_fit() {
    let tall = Rect::new(0, 0, 20, 8);
    let short = Rect::new(0, 0, 20, 5);
    let reading = || {
        let mut screen = Screen::default();
        screen.push_marked(rows(0..8), vec![(7, Mark::Tag(Tag::Live(1)))]);
        drawn(&mut screen, Rect::new(0, 0, 20, 4));
        screen.live_below(false, 5);
        screen.page(true);
        let hidden = screen.reading();
        let buf = drawn(&mut screen, tall);
        screen.live_below(hidden, 0);
        assert!(screen.reading() && screen.back() == 0);
        (screen, buf)
    };
    let (mut live, buf) = reading();
    crate::capture::save("reading", &buf);
    assert!(live.replace_tagged(Tag::Live(1), rows(7..11), Vec::new()));
    crate::capture::save("growth", &drawn(&mut live, tall));
    live.page(false);
    crate::capture::save("down", &drawn(&mut live, tall));

    let (mut resized, _) = reading();
    crate::capture::save("shrink", &drawn(&mut resized, short));
    drawn(&mut resized, tall);
    resized.latest();
    crate::capture::save("latest", &drawn(&mut resized, short));
}
