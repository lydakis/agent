use agent_client::test_home::Scratch;
use std::path::PathBuf;

/// Bind the guard before opening the store. The entire fixture, including
/// SQLite's sidecars, the history index and migration backups, is private.
pub fn store_path() -> (Scratch, PathBuf) {
    let root = Scratch::new().unwrap();
    let path = root.path().join("state.sqlite");
    (root, path)
}
