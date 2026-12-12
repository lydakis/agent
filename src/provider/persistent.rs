//! What persistent mode tells the model, as Codex runs GPT-6.3 Astra at its
//! `persistent` effort (openai/codex 2c8b08b): the model's own instructions
//! where the mode starts and a notice where it stops
//! (core/src/context/world_state/persistent_mode.rs), each persistent
//! turn's budget with its deadline, renewed after twelve hours
//! (persistent_turn_budget), and the time before each call
//! (core/src/context/current_time_reminder.rs). The words are Codex's
//! catalog's for the model (models-manager/models.json), verbatim; each
//! goes as a developer message.

/// The mode's instructions, sent where it starts.
const INSTRUCTIONS: &str = include_str!("persistent/instructions.md");
/// Sent where the mode stops.
const REMOVED: &str = "The previously provided persistent-mode instructions no longer apply.";
/// Each persistent turn's budget, with its deadline after it.
const BUDGET: &str = include_str!("persistent/budget.md");
/// Sent where the mode stops, for the budget the turn before it had.
const BUDGET_ENDED: &str = "The previous reasoning budget and deadline no longer apply.";
/// A budget runs this long from its start.
const BUDGET_MS: i64 = 86_400_000;
/// A call this long or more after its budget's start gives a fresh one.
const RENEWAL_MS: i64 = 43_200_000;

/// What persistent mode says ahead of a turn's prompt, with the turn's
/// start, when known: its budget runs from then.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The mode starts at this turn: its instructions, then the budget.
    Start(Option<i64>),
    /// Another turn in the mode: its budget.
    Turn(Option<i64>),
    /// The mode stops at this turn.
    Stop,
}

impl Step {
    /// How many developer messages [`items`] sends for it.
    pub fn count(self) -> usize {
        match self {
            Step::Start(at) => 1 + usize::from(at.is_some()),
            Step::Turn(at) => usize::from(at.is_some()),
            Step::Stop => 2,
        }
    }
}

/// The developer messages `step` sends, comma-joined.
pub fn items(step: Step) -> Vec<u8> {
    let budget = |at: Option<i64>| {
        at.map(|at| {
            format!(
                "<developer_instructions>{BUDGET}</developer_instructions>\n\n{}",
                deadline(at)
            )
        })
    };
    let texts = match step {
        Step::Start(at) => [
            Some(format!(
                "<persistent_mode>\n{INSTRUCTIONS}\n</persistent_mode>"
            )),
            budget(at),
        ],
        Step::Turn(at) => [budget(at), None],
        Step::Stop => [
            Some(format!("<persistent_mode>\n{REMOVED}\n</persistent_mode>")),
            Some(BUDGET_ENDED.to_owned()),
        ],
    };
    joined(texts.into_iter().flatten())
}

/// What goes after a persistent turn's items on a call at `now`: a fresh
/// budget once twelve hours or more have passed since its last one
/// started, then the time. `started` is the turn's start, when known.
pub fn tail(started: Option<i64>, now: i64) -> Vec<u8> {
    let renewed = started
        .filter(|&at| now - at >= RENEWAL_MS)
        .map(|at| at + (now - at) / RENEWAL_MS * RENEWAL_MS)
        .map(|at| {
            format!(
                "<developer_instructions>{} This replaces the previous task deadline.</developer_instructions>",
                deadline(at)
            )
        });
    let clock = format!(
        "<current_time_reminder>It is {}.</current_time_reminder>",
        clock(now)
    );
    joined(renewed.into_iter().chain([clock]))
}

/// The most bytes a [`tail`] takes.
pub const TAIL_MOST: usize = 384;

fn deadline(started: i64) -> String {
    format!("The task deadline is {}.", clock(started + BUDGET_MS))
}

/// `at_ms` as Codex writes a time: `2026-12-12 04:07:22 UTC`.
fn clock(at_ms: i64) -> String {
    let utc = crate::utc(at_ms);
    format!("{} UTC", utc.trim_end_matches('Z').replacen('T', " ", 1))
}

fn joined(texts: impl Iterator<Item = String>) -> Vec<u8> {
    let mut out = Vec::new();
    for text in texts {
        if !out.is_empty() {
            out.push(b',');
        }
        serde_json::to_writer(
            &mut out,
            &serde_json::json!({"role":"developer","content":[{"type":"input_text","text":text}]}),
        )
        .expect("a JSON value encodes");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn texts(bytes: &[u8]) -> Vec<String> {
        let items: Value = serde_json::from_slice(&[b"[", bytes, b"]"].concat()).unwrap();
        (items.as_array().unwrap().iter())
            .map(|item| {
                assert_eq!(item["role"], "developer");
                item["content"][0]["text"].as_str().unwrap().to_owned()
            })
            .collect()
    }

    /// 2026-12-12 04:07:22 UTC.
    const AT: i64 = 1_797_048_442_000;

    #[test]
    fn codex_words_at_each_step() {
        let start = texts(&items(Step::Start(Some(AT))));
        assert!(
            start[0]
                .starts_with("<persistent_mode>\n## Overview\n\nYou are now in persistent mode")
        );
        assert!(start[0].ends_with("not sufficient reason to end the turn.\n</persistent_mode>"));
        assert!(
            start[1]
                .starts_with("<developer_instructions># Instructions\n\nBe extremely persistent.")
        );
        assert!(start[1].ends_with(
            "after long periods of thinking.</developer_instructions>\n\nThe task deadline is 2026-12-13 04:07:22 UTC."
        ));
        assert_eq!(texts(&items(Step::Turn(Some(AT)))), [start[1].clone()]);
        assert_eq!(items(Step::Turn(None)), b"");
        for step in [
            Step::Start(Some(AT)),
            Step::Start(None),
            Step::Turn(Some(AT)),
            Step::Turn(None),
            Step::Stop,
        ] {
            assert_eq!(texts(&items(step)).len(), step.count(), "{step:?}");
        }
        assert_eq!(
            texts(&items(Step::Stop)),
            [
                "<persistent_mode>\nThe previously provided persistent-mode instructions no longer apply.\n</persistent_mode>",
                "The previous reasoning budget and deadline no longer apply.",
            ]
        );
    }

    #[test]
    fn the_clock_and_a_budget_renewed_every_twelve_hours() {
        assert_eq!(
            texts(&tail(Some(AT), AT + 5_000)),
            ["<current_time_reminder>It is 2026-12-12 04:07:27 UTC.</current_time_reminder>"]
        );
        let later = AT + RENEWAL_MS + 60_000;
        assert_eq!(
            texts(&tail(Some(AT), later)),
            [
                "<developer_instructions>The task deadline is 2026-12-13 16:07:22 UTC. This replaces the previous task deadline.</developer_instructions>",
                "<current_time_reminder>It is 2026-12-12 16:08:22 UTC.</current_time_reminder>",
            ]
        );
        assert_eq!(texts(&tail(None, later)).len(), 1);
        let longest = tail(Some(0), 253_402_300_799_000);
        assert!(longest.len() <= TAIL_MOST, "{}", longest.len());
    }
}
