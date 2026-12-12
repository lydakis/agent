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

    /// Only changes produce bytes. A status change behind the sky is
    /// reported without replacing the sky's title. Before the agent's
    /// state arrives, name it without inventing one.
    pub fn update(
        &mut self,
        bot: &str,
        sky: bool,
        state: Option<&str>,
        word: &str,
    ) -> Option<String> {
        let sky = self.rex && sky;
        let name = if sky {
            SKY
        } else if self.rex {
            bot
        } else {
            bot.split_once('.').map_or(bot, |(_, name)| name)
        };
        let changed = self.rex && self.named != name;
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
            let label = clean(bot);
            let title = base64::engine::general_purpose::STANDARD.encode(label);
            bytes.push_str(&format!(
                "\x1b]7501;state={status}:app={app}:title={title}\x1b\\"
            ));
        }
        if changed || !sky {
            if changed {
                name.clone_into(&mut self.named);
            }
            let title = if sky || word.is_empty() {
                name.to_owned()
            } else {
                format!("{name} · {word}")
            };
            bytes.push_str(&osc_title(&title));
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
        for (state, wire) in [
            ("working", "working"),
            ("asking", "blocked:kind=question"),
            ("blocked", "blocked:kind=permission"),
            ("idle", "idle"),
        ] {
            let bytes = tab.update("a.lead", false, Some(state), "busy").unwrap();
            assert_eq!(
                bytes,
                format!(
                    "\x1b]7501;state={wire}:app=sonny:title=YS5sZWFk\x1b\\\x1b]2;a.lead · busy\x07"
                )
            );
        }
        assert_eq!(
            tab.update("b.lead", false, None, "busy").unwrap(),
            "\x1b]2;b.lead · busy\x07"
        );
        assert_eq!(tab.clear(true), "\x1b]7501;state=clear\x1b\\");
        assert_eq!(tab.clear(false), "\x1b]7501;state=clear\x1b\\\x1b]2;\x07");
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
