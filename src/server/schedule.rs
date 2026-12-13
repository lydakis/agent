//! Admission for both model rounds and clients running steps. A class is
//! a request for a place, not permission: only an allowed plan can share.
//! The registry and store own the actual process and reader pools.
use agent_runtime::{
    output,
    store::Store,
    tools::{Agents, Prepared, ReadSource, Registry},
};

/// Bytes for queued step requests and replies. Bound a single wave too:
/// every admitted request may be holding a full frame when it completes.
pub(super) const STEP_BYTES: usize = 64 << 20;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Class {
    Read,
    History,
    Command,
    Exclusive,
    Control,
}

impl Class {
    pub(super) fn of(tool: &Prepared) -> Self {
        match tool {
            Prepared::Read {
                source: ReadSource::Path(_),
                ..
            } => Self::Read,
            Prepared::History { .. } => Self::History,
            Prepared::Shell {
                background: false, ..
            } => Self::Command,
            Prepared::Agents(Agents::Pause { .. }) => Self::Control,
            _ => Self::Exclusive,
        }
    }

    /// Conflicts are per call: a workspace change cannot race a command
    /// or file read; unrelated history and stop signals need neither.
    pub(super) fn lane(self) -> usize {
        match self {
            Self::History => 1,
            Self::Control => 2,
            _ => 0,
        }
    }

    pub(super) fn shared(self) -> bool {
        matches!(self, Self::Read | Self::Command | Self::History)
    }

    /// The most outstanding siblings per resource, not allocations. Even
    /// with no process ceiling queue no more than can return their frames.
    pub(super) fn width(self, store: &Store, registry: &Registry) -> usize {
        let frames = STEP_BYTES / output::MAX_EVENT;
        match self {
            Self::Command => registry.wide(frames),
            Self::History => store.read_width().min(frames),
            Self::Read => {
                static CPUS: std::sync::LazyLock<usize> =
                    std::sync::LazyLock::new(agent_runtime::store::default_readers);
                frames.min(*CPUS)
            }
            Self::Exclusive | Self::Control => 1,
        }
    }
}

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};
use tokio::sync::oneshot;

/// One scheduler per daemon. Every direct group and every submitting
/// client draws from the same three lines. No index for an idle bot.
#[derive(Clone, Default)]
pub(super) struct Admission(Arc<Mutex<[Line; 3]>>);

#[derive(Default)]
struct Line {
    owners: HashMap<Arc<str>, Owner>,
    /// One entry per ready owner, whatever its fan-out.
    ready: VecDeque<Arc<str>>,
    busy: usize,
    waiting: usize,
    serial: u64,
}

#[derive(Default)]
struct Owner {
    busy: usize,
    waiting: BTreeMap<u64, oneshot::Sender<()>>,
}

/// A reservation of admission headroom only. The registry owns process
/// slots, the store owns actual readers. On cancellation the same guard
/// removes a queued ticket or returns an already handed-off credit.
pub(super) struct Credit {
    admission: Admission,
    resource: usize,
    owner: Arc<str>,
    ticket: u64,
}

pub(super) struct Request {
    // Drop in this order: on cancellation silence the listener before
    // returning the ticket, which drops its sender under the line lock.
    waiting: Option<oneshot::Receiver<()>>,
    credit: Option<Credit>,
}

impl Future for Request {
    type Output = Credit;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Credit> {
        if let Some(waiting) = &mut self.waiting {
            std::task::ready!(Pin::new(waiting).poll(cx)).expect("queued request");
        }
        Poll::Ready(self.credit.take().expect("unclaimed credit"))
    }
}

impl Request {
    pub(super) fn immediate(&mut self) -> Option<Credit> {
        if let Some(grant) = self.waiting.as_mut() {
            grant.try_recv().ok()?;
            self.waiting = None;
        }
        self.credit.take()
    }

    pub(super) fn listen(&mut self, wake: &std::task::Waker) {
        let mut cx = Context::from_waker(wake);
        if let Some(grant) = self.waiting.as_mut()
            && Pin::new(grant).poll(&mut cx).is_pending()
        {
            return;
        }
        self.waiting = None;
        wake.wake_by_ref();
    }
}

