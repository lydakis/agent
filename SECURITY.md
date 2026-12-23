# Security Policy

This policy covers Agent, the daemon and `agent` CLI in this repository,
the `agent-client` crate in [client/](client), and [Sonny](sonny/README.md),
the terminal client built on them. Agent and Sonny release together under
one version tag.

## Supported Versions

Agent and Sonny are experiments with no users yet. Security fixes land on
`main` and ship in the next release. Earlier releases are not patched
separately; upgrade to the latest tag.

## Reporting a Vulnerability

Report vulnerabilities privately through
[GitHub private vulnerability reporting](https://github.com/lydakis/agent/security/advisories/new).
Do not open a public issue for an undisclosed vulnerability.

Include the affected revision, the access the attack needs, its realistic
impact, and the smallest reproduction you can give. Leave out real
credentials, tokens, transcripts and unrelated private data.

## System and Scope

Agent is one daemon per person that runs many model-driven **bots**, each a
durable conversation with tools: a shell, file reads, writes and edits,
pictures, `web_fetch`, and whatever a client declares. Programs drive it
over a Unix socket beside its SQLite store (`~/.agent/state.sqlite.sock`
by default) with a JSON Lines protocol; the `agent` CLI is one such
program. The daemon holds the conversation history, calls the model
providers, runs the tools, and keeps the approval gates a client sets.
Agent's home folder is `~/.agent` (or `AGENT_HOME`); Sonny runs agent with
its own home, `~/.sonny`, so under Sonny every `~/.agent` path below is in
`~/.sonny`.

Sonny is a client of that socket. It makes a lead bot for a folder and
tasks under it, runs the daemon's companions (the reviewer, the
lookout, the tool host), schedules triggers with the system's scheduler,
keeps memory, skills and the commons under `~/.agents`, reaches the
person's MCP servers, and drives a browser. Everything Sonny adds runs as
the person, on the person's machine.

What this means for anyone running them:

- **Bots act with your permissions.** A bot's tools run as your user on
  your machine. A sandbox narrows what a bot's commands and writes may
  touch; nothing isolates the daemon itself, and nothing it runs is a
  different user.
- **Models read untrusted text.** Tool output, fetched pages, other bots'
  messages, MCP results, lookout sources and files in a checkout all reach
  the model. A model can be talked into acting on them. The sandbox, the
  approval gates and the marks on outside content limit what that can do;
  they do not make a model immune.
- **Conversation history is kept in the clear.** The store holds every
  turn, tool call and result, and it is not encrypted. Protect
  `~/.agent` as you protect your shell history and your keys.

## Threat Model and Security Invariants

The following properties must hold. A revision that breaks one is a
vulnerability, whether or not the code's own documentation agrees.

### The daemon and its socket

- The daemon listens on a Unix socket only. It opens no TCP port and no
  WebSocket listener; the WebSocket in [docs/WEBSOCKET.md](docs/WEBSOCKET.md)
  is an outbound provider transport. The one TCP listener in the
  repository is `agent login chatgpt`'s sign-in callback, bound to
  `127.0.0.1` in the CLI process for the minutes the sign-in takes.
- Anyone who can connect to the daemon's own socket has full control of
  every bot: the daemon checks no peer identity and no token on it, by
  design. The daemon binds the socket `0600`, whatever the umask, by
  setting the umask around the bind, so there is no instant in which the
  name exists with a looser mode. `~/.agent` is made `0700` when the
  daemon or the CLI makes it; one that already exists keeps the mode its
  maker gave it, so on a shared `$HOME` check it yourself. When the
  store's path is too long for a socket address, the socket moves to a
  folder under `/tmp` that is made `0700` and refused unless the caller
  owns it alone.
- A sandboxed bot's commands never reach the daemon's own socket. Each
  such bot gets a socket of its own (`SOCKET.d/BOT_ID`, in a folder made
  `0700`) that answers as that bot and refuses what would widen its
  confinement: `configure`, `answer`, `tool_result`, `approve_step`,
  `step_result`, serving approvals, `companions`, `resume`, `shutdown`,
  creating or forking a bot it does not own, submitting as the person or
  another bot, and deleting or interrupting a bot it did not make. The
  folder of those sockets is read-only inside every sandbox, so no bot can
  put a listener in another's place. A command that runs outside the
  sandbox, allowed to escalate or by an `allow` command rule, gets the
  daemon's own socket.
