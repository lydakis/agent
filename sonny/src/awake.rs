//! A Mac that lends its browser, desktop, mic or shell over a link kept
//! awake while it runs a call of the host's agents, as Codex's "Prevent
//! sleep while running" keeps it while a turn runs: the agents' work is not
//! the person's, so the Mac would otherwise idle-sleep under a call and cut
//! it. Taken as the first lent call starts and let go as the last ends.
//! `[sonny] prevent_idle_sleep = false` turns it off. Elsewhere nothing is
//! held.
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(target_os = "macos")]
use crate::mac::Awake as Assertion;

/// No assertion off a Mac: the count is kept all the same.
#[cfg(not(target_os = "macos"))]
struct Assertion;

#[cfg(not(target_os = "macos"))]
impl Assertion {
    fn new(_: &str) -> Option<Self> {
        Some(Self)
    }
}

/// Its reason, in `pmset -g assertions`.
const NAME: &str = "Sonny is running a call lent over a link";

static ON: AtomicBool = AtomicBool::new(true);
static LENT: Calls = Calls::new();

/// `[sonny] prevent_idle_sleep`, as the link keeper last read it: read as
/// a call starts.
pub fn set(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

/// Held for as long as a lent call runs.
pub fn hold() -> Held<'static> {
    LENT.hold(ON.load(Ordering::Relaxed))
}

/// The lent calls running, and the assertion while any is.
struct Calls(Mutex<(usize, Option<Assertion>)>);

impl Calls {
    const fn new() -> Self {
        Self(Mutex::new((0, None)))
    }

    fn hold(&self, on: bool) -> Held<'_> {
        let mut held = self.0.lock().unwrap_or_else(|e| e.into_inner());
        held.0 += 1;
        if on && held.1.is_none() {
            held.1 = Assertion::new(NAME);
        }
        Held(self)
    }

    #[cfg(test)]
    fn awake(&self) -> bool {
        self.0.lock().unwrap().1.is_some()
    }
}

pub struct Held<'a>(&'a Calls);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let mut held = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
        held.0 -= 1;
        if held.0 == 0 {
            held.1 = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_from_the_first_call_until_the_last_ends() {
        let calls = Calls::new();
        assert!(!calls.awake());
        let first = calls.hold(true);
        assert!(calls.awake());
        let second = calls.hold(true);
        drop(first);
        assert!(calls.awake(), "a call still runs");
        drop(second);
        assert!(!calls.awake());
        // Taken again by the next call.
        let again = calls.hold(true);
        assert!(calls.awake());
        drop(again);
        assert!(!calls.awake());
    }

    #[test]
    fn off_holds_nothing_and_a_call_after_turning_it_on_does() {
        let calls = Calls::new();
        let off = calls.hold(false);
        assert!(!calls.awake());
        let on = calls.hold(true);
        assert!(calls.awake());
        drop(on);
        assert!(calls.awake(), "held until the last call ends");
        drop(off);
        assert!(!calls.awake());
    }

    /// The assertion as macOS lists it, gone once let go.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_mac_lists_the_assertion_while_it_is_held() {
        let listed = |name: &str| {
            let out = std::process::Command::new("pmset")
                .args(["-g", "assertions"])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).contains(name)
        };
        let name = format!("Sonny awake test {}", std::process::id());
        let held = Assertion::new(&name).expect("IOKit takes the assertion");
        assert!(listed(&name));
        drop(held);
        assert!(!listed(&name));
    }
}
