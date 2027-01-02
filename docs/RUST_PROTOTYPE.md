# Rust prototype

Implemented 2026-09-07; extended 2026-09-14 with a socket daemon, the `agent`
client, two provider families, and file tools. The immediate performance target
was identical synthetic streaming work below 40 MiB total sampled RSS at 32 agents.
That target does not imply production capacity or a claim to be the world's
fastest harness. The [first measurements](RUST_MEASUREMENTS.md) passed it.

## Build and validate

Development builds use Rust 1.100.0, pinned in `rust-toolchain.toml` with Clippy
and rustfmt. The declared minimum supported Rust version is 1.95, which the
atomics' `try_update` needs.
Dependencies are locked; build outputs and the optional repository-local Cargo
cache stay under ignored `.local/`.

```sh
CARGO_HOME=.local/cargo cargo build --release --locked --workspace --bins
CARGO_HOME=.local/cargo cargo test --locked --workspace
CARGO_HOME=.local/cargo cargo clippy --locked --workspace --all-targets -- -D warnings
AGENT_TEST_RUNTIME=1 AGENT_BENCH_TEST_ENGINES=1 .local/venv/bin/python -m unittest discover -s tests -v
AGENT_TEST_RUNTIME=1 .local/venv/bin/python -m tests.run --jobs 4   # the same modules side by side
.local/venv/bin/python -m bench run --engine rust --out .local/bench/rust
.local/venv/bin/python -m bench.matrix --out .local/bench/three-engines
```

Every pull request and push to main runs the format, Clippy and Rust test
checks and, after a release build of the daemon and Sonny, the runtime suite
with `tests.run` on Linux ([test.yml](../.github/workflows/test.yml)).

The Rust tests of the daemon, the client and Sonny run in a home of their
own: each test binary gets a fresh, empty `HOME` inside an exclusively
created private directory or stops before running tests. On normal exit
it removes the home only if both directories still match the ones it
opened, and removes the parent only if empty. Crashes and moved homes can
leave files behind; another run never adopts them. This isolates test
settings, not untrusted code running as the same user
([test_home.rs](../client/src/test_home.rs)). A process started with
`AGENT_TEST_HOME` set keeps the `HOME` it was given; set it by hand to run
an ignored tool against the person's own home.

The same checks run on Linux amd64 through Errand, with the build tree and
the Python venv kept as named runner caches so a job pays for a build once
(`.errand.toml`; the `live` profile also forwards the provider keys in
`.env.local` for checks that spend tokens):

```sh
errand --profile cabal -- sh -ec 'test -x .local/venv/bin/python || python3 -m venv .local/venv; .local/venv/bin/pip install -r bench/requirements.txt; cargo build --release --locked --workspace --bins; cargo test --locked --workspace'
errand --profile cabal -- sh -c 'AGENT_TEST_RUNTIME=1 .local/venv/bin/python -m unittest discover -s tests'
```

The Python dependencies and Pi installation are described in [BENCHMARKS.md](BENCHMARKS.md).
The matrix now defaults to Pi, Codex, and Rust. `--engines pi rust` selects a pair.
Build before collecting results. The Rust target records the release binary and
Cargo.lock hashes; observer fingerprints continue to cover the benchmark tools.

## Software first

Programs are the clients. Every command below emits JSONL events on stdout by
default; exit codes report the turn outcome, and a turn that failed says why
in one line on stderr too (a `wait` that timed out says so in `pending` alone).
`--pretty` renders the same stream
for a human watching a terminal and is never the input protocol. The daemon's
socket protocol is the contract; the `agent` client is one consumer of it.

## Running work

```sh
export ANTHROPIC_API_KEY=...          # or OPENAI_API_KEY / OPENROUTER_API_KEY
agent run --new --model anthropic/claude-sonnet-5 --bot Bob -- "Add a failing test for the parser bug, then fix it"
agent run --bot Bob -- "Now run the full suite"          # same bot, next turn, same conversation
agent run --bot Bob --model anthropic/claude-opus-5-5 -- "Review the diff"   # this turn only
agent follow --bot Bob --after 0                         # replay, then live events
agent fork --source Bob --checkpoint 12 --bot Bob-alt      # starts in Bob's folder
agent run --fork Bob --bot Bob.side --allow '' --expires 15m -- "Where are you?"   # ask a copy; Bob carries on
agent interrupt --bot Bob
agent ls
agent shutdown
```

`run` connects to the daemon socket next to the store (`~/.agent/state.sqlite.sock`
by default; `--store` or `AGENT_STORE` selects another) and starts a daemon when
none is running. If the canonical store path is too long for a Unix socket,
the CLI uses a stable hash of that path in a private `/tmp/agent-<uid>` directory.
This also works before a new store exists. `--socket` explicitly selects an
endpoint; otherwise `AGENT_SOCKET` applies only when `--store` was not supplied.
Explicit socket paths are used as given and must fit the OS address limit.
The daemon runs the providers and limits of the client that started it,
registers every tool this build knows, and announces all of it in `ready`.
It supplies no agent behavior: `create` names the bot's model, instructions,
and tools, the bot keeps all three, a fork inherits them, and a later
client's environment changes nothing about an existing bot. The CLI resolves
`--model` or `AGENT_MODEL`, `--instructions` or its built-in text, and
`--tools` or `shell,write_stdin,read,write,wait,history,send_message,list_agents,pause_agents,spawn_agent,close_agent,interrupt_agent` with `apply_patch` for a
Responses model and `edit` otherwise, plus `web_search` where the provider
offers it and `web_fetch` for any, unless `web_search = "disabled"` in `~/.agent/config.toml`, before it asks. A bot's
tools are what the model is shown and what dispatch allows: a call to any
other tool is answered with a `tool_not_available` result, whatever the
model was told. Tool definitions live once in the daemon and their request
encodings once per distinct selection, shared by every bot that made it. The store binds none of that:
it opens under any provider set, so providers can be added, removed, and
brought back between runs. New submissions validate the effective provider,
including the bot's default, before accepting work or changing history.
An eligible steer with no model override can inherit the active turn's provider
when its own default is unavailable or incompatible. Validation errors are:
`provider_unavailable` if it is absent, `provider_family_mismatch` if its
encoding differs. Previously accepted requests still reconcile by request ID.
Queued turns recheck before starting after a restart; an invalid provider ends
the queued turn with that error without appending its prompt. Parked turns have
already changed history; a provider failure ends them through normal turn cleanup. Whether a running daemon is acceptable is the client's call: every
daemon-scoped value a client states (`--provider` and the limits; `--model`
and `--tools` belong to `run` alone) is compared with `ready`
at attach, and a difference fails with `daemon_configuration_mismatch` naming
each one, before anything is submitted. Defaults and providers implied by
environment keys never conflict; a stated provider must be registered with the
same family and URL. Limit comparisons
use effective values: `--idle-exit 0` disables idle exit.
Providers are selected explicitly with `--provider`; otherwise by
`AGENT_PROVIDER`, which holds the same specs separated by whitespace (a spec
contains commas), such as `AGENT_PROVIDER="chatgpt bedrock"`; otherwise by which
of the well-known key variables (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`,
`OPENROUTER_API_KEY`) are set. Like `AGENT_MODEL`, `AGENT_PROVIDER` is a default
for starting a daemon: a running daemon is not checked against it, since every
bot's shell inherits the daemon's environment. No other credential discovery happens. `--no-spawn` refuses to start a
daemon. Default tools are `shell,write_stdin,read,write,wait,history,send_message,list_agents,pause_agents,spawn_agent,close_agent,interrupt_agent` and the file editor
the model's family is trained on, `apply_patch` (Responses) or `edit`, and
`web_search` where the provider offers it, and `web_fetch`.

If concurrent clients race to start the daemon, losing `serve` processes exit
75 for a store/socket ownership conflict. Their clients continue polling for
the winner within the ten-second startup window, including during recovery.
That single window starts before the first connection attempt and bounds both
socket connection and the complete `ready` line, even if the listener keeps
sending partial data. A daemon listens from the moment its store is its own,
before the store's own opening (an upgrade can make that minutes long): until
it is ready, it greets each connection with
`{"event":"starting","protocol":P,"pid":N}` as it comes and every two seconds
after, then with `ready` as usual. While it upgrades the store the line also
says how far it has come, `"upgrade":{"from":S,"to":S,"elapsed_ms":N,
"percent":N}`: `percent` is there while it builds the indexes the new schema
adds, counted in SQLite's own operations against an estimate from a sample of
each table, a table counting by its size, and left out while there is no
telling. A command that waits says such a line on stderr each time the
percentage moves. Each `starting` line gives the client ten
seconds more, so a command meeting a daemon that upgrades its store waits for
it rather than taking it for none and starting another, which could only
lose the store to it. Other CLI commands also allow ten seconds to connect and
receive `ready`. Expiry returns `daemon_start_timeout`; after readiness, normal
requests and event streams have no client read deadline.
Other startup failures return immediately; contention is identified by exit
status rather than text from the shared daemon log.

A blocking `run` exits 0 when it observes the turn completed, 1 when it fails,
is interrupted or loses its connection, and
2 for usage errors. A connection error means the outcome was not observed;
it does not assert that execution failed or cancel the turn. `--request-id` makes a
submission idempotent across retries; `--bot-id N` pins the retry to the bot
identity it was first made against (see below).

The `follow` CLI snapshots the running turn before subscribing and waits for
that turn's `turn_finished` event, whether delivered during replay or live.
Its exit status reflects that outcome. If the bot is idle at the snapshot,
`follow` replays through `follow_live` and exits 0. A turn finishing during
attachment therefore cannot cause the CLI to omit its final event.

A bot is an identity with a retained conversation: every turn appends to it.
`--bot NAME` continues that bot and fails with `bot_not_found` if it does not
exist; `--new --bot NAME` creates it and fails with `bot_exists` if the name is
taken; no `--bot` creates a fresh generated identity. A typo can therefore never
silently start an empty conversation under a familiar name. Names are the
address; the identity is a store-wide integer `bot_id` that `create`, `fork`,
`inspect`, `bots`, every `submit` answer, and the `created` and `forked` events
report, and that is never reused
after a delete. A fork is a new identity with an empty request namespace.

A bot keeps its folder but is not bound to it. A new bot starts in the
directory `run` was invoked from (or `--workspace`), and later turns run there
wherever `run` is invoked. A submission that names a workspace runs there and
moves the bot, so the same conversation can continue in a new checkout,
worktree, or snapshot. Work already queued keeps the folder it was sent to. A
steer joins the running turn wherever it runs, and a steer's folder moves the
bot as any submission's does: the turn running goes on in its own, and the
bot's next turn runs in the steer's. A fork starts in
its source's folder unless `fork` names another. A bot without a folder rejects
a submission that names none with `workspace_required`. The conversation does not know about
filesystem state; the caller is responsible for the workspace matching what the
history assumes, exactly as with forks.

The same CLI create, submit, resume, fork, inspect, and interrupt operations
apply to all named bots. A bot can use `close_agent` on any other bot of its
tree (made from the same first bot), except that first bot.
Closing a bot preserves its history, and a later message reopens it.

`agent run --detach` commits a submission and prints its bot, turn, request ID,
status, and durable cursor, then exits. Completion is independent of the
submitting client. A busy bot is handed the work by `--delivery steer` (the
CLI's default) or `queue`; `--delivery reject` gets `bot_busy` instead
([delivery modes](#delivery-modes)). A controller can inspect metadata through `ls` or observe events through
`follow` from outside a shell tool. Full records remain available via the protocol.

Shell tool processes receive `AGENT_BIN` (the daemon's own program, or the
path its starter gave in `AGENT_BIN` when that names the same program, as a
client that starts the daemon under a name of its own does), an absolute `AGENT_STORE`,
`AGENT_SOCKET` when a socket is configured, and `AGENT_MODEL`, the running
turn's effective model, so newly created peers default to its model.
Continuing an existing peer keeps that peer's stored model unless `--model`
explicitly overrides it for the turn. Bots can start a peer with `spawn_agent`, submit work to one with
`send_message`, and collect the result with `wait`. Shell callers can submit
peer work with `"$AGENT_BIN" run --detach --new --bot NAME -- TASK`. `AGENT_SHELL_CONTEXT=1` tells the CLI to reject
blocking `run` and `follow` inside a shell tool: a blocked client would hold a
process-budget unit while waiting, which is exactly what `wait` avoids. This is
an execution-context guard, not a permission or agent-identity boundary. Arbitrary
shell synchronization can still block; this does not sandbox external commands.

## Deferred tool results

A tool call may finish later than the model call that made it. The following operations produce or consume handles:

- `shell` with `background: true` starts the command and immediately returns
  `proc:N`. The command holds one unit of the process budget while it runs;
  its bounded output and artifacts are recorded when it exits.
- `spawn_agent` and `send_message` return a message handle.
  `agent run --detach` prints the message's handle, `BOT/N`, from the
  `submit` response.
- `wait` takes up to 64 handles and an optional `timeout_ms`. It parks the turn:
  the turn's task ends, the store records `waiting` with the handles, deadline,
  and any tool calls that followed the wait in the same model response, and a
  small registry entry remains. Nothing polls and no process or thread exists
  per waiter. When every handle resolves (or the deadline passes), the daemon
  spawns a task that records the wait result as the tool result, runs the
  remaining calls, and continues the turn.
- Programs outside a tool use the same mechanism through the `wait` protocol
  op, or `agent wait HANDLE...` which prints the same result and exits 1 when
  anything is pending or errored. Inside a shell tool that command is refused,
  because a blocked client would hold a process-budget unit.

A command no wait collected is told to the bot that started it once no turn
of the bot's is running: at once when the command ends with none running, or at
the end of the turn that was running while it did. The daemon submits one `steer` from
origin `background` whose words are JSON, each such command's handle and how
it ended (`exit_code`, `success`, `timed_out`, `signal`, `wall_time_ms`, or
`error` and `detail`), and nothing of its output, which a `wait` on the handle
reads: `{"finished":{"proc:7":{"exit_code":0,"success":true,"wall_time_ms":5012}}}`.
It is queued behind any work the bot has, so a turn that starts takes it at its
first boundary. A command a wait delivered is never told, nor a terminal whose
end a `write_stdin` (or the call that started it) returned, nor a call its
client yielded (`yield_call`, below). Each is told once:
`processes.told` holds the steer's turn (0 for one the bot saw end, and for
every command that ended before schema 77). A bot that takes no work when
its commands end (being deleted, out of budget, past the pending bounds) is
told at its next turn's end. Commands lost to a restart are told the same way
once the daemon is back, and so are those the pull cord ended, after the pause
lifts. Unlike a client's message, the steer wakes no parked wait: a running turn hears at its end, and a
wait takes its result earlier. A bot whose client collects results itself sets
`quiet_background` and is never told. A note waiting to run keeps the commands
it tells of from retention until it has run, and is not held to the bounds on
pending submissions, since the commands that ended bound it. Claude Code tells its model the same way when a
background shell ends; Codex leaves it to the model to poll.

A peer handle resolves from the daemon's own `turn_finished` for that turn and
reports its status, checkpoint, error, and final assistant text (up to 16 KiB);
a client's `wait` gets the whole turn view (below) with them, and a model's
`wait` tool gets only those. A process handle reports the same stdout, stderr,
and exit code a foreground `shell` would. Unresolved handles at the deadline
are returned as pending and remain valid for a later wait: a process as
`{"pending": true}`, a turn, for a client, as its view with `pending: true`,
read in one job for all of them. A turn that finished between the deadline
and that read answers with its outcome instead. A turn cannot wait on itself; unknown handles
resolve to errors rather than blocking.
Malformed handles return `invalid_handle`; numeric IDs use the exact decimal
form printed by the runtime, without leading zeros or a plus sign. A rejected
wait tool call does not skip the other calls in its model response. Protocol
wait results larger than the response limit return `response_size_limit`;
callers can retrieve them in smaller batches. A connection that cannot accept
the response is closed so the caller can reconnect and retry.
For a stdio owner, failed wait delivery exits the daemon with an error and
closes stdout, even if the client keeps stdin open or stops reading output.

Background commands are rows in a `processes` table with store-wide ids, so a
`proc:` handle is unique for the store's lifetime, its result is durable and
can be waited on more than once, and daemon memory holds only in-flight
commands. A bot's `wait` tool resolves only the commands that bot started:
another bot's `proc:N`, such as one a fork inherited in its history, fails
with `handle_unavailable`. A command's stored output is readable by the bot
that started it, and by another branch only when its history holds the wait
result that delivered it. The `wait` protocol op and `agent wait` still
resolve any handle: their caller is a program holding the handle it was given.
This is not a sandbox. Completion commits the result and its overflow artifacts in one
transaction before waking waiters. A persistence failure stops the daemon with
an error and disconnects clients. After storage is repaired, restart marks an
unrecorded completion as `process_lost`. The code means supervision ended: the
daemon no longer owns the process and its result will never be recorded. It is
not evidence that the OS process stopped or that its effects did not happen. The
process-group kill runs only when the daemon itself drops the command, so a hard
kill of the daemon leaves its children running, possibly still writing to the
workspace. The daemon never reruns the command, and a controller must not read
`process_lost` as permission to start conflicting work in that workspace;
inspect the workspace first.
Waiters share immutable completed outcomes, including when they register after
completion. The last waiter releases the shared outcome; the daemon does not
cache past results indefinitely. Turn outcome queries use an index on turn,
event kind, and cursor rather than scanning unrelated agents' events.
Parked turns survive a daemon restart: they are re-registered at
startup, peer handles resolve from durable state (a peer interrupted by the
restart reports `interrupted`), and commands that were still running resolve
to `process_lost`: their supervision ended with the daemon, whether or not the
OS process did. A command that runs past its first second has its output
written to its stream's file in the bot's outputs folder as it runs, at most a
second behind and without a sync, as Pi keeps a running call's output; one that
ends sooner never touches the disk, and a file that ends within a preview is
removed as the command ends. So a lost background command answers with what
its files kept: the text as a finished command's is shown, and the files where
they hold more. A daemon that stops cleanly asks each running command to end,
as a stop by its handle does, keeps reading it through the grace, and records
its end with its output as `daemon_shutdown`, waiting up to 5 s for those ends
to be recorded; only a row still running at the next start becomes lost. Interrupting a parked
turn ends it as `interrupted`: the wait and any planned calls behind it get a
`cancelled` tool result in the same transaction, so the conversation stays
valid and the bot is not left uncertain. A bot whose turn is parked reports
status `waiting` and stays busy.
Interrupts reconcile durable state even when the parked task has exited but
its completion has not yet been processed by the service loop.
Live followers receive each cancellation's `tool_completed` event before
`turn_finished`, in the same cursor order as durable replay.
Completed or disconnected request waiters release their timers. Shutdown clears
pending request waiters before draining stdout; durable parked turns remain
available for recovery.

The fan-out that deadlocked when waiting held a shell slot now completes under
a process budget of two, because waiters hold nothing.

## Accounting and budgets

Provider-reported usage records a durable `usage` event (with a per-model
`models` split when a fallback ran another model and on every
summarizer call, naming the summarizer's provider and model, and
`cache_write_tokens` when Anthropic, or OpenAI from GPT-5.6 on, wrote input
to its prompt cache: part of `input_tokens`, billed above the base rate, and
kept only in the event since no budget or cache ratio needs it, with
`cache_write_1h_tokens` for the part written for the longer lifetime
`cache_ttl` asks for, an hour on Claude or twelve hours on OpenAI; `sent_ms`, when the request was sent in Unix-epoch
milliseconds, so a cache miss can be set against the gap since the call before
it; `served_model`, the model the provider named in its response, which can
differ from the one requested (a dated snapshot, a reroute, and after a
fallback the last attempt's); `context_window`, the model's context window
in tokens on a model round's event, so a client can say how full the
conversation is; `speed`, the tier that served the call, the provider's
word where it gives one (Claude's `usage.speed`, OpenAI's `service_tier`,
which can be the standard tier though a faster one was asked), else the
tier the call asked for; `tier`, `long` on a call whose input was past its
model's `long_context` threshold (protocol 116; left out at standard, and
given on each of `models` for its own input where those are named); and on a turn's answered calls, protocol 67 and
schema 95, what the call took: `model_ms` from its send to the end of the
answer, `first_token_ms` from its send to the start of the model's first
output item (OpenAI's `response.output_item.added`, Claude's
`content_block_start`: reasoning counts as output), and `daemon_ms`, the
daemon's own time before the send since the turn's segment began or its
last call answered, less the calls it ran, the summaries that held the
turn, pacing, and failed attempts with their waits; a summary's call counts
only its own preparing). Three parts of `daemon_ms` follow it, each left
out at zero: `after_calls_ms`, from the last result of the round before
landing to the call's start (steers taken, compaction checked, the context
read); `build_ms`, from the attempt's start to its request handed to the
provider; and `send_ms`, from then to the send, less pacing. What they
leave of `daemon_ms` ran from the model's last answer to its calls
starting. `instance` names the account a call went to, `NAME@ACCOUNT`,
when its provider has several. The store keeps running
totals: per turn (`input_tokens`, `output_tokens`, `cached_input_tokens`,
`model_rounds`, `started_ms`, `finished_ms`) and per bot (`tokens_used`,
`input_tokens`, `cached_input_tokens`). Each bot also keeps how full its
context is (protocol 125, schema 127): `inspect` gives `context_tokens`, what
its next call reads before anything new (its last round's input and what that
round wrote, the last attempt's after a fallback; a summary's call is not
its conversation's), and `context_window`, the window of the model that
served it when known, both left out until its first round, and a fork's
until its own, so a client shows how full the context is without reading
the bot's events. A store brought to 127 reads each bot's from its newest
round still kept. Both report `cache_hit`, the share of
input tokens the provider served from its prompt cache, to three places; it
is the number the context window's hysteresis exists to keep high, and
`stats` reports the same totals and ratio for every turn since the daemon
started, from three atomics and no storage read, and with them (protocol 67)
the timed calls' `timed_rounds`, `timed_output_tokens`, `model_ms`,
`first_token_ms` and `daemon_ms`, from five more. `stats` also reports
`process`, the daemon's own footprint read on demand off the run loop:
`uptime_ms`, `cpu_user_ms` and `cpu_system_ms` (`getrusage`), `rss_bytes`
and `threads` now (`/proc/self/status`, or `proc_pidinfo` on macOS) and
`peak_rss_bytes`, each null where it cannot be read; and `commands`, how long
the service loop held each kind of request, by its `op`, from dispatch to its
answer or its handoff to a reader: `count`, `held_ms`, `slowest_ms`
and a `held` histogram over the store's `buckets_us`, which it
reports beside them, with `waited_ms` and a `waited` histogram, how long
each request waited for the loop from its line's read to its dispatch.
One map entry per op the daemon has seen, touched only by the loop, so no
lock. `loop` reports the same holds for the loop's own work between
requests: `reap` (a turn's task ended), `start_ready`, `claimed` (a
parked turn's claim landed and its turn started), `resume` (as the
daemon stops, the claims on their way landing before the running turns
stop), `admission` (a queued admission answered), `lapse`, `holds`,
`signed_in` (held turns tried again after an AWS sign-in),
`expire` and `reload`. `writes` and `claims` count the clients' writes and
the parked turns' claims that landed (`landed`), and how long they waited
after landing for the loop to take them up, behind an older one still on
its way or the loop's other work: `behind_ms` in all and `behind_most_ms`
at most. `programs` splits the requests by the program each session
named in its first line, `{"op":"hello","program":NAME}` (1 to 32 of
`a-z`, `0-9` and `_`; a client library sends it unanswered, under an id no
request takes): each program's `count`, `held_ms`, `waited_ms`, and the
live and durable events `delivered` to its sessions. A bot's own socket is
`agent`, which its `hello` cannot change; a session that sent none is
`unnamed`; the daemon keeps places for 13 names as first heard and counts
any past those as `other`. A `hello` may add a `label` (1 to 128 bytes, no
control characters) saying which one of its program the session is, as
Sonny's window gives the agent it shows; a client library gives it on each
connection once it has one, and a `hello` said again names the session
anew. From protocol 128 a `hello` may say `"priority":"bots"`: the
session's reads are bots' and take bots' reader seats (see
[observation reads](#observation-reads)), as Sonny's tool host says;
without it they are a person's. A bot's own socket's are bots' however
it says hello. `connections` lists each open session, in the order they opened,
with its `session` id, `program`, `label` when it gave one, and its own
`count`, `held_ms`, `waited_ms` and `delivered`; a session's row goes as it
closes, and `programs` keeps counting every session's requests, open or
closed, so the list is as long as the sessions open. `slow` lists the last
100 store jobs and commits that took a second or more (`kind` `store`, a
job with the `bot` its request named, when it named one, and the request's
`program`; a job no request asked for, such as packing or a checkpoint,
and a commit, name neither) and, kept apart so a stalled store's never push
them out, the last 100 holds of the loop of a second or more on a request
or a chore (`loop`, with the request's `program` and `label`), together,
newest first, each with `at_ms` (when it ended), `op` and `ms`. Where a
stall is now: `store.writer_queued` and `store.readers_queued` count the
jobs waiting now for the storage worker and for a reader, with the most
seen since start as `writer_queued_peak` and `readers_queued_peak`;
`store.commit_fsync` and `store.wal_hook_checkpoint` split each group
commit's time between its sync and a checkpoint the writer ran itself;
`loop_stall` is how long the loop waited to run after it was woken;
`turns` times a turn from its start to its model request sent
(`begin_to_call`) and from its reply's end to its end published
(`reply_to_finished`); `ready_lag` is how long a ready message waited to
start; `hub.subscribers`, `hub.publisher_lag` (events committed and not yet
published) and `hub.fan_out` (time to hand an event to its followers); and
`process` adds context switches (`ru_nvcsw`, `ru_nivcsw`), blocks read and
written (`ru_inblock`, `ru_oublock`) and major faults (`ru_majflt`). Each
time is a histogram over the same `buckets_us` as `operations`. A store
job carries who asked from its request's dispatch, and from the tasks that
answer the request (a read beside the loop, a recorded write, a deletion,
prune or trim, a follow's replay, a `wait`'s stored results, a model
switch's pages); a turn's own jobs name no one.

The loop never waits for a parked turn's claim to land. Work that may look
at running turns (a request that ends or holds turns or names no one bot,
one for a bot whose claim is on its way, the expiry, lapse and hold timers,
a pool's place for a parked turn) is set aside while a claim it would see
is on its way, its session parked, and taken once those claims land, in
the order it was set aside; whatever comes later and looks at the same
turns waits behind it, and no claim is made until the last is taken. Reads,
recorded writes, `wait`s and work for other bots are answered meanwhile. A
request set aside counts the time under its op's `waited`.
`runtime` reports the async runtime's `workers`, `busy_ms` (time
they ran rather than parked), `parks`, `alive_tasks` and `queued_tasks`,
kept by tokio as it runs. `hub` counts the events published (`durable`,
`live`), the copies `delivered` to followers' queues (replayed ones too),
and the followers `dropped` for falling behind. Each provider pool adds what it did to its
calls: `admitted`, `waited` (admitted after waiting in the gate) with
`waited_ms`, `parked`, `closed` (a refusal closed the pool), `overloads`,
and `stalls` (calls the model sent nothing on for the stall bound).

A budget counts one of two measures, named by `budget_counts`: `tokens`, the
default, is the provider's usage, every call's input and output, the history
it sends again included; `work` counts what the calls add, for an allowance
that should not pay again for a history the bot already has. The daemon
keeps both for every bot and turn, the same way wherever they are counted.
A call's work is its output, plus the share of its input that the request's
history items sent for the first time take of the request, by size: the items
after the newest node the bot's calls have read or written. A history sent
again, warm in the provider's cache or cold, is free, and what joins it (a
prompt, a steer, a tool's result) is charged once, on the call that first
sends it, however much the request lost meanwhile to an elision, a compaction
or a window moving on: what leaves a request never hides what joins it.
Output is charged when it is made; sending it back is free. A summary
re-reads the history and is charged its output alone. A
failed or incomplete call is charged as a call, the history it sent read
through, its output not accepted, so its retry sends nothing new. A fork's
history is its source's: what the source's calls read of it is read, through
the checkpoint at most. Each call counts its new items from the end of the
window the turn already holds, so the cost is the new items alone, with no
store read, whatever the history's length. The store keeps the bot's work
(`work_tokens` in `inspect`, beside `tokens_used`), the node its calls have
read through, and each turn's (`work_tokens` in the turn view, and on each
`usage` event what that call charged), so a park or a restart counts on. Cancellation and failures
before a usage report is returned can leave usage and work unaccounted for;
these totals are not a reconciliation of provider billing.

`create` and `fork` accept `budget_tokens`, a lifetime cap on the bot, and
`budget_counts` (`tokens` or `work`, only with a cap; alone it is
`invalid_budget`); `inspect` and `bots` report both. The cap is checked
before each model call and before each submission: a submission on an
exhausted bot fails with `budget_exhausted` and the facts `budget_tokens`,
`budget_counts` and the count it reached (`tokens_used` or `work_tokens`).
Forks start at zero with their own optional cap. `submit` also accepts
`budget_tokens` and `budget_counts`, a cap on the turn it starts, checked
where the bot's cap is; past it the facts are `turn_budget_tokens`,
`budget_counts` and `turn_tokens_used` or `turn_work_tokens`, and when both
caps are reached the bot's `budget_exhausted` is named, since it outlasts the
turn. The two caps may count different measures. The cap is stored on the
turn (`turns` lists `budget_tokens` and, with one, `budget_counts`), so a
resumed turn counts what it did before parking, and a resend naming another
cap or measure is an `idempotency_conflict`. A steer joins a turn that already has its cap:
`budget_tokens` with `delivery: "steer"` is `invalid_delivery`. A summary
held beside a call counts toward both caps, in the measure each counts.

A budget ends a turn as the round limit does: its last call goes with the
tools shown and no call allowed, so the turn ends on a reply rather than
failing with its work done and unreported. Once any call of the turn (an
answer, a summary, a failed attempt) has spent a cap and the turn goes on,
for tool results or a steer, its next call goes so. No call's work is known
before it is made, so none is predicted, and that last call may overshoot
the cap by what it spends. The live `tool_calls_withheld` says why (`reason`:
`budget`, `turn_budget` or `tool_round_limit`), and a turn that completes on such a call is `completed`
with `limit` (`budget`, `turn_budget` or `rounds`) on its `turn_finished`
and in its turn view. A retry of a failed attempt that spent a cap goes the
same way. A cap spent before the turn made any call fails it with
`budget_exhausted` or `turn_budget_exhausted`, as does one spent again after
that last call. Usage and work from failed or incomplete calls count in
`model_rounds` when usage is reported, and toward the caps before a retry and
later tool rounds, from the running totals without another store read.
Successful calls keep their single atomic transcript and usage commit.

`submit` also accepts `output_schema` (protocol 51), a JSON Schema object
the reply of the turn it starts follows, as Codex's turn output schema:
each of the turn's model calls asks its provider for structured output,
`text.format` with a strict `json_schema` for Responses (the ChatGPT plan
included) and `output_config.format` with a `json_schema` beside the
effort for Anthropic and Bedrock. The tools stay callable, so a turn may
look before it answers; a summary is free text and asks for none. The daemon checks
only that it is an object of at most 64 KiB as JSON
(`invalid_output_schema`): which schemas a model takes is its provider's to
say, as a failed call. It is stored on the turn (`turns.output_schema`,
schema 81), so a resumed turn asks for it too and a resend naming another is
an `idempotency_conflict`. It shapes the turn it starts: with `steer` or
`attach` it is `invalid_delivery`. The reviewer model `sonny reviewer` runs
asks its verdict this way.

`submit` also accepts `images`, pictures sent with the prompt: up to 20 of
`{"media_type", "data"}`, the type one of `image/png`, `image/jpeg`,
`image/gif` or `image/webp` and the data standard base64 of an image of that
type, at most 5 MiB together once decoded (`image_limit`; anything else is
`invalid_image`, with the `index` it was at). They go in the user item after
the prompt's words, as `input_image` data URLs for Responses and base64
`image` blocks for Anthropic, in a turn of their own or a steer. The turn keeps
them, so a resend with other pictures is an `idempotency_conflict`. History
reads (`history_items`) return a person's prompt with each picture's bytes
left out, its `omitted_bytes` counted; the model is sent them whole. A request
line may be 8 MiB, room for a prompt and its pictures.

A turn reads the same wherever a client meets it. Its view is `bot`,
`bot_id`, `turn`, `handle`, `request_id`, `status`, `waiting_on`,
`input_tokens`, `cached_input_tokens`, `output_tokens`, `model_rounds`,
`retries`, `paced_ms`, `started_ms` and `finished_ms`, all from the turn's row.
A turn that failed or was interrupted also carries how, from its row (schema
93): `error`, `detail` and the facts its `turn_finished` named beside them,
such as a refusal's `category`, `explanation`, `provider_request_id`,
`mid_stream`, `written_tokens`, `fallback` and `left_out`, each under the
view's own name where the two meet, so `turns` shows it after retention drops
the turn's events.
`waiting_on` is what a parked turn waits for, as its `turn_waiting` or
`turn_paced` event said (`call_id` and `approval` with `holder` and
`since_ms`, as an `ask` or a verdict rewrites them, `load` or `handles`, or
`resume_at_ms` with `blocked` or `retrying` when either parked it, null with
`paused: true` for a turn the pull cord parked), and
null otherwise. A `wait` result is the view, plus the
outcome once finished; an `interrupt` reply is the view plus
`interrupt_requested`; a `turns` item is the view plus the fields below.
`submit` answers with the view's identity and status, without a second read.

<a id="messages"></a>Every submission is a message of its own, with its own
number, whether it opened a turn, joined a running one or was withdrawn in
line (protocol 65, schema 92). A turn is a run: the model's work from the
message that opened it to its end, and the tools, approvals and processes
it made stay keyed by it, as `from:{bot,turn}` does. Messages and turns
share one store-wide sequence, so a turn's number is the number of the
message that opened it, and `BOT/N` names either: the message, which for a
turn's opener is that turn. A message's `status` is `queued`, `attached`
or `ready` while it waits, `taken` once a turn holds it (the opener, or a
steer or attached message joined at a round boundary, with `turn` naming
that turn and `node` its item), `withdrawn` when `interrupt` ended it in
line, and `failed` when it could not start (`stale_turn`, a provider the
config lacks). `submit` answers `{bot, bot_id, message, turn, request_id,
duplicate, status, cursor, handle}`, with `turn` only when the message
opened one. `messages` (protocol) lists a bot's messages as views,
each with `message`, `turn` (null until taken), `delivery`, `node`,
`sent_ms`, `taken_ms`, its sender, its effective effort and folder and a
prompt preview, paged as `turns` is, and with `waiting` only those still in
line, `queued` or `ready` (protocol 74), which a window that opens on a busy
bot reads to show what waits there; `turns` lists runs only, so steers and
attached messages never hide what a bot did. `wait` on a message's handle
resolves when it is taken, withdrawn or failed, or for a turn's opener when
the turn ends; `interrupt` names a message (`turn` keeps its field name)
and withdraws one in line or stops the turn it opened. A message ended in
line records `message_ended` (`status` `withdrawn` or `failed`, with the
error), and one taken into a running turn the `steered` event on that
turn; `queued`, `attached` and `held` name the message (`turn` null).

Protocol 91 lets `submit` take `replaces`, the number of a message of the
same bot from the same sender (the same `from` bot or `origin`, and
`person`; anyone else's is `not_permitted`, a number the bot has not
`turn_not_found`). Still in line (`queued`, `ready` or `attached`), it is
withdrawn, as `interrupt` withdraws it and kept in history so, in the same
store step that sends the new message: no turn takes it in between, and a
send refused there leaves it in line. Taken in or ended already, it stays
as it is and the new message goes as any other. The answer adds
`replaced: {message, handle, status, turn}`, `status` being `withdrawn`,
`taken` with the `turn` that took it in, or `failed`; a retry withdraws
nothing and answers what became of it. An agent's `send_message` takes it
as `replaces: BOT/N` and answers `replaced: BOT/N`, or `taken: BOT/N` with
`taken_turn`; the CLI's `run --replaces BOT/N` sends it.

Protocol 87 gives `messages` and `follow` one selector, the shape `bots`
and `audit` already take, as Kubernetes lists and watches by one selector
and Gmail lists one query across every thread. `bot` is a name, or a GLOB
pattern (`shop.*`, `*.lead`, `*`); no name holds `*`, `?` or `[`, so a
plain name is one bot's and an unknown one is `bot_not_found`, while a
pattern names whichever bots match, any made later too. `messages` adds
`since_ms` and `until_ms` (sent at or after, and before, in Unix ms) and
`from`, the kinds of sender: `person` (no other bot's turn and no named
client sent it, named person or not), `bot` (another bot's turn) and
`client` (a client by its own name, such as an automation or the lookout);
any other is `invalid_message_filter`. With `words`, each message carries
its `text` whole beside the preview, and a page holds as many as fit in
half a response, at least one; a message too large for a page alone keeps
the words that fit, with `text_cut`. A message's `sent_ms` is never before the
one sent before it, so times rise with numbers and a time range is found
by halving the number range, a few point reads, as `audit` and `follow`'s
`since_ms` find theirs; then the read is a range of numbers. People's
messages have their own index (`messages_people`, by number), so
`messages {bot:"*", from:["person"], since_ms}`, what the person wrote to
any agent lately, reads only those; Sonny's `memory said` is that one
read, paged, where it asked for every agent's turns, about 1,650 requests
with 1,650 agents, and reads an agent's history only for a reaction or an
answer to an ask among them. `follow` with a pattern replays from a store-wide cursor, as `*` does,
and delivers only the matching bots', in replay and live; `kinds` narrows
it as before. Its replay pages are matched in the store (`bot GLOB` as the
page reads the cursor's range), so a sparse pattern reads the backlog past
its cursor once and decodes only its own events: 100 projects' follows of
a 200,000-event backlog went live in 1.6 s, not 69 s. Each page ends at
the newest event when it began, so the switch to live reads only what was
written since. The
publisher matches a pattern by SQLite's GLOB rules, so live delivery agrees
with what replay read.

The model reads each message's number in a text part after its words:
`[Message BOT/N.]`, `[Message BOT/N, written by PERSON.]`, `[Message BOT/N,
sent by ORIGIN.]` or `[Message BOT/N, written by the agent NAME in
NAME/TURN, not by a person.]`, so an agent quotes exactly the message it
means. `quotes` and `--quote BOT/N` copy that one message's words; a quote
of a message another was steered or attached beside copies its own words
alone. Schema 91 moves each stored turn's message into `messages` under
its old number: a turn that ran keeps its run in `turns`, a steer is
`taken` into the turn its `steered` event named, with its item, and a turn
interrupted in line is `withdrawn`. Stored events take the same shapes,
and the old per-steer `turn_finished` copies of `steered` are dropped.

`turns` (protocol) and `agent turns --bot NAME` list a bot's turns as views
with effective workspace, model and effort, the `speed` the turn's message
named (null when it ran at the bot's own), delivery, cache hit, and a
prompt preview, oldest first and paged by `after` (`next_after`). With
`newest: true` a page runs newest first from the end of the bot's turn index
and is paged by `before` (`next_before`), so a bot's last few turns cost one
indexed read however many it has; `after` and `before` bound either direction
(`agent turns --newest --limit N`). A finished turn's outcome comes from `wait` on
its handle; `timeout_ms: 0` answers at once, pending while the turn runs. `agent turns`
restarts an idle daemon using the supplied provider/tool configuration (or
provider environment defaults), honors `--no-spawn`, and refuses missing stores.
It does not submit new model work; existing parked work may resume on startup.

A truncated shell result names its retained streams as `artifacts`, for
example `["12/call_abc/stdout"]`, and the model can page through one with
`read` by passing `artifact` instead of `path`. Artifact reads allow the producing
bot or a branch containing the original tool-result node. Historical forks can
read inherited outputs, but cannot read later source turns or unrelated branches.
A stream the call never retained answers `artifact_not_found`, a turn outside
the reader's lineage `turn_not_found`, and a turn whose records retention has
removed `artifact_pruned` (see Retention).

<a id="retained-outputs"></a>A bot with an `outputs` folder keeps each such
stream there whole instead, as `TURN-CALL_ID-STREAM`, and its result lists
those paths as `files` beside `artifacts`, so any command or tool reads them.
A shell stream that passes 1 MiB is written there as it is read, every byte of
it, never its first and last 512 KiB alone: memory keeps only what the model is
shown. Its pieces go through a short line to a writer that writes them in
batches on blocking workers, so the runtime's thread never waits on the disk
and a quiet stream holds no worker; a full line makes the command wait, and a
command that has ended is waited for while its streams wait on the disk. The
writer writes the stream as it was printed, as text: a character cut across
reads waits for the rest of it. A stream stops being written at
1 GiB, and its result says how many bytes the file holds and how many it does
not. A stream within 1 MiB never reaches the writer: its file is written once,
after the command, as below.
The store keeps one row per stream naming the file and none of its bytes
(schema 68), and `artifact` and `read artifact=` read the file. Each file is
made new (0600, never through a link) and synced with its folder before the
store records it, off the runtime thread, and only while
the bot's sandbox cannot write the folder, checked after the folder is made: a
command that could write there could put a link for the daemon to follow. An unconfined bot's
commands can already write whatever the daemon can. A stream whose file cannot
be written stays in the store, and a turn stopped while its files are written
removes them. Retention and deletion remove a turn's files once removing its
records commits; a file removed by hand reads `artifact_not_found`. A daemon
that dies between writing a file and recording its call leaves the file, which
no record names.
Line pages of a stored copy are assembled on the storage worker; only the
bounded page crosses into the async runtime. A file's line pages are read on a
blocking worker a line at a time, up to the page and counted past it, so a file
of a gigabyte is never held whole. Byte-oriented protocol pages continue to use
SQL slicing, or read the file's page alone.

## Limits

The daemon's limits are flags on `serve`, forwarded by the client that starts
the daemon, and reported in the `ready` event as `limits`. Zero removes a
bound; the operating system is then the only limit. The agent CLI starts a
daemon with what `[daemon]` in `~/.agent/config.toml` gives, worked out for
the machine, where its own command line gives none: each key is a flag's
name without `--max-` and with `_` for `-` (`processes`, `input_bytes`,
`load`, ...), and its value a number or a formula of `cpus` and `memory`
(bytes), as `"cpus * 64"` or `"max(memory / 16, 64 MiB)"`, with `+ - * /`,
parentheses, `min` and `max`, and `KiB`, `MiB` and `GiB`; `stall_timeout`
is a duration in whole seconds instead, as `"15m"`, and `durability` a
word, `"full"` or `"normal"`. A running daemon
keeps what it started with; the next start takes a change.

| Flag | Bounds | Default |
| --- | --- | --- |
| `--max-processes` | Child processes running at once, foreground or background. Waiting never counts. | 64 per logical CPU |
| `--max-lasting` | Processes that outlive their call, still running, daemon-wide: terminals and detached shell commands together. A terminal holds its slot until its whole session is gone, a detached command until it and whatever it left running in its process group (sandboxed on Linux, its pid namespace) are gone. Zero is unbounded. | 4 per logical CPU |
| `--max-active` | Turns with a live task: a model call in flight or a foreground tool. Parked turns never count. | 4,096 |
| `--max-pending` | Submissions waiting to start: queued behind a bot's own work or ready for a slot, daemon-wide. A submission that would wait past the bound answers `pending_limit` and writes nothing; one that starts at once is never refused by it. | none |
| `--max-pending-bytes` | UTF-8 bytes of those waiting submissions: their prompts and the words they quote, which wait with them. | none |
| `--max-input-bytes` | Bytes of request lines every session together has read and the daemon has not yet taken up. A line is read on credit for its first 4 KiB, and one that goes on waits for credit for the longest line (8 MiB) at once and gives back what it did not use, so readers never each hold part of what they need; an eighth of the bound is kept for lines that end within 4 KiB, so interrupts, renewals and status reads get in while long submits wait. At least one longest line and its reserve. Zero is unbounded. | a sixteenth of physical memory, at least 64 MiB |
| `--max-readers` | Most store reader connections, each on its own thread and opened as reads wait for one, for the reads clients ask for that decide nothing ([observation reads](#observation-reads)), whose bots' reads take all but one, and for turns' own reads; a person's reads may open one more. At least 1. | one per logical CPU |
| `--max-load` | The 1-minute load average at which new foreground and background commands wait while one of the daemon's is running, as make's `-l`: never while none is, so a loaded machine slows the fleet and never stops it, and `--max-processes` stays the bound behind it. One thread reads the load each second; waiters hold no slot, go in the order they came, and take a freed slot only if the gate still admits them. A call that would be refused (forbidden, asked about with no gate, an escape no gate allows) is answered at once, never held; a gated one waits for its verdict instead, so a denial comes back as soon as it is given, and one allowed starts then. A round's calls that run together are let in or held whole. A foreground command held past 1.5 s parks its turn before the call (or the batch it starts with) starts: one commit, `turn_waiting` with `{call_id, load: true, deadline_ms}` (also its view's `waiting_on`), no task, no active slot, and it survives restart. The gate's next admitting reading wakes every parked turn once the load falls, or the oldest alone on a loaded machine where none of the daemon's commands runs; a turn whose round has a later gated call is woken at that call's lapse too. A fraction is kept. Zero is no gate. Reported in `ready` as `limits.load`, `null` for none (protocol 44). | none (the agent CLI passes `cpus * 2`) |
| `--max-connecting` | Provider requests awaiting response headers, a Bedrock Runtime call's body digest included. Established streams are not capped. Both providers hold headers until the first token, so a permit is held for the whole time to first token; a bound of N caps throughput at N calls per first-token latency. | none |
| `--stall-timeout` | How long an established provider stream may go without the model's output (text, thinking or a tool call's arguments) before the attempt fails as `provider_stream_stalled` and is retried. Keepalives, status and metadata do not count; a connection that sends no bytes at all, keepalives included, fails sooner, after 2 minutes. Whole seconds, `1s` to `24h`. `[daemon] stall_timeout` in `~/.agent/config.toml` sets it, as a duration such as `"15m"`. | `5m` |
| `--max-depth` | How many generations below the bot that starts its line `create` and `fork` may make a bot (Codex's `agents.max_depth`). A bot made with no creator, or with `starts_line`, is at 0; one another bot creates is one below its creator; a fork its source makes stands where its source does, and one another bot makes is one below that bot. Each bot keeps its `depth`, so the check reads only its creator's row. Past the bound, `depth_limit`, with `depth` and `max_depth`, and nothing made; a resend of a keyed creation still answers with the bot it made. Zero is unbounded. Reported in `ready` as `limits.depth`, `null` for none (protocol 52). | none (the agent CLI passes `[daemon] depth`, 2 by default) |
| `--restarts` | How many times in a row the daemon's process may end unplanned while a turn runs, with nothing recorded for it between, before the next start ends that turn `process_interrupted` rather than continuing it, for a bot that sets no `max_restarts` of its own ([Durable state and recovery](#durable-state-and-recovery)); Pi Durable's `restartLimit`. Zero continues it always. `[daemon] restarts` sets it. Reported in `ready` as `limits.restarts`, `null` for none. | 5 |
| `--durability` | How far each commit is on the disk when it is answered: `full` syncs it first, `normal` syncs at checkpoints, faster on a busy disk, and a crash of the machine or its power can lose the last commits ([Durable state and recovery](#durable-state-and-recovery)). `[daemon] durability` sets it. Reported in `ready` as `durability`. | `full` |
| `--idle-exit` | How long, in whole seconds, before a socket daemon with no sessions, no live turns, and no running background commands exits. Parked turns are durable and resume on the next start; the client restarts the daemon on demand. | none |
| (derived) `connections` | HTTP/2 connections per provider: `max-active` divided by 64 streams per connection (both providers allow 100; fewer bounds how many turns one reset connection takes with it), 1 to 256; 64 when active is unbounded. Reported in `ready`, not a flag. | 64 |

### Bot settings

A bot's context, compaction, retention, approval hold and model-call
settings are its own:
`create` takes them as a `settings` object, the bot keeps them, a fork
copies its source's, and `inspect` reports every one as it applies, defaults
included. A setting left out takes the default below; a value out of range
answers `invalid_setting` naming it, and nothing is created. `agent run`
sets them on a new bot with the flags shown; an existing bot keeps its own.
Each bot can choose differently, so one daemon serves bots on models with
different context windows or output limits. These were daemon flags before
schema 40; a bot from before then takes the defaults. A value its provider's
family refuses, such as an Anthropic output bound below 2,048, is refused at
`create` with that provider's error. A turn calls through the shared provider,
or through a copy shaped by the bot's own output bound and cache lifetime
when it sets either.

| Setting (flag) | Meaning | Default |
| --- | --- | --- |
| `context_bytes` (`--context-bytes`) | Encoded input conversation-envelope bytes, including pinned context and separators (see [long history](#long-history-and-context-windows)). Minimum 1,024. | 8 MiB |
| `context_items` (`--context-items`) | Input conversation-envelope items, including pinned context. Minimum 2. | 4,096 |
| `note_turns` (`--note-turns`) | Omitted turns the context note lists, newest first, with the first line of each prompt. 0 lists none. | 48 |
| `compact_at` (`--compact-at`) | Percent of either context envelope that triggers compaction, and of the byte envelope that triggers tool-result elision first. Estimated completion headroom can advance the byte trigger without reducing the input allowance. | 75 |
| `compact_keep` (`--compact-keep`) | Target percent of either context envelope kept verbatim: as newest whole turns by compaction, as newest items by elision. Reduced when pinned context leaves less room. Must be below `compact_at`. | 25 |
| `compact_tokens` (`--compact-tokens`) | Input tokens per request that start elision and compaction too, whichever of this and `compact_at` comes first (see [compaction](#compaction)). 0 leaves only `compact_at`; otherwise at least 1,024. | from the model's context window |
| `post_turn_compact_percent` (`--post-turn-compact-percent`) | The soft limit: percent of the model's context window at which a turn that ends on its reply is summarized then, [after the turn](#summaries-after-the-turn), rather than mid-turn once a call reaches `compact_tokens`, the hard limit. At most the hard limit; like `compact_tokens` it needs the view's token estimate. 0 to 100; 0 leaves only the hard limit. Codex's `model_post_turn_compact_threshold_percent`. | 70 |
| `usable_window_percent` (`--usable-window-percent`) | The share of the model's context window a request may send once the bot's last call gives its bytes a token: the input limit when it comes before `context_bytes`, the rest headroom for what the estimate misses (see [compaction](#compaction)). Codex's `effective_context_window_percent`. From 1 to 100. | 95 |
| `max_rounds` (`--max-rounds`) | Model calls each turn may make; the last goes with no tool call allowed, and the turn fails `tool_round_limit` past it. | none |
| `max_drops` (`--max-drops`) | Replies in a row the model's own output cap may cut short in a turn; each is kept, marked as cut, and the model told, and the last ends the turn `provider_incomplete`. | 3 |
| `max_restarts` (`--max-restarts`) | Times in a row the daemon's process may end unplanned while one of its turns runs, with nothing recorded for it between, before the next start ends that turn `process_interrupted` rather than continuing it ([Durable state and recovery](#durable-state-and-recovery)). 0 continues it always. | the daemon's `--restarts` (5) |
| `keep_turns` (`--keep-turns`) | After each of its turns finishes, prune the bot to this many turns' records (see [Retention](#retention)). | none |
| `approval_policy` (`--approval never`) | `never`: a call a gate would hold is refused with `approval_refused` and no one is asked, as Codex's `approval_policy = "never"` refuses what would need approval; the bot keeps its gates, so what they name is what it refuses, and a call its sandbox confines still runs inside it. A bot another made takes its creator's `never`, and it can't be configured away from a bot whose creator never asks (see [tool approval](#tool-approval)). | none (ask) |
| `approval_hold_ms` (`--approval-hold`) | Milliseconds a gated call waits live for its verdict before its turn parks (see [tool approval](#tool-approval)), and a terminal read waits live for its output before its turn parks. 0 parks at once; at most 3,600,000. | 2,000 |
| `max_output_tokens` (`--max-output-tokens`) | Generated tokens per model call, including reasoning, summaries included. Anthropic calls use the model's full output limit (read inside Bedrock ids) unless this is set; set, it is sent as `max_tokens`, at least 2,048 so a legacy thinking budget of 1,024 or more fits beside the answer. Bedrock holds input plus this bound against quota from a call's start, on both endpoints (the model's maximum when it is unset), so a bound near real output buys throughput there. | none |
| `cache_ttl` (`--cache-ttl`) | Prompt-cache lifetime, `5m`, `1h` or `12h`. On Claude, `1h` goes on every cache marker of a request: the instructions', the request's own, and the pinned compaction summary's and note's, since the API refuses a longer lifetime after a shorter one; it bills each write at twice the input rate instead of 1.25 times. On OpenAI's API with a key, `12h` asks GPT-5.6 and later for `prompt_cache_options.ttl` `12h` (writes at 2.5 times the input rate instead of 1.25 times, OpenAI's default being thirty minutes); Bedrock caches OpenAI models for thirty minutes only and the ChatGPT plan is not documented to take it, so neither is sent it. Each value applies only where it is offered: `1h` leaves OpenAI at its default and `12h` leaves Claude at five minutes. Bedrock takes `1h` for Claude 4.5 and later and may refuse it for older Claude (its prompt-caching guide, read 2026-10-28), so calls to older Claude there keep five minutes whatever this says, also after `configure` switches a bot to one. A bot whose summarizer or fallback is such a model keeps five minutes on every call, since those calls carry the same pinned blocks. `inspect` reports a lifetime never set as `null`, so a client's own default can tell it from `5m` someone chose. | unset (`5m`) |
| `speed` (`--speed`) | The tier the bot's own model's calls are served at: `standard`, `fast` or `ultrafast`, each faster one at a higher price per token. A call sends it only to a model that serves it, and runs at standard on any other, as Codex sends a service tier only where its model catalog lists it; the setting is kept as asked, so a bot moved to a model that serves it gets it back. Which model serves which tier is the bot's `speeds` (see [providers](#providers-and-models)), else what the provider's model listing says of the model where its entry names `service_tiers` (as Codex reads them from its catalog; the last listing that answered, kept apart from it, so a turn asks the provider for nothing, and a failed listing keeps the last answer), else the daemon's list of exact model ids (never read from a name); `ready` announces the list as the daemon bound it, before any listing answered; `provider_models` gives each provider whose listing answered its `speeds` with the listing's tiers over the list. The ChatGPT plan's listing at `api.openai.com/v1/models` has Codex's catalog shape; an API key's has no tier field, and the daemon never asks ChatGPT's `backend-api`, which OpenAI tells other tools not to use, so a key keeps the list. The Claude API serves `fast`, its fast mode (sent as `speed` with the `fast-mode-2026-02-01` beta) on Fable 5.2, Mythos 5.2 and Opus 5.5, and on Opus 5 in research preview (not on Opus 4.8, whose fast mode Anthropic retires on 2026-11-30): twice the price or more, its own rate limit, so its own pool, which learns `anthropic-fast-input-tokens-*` and `anthropic-fast-output-tokens-*`; Bedrock serves Claude at standard only (Claude's fast-mode guide, read 2026-11-10). Each list claims only what its endpoint, region and sign-in are documented to serve. OpenAI's API on a key serves `fast` (sent as `service_tier: priority`) on the models Codex's bundled catalog gives priority, and `ultrafast` on GPT-6.1 Sol and GPT-6 Astra; the ChatGPT sign-in serves what Codex's bundled catalog lists for it, `fast` on those models and no `ultrafast`. Bedrock serves `ultrafast` on those two and GPT-6.2 Astra alone, and no `fast`, through their `us.` and `global.` profiles on runtime in any region, and under their bare `openai.` ids on Mantle in us-east-1 only (Bedrock's model cards, read 2026-11-30). Each call's `usage` event says the tier that served it. A call the provider refuses for its tier (a 400 that names the field or the value sent) fails as `provider_speed_refused`, its detail and facts naming the provider, model, region (Bedrock's, else null) and speed; it is never retried at standard nor run there in its place. A call at a faster tier that fails for capacity (a refusal for pace or overload, or `provider_response_failed`) goes again at standard at once, as Claude Code's fast mode falls back (see [pacing and retries](#pacing-and-retries)); the setting is kept. Switching it misses the prompt cache once. Calls on another model (a `compaction_model`, a fallback) go at standard. `inspect` reports the setting, `standard` when unset. | `standard` |
| `speeds` | The tiers faster than standard each model serves, `{"PROVIDER/MODEL": ["fast", "ultrafast"]}` with `*` and `?` wildcards in the pattern, `[]` for standard only, over the daemon's list: for a model the list does not name, or to take a tier from one it does. The most specific pattern wins (an exact path over any wildcard, then the most characters that are not wildcards, then the first by name). Clients send the person's `[speeds]` from `~/.agent/config.toml` with each bot and again as they change; each turn reads them as it starts, so a change needs no restart. A bot made by another takes its creator's unless its client sends its own. At most 16 KiB as JSON. | none |
| `context_windows` | The context window in tokens of each model, `{"PROVIDER/MODEL": TOKENS}` patterned and ranked as `speeds`, at least 1024, over its provider's listing, so one can be set lower on purpose: the window its compaction thresholds count from. Clients send the person's `[context_windows]` as `speeds`; each turn reads them as it starts. At most 16 KiB as JSON. | none |
| `long_context` | The input tokens past which each model's provider prices a whole request at its long-context rates, `{"PROVIDER/MODEL": TOKENS}` patterned and ranked as `speeds`: a call whose `input_tokens` (cache reads and writes included) is past its model's is filed under the `long` tier in `usage`, as Pi's model cost tiers price one past `inputTokensAbove`. OpenAI and Bedrock price GPT-5.4 and later past 272,000 (OpenAI's pricing page and Bedrock's model cards: the long rates apply to every input and output token of the request), and Anthropic and Bedrock price Claude Haiku 5.5 past 100,000 (Claude's pricing page: all input tokens, cache reads and writes included). The daemon names none: clients send the thresholds of the person's price sheet (`long.above`) as `speeds`; a call is filed by the thresholds its bot has when its usage is kept. A bot made by another takes its creator's unless its client gives its own. At most 16 KiB as JSON. | none |
| `sandbox` (`--sandbox`) | How the bot's commands, writes and edits are confined, by Codex's names: `read-only`, `workspace-write` or `danger-full-access` (see [sandbox](#sandbox)). | none |
| `writable` (`--writable`, repeatable) | Absolute folders a `workspace-write` bot may write besides its own; each is stored by the real path of what exists of it, the rest as named, so one not made yet is kept, as Codex keeps a writable root. At most 64, 32 KiB as JSON. | none |
| `readable` (none) | Absolute folders inside those the daemon keeps unreadable (`serve --unreadable`) that a sandboxed bot's commands read all the same, read-only, and its `read` tool reads for it, as Codex lets a narrower read entry win over a broader deny (see [sandbox](#sandbox)). Each is stored by its real path while it exists. A bot made by another reads only what it asks of what its creator reads: unasked, none of it; asking for others, refused. At most 64, 32 KiB as JSON. Protocol 146. | none |
| `network` (`--network`) | A `workspace-write` bot's commands may use the network. Off, or in `read-only`, the bot is neither offered nor runs `web_fetch` or `web_search` (see [sandbox](#sandbox)). | off |
| `hold_ms` (`--hold`) | How long a turn waits on a cause a person can fix (a sign-in, a key, a usage limit, a provider down or not set up) before it fails with it ([held turns](#held-turns)), up to 365 days; 0 fails at once. `hold = "5d"` in `~/.agent/config.toml` sets it on the bots the CLI and Sonny make. | 5 days |
| `trailer` (`--trailer sender,time`) | What the line after each prompt's words names for its model (see [fleet controllers](#fleet-controllers)): `sender`, who wrote it, and `time`, when it was sent, in the daemon's local time; an empty list adds no line. `trailer = [...]` in `~/.agent/config.toml` sets it on the bots the CLI and Sonny make; with none there, Sonny's agents name both. Protocol 75 (`hide_senders` before it). | `["sender"]` |
| `include_permissions_instructions` (none) | Tell the model its permissions, as Codex's setting of that name does (see [permissions block](#permissions-block)); off, the bot's turns are told none. Protocol 145. | on |
| `quiet_background` (`--quiet-background`) | The end of a background command no wait collected is left for a wait, untold (see [deferred tool results](#deferred-tool-results)): for a client that collects results itself. Protocol 46. | off |
| `outputs` (`--outputs`) | An absolute folder that holds each tool output stream cut for the model whole, one file per stream, in place of the store's copy (see [retained outputs](#retained-outputs)). The daemon makes it, owner-only, and writes there only while the bot's sandbox cannot write it; otherwise the stream stays in the store. `agent run --new` and Sonny name `outputs` beside the store unless told otherwise. | none |
| `unix_sockets` (`--unix-socket`, repeatable) | Absolute Unix sockets, or folders of them, the only ones a sandboxed bot's commands reach, such as a Docker or SSH agent socket (see [sandbox](#sandbox)). Each is stored by its real path while it exists. At most 64. | none |
| `domains` (`--domain PATTERN[=deny]`, repeatable) | With `network`, the hosts its commands and `web_fetch` reach, each pattern `allow` or `deny`, through the daemon's proxy (see [domains](#domains)), as Codex's network proxy takes its `domains`: `example.com`, `*.example.com` (its subdomains), `**.example.com` (both), `*` (every host, allowed only; each host still recorded in the audit trail). A bot another made whose creator names some reaches only those. At most 256, 16 KiB as JSON. Protocol 101. | none: every host |
| `rules` (none) | The bot's [command rules](#command-rules), as its client read them: `prefix_rules`, `host_executables`, or `invalid` with why they couldn't be read. A bot another made takes its creator's, always. At most 256 KiB as JSON. | none |
| `namespace` (`--namespace`) | The group its client puts the bot in: its daemon tools list `NAMESPACE.*` when they name no bots, and `spawn_agent` names a bot it makes `NAMESPACE.NAME` when the name has no dot. 1 to 128 of `A-Z a-z 0-9 . _ -`, as a bot name. A bot made by another takes its creator's unless its client sets one; a fork keeps its source's. Sonny sets each agent's to its name up to the first dot. Schema 108 gives every bot made before its name up to the first dot, the group the daemon used to read from the name. Protocol 96. | none: those tools list every bot and take names whole |
| `env` (none) | Variables its commands get beside the daemon's environment, as a map of name to value, as Codex's `shell_environment_policy.set` sets them for every shell: a client names a fact for its bots' shells, such as Sonny's `SONNY_STATE`. Names are a letter or `_`, then letters, digits and `_`; `AGENT_` ones are the daemon's own and refused. A bot another made takes its creator's, always, and a change reaches the bots it made, as `rules` do, so no bot plants a variable (`PATH`, `LD_PRELOAD`) that changes what a command approved to leave its sandbox runs. `inspect` shows the values, so they hold no secrets. At most 16 KiB as JSON. Protocol 53. | none |

Provider requests multiplex over HTTP/2, and one connection carries at most
the 100 streams the provider advertises; the HTTP layer queues the rest, so a
single connection would serialize a fleet to 100 model calls at a time however
many turns are active. The transport therefore keeps several connections per
provider and gives each request the least-loaded one for the life of its
stream. Each connection is one TLS session and a few kilobytes.

Parked agents cost a store row and a registry entry. An agent in a model call
costs its request body read-ahead (64 items at a time), the parser buffers, and
a connection; no transcript is held in memory. Resolved waits queue until `--max-active` has capacity, including after restart.
Interrupting a queued turn cancels that turn without starting its continuation.
A bot's `max_rounds`, when set, belongs to the durable turn, so parking or
restarting the daemon does not replenish it. The counter commits with each
model response, without an additional disk commit.

## Providers and models

A model reference is `PROVIDER/MODEL`. A provider spec is
`NAME[@ACCOUNT][=FAMILY[,BASE_URL[,KEY_ENV]]]` with two protocol families
(`@ACCOUNT` names one of [several accounts](#several-accounts-per-provider)):

| Family | Protocol | Defaults |
| --- | --- | --- |
| `responses` | OpenAI Responses API, streaming SSE | `openai` → `https://api.openai.com/v1`, `OPENAI_API_KEY`; `openrouter` → `https://openrouter.ai/api/v1`, `OPENROUTER_API_KEY`; `chatgpt` → `https://api.openai.com/v1`, the ChatGPT plan login `agent login chatgpt` saved; `bedrock-openai` → `https://bedrock-mantle.{region}.api.aws/openai/v1`, SigV4 or `AWS_BEARER_TOKEN_BEDROCK`; `bedrock-openai-runtime` → `https://bedrock-runtime.{region}.amazonaws.com/openai/v1`, SigV4 or `AWS_BEARER_TOKEN_BEDROCK` |
| `anthropic` | Anthropic Messages API, streaming SSE | `anthropic` → `https://api.anthropic.com/v1`, `ANTHROPIC_API_KEY`; `bedrock` → `https://bedrock-runtime.{region}.amazonaws.com/anthropic/v1`, SigV4 or `AWS_BEARER_TOKEN_BEDROCK` |

Protocol 130: use `ready.providers.NAME.efforts` or `provider_models`'s
`efforts` for the whole family. The provider decides whether a given model
accepts the requested level. `persistent` lists, by exact id, the models
that also take the `persistent` effort on that binding (every instance of
it): `gpt-6.3-astra` on OpenAI's endpoint and the ChatGPT plan, none on
Bedrock. [OpenRouter's catalog](https://openrouter.ai/api/v1/models)
separates batch-only entries; they are not listed as Responses models.

A Responses request carries the bot's instructions as the input's first
item, a `developer` message, rather than in the top-level `instructions`
field: from GPT-6.2 on, OpenAI places that field after the input, outside
every cached prefix, and its latest-model guide says to send stable
instructions as the first developer message (read 2026-11-22). One
convention for every Responses model and endpoint; a socket call that
continues a response leaves it out, since the server holds it.

The family `responses-ws` is the Responses API over a WebSocket per bot,
continuing from the bot's previous response where it can; for example
`--provider openai=responses-ws` or `--provider chatgpt=responses-ws` keep
those presets' endpoints and credentials. See [WEBSOCKET.md](WEBSOCKET.md).

Responses gateways can be configured as named providers, for example
`--provider gw=responses,https://gateway.example.test/v1,GW_KEY`. Model IDs may
contain slashes, so `openrouter/anthropic/claude-sonnet-4-5` is valid. A key
variable is read only when it is named in the spec or implied by a default
endpoint; a custom URL without a key field sends no credential. A key variable
that is unset or blank leaves its binding failing each call with
`provider_key_unavailable` before it is paced, not the daemon, as Codex
fails a request whose key variable is unset (see [CLI.md](CLI.md)). Compatibility
requires the request fields and streaming subset implemented by this adapter;
the family label alone does not establish support for an arbitrary gateway.

Amazon Bedrock serves both families, so a Bedrock binding is a base URL and
a way to authenticate; [BEDROCK.md](BEDROCK.md) records the survey and the
choices. `bedrock` binds Claude on Bedrock runtime, whose cross-region
inference profiles (`global.anthropic.claude-opus-5-5`, or `us.`, `eu.`,
`apac.` and the other geographies) route each call to whichever region
holds the model, from any source region the profile supports (AWS lists them
per profile, and `ListInferenceProfiles` names only the profiles callable from
the region asked), and `bedrock-openai` binds OpenAI and other models on Bedrock Mantle, as
Claude Code and Codex do by default. `bedrock-openai-runtime` binds runtime's
OpenAI-compatible route, as Codex's `amazon-bedrock-runtime` does, for models
served only there, by inference profile. All take the region in Claude Code's
order: `AWS_REGION`, `AWS_DEFAULT_REGION`, the `region` of the active profile
(`AWS_PROFILE`, else `default`) in the AWS shared credentials file and then
the config file, else us-east-1; the first value set must be shaped like a region,
or the spec is refused naming where it came from. Both use a Bedrock API key when `AWS_BEARER_TOKEN_BEDROCK` is set, and
SigV4 otherwise; a key takes no us-east-1 fallback, since a short-term key works
only in the region that made it, so with nothing naming a region the spec is
refused (Codex requires a region for keys too). `provider_models` lists runtime's models as the active
system-defined inference profiles the Bedrock control plane in its region
names (`ListInferenceProfiles`), and Mantle's as its host's `/v1/models`.
Any `bedrock-mantle.{region}.api.aws` or `bedrock-runtime.{region}.amazonaws.com`
URL without a key field signs every request with SigV4, for example
`--provider mantle=anthropic,https://bedrock-mantle.us-east-1.api.aws/anthropic/v1`
for Claude on Mantle with in-region `anthropic.claude-opus-5-5` ids. Keys come from the AWS chain in
its own order: `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY` (with
`AWS_SESSION_TOKEN`) when set, otherwise whatever the AWS CLI resolves for
`AWS_PROFILE` or the default profile, SSO and assumed roles included, through
`aws configure export-credentials`, asked once at start for every SigV4
binding and waited on at most three seconds. Keys the CLI cannot resolve
by then (no login yet, an expired SSO session, a stalled CLI) do not stop
the daemon: the binding's `ready.providers` entry (its `family`, `url`,
`transport`, the `efforts` its family takes, `speeds`, the models its
built-in list names with the tiers each serves faster than standard, and
whether it offers `web_search`) carries `unresolved` with
the reason (its detail clipped to 200 bytes), and its next call resolves
again, so `aws sso login` fixes it without a restart.
A call with no usable keys fails before it is paced, admitted or its body
read.
Temporary keys are re-resolved in the
background five minutes before they expire, at most every ten seconds, and
once on a 401 or 403, which retries the call as `provider_login_refreshed`.
A 401 or 403 whose `x-amzn-ErrorType` is one of the AWS SDKs' clock-skew
codes (`RequestExpired`, `InvalidSignatureException` and the rest), as for
a request signed before the machine slept, retries at once as
`provider_signature_expired`, signed again with the time now. So does any
other 401 or 403 whose `Date` header is more than four minutes from when
the request was signed, the AWS SDK for Java's skew rule.
Bedrock URLs must be https; the environment variables that carry the key
id, secret and session token are kept out of shells, as are the `AWS_PROFILE`, `AWS_DEFAULT_PROFILE`, `AWS_REGION` and
`AWS_DEFAULT_REGION` that picked them: a bot's AWS commands choose their
own. Mantle takes
the body unsigned; runtime signs its SHA-256, so a runtime call reads its
history from the store twice, once to digest it and once as it streams. A key field
instead sends a Bedrock API key the family's own way, as
`--provider b=anthropic,https://bedrock-mantle.us-east-1.api.aws/anthropic/v1,AWS_BEARER_TOKEN_BEDROCK`;
short-term API keys last at most twelve hours and are read once. Bedrock has no
WebSocket transport, so `responses-ws` is refused for it. Bedrock publishes no
rate-limit headers, so its pools learn no allowance and are paced by refusals
alone: a 429 naming no delay closes the pool for a second, doubling to 32 while
refusals continue, until a call's stream completes.

`--provider chatgpt` spends a ChatGPT plan instead of an API key, through
OpenAI's Sign in with ChatGPT for open-source tools
([developers.openai.com/siwc](https://developers.openai.com/siwc/token-sharing-open-source),
read 2026-10-20; a preview). `agent login chatgpt` signs in, in the CLI's
own process: it registers a client for the user and workspace on the first
sign-in (`client_id=dynamic_agent_client`, PKCE, a `127.0.0.1` callback,
default port 1455), checks the ID token against OpenAI's keys and the plan
scope `chatgpt.tokens.use.direct`, and writes `~/.agent/keys/chatgpt.json`,
which no sandboxed bot reads (`AGENT_CHATGPT_LOGIN` names another file), with
mode 0600 (a sign-in an older version saved at `~/.agent/chatgpt.json` moves
there, with its `host-id`, when the daemon starts or `agent login chatgpt`
runs, so signing in again is not needed); `--as ACCOUNT`
saves another plan's login as `~/.agent/keys/chatgpt@ACCOUNT.json`, where
no sandboxed bot reads it (beside the file `AGENT_CHATGPT_LOGIN` names, where
it names one), for the instance `chatgpt@ACCOUNT`. Later sign-ins
reuse the issued client and must return the same account (`sub`), else
`login_account_changed`; a first sign-in without the plan scope is still
saved, so the next one reuses its client. The printed address leaves out
the `id_token_hint` the browser is given. Over SSH the browser is not opened
and the callback port has to be forwarded. A per-machine host id is kept beside it in
`host-id`, so a login copied to another machine (OpenAI's documented way to
use a VM) does not carry this machine's id. Delete the login file to
register anew.

The daemon reads that file at startup and sends the access token as the
bearer to `https://api.openai.com/v1/responses`; OpenAI says to use this
endpoint, not ChatGPT's `backend-api`. Access tokens last an hour and refresh
tokens are single-use, so the daemon is the one refresher: two minutes before
expiry, after pacing and admission but before sending, it refreshes under a
lock (in-process, and `flock` on `chatgpt.json.lock` across daemons sharing
the file) and writes the rotated pair back before using it. A file holding
another token than the one in memory (a new sign-in, another daemon's
refresh) is taken as it is. A 401 for the held token refreshes it once and
retries without backoff (`provider_login_refreshed`); a 401 moments after a
refresh holds the turn on `provider_login_rejected`, naming the file
([held turns](#held-turns)). A
refused refresh answers `provider_login_expired`, naming the file and
`agent login chatgpt` (for `invalid_client`, to delete the file and register
again); a 5xx or 429 from the token endpoint keeps the token
set and is retried with backoff (a 429 as `provider_login_throttled`). A
sign-in takes the same lock before writing. Requests on the plan group the bot's tools in one namespace, `agent`, since
the route takes function tools only grouped or as `additional_tools`; a call
comes back naming it and is replayed as it came. They carry no
`max_output_tokens`, which it refuses,
and its usage limit (`subscription_sharing_usage_limit_exceeded`, a 429 or a
failed stream) holds the turn on `provider_quota_exhausted` rather than
pacing and retrying it ([held turns](#held-turns)); a stream that fails with
`subscription_sharing_usage_unavailable` or `_user_unavailable` is retried
with backoff as `provider_plan_unavailable`. Not yet measured on a real plan: prompt-cache hit rates
at this endpoint, `responses-ws`, and which request fields it accepts beyond
those OpenAI lists.
A new sign-in needs no restart: the daemon takes the file's token set at its
next refresh or 401. A missing, unreadable or plan-less file fails startup
with `provider_login_unavailable`. The login goes only to that
endpoint: a `chatgpt` spec naming another URL authenticates with the key
variable it names, or with nothing, so a local or synthetic endpoint never
receives the real token.

### Several accounts per provider

Specs that share a name are **instances** of one provider, each a full
binding with its own credential, pools, cooldowns, sockets and sign-in, so
two accounts give two rate-limit buckets. A bot's model path stays
`NAME/MODEL`. `@ACCOUNT` says what each one signs as:

- On Bedrock (`bedrock`, `bedrock-openai`, `bedrock-openai-runtime`, or a
  Bedrock URL), an AWS profile: its keys through
  `aws configure export-credentials --profile ACCOUNT` and its region before
  `AWS_PROFILE`'s (`AWS_REGION` still comes first). The `AWS_*` keys and
  `AWS_BEARER_TOKEN_BEDROCK` in the environment are ignored, so a stray key
  never signs as another account.
- On `chatgpt`, the login `agent login chatgpt --as ACCOUNT` saved, in
  `~/.agent/keys/chatgpt@ACCOUNT.json`.
- Anywhere else, the variable that holds the key, as `KEY_ENV` would.

Beside a `KEY_ENV`, `@ACCOUNT` only names the instance, and the key comes
from that variable, as for several Bedrock API keys. The same instance twice
is refused (`duplicate_provider`), and so are instances of one name that
speak another API family or transport (`invalid_provider_spec`). Each family:

```sh
# Claude on Bedrock runtime, three AWS accounts
AGENT_PROVIDER="bedrock@team-a bedrock@team-b bedrock@team-c"
# GPT on Bedrock Mantle, and on runtime's OpenAI route
AGENT_PROVIDER="bedrock-openai@team-a bedrock-openai@team-b"
AGENT_PROVIDER="bedrock-openai-runtime@team-a bedrock-openai-runtime@team-b"
# Bedrock API keys instead of profiles: one variable each
AGENT_PROVIDER="bedrock@a=anthropic,https://bedrock-runtime.us-east-1.amazonaws.com/anthropic/v1,BEDROCK_KEY_A
                bedrock@b=anthropic,https://bedrock-runtime.us-east-1.amazonaws.com/anthropic/v1,BEDROCK_KEY_B"
# OpenAI and Anthropic keys
AGENT_PROVIDER="openai@OPENAI_KEY_A openai@OPENAI_KEY_B"
AGENT_PROVIDER="anthropic@ANTHROPIC_KEY_A anthropic@ANTHROPIC_KEY_B"
# Two ChatGPT plans, each signed in once
agent login chatgpt --as work && agent login chatgpt --as home
AGENT_PROVIDER="chatgpt@work chatgpt@home"
```

OpenAI's [Sign in with ChatGPT terms](https://openai.com/policies/sign-in-with-chatgpt-terms/)
(section 3.1, read 2026-12-09) forbid rotating accounts or pooling plan usage
to get past usage limits.

A bot calls the instance its cache key ranks first (rendezvous hashing, so
an instance added or removed moves only the bots that rank it first), its
home, and stays there so its prompt cache stays warm. While a refusal that
closes a pool (a rate limit, an overload, a quota) closes home for its
model, its calls go to the next instance in the bot's order that would take
them at once: open, with a place free in its ramp and no turn parked for
one. The refused call goes there again at once, and later calls follow
until home opens, then come back. When no other instance would take the
call at once, it waits at home. An instance that would only park it costs
the wait there and a prompt cache written on both (measured in a restart of
150 bots over two accounts: bots that moved to a full account parked 30
seconds there and then queued again at home, about 30 seconds of the burst). Each move
is one live `instance_changed` event (`bot`, `turn`, `from`, `to`, and
`error`, the refusal's code while it still closes the instance left, else
null). On a socket, the bot's connection on the instance it left closes and
the next call opens one on the new one. A refusal no other instance would answer
differently (a rejected key, a failed sign-in, a model the account does not
serve) is not a move: it fails or holds the turn, its detail starting with
the instance's name and its facts naming it as `instance`. Weights, other
strategies, spreading one bot's calls and moving mid-turn are left out, as is
failing over to another provider (that is `[fallbacks]`). The model listing
is the first instance's. `ready.providers.NAME` holds the first instance's
binding. When there are several instances, or a single named account
(protocol 124), `instances` lists their bindings by full name. An explicit
`--provider NAME@ACCOUNT` must match one of them. For several instances,
`stats.providers.NAME` gives each instance's pools under `instances` and
the number of bots off their first instance under `away`.

Responses requests explicitly include `reasoning.encrypted_content` even when
no reasoning effort is configured, because a model can reason by default.
[OpenAI's reasoning documentation](https://developers.openai.com/api/docs/guides/reasoning)
checked 2026-09-14 says stateless output already includes encrypted content and
continues accepting this legacy opt-in. We retain it for older compatible
endpoints. Gateway rejection of this field has not been reproduced here; there
is currently no provider option to omit it and no automatic retry with a changed
request. Preserve returned reasoning items verbatim for stateless continuation.

HTTP and streamed provider failures retain stable error codes and useful detail.
A rate limit the provider reports inside the stream (a Responses `error` or
`response.failed` frame with code `rate_limit_exceeded`, including the top-level
`code` on `error` events regardless of message wording) is
`provider_rate_limited` with the provider's message as detail, distinct from
`provider_incomplete`, which remains a response the model could not finish; a
rate limit refused at the HTTP layer stays `provider_http_429`. A failed
response (`response.failed`, or an `error` event) whose code none of these
names, or that names none, is the provider's own failure,
`provider_response_failed` with its message as detail, and is retried as Codex
retries it (`parse_failed_response`); one with a code Codex treats as terminal
(`invalid_prompt`, a policy, a spend limit, `model_not_found`, ...) stays
`provider_incomplete`, as does a response that ended `incomplete`. The event's
kind and code decide it, never its words. A complete
HTTP 429 body with `error.code` or `error.type` equal to `insufficient_quota`
becomes `provider_quota_exhausted`, without retrying or pausing the shared pool
(with [several accounts](#several-accounts-per-provider), it closes that
account's pool as a rate limit does, so its bots move); the turn is held on
it ([held turns](#held-turns)).
Transport failures (`provider_connection_failed`, or `provider_connection_os_N`
when an OS error code is known) carry the cause chain as detail: the URL and
the HTTP, TLS, or socket layer that failed, never a header. The selected provider's credential is redacted from decoded messages (and its
standard JSON-escaped representation) before the 512-character detail limit.
HTTP error bodies are read only up to 4 KiB. Oversized, interrupted, malformed
JSON, and unsupported JSON captures omit detail rather than publishing partial
credentials or unrecognized serialized representations. JSON string bodies are
decoded; complete plain-text messages remain supported. This does not attempt
to recognize arbitrary encodings of secrets or unknown credentials.


History items are stored in the family's native encoding and streamed into
requests by reference, without translation. A bot is therefore bound to its
provider family at creation; `create` accepts `model`, `instructions`, and
`effort` (`low`, `medium`, `high`, `xhigh`, `max`, and `persistent` on a
model its provider lists under `persistent`), and a
fork inherits its source's binding.
A turn may override the model within the same family (`submit` with `model`, or
`run --model` on an existing bot); a different family is rejected with
`provider_family_mismatch`. A turn may likewise run at another effort level
(`submit` with `effort`, or `run --effort` on an existing bot); a level
the family does not take is `invalid_effort`. It may run at another speed
the same way (`submit` with `speed`, or `run --speed` on an existing bot),
which reaches the turn's calls on its own model as the bot's `speed`
setting does, and the agents it makes with `spawn_agent` and its commands'
`AGENT_SPEED`. Each override is recorded
on the turn and in its `accepted` event, and the bot's default is unchanged. A
steer that names a level joins only a running turn at that level. Cross-family handoff of a
conversation is not implemented; it would be an explicit lossy fork that
discards provider-specific state such as thinking signatures.

Anthropic requests carry a `cache_control` breakpoint after the instructions
and top-level automatic caching for the growing history, so repeated prefixes
are read from the provider cache once they exceed the model's minimum; the
[live run](ANTHROPIC_SMOKE.md) records the effect. The cache keeps entries
only at breakpoints, and a request looks for one only about 20 blocks back
from each of its own; every thinking block, tool call and tool result is a
block, so a round of ten or more parallel calls would put the last request's
entry out of reach and write the whole history again. Each request therefore
also marks where the last one ended: the last block of the window item
before the newest reply (none when that block is thinking, blank text or
already marked). On a synthetic endpoint that caches this way, a 20-round
turn of 10 and 20 parallel calls read 5.7% and 3.0% of its input from cache
without the mark and 90.8% and 90.6% with it, as calls of 4 did either way.
With the instructions and a compaction summary that makes four breakpoints,
the most the API takes. Anthropic caches any
byte-identical prefix, so a fork reads its source's cache with no key.
Responses requests carry a `prompt_cache_key`, also sent as the `session-id`
header that the ChatGPT backend routes on: the store's identity plus the id
of the bot whose cache the call shares. That is the bot's own id, except that
a fork shares its source's key, because a fork copies its source's
instructions and tools and so its first call repeats the source's prefix.
A summary sent as a copy of the bot's call uses the bot's key; one sent as a
request of its own adds `-summary`, since its prefix differs.

Within a turn, Responses calls over HTTP also return the ChatGPT backend's
sticky-routing token. The backend sends `x-codex-turn-state` on a turn's
first response, and each later call of that turn sends the first token back,
so the backend can route it to the server holding the turn's cache. Codex
does the same and never carries a token into another turn (openai/codex
aa38089, `core/src/client.rs`, read 2026-09-25). A new turn and a summary
request of its own start without one; a summary sent as a copy of the call
sends the turn's token, so it reaches the server that holds the call's
cache. A turn that parks on a wait or a rate limit keeps its token
in the park record, so its calls after resuming send it too. The socket path
does not carry the token. On short Terminal-Bench tasks over HTTP on
2026-09-25, 1 to 4 calls per task read nothing from the cache, while the calls
around them read the whole previous request. An A/B run that day (18 trials
per arm) found the token left those misses unchanged, but calls that read only
an older prefix fell from 21 to 4.

Newer Claude models bind each replayed thinking block to the exact
conversation before it (system prompt, tools, and earlier messages) and, for
accounts created on or after 2026-08-31, reject a block whose earlier context
changed. A signature is also only valid for the model that wrote it, on the
endpoint that holds its key. Anthropic requests therefore send a block only
while the context in front of the window, the model, and the endpoint are the
ones it was written under. Each request fingerprints all three (the encoded
pinned prefix, the tools as sent, the window's first item, the provider's URL,
and the model);
when the fingerprint differs from the bot's last, the window slid, a
compaction or note landed, the tools changed between turns, a turn or fork
runs on another model, or the
provider name now points at another endpoint, and
every node written before that request is sent without its thinking from
then on. Other harnesses do the same by recording the producer on each
message (pi-mono d5b3de2 `transform-messages.ts`, opencode 1743d1a
`to-llm-message.ts`); here every node above the bot's strip was written by
requests under the current fingerprint, so the bot's record says it once. Removing a leading run of blocks is allowed; later blocks keep
theirs. A summary sent as a copy of the bot's call replays what that call
would, bound the same way; a summary request of its own carries no
thinking, since its instructions differ. Each node records at write time how many bytes its thinking takes,
so a request still knows its length before it reads the items it streams;
the bot records the fingerprint and the first node still bound to it. This
costs the reasoning in the stripped blocks once per change, which already
invalidated the prompt cache from that point. Every Anthropic request opts
into the check with the `thinking-binding-controls-2026-08-01` beta header
and `thinking.block_binding.prefix_mismatch_behavior: drop_block`, so older
accounts get the same check and a mismatch the runtime missed costs the
dropped blocks rather than the turn. The response reports each drop in
`input_transformations`; the runtime publishes the count as a non-durable
`thinking_dropped` event, which should never appear. The synthetic endpoint
in the tests refuses mismatches outright, as `error` would.

The Messages API also refuses a text block that holds only whitespace ("text
content blocks must contain non-whitespace text"), and a model can reply with
one. The node keeps the reply as the model wrote it, and every Anthropic
request, Bedrock's included, leaves such blocks out as it reads its items,
with a message they were all it held, as Pi does (pi-mono
`packages/ai/src/api/anthropic-messages.ts` `convertMessages`, read
2026-11-18). Blank is JavaScript's `trim`, as there, so a zero-width space is
text. The request keeps the length the store counted: a block left out goes
as spaces after the message's content, and a message left out as spaces in
its place, its comma one of them. A summary request reads its items the same
way.

A provider can also fail to read a replayed block back with nothing in front
of it changed. On 2026-10-11, Opus 5.5 and Fable 5.1 on Bedrock
answered such requests with server errors about restoring the reasoning (the
exact text was not kept), often in a sub-agent's long tool-using turn. The
same body fails every time, so retries never cleared it and every later turn
of that bot repeated it; switching models only helped because a block from
another model is dropped unread.

The runtime reacts only to error types the providers publish, never to
message text. Neither Anthropic nor Bedrock publishes one for unreadable
thinking: a replayed block whose signature is altered or cannot be decrypted
is documented to fail with a plain 400 `invalid_request_error`, and a 400 is
final for its body. So after a 400 on a request that replays thinking, the
call sends it once more without that thinking (its `retry` event carries
`thinking_withheld: true`, within the normal retry and token budgets). Only
if that request is accepted is the strip recorded on the bot as a binding
change, so later requests leave those blocks out and keep the thinking
written after; a 400 the thinking did not cause fails the second time too
and changes nothing. The cost is one extra request on such a 400, and on a
recovery the withheld reasoning and a cache miss from the first stripped
node, once. Server errors, including an in-stream `api_error`, are retried
with the body unchanged, so the 2026-10-11 failures, if they recur in that
form, are not recovered: a bot switches model to get past them. The error
text, if it is seen again, is worth keeping. Why Bedrock could not read the
blocks is not known; global cross-Region profiles (#99) are an unverified
suspect.

Empty instructions omit the system block, since empty text
cannot carry an Anthropic cache breakpoint; automatic caching remains enabled.

### The Anthropic cache lifetime

Anthropic's default prompt cache lives five minutes from its last read, and a
foreground tool call may run ten. On 2026-09-25 a Sonnet 5 bot idle for eight
minutes between two calls read only its 2.3k-token system and tools prefix
from cache; the 6.8k-token conversation was written again at 1.25 times the
input rate. The one-hour cache read all 9.0k, but it bills every write at
twice the input rate, idle or not. A bot chooses with `cache_ttl`; Sonny and
the CLI's policy give Claude bots `1h`, which also covers parked waits and
gaps between turns. The daemon sends no request to keep a cache alive: a
cache that lapses is written again by the next call. Writes are recorded by
lifetime, from Anthropic's per-lifetime split or, when a report has none, as
the request asked. The Responses cache needs no lifetime: the ChatGPT backend
still read 7.4k of 7.7k tokens after a 20-minute gap, and it refuses
`prompt_cache_retention: "24h"` with a 400.

A bot created with `--fallback PROVIDER/MODEL` (`create.fallback`, a known
provider's model in the bot's family, inherited by its forks) sends a request
a safety classifier declined (`stop_reason: "refusal"`) to that model, on the
same body, and only that request: the next goes to the bot's own model again,
with the fallback's answer in its history. Other bots end the turn with
`provider_refusal` as before, and so does a refusal the fallback repeats. It
is a bot's choice because a fallback answers with a model the caller did not
pick and bills at that model's rate. A bot that names none takes the
daemon's: `serve --fallbacks PATTERN=PROVIDER/MODEL`, repeatable, by the
turn's `PROVIDER/MODEL` path with `*` and `?` wildcards, the most specific
pattern winning, as a bot's `speeds` reads them, announced in `ready` as
`fallbacks`. Clients pass the person's `[fallbacks]` from
`~/.agent/config.toml`, so an entry reaches every bot, also one made before
it, once the daemon starts again; neither the CLI nor Sonny copies one into a
bot (Sonny takes back one an older Sonny copied in). A turn that ends in
`provider_refusal` names the model the request was sent to again as
`fallback`, or null when none was.

The retry is published as a `retry` event with the refusal as its error and
`fallback` naming the model, and the answer as a non-durable `model_fallback`
event with `from` and `to`; its `usage` event names the fallback's provider
and model in `models`, so it is priced at that model's rates. On the Claude
API, when the fallback is on the bot's own provider, the retry redeems the
refusal's `stop_details.fallback_credit_token` (the
`fallback-credit-2026-07-01` beta), so the fallback's cache writes are priced
as if it had run there all along; a 400 to the credit sends the same retry
without it. Bedrock requests send no credit: the beta is documented there, but
Mantle answered a beta it did not take with a 400
([BEDROCK.md](BEDROCK.md)), and this one has not been tried there.

Anthropic's server-side fallback (`fallbacks: "default"`) is not asked for:
its sticky routing sends the same conversation to the fallback model for about
an hour, where this one goes back to the bot's model at once. Its
`server-side-fallback-2026-07-01` beta is still sent on the Claude API, so a
history that holds an answer it served replays: a `fallback` content block
marks each switch. Blocks before the last one are a declined attempt's partial
output: its non-empty text is kept as part of the answer, while its thinking
and tool calls are neither stored, replayed, nor run. The marker is stored in
place, since the API checks the thinking around it by its position, and the
response's per-attempt `usage.iterations`, when present, replace its top-level
usage.

The protocol described here is from Anthropic's documentation, read
2026-10-29: [Refusals and fallback](https://platform.claude.com/docs/en/build-with-claude/refusals-and-fallback)
and [Handle streaming refusals](https://platform.claude.com/docs/en/test-and-evaluate/strengthen-guardrails/handle-streaming-refusals),
which lists Bedrock. A refusal may follow partial output, which is discarded;
its `stop_details` names a `category` (kept in the error's detail and facts)
and an `explanation` (a fact, bounded as a detail is), and may name a
recommended model and a credit. Every refusal says how far the answer got:
`mid_stream`, whether the model had begun a block of it, and
`written_tokens`, the output tokens the provider counted for it (not
`output_tokens`, the turn's own count). Any failure that came with a
response keeps the provider's id for the request as `provider_request_id`
(Anthropic's `request-id`, OpenAI's `x-request-id`, Bedrock's
`x-amzn-requestid` header; not `request_id`, the client's key), as Codex
keeps `upstream_request_id`: the id a support case asks for. Every policy
stop a Responses provider types, as Codex types each apart, is a
`provider_refusal` too, on OpenAI's own API and on Bedrock's Mantle and
Runtime routes, over HTTP or a socket: a failed stream or `error` event
coded `cyber_policy`, `bio_policy`, `content_policy_violation` or
`misalignment_policy_violation` (category `cyber`, `bio`, `content_policy`,
`misalignment`, the code without its policy suffix, as Anthropic names its
categories), the same code in a 400's body, and a response the content
filter stopped (`incomplete_details.reason` `content_filter`, category
`content_filter`). Its detail is `category NAME` and its message the
`explanation`; a model's own `refusal` content is one with its words.
`invalid_prompt` names no policy and stays `provider_incomplete`, as Codex
reads it as an invalid request. The fallback's thinking blocks
are dropped by the API when the bot's model reads them back
(`input_transformations` reason `model_binding_mismatch`), which is not
counted as a binding drop; only `prefix_binding_mismatch` is. A live refusal
was not reproduced, so the fallback path is covered by parser and
synthetic-endpoint tests.

A request declined partway through the model's answer (`mid_stream`) was
declined for what the model was writing, not for what was sent: a turn that
ends so leaves its context as it is. A turn that ends with `provider_refusal`
before the answer began leaves what the declined request
added since the model last answered (the prompt, when it was the turn's first
request, or the latest tool results and any steer) out of later requests, as
Anthropic's [streaming refusals](https://platform.claude.com/docs/en/test-and-evaluate/strengthen-guardrails/handle-streaming-refusals)
guidance says to: "you must reset the conversation context before
continuing... Attempting to continue without resetting will result in
continued refusals." Each item becomes a note naming the refusal's category,
so the model knows something was declined: a tool result keeps its call with
`[This tool result is left out: ...]`, and a message becomes `[A message here
is left out: ...]`. A message a person or another bot steered into the
turn goes back in line as it was sent, a queued message of its own with its
words, pictures, effort, quotes and sender, for the turns after this one;
its place says `[A message here is left out and sent again after this turn:
...]`. A strict steer (`expected_turn`) is for that turn alone and an
attached note is a note, so both stay notes; a queued message has no turn
to join, so one the classifier declines again as its turn's first request
is noted, not sent a third time. A note is padded with spaces to the size of the item it
replaces, so the context's byte accounting does not change; a shorter wording
is used where the full one does not fit, and an item too small for any keeps
its own. Everything before it is unchanged, so no thinking binding or prompt
cache is touched. The originals stay in the `declined` table (schema 61):
turn listings and the history reads (`history_items`, `history_read`,
`history_search`, `result`) show them, and a retry with the same request id
still matches the person's prompt. A node another bot also reaches, as a fork taken while the
request was out does, is that bot's history too: it and what came before it
stay as they are.

`effort` (`low`, `medium`, `high`, `xhigh`, `max`) maps to Responses
`reasoning.effort` with summaries requested, and to Anthropic adaptive thinking
(`thinking.type: adaptive` with summarized display) plus `output_config.effort`.
Both families offer these levels; the model decides which it accepts.
A Responses validation error (HTTP 400 or 422 or in-stream) naming
`reasoning.effort` or `effort` in `param` is final as `provider_effort_refused`.
A generic 400 may retry without replayed reasoning; it keeps the requested
level. Message wording never identifies an effort refusal.

[GPT-6.3 Astra](https://developers.openai.com/api/docs/models/gpt-6.3-astra)
(checked 2026-12-12) is `openai/gpt-6.3-astra`, `chatgpt/gpt-6.3-astra`
or `openrouter/openai/gpt-6.3-astra`. The model supports fixed efforts through
`max`. The OpenAI API speed catalog lists [Fast](https://developers.openai.com/api/docs/guides/fast-mode)
(priority); the ChatGPT
plan uses its own catalog and listing. [Bedrock](BEDROCK.md#gpt-63-astra)
uses the profile or model id it lists.

`persistent` runs a turn in GPT-6.3 Astra's persistent mode, as Codex does
(openai/codex 2c8b08b): the request names effort `disabled`, the
Responses name for it, as does an effort mark. Codex's words for the
model, verbatim (its catalog's `persistent_instructions` and
`persistent_turn_budget`), go as developer messages: the mode's
instructions ahead of the prompt of the turn where it starts and a notice
where it stops; ahead of each persistent turn's prompt, its budget and a
deadline a day after the prompt was written; and after the window on each
call of a persistent turn, the time (`<current_time_reminder>`), with a
fresh deadline once twelve hours have passed. All but the time are
written again the same on every call, so the cache holds. Since the time
is never stored, a persistent turn's calls go whole rather than continued
over a socket, which would keep each call's time on the server. A model or
route that does not serve it, Bedrock's included, refuses it with
`invalid_effort` at `create` or a change of model, and a turn that asks
for it fails with that error before any call.

A turn at another effort than its bot's, on a model that takes a change of
effort inside the conversation, keeps the bot's effort on every request, so
the history's cache holds: where each turn whose effort differs from the one
before it starts, its prompt goes after an item that sets the effort from
there on. Claude's is a `system` message with an empty `content` and its own
`output_config.effort`, sent with the
`mid-conversation-output-config-2026-07-01` beta, on Fable 5.2 and 5.1,
Mythos 5.2 and 5.1, Opus 5.6, 5.5 and 5, Sonnet 5.6 and 5.5, and Haiku 5.5
(Anthropic's effort guide, read 2026-12-23). Anthropic lists the beta on
Bedrock too, but Mantle refuses a beta it does not take with a 400 and this
one has not been tried there, so Bedrock requests run the turn at its effort
as before ([BEDROCK.md](BEDROCK.md)). OpenAI's is a
`configuration_update` item with `reasoning.effort`, from GPT-6 on, on its
own API with a key (its reasoning guide, read 2026-11-22); Bedrock's OpenAI
models and the ChatGPT plan are not documented to take it. A turn that asked
for no effort runs at the bot's, and a turn after a boosted one says so. The
items are made as the window is read from the effort each turn's prompt
holds (schema 113: the prompt node keeps its turn's effort, so a fork keeps
it after its source is deleted), the same every time, so they stay in place.
On a model that takes marks, a window and a summary's copy of it keep room
for its marks within `context_bytes` and `context_items`, each at the
longest mark's size. A `max` mark survives a family switch. A prompt from
before schema 113 holds no effort and gets no mark, as its request had
none; the migration gives a turn still running or parked its own. Other models, a
fallback to one, and a bot without an effort of its own run the turn at its
effort on the request, as before.
Every Anthropic call sets `max_tokens` to the model's full output limit:
128,000 for Claude 4.6 and later, 64,000 for Haiku 4.5, Sonnet 4.5, Opus 4.5,
Sonnet 4 and Sonnet 3.7, 32,000 for Opus 4 and 4.1, and 8,192 for the Claude
3.5 models, and 4,096 for the other Claude 3 and Claude 2 models. A lower cap fails any answer that runs past it (a
32,768 cap cut off a Sonnet 5 benchmark task mid-answer), and Anthropic counts
only generated tokens against output rate limits, so the full limit costs
nothing until it is used ([rate limits](https://platform.claude.com/docs/en/api/rate-limits),
read 2026-09-25). The 128,000 and 64,000 values for current models come from the
[models overview](https://platform.claude.com/docs/en/about-claude/models/overview),
read 2026-09-25; the older values are Anthropic's published figures for those
models, not re-read on that date. Bedrock ids are read for the Claude model
they name, and a bot's `max_output_tokens` replaces the limit when set. Known legacy Claude ids (Haiku 4.5, 4.5 and
older) instead get the budget form with 2,048, 8,192, or 16,384 tokens, kept
below `max_tokens`, since current models reject budgets and older ones require
them. Reasoning summaries and thinking stream as
`thinking_delta` events; Anthropic thinking blocks and signatures are stored in
the assistant item so tool-using turns continue correctly. Usage is recorded as a
durable `usage` event per model call. HTTP requests have a 10 second connect
timeout and a 120 second idle read timeout, and no total deadline. The read
timeout restarts on any byte, so a provider that sends only keepalives (Anthropic
`ping` events or SSE comments) would hold a turn indefinitely. An established
stream therefore also fails with `provider_stream_stalled` when none of the
model's output (text, thinking or a tool call's arguments) arrives within
`--stall-timeout` (5 minutes by default), over HTTP and WebSocket alike;
keepalives, status, metadata and events of unknown types never renew that
bound, and time spent publishing deltas to followers does not count against
it. Its `detail` says what the stream sent meanwhile: `no model output for
300 s (other events: 4)`, or `nothing came for 300 s`; an idle read that
waited out its 120 seconds mid-stream is the same stall, `nothing came for
120 s`. Provider error bodies are reduced to a bounded `detail` string; codes never contain URLs or keys.
Tests exercise provider behavior through synthetic endpoints; the live runs
are listed in [EVIDENCE.md](EVIDENCE.md).

## Core ownership and resource bounds

One process uses a Tokio I/O runtime with one scheduler thread, one shared reqwest
client, and asynchronous agent tasks. Each client session drains its output
independently (a thread for stdio, a task per socket). Durable mode adds one
storage worker for all bots, a pool of storage readers (one open when
quiet, at most `--max-readers` and one more for a person's reads), and one
reader per session.
These are threads and tasks, not one process per bot. A storage reader is a
SQLite connection of its own in query-only mode on its own thread; it serves
reads whose result is bytes for a caller, today the batches of context items
that stream into a model request, so a long history's 8 MiB window is not
read on the thread every other bot's commit waits for. It sees a job's
writes once that job is answered; anything that decides against the store's
current state stays on the worker.

The worker commits in groups. It takes one job, then whatever else is already
queued, up to one full queue of 32, and runs them in order inside one
transaction; each job's own transaction is a savepoint in it, so a failed job
rolls back alone. One COMMIT, one sync, then every job in the group is
answered. No caller hears of
a write before it is durable, an idle daemon's group is one job and waits for
nothing, and under load the jobs that queued during one sync share the next.
If SQLite rolls back the whole transaction under a job (a full disk, an I/O
error), or the COMMIT fails, every job in the group is answered with
`storage_error`, including jobs that failed on their own, since they decided
against writes the group lost. The outcomes it announced are dropped and the
waiting-turn counts are recounted from the rows; if that recount fails, no
job runs until one succeeds.

Admissions (`create` and `submit`) reach that queue without the service
awaiting each commit: it queues one and reads the next request, up to 32
outstanding, so admissions that arrive together share a group, and one that
arrives alone is queued at once and waits for nothing. Each is answered after
its commit, in request order, and what followed the commit before (starting
the turn, flagging a steer) happens as it is answered. A turn started this way
is flagged at once when a steer for its bot is queued behind it, so its first
model call can already carry the steer. Every other request
waits until the queued admissions are answered (a read, a wait, or a write
that only records what its client says, until its own session's are). It
waits beside the loop: its session is parked, as a session with a read out
is, and the service goes on reading every other session's requests, so a
slow commit holds only the sessions whose requests wait for it. Those that
wait for every queued admission, and admissions, keep their order across
sessions: one that comes while another such waits, waits behind it. A
submission told it may
start a turn holds one `--max-active` slot until it is answered, so queued
submissions never start more turns than the limit; when only promised slots
stand between a submission and the limit, it waits too, since whether one
frees up depends on how the earlier ones end. A burst therefore gets the
answers it would get one request at a time. Queued replies go out back to
back once their commit lands, faster than any client reads them, so an
admission also waits when its session's output queue could not take what it
and the admissions already queued for that session will send: each reply,
and its event once for each way the session follows the bot (by name,
through `*`, or as the stdio firehose). Events reach followers from the
publisher, which runs apart from replies, so an admission's event can arrive
before or after its reply; an answered admission's events keep their room
until the publisher has delivered them, and while the session has a follow
of that bot still replaying history, until that replay catches up, since the
publisher passes such a follow by and its replay delivers the event later.
An admission that finds nothing queued still waits for the publisher to pass
those events when they and it would not fit together, so it cannot commit
ahead of an overflow they cause. It does not wait for a replay, which moves
at its client's pace; past that it is handled as a lone request always was. The storage worker also tells the
publisher how far each pass reached, so events a deletion removed before
publication hold no room and no wait. Both are bounded from the
request: a creation's record repeats the request's strings, and a reply or
event adds at most a canonical workspace and a model reference. A lost group answers each of its
admissions with `storage_error`, starts no turn, and frees their slots. A
fatal error, such as the store refusing a background command's result, exits
through shutdown: queued admissions are answered first, and the turns they
start end like any other running turn. A stdio owner that cannot take one of
those replies within its five-second timeout gets no more of them, so a
stalled consumer delays shutdown once, not once per queued reply. A stdio
owner whose output fails still exits at once, since no one is left to answer
and a blocked write cannot be cancelled.

History items are immutable, reference-counted encoded JSON buffers. Appending
allocates the new item; an in-memory fork shares its prefix. Requests stream
references to these items with an explicit Content-Length. They do not rebuild
or stringify the full conversation on each turn. Provider HTTP/TLS comes from
[reqwest](https://docs.rs/reqwest/0.13.4/reqwest/struct.Body.html), scheduling from
[Tokio](https://docs.rs/tokio/1.54.1/tokio/runtime/struct.Builder.html), and disk
transactions from [rusqlite](https://docs.rs/rusqlite/0.41.1/rusqlite/).

Current limits: 8 MiB / 4,096 items of model context per request (stored
history is unbounded), 1 MiB input prompt (`prompt_limit` past it, as
Codex bounds a person's input; protocol 99, from 256 KiB, so a reviewer's
prompt holds a large change whole), 64 KiB instructions, no bound of
the daemon's own on one reply (the model's own output cap bounds it; see
[Replies the model's cap cuts short](#replies-the-models-cap-cuts-short)), 64 KiB JSON-encoded
tool call id without NUL, unique within its turn (a longer one, one with a
NUL, or one an earlier call of the response or turn used fails the response
with `invalid_tool_call_id`, so every gated call can be listed and answered
by a command naming it alone), 64 MiB for one event of a response (an SSE
frame or a WebSocket message, held whole until it ends; Codex's WebSocket
message bound), no bound on a whole response (as in Codex and Pi: the model's
output cap ends it, and a stream that stops sending content stalls out), and
the configurable
active-turn, process, and connection-startup bounds below. Provider startup
admission, when bounded, has a 60-second timeout and releases its permit when
response headers arrive. Both live providers hold headers until the first
token, so the permit covers the whole time to first token; the bound is off by
default and the derived connection count is what keeps a fleet streaming in
parallel. Exceeding a bound is an explicit error; what keeps a long
conversation within its context bounds is [compaction](#compaction). Opaque reasoning items count toward the same byte and item
limits as text and tool history; reasoning-heavy conversations can reach the
limits sooner. They are not discarded to make history appear smaller.

Each session's output channel is bounded by bytes, as NATS and Redis bound a
slow consumer: at most 2 MiB queued or being written, each packet counting
64 bytes besides its own, and each packet capped at 1 MiB. A burst of many
small events fits as well as a few large ones. The stdio owner session
applies backpressure to producers. Socket followers never block a turn: a
follower whose queue is full has its entire session closed, including blocked
writes. This is deliberate: one session multiplexes replies and events, so
keeping its control channel open would not provide reliable delivery. Socket
RPC replies also use nonblocking enqueue and close a saturated session without
waiting in the shared command loop.
Deferred deletion and pruning replies preserve this distinction: stdio waits
up to five seconds for capacity, matching ordinary replies, while sockets
close immediately on saturation. The wait runs in the retention task.
The CLI exits with a connection error; clients reconnect and re-follow from
their last received durable cursor, or
inspect the bot and turn through the protocol. The submitted turn continues
independently. This signal does not depend on free queue capacity.
The input channel holds at most 64 bounded
requests from all sessions together, each session's in its own queue, and
the service takes the sessions with one queued in turn, one request each, as
Redis and NATS serve their clients: a client that pipelines thousands of
requests holds every other session up by one of them, not by all it sent
first. Each session reads at most 8 requests ahead, so a few busy sessions
never fill the queue for the rest. What one waiting
for an [observation read](#observation-reads) has queued stops counting
against the queue, and so does what it reads, up to its 8, while it waits:
any number of sessions waiting on reads leave the queue to the others, and
each still reaches the lease renewals it sends behind its requests. A session's own
requests keep their order. Storage queues at most 32
operations.

### Observation reads

Reads that decide nothing run beside the service loop, not in it:
`history_nodes`, `history_items`, `history_search`, `turns`, `bots`,
`events`, `message_pairs`, `usage`, `prompts` and `audit`. Each runs on one of the store's reader
connections (at most `--max-readers`, one per logical CPU by default, and
one more for a person's reads, below; WAL
readers do not block each other or the writer). One reader opens with the
store; another opens when a read is queued with no reader free to take
it, and one past the first closes after 30 seconds without a read, so a
quiet daemon holds one and a busy one widens on its own. The readers that
are open share one 2 MiB page cache budget equally: an idle reader takes
its new share as soon as one opens or closes, a busy one as its read ends
(`stats` shows the shares held as `readers.cache_kib`). As Kubernetes'
API Priority and Fairness keeps seats for each priority level, every read
is a person's or bots': a person's when the session that asked for it
is (a window's, a command line's), bots' otherwise (a turn's own, a bot's
own socket's, a session whose `hello` said `"priority":"bots"`, and the
daemon's own chores). Bots' observation reads and follows' replay pages
take at most all of the connections but one, the rest waiting in the order
they came, so a turn's own reads (its context, a compaction plan) always
find one free, and bots' reads together take at most all of them. A
person's reads may take one seat and one connection more, a reader opening
for them if need be, so a window's read never waits for bots' reads to
end, however long a history search runs, and bots keep every reader they
had. Meanwhile the loop serves every other
session, so one client's deep history read or search across every bot
holds up no other client's submit, interrupt or pause. The session that
asked waits for its read's answer before its next request is taken, so its
own requests keep their order and each session has at most one read
running or waiting. A client that hangs up, closing its end of the
socket rather than only shutting it for writing, can take no answer:
its read still waiting for a seat is dropped unread, as an HTTP server
drops a request whose client left, so whatever asks next does not wait
behind it; a read already running ends as it would, and one from a
client that only stopped sending is still answered. At shutdown, reads
still running get a few seconds to answer. A read whose task fails answers `observation_failed`. HTTP client internal buffers,
active histories, allocator retention, and filesystem cache remain part of the
memory accounting.

## Software protocol

The service speaks JSONL. `agent serve` without `--socket` serves the process
that owns its stdio and exits when stdin closes; that session receives every
event without subscribing (the benchmark and lifecycle tools use it). With
`--socket PATH` it is a daemon: it prints `ready` once on stdout, accepts any
number of Unix-socket sessions, and runs until `shutdown`, SIGTERM, or SIGINT.
Each socket session begins with a `ready` line and must `follow` the bots it
wants to observe. `ready` carries the protocol version, and the CLI and
`agent_client` refuse a daemon of any other with
`daemon_protocol_mismatch`: the daemon and its clients ship together, and
none keeps an earlier protocol working. `agent start` and `agent run` never
start a second daemon for the same socket: they refuse a newer one, and
replace an older one at once, its running turns continuing on the new one
(docs/CLI.md).

`agent shutdown` returns once the daemon process has exited, so a caller may
copy or reopen the store: the daemon answers the request first, then parks
running turns, commits their records and closes the database. The `ready` line
carries the daemon's `pid` for this. The command fails with
`daemon_shutdown_timeout` after 30 seconds.

`shutdown` takes an optional `grace_ms`, up to 86,400,000. With it the daemon
answers, then drains: no turn starts, and each running turn starts no further
model call or tool call. A turn whose model is answering finishes when that
answer ends it; otherwise it parks at its next boundary, once the model's
answer and every call already running have committed. Calls the answer made
that had not started stay open, and run when the next start continues the
turn ([what a stop keeps](#what-a-stop-keeps)).
A `reject` submission answers `daemon_draining`; `queue` and `steer`
submissions are recorded as usual, and queued work starts on the next daemon
start. Parked and paced turns stay parked, as on any shutdown. `stats` reports
`draining: true`. The daemon exits when no turn is running or the deadline
passes, whichever comes first. A later `shutdown` can only bring the deadline
closer; SIGTERM and SIGINT still exit at once. `agent shutdown --grace DURATION` sends
it and waits that much longer than 30 seconds.

Whatever still runs when the daemon exits (the deadline passed, no grace was
given, or a signal came) parks as a pull parks it, and the next start
continues it, as capacity allows and with no `resume`: `turn_paced` says
`{"resume_at_ms": null, "stopped": true}`, and so does the turn view's
`waiting_on`. The reply it was writing is dropped and asked for again then.
A call the daemon was running gets `{error: "daemon_shutdown", detail}`,
saying the stop cut it off before its result was recorded, so it may have
had effects, that nothing has run it again, and that the daemon has since
started again and the turn goes on; its `tool_completed` says
`outcome_unknown`, as a pause says it. A call a wide batch had not reached
yet (it started with the batch) gets the same error saying it did not run,
`cancelled`. A call waiting for its verdict as the drain begins does not
start, even if allowed then, and a model call that failed sends no retry:
the turn parks, and its retry count starts over when it continues. The time the daemon
was down is not counted in `paced_ms`. A client's `wait` still open is
answered as its deadline would answer it, the parked turn reported pending
as it stands. Background commands and terminals end with the daemon as
before. A daemon that exits on a fatal error writes nothing more for its
running turns and leaves its waits unanswered, as a crash would: the next
start continues them ([Durable state and recovery](#durable-state-and-recovery)). A panic inside one turn is not fatal: that
turn alone fails with `turn_panicked` and the panic's words, and the daemon
and its other turns go on. A park says which halt held it in the
turn's `waiting` record (`halt`: `pause` or `shutdown`); schema 74 moves a
pull's park from its own flag to that. Protocol 36 parks turns on a stop; before it, they ended
`interrupted` with `daemon_shutdown`. A daemon older than 36 still ends them
that way when an upgrade replaces it.

### What a stop keeps

A stop, a pause or a crash cuts off only what the daemon was running, as Pi
Durable recovers a task its host stopped under. The calls of the round that
had not started stay open, their verdict requests with them: the turn's park
keeps them (`waiting.pending`), and when it continues they run first, as
their round was announced, each asking for its verdict again only if it had
none. The call a client was answering (a declared tool, a script) waits on
for its answer: the turn parks on it as it would once it waited past its
hold (`turn_waiting` with `answer`), so the client's answer, given before
or after the restart, is taken, and the calls after it then run. Schema
unchanged; before this, both were answered as cut off.

Protocol 24 also adds the pull cord: `pause` stops every agent until
`resume`, and holds across restarts, since the store keeps it (schema 64;
since schema 72 the `pauses` table keeps every pause, held or lifted). `{"op":"pause","reason":TEXT,"by":NAME}` needs a
reason of 1 to 4096 bytes. `by` is who pulled it, 1 to 128 bytes, or the
request answers `invalid_by`; on a bot's own socket it is that bot, whatever
the request says. It parks every running turn at once,
as a closed pool parks it (`turn_paced` with `paused: true`; status `paced`),
to continue on `resume`. The reply it was writing is dropped and asked for
again then. A call the daemon was running gets a result, `{error:
"daemon_paused", detail, pause}` (`pause` is `{reason, by, at_ms}`), saying the pause stopped it before its result
was recorded (it may have had effects; nothing has run it again); calls not
started, and one a client was answering, are kept
([what a stop keeps](#what-a-stop-keeps)). The model reads it only once the turn continues, so it also
says that work has since resumed and the turn goes on: read as a pause still
holding, the older wording made resumed models report and stop. The daemon
reruns none, and the model decides what to redo, as Codex answers the calls an
interrupt cut off; any advice about one is the client's to give. The pause ends
every background command (whose handle then answers `daemon_paused`, saying
the same), terminal, and detached command this
daemon started (the process group each leads, with what it left running
there after it exited, and on Linux a sandboxed one's whole pid namespace;
a detached command an earlier daemon started too, found again by its row;
an unsandboxed process that left that group is no longer the daemon's to
find), and from
then no turn starts: a `reject`
submission answers `daemon_paused`, `queue` and `steer` submissions are
recorded and wait, automations' runs and notes with them, and parked and paced turns
stay parked. Nothing a client runs starts either: `take_call` answers
`daemon_paused` and the call waits untaken, `approve_step` answers
`daemon_paused` and puts no step to a gate or the audit trail, and a step
already waiting on its gates that every gate allows waits on until `resume`,
which checks each waiting step again (a denial or a lapse still ends one).
Results for what already ran, `tool_result` and `step_result`, are taken as
usual. While the daemon drains for a shutdown the same holds, answered
`daemon_draining` (protocol 60). An `attach` is taken as usual. The answer is `{pause, changed,
parked}`, where `pause` is `{id, reason, by, at_ms, parked}` and the
reply's `parked` counts the running turns it parked. The pause's own `parked`
is `{bots, total}`: the agents whose running turns it parked, the first 64 by
name, and how many in all, so whoever looks can stop one before letting the
line go on. While a pause holds,
another changes nothing and answers the first with `changed: false`.
`{"op":"resume","by":NAME?}` lifts it and answers `{pause, by, changed}` with
the pause it lifted, or null when none held, and who lifted it (`by`, 1 to
128 bytes, as `pause` takes it). A lifted pause adds `resumed_by` and
`resumed_ms`; what waited,
and the turns the pause parked, start as capacity allows. Time parked by a
pause is not counted in `paced_ms`. Protocol 33 parks running turns on a
pull; before it, they ended `interrupted`. Protocol 34 keeps every pause:
`{"op":"pauses","after":ID?,"before":ID?,"limit":N?,"newest":BOOL?}` reads
them, held and lifted, oldest first (`newest` turns it), at most `limit` (1
to 256, default 64, and no more than half a reply's bytes) after the pause
`after` and before `before`, answering `{pauses, more}`; a bad page is `invalid_pause_page`. `agent pauses` prints
them. A store migrated from schema 71 keeps the pause that held, with no
agents named as parked. A
sandboxed bot's own socket refuses it with `not_permitted`, so a command
left running in a sandbox cannot let the line go on. Each
change is told to every session as a `paused` or `resumed` event, `{event,
pause, durable: false}`, a `resumed` one with `by` too. `ready` and `stats`
carry `paused`, the pause or null. `agent pause --reason TEXT` and `agent
resume` send `by` as `AGENT_BOT` when run in a bot's shell.

On shutdown, committed turn events get up to five seconds to drain through
the publisher. Background commands can keep the storage stream open; when
that deadline expires, the service cancels and awaits the publisher before
joining the stdout writer. A still-running background command therefore
cannot keep shutdown waiting for the stream to close. Committed events
remain available through replay if the drain deadline is reached.

```sh
.local/target/release/agent serve \
  --store .local/runtime/state.sqlite --socket .local/runtime/state.sqlite.sock \
  --provider anthropic --provider openai
```

Requests include a string or nonnegative integer `id`. Responses carry the same
`id` and either `result` or an explicit `error` code with optional `detail`.
A refusal a program acts on also carries its facts as fields beside them:
`bot_busy` from `submit` reports `running_turn` and `fork_point`, and
and `invalid_effort` lists the model's `efforts`. A line that is not JSON
is `invalid_json` with a null `id`; JSON of the wrong shape is
`invalid_request`, answered with its `id` when that parses, and its detail
names the unknown or ill-typed field.
Notifications carry `event`; durable ones carry `cursor`, `bot`, `turn`, and
`data`, in exactly the shape `events` replays them, and `written_ms`, the Unix
ms the event joined the store, set by the insert that writes it and never
earlier than the event before it (should the clock go back, events keep the
last time until it catches up, as a log's time index does); events from
before schema 69 have none. Durable events reach
followers in commit order: the storage worker itself hands each group's
committed events, and the outcomes of turns its jobs ended, to one publisher
before taking the next group. Tasks never publish durable events, so a
follower's cursors only rise, its greatest cursor is a complete resume
point, and a committed batch is delivered whether or not the task that
asked for it was cancelled meanwhile. Wait answers follow the terminal event
they report. Live `text_delta` and `thinking_delta` notifications keep their
own path from the turn. Example requests:

```json
{"id":1,"op":"create","bot":"Bob","workspace":"/workspaces/project","model":"anthropic/claude-sonnet-5","effort":"low","instructions":"...","tools":["shell","read","write","edit","wait","history"],"compaction_instructions":"...","created_by":"Alice","created_by_id":42}
{"id":2,"op":"submit","bot":"Bob","request_id":"work-1","prompt":"Hello","delivery":"reject","workspace":"/workspaces/project-copy","model":"anthropic/claude-opus-5-5"}
{"id":19,"op":"submit","bot":"Bob","request_id":"work-2","prompt":"Also check the docs","delivery":"steer"}
{"id":3,"op":"follow","bot":"Bob","after":0}
{"id":4,"op":"inspect","bot":"Bob"}
{"id":24,"op":"configure","bot":"Bob","bot_id":1,"instructions":"...","model":"anthropic/claude-opus-5-5","effort":"high"}
{"id":5,"op":"events","bot":"Bob","after":0,"limit":100}
{"id":20,"op":"history_nodes","bot":"Alternative","from":2,"limit":400}
{"id":6,"op":"history_items","bot":"Bob","nodes":[2]}
{"id":31,"op":"history_search","bot":"*","query":"checkpoint","before":null}
{"id":13,"op":"artifact","bot":"Bob","turn":1,"call_id":"call_1","stream":"stdout","offset":0,"limit":65536}
{"id":8,"op":"fork","source":"Bob","checkpoint":2,"bot":"Alternative","request_id":"alt-1"}
{"id":28,"op":"fork","source":"Bob","bot":"Bob.side","allow":[],"expire_ms":900000,"request_id":"side-1"}
{"id":34,"op":"fork","source":"Bob","bot":"Bob.suggest-1","allow":[],"expire_ms":60000,"request_id":"suggest-1","submit":{"request_id":"suggest-1.1","prompt":"Guess the person's next message","delivery":"steer"}}
{"id":9,"op":"interrupt","bot":"Bob","turn":1}
{"id":11,"op":"bots","after":null,"limit":64}
{"id":22,"op":"bots","after":null,"limit":64,"name":"project.*","active":true}
{"id":23,"op":"turns","bot":"Bob","newest":true,"limit":3}
{"id":30,"op":"usage","name":"project.*","since_ms":1793000000000,"bucket_ms":21600000,"limit":64}
{"id":14,"op":"prune","bot":"Bob","keep_turns":8}
{"id":29,"op":"compact","bot":"Bob","bot_id":1}
{"id":15,"op":"delete","bot":"Bob","bot_id":1}
{"id":16,"op":"follow","bot":"*","after":0}
{"id":32,"op":"follow","bot":"*","since_ms":1793000000000,"kinds":["accepted","message"]}
{"id":17,"op":"wait","handles":["Bob/1","Alice/3"],"any":true,"timeout_ms":60000}
{"id":18,"op":"stats"}
{"id":33,"op":"hello","program":"window","label":"shop.lead"}
{"id":19,"op":"provider_models"}
{"id":21,"op":"create","bot":"Carol","workspace":"/workspaces/project","model":"openai/gpt-6-luna","instructions":"...","tools":["shell","read","write","edit","wait","history"],"approve":["shell","write","edit","read"],"approver":"manual","settings":{"context_bytes":1048576,"keep_turns":16}}
{"id":22,"op":"approvals","bot":"Carol","limit":64}
{"id":23,"op":"answer","bot":"Carol","turn":7,"call_id":"call_1","request":1,"decision":"deny","reason":"not on main","by":"cli"}
{"id":24,"op":"serve_approvals","tag":"auto","lease_ms":5000,"limit":64}
{"id":25,"op":"renew_approvals","tag":"auto","lease":1790460421345}
{"id":26,"op":"answer","bot":"Carol","turn":7,"call_id":"call_2","request":1,"tag":"auto","decision":"allow","by":"approver","lease":1790460421345}
{"id":27,"op":"submit","bot":"Dave","request_id":"child-1","prompt":"Summarize the build log","delivery":"queue","from":{"bot":"Carol","turn":7}}
{"id":28,"op":"prompts","bot":"Carol","turn":7,"bytes":65536}
{"id":12,"op":"shutdown"}
{"id":21,"op":"shutdown","grace_ms":30000}
```

`history_search` is the history tool's query for clients: literal text, ASCII
case ignored, in `bot`'s turns, or with a GLOB of `*`, `?` and `[...]` in every
matching bot's, newest first. It answers as the tool does, `{bots or bot, query,
matches: [{bot, turn, handle, type, text}], done, next_before}`, up to 20 matches;
pass `next_before` as `before` for older ones. Like `usage` it reads off the
dispatch path. Sonny's commons uses it to find a bot whose history touches a new
thread.

A bot's search reads the history index (schema 128) where it has one: the
daemon keeps every node's view, as `history_read` pages it, in an FTS5
trigram index without positions in a file beside the store, `STORE-index`,
written in node ID order by a thread of its own that the store wakes after
its commits, never by a turn's commit.
A search reads the nodes past the index's reach as before and asks the index
for the rest, so an old ID is one call however far back it is. It answers
exactly as the walk does: the index names the nodes holding every three
characters of the query (of 30 characters or more, every third three), and each
node's view decides. A query under three
characters walks, and a page ends at a turn's start after 65,536 nodes the
index names (they are every bot's), as a walk's ends after 64 MiB read. A
freed node's ID is never another's, so an indexed row stays true. A store
brought forward is indexed in the background while its searches walk;
release/store_down.py removes the index on the way back and when it puts a
copy back, and the daemon builds it again. An index whose header SQLite
rejects is moved aside as the store opens, kept with its WAL as
`STORE-index.damaged-MS`, and a fresh one is built in the background while
searches walk. A move that fails leaves it in place. If SQLite rejects one only at attach time, the reader leaves
it alone and walks the primary store instead. Errors reading the primary
still fail the open. A pattern's search asks the index too, unless its bots
hold 256 nodes or fewer together, for every three characters whatever the
query's length. It finds whose each named node is before it reads the node's
text, as most are other bots'; for `*`, which matches every bot, it reads the
text first.

`history_nodes` lists immutable node references in a bot's lineage, newest first,
including inherited fork history. `from` is an inclusive node ID and defaults to
the current head. The response contains `nodes: [{node: ID, turn: TURN_ID}, ...]` and
`next_from`, the next older node or null at the root. `limit` defaults to 400
and must be 1 through 400. Bodies are fetched through `history_items`; pagination does
not copy bodies. `min_node` optionally bounds the oldest included ID.
`oldest_first: true` selects the oldest page within that range while still
returning its nodes newest first; `next_newer` is the inclusive minimum ID for
the next forward page, or null. This lets clients retain only range endpoints.
Turn IDs are inherited from each node's nearest turn-start ancestor.
Each node, here and in `history_items`, carries `written_ms`, when it joined
the history (a queued prompt when its turn started, a steer when its turn
absorbed it), set by the insert that writes it; nodes from before schema 67
have none.
`workspaces` lists each folder the page's turns ran in once, as
`{"folder", "turns"}`, so a client resolves a path a message names where it was
written even after the bot moved; a turn whose rows went with a deleted fork
source is absent. One query reads them for the whole page.
A page sends at most 256 KiB: one whose turns ran in many long folders holds
fewer nodes than `limit`, and `next_from` (or `next_newer`, oldest first)
continues from where it stopped. Its first node is always listed.
Each node keeps its place in the history tree in a narrow row beside it
(`lineage`: its parent, depth, a skip pointer chosen as Bitcoin Core's block
index chooses one, and the start of its turn), so checking that `from` is in
the lineage, finding where an oldest-first page starts, and naming a page's
turn each take O(log n) steps however deep the history is, rather than a walk
over it. Stores from before schema 73 place every node when they open. Both operations run
on a reader connection in a consistent snapshot, avoiding the serialized writer.
The fork can read its shared prefix after its source is deleted.

`history_items` accepts `bot` and 1–400 distinct `nodes`. It validates all IDs
against that bot's lineage through the same skip pointers and returns a prefix as
`items: [{node: ID, item: VALUE}, ...]` in request order. A prompt a bot's turn
wrote also carries `from: {bot, turn, bot_id}`, with `bot_id` the identity the bot's name
held when it wrote it, and one a client sent with an `origin` carries that, so a
client can say who each message came from without reading every turn. A prompt
sent with `delivery: "attach"` that a call took in also carries `attached: true`:
it rode along on that call rather than reaching the bot as a message of its own,
so a client can draw it apart from steers. The note a stopped turn leaves
carries `stop_note: true` (see `interrupt`). The store
keeps these with the prompt's node (`senders`), so they last as long as the item:
after the turn's rows go with a deleted fork source, and after its sender is
deleted or its name reused. The reply targets
768 KiB; one larger item may be returned alone if it fits the 1 MiB frame limit.
An item exceeding that limit returns `{node: ID, error: "item_too_large"}`;
other items remain readable. Callers request remaining IDs in their next batch.
IDs outside the lineage fail the whole request without returning bodies. Like `history_nodes`, this
runs on the reader connection in a consistent snapshot.

## Fleet controllers

A program driving thousands of bots needs three things a single-bot client
does not, and each is one op:

- `follow` with `bot: "*"` subscribes one socket session to every bot's
  events. Replay comes from a store-wide cursor (event ids are store-wide and
  monotonic), so a controller reconnecting after a crash resumes from the last
  cursor it saw with one request, not one per bot; `follow_live` then marks
  the switch to live delivery, and a retention gap anywhere is announced as a
  `pruned` notice first. Live delivery has the socket follower's contract:
  a lagging session is disconnected rather than allowed to hold the daemon.
  `agent follow --all [--after N]`, or `--bot GLOB` for a pattern's bots. With `kinds`, a list of one or more
  event kinds (`invalid_follow_kinds` otherwise), the follow receives only
  those, in replay and live; `follow_live` and `pruned` still come. A
  controller that never reads streamed text leaves the deltas, most of all
  events, out of its session's queue. New identities publish their `created` or
  `forked` entry to live followers. A store-level watermark records gaps from
  pruning and deletion even after the owning bot is removed; reading this
  watermark does not scan the fleet. Schema 14 seeds it once from surviving
  retention marks and missing event IDs when opening an older store.
- `wait` with `any: true` answers on the first handle that resolves; the rest
  are reported `pending`, exactly as a timeout reports them, and stay valid
  for a later wait. A scheduler reacts as work completes instead of chunking
  handles into groups of 64 and waiting for whole groups. The `wait` tool
  accepts the same field, and a parked turn's mode survives a restart.
  `agent wait --any HANDLE...` exits 0 when a successful handle resolves,
  even with peers pending; an error or timeout without a result exits 1.
  `timeout_ms: 0` polls current outcomes and returns unresolved handles as
  pending without a timer, in both the protocol op and the wait tool.
- `provider_models` asks each provider for its own model listing (`GET
  .../models` with the provider's credentials, four providers at a time,
  10 seconds each and 15 for the whole request) and
  answers `providers.NAME.models` as `{id, name?, context_tokens?,
  output_tokens?}`, or `providers.NAME.error` for a provider that would not
  list, each with `providers.NAME.family` and `providers.NAME.efforts` as the
  daemon binds it now, and a listing that answered with
  `providers.NAME.speeds`: `ready`'s, with what the listing says of the
  tiers of the models it offers over them (an entry's `service_tiers`, as
  Codex's catalog and the ChatGPT plan's listing shape them, `priority` as
  `fast` and `ultrafast` as `ultrafast`; taken only from a listing one reply
  carries together with them, else the last so told stand, and sized with it) (a
  provider a config reload added after the client connected included). It runs off the dispatch path, only when asked, under the same
  connection admission as a turn, and each provider keeps its answer, a
  refusal included, five minutes, while the listings (kept as their JSON
  text) and refusals kept across all providers stay within 2 MiB (past that
  an answer is given, not kept). A refusal for missing, expired or rejected
  credentials (a 401 or 403 included) is not kept, so a login made meanwhile
  lists on the next ask.
  The reply fits one event: a listing past
  what is left of it is `provider_models_limit` for that provider. Bedrock
  Mantle is asked at the host's `/v1/models`, and each binding offers only
  its own family (`anthropic.` models on the Messages route, the rest on
  Responses, except gpt-oss, which Mantle lists but refuses on Responses). OpenAI's own listing leaves out speech, embedding, image,
  moderation and search models by base model name (a fine-tune by the model
  it was tuned from). Explicit output modalities must include text when
  the provider supplies them; unknown custom model names are kept. A
  ChatGPT plan login asks `https://api.openai.com/v1/models` with its
  bearer and keeps `models[]` entries listed as `visibility: "list"`, by
  `slug`. Nothing else reads it: a turn runs whatever model it names.
  Each daemon start a client makes (`serve --models`) asks it once it is
  ready to rewrite `~/.agent/models.discovered`, and `agent models --discover`
  on demand; see [CLI.md](CLI.md).
- `stats` returns the daemon's live state without sampling its process from
  outside: open sessions, active turns against the bound, parked turns,
  running processes against the process bound and how many of them are
  still in line for a slot (`queued_processes`), terminals and detached
  commands running against `--max-lasting` (`lasting_processes`, of them
  `lasting_terminals`, and `lasting_limit`, 0 for none), the load gate as
  `load_gate` (`{limit, shut}`, shut while the load is at the limit or
  over it, `null` with no gate), turns queued or ready to
  start (`queued_turns`) with their prompt and quoted bytes (`pending_bytes`) and the
  bounds on both (`pending_limit`, `pending_bytes_limit`), daemon-wide in-flight
  requests per shared HTTP client shard built so far (`transport.in_flight_by_shard`;
  shards are built as load needs them, up to `transport.max_shards`),
  and every provider's model pools with their learned allowance and current
  level (`providers.NAME.pools`). Shard loads count requests, not physical
  connections, and appear once even when multiple providers share transport.
  A pool's `reserved_requests` counts pacing reservations awaiting response
  headers, including admitted requests not yet dispatched; it is not the
  number of streaming requests. Receiving headers releases the reservation
  while the shared transport load continues through stream completion.
  Stats also reports the store's on-disk and WAL sizes with the storage worker's
  job count and its time queued versus time running (whether the worker or
  the disk is the bottleneck; jobs on the storage reader are counted the
  same way under their operation), the same per operation under `operations`
  (each store method's count, queued, ran and answered totals, slowest run
  and slowest answer, `storage_errors` for the jobs answered `storage_error`
  by their own SQLite failure or their group's, with the total at the top,
  and three fourteen-bucket latency histograms, `ran`,
  `queued` and `answered`, over the log-spaced bounds in `buckets_us`, so a
  controller can see which jobs make the tail and how often), and the
  handle registry's size. `answered` runs from queueing to the caller's
  answer: for a write it includes the wait for the rest of its group and
  the group's commit, which a cheap job pays when it shares a group with
  costly ones; for a read it is queued plus ran. The `commit` operation
  counts the worker's group commits, and its `ran` time is the COMMIT with
  its sync, so jobs per commit and the time spent syncing are both
  readable. Other operations' `ran` times exclude the sync, which they
  included before group commit. `groups` counts answered write groups,
  including any that could not begin: their jobs, a histogram of sizes over
  `size_bounds` (up to 1, 2, 4, 8, 16 and 32 jobs), and a latency histogram
  of each group's oldest job from queueing to its answer, with the slowest.
  A job whose group could not begin counts its whole wait as queued and
  zero as ran. `agent stats [--pretty]`. `checkpoints` says what the WAL's last
checkpoint found (see Durable state and recovery). Store sizes use the canonical
  database path established at open, including when the caller used a
  symlink. The counters cost three clock reads per job, three per group, and
  one short lock per group (per job on the reader), taken just before the
  group's callers are answered; they allocate only the first time an
  operation is seen. Stats copies the records under that lock, then derives
  totals and builds JSON outside it. `draining` is
  true while a shutdown's grace period runs. The totals and
  histograms describe the same snapshot; time totals are summed before
  rounding to milliseconds.

Protocol version 3 changes `bots` to return `{bots, next_after}`. It pages by
name, with a default limit of 64, maximum 256, and a 512 KiB encoded metadata
budget. Pass `next_after` as the next request's `after` until it is null. Pages
omit instructions; `inspect` returns the full individual bot record. A bot's
instructions and compaction instructions are stored apart from its row, in
`bot_instructions` by bot id, so a page reads none of them and a write to the
row never rewrites them; schema 107 moves them there. With `bot_id`,
a bot that no longer holds that identity is `bot_not_found`, as on `submit`. Concurrent
creations before an already-consumed cursor require restarting the listing.
`agent ls` reads pages incrementally while preserving its JSON-array output.
Protocol 90 lets `bots` take `names`, 1 to 256 names of up to 128 bytes,
listing only those (with `name`, those the pattern matches too), in name
order and paged as before; a name not there is not listed. It is the read
after a watch: Sonny's window lists its project once, with the page's
`cursor`, then follows the project's pattern from that cursor for the
events that move where an agent stands, and reads again by name only the
agents those events named, as a Kubernetes informer lists once and then
watches from the list's resourceVersion. The follow shares the window's
own connection: an event a pattern's follow delivers names the pattern as
`following` (its `follow_live` and `pruned` name it as their `bot`), so a
session that follows a pattern beside one of its bots tells which follow
brought each event, as an Ethereum subscription's notifications name their
subscription. A window whose project is its agent alone hears its own
follow. A window that loses the daemon, or whose follow says `pruned`,
lists again.
Protocol 93 decides an `approve_step` step that names one of the bot's own
tools, other than its call's (one of the daemon's, or one its client declared
that is judged whole rather than by steps), as the same call from the model
would be, by the planner `run_step` shares: the bot's rules
(`command_forbidden`, `command_needs_approval`), `approval_policy`, its
sandbox and the way out of it (`escalation_refused`), and the gates that name
that tool, not the gates of the call's tool (unless that tool sets
`gate_daemon_steps`). A tool the bot may not call is `tool_not_available`.
Nothing runs: the daemon records the step in the audit trail with its own
facts, and its client does what was allowed, telling how it ended with
`step_result`. A name that is not the bot's own, such as a script's MCP tool,
is judged as before. A client judges a call whose parts amount to other tools
this way, each part as its tool: Sonny's `automations` asks for an `if` as
`shell` in the agent's sandbox, another agent as `send_message`, and an agent
it starts as `start_task`. A call a message lifted, or its
client yielded, is background work: it waits on past its turn, interrupted or
not, and so do its steps waiting on a verdict, listed under its handle until
their gates or the person decide them (protocol 105; from 93 to 104 a lifted
call's waiting steps were denied with its turn). `list_agents` with
`approvals` names that handle.
Protocol version 14 adds `configure`, which changes what a bot's client
chose for it when it was made: its `instructions` (up to 64 KiB, as on
`create`), and its `model` with an optional `effort` (absent is the model's
default). A bot's instructions are otherwise fixed when it is made, so a
client recomposes them (skills, memory, folder rules added since) and sends
them here. A model must be of the bot's family, as a turn's own model must,
since its history is kept in that family's encoding
(`provider_family_mismatch`). A gate (`approve`, `approver` and optionally
`approve_expire_ms`, as on `create`) replaces the bot's gates, and
`approve: []` alone removes them, including the gates a bot took from the
bot that made it: whoever configures a bot decides, as a person overriding
one does, and bots it already made keep theirs. The gate is checked before
anything is written. `settings` takes every setting `create`'s
settings take, by the same names and with the same checks, against the
bot's settings with them applied: each one given replaces the bot's,
`null` puts it back to its default, and the rest stay (a name `create`
doesn't take is `invalid_setting`). `sandbox` given puts `writable`,
`network`, `unix_sockets` and `domains` back to none, off, none and none
unless they are given too; a bot another bot made keeps no weaker a sandbox than its
creator's, as when it was made, and a bot's own socket may not configure
at all. `rules` may not be configured on a bot another made, which goes by
its creator's, and a change to them reaches every bot made under it
([command rules](#command-rules)). `cache_ttl` and `speed` take effect from the bot's next model
call; a `speed` its model does not serve is kept and its calls run at
standard. `fallback`, `compaction_instructions`
and `compaction_model` are taken as `create` takes them, the models of the
bot's family, and `null` removes the bot's: with no compaction
instructions it no longer compacts, and a summary it has stays. Since
protocol 41 (the day-5 review) these are every setting `create` takes;
before, `configure` named the sandbox's, `cache_ttl` and `speed` at its
top level. It answers `{bot, bot_id, changed}`, `changed` naming the
fields (`model`, `instructions`, `gates`, `declared`, `fallback`,
`compaction_instructions`, `compaction_model`, and each setting by its
name, the sandbox's four as `sandbox`) that differed; the same request again
changes nothing, so a resend is harmless. A change is told to the bot's
followers as a live `configured` event with the same fields, which is not
kept, so a client that attaches later reads the bot as it is. While a
turn runs or waits parked, a change of `rules` alone reaches the running
turn's next round ([command rules](#command-rules)), and so does one of
`readable` alone, for the bot itself (protocol 146); since protocol 61 any
other change is kept for the turn's end instead of refused `bot_busy`
(Astra's review, 11-08: a change a client was told it made must not live
only in a window). It is checked as the store would take it, every check
above, then kept with the bot, merged over one kept before: each field
given replaces the older's, a `model` takes its `effort` with it (absent
is the model's default), a gate its approver and expiry, `settings` go by
name with `sandbox` taking the rest of the sandbox, and a change of
`rules` or `readable` alone taken meanwhile lets go of the older ones
kept. `rules` or `readable` given with more are checked with the rest,
then reach the running turn as they do alone; a change refused reaches
nothing. It answers `{bot,
bot_id, running_turn, changed, configure_pending}`, `changed` naming the
rules if they changed now and `configure_pending` the rest kept, which
`inspect` shows as `configure_pending` and a durable `configure_pending`
event tells (once per change). When the turn ends (an interrupted parked
turn too), before the bot's next turn starts, and at the daemon's start
for a turn that ended while it was down, the daemon takes it as
`configure` takes a change, with the live `configured` event; a store
refusing that write leaves it kept, and the bot's next turn waits for it
as for a refused start. One that can no longer be taken (its provider gone
from the config, say) is let go with a durable `configure_failed` event
naming the change, `code` and `detail`.
Otherwise the next turn sends the
new instructions: the provider's cache of the old ones is not read again,
replayed thinking written after them is withheld as when any context in
front of it changes, and a fork keys its own prompt cache from then on.
Protocol version 15 adds `"decision":"ask"` to `answer`: a gate's holder
hands the call to a person instead of deciding it. The gate stays open and
the call keeps waiting; the request's row keeps one `{tag, reason, by,
at_ms}` per gate that asked, which `approvals` and served listings show as
`asked` while that gate is open, and the bot's followers get an `approval_asked` event with the call,
request, tag, reason and `by` (and `step_of` for a step, naming its call). A person then answers it like any other
call, without a lease. Only a gate with no expiry can wait on a person: on
one with `approve_expire_ms` the ask is refused with
`approval_ask_expiring`, and the holder decides instead. A call announced
again is asked afresh.
Protocol version 12 lets `bots` filter on the daemon side: `name` keeps the
bots whose name matches a SQLite GLOB pattern (1 to 256 bytes; case-sensitive
like names), read from the name index's range for the pattern's literal
prefix, and `active: true` keeps those with a turn running, read from a partial
index of only them (`bots_running`). Protocol 40 adds `created_by_id`, which
keeps the bots the bot with that id made, read from a partial index by maker
and name (`bots_maker`), so a client watching its own children reads only
them however many other bots the store holds; it combines with `name` and
`active`. An id, not a name, so a maker that reuses an earlier one's name
sees none of that one's. With `open: true`, schema 129 adds partial
indexes on just open names and on open names by maker (`bots_open`,
`bots_open_maker`). Active pages keep their running or maker index and
check openness on the rows it finds. Filtered pages page and bound like any
other. `bots` and `turns` run on the store's reader connections, beside the
service loop ([observation reads](#observation-reads)), so a listing never
waits behind, or holds up, the writer or another client.
Protocol 133 adds `turn_since_ms` (Unix ms, 0 or more), which keeps the bots
with a turn running or whose last turn ended (or, ending, started) at or
after it, closed or not unless `open` was also requested. It filters the rows
the range reads (an index of turn times would have each page rebuild the whole
set of recent names, quadratic across a listing). It is
`close`'s `no_turn_since_ms` turned around. Sonny's Projects reads open
agents and those with a turn in the last seven days, so a project whose
recent work was done by an agent since closed is not counted idle.

Protocol 23 adds `usage`, what bots' turns spent. The reader takes spend,
model and timing totals from one snapshot and releases it before ranking
bots and building the reply. `name` keeps the bots a `bots` GLOB would
(absent is every bot), and `since_ms` the turns
started at or after it (absent or 0 is all of them); a turn counts wholly where
it started, compaction calls included, since they are recorded on
it. The answer has the totals (`turns`, `input_tokens`, `cached_input_tokens`,
`output_tokens`; cached is part of input), `bots` with the `limit` (1 to 256,
default 64) that spent most input plus output first and `other_bots` summing
the rest with how many (`null` when none), and `models`, one row for each
model at each `speed` that served it (`standard`, `fast` or `ultrafast`;
protocol 63, schema 90) and each `tier` its calls' input put them in
(`standard`, or `long` past the bot's `long_context` threshold for the
model; protocol 116, schema 122, which files calls from before at
`standard`),
with its cache writes: a summary's or a fallback's tokens under the model
that spent them, kept per turn as each call is recorded. Turns from before
schema 90 kept no speed and count as `standard`. Each total, bot, origin and
series row has `daemon_ms`, and the totals and each model row have what its
timed calls took (protocol 67, schema 95): `timed_rounds`, their
`timed_output_tokens`, `model_ms` and `first_token_ms` summed, so a client
divides them for a model's output tokens per second and its time to first
output; calls before schema 95 are untimed. The totals, each bot row and
`other_bots` have `time` (protocol 73, schema 98): what the window's finished
turns with a timed call took, each turn once: `turns`, `turn_ms` from start to
end, `tool_calls` (the calls that ran to their end in the turn) and `tool_ms`
(their time, calls that ran together counted once, kept on the turn in the
commit that ends each call), `paced_ms`, `summary_ms`, `daemon_ms`, and the
turn's own timed model calls' `timed_rounds`, `timed_output_tokens`,
`model_ms` and `first_token_ms` (the output of the attempt that answered),
which leave out summaries: one the turn waited on is its `summary_ms`. The rest of `turn_ms` is what none of them records: waits on
gates, failed attempts, a call's time before it was lifted to the background.
Turns timed before schema 98 take their calls from the audit trail as the
store migrates (a lifted call left out) and their timings from their models'
rows, summaries included. And `origins`, by the `origin` a client gave
the turn at `submit` (`null` for none), so a client can tell what its own
features cost. With `bucket_ms` it adds `series`, one row for each bucket
of that width from `since_ms` that has turns, at its `at_ms`; it needs a
`since_ms` and fewer than 1024 buckets to now (`invalid_usage_window`). Usage
is read from `turns`, so a deleted bot's turns, and the judge's own copies once
deleted, no longer count. Its cost grows with the turns it matches; like every
observation read it is answered beside the service loop, and other sessions'
requests go on while it reads. As an observation, not
a screen: the same statement in Python's SQLite over a synthetic store of 164k
turns took about 0.3 s for every bot's month and 0.07 s for one project's day.
Sonny's `/usage` draws it, reading again once a minute while it is open.

Protocol 97 lets `usage` take `until_ms`, only the turns started before it
(the answer echoes it, `null` when absent; earlier than `since_ms` is
`invalid_usage_window`), and `names`, 1 to 256 names of up to 128 bytes as
`bots` takes them, only those bots' turns, found by each name's own turns
rather than every turn in the window; with `name` too, both narrow. A client
reads a window that has ended, or many bots' own rows past the `limit` of
one read, a page of names at a time. Sonny's `/usage` reads its tasks so,
this period and the one before, beside the person's `messages` and `audit`:
over a synthetic store of 10,000 tasks and 200,000 turns, a month's Tasks
read in about 1.5 s on four CPUs, one project's in about 66 ms.

Protocol 24 lets a bot declare up to 32 tools, from 16, under the same 64 KiB
of declarations: a Sonny lead with MCP servers already declared 15 of Sonny's
and `exec`, so one more of Sonny's, the commons, or one of a client's own,
went past the bound. The count is a sanity bound; the bytes are the real one.

Replay tasks are owned by their subscriptions and tracked by the service.
Replacing a follow on the same bot/session and session closure
cancel the old replay. Notifications already queued can precede the operation's
reply, but no old replay events follow its acknowledgment. Shutdown cancels and
drains remaining replay tasks before joining the stdout worker. Socket paths have independent ownership locks. Live sockets,
symlinks, and unrelated files are never removed on startup; a refused stale
socket can be recovered. Normal shutdown removes only the socket inode the
service created. Do not replace ownership-lock files while a service runs.

Protocol 111 adds `message_pairs`, a fleet-wide read of retained bot-to-bot
sends strictly before `before_ms`. Pass a `limit` of 1 through 1024.
Each page returns the newest `accepted` or `steered` event for each directed
pair it encounters, newest cursor first, with `bot`, `turn`, `event`,
`cursor`, `written_ms`, `data.from` and `data.message`. Events without a
timestamp or a sending bot are skipped. To continue, pass `next_before` as
the exclusive `before` cursor and keep the same `before_ms`. A page may be
empty and still have a continuation. Stop at a null cursor or once enough
distinct pairs have been seen. Across pages, keep the first event for each
pair. Each read examines at most 2,048 eligible event rows and caps the
encoded events at 128 KiB.

`follow` takes the cursor as `after`, or as `since_ms` (a Unix ms; giving
both is `invalid_event_page`): it then starts from the first event written at
or after that time, so a client can replay the last hour without knowing its
cursors. Cursors and times rise together, so the daemon finds that cursor by
halving the cursor range, a few point reads however many events are kept;
events with no time count as older. It is the `usage` op's word for a start
time, and `agent follow --since 1h` sends it.
`follow` replays durable events after the cursor as notifications, emits
`follow_live` with the cursor reached (at least the newest event already
published, so a follow resumed from it repeats nothing from before the
switch, whatever kinds it names), and then delivers live events. The
switch happens inside a storage job, so no committed event falls between the
last replayed page and the first live delivery, and replayed cursors are never
repeated live. Non-durable `text_delta` and `thinking_delta` notifications are
delivered only to live followers and carry `durable:false`, and an `item`
naming the output item they stream, a number that grows through the turn:
deltas with the same `item` are one message (or one block of thinking) as
its `message` event keeps it, and a larger `item` starts the next, as Codex
streams a response's items apart. A call retried or resumed after a park
streams its items again under the same numbers. The `pruned`
and `deleted` retention notices carry `durable:false` too. Durable event kinds
are `created`, `forked`, `closed` (a bot closed, with its `closed_ms`,
written once as it closes), `queued` (a submission waiting its turn), `accepted`
(a turn starting, with its prompt's node), `message`, `usage`, `tool_started`
(with a 2 KiB argument preview, and `approvals` and the planning `node`
for a gated call), `tool_completed` (with retained artifact names; `failed`
for a call that failed, `denied` for a denied one, which also carries
the refused call's `name` and argument preview as `tool_started` would;
`metrics`, what the daemon measured of it: for a command run in the
foreground, `queued_ms` waiting for a process slot, `start_ms` its spawn
and cleanup around the run, `run_ms`, and `write_ms` its result reaching
the store; for a `wait`, its handles' `procs` and `messages` and what
`ended` it: `resolved`, `first`, `terminate`, `steer`, `timeout`, or
`yield`),
`approval_requested` (a round's gated calls, see [tool approval](#tool-approval)),
`turn_waiting` and `turn_resumed` (a parked turn's handles, the call whose
verdict it waits for, or with `load: true` the command the load gate holds, and its wake-up), `turn_paced` (a turn parked at its model-call boundary because its
provider's pool is closed by a rate limit, with `resume_at_ms`, or because the
pull cord stopped it, with `resume_at_ms` null and `paused: true`, or because
a cause a person can fix holds it, with `blocked`, or because a failed call
backs off for a second or more, with `retrying` naming the error it failed
with, so a dropped connection never reads as a rate limit; it resumes
through `turn_resumed` like a parked wait), `held` (a ready message whose
start was refused for such a cause, held in line: see
[held turns](#held-turns)), `steered` (a message's item joining
the running turn: `message` names it, `node` its item, `from`
or `origin` its sender as on `accepted`, and `attached: true` when it was sent
with `delivery: "attach"`), `message_ended` (a message ended in line,
`withdrawn` or `failed`), `instance_changed` (a bot's calls moved to another
[instance](#several-accounts-per-provider) of their provider), and
`turn_finished` (with status, checkpoint, error code, and detail). A
`submit` response includes the message's `handle`, `BOT/N`, and its
`status`.

`artifact` reads one retained stream a page at a time: a `stream` from
`tool_completed` (required), a UTF-8 byte `offset` (default 0), and a byte
`limit` (4 through 65,536, default 65,536). The response contains `text`,
`next_offset`, `total_bytes`, and `done`. Continue at the returned offset until
done. Pages never split a UTF-8 character; an offset inside a character is
rejected. Only the selected page is returned from SQLite to Rust for the
response, so any artifact stays retrievable within the 1 MiB response bound.

`created_by` and `created_by_id` on `create` and `fork` declare the bot
on whose behalf the client acts. Supply both or neither. The CLI captures them
from `AGENT_BOT` and `AGENT_BOT_ID`, exported in every shell tool environment.
The store validates the pair in the child creation transaction and rejects a
missing, deleted, deleting, or replaced creator, so a surviving shell cannot
attribute a new child to a replacement bot after restart. The daemon also sets
`AGENT_PARENT` and `AGENT_PARENT_ID` to the running bot's recorded creator,
and `AGENT_TURN` to the turn the shell runs in.
The client preamble uses both with `run --bot NAME --bot-id ID`, preventing
stale child-to-parent submissions after name reuse. The record, the `created` and `forked` events, and `bots` pages
carry both; the two events also carry the record's list fields (`id`,
`provider`, `model`, `workspace`, `status`, `running_turn`), so a follower
seats a new bot without a request per creation. Bots remain peers: the field is lineage for people and
clients, and authority only in that a bot closes only bots of its tree. Each record, both events and `bots` pages also carry `depth`, the
generations below the bot that starts the bot's line, which `--max-depth` bounds; `starts_line:
true` on `create` makes a bot with a creator start a line of its own, at 0, and is refused on a
sandboxed bot's own socket (`not_permitted`), since a confined bot that could start lines could make
bots without end.

`profile` on `create` names the profile the client composed the bot from
(1 to 128 of `A-Z a-z 0-9 . _ -`, else `invalid_name` with `field:
"profile"`). The daemon reads nothing for it: it keeps the name on the bot,
written in the commit that makes it, and the record, the `created` event
and `bots` pages carry it when set (protocol 98, schema 110). A fork keeps
its source's, on its record and its `forked` event. `spawn_agent` sends the
profile it composed a new agent from; the CLI sends `--profile ROLE`'s
ROLE, or `--profile-name ROLE` for instructions a client composed itself,
as Sonny's `start_task` does. A keyed creation counts it in its
idempotency. `configure` takes `profile` too, for instructions composed
again in another role, and `null` removes it; changed, it is named in the
answer's `changed`. Bots made before schema 110 have none; Sonny moves the
roles it noted beside the store for the agents it started onto them once,
with `configure`.

`metadata` is what a client keeps on a bot under keys it names, such as a
title it shows (protocol 142, schema 134). It is an object of keys of 1 to
64 of `A-Z a-z 0-9 . _ -` (else `invalid_metadata`) and any JSON values,
up to 4,096 bytes in all, its keys and values as JSON text. More is
refused whole with `metadata_limit`, never cut: changes that alone come to
more are refused as they are read, and changes that would bring a bot past
it with what it holds name the `bytes` it would hold. The daemon never reads it on a turn, and neither it nor its changes enter
a bot's history: it keeps it in a table of its own, one row per key, indexed by key and value,
and the whole of it on the bot's row too, which a page of `bots` reads.
`create` takes it, and the `created` event carries what the bot holds.
`configure` changes it: each key given is set, and `null` removes it. The
change is made at once, while a turn runs too, never kept for the turn's
end, and the answer names `metadata` in `changed` with what the bot now
holds. `submit` takes it too, made in the same commit as the message, and
the message's event (`accepted`, `queued` or `attached`) carries the
changes as sent; a keyed resend with other changes is an
`idempotency_conflict`. `run --metadata JSON` sends it on `create` for a
new bot and on its first message too, on `submit` for one that exists. A fork copies its source's, and
its `forked` event carries it. `inspect`, the record and `bots` pages
carry what a bot holds, and leave it out when it holds none. `bots` takes
`metadata`, one key and its value (`{"app.team": "billing"}`), and lists
only the bots that hold it, read from the index first; anything else is
`invalid_bot_filter`. Every change is kept in `metadata_changes`: one sent
with a message by the message's id, one made alone, or a fork's copy, as a
row of its own, with when it was written. `history_items` lists a
message's item, and `prompts` a message, with the changes it was sent with, as its event carried
them, under `metadata`, so a client reads again what it kept on a message
once the event is gone, as Pi keeps a custom message's `details` (protocol
143). A deleted bot's metadata and its
changes go with it. `list_agents` gives an agent the same: each agent's
metadata, and `metadata` with one key and value to list only those holding
it; `spawn_agent` takes `metadata` for a new agent, and a fork refuses it.

`from: {bot, turn}` on `submit` says a bot's model wrote the prompt, in
that turn; a prompt without it is a person's. The CLI sends it from
`AGENT_BOT` and `AGENT_TURN`, and refuses a shell environment that has one
without the other (`author_turn_required`). The store checks that the turn
is the bot's (`invalid_from`), keeps it on the new turn's row, a steer's
included, counts it in the request's idempotency, and reports it on
`accepted`, `queued` and `steered`, with the sender's identity as `from.bot_id`. Like the
creator, it is declared, not verified. A client that sends a prompt on its own,
not from a bot's turn, may name itself with `origin` (a name's characters,
else `invalid_origin`), mutually exclusive with `from`, stored and reported the same way; the daemon gives it
no meaning, but a prompt with an `origin` is no person's word to the
approver. The sender's identity is resolved at submit and kept on the turn
(`turns.from_id`), so a queued message whose sender is deleted before it
starts still names it. The model reads the sender too, as a text part after
the prompt's words and before its pictures, so it does not take another
agent's words for a person's, in the line that names the message: `[Message
BOT/N, written by the agent NAME in NAME/TURN, not by a person.]` for
`from`, `[Message BOT/N, sent by ORIGIN.]` for `origin`, and `[Message
BOT/N.]` for a person's prompt. `content[0]` stays the words. A bot whose
`trailer` names `time` reads the line with the message's local send time
after it, `[Message BOT/N, written by PERSON. Sent Sat 14 Nov 2026 03:52,
UTC-05:00.]` (`[Message BOT/N. Sent ….]` with `time` alone), fixed when the
turn takes it in, so the cache keeps it; one with an empty `trailer` reads
the words alone.

A client that speaks for a person other than the daemon's own may name
them with `person` (a name's characters, else `invalid_person`), exclusive
with `from` and `origin`. Like `origin` it is the client's word, kept and
reported the same way, and read by the model as `[Message BOT/N, written
by PERSON.]`; a
prompt with a `person` is no consent to the approver, which answers to the
daemon's own person only. A command run from a bot's sandboxed tool cannot
send one (it would speak as a person from inside an agent).

`spoken: true` says the words came from speech, as the client transcribed
them, not typing (refused with `from` as `invalid_spoken`: a bot's turn
writes its words). It is kept with the message, and with the node it
becomes, a fork's too, reported as `spoken: true` on `accepted`, `queued`,
`steered` and `history_items`, and read by the model on the message's line
whatever its `trailer` names, as Codex tells its agent of each spoken
input: `[Message BOT/N, spoken: a transcript that may be unpunctuated or
contain recognition errors.]` (`spoken by PERSON` with a `person`, `sent
by ORIGIN, spoken` with an `origin`). The words themselves are kept as
sent. Like `person` it is the client's word, not verified.

`transcript`, with `spoken: true` only and at most 4 KiB (else
`invalid_transcript`), is the voice conversation the words came out of,
as the client wrote it: Sonny sends what the person and its voice model
said since the voice last sent, a `user: ...` or `assistant: ...` line
each, the newest 4 KiB as Codex keeps it. It is kept with the message
and read by the model right after the line above, as Codex gives its agent
each spoken request's `transcript_delta`:
`<transcript_delta>user: ...\nassistant: ...</transcript_delta>`, with
`&`, `<` and `>` escaped. It is not a part of the words: a client reading
a message's first part, as Sonny does, shows the words alone.

`quotes`, a list of `{bot, message, reply?}`, copies other messages'
words into the prompt: a message's own words, or with `reply: true` the
last message the finished turn it opened ended with. The daemon copies them at submit, so
what a quote says is what that turn holds, never what the sender retyped,
and keeps who first wrote them: a quoted prompt's own quotes come along
with their writers. Each quote is a text part after the sender's line,
behind a line naming it, `[Quoted from message BOT/N, written by a
person:]` or `[Quoted from the reply to message BOT/N, written by the agent
BOT:]` (`sent by ORIGIN`, `written by PERSON`, `written by the agent NAME
in NAME/TURN`); a `trailer` without `sender` leaves the lines out too. A message that
does not exist, the reply to one that opened no turn, or a turn that ended without a reply
(or whose events were pruned before schema 70) is `quote_not_found`; a
reply of an unfinished turn `quote_unfinished`; more than 64 quotes, those
quoted prompts bring counted (marked `nested` in the record, which a retry
leaves out), or words and quotes past 256 KiB together, each quote's line
counted at 256 bytes, `quote_too_large`. The CLI's `run --quote
BOT/N` (repeatable; `BOT/N:reply` for a reply) sends them. `prompts` and `history_items` list a prompt's
quotes as `quotes`, each with its writer (`from`, `origin` or `person`,
none for a person's) and, in `prompts`, its `text` within the read's
`bytes`, each record counted as an entry; quotes past them are left out,
and their prompt says `quotes_more` and `truncated`; Sonny's approver reads a quote of the person's own words as
consent only in a prompt the person sent, and any other as asking for
nothing.
`{"op":"prompts","bot","turn","bytes"?,"persons"?,"persons_each"?,"calls"?}` reads a turn's words and calls
as an approver judges them, within `bytes` of text (default 64 KiB, at most
256 KiB): the turn's prompt and each steer it absorbed, in order, with
`from` or `origin`, and `prompts_more` when steers were left out; the calls it started, each with its argument preview,
`done`, `failed` when it failed, and `node`, with `calls_more` when some
were left out. The prompt is read first, then the steers and the calls
newest first, as Codex's reviewer keeps the newest, so what is left out is
older than all that is listed (protocol 62); with steers, the prompt and
its `reply` take at most half of `bytes`, so the newest steer always has
room; the files the calls left
out wrote, by name alone, as `written` (within 8 KiB of names, looking
through at most 256 left-out calls, with `written_more` when some could
not be named), so a later call that runs
one is still judged with it; and the bot's earlier prompts, newest first, with `more`
when some were left out. A prompt or steer, this turn's or an earlier
one's, carries the calls its turn was refused after it and before the
next steer (`refused`, each `{name, arguments}`, `arguments_truncated`
when cut; one refused after words left out is left out with them), so a reader can tell a go-ahead that followed a refusal from
one that came before it. This turn's prompt and steers carry `reply`,
the end of the bot's last message before them within 2 KiB
(`{text, truncated?}`), as it was said: its
last of the turn before for the prompt, and one since the previous words
for a steer; absent when there is none. It is the question a bare "yes"
answers. Refused calls and
`reply` count against the words' `bytes`. The words and the calls each have `bytes` of
their own, so a long prompt still leaves the calls (and the files they
wrote) to read. Text that does not fit is cut and marked
`truncated`, and each steer, call, and earlier prompt also counts 64
bytes, so many short entries stay within `bytes` too. With `persons`
(bytes, at most 256 KiB), the read also lists the person's own earlier
words to the bot under `persons`, as Codex's reviewer keeps every message
its person wrote apart from the transcript: the messages it took in
before the turn that no bot, client or other person wrote, newest first,
each `{message, text, steer?}` whole within `persons_each` bytes (all of
`persons` when absent; Sonny's reviewer asks 3,600, Codex's 900 tokens)
or left out whole, with `persons_more` when some were left out
(protocol 71). They have their own budget, so notes a client sent never
crowd the person's words out of `earlier`; a partial index
(`messages_persons`) keeps the read to the person's messages alone, at
most 256 of them are looked at, and one whose length alone is past
`persons_each` is passed over unread. With `"calls": false` (protocol
125), only the words are read: `calls`, `calls_more`, `written`,
`written_more` and each prompt's `refused` are left out, and the read no
longer grows with the turn, as a client that shows who started a turn
needs. A fork keeps the source's binding, instructions,
and tools, and takes no text of its own; the source is never changed. Workspaces, wherever given, must already exist and be absolute. Use the actual returned checkpoint
and turn IDs, not the illustrative numbers. Names are immutable bot identities
within one store; rename/alias operations are not implemented. A fork starts
from any message in the source's history: `checkpoint` names a node id (every
`message` and `tool_completed` event carries one). Without it, an idle
source's head is used, and a running or parked turn's newest finished round:
the last result of its newest fully answered round, a steer absorbed at a
round boundary, a final answer not yet finished, or the turn's prompt before
any round finishes. The store keeps that node current as the turn appends, so
this fork reads no transcript. The upgrade to schema 36, which began keeping
it, ends a turn left running or parked as interrupted, so every turn has
one. A fork keeps its source's window start when the fork
point is at or after it and carries the source's current compaction, so its
first request can read the source's cache. `allow` narrows which of the
source's tools the fork may call: absent keeps the source's list, `[]` allows
none, and `null` fails with `invalid_allow`. A tool outside the source's list
fails with `allow_not_in_source`, so a fork never widens. The fork is still
shown every tool, since changing the definitions would rebuild the provider
cache; a call outside the list is refused at dispatch with
`tool_not_available` and never waits for an approver. A web search the
provider runs itself (Claude's on Anthropic's API, GPT's on Bedrock Mantle)
never reaches dispatch, so a fork of a bot that has it can still search.
`inspect` and `forked` report `allowed` when a bot has one (schema 37). The point must leave no tool call unanswered, or the fork
fails with `fork_point_has_open_tool_calls`; a node outside the source's
lineage fails with `node_not_in_source_history`. A Responses reasoning node
cannot be separated from its following output item; selecting it fails with
`fork_point_splits_reasoning`. Valid forks retain the opaque reasoning unchanged.
Fork validation uses an index on checkpoint heads and inspects only the suffix
after the nearest completed or previously validated checkpoint, one item at a
time. After checking the selected item's type, a known checkpoint skips the
history scan and copies no transcript into Rust. The first fork
inside an uncheckpointed turn still scans its suffix; this is not constant-time
validation for arbitrary nodes. Forking references existing stored nodes and
creates no workspace or historical side effects.

Protocol 100 lets `fork` take `submit`, the fork's first message as `submit`
takes it without `bot`, `bot_id` or `workspace` (the fork gives them; naming
one fails to parse). The fork and the message commit in one store job, or
neither does: a message the store refuses leaves no fork. The reply is the
fork's, with the message's answer under `submitted`, and it is answered in
request order as any submission is. A resend with the same keys answers both
as duplicates. A copy asked one thing at once (Sonny's suggestion and
reviewer runs) costs one commit and one round trip fewer than `fork` then
`submit`.

Submission is idempotent on `(bot, request_id)`. An identical retry returns the
same turn without executing again, including after restart. Reusing that key
with a different prompt, workspace, or model fails. A retry may carry `bot_id`,
the identity the name had when the request was first made: if the name has
since been deleted and recreated, the retry answers `bot_not_found` with the
current identity in `detail`, instead of starting fresh work on the namesake.
Without `bot_id` a submission addresses whoever holds the name now. `workspace` and `model` on
`submit` are optional per-turn overrides of the bot's defaults; the `accepted`
event records the values actually used. Duplicate reconciliation still works when all active
turn slots are occupied; capacity rejection never writes a fresh submission.
A bot permits one running turn. Interrupt requires its exact current turn ID.
A missing bot never creates a replacement implicitly.

`create` and `fork` take an optional `request_id` for the same purpose. The bot
keeps the key and the request as sent, so a resend with the same key and
fields returns the bot it made, with `duplicate: true` and no `cursor`, and
writes nothing; a fork's resend is answered from the fork even after its source
moved or was deleted. The same key with any field changed is
`idempotency_conflict`, naming the field in `detail` and `field`. A name taken
by an unkeyed creation or another key is `bot_exists`, with the holder's
`bot_id`. Once the bot a key made is deleted, any request with that name and
key is `bot_deleted`, with the deleted bot's `bot_id`, and never makes the bot
again. Their replies are the
bot record (`name`, `id`, ...) plus `duplicate`. `delete` takes an optional
`bot_id`: resent while the first deletion runs or after it finished, it
succeeds with `duplicate: true`, and an identity that name never held is
`bot_not_found`. Its reply carries `bot`, `bot_id`, `duplicate` and the counts
it freed. Protocol 7 adds these fields.

`interrupt` answers with the turn view and `interrupt_requested`. A running
turn's view shows it still running; its `turn_finished` follows. A queued,
ready or parked turn ends in place, so its view already shows `interrupted`.
A turn that had already ended answers with how it ended and
`interrupt_requested: false`, so a repeated interrupt, or one that crossed the
turn's own end, succeeds. A turn the bot never had is `turn_not_found`; a
turn that is starting, or that is not the one running, is `stale_turn`.
Protocol 8 adds the turn view. Protocol 140 lets `interrupt` name no
`turn`: it stops the turn the bot runs, running or parked, as one named
does, and a bot running none is left as it is, answered
`{"bot","running_turn":null,"interrupt_requested":false}`.

`interrupt_agent` takes an agent's whole `name` and stops the turn it
runs: it reads the agent's status, then asks `interrupt` with no `turn`,
as the calling bot, and answers `{name, previous_status, turn,
interrupted}`: its status before (`idle`, `running`, `waiting` or
`paced`), the turn it ran (`null` for none) and whether that turn was
stopped. An idle agent is no error. The agent stays open, its history
whole, and a message starts it again. It refuses the caller itself, as
Codex's does ("an agent cannot interrupt itself"), and a bot's socket
refuses any bot outside the caller's tree, or at its top, as
`not_permitted` (see `close`).

A turn an interrupt ends (error `cancelled`, running or parked) leaves one
note in its bot's history, after everything the turn holds, in the same
transaction that ends it, as Codex records an interrupted turn
(openai/codex#9043, `TurnAborted` in its neutral wording, since a person,
another agent or a client may send an interrupt):

```text
<turn_aborted>
The previous turn was interrupted on purpose. Any background commands it started may still be running. If any tools/commands were aborted, they may have partially executed.
</turn_aborted>
```

It is a user item, so the next request reads the stopped turn, then the
note, then what comes next, and the model does not take up the stopped
work again unless it is asked to. It starts no turn and holds no message:
it is part of the stopped turn's span, counted and summarized as any item
is, and no prompt list, title or count includes it. Only an interrupt leaves
one: a turn the daemon's shutdown or a pause parks is continued, not
stopped; one that fails, ends `process_interrupted` or `approval_expired`
leaves none. `history_items` marks the note `stop_note: true`
(`stop_notes`, schema 115), so a client can tell it from a person's words
and leave it out of what it draws. Protocol 103.

### Delivery modes

`delivery` on `submit` says what happens when the bot is busy or the daemon
is at `--max-active`. It is one required field with four values, since
what a busy bot does with a message is the client's choice
(`invalid_delivery` without it); every mode returns
the message's number and handle at once, and `wait`, `messages`, and
`interrupt` work on the message.

- `reject`: `bot_busy` while a turn runs or is parked,
  `active_agent_limit` when no slot is free. Nothing is written. The
  `bot_busy` detail says what is in the way (`turn N is running`, or
  `earlier work is waiting`) and which requests get past it, in this
  protocol's fields: `submit` with `delivery` `steer` and `expected_turn`
  N, `submit` with `delivery` `queue`, or a `fork` of the bot to ask
  without interrupting, which starts at the running turn's newest finished
  round. `agent run` says the same as flags to copy
  (`--delivery steer --turn N`, `--delivery queue`, or
  `run --detach --fork=NAME --bot NEW --allow '' --expires 15m -- QUESTION`),
  built from the refusal's `running_turn` and `fork_point`, taken in the
  refusing transaction, so it asks nothing more and never names a turn that started
  since. `fork_point` is where a fork without a checkpoint starts, the head
  of an idle bot or that newest finished round. A model calling `agent run`
  does not discover them otherwise, and in benchmark runs it ignored a prose
  description of them.
- `queue`: the turn is a durable row that starts when the bot is free and a
  slot is open. The response reports `status`: `running` when it started at
  once, `queued` behind the bot's own work, or `ready` when only a slot is
  missing. A bot's line runs in submission order; only its head is `ready`,
  and ready turns across bots start oldest first, one per loop iteration so
  requests interleave with a long backlog. `--max-pending` and
  `--max-pending-bytes` bound the waiting work; past either, a submission
  that would wait answers `pending_limit`. A `queued` event records the
  submission, with `behind`, what it waits on: the running turn in its
  model call (`model`) or its calls (`calls`), parked (the bot's status,
  such as `waiting` or `paced`), the bot's earlier work (`line`), or a free
  active slot (`slot`); the `accepted` event comes when the turn actually starts, with
  the node its prompt became. Queued turns survive restart: recovery ends
  the interrupted running turn and the line moves at once.
- `steer`: a queued turn the bot's running turn may absorb. At the running
  turn's next round boundary, after its tool results are recorded and before
  the next model call, a snapshot of queued steers joins the lineage as
  user items, in submission order, and each delivered message is `taken`,
  with `turn` naming the turn that took it and `node` its item; the absorbing
  turn records a `steered` event naming the message. A steer that arrives while the final model
  call is in flight keeps that turn going for one more round rather than
  going unheard; one that arrives after the last boundary starts as an
  ordinary turn when its place in the line comes, as does a steer on an idle
  bot. Waiting on a steer's handle resolves at absorption; wait on its `turn`
  for the answer. Steers taken together wake a parked wait once. Neither
  their wake-ups nor a result collected as the turn resumed can end a
  later wait in that turn. Rounds spent on steers count toward the turn's
  round limit.
  A steer joins whatever workspace, model, effort or speed it names, as Codex
  steers any input into its running turn: the turn goes on with its own,
  and each message records the effort it ran at. What the steer named
  becomes the bot's own for its next turn, as Codex keeps a turn's
  settings. Its workspace moves the bot at once, as any submission's does;
  its model and effort are kept as a `configure` sent while the turn runs
  is (`configure_pending`), whichever of the two it does not name staying
  as the bot, or a `configure` kept before, has it, and its speed as that
  `configure`'s `speed` setting; the daemon takes them when the turn ends. The steer's `queued` event says so with
  `carried: true`. A steer that starts a turn of its own, on a bot
  at rest, runs with what it names as any turn does and keeps nothing. The
  snapshot is drained in batches of
  at most 32 steers and 256 KiB of UTF-8 prompt bytes (a longer steer is
  taken in alone, as a batch's first always is), releasing each batch
  before another storage call. Batching adds no model calls; arrivals beyond
  the snapshot wait for the next boundary. An interrupt completes any in-flight
  batch's commit, event publication, and waiter notifications before stopping;
  it does not drain further batches. Unabsorbed work stays durable.
  Absorption is budgeted against the context: a boundary takes steers,
  oldest first, only while what the view must send ahead of the running
  turn (its summary, pinned context, notes, and the context note without
  the previews of omitted turns, which yield to the turn), the turn's own
  items, and each
  encoded steer stay within three quarters of `context_bytes` and
  `context_items`, the target the window itself keeps, so a burst of
  large steers cannot make the running turn exceed its context and fail
  with `context_limit`. A boundary builds the view first, so a note a tool
  wrote during the round counts, and a steer that goes in sends the view
  back through the same overflow, elision, and compaction steps before the
  model call. A steer that does not fit stays queued, and later steers do
  not overtake it. Once elision or a summary makes room in the running
  turn, the same boundary tries it again, and so does a later boundary
  whose view sends less ahead of the turn, a note cleared or shrunk, so a
  correction reaches a long task that compacts. For a bot with
  compaction instructions and a summarizer the daemon serves in the bot's
  family, a steer still queued after a boundary's elision and compaction
  steps, or after a final reply, is measured against the whole
  `context_bytes` and `context_items` instead: when
  one large result in the newest round fills the turn, no stub or summary
  can take it, and the steer would otherwise wait out the task. Beside
  what no summary takes, the view's prefix and the turn's prompt, it
  still keeps to three quarters, so only rounds a summary can take go
  past them. Such a steer goes to the model in the next call, before any
  summary, so no summary spends the round or the budget it went in for.
  What it adds may put the view past the compaction threshold, and the
  boundary after that call summarizes the rounds behind it, as it does
  for any view that size. A bot without such a summarizer keeps three
  quarters, since nothing could take those rounds and its next round
  would fail with `context_limit`; the summarizer itself refuses a
  provider now bound to another family, with `provider_family_mismatch`.
  Admission counts the comma the request puts before each item. A steer
  joins only a turn that can call again: after a summary or a final
  reply that spent the budget or the last round, it stays queued. One still queued
  when the turn ends starts as its own turn when the line moves (a
  strict steer, which names that turn, fails with `stale_turn`).
  Usage comes from cumulative byte and depth totals at the head and the parent
  of the turn's first node, found through a partial `nodes(turn)` index. This
  takes a fixed number of indexed lookups regardless of current-turn length;
  the same accounting serves the `history` tool. The index has one entry per
  started turn and is built once on first open of an existing unindexed store.
  A partial queued-steer index keeps ordinary queued work out of the scan.
  Each live turn carries one flag, set when a steer is queued for its bot
  or queued cancellation can expose steers behind a blocker, and answered
  exactly by the job that starts or resumes the turn, cleared
  by the boundary before it reads; a boundary with nothing waiting costs
  one atomic swap and no storage round trip, and one bot's pending steer
  costs unrelated bots nothing.
- strict steering: `expected_turn` with `steer` says the message is for
  that running turn or nobody. A different or finished turn, or an idle
  bot, answers `stale_turn` with nothing written. A strict steer that
  misses its last boundary is never absorbed by a later turn and never
  starts as new work: when its place in the line comes it ends as `failed`
  with `stale_turn`. `agent run --delivery steer --turn N`. The
  steer-or-queue behavior stays the default.
- `attach` (protocol 18): a message that needs no reply. It never starts a
  turn, busy bot or idle: its row is `attached`, it holds no slot, and no
  pending bound counts it. It joins the bot's next model call as a steer
  does, through the same absorption and room checks: at the running turn's
  next round boundary, or at the first boundary of the bot's next turn,
  after that turn's prompt. Unlike a steer it never keeps a turn going: one
  that arrives while a final reply is in flight waits for the next turn,
  unless a steer keeps this one going, whose call it then joins. It is
  `taken` with `turn` naming the turn that took it; the submission's event
  is `attached`. It takes no `workspace`, `model`,
  `effort`, `budget_tokens` or `expected_turn` (`invalid_delivery`), since
  it joins whatever call comes next. For the same reason the bot's default
  model is not checked and it needs no folder, even on a bot without one; it
  never moves the retention boundary past itself. `interrupt` withdraws one
  that waits.
  `agent run --delivery attach` returns at once, inside a bot's shell too.
  `wait_ms` (protocol 45) bounds the wait: 1 ms to 365 days
  (`invalid_wait` otherwise), with `attach` only (`invalid_delivery`). Once
  no call has taken the message in by then, it goes as a steer sent then
  would: `queued` for a bot with a turn running or ready, which it joins at
  the next boundary (waking one parked on `wait`, a foreground command it
  runs moving to the background as for any steer) or runs after, and
  `ready` to start a turn of its own on an idle bot. Its row becomes a
  `steer` (a retry is still the `attach` it was, its `wait_ms` compared
  like any field), it counts in `queued_turns` and the pending bounds from
  then on, and its `queued` event says `lapsed: true`. A partial index on
  the attached rows' due times (`turns.due_ms`, schema 76) gives the daemon
  its next look, planned at start, so one that came due while no daemon ran
  goes at once; a drain leaves the rest for the next daemon. Without
  `wait_ms` it waits as long as it takes, as before; stores from before
  schema 76 keep their waiting messages so. The daemon has no default: the
  agent CLI and Sonny send `attach_wait` from `~/.agent/config.toml`,
  default a day, `"0"` for none.

A queued or ready turn that cannot start when its place comes (for example,
the bot's budget is spent) finishes as `failed` with that
error, and the next in line takes its place. `interrupt` on a queued or ready
turn ends it as `interrupted` and answers with it ended; interrupting the
running turn does not touch the line behind it. `delete` refuses a bot with
queued work as `bot_busy`. `stats` reports queued and ready turns together
as `queued_turns`, a count the storage worker keeps at each transition
and recounts at open, so admission and `stats` cost the store nothing.
`stats` reads it, and the worker's other counts, as of the worker's last
commit from a reader, and answers beside the loop: it never waits on the
worker, the loop or another session's requests, so it still answers while
the worker is stuck.
`agent run --delivery MODE` sets the field, defaulting
to `AGENT_DELIVERY` in the client's environment, then `steer` (`queue`
with `--workspace` or `--turn-budget-tokens`); with
`--detach` a peer can hand a busy bot work or a mid-turn message without
racing on `bot_busy`.

## Durable state and recovery

SQLite WAL with `synchronous=FULL`, committed in groups (see Core ownership),
stores bot metadata and provider binding,
immutable history nodes, turns, completed checkpoints, tool intents/results,
retained tool artifacts, and durable event cursors. An answered commit
survives a daemon crash. On macOS, plain fsync can leave writes in the
drive's cache, so an OS crash, including a kernel panic, or power loss can
lose recent acknowledged commits; see [Apple's fsync documentation](https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man2/fsync.2.html).
Per-commit `fullfsync` closed that gap at twice the daemon CPU on light
load and is off. Both connections set `checkpoint_fullfsync` to preserve
WAL/database write ordering at checkpoints. This protects database consistency,
but does not make subsequent commits durable across an OS crash or power loss.
Workspace writes have their own durability behavior and need not be lost
together with the corresponding store records. Other platforms ignore both
full-flush settings.

That is the default, `--durability full`. `--durability normal` (`[daemon]
durability = "normal"` in `~/.agent/config.toml`) trades it for speed on a
busy disk: WAL with `synchronous=NORMAL`, as Codex keeps its state store,
syncs the log only when it is checkpointed, so a commit is answered once
the operating system has it. An answered commit still survives a crash of
the daemon, and the store is never corrupted, but a crash of the machine
or its power can lose the commits made since the last checkpoint, on any
platform. `ready` names the one in force as `durability`: `sqlite_full` or
`sqlite_wal_synchronous_normal`. On a fast disk the two are close. With
424 agents over 8 s, full finishes 8,200 to 8,800 turns and normal 9,100
to 9,200. An idle turn takes 47 to 48 ms under full and 44 ms under
normal, and 100 windows over 10,000 agents run even. Where each sync
takes 300 ms, normal keeps going. Full finishes 270 to 307 turns and
normal 7,100 to 7,400. A script call takes 605 ms under full and 1.3 ms
under normal. 100 windows start in 17 s under full and 2.8 s under
normal. At 1 s per sync full stalls the screen, while normal finishes
4,400 to 4,500 turns. The full figures are in
[DAEMON_MEASUREMENTS.md](DAEMON_MEASUREMENTS.md).

Checkpoints run beside the writer, not in a commit. SQLite's own automatic
checkpoint runs on the connection that committed, right after the commit,
with two syncs every job queued behind that group waits for. Instead the
writer queues a checkpoint (PASSIVE) on the reader pool each time the log
grows by 1,000 pages, SQLite's own default; the next free reader runs it
on its own connection, so no thread or connection is kept for it. The log starts over only once a checkpoint has copied all of it
back, which one beside a busy writer may never do, so past 4,000 pages the
writer checkpoints itself, as SQLite would have, and the next commit starts
the log over; turned away while a reader's runs, it asks for another.
Past 64,000 pages it first waits out the reader's checkpoint. That is
pressure, not a bound: a reader keeps every frame after its snapshot in
the log, however long it grows. A checkpoint that copies nothing new while
frames are left found the log pinned by such a reader, and none gets
further until it moves on. Until one moves the writer makes no
checkpoints of its own, and the asks wait for twice the growth each time,
up to 4,000 pages, back to every 1,000 pages once one moves. So the log is
copied back within about 16 MiB of the end of a long read, such as a
backup's: an ask that finds the log still pinned copies and syncs nothing.
Each side counts as pinned only
against its own last checkpoint, since one slow read can stand across a
reader's and the writer's a second apart. `stats` reports `checkpoints`:
`log_frames` and `copied_frames` at the last checkpoint, how many found the
log `pinned`, and `whole_at_ms`, when one last copied back the whole log;
the readers' checkpoints are the `checkpoint` operation and the writer's
own `writer_checkpoint`, each with its time.

A daemon that copies a long log back as it closes is waited for, by the
start that replaces it and by any other start meanwhile, for as long as it
still writes the store, rather than for a fixed time.

The writer sets
`temp_store=MEMORY`: a job's savepoint journal (the pages it changed, kept so
it can roll back alone) stays in memory and is freed when the job ends,
instead of spilling past 64 KiB to a temporary file. Without it every
admission created, wrote and deleted such a file, and a full disk refused it
mid-job. The journal holds rewritten table and index pages, not the large
values a deletion frees, and completion retention works a piece at a time, so
no job holds a long history's pages. The store allows one owning
process. A second owner fails before it can mark the first owner's work
interrupted. Ownership uses the canonical database path with an appended
`.owner-lock` suffix; symlinks resolve to the same lock and hard-linked database
files are rejected. Do not replace or rename the database or its lock while
open. The schema version lives in SQLite's `user_version`; a store created
before versioning is refused with `store_schema_unsupported`, one written by a
newer binary with `store_schema_newer`, and an older versioned store is
migrated inside the opening transaction when its data can be converted without
guessing. Before it migrates, unless every step it takes only adds
(tables, columns with a default or none, indexes, views or triggers, named
by whoever writes the step in `ADDS_ONLY` in `src/store/db.rs`, whose way
back in `release/store_down.py` loses nothing the store held), the daemon
says on its output that it is copying the store, and how big it is; the
store is copied with `VACUUM INTO` beside
it, with the store's permissions, and the copy is checked (it opens, passes
`PRAGMA integrity_check`, and is at that version), then packed as one zstd
frame (level 3, with its checksum, on every core as `zstd -T0` does) to `<store>.schema-<version>.backup.zst`
and read back against the copy before the plain copy goes, so no full plain
copy stays on the disk. Two copies are kept: the one just taken, and the
most recently written copy of another schema, packed or a plain
`<store>.schema-<version>.backup` an older release left; so a store taken back
to an older release keeps the copy that undoes its next migration. A store that
cannot be copied or packed, for a full disk say, is not migrated: opening
fails with `store_backup_failed`, which says why, and the store stays as it
was. To go back a release, stop the daemon and put the copy in the store's
place with `release/store_down.py STORE --restore COPY` (it unpacks the copy
beside the store, checks it, and copies the store as it is aside first), or
keep what changed since with `release/store_down.py STORE N`: on a store no
daemon holds, it copies the store beside itself, with the store's
permissions as the daemon's copy has them, and takes it back to schema N
with each step's way back, newest first, in one transaction. Every step
from 106 (0.10.1) on has one there, and each new step adds its own. Every
release installs it, with its helper `store_lift_yields.py`, in `libexec`:
`PREFIX/opt/sonny/libexec/store_down.py` from the Linux tarball and
`$(brew --prefix agent)/libexec/store_down.py` from Homebrew. Run the one of
the release being left, before installing the older one: only it knows its
own steps. Schema
109 names a declared tool's `lift` `yields` (#1203) in every list the store
keeps, in place, so the list moves to the digest of its new bytes and the
bots, creation records and kept `configure`s that name it follow; its way
back changes nothing, since 0.10.2 at 108 reads `yields`. 108's way back
removes the `namespace`, `speeds` and `context_windows` settings, which
older releases refuse, and 107's puts each bot's instructions back in its
row and names `yields` `lift` again, as 0.10.1 reads it. 122's way back
sums each turn's long-context rows into its model's and speed's row, as 121
keys them, and removes the `long_context` setting, which 121 refuses. Schema 18 requires each bot's tool selection. Older stores with bots
but no recorded selection are refused with `store_migration_tools_unknown`;
their data and schema version remain intact. Keep those stores and use a new
store path. Empty stores can migrate. Schema 19 rebuilds cache counters from
retained usage events, checking them against durable turn and bot totals. If
pruning or invalid records make those totals unrecoverable, opening fails with
`store_migration_usage_unavailable` and leaves data and schema intact; keep
that store and use a new store path. Usage events are streamed through their
turn index, without loading the transcript. Schema 21 copies existing bot row IDs
in one pass, preserving creation order and gaps from deletion, and starts the
identity sequence above the highest assigned ID (zero for an empty store).
Schema 26 shares started prompts of at least 4 KiB with their immutable user
node; queued prompts remain inline until start, and small prompts stay inline
to avoid reference/index overhead. Idempotency and turn listings resolve the
same original text. Absorbed steers share their own user node. Migration shares
exact indexed matches; older steers without that mapping keep their inline
text. The prompt-node foreign key has a partial index for deletion checks.
Schema 29 adds [tool-result elision](#tool-result-elision) without reading
stored items: results recorded before it have no stub and are always sent
whole. A backfilled saving would change the cumulative savings of every
later node on its lineage, rewriting most of the store at open. Every bot
starts with no elision floor. Schema 30 adds the prompt a [cut inside a
turn](#cuts-inside-a-turn) keeps; earlier cuts are all at a turn's prompt,
so none needs one. Schema 33 adds [tool approval](#tool-approval): the
`approvals` table and its tag index, and `bots.gates`, which existing bots
leave empty. Schema 34 adds `turns.view_sent`, whether a turn's call or a
summary or elision changed the bot's view last; turns stored before record
neither, so a [summary](#compaction) after them never takes their call as
having sent the view. Schema 35 adds `bots.denials`, the [denial
counts](#tool-approval); none were kept before, so every bot starts from
none. Schema 36 keeps a running turn's newest finished round. That round
cannot be read back without a transcript scan, so the upgrade ends a turn
left parked the way every open ends a running one: interrupted, its calls
answered, its history kept. Schema 38 adds `turns.from_bot` and `turns.from_turn`, who wrote a
prompt; turns stored before record none, so they read as a person's.
Schema 39 records the folder each earlier turn ran in. Schema 40 adds each
bot's own [settings](#bot-settings), the daemon's flags before it, so an
existing bot takes the defaults; it also gives a turn an earlier daemon
parked the fields added to its record since, with the values that daemon ran
it with, so every parked record has one shape. Schema 41 adds `turns.origin` and
`turns.from_id`, and keeps each prompt's sender with its node (`senders`): a turn another bot
wrote is found by its first node, a steer by the node it shares or the one its
`steered` finish recorded, with the sender's identity where its turn is still
stored. A steer whose finish event was pruned names no sender. Stored `steered`
events name the steer's turn as `steer` and gain its sender as `from`, and
stored `accepted` and `queued` senders gain their `id`, so a replay reads as
live events do.

New artifacts larger than 64 KiB, up to the existing 1 MiB output bound, may
use lossless LZ4 blocks. Each remains one SQLite BLOB with a small offset
directory and independent 16 KiB blocks. A 4 KiB sample and a 12.5% saving
threshold leave incompressible output raw; tiny artifacts stay raw too.
Byte paging decodes only intersecting blocks, and all existing authorization,
retention, UTF-8, and fork rules still apply. Native transcript JSON and provider
request prefixes do not change. Existing artifacts migrate as raw BLOBs, without
a startup recompression pass. Freed SQLite pages can be reused; this migration
does not vacuum or promise to shrink an existing database file. See
[storage measurements](STORAGE_GROWTH.md).

The migration is the only code that
knows an earlier format. The store records no daemon-wide provider set or
toolset; each bot retains its tools, and its provider is checked by family
when its turn starts.

Accepted user input is committed before the submission response. Provider output,
usage, and tool plans are committed before tool dispatch. Tool intent is
committed before execution and the result before continuing the model loop. A
completed checkpoint and terminal event are committed together before emitting
completion.

On recovery, a turn the daemon was running when its process ended unplanned
(a crash, a kill, a fatal error) goes on, as Pi Durable continues a task its
host was cut off in (schema 112). It parks as a planned stop parks it, and
the daemon resumes it as capacity allows. A call the daemon was running
receives a durable result, `{error: "process_interrupted", detail}`: its
effects may already have happened, and execution may still be running
(`outcome_unknown`). The model sees this in history and can inspect current
state before deciding what to do. No tool is run again. Calls not started,
and one a client was answering, are kept, as a stop keeps them
([what a stop keeps](#what-a-stop-keeps)). A turn cut off after its final reply was
recorded, before its end was, ends `completed` as it would have, its model not
asked again. A turn with no call open was waiting on its
model, or about to ask it: that call counts as a failed attempt, announced as
a `retry` (`attempt: 1`, `error: "process_interrupted"`, its `delay_ms`), and
is asked again after the first backoff, the turn's `turn_paced` and
`waiting_on` saying `{"resume_at_ms": AT, "retrying": "process_interrupted"}`.
Both events carry `restarts`, the times in a row the process ended under the
turn with nothing recorded for it between (its bot's history where the last
one left it). At the bot's `max_restarts`, else the daemon's `--restarts` (5 by
default, `[daemon] restarts`; 0 never),
the next start ends the turn instead, `interrupted` with
`process_interrupted`, its detail saying so and `restarts` beside it: a turn
whose request kills the daemon ends rather than looping. Its calls are then
answered as terminal failures answer them: a planned call is cancelled; an
executing one receives `tool_outcome_unknown`. Uncertainty never blocks the
named bot. Queued work behind a continued turn waits for it, as it would
have; behind an ended one it is eligible to start. Explicitly stopped turns
stay stopped.

An interrupted turn's `turn_finished` error names the cause, so a client can
decide whether to resubmit: `cancelled` for a client's `interrupt`, and
`process_interrupted` when the daemon's process ended under it
that many times in a row. A turn the daemon was asked to stop around
(`shutdown` or a signal) is not counted: it parks as a pause parks it, each
call still open answered `daemon_shutdown`, and continues at the next start;
the time down is not pacing.

`inspect` reports the identity's state and changes nothing; no operation
automatically continues an interrupted network request. A new submission is an
explicit new turn. Partial streaming text is marked `durable:false` and can be
lost on crash. Completed messages survive. Paged `events` replay returns durable
records; message/tool-result records reference stored nodes retrievable through
`history_items`, avoiding another transcript copy in the event table. Cursors are store-wide
monotonic IDs, and queries are filtered to the requested bot. History loads and
lineage checks use recursive queries, so `history_items` and `fork` cost one query each
instead of a walk per node. Retention is explicit; see [Retention](#retention).

Event pages stop at either the requested count or a 512 KiB encoded-entry budget.
Continue from `next_cursor` even when a nonempty page has fewer than `limit`
entries; an empty page means no later retained events. A single entry exceeding
that budget returns `event_page_item_limit`. Responses exceeding the 1 MiB wire
limit return a correlated `response_size_limit` error without stopping the service.

Histories stay on disk whether or not the bot is active. A model request streams
its context window from the store in batches of at most 64 items and 256 KiB
(an item larger than that travels alone), so the memory an in-flight request
holds is a number rather than a function of its items, with an exact
Content-Length; the daemon never holds a transcript. SQLite's configured cache is
2 MiB, not a total bound on storage-related or OS memory. Durable performance
needs its own benchmark.

## Pacing and retries

A provider's allowance is the scarce resource in a fleet, so every model call
passes through one pace per provider and pool: a fair FIFO gate holding a
bucket for requests per minute and one for each token dimension the provider
limits. The pool key is the family's idea of a quota, not the model string:
a dated snapshot shares its alias's pool (`gpt-5.6-luna-2026-05-01` with
`gpt-5.6-luna`, `claude-sonnet-5-20260401` with `claude-sonnet-5`), and
`stats` lists pools by that key. A shared quota the provider does not name is
still corrected by every response's headers, bounded by what is in flight.
The pool is unbounded until the provider reports its limits in headers
(`x-ratelimit-*` on OpenAI, `anthropic-ratelimit-*` on Anthropic).
There is no extra cold-start cap: caller-selected local resource limits
still apply, and a 429 is feedback to the shared pool. A first burst may
therefore need retries. Once limits are known, a call is admitted only when
every learned bucket can afford it, debited by an estimate
(request bytes divided by four as input, plus the output cap as output).
OpenAI publishes one token limit and the estimate's total is paced against
it; Anthropic also publishes input-token and output-token limits, and each
share of the estimate is paced against its own, so an output-heavy call
waits on the output bucket while input-heavy work proceeds. Reported token
balances are reduced by outstanding reservations before taking the minimum
with the local balance, so stale high headers cannot replenish spent tokens.
Token headers release their request's reservation immediately, in the same
locked update, so other requests can start while that response streams.
Completion cannot refund it again. Without token headers, final reported
usage replaces the estimate. Request-only headers do not suppress that correction.
Cancellation or admission timeout before HTTP dispatch refunds both token and
request allowance. Both buckets reconcile server balances net of outstanding
reservations, including calls admitted before limits were known. New lower
request balances therefore survive cancellation refunds. Request reservations
are resolved at response headers; without a request balance, their debit
remains spent. After dispatch, cancelled streams retain an estimated token
charge when no balance was reported.
Releasing a reservation wakes the FIFO waiter immediately. This uses two
counters per pool and a small guard per call, with no per-request allocation
or additional database operation.

Callers wait in arrival order and are released individually. Estimates and
continuous refill are heuristics, not a guarantee of exact provider-limit
utilization. A refusal for pace, a 429 with
`Retry-After`, an Anthropic 529, or a rate limit named inside the stream
(`provider_rate_limited`, with "try again in N" parsed from the message), holds
the pool until that time; the turns behind it wait rather than fail. A turn
whose admission finds the pool closed by a rate limit for 250 ms or more
does not wait with a live task and an active slot: it parks at its
model-call boundary as a durable `paced` row with a resume time
(`turn_paced`), holding nothing, and the service resumes it when due
(`turn_resumed`) to continue the call. This includes callers already waiting
when another request closes the pool. The unfinished call's attempt count
and retry-time budget persist with the park; a successful call resets them
for the next tool round. Cumulative retries count only dispatched retries,
separately from that call-local state, and commit with the park. Admission
waiting spends no attempt. A persisted park-start timestamp measures actual
elapsed waiting through resumption or interruption, including downtime and
capacity delays after its wake-up deadline. The elapsed time is added once
when the park ends; `paced_ms` does not precharge future waiting. `stats`
reports such turns as `paced_turns`. These long rate-limit waits therefore
release `--max-active` capacity for healthy providers
([measured](DAEMON_MEASUREMENTS.md#paced-turns-and-active-slots)). Shorter
blocks are waited out in place. The gate adds a lock and a few arithmetic
operations on an unpaced call. See the
[matched follow-up](DAEMON_MEASUREMENTS.md#pacing-review-fixes) for CPU, memory,
latency, and the measurement limits.

An estimate above the learned per-minute token limit fails with
`provider_pacing_limit`, without consuming allowance or blocking the next
request. This is a local estimate limit, not a provider refusal; reduce the
context or configured output cap before resubmitting. Unknown pools remain
unbounded until headers teach them a limit. A provider that publishes no
limits imposes no inferred rate bound, though explicit rate-limit refusals
still pause its pool.

A model call has no side effects, so a failed one is retried by rebuilding
the request from the store: within 5 minutes, up to 8 attempts for capacity
(any 5xx, as `_should_retry` in anthropic-sdk-python 4421d56 treats it,
observed 2026-09-26), transport failures, or a stalled stream and up to 64 for refusals for pace, which the pool
spaces and which are not the request's fault. A try that ended because the
provider went silent (`provider_stream_stalled`, `provider_connection_timeout`)
is limited by its own bound, so its wait does not count toward the 5 minutes:
such tries get their 8 attempts by count, as Codex retries a dropped stream; never for a response the model
could not finish (`provider_incomplete`) or a client error. A response the
provider failed for a cause of its own (`provider_response_failed`) is
capacity, as Codex retries it. A call at a faster
`speed` that fails for capacity (a refusal for pace or overload, or
`provider_response_failed`) goes again at once at standard instead of
backing off, as Claude Code's fast mode falls back to standard speed
(code.claude.com/docs/en/fast-mode, read 2026-11-28), within the same
attempt and time limits. The tier then cools down for that model on the
provider, for every bot on it: for the delay the provider named (the pool's
closing or `retry-after-ms`), else for the backoff ladder's at the tier's
refusals in a row since it last served a call; a refusal of a call sent
before the cooldown began extends it but climbs no rung, and one the tier
served starts the ladder over but leaves a running cooldown as it is. The
call that fell back keeps standard for its later attempts, through a park
too (OpenAI counts every tier against the model's one pool, so the standard
retry after a 429 waits for it to open). Meanwhile the
model's calls go at standard, billed and reported as standard, and once it
cools they go back to the tier on their own; the bot's `speed` never
changes. Its `retry` event says `speed: "standard"`, the tier `cooled`, and
its `cooldown_ms`. The cooldowns are kept in memory, as the pools are. A
refusal of the tier itself stays `provider_speed_refused`. A view past the
model's window is sent once more after a summary instead (see below). The providers'
reset headers are only how long a full refill takes; the pool learns the level
and refills continuously, so it never idles waiting for a reset. Rate limits wait on
the pool; other transient failures back off from 250 ms doubling to 30 s with
a deterministic spread of up to a fifth, which matters only when several
daemons share one key. A tool is never rerun. Each retry is a durable `retry`
event of its turn (attempt, error, detail, delay, whether it parked,
`held` when the call is held instead, see below, and, when the model had
begun, `writing` and `written_bytes` as [`bots` shows them](#agent-status):
how far the failed call was), and a
turn's record carries `retries`, `paced_ms` and `summary_ms` in `turns`. `retries` counts
additional attempts that entered HTTP dispatch; cancelling during backoff or
pacing does not count an unsent retry. `paced_ms` includes a partially elapsed
pool wait on interruption. `summary_ms` is how long the turn waited on
summaries: one before its call from planning to install, and one beside a
call from the call's end to its install, including a wait an interrupt
cut short. Counters flush once per execution segment, on
completion, failure, explicit interruption, or parking, and accumulate across
resumption. A hard process kill can lose the current segment's unflushed
counters. Retries are on by default because they cannot repeat an effect; what they can repeat is
billing for a failed attempt, which is recorded as failed usage. Successful
model responses and failures with reported usage share the bot's durable
limit of model rounds per turn, its `max_rounds` setting (unset, none: the
turn's token budget bounds a runaway instead), including across parking and
restart. The last
of them, a retry included when a billed failure made it the last, goes with the bot's tools shown but `tool_choice` `none` (both
families), so the model must answer in words, and the turn ends on that reply
instead of failing with its work done and unreported; a live
`tool_calls_withheld` event (`reason: "tool_round_limit"`) marks it. On Anthropic, where `tool_choice` is part of
the cached prefix, it rewrites the message cache once. A model that calls a
tool anyway has those calls run, as any committed plan's, and the turn then
fails `tool_round_limit`.
Unbilled failures remain bounded by the attempt and time limits above.

### Replies the model's cap cuts short

A reply the model's own output cap cuts short (Anthropic's `max_tokens` stop,
Responses' `response.incomplete` for `max_output_tokens`) is not retried, as
the same request would write the same reply. It is kept, as Pi keeps a
`length` stop, in one commit with its round and usage like any reply: what of
it the provider takes back is its item, and its last item is marked
(`cut_replies`), which a history read shows as `cut`:

```json
{"limit":"max_tokens","output_tokens":32000,"in":"write",
 "arguments":{"toolu_1":"{\"path\":\"a.txt\",\"content\":\"par"}}
```

`in` is what the reply was writing when cut, `text`, `reasoning`, or the tool
it called, when the stream said. What the item leaves out to stay sendable is
kept there instead, so nothing is lost: Anthropic arguments that did not parse
(`arguments`, as written; the item holds them closed as written so far) and
thinking cut before its signature (`thinking`, never sent back). Responses
keeps a call's arguments as written in its item, and a call or words the cut
ended before `response.output_item.done` as far as they streamed; reasoning
without its encrypted content is left out. A socket chains nothing on a cut
response: the next call sends its whole input. A durable `reply_cut` event
carries the facts, less what was kept beside the items, and the `node` marked.

None of its calls runs: each is answered in the same commit with an error
result, as Pi answers them, and a `tool_completed` event with `cut: true`:

```json
{"error":"output_limit","detail":"not run: the output limit cut this reply short, so its arguments may be incomplete"}
```

A cut reply with no calls (words or thinking) is told to the model in a strict
steer for the turn from the `limit` origin, which the next boundary takes as
it takes any steer, so the turn goes on:

```json
{"cut":{"limit":"max_tokens","output_tokens":32000,"in":"text"}}
```

No budget refuses that steer: the turn's calls are what the budget bounds, and
a spent one still makes the turn's last call, which reads it. The cap cutting
`max_drops` replies of a turn in a row (unset, three) ends the turn on the
last, kept and its calls answered, `provider_incomplete` with the same facts
on its `turn_finished`, since each can cost a whole reply's output. The turn
keeps the count in a row, so a park or a restart counts on, and a whole reply
sets it back to none; it also keeps how many replies were cut in all, which
its record, `wait` and `turn_finished` give as `cut`. The daemon puts
no bound of its own on a reply: events carry
previews of calls (2 KiB of arguments), text streams live in pieces of at most
128 KiB, and a history read answers `item_too_large` for one item past a line.

Protocol version 114 keeps these replies: the `dropped` event is gone, a
`reply_cut` event marks one, and a turn's record, `wait` and
`turn_finished` give `cut`. Schema 120 keeps the marks (`cut_replies`) and
each turn's count (`turns.cut`); `release/store_down.py` takes them back,
the replies staying in history as written.

### Views past the model's window

A provider's refusal of a request as past the model's context window ends in
one code, `provider_context_full`, read only from typed signals, never from a
message's words: OpenAI's `context_length_exceeded` (a 400, a failed stream
or a socket `error` event, as Codex reads it), Anthropic's
`model_context_window_exceeded` stop, whose reply is dropped, and any HTTP
413, a request past the endpoint's size limit (Anthropic's
`request_too_large`). Anthropic's and Bedrock's refusal of an input past the
window names no code, only words, so it stays `provider_http_400`.

Such a 400 is still recovered, by what the call tries, never by its words.
A 400 on the turn's own call to the bot's model goes once more without
replayed thinking where there is some (see thinking above); a 400 with
nothing left to withhold, or on that resend, takes the view as one the model
cannot take, and the turn recovers as from `provider_context_full` below:
its `retry` event (`error: "provider_http_400"`, `compact: true`), a summary
whose spans the estimate sizes from the refused view, and the call once
more. A 400 on that call ends the turn on it, with no further withheld
resend. Its estimate counts the refused view as the window for this turn
alone: a call after it that is accepted records what the provider counted,
as any does, and a turn that ends on the 400 keeps the estimate it had, so
a 400 that size did not cause costs one summary and changes no later turn.
A park before then keeps that estimate in the park record (`unproven`), not
on the bot.
Before this, a bot whose estimate fell short of the provider's count (content
denser than its history, or a model with a denser tokenizer) sent the same
refused view every turn (Dec 3 feedback).

The refused view then counts as one that fills the window, as Codex marks
the window full: the bot's token estimate takes its bytes for the model's
whole window, so the threshold falls under it. The turn says so in a `retry`
event (`error: "provider_context_full"`, `compact: true`), and its next
boundary summarizes before the call, whatever the view measures, with
`trigger.reason` `context_full`; the call then goes once more, as Pi Durable
compacts and asks again. A boundary that makes no room (nothing to summarize
or elide, or no compaction instructions) ends the turn on the refusal, and so
does a second refusal of the same call. A park between the refusal and that
second call, on a rate limit for the summary or the call, a pause or a
stop, keeps where the turn was. That summary keeps its shares of the
refused view, also for a bot whose token threshold is off. The estimate
stays, so a bot with a token threshold summarizes before its next turn's
first call; the next answered call sets it from what the provider counted. A
view the estimate puts at the window or past it never goes beside its
summary, as Codex compacts before such a call. Neither step adds work to a
call the provider answers.

### Held turns

Protocol 47: a failure a person can fix holds the turn instead of ending
it, as email holds mail for a host that is down and a workflow engine
retries an activity until it is fixed, since the person who would see the
error is often not the one who sent the message. Held on its call: a login
refused or expired (`provider_login_rejected`, `provider_login_expired`,
`provider_login_unavailable`), AWS keys expired or the AWS CLI unable to
give any (`provider_aws_credentials_expired`,
`provider_aws_credentials_unavailable`; a sign-in to AWS wakes them within
about a minute, [below](#held-turns-and-aws)), a key the daemon started without
(`provider_key_unavailable`), a key or account the provider refuses
(`provider_http_401`, `provider_http_403`), a provider quota spent
(`provider_quota_exhausted`), or a transient failure still failing past the
attempt and time limits above (an outage). Held in line: a turn whose start
is refused because the config lacks its provider (`provider_unavailable`) or
it has no folder (`workspace_required`). Everything else stays final: a
client error, a response the model could not finish, a refusal, the bot's
and the turn's own token caps (`budget_exhausted`, `turn_budget_exhausted`,
limits whoever made the bot or sent the message chose; the bot's is a
lifetime cap no request raises), a round limit, an interrupt.

A turn held on its call parks as a closed pool parks it, at its model-call
boundary: status `paced`, and `turn_paced` carries `blocked`, `{code, detail?,
since_ms}`, beside `resume_at_ms`, as the turn view's `waiting_on` does.
Nothing in its history changes and nothing is resent: the message that
started it is in its history already. A turn held in line keeps status
`ready` and its place, so no later message of its bot overtakes it; it is
told by a `held` event, `{blocked, resume_at_ms}`, and its turn view's
`waiting_on` says the same (schema 78 keeps the cause on the row, `held`, and
the next try in `due_ms`). Either is tried again after as long as the hold
has lasted, from a minute up to an hour, so each wait about doubles the last,
with a fresh retry budget; a call's hold is told by its `retry` event, and
the try after it counts in `retries`; `since_ms` is when the run of holds began, kept
until a call is answered. Time held on a call counts in `paced_ms`.

`{"op":"held","after":TURN?,"limit":N?,"bot":NAME?}` lists the held turns
after turn `after`, oldest first, `limit` (1 to 256, 64 unset) a page, or
only `bot`'s: `{held: [{bot, bot_id, turn, handle, started, blocked,
resume_at_ms}], more, total, causes: [{code, turns, bots, detail}]}`,
`started` for one held on its call. `total` counts every held turn and
`causes` each cause's code, its turns and agents and its oldest turn's
detail, so a reader that only says how many are held, as Sonny's alerts
do, reads one page whatever the fleet's size (protocol 48; before, one
answer held every turn and went past the frame limit near 6,000 agents).
A page is bounded by bytes too, as `pauses` pages are.
`{"op":"processes","bot":NAME?,"after":CURSOR?}` lists what runs for `bot`, a name or a
GLOB pattern of names, or for every bot (protocol 72): each background
command, terminal and detached command still running, and each call a
message lifted that waits on, by bot and oldest first, as `{processes:
[{handle, bot, turn, call_id, kind, command, started_ms, pid}]}`. `kind` is `background`,
`terminal`, `detached` or `call`; `command` is the command's first 512
bytes (a lifted call's, or its tool's name); `pid` is a detached
command's, which leads its session and process group, so it is the one
pid outside a sandbox's namespace that names it. The rows come from the
running rows' partial index, so the read costs what runs, not the
history. A page holds at most 128; when more follow, `next_after` is the
last row's `{bot, handle}`, passed back as `after` for the next page. It
places the next page whether or not that row is still there, so a command
that ends between pages, its row pruned with its turn, does not break the
listing. `{"op":"stop_process","bot":NAME,"handle":"proc:N"}` stops it as
its agent's `write_stdin` with `kill: true` does and answers as that does,
`{handle, stopped: true, ran}`; a handle that is not a command of that
bot's still running answers `process_not_running`.
`{"op":"process_output","bot":NAME,"handle":"proc:N","lines":10}`
(protocol 80) answers where a background command or terminal of that bot's
runs and the last lines it wrote, `{handle, folder, lines}`, while it
runs: `lines` (default 10, at most 200) of its newest 16 KiB of output,
both streams as they came, escape sequences and control characters left
out, a line a carriage return rewrote as it ended. A line cut where older output was let go is left out. Nothing is taken
from what its agent reads. The daemon keeps that 16 KiB beside what the
command's result keeps, for each such command while it runs, a command
that yielded to the background included. A detached command's output goes
nowhere, so it answers its folder with `lines: null`. A call, a handle that
has ended, or a detached command an earlier daemon started answers
`process_not_running`. `agent ps [--bot NAME]`
and `agent stop --bot NAME proc:N` send them, and Sonny's `/ps` lists the
project's and stops one. A bot whose command still runs is not deleted
(`bot_busy`, naming the two requests): nothing an agent started runs
untracked.
`{"op":"retry_held","bot":NAME?}` tries every held turn again now,
or only `bot`'s, and answers `{retried: N}`; a sandboxed bot's own socket
refuses it with `not_permitted`, since what held the turn is the person's to
fix. The daemon tries every held turn at once when it starts, since a
restart may follow a fix to the config or a key, and `agent login chatgpt`
asks the running daemon to once it has saved the new sign-in. A turn held
after that whose try began before it goes again at once too.

<a id="held-turns-and-aws"></a>An AWS sign-in is made outside the daemon, by
`aws sso login` or whatever else gives the AWS CLI its keys, so nothing tells
the daemon of it. While a turn is held on `provider_aws_credentials_expired`
or `provider_aws_credentials_unavailable`, the daemon asks the AWS CLI for
keys once a minute, one run for each profile that is signed out, with no turn
and no model call. Once a profile that was signed out gives keys that work,
whether to that look or to another agent's call, every held turn is tried
again, once. A turn that is held again, on an account still signed out, keeps
its `since_ms`, and the looks go on for it. The keys the provider refused,
given again, wake nothing. Nothing is asked when no turn is held on those two
codes, nor for keys from the environment, which cannot change while the
daemon runs.

A turn is held for its bot's `hold_ms` from when the hold began, five days unset, as
mail is retried for four to five days (RFC 5321) before it is returned to
its sender. Its last try comes when the hold ends, sooner than its backoff
would bring it, and if that fails the turn fails with its cause, as it
would have failed before, so whoever follows or waits on it hears (in Sonny,
the agent that made the bot follows it). `hold_ms` 0 fails at once, for a caller that waits
on no person. An interrupt ends a held turn sooner. A turn resumed from a
park on a call the model made, such as a wait, whose provider is gone
after a restart still fails: the park's call has a result to record that a
held park cannot keep. Before protocol 47 these failures
ended the turn `failed`, and a refused start never reached the bot's
history.

The transport keeps 64 streams per HTTP/2 connection rather than the 100 the
providers allow, so a connection the provider's edge resets takes fewer turns
with it.

## Long history and context windows

Stored history has no length limit. What a model sees per request is a
context window: the newest whole turns of the bot's lineage that fit
the full input allowance of `context_bytes` and `context_items`. Completion
headroom can advance the compaction trigger; it does not reduce the hard input
allowance. The allowance counts the encoded summary, retained prompts,
omission item, transcript items, and JSON separators. These are runtime
conversation-byte/item bounds; system instructions, tool schemas and provider
JSON framing are separate. Once the bot's last call gives its bytes a token,
the model's usable window bounds input too, when it comes first
([Compaction](#compaction)).
A picture counts at its weight, not its size: four bytes for each token it is
estimated to cost (width × height / 750 once its longest side fits 1,568
pixels, at most 1,600 tokens, Anthropic's rule; OpenAI's high detail counts
fewer). Each node records what its pictures add beyond their weight, which
its byte total leaves out; only a request's length counts them, so the
pacer's token estimate and every budget see a picture at its token cost.
For compaction planning, a known output-token cap is estimated at four bytes
per token, capped at a quarter of the envelope. The earlier of that headroom
threshold and `compact_at` triggers compaction. An unset Responses cap adds
no estimate; Anthropic uses its configured wire cap. This estimate is not a
guarantee about encoded completion size or model token capacity.
The window starts at a turn boundary
(a user prompt), so a model never sees a tool call without its result or a
reply without its prompt. Its start is persisted per bot (`context_start`) and
only moves when the window overflows; it then jumps back to the oldest turn
boundary within three quarters of the available transcript budgets, so the request prefix stays
byte-identical across many turns and provider prompt caches keep hitting. A
fork inherits the lineage, not the start; its first request computes its own
window over the shared history.

When turns are omitted, the request begins with one user item:
`[context note] N earlier turn(s) with M messages are not shown.` When the
bot has the `history` tool, the note adds `Use the history tool with a turn
number from 1 to N to read any of them, or with query to search them for
text.` A search (`query`, optionally `before` a turn) walks the lineage newest
first, leaves out the turn it runs in, and lists up to 20 matches with their
turn, item type and the JSON text around each, ignoring ASCII case. It stops at
a turn boundary once it has listed 20 or read 64 MiB of items and names that
turn as `next_before`. A search whose `bot` is a GLOB pattern (`*`, `proj.*`;
no name holds `*`, `?` or `[`) searches every bot it matches at once, newest
first. It merges the bots' walks by node ID, which only falls along a
lineage, so a node two histories share, as a fork shares its source's, comes
up in both walks at once and is searched once, under the oldest bot that has
it, while a node only a later fork has is credited to it. Where walks meet,
the rest of them is the same, so only the oldest bot's goes on: each node is
read once however many bots share it, and the next node comes off a heap of
the walks' places, so a step costs O(log k) for k walks. A walk is only its
place, started when the merge reaches its head, so nothing is prepared per
bot; each match adds its `bot` and turn `handle`; `next_before` is where the
merge stopped, passed back as `before`.
The note then lists,
newest first, the ordinal and the first line (up to 120 bytes) of each
omitted turn's prompt, at most `note_turns` of them (default 48, 0 lists
none), and a line naming the older turns the list left out. The optional
listing is additionally bounded so pinned context plus the listing targets at
most two thirds of the input byte allowance. On overflow, previews shrink further
to leave room for the current turn; requests that already fit keep their prefix. Mandatory summaries and notes are
never clipped to achieve that target. The allowance stays fixed while requests fit, so normal appends do not resize
the listing. Overflow can reduce optional previews without changing pinned blocks. The list is
data, not an instruction: it lets the model see what it is missing and
judge for itself whether a turn is worth reading. The note is
part of the request, never stored; moving the window start or shrinking previews
on overflow changes that portion of the request prefix. It is built on the storage reader from the omitted turns'
prompt nodes alone, so deleting the source bot does not remove a surviving
fork's previews. Turn numbers are ordinals along the lineage
(`turn_seq`, stored on each turn's first item and indexed), so a fork's numbering
continues its source's. The `history` tool returns one turn's prompt, replies,
tool calls, and results as provider JSONL without the opaque state a provider
hands back only to be replayed: the top-level `encrypted_content` of reasoning
items, a thinking block's `signature`, a redacted thinking block's `data`, and
a web search result's `encrypted_content`. Reasoning records, readable
summaries and thinking text remain. Stored items, raw `history_items` reads,
forks, and provider replay remain unchanged.
With `bot`, it reads another agent's turn the same way, numbered along that
agent's lineage and as it stands, a running turn included; with `bot` and no
`turn`, it lists that agent's newest 20 turns, newest first, each with its
number, handle, status and its prompt's first 200 characters, so an agent can
see what another is doing without reading the store. A bot's own turns are
read by number only. Any agent of the daemon can be read: the daemon holds
one person's agents. The reading
view removes insignificant JSON whitespace from multiline provider items so
each occupies one JSONL record. Single-line items need no whitespace rewrite;
whitespace inside text strings remains intact. Pages
contain at most 64 KiB of text; the tool takes no size argument.
The runtime also limits the encoded tool result, including escaping and page
metadata, to half the input-byte allowance remaining after the current turn
and its mandatory prefix (summary and bare omission notice).
Optional prompt previews do not consume this allowance; request fitting shrinks
them only when needed to accommodate the result. Indexed turn totals and bounded
prefix reads avoid constructing the context window or traversing omitted prompts
for history admission. This leaves room
for subsequent work; the current turn's overall item and byte limits still
apply. If too little space remains, the tool returns `history_context_exhausted`.
Start with `offset: 0`, then pass each `next_offset` until
`done` is true. Offsets count UTF-8 bytes in that turn's filtered JSONL; pages end at
character boundaries but may split a JSON record. Concatenate the text to decode
complete records. `truncated` means more bytes remain, and `items` counts record
newlines completed in this page. No entry is replaced by a preview. The store
passes bounded blob slices into Rust rather than loading whole messages there.
SQLite may parse and copy a whole item to filter it; items are transformed
one at a time, outside the query that orders the turn.
A number past the lineage returns `turn_not_in_history`; an offset past the end or inside a UTF-8
character returns `invalid_history_page`. A read makes no summary and deletes nothing;
[compaction](#compaction) summarizes what a request carries and leaves the
stored history whole.

The window always contains the whole current turn. If that turn alone exceeds
a budget even with its answered tool results [elided](#tool-result-elision),
the turn fails with `context_limit` rather than sending a truncated request. Both limits are
bot settings (`context_bytes`, `context_items`). Version 20 repairs previously blocked
`uncertain` bots once, appending missing tool results without rewriting original
history. If operational tool records were pruned, repair reconstructs unanswered
calls from the interrupted turn's durable transcript. Supported migrations run at open. Store initialization and migration run in one
transaction. [Project policy](../AGENTS.md#no-compatibility-branches) allows
one-way migrations but no legacy runtime behavior for earlier Agent versions.

Each window request reads the head and saved-start accounting together, then
walks the selected suffix once. Streaming batches copy item bytes directly from
SQLite into the output buffer. History retrieval walks only the selected bot's
ancestry to find both turn boundaries; unrelated bots do not add candidate
walks. Very old reads still cost a walk from the selected head. The
[measured costs](DAEMON_MEASUREMENTS.md#long-history) at fixed context and
growing stored history are recorded separately.

## Retention

Nothing is dropped unless a caller asks. Two primitives cover what a fleet
needs, and one optional policy composes them. A fork can also ask to be
deleted once idle:

- `delete {bot}` removes an idle bot and everything only it owns: its turns,
  tool intents, processes, artifacts, events, checkpoints, and the history
  nodes no other bot's lineage reaches. A fork keeps the shared prefix; the
  deleted bot's own suffix is freed by walking back from its head until a
  node is still some bot's head, saved context start, or the parent of a
  surviving branch. A running or parked bot, or one with a background command
  still running, answers `bot_busy`. A deletion runs as a series of bounded
  storage jobs, four turns of records at a time, then the turn rows, then
  the exclusive nodes in larger pieces with the head moved back as they go, so
  other bots' work interleaves with a large deletion. The first piece marks
  the bot `deleting`: from then on `submit` and `fork` answer
  `bot_not_found`, `create` under the name still answers `bot_exists`, and
  `inspect` reports the status. Shutdown cancels and awaits pending retention
  tasks before closing outputs; committed pieces remain. Whether shutdown
  or a crash interrupts deletion, the next open finishes it before readiness. Live
  followers receive a non-durable `deleted` notification with the old
  identity's `bot` and `bot_id` at the top level. The publisher sends it
  before a replacement's `created` or `forked` event, even when they share a
  commit. A follow that already replayed the replacement skips the old
  notice. `agent rm --bot`.
  The first piece marks the bot's original event range as a possible replay
  gap for both bot and global followers. Reads between pieces therefore
  report `pruned_before` even before every event in that range is removed.
  Admission captures the bot's identity before spawning the deletion task;
  each piece checks that identity against the record it already reads.
  If concurrent deletion removes the original, an old task returns
  `bot_not_found` rather than deleting a replacement with the same name.
  Queued wake-ups for interrupted or deleted turns are discarded when capacity
  opens; reusing a bot name cannot resume its old turn. This internal check
  does not change explicit `inspect` requests: a missing bot returns `bot_not_found`.
  The bot's turn rows go with it, so a late retry of one of its requests (the
  same `bot` and `request_id`) answers `bot_not_found`, never the old outcome
  or a duplicate turn. If the name was recreated meanwhile, a retry carrying
  the old `bot_id` is still refused; one without it is fresh work on the new
  identity.
- `fork {expire_ms}` (1 s to 365 days, as long as a hold; `--expires` on `agent fork` and
  `agent run --fork`) makes a fork the daemon deletes, as `delete` would,
  once it has been idle that long: no turn has run, waited, or been queued
  since it was made or its last turn ended. Its record shows `expire_ms`
  and `expires_at` (epoch milliseconds), and each turn's end moves
  `expires_at` to then plus `expire_ms`, so a follow-up keeps it alive. The
  time is stored, so a fork outlives neither a daemon restart nor the
  client that made it: the daemon looks when the earliest time comes due
  and at every start, and a fork still busy then (a command it started,
  queued work) is looked at again a minute later. Followers get the same
  `deleted` notification with `"expired":true`. This is what a side
  question needs: `agent run --fork NAME --bot NEW --allow '' --expires 15m
  -- QUESTION` asks a copy of NAME, which answers from NAME's history
  without acting and leaves NAME as it was.
- `prune {bot, keep_turns}` protects the unfinished suffix (running, parked,
  ready, and queued work) and keeps the `keep_turns` finished turns preceding
  it. With no unfinished work it keeps the newest `keep_turns` turns by
  submission ID. It drops older events, tool intents, finished processes, and artifacts.
  An explicit `prune` runs as pieces of four turns, oldest first, each
  its own storage job; the prune a completion applies is one job, so whoever
  sees `turn_finished` sees the store as retention left it. An explicit prune
  interrupted by shutdown can be reissued to finish the remaining work.
  Admission captures the bot ID; every piece checks it before pruning, so a
  delayed request cannot remove records from a replacement with the same name.
  This check replaces the piece's existing existence read. Automatic retention
  still runs within its completion job, with no extra admission read.
  An artifact read for a turn retention has emptied answers `artifact_pruned`,
  whether the reader is the producing bot or a fork that inherited the output,
  through the protocol `artifact` operation or the model's `read`. The answer
  comes from the transcript nodes retention keeps, so it stays distinct from
  `artifact_not_found` (the call retained no such stream) and `turn_not_found`
  (the turn is outside the reader's lineage). Deleting the producing bot after
  a fork inherited its output answers the same way.
  Queuing new work or cancelling a later queued turn cannot prune a live
  turn's tool intents or move retention past work that has not finished.
  A completion's own retention pass never removes that turn's records:
  the storage worker publishes what the store holds after the job, so the
  terminal event stays published and replayable until the next pass. That
  turn is the one beyond `keep_turns` a pass leaves behind; older turns
  remain past it only while a backlog drains, one piece per completion
  (below), or until an explicit `prune` clears them.
  Running process rows survive so their results can commit; a later prune
  removes those results after completion. The
  transcript and the turn rows themselves stay, so the context window, the
  `history` tool, `history_items`, forks, and accounting are unaffected; what shrinks
  is replay and artifact retrieval. A finished turn's row names the message
  with text it ended on, set in the write that finishes it, so a quote of its
  reply and the `reply` a `prompts` read of the next turn carries are
  unaffected too, and read it by key rather than searching events. Schema 70
  adds it, found for finished turns from the events retention had left. New `wait` calls for an expired
  turn outcome return the turn's view with `pruned: true` and, unless the
  turn failed and its row kept that error, `error: turn_result_pruned`; they
  never report an empty success.
  On a pruning notice, `agent run` and `agent follow` reconcile their selected
  turn through a zero-timeout `wait`, so retries of expired turns exit with that error
  instead of waiting for a terminal event that no longer exists.
  Existing waiters can still receive the completion captured before pruning.
  The bot remembers the highest pruned
  cursor: an `events` page starting before it carries `pruned_before`, and a
  `follow` from before it is preceded by a `pruned` notification, so no
  consumer replays a silent gap. `agent prune --bot --keep-turns N`.
- A bot's `keep_turns` setting applies `prune` to it after each of
  its turns finishes, inside the same commit, including cancelled or failed queued work and interruption
  while parked, before the terminal
  event is delivered. Whoever sees `turn_finished` sees the store as retention
  left it. Each completion removes one piece, the four oldest turns past N at
  most, like explicit pruning: every page a job rewrites is held in memory
  until it ends, so a backlog (retention newly enabled, or N lowered) drains
  over later turns, or at once with `agent prune`. A turn already pruned whose
  background process still runs keeps only that row and is passed over until
  the process ends, so it never holds a piece. Each turn task submits its
  completion to the storage worker, allowing
  concurrent finishes to share a commit. The bot stays durably busy until that
  commit; the worker publishes its terminal event before a successor's accepted
  event. Completion, cancellation, explicit pruning, and deletion jobs for the
  same bot cross a commit-and-publication boundary so later retention cannot
  erase an unpublished terminal event. Different bots still share commits.
  The service then retires the task, without another storage round trip.
  The completion, its outcome and its retention commit together or not at
  all. A completion the store refuses (a full disk fails its group with
  `storage_error`) left nothing durable, so the task submits the same
  completion again with backoff, 10 ms doubling to one second, while the bot
  stays durably busy and other bots go on; `stats` counts each refusal under
  the `finish` operation's `storage_errors`. An interrupt that arrives
  during the retries is honored: the next attempt ends the turn as
  interrupted. A queued turn the store cannot start stays ready, and a
  parked turn it cannot resume stays parked; each is tried again with the
  same backoff.
  Only shutdown stops the retries:
  the turn stays running in the store, the next start ends it as
  interrupted, and the daemon exits with the storage error after draining
  every other completion. Before, one refused completion ended the daemon
  and every running turn with it.
  Shutdown drains completions through the
  same path, including cancellation events and pending turn-wait results.

Turn IDs come from a durable high-water mark. Node/checkpoint IDs use the
highest surviving node ID and a durable floor saved atomically when deleting
history. Neither can be reused across bot deletion, name reuse, or daemon
restart. Stale handles and checkpoint references cannot identify new work. The
version-8 to version-9 migration initializes the turn mark from surviving turns
and fork-retained transcript markers. Version 10 initializes the node ID floor
from the highest surviving node ID without rewriting transcript rows.
Version 12 adds partial indexes on `turns` and `processes` for the
`running` and `waiting` statuses, so startup recovery, parked-turn resumption,
and the idle-exit check read only the active rows instead of scanning every
turn a store has ever recorded; the indexes hold one entry per active row and
cost nothing at rest. A query-plan audit of every store statement found no
other full scan on a growing table (see
[DAEMON_MEASUREMENTS.md](DAEMON_MEASUREMENTS.md#query-plan-audit)).
Version 11 adds a small `retained_turns` table indexed by `(bot,turn)`.
Pruning looks up only the selected bot's candidates, then removes them unless
they still own running background commands. Late command results remain
eligible for the next prune. Migration builds candidates from surviving
operational records, without rewriting turn rows or reindexing expired history.
A separate `(bot,id)` index locates the retention boundary without scanning
older turns; the bot's active turn and existing queued/ready indexes locate
the unfinished suffix without scanning its backlog. The transcript, accounting,
and idempotency rows remain intact.

Freed pages are reused by later writes rather than returned to the
filesystem, so a bounded fleet's store stops growing instead of shrinking.
For a long-lived bot the transcript itself still grows with every turn (about
850 bytes per turn on the sustained workload): compaction bounds what a
request carries, not what is stored, so bounding that is `prune` or
deleting the bot.

### Shrinking the store

Packing runs only while no turn runs, so a daemon that always has one
running packs almost nothing, and the room packing frees stays inside the
store's pages: SQLite gives back only whole free pages. Protocol 110 adds
a shrink a person or a program asks for, as `git gc` or PostgreSQL's
`VACUUM FULL` is run by hand; packing on its own goes on as it did.

`{"op":"store_shrink","dry_run":true}` reads, changing nothing,
`{bytes, used_bytes, free_page_bytes, due_bots, due_bytes, needs, room, estimate_ms}`:
the file's bytes and those of its pages that hold anything and that are
free; the bots packing would pack now (no turn running, none ended in a
week) and the bytes of their items still plain, the steps their scripts
ran left out; `needs`, each file system
the `VACUUM` writes as `{folder, bytes, free}`, with `room` whether each
has that much free; and about how long it takes, from rates measured on
synthetic stores ([DAEMON_MEASUREMENTS.md](DAEMON_MEASUREMENTS.md#shrinking-the-store-by-hand)).
A `VACUUM` writes a copy of what the pages hold into SQLite's temporary
folder (the first of `SQLITE_TMPDIR`, `TMPDIR`, `/var/tmp`, `/usr/tmp`,
`/tmp` it may write) and as much again through the WAL beside the store,
so it needs up to twice the used bytes on one disk, or that much on each
of two.

`{"op":"store_shrink"}` shrinks, on the retention task, and answers once
done: `{packed_bots, packed_items, unpacked_items, batches, bytes_before,
wal_bytes_before, bytes_after, wal_bytes_after, pack_ms, vacuum_ms}`.
It is refused `store_shrink_no_room` before it changes anything when a
file system it writes has less free than it needs (or its room cannot be
read), and `store_shrink_running` while another runs. It packs every bot
due now by packing's own rule, whether or not turns run, in packing's
1 MiB batches on the store's threads (a woken bot met on the way is
unpacked, as packing does); then, with room still there, runs `VACUUM`
as one job on the writer, its temporary copy on disk, and copies the WAL
back and empties it. The `VACUUM` is one transaction: a failure takes it
back whole. Every write waits while it runs, a turn's included, and goes
on after it; the pages a reader is on stay as they were until it lets go.
`auto_vacuum` stays `INCREMENTAL`. A sandboxed bot's own socket may ask
for it.

## Tools and validation scope

The daemon registers `echo`, `shell`, `read`, `write`, `edit`, `apply_patch`,
`wait`, `history`, `web_search`, `web_fetch`, `write_stdin`, `send_message`,
`list_agents`, `pause_agents`, `spawn_agent`, `close_agent` and
`interrupt_agent`; each bot is created with the subset it may call (`run --tools`),
which is what its model is shown and what dispatch allows. The
registry validates tool names and arguments before execution; a tool that fails
(unknown tool, invalid arguments, missing file, ambiguous edit, output
overflow) returns an error result to the model and the turn continues. Only a
closed tool scheduler fails the turn. Allowed tools run without approval
prompts unless the bot was created with a gate (see [tool approval](#tool-approval)).

`send_message`, `list_agents` and `pause_agents` are what an agent asks of
the daemon about other agents, as Codex's `send_message`, `list_agents` and
`followup_task` with `interrupt` are tools rather than a command line. Each
call is a request on a session of its own, answered as the calling bot, as
its own socket answers the `agent` in a sandboxed bot's shell (see the
request table under [sandbox](#sandbox)), for every bot, sandboxed or not: a
message reads as that turn's (`from`), never another's; it steers, joining
the running turn at its next step or starting one, as Codex's agent mail
joins the running turn, and takes no `delivery` (to stop a turn, an agent
calls `interrupt_agent`); a `schema` is sent as the message's
`output_schema`, so the reply of the turn it starts is JSON that follows
it, and such a message too waits for a turn of its own; and `pause_agents`
names the caller as who pulled the cord. A message's `request_id` is the call's own unless
the model names one, so a call made again after a restart sends nothing
new. `list_agents` lists the caller's namespace's bots by default (its
`namespace` setting, then `.*`; every bot when it has none), and with `approvals` the calls waiting on a
gate instead. A store from before schema 100 gives the three to every bot
that has `wait` and `history`; the approval modes never gate them.

A tool result may carry the end mark, as a result in Pi may say
`terminate`: a round whose every result carries it ends the turn there,
with no further model call, and a steer that joined meanwhile still gets
its round, as one does after a reply that called nothing. A result that
failed never carries it. `close_agent` closing the calling agent carries
it, as Codex's worker stopping itself ends its turn; so does the fixed
`result` of a declared tool declared `"ends_turn": true` (refused beside
`answered_by`). The bot counts its open round's results still to carry
the mark (`ending`, schema 123), so a turn cut off after such a round ends
at the next start rather than calling the model again. Such a turn has no
reply, whatever the model wrote beside the calls: its `turn_finished` says
`"ended_by_call": true`, and `wait` gives it no text (protocol 117). One
whose bot is closed as it ends hands back the last text it wrote in that
turn, beside a call or in an earlier round, whichever call ended it: a
helper that answers and then closes itself has answered. Its
`turn_finished` names that text's node as `reply_node`, and `wait` gives
the text; one that wrote none has neither (protocol 147).

`spawn_agent` and `close_agent` make and close agents the same way, as
Codex's `spawn_agent` and `close_agent` do, and `interrupt_agent` stops
another's turn as Codex's `interrupt_agent` does
(`codex-rs/core/src/agent/control/interrupt.rs`). `spawn_agent` takes what
`run --new` and `fork` take but a tool list: as one Codex, Claude Code or
Pi spawns, the agent it makes has the caller's tools, and only a profile,
which a person writes, narrows them.
`spawn_agent` makes an agent with the caller as its creator, so it works in
the caller's folder (this turn's, or the `workspace` it names), in its
sandbox and under its gates, never more loosely (see `Settings::under`),
with the caller's tools and settings (its speed among them) unless a
profile names its tools and `settings` others, and sends it `message` as its first, with
`quote`, `turn_budget_tokens` and `schema` (as `output_schema`) as `submit`
takes them, so a `schema` makes its first reply JSON that follows it, as
nanocode's subagent output contracts and Sonny's workflow `agent()` do. A `name` with no
dot is put in the caller's project (`review` from `shop.lead` is
`shop.review`). Its instructions are those a client composes for the
folder (the preamble, its `AGENTS.md` files, skills and memory), as Codex's
sub-agents are told their folder's `AGENTS.md`; with `profile`, those in
that role, with its model and tools; or `instructions`, exactly as given,
which takes no profile. `model` and `effort` default to the caller's, or the
profile's model. `budget_tokens`, `budget_counts`,
`compaction_instructions` (empty: it never compacts), `compaction_model`,
`fallback` and a gate (`approve`, `approver`, `approve_expire_ms`) are
`create`'s. With `fork` it starts instead from a copy of the caller's
conversation (the `fork` request, with its `checkpoint` and `expire_ms`),
taking no instructions, profile, model, effort, settings or compaction. One `request_id`, the call's own unless the model
names one, keys both the making and the message, so a call made again
makes and sends nothing new. What it reads of the person's file system (the
files composed for it, and its folder and writable folders by their real
paths, as `create` resolves them) is read off the runtime thread and waited
on with no time of its own: a file system that never answers (a mount whose
server is gone) holds the call until a steer for the turn comes while it waits, which ends
it as `folder_unanswered`, naming the file or folder still unanswered,
with nothing made, or until the turn is interrupted. A read that never
answers keeps its thread, which nothing takes back, so each folder is read
by one call at a time: one made again waits behind it, as steerable, rather
than holding another thread. The models the person lists in
`~/.agent/models`, with their notes, are named in its `model` parameter,
read as the daemon starts. `close_agent` closes an agent the caller made:
the `close` request marks it (`closed_ms` on its record, kept first,
and a `closed` event in its log the first time) and names the turn it runs, read in the same store job, which the tool
interrupts; `list_agents` leaves it out unless asked with `closed` (the
`bots` request's `open` filter). Nothing of its history goes; the next turn
it starts, from a message sent later or one already in line, opens it
again. Both arrive in protocol version 84 (the `close` request, the
`bots` request's `open` filter); a store from before schema 105 gives the
two to every bot that has `send_message`.

Protocol 89 lets `close` take the selector `messages` and `follow` take,
as Kubernetes deletes a collection by the selector it lists by: `bot` is a
name, or a GLOB pattern naming every open bot it matches (a page in name
order, `after` and `limit` as `bots` pages, 64 by default, at most 256,
with `next_after`), with `no_turn_since_ms` only those running no turn
whose last turn ended before then, or that never ran one; or `names`, 1 to
256 names. An optional `bot_id` pins a single exact `bot` name. Using
`bot_id` with a pattern or `names` returns `invalid_close_selector`.
It answers `{closed, refused, next_after}`: each closed bot with
`bot_id`, `was_open`, `closed_ms` (kept first, as before), the
`running_turn` it was marked in, and `stopped_turn` when the daemon
stopped that turn, as `interrupt` stops one, so every client that closes
stops what it runs, where only the tool did (a stop that failed, leaving
the turn parked, is `stop_failed` with the `turn`, `error` and why, and
one name alone is refused with that error); each refused one with
`error` (`bot_not_found`, `not_permitted`) and why. Each bot is checked by
the rule a single name always met: a bot's own socket closes the bots of
its tree, and itself only when named alone, whose own turn runs on; a
person's connections close any. One name alone is refused outright, as before; a
selector lists its refusals and closes the rest, in one store job. History
is never touched. `agent close --bot NAME|GLOB [--no-turn-since DURATION]`
or `agent close NAME...` pages through and prints `{closed, refused}`,
exiting 1 when any was refused or its stop failed, and `close_agent` takes `name`, `names`,
`no_turn_since_ms`, `after` and `limit` and answers the same, never
closing the agent itself unless it names only itself.

A bot's tree is every bot reached from the same first bot by following
`created_by_id`: its first bot is the one reached by walking makers up
until one has none, or its maker is no longer stored, so a bot whose maker
was deleted starts a tree of its own. A bot may close any bot of its tree
except that first one, as Codex lets an agent close any agent of its
session and never interrupt the session's root. The check reads one row
by id per maker up from each, in the store job that marks the bots, and
refuses one outside as `not_permitted`, saying it is outside this bot's
tree or at its top.

Protocol 136 lets a client close one agent only if it is still idle after
the turn it waited for:
`{"op":"close","bot":"job","bot_id":7,"if_completed_turn":42}`. It needs
`bot_id`, so an agent made again under the same name is `bot_not_found`.
The agent closes only when turn 42 is still its latest and completed, no
turn runs, and no message waits; otherwise the answer is
`close_condition_failed` and nothing changes. Asking again after a lost
answer keeps the first close time. This close never interrupts. Without
`if_completed_turn`, close works as above.

`shell` runs a noninteractive command with `/bin/bash -c` (`/bin/sh` where
bash is not installed) in the bot workspace, or in `workdir` when the call
names one, read against the workspace unless absolute, as Codex's
`workdir` is (a `workdir` that is not there fails the call with
`path_not_found`), with
`timeout_ms`, how long a foreground command holds its turn: 30 s at most
and by default, however long the call asks, as Codex's unified exec clamps
its yield time, so a message for the turn waits no longer behind it. It
counts from when the command starts running, not from any time spent in
line for a process slot. No clock kills a foreground command: past
its `timeout_ms` it moves to the background and keeps running, as Codex's
unified exec yields a command, and the call's result is its `proc:N` handle
with `yielded: true` and its last 20 lines of output so far. A message
for the turn never moves a running command: it is taken once the command
ends or yields, as Codex takes it. A background command holds no turn while it
runs, so it has no timeout unless its call names one, of up to a day: as
Codex's unified exec runs a command, it runs until it exits, `write_stdin`
with `kill: true` on its handle stops it, or the daemon stops, and only a
`timeout_ms` it was given ends it with `timed_out`. A command its timeout
moves to the background has no timeout from then on. A
command a script runs as a daemon step (`run_step`) has no timeout unless
its arguments name one, which then ends it with `timed_out`, since a step
cannot be handed back as a handle; its call's time stops while it runs, as
it stops while a step waits on its gates. A step with `background: true`
starts a background command as a turn's call does, under `CALL:STEP`: it is
the bot's, not the call's, so the step answers at once with its `proc:N`
handle, which outlives the call for the model to `wait` on, and its end is
told as any background command's. A foreground command step's reply hands
its script each stream whole, since a script reads them as data, as Codex's
code mode hands a command's raw output to its script: past the 64 KiB start
and end the model reads, the copy the outcome keeps (protocol 107; before,
the model's cut, its marker inside the string). A stream past what one reply
carries (`MAX_EVENT`, 1 MiB as sent, both streams together, `stdout` first)
is `null`, never a shortened string, and named where it is kept:
`STREAM_file`, a file in the bot's outputs folder, or `STREAM_artifact`, the
store's copy, which `read`'s `artifact` pages; `STREAM_dropped` counts its
bytes that no copy holds (past 1 MiB with no outputs folder, past 1 GiB in
one). The step's record, and the model's own calls, are as before. No bot has a share of its own: once the daemon's background
commands, yielded ones included, are past `--max-processes` (64 a CPU by
default), starting one more kills a command of the bot holding the most,
the one it started or waited on least recently, never one of its 8 most
recent (under a bound of 8, the bound's number, so one bot past a small
bound is pruned rather than refused while bots that each hold no more wait
for a slot), as Codex prunes a session's processes, and its handle says it was
killed for that (`stopped`). So a bot that loses track of what it started
cannot crowd out the rest of the fleet, and one that needs many keeps them
while there is room. Detached commands never count, and with no bound
(`--max-processes 0`) nothing is pruned. A command has no bound of its own,
as in Codex: one past what the system passes a program as arguments ends
`command_too_long` (E2BIG). At most `--max-processes` child processes run at once across the
service, foreground or background; waiting never counts. Background commands
the service has accepted but not started are bounded by the same number: when
that many are already in line, a background `shell` call returns
`capacity_exhausted` as its tool result and records no process, so a fleet
cannot build an invisible backlog behind the process bound. The operating
system counts processes; it never sees this line, which is why the daemon
counts it (one counter, one comparison per accepted command). `stats` reports
it as `queued_processes`, a subset of `running_processes`, which counts every
accepted background command whose result is not yet recorded and every
foreground command running now. stdout and stderr are each
retained up to 1 MiB, past that their first and last 512 KiB; beyond 64 KiB the
model receives a head and tail with the omission stated and the retained stream
is stored as an artifact retrievable through the `artifact` operation. A bot with
an `outputs` folder keeps the whole stream there instead, written as the command
runs, up to 1 GiB (see [retained outputs](#retained-outputs)). Output is
stored and sent as the command printed it, artifacts included, as every
tool's result is and as Codex sends a command's output: nothing in it is
masked (see [SECURITY.md](../SECURITY.md)). Results include separate output, exit code, and
success status. Nonzero exit is a recorded tool result. A command's return,
the timeout of a background command or a step, or overflow kills its owned process group, so a process it started
with `&` does not outlive it; the tool description tells the model so. A
timeout is a result, not an error: the output written before the kill, with
`timed_out: true` and no exit code, since a long command's partial output is
often what the model needs next. Background commands are killed when the
daemon stops. A command stopped rather than timed out (an interrupt or the
turn's end, `kill: true` on its handle, a pause, the daemon stopping, a
terminal ended or pruned) is ended as Codex ends a cancelled command:
SIGTERM to its process group first, then, once its leader has exited or
50 ms (Codex's grace) have passed, SIGKILL to what is left, so a program
that cleans up on SIGTERM gets to. Sandboxed on Linux, SIGTERM goes to the
group the pid namespace's init leads, where the command runs: sent to
bubblewrap's, it would end the namespace before the command saw it. A
timeout or a command's own return kills what is left at once, as Codex
kills a command at its timeout; so does a daemon whose process ends before
a stop's grace has. `detach: true` is the way to leave a service running: the
command starts in a new session with stdin, stdout and stderr on
`/dev/null`, and the call returns `{handle, detached: true, pid}` at once,
a `proc:N` handle like a background command's. The daemon writes no log
for it; a command that wants its output redirects it to a file itself. No process slot, timeout, or
group kill at the call's end applies to it, so it outlives the turn and the daemon and is outside
`--max-processes`. Its handle is tracked as a background command's is
(protocol 72, schema 97), as Codex tracks every command it leaves
running: `write_stdin` with `kill: true` on it, or `stop_process`, ends
its process group (and on Linux a sandboxed one's whole pid namespace,
through the namespace's init, whatever left the command's group or
session, as Codex's sandbox ends with its command), `wait` on it reports
how it ended, and its end is told as a background command's once nothing
it left in its group runs, or, sandboxed on Linux, in its namespace:
bubblewrap exits with the command's shell, but the namespace's init runs
while anything in it does. `{exit_code, success, wall_time_ms}` is by its
leader's exit. Its row records its pid and when
that leader started (`/proc` `starttime` on Linux, `proc_pidinfo` on
macOS), so a daemon started later watches it again and stops it by its
handle when its leader still runs and started then. A group whose leader
has gone is not taken for it, since while no daemon watched the group may
have ended and its id gone to another: such a command, like one that
ended, is recorded ended then, with `exit_code: null`, and told, and what
it left running is no longer tracked. A command found again keeps its
place under `--max-lasting` even past a bound lowered meanwhile: no new
one starts until enough end. What does bound it is
`--max-lasting`, shared with terminals as a systemd slice holds a
service's processes: each detached command retains a slot until its async
waiter has reaped it and nothing it left in its process group, or its
sandbox's pid namespace on Linux, runs (a
launcher that starts a service with `cmd &` and exits keeps the slot while
the service runs, looked for each second; on Linux a member that has
exited but is not reaped, as under an init that does not reap orphans, does
not count, and since a walk of `/proc` is no one moment, a group whose
members all look exited frees its slot only after three walks a second
apart agree), and a new detach or terminal refuses with
`lasting_limit`, naming how many terminals and detached commands hold the
slots, while all are held. Nothing waits in line for one. It exists because Terminal-Bench
tasks that leave a server for the grader failed when the server died with its
command. `tty: true` runs the command in a terminal instead, for a REPL or a
program that prompts, as Codex's `exec_command` does: the command gets a
pseudo-terminal as its stdin, stdout and stderr and its own session, and the
call returns what it wrote within `yield_time_ms` (default 1 s, at most 30 s)
with a `proc:N` handle while it runs. `write_stdin` types into that handle
(`chars`, with a control key as its character, such as `\u0003` for Ctrl-C)
and returns what the command wrote since the last read, after waiting
`yield_time_ms` (250 ms after typing, 5 s when only reading); `chars` has no
bound, as in Codex, and a write ends `terminal_input_blocked` only when the
program takes none of it for 5 s; `kill: true` ends
the command's process group. A read that waits longer than the bot's
`approval_hold_ms` waits live only for that hold; then its turn parks as
`wait` parks on the terminal's handle, holding no task and no active slot,
until the command ends or the read's time runs out, and the read's result is
what the command wrote meanwhile. A steer waiting for the boundary keeps the
read live. Output merges stdout and stderr, as a terminal
does, keeps its last 64 KiB unread, counting what it drops, and reads as
it was printed however the reads cut it: a character cut at a read's end
waits for the next read. A
terminal takes no process slot and no timeout: it runs until
it exits or is killed, across turns, and `wait` on its handle reports how it
ended, with what no write read. It takes a `--max-lasting` slot before it
starts and keeps it until its whole session is gone: a kill ends the
command's group, the job in the terminal's foreground, and every other
group in its session (found under `/proc` on Linux and from the process
list on macOS), so a job a shell with job control started, ignoring
SIGHUP, does not outlive it. Each bot keeps at most 64, Codex's number;
starting another first kills the one it used least recently, as Codex prunes
its sessions,
so that one's slot is free for it. Only the
bot that started a terminal types into it (`terminal_not_running` for any
other, and for one that ended; `not_a_terminal` for its own background
command, which takes no input), and terminals end when the daemon stops. A
terminal never leaves its bot's sandbox (`tty` with `require_escalated` is
refused), so input to a sandboxed bot's terminal runs without review, as its
commands do; an unsandboxed bot's `write_stdin` is gated like `shell`.
Commands see the same environment, `TERM=dumb` included, which keeps REPLs to
plain prompts. Under bubblewrap the command runs in a session of its own, so
Ctrl-C does not reach it there; `kill` does. Turn cancellation requests the same kill for a
foreground shell, but native file I/O or background commands can outlive the
cancelled turn. Without a committed result the tool outcome is unknown, not a
claim that all work stopped. The turn ends `interrupted` and the bot stays
usable; history tells the model to inspect current state before retrying.

### Sandbox

A bot created with `sandbox` runs its `shell` commands, `write`s and `edit`s
confined, as Codex confines its agent: the mode names, the writable folders,
the folders kept read-only inside them, the bubblewrap arguments on Linux and
the Seatbelt profile on macOS are Codex's, ported (see NOTICE). Reading stays
open. `read-only` writes nothing; `workspace-write` writes the folder the
turn runs in (the bot's, which a steer that moves the bot leaves the running
turn's own), each `writable` folder, `$TMPDIR`
and `/tmp`. Inside each writable folder, each name the daemon was started
with as `serve --protect NAME` stays read-only and, when missing, may not be
made, and each `--protect-existing NAME` stays read-only where it exists. A
`.git` among them keeps a linked worktree's own git folder read-only too
when the folder holds it. Which names is the client's judgement: the CLI
passes `agent_client::PROTECTED` (`.git`, `.agents`, `.codex`, since git runs
hooks and config from there outside the sandbox and agents trust what is
there) and `PROTECTED_EXISTING` (`.aws`, whose profiles can name a program
to run). The daemon's store and the files beside it stay read-only too. A
protected folder that is a symlink refuses the call with
`sandbox_unavailable`, since the link could be swapped from inside. A git
folder given as a `writable` folder, so a bot may commit, keeps what git
runs read-only as `.git` does: its `hooks`, `config`, `config.worktree`,
submodules' `modules`, and the `commondir` that would point git at another
folder's hooks and config, its own and each linked worktree's under
`worktrees`. Missing `hooks` or `modules` may not be made, nor the git
folder's own missing `commondir` on macOS; on Linux, where a folder held in
its place would stop git, one the command makes is removed when it ends. So a sandboxed `git
worktree remove` of an existing worktree is refused. It is
known by its name, `.git` or `NAME.git`, which the bot can't change, not by
what is inside it. One whose config is missing, turns on per-worktree config
or includes other files stays read-only as a whole, since git reads those
files wherever they are made, and nothing inside it is held in place, so no
placeholder is made there. Network is
off unless `network` is set, and a bot kept off it (`read-only`, or
`workspace-write` without `network`) is neither offered nor runs
`web_fetch` or `web_search`, which the daemon and the provider would
reach past its sandbox: the tools stay its own, and it is offered them
again from the call after its network is set. `danger-full-access`, or no
`sandbox`, runs unconfined.

A Unix socket is a way out of any sandbox: a program listening on one runs
what it is asked outside, as a browser's daemon launches a browser or Docker
runs a container. A bot with the network on reaches every Unix socket but
the daemon's and the other bots' (below), as Codex's full network does, so
Docker, ssh-agent and a tool's own daemon just work. One kept off the
network reaches only the Unix sockets its `unix_sockets` names, as Claude
Code's sandbox and Codex's managed network block them by default. Not even
those in its own folders: a hard link there to any socket, which needs no
right to the socket, would reach it, and a named folder the bot may write
lets one in the same way. On macOS Seatbelt holds an offline bot to those
paths. On Linux, where a read-only mount doesn't stop `connect`, a seccomp
filter bubblewrap loads refuses every Unix socket an offline bot's command
would make, as Codex's Linux sandbox does; a filter can't see the path, so
a bot whose `unix_sockets` names any reaches them all, as Claude Code's
`allowAllUnixSockets` does, and with the network on the filter lets them
all through. Socket pairs stay allowed, but not of datagrams, which send to
any socket's path. The filter also refuses `io_uring`, whose calls it can't
see, and ends a command that makes system calls of another architecture.

A sandboxed bot's commands reach the daemon through the bot's own socket,
never the daemon's: so `agent` and the clients built on it work in its shell,
as that bot and only as far as a sandboxed bot may go. The daemon opens the
socket, normally `SOCKET.d/BOT_ID` beside its own, or in a short private
directory when the address would be too long, when one of the bot's turns
needs it, and keeps it listening while any of the bot's live turns or
running commands (foreground, background, detached or a terminal) holds
it, as systemd's socket activation keeps a unit's socket. Thirty seconds
after the last one goes, or at once when the bot is deleted, it closes;
connections it already accepted keep their sessions, and the bot's next
turn opens it again. So a fleet of idle bots holds no listening sockets. On macOS Seatbelt
denies the daemon's socket and that folder and allows the bot's own,
network on or off. On Linux, where the command makes no Unix socket, the
daemon hands it connections, as a broker does: `AGENT_SOCKET_FD` names a
descriptor the command inherits, and each byte written to it is answered
with a connection to the bot's own socket, passed over it, or none when
that socket is gone. The byte 1 says instead that the asker now holds the
oldest connection it was handed: the daemon keeps its own copy of each
until then, or until the command lets the descriptor go, since macOS's
socket garbage collector flushes a socket that only a message in flight
holds, and one whose sender let go first can arrive empty and shut. A command run confined in the foreground of a call
gets that descriptor on macOS too, and its connections are sessions the
daemon opens bound to that call (`call`, under Declared tools). Like
make's jobserver descriptors, it reaches only the processes that keep it: a launcher that closes what it didn't open,
as Python's `subprocess` does, passes it on (`pass_fds`), or the client
says which descriptor went missing. The bot's socket is also bound over the daemon's in
the sandbox, and the folder of the bots' sockets is hidden. Either way the
command's `AGENT_SOCKET` names it, the clients connect as it says, and no
command reaches another bot's. A request on it:

| Request | On a bot's own socket |
|---|---|
| `configure`, `answer`, `tool_result`, `take_call`, `yield_call`, `approve_step`, `step_result`, `call_output`, `serve_approvals`, `renew_approvals`, `lend`, `resume`, `retry_held`, `companions`, `shutdown` | `not_permitted`: any of them would let a confined command undo its confinement |
| `audit_trim` | `not_permitted`: the audit trail is the person's record of what agents did |
| `create`, `fork` | Made by the caller, whatever `created_by` names (another is `not_permitted`), so the bot inherits its sandbox; its workspace and `writable` folders, and a fork's source's, must be ones the caller may write. A fork with `allow: []`, which only answers, may be of any bot |
| `submit` | Reads as the caller's: `from` its turn when the request names it (the CLI does, from `AGENT_TURN`), else with its name as `origin`; `from` naming another bot is `not_permitted`. A workspace for a sandboxed bot must be one the caller may write |
| `delete`, `prune`, `compact`, `stop_process`, `process_output` | The caller itself, or a bot it made; another is `not_permitted` |
| `interrupt` | The caller itself, or any bot of its tree but the tree's top, as `close` checks one; another is `not_permitted` |
| Everything else | As on the daemon's socket |

The folder of these sockets stays read-only in every root, so no bot can
put its own listener in another's place. A tool a client answers, declared
for a bot the caller makes or callable by a fork it makes, must be one the
caller has, may call and passes on, answered by the same client, and taking
`steps` only if the caller's does, since a call that takes steps skips the
gates of the call as a whole; another is `not_permitted`, and one it may not call isn't inherited. A root reached
through a link, which something swapped in since, is `sandbox_unavailable`.
A socket inside a writable folder
stays read-only too. On macOS the folders between a writable folder and
anything kept inside it (a socket, the store, a worktree's git folder) can't
be renamed, so nothing kept can be moved to a name its rule doesn't cover. A
daemon on stdio, or whose socket path leaves no room for the bots' sockets,
gives a sandboxed command no way to it.

Creating a sandboxed bot checks that sandboxes run here and refuses with
`sandbox_unavailable` otherwise: on Linux, a system bubblewrap
(`/usr/bin/bwrap`, `/bin/bwrap`, `/usr/local/bin/bwrap` or
`/run/current-system/sw/bin/bwrap`, or the one a package build fixed with
`AGENT_BWRAP`, as the Homebrew formula does for its own; never one found on
`PATH`, which could lie in a folder a bot may write) must make the user, pid
and network namespaces; on
macOS, `/usr/bin/sandbox-exec` must exist. A sandboxed bot never runs
unconfined for want of one. A `writable` folder that doesn't exist yet is
kept as named; one that can't be known without making it (a missing folder
followed by `..`) is `path_not_found`.

On Linux a `shell` command's sandbox lists the folders it shows when the
call starts, and bubblewrap makes it a moment later. A folder that goes in
between, as a repository's `worktrees` folder goes with its last linked
worktree, leaves bubblewrap unable to start it: nothing ran, which
bubblewrap's `--json-status-fd` tells by writing no `exit-code`. The
sandbox is then built again from the folders as they are now and the
command started once more; one that still can't start fails the call with
`sandbox_unavailable` and bubblewrap's own words, never as the command's
own failure.

A confined command that touches what it may not fails as it would on a
read-only filesystem, and the model sees that result. A confined `write` or
`edit` is checked against the same folders by the target's real path and
refused with `write_denied`; the write itself then runs inside the sandbox,
as Codex runs `apply_patch`, in the agent binary started as
`agent --agent-run-as-write PATH` with the content on stdin, so a link
swapped in after the check can't carry it out. Being a process, it takes a
slot of the daemon's process budget as a command does.

To leave the sandbox, a shell call sets
`sandbox_permissions: "require_escalated"` with a `justification`, which a
sandboxed bot's `shell` schema shows with Codex's descriptions, and may
propose a `prefix_rule`, Codex's reusable approval prefix: the words its
approver could allow for good as a [command rule](#command-rules). The
daemon only keeps it in the call's arguments, where an approver reads it;
it takes it only with `require_escalated`. A `write` or
`edit` leaves it by naming a path outside its writable folders. Only such an
escape is gated: a confined call runs without a verdict even under a gate,
and an escape waits on the bot's gate as any gated call does
(see [tool approval](#tool-approval)) and, allowed, runs unconfined. With no
gate on the tool there is no one to ask, so, as Codex refuses an escape under
a policy that never asks, a command asking to escalate is refused with
`escalation_refused` and a write or edit stays held to the sandbox
(`write_denied`). Whether a call escapes is read
from its arguments and the folders' names alone, so the round that announces
it and the run that starts it agree.

Which commands run outside the sandbox without asking, which always ask,
and which never run is the person's to say, in [command rules](#command-rules).

A bot that a sandboxed bot makes (its `created_by`), or forks, takes the
creator's sandbox and `writable` folders unless it names a stricter sandbox,
and reaches the network only if both do, as Codex's subagents inherit their
parent's sandbox. It takes its creator's [command rules](#command-rules)
too, always. A `create` that asks for more than that is refused with
`invalid_setting`, naming the setting, and nothing is made: a looser
sandbox, the network or a socket its creator doesn't reach, `writable`
folders under a sandbox that drops them. Nothing asked for is loosened or
tightened in silence; what is left unasked is its creator's. Its `rules`
and `env` are its creator's whatever it is made with, as they always were:
no client picks them for a bot another makes.

On Linux, bubblewrap needs an empty folder on the host to mount a missing
`.git` read-only over: the daemon makes it, and records it as its own in a
lock file under `~/.agent/placeholders`, read-only to every sandbox. Every
sandbox that mounts it holds a read lock on that file while it runs:
bubblewrap's own init (`--lock-file`), out of the command's reach, and the
daemon or `agent sandbox` that started it, from before it is made until the
sandbox is gone. Init outlives its command while anything the command left
runs, so the daemon waits for init too: bubblewrap's `--sync-fd` pipe reads
to its end once init has closed its files, its locks with them. The last
one out lets its own read lock go and then takes the write lock, so two
letting go at once never each refuse the other, and removes the placeholder
when it is still the empty folder recorded, so a sandbox in another process,
or a detached command that outlived its daemon, never has its mount lifted
under it. The
kernel lets locks go with whoever held them, so one a crash left behind is
removed by the next sandbox that holds it; an empty folder anything else
made there is left, as Codex leaves what it did not make. An empty folder at
a protected name is taken as missing, as Codex takes it, mounted over afresh
rather than bound from the disk. Each command takes a writable folder as
it finds it, as Codex's sandboxes do: on Linux one not there is skipped, as
bubblewrap binds only what is (Codex `linux-sandbox/src/bwrap.rs`), rather
than refusing every command, and is written once made; on macOS it is a
rule all the same, as Codex's Seatbelt writes one. One that has turned into
a link since it was named refuses the command with `sandbox_unavailable` on
both, as Codex's Seatbelt refuses a symlinked writable root
(`sandboxing/src/seatbelt.rs`), and is never bound where the link points: a
bot that may write the folder above it, or that made the bot with this
folder, could point it anywhere. A sandbox that needs a placeholder being
removed waits until it is gone.

bubblewrap's user namespace maps only the person, so a file root owns shows
inside as the overflow user's, and a program that takes a file only from
root or the person refuses it. Each system folder the daemon was started
with as `serve --own-copy FOLDER` is shown from a copy the person owns,
kept under `~/.agent/copies`, read-only to every sandbox, bound read-only in
the folder's place. The CLI passes `agent_client::OWN_COPIES`:
`/etc/ssh/ssh_config.d`, as ssh refuses every file an `Include` names that
is not root's or the person's ("Bad owner or permissions"), and Debian's
`/etc/ssh/ssh_config` includes that folder, so no sandboxed command could
ssh (Codex has the same bug open, openai/codex#9286); and
`/etc/crypto-policies/back-ends`, whose `openssh.config` Fedora's, RHEL's
and Amazon Linux's `ssh_config.d/50-redhat.conf` includes: each file there
is a link into `/usr/share/crypto-policies`, and the copy holds the file it
points at, copied again when a policy switch points it elsewhere. A folder
that isn't there, as on Debian, costs one failed listing. Building a policy
looks at the folder's files (a listing and a `stat` each) and copies them
again only when one changed, each written beside its name and renamed over
it, so a running sandbox reads a whole file. A daemon running as root,
which the namespace maps as itself, binds nothing.

Each file the daemon was started with as `serve --own-copy-file
FILE=FIRST` is shown on Linux from a copy the person owns under
`~/.agent/copies`, by the file's real path, a link followed, and a hash of
the text (so a daemon that puts other text first keeps its own copy), with
the text `FIRST` before the file, kept in step with it; the daemon knows nothing of
what the file is. One kept unreadable is not shown, and a copy made before
it was is removed, since sandboxes read `~/.agent`. The CLI passes the
person's `~/.ssh/config` with `ControlMaster no` first
(`agent_client::SSH_CONFIG_FIRST`). With
`ControlMaster auto` and no master open, ssh makes its control socket at
`ControlPath`, usually in `~/.ssh`, which no sandboxed command may write;
it can't bind it (`unix_listener: cannot bind ... Read-only file system`)
and exits 255, so every git fetch and push over ssh failed in the sandbox
unless the person happened to have a master open, which ssh joins. ssh
takes the first value it reads for each option, so the line stands for
every host: ssh in a sandbox joins a master the person has open at the
config's `ControlPath` and otherwise connects on its own, every ssh alike
(git, scp, rsync, a tool that runs ssh itself), with nothing in the
command's environment or the agent's words. A config that isn't there
costs one failed `stat`; one unchanged since costs a `realpath` and a
`stat` (about 2.7 µs). The daemon running as root binds it too: a
read-only mount is read-only to root. A config in a folder kept unreadable
is not shown. macOS's Seatbelt binds nothing, so this is Linux's alone.

`agent sandbox [--writable PATH]... -- COMMAND [ARGS...]` runs one command
in the same sandbox, with no daemon, as Codex's `codex sandbox` does:
read-only with no `--writable`, else writing the folders named, `$TMPDIR` and
`/tmp`, always with the network off. Off, it reaches no Unix socket either,
so not the daemon's nor a bot's, which a bot's own sandbox hides by the
daemon's knowledge of them and this one has no daemon to ask. The agent's
home stays read-only, as `--protect-path` keeps it for a bot. It exits as its command does. It is for a client that runs a program
where an agent may have written: git runs a repository's hooks and the
programs its config names (an fsmonitor, a filter) even to list its files,
so a repository an agent made would run what it left there as the person.
Sonny runs its own git in such places this way (#597).

`agent sandbox --bot NAME [--bot-id ID] [--no-spawn] -- COMMAND [ARGS...]` runs one
command as one of that bot's own commands runs, for a client running a
command a bot wrote outside its turns, as Codex runs whatever an agent wrote
in its sandbox: Sonny's automation gates (`--if`) that an agent added.
One `lend` request (protocol 54), `{"op":"lend","bot":NAME,"bot_id":ID?}`,
answers `{bot, bot_id, policy, env}`: the sandbox the daemon builds for the
bot's commands (null for a bot whose commands run unconfined), held by
the daemon for as long as the session that asked lasts as one of the bot's
own commands is: its capped socket open, and its placeholders for missing
protected folders held by the same locks as every sandbox's, so no side
removes one another's sandbox still mounts. With it comes the
whole environment its commands get: the daemon's own, without the
credentials it holds or the variables `--shell-exclude` withholds, with its
`AGENT_*` variables, the bot's `env` setting, `AGENT_BOT`, `AGENT_BOT_ID` and
`AGENT_SOCKET` reaching the daemon through that socket. The command runs in
that policy with that environment in place of the caller's, so it keeps
everything the daemon keeps from the bot (`--protect-path`, `--wall`, its
store) and nothing of the caller's environment reaches it. Only a session
outside every sandbox may lend (`not_permitted`), so a confined command
cannot reach another bot's socket; `bot_id` that is not the bot's is
`bot_not_found`. The lend costs one round trip and, for a bot whose socket
was not listening, one bind. It starts the daemon when none runs, as a
command on the bots does; with `--no-spawn` it is `daemon_unavailable`
instead.
`agent tool [--writable PATH]... [--network] [--domain PATTERN[=deny]]... [--held] [--workdir DIR] NAME (ARGUMENTS | -)`
runs one call of a bot's `shell`, `read`, `write`, `edit` or `apply_patch`
here, with ARGUMENTS as a model gives them, by the daemon's own code and in
the sandbox `agent sandbox` builds (no daemon): read-only with no
`--writable`, the network off unless `--network` (which goes with
`--writable`, as a sandbox's network goes with `workspace-write`), relative
paths from DIR; ARGUMENTS `-` reads them from stdin's first line, past
what one argument of a command holds. Its commands get none of the
variables `[shell_environment_policy] exclude` names nor the keys of
`~/.agent/keys/env` or its providers (`OPENAI_API_KEY` and the like, and
the `KEY_ENV` a provider the person names reads), whose values are cut
from what it prints, as with a daemon the CLI starts. It prints `{"output","failed","parts"?}` as a
daemon step's reply does, and a call the tool refuses is such a result,
failed; a stream cut past what it shows is written whole to a new
owner-only file under `~/.agent/outputs/tool`, which its output's `files`
names, since there is no store to keep it. A command runs in the
foreground to its end unless its `timeout_ms` says otherwise, as a
script's step; `background`, `detach`, `tty` and `sandbox_permissions:
"require_escalated"` are refused. With `--held` it runs while its stdin
stays open: once that closes, the call stops as the daemon stops one, its
commands with it, and it fails `stopped`. Sonny runs it on a linked machine
for the host's agents, held, as Codex's exec server runs an environment's
calls.

`agent sandbox` exits as its command does, or 125 when it could not run it
(a usage error, a sandbox that could not be made, the bot not found), as
`env` and `timeout` do, with the error on stderr.

### Domains

A bot with `network` and `domains` reaches only the hosts they let
through, as Codex's network proxy lets them: a deny wins over every allow,
with no allow nothing goes, and a pattern is an exact host, `*.example.com`
(its subdomains), `**.example.com` (the domain and its subdomains), with
`?` one byte and `*` inside a label any run of its bytes; a lone `*` lets
every host through, as an allow only (`*` denied is refused, as Codex
refuses it: no network is `network` off). A local or private address is
reached only by its own literal (`127.0.0.1`, `[::1]`) or `localhost`
allowed, and a name that resolves to one never is, `*` or not. Its
commands run as with the network off (no network of their own, only the
Unix sockets `unix_sockets` names) and reach the daemon's proxy alone:
their `HTTP_PROXY`, `HTTPS_PROXY`, `WS_PROXY` and `WSS_PROXY` (and
lowercase) name it as an HTTP proxy, and `ALL_PROXY` and `FTP_PROXY` (and
lowercase) as SOCKS5 (`socks5h://`), as Codex sets them. The proxy
forwards `http://` requests and tunnels the rest with `CONNECT`, never
opening them, and answers a host the list keeps out with `403` and
`x-proxy-error` (`blocked-by-allowlist`, `blocked-by-denylist`,
`blocked-by-local-network`). The same port answers SOCKS5, told apart by a
connection's first byte: `CONNECT` with no authentication, to a host the
same list lets through, else reply `2` (not allowed); `UDP ASSOCIATE` is
refused (reply `7`), where Codex relays it, since a command's datagrams have
no way to the proxy on Linux. On macOS, as Codex does, a command whose
environment names no `GIT_SSH_COMMAND` gets one that has ssh reach its host
through the SOCKS5 (`ssh -o ProxyCommand='nc -X 5 -x 127.0.0.1:PORT %h
%p'`), so git over ssh goes by the list; on Linux, as Codex's default,
ssh has no way out. It connects to the addresses it checked, so a
name resolved again can't take it elsewhere.

Every host the proxy lets through or refuses for a command of a call is
kept with that call's row of the [audit trail](#audit-trail) (schema 137),
with the fields of Codex's audit event: the host, the port, the protocol
(`http`, `https_connect` or `socks5_tcp`), the decision (`allow` or
`deny`) and its reason (`allow`, `denied`, `not_allowed`,
`not_allowed_local`), one entry for each, counting how often and when
first and last. So `*` records where a command went without keeping it
from anywhere. The proxy tells a daemon task, which writes what it heard
while its last write ran in one job of at most 4,096, folded by call and
host, off every turn's path. A step's row is found by its call and step
(an index of the trail's step rows). A trim deletes hosts a piece at a
time, before their rows. On Linux the command runs
under a bridge, the agent binary (`--agent-run-as-proxy`), that listens on
the sandbox's own loopback and hands each connection to the proxy by a
descriptor, as the bot's socket is handed; loopback stays the sandbox's
own (`NO_PROXY`). On macOS the proxy listens on one loopback port per
call while its commands run (one per list for `web_fetch`), so each
connection is known to be the call's, and Seatbelt lets the command reach
that port and nothing else. `web_fetch` goes by the same proxy, its
redirects too; `web_search`, which the provider answers, is offered as
with the network on. A confined write reaches no network. `agent tool`
takes `--domain` too.

### Command rules

Command rules are Codex's execpolicy: `prefix_rule`s that say which
commands run outside a sandbox without asking, which always ask, and
which never run, matched and decided as Codex's execpolicy does (see
NOTICE). They are a bot's `rules` setting, as data its client gives on
`create` and `configure`; reading rules files, and in what language, is
the client's. Sonny reads Codex's own files (see Sonny's README), so the
daemon carries no language for them.

```json
{"prefix_rules": [
   {"pattern": ["rm", ["-rf", "-fr"]], "decision": "forbidden",
    "justification": "Move it to the trash instead.", "source": "default.rules:1"},
   {"pattern": ["mcpx"], "decision": "allow"},
   {"pattern": ["git", "push"], "decision": "prompt"}],
 "host_executables": {"git": ["/usr/bin/git", "/opt/homebrew/bin/git"]}}
```

A pattern is a command's first words; a list in it is a choice of words.
`decision` is `allow` (the default), `prompt` or `forbidden`; the optional
`justification` is said to the model when the rule refuses or asks, and
the optional `source`, where the rule was written, when it has none. A
command run by an absolute path that no rule matches as written is
matched by its program's name, as Codex resolves it: when
`host_executables` lists that path for the name, or lists nothing for it;
by the name's `allow` rules, only at a path it lists.

A command under a wrapper is also matched as the command the wrapper
runs, read by the wrapper's own words: `timeout` (with its options and a
duration), `nice` (with an adjustment), `nohup` and `time` run it as it
would run alone, so `timeout 60 mcpx call` is allowed by an `mcpx` rule
and `timeout 60 git push` refused by a `git push` one; `env` (bare, or
with `-i`, `-u`, `-C` and assignments) and the shell's own `NAME=VALUE`
before a command change what it runs with, so through them only the
rules that ask or refuse match. Nor does a wrapper let out a program it
runs by its path: the wrapper is found on `PATH`, so only a program by
its name, found the same way, is allowed through it. A wrapper by its path, or in a form not
read here (another option, such as `env -S`), is matched as written
only. Rules for the wrapper itself still match too.
`invalid`, with why, says the client couldn't read the rules: every shell
call fails `rules_invalid` with it, where Codex would refuse to start. A
pattern or list of choices that is empty, an empty justification, or a
`host_executables` entry that isn't a bare name with absolute paths
ending in it is `invalid_setting`, as are rules over 256 KiB as JSON.

Each command of a plain script is checked (words, quoted or not, joined
by `&&`, `||`, `;`, `|` or a newline, as [sandbox](#sandbox) reads them),
and the strictest decision wins, as in Codex: a script runs outside only
when every command in it is allowed. A script that isn't plain, with `$`,
a backquote, a redirection, parentheses, `&` alone or a comment, matches
no rule.

A shell call of the daemon's own `shell` tool, on a sandboxed bot or not,
is then decided by the rule that matches:

- **`forbidden`** never runs, even when it asks to escalate, and is never
  gated: the call fails `command_forbidden` with the justification, or
  with where the rule was written and the prefix it names.
- **`prompt`** waits on the bot's gate (see [tool approval](#tool-approval)),
  also when the sandbox would confine it, and allowed runs where it asked
  to: confined unless it escalated. With no gate there is no one to ask,
  so it fails `command_needs_approval`, as Codex refuses a prompt under
  approval `never`.
- **`allow`** runs outside the sandbox without asking, whether or not it
  asked to escalate. So a tool with a daemon of its own, such as mcpx,
  which keeps its lock and socket under `~/.local/state` and starts its
  daemon on first use, works from a sandboxed bot: started in a sandbox,
  the daemon would keep the sandbox's limits, and on Linux die with the
  command.
- With no match the call goes as the [sandbox](#sandbox) says.

The command is found on the daemon's `PATH`, so an allowed command is
only as trusted as the folders there. A turn takes its bot's rules when
its first round begins, and each call a round plans keeps what they made
of it, which a parked turn reads back as it resumes: a call runs as its
round was announced, also after a park or a restart and whatever the
rules say by then. A `configure` that changes only `rules` is taken while
a turn runs: its next round, and every one after, rules its calls by the
new ones; a turn parked then reads them as it resumes. The bots it made,
and theirs, go by its rules, and so do their running turns, each from its
next round.

A bot made by another (its `created_by`) goes by its creator's rules: it
takes them when it is made, whatever its own client gives, and follows
them when they change, as do the bots it makes; configuring `rules` on it
is `invalid_setting`. So no bot loosens the rules by making another. Once its
creator is deleted, a bot keeps the rules it had and is given its own from
then on, as no creator's sandbox holds it either; Sonny gives such an agent
the person's rules, but their `allow` rules only as it had them, so none
lets out of its sandbox a command its creator could not.

A sandbox never lets a bot write the files its rules come from:
`serve --protect-path PATH`, which repeats, keeps a path read-only in
every sandbox and, when missing, from being made there. The CLI passes
`~/.agent/rules`, where Sonny reads them. A protected path inside a
writable folder that is a symlink refuses the call with
`sandbox_unavailable`.

Nor read the keys the daemon was started with, which a command that read
them could send anywhere the network reaches: `serve --unreadable FOLDER`,
which repeats, keeps a folder, made private (mode 700) at start if
missing and known by its real path, and what is in it from
every sandboxed command's reads, writes, links and renames, as Codex's
`deny_read` does, and has the `read` tool refuse it for a sandboxed bot
with `read_denied`, since the daemon answers that tool outside the
sandbox. Seatbelt denies the folder and what is under it after every
allow; bubblewrap shows it as an empty folder no one may open (`--perms
000`), over every other mount, so a read fails rather than reading
nothing, and binds each folder between a writable root and it on itself,
so no command renames one and takes the folder out from under its mask.
One inside another is closed with it. A folder, not a file: a file saved whole is renamed over, which
takes a bubblewrap mount on it down for the commands already running, and
is staged beside itself first. One missing as a command starts is made
first, private (mode 700), so its mask has a place to go and none made
while the command runs is open to it. The CLI passes `~/.agent/keys`,
which holds `env`, the keys it gives every daemon it starts.

A bot reads again, read-only, the folders inside one of these that its
`readable` setting names, as Codex lets a narrower read entry win over a
broader deny: a client can keep a folder from every bot and show each bot
only its own part of it. Seatbelt allows reading each after the denies;
bubblewrap makes the mask one a command may pass through but not list
(`--perms 111`), with the folders on the way made in it, and binds each
read-only on its place (`--ro-bind-try`, so one gone since is skipped).
The `read` tool reads in them too; `write`, `edit` and `apply_patch` never
do, nor does any command write, link or rename there.

Nor reach a program a client runs for bots outside the sandbox, which does
what it is asked as the person: `serve --wall FOLDER`, which repeats, keeps
every sandboxed command from the Unix sockets in FOLDER, the network on or
off and whatever its `unix_sockets` name, as Codex hides its app-server's
sockets. The daemon makes the folder, private to its user, as it starts,
so a sandbox started before a socket is in it hides it all the same.
Seatbelt denies connecting to it and hard links into it; bubblewrap hides
it under an empty read-only folder. One removed after the daemon started is
made again, private, before the next command, so bubblewrap has its mount
point and no command runs without the wall.
It stays read-only in every root. The
CLI passes `~/.agent/run`, where Sonny's agent-desktop host and
agent-browser sessions listen.

Where this differs from Codex:

- `network_rule` waits for a proxy that filters a sandbox's network by
  host, which the daemon doesn't have; a sandbox's network is on or off.
  Sonny refuses a rules file that has one, so no rule is taken as kept
  that isn't.
- Codex matches a command as written; here a wrapper read as above is
  seen through, as Codex's own dangerous-command check sees through
  `env` and `sudo`, so an agent that wraps a call in `timeout` is ruled as
  it would be without it, a refusal included.
- Codex lets a program run by any absolute path out by its name's
  `allow` rules when no `host_executable` names it. Here such a path is
  only asked about or refused by them, since a sandboxed bot could write
  `/tmp/rg` and so leave the sandbox unasked; `host_executable` names the
  paths an `allow` rule lets out.

Protocol 39 replaces the bot setting `unsandboxed`, a sandboxed bot's
list of command prefixes run outside it, with these rules, which can ask
or refuse as well as allow. Protocol 43 makes them a bot's setting, which
its client gives, in place of `serve --rules DIR` and `agent rules
check`, which are gone; Sonny reads the folder and runs `sonny rules
check`. A store from before
schema 75 drops the setting from its bots; Sonny moves its own
`[sonny] unsandboxed` list into `allow` rules in `default.rules` once.

### Permissions block

Each turn of a bot is told its permissions in Codex's
`<permissions instructions>` block (openai/codex 907d489,
codex-rs/prompts/src/permissions_instructions.rs), in Codex's words,
copied into src/permissions (see NOTICE), with the bot's facts put in: its
`sandbox` mode, whether its commands reach the network, how its commands are
approved, the command prefixes its rules `allow`, the folders it may write
(the folder the turn runs in, each `writable` folder, `$TMPDIR` and `/tmp`, each by its
real path) and those `serve --unreadable` keeps from it. Codex's approval
policies map to the bot's gates: `never` when its `approval_policy` is
`never` or no gate holds `shell`, `on-request` when one does and the bot is
sandboxed, since a command then asks to run outside it, and `unless-trusted`
when one does and the bot runs unconfined, since every command a rule
doesn't allow waits on the gate. Codex names no hosts, and neither does
the block: `domains` limit a network it calls on.

The block is kept as each turn starts, the same text stored once for
every turn that had it. A request says it ahead of the first turn of its
window that kept one and again ahead of each turn whose block differs from
the one before's, as Codex's world state sends it only on a change
(core/src/context/world_state/permissions.rs): whole, or, when the only
change is prefixes allowed since, as `Approved command prefix saved:` and
the new prefixes. So a bot moved from no sandbox to `workspace-write` is
told at its next turn, a turn that changes nothing adds nothing, and each
request starts with the bytes the one before sent, for the cache. A window
that starts after a compaction says it again, as Codex does. It goes as a
developer message on Responses, as Codex sends it, and on Claude, which has
none, as a user message, on every provider route. `include_permissions_instructions`
off keeps none, so the turns after say nothing; turned on again, the next
turn says the block whole. A store from before schema 138 keeps none for the
turns it has.

### Declared tools

Protocol version 19 lets a client declare tools of its own on a bot:
`create` and `configure` take `declare`, a list of up to 32
`{name, description, parameters, result?}` taking at most 64 KiB, which
`configure` replaces whole (`[]` removes them). The model is shown them after
the daemon's tools, and the daemon never runs one: a call is checked against
its `parameters` (an object schema) and recorded at once with the
tool's fixed `result` (default `ok`), or with `invalid_arguments` when it does
not fit. Protocol 104 checks every call's arguments first, before any gate,
rule, load hold or sandbox decides it: a declared tool's against the JSON
Schema it declared, as far as the daemon knows that language (`type`,
`enum`, `const`, `required`, `properties`, `additionalProperties`,
`minProperties` and `maxProperties`, `minLength` and `maxLength` in
characters, `minimum`, `maximum` and their exclusive bounds, `minItems`,
`maxItems`, `items`, `prefixItems`, `allOf`, `anyOf`, `oneOf` as "at least
one", and a `$ref` within the schema), and the daemon's own tools' as the call
would be read to run. A keyword it does not know passes, so it never refuses
a call it cannot judge. A call that does not fit fails at once, its detail
naming the field and the rule (`open_issue: title: at most 30 characters,
got 31`); no gate holds it, so it is never announced as waiting for a
verdict and no one is asked about it. A step put through `approve_step`
that names one of the bot's own tools is checked the same way first. The call is otherwise like any other: `tool_started` and
`tool_completed` events, history items, approvals never asked. What it means
is the client's, which reads the call from events and history; a TUI's
reaction to a message is one. A name is 1 to 64 letters, digits, `_` or `-`,
taken by none of the daemon's tools nor declared twice; anything else is
`invalid_declare`. `inspect` reports `declared` when a bot has some (schema
53). A bot created by another takes its creator's declared tools unless its
own client declares others, a fork keeps its source's, and a fork's `allow`
narrows them as it does the daemon's. Changing them changes the request's
tool definitions, so a fork keys its own prompt cache from then on, as for
instructions.

Protocol version 20 adds `inherit` to a declared tool, default `true` and
reported only when `false`: a tool declared with `"inherit": false` stays
the declaring bot's own, so a bot it creates does not take it with the
rest. A fork still keeps it. A lead's client uses it for a tool only the
lead should call.

Protocol version 21 lets a client answer its own declared tools. A tool
declared with `answered_by`, a tag of 1 to 64 letters, digits, `_`, `-` or
`.` that the daemon never reads, takes no `result`: a call that fits its
`parameters` starts, and waits for the answer of whichever client acts for
that tag. Its `tool_started` names `answered_by` and `expires_ms`, when it
stops waiting: `expire_ms` after it started (1 to 365 days in
milliseconds, as long as a hold, since a waiting call parks holding
nothing; default 60,000). A client finds such calls by following the bot, or every bot with
`*`, and lists those still waiting with
`{"op":"tool_calls","tag","after"?,"limit"?}`: oldest first, each with
`bot`, `turn`, `call_id`, `name`, `arguments`, `expires_ms` and
`taken_ms`, and `handle` for one a message lifted, which waits on past its
turn's end, at most
`limit` (1 to 256, default 64) and 256 KiB a page, continued from
`next_after`. It answers with
`{"op":"tool_result","bot","turn","call_id","output"}`, the text the model
reads, or with `"error":{"code","detail"?}` in place of `output`, a refusal
the model reads as `{"error":CODE,"detail":DETAIL}` (a code is 1 to 64
lowercase letters, digits or `_`; output and detail are bounded only by
the request line, and the model reads them as the client sent them,
whole: what to keep is the client's to decide; anything else is
`invalid_tool_result`). `output` may instead be a list of parts the model
reads in that order, as providers' own tool results and MCP's take them:
`{"type":"text","text"}` and `{"type":"image","media_type","data"}`. Each
text is taken whole, and its pictures
are a prompt's: up to 20 of PNG, JPEG, GIF or WebP, 5 MiB together once
decoded, else `invalid_image` or `image_limit`. A picture counts at its
token cost, and a result with pictures elides to its text as a read
picture does. The client scales a picture; the daemon sends it as given. The first answer counts: another is
`call_already_answered`, one for a call that ended or ran out of time is
`no_pending_call` or, once its turn ended, `stale_turn`. There is no lease: a tag is the client's
to serve.

Protocol version 49 lets a client take a call before it runs it, so that
no call runs twice: `{"op":"take_call","bot","turn","call_id"}` records
when (`taken_ms`, returned with `bot`, `turn` and `call_id`), and the
calls `tool_calls` lists say it, `null` for one not taken. A second take,
by a client that restarted or by another one, is `call_taken` with the
first take's `taken_ms` beside its detail; the call may have done its work,
and only the client that took it knows, so a client answers such a call
rather than running it again (Sonny answers `tool_outcome_unknown`, except
for an `exec` script, which it runs again from its own journal). A take
is refused as an answer is: an answered call is `call_already_answered`,
one that ended or ran out of time is `no_pending_call` or `stale_turn`.
Taking is the client's choice and never expires; a taken call is answered
with `tool_result` as before. The daemon never runs its own tools twice
either: one a restart cut off ends `tool_outcome_unknown`. Schema 79 counts
every call still unanswered when a store upgrades to it as taken, since an
older client may have run it with nothing to say so.

The call waits as a gated call waits for its verdict. Its turn holds live
for the bot's `approval_hold_ms`, but at most 250 ms, and an answer in that
time is held by the storage worker and written with the call's result, so
the call costs one commit. Past the hold the turn parks like `wait`: one
commit, `turn_waiting` with `{call_id, answer: TAG, deadline_ms}` (also its
view's `waiting_on`), no task, no active slot, and it survives restart. An
answer to a parked call is committed on arrival and resumes the turn. A
call still unanswered at `expires_ms` ends with
`{"error":"tool_unserved","detail":...}` and the turn goes on, since the
model can act on it; the service wakes a parked one then from its own
schedule, so a waiting call costs a row and no timer. A later call's gate that
lapses first ends the wait as `tool_unserved` and the turn as it ends one
waiting on a verdict. A message that joins the turn lifts the wait as it
lifts a verdict's (see [tool approval](#tool-approval)) only while a step
of the call waits on a gate (protocol 92, below): the call becomes a
`proc:` handle answered `"waits_for":"answer"`, its client still lists,
takes and answers it, and the answer ends the command, told as
`{"answer": TEXT}`. Any other call keeps the message for its answer. An interrupt ends the call as cancelled, like any
running call. A call that does not fit its
parameters is refused at once and waits for no answer.

Protocol version 70 adds `lift` to a tool a client answers (only with
`answered_by`; `invalid_declare` otherwise), default `false` and reported
only when `true`. Protocol 64 let a steer lift every call waiting for its
client's answer, so a client's quick tools (a note, a memory, a reaction)
came back as `proc:` handles whenever a message arrived, each needing a
`wait` call, and a refusal could reach the agent only after it had moved
on. Codex never moves a running tool aside for a new message: the message
waits for the call to return, and a long command yields on its own. Now a
steer lifts a call its client answers only when the tool is declared with
`"lift": true`, a tool whose calls may run for minutes or wait on a person
(Sonny marked `exec`, `browser` and `desktop`), once the call had waited
the 250 ms grace a foreground `shell` command got; or, at once, when a
step of the call waits on a gate, since that is a wait for a verdict,
which a steer always lifts. Any other call is answered first and the
steer joins the turn at the next boundary.

Protocol version 92 drops `lift`: a steer never moves a running call,
as Codex never does. A busy lead fed a note every few seconds had a
quick `exec` (a message sent, a task started) come back as
`{"background":true,"steered":true}` dozens of times a day, each costing
a `wait` call and a model round on a long conversation. A call runs until
it ends or yields on its own time: a `shell` command at its `timeout_ms`,
a client's call when its client yields it (`yield_call`, below; Sonny's
`exec` at its 30 s `yield_time_ms`), a `write_stdin` at its
`yield_time_ms`. The steer is taken at the next model request. What waits
on someone rather than on work still ends on a steer at once: a `wait`
(`steered: true`, its handles pending), a call waiting for its approval,
and a client's call one of whose steps waits on a gate, each lifted to
the background as before (one its client yields is yielded, protocol
129, and while it runs too, protocol 131); parked, a steer resumes the turn only for
those, and a step that starts waiting on a gate while a steer waits wakes
it (or the live turn) then. What a client may yield is declared
`"yields": true` in place of `lift`.

Protocol version 85 lets the client hand such a call back itself, as
Codex's `exec` yields a script still running at its `yield_time_ms`:
`{"op":"yield_call","bot","turn","call_id","output"}`, `output` being what
the call wrote so far, text or parts and bounded as a `tool_result`'s. The
daemon lifts the call exactly as a message lifts it, in one commit, and the
model reads `{"handle":"proc:N","background":true,"yielded":true,"output":
TEXT}`, with the output's pictures after it; `call_lifted` says
`"yielded":true`, and the reply names the handle. The turn goes on at once,
live or parked. The daemon gains no timer: when to yield is the client's
policy. A yielded call has no deadline (schema 106 marks its row `yielded`),
so no `expires_ms` ends it: its answer, given later with `tool_result`,
ends it and is collected as a lifted call's, pictures included, but never
told: no `background` steer says it ended, so no turn starts for it, and a
`wait` on its handle reads it, as Codex keeps a yielded cell's result until
its `wait` (`code-mode-runtime/src/cell_actor/types.rs`
`route_observation`, checked 2026-12-16);
`wait` with `terminate`, or `write_stdin` with `kill`, stops it, and
`lifted_ended` with `outcome: "stopped"` tells its client to stop the
work. Its daemon steps run on, and what they kept stays readable until the
call ends; a lifted call's steps keep theirs the same way. Only a waiting
call of a tool declared `yields` (protocol 92; `lift` before) yields: any
other tool's is `call_not_yieldable`, and one answered, lifted or out of time already is
`no_pending_call`.

Protocol version 129 has a steer yield such a call, and 131 one that
runs too: a call of a tool declared `yields` still waiting for its
answer, running (131) or with a step waiting on a gate (129), has its
client asked to yield it. Before, a steer left a running script alone
until its `yield_time_ms`, and lifted one whose step waited on a gate
with the bare `{"handle","background":true,
"steered":true,"waits_for":"answer"}`, which told the model nothing of
what the script had done, so it learned which of a script's sends had
gone only from a later `wait`. The daemon writes `yield_asked`
`{call_id}`, once a call, for its client to yield it with `yield_call`
and its output so far, as a time-slice yield does, and the turn waits for
that, live or parked (a steer resumes a turn parked on such a call to
ask), as for the call's answer. Codex's code mode does the same: the
person's input arriving mid-turn cancels the turn's `preempt` token, and a
running cell watching it yields early with the ordinary yield result
(checked 2026-12-12: `core/src/session/turn.rs` `watch_user_input`,
`code-mode/src/grpc_session/operations.rs` `watch_yield`). A step waiting
on a gate keeps its place there, as a lifted call's does. A call of any
other tool, with no output of its own to yield, is lifted as before while
a step of it waits on a gate, and otherwise answered first. The daemon
asks over the event stream its client already reads (`call_lifted`,
`lifted_ended`) rather than through a step's own `approve_step` reply,
which must stay open for the verdict; a client that never yields leaves
the call to yield on its own time, as Codex's older code-mode hosts do.
Protocol version 134 has `tool_calls` list such a call with
`"yield_asked":true` until it yields, so a client that read the ask and
lost its connection before yielding, and so follows on from past it,
still yields the call it takes again, and the daemon asks no second time.
Protocol version 139 has only a person's steer ask: one with no `from`
and no `origin` (a named `person` or not), or one a client sent in the
person's place with `as_person: true`, as Sonny sends its automations'
fires (schema 131 keeps it with the message). Codex cancels that token
only for the person's input: `has_user_input` in
`core/src/session/input_queue.rs` counts `TurnInput::UserInput` alone,
its scheduled heartbeat among them, so another agent's mail, an injected
item or a tool's output never has a running cell yield (checked
2026-12-15; Codex's test
`steers_yield_exec_and_wait_without_stopping_the_cell`). Here another
agent's message and a client's note (Sonny's lookout, its commons) join
the turn as before, but the script runs on to its end or its own
`yield_time_ms`, and the turn takes the message after. The same holds
for a `wait` whose handles are all calls that yielded, as Codex's `wait`
on a running cell yields only to the person's input: anyone else's steer
leaves it parked. A `wait` on anything else still ends on any steer, as
Codex's `wait_agent` and `sleep` end on any new input, mail included.
Given no `timeout_ms`, such a `wait` returns after 10 s, what is still
running reported pending, as Codex's `wait` on a running cell takes
`DEFAULT_WAIT_YIELD_TIME_MS` (10,000) when the model gives no
`yield_time_ms` (`code-mode-protocol/src/runtime.rs`, checked
2026-12-16): the model sees what queued meanwhile, others' messages
among them, and waits again to keep waiting. Before, it waited up to a
day, and the agent's lead's messages queued behind it. A `wait` on
anything else keeps no time unless given one.

Protocol version 85 also gives `wait` `terminate: true`: each handle,
every one a `proc:N` (a `BOT/N` is `invalid_handle`), is stopped first as
`write_stdin` with `kill` stops it, and the wait returns how each ended, as
Codex's `wait` takes `terminate`.

Protocol version 22 lets a declared tool take free-form text, as
`apply_patch` does: a tool declared with `grammar`, a Lark grammar its
input follows, is declared on OpenAI's own API (a key or the ChatGPT plan)
as a custom tool whose call is the text itself, and elsewhere, other
Responses endpoints among them, as a function of that text: Grok on Bedrock
refuses custom tools. So its `parameters`
must take `input` as a required string (`invalid_declare` otherwise).
Either way the call's `arguments` are `{"input": TEXT}` and its answer is
the provider's custom tool output where it has one. The grammar counts
toward the 64 KiB. A client's code-running tool is one.

Protocol version 24 makes `delivery` a required `submit` field
(`invalid_delivery` names the four), since the daemon has no opinion of
its own on what a busy bot does with a message.
It adds `item` to `text_delta` and `thinking_delta`, so a
client draws each message a call streams apart, as it is kept (see
`follow` above). It also reports an unset `cache_ttl` in `inspect`'s
`settings` as `null` rather than `"5m"`, so a client tells a lifetime
nobody set from five minutes someone chose.
It also lets the client answering a call put each step of it to the
bot's gates, as Codex approves each nested call of a code-mode
script rather than the script. A tool declared with `"steps": true` (only
with `answered_by`; `invalid_declare` otherwise) is never gated as a
whole: its call starts at once, and the gates that name the tool judge its
steps instead. The client asks with
`{"op":"approve_step","bot","turn","call_id","step","name","arguments"}`:
`step` its own id for the step within the call (1 to 128 of `A-Z a-z 0-9
. _ -`, never reused for the call), `name` the step's tool (1 to 512 bytes,
no control characters), and
`arguments` an object of at most 768 KiB as JSON, what an answered call's
arguments take, so it is listed and asked about within a 1 MiB line
(`invalid_step`, `step_arguments_limit`). The call must be the bot's and still waiting for
its answer (`turn_not_found`, `stale_turn`, `no_pending_call`,
`call_already_answered`), of a tool that takes steps (`invalid_step`).
Under no gate the reply comes at once:
`{call_id: CALL/STEP, decision: "allow", approvals: []}`. Otherwise the
step is announced in its own `approval_requested`, listed, served and
answered exactly as a gated call is, under the call id `CALL/STEP`, with
`step_of` naming its call, `node` 0 (a step has no item of its own) and
its arguments whole. The reply waits for the decision, holding no task or
timer, only the step's lapse in the daemon's one schedule:
`{call_id, decision, approvals}`, with the deny's `reason`, and
`expired` when a gate lapsed without a verdict, which denies the step
(`not reviewed: no verdict`) and nothing more: the turn never waits on a
step. Each decided step is recorded in a `step_decided` event with
`call_id`, `step_of`, `name`, `arguments` (previewed as `tool_started`
previews a call's), `decision`, `reason` and `approvals`, and `denied`
when its gates refused it, which a judge of a later call sees among the
turn's refused calls; it counts toward the bot's denial counts as a call
does. A step its gates allowed is among the turn's calls a judge of a
later call sees, as running until its client reports how it ended:
`{"op":"step_result","bot","turn","call_id","step","failed"}` records
`step_completed` (`call_id`, `step_of`, and `failed` when it did; a
daemon step's carries `metrics` as its call's `tool_completed` would), so the
step counts as done; told twice it keeps the first, and a step no gate
allowed is `no_allowed_step`. While any step of a
call waits, the call's time stops: it cannot run out, its parked turn has
no deadline, and once the last step is decided it gets back what was left.
A step lives only as long as the request waiting on it: asking for one
already waiting is `step_waiting`; a client that closes its session takes
its waiting steps with it (`step_decided` with `its client stopped
waiting`), an answer to the call ends them, and so does the turn's end for a
call that ends with it: the waiting request is answered as a denial is,
`decision` `deny` with the `reason` its `step_decided` gives (`the call was
answered first`, `the call was stopped`, `its turn ended`) and no `denied`,
since no gate refused it (protocol 105; before, `no_pending_step`), and a
restart drops them all. Schema 63 adds the steps' and paused calls' columns. Protocol 24
also adds `history_search`, the history tool's query for clients (see
`history_nodes` above).

Protocol version 29 lets `inherit` be a count of generations as well as
`true` or `false`: a tool declared with `"inherit": 2` goes to the bots
its bot creates with `"inherit": 1`, to theirs with `false`, and no
further, as a packet's hop count runs down. `false` is no generation and
`true`, still the default and still left out, every one. A fork is a copy,
not a generation, and keeps the count its source has. A client bounding
how deep its agents delegate gives its tool for starting them that count,
so each bot's tools are right from its first turn.

Protocol version 77 stores a list of declared tools once, by its content,
and lets a client name it instead of sending it. The daemon keeps each
distinct list under its digest (SHA-256 of the list's bytes as the daemon
writes them, 64 lowercase hex digits), and a bot's row holds the digest:
every bot, fork and bot made by another that has the same tools refers to
one row, and the daemon parses each list once however many bots or turns
hold it. `inspect` reports `declared_digest` beside `declared`, and `bots`
lists `declared_digest` alone. `create` and `configure` take that digest
as `declare` in place of the list: a known one declares the same tools
and sends a few bytes, so configuring a fleet whose tools have not changed
writes nothing, and an unknown one is `tool_list_unknown`, after which the
client sends the list once. A list no bot holds any longer is let go. A
`configure` kept for a turn's end keeps the tools themselves, and a
creation's record keeps the digest of what it declared (`""` for none), so
a resend compares equal whether it sends the list or its digest. Nothing a
bot does changes meaning: the limits stay 32 tools and 64 KiB a bot, a bot
made by another still takes its creator's tools a generation fewer (that
list stored once too), and a fork keeps its source's. Schema 101 moves
every bot's list into `tool_lists` and rewrites creation records' lists as
digests.

Protocol version 78 lets the daemon run a step itself, for a script whose
host would otherwise run the bot's own tools on its behalf:
`{"op":"run_step","bot","turn","call_id","step","name","arguments"}`,
beside `approve_step`, with the same `step` and `arguments` rules and the
same call checks. `name` is one of the daemon's tools that may run as a
step: `shell`, `write_stdin`, `read` (of a file, or of a command's
kept output by its `TURN/CALL/STREAM` reference, paged in lines as the
model's own read pages it; not a recorded result), `write`, `edit`, `apply_patch`, `web_fetch`, and `echo`.
Since protocol 86 every daemon tool is a step but those Codex keeps out of
its scripts, each refused `invalid_step` with its class: `wait`, the script
tool's second half; `history`, a history reader; and `web_search`, which its
provider runs inside the model call. Since protocol 108 the agent tools,
`send_message`, `list_agents`, `pause_agents`, `spawn_agent` and
`close_agent`, are steps too, as Codex's are with
`multi_agent_tools_in_code_mode`: each is the request its direct call
makes, as the calling bot and from its turn (a message's sender is
`{bot, turn}`), keyed by the step's id `CALL/STEP` where the call names no
`request_id`. It must be
one the bot may call (`tool_not_available`, as `web_fetch` is for a bot its
sandbox keeps off the network); the call's tool must take steps, and the
bot must have a workspace. A command, and a confined change to files
(whose sandbox helper runs as a process), starts only with a process slot
in hand; a read or a fetch takes none. A change to files (`write`,
`edit`, `apply_patch`) runs to its end once begun, whatever stops its step:
cut off, a file could be left half written; until its sandbox is ready,
nothing of it has begun and a stop ends it. Its asker is told
`step_stopped`, and its `step_completed` records how it really ended.
A `shell` step with `background`, `detach` or `tty`, and a `write_stdin`
step, run as their direct calls: the command is the bot's, on a `proc:N`
handle that outlives the script, listed, stopped, waited on and told as a
turn's. A background step answers at once with its handle; a detached one
with its handle and `pid`; a terminal one with what it wrote within
`yield_time_ms` and, while it runs, its handle; `write_stdin` with what
the terminal wrote within its yield (at most 30 s), or the kill's answer.
A detached command or a terminal holds one of the daemon's lasting slots
(`lasting_limit`) as a direct call's does, and neither it nor
`write_stdin` takes a process slot or a place in the steps' line. A stop
of the step drops its wait for output: what was typed stays typed, and the
terminal runs on. A `write_stdin` step that only reads, for longer than the
bot's `approval_hold_ms`, parks after that hold as a turn's poll does: its
task goes, and a waiter on the handles' schedule answers it when the
terminal ends or the poll's time runs out, with what the terminal wrote
meanwhile; a stop lets the waiter go. A
picture a `read` step finds is answered with its line and the picture in
`parts`, as `tool_result` takes them; one past what a reply's 1 MiB holds
is kept whole as the step's output `picture-N` (its base64, read with
`artifact`), never encoded again, and its line names it. The step is decided exactly as the same call from
the model would be, by one planner every caller shares: the bot's rules
(`command_forbidden`), `approval_policy`, the gates that name the step's
own tool, its sandbox and the way out of it. A declared tool with
`"gate_daemon_steps": true` has its own gates judge its daemon steps as
well. A gated step is announced, listed and answered as an `approve_step`
one is, with `daemon: true` in its listing. A call takes its bot's rules,
workspace, model and effort once, at its first step, and every later step
of the call is decided and run against them.

The reply waits until the step has ended and its end is committed:
`{call_id: CALL/STEP, output, failed, parts?}`, `output` being what the model
would have read from the same call, or for a refused step
`{call_id, decision: "deny", output, failed: true}` with the refusal's
`error` and `detail` in `output` (and a gate's `reason`). A step's name is
one step for its call's life: asked again, it is `step_exists`. A step is
refused `call_already_answered` once its call's answer is held for its
running turn, before anything stores it; a call that ends unanswered with
its turn takes its steps' kept outputs with it, as an answered one does. Every
daemon step writes `step_decided` (`daemon: true`) and, once it ran,
`step_completed` with `daemon`, `ms`, and `failed` and `error` when they
apply, and its own audit row. Output past the preview is an artifact under
`CALL/STEP`, read with `artifact` while the call waits, and dropped when the
call ends.

A call may have several steps in flight, each by its own name, so a
script's independent commands run at the same time; its client orders
the steps that depend on one another by awaiting the earlier one's
answer. A bot's steps in flight, across its calls, are at most one
round's width (4, or half the process budget, at least one), as a round
of its calls runs at most that many at once: the rest wait their turn,
first come first served. A step waits for that, for its decision, and
then, when it takes a process slot, for its place, in daemon-wide lines,
first come first served, holding its request and no task or timer. One that takes none (`echo`, `read`,
`web_fetch`, an unconfined change to files, a background, detached or
terminal command, `write_stdin`) starts once allowed, never
behind a command waiting for a slot. At most 64 steps' store jobs are under way at once, so a fleet's
steps share the store with other bots' turns rather than fill its queue.
A step that needs a process slot takes one from the semaphore the
turns' commands share before its task exists; while none is free, one
waiter for the whole line stands in that semaphore's fair line, and a
command also waits for the load gate. A step stopped in line is passed
over where it stands, so a bulk stop costs one pass. Refused at once: while the daemon is held (`daemon_paused`,
`daemon_draining`), a step whose name is in flight already
(`step_in_flight`), and the line past 65,536 steps or 64 MiB (`step_line_full`).
A reply its session has no room for waits in the coordinator, its bytes
counted. A step is stopped, and answered `step_stopped` with why, when its
call is answered, runs out of time or is interrupted with its turn, when a
lifted call's handle stops (a lifted call keeps its steps past its turn),
and when the daemon is paused or stops (until protocol 132, also when the
session that asked closed). `stats` reports `steps`: `in_flight`, `waiting`, `asked`, `in_line`, `commands`,
`bytes`, `ran`, `refused` (`waiting` waits for its bot's turn, `asked` for its decision, `in_line` for its place). Schema 102 adds `steps`, a row per daemon step
until its call ends; a step the daemon was running when it stopped is
closed at the next open as `tool_outcome_unknown`. A bot's own socket may
not ask for steps.

Protocol version 132 binds a daemon step's life to its call, not to the
session that asked for it, as a workflow engine keeps an activity's result
for whichever worker replays the workflow. When that session closes (its
tool host restarted or gave way to another build), its steps run on, in
line, on a gate or running, for as long as their calls wait, and are told
to no one. `{"op":"rejoin_step","bot","turn","call_id","step"}` takes one
up again: still in flight, it is the new session's, answered once it ends,
and a session still waiting on it is answered `step_rejoined` (a host's
request connection can outlive its event connection); ended, it is
answered at once with `{"call_id","output","failed"}`, its output as its
call keeps it, a command's stream kept apart null and named
(`STREAM_artifact` or `STREAM_file`) as its script's reply had it.
`step_not_started` says the daemon never
started that step, as for one sent as the daemon stopped, so the client may
run it now; `tool_outcome_unknown` says it started and its end was lost, as
for one a crashed daemon was running. It is admitted as
`run_step` is (`step_in_flight` while a step of that name and another
bot is in flight), but never waits for its bot's turn: it runs nothing. A foreground command step the daemon's stop ends now ends as a
direct call's does, with what it wrote and `daemon_shutdown`, so a script
run again after the daemon restarted reads the command's output so far.

Protocol version 81 lets a client keep tools for its scripts. A bot's
setting `steps_only` lists tools left out of what its model is shown and
callable only as steps of a script: each by name, the daemon's or one its
client declared, and `"*"` for the daemon's shell and file tools: `shell`,
`echo`, `read`, `write`, `edit`, `apply_patch`, `web_fetch` and
`write_stdin` (until protocol 108, every tool that ran as a step, which
those were). The agent tools, steps since protocol 108, stay shown under
`"*"`, as Codex keeps its multi-agent tools direct when its code mode
reaches them. `"*"` hides nothing while the bot has no declared tool that
takes steps (`"steps": true`). A direct call of a hidden tool is
`tool_not_available`, with no one asked, and a step of it runs as before.
A bot made by another takes its creator's `steps_only` unless its client
sets one, a fork keeps its source's, and an empty list hides nothing. A
change applies from the bot's next turn and gives it its own prompt cache.
A bot whose `read` is hidden writes no stubs of its tool results, since
its model could not read them back. `{"op":"tools"}` answers the daemon's
tools as a model is shown them, each with `step`, whether a script can run
it as a daemon step: `{"tools":[{"name","description","parameters",
"grammar"?,"step"}]}`. The settings change no stored shape; no schema
change.

Protocol version 113 lets a companion name the daemon's variables it
keeps: `companions`' `add` takes `env_vars`, a list of names, as Codex's
`env_vars` for an MCP server. One that names any (an empty list too) is
started with only those of the daemon's variables and Codex's
`DEFAULT_ENV_VARS` (`HOME`, `LOGNAME`, `PATH`, `SHELL`, `USER`,
`__CF_USER_TEXT_ENCODING`, `LANG`, `LC_ALL`, `TERM`, `TMPDIR`, `TZ`),
each the daemon has, then `AGENT_*` and its `env` over them; one without
gets the daemon's whole environment, as before. Listings show
`env_vars`, null when absent. Schema 119 keeps it in the companion's
stored spec, which 118 refuses; nothing stored changes, and
`release/store_down.py` takes it back by dropping each `env_vars`.

Protocol version 112 keeps a script's steps in its bot's history, beside
the call they are steps of, and makes `history` and `wait` steps, so a
script reaches every daemon tool a direct call does but `web_search`,
which its provider runs inside the model call. Each step allowed to run
is kept: its call id `CALL/STEP`, tool and arguments as its decision read
them, and what came of it, `output` and `failed`. A client's step
(`approve_step`) is kept as it is decided, in the same commit, and its
output as its client tells it with `step_result`'s optional `output` (up
to the bytes an answered call's arguments take, else
`step_output_limit`). A daemon step (`run_step`) is held by the store's
writer from its start, with its output as its script read it, and
written with its call's end, in the commit that ends the call: one write
for all of them, where keeping each as it ended would add one to every
step's commit. Past 32 MiB held, the ended ones are written at once, and
a store that closes writes them first; a daemon that stops without
closing its store loses the steps of calls still running, whose rows in
the audit trail and events stay. `stats` reports `steps.held`, the ended
steps held and their bytes. Kept steps are outside the node chain: the model never reads
them, and compaction, elision, forks and token counts are as before. An
entry of `history_items` whose item answers a call that ran kept steps
names those calls in `stepped`, one keyed look per answer, none for an
item that answers no call; `tool_completed` carries `stepped: true` for
such a call, the same look in the commit that answers it, and
`lifted_ended` for one whose script yielded, whose steps are
linked to the node that answered its handle and named there once its wait
ends. A switch to the other family's items copies the link with the node,
and kept steps stay while any node names them.
`{"op":"step_calls","bot","node"|"turn","call_id","names"?,"after"?,"limit"?}`
reads them, in the order they were allowed, as an observer reads history:
with `node`, one in the bot's history (else `item_not_in_bot_history`);
with `turn`, one of the bot's turns, running or not (else
`turn_not_found`), where a call still running has only its client steps
and any written early; one of the two (else `invalid_step_calls`). `names`
keeps only steps of those tools. A page holds up to `limit` (default 200,
at most 1,000) steps and 768 KiB: `{"steps":[{"id","call_id","name",
"arguments","output"?,"failed"?}],"next_after"}`, `next_after` passed as
`after` reading the next. From protocol 135,
`{"op":"step_calls","bot","calls":[{"node","call_id"}],"names"?,"limit"?}`
reads the first page of each of up to 400 calls kept in the history at
once (alone, without `node`, `turn`, `call_id` or `after`, else
`invalid_step_calls`), so a client drawing a page whose scripts ran
steps reads them in one request rather than one a call:
`{"calls":[{"node","call_id","steps","next_after"}]}` in the order asked,
the pages together within one page's 768 KiB, counted as sent (escaped,
with each call's envelope). A call with steps the
bound leaves no room for has none there and `next_after` 0, read on from
its first. A `history` step reads as the bot reads with
its direct call, in whole pages of 64 KiB, since its script and not its
model's context reads them. A `wait` step checks its handles as the
direct call does (a message's turn never the step's own, a command one
its bot started, `terminate` only commands, each stopped first), then
parks as a terminal poll's step does: no task or timer until its handles
resolve, its `timeout_ms` runs out (what is left reported pending, good
for another wait) or its call ends, which stops it. Its output is the
direct call's `{"results","pending"}`; a background command's end a step
collected is not told to its bot later, as one a direct wait collected is
not. Kept
steps go with the node that answered their call: a fork whose history
holds it keeps them when the bot that ran them is deleted. Schema 118 adds `step_calls` and `stepped_calls`
(which node answered a call that ran steps);
`release/store_down.py` takes it back, dropping them.

### Relations

Protocol version 118 lets a client say what one entry of a bot's history
says about another, as Matrix relates one event to another: this message
answers that call, this reaction is on that reply. A relation is a
`kind` (1 to 128 of `A-Z a-z 0-9 . _ -`), a `target` (`{"node","call_id"?}`,
an entry of the bot's history and maybe one call or step within it) and a
`body` (any JSON, up to 2,048 bytes). The daemon reads no meaning into the
kind or the body; they are the client's. A relation happens `at` a node
of the history, written one of three ways:

- `submit` with `relates_to: {"kind","target","body"?}`: the message's
  relation, which needs a target the bot's history holds (else
  `item_not_in_bot_history`). It happens at the node the message becomes
  when a turn takes it in (as its turn's prompt, a steer, or an attached
  message), not before: a message still in line relates nothing yet.
  Retrying the submit with a different `relates_to` is
  `idempotency_conflict` with `field: "relates_to"`. From protocol 121 the
  message's own `relates_to`, as `submit` was given it, comes back with it:
  in its `queued`, `attached`, `accepted` and `steered` events and in its
  `messages` row. So a client reading the line sees what a message in it
  will relate once a turn takes it, such as an answer still unread.
- `tool_result` or `step_result` with `relates_to`: what the call (or
  step) says, at the node of the model's call it answers (a command's call
  of a declared tool, at the call that launched the command). With no
  `target` it is about that call itself, or the step `CALL/STEP`. A call
  answered with `error`, or a step that `failed`, relates nothing
  (`invalid_relation`).
- `{"op":"relate","bot","at","request_id","kind","target","body"?}`: for a
  client that annotates the history on its own, as a reaction to a reply
  or a backfill, at `at`, a node already in the bot's history. `request_id` makes it once: the same again replies the
  first, anything else under it is `idempotency_conflict` with the first's
  `relation` id. Replies `{"relation"}`.

A relation reads as `{"id","kind","node","call_id"?,"at","body"?,"by"?,
"written_ms"}`, where `by` names who wrote the entry at `at`, as `submit`
named the sender (`{"person"}`, `{"origin"}`, `{"from":{"bot","turn"}}`),
or the bot's own turn for its own items and results; none for the
daemon's own person. Each is told on the bot's stream as a `related`
event as it happens. A bad kind, body, target or `call_id` is
`invalid_relation`.

A bot sees a relation when its history holds the relation's `at`: a fork
sees what its source had related when it forked and nothing its source
relates after, even at nodes the two share, and none of its sibling
forks' relations; a switch's copies of an entry carry the
relations of the entry they copy, both ways. Each `history_items` entry
carries the relations it is the target of, oldest first, in `relations`,
read for the whole page in one statement; past 64 it says
`relations_more: true`. Each step of `step_calls` carries those about it,
up to 64. `{"op":"relations","bot","kinds","nodes"?,"before"?,"limit"?}`
lists the relations of `kinds` (1 to 16) the bot's history holds, newest
first, up to `limit` (default 64, at most 256, else
`invalid_relation_page`) looked at: `{"relations","next_before"}`,
`next_before` passed as `before` reading the next. With `nodes` (1 to 400,
protocol version 135, where 119 to 134 took one `node`) it lists only those about
those entries, each with `node` naming the entry asked for as its
`history_items` entry would carry it, so a client reads the rest of
every entry of a page that says `relations_more` in one read, without
reading the whole history. An entry asked for twice is listed once, and
such a page stops between relations at half a response (512 KiB), its
`next_before` reading on.
From protocol 122 `bot` may be a GLOB pattern, as `messages` takes one:
the page then lists the relations of `kinds` every bot it names holds,
each with the `bot` that holds it, so a relation a fork reads from its
source comes once for each. Such a page reads the store's relations
newest first, looks at up to `limit` of the named bots' (here at most
1024) and holds as many as fit in half a response, at least one. It
goes past at most 16,384 relations of bots the pattern leaves out, so a
page may list none and still give `next_before`, which goes on.
`nodes` names one bot's entries, so it takes no pattern
(`invalid_relation_page`). Schema 124 adds `relations` and `forks` (which bots a
fork reads relations of, and the last relation of each it reads, filled
at migration from the `forked` events kept). `release/store_down.py` takes it back, writing both to
`STORE.relations.jsonl` beside the store, which the next migration up reads
again, keeping those whose entries are still there.

From protocol 123 a relation may raise or lower a flag on the entry it is
about, as an IMAP client sets and clears a message's keywords: `"raise":
NAME` or `"lower": NAME` beside its `kind` (a name as a kind is, one of
the two, else `invalid_relation`), on `submit`'s `relates_to`, a result's,
or `relate`. It takes effect where the relation does: at once for a
result's or a `relate`, and for a message's once a turn takes it in. The
daemon keeps each bot's flags raised now, by entry (a switch's copies of
an entry are one entry), and a relation reads with its `raise` or `lower`.
`{"op":"flagged","bot","flag","after"?,"limit"?}` lists the entries flag
`flag` is raised on in the histories of the bots `bot` names (a name or a
GLOB pattern), in the order they were raised, each `{"bot","node",
"call_id"?,"relation"}` with the relation that raised it, up to `limit`
(default 256, at most 1024, else `invalid_flag_page`) and as many as fit
in half a response: `{"flagged","next_after"}`, `next_after` passed as
`after` reading the next. What it reads grows with what is flagged now,
not with what was ever related. A fork holds the flags its source's
history raised up to where it forks: its source's own when made at its
head, else raised and lowered again by the relations its history holds,
in the order they were raised and lowered (a message's relation when a
turn takes it in). The daemon reads no meaning into a flag. Schema 126
adds a relation's `flag`, `raised` and `applied` (that order), and `flags`;
`release/store_down.py` takes it back, writing which flag each relation
raised or lowered to `STORE.flags.jsonl` beside the store, which the next
migration up puts back, raising each bot's flags again from them.

Protocol version 109 lets a sandboxed command call one of its bot's
declared tools, as `sonny mcp exec` runs a script as the agent's own
`exec`. A command the daemon runs confined in the foreground of a call (a
model's `shell` call, or a script's `shell` step) gets connections into
the daemon bound to that call or step: the broker descriptor
(`AGENT_SOCKET_FD`, on macOS too) answers each byte with a session the
daemon opened for the command, as Flatpak's portals know a caller from
its connection rather than from anything it says. On such a session, and
only while the command holds the foreground,
`{"op":"call","tool","arguments"}` makes the call `PARENT/cN` under the
launching call or step: decided as the same call from the model would be
(its arguments checked, its rules and its bot's `never` applied; one its
gates would hold as a whole is refused `call_gated`, since nothing waits
on a person for a command), recorded in the audit trail as a step `cN` of
the launching call, announced with `tool_started` naming `parent`, listed
by `tool_calls` with `parent`, and taken and answered by its client as any
of its calls. Its steps are its client's own (`approve_step`, `step_result`):
`run_step` on it, or `approve_step` of one of the bot's own tools, is
refused `invalid_step`, so it never waits on a process slot its command
holds; `yield_call` is `call_not_yieldable`. Before answering, the client
may send lines, `{"op":"call_output","bot","turn","call_id","text"}`, each
answered once the command's session took it as a `call_output` event, so a
command that reads slowly holds its client back by no more than its
session's output room. One line of a call is on its way at a time: one
sent before the line ahead of it was answered is refused
`call_output_pending`. The answer, `{"output","failed"}`, comes after every
line; the model never reads it, and a finished call ends with
`tool_completed` naming `parent`. Refused at once, never queued: `no_call`
on any other session or once the command left the foreground. When the
command leaves the foreground (it moves to the background at its
`timeout_ms`, ends, or is stopped) or its session closes, what its call
still waits on ends: a step waiting on a gate is denied ("its command left
the foreground"), the call's client is told with `tool_completed` carrying
`error` (`command_left_foreground` or `caller_gone`) to stop, the command
is answered that error, and the call's row in the trail ends `interrupted`
once taken, `denied` before. A call its client leaves unanswered past its
time (the declared tool's `expire_ms`, its clock stopped while a step
waits on a gate) ends the same way as `tool_unserved`. A step its client
already ran keeps its own row; one whose end never comes stays `unknown`.
A bot's own socket may not send `call_output`. Schema 117 adds `answers.parent` and `answers.audit`;
`release/store_down.py` takes it back, dropping commands' calls.

Protocol version 83 says who holds a call a turn parked on, and since when.
A verdict park's `waiting_on` (its `turn_waiting` event, the turn's view and
its bot's row) adds `holder` and `since_ms`: `reviewer` while every gate
still open on the call is served by a session (`serve_approvals`) and none
was handed to a person, from the call's announcement; `person` once a
gate's holder hands it over with `ask`, from that first ask of a gate
still open, or when a gate no session serves is open, from the
announcement, since only an answer with no lease decides such a gate. These
are the audit's names for who decided a call. The holder is written as the
turn parks, from the tags served then, and an `ask`, or a verdict that
leaves the call waiting on another gate, rewrites it on the parked turn and
its bot in the commit that records it, read again from the gates still open
and the tags served as the turn parked. A tag a
session starts or stops serving after the park leaves it as it was: a
reviewer that comes back decides the call or asks, and either moves the
turn on. Schema 104 writes both for turns parked on a verdict when the
store opens, where no session serves yet.

Protocol version 115 lets a client declare its tools once for every bot
that takes them: tool sets, after Pi Durable's registry of extensions,
whose conversations store extension names "resolved against the registry
at each use". `{"op":"declare_set","set","tools","inherit"}` keeps `tools`
(a list as `declare` takes it, checked the same way and held to the same
32 tools and 64 KiB, or the digest of a list the daemon holds; a tool in
it carries no `inherit` of its own, since a set passes on whole by its
`inherit`: `invalid_declare`) under the
name `set` (1 to 64 letters, digits, `_`, `-` or `.`), replacing the set of
that name; `[]` removes it. It answers `{"set","digest","changed"}`: the
same tools and `inherit` again change nothing. No bot's row is written: a
set is stored once, in `tool_sets`, its list in `tool_lists` as any list,
so turns run right with no client attached. `{"op":"sets"}` lists every
set, `{"set","digest","tools","inherit"}`, the tools by name. A bot's own
socket may not declare a set (`not_permitted`).

A bot keeps what it chose by name: `create` and `configure` take `sets`,
the sets it follows in order, and `select`, which of its client tools it
takes: left out or `null`, every one; `{"remove": [...]}`, all but those;
`[...]`, exactly those, so a tool added later does not reach it. `select`
covers every client tool the bot would have, from its sets and its own
list. Neither is refused for what it names: a name no set or tool holds is
kept and gives nothing until one does (`invalid_choice` only for a name
that is no name, a set named twice, or `sets` and `select` together over
64 KiB, the bound of a declared list, which keeps a bot's record and
events small). The tools a bot has are, in
order, each set's tools it follows, then its own list (`declare`), a later
tool of the same name taking an earlier one's place, then `select`; that
is `declared` and `declared_digest` in `inspect` and in `bots`, which also
show `sets` and `select`, and `inspect` shows `own_digest` (its own list)
and `missing_sets`, the sets it names that are not held. A bot may so have
more than 32 tools; each set and its own list keep the limits. `create`
without `sets` takes those its creator follows, but sets declared with
`inherit: false`, and without `select` its creator's selection; a fork
keeps its source's. `inspect` gives `passes` (protocol version 119): the
client tools a bot it makes may have, by name, before that bot's own
`select`, as `create` resolves them, so a client that names some of them
for a new bot need not repeat these rules. `configure` of either (`null` clears it) answers
`changed: ["choice"]` and lets go of a shared cache, as a `declare` does.
A set's change reaches each bot that follows it at its next turn; a turn
that is running keeps the tools it was shown for every read of its bot,
its own and the store's (a call, a gated call's verdict, a script's step),
until it ends, as Pi Durable fixes a request's tools when it is
prepared. Only a change keeps them: the sets that turn was shown are
stored with the change (`turn_sets`, with the lists only they hold) and
let go as it ends, so a turn resumed after a restart, a call waiting on a
person among them, is checked as it was shown; a turn no set changed
under writes nothing.

A digest `declare` names is a list the store holds, a bot's own
(`own_digest`) or a set's, the same whether or not it is in use:
`declared_digest` of a bot that follows sets or selects names a list the
store does not keep, and is `tool_list_unknown` warm and after a restart.

On a bot's own socket a bot it makes takes its sets as they are: `create`
with `sets` is `not_permitted`. It may pass `select`, which only narrows:
an exact list must name only tools the caller may pass on, as for its own
list, or it is `not_permitted`; without `select`, or with one that only
removes, a bot made there takes, of what it would have, exactly the tools
the caller may pass on. A bot made by another inherits its maker's gates
for the tools it has, and for any its maker lacks too, such as one out of
a set for now, which a set's next change brings back held. Schema 121 adds `tool_sets` and `bots.tool_choice`;
`release/store_down.py` takes it back, each bot keeping the tools it has
then as its own list, and not what it followed or selected.

A gate may name sets: `create`, `configure` and `fork` take
`approve_sets` beside `approve`, and a gate holds calls of the tools it
names and of every tool the bot has from a set it names and follows, a
tool that joins the set later too, with no write to any bot. A gate needs
a tool or a set (`invalid_gate`); `approve_sets: []` alone, like
`approve: []`, removes a root bot's gates. Set names are kept as given and
copied to the bots it makes with the gate, whether the daemon holds the
set or the bot follows it yet: a set the bot does not follow holds
nothing. A bot's gates' set names together take at most 64 KiB
(`invalid_gate`). A tool's definition may give `description_sandboxed`,
shown to a bot whose commands run in a sandbox in place of `description`,
as the daemon's own `shell` reads differently there. Going back,
`store_down.py` gives a gate that names sets those sets' tools the bot
has, and a sandboxed bot the text it was shown as its description.

### Tool approval

A bot may be created with a gate (one no bot made, which a client
created or forked, can have all its gates replaced later with `configure`,
its source's included): `approve`, the tools whose calls wait for a
verdict; `approver`, an opaque tag naming who answers, which the daemon
stores and reports but never reads; and optionally `approve_expire_ms`.
`approve` may name no more tools than the daemon registers and a bot may
declare (`invalid_gate` otherwise); a gate's tools must be among the new
bot's own, the daemon's and those its client declared or it takes from its
creator or source
(`approve_not_in_tools`). Without them none of this runs and nothing is paid. `fork` takes the same
fields. A bot keeps every gate it descends from: a fork keeps its source's,
and a `create` or `fork` whose `created_by` names a bot adds that bot's.
Each gate is kept to the new bot's tools, and gates with the same tag merge,
keeping the shorter expiry. A bot carries at most 8 gates: a `create` or
`fork` that would give it more fails with `gate_limit` and writes nothing.
`inspect`, `bots`, `created`, and `forked` report `gates`. The design and its reasoning are in [APPROVALS.md](APPROVALS.md).

- **Announcement.** The commit that records a model response with gated
  calls also writes an `approval_requested` event for the round:
  `{"calls":[{"call_id","request","announced_ms","gates","name","node"}]}`.
  A round whose calls take more than 256 KiB is announced in several such
  events, in order, so each one pages.
- **Answer.** `{"op":"answer","bot","turn","call_id","request","tag"?,"decision":"allow"|"deny","reason"?,"unreviewed"?,"by"?,"lease"?}`
  records one gate's verdict on the call's current request; `tag` may be
  left out when the call has one gate, and `reason` goes only with a deny
  (`invalid_reason` otherwise). `unreviewed: true` marks a deny nobody
  assessed (the approver's review failed or timed out): it counts toward
  no breaker, as in Codex, and goes with a deny only
  (`invalid_unreviewed` otherwise). `lease` is for a session serving `tag`
  (below): the answer renews the lease, and one under a lease that ended
  gets `approvals_lost` and changes nothing; a lease without a `tag` is
  `invalid_lease`. An answer without one is an override, whoever serves
  the tag. The reply lists the gates still
  `pending`. Errors: `no_pending_approval` (unknown call, request, or tag),
  `approval_superseded` (an earlier request), `approval_already_answered`
  (this gate answered, or the call denied already),
  `approval_expired` (the gate's expiry has passed, even if the turn has
  not yet denied the call), `approval_tag_required`, `stale_turn`, and
  `turn_not_found`.
- **Verdicts.** A call needs an allow from every gate, and the first deny
  denies it. An allow rides the call's `tool_started` commit, which gains
  `approvals: [{tag, by, allow, waited_ms}]`. A deny is the call's result,
  `{"error":"approval_denied","detail":REASON}`, and its `tool_completed`
  carries `denied: true` and the same `approvals`, every verdict the call
  got, so an allow before the deny is kept; the turn goes on.
- **Hold, then park.** A verdict for a running turn is held by the storage
  worker, which wakes the turn's task, until the call's start, its denial,
  or a park writes it. A gated call waits live for its bot's `approval_hold_ms`
  (default 2,000; 0 parks at once), then its turn parks like `wait`: one
  commit, `turn_waiting` with `approval: true`, no task, no active slot, and
  it survives restart. A verdict for a parked turn is committed on arrival
  and resumes the turn only if it parked on that call and the call is now
  decided; a verdict for a call after a `wait` waits in the store.
- **A message lifts the wait** (protocol 64, schema 91). A steer that
  joins the turn while a call waits for its verdict, held live or parked,
  wakes the turn and lifts the call (a call its client answers only while
  a step of it waits on a gate, protocol 92, under [answered tools](#declared-tools)): one commit writes a `processes` row for it, gives
  its request `process` (an indexed column), and answers the call with
  `{"handle":"proc:N","background":true,"steered":true,"waits_for":"approval"}`,
  so the round goes on and the turn reads the message. `call_lifted`
  `{call_id, handle, waits_for}` says so. A call waiting on its verdict
  also carries `holder`, beside `waits_for` in both, as its turn's waiting
  status names it: `reviewer` while a reviewer serves its open gates,
  else `person`. Nothing is cancelled: the request
  stays listed (with `handle`, as do the steps its client asks for), served
  and answerable past its turn's end, and a restart keeps it. Its verdict
  now goes to the command. A deny or a
  lapse ends it with the result the call would have had; an allow runs the
  call then, in the background, as the bot is now, in its turn's folder
  with that turn's model, effort and environment, its command rules as its
  round was announced: a shell command as a background one, a terminal
  under its handle, any other call's result as the command's; a call that
  reads or changes its own turn (`wait`, `history`, `read` of a
  result) fails `turn_ended`. `lifted_ended` `{call_id, handle, outcome}`
  marks the end of the wait: `allowed`, with `approvals` (and `waits_for:
  "answer"` for a call its client answers, which waits on for that answer),
  or the call's end, `denied`, `expired`, `answered`, `unserved`,
  `withdrawn` or `stopped`, with `failed` and its `result` as its bot is
  told it. The end is told as a background command's is, with the first
  2,048 bytes of the call's `output` (or of an answered call's `answer`),
  and a `wait` on the handle collects it whole, the call's pictures
  (its `parts`, a name a command's result keeps for them: an output that
  names its own stays whole as `output`) among the wait's own. The agent may stop it: `write_stdin` with
  `kill: true` on the handle withdraws a request still waiting (`withdrawn`,
  never run) and kills a command it started, answering
  `{"handle","stopped":true,"ran":BOOL}`: only a request still waiting
  for its verdict is `ran: false`; a call its client answers is `ran:
  true`, as its client may have done part of it, taken or not, and its
  stopped result says the same; the same kill ends any background
  command. An allowed call can be killed from the moment its approval is
  taken: one killed while it is readied (its sandbox, a slot) never
  starts, its result `stopped` saying it did not run. Its audit row ends
  `failed` as whoever ran it said, not as its result's fields read. The expiry keeps its meaning, on the run loop's one schedule.
  Waits the agent did not start (a provider's pacing, a pause, a shutdown,
  the load gate) keep the message for later, and an `attach` never lifts.
- **Expiry.** With `approve_expire_ms`, a call still without that gate's
  verdict that long after it was announced, however long the calls before
  it ran, is denied with "not reviewed: no verdict" (`tool_completed`
  carries `expired: true`, and its `approvals` add each lapsed gate with
  `by: null` and `allow: false`), and the turn ends
  `interrupted` with `approval_expired`. When a call has several gates, a
  deny decides it only if it came before an open gate lapsed, and an allow
  on one moves the turn's wake-up to the next gate's lapse. A turn parked
  on a `wait` or on a verdict ahead of another gated call is woken when
  that call lapses, and the lapse ends it: the wait returns every result
  stored by then and the rest as pending, and a call still waiting ends
  with the rest of the round, as not run.
  No call starts, gated or not, once a later call of its round lapsed.
- **Rounds.** A verdict is for the round as planned. When a call fails (an
  error result, a denial, or a command that did not succeed, as the tool
  reports it rather than as its output reads), every gated
  call of the round still to run is announced again in that call's
  finishing commit, with the next `request` and `failed` naming the call.
  Their earlier verdicts are dropped, and answers to the old request get
  `approval_superseded`. Not when one of them lapsed while the failing
  call ran: a new request would restart its clock, so the round keeps its
  requests and the lapse ends the turn at the next call.
- **Listing.** `{"op":"approvals","bot"?,"tag"?,"after"?,"through"?,"limit"?}` lists
  calls still waiting on a gate in announcement order, each naming only its
  unanswered gates, with `expires_ms` and `arguments`: the call's top-level
  fields, each cut to 2,048 characters on its own, so a long `content`
  hides no `path`. A string keeps its text; a longer other value becomes
  its JSON text so far. `arguments_cut` names the fields cut short and
  `arguments_omitted` counts those left out (past 8, repeated, or with a
  name over 128 bytes); `arguments` is null when they are not a JSON
  object, which no tool accepts. The previews are taken once, when the
  call is planned, so a listing reads no item. One bot's listing reads
  only its running turn's calls and, through a partial index, those a
  message lifted (above), and one tag's only the calls still
  waiting on that tag, through an index of each call's tags: written with
  its announcement, and a tag taken out when its answer is stored (every
  tag, for a deny). An answer the storage worker still holds skips the
  call's entry without reading its row. A page reads at most 1,024 calls
  or index entries, skipped ones included, so a page can come back short
  or empty with `next_after` set. A page holds at most `limit` (1 to 256, default 64) calls and
  256 KiB, or the one call when it alone is larger (bounded by the 64 KiB
  call id and the previews, well inside a 1 MiB line); `next_after` continues
  it, and `through` ends it at a position. Positions are never reused, and a call announced again takes a new
  one at the end, so a listing that pages on finds it. `stats` reports `approval_requests`, the calls
  announced and not yet started or denied: a count the storage worker
  keeps at each announcement, start, denial, and turn end, as it does
  `queued_turns`, so `stats` reads no approval row. Each listed call also
  carries `denials`, the bot's counts under each of its open gates (next).
- **Denial counts.** The daemon counts, per bot and gate tag, the denials
  that tag gave in the turn that gave the last one: `in_row`, ended when a
  call every gate allowed starts, and which of the turn's last 50 decided
  calls were denied, Codex's breaker window. A denial in a
  new turn starts both from none, so the breaker that ends one turn does
  not refuse the next. They are
  written in the commit that records the denial; an allowed start writes
  only while a denial is still in the window, and the count is dropped
  once none is, so a bot never denied writes nothing. A lapsed gate's
  denial, and an `unreviewed` one, are not counted: nobody judged the call.
  `inspect` reports `denials: {tag: {in_row, window, turn}}` while one is
  counted, `window` the last 50 decided calls as bits, newest lowest, set
  for a denial; a listed or served call carries `{tag: {in_row, recent}}`,
  `recent` the denials in that window, as seen from its own turn, so an
  approver that restarts or takes over counts on where the last one left
  off. Schema 54 turned a stored count of N a turn into N denials as the
  window's newest calls, since their order was never kept.
- **Serving a tag.** `{"op":"serve_approvals","tag","lease_ms","limit"?}`
  hands the session the tag. The reply is the first page of the calls
  waiting on it, as `approvals {tag}` lists them, with the `lease` number,
  `lease_ms`, and `through`, the newest position when serving began; the
  session pages the rest with `approvals {tag, after, through}`. From then
  on it receives, for each round announced for the tag, the
  `approval_requested` event's envelope with `tag`, `lease`, and
  `durable: false`, whose `data.calls` are only the calls waiting on the
  tag, each as a listing shows it, and `failed` when the round is
  announced again. A round whose calls take more than 256 KiB comes in
  several such messages, numbered by `data.part` of `data.parts`, so the
  holder knows when it has the whole round. The listing and the start of delivery are read in
  one storage job, so a call waiting on the tag is on a page or arrives
  after, not both; a listed call announced again takes a new position past
  `through` and arrives pushed. One session holds a tag: another gets
  `approvals_served` (also for duplicate registration on the same session)
  while the holder's session is open and its lease
  runs or its serve reply is not out yet. The holder keeps it with `{"op":"renew_approvals","tag","lease"}`
  or an answer under the lease, each at least every `lease_ms` (100 to
  600,000), counted from when its serve reply is queued. A renewal on the
  main socket is answered as it is read, ahead of the session's requests
  still queued for the service loop, since it touches no storage; pushes follow
  the reply, so neither the rest of a storage group nor a burst of pushes
  uses up the lease or the reply's room. An accepted leased answer holds
  the tag through storage and reply backpressure, restarting the period
  when its reply is queued, including an error. A holder whose lease ran
  out keeps the tag until any session next serves a tag, which ends the lease (and
  another may take the tag over under a new one), or until it renews or
  answers, which is refused; either way it is sent
  `{"event":"approvals_lost","tag","lease"}`, and pushes stop. A closed
  session frees its tags at once. A `limit` outside 1 to 256 is refused
  before any lease is made. Lease numbers change at
  every takeover, start from a random point each run, and stay below
  2^53; a lease holds only on its own session.
  `stats` lists the served tags in `approvers`. The stream is for the
  holder alone: bot followers get the compact event. Pushes to a holder
  wait in order for room in its output, so a group commit's burst does not
  drop a holder that is reading; one with 128 pushes waiting has stopped
  reading and is closed, like a lagging follower. A lease that ends drops
  the pushes still waiting for it, one already waiting for room in the
  output included, and sends only `approvals_lost`. Each round is held
  once, however many tags
  its calls wait on, and a tag's messages are built only when a session
  serves it.
- Interrupting a turn cancels its gated calls like any planned call.
  Anything that reaches the socket can answer, a bot's own shell included:
  this is oversight, not containment.

The CLI turns a mode into a gate. `run --new --approval manual`, or
`AGENT_APPROVAL=manual`, gates every tool of the new bot but `history`,
`wait`, `echo` and `web_search`, tagged `manual`; `--approve LIST` picks the
tools instead, and `fork` takes both. `full`, the default, gates nothing.
`auto` gates the same tools but `read`, tagged `auto`, with a 195 s
expiry (the approver's 90 s to read the evidence and 90 s to judge it,
plus margin), and refuses with
`approver_not_serving`, before any bot is made, when no session serves
`auto`: the CLI decides nothing. The approver is a client of its own,
Sonny's reviewer, `sonny reviewer [--tag TAG] [--model PROVIDER/MODEL]
[--effort LEVEL] [--note FILE]`, which Sonny keeps as the daemon's
companion: it serves a tag and has a model decide every call waiting on it,
printing one JSON line per round ([sonny/REVIEWER.md](../sonny/REVIEWER.md)). `agent approvals [--bot NAME] [--tag TAG]` lists pending
calls, `agent answer --bot NAME --turn N --call ID --request R allow|deny
[--tag T] [--reason TEXT]` decides one and refuses to run inside a bot's
tool shell, and `run --pretty` prints each pending call with the commands
that allow or deny it.

### Audit trail

Protocol version 57 (schema 87) keeps a trail of what every agent did: one
append-only `audit` table, with a row for each tool call that starts or is
denied, and a row for each step a client puts to the daemon (an MCP call
inside a script, a browser or desktop command). The daemon records what it
sees and only that; nothing is guessed. A row holds:

| Field | What it is |
|---|---|
| `id`, `at_ms` | Its place in the trail, never reused even after a trim, and when it was written; times rise with ids |
| `bot_id`, `bot`, `turn`, `call_id`, `step` | Whose call it was (`step` set for a step, as the client named it) |
| `tool` | The tool's name, or a step's |
| `kind` | `shell`, `file`, `mcp`, `browser`, `desktop`, `agents` or `web`; for a declared tool, what its client declared, else `null` |
| `place` | `sandbox` (a shell or file call the bot's sandbox confined), `outside` (one it didn't), `external` (the web, or a remote MCP server), or `null` when the call says nothing of where it ran |
| `approved` | `nobody` (no gate named it), `rule` (a command rule allowed it), `person` (a verdict given without a session's lease) or `reviewer` (every verdict under one) |
| `access` | `read` or `write` only where the tool declares which (the daemon's file, web and agents tools; a client's step); `unknown` otherwise, and always for a shell command |
| `ms`, `outcome` | How long it ran and how it ended: `completed`, `failed`, `denied`, `interrupted` (an interrupt, a pause, a park, a daemon stop or a crash closed it before its end, so it may have had effects; `ms` runs to the close), or `unknown` while it runs, or for a client's step its client never told |
| `preview` | The first 256 characters of its arguments |
| `hosts` | Only on a call or step whose commands reached the network through the [domains](#domains) proxy (protocol 144): each host it let through or refused, oldest first, as `{host, port, protocol, decision, reason, first_ms, last_ms, count}`. A page holds at most 500 hosts in all; a row past that has `hosts_more`, how many it left out |

A call's row is written in the commit that starts it (or denies it), and
its end updates the row in the commit that records the result: no store job
is added to a turn. A step is written when it is decided: at once under no
gate, or when its gates answer, keeping the facts it was announced with
until then. Rows outlive their bots, their turns and every retention
setting: only the person trims them.

`{"op":"audit","before","since_ms","until_ms","bot","bot_id","turn","kind","place","approved","access","outcome","tool","limit"}`
reads a page newest first, every field optional: `before` an id, the times
in epoch milliseconds (found by bisecting ids, as times rise with them),
`bot` a name or a pattern of `*`, `?` and `[...]` as `history_search` takes
one, and the rest equal to a row's. `limit` is 1 to 500 (100 by default).
The reply is `{rows, next_before}`; pass `next_before` as `before` for the
next older page, `null` when there is none. A word outside a field's
vocabulary is `invalid_audit`, never an empty page. It reads on a reader
connection, so it waits for no turn. A bot given by its name is read by
`audit_bot`, an index of the rows by name (schema 139), so only its own rows
are looked through, however many others were written since; a pattern still
looks through every bot's, newest first. The calls a person decided have an
index of their own, `audit_person` on `(id, bot)` for `approved` `person`
(protocol 97): they are few beside the rest, so a read of them, one agent's,
every agent's or a pattern's, walks only theirs (a project's month over a
synthetic trail of 1M rows: 9 ms, from 71 ms), and a call nobody or a rule
approved writes nothing to it.

`{"op":"audit_trim","before"}` or `{"op":"audit_trim","before_ms"}`
deletes every row older than that id or time, in pieces of 10,000 on the
retention task, and answers `{trimmed, before}` once done. It is refused on
a bot's own socket. `agent audit` reads the trail (`--bot`, `--turn`,
`--kind`, `--place`, `--approved`, `--access`, `--outcome`, `--tool`,
`--since`, `--before`, `--limit`, `--pretty` for a line each) and
`agent audit trim --before ID` or `--older-than 30d` trims it.

An agent reads the same trail with its `history` tool: `audit` in place of
`turn` or `query` (an object of `kind`, `place`, `approved`, `access`,
`outcome`, `tool` and `since_ms`), with `bot` for one agent's or a pattern,
and `before` for older rows; 50 rows a call.

A client says what its tools are: a declared tool takes `kind`, one of the
kinds above (`invalid_declare` otherwise), which its calls' rows carry.
`approve_step` takes `kind`, `place` and `access` for the step's row
(`invalid_step` for another word), and `record: true` for a step the
client lets run without asking: it is written and allowed at once,
whatever the gates say, so the trail has every step and the gates judge
only those a client puts to them. Protocol 104 lets `approve_step` take
`parameters`, the JSON Schema of the step's tool when its client knows one
(an MCP server's tool, say): a step to be asked about has its arguments
checked against it before anything else, as a call's are, and one they do
not fit is refused with `invalid_arguments`, never put to a gate; a schema
that is not an object or a boolean is `invalid_step`. A step only recorded
is not checked. A step of the bot's own tool is read as that tool takes it
when its client gives no schema; with one, by the schema alone, then judged
by its gates as the same call: its client runs it, perhaps on another
machine, under a field of its own (Sonny's `machine`). A step's `step_result` ends its row;
told twice, the first holds, and a step its gates allowed is told done by
its events even once a trim took its row. A step allowed by nobody is not
among the calls a judge reads. Approval verdicts now keep `leased` when given under a
session's lease, which is how a row tells a reviewer from a person. The
upgrade starts the trail empty: calls from before it are in history only.

### Agent status

Protocol version 58 (schema 88) has each bot carry its whole status, kept
in the same commit as each of its turns' transitions, so one `bots` listing
says what every agent is doing and a client asks no agent for its turns.
`inspect`, every `bots` page, and the `created` and `forked` events carry:

| Field | What it is |
|---|---|
| `status` | `idle` (never ran), `running`, `waiting`, `paced`, `held` (the turn at the front of its line, refused at its start for a cause a person can fix, keeps its place and is tried again), `completed`, `failed`, `interrupted` (how its newest turn that counts ended), or `deleting` |
| `running_turn` | The turn running or parked, `null` when none |
| `started_ms` | When the running turn started, `null` when none runs |
| `waiting_on` | For `waiting`, `paced` and `held`: what that turn's own `waiting_on` says (its call, approval with its `holder` and `since_ms`, answer, load, `resume_at_ms`, `blocked`, `retrying`); `null` otherwise |
| `silent_ms` | While the running turn's model call is in flight: how long since the model last sent any of its output, or since the call was sent if none yet; absent otherwise. Status and keepalives do not count (protocol 141). Only `bots` pages carry it |
| `writing` | While that call is in flight and the model has begun: what it is writing, `text`, `thinking` or `tool_call` (protocol 148). Beside `silent_ms` alone |
| `written_bytes` | While that call is in flight: the bytes of text, thinking and tool arguments it has streamed since it was sent, `0` before any (protocol 148). A size, never the content; reasoning the provider hides adds none. Beside `silent_ms` alone |
| `last` | `{turn, status, started_ms, finished_ms, error}` for the bot's newest turn that ran, or that failed before it started (`started_ms` null, `error` its code); `null` before any |

A call that ends without completing keeps how far it was: its `retry` event
carries `writing` and `written_bytes`, and so do the error of a turn that
ends on it, interrupted or failed (in `turn_finished`, `turns` and `wait`),
and a summary's `compaction_failed`. Neither is there when the model had not
begun.

A message steered into a running turn, one riding the next call, and one
cancelled while it waited in line never count: nothing of theirs ran. A
message that fails in line while another turn runs becomes `last` at once
and the bot's `status` when that turn ends, which keeps its own ending only
when it is the newer. No transition adds a statement: each widens the
update of the bot row it already made, and a hold or an ending in line
adds one update by name inside its own commit.

A `bots` page also returns `cursor`, the events' high-water mark read
before the page (the sequence, so a deleted bot's events never move it
back past what was pruned): list, then `follow` with `after` set to the
first page's cursor, and no change is missed. An event already reflected in the listing restates a
state the next event replaces. The upgrade reads each bot's status from its
turns: its newest that counts, its error from that turn's `turn_finished`
event while the event is kept.

### Tool-result elision

Most of a long tool-using turn is tool output the model has already read.
At a round boundary, after steers are absorbed and before compaction, once
the window and its pinned context hold `compact_at` percent of the byte
envelope, or the current turn cannot fit at all, alone or beside the
summary, pinned context, and notes sent ahead of it, the daemon moves the
bot's elision floor. Every tool result at or below the floor goes to the model as
a stub instead of its output: a result for the same call id that states the
output's size, the `read` reference that returns it whole
(`artifact: "result/NODE"`), and its first and last 256 bytes. Everything
else, the model's own messages and calls, user prompts and steers, and
small results, stays verbatim, and no call is ever separated from its
result. There is no model call. The floor goes through the newest item the
verbatim tail of `compact_keep` percent cannot take, and never past the
model's newest output, so the model reads every result whole in the request
that answers it. A move must save a sixteenth of the byte envelope, so a
context of mostly other text does not rewrite its cached prefix each round
for a little room. When the current turn cannot fit otherwise, the floor
goes to the model's newest output, whatever the keep target, and any saving
counts. Only a bot that has the `read` tool elides, since a stub names a
`read` call; any other bot's results get no stub and stay whole, and a
turn that outgrows the window ends with `context_limit`, as before. Elision works with or without compaction instructions: it is how a
single long turn outgrows the window, and it comes first because it costs
no call and keeps the model's own reasoning in view. Compaction then runs as
before if the view is still over its threshold.

A result is elidable when its stub saves at least 1 KiB. A result that
carried a picture is stubbed as its text alone, with a line that the file
holds the picture if the model needs it again, and a prompt that came with
pictures as its words, with a line on how many were left out; what either
saves is counted with the pictures at their weight, and any saving makes
one. A request takes at most 100 pictures and 20 MiB of their bytes beyond
weight (Anthropic takes 100 pictures and 32 MB in a request): past either,
before a call, the floor moves, for any bot, until at most 50 pictures and
10 MiB remain, the newest, so it moves seldom. Each node records how many
pictures it has. For a bot with
`read`, the stub is made when the result is recorded, with the node id its insert takes, and stored
beside it. Each node records what its stub saves and, like its byte total,
the cumulative savings along its lineage; each floor version records the
cumulative savings through its floor. A node's bytes as sent are then its
byte total less the smaller of the two, so the window, turn admission, and
compaction accounting stay constant-time lookups and read no item. A
request reads the stub in place of the result's row. The stored transcript
is never rewritten: `history_items`, `history`, and forks see every result whole
(history reads leave out a picture's bytes, counting them in `omitted_bytes`),
and `read` with `result/NODE` returns one on the bot's own lineage. A
shell result is one JSON line, often longer than a `read` page, so that
read splits lines longer than 4 KiB into numbered pieces and pages them.
A page stays beside its call until the model answers it, where neither
elision nor a cut can take it, so it takes at most the room the running
turn and what goes ahead of it leave. A piece wider than that room shows
in part under its own number, with a notice to read that offset again when
the turn has more room, which a cut inside the turn makes; numbering pieces to
the room would make an offset name other text on a later read. With no
room for any of it, the read fails with `read_context_exhausted`.
The lineage check walks from the head counting steps down to the result's
depth, reading only each node's parent, since `depth` follows the item in
a row; a turn checks each result once, and its later pages skip the walk,
since a running turn only appends to its lineage. Compaction sizes and plans its span as sent, and the summarizer reads it
as the model last saw it, stubs included, so a long turn whose results
are several budgets as stored can still be summarized in one request.

The floor is versioned like notes and compactions: `elided` events record
each move (version node, previous version, `through`, and what the move
takes off the view: the results it newly stubs there and the bytes that
saves). A floor covers everything below it, so a move also stubs results
the view left behind before the floor reached them, summarized or outside
the budget; the view's start only moves forward, so the bot sends none of
them again, and the event does not count them. A bot's `elision`
names its current version, and a historical fork binds to the newest version at or before its
checkpoint, so it sees what its source saw there. When the boundary's move
leaves the view unable to fit and the forced move goes further before the
model answers, that move extends the version made at the same head in
place, and its event repeats the version and its previous. A version
another bot sees, bound by a fork taken between the moves or through a
version made on it, is never changed under it: that move fails with
`elision_version_shared`, and a further summary step at such a head with
`compaction_version_shared`, so the round ends with `context_limit`. Moving the floor rewrites
items the provider has cached from the first newly stubbed result on, so it
is a prompt-cache break there: the Responses WebSocket chain key includes the
floor. On Anthropic, only thinking written after that result and before the
move is sent without it afterwards. The bot records the floor its last
request was read under and, beside the floor below which the context
changed, one range of nodes whose thinking goes: from the first newly
stubbed node to the move's request. A later move extends the range; one
apart from it takes in the nodes between, which costs only some valid
thinking. Thinking before the first new stub, and after the move, keeps its
own, so the cached prefix up to that stub stays as it was sent. Between
moves the prefix is stable and the cache extends as usual. Anthropic documents
server-side tool-result clearing (context editing) as not counting as an edit
for its binding check, which would keep that thinking; it is family-specific
and has not been compared with elision (item 35). Admission for
`history` results and notes counts the current turn's stubs rather than
its raw results.

### Compaction

A bot created with `compaction_instructions` compacts, and one without never
does. At a round boundary, after steers are absorbed and before the next
model call, when the effective view since the last summary reaches
`compact_at` percent of either envelope, or the view would send
`compact_tokens`, the daemon summarizes everything
older than the newest boundary whose tail holds `compact_keep` percent
verbatim, limited by the room left after pinned context. A boundary is a
turn's prompt or, [inside any turn](#cuts-inside-a-turn) the summary
reaches, a round start: the first item after a tool result that is not one, a model output or
an absorbed steer. The item dimension can choose the cut even when small messages
have barely consumed the byte budget. The summary is one model call, to the
bot's own model or the `compaction_model` the client named at creation (same
family; another family's items cannot be replayed to it).

The token threshold is what Claude Code and Codex compact on; bytes alone
compacted far too late, since the 8 MiB default envelope is about two million
tokens, past any model's window. Unset, it follows the turn's model the way
they compute it: the context window less 20,000 tokens kept for the reply and
a 13,000-token buffer, and at most 90% of the window (900,000 on a 1M window,
167,000 on 200K). The window is the one the provider's model listing gives
(`context_tokens`, as `provider_models` answers) once a client has asked
for one, as a model picker does; the windows of the last listing that
answered are kept apart from it, read without parsing it again (a turn never
asks a provider for anything but its call). Otherwise, as for a provider that
lists none, Claude models get the window Anthropic publishes, 1M from Claude 5
on and 200K before, and any other model 200K, the smallest a current model
has. A
view's tokens are estimated from the bot's
last call: the bytes it sent (view, instructions and tools) against the input
tokens the provider counted for them, cache reads and writes included,
kept on the bot (`sent_bytes`, `sent_tokens`, schema 52). The threshold then
acts as a smaller byte envelope, the one whose `compact_at` percent is the
view that sends `compact_tokens`, so `compact_keep` and elision's own
threshold and saving scale with it. Before a bot's first call, or after one
whose provider ran fallbacks, there is no estimate yet and only bytes apply;
when instructions and tools alone pass the threshold, no summary can help
and only bytes apply too.

The input limit is the byte envelope or, once the estimate puts the model's
window under it, the window: `usable_window_percent` of the model's (95 unless set, Codex's
`effective_context_window_percent`), the rest left as headroom for what the
estimate misses, in view bytes by the bot's last call less the instructions
and tools sent beside the view. No reply reserve comes off it: a reply the
model ends at its window is [refused as one](#views-past-the-models-window).
Before a first call only bytes apply, as for the threshold. Everything that
measures what fits a request uses it: the view sent, the spans a summary
plans (so a summary request fits the window too, a backlog past it
summarized oldest first in several steps, never dropped), the room for a
page of a result, and the room a new summary must leave the active turn. A
view still past it once every step to make room has run, elision and the
summaries, or with no summarizer, is not sent: the turn ends with
`provider_context_full`, as for a provider's refusal, with no call made, and
the bot's next message summarizes before its first call. That is only when
the window is what the view is past: one past the configured envelope too, by
its bytes or its items, ends with `context_limit`, as it would on a model with
no known window. Before, the limit
was the byte envelope alone, about two million tokens at its default: a lead
on a 1M-token model sent a burst of notes on top of 700,000 tokens, each
summary of it went in one request past the window, and Bedrock refused every
call since in words alone, which no typed code reads (Nov 30 item 8).

A client may also ask for a summary with `compact` (protocol 17;
`agent compact --bot NAME`,
Sonny's `/compact`). It is kept on the bot, so a parked turn or a restarted
daemon still takes it: a running turn's next round boundary, or an idle
bot's next turn before its first call, summarizes everything older than the
newest boundary, whatever the thresholds, as an overflow would, before the
call rather than beside it. It stays pending until that summary ends, a
summary that parks on a closed pool included. The answer
names the bot, its identity and `running_turn`; a request while one is
pending answers `duplicate: true` and changes nothing; a bot without
compaction instructions answers `compaction_unavailable`. Followers get a
live `compaction_requested` event, then the usual `compacted` or
`compaction_failed`.

When the summarizer is the model the bot's last call ran on (the bot's, or
the turn's override), and a view a call sent holds the whole span, the
request may be a copy of that call, as Claude Code and Codex send theirs:
the bot's instructions, tools, tool choice, reasoning, cache key, and
routing token, the prefix and window that call sent, read under its elision
floor and thinking strip, then one user item, the compaction request,
carrying the client's compaction instructions and the maximum summary size.
The view is the last call's in this task, or, before the task's first call,
the view as the bot's call before the new prompt or wait sent it through its
newest boundary. That holds only when a call on the same model sent the view
last, with no summary or elision rewriting it since: this turn's own, or,
before this turn's first, the previous turn's, when that turn left more than
its prompt. After a turn that failed before a call, no call sent that
history. The copy takes what the call sent ahead of its window, so a
note written since does not show, and the window from before any stubs this
boundary made.

Each summary goes the cheapest of three ways, estimated from the byte sizes
the store keeps, a byte the provider's cache should hold counted at a tenth
(what Anthropic's cache reads and OpenAI's GPT-5 family bill): a copy of the
window through the span's end, a copy of the whole window, or a request of
its own. The Responses cache reads any prefix of a call it holds, so there a
copy ends at the span and reads all but the request from cache. Anthropic
reads a cache only at a breakpoint, and the call put its own where it ended,
so there a copy through the span reads only the tools and instructions,
while a copy of the call's whole window reads all but the request; the
result the model answered since stays out. A whole copy over the input
limit is trimmed to the span rather than dropped, and a catch-up step's copy
ends at its span. The estimate takes the call to be in cache; it does not
model a cache that expired while a tool ran or the bot sat idle. The
`compacted` event's `request` says which way went (`form`, `copy` or `own`,
and `items`, the window items copied) with both estimates, `null` where a
way could not be sent, and whether the summary ran `beside` the turn (below). A summary that parks on a rate limit
keeps in its park record the floor that window was read under, where it
starts, where it ends when the copy had the call's window whole, and that
prefix when the view no longer sends it, so its retry, after a restart
too, copies that call again, though the view since holds another round. The
retry chooses its cut afresh from the sizes it then sees, through the span or
the call's window whole, and the turn may make a call of its own first, so it
covers at least what the paced copy did rather than repeating its request. A summary
the budget forced keeps that prefix, and its retry reads the window from
the saved start the call's window was read from, past the budget, since
the view it summarizes holds one round more than the call it copied. The copy does not set `tool_choice`, which on
Anthropic would invalidate the message cache, so the request asks for text
and a reply that calls a tool (`compaction_tool_call`) or has no text
(`empty_summary`) is billed and not installed. As Claude Code does, the
summary is then asked for at once in a request of its own, below, if the
bot's budget and round limit allow another call; the `compaction_failed`
event for the copy says `"fallback": true`. The summary covers everything
the copy shows, the part of the verbatim tail a whole copy sends included.
Otherwise (no view a call sent holds the span, a copy that cannot fit the
input limit, or another summarizer, which cannot read that call's cache, as
when a turn overrides the bot's model and the bot's summarizer summarizes
it, or the next turn inherits the view that model sent), or when it is
estimated cheaper, the request is one of its own: the
compaction instructions as its instructions, the previous summary
first, if any, so the summarizer merges rather than restarts, then the
span's items as stored, then a request to write. Anthropic requests of this
form retain the bot's tool definitions because the span may contain native
tool-use/result blocks, and set `tool_choice: {"type":"none"}`; the runtime
borrows the already encoded tool selection. Responses requests of this form
send an empty tool list, which that family permits with historical calls.

Either way the call is paced, retried, billed against the bot's budget, and
counted as a model round like any other; if a summary before the call parks
on a closed pool, the turn parks. Stored history is not rewritten for summarization.
The park record identifies the unfinished call as summary or ordinary model
work. Resumption, including after restart, continues that call. Once a summary
exhausts its retries, parking the following ordinary call does not restart the
summary's retry budget; a later model round may attempt compaction again.
Successful responses, including unusable empty or oversized summaries, are
charged durably before continuing. Usage events identify `purpose: compaction`;
`compaction_text_delta` and `compaction_thinking_delta` are separate from answer
streams. Budget and round limits are checked again before the normal call.

#### Summaries beside the turn

Inside a turn, behind a call this task made, a due summary runs beside the
boundary's own call rather than before it, as in Pi Durable
([announcement](https://earendil.com/posts/pi-durable/), 2026-10-01). At the
boundary it is planned, its copy chosen and the view it copies read, as
above; then its call and the turn's call go out together, the turn's
sending the view as it is. Once the turn's call is recorded, the round
waits for the summary and installs it before the call's tools run, so the
view still changes only between calls, and a park, an approval, or a
resumed turn never sees a summary running. The turn saves the shorter of
the two calls; what it pays is that one call sends the longer view. An
interrupt cancels a summary still running, like the turn's own call; one
that has landed waits outside the turn's rounds until its install is
queued on the store, and is billed and installed as the turn ends. The
install and, when it fails, the summary's bill are one store job.

It runs beside only while the view and the reply's estimated size still
fit the input limit and, beside what it holds, the round limit and the
bot's token budget leave room for the turn's call. It holds two model
rounds (a copy and a request of its own) and, under a budget, the most
those two may bill: each sending at most the view, the tools and both
instructions at a token to a byte, and generating at most the summarizer's
output bound; with no known output bound (a Responses provider without
`max_output_tokens`), a budgeted bot's summary does not run beside. A summary beside the call that an interrupt cancels still adds its
retries and pacing to the turn's.
Otherwise, and at a turn's start or as a parked turn resumes, when the
cache the copy reads may have lapsed, the summary goes before the call. A
summary beside the turn uses its own connection rather than the bot's
WebSocket, which the turn's call holds, and counts toward the turn's
rounds, budget, and retries when it is joined. One that parks on a closed
pool parks nothing; a later boundary summarizes again once the pool's
retry time has passed, unless the view outgrows the limit first, which
summarizes before the call as above. A park keeps that retry time, so a
turn resumed before it goes on with its calls rather than parking on the
summarizer's pool. The time the turn waits for it counts toward the turn's
`summary_ms`.

#### Summaries after the turn

A turn that ends on its reply with the view, that reply included, past the
soft limit plans the next turn's summary as it ends, rather than leaving it
to that turn's start, where it would hold the turn before its first call.

There are two limits, as in Codex. The hard limit is the threshold above
(`compact_tokens`, or `compact_at` of the byte envelope): it is checked at
every round boundary inside a turn and at a turn's start. The soft limit,
`post_turn_compact_percent` of the model's context window (70 unless set,
at most the hard limit), is checked only here, as a turn ends. With one
limit, a turn's growth, mostly tool results, crossed it inside the turn
nearly every time, so the summary ran mid-turn; the room between the two
is what a turn may add before the hard limit cuts in, so most summaries
land after the reply. On 200K, 272K and 1M windows the soft limit is
140,000, 190,400 and 700,000 tokens against hard limits of 167,000,
239,000 and 900,000. A turn's start keeps the hard limit, as Codex's
pre-turn check does, so a new prompt never waits for a summary the soft
limit asked for. A bot on bytes alone (`compact_tokens` 0), or before its
first call, has no token estimate and no soft limit: its turns end on the
hard one. A summary keeps verbatim the same share (`compact_keep` of
`compact_at`) of whichever limit it passed, so one written at the soft
limit leaves the view under it with the same room.
The `compacted` event's `trigger.at_bytes` is the limit that was passed.
Below the threshold the turn ends on one comparison; past it, the view is
read again and the summary planned as at a boundary, copying the turn's
last call while its cache is warm. Its call starts once the turn's end is
committed: the turn is reported finished at once, and the summary runs
beside the run loop, bounded and billed as one beside a call is, to the
turn that ended (`model_rounds` and the usage event name that turn; its
retries are that turn's `retry` events). The `compacted` event's request
says `"after_turn": true`, and its `turn` is the one that ended; so do
its `compaction_text_delta` and `compaction_thinking_delta` events, which a
client keeps off the turn running then. Protocol 59.

The turn's `turn_finished` says `"summary_after": true` when it started
one, and every one it starts ends in an event of that turn: `compacted`
when it goes in, `compaction_failed` (one without `"fallback": true`)
when it fails or is refused going in, or `compaction_skipped` when it
comes to nothing without failing, with its `reason`:
`nothing_to_summarize` when planned again it finds nothing to cut,
`history_advanced` when the next turn extended the same history before
an after-turn catch-up walk could choose its span (no call was sent),
`parked` (with `until`, Unix milliseconds) when its pool held it,
`paused` when a `pause` stopped it, or `shutdown` when the daemon was
stopping before it sent its call. A client waiting for the view a
summary leaves waits for one of these three. A daemon stopped mid-call
and a bot deleted end it with none. Protocol 102.

It goes in as soon as it lands when no turn of the bot runs. A turn that
started meanwhile does not wait for it: the turn starts no summary of its
own while it runs, and takes it in at its first boundary after it lands,
or as its task ends. The turn waits for it only when its view no longer
fits beside the reply's estimated size, outgrows the input limit, or a
client asked for a summary; the wait counts toward the turn's
`summary_ms`. A bot has at most one such summary at a time: a turn that
ends while one runs starts none. It is dropped, refused with
`compaction_stale`, when another summary replaced the view it was planned
on or the bot's model, summarizer, or compaction instructions changed
before it went in; it is billed all the same. A stopping daemon drops it,
as it ends no turn, and the next turn summarizes as before; so does a
`pause`, which stops its call (the calls it finished stay billed: their
charge is queued to the store even when the stop comes while it waits for
room there), and so
does deleting the bot or its expiring, so a bot made later under its name
starts without it. Going in, it clears the sent-view mark of every turn of
the bot since the one it is billed to, so no later call is read as having
sent the summarized view. Its retries and its
waits on its pool count toward the turn it is billed to. A daemon whose
clients are gone stays up until it lands. A summary that cannot be
planned, under a budget its calls might pass, with the summarizer's pool
closed, with no copy to make, or for a bot whose `max_rounds` leaves no
rounds for its two calls, is left to the next turn's start. Under a budget,
the share the summary may spend is held against the bot's caps, not the
turn's, by every call of the bot's turns until it goes in or comes to
nothing, so a turn running beside it cannot spend the same room.

The result is recorded in one transaction: the summary, the person's own
messages in the covered turns verbatim (a turn's prompt or a steer that
joined one, each under the ordinal of its turn and up to 2 KiB, with a 16
KiB budget for text plus entry metadata; newest first, as Codex keeps the
user's messages, the newest that does not fit whole cut to what is left and
older ones left to the summary; another agent's message and one with an
origin, such as the lookout's, go to the summary only), and the cut, the prompt node the verbatim
tail starts at, which becomes the context start. A compaction stands for
everything since the first: its coverage starts at turn 1 and the kept
prompts carry over. Its version is anchored to the head at which it was installed, separately
from the cut: forks can summarize the same cut independently. A historical
fork inherits the newest version at or before its checkpoint and restores
that version's context start, preserving its cached prefix. Deleting a bot
frees only versions on its exclusive suffix. Prompt excerpts and coverage come
from the surviving history nodes, so forks can compact after their source is deleted.
Schema 24 adds the separate cut;
existing versions preserve their originally recorded anchors during migration. The
transcript is untouched; `history` reads any covered turn. The `compacted`
event carries the version, its coverage, and the sizes.

Each retained `(ordinal, String)` entry consumes its in-memory metadata size
even when its text is empty. Planning and merging use the same budget, so
repeated empty submissions cannot grow the prefix without bound. On 64-bit
targets this permits at most 512 empty entries; text reduces that count.
Trimming drains the oldest once, at the front. The budget is not a claim
about exact JSON wire size or allocator overhead.

The request begins with one user item `[compaction summary, version N,
covering turns A to B]` with the summary and verbatim prompts, the
omission notice, then the window from the cut.
The stable summary block precedes the changing omission notice; Anthropic
gets explicit cache breakpoints on these blocks, alongside the existing system,
last-call and automatic tail breakpoints (at most four in total). The summary prefix stays
fixed until the next compaction; moving the window can still invalidate the
later suffix. A summarizer failure leaves the
context view unchanged, preserves any billable usage, is kept as a durable
`compaction_failed` event of the turn it ran in (or the turn it was started
after) with its `error`, `detail` and the error's facts, and the turn
continues with the window as it is. When the turn's last summary failed,
its `turn_finished` says so under `compaction`, so `wait` and a `compact`
request's next turn show that it did not apply. A summary the provider
refused (`provider_refusal`) goes to the bot's fallback model, on the same
request, as a refused turn's request does; refused there too, or with no
fallback, the failure names the summary it would have extended (`base`),
the summarizer's model and instructions (`setup`) and the `fallback_model`
it had. The bot keeps its newest refusal on its own row, so retention
pruning the turn's events does not forget it, and no summary is asked for
unasked while the bot has those same three and its view fits: each would
be billed and refused again. A
`compact` request, a view that no longer fits, a new summary, summarizer
or fallback tries again. A `compact` request with nothing
since the last summary fails `compaction_nothing_new`; the window's own overflow handling still bounds stored items. A
summarizer the daemon no longer serves (`provider_unavailable`), or serves
in another family than the bot's stored items (`provider_family_mismatch`),
is reported the same way without a request.
Planning runs on the reader connection: nodes are immutable and only the
running turn moves its bot's head, so the reader's snapshot plans what the
worker would. Indexed byte/item accounting sizes the unsummarized span first,
without walking the transcript. A span larger than the context budget, left
by failed summaries or a round that outgrew the budget, is caught up oldest
first. Each round boundary summarizes the longest run from the previous cut
whose summarizer request fits the budget, including the previous summary
and the request marker, and without the thinking blocks such a request
leaves out: each node sums its lineage's thinking bytes, as it sums its
bytes (schema 32; nodes stored before count none). The cut moves to the newest prompt or
boundary inside a turn the step reaches (see [cuts inside a
turn](#cuts-inside-a-turn)), whichever leaves the longer step, and the window keeps omitting what is still
behind it until the steps reach the tail. The `compacted` event says `catch_up`. Finding the oldest
turns means walking the lineage back from the head, since nodes only point
to their parents and forks give a node several children. That walk reads
metadata in pieces of 1,024 nodes, so other bots' reads interleave with it,
and only rows inside the item budget leave SQLite. The byte budget is an
estimate (the summarizer's window by the bytes a token of the bot's last
call took), so it chooses where to cut but never refuses: a round larger
than the whole budget goes whole, and the provider says whether it fits, as
Codex and Pi send theirs. Only a summary request the provider refuses as
too long (`provider_context_full`, or an untyped 400, which is how
Anthropic and Bedrock refuse a prompt too long) is made smaller: a copy of
the bot's call goes again as a request of its own, and that with its
largest text tool results as digests, until no result sent whole is larger
than a digest. The refused request counts as filling the window, as a
turn's refused view does, so the digests make the request's items fit the
usable share of it, or the estimate's room where that is less. The
summarizer first reads each such result on its own, in pieces
as large as that room where the result is larger, and what it writes of
it takes the result's place in the summary request, each digest an even
share of the room the rest of the round leaves (schema 136 keeps them by
result and summarizer, each piece's as it is written, so a summary asked
for again, or a turn parked part way, goes on from what is written). A
request refused even so fails with its sizes (the step, what was sent,
the estimate, the rate, the previous summary and the largest item and its
kind). Refused as past the window (`provider_context_full`), the bot keeps
that refusal, and the same summary is not asked for again, whatever the
view, until the summary it extends, the summarizer or its window changes;
an untyped 400 may not be about length, so it is asked for again at a
later boundary, as a turn's call refused so twice is taken as refused for
something else. Only a round with more items than a request may take
answers `compaction_span_limit`. Catch-up
converges while a step covers more than one round adds. The complete
summarizer input, its previous summary and request marker included, is
sized by that estimate and bounded by the item count, and the final marker gives the summarizer its
maximum summary size in characters: half its limit in bytes, since a model
can aim at characters but not bytes, and Latin, Greek, Cyrillic, Hebrew
and Arabic letters take at most two bytes. Oversized summaries are rejected above a third of the byte budget
or 64 KiB, whichever is smaller, and above what the summary replaces: the
previous summary and the span, less a prompt the view keeps ahead of a cut
inside its turn, since a larger one would make the view bigger. A span that takes nothing off the view is
not summarized. A rejected one is asked for again, in a request
of its own, at half the size it was asked for, for as long as each comes back
shorter than the one before (each a billed round). At installation, verbatim prompt copies are further bounded so
they fit alongside the encoded summary within half the byte envelope. The oldest are
removed first. A turn the cut splits is not listed: its prompt and the
messages that joined it go whole ahead of the window, and join the list once a
later summary covers that turn whole. Original prompts remain available through history; installed
prefixes are unchanged until the next compaction. A replacement must reduce encoded bytes,
not increase items, and leave enough room for the active turn with its pinned
prefix; otherwise `compaction_not_smaller` or `compaction_context_limit` leaves
the old view intact, and its `compaction_failed` event says what was weighed:
`before_bytes`, `before_items`, `after_bytes`, `after_items`,
`summary_bytes`, `previous_summary_bytes`, `span_bytes`, `span_items` and
whether the cut was `pinned` inside a turn. Such completed calls are still billed. `compacted` events
include `context_before`, `context_after`, `input_limit`, `reclaimed_bytes`,
`reclaimed_items`, `headroom_bytes`, and `headroom_items`. These describe the
complete logical view since the cut; headroom can be negative during catch-up,
while the actual request still uses a bounded window. `trigger` says what
started it: its `reason` (`bytes` or `items` past the threshold, `requested`
by a client, `overflow`, a view that could not be sent, or `context_full`, a
view the provider refused as past the model's window), the model's context
`window` and the `compact_tokens` threshold it gives, what the last call `sent`
in bytes and the tokens counted for it, the view's threshold in bytes
(`at_bytes`), the instructions and tools sent beside the view
(`overhead_bytes`), the room kept for the reply (`reserve_bytes`) and the
newest bytes the summary was to leave whole (`keep_bytes`). `room_bytes` is
`at_bytes` less the view after: how much the conversation can grow before the
next compaction. These failures leave the bot usable and
original history retrievable. The
CLI ships a default compaction text for new bots and `--no-compaction`,
`--compaction-instructions`, `--compaction-instructions-file`, and
`--compaction-model` to change it. The daemon holds no such text.

There is no carry-forward note. Schema 96 removed the `note` tool and the
versions it kept, after models offered it never called it (docs/DAEMON_MEASUREMENTS.md,
"The carry-forward note"). What a bot wrote with it stays in its `note`
calls' arguments, in its history.

`read` returns numbered lines with `offset`/`limit` paging and a 64 KiB result
bound including paging notices. A file has no bound, as in Pi: it is paged a
line at a time on a blocking thread, so only the page is held, and a file
that says it is empty, as procfs files do, is read to its end. If the first requested line
cannot fit the page, it returns `read_line_too_long` with the line number; use a
byte-oriented tool to inspect that line. A page ending before an oversized line
still returns its preceding lines and the next offset. A PNG, JPEG, GIF or
WebP file comes back as the picture itself, after a line naming its kind, size
and bytes, in each family's result shape: a list of an `input_text` and an
`input_image` data URL for Responses, a `text` and a base64 `image` block for
Anthropic. One longer than 1568 pixels on a side is scaled down to it, and one
over 1 MiB as sent is re-encoded as a JPEG, so a screenshot fits what every
provider takes. Any other binary file is `file_not_text`, naming its kind, and
an image that cannot be decoded is `invalid_image`. One that must be scaled
but has more than 64 megapixels is `image_limit`, refused before it is
decoded; scaling runs off the daemon's thread, one picture at a time. `write` creates parent
directories. `edit` replaces an exact string that must occur once unless `replace_all`
is set. Neither they nor `apply_patch` bound a file or its content, as Codex's
`apply_patch` and Pi's `edit` do not; reading and matching run on a blocking thread. `apply_patch` takes Codex's patch format: one patch adds, deletes,
updates and moves any number of files, every change checked before any file is
written, so a patch that does not apply changes nothing. Its context lines
match exactly, then ignoring trailing and surrounding whitespace, then with
typographic punctuation read as ASCII. On OpenAI's own API it is a custom tool whose
call is the patch itself, constrained by its Lark grammar, and its result a
`custom_tool_call_output`; on any other endpoint, a function taking the patch as
`input`. A history holding custom calls replays as it is: Bedrock's GPT takes
it beside the function (checked 2026-11-07). Paths are relative to the workspace unless absolute; nothing confines a
tool to the workspace, and tools run with the service's OS permissions.
Native file tools accept regular files, including symlinks to regular files.
Known pipes, devices, and other special files return `file_not_regular`. Opens
are nonblocking and the opened descriptor is checked before reading or
truncating, so replacing a checked path with a FIFO cannot block a filesystem
worker or daemon shutdown. Use the shell tool for special-file operations.

`web_search` searches the web the way the bot's provider offers it, as Codex
does. On OpenAI's API with a key it is Codex's `web.run` function in the `web`
namespace, which the daemon answers by posting the call's commands to the
provider's `alpha/search` (bounded at 1 MiB and two minutes) and returning its
`output`. Searches are paced in a pool of their own and their failures classed
as a model call's: a rate limit closes the pool, a server or connection failure
backs off, and both retry within the two minutes before the model hears of them. Bedrock Mantle's GPT models get the hosted `web_search` tool over indexed
results, and Anthropic's API gets its hosted server tool, `web_search_20260209`
for Claude 4.6 and later but Haiku, `web_search_20250305` otherwise; the
provider runs both, its blocks and citations are kept in the history as sent,
and a `pause_turn` stop asks again without a new message. When Claude searches
and calls a bot's tool in one message, the search waits for the tool's result
and its answer opens the next reply. The API refuses a request with anything
else in between, so once a steer or an interrupt comes there, requests leave
the search out. The history keeps it. A ChatGPT plan login,
Claude on Bedrock, Bedrock runtime's OpenAI route and any other gateway offer none: `create` refuses the tool
there with `web_search_unavailable`, and `ready` says per provider whether it
searches (`web_search`). It runs without approval, as Codex's does.

`web_fetch` reads one public http or https URL from the daemon, so it works on
every provider, Claude on Bedrock and a ChatGPT login included. It follows up
to ten redirects within 30 seconds, reads at most 4 MiB of the body, and
refuses a type that is not text (`web_fetch_not_text`). Text is read as UTF-8,
or as windows-1252 when the response or an HTML page's `meta` names Latin-1;
another charset is refused (`web_fetch_charset`) rather than misread. An HTML
page comes back as Markdown with its title and links made absolute, converted
off the runtime's thread and cut at 8 MiB; other text as it is. Text
past 64 KiB is shown as its start and end and kept whole as the call's `text`
artifact, up to 1 MiB, which `read` pages. A status outside 2xx marks the
result failed. Unlike search, it is gated like any other tool, and `auto`
judges it, since the URL it is given leaves the machine.

Shell children inherit the service environment except the provider key
variables, plus the CLI location/context variables described above. Tool
results carry output as it was printed, as in Codex (see
[SECURITY.md](../SECURITY.md)). A command that escapes its process group, or
a hard kill of the whole service, needs external process isolation/cleanup. A
workspace snapshot is not a sandbox. MCP, dynamic external tool registration,
and a richer permission policy remain unimplemented.

The real-process tests cover killing/restarting the server, exact lookup,
duplicate submission, historical forks with independent continuation,
Unicode/SSE fragmentation, complete provider/tool/provider loops on both
families, stale interruption, cancellation, rejection of a second storage owner,
missing provider completion, the socket daemon started by `run`, delegation from
a shell tool through `$AGENT_BIN`, follow replay then live delivery, and
artifact retention. Additional regressions cover slow RPC readers, cancellation
of replay on follow replacement, explicit store selection despite an inherited
socket, and startup/reconnection with deeply nested store paths. Rust tests cover shared prefix allocation, history bounds,
slow-consumer queue pressure, transactional tool outcomes, replay pagination,
both stream parsers, file tools, and provider spec parsing.

The streaming benchmark drives the daemon through its stdio protocol on a fresh
store with the echo tool registered but never called; there is no benchmark-only
entry point and no in-memory history path. It must not be presented as
coding-tool, TLS, or real-provider performance.
The [durable feature screen](LIFECYCLE_MEASUREMENTS.md) measures actual service
execution, including shell descendants, independently of the text-core screen.
Very long histories and compaction are specified in [LONG_HISTORY.md](LONG_HISTORY.md);
stored history is unbounded with a per-request context window, and versioned
summaries compact that window as described above.

CLI syntax, option scope, output, and exit conventions: [CLI.md](CLI.md).

### Cuts inside a turn

One long task can outgrow the budget inside a single submitted turn, even
with its results [elided](#tool-result-elision): its own calls, messages,
and stubs keep growing. So a turn offers more boundaries than its
prompt: every model round after a completed tool exchange. This holds for
every turn the walk back from the head passes, not only the newest, so a
short turn that follows a long one whose earlier cut was inside it can
still summarize the long one's rest at a round. A message sent to the turn
that follows another, a steer or note after the prompt or after another
such message, is a boundary too, so a turn of many messages and no rounds
can be split (a lead sent a burst of notes it had not yet answered, Nov 30
item 8). So is a message that follows the model's reply, words or reasoning
but not a tool call, so a lead's turn of notes and the replies it answered
them with can be split too, as Pi cuts at any message but a tool result
(Dec 7: with no boundary in such a turn, catch-up steps stopped short
before it, too small for their summary). The newest
boundary whose tail reaches the keep target wins, whether a prompt, a
round or a message, so compaction leaves about `compact_keep` percent verbatim however
the view is split into turns; a turn smaller than that is never cut. The
summarizer reads the span up to the cut, which ends with a whole exchange:
every call in it has its result, and the tail begins with the model's
next output, or with a steer absorbed after that exchange, so no call is
separated from its result on either side and a steer at the boundary goes
verbatim. A round that opens with the answer to a hosted search of the round
before is no boundary for the same reason.

The turn's prompt stays in view whole, and so does every message sent to
the turn before the cut: a steer or an attached message. The compaction
records the prompt as the version's `pinned` node and those messages as
its `pinned_messages`, and while the window starts at that cut, the
request carries the prompt as its first item after the pinned context,
then those messages in the order they came, then the items from the cut.
So a correction sent mid-turn never reads older than the prompt it
corrects, as it would if only the summary told of it. They take no more
than the bytes the summary keeps verbatim (`compact_keep` percent of the
threshold), newest first, as Codex keeps the person's newest messages
beside its summary within a budget (`build_compacted_history`); older ones
are left to the summary, which reads them as part of its span. Without
that bound, a lead that waits for hours with messages joining its turn
every round kept all of them whole, each summary covered only the waits
between them, and the view passed the model's window. They also count
against the room the prompt does; when the active turn would not fit
beside them, the oldest go into the summary first, since a later message
may overrule an earlier one but not the other way round. The summary header says `covering turns A to
B and the start of turn C`, or `covering the start of turn C`, and its
list of verbatim user messages leaves out turn C's prompt, which follows
in full; the list keeps it for when a later compaction covers the whole
turn. The context note counts the messages it leaves out of turn C
separately from earlier turns. A second cut in the same turn summarizes
from the first, merging the previous summary, and keeps the same prompt
and messages, with those sent since the first cut after them, within the
same bound.
Once the turn has ended, a later cut at a turn's prompt covers it whole.
The turn keeps running for its clients throughout: events, steers,
approvals, and its checkpoint are unchanged; only what the next request
carries differs. Admission for steers, notes, and `history` results counts
the turn from its prompt and cut, as the window does. A historical fork
binds the version at or before its checkpoint and restores its cut, so a
fork from inside a split turn sees that prompt, the messages that version
kept, and the tail from the cut. A turn covered whole has its steers
summarized with its rounds. Schema 30 adds the `pinned` column; every
earlier cut is a turn's prompt, so none has one. Schema 65 adds the `pins`
table of kept messages; cuts made before it keep the prompt alone.

A round can take the turn past its budget before compaction is due, for
example one large result after several small ones, or a turn that fits
alone but not beside its summary, pinned context, and notes. The runtime
then elides what the model has answered, as above, and if the view still
cannot fit, it
summarizes at once with a keep target of one byte, so the cut lands at the
newest round that follows a result, and the round goes on. When elision
cannot make room and the bot has no summarizer instructions, or when even
the newest round cannot fit, the turn ends with `context_limit`. A span that big usually outgrows
the summarizer's own budget, so the summary is a [catch-up](#compaction)
step. Catch-up steps end at a prompt, or at a boundary inside any turn,
whichever leaves the longer step, keeping that turn's prompt, rather than
stopping short before a turn too large for one step (Dec 7: such a step,
smaller than its summary, was refused at every boundary). A step
may leave the view over budget as long as the running turn's prompt and
newest round still fit beside the new summary; the round then takes
further steps at the same head until the view fits, a step is skipped, or
the turn reaches its round limit. Each extends the version made at that
head in place, and its `compacted` event repeats the version and its
previous. A resumed call that fits does not summarize again at a head that
has a version, and a version another bot sees is not extended, as with
the [elision floor](#tool-result-elision).

### Compaction and prompt-cache reuse

Compaction replaces part of the request, so it cannot preserve cache hits for
all of the replaced prefix. The aim is to pay that cost once per compaction,
then reuse the new prefix while turns append. Default thresholds remain 75%
trigger / 25% retained tail; changing them is a quality/cost decision, not a
free speed improvement. Keeping more tail also means reaching the next trigger
sooner. Byte percentages are runtime bounds, not estimates of model tokens.

The current request order is stable tools/instructions, summary, omission
notice, and verbatim tail. Ordinary requests do not rewrite the
summary, attach timestamps/fullness counters, or invent a new version. Forks
restore the inherited context start. Anthropic summary blocks get
explicit cache write points; system and automatic tail caching remain enabled.
Responses gateways retain their current wire format. OpenAI's newer explicit
cache controls need provider/model capability handling before being enabled
across compatible endpoints.

The providers require identical cached prefixes, and a reusable prefix must
also have been written at an eligible cache boundary. See the primary
[OpenAI caching guide](https://developers.openai.com/api/docs/guides/prompt-caching)
and [Anthropic caching guide](https://platform.claude.com/docs/en/build-with-claude/prompt-caching)
(checked 2026-09-19). Structural prefix tests establish eligibility, not actual
provider hits: minimum sizes, expiration, routing, and model capabilities still
matter.

A summary on the model that made the last call keeps that prefix
identical and appends the compaction request (see [compaction](#compaction)). It keeps the tool
choice, since changing it invalidates Anthropic's message cache, so a reply
that calls a tool is rejected and billed rather than prevented; how often
models comply, and the hit rates providers give it, are for the
[evaluation](LONG_TASK_EVAL.md) to measure. A summary request of its own,
on another model or for a catch-up step, has different instructions and
must not be assumed to reuse the agent's cache.
Measure agent calls and summarizer calls separately, then total input/output,
cache reads/writes, latency, and objective task quality. The old evaluation lacks
successful summarizer usage and cannot establish total compaction cost.
