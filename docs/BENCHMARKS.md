# Performance measurement tools

Status, 2026-09-07: the measurement kit runs Pi's real agent core and Responses
transport, and one shared native Codex app-server, against a local synthetic
Responses SSE endpoint. The original binary transport client remains a calibration
target. The new Rust core runs the same workload through its shared provider
transport and history implementation. These experiments measure
ephemeral text conversations, not durable agent capacity or model quality.
Task-quality benchmarks such as Terminal-Bench run through Harbor instead;
see [HARBOR.md](HARBOR.md).

## Reuse decision

Use [psutil](https://pypi.org/project/psutil/7.2.2/) for process counters, and
existing profilers for CPU stacks and allocations. The local code provides the
synthetic workload and correlates its events, provider counters, and resource
samples. See [reuse assessment](REUSE.md) before expanding this tooling.

Python is the external test driver, not a choice for the Agent execution core.
The Python measurement dependency is pinned in `bench/requirements.txt`. Pi's
adapter dependencies are pinned in `bench/adapters/package.json` and its pnpm
lockfile. These are benchmark dependencies, not a selection of the product runtime.
No profiler is installed globally and no model credentials are needed.

## Reading nearest-rank percentiles

For a field labeled p50, p90, p95 or p99, sort the samples from smallest to
largest and take rank `ceil(count × percent / 100)`, counting from one.
For example, with 99 reads at 10 ms and one at 1,000 ms, p99 is 10 ms and
the maximum is 1,000 ms. With two samples, p50 is the lower one. A median
across runs still averages the two middle values for an even count.

Earlier reports used different percentile rules. For comparisons, measure
both builds with the same version of the benchmark driver.

## Run and compare

Run from the repository root on macOS or Linux with Python 3.11 or later
(`bench.query_plans` needs 3.12, for the SQLite setting it turns on):

```sh
uv --cache-dir .local/uv-cache venv .local/venv --python python3
uv --cache-dir .local/uv-cache pip install --python .local/venv/bin/python --only-binary :all: -r bench/requirements.txt
.local/venv/bin/python -m unittest discover -s tests -v
.local/venv/bin/python -m bench run --out .local/bench/baseline
.local/venv/bin/python -m bench run --out .local/bench/candidate
.local/venv/bin/python -m bench compare .local/bench/baseline/result.json .local/bench/candidate/result.json
```

Output directories must be new and under ignored `.local/`. Each contains the
workload, per-run sampled counters, provider counters, and a versioned result.
Raw target stdout/stderr and command arguments are not retained. Target stdout
is reserved for the benchmark event protocol; malformed output fails the run.
The fixture uses only synthetic history and response data over loopback HTTP.
Custom target commands run with the caller's environment and existing permissions;
the driver neither inspects nor records credential values.

The default is one excluded warmup and three measured runs. Each run starts a
fresh target and a separate fixture provider. Existing output is never overwritten.
Failed runs return nonzero and are retained as failures, not compared as wins.
Comparisons require matching workload, host/platform, observer code and version,
sampling settings, limits, warmup count, and observed external-power state.
Target labels and revisions may differ. Feature profiles and engine must match
for regression percentages. Use `--exploratory` for unmatched observations; it
lists gaps and omits rankings. Missing historical profiles fail closed by default.
Configured provider concurrency must be achieved even in exploratory mode.
See [COMPARISON_CONTRACT.md](COMPARISON_CONTRACT.md). CPU load and temperature are uncontrolled:
medians and ranges describe these runs, not statistical confidence or significance.

```sh
.local/venv/bin/python -m bench run --out .local/bench/adapter \
  --label example-adapter --revision immutable-target-revision \
  --workload bench/workloads/smoke.json --repeat 5 \
  --timeout 30 --rss-limit-mib 1024 --process-limit 64 \
  -- executable-and-adapter-arguments
```

The custom command must implement the binary fixture contract below.
For standalone startup timing use Hyperfine instead. Profiling should be a
separate run, since profilers change execution cost and latency.

### Reusing a Sonny benchmark seed

Sonny benchmark seeds keep each agent's absolute project path. Runs that use
the same scratch path take turns. Keep the seed and results under `.local/`.
The projects, switch, usage, and hub benchmarks share `/tmp/projects-open`.
UI loads, held-window, lead-switch, and margin catch-up share `/tmp/ui-loads`.
If a benchmark reports that its scratch path is occupied, wait for the active
run. If none is running, inspect the directory and move it aside before retrying.
A UI seed created under an older scratch path needs a fresh `--seeds` directory.

## Real-engine adapters

Install Pi's pinned packages with Node.js 22.19 or later and pnpm. The Codex adapter
uses an installed native executable; the validated version is `codex-cli 0.166.0`
(0.153.1 before 2026-10-31).
For npm installations the runner resolves the native executable inside that
package, bypassing the launcher. Ambiguous layouts fail explicitly.

```sh
pnpm --dir bench/adapters install --frozen-lockfile --ignore-scripts
CARGO_HOME=.local/cargo cargo build --release --locked
AGENT_BENCH_TEST_ENGINES=1 AGENT_TEST_RUNTIME=1 .local/venv/bin/python -m unittest discover -s tests -v
.local/venv/bin/python -m bench run --engine pi --out .local/bench/pi
.local/venv/bin/python -m bench run --engine codex --out .local/bench/codex
.local/venv/bin/python -m bench run --engine rust --out .local/bench/rust
.local/venv/bin/python -m bench compare --exploratory .local/bench/pi/result.json .local/bench/codex/result.json
.local/venv/bin/python -m bench.matrix --out .local/bench/engine-matrix
```

`bench.matrix` defaults to Pi, Codex, and Rust (72 runs, 54 measured). Use
`--engines pi rust` to select a pair. Rust-only runs need no Node installation.
It is a fixed screening experiment: 1, 8, and 32 agents; 4 KiB and
64 KiB of new user text per turn; three turns; twenty 256-byte output deltas per
turn, spaced 25 ms apart. Histories grow across turns. It runs engines sequentially,
alternates their order across cases, and takes three measured fresh-process runs
after one excluded run for each engine/case. Each run has a 30-second timeout,
512 MiB sampled RSS guard per tree (2048 MiB for every engine when opencode is
selected; see below), and 16-process guard. Claude Code runs one native process
per agent, so its guards are that RSS guard and 16 processes per agent (see
[Claude Code adapter](#claude-code-adapter)). Counters are sampled
every 100 ms and trees discovered every 500 ms. A failed run stops the matrix. Cross-engine output is exploratory and omits
percentage rankings because the loaded capabilities and execution boundaries differ.

These bounds are an initial screen, not final product acceptance criteria. A
candidate must complete every turn and retain every prior user and assistant
message. Achieved provider concurrency and sampling warnings accompany comparisons.
Reject a performance conclusion if fewer streams overlap than claimed. No result
from this screen alone decides historical forks, recovery, or thousand-agent capacity.

The Pi adapter creates multiple `Agent` instances in one Node process using the
published `@earendil-works/pi-agent-core` and `pi-ai` 1.4.0 packages (0.85.1
before 2026-10-31; Pi's coding agent 1.4.0 runs on the same pi-agent-core). It supplies
Pi's actual `openai-responses` stream function, not a replacement transport or
model/tool loop. The Codex adapter is a Node JSON-RPC client controlling multiple
threads on one native app-server. **Target RSS/CPU includes the adapter process**:
one process for Pi or Rust, two for Codex in validated runs. This is the cost of the tested
deployment arrangement, not an isolated per-engine or per-agent allocation count.

All three use ephemeral state, the same short base instruction and synthetic prompts,
HTTP/1.1 over loopback, and no tool calls. Pi and Rust declare no tools; Codex still has
native protocol, context, and harness machinery. Its adapter disables shell tools,
plugins, hooks, remote model discovery, request compression, and WebSockets, but
does not claim to make its internal work or advertised tool schemas identical to
Pi's. Request bytes include each candidate's native serialization and overhead.
This is comparable conversation work, not complete feature parity or default CLI
performance. Full access is configured inside the caller's existing permissions.

Engine subprocesses get a small environment allowlist and fresh private HOME,
CODEX_HOME, CLAUDE_CONFIG_DIR, and workspace folders under the ignored capture
(Claude Code's workspace is outside the repository; see below). Personal credentials,
proxies, Node injection options, and user configuration are not forwarded. Native
synthetic state may remain in these folders. Raw target output remains suppressed;
adapter failures record only static diagnostic categories. Binary custom commands
retain the separate caller-environment behavior described above.

Provenance records Node version/hash, Pi versions/lock hash or Codex or Claude Code
version/native binary hash, and a fingerprint of benchmark Python, adapter sources, and lockfiles.
Rust records its version, release binary SHA-256, and Cargo.lock SHA-256. The
Rust engine has no benchmark entry point: the runner starts `agent serve` on a
fresh store bound to the synthetic provider and drives its stdio JSONL protocol
from the observer (`bench/daemon_driver.py`), creating one bot per agent and
submitting the workload's turns. Only the daemon is charged to the target; the
observer translates its responses and `text_delta` events into the fixed-size
chunk protocol. Rust captures therefore include SQLite FULL durability
(`durability: sqlite_full` in the profile), so `compare` against the ephemeral
Pi, Codex, and FX profiles is exploratory only. Rust captures before 2026-09-15
used a removed `agent benchmark` subcommand that bypassed the protocol and
SQLite; they are not comparable with later ones.
Change the output directory for every run. The source audit revisions in RUNTIMES
are separate evidence and must not be assumed identical to an installed binary.

## FX native embedded core

Added 2026-09-12. `libfx` is pinned to 0.0.16 in the benchmark dependency lockfile
(0.0.8 until 2026-10-31). Since 0.0.9 its native addon ships in the optional
`@libfx/libfx-<os>-<arch>` package (`-gnu` on Linux), which the runner hashes.
0.0.16 fetches the model catalog once per turn, where 0.0.8 fetched it once per
agent; the fixture counts each in `catalog_requests`.
Install the locked benchmark dependencies and run:

```sh
pnpm --dir bench/adapters install --frozen-lockfile --ignore-scripts
AGENT_BENCH_TEST_FX=1 .local/venv/bin/python -m unittest discover -s tests -v
.local/venv/bin/python -m bench run --engine fx --out .local/bench/fx
.local/venv/bin/python -m bench.matrix --engines rust fx --out .local/bench/fx-matrix
```

This explicitly selects FX's native addon and fails if it is unavailable; there
is no automatic WebAssembly fallback. Node, the native addon, bridge threads,
and their allocations are inside the target boundary. The CLI is not launched
and built-in tools are unavailable. Every agent has its own in-memory conversation, the same
short instructions and empty tool list as Rust, and full history is verified
on every turn. No checkpoint export, disk persistence, compaction, tool calls,
or cancellation-latency measurement is part of this screen.

FX's real serialization/parser/loop use Gateway SSE. The adapter's host-fetch
callback permits only the synthetic chat endpoint and redirects the known
model-catalog request to the fixture. It rejects all other destinations. It does
not translate the model request into Responses or replace FX's model loop.
The fixture accepts Gateway's text-only request shape, then uses the existing
Responses transcript ledger to reject missing history, cross-agent messages,
retries, and overlapping turns. Output text and per-delta delays are identical;
Gateway and Responses framing, metadata, and terminal payloads differ.

Catalog GETs have separate request and response-byte counters. Their response
bytes and connections are also included in the overall provider counters; the
`requests` and `completed_requests` counters count inference POSTs only. These
body counts exclude HTTP headers, framing, TLS, and real provider traffic.
FX's available pre-output transport retry remains an unexercised difference;
the transcript ledger rejects repeated accepted inference requests.

`bench compare --exploratory` permits the specific Responses/Gateway protocol
difference and lists it as a gap. All host, workload, observer, and sampling
checks still apply, and the report never emits efficiency percentages across
these protocols. The matrix remains 1/8/32 simultaneous streams, two history
sizes, one excluded warmup and three measured fresh processes per engine/case.
The native addon hash, SDK JavaScript hashes, Node hash/version, package version,
release-source reference, and dependency-lock hash are retained as provenance.
The release-source reference identifies the upstream tag, not a reproducible
build attestation for the downloaded npm artifact.

See [FX measurements](FX_MEASUREMENTS.md) for observations and contribution ideas.

The [five-harness screen](HARNESS_MEASUREMENTS.md) runs this matrix across
Agent, Pi, Codex, opencode, and Claude Code on one Linux host.

## opencode adapter

Added 2026-09-23. The pinned release is npm `opencode-ai` **1.19.5** (since
2026-10-31; 1.18.32 before), whose upstream tag `v1.19.5` is commit
`810c0eba1a7348036f8bdf61e6632d0c36c6876c` in github.com/anomalyco/opencode
(formerly sst/opencode). The runner records the native executable's SHA-256
with every run. It is installed privately under the ignored `.local`, not in the
adapter lockfile:

```sh
npm install --prefix .local/opencode --ignore-scripts opencode-ai@1.19.5
AGENT_BENCH_TEST_OPENCODE=1 .local/venv/bin/python -m unittest discover -s tests -v
.local/venv/bin/python -m bench run --engine opencode --out .local/bench/opencode
.local/venv/bin/python -m bench.matrix --engines rust pi codex opencode --out .local/bench/opencode-matrix
```

The runner measures the platform package's native binary
(`opencode-<os>-<arch>/bin/opencode`), not the npm launcher. It checks the
package versions and `--version` output against the pin and records the binary
hash. Only the default glibc/AVX2 build is accepted; baseline and musl variants
fail explicitly. The upstream tag identifies the source, not a reproducible build
of the npm artifact.

**Arrangement.** `bench/adapters/opencode.mjs` starts one `opencode serve --pure`
on loopback with a random per-run basic-auth password. It creates one session
per agent over the documented HTTP API and subscribes once to the server's
`/event` SSE stream. Each turn is one `POST /session/:id/message` naming a
benchmark agent. Text deltas come from `message.part.delta` events on that
stream and are checked against the returned message. The turn must finish
with `stop`, no error, no tool part, and exactly the scripted text. Any
session error or retry status fails the run. The adapter uses Node's built-in
`fetch`; there is no SDK dependency. **Node and the opencode server are both
charged to the target**, as are opencode's short-lived `git` helpers. Validated
runs peaked at two to four target processes. No `opencode run` process per agent
is used.

**Provider and wire format.** A custom provider uses opencode's bundled
`@ai-sdk/openai` package with `baseURL` pointed at the fixture, so requests go to
the unchanged Responses fixture at `/v1/responses`. There is no Chat Completions
path. opencode sends `store: false`, a `prompt_cache_key` equal to the session
ID, `max_output_tokens`, and the full prior conversation. The fixture validates
that conversation on every request, as for the other engines.

**Private state and what is disabled.** The adapter keeps the runner's private
HOME and adds private XDG config, data, cache, and state folders. It writes its
config file inside the capture, passed via `OPENCODE_CONFIG`. Project config and
`.claude` prompt/skill discovery are disabled. The following are also off:

- autoupdate, sharing, snapshots, LSP, and formatters;
- MCP servers (none are configured) and plugins (`--pure`, default plugins off);
- external skills, the embedded web UI, and the file watcher;
- the models.dev catalog fetch;
- auto-compaction and pruning (in config and by flag).

opencode exports OpenTelemetry only when OTLP environment variables are set, and
the runner's environment allowlist excludes them. The benchmark agent replaces
opencode's provider system prompt with the shared instruction. Its permission
`"*": "deny"` removes every tool schema from the request. Disabled does not
prove unallocated.

**Side requests.** Sessions are created with explicit titles, and opencode only
generates a title for sessions with a default title. Validated runs therefore
made no title or summary model call. The provider counted exactly
agents × turns requests, all benchmark turns. An unexpected extra model request
would fail the fixture's transcript check, failing the run rather than being
hidden. strace on 2026-09-23 found one non-model side request that no setting
disables. Every instance boot starts a background npm install of
`@opencode-ai/plugin` into the global config folder, which contacts the public
registry. The adapter seeds the package manifest that an earlier install would
leave, so opencode skips the install. The package itself is absent and is not
loaded under `--pure`. With the manifest in place, the only sockets were loopback
connections to the server and the fixture.

**Known differences from the other engines.**

- *Durability:* opencode writes sessions, messages, and parts to its own SQLite
  database (WAL, `synchronous=NORMAL`) in the private data folder. The profile
  records `sqlite_wal_synchronous_normal`. This is neither Pi/Codex/FX's
  ephemeral state nor Rust's FULL durability. The undocumented in-memory
  database flag is not used.
- *Project:* opencode walks up to the nearest `.git`, adopts that repository as
  its project, and writes a project-id file into its git folder. Captures live
  inside this repository, so the adapter first runs `git init` on the private
  workspace. opencode then runs about eighteen `git` probe processes at boot.
  Other adapters' handling of the enclosing repository was not checked here.
- *System context:* opencode appends its environment block to the shared
  instruction. The block covers the model ID, the absolute workspace path, git
  status, platform, and date. Request bytes therefore vary slightly with the
  capture path length.
- *Lazy boot:* `ready` is emitted after server start, event subscription, and
  session creation. The first prompt still triggers opencode's deferred
  instance initialization, about 1.5 to 2 s on the validation host. That time
  falls inside first-turn latency.
- *Event fan-in:* one global SSE stream carries every session's events,
  including part and status updates the adapter ignores.
- *Retries:* opencode's session retry with backoff is available. The adapter
  fails on any retry status, and the fixture rejects repeated turns.
- *Memory guard:* the single Bun server exceeds the matrix's 512 MiB guard even
  with one agent. `bench.matrix` therefore raises the guard to 2048 MiB for
  every engine in a matrix that includes opencode, because `compare` requires
  identical limits. The 16-process guard is unchanged. The guard is a safety
  stop, not a measured quantity.

Sanity check on the 4-core, 16 GiB development VM (2026-09-23, not a quiet
machine; exploratory, no ranking). These figures are descriptive only:

| Workload | Runs | Sampled peak target RSS | Observed target CPU |
| --- | --- | --- | --- |
| `smoke.json` (4 agents, 4 KiB) | 3 measured | 605–679 MiB | 7.0–7.3 s |
| c32-h65536 | 3 measured | 920–973 MiB | 14.5–15.4 s |

All of these runs completed every turn, reached full provider concurrency, and
had no invalid requests.

## Claude Code adapter

Added 2026-09-23. Claude Code is pinned to **2.1.316** (the npm `latest`
dist-tag on 2026-10-31, the channel the CLI updates on by default; 2.1.267, the
`stable` dist-tag on 2026-09-23, before) and installed under the ignored `.local`, not in the tracked lockfile:

```sh
npm install --prefix .local/claude-code --save-exact @anthropic-ai/claude-code@2.1.316
AGENT_BENCH_TEST_CLAUDE_CODE=1 .local/venv/bin/python -m unittest discover -s tests -v
.local/venv/bin/python -m bench run --engine claude-code --out .local/bench/claude-code
.local/venv/bin/python -m bench.matrix --engines rust claude-code --out .local/bench/claude-code-matrix
```

The runner measures the platform package's native executable
(`@anthropic-ai/claude-code-<platform>/claude`, a Bun-compiled binary), never the
wrapper package or an npm launcher. It fails if the wrapper or native package
version differs from the pin, or if more than one native package is present.
Provenance records the native binary SHA-256, `claude --version`, the platform
package name, the `.local/claude-code/package-lock.json` SHA-256, and Node's
version/hash. On linux-x64 the pinned binary's SHA-256 was
`0399c793ff571d5946ef923d80b4f330d05ac4b6842a6b0775468f5d389403c0`.

**Arrangement.** Claude Code's normal deployment is one CLI process per session;
the Agent SDK also spawns one CLI process per query. The adapter
(`bench/adapters/claude-code.mjs`) therefore starts one long-lived `claude`
process per agent and drives it over the SDK's stdio protocol:
`-p --input-format stream-json --output-format stream-json --verbose
--include-partial-messages`. Readiness is every process answering the SDK
`initialize` control request. All of an agent's turns go to its own process and
session, so the process retains and resends history itself. Turns complete on a
successful `result` with `end_turn`; text comes from `text_delta` stream events.
Any tool, permission, subagent or non-text event fails the run. The Node adapter,
every CLI process, and their short-lived children are charged to the target.
This is the cost of the tested deployment arrangement, not a per-agent
allocation count or a shared-process design Claude Code does not offer.

**What is disabled.** Each process runs with `--bare` (no hooks, LSP, plugin
sync, auto-memory, background prefetches, keychain reads, or CLAUDE.md
discovery), `--tools ""`, `--strict-mcp-config`, `--no-session-persistence`,
`--permission-prompts none`, `--model bench-model`, and `--system-prompt` set to
the shared benchmark instruction. The environment is the runner's allowlist plus
fresh private `HOME` and `CLAUDE_CONFIG_DIR` folders in the capture, a synthetic
`ANTHROPIC_API_KEY`, and `ANTHROPIC_BASE_URL` pointing at the fixture. The CLI
finds the enclosing repository from its working directory with its own file walk
(not stopped by `GIT_CEILING_DIRECTORIES`) and then runs `git status` and
`git log` there; since captures live inside this repository, every process runs
in one empty directory under the system temporary folder, removed at exit.
These documented variables are
set: `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC`, `DISABLE_TELEMETRY`,
`DISABLE_ERROR_REPORTING`, `DISABLE_UPDATES`, `DISABLE_AUTO_COMPACT`,
`CLAUDE_CODE_MAX_RETRIES=0`, and `CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK`
(names checked against the [environment variable
reference](https://code.claude.com/docs/en/env-vars) on 2026-09-23). Disabled
features are not proven unallocated. Machine-wide managed settings
(`/etc/claude-code/managed-settings.json` on Linux) still apply by design; the
validation host had none.

**Fixture.** `--protocol anthropic_messages` accepts `POST /v1/messages` (with
or without `?beta=true`) and streams `message_start`, `content_block_start`,
`content_block_delta`/`text_delta`, `content_block_stop`, `message_delta` with
`end_turn`, and `message_stop`. `bench/anthropic.py` converts the request to the
shared Responses `Transcript`, which rejects retries, missing or cross-agent
history, and overlapping turns exactly as for the other engines. Tool
definitions, tool-use/result, thinking, and image blocks are rejected. Output
text and per-delta delays are identical to the Responses and Gateway fixtures.

**Side requests.** Traced with `strace` against a logging endpoint on
2026-09-23. Without the switches above, the CLI made per-turn title-generation
model calls, connected to external HTTPS hosts, and ran IDE-detection (`ps`),
`rg`, and git probes. With them, every remaining request is:

- One `HEAD /api/hello` per process on 2.1.267: a connection warm-up the CLI
  fired when no proxy was configured. The fixture answers `200` with an empty
  body and counts it in `preconnect_requests`. It is excluded from
  `requests`/`completed_requests` but its connection is included in
  `connections_used`, so 2.1.267 used about two connections per agent. 2.1.316
  no longer sends it (retraced 2026-10-31): one loopback connection per agent.
- Short-lived `git` processes per CLI process at startup, which find no
  repository in the empty workspace: three on 2.1.267 (remote and
  settings-tracking probes), one `ls-files` settings probe on 2.1.316. They
  remain in the target tree and its CPU. Inside a repository 2.1.267 ran seven
  per process, including `status` and `log`.

No external connection and no read of the enclosing repository was observed
with these settings. Any other request fails
the run as an invalid fixture request rather than being answered silently.

**Known differences from the other engines.**

- One OS process per agent (plus the Node adapter). Pi, Rust and FX use one
  process; Codex uses two. Sampled RSS sums per-process pages, so shared binary
  pages are counted once per process; this is neither PSS nor private memory.
- Native request context remains: a billing-header system block and an SDK
  identity line precede the benchmark instruction; the first user message
  carries a date reminder block before the synthetic prompt. The fixture ignores
  this native context, as it does for Codex. Requests also carry
  `thinking: adaptive`, an effort level, context-management edits, and Claude Code
  beta headers; the fixture never returns thinking.
- `bench-model` is unknown to the CLI (it logs `unrecognized_model` to the
  suppressed stderr); model-specific context and capability defaults apply.
- Anthropic Messages framing and terminal events differ from Responses and
  Gateway, so request/response body bytes are not equivalent.
  `bench compare --exploratory` permits this protocol difference and lists it.
- The CLI writes `.claude.json` and backups under its private config folder; no
  transcript is persisted.
- Guards scale per agent: `bench.matrix` passes `512 x agents` MiB and
  `16 x agents` processes for Claude Code. Sampled peaks on 2026-09-23 reached
  40 to 58 target processes at 32 agents, counting git probes, and roughly 200 MiB
  RSS per CLI process, far above the shared-process guard. Compatibility
  records therefore differ in `rss_limit_mib` and `process_limit`; exploratory
  comparisons list that as a gap, and matched comparisons reject it.
- Startup is concurrent process launch: at 32 agents on a 4-CPU host, `ready`
  took several seconds and the host CPU was saturated during launch. Readiness,
  first-chunk and turn timings include that contention. In one excluded warmup
  on that host only 30 of 32 streams overlapped at the provider; a measured run
  like that makes `compare`, and so the matrix, fail closed.

## Live fleet check

`bench.live_fleet` is a paid, explicitly invoked check against a real
provider, never part of the test suite. It starts one daemon, submits N
detached turns at once on fresh bots, waits on all handles, and reports
achieved concurrency, per-turn latency, outcomes, tokens, and daemon RSS and
threads sampled from outside. The provider key comes from the caller's
environment and is never printed or stored.

```sh
.local/venv/bin/python -m bench.live_fleet --bots 32 --model anthropic/claude-sonnet-5 \
  --out .local/bench/fleet-sonnet-32
```

Results are `live_fleet_v1` records with the binary hash. The warmup and
measured bots all receive `--reasoning` as their CLI effort. Started turns
count toward overlap until they finish. Only finished turns contribute
latency. See
[LIVE_FLEET.md](LIVE_FLEET.md) for the recorded runs and their limits.

## The 10,000-bot shape

`bench.fleet_screen` runs the shape the goal is about: many bots exist, a
bounded set is active, most wait. Everything goes through the daemon's stdio
protocol, never CLI processes. Phases: create N bots; submit every bot once
with `--max-active` bounding the live set, retrying the daemon's
`active_agent_limit` refusals as turns finish; park P bots on one anchor turn
the synthetic model holds open, then release it; submit a bounded wave held
open by the provider, kill the daemon, confirm exit, and time recovery. Daemon
RSS, threads, and open files are sampled from outside throughout. Synthetic by default with `--delay-ms` making replies
slow enough that turns actually overlap at the bound; `--model` runs the burst
against a real provider with the key from the environment. `--no-restart`
keeps the daemon's exit clean for a heap profile. Synthetic parking requires
`--max-active` of at least two, or zero for unbounded admission: the held
anchor occupies one slot. A one-slot parking configuration is rejected before
creating the workspace or starting the daemon.

With `--max-active 0`, the driver submits up to the whole fleet before waiting
for completions. Positive values cap outstanding submissions at that value.
Earlier screens using zero incorrectly serialized submissions; discard those
zero-limit runs as concurrency evidence. This is a driver correction.

The burst waits for all bots by default. Set `--burst-timeout SECONDS` to
limit the burst, including submissions and retries. The clock starts after
bot creation. A submission already sent can take time to acknowledge, and
shutdown takes additional time. Only finishes received before the deadline
count toward results.

With a timeout set, `phases.burst` in `result.json` includes `timeout_s`,
`timed_out`, an `unfinished` map from bot to accepted message number, and
an `unsubmitted` list of bots still waiting for admission. Neither group
counts as failed. Latencies are null if nothing finished. On timeout the
driver skips parking and restart, shuts down the daemon, writes the report
and exits with status 1. Reopening the store can resume unfinished turns
and incur provider charges.

Results use `fleet_screen_v5`. The `completed` field counts only successful turns,
`failed` counts all other terminal outcomes, and `finished` is their sum.
`turns_per_second` measures successful work; `finished_per_second` includes
failures. Latency runs from immediately before an accepted submission to the
controller reader's receipt of its terminal event, including submission
acknowledgment time and excluding later batch-processing delay. Percentiles
include all finished outcomes. The controller counts `peak_in_flight` before
draining each batch of replies. It measures accepted submissions awaiting
processing, which can exceed simultaneous provider requests.
Earlier v1/v2 latency numbers used batch
processing time and are not comparable to this boundary. The v5 restart phase
holds `min(bots, max-active)` turns open (all bots when the limit is zero),
waits for process exit before reopening the store, and verifies that every
turn held open at the kill continues to completion. Version 4 expected
interrupted turns. It works with a single bot and is
independent of reply latency. Its controlled recovery workload differs from
v1–v3, which tried to kill after half the fleet finished; do not compare their
restart timings as matched work. Earlier v1 captures named all finished turns
`completed`; their failure counts remain in `refusals` and must be subtracted when interpreting successful throughput.

```sh
.local/venv/bin/python -m bench.fleet_screen --bots 10000 --max-active 1024 \
  --parked 5000 --delay-ms 500 --out .local/bench/fleet-screen-10k
```

`bench.heap_profile` reads the dhat JSON written by a daemon built with the
`heap-profile` feature and `AGENT_HEAP_PROFILE=path`, and prints live bytes at
the global peak by owning frame in this crate and by innermost allocation
site. The profiling build keeps debug info and lives in its own target
directory so the measured binary is untouched:

```sh
CARGO_PROFILE_RELEASE_STRIP=none CARGO_PROFILE_RELEASE_DEBUG=1 \
  cargo build --release --features heap-profile --target-dir .local/target-dhat
AGENT_HEAP_PROFILE=$PWD/.local/bench/heap.json .local/venv/bin/python -m bench.fleet_screen \
  --binary .local/target-dhat/release/agent --bots 10000 --max-active 1024 \
  --parked 5000 --delay-ms 5000 --no-restart --out .local/bench/fleet-screen-heap
.local/venv/bin/python -m bench.heap_profile .local/bench/heap.json
```

Allocation tracing slows the daemon by an order of magnitude, so the profiled
run uses a long reply delay to reach the same overlap; its timings mean nothing.

## Scaling with streaming bots

`bench.scale_screen` asks how one daemon scales with the number of bots
streaming at once. N bots take text turns back to back through one socket
daemon against `bench.streaming_model`, an asyncio Responses endpoint that
serves thousands of concurrent streams and paces its deltas to the clock.
One firehose follower (`follow *`, as a Sonny window does) sees every event
and resubmits each bot as its turn ends. The screen reads `stats` at the
start and end of a measured window and reports the deltas (turns and tokens
a second, CPU and store jobs per turn, per-op store timings), per-thread
daemon CPU from `/proc` (Linux), the model's own CPU, how long each
`submit` took to answer, and, from the store's own timestamps, how long each
turn waited to start and how much it was paced or retried. Outside Linux,
per-thread CPU fields are null. Give `--out` a new directory for each run.

`--jitter` spreads call lengths so turns end at different times, as real
ones do. `--tpm` makes the model a provider with a tokens-per-minute limit
that answers 429 with `retry-after-ms`; `--no-headers` hides the limit from
the pacer, as Bedrock does.

```sh
.local/venv/bin/python -m bench.scale_screen --bots 2048 --jitter 0.5 \
  --seconds 20 --out .local/bench/scale-2048
.local/venv/bin/python -m bench.scale_screen --bots 64 --tpm 200000 \
  --no-headers --out .local/bench/scale-64-blind
```

## Sustained live load

`bench.sustained` keeps N bots taking turns back to back for M minutes through
one daemon against a real provider, resubmitting each bot as soon as its turn
finishes whatever the outcome. It records completed and failed turns by error
code per 30 s window with latency percentiles, daemon RSS, threads, and open
files every 10 s, and store growth. The reader timestamps completions, so
time spent processing earlier replies does not affect the window or latency.
The last window uses its actual duration. A refused submission ends the run
because it has no completion event. Fleet, sustained and soak runs use
nearest-rank percentiles.

At the end of `--minutes` the driver shuts down the daemon without waiting
for outstanding turns to finish. Only finishes received before the cutoff
count. The `unfinished` object maps each remaining bot to its message number.
These turns do not count as failures. The store keeps their history, and
reopening it can resume work and incur provider charges. After shutdown the
driver reads `totals` from turns that finished within the window.
`--keep-turns` prunes older events and tool records. The turn rows used for
these totals stay in the store.

`--context-items` (default 8) keeps requests the same size as histories grow.
This paid check runs only when invoked. Results use `sustained_v2` and
include the binary hash. The older `sustained_v1` runs waited for outstanding
turns and could include later finishes. See [LIVE_FLEET.md](LIVE_FLEET.md#sustained-load).

```sh
.local/venv/bin/python -m bench.sustained --bots 64 --minutes 5 \
  --model openai/gpt-6-luna --out .local/bench/sustained-luna-64
```

## Terminal prompt search

```sh
CARGO_PROFILE_TEST_DEBUG=0 cargo test --locked -p sonny --bin sonny -- \
  --ignored --exact tests::prompt_search_latency --nocapture
```

The Ctrl+R fixture starts with an in-memory list of prompts longer than
the 100-column window. Every prompt still matches both filters, so
narrowing cannot make the drawing work disappear. From an open search
it presses Down, types `r` then `e`, and presses Backspace. Each key is
handled and drawn in a 100 × 24 Ratatui test terminal. The test checks
the pick and its presence on screen. Each `prompt_us` line gives prompt
count, key, matches, microseconds in the handler, and total microseconds
from the key through drawing.

Linux, 2026-12-18, unoptimized test profile. Compare `851cd7f` (the
benchmark alone on `9e5cf4c`) with the change. Run the binaries before,
after, after, before ten times for 20 samples per build. Times in ms
through the frame, p95 at the 19th sorted observation. Excludes file
reads, opening the search, terminal transport and physical display.

| Prompts | Key | Median before → after | p95 before → after |
|---:|---|---:|---:|
| 50 | Down | 4.96 → 1.11 | 7.41 → 1.56 |
| 50 | r | 5.48 → 1.84 | 8.36 → 2.45 |
| 50 | e | 5.27 → 1.59 | 7.57 → 1.85 |
| 50 | Backspace | 5.22 → 1.55 | 7.89 → 1.63 |
| 5,000 | Down | 368.25 → 0.83 | 547.17 → 0.91 |
| 5,000 | r | 442.91 → 73.51 | 585.55 → 79.77 |
| 5,000 | e | 445.51 → 73.67 | 595.74 → 132.43 |
| 5,000 | Backspace | 443.03 → 72.44 | 574.72 → 200.85 |

The arrow reuses the measured selection width. A changed query still
ranks every prompt. The improvement here comes from limiting row
construction and clipping work. These are local test-build times.

## Query plan audit

`bench.query_plans STORE` runs `EXPLAIN QUERY PLAN` for runtime SQL extracted
from `src/store/db.rs`, expanding both deletion templates for artifacts,
processes, and tools with their actual predicates. It uses the source's column
and history-view expressions and enables foreign-key checks as the daemon does.
Against a store at the current schema, it exits nonzero when
any statement scans a growing table without an index. Structural flags
(`EXISTS` constant rows, named recursive walks, per-turn sorts, singleton
configuration, and schema metadata) are counted separately; scan exemptions
match exact plan steps. One-time migrations are excluded. The summary reports
the Python interpreter's SQLite version, which can differ from the daemon's
bundled SQLite. This is a plan check, not a runtime timing benchmark. Open a
copy of a store once with the current binary to migrate it before auditing.

## Sonny reconnect history

```sh
CARGO_PROFILE_TEST_DEBUG=0 cargo test --locked -p sonny --bin sonny -- \
  --ignored --exact tests::reconnect_history_latency --nocapture
```

This screen times `read_since` from the first request through collecting
the missing node IDs and their turn mappings in the terminal client. It
checks every ID, turn and position. A stand-in daemon on a Unix socket
returns synthetic references, either immediately or after a 2 ms sleep
per response. Each `reconnect_us` row reports the gap in nodes, requested
delay in ms, request count and elapsed microseconds. The screen includes
JSON encoding and decoding on both ends. It excludes database access,
message bodies and drawing.

Linux on 2026-12-18, unoptimized test executables. Compare `d3222d4`
(the benchmark alone on `9e5cf4c`) with the larger reference page.
Run before, after, after, before ten times, giving 20 samples per build.
The p95 is the 19th sorted observation.

| Missing nodes and delay | Requests | Median ms | p95 ms |
|---|---:|---:|---:|
| 50, no delay | 1 → 1 | 1.20 → 1.12 | 2.87 → 2.48 |
| 10,000, no delay | 50 → 25 | 139.45 → 134.88 | 169.80 → 147.60 |
| 10,000, 2 ms per reply | 50 → 25 | 243.26 → 185.62 | 299.59 → 211.43 |

Halving the requests saved more time with delayed replies. With no
added delay, processing the same 10,000 references still accounted for
most of the elapsed time. A page that reaches the daemon's byte limit
can hold fewer than 400 references, so other histories can need more
requests. A reconnect still collects all missing references before
drawing them.

## The quiet window's socket

In `bench.sonny_screen`, “quiet” means the fleet's turns belong to other
agents. The screen still counts **all** requests and socket bytes from
after the opening CPU lull, two seconds and the window check (O) through the
check after the load and sampler (E). Neither check proves the window has
finished opening. The existing Perf comparison still uses those full counts
and the sampler's duration. Keep both rounds, including unmatched workloads,
warnings and incomplete diagnostics.

The additional `window.socket` record uses the same Tap. These are bytes of
lines intercepted at the proxy, including LF, before forwarding, not disk I/O
or evidence that the client consumed them. A line belongs to the interval
in which the proxy counted it, not when its first byte arrived. Marks and
lines are ordered by the proxy loop, even when timestamps tie. Each link
matches its own request IDs. The record separates replies (including errors)
to earlier and new requests from notifications. A follow response does not
mean its stream is live. Categories use only fixed labels, never the names,
IDs or message contents. Successful replies over 16 KiB are counted by the
daemon's canonical envelope prefix and line ending, not by decoding their
bodies; `prefix_only` counts these from launch. This assumes the daemon's
own encoding (one field per key), not arbitrary input or body validation.
Event labels describe explicit `following` or, absent that, the marker or
source bot; a source alone does not identify a subscription.
For decoded `related` notifications, the fixed `related.margin_ready` bucket
counts `data.kind == "sonny.margin.ready"`; the mutually exclusive
`related` bucket counts the rest. The host can write this marker even on
histories with no margin calls. Count each delivery, not distinct relations.
Neither a marker nor a `relate` or `relations` reply proves which process
originated a change or whether the indirect work is over. Large events
outside the decode limit remain unclassified and invalidate the split.

`to_drain` ends **after** the final reply to requests outstanding at O (D).
If there were none, D is O. `after_drain` is the remainder through E, not
a new run or an idle guarantee. Later traffic, including events and further
requests, counts wherever it falls. Missing or ambiguous matches, invalid
framing, a tracking overflow (4,096 pending), failed count reconciliation
or no remaining interval leave the split unavailable. Retain the original
totals, reasons and pending counts at both ends; an outstanding opening
request is censored at E, not assigned a zero wait.

Compare totals alongside elapsed times. Later D selects a shorter, different
mix of work. Each batch spans the existing submission through the paged poll
that saw no running or queued tasks, or timed out. `past_idle_poll` counts
accepted submissions that passed this observation, not individual successful
turns. Compare offered, accepted and observed work; never assign batches
crossing D to either side. Above 1,024 batches only totals are kept.
Derive request and sent-byte rates from each interval's totals and elapsed
nanoseconds. The socket and CPU sampler have different boundaries. Report
Sonny CPU and RSS for the full sample only. Observer thread CPU and total
and maximum hook wall time include launch through E, excluding ordinary
Tap request parsing and forwarding. Inspect these and both mark queue
delays: classification can delay forwarding
and shift both the opening boundary and fleet throughput. These costs do not
bound indirect scheduling effects. Do not infer a timing change from the
diagnostic without a matched observer-on/off calibration.

## Store growth

A plan check cannot see a read that is indexed and still walks more rows as
the store grows. `bench.store_growth` counts instead: a real Sonny window
on a store at N and at 4 times N takes the same steps (open a lead,
Projects, switch lead, `/status`, scroll back, type, sit idle), and for each
step it records the requests the window made by op, the bytes it was sent,
and the SQLite virtual machine steps of every statement the daemon ran
(`src/counted.rs`, a test in the daemon's binary that serves with each
statement's steps counted). Steps are judged one statement at a time,
per request and the most in one run, never added up over a step: most of
a start's steps are growth `KNOWN` names, so their sum hid new growth,
and it sat close enough to its limit that a window reconnecting once
more failed the check. It fails when a measure grows from N to 4N that
`KNOWN` does not name, when a known one grows past its recorded ratio by
a quarter or stops growing (so the list stays true), and when the window
asks for an op `DECLARED` does not hold. There is no millisecond
threshold. The Perf workflow runs it on every pull request that touches
`src/` or `sonny/`.

The counted run reports the **first window** separately, from opening it
through its original display, CPU lull and close. It keeps elapsed seconds,
window request counts and bytes, and daemon-wide SQLite steps. A second
interval retains any work between that boundary and the measured window.
Both intervals and the measured lead step report item and lineage statement
counts as `[runs, VM steps, most steps in one run]`. The tap sees the
window's connections, not the companions' direct connections. The SQL
counter sees both; a statement shape does not identify its caller.
The tap and SQL snapshots are not atomic. In particular, the lead's
SQL interval starts at the end of Projects, including the down arrow and
the next half second. Its window request and byte counts start at Enter.
The lead's display time ends when the conversation shows, before settling.

This separation matters: [a hosted run](https://github.com/lydakis/agent/actions/runs/49047954316/job/150869831015)
counted 12,157,037 steps switching leads on the store axis, including
4,465,369 item and 2,676,014 lineage steps. SQL consistent with initial
tool-host work appeared in the same interval. This does not attribute all
the growth, or explain the extra 403,025 window bytes compared with the
[previous run](https://github.com/lydakis/agent/actions/runs/49033097466/job/150821501661).

The next window is **warmed**, not another cold start. A fresh tool host
must report a config pass over every fixture bot, none busy or failed.
The transition records each such pass, including how many agents needed
configuring (zero is valid).
Independently the store must record its migrations: asks and flags,
margin, tool sets, retired question files and, when the host has a home,
reactions. Update the witness when these retire. Missing evidence after
120 seconds, a failed pass or a detected host restart invalidates the
sample. No completion of follow replay or later background work is
inferred. The gate counts any such work that lands in a measured step.

Which calls land in a step can move with scheduling. On the same startup
code the small store made 6, 7 or 8 `bots` requests while the store four
times its size made 14. At 6→14 the measured ratio exceeds the existing
1.86 × 1.25 bound. The old totals cannot identify the varying call.
The counted start now retains the op counts and bytes at the original
boundary (conversation, composer and quiet CPU). The readiness flags
are read separately just **after** that snapshot. The step waits for the
idle status bar and store-wide startup reads before advancing to Projects.
On this fixture one connection must finish the fleet, active and flagged
walks, in any order, each through its terminal page. The tap correlates
replies by connection and request id. It emits counts by request shape,
not rows or cursors. Missing or broken evidence fails the run. The gate
still counts every request through the end of the step; the diagnostic
never subtracts a call or raises a bound. This is not proof of quiescence
of every background task. The separate timed run retains its original
display boundary.

[One counted run](https://github.com/lydakis/agent/actions/runs/49073642163/job/150952628649)
still failed at 6→15. All five warmups and seed walks completed. Six extra
fleet pages were expected; the rest were two project requests and one
named read. The original cut saw 6→13, before the large window's idle
bar was observed. These totals cannot distinguish a full project listing
from checking which agents still run, or tell when the submitted turn ended.

The optional `startup.trace` splits only project and named reads. Each
`reads` row counts **[through original, later, before idle, at/after idle]**:
two views of the same calls, not four disjoint buckets. A link is labelled
by an observed project follow or seed walk, not a caller identity. The
idle observation is the terminal's monotonic chunk timestamp, or the
initial screen check's time if it already shows idle. The tap on another
thread uses the same monotonic clock at the trace hook: after decoding a
request and before decoding a reply, before forwarding either. `submit`
groups wire origins into fixed labels, never inferred from prompt text.
`arrival` compares the observed submit request with idle. `finish` compares
the first matching terminal event on that link with idle, requiring a
fresh submit reply opening that turn for the fixture lead. Either can be
unknown. `idle` distinguishes `pre_submit`, `between`, `post_terminal` and
`unknown` (including timestamp ties). This is observation order, not daemon
time, successful completion or proof the frame reflected the event.
`answers` counts observed active and named page results.
`active_after_idle_lead` counts the next project
active request after a named reply containing only the lead with no
running turn, by response, on that link. Even an empty result does not
prove a request was redundant.

`unknown` lists diagnostic gaps, **not product failures**. For example,
an unobserved finish may be outside the interval or a queued submission
may have opened no turn. The trace records at most 128 requests and 128
distinct terminal turns; it skips decoding replies over 16 KiB, using
only a standard success header to recognize an oversized reply. These
limits never cap the tap or the required walk checks. `hooks` reports
calls, total and maximum elapsed ns and total thread CPU ns inside the
added request/reply callbacks. This includes some clock work, excludes
the outer dispatch, original snapshot marker and final report, and is
not the difference from an uninstrumented run. The trace may itself move
work across a cut; subtract nothing. No new wait, probe, store or
measurement step is added. All original readiness checks and gates
remain in force even if the trace is incomplete.

The stores come from `bench.store_gen`: a seed grown by the daemon itself
(projects with a lead and tasks, the synthetic model's replies, asks
answered and closed), then copied in SQL with every id moved, along one
axis at a time: each lead's history stacked onto its own end (depths,
running totals and skip pointers carried on), each project's agents
copied, or the whole store copied as more projects. The same check grows
N with the daemon alone and fails where its counts differ from the
generated N's, so the generator stays honest as the schema moves.
`bench/load_profile.json` holds the shape of a heavy box (counts and
distributions only).

For a standalone `bench.store_gen` invocation, name a **new** `--root`:
the project folders stay there, not in the seed daemon's temporary home.
Give it an unused output path. It refuses the store, its history index,
either set of SQLite sidecars, the store lock, exit files and index move
record if already there. Use a private folder, not one being written
concurrently. An explicit `--seeds` reuses a regular seed file, copying
it to the new output and rebinding the copy's workspaces to this root.

`bench.large_store` runs the same steps timed, on a store the profile's
size and on one 3 times it (`--deep` makes each lead's history 3 times as
long too; `--scale` shrinks everything to try it). It warns and never
fails, and runs only by hand: the full size needs tens of gigabytes.

The window's key-to-paint under the profile's busiest event rate is
`cargo test --release -p sonny --bin sonny key_to_paint -- --ignored --nocapture`:
per key, the milliseconds to its paint, the events told between, the
frames drawn and the cells they changed.

## Turn ledger

`python3 -m bench.turn_ledger STORE [--days 3]` reads a store read-only
and says, for the turns that started in the window, who started each one
(a person, another agent, or a message origin such as `lookout` or
`automation`) and what it left behind: wrote files, ran commands, passed
work to another agent, replied, only looked, or nothing. Shares are of
tokens. Turns Lookout started are split by the sources that woke them,
from the note's request ID in Lookout's log beside the store
(`STORE.lookout.jsonl`); a source's yield is the share of those tokens
that wrote, ran or passed work on. The module's docstring defines each
label and what it can't see (a shell command's effect, a note steered
into a running turn). It measures the organization, not the runtime: it
ranks things for a person to look at, and never gates anything.
On a synthetic copy of three days at the profile's scale (64,000 turns,
435,000 audit rows) one read took about half a second.

## Long history probe

`bench.long_history` seeds one bot with N stored items through a stdio daemon
and a synthetic Responses provider, then measures what a caller pays as stored
history grows while the context window stays fixed: daemon startup to readiness
and the subsequent `resume` operation measured separately, one turn's request
bytes, item count, and latency, a fork from the head and from the first checkpoint, a turn on the fork, a `history` read of
turn 1, and daemon RSS sampled from outside. Seeding time is reported but is
setup, not a claim. Results are `long_history_v2` records with the binary hash.
`startup_ms` ends at readiness; `resume_op_ms` measures only the following request. Older v1 captures
misnamed startup alone as `restart_and_resume_ms`; those historical numbers
exclude resume.

```sh
.local/venv/bin/python -m bench.long_history --items 100000   --context-bytes 65536 --context-items 256 --out .local/bench/history-100k
```

## What is measured

| Field | Meaning and limits |
| --- | --- |
| Target/provider peak RSS | Maximum sampled sum across each owned process tree. Shared pages can be counted more than once; this is neither private memory nor PSS. |
| Observed CPU seconds | Sum of the last observed user+system CPU counters for each process lifetime. Exited processes retain their last observation, but work after the last sample and unseen short-lived children is missed. |
| Processes | Peak sampled live count; configured agent concurrency is separate. |
| Threads | Peak sampled thread count summed across the target tree. Includes Node/native bridge workers for FX; this is not an allocation or stack-memory measurement. |
| Provider peak active requests | Simultaneously streaming fixture requests actually observed by the provider. This is not proof of active agent capacity. |
| Ready and turn/first-chunk timings | Observed at the driver's stdout reader using a monotonic clock. Includes event transport and observer scheduling. Adapters normalize engine deltas to logical fixture chunks; first-chunk time is time to a full logical chunk, not necessarily the first token. |
| Provider bytes and connections | HTTP request/response body bytes and connections that served requests. Excludes HTTP headers, TCP/TLS overhead, retransmits, unrelated target networking, and model token counts. |
| Observer overhead | Driver CPU, sampled driver RSS, and time spent sampling. Provider resources are reported separately. These cannot simply be subtracted to undo observer-induced contention. |

Missing metrics are explicit: private/PSS memory, exact process-tree CPU,
allocation counts, wire bytes, admission latency, and cancellation latency are
not measured in this first slice. Timeout cleanup is tested, but is not an
engine cancellation-latency measurement.

Resource counters are sampled every 100 ms by default. Tree discovery is more
expensive and defaults to once a second plus startup/exit. Observed descendants
remain tracked after reparenting; unseen children that spawn, detach, and exit
between discovery passes can be missed. `--interval` and `--discovery-interval`
control this tradeoff. Resource limits are sampled guards, not OS-enforced hard
limits. A run can transiently exceed them between observations. CPU sampling
of very short commands is unsuitable; fewer than two live samples fails the run.

Both target and provider have the declared time/resource guard context: the
timeout covers target execution; provider startup has a separate five-second
deadline. RSS/process guards apply separately to the target and provider trees
during execution. Cleanup sends termination, then kill, to owned groups and
observed descendants that changed groups. It cannot promise cleanup of an
unobserved daemon that escaped the ancestry and process group before discovery.

The report flags sampler wall time above 10% of target wall time. Before using
small differences to guide optimization, inspect observer overhead and provider
load, use longer runs, and calibrate at multiple sample intervals. The fixture
provider can itself become a bottleneck. This host's macOS process APIs and
loopback networking require execution outside the Codex sandbox; permission
failures must be resolved explicitly, not converted into zero resource use.

## Fixture and event contract

Workloads set concurrency, turns per agent, chunks per turn, bytes per chunk,
delay before each chunk, and history bytes per request. Responses and history
are deterministic ASCII `x` bytes. TCP packet boundaries are not chunk boundaries.
The v1 workload caps total turns at 100,000, chunks at 1,000,000, and request
history/response payload totals at 512 MiB each. Explicit workload edits are
required for larger tests. No fork, tool, reconnect, or slow-follower scenario is
claimed yet.

The driver supplies `AGENT_BENCH_PORT` and `AGENT_BENCH_WORKLOAD` (JSON). A target
posts `{"history":"..."}` to `http://127.0.0.1:PORT/stream`, with a Content-Length
header. The body must contain exactly the declared synthetic history. Responses
have a Content-Length header and streamed binary body; persistent connections
are supported. This remains the binary calibration endpoint.

The real-engine mode instead accepts `POST /v1/responses` with a Content-Length
request and returns HTTP chunked SSE: response creation, message/content creation,
text deltas, finalized text/item, and a completed response. It is a text-only
protocol subset, not a general OpenAI emulator. It rejects tool-call histories,
retries, hidden previous-response references, missing history, and cross-agent
messages. Native system/developer and environment context may accompany the
validated synthetic conversation. Token usage is a fixed placeholder and must
not be interpreted as measured token usage or cost.

Model workloads additionally cap output text at 1 MiB per turn, estimated full
history at 8 MiB per request, and cumulative history resend volume at 512 MiB.
The server rejects request bodies above 16 MiB. Response body counts include SSE
envelopes and repeated final text; `output_text_bytes` counts generated text once.
Both modes validate that text total against the adapter's delivered byte count.

Target stdout emits newline-delimited JSON, at most 64 KiB per line:

```json
{"event":"ready"}
{"event":"turn_start","agent":"bob","turn":"0"}
{"event":"chunk","agent":"bob","turn":"0","seq":0,"bytes":256}
{"event":"turn_end","agent":"bob","turn":"0"}
```

Emit every declared chunk with a contiguous zero-based sequence before ending
the turn. Agent and turn IDs are nonempty strings up to 128 characters. Each
agent must complete its declared number of turns, without overlapping turns on
the same identity. Completion validates event totals against the provider's
completed requests and delivered text count. Report validation failures and
nonzero target exits even if timing or memory appears better.

## Next useful extensions

Add fixed tool-call fixtures, durable fork/resume cases, cancellation, and slow
readers as distinct contracts. Retained text history is now checked on every
model request; durable history and fork sharing remain unmeasured.
Use the existing profiler appropriate to a demonstrated hotspot. A new engine
requires a measured advantage or a feature gap after that reuse assessment.


## Rust lifecycle and feature costs

```sh
.local/venv/bin/python -m bench.lifecycle --agents 32 --mode text --tools echo --out .local/bench/durable-text
.local/venv/bin/python -m bench.lifecycle --agents 32 --mode echo --tools echo --out .local/bench/durable-echo
.local/venv/bin/python -m bench.lifecycle --agents 32 --mode shell --tools echo,shell --out .local/bench/durable-shell
```

By default these drive the stdio service (`agent serve` without `--socket`, bound to the
synthetic Responses provider through `--provider openai=responses,URL`) and
exercise SQLite FULL durability, tool round trips,
kill/restart, exact resume/replay/item retrieval, idempotent submission, and
historical forks. Shell mode validates an actual workspace artifact; forked
workspaces must remain untouched. The separate fixture validates every prior
message and tool result. Tests separately cover independent fork continuation
and cancellation; this performance workload does not time those operations.

Pass `--transport socket` to measure the Unix-socket daemon with one independent
follower connection per bot. Every follower's durable stream is checked against
database replay, before and after restart. The controller and follower readers
run in the Python observer; these measurements do not include Rust CLI processes.
For all built-in tool schemas, use `--tools echo,shell,read,write,edit`. Shell mode
executes shell tools; read/write/edit are registered but are not exercised here.
Results use `lifecycle_v3` and record the engine, durability, transport, follower
count, peak sampled daemon RSS separately from its descendant tree, and tree
thread counts. From v3 the provider streams each tool call as a Responses
function-call item (`output_item.added`, argument delta and done,
`output_item.done`, `response.completed`) for every engine; earlier
`rust_lifecycle_v2` echo and shell captures sent the call only in the terminal
payload and are not the same workload.

```sh
.local/venv/bin/python -m bench.lifecycle --transport socket --agents 32 \
  --mode echo --tools echo,shell,read,write,edit --out .local/bench/socket-32
```

The per-slice regression screen above uses echo mode. Shell mode at 32 agents
can put a shell and its child under the daemon for every turn, 65 processes at
once. Its observer guard admits that configured workload; it previously used
48 and could stop valid runs. Guard failures retain their original failure
status even when stopping the daemon leaves provider work incomplete.

The observer/controller and provider are separate from the charged native
process plus its descendants. Sampling is every 200 ms, including recursive child
discovery, with a wider group scan every 500 ms. Each idle observation lasts 450 ms. Short-lived processes can still
be missed and observed CPU is a lower bound. Limits are 30 seconds, 512 MiB per
target/provider tree, and 48 target processes (65 for the 32-agent shell case).
Each case has one excluded warmup and
three measured runs. A full service startup happens before its first sample;
reported peak RSS cannot exclude earlier transient peaks. Idle phase samples
show retained RSS, not live heap allocation.

`--binary PATH` selects a preserved Rust executable in both streaming and
lifecycle modes. Its binary hash identifies the artifact. In streaming override
mode the original Cargo.lock hash is unknown and recorded as null. Never attach
the current lockfile to an older executable as build provenance.

Lifecycle results have a separate schema and cannot be passed to streaming
`bench compare`. Different modes are feature-cost observations, not like-for-like
speedups. Compare lifecycle revisions only with the same mode, toolset, complete
workload, transport/follower count, host/power, observer fingerprint, bounds, successful runs, and achieved
concurrency. See [the recorded measurements](LIFECYCLE_MEASUREMENTS.md).

### Pi Durable adapter

Added 2026-10-02. `--engine pi-durable` runs the same lifecycle workload,
provider, observer, sampling, and guards against npm
`@earendil-works/pi-durable` **1.4.0** (since 2026-10-31; its provenance names
tag v1.4.0, commit `4a080252f06caf63a525d7873c5d94d3c23887e0`). The source
facts in [RUNTIMES.md](RUNTIMES.md#pi-durable-durable-harness-over-one-commit-line)
were checked at 1.0.0. It is pinned with `@earendil-works/chord` 1.4.0 and its
pi-ai 1.4.0 dependency (installed under the alias `pi-ai-durable`, the same
version as the ephemeral Pi adapter's packages) in `bench/adapters/package.json`
and the pnpm lockfile. Since 1.4.0 a tool's `execute` returns its text as
`output`, not `content`.

```sh
pnpm --dir bench/adapters install --frozen-lockfile --ignore-scripts
AGENT_BENCH_TEST_PI_DURABLE=1 .local/venv/bin/python -m unittest tests.test_pi_durable -v
.local/venv/bin/python -m bench.lifecycle --engine pi-durable --agents 32 --mode echo --tools echo --out .local/bench/pi-durable-echo
.local/venv/bin/python -m bench.lifecycle --engine pi-durable --synchronous normal --agents 32 --mode echo --tools echo --out .local/bench/pi-durable-normal-echo
```

**Arrangement.** `bench/adapters/pi-durable.mjs` is one Node process holding
one `Harness` over one SQLite file, with one ownerless conversation per bot.
The Python observer drives it over stdin/stdout JSON lines, as it drives
Agent's stdio daemon: `create`, `submit` (with a request ID), `resume`,
`transcript`, `entry`, and `fork`. A submitted turn ends with a
`turn_finished` event carrying the answer entry, which is the fork checkpoint.
Every bot's `watchEvents()` stream is written to stdout as it arrives, as
Agent writes its events; a run fails unless that stream delivers each bot's
final submission as done. **Node, the harness, and its tool processes are the
charged target.** The model is pi-ai's own `openai-responses` API with a
custom provider pointed at the fixture: SSE, no SDK retries, durable retries
off, compaction off, no prompt-cache retention. Echo is a defined tool; shell
mode uses Pi's own `bash` tool in a `NodeExecutionEnv` rooted at the bot's
workspace (Pi's read, write, and edit tools stand in for Agent's when
registered). Names map to conversations through a session-scoped document
written in the commit that creates the conversation; an unknown name answers
`bot_not_found` and is never created.

**Durability.** Pi Durable's Node opener sets WAL and `synchronous=NORMAL`.
The adapter calls the exported `openNodeSqliteDatabase()`, sets
`synchronous=FULL` on that connection, reads both pragmas back, and fails
unless they hold, then passes the database to `SqliteStorage.open()`. The
`ready` event and the result record (`durability`) state the setting. With
`--synchronous normal` the package default is kept and the run is recorded as
`sqlite_wal_synchronous_normal`; Agent's `--durability normal` is the same
setting, passed by `--synchronous normal`, and its default FULL. Under strace, one bot
and ten text turns of this workload's 20 × 25 ms streaming made 3.1
`fsync`/`fdatasync` calls per turn in Agent, 9.0 in Pi Durable at FULL (one per
commit, including partial-answer commits), and none in Pi Durable at NORMAL
(syncs only at checkpoints). These are single-bot counts, not the 32-agent
screen.

**Validation.** The provider's per-agent ledger is unchanged, but Pi resends
the conversation in its own serialization: a leading system message with the
instructions and assistant items without logprobs. For
this engine the provider compares role and text, call ID, name, parsed
arguments, and output text, and requires the instruction message; Agent's
requests are still compared item for item. Pi's `bash` result is its combined
output (`tool-ok`); Agent's shell result is its JSON record.

**Not the same as Agent's lifecycle steps.** Pi Durable keeps no durable
event log, so "replay" is a re-read of the committed transcript, compared
before and after the kill; Agent's step is a replay of its event log from
cursor zero. "Item retrieval" reads each transcript entry by ID. Event
delivery is per commit, so text deltas arrive in batches of up to 100 ms of
streaming rather than per provider delta. The socket transport and followers
exist only for Agent. See [the results](LIFECYCLE_MEASUREMENTS.md#pi-durable-baseline)
for the full list of matched and unmatched capabilities.

Benchmark failures from Rust can now include a strictly whitelisted stage/code
and numeric OS error. URLs, error messages, stderr, prompts, and credentials are
not retained as diagnostic data. The new observer fingerprint means older and
newer captures must not be silently combined.

## Store scale

```sh
.local/venv/bin/python -m bench.store_scale --sizes-gb 1 10 --out .local/bench/store-scale
```

This separate screen grows one store through the stdio service with synthetic
text and shell turns. A quarter of the turns go to eight heavy bots; both
heavy and light groups receive equal numbers of text and shell turns. Each
checkpoint measures 32 turns per shape, with at most eight concurrent heavy
turns or 32 light turns. These are submission bounds, not measured stream
concurrency. The result records the growth mix, binary hash, mean request body
bytes, operation costs, and sampled daemon RSS and WAL size.

The crash probe waits for 32 new held requests to arrive at the provider,
fails on timeout, and checks every interrupted turn after restart. Paging
results are first/repeated reads with uncontrolled cache state. The provider
does not validate prior conversation content; provider, observer, and child
process memory are not included in daemon RSS. This is an exploratory screen,
not a matched regression comparison or a capacity claim. The temporary store
is removed afterwards unless `--keep` is given. `--bots` must be at least 32.
See [the results and limitations](DAEMON_MEASUREMENTS.md#store-scale).

## Completion burst

```sh
.local/venv/bin/python -m bench.completion_burst --binary .local/before --out .local/bench/finish-before
.local/venv/bin/python -m bench.completion_burst --binary .local/target/release/agent --out .local/bench/finish-after
```

The existing synthetic provider holds 32 replies until every request has arrived,
then releases them together. Timings run from that release through each durable
terminal event. Creation and admission are excluded; receiving the replies,
appending their items, committing completion, and publishing are included.
The probe records daemon CPU over that interval and storage operation deltas.
It checks successful completion, but does not validate the conversation content.
One warmup and three measured fresh stores are the default. Run builds sequentially
in both orders with the same durability settings. This measures a completion
burst, not steady-state capacity; pair it with the streaming and lifecycle screens.

## Tool approval overhead

```sh
.local/venv/bin/python -m bench.approval_overhead --before .local/before --after .local/target/release/agent --out .local/bench/approvals --fsync
```

Each turn is one synthetic `shell` call and a reply, on a fresh store per run.
Arms: ungated (on both binaries), `held` (the screen answers `allow` on the
announcement, inside the hold), and `parked` (an `approval_hold_ms` of 0, answered
after the park). The screen is the approver, so gated latency includes its own
answering round trip. It records store jobs and commits per turn, storage worker
time by job, daemon CPU, latency, event bytes, live store bytes after a clean
close, and answer bytes; `--fsync` adds one pass per arm counting fsyncs under
strace, setup included. Arms rotate across `--rounds`. Results are in
[APPROVALS.md](APPROVALS.md#measure-before-building), item 3.

## Admission burst

```sh
.local/venv/bin/python -m bench.admission_burst --binary .local/before --out .local/bench/admit-before
.local/venv/bin/python -m bench.admission_burst --binary .local/target/release/agent --out .local/bench/admit-after
```

Three timed phases per fresh store, on one stdio connection and the synthetic
provider. First, 32 submissions sent one at a time to already created bots,
each timed from its write to its reply: the cost of an admission that arrives
alone. Then 32 creations written at once, and 32 submissions to those bots
written at once, each reply timed from that single write. Every submitted
turn holds at the provider, so no completion runs during the phases. Each
phase records daemon CPU (per-thread scheduler time on Linux), the `create`,
`begin` and `commit` operation deltas, and the number of write groups; the
groups include the admitted turns' own start-up jobs. One warmup and three
measured runs are the default. Alternate builds, and compare them under the
same durability settings; a burst on one connection is not the same arrival
pattern as many clients, and this is not a capacity measurement.

## Mixed Sonny session

From the repository root with Python 3.11+ and `bench/requirements.txt` installed:

```sh
cargo build --locked --release -p agent-runtime -p sonny --bin agent --bin sonny
python3 -m bench.mixed_session --build .local/target/release --smoke
python3 -m bench.mixed_session --build .local/target/release > .local/mixed.json
```

This creates a fresh temporary UI fleet with one turn per stored bot,
including closed tasks. Two leads get 24 additional synthetic turns each.
One Sonny PTY alternates between them 100 times through Projects while
another shows /sky. The default is 5,000 bots (`--size 10000` for more).
Smoke uses 50 bots, four extra turns per lead, eight workers and six switches.

Workers run outside the two foreground projects so task notifications
do not scroll the expected reply out of view. All 64 workers must reach the loopback provider before the first batch
is released. Each bot then gets another delayed reply (200–360 ms) after
its previous result is observed. Initial concurrency is verified, ongoing
concurrency varies. Halfway through, a socket follower of one worker
disconnects across a submission and resumes from its last durable cursor.
The report compares that bot's observed events with replay and checks
accepted and finished events against submitted turn IDs. This covers
one follower, not Sonny connection recovery or the whole fleet.
Counts include the initial batch and the final drain. Unfinished handles
are those still pending after a ten-second drain budget. Failures,
unfinished work or a failed audit give a nonzero exit.

The PTY reader timestamps the chunk that first shows each expected
change on the emulated screen. Each switch contributes one sample to
each of three independent timings.

- `projects_ms` runs from Left to Projects showing the current lead highlighted.
- `selected_ms` runs from Down or Up to the destination being highlighted.
- `switch_ms` runs from Enter to the destination's newest reply with Projects closed.

`key_ms` runs from each typed key to the exact composer prefix. Clearing
text and the reconnect barrier are outside these latency samples.
CPU seconds and maximum RSS sampled once per
switch are per process over the interactive interval, excluding setup
and drain. The Python provider and screen readers share the machine.
These are synthetic end-to-end observations, without physical display
timing or internal event-loop probes. Compare identical driver versions,
profiles and machines. Smoke tails are usually the maximum.

## Mixed-workload soak

```sh
.local/venv/bin/python -m bench.soak --minutes 60 --out .local/bench/soak-60
```

One daemon on the socket transport and the synthetic provider, no spend, with
192 bots in seven roles running at once for the whole run: long histories
compacting on a small window, shell output overflowing into artifacts,
background-command bursts, parents parked on children, one-time provider
failures, historical forks run and deleted, slow socket followers, and a
running turn interrupted every 30 seconds (the first attempt uses a slow turn;
later attempts select active work, or submit a slow turn if none is available), with retention pruning every bot as
it goes. Every five seconds it samples daemon RSS, threads, file
descriptors, descendant processes and their memory, store and WAL size, the
store's queue and run time, active, waiting, paced, and queued turns,
background work, and provider pools. It counts turns by outcome, compactions,
forks, deletes, retries, cancellation latency, and observed slow-follower
EOF/resets before restart. Four noisy-bot followers read at most 256 bytes
every 50 ms; eight long-history followers spool durable events to temporary
files. The observer does not infer eviction from a disconnect, and buffered
data can delay observing EOF. At the end it drains, pages through replay,
waits for the fast followers to reach its endpoint, compares the complete
retained interval, then kills the daemon with turns in flight and restarts
it on the same store. The
result records the binary hash, roles, counts, latency percentiles, the
restart outcome, and every sample. In `soak_v3`, turn latency runs from before
sending `submit` through receipt of the terminal event, including acknowledgement
delay. Earlier captures started after acknowledgement and are not directly
comparable. Turn latency includes roles that wait on
a child shell or retry a failed request, so it is not a provider-only
number; the provider does not validate conversation content, and the
workload is paced, so throughput is the pace, not a capacity claim. See
[the results](DAEMON_MEASUREMENTS.md#mixed-workload-soak).

## Storage attribution and codec screen

These are synthetic, local storage experiments with no paid calls. Keep stores,
corpora, and captures under `.local/`. Profile a stopped store or consistent
snapshot; the profiler does not checkpoint, vacuum, or alter its source.
Outputs must be new paths. `dbstat` attribution is optional when the installed
Python SQLite lacks that module; payload accounting remains available.
The corpus exporter appends `.json` to its complete output filename for the
report (for example, `varied.sqlite.json`) and refuses existing corpus or
report paths before creating either output.

```sh
.local/venv/bin/python -m bench.storage_profile \
  --store .local/bench/soak-60/state.sqlite --out .local/storage/profile.json
.local/venv/bin/python -m bench.storage_growth \
  --turns 64 256 1024 --out .local/storage/growth
```

The growth probe stops at each boundary, profiles, then resumes the same
sixteen identities with four-turn retention. It is not a latency soak.
The isolated codec crate does not add a daemon dependency or modify its schema:

```sh
CARGO_TARGET_DIR=.local/target/storage-codec cargo build --release --locked --manifest-path bench/storage_codec/Cargo.toml
for profile in repeated varied entropy; do
  .local/venv/bin/python -m bench.storage_corpus \
    --profile "$profile" --out ".local/storage/$profile.sqlite"
  .local/target/storage-codec/release/storage-codec-screen \
    --corpus ".local/storage/$profile.sqlite" \
    --out ".local/storage/$profile-results" --repeats 5
done
```

Add `--codec lz4` to compare LZ4 instead of zlib in the isolated screen.
For a synthetic store containing raw artifacts, replace `--profile` with
`--store PATH` to export its node, inline prompt, and artifact bytes into a
separate corpus. The exporter and profiler decode packed history nodes with
Python 3.14 or the `zstandard` module. The profiler reports logical node bytes
and `stored_node_bytes` separately. Use decoded protocol output to build a
corpus from compressed or file-backed artifacts. The profiler counts the bytes
held in SQLite as `stored_artifact_bytes` and reports logical artifact bytes
when all artifacts are stored in SQLite. A file-backed artifact makes the
logical total unknown.
The native screen verifies every byte after reopening for both raw and
compressed storage. It reports repeated write CPU/wall time, final checkpoint
time, disk bytes, and identical bounded partial reads; it deletes its temporary
trial databases after verification. This does not test daemon lifecycle,
forks, production migration, or turn latency. See [results and measurement
boundaries](STORAGE_GROWTH.md) before interpreting compression savings.

Focused checks:

```sh
.local/venv/bin/python -m unittest tests.test_storage_profile
cargo test --locked --manifest-path bench/storage_codec/Cargo.toml
cargo clippy --locked --manifest-path bench/storage_codec/Cargo.toml --all-targets -- -D warnings
```

Matched runtime screens:

```sh
.local/venv/bin/python -m bench.storage_compare \
  --before PATH_TO_BASELINE --after PATH_TO_CANDIDATE --out .local/storage/lifecycle
.local/venv/bin/python -m bench.storage_artifacts \
  --before PATH_TO_BASELINE --after PATH_TO_CANDIDATE --out .local/storage/artifacts
```

The lifecycle comparison alternates one warmup pair and five measured pairs at
256-byte and 64-KiB history prompts, reusing exact provider-history validation,
resume/replay, duplicate submission, and historical forks. The artifact screen
alternates one warmup and three measured pairs per shape: varied diagnostics
and seeded random bytes encoded as ASCII. Eight shell bots produce 1 MiB per
turn while eight ordinary text bots run, for sixteen rounds with four-turn
retention. It measures daemon CPU (excluding shell/provider/observer CPU), RSS
every 10 ms, separate shell/text turn latency, and 128 late-offset 4 KiB artifact
pages including protocol overhead. It reconstructs eight full artifacts,
compares exact transcript hashes per bot, stops for storage attribution, and
checks inherited artifact reads after restart and fork. The two binaries use
the same fixture bytes and durability. OS caches are uncontrolled, and these
bounded screens do not establish sustained capacity or real-task compression.

## Active steering

```sh
.local/venv/bin/python -m bench.active_steering \
  --before PATH_TO_BASELINE --after PATH_TO_CANDIDATE \
  --out .local/bench/active-steering
```

This matched stdio screen holds eight concurrent synthetic provider requests,
queues 40 strict steers per bot, then releases the responses. It repeats for
20 boundaries of the same active turns, crossing the 32-steer storage batch
on every boundary. Two shapes emit either one or 48 assistant items per
response, exercising increasingly long current-turn accounting walks. All
work fits the default context in both binaries. Every steer must finish as
`steered` into its original turn; every subsequent provider request must contain
the exact expected conversation. Request bytes, call counts, absorbed counts,
and history hashes must match before comparing results.

Each shape excludes one full warmup per binary, then runs two
before/after/after/before blocks (four samples per binary). It records daemon
CPU, daemon RSS sampled every 5 ms, total wall time, and each storage operation's
count, execution time, and queue time. Boundary latency runs from releasing a
provider response to receiving the next complete request, including provider
and observer scheduling, response storage, absorption, and context construction.
Wall time also includes sequential steer submission and validation. Provider,
observer, and client memory/CPU are outside daemon accounting. This screen has
no tool processes, overload, context eviction, real provider latency, or capacity
claim. Captures are local; a failed contract assertion stops the comparison.

## Optional detailed memory counters

`bench.lifecycle --memory-detail` adds `pss_bytes` and `private_bytes` to each
target-tree sample and records the option in the result. PSS apportions shared
resident pages among processes; private bytes are USS. Unsupported, denied, or
racing reads produce null rather than zero or a partial total. RSS remains
available independently. These counters require more observer work and are off
by default. Do not compare timing directly across different sampling modes.

## Context-quality evaluation

This opt-in paid screen checks a workspace rule across long conversations.
It reports file outcomes separately for turns with the rule retained, omitted,
or crossing the window boundary, plus unknown results for failed turns.
It counts history calls across all event pages and includes complete usage.
The window snapshots bracket each turn; they do not locate the action within
a transitional turn. Visible examples and workspace files remain possible
sources of the rule. This is not a CPU, memory, or latency benchmark.

```sh
(set -a; . ./.env.local; set +a; .local/venv/bin/python -m bench.context_eval --model openai/gpt-6-luna --out .local/context-eval/luna.json)
```

Synthetic regression checks require no paid calls:

```sh
AGENT_TEST_RUNTIME=1 .local/venv/bin/python -m unittest tests.test_context_eval
```

The runtime test requires the release binary and local loopback access.
See [the exploratory results and their limits](DAEMON_MEASUREMENTS.md#context-quality-before-compaction).

## Memory evaluation

This opt-in screen runs on a real model and costs plan quota or API money.
It checks whether a fact in memory reaches a later task in a fresh worktree,
and whether a task catches a remembered fact that the code now contradicts.
Each bot gets its own HOME and daemon. [MEMORY_EVAL.md](MEMORY_EVAL.md) has
the scenarios, the instructions, a cost estimate and the first run
(2026-10-10, `chatgpt/gpt-6.1-sol`): 9/9 correct with memory and 3/9
without, at about 2.5 times the input tokens.

```sh
.local/venv/bin/python -m bench.memory_eval --model chatgpt/MODEL --out .local/memory-eval/MODEL.json
python3 -m bench.memory_eval --self-check
AGENT_TEST_RUNTIME=1 python3 -m unittest tests.test_memory_eval
```

## Sonny folder preview

Run the ignored `tests::folder_preview_latency` on the benchmark-only commit
and the change. It follows a folder link, gives the conversation the keys
with Ctrl+\\, types `q`, and draws Sonny in a 180 × 24 Ratatui test terminal.
Each `folder_us` line gives microseconds from following the link to three
observations, in order. The first draw echoes the key, then the test checks
for the file name and the modified badge, drawing on wake until both appear.
The observations can share a frame. Times include processing the open and
checking the buffer. Terminal transport, physical display and human input
delays are outside this screen.

From the checkout root on Linux with Rust installed, use an absolute path
without spaces. Keep the same PATH and sandbox availability for both builds.

```sh
mkdir -p .local
fixture=$(mktemp -d "$PWD/.local/folder.XXXXXX")
mkdir "$fixture/bin"
export SONNY_BENCH_FOLDER="$fixture/repo"
git init -q "$SONNY_BENCH_FOLDER"
(
  cd "$SONNY_BENCH_FOLDER" || exit 1
  echo original > probe.txt
  git add probe.txt
  git -c user.name=Test -c user.email=test@example.invalid commit -qm fixture
  echo changed > probe.txt
)
export REAL_GIT=$(command -v git)
cat > "$fixture/bin/git" <<'WRAPPER'
#!/bin/sh
case " $* " in *" status "*) sleep 0.5 ;; esac
exec "$REAL_GIT" "$@"
WRAPPER
chmod +x "$fixture/bin/git"
export CARGO_PROFILE_TEST_DEBUG=0
preview() {
  cargo test --locked -p sonny --bin sonny -- \
    --exact tests::folder_preview_latency --ignored --nocapture
}
preview
PATH="$fixture/bin:$PATH" preview
```

For the large folder run, start with the same fixture, commit a
`.gitignore` containing `z*.tmp` while leaving `probe.txt` modified, then
create 5,000 empty files named `z0.tmp` through `z4999.tmp` at its root.
Run `preview` without the wrapper. The file with the badge sorts before the
ignored files and stays in view.

### Folder preview measurements, 2026-12-18

Linux, unoptimized Rust test profile, synthetic local repositories, real Git,
no installed Agent sandbox helper. The baseline was `d3f77808` with just the
benchmark from `297b415`. For each case, run ten opens per process in the
order before, after, after, before. Repeat that sequence three times for
60 opens per build. Each cell shows **median / p95** milliseconds before
and after the change, with p95 at the 57th sorted observation.

| Folder | Next key drawn | File visible | Modified badge visible |
|---|---:|---:|---:|
| Small folder | 3.69 / 12.18 → 0.88 / 3.97 | 4.21 / 13.91 → 3.04 / 7.06 | 4.22 / 13.94 → 5.74 / 11.02 |
| Git status delayed 500 ms | 510.18 / 553.83 → 1.08 / 5.18 | 510.82 / 555.50 → 3.42 / 8.30 | 510.84 / 555.54 → 513.46 / 568.94 |
| 5,000 ignored files | 37.17 / 42.38 → 1.45 / 4.56 | 37.83 / 43.06 → 26.37 / 38.55 | 37.83 / 43.06 → 26.86 / 38.56 |

With the injected delay, the key and file were visible within 500 ms in
all 60 opens after the change and none before it. Drawing again when Git
answers can cost time. Median badge visibility took 1.52 ms longer in the
small folder and 2.62 ms longer with delayed Git. These measurements cover
the test terminal on this host. A slow initial metadata lookup or a large
layout can still hold up input.
