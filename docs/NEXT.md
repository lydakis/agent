# Next decisions

This is an investigation queue, not a commitment to build every capability.
No further Errand demonstration or feature work is needed for this question.

The [measurement tools](BENCHMARKS.md) now exercise Pi's real agent/model packages
and a shared Codex app-server against the same synthetic Responses endpoint.
Every request is checked for retained conversation history. The bounded matrix
varies simultaneous agents and history length. Source ownership maps for Pi and
Codex are recorded in RUNTIMES.md. The custom Rust core now runs the same
streaming workload. Continue reusing standard infrastructure and profiling tools.

The [first matrix](MEASUREMENTS.md) passed through 32 simultaneous streams for
both engines. George subsequently selected a custom Rust harness as a performance
engineering project. The [prototype](RUST_PROTOTYPE.md) implements the bounded Bob
scenario and shared streaming core. The [new screen](RUST_MEASUREMENTS.md) compares
all three engines, with unequal feature footprints. The [comparison contract](COMPARISON_CONTRACT.md)
now prevents treating these as efficiency rankings. The [durable Rust screen](LIFECYCLE_MEASUREMENTS.md)
measures the service and tool workload separately.

## 1. Compare execution cores

Compare Codex app-server, Pi's separable agent/model packages, and the smallest
new loop that meets the fundamental contract. Rust is the selected language for
that experimental core. A Codex fork is an option, not the default decision.
Use OpenCode and Claude as additional references where they answer a specific
ownership or provider question; avoid an open-ended survey before measuring.

Deliverable: a small source-backed ownership map and capability matrix. It must
show which resources are shared, which are per session, which are per turn,
and which remain unknown. Trace context copies, provider connections, scheduling,
tool/MCP lifetimes, history retention, and event delivery. Separate code verified
at pinned revisions from package documentation. If existing components meet the
performance and behavior requirements, reuse them.

## 2. Freeze a narrow software contract

Freeze the minimum operations for named identity, submit/resume, inspect/follow,
steer/interrupt, and checkpoint-based historical forks. Decide who owns history
and which boundaries are resumable. Initial tool policy is full access, with
one policy hook before execution. Keep programmatic input requests extensible;
an approval UI and a rich permission language are deferred.

Deliverable: a controller creates Bob, completes several turns, forks an earlier
checkpoint as Bob-alternative into a caller-supplied workspace, and continues
both branches independently. It reconnects from an event cursor, resumes the
same identity after release/reload, and receives explicit errors for a missing
session or invalid fork point. State where history lives and who owns its
lifetime. A conversation fork must never imply a filesystem fork or duplicate
historical tool side effects.

## 3. Establish the performance case before product scaffolding

Define numeric acceptance criteria before interpreting measurements. Build a
deterministic synthetic streaming provider and tool fixtures to isolate harness
overhead without paid model calls. Use a bounded concurrency ramp with explicit
memory, process, and run-duration limits; report achieved active concurrency
separately from configured or queued work. Measure the fixture's own resource use
separately, and flag candidates that cannot exercise the same workload.

Vary history length, fork count, stream chunk size, tool output, and follower
speed. Measure memory per loaded/active agent, CPU per event/turn, network bytes
and connection reuse, tail latency, and teardown. Include shared history retention,
slow consumers, cancellation, and recovery. Compare equivalent durability,
permissions, contexts, and tools, including total descendant resource costs.
Keep native headless CLI execution as a baseline alongside shared engines.

Deliverable: an adopt/reuse/fork/build decision grounded in active resource cost
and the feature contract. Synthetic results do not establish real-provider
capacity or model quality. Follow with small real-provider checks under a stated
call/token/spend cap. Agree on a concrete budget before large or open-ended paid
runs; thousands of active agents is not an excuse to launch a costly fleet now.

## 4. Extend the measured Rust slice

Use the measured boundary to implement the smallest core with durable identities,
branchable history, tool dispatch, cancellation, and bounded structured events.
The first slice may own the model/tool loop. Start with one model provider, then
validate a second before freezing the provider interface. Preserve provider
details and advertise unsupported capabilities. Use supported authentication and
the documented full-access policy within caller-supplied host permissions.

Add behavior tests for independent branches, retained shared history, exact
resumption or explicit failure, stale steering, tool-call policy correlation,
cancellation, and replay gaps. Use the synthetic workload as a repeatable
performance regression fixture. Human-readable logs remain a thin optional view.

## Immediate queue

