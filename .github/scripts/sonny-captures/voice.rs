    #[tokio::test]
    async fn capture_voice_context() {
        crate::palette::dark();
        let client = daemon_with(json!({
            "3": {"role":"user","content":[{"type":"input_text","text":"Which tests passed?"}]},
            "4": {"role":"assistant","content":[{"type":"output_text","text":"All 40 tests passed."}]}
        })).await;
        let mut app = app(client);
        let (voice, mut hears, mut says) = mock_voice();
        app.voice = Some(voice);
        let mut terminal = Terminal::new(Shot(ratatui::backend::TestBackend::new(80, 14))).unwrap();
        let capture = |app: &mut App, terminal: &mut Terminal<Shot>, stem: &str, expected: &str| {
            app.draw(terminal).unwrap();
            let buf = terminal.backend().0.buffer();
            assert_eq!(buf.area, Rect::new(0, 0, 80, 14));
            let drawn = (0..buf.area.height)
                .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect::<String>())
                .collect::<Vec<_>>().join("\n");
            for text in ["Which tests passed?", "All 40 tests passed.", expected] {
                assert!(drawn.contains(text), "missing {text}: {drawn}");
            }
            crate::capture::save(stem, buf);
        };

        // Feed actual window events. Keep the last receipt on the helper
        // side while the window displays the typed exchange.
        app.daemon(turn_event("accepted", 7, json!({"node": 3}))).await;
        assert_eq!(told(&mut hears).await["type"], "typed");
        screen_context(&mut hears, "[typed] Which tests passed?").await;
        app.daemon(turn_event("message", 7, json!({"node": 4}))).await;
        let answer = told(&mut hears).await;
        assert_eq!(answer["type"], "screen");
        assert_eq!(answer["text"], "[agent] All 40 tests passed.");
        app.daemon(turn_event("turn_finished", 7, json!({"status":"completed"}))).await;
        assert!(app.voice.as_ref().unwrap().catching_up());
        capture(&mut app, &mut terminal, "voice", "voice catching up");

        // A fresh event arrives, but its backing message cannot be read.
        helper_says(&mut app, &mut says, &[
            json!({"type":"screen_ready","serial":answer["serial"]}),
            json!({"type":"state","state":"listening"}),
        ]).await;
        assert!(!app.voice.as_ref().unwrap().catching_up());
        app.heard(turn_event("message", 8, json!({"node": 5})), Read {
            short: true,
            ..Read::default()
        });
        capture(&mut app, &mut terminal, "voice-short", "voice context is incomplete");
    }
