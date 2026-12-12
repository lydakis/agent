use super::*;
use ratatui::crossterm::event::{KeyEvent, KeyModifiers};
use serde_json::json;

const LAPTOP: &str = "123456789abcdef0123456789abcdef0";
const OTHER: &str = "123456789abcdef0123456789abcdef1";

fn linked(dir: &Path, id: &str) -> String {
    let file = dir.join("travel.json");
    let mut offered = json!({"id": id, "voice": true});
    let pin = pair(&mut offered, std::fs::read_to_string(&file).ok().as_deref()).unwrap();
    std::fs::write(file, offered.to_string()).unwrap();
    // A new session only counts as up after its socket has heard from the peer.
    std::fs::write(dir.join("travel.sock"), "").unwrap();
    std::fs::write(dir.join("travel.seen"), super::super::now_ms().to_string()).unwrap();
    pin
}

fn folder() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("sonny-destination-{}", super::super::nonce()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn saved_link_follows_reconnect_not_replacement_forget_or_another_window() {
    let dir = folder();
    let pin = linked(&dir, LAPTOP);
    let state = dir.join("state");
    let peers = Options::read(&state, &dir).unwrap();
    assert_eq!(peers.links.len(), 1);
    assert!(peers.saved.is_none());
    let book = peers.links[0].clone();
    peers.save(&state, &dir, Some(&book)).unwrap();
    assert!(peers.save(&state, &dir, Some(&Route::Local)).is_err());
    let current = Options::read(&state, &dir).unwrap();
    assert_eq!(current.resolve().unwrap(), Some(book.clone()));
    assert_eq!(pin, linked(&dir, LAPTOP));
    std::fs::write(dir.join("travel.seen"), "0").unwrap();
    assert!(Options::read(&state, &dir).unwrap().resolve().is_err());
    std::fs::remove_file(dir.join("travel.sock")).unwrap();
    assert!(Options::read(&state, &dir).unwrap().resolve().is_err());
    assert_eq!(pin, linked(&dir, LAPTOP));
    assert_ne!(pin, linked(&dir, OTHER));
    assert!(Options::read(&state, &dir).unwrap().resolve().is_err());
    assert!(current.save(&state, &dir, Some(&book)).is_err());
    std::fs::remove_file(dir.join("travel.json")).unwrap();
    assert_ne!(pin, linked(&dir, LAPTOP));
    assert!(Options::read(&state, &dir).unwrap().resolve().is_err());
    current.save(&state, &dir, None).unwrap();
    assert!(
        Options::read(&state, &dir)
            .unwrap()
            .resolve()
            .unwrap()
            .is_none()
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn only_a_matching_live_session_converts_a_pinned_call_into_capture() {
    for actual in [None, Some(OTHER), Some(LAPTOP)] {
        let mut call = json!({"tool":BOUND,"payload":{"pin":LAPTOP,"speaker":"earbuds"}});
        assert_eq!(verify(&mut call, actual).is_ok(), actual == Some(LAPTOP));
        if actual == Some(LAPTOP) {
            assert_eq!(
                call,
                json!({"tool":"voice","payload":{"speaker":"earbuds"}})
            );
        } else {
            assert_ne!(call["tool"], "voice");
        }
    }
    let mut missing = json!({"tool":BOUND,"payload":{}});
    assert!(verify(&mut missing, None).is_err());
    let mut bare = json!({"tool":"voice","payload":{}});
    assert!(verify(&mut bare, None).is_ok());
    for mut offer in [
        json!({"id":LAPTOP,"voice":false}),
        json!({"voice":true}),
        json!({"id":"bogus","voice":true,"voice_pair":LAPTOP}),
    ] {
        assert!(pair(&mut offer, None).is_none());
        assert!(offer.get("voice_pair").is_none());
    }
}

#[test]
fn picker_is_only_for_direct_rex_not_ssh_nested_or_partial_signals() {
    let get = |k: &str| match k {
        "TERM_PROGRAM" => Some("rex".into()),
        "REX_BLOCK" => Some("block:one".into()),
        _ => None,
    };
    assert!(direct(false, &get));
    assert!(!direct(true, &get));
    for key in ["TMUX", "STY", "ZELLIJ", "HERDR_PANE_ID", "CMUX_SURFACE_ID"] {
        assert!(!direct(false, &|k| if k == key {
            Some("x".into())
        } else {
            get(k)
        }));
    }
    for key in ["TERM_PROGRAM", "REX_BLOCK"] {
        assert!(!direct(false, &|k| if k == key { None } else { get(k) }));
    }
}

#[test]
fn no_peers_still_needs_a_deliberate_local_pick_and_config_can_clear() {
    let dir = folder();
    let state = dir.join("state");
    let opts = Options::read(&state, &dir).unwrap();
    let mut picker = Picker::new(opts.clone(), true, "desk");
    let press = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
    assert_eq!(picker.event(&press(KeyCode::Enter)), list::Act::Stay);
    assert_eq!(picker.event(&press(KeyCode::Esc)), list::Act::Close);
    assert!(!state.exists());
    picker.rows(35, 4);
    assert_eq!(picker.event(&press(KeyCode::Enter)), list::Act::Stay);
    let rows = picker.rows(35, 10);
    assert!(rows.iter().all(|row| row.width() <= 35));
    assert!(
        rows.iter()
            .map(Line::to_string)
            .collect::<String>()
            .contains("remotely.")
    );
    assert_eq!(picker.event(&press(KeyCode::Enter)), list::Act::Take(0));
    opts.save(&state, &dir, Some(&Route::Local)).unwrap();
    let picked = Options::read(&state, &dir).unwrap();
    assert_eq!(picked.resolve().unwrap(), Some(Route::Local));
    let mut settings = Picker::new(picked, false, "desk");
    settings.rows(80, 10);
    settings.event(&press(KeyCode::Down));
    // A queued Enter before the new selection has been drawn cannot take it.
    assert_eq!(settings.event(&press(KeyCode::Enter)), list::Act::Stay);
    settings.rows(80, 10);
    assert_eq!(settings.event(&press(KeyCode::Enter)), list::Act::Take(1));
    assert!(settings.choices[1].is_none());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn only_voice_can_start_after_a_selection_returns() {
    for start in [false, true] {
        let (tx, rx) = oneshot::channel();
        let mut selection = Selection {
            start,
            step: Step::Reading(rx),
        };
        assert!(matches!(selection.poll(), Action::Wait));
        assert!(tx.send(Ok(Read::Done(Some(Route::Local)))).is_ok());
        match selection.poll() {
            Action::Start(Route::Local) => assert!(start),
            Action::Notice(_) => assert!(!start),
            _ => panic!("no saved destination"),
        }
    }
}

#[test]
fn no_selection_of_a_duplicate_missing_or_unreadable_link() {
    let dir = folder();
    let state = dir.join("state");
    linked(&dir, LAPTOP);
    assert_eq!(Options::read(&state, &dir).unwrap().links.len(), 1);
    std::fs::copy(dir.join("travel.json"), dir.join("double.json")).unwrap();
    assert!(Options::read(&state, &dir).unwrap().links.is_empty());
    std::fs::create_dir(&state).unwrap();
    std::fs::write(state.join("destination"), "corrupt").unwrap();
    assert!(Options::read(&state, &dir).is_err());
    std::fs::remove_dir_all(dir).unwrap();
}
