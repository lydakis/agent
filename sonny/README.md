# Sonny

Open Sonny in a project folder to talk to its **lead**. The lead can start tasks in parallel, follow their progress, and bring their questions and approvals into your conversation. [Agent](../README.md) keeps the conversations running when you close the window.

[Install](#install) · [First run](#first-run) · [How it works](#how-it-works) · [Controls](#everyday-controls) · [Permissions](#permissions) · [Full reference](REFERENCE.md)

## Why Sonny

The default view shows what agents say to you. Use `/verbose` to see their tool calls, `/projects` to move between folders, or `/side` to ask a question while a task keeps working.

<p align="center">
  <img src="../docs/sonny/words-only.png" width="760" alt="Sonny's clean words-only view: the lead hands two checks to parallel tasks and reports the results without noisy tool logs.">
</p>

## Install

### Homebrew (macOS and Linux)

```sh
brew install lydakis/agent/sonny
```

Builds Sonny from source and installs the matching `agent` daemon and `ripgrep`. (If Homebrew flags the tap as untrusted, run `brew trust lydakis/agent` first.) Running `sonny setup` installs Sonny's pinned `agent-browser` and `agent-desktop` binaries automatically.

### Static installer (Linux x86_64 / aarch64)

Downloads the latest static release, verifies its SHA-256 checksum (and GitHub build attestation if `gh` is signed in), links `sonny` into `~/.local/bin`, and installs missing `bubblewrap` and `ripgrep` packages:

```sh
curl -fsSL https://raw.githubusercontent.com/lydakis/agent/main/install.sh | sh
```

Ensure `~/.local/bin` is on your `PATH`. Options: `PREFIX=...` (install path), `SONNY_VERSION=...` (pin a release), `SONNY_PACKAGES=0` (skip system packages). Inspect [install.sh](../install.sh) before running.

### Upgrading

```sh
sonny upgrade
```

Updates Homebrew, static, or nightly installs, seamlessly swaps the running daemon (running turns park and continue), updates companions, and reopens open Sonny windows in place with your unsent draft intact. See [upgrading](../docs/SONNY.md#upgrading).

### Nightly builds

Build Sonny and its matching daemon directly from `main`:

```sh
brew unlink sonny  # if stable Sonny is installed
brew install lydakis/agent/sonny-nightly
```

Update anytime with `brew update && brew reinstall lydakis/agent/sonny-nightly`: reinstall fetches current `main` even when the formula's version has not changed, so no `--HEAD` is needed. Check built commits with `sonny --version` and `sonny agent --version`.

### Build from source

With the [pinned Rust toolchain](../rust-toolchain.toml):

```sh
cargo install --locked --path .
cargo install --locked --path sonny
export AGENT_BIN="$HOME/.cargo/bin/agent"
```

Cargo builds require `AGENT_BIN` so Sonny never picks up an unrelated `agent` on `PATH`. Use `sonny agent ARGS` to invoke the exact daemon CLI Sonny uses.

## First run

Open Sonny inside your project directory:

```sh
sonny
```

On first run, setup detects existing credentials (ChatGPT/Codex logins, AWS profiles, or API keys), ranks available models, and offers to import MCP servers from Claude Code, Codex, OpenCode, or Kiro. Revisit setup anytime with `sonny setup` or adjust settings with `/config`. See [provider setup](REFERENCE.md#provider-setup) for non-interactive flags.

Give your lead parallel work right away:

> Fix the failing tests and have another agent check the README examples.

Closing the window leaves the daemon and every running turn alive. Reopen `sonny` in the same folder anytime to return to the lead you last messaged.

<p align="center">
  <img src="../docs/sonny/task-ask-in-lead.png" width="760" alt="A task asks a question directly inside the lead's window with numbered options.">
</p>

## How it works

### Leads, tasks, and projects

- **One lead per folder (or several):** Opening `sonny` connects to `<project>.lead` (or, with `[sonny] opens = "NAME"`, to that agent from any folder; `sonny .` is always the folder's lead). Start extra peer leads with `sonny --new-lead [NAME]`, switch agents with `/switch`, or jump across all projects with `/projects` (`←` on an empty composer).
- Tasks in a Git repository get their own worktree by default. A task can also work in the project folder or an empty folder. Rex, Herdr and cmux can display tasks in separate tabs. [Workspace choices](REFERENCE.md#creating-an-agent) · [Terminal layout](REFERENCE.md#terminal-layout)
- **At-a-glance status:** The side pane shows active tasks, plans, and live notes beside your chat. Press `/status` for the full grouped view (`Needs you`, `Failed`, `Working`, `Idle`, `Done`), or `/sky` for a live constellation map and replay of your entire fleet.

### Decisions, side chats, and focus

- **Structured decisions (`ask`):** When an agent hits a fork in the road, it presents a numbered decision card with trade-offs, a recommendation, and clear behavior (reversible choices can proceed after a deadline; irreversible ones wait for you). Click an option, type a number, or reply in your own words.
- **Mid-turn forks (`/side`):** Ask a copy of the current agent a quick question beside the main chat without interrupting its running turn.
- **Focus mode (`/zen FOCUS`):** Quiet everything except one topic; the lead holds unrelated updates until you exit `/zen`.
- **Live margin notes:** Agents pin state (open PRs, CI status, checklists, live Jinja templates reading sources or files) in the margin beside the chat.

### Beyond one conversation

The lookout delivers task updates and can follow external sources such as CI or chat. Automations can start an agent on a schedule or when a file changes. Agents share memory, skills and boards across projects, and can use MCP servers or a linked machine through Sonny. [Background tools and links](../docs/SONNY.md) · [Lookout sources and filters](../docs/LOOKOUT.md)

## Everyday controls

| Action | Control |
| --- | --- |
| Send a message, or steer a running turn | `Enter` |
| Queue a message behind the running turn | `Tab` while running |
| Insert a newline | `Alt-Enter` or `Ctrl-J` (`Shift-Enter` in supported terminals) |
| Interrupt the running turn | `Esc` |
| Boost effort for the next message | `Alt-T` (or `Ctrl-X`) |
| Run a local shell command and share output | `!COMMAND` |
| See tasks that need you | `/status` |
| Switch to another agent or project | `/switch` or `/projects` |
| Pause or resume agents across all projects | `/pause REASON` or `/resume` |

Type `/` for available commands, or press `?` in an empty composer for keyboard shortcuts.

Side chats inherit the agent's tools by default; set `[sonny] side_chat = "answer"` in `~/.agent/config.toml` for read-only Q&A. See [all commands](REFERENCE.md#commands).

## Permissions

The default **Auto** mode confines commands and writes to the sandbox and sends escalations to the reviewer. Open `/permissions` to choose who approves calls, switch to read-only, or enable full access. A change applies to this agent and its descendants. Busy agents switch after their current turn. [Auto review and handoffs](REVIEWER.md#how-auto-works-today)

### What the sandbox closes

The sandbox restricts writes and command execution, not reads of files your user can read (except `~/.agent/keys`, Sonny's pinned programs, and folders you list in `[sandbox] unreadable`). Workspace modes allow network access by default. Read the [full sandbox boundaries](REFERENCE.md#what-the-sandbox-closes) before exposing an agent to untrusted content, and see [how Auto review works](REVIEWER.md).

## Configuration

- **Global settings:** `~/.agent/config.toml` (edit interactively with `/config`)
- **Credentials:** `~/.agent/keys/env` (`0600`, readable only by you)
- **Project overrides:** `.agents/project.toml`

### Profiles for leads and tasks

Customize the shipped `lead` and `task` profiles in `~/.agents/agents` (or `.agents/agents` per project), or create your own using `extends: lead` (like the shipped `superlead` profile). Sonny preserves your edits and offers merges on upgrade. See [profiles and project overrides](REFERENCE.md#profiles-for-leads-and-tasks).

### Effort for leads and tasks

Configure default models, effort levels, speed tiers, display preferences, and terminal layouts globally or per project in the [settings table](REFERENCE.md#effort-for-leads-and-tasks).

## Integrations and further reading

- **[Sonny reference](REFERENCE.md):** complete guide to controls, views, margin templates, settings, and layouts.
- **[Automations, memory, commons, MCP & links](../docs/SONNY.md):** deep dive into Sonny's background capabilities.
- **[Lookout](../docs/LOOKOUT.md):** event routing, external sources, filters, and digests.
- **[Terminal layout](REFERENCE.md#terminal-layout):** Rex, Herdr, and cmux integration.
- **[Feature history](FEATURES.md):** what shipped, changed, or retired and why.
- **[Documentation index](../docs/README.md):** Agent runtime, CLI, design, and benchmarks.

### T3 Code

Run `sonny acp` as a local ACP provider in T3 Code to open project leads and nested task threads directly inside T3 Code. See [T3 Code setup](REFERENCE.md#t3-code).

### Other ACP clients

`sonny acp` speaks the Agent Client Protocol, version 2 only, for any compatible editor or chat bridge: tasks show as the lead's subagents, a session comes back with its history, and it carries multi-user attribution and reactions. See [ACP client details](REFERENCE.md#other-acp-clients).
