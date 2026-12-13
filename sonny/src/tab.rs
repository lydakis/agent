//! A program's title (OSC 2) is independent of its status (OSC 7501).
//! Neither is a persistent Rex tab or block label. Only this terminal is
//! addressed: no layout lookup or background rename can outlive a switch.
use base64::Engine;
use std::io::Write;

const SKY: &str = "Sonny Sky";

fn rex_terminal() -> bool {
    let set = |key: &str| std::env::var_os(key).is_some_and(|v| !v.is_empty());
    std::env::var("TERM_PROGRAM").as_deref() == Ok("rex")
        && set("REX_BLOCK")
        && !["TMUX", "STY", "ZELLIJ", "HERDR_PANE_ID", "CMUX_SURFACE_ID"]
            .into_iter()
            .any(set)
}

/// What this window last named in the terminal. A switch, including
/// from Projects, starts a new window even when both agents are idle.
pub struct Tab {
    rex: bool,
    named: String,
}

impl Tab {
    pub fn new() -> Self {
        Self {
            rex: rex_terminal(),
            named: String::new(),
        }
    }

    /// Only changes produce bytes. In Rex the title is the state's mark,
    /// then the agent's whole name (`? calc.halves`), the mark first so a
    /// tab cut short still shows it; the sky keeps its own, and a title is
    /// written only when it changes. Before the agent's state arrives,
    /// name it without inventing one. A status change behind the sky is
    /// reported without replacing the sky's title. Elsewhere each status
    /// report names the short name and the state word.
    pub fn update(
        &mut self,
        bot: &str,
        sky: bool,
        state: Option<&str>,
        word: &str,
    ) -> Option<String> {
        let title = if !self.rex {
            let name = bot.split_once('.').map_or(bot, |(_, name)| name);
            match word.is_empty() {
                true => name.to_owned(),
                false => format!("{name} · {word}"),
            }
        } else if sky {
            SKY.to_owned()
        } else if word.is_empty() {
            bot.to_owned()
        } else {
            format!("{} {bot}", crate::status::State::of(word).mark)
        };
        let changed = match self.rex {
            true => self.named != title,
            false => state.is_some(),
        };
        if !changed && state.is_none() {
            return None;
        }
        let mut bytes = String::new();
        if let Some(state) = state {
            // Each report replaces the whole record. app is a stable
            // identity hint, not a request for a particular icon.
            let status = match state {
                "blocked" => "blocked:kind=permission",
                "asking" => "blocked:kind=question",
                _ => state,
            };
            let app = if self.rex { "sonny" } else { "agent" };
            let label = base64::engine::general_purpose::STANDARD.encode(clean(bot));
            bytes.push_str(&format!(
                "\x1b]7501;state={status}:app={app}:title={label}\x1b\\"
            ));
        }
        if changed {
            bytes.push_str(&osc_title(&title));
            self.named = title;
        }
        Some(bytes)
    }

    pub fn clear(&self, switching: bool) -> &'static str {
        // On a handoff the old title stays until the new screen arrives.
        if switching && self.rex {
            "\x1b]7501;state=clear\x1b\\"
        } else {
            "\x1b]7501;state=clear\x1b\\\x1b]2;\x07"
        }
    }
}

/// No control characters in either OSC, including BEL, ESC or C1 ST.
/// A status label is limited to 192 UTF-8 bytes.
fn clean(label: &str) -> String {
    let mut text = String::new();
    for c in label.chars().filter(|c| !c.is_control()) {
        if text.len() + c.len_utf8() > 192 {
            break;
        }
        text.push(c);
    }
    text
}

fn osc_title(title: &str) -> String {
    format!("\x1b]2;{}\x07", clean(title))
}

pub fn send(bytes: &str) {
    if !cfg!(test) {
        let mut out = crate::frames::Screen;
        let _ = out.write_all(bytes.as_bytes());
        let _ = out.flush();
    }
}

/// Standalone `sonny sky` has no agent status to publish.
pub fn sky(open: bool) {
    if rex_terminal() {
        send(&osc_title(if open { SKY } else { "" }));
    }
}

