//! A sandboxed command's own calls of its bot's declared tools: the
//! sessions the command's broker opened, each bound to the call or step
//! that launched the command, and the calls those sessions wait on.
//!
//! A command may make such a call only while it runs in its call's
//! foreground. Once it leaves (it moves to the background, ends, or is
//! stopped) or its session closes, what it still waits on is ended, so
//! no client keeps running work nobody waits for.

use agent_runtime::output::Output;
use agent_runtime::sandbox::Launch;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;

/// The command session waiting on a call it made.
pub struct Waiter {
    pub session: u64,
    pub output: Output,
    pub id: Value,
    pub launch: Arc<Launch>,
    /// A line on its way to the command: one at a time, so a command
    /// that stops reading holds one line of its call's, not as many as
    /// its client sends.
    pub sending: Arc<AtomicBool>,
}

/// A line's place on its way to the command it goes to, given back once
/// the command's session took it or refused it.
pub struct Sending(Arc<AtomicBool>);

impl Drop for Sending {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// A call a command made: its turn and its id.
pub type Key = (i64, String);

/// What a call's watch over its time says: look at its time again, or it
/// ran out unanswered.
pub enum Lapse {
    Check(Key),
    Due(Key),
}

pub struct Called {
    /// The sessions a command's broker opened, with what launched it.
    launched: HashMap<u64, Arc<Launch>>,
    /// The calls commands wait on.
    waiting: HashMap<Key, Waiter>,
    /// The last number a command's call was given: unique for the
    /// daemon's life, as a turn's calls are.
    next: u64,
    /// What the watches over calls' time say, for the run loop; the
    /// sender is kept here, so the channel never closes.
    lapses: mpsc::UnboundedSender<Lapse>,
    lapsed: mpsc::UnboundedReceiver<Lapse>,
}

impl Default for Called {
    fn default() -> Self {
        let (lapses, lapsed) = mpsc::unbounded_channel();
        Called {
            launched: HashMap::new(),
            waiting: HashMap::new(),
            next: 0,
            lapses,
            lapsed,
        }
    }
}

impl Called {
    /// Where a call's watch over its time says what it found.
    pub fn lapses(&self) -> mpsc::UnboundedSender<Lapse> {
        self.lapses.clone()
    }

    /// What a watch over a call's time found next.
    pub async fn lapsed(&mut self) -> Option<Lapse> {
        self.lapsed.recv().await
    }

    /// Whether a command still waits on `key`.
    pub fn waits(&self, key: &Key) -> bool {
        self.waiting.contains_key(key)
    }

    /// A session a command's broker opened for `launch`.
    pub fn open(&mut self, session: u64, launch: Arc<Launch>) {
        self.launched.insert(session, launch);
    }

    /// What launched the command on `session`, when a broker opened it.
    pub fn launch(&self, session: u64) -> Option<Arc<Launch>> {
        self.launched.get(&session).cloned()
    }

    /// The session closed: the calls it waited on, which nobody waits
    /// for now.
    pub fn close(&mut self, session: u64) -> Vec<(Key, Waiter)> {
        if self.launched.remove(&session).is_none() {
            return Vec::new();
        }
        let gone: Vec<Key> = (self.waiting.iter())
            .filter(|(_, waiter)| waiter.session == session)
            .map(|(key, _)| key.clone())
            .collect();
        gone.into_iter()
            .filter_map(|key| self.waiting.remove(&key).map(|waiter| (key, waiter)))
            .collect()
    }

    /// A new call's id: under the call or step that launched it.
    pub fn next_id(&mut self, launch: &Launch) -> String {
        self.next += 1;
        format!("{}/c{}", launch.call, self.next)
    }

    pub fn wait(&mut self, key: Key, waiter: Waiter) {
        self.waiting.insert(key, waiter);
    }

    pub fn take(&mut self, key: &Key) -> Option<Waiter> {
        self.waiting.remove(key)
    }

    /// The command of `turn`'s call or step `call` left the foreground:
    /// the calls it waits on.
    pub fn left(&mut self, turn: i64, call: &str) -> Vec<(Key, Waiter)> {
        let keys: Vec<Key> = (self.waiting.iter())
            .filter(|(_, waiter)| waiter.launch.turn == turn && waiter.launch.call == call)
            .map(|(key, _)| key.clone())
            .collect();
        keys.into_iter()
            .filter_map(|key| self.waiting.remove(&key).map(|waiter| (key, waiter)))
            .collect()
    }

    /// Where a line of a call goes: the output of the command waiting on
    /// it, and the line's place on its way there; `Err(())` while the line
    /// before it is still on its way, `None` when no command waits.
    pub fn output_of(&self, key: &Key) -> Option<Result<(Output, Sending), ()>> {
        let waiter = self.waiting.get(key)?;
        Some(match waiter.sending.swap(true, Ordering::AcqRel) {
            true => Err(()),
            false => Ok((waiter.output.clone(), Sending(waiter.sending.clone()))),
        })
    }

    /// How many calls commands wait on: for `stats`.
    #[allow(dead_code)]
    pub fn waiting(&self) -> usize {
        self.waiting.len()
    }
}
