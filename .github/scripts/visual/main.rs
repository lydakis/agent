#[tokio::test]
async fn visual_maintenance() {
    let mut picker = app(daemon_answering(|_| json!({})).await);
    picker.bot = "shop.lead".into();
    picker.workspace = "/w/shop".into();
    picker.project = Some("shop".into());
    let entries = json!([
        {"name":"shop.lead","workspace":"/w/shop"},
        {"name":"shop.fix","workspace":"/w/shop","running_turn":3},
        {"name":"shop.memory-cleanup-2","workspace":"/w/shop"},
        {"name":".memory-cleanup-2","workspace":"/","running_turn":2},
        {"name":".memory-cleanup-7","workspace":"/","closed_ms":1234},
        {"name":".reviewer.auto","workspace":"/"}
    ]);
    picker.agents = Some(switch::Picker::new(
        entries.as_array().unwrap(), |_| false, |_| None, "shop.lead",
        Some("shop"), "/w/shop", None, Default::default(),
    ));
    let mut terminal = Terminal::new(Shot(ratatui::backend::TestBackend::new(70, 12))).unwrap();
    picker.draw(&mut terminal).unwrap();
    crate::capture::save("picker", terminal.backend().0.buffer());

    let link = background::tests::visual_failure();
    let failed = link.strip_prefix(links::AGENT).unwrap();
    assert_eq!(failed, ".memory-cleanup-4");
    let client = daemon_answering(|r| {
        assert_eq!(r["op"], "inspect");
        assert_eq!(r["bot"], ".memory-cleanup-7");
        json!({"name":".memory-cleanup-7","closed_ms":1234})
    }).await;
    let mut switcher = app(client);
    switcher.input.set("/switch .memory-cleanup-7");
    switcher.submit().await;
    switcher.beside_done().await;
    let closed = switcher.switch_to.as_deref().unwrap();
    assert_eq!(closed, ".memory-cleanup-7");

    // Replay synthetic history for each actual target. No window is launched.
    for (name, target, words) in [
        ("linked", failed, "Reviewing changed memory entries."),
        ("closed", closed, "Checked the changes. No duplicate entries."),
    ] {
        let history = vec![(1, 1, json!({"role":"assistant","type":"message",
            "content":[{"type":"output_text", "text":words}]}))];
        let client = daemon_answering(move |r| history_read(&history, r).unwrap_or(json!({}))).await;
        let mut window = app(client);
        window.bot = target.into();
        window.width = 70;
        window.history().await;
        assert!(drawn(&mut window).iter().any(|row| row.contains(words)));
        let mut terminal = Terminal::new(Shot(ratatui::backend::TestBackend::new(70, 12))).unwrap();
        window.draw(&mut terminal).unwrap();
        crate::capture::save(name, terminal.backend().0.buffer());
    }
}