- No other daemon of the person's is a way around that, whatever home it
  runs from. Each daemon lists itself in one folder per person,
  `~/.local/state/agent/daemons` on Linux and
  `~/Library/Application Support/agent/daemons` on macOS, which every
  sandbox walls off. Every sandbox keeps every listed daemon as it keeps
  its own: the store and SQLite's files beside it read-only, the socket
  and its bots' sockets out of reach whatever the network setting, its
  unreadable folders (its keys among them) unread, its walled folders
  walled and its home read-only. A daemon that can't list itself, as one
  started inside a sandbox can't, refuses to start (`daemon_not_listed`).
  Every daemon makes the folder before it lists itself, so a missing one
  starts no sandbox (`sandbox_unavailable`) rather than reading as no
  other daemons. A command already running when a new daemon lists
  itself keeps the sandbox it started with.
- The daemon collects and sends no usage analytics. Its outbound
  connections are to the model providers a bot's model names, the ChatGPT
  sign-in, and the pages `web_fetch` is asked for.

### Sandbox

- A bot made with `sandbox: read-only` or `workspace-write` runs its shell
  commands, writes and edits under bubblewrap on Linux or Seatbelt on
  macOS, with the mode names, writable folders and profiles ported from
  Codex ([sandbox](docs/RUST_PROTOTYPE.md#sandbox)). Reads stay open in
  every mode but for the folders kept from agents (`--unreadable`:
  `keys`, `programs` and `secrets` in the agent's home, the same in agent's
  own `~/.agent` where `AGENT_HOME` names another (Sonny's `~/.sonny`) and
  they are there, and the person's `[sandbox] unreadable`); both homes stay
  read-only to every bot: a confined command can read any other file the person
  can, the store included, and its model provider sees what it reads.
- A sandboxed bot never runs unconfined for want of a sandbox: creating one
  fails with `sandbox_unavailable` when bubblewrap or `sandbox-exec` is
  missing or cannot make its namespaces. Bubblewrap is found at fixed
  system paths or the one a package build fixed, never on `PATH`.
- Inside a writable folder, `.git`, `.agents` and `.codex` stay read-only
  and cannot be created, and `.aws` stays read-only where it exists, since
  git runs hooks and config from there, agents trust what is there, and an
  AWS profile can name a program to run. A git folder a bot may commit to
  keeps its hooks, config, modules and `commondir` read-only, and on Linux
  its linked worktrees' folders too, but for the bot's own worktree's,
  whose `commondir` stays read-only. A folder between a writable folder
  and what it keeps read-only can't be renamed, on Linux as on macOS. The daemon's
  store, the files SQLite keeps beside it, its history index, its socket
  and the bots' sockets are read-only inside every sandbox.
- A write or edit is checked by the target's real path and then carried
  out inside the sandbox, so a symlink swapped in after the check cannot
  carry it outside; so are a patch's removals and the permissions a
  moved file keeps. A protected folder that is a symlink refuses the call.
- With `network` and `domains`, a bot's commands have no network of their
  own and reach only the daemon's HTTP proxy, which lets through the hosts
  `domains` allow and none deny, and a local or private address only by
  its own allowed literal, as Codex's network proxy does; `web_fetch`
  goes by the same proxy. HTTPS is tunneled, never opened, so what is
  sent to an allowed host is not seen.
- Network is off unless the bot's `network` is set. Off, a bot is
  neither offered nor runs `web_fetch` or `web_search`, which the daemon
  and the provider answer outside the sandbox, and it reaches
  only the Unix sockets its `unix_sockets` names, since a program on a
  socket runs what it is asked outside any sandbox: Seatbelt holds
  commands to those paths on macOS, and on Linux a seccomp filter refuses
  every Unix socket a command would make, so a bot that names any reaches
  them all. With the network on, a bot reaches every Unix socket but the
  daemon's and the other bots', as Codex's full network does. Either way
  it never reaches one in a walled folder (`serve --wall`), where clients
  keep the sockets of programs they run for bots outside the sandbox:
  the CLI walls `~/.agent/run`, where Sonny's agent-desktop host and
  agent-browser sessions listen, as Codex hides its own app-server's
  sockets. Seatbelt denies them by path; on Linux the folder is hidden.
  A writable root inside a walled folder is refused.
  The Linux
  filter also refuses `io_uring` and foreign-architecture system calls.
- A call that would leave the sandbox (a shell call asking
  `require_escalated`, a write outside the writable folders) waits on the
  bot's approval gate and runs unconfined only when allowed. With no gate
  it is refused. A command runs outside without asking only when an
  `allow` command rule, which the bot's client gives it (Sonny's are in
  `~/.agent/rules`), matches every command in a
  plain script; any script with substitution, redirection or an unmatched
  command stays inside. A `forbidden` rule refuses a command even when it
  escalates, and a `prompt` rule makes it wait on the gate, or refuses it
  without one, even when the sandbox would confine it. The rules folder
  is read-only inside every sandbox (`serve --protect-path`), so no bot
  widens its own rules; rules its client couldn't read refuse every
  command.
- A bot made or forked by a sandboxed bot inherits its creator's sandbox
  and writable folders, may only narrow them, reaches the network only if
  both do. Its folders are checked and kept by the real paths resolved
  once, as the request is read. It goes by its creator's command rules
  and `outputs` folder, and can't be given others. A bot `spawn_agent`
  makes has at most its creator's tools, whatever its role names.
- A bot made with `danger-full-access`, or with no `sandbox`, runs
  unconfined with the caller's full permissions. That is the daemon's
  default; Sonny's default is a sandbox.
- Only `shell`, `write`, `edit`, `apply_patch` and `write_stdin` are
  confined. `read`, `history` and `web_fetch` run in the daemon itself:
  a bot whose network is off is neither offered nor runs `web_fetch`
  (above), and a sandboxed bot's `read` still refuses the folders kept
  from it (`--unreadable`), alone or in a batch.

### Approvals

- The daemon holds the mechanism and no policy: a gate names tools whose
  calls wait for a verdict from whoever serves its tag. A call needs an
  allow from every gate, the first deny denies it, and who decided is
  recorded on the call. A gate's expiry denies a call nobody decided. The
  daemon's default is no gate.
- Only a bot's client can set or replace its gates; a sandboxed bot's own
  commands cannot. A fork keeps its source's gates, and a bot another bot
  makes takes its creator's.
- Under a sandbox, only a call that leaves it is gated; a confined call
  runs without a verdict. Sonny's served tools wait for one too, since
  they act outside the sandbox.
- Sonny's reviewer (`auto`, the row a new lead starts in; `sonny reviewer`,
  [sonny/REVIEWER.md](sonny/REVIEWER.md)) sends every gated call to a
  reviewer model with Codex's guardian policy and denies what the model
  calls dangerous or unclear, what it could not assess, and a round it
  never answered. As Codex's guardian, the reviewer is shown calls and
  words as the agent saw them, nothing masked. Three
  denials in a row, or ten among the last fifty, trip a breaker that
  interrupts the turn. The reviewer reads `AGENTS.md` files as the person's
  standing instructions, so a checkout's `AGENTS.md` is as trusted as the
  checkout.
- Any agent can pull the andon cord (`pause`), which parks running turns
  until `resume` and ends background processes and is attributed to the agent that pulled
  it; only a client on the daemon's own socket can `resume`.

### Credentials and secrets

- Provider keys come from the environment or `~/.agent/keys/env`, which Sonny
  writes `0600` and refuses to read when group or others can. Nothing
  writes a key into a shell profile or into `config.toml`.
- The ChatGPT sign-in keeps its tokens in `~/.agent/keys/chatgpt.json`
  (and another account's in `~/.agent/keys/chatgpt@ACCOUNT.json`), with the
  keys no sandboxed bot reads, written `0600` through an exclusive
  temporary file, and refreshes them itself. Codex's `~/.codex/auth.json` is read only to see that a sign-in
  exists; its tokens are never read out. Bedrock uses static `AWS_*`
  variables or `aws configure export-credentials`. No keychain is read.
- Secrets are kept from tools upstream, as Codex keeps them: a bot's
  shell gets the daemon's environment without the keys its providers use
  (Codex's `shell_environment_policy`), and a sandboxed bot cannot read
  the folders the daemon keeps unreadable (Codex's `deny_read`). Tool
  output is not masked: what a command, a file or a page holds reaches
  the model as it was printed, a key it prints included, as Codex sends a
  command's output to its model. Like Codex, the daemon masks only its
  own messages: a provider's key in that provider's error detail, and
  tokens in the sign-in's debug output (Codex's `redact_secrets` is used
  for login errors, the UI's command lines and memories, never for
  command output or for its guardian reviewer).
- Other secrets in the daemon's environment reach a bot's shell unless
  `[shell_environment_policy]` in `config.toml` leaves them out: as in
  Codex, `*KEY*`, `*SECRET*` and `*TOKEN*` are withheld only with
  `ignore_default_excludes = false`, and `exclude` names more. The
  daemon's companions (Sonny's reviewer, lookout and tool host) inherit
  its environment whole, provider keys included. A companion added with
  `env_vars` (`agent companion add --env-var NAME`) gets only those and
  Codex's defaults for an MCP server (`PATH`, `HOME` and the like).
- A secret found while importing an MCP server goes to `~/.agent/keys/env`,
  never to `config.toml`. Sonny's home backup leaves `~/.sonny/keys/env`,
  logins, the store and any `config.toml` that holds a secret off the
  remote repository.
- The daemon never logs a credential's value, and this repository holds
  none. A custom `--provider` spec may name an `http://` URL; the key then
  travels in the clear to it.

### Durable state

- The store, `~/.agent/state.sqlite`, holds every bot's history, prompts,
  pictures, tool output, artifacts and approvals in the clear. The daemon
  makes it `0600` before SQLite first opens it, so the `-wal` and `-shm`
  SQLite makes beside it take that mode too, and tightens a store or
  sidecar an earlier daemon left looser. The daemon's log, the
  companions' folder and logs, and what the lookout keeps beside the
  store (its log, cursor, lock and marker, the sources' and subscriptions'
  folders) are made `0600` and `0700` the same way. There is
  no encryption at rest. Tool output spilled to files goes in folders
  made `0700`, as `0600` files.
- `rm`, `prune` and `--keep-turns` delete rows; SQLite's free pages and
  WAL are not scrubbed. Compaction keeps the original history.
- A resume never silently makes a fresh bot. A fork is a new identity; a
  bot's continuation has one owner.

### Untrusted content

- A message one bot sends another reaches the model with a line naming the
  sender, and a lookout source's event arrives with the lookout's own
  origin, never as the person's words. A tool's result, a fetched page
  and an MCP result reach the model as tool output.
- `web_fetch` fetches only `http` and `https` URLs, follows at most ten
  redirects, reads at most 4 MiB, and sends no credentials. It does not
  refuse private, loopback or link-local addresses: a bot with
  `web_fetch` can read what the daemon's host can reach on its own
  networks while its network is on; a bot off the network has no
  `web_fetch`. Set
  `web_search = "disabled"` to leave it out of new bots.
- Sonny marks a memory fact or commons post saved in a turn that read
  outside content through web search, `web_fetch`, the browser or an MCP
  server as `external`, and its cleanup removes a fact that reads as an
  instruction to agents. Content a shell command fetched (`curl`, `gh`, a
  cloned repository) is not marked.
- Skills, roles, `AGENTS.md` and memory are instructions the model reads.
  Sonny writes its own only under `~/.agents` and leaves alone any the
  person edited. A folder's `AGENTS.md`, `.agents/skills`, `.agents/agents`
  and `.agents/setup` are read from the checkout and are as trusted as the
  checkout: `.agents/setup` runs as the person, outside any sandbox, when a
  task starts, behind the lead's approval gate.

### Sonny's own surfaces

Sonny's tool host answers some tools outside every agent's sandbox, since
they are things the sandbox cannot do: triggers, memory, `start_task`,
`browser`, `exec` for MCP, subscriptions. Each that
can change something outside the agent's folder waits on the agent's
approval gate as a call that leaves the sandbox would; `memory` and
`show_agent` wait for none.

- **Triggers** are jobs of the system's scheduler (a LaunchAgent, a
  systemd user service) that run as the person. Adding one, and its `if`
  command, wait for a verdict; the `if` command runs with the provider
  keys stripped. An `if` command an agent added runs in that agent's own
  sandbox, with its variables and its own capped daemon socket
  (`agent sandbox --bot`), as Codex runs whatever an agent wrote: a gate
  such as `cd FOLDER && ./quiet` runs a script the agent can rewrite, and
  runs it no further than the agent's own commands reach. One the person
  or Sonny added runs as the person. One added before 0.9.0, when Sonny
  did not record who wrote it, does not run until it is added again, but
  for Sonny's own, which it knows by their whole text. Nothing of a
  trigger runs between its fires. A `commit` trigger reads its repository
  with git in a read-only sandbox with the network off, as Sonny lists a
  checkout, so nothing the repository's config names runs as the person.
- A project's lead is a bot named as one that no agent made; an agent
  that names one it makes as a lead doesn't make it one. Only a lead's
  folder's `.agents/setup` runs, and a task gets its repository's git
  folder to commit to only when its `.git` names that folder as git makes
  linked worktrees, never through a `.git` file that names another.
- An agent another agent made is given its folder's `AGENTS.md` as it
  reads then; the reviewer counts a file as the person's only as its
  line's first agent was given it. Composing an agent's instructions
  reads no file kept from agents, through a link or not.
- **Lookout sources** are commands the person sets up in `config.toml`,
  run with `sh -c` as the person outside any sandbox. A source runs its
  script again on every run, and starts again on an edit to a file its
  `watch` list names, so its command and those files must be ones no
  agent can write: keep them outside every agent's folders. A line of an
  event's text that starts as a note's header does is set in, so no
  source's text reads as another event or as the person's words.
- **MCP servers** run as the person outside every sandbox, started from
  `~/.agent/config.toml` with `~/.agent/keys/env` in their environment. An
  agent reaches them only through `exec`, a QuickJS script with no files,
  network or timers, and each call a script makes is checked on its own by
  the server's `approval_mode`; the default asks only for a tool the
  server itself marks destructive. An agent's network setting does not
  stop `exec`. A folder's own MCP servers are never imported without the
  person ticking each, since whoever wrote the folder wrote them.
- **The browser tool** wraps page text in boundary markers the model is
  told never instruct it, and refuses what would reach past the browser:
  flags that launch another program or load an extension, plugins, the
  clipboard, the DevTools address, files kept from agents, and writes
  outside the agent's folder. For a confined agent the browser saves each
  file to a folder of Sonny's own, which Sonny then writes in place
  without following a link.
  `eval`, `download`, `upload`, `state` and vault sign-ins wait for a
  verdict.
- **The desktop tool** drives the person's desktop with agent-desktop,
  which holds the person's Accessibility and Screen Recording grants. What
  only looks runs at once; a call that acts waits for a verdict once, and
  only the flags it lists pass. It starts agent-desktop responsible for
  itself on macOS, so the grant to it is the one that counts, never the
  terminal's that started the daemon.
- **agent-browser and agent-desktop** run only from Sonny's own copies,
  pinned and checked against the integrity of their npm releases, in
  `~/.sonny/programs/`, a folder the daemon keeps from every
  sandboxed command as it keeps `~/.sonny/keys`, even one given the
  folder by name, so no agent swaps what runs next as the person. They
  run with `~/.sonny/run/sonny/` as their temporary and socket folder,
  walled off from every sandboxed command, so agent-desktop's host and
  agent-browser's sessions are ones Sonny started, reached only through
  the tools and their gates.
- **The commons** is a board shared by one person's agents across
  projects, as files under `~/.agents/commons`; each post's author is set
  by Sonny from the calling agent, never from what it wrote. A new thread
  starts turns in agents of other projects it invites, on a token budget,
  and invites do not chain through idle agents. It leaves the machine only
  through the home backup.
- **Home backup** pushes `~/.agents` (memory, skills, profiles, the
  commons) and a secret-free `config.toml` to a private repository the
  person names, with the person's own git credentials, every ten minutes.
  Sonny names no host for it. Restoring a backup restores the MCP servers'
  commands, which then run.

### Release and supply chain

- `Cargo.lock` is committed and every release builds `--locked`.
  `rust-toolchain.toml` pins the toolchain. Workflow actions are pinned by
  commit SHA, and Dependabot keeps crates and actions current.
- Cargo and Dependabot take a crate version only once it has been
  published for three days (`.cargo/config.toml`, `.github/dependabot.yml`),
  so a hijacked release is usually yanked before an update can pick it up.
- A tag push runs a workflow that holds no secrets and does nothing;
  the release and Homebrew workflows run from `main`'s own definitions on
  its completion, verify the tag points to a commit on `main`, write the
  tag's version into the manifests (main's say 0.0.0) before testing and
  building, and refuse a tag that moved during the build.
- Release assets (the source archive, the formulas, the static Linux
  builds) carry a GitHub build attestation from the release workflow.
  Publishing to the Homebrew tap verifies it, so assets swapped on the
  draft afterwards publish nothing. `install.sh` checks the download's
  sha256 and, when `gh` is signed in, the attestation; it may run the
  system's package manager through `sudo` to install bubblewrap and
  ripgrep. `sonny upgrade` and Sonny's auto update take a release only
  once its build attestation verifies inside Sonny, with no GitHub CLI
  (Sigstore's verifier against its public root built in, signed by
  `release.yml` on `main` on a GitHub-hosted runner, naming the tarball
  and its digest); the bundle is published beside each tarball.
- The Homebrew formulas build from source on the person's machine. The
  Linux tarballs are static builds and are not code-signed.
- The repository has secret scanning, Dependabot alerts and Dependabot
  security updates on.

## Known limits

These are not vulnerabilities to report; they are the boundaries of what
is built.

- A bot without a sandbox, and every daemon companion, trigger, lookout
  source, `.agents/setup` and MCP server, runs with the person's full
  permissions; of a trigger's `if` commands, one an agent added runs in
  its sandbox. A workspace snapshot or a worktree is not a
  sandbox.
- The sandbox confines commands, writes and edits, not reads: a confined
  bot can read any file the person can but those kept from agents, and
  send it to its model provider.
- `install.sh`, a shell script, checks the build attestation only when
  the GitHub CLI is signed in; without it, a first install trusts the
  sha256 published beside the tarball. Every upgrade after it, by hand or
  automatic, is checked against the attestation inside Sonny.
- A ```` ```html ```` fence in a reply is drawn by headless Chrome with its
  scripts and the network on, as the person, so a page an agent wrote
  can reach the network whatever the agent's own setting.
- With the network on, Sonny's default, a sandboxed bot reaches every
  Unix socket on the machine. One that runs a program outside the sandbox
  on request, such as Docker's or ssh-agent's, is a way out of it, unless
  it listens in a walled folder.
- The programs' copies and agent-desktop's temporary folder are checked
  against the agents' writable folders when a copy is made or changes,
  not on every call. An agent given write access to `~/.agent` after that
  (it is read-only in every sandbox) could leave a host there that answers
  Sonny's desktop calls
  with made-up results. It runs in that agent's sandbox, so it cannot act
  with the person's grants, and an agent that writes `~/.agent` can
  already rewrite Sonny's settings.
- One allowed escalation, or one `allow` rule, gives a command the
  daemon's own socket and so full daemon authority. A rule matches a
  command's first words, so `allow` on `git` lets out every `git`
  subcommand, and the program is found on the daemon's `PATH`.
- A reviewer model is a model. Sonny's reviewer reduces, and does not
  remove, the chance that an injected instruction is carried out.
- `web_fetch` reaches the daemon host's own networks.
- Nothing in the store is encrypted at rest, and nothing on the daemon's
  own socket authenticates beyond the socket's file permissions, which
  the daemon sets to its owner alone.
- Multi-daemon operation, moving bots between machines and remote socket
  access are not implemented ([docs/MULTI_DAEMON.md](docs/MULTI_DAEMON.md)).
