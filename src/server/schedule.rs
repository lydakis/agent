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
        let mut c = Box::pin(read("a"));
        let mut d = Box::pin(read("a"));
        let mut side = Box::pin(read("side"));
        assert!(futures_util::poll!(&mut c).is_pending());
        assert!(futures_util::poll!(&mut d).is_pending());
        assert!(futures_util::poll!(&mut side).is_pending());
        drop(a);
        let c = c.await;
        drop(b);
        assert!(futures_util::poll!(&mut d).is_pending());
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
