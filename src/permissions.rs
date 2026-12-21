//! What a bot is told of its permissions, as Codex tells its model
//! (openai/codex 907d489): its sandbox mode and network, how its commands
//! are approved with the prefixes already allowed, the folders it may
//! write and those it may not read, in one `<permissions instructions>`
//! block (prompts/src/permissions_instructions.rs). The words are
//! Codex's (prompts/templates/permissions), verbatim, with the bot's facts
//! put in; Codex's approval policies map to a bot's gates and its
//! `approval_policy` as [`Approval`] says.
//!
//! Each turn keeps the block its bot had as it started, and the model is
//! told it where it differs from the turn before's, as Codex's world state
//! sends it again only on a change
//! (core/src/context/world_state/permissions.rs): in full, or, when the
//! only change is prefixes allowed since, a short notice naming them
//! ([`said`]). A window opens with it in full, as Codex says it again
//! after a compaction.

use crate::sandbox::Mode;

const READ_ONLY: &str = include_str!("permissions/read_only.md");
const WORKSPACE_WRITE: &str = include_str!("permissions/workspace_write.md");
const DANGER_FULL_ACCESS: &str = include_str!("permissions/danger_full_access.md");
const NEVER: &str = include_str!("permissions/never.md");
const NEVER_FULL_ACCESS: &str = include_str!("permissions/never_full_access.md");
const ON_REQUEST: &str = include_str!("permissions/on_request.md");
const UNLESS_TRUSTED: &str = include_str!("permissions/unless_trusted.md");
const APPROVED_PREFIXES: &str = include_str!("permissions/approved_prefixes.md");
const WRITABLE_ROOT: &str = " The writable root is {{ roots }}.";
const WRITABLE_ROOTS: &str = " The writable roots are {{ roots }}.";
const DENIED_READS: &str = "## Denied filesystem reads\nThe active permission profile denies reading these paths/globs. Do not request escalation or additional permissions to read them; these denials are policy restrictions.";
const OMITTED_PATHS: &str = "Additional permission paths/globs are omitted. All restrictions still apply; do not use escalation or additional permissions to bypass omitted read denials.";
const SAVED: &str = "Approved command prefix saved:";
const OPEN: &str = "<permissions instructions>";
const CLOSE: &str = "</permissions instructions>";
/// The most bytes of paths the block names, as Codex bounds them: the
/// rest are left out whole, and the block says some are.
const PATH_BYTES: usize = 32 << 10;
/// The most prefixes, and bytes of them, the block names, as Codex.
const PREFIXES: usize = 100;
const PREFIX_BYTES: usize = 5000;
const TRUNCATED: &str = "...\n[Some commands were truncated]";

/// How a bot's commands are approved, by Codex's `approval_policy`
/// names: `OnRequest` for a sandboxed bot whose gate holds its shell,
/// which asks to leave the sandbox; `UnlessTrusted` for an unconfined one,
/// whose every command not allowed by a rule waits on the gate; `Never`
/// for a bot whose `approval_policy` is `never` or with no gate on its
/// shell, which no one is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approval {
    Never,
    OnRequest,
    UnlessTrusted,
}

/// What the block says: a bot's facts as one of its turns starts.
#[derive(Debug, Clone, Copy)]
pub struct Facts<'a> {
    /// None: no sandbox, as `danger-full-access`.
    pub sandbox: Option<Mode>,
    /// Whether its commands reach the network.
    pub network: bool,
    pub approval: Approval,
    /// The command prefixes its rules allow ([`allowed_prefixes`]).
    pub prefixes: &'a [Vec<String>],
    /// The folders it may write, each by its real path.
    pub writable: &'a [String],
    /// The folders it may not read.
    pub unreadable: &'a [String],
}

/// The block for `facts`, and the same block without its prefixes: what
/// tells a change of permissions from prefixes allowed since.
pub fn block(facts: Facts<'_>) -> (String, String) {
    let without = render(Facts {
        prefixes: &[],
        ..facts
    });
    let with = match facts.prefixes.is_empty() {
        true => without.clone(),
        false => render(facts),
    };
    (with, without)
}

