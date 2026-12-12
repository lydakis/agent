// One pixel key and two callers, using the real missing-file fallback.
#[test]
fn visual_descriptions() {
    let key = 0xD1A6_0042;
    let go = gated(key, None);
    let ask = |name: &str| {
        placeholder(
            key,
            "the picture",
            Redraw::File {
                path: PathBuf::new(),
                width: 60,
                alt: name.into(),
                src: "missing.png".into(),
            },
        )
    };
    let mut rows = ask("front");
    rows.extend(ask("back"));
    assert!(!fill(&mut rows));
    crate::capture::rows("waiting", rows.clone(), 32);
    go.send(()).unwrap();
    until(|| ready(&rows[0]).is_some());
    assert!(fill(&mut rows));
    crate::capture::rows("landed", rows, 32);
}
