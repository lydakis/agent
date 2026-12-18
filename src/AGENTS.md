# The daemon and the CLI

Both are mechanism; clients such as Sonny hold every opinion. Before a change
here, check it against these, and discuss any daemon change with George first:

- Offer a mechanism the client fills in, never a policy. A default is fine
  only where a caller can change it per bot or per call.
- Name no client, terminal or tool it serves (Sonny, Herdr, cmux, git, `.agents`).
  A client passes such knowledge in. `tests/daemon_knows_no_client.rs` checks names.
- Write nothing to a model beyond facts and structure: no advice, no style,
  no CLI flags in tool descriptions or notes. Model-facing text is the client's.
- No fixed limit that decides how a bot works (rounds, what counts as a
  secret, what to keep); capacity bounds that protect the daemon are fine.
- Known exceptions, chosen: the line after a prompt (`trailer`), provider-key
  stripping, Codex's `[shell_environment_policy]`, and
  `spawn_agent` composing a fresh bot's instructions (and a profile's) as
  the CLI's `run --agents` and `--profile` do, the tool that replaced
  them; Codex's core composes AGENTS.md for its agents too; and the
  `persistent` effort's words (George, 2026-12-12: "it's a daemon
  feature"), Codex's for the model verbatim, so every client that picks
  the level gets the whole mode, as Codex's core sends them; on macOS,
  `GIT_SSH_COMMAND` through the domains proxy's SOCKS5 port, kept when
  the person set their own, as Codex's network proxy sets it (George,
  2026-12-18); and Codex's `<permissions instructions>` block, its words
  verbatim (George, 2026-12-18: "Yes, as Codex"), since only the daemon
  knows each turn's sandbox, writable folders and rules as it starts.

## Words

The daemon is a runtime others build on, with a vocabulary of its own; a
client such as Sonny keeps its own words for its people. Each word here
names one mechanism. Check a new protocol name, error code or doc line
against this list: use the word that is here, add one only for a new
mechanism, and borrow a client's word only where it means the same thing.

- **bot**: a named, durable identity the daemon runs: instructions, model,
  tools, workspace and history. Never "agent" in the protocol (Sonny calls
  its bots agents).
- **turn**: one prompt's run, from accepted to finished, in model **rounds**
  (one provider call and the tool calls it plans).
- **prompt**: what starts or joins a turn. Its **delivery** is `reject`,
  `queue`, `steer` or `attach`. Its **origin** is what sent it when no
  bot's turn did, as the client names itself; `from` is the bot turn that
  wrote it; `person` is who wrote it, as the client labels them.
- **fork**: a bot made as a copy of another's history. One with
  `expire_ms` is removed once idle that long.
- **gate**: tools (`approve`) whose calls wait on an answer before they
  run, and the **tag** that names who answers (`approver`).
- **approver**: whatever answers a tag: a person through a client (the
  CLI's `manual`), or a program that serves it (the CLI's `auto`, which
  Sonny serves with its reviewer model). The daemon knows tags, never what
  is behind one.
- **answer**: an approver's **decision** on one call: `allow`, `deny` or
  `ask` (leave it open for a person), with a reason and `by`, a label.
  Prose may say verdict; protocol names say decision.
- **serve** / **lease**: a session takes a tag's calls with
  `serve_approvals` and keeps them while it renews the lease.
- **park**: a turn that waits (a gate, `wait`, a closed pool, a backoff)
  held as a store row, with no task, slot or timer of its own.
- **pool** / **pacer**: a provider's shared capacity, and what learns its
  limits from what the provider says.
- **instance**: one account of a provider name (`NAME@ACCOUNT`), with
  its own credential and pools. A bot sticks to one and moves to its next
  while a refusal closes it.
- **companion**: a command the daemon keeps running for as long as it
  runs, a client's helper; the daemon knows nothing of what it does.
- **event**: what the daemon reports of a bot as it happens, read with
  `events` or `follow`.
- **relation**: what one entry of a bot's history says about another
  (`kind`, `target`, `body`), happening `at` a node, seen by the histories
  that hold that node. The daemon never reads its kind or body.
- **namespace**: the group a client puts a bot in, a setting: its agent
  tools list `NAMESPACE.*` and name the bots it makes `NAMESPACE.NAME`.
  The daemon never reads one from a name.
- **metadata**: keys and values a client keeps on a bot, such as a title
  it shows, found by one key and its value. The daemon never reads it on
  a turn, and its changes never enter a bot's context. Not a **profile**,
  which names what a bot was composed from.
