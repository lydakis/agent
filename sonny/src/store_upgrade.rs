//! The upgrade a daemon makes of its store as it starts, which stops it
//! for as long as it takes: how far it has come, as the daemon tells
//! whoever waits on it, shown where the person waits. One that would take
//! long is asked about before Sonny switches to the release that makes it.
use crate::picker::{self, Ask, Picked, Row};
use crate::transcript::elapsed;
use agent_client::{Client, Events};
use serde_json::Value;
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

/// An upgrade under way: since when, and its percentage while the daemon
/// can tell one.
#[derive(Clone, Copy)]
pub struct Upgrade {
    pub since: Instant,
    percent: Option<u64>,
}

impl Upgrade {
    /// The `upgrade` of a daemon's `starting` line.
    fn of(told: &Value) -> Upgrade {
        let ms = told["elapsed_ms"].as_u64().unwrap_or(0);
        let now = Instant::now();
        Upgrade {
            since: now.checked_sub(Duration::from_millis(ms)).unwrap_or(now),
            percent: told["percent"].as_u64(),
        }
    }

    pub fn said(&self) -> String {
        match self.percent {
            Some(percent) => format!("Upgrading the store · {percent}%"),
            None => "Upgrading the store".to_owned(),
        }
    }
}

/// The upgrade this process waits on, as last told.
static NOW: Mutex<Option<Upgrade>> = Mutex::new(None);

/// The daemon told `upgrade`, as [`Client::connect_told`] hears it.
pub fn told(upgrade: &Value) {
    set(Some(Upgrade::of(upgrade)));
}

/// Kept through a wait on the daemon, however it ends: past it, no
/// upgrade is waited on.
pub struct Waited;

impl Drop for Waited {
    fn drop(&mut self) {
        set(None);
    }
}

/// [`Client::connect`], telling of the upgrade it waits on meanwhile.
pub async fn connect(socket: &Path) -> agent_client::Result<(Arc<Client>, Events)> {
    let _waited = Waited;
    Client::connect_told(socket, &told).await
}

fn set(upgrade: Option<Upgrade>) {
    *NOW.lock().unwrap_or_else(PoisonError::into_inner) = upgrade;
}

pub fn now() -> Option<Upgrade> {
    *NOW.lock().unwrap_or_else(PoisonError::into_inner)
}

/// While kept, a terminal with no window on it yet shows the upgrade
/// waited on in a line of its own, written over as it goes and taken off
/// once it ends.
pub struct Line(Option<Arc<Mutex<bool>>>);

impl Line {
    pub fn new() -> Line {
        if !std::io::stderr().is_terminal() {
            return Line(None);
        }
        // Whether the line is on the terminal.
        let shown = Arc::new(Mutex::new(false));
        let kept = Arc::downgrade(&shown);
        std::thread::spawn(move || {
            while draw(&kept) {
                std::thread::sleep(Duration::from_secs(1));
            }
        });
        Line(Some(shown))
    }
}

/// The line as it is now; false once it is no longer kept.
fn draw(kept: &Weak<Mutex<bool>>) -> bool {
    let Some(shown) = kept.upgrade() else {
        return false;
    };
    let mut shown = shown.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(upgrade) = now() {
        let time = elapsed(upgrade.since.elapsed().as_secs());
        let _ = write!(std::io::stderr(), "\r\x1b[K{} ({time})", upgrade.said());
        *shown = true;
    }
    true
}

impl Drop for Line {
    fn drop(&mut self) {
        let Some(shown) = self.0.take() else { return };
        if *shown.lock().unwrap_or_else(PoisonError::into_inner) {
            let _ = write!(std::io::stderr(), "\r\x1b[K");
        }
    }
}

// ---- before a switch ----

/// An upgrade shorter than this is not worth a question.
const LONG: Duration = Duration::from_secs(60);

/// About how long the daemon of the release `agent` is of would take to
/// upgrade `store`, where that is long. None too where it cannot tell, as
/// with no store yet: a switch then goes on as it would.
pub fn long(agent: &Path, store: &Path) -> Option<Duration> {
    let out = agent_client::process::output(
        std::process::Command::new(agent)
            .args(["store", "upgrade", "--dry-run", "--store"])
            .arg(store)
            .stdin(std::process::Stdio::null()),
    )
    .ok()?;
    let told: Value = serde_json::from_slice(&out.stdout).ok()?;
    let takes = Duration::from_millis(told["estimate_ms"].as_u64()?);
    (takes >= LONG).then_some(takes)
}

/// `about 45 min`, `about 2 h 10 min`.
pub fn about(takes: Duration) -> String {
    match (takes.as_secs() + 30) / 60 {
        minutes @ ..60 => format!("about {minutes} min"),
        minutes => format!("about {} h {} min", minutes / 60, minutes % 60),
    }
}

/// Asks whether to switch from `current` to `version` now, its upgrade of
/// the store taking `takes`.
pub fn agreed(version: &str, current: &str, takes: Duration) -> Result<bool, String> {
    let title = format!("Sonny {version} has to upgrade the store: {}", about(takes));
    let asked = Ask {
        esc: "not now".into(),
        ..Ask::new(&title).back()
    };
    let rows = [
        Row::new("Upgrade now", "every agent stops until it is done"),
        Row::new(
            "Not now",
            format!("stay on {current}; sonny upgrade asks again"),
        ),
    ];
    Ok(picker::ask(&asked, &rows)? == Picked::Row(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn how_long_reads_in_minutes_then_hours() {
        let said = |seconds| about(Duration::from_secs(seconds));
        assert_eq!(said(60), "about 1 min");
        assert_eq!(said(44 * 60 + 40), "about 45 min");
        assert_eq!(said(130 * 60), "about 2 h 10 min");
    }

    /// What a waiting window says comes from the daemon's `starting`
    /// lines, its time the daemon's. The process's own [`NOW`] is left
    /// alone: other tests draw the window beside this one.
    #[tokio::test]
    async fn an_upgrade_is_told_as_the_daemon_tells_it() {
        use tokio::io::AsyncWriteExt;
        let dir = std::env::temp_dir().join(format!("sonny-upgrade-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("s");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let heard = Mutex::new(Vec::new());
        let told = |upgrade: &Value| heard.lock().unwrap().push(Upgrade::of(upgrade));
        let daemon = async {
            let (mut daemon, _) = listener.accept().await.unwrap();
            for line in [
                json!({"event": "starting"}),
                json!({"event": "starting", "upgrade": {"from": 1, "to": 2, "elapsed_ms": 5000}}),
                json!({"event": "starting",
                    "upgrade": {"from": 1, "to": 2, "elapsed_ms": 65000, "percent": 37}}),
                json!({"event": "ready", "protocol": agent_client::PROTOCOL}),
            ] {
                let line = format!("{line}\n");
                daemon.write_all(line.as_bytes()).await.unwrap();
            }
            daemon
        };
        let (connected, _daemon) = tokio::join!(Client::connect_told(&socket, &told), daemon);
        connected.unwrap();
        let heard = heard.into_inner().unwrap();
        let said: Vec<String> = heard.iter().map(Upgrade::said).collect();
        assert_eq!(said, ["Upgrading the store", "Upgrading the store · 37%"]);
        assert!(heard[1].since.elapsed() >= Duration::from_secs(65));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
