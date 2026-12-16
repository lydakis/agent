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

The app embeds a copy of the matching Sonny helper. After upgrading the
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

## Try the offline demo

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
  model behind the sample conversations. User defaults retain tab and pane
  metadata including agent identifiers, host aliases, titles and folders.
  Drafts, transcripts and margin bodies are kept in memory only.

## Attach to a host

Choose **Workspace > Hosts**. Select this Mac or enter an existing SSH
config alias. The host must already have its daemon and Sonny tool host
running. For SSH, this revision of `sonny` must be on the noninteractive
shell path. Use a host with an already trusted key. SSH uses `-T`, batch
mode and strict host verification with key updates and forwarding disabled.
Reconnect explicitly after launch.
Existing Sonny Link arrangements stay on the host.

Each operation sends one JSON request on stdin to `sonny app` and reads
one JSON reply on stdout. Remote requests run the same helper via SSH.
The helper reads the host's store identity, checks the conversation name
and bot id, and routes messages and answers to that existing agent.
Submitting to an active agent steers its turn. If delivery is uncertain,
refresh before retrying. A tab never creates a replacement agent.

**Pin Agent** on a title or task and `/pin` use Sonny's numbered per-store
pins, shared with the TUI and shown in Projects. They are independent of
the workspace tiles. Unavailable pins remain until explicitly removed.

## Scope

History is paged. The client shows user and assistant text and tool names.
It waits for submissions it made and refreshes while visible. Work started
elsewhere, questions, projects and other snapshots can need manual refresh.
Task filtering covers loaded pages. Use **Load more** to fetch the next
host page. Sky is a snapshot and Commons is read-only. The terminal still
handles approvals, live margin templates, linked notes, session creation,
full tool details and the wider slash-command set.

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
waits for the response and reads both histories to check isolation. It does
not test remote shell setup, host provisioning or a real model.