#[cfg(test)]
impl Tab {
    pub fn in_rex() -> Self {
        Self {
            rex: true,
            named: String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_real_record_identifies_sonny_but_a_view_change_is_not_a_status() {
        let mut tab = Tab::in_rex();
        for (state, wire, word, title) in [
            ("working", "working", "working", "● a.lead"),
            ("asking", "blocked:kind=question", "needs you", "? a.lead"),
            (
                "blocked",
                "blocked:kind=permission",
                "needs you",
                "? a.lead",
            ),
            ("error", "error", "failed", "✗ a.lead"),
            ("idle", "idle", "idle", "○ a.lead"),
        ] {
            let bytes = tab.update("a.lead", false, Some(state), word).unwrap();
            let record = format!("\x1b]7501;state={wire}:app=sonny:title=YS5sZWFk\x1b\\");
            match state {
                // The same mark as the one before: the title is not
                // written again.
                "blocked" => assert_eq!(bytes, record),
                _ => assert_eq!(bytes, format!("{record}\x1b]2;{title}\x07")),
            }
        }
        assert_eq!(
            tab.update("b.lead", false, None, "idle").unwrap(),
            "\x1b]2;○ b.lead\x07"
        );
        assert!(tab.update("b.lead", false, None, "idle").is_none());
        assert_eq!(tab.clear(true), "\x1b]7501;state=clear\x1b\\");
        assert_eq!(tab.clear(false), "\x1b]7501;state=clear\x1b\\\x1b]2;\x07");
    }

    #[test]
    fn the_title_is_the_mark_then_the_whole_name_with_no_state_word() {
        let mut tab = Tab::in_rex();
        // Before the state is known: the name alone, no mark invented.
        assert_eq!(
            tab.update("calc.halves", false, None, "").unwrap(),
            "\x1b]2;calc.halves\x07"
        );
        for (word, title) in [
            ("held: sign in to ChatGPT", "? calc.halves"),
            ("failed", "✗ calc.halves"),
            ("needs you", "? calc.halves"),
            ("working", "● calc.halves"),
            ("queued", "◌ calc.halves"),
            ("interrupted", "■ calc.halves"),
            ("done", "✓ calc.halves"),
            ("idle", "○ calc.halves"),
        ] {
            let bytes = tab.update("calc.halves", false, None, word).unwrap();
            assert_eq!(bytes, format!("\x1b]2;{title}\x07"));
            assert!(!bytes.contains(" · "));
        }
        // The sky keeps its own title whatever the state behind it, and
        // the agent's comes back with its mark once the sky goes.
        assert_eq!(
            tab.update("calc.halves", true, None, "needs you").unwrap(),
            "\x1b]2;Sonny Sky\x07"
        );
        let bytes = tab
            .update("calc.halves", true, Some("working"), "working")
            .unwrap();
        assert!(!bytes.contains("]2;"));
        assert_eq!(
            tab.update("calc.halves", false, None, "working").unwrap(),
            "\x1b]2;● calc.halves\x07"
        );
    }

    #[test]
    fn other_terminals_keep_the_short_name_and_their_existing_record() {
        let mut tab = Tab {
            rex: false,
            named: String::new(),
        };
        assert!(tab.update("a.lead", false, None, "").is_none());
        assert_eq!(
            tab.update("a.lead", false, Some("idle"), "idle").unwrap(),
            "\x1b]7501;state=idle:app=agent:title=YS5sZWFk\x1b\\\x1b]2;lead · idle\x07"
        );
        assert!(tab.update("a.lead", true, None, "idle").is_none());
        assert_eq!(tab.clear(true), tab.clear(false));
    }

    #[test]
    fn titles_are_bounded_utf8_with_no_control_bytes() {
        assert_eq!(clean(&"é".repeat(200)), "é".repeat(96));
        assert_eq!(osc_title("a\x07\x1b\n\r\u{9c}b"), "\x1b]2;ab\x07");
    }
}
