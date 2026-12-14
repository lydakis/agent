//! Rex (superlogical.com/rex) as the place a project's work is laid out:
//! one Rex session per project, labelled with the project's name, and one
//! window in it per task the lead starts, running Sonny on that task. Every
//! call goes through the `rex` CLI. On Rex 1.0.1 (API 31), a full block
//! ID is a session selector: it follows the window across transfers.
//! See https://www.superlogical.com/rex/docs/automate/cli#command-targets
//! and `rex api describe target.resolve --json` (checked 2026-12-11).
use crate::mux::{Backend, Block, Heard, Place, Places, Stream, Watch};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    process::Command,
};

const MAC_APP: &str = "/Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex";

/// This terminal, not the server Sonny uses to lay out tasks. An inner
/// multiplexer can keep the outer block's environment after detaching.
pub fn direct(var: &impl Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    let set = |key: &str| var(key).is_some_and(|v| !v.is_empty());
    var("TERM_PROGRAM").as_deref() == Some(std::ffi::OsStr::new("rex"))
        && set("REX_BLOCK")
        && !["TMUX", "STY", "ZELLIJ", "HERDR_PANE_ID", "CMUX_SURFACE_ID"]
            .into_iter()
            .any(set)
}

/// The rex CLI: `$REX`, else `rex` on the PATH, else the Mac app's.
pub fn find() -> Option<PathBuf> {
    if let Some(rex) = std::env::var_os("REX").filter(|r| !r.is_empty()) {
        return Some(PathBuf::from(rex));
    }
    let on_path = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join("rex"))
            .find(|rex| rex.is_file())
    });
    on_path.or_else(|| Path::new(MAC_APP).is_file().then(|| PathBuf::from(MAC_APP)))
}

/// Only a full, typed block ID can select a session. A label or suffix
/// might name an unrelated session. Rex checks the ID itself.
pub fn block() -> Option<String> {
    // An inner multiplexer can keep the outer terminal's environment
    // when it is attached somewhere else.
    if ["TMUX", "STY", "ZELLIJ"]
        .into_iter()
        .any(|key| std::env::var_os(key).is_some_and(|value| !value.is_empty()))
    {
        return None;
    }
    std::env::var("REX_BLOCK").ok().filter(|id| is_block(id))
}

fn is_block(id: &str) -> bool {
    id.strip_prefix("block:").is_some_and(|id| !id.is_empty())
}

fn is_session(id: &str) -> bool {
    id.strip_prefix("session:").is_some_and(|id| !id.is_empty())
}

/// The session as of the lookup, and the selector to use at action time.
#[derive(Debug, PartialEq)]
pub struct Resolved {
    pub id: String,
    label: String,
    selector: String,
}

