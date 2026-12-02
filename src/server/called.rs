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
    /// Its call's number, which its time on the run loop's schedule goes
    /// by: given when it starts to wait.
    pub serial: u64,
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

/// What a look at a call's time found: `None` once it was answered or
/// ended, `Some(None)` while a step of it stops its clock, and otherwise
/// how long it may still wait.
pub type Left = Option<Option<u64>>;

pub struct Called {
    /// The sessions a command's broker opened, with what launched it.
    launched: HashMap<u64, Arc<Launch>>,
    /// The calls commands wait on.
    waiting: HashMap<Key, Waiter>,
    /// Each waiting call, by its number, and the last number given.
    serials: HashMap<u64, Key>,
    serial: u64,
    /// The last number a command's call was given: unique for the
    /// daemon's life, as a turn's calls are.
    next: u64,
    /// What looks at calls' time found, for the run loop; the sender is
    /// kept here, so the channel never closes.
    looks: mpsc::UnboundedSender<(Key, Left)>,
    looked: mpsc::UnboundedReceiver<(Key, Left)>,
}

impl Default for Called {
    fn default() -> Self {
        let (looks, looked) = mpsc::unbounded_channel();
        Called {
            launched: HashMap::new(),
            waiting: HashMap::new(),
            serials: HashMap::new(),
            serial: 0,
            next: 0,
            looks,
            looked,
        }
    }
}

impl Called {
    /// Where a look at a call's time says what it found.
    pub fn looks(&self) -> mpsc::UnboundedSender<(Key, Left)> {
        self.looks.clone()
    }

    /// What a look at a call's time found next.
    pub async fn looked(&mut self) -> Option<(Key, Left)> {
        self.looked.recv().await
    }

    /// The number of the call a command still waits on.
    pub fn serial(&self, key: &Key) -> Option<u64> {
        self.waiting.get(key).map(|waiter| waiter.serial)
    }

    /// The call a command still waits on, by its number.
    pub fn key(&self, serial: u64) -> Option<Key> {
        self.serials.get(&serial).cloned()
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
            .filter_map(|key| self.take(&key).map(|waiter| (key, waiter)))
            .collect()
    }

    /// A new call's id: under the call or step that launched it.
    pub fn next_id(&mut self, launch: &Launch) -> String {
        self.next += 1;
        format!("{}/c{}", launch.call, self.next)
    }

    /// `key`'s command waits on it now: its number.
    pub fn wait(&mut self, key: Key, mut waiter: Waiter) -> u64 {
        self.serial += 1;
        waiter.serial = self.serial;
        self.serials.insert(self.serial, key.clone());
        self.waiting.insert(key, waiter);
        self.serial
    }

    pub fn take(&mut self, key: &Key) -> Option<Waiter> {
        let waiter = self.waiting.remove(key)?;
        self.serials.remove(&waiter.serial);
        Some(waiter)
    }

    /// The command of `turn`'s call or step `call` left the foreground:
    /// the calls it waits on.
    pub fn left(&mut self, turn: i64, call: &str) -> Vec<(Key, Waiter)> {
        let keys: Vec<Key> = (self.waiting.iter())
            .filter(|(_, waiter)| waiter.launch.turn == turn && waiter.launch.call == call)
            .map(|(key, _)| key.clone())
            .collect();
        keys.into_iter()
            .filter_map(|key| self.take(&key).map(|waiter| (key, waiter)))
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
