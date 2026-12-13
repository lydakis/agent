
/// Synthetic frames from the same lookup and held Esc path as the regression test.
#[tokio::test]
async fn capture_1878_switch() {
    crate::palette::dark();
    let (client, _events, _tell, asked, socket) =
        held_daemon(Duration::ZERO, kept("I counted 12 votes."), json!([])).await;
    let mut source = window(client, socket);
    source.bot = "alpha.lead".into();
    source.recipient = switch_draft::Identity::new(source.client.identity(), Some(11));
    source.model = "demo/small".into();
    source.width = 34;
    source
        .draw_nodes(&[1, 2], &HashMap::new(), false, Vec::new(), None)
        .await;
    source.flush();
    source.input.set("Check the totals.");
    let frames = Arc::new(Mutex::new(Vec::new()));
    let mut terminal = Terminal::new(Probe {
        first_draw: None,
        screen: ratatui::backend::TestBackend::new(34, 16),
        frames: frames.clone(),
    })
    .unwrap();
    source.draw(&mut terminal).unwrap();
    source.begin_lookup("beta.lead".into());
    source
        .key(Event::Paste("Review the notes.\nCheck the date.\nKeep both versions.".into()))
        .await;
    source.key(key(KeyCode::Enter)).await;
    source.draw(&mut terminal).unwrap();
    let held = screen_now(&frames);
    for words in ["beta.lead", "not sent", "Review the notes.", "Keep both versions."] {
        assert!(held.contains(words), "{held}");
    }
    assert!(!held.contains("Check the totals."), "{held}");
    let at = terminal.backend_mut().get_cursor_position().unwrap();
    assert!(held.lines().nth(usize::from(at.y)).unwrap().contains("Keep both versions."));
    crate::capture::save("switch", terminal.backend().screen.buffer());

    source.next_id = Some(22);
    let mut drafts = switch_draft::Drafts::leaving(&mut source, "beta.lead");
    let (send, keys) = tokio::sync::mpsc::unbounded_channel();
    send.send(key(KeyCode::Esc)).unwrap();
    let mut paint = |opening: &switch_draft::Opening| {
        opening.paint(terminal.backend_mut()).unwrap();
        Ok(())
    };
    assert!(
        drafts
            .during(async { Ok(()) }, keys, &mut paint, || {})
            .await
            .unwrap()
            .is_none()
    );
    let (_keep, keys) = tokio::sync::mpsc::unbounded_channel();
    let _ = drafts
        .during(async { Ok(()) }, keys, paint, || {})
        .await
        .unwrap()
        .unwrap();
    let back = screen_now(&frames);
    assert!(back.contains("alpha.lead") && back.contains("Check the totals."), "{back}");
    for words in ["beta.lead", "Review the notes.", "Check the date.", "Keep both versions."] {
        assert!(!back.contains(words), "{back}");
    }
    assert!(asked.lock().unwrap().iter().all(|(_, q)| !matches!(
        q["op"].as_str(),
        Some("submit" | "steer" | "approve" | "answer")
    )));
    let at = terminal.backend_mut().get_cursor_position().unwrap();
    assert!(back.lines().nth(usize::from(at.y)).unwrap().contains("Check the totals."));
    crate::capture::save("switch-back", terminal.backend().screen.buffer());
}
