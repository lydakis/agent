//! A terminal can give a program a browser that opens on the computer
//! showing the terminal. The system opener need not use it (on macOS
//! it runs /usr/bin/open), so hand web links to that program directly.

use std::ffi::OsString;
use std::process::Stdio;
use tokio::process::Command;
use tokio::task::JoinSet;

pub struct Opener {
    browser: Option<OsString>,
    running: JoinSet<Result<(), String>>,
}

impl Opener {
    pub fn new(browser: Option<OsString>) -> Self {
        Self {
            browser: browser.filter(|name| !name.is_empty()),
            running: JoinSet::new(),
        }
    }

    /// True if this click belongs to BROWSER, even if it fails: never
    /// open it on a different machine, or copy it, behind the person's back.
    pub fn start(&mut self, link: &str) -> bool {
        let Some(browser) = &self.browser else {
            return false;
        };
        if !link.split_once("://").is_some_and(|(scheme, _)| {
            scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
        }) {
            return false;
        }
        // One executable, one literal argument. A browser can outlive the
        // window; it gets none of the terminal's input or output.
        let mut command = Command::new(browser);
        command
            .arg(link)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        self.running.spawn(async move {
            match agent_client::process::status_tokio(&mut command).await {
                Ok(status) if status.success() => Ok(()),
                Ok(status) => Err(format!("BROWSER couldn't open the link ({status})")),
                Err(error) => Err(format!("couldn't run BROWSER: {error}")),
            }
        });
        true
    }

    /// Read by the window's select loop. Reap successful launches quietly.
    pub async fn failure(&mut self) -> Option<String> {
        while let Some(done) = self.running.join_next().await {
            match done {
                Ok(Ok(())) => {}
                Ok(Err(error)) => return Some(error),
                Err(error) => return Some(format!("couldn't run BROWSER: {error}")),
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn only_web_links_with_a_browser_take_this_route() {
        for unset in [None, Some(OsString::new())] {
            assert!(!Opener::new(unset).start("https://example.org/"));
        }
        let mut browser = Opener::new(Some("unused".into()));
        for other in [
            "file:///tmp/a.html",
            "sonny:agent/shop",
            "mailto:x",
            "/x/http://a",
        ] {
            assert!(!browser.start(other));
        }
    }

    #[tokio::test]
    async fn a_browser_gets_one_literal_url_and_its_failure_stays_here() {
        let dir = std::env::temp_dir().join(format!("sonny-web-{}", crate::attach::nonce()));
        std::fs::create_dir(&dir).unwrap();
        let program = dir.join("open on client");
        std::fs::write(
            &program,
            r#"#!/bin/sh
printf '%s\n' "$#" "$@" > "$0.args"
case "$1" in http://*) exit 7 ;; esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut browser = Opener::new(Some(program.clone().into_os_string()));
        let url = "Https://example.org/a?q=$HOME&b=$(echo+no);x='*'#end";
        assert!(browser.start(url));
        assert_eq!(browser.failure().await, None);
        assert_eq!(
            std::fs::read_to_string(program.with_extension("args")).unwrap(),
            format!("1\n{url}\n")
        );
        assert!(browser.start("http://example.org/"));
        assert!(browser.failure().await.unwrap().contains("exit status: 7"));
        std::fs::remove_dir_all(dir).unwrap();
        assert!(browser.start(url));
        assert!(
            browser
                .failure()
                .await
                .unwrap()
                .starts_with("couldn't run BROWSER")
        );
    }
}
