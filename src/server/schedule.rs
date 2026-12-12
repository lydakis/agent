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
}
