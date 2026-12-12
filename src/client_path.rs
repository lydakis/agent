//! Store and socket selection for CLI commands.
use agent_runtime::{Error, Result};
use std::path::{Path, PathBuf};

pub fn default_socket(store: &Path) -> Result<PathBuf> {
    agent_client::socket::default_socket(store).map_err(|error| match error.detail {
        Some(detail) => Error::with(&error.code, detail),
        None => Error::new(&error.code),
    })
}

pub struct Paths {
    pub store: PathBuf,
    pub socket: PathBuf,
    pub home_store: Option<PathBuf>,
}

/// An explicit store overrides the inherited socket. An explicit socket always wins.
pub fn resolve(store: Option<PathBuf>, socket: Option<PathBuf>) -> Result<Paths> {
    let explicit_store = store.is_some();
    let home_store = std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(".agent").join("state.sqlite"));
    let store = match store.or_else(|| std::env::var_os("AGENT_STORE").map(PathBuf::from)) {
        Some(store) => store,
        None => home_store
            .clone()
            .ok_or(Error::with("usage", "set --store, AGENT_STORE, or HOME"))?,
    };
    let socket = match socket.or_else(|| {
        if explicit_store {
            None
        } else {
            std::env::var_os("AGENT_SOCKET").map(PathBuf::from)
        }
    }) {
        Some(socket) => socket,
        None => default_socket(&store)?,
    };
    Ok(Paths {
        store,
        socket,
        home_store,
    })
}
