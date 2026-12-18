    #[tokio::test]
    async fn capture_1882() {
        crate::palette::dark();
        let (mut app, _tell, _sent) = status_answering().await;
        let mut term = Terminal::new(Shot(ratatui::backend::TestBackend::new(60, 10))).unwrap();
        app.watch.as_mut().unwrap().machine.push(status::Alert {
            said: "workspace disk low".into(),
            detail: "9 GiB free".into(),
            opens: None,
        });
        app.key(pressed(KeyCode::Up)).await;
        app.list_questions();
        draw_status(&mut app, &mut term);
        assert!(drawn_at(&term, "Machine").is_some());
        assert!(drawn_at(&term, "workspace disk low").is_none());
        crate::capture::save("machine-folded", term.backend().0.buffer());
        app.key(pressed(KeyCode::Right)).await;
        draw_status(&mut app, &mut term);
        assert!(drawn_at(&term, "Machine").is_some());
        assert!(drawn_at(&term, "workspace disk low").is_some());
        assert!(drawn_at(&term, "9 GiB free").is_some());
        crate::capture::save("machine", term.backend().0.buffer());
    }