impl Admission {
    /// Reading has a real shared ceiling. For commands only bound a
    /// single bot's share across its parents: actual admission remains
    /// with the registry, shared with background work and load holds.
    pub(super) fn request(&self, class: Class, bot: &str, width: usize) -> Request {
        debug_assert_ne!(width, 0);
        let resource = match class {
            Class::Read => 0,
            Class::History => 1,
            Class::Command => 2,
            _ => unreachable!("exclusive tools do not join a group"),
        };
        let mut lines = self.0.lock().unwrap();
        let line = &mut lines[resource];
        let id = line
            .owners
            .get_key_value(bot)
            .map_or_else(|| Arc::from(bot), |(name, _)| name.clone());
        let owner = line.owners.entry(id.clone()).or_default();
        let available = if class == Class::Command {
            owner.busy < width
        } else {
            line.busy < width
        };
        line.serial += 1;
        let ticket = line.serial;
        let waiting = if available {
            owner.busy += 1;
            line.busy += 1;
            None
        } else {
            let (tx, rx) = oneshot::channel();
            if owner.waiting.is_empty() && class != Class::Command {
                line.ready.push_back(id.clone());
            }
            owner.waiting.insert(ticket, tx);
            line.waiting += 1;
            Some(rx)
        };
        Request {
            credit: Some(Credit {
                admission: self.clone(),
                resource,
                owner: id,
                ticket,
            }),
            waiting,
        }
    }

    /// Busy and eligible-but-waiting per resource. No history walk.
    pub(super) fn counts(&self) -> [[usize; 2]; 3] {
        self.0
            .lock()
            .unwrap()
            .each_ref()
            .map(|line| [line.busy, line.waiting])
    }
}

impl Drop for Credit {
    fn drop(&mut self) {
        let mut lines = self.admission.0.lock().unwrap();
        let line = &mut lines[self.resource];
        let owner = line.owners.get_mut(&self.owner).expect("active owner");
        let cancelled = owner.waiting.remove(&self.ticket).is_some();
        if cancelled {
            line.waiting -= 1;
            if owner.waiting.is_empty() && self.resource != 2 {
                line.ready.retain(|name| name != &self.owner);
            }
        } else {
            line.busy -= 1;
            owner.busy -= 1;
        }
        let more = !owner.waiting.is_empty();
        if owner.busy == 0 && !more {
            line.owners.remove(&self.owner);
        }
        if cancelled {
            return;
        }
        let next = if self.resource == 2 {
            more.then(|| self.owner.clone())
        } else {
            line.ready.pop_front()
        };
        let Some(next) = next else {
            return;
        };
        let owner = line.owners.get_mut(&next).expect("ready owner");
        let (_, grant) = owner.waiting.pop_first().expect("queued ticket");
        if !owner.waiting.is_empty() && self.resource != 2 {
            line.ready.push_back(next);
        }
        owner.busy += 1;
        line.busy += 1;
        line.waiting -= 1;
        drop(lines);
        // A cancelled request drops its credit, even if this races it.
        let _ = grant.send(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_identified_resources_can_share() {
        assert_eq!(Class::of(&Prepared::Echo(String::new())), Class::Exclusive);
        assert_eq!(
            Class::of(&Prepared::Shell {
                command: "echo hi".into(),
                timeout_ms: None,
                background: true,
                workdir: None
            }),
            Class::Exclusive
        );
        assert_eq!(Class::Read.lane(), Class::Command.lane());
        assert_ne!(Class::History.lane(), Class::Command.lane());
        assert_ne!(Class::Control.lane(), Class::Exclusive.lane());
        assert!(!Class::Exclusive.shared());
    }
    #[tokio::test]
    async fn one_owner_cannot_take_every_returned_reader_and_cancellation_costs_no_slot() {
        let admission = Admission::default();
        let read = |owner: &str| admission.request(Class::History, owner, 2);
        let a = read("a").await;
        let b = read("a").await;
        let mut c = read("a");
        let mut d = read("a");
        let mut side = read("side");
        let pending = |request: &mut Request| {
            Pin::new(request)
                .poll(&mut Context::from_waker(std::task::Waker::noop()))
                .is_pending()
        };
        assert!(pending(&mut c));
        assert!(pending(&mut d));
        assert!(pending(&mut side));
        drop(a);
        let c = c.await;
        drop(b);
        assert!(pending(&mut d));
        let side = side.await;
        drop(d);
        drop((side, c));
        assert_eq!(admission.counts()[1], [0, 0]);
    }

    #[tokio::test]
    async fn waiting_for_a_command_share_never_blocks_a_reader_or_another_owner() {
        let admission = Admission::default();
        let issue = |owner: &str| admission.request(Class::Command, owner, 1);
        let first = issue("a").await;
        let waiting = issue("a");
        let other = issue("b").await;
        let read = admission.request(Class::Read, "a", 1).await;
        // The client goes away between a credit being granted and polled.
        drop(first);
        drop(waiting);
        let next = issue("a").await;
        drop((other, read, next));
        assert_eq!(admission.counts(), [[0, 0]; 3]);
    }
}