fn render(facts: Facts<'_>) -> String {
    let mode = facts.sandbox.unwrap_or(Mode::DangerFullAccess);
    let network = match facts.network || mode == Mode::DangerFullAccess {
        true => "enabled",
        false => "restricted",
    };
    let sandbox = match mode {
        Mode::ReadOnly => READ_ONLY,
        Mode::WorkspaceWrite => WORKSPACE_WRITE,
        Mode::DangerFullAccess => DANGER_FULL_ACCESS,
    };
    let approval = match facts.approval {
        Approval::Never if mode == Mode::DangerFullAccess => NEVER_FULL_ACCESS.to_owned(),
        Approval::Never => NEVER.to_owned(),
        Approval::UnlessTrusted => UNLESS_TRUSTED.to_owned(),
        Approval::OnRequest => match prefixes_text(facts.prefixes) {
            Some(prefixes) => format!(
                "{ON_REQUEST}\n\n{}",
                APPROVED_PREFIXES
                    .trim_end()
                    .replace("{{ approved_prefixes }}", &prefixes)
            ),
            None => ON_REQUEST.to_owned(),
        },
    };
    // Paths share one budget, writable folders first; each left out is
    // left out whole.
    let mut room = PATH_BYTES - OMITTED_PATHS.len() - 1;
    let mut omitted = false;
    let mut bounded = |paths: &[String]| -> Vec<String> {
        paths
            .iter()
            .filter(|path| match room.checked_sub(path.len() + 10) {
                Some(left) => {
                    room = left;
                    true
                }
                None => {
                    omitted = true;
                    false
                }
            })
            .cloned()
            .collect()
    };
    let writable = match mode {
        Mode::WorkspaceWrite => bounded(facts.writable),
        Mode::ReadOnly | Mode::DangerFullAccess => Vec::new(),
    };
    let unreadable = match mode {
        Mode::DangerFullAccess => Vec::new(),
        Mode::ReadOnly | Mode::WorkspaceWrite => bounded(facts.unreadable),
    };
    let mut text = String::new();
    section(
        &mut text,
        &sandbox.trim_end().replace("{{ network_access }}", network),
    );
    section(&mut text, &approval);
    if !writable.is_empty() {
        let roots = (writable.iter())
            .map(|root| format!("`{root}`"))
            .collect::<Vec<_>>()
            .join(", ");
        let sentence = match writable.len() {
            1 => WRITABLE_ROOT,
            _ => WRITABLE_ROOTS,
        };
        section(&mut text, &sentence.replace("{{ roots }}", &roots));
    }
    if !unreadable.is_empty() {
        let entries = (unreadable.iter())
            .map(|path| format!("- path `{path}`"))
            .collect::<Vec<_>>()
            .join("\n");
        section(&mut text, &format!("{DENIED_READS}\n{entries}"));
    }
    if omitted {
        section(&mut text, OMITTED_PATHS);
    }
    if !text.ends_with('\n') {
        text.push('\n');
    }
    format!("{OPEN}{text}{CLOSE}")
}

/// Each section on a line of its own, as Codex joins them.
fn section(text: &mut String, section: &str) {
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(section);
}