/// No default query or context: an absent or ambiguous target must not
/// select the focused window or cause a new session to be made.
pub fn resolve(bin: &Path, host: Option<&str>, selector: &str) -> Result<Resolved, String> {
    if !is_block(selector) && !is_session(selector) {
        return Err("rex: expected a full block or session ID".into());
    }
    let request = serde_json::json!({"kinds":["session"], "queries":[selector]});
    let reply = Rex::new(bin.to_owned(), host).call(&[
        "api",
        "call",
        "target.resolve",
        &request.to_string(),
    ])?;
    let results = reply["results"].as_array().map(Vec::as_slice);
    if let Some([result]) = results
        && result["query"] == selector
        && result["status"] == "resolved"
        && result["target"]["kind"] == "session"
        && let Some(id) = result["target"]["session_id"].as_str()
        && is_session(id)
        && (is_block(selector) || id == selector)
    {
        return Ok(Resolved {
            id: id.to_owned(),
            label: result["target"]["label"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or(id)
                .to_owned(),
            selector: selector.to_owned(),
        });
    }
    Err(format!("rex: no unique live session for {selector}"))
}

/// What a line of `rex events -s SESSION --json` says. A session's event
/// comes wrapped in a `session_event`; a terminal's, once more, in a
/// `block_event`, which moves no block, as focus, ownership and clients
/// coming and going (each CLI call is one) don't. A block renamed says
/// only `session_view_changed`. The stream goes on once its session is
/// gone, so `session_destroyed` ends it.
fn heard(line: &Value) -> Heard {
    if line["type"] == "session_destroyed" {
        return Heard::Over;
    }
    match line["payload"]["event"]["type"].as_str() {
        Some(
            "block_event"
            | "block_owner_changed"
            | "active_window_changed"
            | "client_connected"
            | "client_disconnected"
            | "client_connection_changed",
        ) => Heard::Same,
        _ => Heard::Changed,
    }
}

/// Where a floating block sits over its window, as fractions of it: the
/// middle, with a tenth of the window around it.
const FLOATING: [f64; 4] = [0.1, 0.1, 0.8, 0.8];

pub struct Rex {
    bin: PathBuf,
    /// `-S HOST` when the session lives on another Rex server.
    host: Vec<String>,
    /// The value of `-s`: a full block ID in a terminal, else a session ID.
    session: String,
    /// The session's label, as the person sees it.
    name: String,
    /// The agent shown by the particular terminal an agent call acts in.
    showing: Option<String>,
    markers: Option<PathBuf>,
    /// Whether the session is the one Sonny runs in.
    here: bool,
    /// Whether the session was made just now.
    made: bool,
}

impl Rex {
    fn new(bin: PathBuf, host: Option<&str>) -> Self {
        Self {
            bin,
            host: host
                .map(|h| vec!["-S".into(), h.into()])
                .unwrap_or_default(),
            session: String::new(),
            name: String::new(),
            showing: None,
            markers: None,
            here: false,
            made: false,
        }
    }

    pub fn showing(mut self, bot: Option<String>, markers: Option<PathBuf>) -> Self {
        self.showing = bot;
        self.markers = markers;
        self
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.bin);
        command
            .env_remove("REX_BLOCK")
            .args(&self.host)
            .arg("--autostart=false");
        command
    }

    fn call(&self, args: &[&str]) -> Result<Value, String> {
        // Every call names its session: the shell's own Rex variables may
        // name another (a daemon's), and rex would look a bare ID up there.
        let out = crate::mux::output(self.command().args(args)).map_err(|e| format!("rex: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "rex {}: {}",
                args.first().unwrap_or(&""),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        if out.stdout.iter().all(u8::is_ascii_whitespace) {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&out.stdout).map_err(|e| format!("rex {}: {e}", args[0]))
    }

    /// The block of the terminal running Sonny. An explicit server
    /// instead asks for the project there, not a local block on it.
    pub fn here(bin: PathBuf, host: Option<&str>, project: &str) -> Result<Self, String> {
        if host.is_some() {
            return Self::open(bin, host, project, None);
        }
        let block = block().ok_or("rex: no terminal block")?;
        let home = resolve(&bin, None, &block)?;
        let mut rex = Self::open(bin, None, project, Some(home))?;
        rex.here = true;
        Ok(rex)
    }

    /// The session of the window a call acts in. Only when no window
    /// named one do we find or make a home for the project.
    pub fn open(
        bin: PathBuf,
        host: Option<&str>,
        label: &str,
        resolved: Option<Resolved>,
    ) -> Result<Self, String> {
        let mut rex = Self::new(bin, host);
        if let Some(home) = resolved {
            rex.session = home.selector;
            rex.name = home.label;
            return Ok(rex);
        }
        rex.for_project(label, false)
    }

    /// Another project's lead gets its own home, never the one in
    /// which the person happened to be looking at it.
    pub fn own(bin: PathBuf, host: Option<&str>, label: &str) -> Result<Self, String> {
        Self::new(bin, host).for_project(label, true)
    }

    fn for_project(mut self, label: &str, own: bool) -> Result<Self, String> {
        let listed = self.call(&["ls", "--json"])?;
        let sessions = listed["sessions"]
            .as_array()
            .ok_or("rex: no session list")?;
        let mut found = None;
        let mut lead_home = None;
        let lead = format!("{label}.lead");
        for session in sessions {
            let id = session["session_id"]
                .as_str()
                .ok_or("rex: missing session id")?;
            let name = session["label"].as_str().unwrap_or("");
            if name == label && found.replace((id, name)).is_some() {
                return Err(format!("rex: more than one session labelled {label}"));
            }
            if !own
                && self.blocks_in(id)?.iter().any(|b| b.label == lead)
                && lead_home.replace((id, name)).is_some()
            {
                return Err(format!("rex: more than one session showing {lead}"));
            }
        }
        if let Some((id, name)) = lead_home.or(found) {
            self.session = id.to_owned();
            self.name = name.to_owned();
        } else {
            let made = self.call(&["new", label, "--json"])?;
            self.session = made["session_id"]
                .as_str()
                .ok_or("rex new: no session_id")?
                .to_owned();
            self.made = true;
            self.name = label.to_owned();
        }
        Ok(self)
    }

    fn blocks_in(&self, session: &str) -> Result<Vec<Block>, String> {
        let ls = self.call(&["block", "ls", "-s", session, "--json"])?;
        ls["blocks"]
            .as_array()
            .ok_or("rex: no block list")?
            .iter()
            .map(|b| {
                Ok(Block {
                    id: b["block_id"]
                        .as_str()
                        .ok_or("rex: missing block id")?
                        .to_owned(),
                    label: b["label"].as_str().unwrap_or("").to_owned(),
                    window: b["window_id"].as_str().unwrap_or("").to_owned(),
                })
            })
            .collect()
    }

    /// The new block's ID from `split`'s or `window new`'s reply.
    fn made(&self, args: &[&str]) -> Result<String, String> {
        let made = self.call(args)?;
        Ok(made["block_ids"][0]
            .as_str()
            .filter(|id| is_block(id))
            .ok_or("rex: no block id in the reply")?
            .to_owned())
    }
}

impl Backend for Rex {
    fn home(&self) -> String {
        format!("Rex session {}", self.name)
    }

    fn here(&self) -> bool {
        self.here
    }

    fn made(&self) -> bool {
        self.made
    }

    fn blocks(&self) -> Result<Vec<Block>, String> {
        let blocks = self.blocks_in(&self.session)?;
        if is_block(&self.session) && !blocks.iter().any(|b| b.id == self.session) {
            return Err("rex: terminal block is gone".into());
        }
        Ok(blocks)
    }

    fn identify(&self, listed: &mut [Block]) -> Option<HashSet<String>> {
        // Do not cache these with Rex's listing: a /switch only changes
        // Sonny's marker. The same rule applies to reuse, focus, splits,
        // replacement and fleet cleanup. Never write these names to Rex.
        let mut live = self
            .markers
            .as_deref()
            .map(|file| crate::mux::rex_windows(file, self.host.get(1).map(String::as_str)))
            .unwrap_or_default();
        if let Some(bot) = &self.showing
            && is_block(&self.session)
        {
            // The fleet's own terminal is known even before its first mark.
            if self.here || self.markers.is_none() {
                live.retain(|(id, _)| id != &self.session);
                live.push((self.session.clone(), bot.clone()));
            }
        }
        let mut by_id = HashMap::new();
        let mut by_name = HashMap::new();
        for (id, name) in &live {
            by_id
                .entry(id)
                .and_modify(|v| *v = None)
                .or_insert(Some(name));
            by_name
                .entry(name)
                .and_modify(|v| *v = None)
                .or_insert(Some(id));
        }
        let mut labels = HashSet::new();
        let mut repeated = HashSet::new();
        for block in listed.iter() {
            if !labels.insert(block.label.clone()) {
                repeated.insert(block.label.clone());
            }
        }
        let mut closable = HashSet::new();
        for block in listed {
            if let Some(agent) = by_id.get(&block.id) {
                if let Some(bot) = agent
                    && by_name.get(bot) == Some(&Some(&block.id))
                {
                    if block.label == **bot && !(self.here && self.session == block.id) {
                        closable.insert(block.id.clone());
                    }
                    block.label.clone_from(bot);
                } else {
                    block.label.clear();
                }
            } else if by_name.contains_key(&block.label) || repeated.contains(&block.label) {
                // A lookalike, a transferred block or an ambiguous label.
                block.label.clear();
            }
        }
        Some(closable)
    }

    fn close_block(&self, block: &str) {
        let _ = self.call(&["block", "close", block, "-s", &self.session]);
    }

    fn replaced(&mut self, old: &str, new: &str) {
        if self.session == old {
            new.clone_into(&mut self.session);
        }
    }

    fn rename_block(&self, block: &str, label: &str) {
        let _ = self.call(&["block", "rename", block, label, "-s", &self.session]);
    }

    fn rename_window(&self, _: &str, _: &str) {}

    fn window(&self, label: &str, _: &str, command: &[String]) -> Result<String, String> {
        let mut args = vec!["window", "new", "-s", &self.session, "--shell=none"];
        args.extend(["--focus=false", "--json", "--"]);
        args.extend(command.iter().map(String::as_str));
        let block = self.made(&args)?;
        // Label the new block so a split can find it. Leave the tab's
        // title automatic: a persistent window label would pin it.
        self.rename_block(&block, label);
        Ok(block)
    }

    fn split(
        &self,
        anchor: &str,
        side: &str,
        label: &str,
        command: &[String],
    ) -> Result<String, String> {
        let mut args = vec!["split", "-b", anchor, "--split", side];
        args.extend(["-s", &self.session, "--label", label, "--shell=none"]);
        args.extend(["--focus=false", "--json", "--"]);
        args.extend(command.iter().map(String::as_str));
        self.made(&args)
    }

    /// Split beside `anchor`, then floated over its window, as Rex floats
    /// a block only in its own window. Floating takes neither focus nor
    /// the active window; one Rex refuses stays split.
    fn float(&self, anchor: &str, label: &str, command: &[String]) -> Result<String, String> {
        let block = self.split(anchor, "right", label, command)?;
        let float = serde_json::json!({"block_id": block, "bounds": FLOATING});
        let float = float.to_string();
        let _ = self.call(&[
            "api",
            "call",
            "-s",
            &self.session,
            "session.float_block",
            &float,
        ]);
        Ok(block)
    }

    /// Its window made the session's active one; Rex is not brought to
    /// the front.
    fn focus(&self, block: &Block) -> Result<(), String> {
        let out =
            crate::mux::output(
                self.command()
                    .args(["focus", "-s", &self.session, &block.id]),
            )
            .map_err(|e| format!("rex: {e}"))?;
        match out.status.success() {
            true => Ok(()),
            false => Err(format!(
                "rex focus: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )),
        }
    }

    fn own_block(&self) -> Option<String> {
        self.here.then(|| self.session.clone())
    }

    fn place(&self) -> Place {
        Place::Rex {
            session: self.session.clone(),
            host: self.host.get(1).cloned(),
        }
    }

    fn watch(&self) -> Option<Watch> {
        let mut command = self.command();
        command.args(["events", "-s", &self.session, "--json"]);
        let target = self.session.clone();
        Some(Watch {
            from: Stream::Command(command),
            heard: Box::new(move |line| {
                // A transfer closes the block in the old session and
                // opens the same ID in the new one. Follow that session.
                let event = &line["payload"]["event"];
                if event["type"] == "block_closed" && event["payload"]["block_id"] == target {
                    Heard::Moved
                } else {
                    heard(line)
                }
            }),
        })
    }

    /// Where each block sits, by label: its tab, counted from 1, and in a
    /// split, its side of its neighbour (`right of`, `below`, … a label).
    fn places(&self) -> Result<Places, String> {
        let mut places = HashMap::new();
        let ls = self.call(&["window", "ls", "-s", &self.session, "--json"])?;
        for (tab, window) in ls["windows"].as_array().into_iter().flatten().enumerate() {
            for layer in window["layers"].as_array().into_iter().flatten() {
                let labels: HashMap<&str, &str> = layer["blocks"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|b| Some((b["block_id"].as_str()?, b["label"].as_str()?)))
                    .collect();
                let mut sides = HashMap::new();
                sides_of(&layer["layout"], &mut sides);
                for (block, label) in &labels {
                    let side = sides.get(*block).map(|(side, other): &(&str, String)| {
                        let other = labels.get(other.as_str()).copied().unwrap_or("");
                        (side.to_string(), other.to_owned())
                    });
                    places.insert(label.to_string(), (tab + 1, side));
                }
            }
        }
        Ok(places)
    }
}

/// The first block of a layout node, in reading order.
fn first_block(node: &Value) -> Option<String> {
    match node["block_id"].as_str() {
        Some(block) => Some(block.to_owned()),
        None => first_block(&node["split"]["before"]),
    }
}

/// Each block that is one side of a split, and which side of the other side
/// it is. A vertical split stacks its sides; a horizontal one sets them
/// side by side.
fn sides_of(node: &Value, sides: &mut HashMap<String, (&'static str, String)>) {
    let split = &node["split"];
    if split.is_null() {
        return;
    }
    let stacked = split["direction"] == "vertical";
    let (before, after) = (&split["before"], &split["after"]);
    if let (Some(block), Some(other)) = (before["block_id"].as_str(), first_block(after)) {
        sides.insert(
            block.to_owned(),
            (if stacked { "above" } else { "left of" }, other),
        );
    }
    if let (Some(block), Some(other)) = (after["block_id"].as_str(), first_block(before)) {
        sides.insert(
            block.to_owned(),
            (if stacked { "below" } else { "right of" }, other),
        );
    }
    sides_of(before, sides);
    sides_of(after, sides);
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    #[test]
    fn rex_news_of_a_terminal_or_focus_moves_no_block() {
        use crate::mux::Heard;
        let event = |kind: &str| {
            serde_json::json!({"type": "session_event", "payload": {
                "session_id": "session:01", "event": {"type": kind, "payload": {}}}})
        };
        assert_eq!(super::heard(&event("block_event")), Heard::Same);
        assert_eq!(super::heard(&event("active_window_changed")), Heard::Same);
        assert_eq!(super::heard(&event("client_connected")), Heard::Same);
        for kind in ["window_created", "block_closed", "session_view_changed"] {
            assert_eq!(super::heard(&event(kind)), Heard::Changed);
        }
        let gone = serde_json::json!({"type": "session_destroyed", "payload": {"session_id": "session:01"}});
        assert_eq!(super::heard(&gone), Heard::Over);
    }

    /// A stand-in rex, over a JSON file of sessions and their blocks, that
    /// logs each call it gets.
    const FAKE: &str = r#"#!/usr/bin/env python3
import json, os, sys
here = os.path.dirname(os.path.abspath(sys.argv[0]))
state = json.load(open(os.path.join(here, "state.json")))
args = sys.argv[1:]
assert "REX_BLOCK" not in os.environ
args.remove("--autostart=false")
open(os.path.join(here, "calls"), "a").write(" ".join(args) + "\n")
if args[0] == "-S":
    assert args[1] == "elsewhere"
    args = args[2:]
def flag(name):
    return args[args.index(name) + 1] if name in args else None
def session(selector):
    if selector.startswith("block:"):
        return next((s for s, v in state.items() if any(b["block_id"] == selector for b in v["blocks"])), None)
    return selector if selector in state else None
if "-s" in args:
    home = session(flag("-s"))
    if home is None:
        sys.exit("no such session")
out = None
if args[:3] == ["api", "call", "target.resolve"]:
    query = json.loads(args[3])
    assert query["kinds"] == ["session"] and len(query["queries"]) == 1
    selector = query["queries"][0]
    found = session(selector)
    result = {"query": selector, "status": "not_found"}
    if found:
        result.update(status="resolved", target={"kind":"session", "session_id":found, "label":state[found]["label"]})
    out = {"results": [result]}
elif args[0] == "ls":
    out = {"sessions": [{"session_id": s, "label": v["label"]} for s, v in state.items()]}
elif args[:2] == ["block", "ls"]:
    out = {"blocks": state[home]["blocks"]}
elif args[:2] == ["block", "rename"]:
    for v in state.values():
        for b in v["blocks"]:
            if b["block_id"] == args[2]:
                b["label"] = args[3]
elif args[:2] == ["block", "close"]:
    for v in state.values():
        v["blocks"] = [b for b in v["blocks"] if b["block_id"] != args[2]]
elif args[0] == "new":
    state["01made"] = {"label": args[1], "blocks": [{"block_id": "block:shell", "label": "", "window_id": "window:0"}]}
    out = {"session_id": "01made"}
elif args[0] in ("split", "run") or args[:2] == ["window", "new"]:
    if os.path.exists(os.path.join(here, "refuse")):
        sys.exit("no room")
    blocks = state[home]["blocks"]
    if args[0] == "split":
        assert any(b["block_id"] == flag("-b") for b in blocks)
    made = "block:%d" % (len(open(os.path.join(here, "calls")).readlines()))
    blocks.append({"block_id": made, "label": flag("--label"), "window_id": "window:1"})
    out = {"block_ids": [made], "window_id": "window:1"}
elif args[0] == "focus":
    assert any(b["block_id"] == args[-1] for b in state[home]["blocks"])
json.dump(state, open(os.path.join(here, "state.json"), "w"))
if out is not None:
    print(json.dumps(out))
"#;

    fn fake(
        name: &str,
        state: serde_json::Value,
    ) -> (agent_client::test_home::Scratch, PathBuf, PathBuf) {
        let (fixture, dir) = crate::testing::fixture();
        let dir = dir.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("rex");
        crate::testing::script(&bin, FAKE);
        std::fs::write(dir.join("state.json"), state.to_string()).unwrap();
        (fixture, bin, dir)
    }

    fn block(id: &str, label: &str) -> serde_json::Value {
        serde_json::json!({"block_id": id, "label": label, "window_id": "window:1"})
    }

    fn labels(dir: &Path, session: &str) -> Vec<String> {
        let state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("state.json")).unwrap()).unwrap();
        state[session]["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["label"].as_str().unwrap().to_owned())
            .collect()
    }

    fn mark_window(file: &Path, id: &str, bot: &str) {
        std::fs::write(
            file,
            serde_json::json!({"windows": [{
                "bot": bot, "pid": std::process::id(), "used_ms": 1,
                "place": {"multiplexer": "rex", "session": id}
            }]})
            .to_string(),
        )
        .unwrap();
    }

    #[test]
    fn a_fleet_never_closes_or_reuses_a_switched_or_unconfirmed_task() {
        use crate::mux::Layout;
        let (_fixture, bin, dir) = fake(
            "switched",
            serde_json::json!({
                "session:desk": {"label":"shop", "blocks":[
                    block("block:mine", "shop.fix"), block("block:task", "shop.docs"),
                    block("block:a", "shop.dup"), block("block:b", "shop.dup"),
                    block("block:custom", "my notes")
                ]}
            }),
        );
        let file = dir.join("markers.json");
        let home = super::resolve(&bin, None, "block:mine").unwrap();
        let mut rex = super::Rex::open(bin, None, "shop", Some(home))
            .unwrap()
            .showing(Some("shop.lead".into()), Some(file.clone()));
        rex.here = true;
        let mut layout = Layout::new(Box::new(rex));
        // /switch shop.lead in the task pane before the first mark.
        layout.adopt_own("shop.lead");
        layout.close("shop.fix");
        assert!(layout.focus("shop.fix").is_err());
        layout.focus("shop.lead").unwrap();
        // An adopted ID cannot outlive a switch in another pane, even
        // though Rex sends no event invalidating the raw block listing.
        mark_window(&file, "block:task", "shop.docs");
        assert!(!layout.show("shop.docs", "docs", &[]).unwrap());
        mark_window(&file, "block:task", "shop.other");
        layout.close("shop.docs");
        assert!(layout.focus("shop.docs").is_err());
        layout.focus("shop.other").unwrap();
        // A matching live marker allows focus, not cleanup of a custom
        // pane, a dead marker or two ambiguous lookalikes.
        mark_window(&file, "block:custom", "shop.notes");
        layout.focus("shop.notes").unwrap();
        layout.close("shop.notes");
        std::fs::remove_file(&file).unwrap();
        layout.close("shop.docs");
        layout.close("shop.dup");
        assert!(layout.focus("shop.dup").is_err());
        assert_eq!(
            labels(&dir, "session:desk"),
            ["shop.fix", "shop.docs", "shop.dup", "shop.dup", "my notes"]
        );
        let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
        assert!(
            !calls.contains("block close") && !calls.contains("rename"),
            "{calls}"
        );
    }

    #[test]
    fn showing_yourself_keeps_the_selector_until_the_replacement_exists() {
        use crate::mux::{Layout, Placement};
        let (_fixture, bin, dir) = fake(
            "replace",
            serde_json::json!({
                "session:desk": {"label":"desk", "blocks":[
                    block("block:me", "shop.fix"), block("block:lead", "shop.lead")
                ]}
            }),
        );
        let home = super::resolve(&bin, None, "block:me").unwrap();
        let rex = super::Rex::open(bin, None, "shop", Some(home))
            .unwrap()
            .showing(Some("shop.fix".into()), None);
        let mut layout = Layout::new(Box::new(rex));
        for placement in [
            Placement::Window,
            Placement::Split {
                side: "right".into(),
                beside: "shop.lead".into(),
            },
        ] {
            let before = layout.kept();
            std::fs::write(dir.join("refuse"), "").unwrap();
            let place = |layout: &mut Layout| {
                layout.place("shop.fix", "fix", &["sonny".into()], &placement)
            };
            assert!(place(&mut layout).is_err());
            assert_eq!(before, layout.kept());
            layout.focus("shop.fix").unwrap();
            std::fs::remove_file(dir.join("refuse")).unwrap();
            place(&mut layout).unwrap();
            assert_ne!(before, layout.kept());
            layout.close_others("shop.fix");
            layout.focus("shop.fix").unwrap();
            assert_eq!(labels(&dir, "session:desk"), ["shop.lead", "shop.fix"]);
        }
    }

    #[test]
    fn a_named_split_follows_another_agents_marker_not_a_lookalike_label() {
        use crate::mux::{Layout, Placement};
        use serde_json::json;
        let (_fixture, bin, dir) = fake(
            "anchor",
            json!({
                "session:desk": {"label":"desk", "blocks":[
                    block("block:me", "shop.fix"), block("block:decoy", "shop.lead"),
                    block("block:lead", "my notes")
                ]}
            }),
        );
        let file = dir.join("markers.json");
        let mark = |id: &str| mark_window(&file, id, "shop.lead");
        let home = super::resolve(&bin, None, "block:me").unwrap();
        let rex = super::Rex::open(bin, None, "shop", Some(home))
            .unwrap()
            .showing(Some("shop.fix".into()), Some(file.clone()));
        let mut layout = Layout::new(Box::new(rex));
        let split = Placement::Split {
            beside: "shop.lead".into(),
            side: "right".into(),
        };
        let place =
            |layout: &mut Layout| layout.place("shop.docs", "docs", &["sonny".into()], &split);
        mark("block:elsewhere");
        assert!(place(&mut layout).is_err());
        assert_eq!(
            labels(&dir, "session:desk"),
            ["shop.fix", "shop.lead", "my notes"]
        );
        mark("block:lead");
        place(&mut layout).unwrap();
        let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
        assert!(
            calls.contains("split -b block:lead --split right -s block:me"),
            "{calls}"
        );
        assert_eq!(
            labels(&dir, "session:desk"),
            ["shop.fix", "shop.lead", "my notes", "shop.docs"]
        );
    }

    /// Run in a child so the process environment, including HOME and the
    /// fake binary, is private to the test. No live terminal is touched.
    #[test]
    fn a_rex_terminal_follows_its_block_not_its_original_session() {
        use crate::mux;
        use serde_json::json;
        let name = "rex::tests::a_rex_terminal_follows_its_block_not_its_original_session";
        let Some(dir) = std::env::var_os("SONNY_REX_TEST").map(PathBuf::from) else {
            let (_fixture, bin, dir) = fake(
                "transfer",
                json!({
                    "session:first": {"label": "shop", "blocks": [block("block:mine", "my notes")]},
                    "session:next": {"label": "desk", "blocks":[]},
                }),
            );
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("REX", bin)
                .env("HOME", &dir)
                .env("SONNY_REX_TEST", &dir)
                .env("REX_BLOCK", "block:mine")
                .args(["--exact", name, "--nocapture"]);
            let out = agent_client::process::output(&mut command).unwrap();
            assert!(
                out.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
            let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
            assert!(calls.contains("window new -s block:mine"), "{calls}");
            assert!(calls.contains("focus -s block:mine"), "{calls}");
            assert!(
                calls.contains("split -b block:mine --split right -s block:mine"),
                "{calls}"
            );
            assert!(
                !calls
                    .lines()
                    .any(|c| c.starts_with("ls ") || c.starts_with("new ")),
                "{calls}"
            );
            return;
        };
        assert_eq!(super::find(), Some(dir.join("rex")));
        let socket = dir.join("sock");
        let mut layout = mux::here(&socket, "shop", "shop.lead", None).expect("a live block");
        let agent_place = mux::Marker::agent(
            &socket,
            "shop",
            "shop.fix",
            true,
            None,
            Some(Some(mux::Place::Rex {
                session: "block:lead".into(),
                host: None,
            })),
        )
        .unwrap()
        .known();
        assert_eq!(agent_place, Some(Some(layout.kept())));
        let rex = super::Rex::here(dir.join("rex"), None, "shop").unwrap();
        let watch = mux::Backend::watch(&rex).unwrap();
        let close = |id| {
            (watch.heard)(&json!({"type":"session_event","payload":{"event":{
                "type":"block_closed","payload":{"block_id":id}
            }}}))
        };
        assert_eq!(close("block:mine"), mux::Heard::Moved);
        assert_eq!(close("block:other"), mux::Heard::Changed);
        assert!(layout.here());
        layout.adopt_own("shop.lead");
        assert_eq!(labels(&dir, "session:first"), ["my notes"]);
        mux::Marker::lead(&socket, "shop", "shop.lead", Some(layout.kept()))
            .unwrap()
            .mark();
        let chain = ["shop.lead".to_owned()];
        let where_now = || mux::aim(&socket, "shop", &chain, None).map(|aim| aim.said("shop"));
        assert_eq!(where_now().unwrap(), "Rex, session session:first");
        let state = dir.join("state.json");
        let moved = json!({
            "session:first": {"label":"shop", "blocks":[block("block:other", "shop.lead")]},
            "session:next": {"label":"desk", "blocks":[block("block:mine", "my notes")]},
        });
        std::fs::write(&state, moved.to_string()).unwrap();
        assert_eq!(where_now().unwrap(), "Rex, session session:next");
        layout.fresh();
        let sonny = ["sonny".to_owned()];
        layout.show("shop.fix", "fix", &sonny).unwrap();
        layout.focus("shop.fix").unwrap();
        let mut agent = mux::for_agent(&socket, "shop", &chain, None).unwrap();
        let split = mux::Placement::Split {
            side: "right".into(),
            beside: "shop.lead".into(),
        };
        agent.place("shop.docs", "docs", &sonny, &split).unwrap();
        assert_eq!(labels(&dir, "session:first"), ["shop.lead"]);
        assert_eq!(
            labels(&dir, "session:next"),
            ["my notes", "shop.fix", "shop.docs"]
        );
        let mut gone = moved;
        gone["session:next"]["blocks"] = json!([]);
        std::fs::write(&state, gone.to_string()).unwrap();
        assert!(where_now().is_err());
        assert!(mux::for_agent(&socket, "shop", &chain, None).is_err());
        assert!(mux::here(&socket, "shop", "shop.lead", None).is_none());
        assert!(layout.show("shop.new", "new", &sonny).is_err());
        assert_eq!(labels(&dir, "session:first"), ["shop.lead"]);
    }

    #[test]
    fn remote_tasks_count_and_close_only_by_their_own_block() {
        use crate::mux::{self, Marker, Place, Room, Shown};
        use std::sync::Arc;

        let Some(dir) = std::env::var_os("SONNY_REX_REMOTE").map(PathBuf::from) else {
            let (_fixture, bin, dir) = fake(
                "remote",
                serde_json::json!({
                    "session:desk": {"label":"shop", "blocks":[block("block:child", "shop.fix")]}
                }),
            );
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("REX", bin)
                .env("HOME", &dir)
                .env("AGENT_TEST_HOME", "1")
                .env("SONNY_REX_REMOTE", &dir)
                .args([
                    "--exact",
                    "rex::tests::remote_tasks_count_and_close_only_by_their_own_block",
                    "--nocapture",
                ]);
            for block in ["", "block:child"] {
                let out = agent_client::process::output(command.env("REX_BLOCK", block)).unwrap();
                let stdout = String::from_utf8_lossy(&out.stdout);
                assert!(
                    out.status.success() && stdout.contains("1 passed"),
                    "{stdout}\n{}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
            assert!(calls.lines().all(|c| c.starts_with("-S elsewhere ")));
            assert_eq!(calls.matches("block close").count(), 1, "{calls}");
            assert!(calls.contains("block close block:child -s session:desk"));
            return;
        };
        assert_eq!(super::find(), Some(dir.join("rex")));
        let socket = dir.join("sock");
        let server = Some("elsewhere");
        let mut fleet = mux::here(&socket, "shop", "shop.lead", server).unwrap();
        let given = Place::decode(&Place::encode(&Some(fleet.kept())));
        let bot = "shop.fix";
        let task = |host, place| Marker::agent(&socket, "shop", bot, true, host, place).unwrap();
        // A controller switching agents keeps --rex-host. Its own local
        // block cannot identify a window on the remote server.
        assert_eq!(task(server, given.clone()).known(), given);
        if super::block().is_none() {
            // A lost child block must not copy the parent's selector.
            let parent = Place::Rex {
                session: "block:parent".into(),
                host: Some("elsewhere".into()),
            };
            assert_eq!(task(None, Some(Some(parent))).known(), Some(None));
            return;
        }
        // Even the same block ID on a different server cannot authorize a close.
        task(None, None).mark();
        fleet.close(bot);
        assert_eq!(labels(&dir, "session:desk"), [bot]);

        // A new task receives only --window-place. Its live marker now
        // counts against the limit, even on the fleet's cached listing.
        let mut child = task(None, given);
        assert_eq!(
            child.known(),
            Some(Some(Place::Rex {
                session: "block:child".into(),
                host: Some("elsewhere".into()),
            }))
        );
        child.mark();
        let room = Room {
            most: 1,
            project: "shop".into(),
            mine: [bot.into()].into(),
            keep: Default::default(),
            used: Arc::new(|_| None),
            held: Arc::new(|_| false),
        };
        assert_eq!(
            fleet
                .show_task("shop.next", "next", &[], &room, false)
                .unwrap(),
            Shown::NoRoom
        );
        fleet.close(bot);
        assert!(labels(&dir, "session:desk").is_empty());
    }

    #[test]
    fn only_a_matching_resolved_session_counts_and_the_host_is_explicit() {
        let (_fixture, bin, dir) = fake(
            "resolve",
            serde_json::json!({
                "session:remote":{"label":"desk", "blocks":[block("block:mine", "shop.lead")]}
            }),
        );
        let rex = super::Rex::here(bin.clone(), Some("elsewhere"), "shop").unwrap();
        assert!(!rex.here);
        assert_eq!(rex.session, "session:remote");
        let remote = super::resolve(&bin, Some("elsewhere"), "session:remote").unwrap();
        assert_eq!(remote.id, "session:remote");
        let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
        assert!(calls.lines().all(|c| c.starts_with("-S elsewhere ")));
        for bad in ["", "mine", "block:", "desk", "session:"] {
            assert!(super::resolve(&bin, None, bad).is_err());
        }
        assert_eq!(std::fs::read_to_string(dir.join("calls")).unwrap(), calls);
        for response in [
            "{}",
            r#"{"results":[{"query":"block:mine","status":"ambiguous"}]}"#,
            r#"{"results":[{"query":"block:wrong","status":"resolved","target":{"kind":"session","session_id":"session:remote"}}]}"#,
            r#"{"results":[{"query":"block:mine","status":"resolved","target":{"kind":"block","session_id":"session:remote"}}]}"#,
        ] {
            crate::testing::script(&bin, &format!("#!/bin/sh\necho '{response}'\n"));
            assert!(super::resolve(&bin, None, "block:mine").is_err());
        }
    }

    #[test]
    fn a_lead_opened_from_another_gets_a_session_of_its_own() {
        let (_fixture, bin, dir) = fake(
            "lead",
            serde_json::json!({"01ws": {"label": "ws", "blocks": [block("block:ws", "ws.lead")]}}),
        );
        let rex = super::Rex::open(bin, None, "web", None).unwrap();
        let mut layout = crate::mux::Layout::new(Box::new(rex));
        let sonny = ["sonny".to_owned(), "--agent".into(), "web.lead".into()];
        assert!(layout.show("web.lead", "lead", &sonny).unwrap());
        // The shell the session came with goes; the other lead's is left.
        assert_eq!(labels(&dir, "01made"), ["web.lead"]);
        assert_eq!(labels(&dir, "01ws"), ["ws.lead"]);
        let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
        assert!(calls.contains("new web --json"), "{calls}");
        assert!(
            calls.contains(
                "window new -s 01made --shell=none --focus=false --json -- sonny --agent web.lead"
            ),
            "{calls}"
        );
        // Opened again, the lead's Sonny is there already.
        let rex = super::Rex::open(dir.join("rex"), None, "web", None).unwrap();
        let mut layout = crate::mux::Layout::new(Box::new(rex));
        assert!(!layout.show("web.lead", "lead", &sonny).unwrap());
    }

    #[test]
    fn another_project_s_lead_gets_its_own_session_never_the_one_it_was_shown_in() {
        // Its lead was shown in the caller's session.
        let (_fixture, bin, _dir) = fake(
            "own",
            serde_json::json!({"01ws": {"label": "desk", "blocks": [block("block:web", "web.lead")]}}),
        );
        let rex = super::Rex::own(bin, None, "web").unwrap();
        assert!(crate::mux::Backend::made(&rex));
        assert_eq!(rex.session, "01made");
    }

    #[test]
    fn an_agent_floats_over_the_window_it_is_put_beside() {
        let (_fixture, bin, dir) = fake(
            "float",
            serde_json::json!({"01home": {"label": "graft", "blocks": [block("block:task", "graft.fix")]}}),
        );
        let rex = super::Rex::open(bin, None, "graft", None).unwrap();
        let mut rex = crate::mux::Layout::new(Box::new(rex));
        let sonny = ["sonny".to_owned(), "--agent".into(), "graft.docs".into()];
        let float = crate::mux::Placement::Split {
            side: "float".into(),
            beside: "graft.fix".into(),
        };
        rex.place("graft.docs", "docs", &sonny, &float).unwrap();
        let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
        let split = (calls.lines())
            .position(|c| c.starts_with("split "))
            .expect("split");
        let calls: Vec<&str> = calls.lines().skip(split).take(2).collect();
        // Split beside the window, then floated, as Rex floats a block
        // only in its own window.
        assert!(
            calls[0].starts_with("split -b block:task --split right")
                && calls[0].contains("--label graft.docs --shell=none"),
            "{calls:?}"
        );
        assert!(
            calls[1].starts_with(r#"api call -s 01home session.float_block {"block_id":"block:"#)
                && calls[1].ends_with(r#""bounds":[0.1,0.1,0.8,0.8]}"#),
            "{calls:?}"
        );
    }

    #[test]
    fn a_task_opens_in_its_leads_session_and_closes_there() {
        // The lead was opened in a session named for something else; a
        // session labelled with the project is a stray.
        let (_fixture, bin, dir) = fake(
            "home",
            serde_json::json!({
                "01home": {"label": "home", "blocks": [block("block:lead", "graft.lead")]},
                "01stray": {"label": "graft", "blocks": []},
            }),
        );
        let rex = super::Rex::open(bin, None, "graft", None).unwrap();
        assert_eq!(
            (rex.session.as_str(), rex.name.as_str()),
            ("01home", "home")
        );
        assert!(!rex.here);
        let markers = dir.join("markers.json");
        let mark = || {
            let state: serde_json::Value =
                serde_json::from_slice(&std::fs::read(dir.join("state.json")).unwrap()).unwrap();
            let id = state["01home"]["blocks"][1]["block_id"].as_str().unwrap();
            mark_window(&markers, id, "graft.fix");
        };
        let mut rex = crate::mux::Layout::new(Box::new(rex.showing(None, Some(markers.clone()))));

        let sonny = ["sonny".to_owned(), "--agent".into(), "graft.fix".into()];
        let below = crate::mux::Placement::Split {
            side: "below".into(),
            beside: "graft.lead".into(),
        };
        rex.place("graft.fix", "fix", &sonny, &below).unwrap();
        let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
        let split = (calls.lines()).find(|c| c.starts_with("split ")).unwrap();
        assert!(
            split.starts_with("split -b block:lead --split below")
                && split.contains("-s 01home --label graft.fix --shell=none")
                && split.ends_with("-- sonny --agent graft.fix"),
            "{split}"
        );
        // Placed again, the old block makes way.
        mark();
        rex.place("graft.fix", "fix", &sonny, &below).unwrap();
        assert_eq!(labels(&dir, "01home"), ["graft.lead", "graft.fix"]);
        let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
        // Checking for a second lead may list the stray session. No
        // placement or mutation should land there.
        assert!(
            calls
                .lines()
                .all(|c| !c.contains("01stray") || c.starts_with("block ls "))
        );
        // A bare ID is looked up in the shell's own session, maybe another.
        assert!(
            calls
                .lines()
                .filter(|c| c.starts_with("block close"))
                .all(|c| c.ends_with("-s 01home"))
        );

        // The task done, its block goes; the lead's stays.
        mark();
        rex.close("graft.fix");
        assert_eq!(labels(&dir, "01home"), ["graft.lead"]);
    }
}
