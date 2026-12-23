//! Sonny's own folder, `sonny` in the agent's home: what Sonny keeps for
//! itself, such as its picks, pages, records and upgrade notes. Every
//! path to it goes through here.
use std::path::{Path, PathBuf};

/// Sonny's folder; none when the agent's home can't be named.
pub fn folder() -> Option<PathBuf> {
    agent_client::config::home().map(|home| home.join("sonny"))
}

/// [`folder`] for a person whose `$HOME` is `home`.
pub fn folder_in(home: &Path) -> PathBuf {
    agent_client::config::home_in(home).join("sonny")
}