Sonny links (#1492, 2026-12-02): the runtime routes owned call and reply
payloads through the local socket and SSH envelopes. Small lines encode and
decode inline. Large lines share up to two codec workers per process. A
sender reserves space before encoding and charges the queued buffer until it
is written. Both ends enforce the 48 MiB limit including the newline. Browser
uploads acquire a slot before the files are read. Saves stay on disk until
the commands finish and their reply has a slot. Fitting that reply counts
base64 lengths and includes the notices for files left out.
The [link transfer screen](../bench/link_transfer.py) times independent socket
challenges while the relay forwards synthetic uploads and saves. With 40 MiB
in each direction, challenge p99 fell from 1.88 ms to 0.63 ms on Linux.
[Matched measurements and workload](DAEMON_MEASUREMENTS.md#sonny-link-transfers-1492).
With four links to one tool host and three concurrent file transfers, an
independent file call had a 9.19 ms p99. The sampled busy relay spent 63% of
its CPU decoding and encoding JSON. A raw-forwarding prototype can now be
compared against this workload. The file reply worker also has a 40 MiB
base64 string copy that can be removed independently.
[Multi-link measurements](DAEMON_MEASUREMENTS.md#sonny-small-calls-during-concurrent-link-transfers).

The [Prime Intellect investigation](PRIME_INTELLECT.md) adds Prime Agent as a
long-history reference and Verifiers v1 as a candidate evaluation adapter. It
does not establish resource measurements or change the selected Rust core.

The [FX native screen](FX_MEASUREMENTS.md) adds a pinned embedded-core baseline
and possible upstream benchmark contributions. Gateway/Responses protocol and
resident feature differences remain explicit; this does not change the selected
Rust experiment or establish parity for durable/tool-equipped agents.

The [Pi Durable baseline](LIFECYCLE_MEASUREMENTS.md#pi-durable-baseline)
(2026-10-02) is the first other engine on the durable lifecycle screen, at
matched `synchronous=FULL`. It is exploratory: event replay, commit
granularity, and event delivery differ, as listed in the comparison contract.

Implemented: explicit comparison profiles, sanitized benchmark failure codes,
opt-in bounded shell execution with process-group cancellation, bounded request
startup, and a Rust-only
lifecycle/feature screen. Historical measurements remain labeled exploratory.

The first Interrogate review is complete. Its four accepted fixes cover canonical
store ownership, byte-bounded replay, duplicate reconciliation under admission
pressure, and selected provider-credential filtering for tools. Before expanding
the protocol, also settle durable/live event alignment, slow-consumer handling,
store versioning, and total versus idle provider deadlines. Unknown tool
outcomes are explicit results in history; they never disable the named bot.

The 2026-09-14 slice (daemon, `agent` client, two provider families, file
tools, per-turn workspace and model, review fixes) is described in
[RUST_PROTOTYPE.md](RUST_PROTOTYPE.md), with measurements in
[DAEMON_MEASUREMENTS.md](DAEMON_MEASUREMENTS.md) and the bounded live check in
[OPENAI_SMOKE.md](OPENAI_SMOKE.md). Git history carries the per-fix detail.

Implemented next: deferred tool results (`wait` as a tool, a protocol op, and a
CLI command; `shell` `background`; turn and process handles with durable
process results; parked turns that survive restart and resume their remaining
calls) and the three configurable daemon limits in place of fixed constants; see
[RUST_PROTOTYPE.md](RUST_PROTOTYPE.md#deferred-tool-results). Still to measure:
bytes per parked turn versus per live process, on the lifecycle screen.

1. Done: the [live fleet check](LIVE_FLEET.md) submitted batches of up to
   1,024 bots on gpt-5.6-luna and 256 on Sonnet 5 through one daemon. With
   sharded HTTP/2 connections and no startup bound, the 1,024-bot luna batch
   reached 805 overlapping turns, 1.924 s median turn latency, and 41.23 MiB
   peak daemon RSS. The Sonnet batch reached 256 overlapping turns with
   2.050 s median latency. These bursts do not establish those costs at
   1,024 simultaneous provider streams. Failures included one 503 per
   1,024-bot run and a burst of transport failures whose cause was not
   captured; transport failures now retain their cause chain as detail.
   A [sustained run](LIVE_FLEET.md#sustained-load) of 64 bots for five
   minutes (9,050 turns, 60 model calls per second) showed no drift in daemon
   memory, threads, or open files and no provider rate limit; the store grew
   2.8 KB per turn. Retention is now explicit: `delete` frees a bot and its
   exclusive history, `prune` keeps the newest N turns' records, and
   a bot's `keep_turns` setting applies prune after every turn; see
   [RUST_PROTOTYPE.md](RUST_PROTOTYPE.md#retention) and the measured growth in
   [LIVE_FLEET.md](LIVE_FLEET.md#retention-under-sustained-load). What still
   grows per turn is the original transcript. Context compaction does not
   shrink that stored history; lossless storage work is item 38. Next at
   scale: hours rather than minutes.
2. Done: stored history is unbounded; each request carries a
   [context window](RUST_PROTOTYPE.md#long-history-and-context-windows) of
   whole turns with a persisted, hysteretic start, an explicit omission note,
   and a `history` tool that reads any earlier turn by ordinal along the
   lineage. [Measured](DAEMON_MEASUREMENTS.md#long-history) at 1k, 10k, and
   100k stored items with a fixed 64 KiB window. Remaining: compaction, in
   the layers of the [compaction plan](LONG_HISTORY.md#compaction-plan):
   first elide old tool results into artifact stubs (no model call), then a
   pinned agent-owned note the model rewrites with what it will need, and
   only if the task-quality evaluation (item 15) still fails, incremental
   model summaries as versioned context views that forks bind to. Read the
   prior art named there first (Prime Agent, Pi, Codex, Claude Code, FX).
   Every layer is measured on the same long conversation for tokens per
   turn, cache-hit ratio (item 13), compaction cost, and task quality; a
   compaction that rewrites the prefix every turn can cost more in cache
   misses than it saves in tokens. Also remaining: checkpoint indexes so
   forks and reads of very old turns stop walking node metadata.
3. Done: store scale, in two steps. First, the
   [query-plan audit](DAEMON_MEASUREMENTS.md#query-plan-audit), covering
   93 runtime statement variants, found four full scans by unindexed `status`;
   schema 12 added partial indexes on the active statuses. Second, the
   [store-scale screen](DAEMON_MEASUREMENTS.md#store-scale): one store grown
   to 1 GB and 10 GB across 4,104 bots. In the corrected mixed workload,
   startup, recovery, and bounded paging took tens of milliseconds; sampled
   daemon RSS peaked at 55.7 MiB. A heavy text turn averaged 8 ms of storage
   work with a 7.24 MiB request body, at at most eight concurrent heavy turns.
   Deleting a bot with 596 turns and 298 shell outputs blocked the storage
   worker for 693 ms. Cache state was uncontrolled; this is not a cold-cache
   or capacity claim. Both stalls are addressed by items 29 and 30. Still
   open: the WAL under hours of writes (item 16).
4. Done: the [ten-thousand-bot screen](LIVE_FLEET.md#ten-thousand-bots)
   through the protocol. Synthetic: 10,000 bots created in 1.5 s, all
   submitted with 1,024 in flight throughout at 1,470 turns per second,
   5,000 parked on one anchor for 0.8 KB each, a restart with 840 in flight
   ready in 154 ms. The [heap profile](DAEMON_MEASUREMENTS.md#heap-profile-at-the-fleet-peak)
   at that peak attributes 34 MiB live: three quarters is HTTP/1.1
   per-connection state that real HTTP/2 providers do not incur, the
   daemon's own per-active-turn cost is a 3.1 KB task future, and RSS
   exceeds the live heap by about 25 MiB of allocator retention and mapped
   code. Live on gpt-5.6-luna the burst spent this organization's
   allowance, 5,000 requests and 4,000,000 tokens per minute, in five
   seconds; 8,039 of 10,000 turns were refused, and the provider's edge
   reset streams en masse, which the HTTP/2 client's flood protection turned
   into whole-connection failures. In-stream rate limits are now
   `provider_rate_limited`. The next fleet run should follow item 10, not
   precede it. The shaving order, if a workload ever needs it: the turn
   future's size, HTTP/1.1 buffers only for such a provider, then the
   allocator.
5. Done, and smaller than first written. Background commands accepted but
   not started are bounded by the process bound itself: one counter and one
   comparison, `capacity_exhausted` as the tool result beyond it, the count
   in `stats`. The operating system bounds processes; it never sees this
   line, which is the only reason the daemon has to. The durable dispatcher
   is not built: nothing measured needs a backlog that survives restart, and
   it would be a subsystem. `timeout_ms` stays a bound on running time, since
   the line is now bounded by count rather than by the clock. Context
   read-ahead batches are capped at 256 KiB as well as 64 items. Regression:
   one process slot, a running command, one in line, the next refused, the
   accepted ones resolving in order.
6. Done: [fleet controller ergonomics](RUST_PROTOTYPE.md#fleet-controllers).
   `follow` with `bot: "*"` subscribes one socket session to every bot with
   replay from a store-wide cursor; `wait` with `any: true` answers on the
   first resolved handle and leaves the rest valid, in the op, the tool, and
   across restart; `stats` reports sessions, turns against their bounds,
   daemon-wide in-flight requests per shared client shard, every pool's
   learned allowance and level, store and WAL size, the storage worker's queued versus running
   time, and the handle registry. CLI: `follow --all`, `wait --any`, `stats`.
   The bench drivers can now read the daemon instead of sampling it; moving
   them over is a follow-up when one is next touched.
7. Done: a running daemon is never silently different from what a client
   asked for. The client compares every daemon-scoped value it stated with
   the daemon's `ready` and fails with `daemon_configuration_mismatch`
   naming each difference. The store no longer binds a provider set or
   toolset at all: providers come and go between runs, and a bot's provider
   is checked by family before admission and again before queued work starts.
8. Done: [delivery modes](RUST_PROTOTYPE.md#delivery-modes) on `submit`.
   `reject` is the old behavior. `queue` is a durable turn row in `queued`
   or `ready` state, started by the service when the bot and a slot are
   free; the line is per bot in submission order, one ready head per bot,
   and ready heads start oldest first. `steer` is a queued row the running
   turn absorbs at its round boundary as a user item, finishing the steer as
   `steered` with `into`; a steer that misses the last boundary starts as a
   turn. Both survive restart. Not built: a way to flush a bot's whole line
   in one call, and a per-bot cap on queued work; `turns` lists the line
   and `interrupt` ends one entry at a time.
9. An ACP bridge: a separate process speaking the Agent Client Protocol to an
   editor or agent client on one side and the daemon's socket protocol on the
   other, with no daemon changes. Create, submit, streamed text and thinking
   deltas, tool events, interrupt, and resume are all already in the
   protocol. This is the human way in; software keeps the protocol. Queued
   here because it is wanted soon, not because it changes capacity.
10. Done: [pacing and retries](RUST_PROTOTYPE.md#pacing-and-retries), the
    flood-control slice. Per-provider, per-model pools learned from the
    providers' own rate-limit headers, a fair FIFO gate at the model-call
    boundary, estimate-then-correct token accounting, refusals that hold the
    pool rather than fail the turn, bounded retries at the call boundary
    with backoff and spread, `retries` and `paced_ms` per turn, and 64
    streams per connection. The [matched follow-up](DAEMON_MEASUREMENTS.md#pacing-review-fixes)
    records CPU, memory, latency, and measurement noise after the review fixes; the
    live ten-thousand-bot rerun is recorded in
    [LIVE_FLEET.md](LIVE_FLEET.md#ten-thousand-bots-paced). The original
    design notes follow. Provider failure policy and pacing, the flood-control slice. 503s and one
   burst of transport failures each became a failed turn for the caller to
   resubmit. The fundamental concept is per-provider pacing: a rate and an
   in-flight cap per provider that every call, first attempt or retry, passes
   through, so one scheduler spaces the fleet deterministically instead of
   thousands of agents retrying in lockstep. On top of it: a model call that
   fails before any tool ran has had no effect and is retried by construction
   with exponential backoff bounded by attempts and total time; one that
   fails after a tool ran is not, and stays a failed turn. A 429 with
   `Retry-After` drops that provider's pace to zero until the time passes,
   with queued turns waiting rather than failing; a 429 that signals an
   exhausted quota rather than a rate, or one with no `Retry-After` that keeps
   recurring past the backoff bound, fails the affected turns promptly instead
   of pausing forever. A restart with thousands of resumable turns ramps
   through the same pace instead of firing at once.
   Jitter is only needed where daemons are the independent clients, several
   hosts on one provider key, and a small random spread on retry and resume
   delays covers that. No rate limit has been reached yet; the 10,000-bot
   screen may find one, and that run should come first so the policy is
   shaped by an observed limit: gpt-5.6-luna on this organization allows
   5,000 requests and 4,000,000 tokens per minute, reported inside the
   stream as `rate_limit_exceeded` with "please try again in N ms" in the
   message and no header; the pace has to parse that. Retries happen at the model-call boundary,
   never by replaying a turn, and are observable: attempt counts, provider
   request ids, and retry delays in the turn record. Leaving retries off by
   default is acceptable while the policy is new.
11. Done: `process_lost` means supervision ended. The recovery text now
    says the daemon no longer owns the process and never records its result,
    that a hard kill of the daemon leaves children running, and that a
    controller must not read the code as permission to start conflicting work
    in that workspace. The restart test kills only the daemon and observes the
    background command's write landing afterwards, not just the recovered
    handle's status.
12. Done: retention intersections. A late retry of a deleted bot's request
    answers `bot_not_found`, stated in the retention section. An artifact
    read for a turn retention has emptied answers `artifact_pruned` for the
    producing bot and for a fork whose transcript holds the output node,
    through the protocol operation and the model's `read`; the transcript
    nodes that retention keeps decide it, so `artifact_not_found` and
    `turn_not_found` keep their meanings. Deleting the producer after a fork
    inherited its output answers the same way. Still open from the item:
    retention and expensive historical reads in bounded pieces on the storage
    thread; the operation histograms from item 27 show where they wait.
13. Done: [cache-hit accounting](DAEMON_MEASUREMENTS.md#cache-hit-accounting).
   `cached_input_tokens` and `cache_hit` per turn and per bot, and
   daemon-lifetime totals in `stats`. The live check on luna and Sonnet
   (0.72 and 0.85 overall) shows the ratio is set by how often
   the window start moves: every move is one full-miss turn, the turns
   between hit at 0.91 and 0.95. A lower hysteresis target would
   raise the ratio at the price of less average context; that is item 15's
   call, so the three-quarters rule stays until the quality evaluation
   exists.
14. An exploratory [mass interrupt screen](DAEMON_MEASUREMENTS.md#mass-interrupt)
   measured terminal events for a thousand bots in 0.2 s mid-request and
   0.8 s with shell commands. Repeat with tracked process identities before
   claiming that every child has stopped. The screen exposed a
   contract gap: stopped bots refused further work. Cancellation and crash
   recovery now close unanswered calls with honest results and keep the same
   named bot usable. Planned calls are cancelled; executing calls without a
   committed result report `tool_outcome_unknown`, including that execution
   may still be running. Nothing is automatically retried. Version 20 repairs
   previously blocked bots once at store open. Automatically continuing
   crash-interrupted model work remains a separate policy decision; explicit
   stops must stay stopped.
15. Make context management accountable for task quality, not only cost. The
   window, the omission note, and the `history` tool answer whether context is
   cheap to build; they do not answer whether the agent finishes correctly
   when what it needs has left the window. Build a small evaluation where a
   constraint appears early, enough work follows to push it out of the window,
   and a later decision depends on it; measure whether the agent retrieves it
   and acts on it, not whether the bytes are reachable. Run it before and
   after compaction lands, since compaction changes what the model sees.
   Summaries stay versioned context views, never replacements of history, and
   historical forks bind to the view valid at their checkpoint.
16. The [mixed-workload soak](DAEMON_MEASUREMENTS.md#mixed-workload-soak)
    ran sixty minutes with 192 bots in seven roles on the synthetic
    provider: 224 thousand turns, 1,771 compactions, interrupts, forks, and
    injected failures, no failed turns, flat daemon memory (36.6 to 36.8
    MiB), and a SIGKILL restart with 16 turns in flight. The original slow
    followers did not throttle and its replay check could accept missing
    events. Both observers are corrected; repeat the long run before
    claiming backpressure coverage or stream equality. The store grew
    21.7 MiB per minute, predominantly history retained by design. Combined
    reader/writer execution time does not establish writer saturation;
    measure them separately before claiming a capacity limit. The other
    half, real repository tasks with objective tests, is now item 36.
17. Provider interface: decide whether cross-family handoff (thinking rendered
    as text, tool history preserved) is worth a translation step, then freeze
    the adapter contract.
   Separate runtime byte limits from model-context budgeting, and replace the
   fixed Anthropic output ceiling and the `legacy_thinking` name-prefix match
   with a small per-provider, per-model capability configuration. Preserve
   native provider state; do not force every family into identical semantics.
   [Bedrock](BEDROCK.md) is now a binding: `bedrock` and `bedrock-openai`
   sign with SigV4 through the AWS credential chain, and the two rules it
   broke were fixed in place (Claude names are read inside Bedrock ids, and
   `--max-output-tokens` reaches Anthropic's `max_tokens`). Both fixes are
   still name- and flag-shaped; a per-model capability table would absorb
   them. Live runs on 2026-09-25 carried every current feature over on
   Mantle and runtime, for Claude and GPT-5.6, except server-side fallbacks,
   which Bedrock refuses.
18. Extend measured tools and recovery semantics, slow-reader and
    sustained-load tests. Profile CPU/allocations to explain regressions;
    compare matched revisions.
19. Add equivalent lifecycle adapters for Pi/Codex only where native semantics
    can satisfy the same contract. Unsupported guarantees remain an explicit
    gap.
20. Done: the daemon supplies no implicit agent behavior. The split that pays is mechanism in the daemon and policy
    in the client: anything that must be true for every client at once
    (durable truth, shared pacing and pooling, processes, cancellation, the
    model and tool loop, the per-turn invariants, resource limits and
    protocol defaults) stays in the daemon; anything that is an opinion
    about an agent belongs to whoever is asking. Rendering, the delivery
    default (`AGENT_DELIVERY`), and configuration judgment (item 7) already
    live in the client. Three opinions remain in the daemon, and each is
    also a configuration axis that can mismatch. The distinction to keep is
    choosing a value versus retaining it: once a bot exists its model,
    instructions, and tools are durable with it, and resuming or forking it
    never depends on the environment of whichever client connects next.
    Model and instructions are already retained in the bot's row, so those
    two moves only change who supplies the value: `create` always names a
    model (the CLI keeps the user's in `AGENT_MODEL`) and always sends
    instructions. Tools are the real change: today they are daemon-wide,
    so the daemon should register the universe of tools at start and each
    bot select its set at `create`, durably, with the schemas the model
    sees filtered per bot and the selection enforced at dispatch, not just
    hidden from the model; definitions stay shared, never copied per bot.
    Heterogeneous fleets need this anyway, and it retires the toolset
    mismatch check. Afterwards daemon configuration is store, socket,
    providers, and limits; everything about an agent is stated per bot or
    per turn. Two slices: explicit model and instructions first, then
    durable per-bot tool selection. Two cautions bound this: client-side
    work is paid per invocation, and every bot's shell tool that runs
    `agent run` is a client, so shared mechanisms must not move and the
    measurement is daemon plus clients plus tool processes, including
    frequent CLI invocations and detached execution; and the screen, not
    the principle, decides whether a move was free. Removing a default
    string saves little; the benefit is heterogeneous bots sharing one
    runtime and its connections, with any performance change demonstrated,
    not assumed. (Refined with Astra's review of the item.) Done in two
    slices: `serve` takes no model, instructions, or tools; `create`
    requires all three; the CLI resolves them from `--model`/`AGENT_MODEL`,
    `--instructions`/its built-in text, and `--tools`/its default set; a
    bot's tools are shown to the model and enforced at dispatch, with
    definitions held once and encodings once per distinct selection. The
    daemon's configuration is store, socket, providers, and limits.
21. Done: durable events are published by the storage worker in commit
    order, through one publisher, with turn outcomes for waiters behind
    the events that end them. Tasks and the service no longer publish or
    resolve waiters, the absorbing turn's cancellation guard is gone, and
    a `*` follower's cursors rise strictly and equal the replay. (From the
    second Astra Pro review.)
22. Done: each live turn carries its own steer flag; a boundary with
    nothing waiting is one atomic swap, and one bot's pending steer costs
    unrelated bots nothing.
23. Done: strict steering with `expected_turn`, `agent run --delivery
    steer --turn N`.
24. Done: [paced turns and active slots](DAEMON_MEASUREMENTS.md#paced-turns-and-active-slots).
    Measured first: when a throttled provider's retrying turns filled
    `--max-active`, a healthy provider's queued turns did not start at all.
    Now a turn whose pool is closed by a rate limit for 250 ms or more
    parks at the model-call boundary as a durable `paced` row with a resume
    time, holding no task and no slot; the service resumes it when due and
    it re-enters the model call. Admission waiters park too, including those
    already queued when the pool closes. The unfinished call's attempts and
    retry-time budget persist across parks and restarts; cumulative turn
    retries stay separate and count only dispatched retries. No second scheduler.
    The pending-submission bound followed as item 31.
25. Done: pacing inputs per provider. The pool key is the family's
    (dated snapshots share their alias's pool); the estimate is a cost with
    input and output shares, paced per dimension the provider publishes
    (Anthropic's input and output token limits alongside the total).
    Unknown pools admit freely within caller-selected local resource limits;
    reported limits and 429s supply pacing feedback. No hidden cold-start cap.
    No model registry: a shared quota the provider does not name is still
    corrected by every response's headers.
26. Done: absorption against context capacity. A boundary takes steers only
    while the running turn's own items plus each encoded steer stay within
    the window's three-quarter target of the context budget; the rest stay
    queued and start as their own turns when the line moves, so a burst of
    large steers can no longer make the running turn fail with
    `context_limit`. A turn whose own tool outputs outgrow the window is
    still bounded only by the 64 KiB preview and the round limit; that
    belongs with compaction (items 15 and the context work).
    The [active-steering follow-up](DAEMON_MEASUREMENTS.md#active-steering-follow-up)
    found 3.9–6.4% higher daemon CPU with flat memory and increasing absorption
    cost as the current turn grows. [Indexed accounting](DAEMON_MEASUREMENTS.md#indexed-turn-accounting)
    now replaces those walks with fixed-count indexed lookups. The matched
    follow-up returns absorption time near the pre-budget baseline, with
    overlapping CPU and memory ranges; small CPU differences remain, so this
    is not a universal non-regression claim.
27. Done: storage counters by operation. Every store job is labeled by
    the method it performs, and `stats` reports per operation the count,
    queued and ran totals, the slowest run, and two fourteen-bucket
    log-spaced latency histograms, at one short lock per job. Totals and
    histograms come from one consistent snapshot, formatted outside the lock. The
    store-scale screen (item 3) reads them. (From the second Astra Pro
    review.)
28. Done: bot identities. A bot has a store-wide integer `bot_id`, allocated
    from a sequence and never reused after delete; `create`, `fork`,
    `resume`, `bots`, and `submit` report it and the `created` and `forked`
    events carry it. `submit` accepts `bot_id`, and `run --bot-id N`: a retry
    pinned to an identity the name no longer holds answers `bot_not_found`
    with the current identity in `detail`, so a recycled name cannot absorb
    a stale retry as fresh work. A fork is its own identity with an empty
    request namespace. One primary-key lookup per submission. (From the
    item 12 discussion.)
29. Done: [retention in bounded pieces](DAEMON_MEASUREMENTS.md#retention-in-pieces-and-the-storage-reader).
    `delete` and explicit `prune` run as series of storage jobs of four
    turns each, so other bots' commits interleave with a large deletion; the
    bot is marked `deleting` from the first piece and refuses work, and an
    interrupted deletion finishes at the next open. Closes the item 12
    leftover.
30. Done: a [storage reader](DAEMON_MEASUREMENTS.md#retention-in-pieces-and-the-storage-reader)
    connection on its own thread streams context items into model requests,
    so a long history's window is no longer read on the thread every other
    bot's commit waits for. Only byte-returning reads move; decisions stay
    on the worker.
31. Done: pending-submission bounds. `--max-pending` and
    `--max-pending-bytes` bound submissions waiting to start, daemon-wide,
    answering `pending_limit` before anything is written; the storage worker
    keeps the count and prompt bytes at each transition and recounts them at
    open, so admission and `stats` cost the store nothing. A first version
    used store triggers and cost 8% daemon CPU on the 32-agent screen and
    17% burst throughput on the ten-thousand-bot screen, so it was replaced
    before commit. Unbounded by default: waiting work is durable
    rows, and the bound exists for an honest admission answer, not memory.
    Performance follow-up: the [alternating comparison](DAEMON_MEASUREMENTS.md#alternating-follow-up)
    leaves a small CPU cost unresolved; do not call this performance-neutral.
32. Compaction, the context work. Slice one is done: the
    [evaluation](DAEMON_MEASUREMENTS.md#context-quality-before-compaction)
    from item 15, rerun on the corrected evaluator: luna honors the rule
    8/8 with it retained, 0/6 on the final file and 0/26 on fillers once
    the window has dropped it, and never called `history` in 266 turns
    although every request after the window moved named it. Read with the
    [survey](COMPACTION_SURVEY.md): the daemon already has the shape the
    research favors, whole old turns dropped and recoverable by number, and
    the failure is that the model cannot see what it is missing. The
    remaining slices, each measured with the evaluation:
    - Slice two, done: the [legible omission
      note](DAEMON_MEASUREMENTS.md#the-legible-omission-note). The request
      lists the omitted turns, ordinal and the first line of each prompt,
      newest first up to `note_turns`. Data, not an instruction. With the
      rule omitted, luna's final file went from 0/6 to 7/7 and half the
      conversations read turn 1 through `history`; the rest acted on the
      examples still in view, which the bare count had not made them do.
    - Slice three, done as a mechanism: the [carry-forward
      note](DAEMON_MEASUREMENTS.md#the-carry-forward-note), a `note` tool
      that writes or replaces a bounded text pinned ahead of the window,
      recorded with the tool result and versioned by its node, so forks
      bind to the version at their checkpoint. Offered to luna with no
      instruction, it was never called in 112 turns; the survey's finding
      holds here. Whether the client's default instructions should mention
      it is an open client-policy decision, to be made against that number.
      The fullness signal proposed for the omission note was not built:
      the listing already changed behavior, and a per-request status line
      would cost prompt-cache prefix stability.
    - Slice four, done: [compaction](DAEMON_MEASUREMENTS.md#compaction).
      Harness-triggered once the turns since the last summary hold
      `compact_at` percent of the context budget, at a round boundary: one summarizer call under the client's compaction
      instructions, the bot's own model or a client-named one of the same
      family, over everything older than a verbatim tail, the covered turns'
      user prompts kept verbatim within bounds, versioned at the head with a
      separate cut so forks remain independent and history stays intact. No
      instructions, no compaction; the CLI ships a default text. On the
      evaluation the rule never left the request and 41 of 41 summaries
      restated it. The original cost and cache figures excluded summarizer
      usage; rerun with corrected accounting before claiming total cost
      (needs provider keys; still open).
      Stable summaries now precede changing omission notices and forks restore
      their inherited context start. A backlog larger than the budget is
      [caught up oldest first](DAEMON_MEASUREMENTS.md#compaction-backlog-catch-up),
      one summary per round boundary, each filling the summarizer's budget;
      the walk that finds the oldest turns runs on the reader in 1,024-node
      pieces, and an ancestor index was declined because every append would
      pay for it. Jev was not used: its probes showed it answers the
      judgments, but not that it beats the static rule of keeping user
      prompts verbatim, and the daemon knows structurally when a boundary
      is stable. If Jev has a place it is in permission automation, now
      [item 45](APPROVALS.md). Still open: a real 8 MiB window over a long task, Sonnet,
      the summarizer's latency at size, and an evaluation that can see a
      summary dropping something the verbatim prompts do not carry.
    Items 16, 17, and 19 follow this; item 9 is deprioritized, since the
    socket-protocol client already covers the human way in.
33. Done: budget the effective context view, including the encoded summary,
    retained prompts, carry-forward note, omission listing, separators, and
    item counts. The configured envelope remains the hard input limit. Known
    output caps supply a soft completion-headroom estimate, capped at a quarter
    of the envelope; this is not model token budgeting (item 17). Either dimension
    can trigger compaction. The tail target shrinks
    with pinned overhead, the summarizer receives a byte target, and a candidate
    that expands the view or crowds out the active turn is rejected and billed.
    Retained prompt copies fit an encoded prefix budget, preserving history
    retrieval; its allowance uses indexed active-turn and bounded prefix reads.
    Compaction events report before/after usage and remaining headroom, negative
    while a backlog still exceeds the input envelope. Context metadata/prefixes
    are prepared once per round and reused across retries; the old separate
    unsummarized-span query is gone from the turn loop. Performance evidence is
    recorded in [the matched screen](DAEMON_MEASUREMENTS.md#effective-context-budgeting).
    Within-turn reclamation remains item 34.
34. Compaction inside a running turn. Cuts landed only at submitted-turn
    starts and the window had to hold the whole current turn, so one long
    autonomous task with many tool rounds in a single turn reached
    `context_limit`. Two slices done. [Deterministic tool-result
    elision](RUST_PROTOTYPE.md#tool-result-elision) (schema 29): answered
    results below a versioned floor go as stubs with their size, excerpts,
    and a `result/NODE` read reference; the store keeps every result whole,
    no call is split from its result, and forks bind the floor at their
    checkpoint. It runs before compaction at the same thresholds, and when
    the current turn alone overflows. Then [cuts inside a
    turn](RUST_PROTOTYPE.md#cuts-inside-a-turn) (schema 30): the summary
    cut may land at any model round after a completed tool exchange in the
    newest turn, with that turn's prompt kept whole ahead of the tail and
    the turn still running for its clients. Store costs of both are in
    [the measurements](DAEMON_MEASUREMENTS.md#tool-result-elision). A
    round that overflows before compaction is due forces a summary after
    the forced elision, and catch-up steps cut at rounds inside a turn too
    large for one step. A steer the turn had no room for is tried again at
    the boundary where elision or a summary makes some, rather than only
    after the turn ends, and, for a bot with a summarizer, against the
    whole budget once neither can. Catch-up steps and forced moves at one
    head extend the version made there until the view fits, unless a fork
    taken between them already sees it. Still open: steers absorbed before an in-turn cut are
    summarized, not kept verbatim like the prompt; and every window and
    planning walk traverses the item
    overflow pages because the metadata columns sit after `item`, where a
    covering index cut a probe of the walk from 4.0 to 1.45 ms, to be
    measured in the daemon before adopting. The evaluation of both slices
    on one task is item 36, and its acceptance cases are in
    [LONG_TASK_EVAL.md](LONG_TASK_EVAL.md). (From Astra Pro's compaction
    review.)
35. Thinking-prefix compatibility. Anthropic binds preserved thinking to
    the request prefix on newer accounts; a compaction rewrites that prefix
    and the summarizer replays native items under other instructions. Read
    the current contract, test both paths on the Anthropic family with
    prefix enforcement, and either drop invalidated thinking with the loss
    reported or use the documented handling, before Fable is offered
    compaction. Benchmark a provider-native compactor behind the versioned
    view while there. An elision move now drops only thinking written after
    its first newly stubbed result, so the prefix before that result stays
    cached. (From Astra Pro's compaction review.)
36. The evaluation that challenges the summary, and the soak's second
    half in one: a single substantial repository task on luna that crosses
    several compactions, with facts that live only in tool results (a
    discovered restriction, a failed approach and why, a measured number,
    an operation with an unknown outcome) and a requirement that a later
    instruction supersedes. Branch from identical checkpoints into full
    context, omission listing, elision, and summarization with the same
    tail, plus prompt-excerpts-only. Score next actions and final tests,
    repeated investigations, replayed side effects, and failures right
    after a compaction; record the context-view version with each model
    call; measure total input and output, cache reads and writes, and
    summarizer latency per correctly completed task. Compare a few
    threshold policies on it before changing the 75/25 defaults. First
    slice built: [`bench/long_task_eval.py`](LONG_TASK_EVAL.md) runs one
    synthetic repository task with those four facts and a steered
    correction, in a small-budget and a full-context condition from fresh
    starts, scored from the workspace and the events. In [live run
    1](LONG_TASK_EVAL.md#live-run-1) every bot kept the four facts; the
    one wrong answer came from a steer the runtime left queued, since
    fixed; compacting served 28% of model input from cache against 75%,
    and no summary request read any. Summary requests on the bot's own
    model now copy its last call, as Claude Code and Codex send theirs,
    and [run 2](LONG_TASK_EVAL.md#live-run-2) scored 3/3 in both
    conditions with 34% of summary input read from cache; per correct task
    compacting still sent twice the uncached input of full context on this
    short task, and the copies sent more uncached summary input than fresh
    requests. Built after item 34 landed (Astra's order): a large version
    of the task whose required steps print about 357 KB, run at a 256 KiB
    budget with the default tools (stubs alone make room), without `read`
    (summaries alone make room, with the copy and with a fresh-request
    measurement build), and at 4 MiB. Live runs 3 and 4
    ([record](LONG_TASK_EVAL.md#live-run-3)): 60 of 60 correct; the model
    kept its context under 83k tokens, so at 256 KiB 2 of 15 bots
    compacted, and at 128 KiB compacting cost more than full context; the
    copy cost the same per byte summarized as a fresh request at 128 KiB
    and less at 256 KiB (one summary), and half the copy arm's summaries
    at 128 KiB fell back to requests of their own after an oversized
    result. Each summary now estimates both from the sizes the store
    keeps and sends the cheaper, copying the call through the span's end
    when the view is over the limit, as Claude Code and Codex trim theirs.
    In [run 5](LONG_TASK_EVAL.md#live-run-5) the choice sent 10 of 11
    summaries as copies, catch-up steps included, at 0.093
    token-equivalents per byte summarized against 0.330 copying the whole
    call and 0.337 for requests of their own. Two of its 50 bots lost a
    steer that waited while one result in the newest boundary filled the
    room it needed; such a steer now goes in against the whole budget
    ([run 7](LONG_TASK_EVAL.md#live-run-7): 20 of 20 steers went in,
    against 18 of 20 on main). Next (Astra's order): a
    [sustained task](LONG_TASK_EVAL.md#the-sustained-task) that settles
    six closes in one turn, about 508 KB of required output, so the
    context outgrows 128 KiB about four times over; it scores each
    close's settlement and number, the whole task's cost, and each bot's
    time to finish. Its first live run
    ([run 8](LONG_TASK_EVAL.md#live-run-8)) never compacted: the model sent
    long outputs to files and read their tails, and 25 of 40 bots finished
    before the correction was sent. With each step read whole and the
    correction sent after two successful settlements
    ([run 9](LONG_TASK_EVAL.md#live-run-9)), 38 of 40 were correct and
    compacting took 39 to 45% less input per correct task than full
    context; stubs matched full context's median time but not its tail
    (530 against 383 s), and summaries only took 45% longer at the
    median.
    Still open: stub
    passes and cuts that break the cache on separate rounds; branching
    from identical checkpoints, the omission-listing and prompt-excerpts
    conditions, a realistic preamble, a task long enough that summaries
    run beside stubs, threshold policies, and enough trials to attribute
    differences in compactions and retrievals. (From Astra
    Pro's compaction review, and the remainder of item 16.)
37. Context construction cost, measured before built. Item 33 shares an
    encoded prefix across retries, combines window metadata, removes the
    separate `unsummarized_bytes` lookup, and avoids full-window construction
    for history reads. Each model round still rebuilds stable pinned blocks
    and reruns the omitted-turns walk. Compaction validation reconstructs
    before/after/minimum views on the writer. Planning runs on the reader,
    with catch-up walks yielding every 1,024 nodes. Measure
    the walk on long tool-heavy histories and ordinary-turn latency during
    simultaneous compactions with the operation histograms; only then a
    bounded cache of encoded prefix pieces keyed by family, summary
    version, note version, window start, and listing size, and one context-plan
    operation. (From Astra Pro's
    compaction review.)

38. Lossless storage efficiency: [targeted artifact compression and shared
    large prompts](STORAGE_GROWTH.md#targeted-runtime-follow-up) are implemented
    and measured with schema 26. The 1,024-turn growth probe falls from 79.23
    to 45.68 MiB with identical node payloads. Varied-output daemon CPU and
    text-turn tails improve; ordinary lifecycle tails are essentially flat,
    with small median/RSS costs recorded explicitly. Transcript nodes stay raw.
    Next investigate cold-history storage, then repeat the corrected hour-long
    soak with periodic table attribution. Preserve exact history, historical
    forks, recovery, and bounded paging; stored transcript growth is separate
    from model context compaction.

39. Tool calls that do not hold up the model. Prompted by Unreal Agent
    ([source](https://github.com/unreallabsai/unreal-agent/tree/b7c9bf1c5c2fa4127255c07727a7c8413e23944a)
    at `b7c9bf1c5c2fa4127255c07727a7c8413e23944a`, read 2026-09-23; its
    [announcement](https://unreallabs.ai/blog/unreal-agent/), 2026-09-22),
    a Go harness benchmarked against the same Codex and Pi baselines.
    Source facts: every shell call starts at once as a background
    operation; until it finishes the model sees a fixed "still running"
    tool result; the finished result replaces that placeholder if no
    request has carried it yet, and is otherwise appended as a second
    `function_call_output` for the same call id
    ([`builder.go`](https://github.com/unreallabsai/unreal-agent/blob/b7c9bf1c5c2fa4127255c07727a7c8413e23944a/harness/contextbuilder/builder.go)).
    Results that land together share one model call, a 1 s grace after
    each response lets quick calls finish before the next call, user input
    arriving while calls run starts a model call at once, and a heartbeat
    wakes the model after ten minutes of nothing but running calls
    ([`loop.go`](https://github.com/unreallabsai/unreal-agent/blob/b7c9bf1c5c2fa4127255c07727a7c8413e23944a/harness/coordinator/loop.go),
    [`preamble.md`](https://github.com/unreallabsai/unreal-agent/blob/b7c9bf1c5c2fa4127255c07727a7c8413e23944a/harness/contextbuilder/prompts/preamble.md)).
    Its post claims up to 40% lower cost than Codex at equal or better
    pass rates; that is their documentation claim, and it mixes this with
    a 1.4 KB preamble, three tools, and no subagents without attributing
    the saving. Here, by contrast, a response's calls run one at a time, a
    background shell's result reaches the model only through a `wait`
    call, which costs a model round, and a steer waits until every call in
    the round is done. Two slices, each measured against the current loop:
    - Overlap the calls of one response that the runtime can show are
      independent: reads, and writes or edits to distinct paths. Tool calls
      carry no dependency metadata and a shell command's effects are
      unknown, so shell calls and anything touching a path an earlier call
      in the response touches stay in call order; the model already opts a
      shell into overlap with `background=true`. Results are recorded in
      call order. Today only shells take a process slot, and a read
      allocates up to the 4 MiB file limit, so overlap needs a bound over
      every tool, not only the process bound. A `wait` among the calls,
      cancellation, and restart mid-batch need defined behavior.
    - Done in part (2026-11-01, schema 77): a command no wait collected
      is told to its bot once no turn of its runs, as one steer from origin
      `background` naming each handle and how it ended, the output left
      for `wait` ([RUST_PROTOTYPE.md](RUST_PROTOTYPE.md#deferred-tool-results)).
      Still open below: the result itself, mid-turn, in the call's place.
    - Deliver finished background results without `wait`: the call's
      tool result stays the handle (the real result for both families),
      and the finished output arrives at the next boundary as an item
      naming the call. The Responses shape above is not portable:
      Anthropic Messages, and so Bedrock, requires each `tool_use` to be
      answered once, in the next user message. A turn whose model stops
      while its background calls run parks without a slot until one
      finishes or a steer arrives, rather than ending. A fork at a
      checkpoint where a call was still running inherits neither the late
      result nor a rerun of the process. That needs enforcement, not only
      transcript placement: `proc:N` resolves by process id store-wide and
      a finished result can be waited on again, so a fork can already
      `wait` on a handle in its inherited history and receive its source's
      result. Scope process handles to the bot that started them, and
      answer an inherited one as unavailable. Compaction that covers the
      call before its result arrives must leave the late item legible.
    Measure with the synthetic provider and tool fixtures: model rounds,
    billed input, cached input, and output tokens, wall time, and daemon
    CPU and memory, on tasks with several independent commands of mixed
    duration, with and without a preamble sentence asking the model to
    issue independent calls together, since the gain depends on the model
    doing so. Ramp active bots against the shared bounds and report p95 and
    p99 turn and model-boundary latency and per-bot fairness, since one
    turn holding several slots can speed itself up by delaying others. A
    run counts only if it completes the same calls with the same tool
    results, filesystem effects, and final answer as the current loop;
    anything else fails the comparison rather than ranking as cheaper.
    Then a small real-provider check under a stated spend cap.
40. Done: the ChatGPT plan through Sign in with ChatGPT (2026-10-20). The
    `chatgpt` provider used to borrow Codex's `auth.json` and call
    `chatgpt.com/backend-api/codex`, which OpenAI's Sign in with ChatGPT docs
    (read 2026-10-20) now say not to use. `agent login chatgpt` signs in
    from the CLI's own process, never the daemon's, and writes
    `~/.agent/chatgpt.json`; the daemon calls `api.openai.com/v1/responses`
    with its token and is the one process that refreshes it, since refresh
    tokens are single-use. The daemon and CLI need no app and no Codex. The
    plan's usage limit ends a turn as `provider_quota_exhausted`, and the plan
    refuses `max_output_tokens`, so it is not sent. Design and sources:
    [RUST_PROTOTYPE.md](RUST_PROTOTYPE.md). Open, on a real plan: prompt-cache
    hit rates at this endpoint without the backend's `session-id` and
    `x-codex-turn-state` affinity (both still sent; the turn-state token and
    its stored column go once a live run shows the endpoint never returns
    it), `responses-ws`, and the model ids `/v1/models` lists. Anthropic
    subscription use is deliberately not attempted: the account is George's
    and the terms do not allow it.

40. Responses over WebSocket, measured before kept. OpenAI's WebSocket mode
    keeps the latest response per lane in a connection-local cache, so a
    `store: false` call can send `previous_response_id` and only the new
    items; Codex uses it by default for API keys and the ChatGPT login.
    OpenAI reports about 40% faster loops of 20 or more tool calls, which is
    their claim, not ours. The prototype is built: family `responses-ws`,
    one connection per bot, delta input only when the request extends the
    previous one exactly, the full input on every other case including
    `previous_response_not_found`; the store stays the only history. HTTP
    stays the default. Next, the matched experiment in
    [WEBSOCKET.md](WEBSOCKET.md#measurement-plan): per-call bytes and time to
    first token, the turn-state token on the socket, then a synthetic
    resource screen with a synchronized loss of continuation state and a live
    screen on the ChatGPT plan. Before any default change, an
    [aggregate bound on full-send bytes](WEBSOCKET.md#a-bound-on-concurrent-full-send-bytes).
    Open: lanes to share a connection among bots, pacing without per-call
    headers, and HTTP after a failed upgrade.
41. Several daemons, moving bots, and watching them: the
    [provisional roadmap](MULTI_DAEMON.md) separates shared durability,
    identity, admission, and execution-ownership contracts from later
    mechanisms. Nothing is built. The next implementation is
    [bounded observation within one daemon](MULTI_DAEMON.md#phase-1-bounded-observation-in-one-daemon):
    a separate observer reader, bounded admission and output through socket
    delivery, bounded live fan-out, and ordered replay handoffs. Behavior
    tests and the predeclared CPU, memory, and tail-latency gates come before
    summary reads and client digests. Store identity and multi-daemon clients
    follow; cross-store forks, drain/move, and group moves remain separate
    provisional phases. Their open design questions do not block observation.
    One daemon per user stays the default until a matched screen supports
    changing it. Placement, file copying, and transport remain with callers.
    Done (2026-09-29): step 1 of remote daemons (George approved the
    proposal's first step; the daemon is unchanged): a desktop window on a
    host from `~/.ssh/config`, through one ControlMaster per host that the
    app supervises, the host's own `agent start` over it, and its socket
    forwarded into `~/.agent/hosts/` (the app, since deleted).
    `agent start` now prints the socket it answered on and, for a daemon of
    another protocol, its ready line before failing; `agent shutdown` stops
    an older daemon by its pid. What reads files is refused by name on a
    host window, and swarms stay on this machine. Next: step 2, remote
    workspace reads: the client library's reads (policy compose, project
    file, branch, model list) as `agent` subcommands printing JSON, run over
    the host's master, so `/new`, New project and branches work on a host.
    Then step 3, several daemons in one window, with the phase 3 contract
    above. Not measured: the app over a real network link.
42. Done: three follow-ups from the review of the 2026-09-25 merges. The
    Responses prompt-cache key uses a store-instance namespace plus the
    bot's id, not a per-daemon nonce. The durable lineage is drawn once at
    store creation (schema 28); the namespace also binds it to the physical
    file, so an idle-exit restart keeps cache affinity while a live copy
    gets its own. Both values are announced in `ready`. This is cache routing,
    not the full copy/restore cursor identity contract in MULTI_DAEMON.md.
    Anthropic server-side fallbacks are a bot's choice
    (`--fallbacks`, inherited by forks), off by default, because a fallback
    answers with a model the caller did not pick; the Harbor adapter asks
    for it. Detached shell commands are bounded, with terminals, by `--max-lasting` (4 per logical CPU)
    and reaped as they exit, so they neither pile up nor linger as zombies.

42. Anthropic prompt-cache refreshes during long tool calls: built, then
    removed on 2026-11-07. Claude bots take the one-hour cache
    ([cache lifetime](RUST_PROTOTYPE.md#the-anthropic-cache-lifetime)), so
    the refreshes kept warm a cache few bots used, at the cost of a second
    request path in every turn. `--cache-ttl 1h` is built, with one-hour
    writes priced at their own rate.

43. Forking a running bot. `fork` without a checkpoint refuses a bot whose
    turn is running, and a model has no way to find a closed node to fork
    at. [The design](FORK_MID_TURN.md) forks at the newest finished round,
    which the store keeps current per running turn so a fork reads no
    transcript, and keeps the source's window start. It adds an optional
    allowed-tools list checked at dispatch, which a fork inherits and can
    only narrow, so a fork keeps its source's tool definitions and prompt
    cache. The daemon and CLI add no text for the fork, and a fork takes
    no instructions of its own: done, it is an exact copy. Done: a fork
    with no checkpoint starts at a running or parked turn's newest finished
    round, kept current in `bots.closed` so it reads no transcript, and
    keeps its source's window start; a bot waits only on background
    commands it started, and reads another branch's stored process output
    only through the wait result that delivered it (schema 36). Done: the
    allowed-tools list, `fork --allow`, which a fork inherits and can only
    narrow; a call outside it is refused at dispatch (schema 37). Next,
    measurement of the cache and of the fork-or-fresh rule, which is not
    in the preamble yet, then the app's side chat.

44. Storage commits on a slow disk. Done: the worker commits in groups,
    one sync for the jobs that queued together, and callers are answered
    after it ([measured](DAEMON_MEASUREMENTS.md#group-commit): at a 10 ms
    sync, 64 sustained bots went from 26 to 37 turns per second; level at
    the VM's native sync). Completions now commit from their turn tasks,
    allowing independent finishes to group without blocking the service loop.
    The bot remains durably busy until commit, and publication keeps commit
    order. Same-bot retention jobs cross a publication boundary; independent
    bots still group. The [completion burst](DAEMON_MEASUREMENTS.md#completion-scheduling-and-macos-flush-attribution)
    improves substantially; ordinary streaming tails remain mixed. A
    [fixed-work mixed-load diagnostic](DAEMON_MEASUREMENTS.md#fixed-work-mixed-load-diagnosis)
    completed identical work in 17–20% less time with about 9% less daemon
    CPU across two reversed-order pairs. Peak RSS was higher in one pair;
    the original timed soak's late slowdown remains unexplained. The
    [instrumented operational follow-up](DAEMON_MEASUREMENTS.md#instrumented-operational-follow-up)
    passed replay, compaction and restart checks without reproducing that
    slowdown. A concurrent admission probe confirms serial acknowledgements,
    but also exposed one storage failure. Safe SQLite codes now survive
    statement and group-commit failures; 81 diagnostic-build admission
    retries passed with disk-space capture, and a matched mixed-load screen
    found no material regression ([diagnostics](DAEMON_MEASUREMENTS.md#sqlite-failure-diagnostics)).
    The failure's likely cause is a full disk
    ([cause and containment](DAEMON_MEASUREMENTS.md#disk-full-cause-and-containment)):
    the host had about 150–250 MB free, the system log shows `ENOSPC` 22 ms
    after the failed commit, and one refused completion made the daemon exit.
    An injected full disk reproduces both paths on the current build. Each
    job's savepoint journal no longer spills to a temporary file (each
    admission wrote one), and a completion the store refuses is retried
    rather than ending the daemon. The original SQLite codes were never
    captured, so the cause stays an inference. Appends that store a reply
    are not retried; a turn whose reply cannot be stored still fails. Then
    admission and creation, where commits were about 82% of measured storage
    execution (job and commit time on the storage worker, not task time or
    daemon CPU) and the service awaited each commit before reading the next
    request. Now up to 32 admissions queue at once and share commits; each
    is answered after its commit, in request order, and any other request
    waits for them. A submission that may start a turn holds an active slot
    until answered, so a burst gets the answers it would one at a time.
    Acknowledgements, publication and provider execution stay after commit
    ([measured](DAEMON_MEASUREMENTS.md#admission-window): 32 simultaneous
    submissions answered in 5.3 ms instead of 47 ms, and 7.9 ms instead of
    131 ms at a 2 ms sync, with about a third of the daemon CPU; 64 sustained bots
    at a 10 ms sync went from 56 to 131 turns per second; a lone admission
    is unchanged). `stats` reports group sizes and each group's oldest wait,
    the evidence a group work or byte budget would need; none is added.
    Also done, then narrowed: on macOS the store set `fullfsync` and
    `checkpoint_fullfsync`, because a plain fsync there leaves commits in
    the drive cache. The per-commit flush doubled daemon CPU on the
    32-agent echo screen and added 60 ms to its tail, found by bisecting
    the two days after it landed, so it is off again; `checkpoint_fullfsync`
    stays to preserve WAL/database write ordering and consistency at
    checkpoints. An OS crash or power loss can still lose later acknowledged
    commits; daemon-crash survival is retained. Workspace writes have
    independent durability. See
    [the bisect](DAEMON_MEASUREMENTS.md#full-flush-bisect).

45. Approving tool calls. Every allowed call runs without a verdict today,
    and that stays the default. [The design](APPROVALS.md) adds two more
    modes, chosen per bot with `--approval` or `AGENT_APPROVAL`: `auto`,
    where a model judges every gated round with a few narrow questions
    and denies what is dangerous or unclear without asking anyone, with no
    rules in front of it (George, 2026-09-27), Jev or whatever model is
    configured, since often there is no Jev key; and
    `manual`, where a person or program answers.
    The daemon only gets an `approve` list of tools whose calls wait for an
    `answer` from any client, and an opaque approver tag: the request rides
    the plan commit, the verdict rides the call's start or its denial, and a
    verdict that has not arrived within a short hold parks the turn like
    `wait`. It has no rules, prompts, or model. It is oversight, not a
    sandbox. With every gated round going to Jev, one key caps an `auto`
    fleet at about 20 such rounds a second; each waits about 0.26 s at the
    median and costs about $0.0001. A labeled Jev run on 341
    calls (2026-09-26, $0.07) answered in 0.26 s median with no false
    allows, but at the starting thresholds it refused 23% of benign calls;
    tuned thresholds cut that sharply. Built (2026-09-26): the daemon
    mechanism and `manual` mode with `agent approvals` and `agent answer`.
    Built (2026-09-27): `serve_approvals` with its lease and the `denials`
    counts; then `agent approver` answering the `auto` tag from Jev or any
    model the daemon serves, `--approval auto`, and who wrote each prompt
    (`from`, `AGENT_TURN`, `prompts`). Measured (2026-09-27, George's
    Mac): on the 341 benign labeled calls, `gpt-6-luna` at low reasoning
    refused 9 to 11% and Jev 19%, with Jev about 17 times faster at the
    median (APPROVALS Measure item 4). Built (2026-10-25): OpenAI's
    Decisions API as an opt-in judge, `openai-decisions/gpt-6-luna`, which
    refused fewer benign calls than Jev at about 0.18 s median (Measure
    item 5); dropped 2026-10-30, unused. Next: a labeled set of calls that
    should not run, to measure false allows before thresholds are fixed. Later, not a
    priority (George, 2026-09-27): rules as an option for manual mode, a
    program answering a `manual` gate from a rule list, starting from the
    rules the design first proposed.
46. Done: the model that answered. Every `usage` event keeps
    `served_model`, the model the provider named in its response
    (Responses' `response.model`, Anthropic's `message.model`, and after a
    fallback the last attempt's, with each attempt in `models`), so a
    reroute or a snapshot behind the requested name shows, as Claude Code's
    records already do. It is kept even when it matches the request, so a
    call whose provider named no model stays distinguishable; the Harbor
    adapter counts those as `unnamed_calls`. The name is read in place
    during the parse and is one short string per event. Pricing stays on
    the requested name, which the price table knows and a dated snapshot
    may not ([the contract](COMPARISON_CONTRACT.md#task-comparisons)).
47. The desktop app's projects design (the "Agent App Concepts" prototype,
    2026-09-25 to 26). Compared with the daemon, CLI and app on 2026-09-27,
    nearly all of it is client work; the daemon learns nothing about
    projects, roles or swarms. Done: the model list. `~/.agent/models` is a
    config file clients read (the app, and `agent models`, which the preamble
    names so a bot starting a peer sees the same choices); `agent models
    --discover` writes a first one from the providers' own listings through
    the daemon's `provider_models`. Since 2026-11-07 every daemon start
    rewrites discovery's catalog, `~/.agent/models.discovered`, whole, and
    `~/.agent/models` is the person's own additions and `-` hides over it
    (George: discover on every start, never on a timer; one owner per file). Source read 2026-09-27: Codex (9db8162)
    refreshes its bundled catalog from the Codex backend's `/models`,
    OpenCode (b471c2b) and Pi (badlogic/pi-mono 2b0a123) from models.dev
    catalogs. The daemon never reads the list. Done
    (2026-09-27): the app shell (the app, since deleted):
    projects in the sidebar from coordinator bots and `.agents/project.toml`,
    a side pane with its own composer, the model chip, Send with queue or
    steer, one ⋯ menu, runs folded to one line. Done (2026-09-27): side
    chats, forks of a running or resting bot opened beside, with their
    source's tools in its folder: George (2026-09-27) wants them to edit,
    as the same agent asked something else at once, never read-only
    (the app, since deleted). Follow-up: `delete` and `fork` take only a name, so a
    delete or fork the app started can land on a bot recreated under that
    name meanwhile; both should take the bot's id, as `submit` does. The
    same holds for a model menu left open across such a recreation. And a
    `project.toml` another window writes between the app reading the folder
    and creating the coordinator is refused only after the coordinator
    exists; creation should re-check the file or remove that coordinator.
    A coordinator on a model other than its file's opens without a word.
    `created` and `forked` events carry no protocol family, so a bot on a
    provider the window has not seen marks that family's models "new agent"
    until the app reattaches. After a reattach, task cards inside the side
    pane show no latest line until opened, since only the main pane's peers
    are loaded.
    Done (2026-09-27): tasks in worktrees, as the app's opinion. Its
    coordinators are told to give an editing task `git worktree add` on
    `agent/NAME`, the folder's `.agents/setup`, and `run --new --agents
    --workspace`. A bot now keeps its folder: a message without
    `--workspace` runs where the bot is, one with it moves the bot there,
    and a fork starts where its source is (George, 2026-09-27); the app
    shows a worktree bot's branch
    (the app, since deleted). Follow-up: deleting a bot leaves
    its worktree and branch, which hold its work; the app should offer to
    remove them. Follow-up: the coordinator text continues a task by name,
    so a task deleted and recreated under the same name gets its messages;
    pinning continuations with `--bot-id` would refuse the replacement.
    Follow-up: the app learns a bot's folder from its record, so a move by
    another client shows after the app reattaches; and a project name with
    `..` cannot prefix a valid branch name, so project names should refuse it.
    Follow-up: a turn without a folder runs in the bot's retained one
    unchecked, as the daemon's fallback always did; a folder deleted since
    shows up as a tool spawn error rather than a refusal at submit.
    Done (2026-09-27): profiles. Everything a client reads is under
    `.agents` (George: one folder, the one the industry is converging on):
    skills as `.agents/skills/NAME/SKILL.md`, profiles as
    `.agents/agents/ROLE.md` with optional `description`, `model` and
    `tools`, both indexed for every composed bot; `--profile ROLE` starts a
    bot in one; the app's coordinator text is its shipped `coordinator`
    profile ([CLIENT.md](CLIENT.md)). Done (2026-09-28): swarms, first
    part (the app, since deleted): New swarm in a project's
    menu, a swarm folder in `~/.agent/swarms` with its board, its agents as
    ordinary bots with a budget share in the app's mode-specific profile, and a
    `post` tool (the app's executable) that steers a post into the agents
    working now and wakes only those it names; a Board and an Agents tab,
    stop and add. Follow-up: a post's author is the `AGENT_BOT` its shell
    names, which the daemon checks only as far as that bot having the named
    turn; a model could still post as another member, so the board should
    show a post as its author's only when the author's own tool call ran
    it. Deleting a swarm is not built. Done (2026-09-28): roles, the
    council and streams (the app, since deleted): a swarm is
    one board or a council of 3 (its first agents) that votes on proposed
    streams; you can decide any proposal; a stream's posts reach its own
    agents unless posted to everyone. Not built: curator digests, ✓ checks
    from real results, and ⚠ same-file edits from the v12 prototype. Done
    (2026-09-28): a swarm's mix, rows of an identity (a profile, such as a
    reviewer), a model and a share, dealt to whole agents; Start, Add and
    Stop as one call each to the app's Rust side, which undoes a failed
    start (Astra's review of #60); and each board line's `sent` count.
    Also: the agent count and the budget (in millions) typed; helpers an
    agent forks, named after it, counted in the swarm's tokens and stopped
    with it; the board saying 50%, 75% and 90% of the budget; and
    `swarm-flat.md` and `swarm-council.md` telling agents how to ask a peer's fork and check their
    usage. Also: a project's coordinator starts a swarm when asked, through
    a script the app writes (`~/.agent/swarms/start`), and Settings opens
    the coordinator's and swarm agents' roles as your own files. An edit
    reaches coordinators made afterwards; changing an existing bot's
    instructions would be a daemon operation, not built. Also: a helper
    whose maker was deleted still counts and stops, Stop holds the board
    so a post during it cannot leave the swarm half resumed, an agent that
    moves up into a council seat or a stream's lead is told, and
    `swarm.toml` is never written past its 1 MiB cap. A deleted helper's
    tokens used after the last look at the daemon's list are still lost;
    counting them needs the daemon to keep deleted bots' usage. Done (2026-09-29): explicit assignments and atomic claims, council approval
    before task execution, independent review records, stream departure and
    final handoff; publication is silent unless targeted or explicitly
    broadcast. Both modes decide their deliverable and completion criteria on
    the board, guided by the independently editable flat or council profile rather than task-type
    templates or a separate planning file. Peers can register assignments; council assignments still
    need votes. A final result records achieved, partial or failed separately
    from handoff publication, with evidence judged by the swarm. A read-only `status` operation exposes partial results and
    exhaustion. Budgets default to 10M per agent; usage events check member
    allowances during work at 50/65/80%, with reporting reserve in the role.
    No tool or filesystem restriction is added. Next: the same goal three ways (a flat board, council and streams, one
    lead) with equal models and budget, on George's Mac, comparing tokens,
    wall time, result, and deliveries from the board (Astra: in a flat
    swarm every post reaches every working agent, so 16 posting once each
    is 240 deliveries, each re-read as context); Keep. Approvals in the app wait: George runs
    with full access. Done (2026-10-10, S1 of the shipping plan, first
    part): swarms are a skill (the app, since deleted):
    `app/skills/swarm` holds the rules (`member.md`) and a Python 3 script
    that starts, posts, stops and folds the board over the daemon's socket
    under a `flock` on the board; the app's Rust engine, its
    `--swarm-post`/`--swarm-start` modes and `~/.agent/swarms/start` are
    gone, and the app runs the script. Measured first: a post through the
    script costs no more than one through the app binary (the app's notes, since deleted). Flat
    only for now: the council, its streams and its Settings role come back
    as a second skill. A swarm started before this has a `swarm.toml` the
    script does not read, so it is not listed.
    A fork into another provider stays out: history is provider-native.
    Done (2026-09-28): setup and settings, the first items of an app audit
    (Sol, 2026-09-28) George put before swarms. A draft stays with the bot
    it was typed for. A first run connects providers (keys, a ChatGPT plan,
    or Bedrock, one provider for Claude and its other models, with its
    region and AWS profile or API key) and lists what each offers; there is
    no default model (George, 2026-09-28): a project or agent is given one
    when it is made, from any provider, listed under its provider's name.
    Settings is the same screen (the app, since deleted). Follow-up: a change restarts the
    daemon and so stops running turns; a daemon that could take providers
    while running would not, but that is a daemon op for the app's sake and
    waits until restarts prove a cost. Follow-up: Settings shows the providers
    the app would start a daemon with; a daemon started from a terminal with
    other `--provider` flags runs providers it does not list until the app
    restarts it, and so does a second window on another store after the first
    changes settings. Asking the attached daemon instead means a
    `provider_models` call, which asks every provider, on each open; that
    waits for a cheap way to ask a daemon what it runs. Connecting a provider
    rewrites only discovery's catalog, so a model added to `~/.agent/models`
    by hand stays (done 2026-11-07).

Kept out of the queue: process isolation beyond the built
[sandbox](RUST_PROTOTYPE.md#sandbox), a container or VM, which is the host's job.

## Stop conditions

- The result is only names and flags over one full process per bot.
- Savings depend on bypassing host/provider boundaries, copying credentials, or
  quietly weakening the declared durability or recovery behavior.
- Lower memory comes from silently dropping context, tools, permissions, or
  observability rather than more efficient execution.
