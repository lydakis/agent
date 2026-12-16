# Sonny for macOS

An experimental SwiftUI and AppKit client for existing Sonny leads and tasks.
Building from a checkout requires macOS 15+, Swift 6.2 or newer and the repository's Rust toolchain.

## Install with Homebrew

Starting with the first stable release that includes this formula, use
macOS 15 or later and Xcode 26 or later with Swift 6.2+. Homebrew checks
for full Xcode before building. Check the selected version with
`xcodebuild -version`. Homebrew builds the app
locally and installs the matching terminal Sonny and Agent dependencies.

```sh
brew install --formula lydakis/agent/sonny-mac
sonny-mac
```

If Homebrew asks you to trust this tap, review it before running
`brew trust lydakis/agent`. The app uses a local ad hoc signature.
It needs no Apple signing identity and has no notarization.

The launcher opens the app in Homebrew's managed installation.
To reveal it in Finder, run
`open -R "$(brew --prefix lydakis/agent/sonny-mac)/libexec/Sonny.app"`.
You can keep it in the Dock. No copy to Applications is required.
Use the terminal client first to set up a real project and start its
daemon. The app opens existing conversations.

Quit the app before upgrading. Update the terminal packages and app together.

```sh
sonny upgrade
sonny-mac
```

The app embeds a copy of the matching Sonny helper and records Homebrew’s
stable Agent path so starting a local task works from Finder. After upgrading the
terminal packages, `sonny upgrade` separately upgrades an installed Mac app.
A failed Swift build reports a warning and leaves the terminal upgrade in place.
Run the command again to retry. Terminal-only installs and upgrades do not
build the app or require Swift.

## Build from a checkout

From the repository root, run

```sh
sonny/mac/package.sh
open .local/Sonny.app
```

The local development bundle is ad hoc signed. It contains the Swift client,
a Rust Sonny helper, and the portrait from Sonny's terminal welcome.

## Use the workspace

A normal launch opens an empty launcher until you select a host. Only
**Connect** or **Workspace > Hosts** adds one. The app remembers your
choices and reconnects at launch. Select **Disconnect** to forget a host.
There is no automatic connection to every configured destination.

For an offline tour with synthetic data only, use
`open -n .local/Sonny.app --args --demo`. Demo mode skips host discovery,
never connects and keeps its layout separate from real conversations.

- **New** or ⌘T reuses one launcher. Type a lead name or pick a project.
  **Projects** and **View all** open the full page with task disclosures.
  When Projects is already beside the launcher, that pane supplies the list.
  A blank start page stays out of Recents.
- **Add** or ⇧⌘T opens a peer pane in this workspace. Drag the dots to
  reorder, drag the gap to resize, click the dash to minimize and click a
  thumbnail to restore. ⌘W closes a view. No pane operation stops an agent.
- ⌘D pins a workspace with its layout. ⌘K searches tabs. ⇧⌘S toggles the
  sidebar. ⇧⌘M minimizes a pane. ⇧⌘P goes to the full Projects page.
- In Atlas, click the checklist to open Tasks. Select a task to open it
  alongside. Its return arrow opens its lead. The right sidebar icon shows
  the focused conversation's margin. Other pages hide it until you focus a
  conversation again. Try the question count and the context footer.
- Demo messages and demo agent pins are local to this run. There is no
  model behind the sample conversations. In normal use, the app saves tab and pane
  metadata including agent identifiers, host aliases, titles and folders.
  Drafts, transcripts and margin bodies are kept in memory only.

## Attach to a host

Select **This Mac**, an existing Sonny destination, or an SSH alias. The host
needs the matching build of Sonny, a running daemon and its tool host.
The macOS app cannot update a remote installation. Use an already trusted
SSH destination with noninteractive authentication.

The app reads the host and executable path from `[sonny.links.NAME]` using
the local helper. It never starts a link. For an alias without a configured
`command`, it checks the remote PATH with common Homebrew and user bin
directories appended. The configured command is a single executable path.

Each connected host runs one persistent `sonny app` process. SSH uses
`-T`, batch mode, strict verification, no host key updates or forwarding,
and 15-second keepalives. The helper subscribes before announcing readiness.
It multiplexes requests by ID and pushes change notices over the same stdio
stream. The app rereads affected conversations and visible task lists,
including work started elsewhere. Transcript reads use the last known node
to fetch new entries. File-backed notes, Commons and pin changes are checked
on the host every two seconds. On disconnect, the app reconnects with backoff
and rebuilds its views. It never automatically replays a write whose outcome
is unknown. Check the conversation or thread before retrying.

**Pin Agent** on a title or task and `/pin` use Sonny's numbered per-store
pins, shared with the TUI and shown in Projects. They are independent of
the workspace tiles. Unavailable pins remain until explicitly removed.

## Scope

- Use the plus on an existing lead to start a named lead in that project or
  a child task with a brief. The host supplies project defaults. This client
  does not provision hosts, configure roles or create project folders.
- Send to an active conversation to steer it. Answer questions in the
  footer and review pending manual approvals in the conversation. Check the
  displayed rule before granting persistent permission.
- Select a tool call or result to load its recorded JSON. Oversized history
  items retain the daemon's notice. History and task lists are paged.
  Task search covers loaded pages. **Load more** fetches another host page.
- The focused margin renders the agent's text, files, linked notes and live
  templates on its host. Sky shows lead and task activity. Commons supports
  new threads and replies as `person`. The graphical client does not implement
  the complete terminal command set, board management or all note interactions.

## Local verification

Run the Swift tests and the host tests from the repository root.

```sh
swift test --package-path sonny/mac
cargo build --locked -p agent-runtime -p sonny --bins
AGENT_TEST_RUNTIME=1 SONNY_TEST_BIN_DIR=.local/target/debug python3 -m unittest tests.test_sonny_app
```

The optional SSH integration test uses uv to provide AsyncSSH just for the
fixture. It runs the native Swift bridge through macOS OpenSSH. The server
binds only to an ephemeral loopback port, accepts one temporary identity
and runs only the built `sonny app` helper. The client gets its own SSH
configuration and known hosts file. There is no system SSH service to start.

```sh
AGENT_TEST_RUNTIME=1 SONNY_TEST_BIN_DIR=.local/target/debug PYTHONPATH=. \
  uv --no-config --no-cache run --isolated --with asyncssh==2.24.2 python sonny/mac/Tests/loopback.py
```

Both integration suites use a temporary home, disposable daemon store and
scripted model. The SSH test discovers a lead and task, submits to the task,
waits for the response and reads both histories over one SSH session.
It verifies a second client's changes arrive, drops the connection and
checks automatic recovery without replaying the send. Remote shell setup,
host provisioning and real models are outside this test.
