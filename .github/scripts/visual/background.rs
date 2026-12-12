// Adapt the cleanup page fixture, not the scheduler or the service manager.
pub(crate) fn visual_failure() -> String {
    let ago = now_ms() - 3_600_000;
    let row = json!({"when": "cron 30 3 * * *", "model": "openai/gpt-6.2", "effort": null,
        "looked": {"found": "changed", "at_ms": ago}, "running": null,
        "last": {"n": 4, "bot": ".memory-cleanup-4", "ended": "failed: provider_failed: login expired",
            "ended_ms": ago}});
    let mut view = view_of(std::env::temp_dir(), vec![cleanup_item(&row)]);
    view.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), 0..usize::MAX);
    crate::capture::rows("failure", view.page_lines(70).0, 70);
    view.click("link/0").unwrap()
}