/// The prefixes as Codex lists them: shortest first, at most [`PREFIXES`]
/// of them in [`PREFIX_BYTES`] characters, marked when cut.
fn prefixes_text(prefixes: &[Vec<String>]) -> Option<String> {
    if prefixes.is_empty() {
        return None;
    }
    let mut sorted = prefixes.to_vec();
    sorted.sort_by(|a, b| {
        let length = |prefix: &[String]| prefix.iter().map(String::len).sum::<usize>();
        (a.len().cmp(&b.len()))
            .then_with(|| length(a).cmp(&length(b)))
            .then_with(|| a.cmp(b))
    });
    let mut text = (sorted.iter().take(PREFIXES))
        .map(|prefix| {
            let words = (prefix.iter())
                .map(|word| serde_json::to_string(word).expect("a string encodes"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("- [{words}]")
        })
        .collect::<Vec<_>>()
        .join("\n");
    let mut cut = sorted.len() > PREFIXES;
    if let Some((at, _)) = text.char_indices().nth(PREFIX_BYTES) {
        text.truncate(at);
        cut = true;
    }
    if cut {
        text.push_str(TRUNCATED);
    }
    Some(text)
}

/// The command prefixes `policy` allows, as Codex lists an exec policy's:
/// each allowing rule's words, a rule whose first word is a list of
/// alternatives once for each, a later list as `[a|b]`; sorted, each once.
pub fn allowed_prefixes(policy: &crate::rules::Policy) -> Vec<Vec<String>> {
    use crate::rules::Decision;
    use agent_client::rules::Word;
    let mut prefixes = Vec::new();
    for rule in (policy.prefix_rules.iter()).filter(|rule| rule.decision == Decision::Allow) {
        let Some((first, rest)) = rule.pattern.split_first() else {
            continue;
        };
        let rest: Vec<String> = (rest.iter())
            .map(|word| match word {
                Word::One(one) => one.clone(),
                Word::Any(any) => format!("[{}]", any.join("|")),
            })
            .collect();
        let firsts = match first {
            Word::One(one) => std::slice::from_ref(one),
            Word::Any(any) => any.as_slice(),
        };
        for first in firsts {
            prefixes.push(std::iter::once(first.clone()).chain(rest.clone()).collect());
        }
    }
    prefixes.sort();
    prefixes.dedup();
    prefixes
}

/// The block a turn kept, as it was said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    pub text: String,
    /// The block without its prefixes ([`block`]), by its digest.
    pub base: i64,
    pub prefixes: Vec<Vec<String>>,
}

/// A block's digest, as [`Kept::base`] keeps it.
pub fn digest(text: &str) -> i64 {
    let hash = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, text.as_bytes());
    i64::from_be_bytes(hash.as_ref()[..8].try_into().expect("eight bytes"))
}

/// What goes ahead of each of a window's turns, from the block each kept
/// (none for a turn that kept none): the whole block at the first that
/// kept one and wherever it changed, or, where only prefixes were allowed
/// since the turn before, a notice naming them. By each turn's index, in
/// the order given.
pub fn said<'a>(
    turns: impl IntoIterator<Item = (usize, Option<&'a Kept>)>,
) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut before: Option<&Kept> = None;
    for (index, kept) in turns {
        match (before, kept) {
            (_, None) => {}
            (Some(before), Some(kept)) if before.text == kept.text => {}
            (Some(before), Some(kept))
                if before.base == kept.base
                    && (before.prefixes.iter()).all(|prefix| kept.prefixes.contains(prefix)) =>
            {
                let added: Vec<Vec<String>> = (kept.prefixes.iter())
                    .filter(|prefix| !before.prefixes.contains(prefix))
                    .cloned()
                    .collect();
                if let Some(prefixes) = prefixes_text(&added) {
                    out.push((index, format!("{SAVED}\n{prefixes}")));
                }
            }
            (_, Some(kept)) => out.push((index, kept.text.clone())),
        }
        before = kept;
    }
    out
}

/// What says `text` to a model on `family`: a developer message on
/// Responses, as Codex sends it, and on Claude, which has none, the
/// person's.
pub fn item(family: crate::codec::Family, text: &str) -> crate::Result<Vec<u8>> {
    match family {
        crate::codec::Family::Responses => Ok(serde_json::to_vec(&serde_json::json!(
            {"role":"developer","content":[{"type":"input_text","text":text}]}
        ))?),
        crate::codec::Family::Anthropic => family.user_item(text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts<'a>(sandbox: Option<Mode>, approval: Approval) -> Facts<'a> {
        Facts {
            sandbox,
            network: false,
            approval,
            prefixes: &[],
            writable: &[],
            unreadable: &[],
        }
    }

    #[test]
    fn the_block_is_codexs_words_with_the_bots_facts() {
        let writable = ["/w".to_owned(), "/tmp".to_owned()];
        let unreadable = ["/keys".to_owned()];
        let prefixes = [vec!["cargo".to_owned(), "test".to_owned()]];
        let (text, without) = block(Facts {
            writable: &writable,
            unreadable: &unreadable,
            prefixes: &prefixes,
            ..facts(Some(Mode::WorkspaceWrite), Approval::OnRequest)
        });
        assert!(text.starts_with(
            "<permissions instructions>\nFilesystem sandboxing defines which files can be read or written. `sandbox_mode` is `workspace-write`: The sandbox permits reading files, and editing files in `cwd` and `writable_roots`. Editing files in other directories requires approval. Network access is restricted.\n# Escalation Requests\n"
        ));
        assert!(text.ends_with(
            "- [\"cargo\", \"test\"]\n\n\n## Approved command prefixes\nThe following prefix rules have already been approved: - [\"cargo\", \"test\"]\n The writable roots are `/w`, `/tmp`.\n## Denied filesystem reads\nThe active permission profile denies reading these paths/globs. Do not request escalation or additional permissions to read them; these denials are policy restrictions.\n- path `/keys`\n</permissions instructions>"
        ));
        let none = Facts {
            writable: &writable,
            unreadable: &unreadable,
            ..facts(Some(Mode::WorkspaceWrite), Approval::OnRequest)
        };
        assert_eq!(without, block(none).0);
        assert!(!without.contains("## Approved command prefixes"));
        // Unconfined and never asked: Codex's full-access words.
        assert_eq!(
            block(facts(None, Approval::Never)).0,
            "<permissions instructions>\nFilesystem sandboxing defines which files can be read or written. `sandbox_mode` is `danger-full-access`: No filesystem sandboxing - all commands are permitted. Network access is enabled.\nApproval policy is currently never.\n</permissions instructions>"
        );
        assert_eq!(
            block(facts(Some(Mode::ReadOnly), Approval::Never)).0,
            "<permissions instructions>\nFilesystem sandboxing defines which files can be read or written. `sandbox_mode` is `read-only`: The sandbox only permits reading files. Network access is restricted.\nApproval policy is currently never. Do not provide the `sandbox_permissions` for any reason, commands will be rejected.\n</permissions instructions>"
        );
        assert!(
            block(facts(None, Approval::UnlessTrusted))
                .0
                .contains("\n `approval_policy` is `unless-trusted`: The harness will require user approval before running commands unless an explicit exec policy rule allows them.\n</permissions")
        );
    }

    #[test]
    fn allowed_prefixes_are_the_allowing_rules_words() {
        let policy: crate::rules::Policy = serde_json::from_value(serde_json::json!({
            "prefix_rules": [
                {"pattern": [["git", "jj"], "status", ["-s", "-v"]]},
                {"pattern": ["cargo", "test"], "decision": "allow"},
                {"pattern": ["rm"], "decision": "forbidden"},
                {"pattern": ["npm"], "decision": "prompt"},
                {"pattern": ["cargo", "test"]},
            ]
        }))
        .unwrap();
        let words = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        assert_eq!(
            allowed_prefixes(&policy),
            [
                words(&["cargo", "test"]),
                words(&["git", "status", "[-s|-v]"]),
                words(&["jj", "status", "[-s|-v]"]),
            ]
        );
    }

    #[test]
    fn a_turn_is_told_its_permissions_only_where_they_changed() {
        let kept = |facts: Facts<'_>| {
            let (text, without) = block(facts);
            Kept {
                text,
                base: digest(&without),
                prefixes: facts.prefixes.to_vec(),
            }
        };
        let cargo = [vec!["cargo".to_owned(), "test".to_owned()]];
        let both = [cargo[0].clone(), vec!["ls".to_owned()]];
        let on_request = facts(Some(Mode::WorkspaceWrite), Approval::OnRequest);
        let first = kept(Facts {
            prefixes: &cargo,
            ..on_request
        });
        let saved = kept(Facts {
            prefixes: &both,
            ..on_request
        });
        let unconfined = kept(facts(None, Approval::Never));
        let said = said([
            (0, Some(&first)),
            // Unchanged: nothing.
            (1, Some(&first)),
            // A prefix allowed since: the notice alone.
            (2, Some(&saved)),
            // A prefix taken away: the whole block.
            (3, Some(&first)),
            // Another sandbox: the whole block.
            (4, Some(&unconfined)),
            // A turn that kept none says nothing, and the next is told all.
            (5, None),
            (6, Some(&unconfined)),
        ]);
        assert_eq!(
            said,
            [
                (0, first.text.clone()),
                (2, "Approved command prefix saved:\n- [\"ls\"]".to_owned()),
                (3, first.text.clone()),
                (4, unconfined.text.clone()),
                (6, unconfined.text.clone()),
            ]
        );
    }
}
